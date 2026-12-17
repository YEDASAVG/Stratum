//! Request guard for `stratum serve` (lite.md section 6.7).
//!
//! In this order:
//!
//! 1. `/health` skips every check below.
//! 2. Host check against DNS rebinding: 403. With `STRATUM_ALLOWED_HOSTS`
//!    set, only those names plus `localhost` and IP addresses are served.
//!    Without it, only names a rebinding site cannot use are served: IP
//!    addresses, `localhost`, single-label names (`tower`, `unraid`) and
//!    local suffixes (`.local`, `.lan`, `.home`, `.home.arpa`, `.internal`,
//!    `.localdomain`, `.localhost`).
//! 3. Cross-site guard: a request whose `Sec-Fetch-Site` is not
//!    `same-origin` or `none` and that carries no `X-API-Key` gets 403. A
//!    plain top-level page load (GET, `Sec-Fetch-Mode: navigate`,
//!    `Sec-Fetch-Dest: document`) outside `/api` is let through, so a link to
//!    Stratum from another page (a home lab start page) still opens it.
//! 4. Only when `LOGAI_API_KEY` is set: `X-API-Key` or HTTP Basic auth with
//!    any user name and the key as password, compared in constant time. The
//!    right key always passes. Missing credentials give 401 with
//!    `WWW-Authenticate: Basic`, so the browser asks once. Wrong credentials
//!    give 401 and are counted per client address (IPv6 by /64); after 10
//!    within a minute, wrong credentials from that address get 429 for a
//!    minute. A shared address (reverse proxy) or the shared overflow counter
//!    can therefore never lock out a client that has the key.
//!
//! Static files sit behind the same guard, so the browser prompt appears as
//! soon as the page opens.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};
use base64::Engine;
use logai_api::middleware::api_key_matches;
use logai_api::models::ApiError;

/// Wrong credentials from one address before it is blocked.
pub const MAX_FAILURES: u32 = 10;
/// Window in which failures are counted, and how long a block lasts.
pub const FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// Most addresses tracked at once. Past that, new ones share one counter.
pub const MAX_TRACKED_IPS: usize = 10_000;
/// Keys shorter than this get a startup warning.
pub const MIN_KEY_LEN: usize = 16;
/// Refused host names are logged once each, for at most this many names.
pub const MAX_LOGGED_HOSTS: usize = 64;

/// The value of the `WWW-Authenticate` header on a 401.
pub const BASIC_CHALLENGE: &str = r#"Basic realm="Stratum", charset="UTF-8""#;

/// Name suffixes that only resolve inside a home network (or not at all on
/// the public internet), so a DNS rebinding site cannot use them.
pub const LOCAL_SUFFIXES: &[&str] = &[
    ".local",
    ".lan",
    ".home",
    ".home.arpa",
    ".internal",
    ".localdomain",
    ".localhost",
];

const API_KEY_HEADER: &str = "x-api-key";

/// Everything the guard needs; shared by all requests.
pub struct Guard {
    api_key: Option<String>,
    allowed_hosts: Vec<String>,
    limiter: Mutex<FailureLimiter>,
    logged_hosts: Mutex<HashSet<String>>,
}

/// What the auth step decided for one request.
#[derive(Debug, PartialEq, Eq)]
pub enum AuthDecision {
    /// Go on (no key configured, or the right key).
    Pass,
    /// 401 with this message and a Basic challenge.
    Unauthorized(&'static str),
    /// 429: wrong credentials while the address is blocked.
    TooManyFailures(Duration),
}

impl Guard {
    /// `allowed_hosts` empty means the built-in local-name rule. An empty
    /// key means no auth.
    pub fn new(api_key: Option<String>, allowed_hosts: Vec<String>) -> Self {
        Self {
            api_key: api_key.filter(|k| !k.is_empty()),
            allowed_hosts,
            limiter: Mutex::new(FailureLimiter::default()),
            logged_hosts: Mutex::new(HashSet::new()),
        }
    }

    pub fn auth_enabled(&self) -> bool {
        self.api_key.is_some()
    }

    /// True when a key is set but shorter than [`MIN_KEY_LEN`] characters.
    pub fn key_is_short(&self) -> bool {
        self.api_key
            .as_deref()
            .is_some_and(|k| k.chars().count() < MIN_KEY_LEN)
    }

