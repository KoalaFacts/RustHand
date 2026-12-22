//! What HTTP and WebSocket connections share: sockets that another thread can cut, TLS settings, and the proxy.

use crate::errors::{url_host, NetError, NetKind};
use rustls::ClientConfig;
use rustls_platform_verifier::ConfigVerifierExt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use ureq::{Proxy, ProxyProtocol};

/// The cryptography TLS uses (D3). The only place that names it.
pub fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            // deprecated only for its lack of post-quantum key exchange; the suggested replacement is a C library
            #[allow(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            // the certificate verifier looks the provider up here; someone else's choice is as good
            let _ = provider.clone().install_default();
            Arc::new(provider)
        })
        .clone()
}

/// TLS that trusts what the operating system trusts, including certificates an organization installed.
pub fn tls_config() -> Result<Arc<ClientConfig>, rustls::Error> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(config.clone());
    }
    crypto_provider();
    let config = Arc::new(ClientConfig::with_platform_verifier()?);
    Ok(CONFIG.get_or_init(|| config).clone())
}

/// Whether a host is this machine. Such addresses never go through a proxy.
pub fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The HTTP(S) proxy for `url` from the environment (or the Windows settings), unless NO_PROXY excludes its host.
pub fn proxy_for(url: &str) -> Option<Proxy> {
    if is_loopback(&url_host(url)) {
        return None;
    }
    let proxy = Proxy::try_from_env()?;
    let uri = url.replacen("wss://", "https://", 1).replacen("ws://", "http://", 1).parse().ok()?;
    (matches!(proxy.protocol(), ProxyProtocol::Http | ProxyProtocol::Https) && !proxy.is_no_proxy(&uri))
        .then_some(proxy)
}

type Hook = Box<dyn Fn() + Send>;

/// Cuts the network connections of one call from another thread, even before an answer has arrived. Clones share it.
#[derive(Clone, Default)]
pub struct Abort(Arc<Mutex<AbortState>>);

#[derive(Default)]
struct AbortState {
    aborted: bool,
    hooks: Vec<Hook>,
}

impl Abort {
    fn lock(&self) -> std::sync::MutexGuard<'_, AbortState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `hook` when the call is aborted; at once when it already is.
    pub fn on_abort(&self, hook: impl Fn() + Send + 'static) {
        let mut state = self.lock();
        if state.aborted {
            drop(state);
            return hook();
        }
        state.hooks.push(Box::new(hook));
    }

    pub fn abort(&self) {
        let hooks = {
            let mut state = self.lock();
            state.aborted = true;
            std::mem::take(&mut state.hooks)
        };
        hooks.iter().for_each(|hook| hook());
    }

    pub fn is_aborted(&self) -> bool {
        self.lock().aborted
    }
}

/// How long a wait may go without looking whether it was aborted. Unix wakes a waiting thread when the socket is shut
/// down; Windows does not ("shutdown will not wake up blocking I/O operations", says the standard library's own test),
/// and nothing wakes a connection attempt.
const LOOK_EVERY: Duration = Duration::from_millis(50);

/// A connected TCP socket on which every wait has a limit and ends when it is aborted, on every platform.
///
/// It never blocks in a read or write: those return at once, and waiting is a poll. (Read timeouts are no substitute:
/// after one, Windows calls the state of a socket indeterminate.)
#[derive(Clone)]
pub struct Socket {
    tcp: Arc<TcpStream>,
    abort: Abort,
}

impl Socket {
    /// Connect to the first address that answers. `call`: aborting it cuts this connection too.
    pub fn connect(addresses: &[SocketAddr], limit: Duration, call: Option<&Abort>) -> Result<Socket, NetError> {
        let abort = Abort::default();
        if let Some(call) = call {
            let own = abort.clone();
            call.on_abort(move || own.abort());
        }
        // An attempt can take minutes to fail and cannot be interrupted, so a thread of its own makes it.
        let (tx, rx) = channel();
        let addresses = addresses.to_vec();
        std::thread::spawn(move || {
            let start = Instant::now();
            let mut last = io::Error::from(ErrorKind::AddrNotAvailable);
            for (i, address) in addresses.iter().enumerate() {
                // an equal part of what is left for each address still to try
                let left = limit.saturating_sub(start.elapsed()) / (addresses.len() - i) as u32;
                match TcpStream::connect_timeout(address, left.max(Duration::from_millis(1))) {
                    Ok(tcp) => {
                        let _ = tx.send(Ok(tcp));
                        return;
                    }
                    Err(e) => last = e,
                }
            }
            let _ = tx.send(Err(last));
        });
        let tcp = loop {
            match rx.recv_timeout(LOOK_EVERY) {
                Ok(done) => break done?,
                Err(_) if abort.is_aborted() => return Err(aborted().into()),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(NetError::new(NetKind::Local, "no connection")),
            }
        };
        let _ = tcp.set_nodelay(true);
        tcp.set_nonblocking(true)?;
        let tcp = Arc::new(tcp);
        let socket = tcp.clone();
        abort.on_abort(move || {
            let _ = socket.shutdown(Shutdown::Both);
        });
        Ok(Socket { tcp, abort })
    }

    /// Cut the connection: every wait on it ends, now and later.
    pub fn close(&self) {
        self.abort.abort();
    }

    /// Read what there is, waiting up to `limit` for something. 0: the peer has ended the connection.
    pub fn read(&self, buf: &mut [u8], limit: Duration) -> io::Result<usize> {
        self.attempt(false, limit, || (&*self.tcp).read(buf))
    }

