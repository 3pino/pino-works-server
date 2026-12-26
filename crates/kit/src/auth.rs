//! Who sent a request, the same way in every app: in dev mode `X-Dev-User` / `?dev_user=`,
//! otherwise the host's [`Identify`] (Tailscale Serve's headers, else tailscaled's whois).
//!
//! Each app keeps its own middleware: it asks [`Auth::profile`], turns the profile into its own
//! user (its DB), and puts [`CurrentUser`] into the request for the handlers.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use axum::extract::{FromRequestParts, Query, Request};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method};
use serde::Deserialize;

use crate::error::AppError;
use crate::tailscale::{Profile, Tailscale, default_display_name, is_tailnet_addr};

/// The header that names the user in dev mode.
pub const DEV_USER_HEADER: &str = "x-dev-user";
/// The user in dev mode when the request names none.
pub const DEV_DEFAULT_USER: &str = "dev@local";

pub type IdentifyFuture = Pin<Box<dyn Future<Output = Result<Option<Profile>, String>> + Send>>;

/// Who sent a request (the peer address and the headers). `Ok(None)`: not a user of the tailnet.
/// `Err`: it could not be asked. The host makes one ([`tailscale_identify`]) and hands it to every
/// app, so they share one whois cache.
pub type Identify = Arc<dyn Fn(SocketAddr, &HeaderMap) -> IdentifyFuture + Send + Sync>;

/// [`crate::identify`] as an [`Identify`]: Serve's headers from the loopback, else whois.
pub fn tailscale_identify(tailscale: Arc<Tailscale>) -> Identify {
    Arc::new(move |addr: SocketAddr, headers: &HeaderMap| {
        // Read the headers now: the future must not borrow them
        let served = crate::serve::serve_profile(addr.ip(), headers);
        let tailscale = tailscale.clone();
        Box::pin(async move {
            match served {
                Some(p) => Ok(Some(p)),
                None => tailscale.whois(addr).await,
            }
        })
    })
}

/// How an app tells its users apart.
#[derive(Clone)]
pub struct Auth {
    /// The host's dev mode: the user comes from `X-Dev-User` / `?dev_user=` (no whois).
    pub dev: bool,
    /// Not used in dev mode. Without one (and not in dev mode), every request is refused.
    pub identify: Option<Identify>,
}

impl Auth {
    pub fn new(dev: bool, identify: Option<Identify>) -> Self {
        Self { dev, identify }
    }

    /// The user who sent the request. 401 when they cannot be told (outside the tailnet, or no
    /// [`Identify`]); 500 when tailscaled could not be asked. The error's `reason` says which:
    /// - `not_tailnet`: the request did not come from a tailnet address
    /// - `unknown_device`: it did, but this host's tailscaled does not know the device
    /// - `tagged_device`: it came through Tailscale Serve from a tailnet device that has no user (Serve names
    ///   none for a tagged device)
    /// - `no_identify`: this server has no way to tell users apart
    /// - `tailscale_unavailable`: tailscaled could not be asked
    ///
    /// The future does not borrow the request (a request's body is not `Sync`, so a borrow would
    /// make the middleware not `Send`).
    pub fn profile(
        &self,
        addr: SocketAddr,
        req: &Request,
    ) -> impl Future<Output = Result<Profile, AppError>> + Send + 'static {
        let asked: Result<IdentifyFuture, Result<Profile, AppError>> = if self.dev {
            Err(Ok(dev_profile(req)))
        } else {
            match &self.identify {
                Some(identify) => Ok(identify(addr, req.headers())),
                // No way to tell users apart: refuse rather than let everyone be the same user
                None => Err(Err(
                    AppError::unauthorized("利用者を確認できません").with_reason("no_identify")
                )),
            }
        };
        let from_tailnet = is_tailnet_addr(addr.ip());
        let served_without_user = served_from_tailnet(addr, req.headers());
        async move {
            match asked {
                Err(known) => known,
                Ok(future) => future
                    .await
                    .map_err(|e| AppError::internal(e).with_reason("tailscale_unavailable"))?
                    .ok_or_else(|| {
                        let reason = if from_tailnet {
                            "unknown_device"
                        } else if served_without_user {
                            "tagged_device"
                        } else {
                            "not_tailnet"
                        };
                        AppError::unauthorized("Tailscale のユーザーを特定できません")
                            .with_reason(reason)
                    }),
            }
        }
    }
}

