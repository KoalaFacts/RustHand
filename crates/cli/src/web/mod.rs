//! `rusthand web`: the sessions of this computer for a page in a browser, and for the desktop app.
//!
//! Whoever can call this API can run commands as the person, so it answers only to who started it:
//! - it listens on 127.0.0.1 only;
//! - every request needs the token made at the start. What a browser loads by itself (an image, the event stream)
//!   cannot carry one: its address has a ticket instead, which is short-lived and good for a few paths only;
//! - the Host header must be this server's own, so that a foreign name pointed at 127.0.0.1 (DNS rebinding) is refused,
//!   and a request that changes something must come from this server's own page (Origin).

pub mod http;
mod hub;
mod listing;
mod panel;
mod routes;

pub use hub::{Hub, TICKET_LIFE};

use http::Exchange;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

/// A running server. It ends with this value.
pub struct Server {
    pub hub: Arc<Hub>,
    at: SocketAddr,
    stopping: Arc<AtomicBool>,
    accepting: Option<JoinHandle<()>>,
}

impl Server {
    /// Listen on the loopback interface; `port` 0 takes a free one.
    pub fn start(hub: Hub, port: u16) -> io::Result<Server> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
        let at = listener.local_addr()?;
        let (hub, stopping) = (Arc::new(hub), Arc::new(AtomicBool::new(false)));
        let (shared, stop) = (hub.clone(), stopping.clone());
        let accepting = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let Ok(stream) = stream else {
                    std::thread::sleep(Duration::from_millis(50)); // out of handles, perhaps: not in a tight loop
                    continue;
                };
                let hub = shared.clone();
                std::thread::spawn(move || serve(&hub, stream, at.port()));
            }
        });
        Ok(Server { hub, at, stopping, accepting: Some(accepting) })
    }

    pub fn port(&self) -> u16 {
        self.at.port()
    }

    /// The address to open: it carries the token once.
    pub fn address(&self) -> String {
        format!("http://127.0.0.1:{}/?token={}", self.port(), self.hub.token)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        self.hub.close();
        let _ = TcpStream::connect_timeout(&self.at, Duration::from_secs(1)); // wakes the thread that accepts
        if let Some(accepting) = self.accepting.take() {
            let _ = accepting.join();
        }
    }
}

/// One connection, request after request.
fn serve(hub: &Arc<Hub>, stream: TcpStream, port: u16) {
    let Ok(mut connection) = http::Connection::new(stream) else { return };
    while let Some(request) = connection.read() {
        let mut exchange = Exchange::new(&mut connection, request);
        // a page that went away is no one's problem
        if routes::answer(hub, &mut exchange, port).is_err() || !exchange.reusable() {
            return;
        }
    }
}
