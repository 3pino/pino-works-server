//! Cross-origin and DNS-rebinding guards shared by every app.
//!
//! Authentication comes from the Tailscale peer (or Tailscale Serve's headers from the loopback),
//! so any web page opened in a Tailscale user's browser would otherwise be authenticated too.
//!
//! - Requests with an `Origin` header must match the app's allowed list (exact match, ASCII
//!   case-insensitive). Disallowed origins (including `null` and duplicate `Origin` headers) get
//!   `403 Forbidden` before CORS, auth, body reading, or WebSocket upgrades.
//! - Requests without an `Origin` header (native Rust/Kotlin clients, CLIs, WebDAV clients, plain
//!   `<img>` and `<a download>` GETs) pass through.
//! - When a `Host` header (or HTTP/2 `:authority`) is present, it must be an IP literal, a
//!   single-label hostname (short name or `localhost`), or a `*.ts.net` name. Duplicate or
//!   malformed values and other domains get `403 Forbidden` to block DNS rebinding.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Uri, header};
use axum::middleware::Next;
use axum::response::Response;

use crate::error::AppError;

/// Packaged Tauri WebView origins (Linux: `tauri://localhost`, Windows and Android:
/// `http://tauri.localhost`). None of the apps enable `useHttpsScheme`.
pub const TAURI_ORIGINS: &[&str] = &["tauri://localhost", "http://tauri.localhost"];

/// Minimum interval before warning again for the same `(reason, value)`.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// Maximum number of distinct `(reason, value)` entries kept in memory at once.
const MAX_SEEN_ENTRIES: usize = 1024;

/// Maximum number of characters kept from logged header/path values.
const MAX_LOG_CHARS: usize = 128;

/// How [`check`] handles a disallowed `Origin` or unexpected `Host`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OriginCheckMode {
    /// Reject with `403 Forbidden` and emit a rate-limited warning (default).
    #[default]
    Enforce,
    /// Log a rate-limited warning without rejecting; CORS mirrors the request origin.
    Log,
}

