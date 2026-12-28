//! Same-origin guard for mutating browser requests.
//!
//! The UI has no login or session cookie: its access control is the
//! Controller firewall's admin-CIDR allowlist (ADR-0003 and README
//! "Security"). A browser on an admin network is still reachable by a
//! malicious page, which could submit a cross-site HTML form POST without a
//! preflight. Browsers attach `Origin` to form POSTs (and `Sec-Fetch-Site` /
//! `Referer` as supporting evidence), so refusing any unsafe method whose
//! headers do not prove same-origin stops that cross-site request without
//! adding a session or token stack. Non-browser clients on the admin
//! network send `Origin` or `Referer` explicitly (fail-closed otherwise).
//!
//! The `Host` header is also checked: a matching `Origin` alone can be
//! forged by DNS rebinding (a page under an attacker-controlled name whose
//! DNS points at the Controller) because the browser sends that name in
//! both `Host` and `Origin`. Only IP literals, `localhost`, and the
//! configured `http.allowed_hosts` names are trusted as `Host`.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// Axum middleware: refuse any unsafe method (`POST`, `PUT`, `PATCH`,
/// `DELETE`) whose request headers do not prove it came from this same
/// origin with a trusted `Host`; safe reads (`GET`, `HEAD`, `OPTIONS`) pass
/// through unchanged.
pub(crate) async fn require_same_origin(
    State(allowed_hosts): State<Vec<String>>,
    req: Request,
    next: Next,
) -> Response {
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return next.run(req).await;
    }
    if !same_origin_with(req.headers(), &allowed_hosts) {
        return (
            StatusCode::FORBIDDEN,
            "cross-site request refused: mutating requests must come from this Controller's own pages (a trusted Host and a matching Origin or Referer)",
        )
            .into_response();
    }
    next.run(req).await
}

/// Whether `headers` prove a same-origin request to a trusted Host.
/// Fail-closed: the `Host` must be an IP literal, `localhost`, or in
/// `allowed_hosts`; then a matching `Origin` is authoritative, else
/// `Sec-Fetch-Site: same-origin`, else a matching `Referer`, else false.
pub(crate) fn same_origin_with(headers: &HeaderMap, allowed_hosts: &[String]) -> bool {
    let Some(host) = header_value(headers, "host") else {
        return false;
    };
    let Some((host_name, host_port)) = split_host_port(host) else {
        return false;
    };
    if !host_is_trusted(host_name, allowed_hosts) {
        return false;
    }
    if let Some(origin) = header_value(headers, header::ORIGIN.as_str()) {
        return origin_authority(origin)
            .is_some_and(|a| authority_matches(host_name, host_port, &a));
    }
    if let Some(site) = header_value(headers, "sec-fetch-site") {
        return site.eq_ignore_ascii_case("same-origin");
    }
    if let Some(referer) = header_value(headers, header::REFERER.as_str()) {
        return origin_authority(referer)
            .is_some_and(|a| authority_matches(host_name, host_port, &a));
    }
    false
}

#[cfg(test)]
fn same_origin(headers: &HeaderMap) -> bool {
    same_origin_with(headers, &[])
}

fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Whether a `Host` name (without port or brackets) is trusted: IP
/// literals and `localhost` always, other DNS names only if configured.
fn host_is_trusted(host: &str, allowed_hosts: &[String]) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<std::net::IpAddr>().is_ok()
        || allowed_hosts
            .iter()
            .any(|allowed| allowed.trim().eq_ignore_ascii_case(host))
}

/// Splits a `host[:port]` authority (bracketed IPv6 allowed) into its host
/// and optional port. Anything malformed is rejected.
fn split_host_port(authority: &str) -> Option<(&str, Option<u16>)> {
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
        || authority.chars().any(char::is_whitespace)
    {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        if host.is_empty() {
            return None;
        }
        let port = match after {
            "" => None,
            tail => Some(tail.strip_prefix(':')?.parse().ok()?),
        };
        return Some((host, port));
    }
    if authority.matches(':').count() > 1 {
        return None;
    }
    match authority.split_once(':') {
        None => Some((authority, None)),
        Some((host, port)) => {
            if host.is_empty() {
                return None;
            }
            Some((host, Some(port.parse().ok()?)))
        }
    }
}

/// The authority of an `http(s)://` URL.
struct UrlAuthority<'a> {
    host: &'a str,
    /// The explicit port in the URL, if any.
    port: Option<u16>,
    /// The port implied by the scheme when the URL does not spell one out.
    default_port: u16,
}

impl UrlAuthority<'_> {
    fn effective_port(&self) -> u16 {
        self.port.unwrap_or(self.default_port)
    }
}

/// Matches a `Host` header against a URL authority, normalising default
/// ports: `Host: host:443` matches `https://host`, `Host: host` matches
/// both `http://host` and `https://host` (behind a TLS proxy), but an
/// explicit non-default port must match exactly.
fn authority_matches(host: &str, host_port: Option<u16>, origin: &UrlAuthority<'_>) -> bool {
    if !host.eq_ignore_ascii_case(origin.host) {
        return false;
    }
    match host_port {
        Some(port) => port == origin.effective_port(),
        None => origin.port.is_none() || origin.port == Some(origin.default_port),
    }
}

