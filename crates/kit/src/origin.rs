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

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;

use crate::error::AppError;

/// Packaged Tauri WebView origins (Linux: `tauri://localhost`, Windows and Android:
/// `http://tauri.localhost`). None of the apps enable `useHttpsScheme`.
pub const TAURI_ORIGINS: &[&str] = &["tauri://localhost", "http://tauri.localhost"];

/// The `Origin` values allowed for one app (empty for apps whose UI never calls the server from
/// a WebView).
#[derive(Debug, Clone)]
pub struct AllowedOrigins(Arc<[&'static str]>);

impl AllowedOrigins {
    /// No browser origin is allowed.
    pub fn none() -> Self {
        Self(Arc::from([]))
    }

    /// Tauri's packaged origins, plus `dev_origin` only in dev mode (`PINO_DEV=1`).
    pub fn app(dev: bool, dev_origin: &'static str) -> Self {
        let mut list = TAURI_ORIGINS.to_vec();
        if dev {
            list.push(dev_origin);
        }
        Self(Arc::from(list))
    }

    /// Whether `origin` matches one of the allowed origins (ASCII case-insensitive).
    pub fn allows(&self, origin: &str) -> bool {
        self.0.iter().any(|a| origin.eq_ignore_ascii_case(a))
    }

    /// The allowed origins as `HeaderValue`s for `tower_http::cors::AllowOrigin::list`.
    pub fn header_values(&self) -> Vec<HeaderValue> {
        self.0.iter().copied().map(HeaderValue::from_static).collect()
    }
}

/// Middleware that rejects disallowed `Origin` headers and unexpected `Host` values with `403`.
/// Place it outside `CorsLayer` and auth so disallowed requests never get CORS headers, trigger
/// whois lookups, read request bodies, or upgrade to WebSockets.
pub async fn check(
    State(allowed): State<AllowedOrigins>,
    req: Request,
    next: Next,
) -> Result<Response, AppError> {
    check_host(&req)?;
    check_origin(req.headers(), &allowed)?;
    Ok(next.run(req).await)
}

fn check_origin(headers: &HeaderMap, allowed: &AllowedOrigins) -> Result<(), AppError> {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(raw) = origins.next() else {
        return Ok(());
    };
    if origins.next().is_some() {
        return Err(AppError::forbidden("許可されていないオリジンです"));
    }
    let origin = raw
        .to_str()
        .map_err(|_| AppError::forbidden("許可されていないオリジンです"))?;
    if allowed.allows(origin) {
        Ok(())
    } else {
        Err(AppError::forbidden("許可されていないオリジンです"))
    }
}

fn check_host(req: &Request) -> Result<(), AppError> {
    let mut hosts = req.headers().get_all(header::HOST).iter();
    if let Some(raw) = hosts.next() {
        if hosts.next().is_some() {
            return Err(AppError::forbidden("許可されていないホストです"));
        }
        let value = raw
            .to_str()
            .map_err(|_| AppError::forbidden("許可されていないホストです"))?;
        return if is_allowed_host(value) {
            Ok(())
        } else {
            Err(AppError::forbidden("許可されていないホストです"))
        };
    }
    if let Some(authority) = req.uri().authority() {
        return if is_allowed_host(authority.as_str()) {
            Ok(())
        } else {
            Err(AppError::forbidden("許可されていないホストです"))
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
}
