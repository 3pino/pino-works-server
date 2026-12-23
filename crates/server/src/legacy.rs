//! The legacy listeners (`PINO_LEGACY_*`): the old disnans-server and offsave-server addresses.
//!
//! Each one logs who still uses it, at most once an hour per person or device, so that the
//! log shows when nobody does any more (docs/migration.md says when to remove them).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::{self, Next};
use axum::response::Response;

/// How often one user of a legacy listener is logged.
const LOG_EVERY: Duration = Duration::from_secs(60 * 60);

/// Wraps an app's router for a legacy listener. `label` names the listener in the log.
pub fn note_use(router: Router, label: &'static str) -> Router {
    router.layer(middleware::from_fn_with_state(Seen::new(label), note))
}

#[derive(Clone)]
struct Seen {
    label: &'static str,
    last: Arc<Mutex<HashMap<String, Instant>>>,
}

impl Seen {
    fn new(label: &'static str) -> Self {
        Self {
            label,
            last: Arc::default(),
        }
    }

    /// Whether `who` was not logged in the last hour (and remembers `now` if so).
    fn should_log(&self, who: &str, now: Instant) -> bool {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last
            .get(who)
            .is_some_and(|at| now.duration_since(*at) < LOG_EVERY)
        {
            return false;
        }
        last.retain(|_, at| now.duration_since(*at) < LOG_EVERY);
        last.insert(who.to_owned(), now);
        true
    }
}

/// Logs who still uses the WebDAV mount of the disnans router on the current address, so that
/// the log shows when WebDAV can be removed.
pub fn note_dav_use(router: Router) -> Router {
    router.layer(middleware::from_fn_with_state(
        Seen::new("disnans WebDAV"),
        note_dav,
    ))
}

async fn note_dav(State(seen): State<Seen>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if path == "/dav" || path.starts_with("/dav/") {
        let who = who(&req);
        if seen.should_log(&who, Instant::now()) {
            tracing::info!(who, method = %req.method(), path, "WebDAV still in use");
        }
    }
    next.run(req).await
}

/// Through Tailscale Serve (/dav) the peer is loopback; the header names the user.
fn who(req: &Request) -> String {
    req.headers()
        .get("tailscale-user-login")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or_else(|| {
            req.extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(addr)| addr.ip().to_string())
        })
        .unwrap_or_else(|| "unknown".into())
}

async fn note(State(seen): State<Seen>, req: Request, next: Next) -> Response {
    let who = who(&req);
    if seen.should_log(&who, Instant::now()) {
        tracing::info!(
            listener = seen.label,
            who,
            path = req.uri().path(),
            "legacy address still in use"
        );
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_each_user_once_an_hour() {
        let seen = Seen::new("legacy disnans");
        let t0 = Instant::now();
        assert!(seen.should_log("100.1.2.3", t0));
        assert!(!seen.should_log("100.1.2.3", t0 + Duration::from_secs(60)));
        assert!(seen.should_log("alice@example", t0 + Duration::from_secs(60)));
        assert!(seen.should_log("100.1.2.3", t0 + LOG_EVERY));
    }

    #[test]
    fn forgets_users_after_an_hour() {
        let seen = Seen::new("legacy offsave");
        let t0 = Instant::now();
        seen.should_log("a", t0);
        seen.should_log("b", t0 + LOG_EVERY);
        assert_eq!(seen.last.lock().unwrap().len(), 1);
    }
}