/// Whether Tailscale Serve relayed this request from a tailnet address: the peer is then the loopback, and
/// Serve says where it came from in `X-Forwarded-For` (Funnel requests are marked, and come from outside).
/// Only picks the reason of a refusal, so a forged header gains nothing.
fn served_from_tailnet(addr: SocketAddr, headers: &HeaderMap) -> bool {
    addr.ip().is_loopback()
        && !headers.contains_key("tailscale-funnel-request")
        && headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok())
            .is_some_and(is_tailnet_addr)
}

/// A CORS preflight or other `OPTIONS` request. offsave and pinohub let them through without a
/// user; disnans does not (its `/dav` answers `OPTIONS` as the signed-in user, for WebDAV
/// clients). In apps with CORS (disnans and offsave), the CORS layer outside the middleware
/// answers preflights from allowed origins; disallowed origins are rejected before it.
pub fn is_options(req: &Request) -> bool {
    req.method() == Method::OPTIONS
}

#[derive(Deserialize)]
struct DevQuery {
    dev_user: Option<String>,
}

/// Dev mode: the `X-Dev-User` header, then `?dev_user=` (for WebSockets), else [`DEV_DEFAULT_USER`].
pub fn dev_profile(req: &Request) -> Profile {
    let from_header = req
        .headers()
        .get(DEV_USER_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let from_query = || {
        Query::<DevQuery>::try_from_uri(req.uri())
            .ok()
            .and_then(|q| q.0.dev_user)
    };
    let login_name = from_header
        .or_else(from_query)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEV_DEFAULT_USER.to_owned());
    Profile {
        display_name: default_display_name(&login_name),
        avatar_url: None,
        login_name,
    }
}

/// The signed-in user (the app's own type), for the handlers: `CurrentUser(user): CurrentUser<User>`.
/// The app's middleware puts it into the request's extensions.
#[derive(Debug, Clone)]
pub struct CurrentUser<U>(pub U);