impl OriginCheckMode {
    /// Parses `PINO_ORIGIN_CHECK`. Empty / `enforce` -> `Enforce`; `log` -> `Log`.
    /// Returns `Err(trimmed)` for any other value so the caller can warn and default to `Enforce`.
    pub fn parse(value: &str) -> Result<Self, &str> {
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("enforce") {
            Ok(Self::Enforce)
        } else if trimmed.eq_ignore_ascii_case("log") {
            Ok(Self::Log)
        } else {
            Err(trimmed)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogDecision {
    Log,
    Overflow,
    Suppress,
}

#[derive(Debug)]
struct SeenInner {
    last: HashMap<(&'static str, String), Instant>,
    overflow_at: Option<Instant>,
}

/// Rate-limits warnings per `(reason, value)` with a hard cap on stored entries.
#[derive(Debug, Clone)]
struct Seen {
    every: Duration,
    max_entries: usize,
    inner: Arc<Mutex<SeenInner>>,
}

impl Seen {
    fn new(every: Duration, max_entries: usize) -> Self {
        Self {
            every,
            max_entries,
            inner: Arc::new(Mutex::new(SeenInner {
                last: HashMap::new(),
                overflow_at: None,
            })),
        }
    }

    fn decide(&self, reason: &'static str, value: &str, now: Instant) -> LogDecision {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = (reason, value.to_owned());
        if inner
            .last
            .get(&key)
            .is_some_and(|at| now.saturating_duration_since(*at) < self.every)
        {
            return LogDecision::Suppress;
        }
        inner
            .last
            .retain(|_, at| now.saturating_duration_since(*at) < self.every);
        if inner.last.len() >= self.max_entries {
            if inner
                .overflow_at
                .is_some_and(|at| now.saturating_duration_since(at) < self.every)
            {
                return LogDecision::Suppress;
            }
            inner.overflow_at = Some(now);
            return LogDecision::Overflow;
        }
        inner.last.insert(key, now);
        LogDecision::Log
    }
}

/// The `Origin` values allowed for one app (empty for apps whose UI never calls the server from
/// a WebView), together with its enforcement mode and warning rate limiter.
#[derive(Debug, Clone)]
pub struct AllowedOrigins {
    origins: Arc<[&'static str]>,
    mode: OriginCheckMode,
    seen: Seen,
}

impl AllowedOrigins {
    /// No browser origin is allowed.
    pub fn none() -> Self {
        Self {
            origins: Arc::from([]),
            mode: OriginCheckMode::Enforce,
            seen: Seen::new(LOG_EVERY, MAX_SEEN_ENTRIES),
        }
    }

    /// Tauri's packaged origins, plus `dev_origin` only in dev mode (`PINO_DEV=1`).
    pub fn app(dev: bool, dev_origin: &'static str) -> Self {
        let mut list = TAURI_ORIGINS.to_vec();
        if dev {
            list.push(dev_origin);
        }
        Self {
            origins: Arc::from(list),
            mode: OriginCheckMode::Enforce,
            seen: Seen::new(LOG_EVERY, MAX_SEEN_ENTRIES),
        }
    }

    /// Sets whether disallowed requests are rejected (`Enforce`) or logged only (`Log`).
    pub fn with_mode(mut self, mode: OriginCheckMode) -> Self {
        self.mode = mode;
        self
    }

    /// Current enforcement mode.
    pub fn mode(&self) -> OriginCheckMode {
        self.mode
    }

    /// Whether `origin` matches one of the allowed origins (ASCII case-insensitive).
    pub fn allows(&self, origin: &str) -> bool {
        self.origins.iter().any(|a| origin.eq_ignore_ascii_case(a))
    }

    /// The allowed origins as `HeaderValue`s for `tower_http::cors::AllowOrigin::list`.
    pub fn header_values(&self) -> Vec<HeaderValue> {
        self.origins
            .iter()
            .copied()
            .map(HeaderValue::from_static)
            .collect()
    }
}

/// Middleware that checks `Origin` headers and `Host` values.
/// In [`OriginCheckMode::Enforce`] (default), disallowed requests get `403` before CORS, auth,
/// body reading, or WebSocket upgrades, and emit a rate-limited warning.
/// In [`OriginCheckMode::Log`], disallowed requests emit a rate-limited warning and proceed.
pub async fn check(
    State(allowed): State<AllowedOrigins>,
    req: Request,
    next: Next,
) -> Result<Response, AppError> {
    let host_err = check_host(&req).err();
    let origin_err = check_origin(req.headers(), &allowed).err();

    if let Some(value) = host_err.as_deref() {
        warn_failure(&allowed.seen, allowed.mode, "host", value, &req);
        if allowed.mode == OriginCheckMode::Enforce {
            return Err(
                AppError::forbidden("許可されていないホストです").with_reason("host_not_allowed")
            );
        }
    }
    if let Some(value) = origin_err.as_deref() {
        warn_failure(&allowed.seen, allowed.mode, "origin", value, &req);
        if allowed.mode == OriginCheckMode::Enforce {
            return Err(
                AppError::forbidden("許可されていないオリジンです").with_reason("origin_not_allowed")
            );
        }
    }
    Ok(next.run(req).await)
}

fn warn_failure(
    seen: &Seen,
    mode: OriginCheckMode,
    reason: &'static str,
    value: &str,
    req: &Request,
) {
    match seen.decide(reason, value, Instant::now()) {
        LogDecision::Log => {
            let origin = header_for_log(req.headers(), header::ORIGIN);
            let host = host_for_log(req);
            let path = path_for_log(req.uri());
            let method = req.method();
            match mode {
                OriginCheckMode::Enforce => tracing::warn!(
                    reason,
                    %method,
                    %path,
                    %origin,
                    %host,
                    "origin/host check rejected request"
                ),
                OriginCheckMode::Log => tracing::warn!(
                    reason,
                    %method,
                    %path,
                    %origin,
                    %host,
                    "origin/host check would reject request (PINO_ORIGIN_CHECK=log)"
                ),
            }
        }
        LogDecision::Overflow => match mode {
            OriginCheckMode::Enforce => tracing::warn!(
                reason,
                "too many distinct rejected origin/host values; suppressing further warnings"
            ),
            OriginCheckMode::Log => tracing::warn!(
                reason,
                "too many distinct rejected origin/host values; suppressing further warnings (PINO_ORIGIN_CHECK=log)"
            ),
        },
        LogDecision::Suppress => {}
    }
}

/// Strips control characters and truncates to `MAX_LOG_CHARS` characters for safe logging.
pub fn clean_for_log(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(MAX_LOG_CHARS)
        .collect()
}

fn path_for_log(uri: &Uri) -> String {
    let path = uri.path();
    let cut = path.find(['?', '#']).unwrap_or(path.len());
    clean_for_log(&path[..cut])
}

fn header_for_log(headers: &HeaderMap, name: header::HeaderName) -> String {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return "-".to_owned();
    };
    let text = first
        .to_str()
        .map(clean_for_log)
        .unwrap_or_else(|_| "<non-utf8>".to_owned());
    if values.next().is_some() {
        format!("{text} (duplicate)")
    } else {
        text
    }
}

fn host_for_log(req: &Request) -> String {
    if req.headers().contains_key(header::HOST) {
        header_for_log(req.headers(), header::HOST)
    } else if let Some(authority) = req.uri().authority() {
        clean_for_log(authority.as_str())
    } else {
        "-".to_owned()
    }
}

fn check_origin(headers: &HeaderMap, allowed: &AllowedOrigins) -> Result<(), String> {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(raw) = origins.next() else {
        return Ok(());
    };
    if origins.next().is_some() {
        return Err(header_for_log(headers, header::ORIGIN));
    }
    let Ok(origin) = raw.to_str() else {
        return Err("<non-utf8>".to_owned());
    };
    if allowed.allows(origin) {
        Ok(())
    } else {
        Err(clean_for_log(origin))
    }
}

fn check_host(req: &Request) -> Result<(), String> {
    let mut hosts = req.headers().get_all(header::HOST).iter();
    if let Some(raw) = hosts.next() {
        if hosts.next().is_some() {
            return Err(header_for_log(req.headers(), header::HOST));
        }
        let Ok(value) = raw.to_str() else {
            return Err("<non-utf8>".to_owned());
        };
        return if is_allowed_host(value) {
            Ok(())
        } else {
            Err(clean_for_log(value))
        };
    }
    if let Some(authority) = req.uri().authority() {
        return if is_allowed_host(authority.as_str()) {
            Ok(())
        } else {
            Err(clean_for_log(authority.as_str()))
        };
    }
    // HTTP/1.1 listeners reject missing Host before middleware; in-memory unit tests omit it
    Ok(())
}

/// Whether a `Host` / `:authority` value is an IP literal, a single-label name (short hostname or
/// `localhost`), or a `*.ts.net` name, with an optional non-zero port.
pub fn is_allowed_host(value: &str) -> bool {
    if value.is_empty()
        || value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '@' | '/' | '\\' | '?' | '#'))
    {
        return false;
    }

    if let Some(rest) = value.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else {
            return false;
        };
        if addr.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        return after.is_empty() || after.strip_prefix(':').is_some_and(is_valid_port);
    }

    let host = match value.split_once(':') {
        Some((h, port)) if is_valid_port(port) => h,
        Some(_) => return false,
        None => value,
    };

    // Strip at most one trailing dot (FQDN form)
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty() {
        return false;
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return true;
    }

    let labels: Vec<&str> = host.split('.').collect();
    if !labels.iter().all(|l| is_dns_label(l)) {
        return false;
    }
    // Short name / localhost
    if labels.len() == 1 {
        return true;
    }
    // Tailscale MagicDNS (*.ts.net)
    labels.len() >= 3
        && labels[labels.len() - 2].eq_ignore_ascii_case("ts")
        && labels[labels.len() - 1].eq_ignore_ascii_case("net")
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

fn is_dns_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_origins_match_exact_and_dev_only_when_enabled() {
        let none = AllowedOrigins::none();
        assert!(!none.allows("tauri://localhost"));
        assert!(!none.allows("http://tauri.localhost"));
        assert!(!none.allows("null"));

        let prod = AllowedOrigins::app(false, "http://localhost:5173");
        assert!(prod.allows("tauri://localhost"));
        assert!(prod.allows("http://tauri.localhost"));
        assert!(prod.allows("HTTP://TAURI.LOCALHOST"));
        assert!(!prod.allows("https://tauri.localhost"));
        assert!(!prod.allows("http://localhost:5173"));
        assert!(!prod.allows("http://tauri.localhost:8100"));
        assert!(!prod.allows("tauri://localhost/"));
        assert!(!prod.allows("https://example.com"));
        assert!(!prod.allows("null"));

        let dev = AllowedOrigins::app(true, "http://localhost:5173");
        assert!(dev.allows("http://localhost:5173"));
        assert!(!dev.allows("http://localhost:5183"));
    }

    #[test]
    fn allowed_hosts_cover_ip_short_name_and_ts_net() {
        for ok in [
            "100.83.29.24:8100",
            "100.83.29.24",
            "127.0.0.1:8100",
            "[::1]:8100",
            "[fd7a:115c:a1e0::837:d01d]:8100",
            "[fd7a:115c:a1e0::837:d01d]",
            "localhost",
            "localhost:8100",
            "localhost.",
            "cucum-ubu24",
            "cucum-ubu24:8100",
            "cucum-ubu24.tail695e9a.ts.net",
            "cucum-ubu24.tail695e9a.ts.net:8100",
            "cucum-ubu24.tail695e9a.ts.net:8445",
            "cucum-ubu24.tail695e9a.ts.net.",
            "CUCUM-UBU24.TAIL695E9A.TS.NET",
        ] {
            assert!(is_allowed_host(ok), "expected allowed: {ok}");
        }
        for bad in [
            "",
            "evil.example",
            "evil.example:8100",
            "100.83.29.24.nip.io:8100",
            "evil.ts.net.attacker.com:8100",
            "ts.net",
            "evil..ts.net",
            "cucum-ubu24..",
            "127.0.0.1@evil.com",
            "127.0.0.1:0",
            "127.0.0.1:abc",
            "[::1]:8100:8100",
            "[::1",
            "-bad",
            "bad-",
            "cucum-ubu24.local:8100",
        ] {
            assert!(!is_allowed_host(bad), "expected rejected: {bad}");
        }
    }

    #[test]
    fn duplicate_and_invalid_origin_headers_are_rejected() {
        let allowed = AllowedOrigins::app(false, "http://localhost:5173");
        let mut h = HeaderMap::new();
        assert!(check_origin(&h, &allowed).is_ok());

        h.insert(header::ORIGIN, HeaderValue::from_static("tauri://localhost"));
        assert!(check_origin(&h, &allowed).is_ok());

        h.append(header::ORIGIN, HeaderValue::from_static("tauri://localhost"));
        assert!(check_origin(&h, &allowed).is_err());

        let mut bad = HeaderMap::new();
        bad.insert(header::ORIGIN, HeaderValue::from_static("null"));
        assert!(check_origin(&bad, &allowed).is_err());
    }

    #[test]
    fn origin_check_mode_parses_valid_and_rejects_unknown_values() {
        assert_eq!(OriginCheckMode::parse(""), Ok(OriginCheckMode::Enforce));
        assert_eq!(OriginCheckMode::parse("  "), Ok(OriginCheckMode::Enforce));
        assert_eq!(
            OriginCheckMode::parse("enforce"),
            Ok(OriginCheckMode::Enforce)
        );
        assert_eq!(
            OriginCheckMode::parse("ENFORCE"),
            Ok(OriginCheckMode::Enforce)
        );
        assert_eq!(OriginCheckMode::parse("log"), Ok(OriginCheckMode::Log));
        assert_eq!(OriginCheckMode::parse(" LOG "), Ok(OriginCheckMode::Log));
        assert_eq!(OriginCheckMode::parse("off"), Err("off"));
    }

    #[test]
    fn seen_rate_limits_same_pair_and_separates_reasons_and_values() {
        let seen = Seen::new(LOG_EVERY, 10);
        let t0 = Instant::now();
        assert_eq!(
            seen.decide("origin", "https://evil.example", t0),
            LogDecision::Log
        );
        assert_eq!(
            seen.decide("origin", "https://evil.example", t0 + Duration::from_secs(59)),
            LogDecision::Suppress
        );
        assert_eq!(
            seen.decide("host", "https://evil.example", t0 + Duration::from_secs(10)),
            LogDecision::Log
        );
        assert_eq!(
            seen.decide("origin", "https://other.example", t0 + Duration::from_secs(10)),
            LogDecision::Log
        );
        assert_eq!(
            seen.decide("origin", "https://evil.example", t0 + LOG_EVERY),
            LogDecision::Log
        );
    }

    #[test]
    fn seen_bounds_memory_and_recovers_after_window() {
        let seen = Seen::new(LOG_EVERY, 3);
        let t0 = Instant::now();
        assert_eq!(seen.decide("origin", "a", t0), LogDecision::Log);
        assert_eq!(seen.decide("origin", "b", t0), LogDecision::Log);
        assert_eq!(seen.decide("origin", "c", t0), LogDecision::Log);
        assert_eq!(seen.inner.lock().unwrap().last.len(), 3);

        // Beyond capacity: emit overflow once per window and do not grow the map
        assert_eq!(seen.decide("origin", "d", t0), LogDecision::Overflow);
        assert_eq!(seen.decide("origin", "e", t0), LogDecision::Suppress);
        assert_eq!(
            seen.decide("origin", "f", t0 + Duration::from_secs(30)),
            LogDecision::Suppress
        );
        assert_eq!(seen.inner.lock().unwrap().last.len(), 3);

        // Existing entries are still suppressed within the window
        assert_eq!(
            seen.decide("origin", "a", t0 + Duration::from_secs(30)),
            LogDecision::Suppress
        );

        // After the window expires, old entries are pruned and new ones are logged again
        assert_eq!(seen.decide("origin", "d", t0 + LOG_EVERY), LogDecision::Log);
        assert_eq!(seen.inner.lock().unwrap().last.len(), 1);
    }

    #[test]
    fn log_sanitization_strips_controls_query_and_truncates() {
        let dirty = "https://evil.example\r\n\x07\x1b[31m";
        assert_eq!(clean_for_log(dirty), "https://evil.example[31m");

        let long = "あ".repeat(200);
        assert_eq!(clean_for_log(&long).chars().count(), MAX_LOG_CHARS);

        let uri: Uri = "/api/me?dev_user=alice&token=secret#frag".parse().unwrap();
        assert_eq!(path_for_log(&uri), "/api/me");

        let mut h = HeaderMap::new();
        assert_eq!(header_for_log(&h, header::ORIGIN), "-");
        h.insert(header::ORIGIN, HeaderValue::from_static("tauri://localhost"));
        h.append(header::ORIGIN, HeaderValue::from_static("https://evil.example"));
        assert_eq!(
            header_for_log(&h, header::ORIGIN),
            "tauri://localhost (duplicate)"
        );
    }
}