    /// Write everything, waiting up to `limit` each time the peer does not take more.
    pub fn write_all(&self, mut data: &[u8], limit: Duration) -> io::Result<()> {
        while !data.is_empty() {
            match self.attempt(true, limit, || (&*self.tcp).write(data))? {
                0 => return Err(ErrorKind::WriteZero.into()),
                n => data = &data[n..],
            }
        }
        Ok(())
    }

    fn attempt(&self, writing: bool, limit: Duration, mut io: impl FnMut() -> io::Result<usize>) -> io::Result<usize> {
        let start = Instant::now();
        loop {
            let result = io();
            // looked at after the attempt: a socket that was just cut reads as if the peer had ended it
            if self.abort.is_aborted() {
                return Err(aborted());
            }
            match result {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                done => return done,
            }
            let left = limit.saturating_sub(start.elapsed());
            if left.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            wait_ready(&self.tcp, writing, left.min(LOOK_EVERY))?;
        }
    }
}

fn aborted() -> io::Error {
    io::Error::new(ErrorKind::ConnectionAborted, "the connection was cut")
}

/// Wait until a socket can be read (or written), has an error, or `limit` has passed.
#[cfg(unix)]
fn wait_ready(tcp: &TcpStream, writing: bool, limit: Duration) -> io::Result<()> {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    let events = if writing { PollFlags::OUT } else { PollFlags::IN };
    let limit = Timespec { tv_sec: limit.as_secs() as _, tv_nsec: limit.subsec_nanos() as _ };
    match poll(&mut [PollFd::new(tcp, events)], Some(&limit)) {
        Err(e) if e != rustix::io::Errno::INTR => Err(e.into()),
        _ => Ok(()),
    }
}

#[cfg(windows)]
fn wait_ready(tcp: &TcpStream, writing: bool, limit: Duration) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        WSAGetLastError, WSAPoll, POLLRDNORM, POLLWRNORM, SOCKET, SOCKET_ERROR, WSAPOLLFD,
    };
    let events = if writing { POLLWRNORM } else { POLLRDNORM };
    let mut entry = WSAPOLLFD { fd: tcp.as_raw_socket() as SOCKET, events, revents: 0 };
    // SAFETY: one valid entry for the length of the call; the socket is open while it is borrowed.
    let found = unsafe { WSAPoll(&mut entry, 1, limit.as_millis().max(1) as i32) };
    if found == SOCKET_ERROR {
        // SAFETY: reads this thread's last error.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair(call: Option<&Abort>) -> (Socket, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let socket = Socket::connect(&[address], Duration::from_secs(5), call).unwrap();
        (socket, listener.accept().unwrap().0)
    }

    fn later(act: impl FnOnce() + Send + 'static) {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            act();
        });
    }

    #[test]
    fn waits_end_at_their_limit_with_data_or_when_cut() {
        let long = Duration::from_secs(20);
        let start = Instant::now();
        let call = Abort::default();
        let (socket, mut peer) = pair(Some(&call));
        let mut buf = [0; 8];
        let quiet = socket.read(&mut buf, Duration::from_millis(80)).unwrap_err();
        assert!(quiet.kind() == ErrorKind::TimedOut && start.elapsed() >= Duration::from_millis(80));
        later(move || {
            peer.write_all(b"hi").unwrap();
            std::mem::forget(peer); // keep the connection open
        });
        assert_eq!(socket.read(&mut buf, long).unwrap(), 2);
        later(move || call.abort());
        assert_eq!(socket.read(&mut buf, long).unwrap_err().kind(), ErrorKind::ConnectionAborted);

        let (socket, peer) = pair(None);
        let closer = socket.clone();
        later(move || closer.close());
        // the peer reads nothing, so this fills every buffer and has to wait (Windows takes in one whole write first)
        assert!((0..8).any(|_| socket.write_all(&vec![0; 16 << 20], long).is_err()));
        drop(peer);
        let (socket, peer) = pair(None);
        drop(peer);
        assert_eq!(socket.read(&mut buf, long).unwrap(), 0);
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_connection_attempt_can_be_cut() {
        let call = Abort::default();
        let cut = call.clone();
        later(move || cut.abort());
        let start = Instant::now();
        // an address reserved for documentation: nothing answers there
        let nowhere = "192.0.2.1:9".parse().unwrap();
        assert!(Socket::connect(&[nowhere], Duration::from_secs(20), Some(&call)).is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
    }
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn hooks_run_once_whether_added_before_or_after_the_abort() {
        let count = Arc::new(AtomicU32::new(0));
        let abort = Abort::default();
        let hook = || {
            let count = count.clone();
            move || {
                count.fetch_add(1, Ordering::SeqCst);
            }
        };
        abort.on_abort(hook());
        assert_eq!((count.load(Ordering::SeqCst), abort.is_aborted()), (0, false));
        abort.clone().abort();
        abort.abort();
        abort.on_abort(hook());
        assert_eq!((count.load(Ordering::SeqCst), abort.is_aborted()), (2, true));
    }

    #[test]
    fn this_machine_is_never_behind_a_proxy() {
        for host in ["localhost", "127.0.0.1", "127.8.0.1", "::1", "[::1]"] {
            assert!(is_loopback(host));
        }
        assert!(!is_loopback("example.com") && !is_loopback("10.0.0.1"));
        assert!(proxy_for("ws://127.0.0.1:1/x").is_none());
    }

    #[test]
    fn system_certificates_can_be_used() {
        assert!(tls_config().is_ok());
    }
}
