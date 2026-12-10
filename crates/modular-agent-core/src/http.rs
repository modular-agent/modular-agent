//! HTTP routes that crates add to the host's server.
//!
//! A crate that serves HTTP registers its routes with `inventory::submit!`,
//! the way modules are registered, so a host serves whatever its build links
//! without naming the crates:
//!
//! ```rust,ignore
//! modular_agent_core::inventory::submit! {
//!     modular_agent_core::http::HttpRoutes { build: my_router }
//! }
//! ```
//!
//! [`http_router`] returns the registered routes as one axum Router behind
//! the checks `/mcp` has: the bearer token, and a `Host` header that is
//! loopback or allowed (DNS rebinding protection). The host merges it into
//! the router it serves.
//!
//! A route that keeps a response open (an event stream, a request waiting
//! for a patch) ends it when the token it was built with is cancelled: a
//! graceful shutdown of the host's server otherwise waits for it.

use std::sync::Arc;

use axum::{
    Router,
    extract::Request,
    http::{HeaderMap, StatusCode, Uri, header, uri::Authority},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};

use crate::{CancellationToken, ModularAgent};

/// Routes a crate serves on the host's HTTP server. `build` gets the token
/// the host cancels when its server is going down.
pub struct HttpRoutes {
    pub build: fn(ModularAgent, CancellationToken) -> Router,
}

inventory::collect!(HttpRoutes);

/// Who may call the routes of [`http_router`].
#[derive(Clone, Default)]
pub struct HttpAccess {
    /// Bearer token required on every request. `None` disables
    /// authentication.
    pub token: Option<String>,
    /// Hosts accepted in the `Host` header on top of the loopback ones
    /// (`localhost`, `127.0.0.1`, `::1`): the names clients use to reach a
    /// server listening beyond loopback. Entries are `host` or `host:port`.
    pub allowed_hosts: Vec<String>,
}

const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

/// The routes every linked crate registered, as one Router. Empty when none
/// did. Cancel `shutdown` before shutting the server down gracefully.
pub fn http_router(ma: ModularAgent, access: HttpAccess, shutdown: CancellationToken) -> Router {
    let mut router = Router::new();
    let mut registered = false;
    for routes in inventory::iter::<HttpRoutes> {
        router = router.merge((routes.build)(ma.clone(), shutdown.clone()));
        registered = true;
    }
    // `route_layer` panics on a router that has no routes.
    if !registered {
        return router;
    }

    if let Some(token) = access.token {
        let expected: Arc<str> = token.into();
        router = router.route_layer(middleware::from_fn(move |req: Request, next: Next| {
            let expected = expected.clone();
            async move { require_bearer(expected, req, next).await }
        }));
    }

    let allowed: Arc<[AllowedHost]> = LOOPBACK_HOSTS
        .iter()
        .copied()
        .chain(access.allowed_hosts.iter().map(String::as_str))
        .filter_map(AllowedHost::parse)
        .collect();
    // Added last, so it runs first: a rebound request is refused before its
    // token is looked at.
    router.route_layer(middleware::from_fn(move |req: Request, next: Next| {
        let allowed = allowed.clone();
        async move { require_allowed_host(&allowed, req, next).await }
    }))
}

// --- Bearer authentication ---

/// Constant-time byte comparison: XOR-folds all byte pairs so response
/// timing does not reveal the position of the first mismatch. The length
/// check leaks only the token length.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub(crate) async fn require_bearer(expected: Arc<str>, req: Request, next: Next) -> Response {
    let authorized = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| constant_time_eq(t.as_bytes(), expected.as_bytes()));
    if authorized {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response()
    }
}

// --- Host check ---

struct AllowedHost {
    host: String,
    /// `None` accepts any port.
    port: Option<u16>,
}

impl AllowedHost {
    fn parse(entry: &str) -> Option<Self> {
        let entry = entry.trim();
        if entry.is_empty() {
            return None;
        }
        Some(match Authority::try_from(entry) {
            Ok(authority) => Self {
                host: normalize_host(authority.host()),
                port: authority.port_u16(),
            },
            // A bare IPv6 address such as `::1` is not an authority.
            Err(_) => Self {
                host: normalize_host(entry),
                port: None,
            },
        })
    }

    fn accepts(&self, host: &str, port: Option<u16>) -> bool {
        self.host == host && self.port.is_none_or(|allowed| port == Some(allowed))
    }
}

fn normalize_host(host: &str) -> String {
    host.trim_matches(['[', ']']).to_ascii_lowercase()
}

/// The host a request names. HTTP/2 has no `Host` header: its `:authority`
/// arrives as the URI's.
fn request_host(uri: &Uri, headers: &HeaderMap) -> Option<(String, Option<u16>)> {
    let authority = match headers.get(header::HOST) {
        Some(host) => Authority::try_from(host.to_str().ok()?).ok()?,
        None => uri.authority()?.clone(),
    };
    Some((normalize_host(authority.host()), authority.port_u16()))
}

async fn require_allowed_host(allowed: &[AllowedHost], req: Request, next: Next) -> Response {
    let Some((host, port)) = request_host(req.uri(), req.headers()) else {
        return (StatusCode::BAD_REQUEST, "Bad Request: invalid Host header").into_response();
    };
    if allowed.iter().any(|entry| entry.accepts(&host, port)) {
        next.run(req).await
    } else {
        tracing::warn!(host, "rejected request with disallowed Host header");
        (
            StatusCode::FORBIDDEN,
            "Forbidden: Host header is not allowed",
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_matches_exactly() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret2"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    fn accepted(allowed: &[&str], host: &str) -> bool {
        let allowed: Vec<AllowedHost> = allowed
            .iter()
            .copied()
            .filter_map(AllowedHost::parse)
            .collect();
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, host.parse().unwrap());
        let (host, port) = request_host(&Uri::from_static("/v1/models"), &headers).unwrap();
        allowed.iter().any(|entry| entry.accepts(&host, port))
    }

    #[test]
    fn loopback_hosts_are_accepted_on_any_port() {
        assert!(accepted(&LOOPBACK_HOSTS, "localhost:8765"));
        assert!(accepted(&LOOPBACK_HOSTS, "LOCALHOST"));
        assert!(accepted(&LOOPBACK_HOSTS, "127.0.0.1:8080"));
        assert!(accepted(&LOOPBACK_HOSTS, "[::1]:8080"));
        assert!(!accepted(&LOOPBACK_HOSTS, "example.com"));
        assert!(!accepted(&LOOPBACK_HOSTS, "127.0.0.1.example.com:8080"));
    }

    #[test]
    fn an_entry_with_a_port_accepts_only_that_port() {
        assert!(accepted(&["example.com:8080"], "example.com:8080"));
        assert!(!accepted(&["example.com:8080"], "example.com:9090"));
        assert!(!accepted(&["example.com:8080"], "example.com"));
        assert!(accepted(&["example.com"], "example.com:9090"));
    }

    #[test]
    fn a_request_without_a_host_names_none() {
        assert!(request_host(&Uri::from_static("/v1/models"), &HeaderMap::new()).is_none());
        let uri = Uri::from_static("http://example.com:8080/v1/models");
        assert_eq!(
            request_host(&uri, &HeaderMap::new()),
            Some(("example.com".to_string(), Some(8080)))
        );
    }
}