    fn limiter(&self) -> std::sync::MutexGuard<'_, FailureLimiter> {
        self.limiter.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// True when the request's host may be served.
    pub fn host_allowed(&self, host: Option<&str>) -> bool {
        host_allowed(&self.allowed_hosts, host)
    }

    /// Logs a refused host name the first time it is seen. True when it
    /// was logged now.
    fn note_refused_host(&self, host: &str) -> bool {
        let (name, _) = parse_host(host);
        let mut seen = self.logged_hosts.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() >= MAX_LOGGED_HOSTS || !seen.insert(name.clone()) {
            return false;
        }
        let name: String = name.chars().take(100).collect();
        if seen.len() == MAX_LOGGED_HOSTS {
            tracing::warn!(host = %name, "Refused a request for a host name that is not allowed; add it to STRATUM_ALLOWED_HOSTS if you use it (further refused names are not logged)");
        } else {
            tracing::warn!(host = %name, "Refused a request for a host name that is not allowed; add it to STRATUM_ALLOWED_HOSTS if you use it");
        }
        true
    }

    /// True when a key is set and the request carries it. A DNS rebinding
    /// page cannot know the key, so such a request skips the host rule
    /// (remote collectors and scripts may use any name, such as a
    /// Tailscale or reverse proxy name).
    pub fn has_valid_key(&self, headers: &HeaderMap) -> bool {
        self.api_key
            .as_deref()
            .is_some_and(|key| check_credentials(headers, key) == Credentials::Valid)
    }

    /// The auth step: credentials first, so the right key always passes,
    /// even from an address that is blocked for wrong ones.
    pub fn authorize(&self, headers: &HeaderMap, ip: IpAddr, now: Instant) -> AuthDecision {
        let Some(key) = self.api_key.as_deref() else {
            return AuthDecision::Pass;
        };
        match check_credentials(headers, key) {
            Credentials::Valid => AuthDecision::Pass,
            Credentials::Missing => AuthDecision::Unauthorized("authentication required"),
            Credentials::Invalid => {
                let mut limiter = self.limiter();
                if let Some(wait) = limiter.blocked_for(ip, now) {
                    return AuthDecision::TooManyFailures(wait);
                }
                if limiter.record_failure(ip, now) {
                    tracing::warn!(%ip, "Too many wrong API keys; wrong keys from this address get 429 for a minute");
                }
                AuthDecision::Unauthorized("invalid credentials")
            }
        }
    }
}

/// What the request carried.
#[derive(Debug, PartialEq, Eq)]
enum Credentials {
    Valid,
    Missing,
    Invalid,
}

fn check_credentials(headers: &HeaderMap, key: &str) -> Credentials {
    let mut offered = false;
    if let Some(v) = headers.get(API_KEY_HEADER) {
        offered = true;
        if v.to_str().is_ok_and(|v| api_key_matches(v, key)) {
            return Credentials::Valid;
        }
    }
    if let Some(password) = basic_password(headers) {
        offered = true;
        if api_key_matches(&password, key) {
            return Credentials::Valid;
        }
    }
    if offered {
        Credentials::Invalid
    } else {
        Credentials::Missing
    }
}

/// The password of an `Authorization: Basic` header. Any user name is
/// accepted. A Basic header that cannot be decoded gives an empty password
/// (counted as wrong credentials). Other schemes give `None`.
fn basic_password(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, rest) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(rest.trim())
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();
    Some(
        decoded
            .split_once(':')
            .map(|(_, p)| p.to_string())
            .unwrap_or_default(),
    )
}

/// The `Host` header, or the authority of an HTTP/2 request.
fn request_host(req: &Request) -> Option<String> {
    req.headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.as_str().to_string()))
}

/// Splits `host:port` or `[v6]:port` into the host name and the full form,
/// both lower case, like the dashboard proxy does. Something that is not a
/// host with an optional numeric port is kept whole as its own name.
fn parse_host(raw: &str) -> (String, String) {
    let full = raw.trim().to_ascii_lowercase();
    let (name, rest) = if full.starts_with('[') {
        match full.find(']') {
            Some(end) => full.split_at(end + 1),
            None => (full.as_str(), ""),
        }
    } else {
        match full.find(':') {
            Some(i) => full.split_at(i),
            None => (full.as_str(), ""),
        }
    };
    let port_ok = rest.is_empty()
        || (rest.len() > 1
            && rest.starts_with(':')
            && rest[1..].bytes().all(|b| b.is_ascii_digit()));
    if port_ok {
        (name.to_string(), full.clone())
    } else {
        (full.clone(), full)
    }
}