/// The authority of an `http(s)://` URL, or None for anything else
/// (including the opaque `Origin: null`).
fn origin_authority(url: &str) -> Option<UrlAuthority<'_>> {
    let (scheme, rest) = url.split_once("://")?;
    let default_port = if scheme.eq_ignore_ascii_case("http") {
        80
    } else if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        return None;
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = split_host_port(authority)?;
    Some(UrlAuthority {
        host,
        port,
        default_port,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderName, HeaderValue, Method as M};

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn same_origin_accepts_matching_origin_or_referer_or_same_origin_fetch_site() {
        assert!(same_origin(&headers(&[
            ("host", "10.0.0.1:8080"),
            ("origin", "http://10.0.0.1:8080"),
        ])));
        assert!(same_origin(&headers(&[
            ("host", "10.0.0.1:8080"),
            ("referer", "http://10.0.0.1:8080/probes#silences"),
        ])));
        assert!(same_origin(&headers(&[
            ("host", "10.0.0.1:8080"),
            ("sec-fetch-site", "same-origin"),
        ])));
    }

    #[test]
    fn same_origin_refuses_cross_site_opaque_and_missing_headers() {
        for h in [
            headers(&[("host", "10.0.0.1:8080"), ("origin", "http://evil.example")]),
            headers(&[("host", "10.0.0.1:8080"), ("origin", "null")]),
            headers(&[("host", "10.0.0.1:8080"), ("origin", "http://10.0.0.1:9")]),
            headers(&[("host", "10.0.0.1:8080"), ("sec-fetch-site", "cross-site")]),
            headers(&[("host", "10.0.0.1:8080"), ("sec-fetch-site", "same-site")]),
            headers(&[
                ("host", "10.0.0.1:8080"),
                ("referer", "http://evil.example/x"),
            ]),
            headers(&[("host", "10.0.0.1:8080")]),
            headers(&[("origin", "http://10.0.0.1:8080")]),
        ] {
            assert!(!same_origin(&h), "{h:?}");
        }
    }

    #[test]
    fn same_origin_normalises_default_ports() {
        for h in [
            headers(&[("host", "10.0.0.1:443"), ("origin", "https://10.0.0.1")]),
            headers(&[("host", "10.0.0.1:80"), ("origin", "http://10.0.0.1")]),
            headers(&[("host", "10.0.0.1"), ("origin", "https://10.0.0.1")]),
            headers(&[("host", "10.0.0.1"), ("origin", "http://10.0.0.1:80")]),
            headers(&[
                ("host", "localhost:8080"),
                ("origin", "http://localhost:8080"),
            ]),
            headers(&[("host", "[::1]:8080"), ("origin", "http://[::1]:8080")]),
        ] {
            assert!(same_origin(&h), "{h:?}");
        }
        for h in [
            headers(&[("host", "10.0.0.1"), ("origin", "http://10.0.0.1:8080")]),
            headers(&[("host", "10.0.0.1:8080"), ("origin", "https://10.0.0.1")]),
            headers(&[("host", "10.0.0.1:80"), ("origin", "https://10.0.0.1")]),
        ] {
            assert!(!same_origin(&h), "{h:?}");
        }
    }

    #[test]
    fn same_origin_refuses_untrusted_hosts_until_allowed_in_config() {
        // DNS rebinding: Host and Origin agree, but the host name is attacker-controlled.
        let rebound = headers(&[
            ("host", "evil.example:8080"),
            ("origin", "http://evil.example:8080"),
        ]);
        assert!(!same_origin(&rebound), "{rebound:?}");
        assert!(!same_origin_with(&rebound, &[]));
        assert!(same_origin_with(
            &rebound,
            &[
                "pingmesh.example.net".to_string(),
                "EVIL.example".to_string()
            ]
        ));
        // A configured name is still checked against Origin, not trusted blindly.
        let wrong_origin = headers(&[
            ("host", "pingmesh.example.net"),
            ("origin", "http://evil.example"),
        ]);
        assert!(!same_origin_with(
            &wrong_origin,
            &["pingmesh.example.net".to_string()]
        ));
    }

    #[tokio::test]
    async fn middleware_only_guards_unsafe_methods() {
        use axum::Router;
        use axum::routing::{get, post};
        let app = Router::new()
            .route("/read", get(|| async { "ok" }))
            .route("/write", post(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                Vec::<String>::new(),
                require_same_origin,
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        for (method, path, status) in [(M::GET, "/read", 200), (M::POST, "/write", 403)] {
            let resp = client
                .request(method, format!("{base}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), status);
        }
        let resp = client
            .post(format!("{base}/write"))
            .header("origin", base.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        task.abort();
    }
}
