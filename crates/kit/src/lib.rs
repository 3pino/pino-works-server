//! What the apps of 3pino Works Server share.
//!
//! - [`tailscale`]: who is behind a peer address (tailscaled's LocalAPI whois, cached)
//! - [`serve`]: who sent a request through Tailscale Serve (its `Tailscale-User-*` headers, trusted only
//!   from the loopback)
//! - [`identify`]: both, in the order every app uses
//! - [`auth`]: the dev-mode user, the host's [`auth::Identify`], and [`auth::CurrentUser`] for the handlers
//! - [`origin`]: allowed browser `Origin` and `Host` checks (CORS / simple POST / WebSocket / DNS rebinding)
//! - [`error`]: the REST error (`{ code, message }`)
//! - [`db`]: opening an app's SQLite database (the schema stays with the app)
//! - `testing` (feature `testing`): an app's router on a free port, for the integration tests

pub mod auth;
pub mod db;
pub mod error;
pub mod origin;
pub mod serve;
pub mod tailscale;
#[cfg(feature = "testing")]
pub mod testing;

pub use error::{AppError, AppResult};
pub use tailscale::Profile;

use std::net::SocketAddr;

use axum::http::HeaderMap;

use crate::tailscale::Tailscale;

/// The user who sent a request: Tailscale Serve's headers when the peer is the loopback (Serve ends
/// TLS and forwards there, so whois cannot tell), otherwise tailscaled's whois of the peer address.
/// `Ok(None)`: not a user of the tailnet. `Err`: tailscaled could not be asked.
pub async fn identify(
    tailscale: &Tailscale,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> Result<Option<Profile>, String> {
    match serve::serve_profile(peer.ip(), headers) {
        Some(profile) => Ok(Some(profile)),
        None => tailscale.whois(peer).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use std::net::{IpAddr, Ipv4Addr};

    #[tokio::test]
    async fn serve_headers_from_the_loopback_need_no_whois() {
        // The socket does not exist: asking tailscaled would fail
        let tailscale = Tailscale::new("/nonexistent/tailscaled.sock".into());
        let mut headers = HeaderMap::new();
        headers.insert(
            serve::LOGIN_HEADER,
            HeaderValue::from_static("alice@example.com"),
        );
        let lo = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40000);
        let p = identify(&tailscale, lo, &headers).await.unwrap().unwrap();
        assert_eq!(p.login_name, "alice@example.com");
        assert_eq!(p.display_name, "alice");
    }

    #[tokio::test]
    async fn other_peers_are_asked_to_tailscaled() {
        let tailscale = Tailscale::new("/nonexistent/tailscaled.sock".into());
        let mut headers = HeaderMap::new();
        // Headers from outside are ignored (a client could set them)
        headers.insert(
            serve::LOGIN_HEADER,
            HeaderValue::from_static("alice@example.com"),
        );
        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 83, 29, 24)), 40000);
        assert!(identify(&tailscale, peer, &headers).await.is_err());
    }
}