/// True for an IPv4 address or a bracketed IPv6 address.
fn is_ip_literal(name: &str) -> bool {
    if let Some(inner) = name.strip_prefix('[').and_then(|n| n.strip_suffix(']')) {
        return inner.parse::<Ipv6Addr>().is_ok();
    }
    name.parse::<Ipv4Addr>().is_ok()
}

/// True for `localhost` and its subdomains.
fn is_localhost(name: &str) -> bool {
    let name = name.strip_suffix('.').unwrap_or(name);
    name == "localhost" || name.ends_with(".localhost")
}

/// True for host names a DNS rebinding site cannot use: IP addresses,
/// `localhost`, single-label names and the [`LOCAL_SUFFIXES`].
pub fn is_local_name(name: &str) -> bool {
    if is_ip_literal(name) || is_localhost(name) {
        return true;
    }
    let name = name.strip_suffix('.').unwrap_or(name);
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return false;
    }
    !name.contains('.') || LOCAL_SUFFIXES.iter().any(|s| name.ends_with(s))
}

/// The host rule. [`is_local_name`] names always pass. A list adds more
/// names: an entry with a port must match host and port, one without a port
/// matches the host on any port.
/// A request without any host is allowed only without a list (no browser
/// sends one, so it cannot be a rebinding attack).
pub fn host_allowed(list: &[String], host: Option<&str>) -> bool {
    let Some(host) = host else {
        return list.is_empty();
    };
    let (name, full) = parse_host(host);
    // A malformed port leaves the colon in `name`, which no rule accepts.
    if is_local_name(&name) {
        return true;
    }
    list.iter().any(|entry| {
        let (wanted_name, wanted_full) = parse_host(entry);
        if wanted_full != wanted_name {
            wanted_full == full
        } else {
            wanted_name == name
        }
    })
}

/// True for a request another site made the browser send (`Sec-Fetch-Site`
/// `cross-site` or `same-site`), except a top-level page load outside `/api`.
fn is_cross_site(req: &Request) -> bool {
    let headers = req.headers();
    let site = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_ascii_lowercase());
    let Some(site) = site else {
        // Not a browser, or an old one: nothing to judge by.
        return false;
    };
    if site == "same-origin" || site == "none" {
        return false;
    }
    let navigation = matches!(*req.method(), Method::GET | Method::HEAD)
        && header_is(headers, "sec-fetch-mode", "navigate")
        && header_is(headers, "sec-fetch-dest", "document")
        && !is_api_path(req.uri().path());
    !navigation
}

fn header_is(headers: &HeaderMap, name: &str, want: &str) -> bool {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(want))
}

pub(crate) fn is_api_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}

fn client_ip(req: &Request) -> IpAddr {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

/// The address failures are counted under: IPv4 as is (also when mapped
/// into IPv6), IPv6 by its /64 network, since one home or one cloud host
/// usually gets a whole /64.
pub fn limiter_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
    }
}

fn json_error(status: StatusCode, message: &str) -> Response {
    ApiError::new(status, message).into_response()
}

fn unauthorized(message: &str) -> Response {
    let mut response = json_error(StatusCode::UNAUTHORIZED, message);
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static(BASIC_CHALLENGE),
    );
    response
}

/// Plain words for a refused host name.
pub const HOST_REFUSED: &str = "This host name is not allowed. If you open Stratum with this name, add it to STRATUM_ALLOWED_HOSTS (comma separated) and restart Stratum.";

fn host_refused(path: &str) -> Response {
    if is_api_path(path) {
        return json_error(StatusCode::FORBIDDEN, HOST_REFUSED);
    }
    let page = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Stratum</title></head>\
<body style=\"font-family:sans-serif;margin:3em\"><h1>Stratum</h1><p>{HOST_REFUSED}</p>\
<p>This protects Stratum against DNS rebinding: a web page on another site cannot reach it \
through a name of its own.</p></body></html>"
    );
    (StatusCode::FORBIDDEN, Html(page)).into_response()
}

