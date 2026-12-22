//! What HTTP and WebSocket connections share: TLS settings, the proxy, and cutting a connection from another thread.

use crate::errors::url_host;
use rustls::ClientConfig;
use rustls_platform_verifier::ConfigVerifierExt;
use std::sync::{Arc, Mutex, OnceLock};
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

#[cfg(test)]
mod tests {
    use super::*;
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