impl<U, S> FromRequestParts<S> for CurrentUser<U>
where
    U: Clone + Send + Sync + 'static,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<CurrentUser<U>>()
            .cloned()
            .ok_or_else(|| AppError::unauthorized("認証されていません"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::StatusCode;
    use std::net::{IpAddr, Ipv4Addr};

    fn req(uri: &str, header: Option<&str>) -> Request {
        let mut b = Request::builder().uri(uri);
        if let Some(h) = header {
            b = b.header(DEV_USER_HEADER, h);
        }
        b.body(Body::empty()).unwrap()
    }

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)), 40000)
    }

    #[test]
    fn dev_user_comes_from_the_header_then_the_query() {
        let p = dev_profile(&req(
            "/api/me?dev_user=bob%40x",
            Some(" alice@example.com "),
        ));
        assert_eq!(p.login_name, "alice@example.com");
        assert_eq!(p.display_name, "alice");
        assert_eq!(
            dev_profile(&req("/api/ws?dev_user=bob%40x", None)).login_name,
            "bob@x"
        );
        assert_eq!(
            dev_profile(&req("/api/me", None)).login_name,
            DEV_DEFAULT_USER
        );
        assert_eq!(
            dev_profile(&req("/api/me?dev_user=", Some(""))).login_name,
            DEV_DEFAULT_USER
        );
    }

    #[tokio::test]
    async fn without_identify_everyone_is_refused() {
        let auth = Auth::new(false, None);
        let e = auth
            .profile(peer(), &req("/", Some("a@b")))
            .await
            .unwrap_err();
        assert_eq!(e.status, StatusCode::UNAUTHORIZED);
        assert_eq!(e.reason, Some("no_identify"));
    }

    #[tokio::test]
    async fn identify_decides_and_dev_mode_skips_it() {
        let identify: Identify = Arc::new(|_, _| {
            Box::pin(async {
                Ok(Some(Profile {
                    login_name: "carol@example.com".into(),
                    display_name: "Carol".into(),
                    avatar_url: None,
                }))
            })
        });
        let auth = Auth::new(false, Some(identify.clone()));
        let p = auth.profile(peer(), &req("/", Some("a@b"))).await.unwrap();
        assert_eq!(p.login_name, "carol@example.com");
        let dev = Auth::new(true, Some(identify));
        assert_eq!(
            dev.profile(peer(), &req("/", Some("a@b")))
                .await
                .unwrap()
                .login_name,
            "a@b"
        );
    }

    #[tokio::test]
    async fn outsiders_get_401_and_a_dead_tailscaled_500() {
        let nobody: Identify = Arc::new(|_, _| Box::pin(async { Ok(None) }));
        let auth = Auth::new(false, Some(nobody));
        let e = auth.profile(peer(), &req("/", None)).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNAUTHORIZED);
        assert_eq!(e.reason, Some("unknown_device"));
        for (addr, reason) in [
            ("[fd7a:115c:a1e0::1]:1", "unknown_device"),
            ("[::ffff:100.64.0.1]:1", "unknown_device"),
            ("100.63.255.255:1", "not_tailnet"),
            ("100.128.0.1:1", "not_tailnet"),
            ("192.168.1.10:1", "not_tailnet"),
            ("127.0.0.1:1", "not_tailnet"),
            ("[fd00::1]:1", "not_tailnet"),
        ] {
            let e = auth
                .profile(addr.parse().unwrap(), &req("/", None))
                .await
                .unwrap_err();
            assert_eq!(e.reason, Some(reason), "{addr}");
        }
        // Behind Tailscale Serve the peer is the loopback
        for (peer, forwarded, funnel, reason) in [
            ("127.0.0.1:1", "100.64.0.1", false, "tagged_device"),
            ("[::1]:1", "fd7a:115c:a1e0::1", false, "tagged_device"),
            ("127.0.0.1:1", "203.0.113.5", false, "not_tailnet"),
            ("127.0.0.1:1", "100.64.0.1", true, "not_tailnet"),
            ("192.168.1.10:1", "100.64.0.1", false, "not_tailnet"),
        ] {
            let mut r = req("/", None);
            r.headers_mut()
                .insert("x-forwarded-for", forwarded.parse().unwrap());
            if funnel {
                r.headers_mut()
                    .insert("tailscale-funnel-request", "?1".parse().unwrap());
            }
            let e = auth.profile(peer.parse().unwrap(), &r).await.unwrap_err();
            assert_eq!(e.reason, Some(reason), "{peer} {forwarded}");
        }
        let dead = tailscale_identify(Arc::new(Tailscale::new(
            "/nonexistent/tailscaled.sock".into(),
        )));
        let e = Auth::new(false, Some(dead))
            .profile(peer(), &req("/", None))
            .await
            .unwrap_err();
        assert_eq!(e.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(e.reason, Some("tailscale_unavailable"));
    }

    #[tokio::test]
    async fn current_user_comes_from_the_extensions() {
        let mut r = req("/", None);
        r.extensions_mut().insert(CurrentUser(7u32));
        let (mut parts, _) = r.into_parts();
        let CurrentUser(n) = CurrentUser::<u32>::from_request_parts(&mut parts, &())
            .await
            .unwrap();
        assert_eq!(n, 7);
        let (mut parts, _) = req("/", None).into_parts();
        assert!(
            CurrentUser::<u32>::from_request_parts(&mut parts, &())
                .await
                .is_err()
        );
    }
}