/// The axum middleware. Use with `axum::middleware::from_fn_with_state`.
pub async fn guard(State(guard): State<Arc<Guard>>, req: Request, next: Next) -> Response {
    if req.uri().path() == "/health" {
        return next.run(req).await;
    }

    let host = request_host(&req);
    if !guard.host_allowed(host.as_deref()) && !guard.has_valid_key(req.headers()) {
        if let Some(h) = host.as_deref() {
            guard.note_refused_host(h);
        }
        return host_refused(req.uri().path());
    }

    if !req.headers().contains_key(API_KEY_HEADER) && is_cross_site(&req) {
        return json_error(StatusCode::FORBIDDEN, "cross-site request refused");
    }

    match guard.authorize(req.headers(), limiter_key(client_ip(&req)), Instant::now()) {
        AuthDecision::Pass => next.run(req).await,
        AuthDecision::Unauthorized(message) => unauthorized(message),
        AuthDecision::TooManyFailures(wait) => {
            let mut response = json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "too many wrong API keys, try again in a minute",
            );
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from(wait.as_secs().max(1)),
            );
            response
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct FailureEntry {
    window_start: Instant,
    failures: u32,
    blocked_until: Option<Instant>,
}

/// Counts wrong credentials per address, in memory, for at most
/// [`MAX_TRACKED_IPS`] addresses. Callers pass [`limiter_key`] addresses.
#[derive(Debug, Default)]
struct FailureLimiter {
    entries: HashMap<IpAddr, FailureEntry>,
}

/// When the table is full, new addresses are counted together under this
/// one, so the table stays bounded and failures are never ignored.
const OVERFLOW_BUCKET: IpAddr = IpAddr::V4(Ipv4Addr::BROADCAST);

impl FailureLimiter {
    fn key_for(&self, ip: IpAddr) -> IpAddr {
        if self.entries.contains_key(&ip) || self.entries.len() < MAX_TRACKED_IPS {
            ip
        } else {
            OVERFLOW_BUCKET
        }
    }

    /// How much longer wrong credentials from `ip` get 429, if they do.
    fn blocked_for(&self, ip: IpAddr, now: Instant) -> Option<Duration> {
        let until = self.entries.get(&self.key_for(ip))?.blocked_until?;
        (until > now).then(|| until - now)
    }

    /// Counts one failure. True when this failure started a block.
    fn record_failure(&mut self, ip: IpAddr, now: Instant) -> bool {
        if !self.entries.contains_key(&ip) && self.entries.len() >= MAX_TRACKED_IPS {
            self.prune(now);
        }
        let key = self.key_for(ip);
        let entry = self.entries.entry(key).or_insert(FailureEntry {
            window_start: now,
            failures: 0,
            blocked_until: None,
        });
        if entry.blocked_until.is_some_and(|u| u <= now)
            || now.duration_since(entry.window_start) >= FAILURE_WINDOW
        {
            *entry = FailureEntry {
                window_start: now,
                failures: 0,
                blocked_until: None,
            };
        }
        entry.failures += 1;
        if entry.failures >= MAX_FAILURES && entry.blocked_until.is_none() {
            entry.blocked_until = Some(now + FAILURE_WINDOW);
            return true;
        }
        false
    }

    /// Forgets entries that neither block nor count any more.
    fn prune(&mut self, now: Instant) {
        self.entries.retain(|_, e| match e.blocked_until {
            Some(until) => until > now,
            None => now.duration_since(e.window_start) < FAILURE_WINDOW,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn host_list_entries_follow_the_dashboard_proxy_rules() {
        let list = hosts(&["stratum.lan", "logs.example.com:8443", "[::1]"]);
        assert!(host_allowed(&list, Some("stratum.lan")));
        assert!(host_allowed(&list, Some("STRATUM.lan:8080")));
        assert!(host_allowed(&list, Some("logs.example.com:8443")));
        assert!(!host_allowed(&list, Some("logs.example.com:8444")));
        assert!(!host_allowed(&list, Some("logs.example.com")));
        assert!(host_allowed(&list, Some("[::1]:3000")));
        assert!(!host_allowed(&list, Some("evil.example")));
        assert!(!host_allowed(&list, Some("stratum.lan.evil.example")));
        assert!(!host_allowed(&list, Some("stratum.lan:abc")));
        assert!(!host_allowed(&list, None));
    }

    #[test]
    fn with_a_list_localhost_and_ip_addresses_still_pass() {
        let list = hosts(&["stratum.example.com"]);
        for host in [
            "localhost",
            "localhost:3000",
            "LOCALHOST.",
            "127.0.0.1",
            "10.0.0.5:3001",
            "[::1]",
            "[fe80::1]:3000",
        ] {
            assert!(host_allowed(&list, Some(host)), "{host}");
        }
        // The local-name rule still applies next to the list.
        for host in ["tower", "nas.lan", "unraid.local", "my_box"] {
            assert!(host_allowed(&list, Some(host)), "{host}");
        }
        for host in ["evil.example", "127.0.0.1:abc", "tower.tail1234.ts.net"] {
            assert!(!host_allowed(&list, Some(host)), "{host}");
        }
    }

    #[test]
    fn without_a_list_only_names_a_rebinding_site_cannot_use_pass() {
        for host in [
            "127.0.0.1",
            "192.168.1.20:3000",
            "[::1]:3000",
            "[2001:db8::5]",
            "localhost",
            "localhost:3000",
            "app.localhost",
            "tower",
            "Unraid:3000",
            "tower.",
            "nas.local",
            "stratum.lan:3000",
            "box.home",
            "box.home.arpa",
            "db.internal",
            "pi.localdomain",
            "my_box",
            "nas_01.lan",
        ] {
            assert!(host_allowed(&[], Some(host)), "{host}");
        }
        for host in [
            "evil.example",
            "evil.example:3000",
            "rebind.attacker.com",
            "lan.evil.example",
            "evil.example.",
            "127.0.0.1.nip.io",
            "tower:abc",
            "[::1",
            "::1",
            "",
            "bad name",
            "tower.tail1234.ts.net",
        ] {
            assert!(!host_allowed(&[], Some(host)), "{host}");
        }
        // No Host header at all: not a browser, so not a rebinding attack.
        assert!(host_allowed(&[], None));
    }

    #[test]
    fn refused_host_names_are_logged_once_each_and_bounded() {
        let g = Guard::new(None, Vec::new());
        assert!(g.note_refused_host("evil.example:3000"));
        assert!(!g.note_refused_host("EVIL.example"));
        for i in 0..(MAX_LOGGED_HOSTS * 2) {
            g.note_refused_host(&format!("n{i}.evil.example"));
        }
        assert_eq!(g.logged_hosts.lock().unwrap().len(), MAX_LOGGED_HOSTS);
        assert!(!g.note_refused_host("another.evil.example"));
    }

    #[test]
    fn short_keys_are_flagged() {
        assert!(!Guard::new(None, Vec::new()).key_is_short());
        assert!(Guard::new(Some("short".into()), Vec::new()).key_is_short());
        assert!(!Guard::new(Some("x".repeat(MIN_KEY_LEN)), Vec::new()).key_is_short());
    }

    #[test]
    fn basic_password_ignores_the_user_name() {
        let mut h = HeaderMap::new();
        let enc = base64::engine::general_purpose::STANDARD.encode("anyone:s3cret:x");
        h.insert(
            header::AUTHORIZATION,
            format!("Basic {enc}").parse().unwrap(),
        );
        assert_eq!(basic_password(&h).as_deref(), Some("s3cret:x"));
        assert_eq!(check_credentials(&h, "s3cret:x"), Credentials::Valid);
        assert_eq!(check_credentials(&h, "other"), Credentials::Invalid);

        h.insert(header::AUTHORIZATION, "Bearer s3cret".parse().unwrap());
        assert_eq!(basic_password(&h), None);
        assert_eq!(check_credentials(&h, "s3cret"), Credentials::Missing);

        h.insert(header::AUTHORIZATION, "Basic !!!".parse().unwrap());
        assert_eq!(check_credentials(&h, "s3cret"), Credentials::Invalid);
    }

    #[test]
    fn eleventh_failure_in_a_minute_is_blocked() {
        let mut l = FailureLimiter::default();
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        let t0 = Instant::now();
        for i in 0..9 {
            assert!(!l.record_failure(ip, t0 + Duration::from_secs(i)));
            assert!(l.blocked_for(ip, t0).is_none());
        }
        assert!(l.record_failure(ip, t0 + Duration::from_secs(9)));
        assert!(l.blocked_for(ip, t0 + Duration::from_secs(10)).is_some());
        assert!(
            l.blocked_for(ip, t0 + Duration::from_secs(70)).is_none(),
            "the block lasts a minute"
        );
        let other: IpAddr = "192.0.2.2".parse().unwrap();
        assert!(l.blocked_for(other, t0).is_none());
    }

    #[test]
    fn failures_spread_over_more_than_a_minute_do_not_block() {
        let mut l = FailureLimiter::default();
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        let t0 = Instant::now();
        for i in 0..30 {
            assert!(!l.record_failure(ip, t0 + Duration::from_secs(i * 7)));
        }
    }

    fn with_key(key: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(API_KEY_HEADER, key.parse().unwrap());
        h
    }

    #[test]
    fn the_table_stays_bounded_and_the_right_key_always_passes() {
        let g = Guard::new(Some("right-key-right-key".into()), Vec::new());
        let t0 = Instant::now();
        for i in 0..(MAX_TRACKED_IPS as u32 + 50) {
            let ip = IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + i));
            g.authorize(&with_key("wrong"), ip, t0);
        }
        assert!(g.limiter().entries.len() <= MAX_TRACKED_IPS + 1);
        // The 50 extra addresses share the overflow counter, so a wrong key
        // from a new address now gets 429 ...
        let late = IpAddr::V4(Ipv4Addr::from(0x0b00_0000));
        assert!(matches!(
            g.authorize(&with_key("wrong"), late, t0),
            AuthDecision::TooManyFailures(_)
        ));
        // ... but the right key from that address, or from a blocked one,
        // passes, and no credentials still get the 401 prompt.
        assert_eq!(
            g.authorize(&with_key("right-key-right-key"), late, t0),
            AuthDecision::Pass
        );
        assert_eq!(
            g.authorize(&HeaderMap::new(), late, t0),
            AuthDecision::Unauthorized("authentication required")
        );
    }

    #[test]
    fn a_blocked_address_still_passes_with_the_right_key() {
        let g = Guard::new(Some("right-key-right-key".into()), Vec::new());
        let proxy: IpAddr = "172.18.0.2".parse().unwrap();
        let t0 = Instant::now();
        for _ in 0..MAX_FAILURES {
            assert_eq!(
                g.authorize(&with_key("guess"), proxy, t0),
                AuthDecision::Unauthorized("invalid credentials")
            );
        }
        assert!(matches!(
            g.authorize(&with_key("guess"), proxy, t0),
            AuthDecision::TooManyFailures(_)
        ));
        assert_eq!(
            g.authorize(&with_key("right-key-right-key"), proxy, t0),
            AuthDecision::Pass
        );
        // Without a key configured everything passes.
        let open = Guard::new(None, Vec::new());
        assert_eq!(
            open.authorize(&with_key("anything"), proxy, t0),
            AuthDecision::Pass
        );
    }

    #[test]
    fn ipv6_addresses_are_counted_by_their_64_network() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:ffff:1:2:3".parse().unwrap();
        let other: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(limiter_key(a), limiter_key(b));
        assert_ne!(limiter_key(a), limiter_key(other));
        let mapped: IpAddr = "::ffff:192.0.2.7".parse().unwrap();
        assert_eq!(limiter_key(mapped), "192.0.2.7".parse::<IpAddr>().unwrap());
        let v4: IpAddr = "192.0.2.7".parse().unwrap();
        assert_eq!(limiter_key(v4), v4);

        // Rotating through one /64 does not escape the count.
        let g = Guard::new(Some("right-key-right-key".into()), Vec::new());
        let t0 = Instant::now();
        for i in 0..MAX_FAILURES {
            let ip = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, i as u16 + 1));
            g.authorize(&with_key("guess"), limiter_key(ip), t0);
        }
        assert!(matches!(
            g.authorize(&with_key("guess"), limiter_key(b), t0),
            AuthDecision::TooManyFailures(_)
        ));
        assert!(matches!(
            g.authorize(&with_key("guess"), limiter_key(other), t0),
            AuthDecision::Unauthorized(_)
        ));
    }
}
