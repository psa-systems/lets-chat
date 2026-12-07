//! LC-210: SSRF guard for the desktop self-updater's outbound HTTP.
//!
//! The self-updater fetches an operator-configured registry (LC-733: an OCI
//! manifest + the artifact blob) via `ureq`. The operator sets the initial
//! URL deliberately, so the meaningful SSRF risk is **redirects**: a
//! compromised / MITM'd update endpoint (or a DNS/BGP redirect) could send
//! the updater to an internal or attacker-controlled host. The cure is
//! **per-hop validation**, not initial-URL-only.
//!
//! ## Why a manual redirect loop (not ureq's auto-follow)
//!
//! ureq follows redirects internally with a single agent, so an unguarded
//! initial fetch would mean unguarded hops - it can't express "the operator
//! chose the initial URL, but redirect targets must still be public." We set
//! `.redirects(0)` and follow hops ourselves, validating each one. This also
//! makes per-hop validation independent of any literal-IP fast-path in
//! ureq's resolver (we URL-validate every Location before fetching it).
//!
//! ## Two layers, mirroring the server's LC-152 `http_client.rs`
//!
//! 1. **URL-input validation** (`host_resolves_all_public`): resolve the
//!    host and reject if ANY address is non-public. `to_socket_addrs`
//!    returns the IP itself for literal-IP hosts, so this catches the
//!    literal-IP redirect target (`http://10.0.0.1/`) and gives a clean
//!    `NonPublicTarget` error with the offending hop.
//! 2. **`PublicOnlyResolver`** on the guarded agent: filters the resolution
//!    ureq actually connects on to public addresses only, closing the
//!    resolve-then-connect TOCTOU on hostnames.
//!
//! `is_globally_routable` comes from the shared `ip-policy` crate, which
//! `server/src/ssrf.rs` also depends on, so this guard and the server's
//! outbound-HTTP guard can never drift apart again.

use std::net::{IpAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;
use url::Url;

pub use ip_policy::is_globally_routable;

/// Redirect cap, matching `server/src/routes/unfurl.rs::MAX_REDIRECTS`.
pub const MAX_REDIRECTS: usize = 3;

/// Which hop a guard rejection fired on. The killer tests match on this so a
/// redirect rejection is provably the redirect hop, not the initial URL.
#[derive(Debug, PartialEq, Eq)]
pub enum Hop {
    Initial,
    Redirect,
}

/// Errors from the guarded fetch. Specific variants (not a bare string) so
/// tests assert the rejection fired in the FILTER, not via a generic
/// connect-failed (the LC-152 property-not-proxy lesson).
#[derive(Debug)]
pub enum GuardError {
    InvalidUrl(String),
    UnsupportedScheme(String),
    /// Host resolved to a non-public address (or failed to resolve). Carries
    /// the hop so a redirect-to-private is distinguishable from a bad initial.
    NonPublicTarget {
        hop: Hop,
        host: String,
    },
    MissingLocation,
    TooManyRedirects,
    HttpStatus(u16),
    Transport(String),
}

impl std::fmt::Display for GuardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GuardError::InvalidUrl(s) => write!(f, "invalid url: {s}"),
            GuardError::UnsupportedScheme(s) => write!(f, "unsupported url scheme: {s}"),
            GuardError::NonPublicTarget { hop, host } => write!(
                f,
                "{} target {host} resolves to a non-public address; refusing to connect",
                match hop {
                    Hop::Initial => "initial",
                    Hop::Redirect => "redirect",
                }
            ),
            GuardError::MissingLocation => write!(f, "redirect response had no Location header"),
            GuardError::TooManyRedirects => write!(f, "exceeded {MAX_REDIRECTS} redirects"),
            GuardError::HttpStatus(c) => write!(f, "HTTP {c}"),
            GuardError::Transport(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for GuardError {}

/// Injectable IP policy. Production passes `is_globally_routable`; tests inject
/// a policy that allows a fixture's loopback and/or records the IPs it sees.
pub type IpPolicy = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;

/// True iff the URL's host resolves AND every resolved address passes the
/// policy. All-or-nothing (a `[public, private]` answer is the classic
/// DNS-rebinding setup; refusing the whole answer leaves no gap), mirroring
/// the server's `host_resolves_public`.
fn host_resolves_all_public(url: &Url, policy: &IpPolicy) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let Some(port) = url.port_or_known_default() else {
        return false;
    };
    match (host, port).to_socket_addrs() {
        Ok(addrs) => {
            let mut any = false;
            for sa in addrs {
                any = true;
                if !policy(sa.ip()) {
                    return false;
                }
            }
            any
        }
        Err(_) => false,
    }
}

/// LC-1250: a `ureq::Resolver` (ureq 3) that wraps the default resolver and
/// filters its result to policy-passing addresses, erroring if any are
/// non-public. Closes the resolve-then-connect TOCTOU on the guarded agent.
/// ureq 3 replaced the closure-blanket resolver with this trait.
struct PublicOnlyResolver {
    policy: IpPolicy,
    inner: ureq::unversioned::resolver::DefaultResolver,
}

impl std::fmt::Debug for PublicOnlyResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PublicOnlyResolver")
    }
}

impl ureq::unversioned::resolver::Resolver for PublicOnlyResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let addrs = self.inner.resolve(uri, config, timeout)?;
        if addrs.is_empty() || addrs.iter().any(|sa| !(self.policy)(sa.ip())) {
            return Err(ureq::Error::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "resolved to a non-public address",
            )));
        }
        Ok(addrs)
    }
}

// ureq 3: redirects off (we follow + validate each hop manually), with the
// per-fetch timeout baked into the agent config (ureq 3 dropped per-request
// `.timeout()`), and a 3xx returned as Ok rather than erroring at the cap so
// the manual redirect loop can read its Location.
fn agent_config(timeout: Duration) -> ureq::config::Config {
    ureq::Agent::config_builder()
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_global(Some(timeout))
        .build()
}

fn guarded_agent(policy: IpPolicy, timeout: Duration) -> ureq::Agent {
    ureq::Agent::with_parts(
        agent_config(timeout),
        ureq::unversioned::transport::DefaultConnector::default(),
        PublicOnlyResolver {
            policy,
            inner: ureq::unversioned::resolver::DefaultResolver::default(),
        },
    )
}

fn plain_agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::new_with_config(agent_config(timeout))
}

/// Production entry point: fetch `raw_url` with per-hop SSRF validation, a
/// bearer credential and extra request headers (the OCI `Accept` set).
/// `allow_private_initial` exempts ONLY the initial URL from the public-IP
/// filter (the operator's deliberate choice, e.g. a private internal registry
/// mirror); redirect targets are ALWAYS validated.
///
/// LC-733: the bearer is attached ONLY while the chain stays on the initial URL's
/// origin. An OCI registry routinely redirects a blob GET to a storage backend
/// on another host, and replaying the user's registry token there would hand it
/// to whoever the registry pointed at. Non-secret headers keep flowing on every
/// hop. The public-IP filter is untouched: it still validates every hop exactly
/// as before, and this is an additional restriction rather than a replacement.
pub fn guarded_get_with_auth(
    raw_url: &str,
    bearer: Option<&str>,
    headers: &[(&str, &str)],
    allow_private_initial: bool,
    timeout: Duration,
) -> Result<ureq::http::Response<ureq::Body>, GuardError> {
    guarded_fetch_with(
        raw_url,
        bearer,
        headers,
        allow_private_initial,
        timeout,
        Arc::new(is_globally_routable),
    )
}

fn guarded_fetch_with(
    raw_url: &str,
    bearer: Option<&str>,
    headers: &[(&str, &str)],
    allow_private_initial: bool,
    timeout: Duration,
    policy: IpPolicy,
) -> Result<ureq::http::Response<ureq::Body>, GuardError> {
    let mut url = Url::parse(raw_url).map_err(|e| GuardError::InvalidUrl(e.to_string()))?;
    let credential_origin = url.origin();
    let guarded = guarded_agent(policy.clone(), timeout);
    let plain = plain_agent(timeout);

    for hop in 0..=MAX_REDIRECTS {
        // Scheme is always validated (rejects file://, gopher://, etc.).
        if !matches!(url.scheme(), "http" | "https") {
            return Err(GuardError::UnsupportedScheme(url.scheme().to_string()));
        }
        // full_guard = every hop except an opt-out initial URL.
        let full_guard = hop > 0 || !allow_private_initial;
        if full_guard && !host_resolves_all_public(&url, &policy) {
            return Err(GuardError::NonPublicTarget {
                hop: if hop == 0 {
                    Hop::Initial
                } else {
                    Hop::Redirect
                },
                host: url.host_str().unwrap_or("").to_string(),
            });
        }

        let agent = if full_guard { &guarded } else { &plain };
        // ureq 3: the builder is consuming (.header returns Self) and the
        // per-fetch timeout rides the agent config set above.
        let mut request = agent.get(url.as_str());
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        // Same-origin hops only; a cross-origin hop is sent unauthenticated.
        if let Some(token) = bearer {
            if url.origin() == credential_origin {
                request = request.header("Authorization", &format!("Bearer {token}"));
            }
        }
        // ureq 3: 4xx/5xx come back as Err(StatusCode) (http_status_as_error is
        // on by default); every other error is a transport/connect failure.
        let resp = match request.call() {
            Ok(r) => r,
            Err(ureq::Error::StatusCode(code)) => return Err(GuardError::HttpStatus(code)),
            Err(e) => return Err(GuardError::Transport(e.to_string())),
        };

        // max_redirects(0) + max_redirects_will_error(false) returns a 3xx as
        // Ok; follow + validate it manually.
        if (300..400).contains(&resp.status().as_u16()) {
            let loc = resp
                .headers()
                .get("Location")
                .and_then(|v| v.to_str().ok())
                .ok_or(GuardError::MissingLocation)?
                .to_string();
            url = url
                .join(&loc)
                .map_err(|e| GuardError::InvalidUrl(e.to_string()))?;
            continue;
        }
        return Ok(resp);
    }
    Err(GuardError::TooManyRedirects)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    use std::sync::Mutex;

    // Test policy: allow a specific set of loopback addrs (the fixtures),
    // reject everything else non-public, and record every IP it is asked
    // about (for the per-hop-firing assertion).
    fn recording_policy(allowed: Vec<IpAddr>) -> (IpPolicy, Arc<Mutex<Vec<IpAddr>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let policy: IpPolicy = Arc::new(move |ip: IpAddr| {
            seen2.lock().unwrap().push(ip);
            if allowed.contains(&ip) {
                return true;
            }
            is_globally_routable(ip)
        });
        (policy, seen)
    }

    /// Loopback server that answers a scripted sequence of responses and
    /// records the raw request head of each one, so a test can assert which
    /// headers actually went out on which hop. `make_script` receives the
    /// bound addr so a response can point its `Location` back at this server.
    /// Handles both a reused keep-alive connection and a fresh one per
    /// request; the read timeout is what lets it fall back to `accept`.
    fn scripted(
        bind: Ipv4Addr,
        make_script: impl FnOnce(SocketAddr) -> Vec<String>,
    ) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind((bind, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let script = make_script(addr);
        let log = Arc::new(Mutex::new(Vec::new()));
        let log2 = log.clone();
        std::thread::spawn(move || {
            let mut sent = 0;
            while sent < script.len() {
                let Ok((mut sock, _)) = listener.accept() else {
                    return;
                };
                let _ = sock.set_read_timeout(Some(Duration::from_millis(300)));
                while sent < script.len() {
                    let mut buf = [0u8; 4096];
                    let n = match sock.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    log2.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).to_string());
                    let _ = sock.write_all(script[sent].as_bytes());
                    let _ = sock.flush();
                    sent += 1;
                }
            }
        });
        (addr, log)
    }

    fn request_heads(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        log.lock()
            .unwrap()
            .iter()
            .map(|r| r.to_ascii_lowercase())
            .collect()
    }

    /// One-shot loopback server: accepts a single connection, sends `resp`,
    /// closes. Returns the bound addr. `resp` is the full HTTP/1.1 response.
    fn one_shot(bind: Ipv4Addr, resp: &'static str) -> SocketAddr {
        let listener = TcpListener::bind((bind, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            }
        });
        addr
    }

    // Test 1 (classify + literal-IP spike): the filter sees literal-IP
    // netlocs and rejects non-public ones; public IPs pass.
    #[test]
    fn policy_rejects_literal_private_and_metadata_ips() {
        assert!(!is_globally_routable("10.0.0.1".parse().unwrap()));
        assert!(!is_globally_routable("127.0.0.1".parse().unwrap()));
        assert!(!is_globally_routable("169.254.169.254".parse().unwrap())); // cloud metadata
        assert!(!is_globally_routable("100.64.0.1".parse().unwrap())); // CGNAT
        assert!(is_globally_routable("93.184.216.34".parse().unwrap())); // public
                                                                         // A literal-IP URL reaches the public-IP check (to_socket_addrs returns
                                                                         // the IP itself), so it is refused without a custom resolver.
        let policy: IpPolicy = Arc::new(is_globally_routable);
        let url = Url::parse("http://10.0.0.1/").unwrap();
        assert!(!host_resolves_all_public(&url, &policy));
    }

    // Test 2 (302 -> private refused, end-to-end): a redirect to a private IP
    // is rejected by the FILTER at the redirect hop, before any connect to it.
    #[test]
    fn redirect_to_private_ip_is_refused_at_redirect_hop() {
        let fixture = one_shot(
            Ipv4Addr::LOCALHOST,
            "HTTP/1.1 302 Found\r\nLocation: http://10.0.0.1/evil\r\nContent-Length: 0\r\n\r\n",
        );
        let (policy, _) = recording_policy(vec![fixture.ip()]); // allow the fixture only
        let err = guarded_fetch_with(
            &format!("http://{fixture}/"),
            None,
            &[],
            false,
            Duration::from_secs(2),
            policy,
        )
        .expect_err("redirect to 10.0.0.1 must be refused");
        assert!(
            matches!(
                err,
                GuardError::NonPublicTarget {
                    hop: Hop::Redirect,
                    ..
                }
            ),
            "expected NonPublicTarget{{Redirect}}, got {err:?}"
        );
    }

    // Test 3 (per-hop firing): a 2-hop chain validates EACH hop's host, not
    // just the initial one. Distinct loopback IPs so the recorder can prove
    // the redirect target (127.0.0.2) was validated.
    #[test]
    fn each_redirect_hop_is_validated() {
        let b = one_shot(
            Ipv4Addr::new(127, 0, 0, 2),
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi",
        );
        let a = one_shot(
            Ipv4Addr::LOCALHOST,
            // Location points at the second fixture on 127.0.0.2.
            Box::leak(
                format!("HTTP/1.1 302 Found\r\nLocation: http://{b}/\r\nContent-Length: 0\r\n\r\n")
                    .into_boxed_str(),
            ),
        );
        let (policy, seen) = recording_policy(vec![a.ip(), b.ip()]);
        let resp = guarded_fetch_with(
            &format!("http://{a}/"),
            None,
            &[],
            false,
            Duration::from_secs(2),
            policy,
        )
        .expect("2-hop chain to allowed loopbacks should succeed");
        assert_eq!(resp.status(), 200);
        let seen = seen.lock().unwrap();
        assert!(
            seen.contains(&b.ip()),
            "redirect target {} must have been validated; saw {:?}",
            b.ip(),
            seen
        );
    }

    // Structural no-bypass ban (LC-152 shape): every outbound ureq
    // construction in desktop/src/ MUST go through net_guard, except the two
    // allow-listed files. net_guard.rs owns the guarded agents; welcome.rs is
    // the deliberately-unguarded LAN server probe (see its inline rationale).
    //
    // LC-210-GREPBAN-FULLPATH (#285): allow-list entries are full paths
    // RELATIVE TO src/ (forward-slash separated), NOT basenames - mirroring the
    // LC-152/204/206 bans, which chose full paths specifically so a future
    // same-basename file in a subdirectory cannot inherit the exemption (a
    // `src/foo/welcome.rs` is `foo/welcome.rs`, not `welcome.rs`). The walker
    // is recursive for the same reason: a raw ureq added in a future subdir
    // file must be SCANNED, not silently skipped as the old flat read_dir did.
    const BAN_ALLOWED: &[&str] = &["net_guard.rs", "welcome.rs"];
    // LC-1250: the ureq 3 construction entry points (the 2.x builder /
    // request_url / AgentBuilder are gone). Still bans raw agent/request
    // creation anywhere but the two allow-listed files.
    const BANNED: &[&str] = &[
        "ureq::get(",
        "ureq::post(",
        "ureq::put(",
        "ureq::delete(",
        "ureq::request(",
        "ureq::agent(",
        "ureq::Agent::new",
        "ureq::Agent::config_builder",
        "ureq::Agent::with_parts",
    ];

    fn src_root() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
    }

    /// Every `.rs` file under src/, recursively.
    fn src_files() -> Vec<std::path::PathBuf> {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }
        let mut out = Vec::new();
        walk(&src_root(), &mut out);
        out
    }

    /// Path relative to src/, forward-slash separated, so allow-list matching
    /// is stable across platforms and across subdirectories.
    fn rel_to_src(path: &std::path::Path) -> String {
        path.strip_prefix(src_root())
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/")
    }

    #[test]
    fn no_raw_ureq_construction_outside_net_guard() {
        let mut violations = Vec::new();
        for path in src_files() {
            let rel = rel_to_src(&path);
            if BAN_ALLOWED.contains(&rel.as_str()) {
                continue;
            }
            let body = std::fs::read_to_string(&path).unwrap();
            for (n, line) in body.lines().enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                for pat in BANNED {
                    if line.contains(pat) {
                        violations.push(format!("{rel}:{}: {}", n + 1, line.trim()));
                    }
                }
            }
        }
        assert!(
            violations.is_empty(),
            "raw ureq construction outside net_guard - route through \
             net_guard::guarded_get_with_auth:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn ban_allow_list_entries_are_load_bearing() {
        // Each allow-listed file must actually contain a banned token, so a
        // refactor that moves the raw ureq elsewhere fails HERE rather than
        // silently leaving the guard's coverage expanded over the LAN probe.
        // `allowed` is a src-relative path, so `src_root().join(allowed)`
        // resolves a future subdir entry too.
        for allowed in BAN_ALLOWED {
            let path = src_root().join(allowed);
            let body = std::fs::read_to_string(&path)
                .unwrap_or_else(|_| panic!("allow-listed {allowed} not found; update the ban"));
            assert!(
                BANNED.iter().any(|pat| body.contains(pat)),
                "{allowed} is allow-listed but contains no raw ureq construction; \
                 the exemption is dead - remove it from BAN_ALLOWED"
            );
        }
    }

    // Test 4 (partial-bypass security property, refinement 1): with the
    // initial-URL opt-out ON, a PRIVATE initial URL is allowed, but a redirect
    // to a private IP is STILL refused. Kept separate from test 2 because it
    // proves the opt-out exempts only the initial hop, never the chain.
    #[test]
    fn opt_out_allows_private_initial_but_still_guards_redirects() {
        let fixture = one_shot(
            Ipv4Addr::LOCALHOST, // private initial URL, allowed only by the opt-out
            "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data\r\nContent-Length: 0\r\n\r\n",
        );
        // Policy does NOT pre-allow the fixture: the opt-out (not the policy)
        // is what lets the private initial URL through.
        let policy: IpPolicy = Arc::new(is_globally_routable);
        let err = guarded_fetch_with(
            &format!("http://{fixture}/"),
            None,
            &[],
            true, // allow_private_initial
            Duration::from_secs(2),
            policy,
        )
        .expect_err("redirect to metadata IP must be refused even with opt-out");
        assert!(
            matches!(
                err,
                GuardError::NonPublicTarget {
                    hop: Hop::Redirect,
                    ..
                }
            ),
            "opt-out must still guard redirects; got {err:?}"
        );
    }

    // LC-733 test 1: a redirect that stays on the registry's origin keeps the
    // bearer, so the registry can bounce a blob GET around its own host without
    // the fetch losing its credential and 401-ing.
    #[test]
    fn authorization_survives_a_same_origin_redirect() {
        let (addr, log) = scripted(Ipv4Addr::LOCALHOST, |_addr| {
            vec![
                // Relative Location: same scheme, host and port.
                "HTTP/1.1 302 Found\r\nLocation: /v2/blobs/next\r\nContent-Length: 0\r\n\r\n"
                    .to_string(),
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi".to_string(),
            ]
        });
        let (policy, _) = recording_policy(vec![addr.ip()]);
        let resp = guarded_fetch_with(
            &format!("http://{addr}/v2/blobs/first"),
            Some("registry-secret"),
            &[("Accept", "application/vnd.oci.image.manifest.v1+json")],
            false,
            Duration::from_secs(2),
            policy,
        )
        .expect("same-origin redirect should complete");
        assert_eq!(resp.status(), 200);

        let heads = request_heads(&log);
        assert_eq!(heads.len(), 2, "expected two requests, saw {heads:?}");
        for (n, head) in heads.iter().enumerate() {
            assert!(
                head.contains("authorization: bearer registry-secret"),
                "hop {n} lost the bearer on a same-origin redirect: {head}"
            );
            assert!(
                head.contains("accept: application/vnd.oci.image.manifest.v1+json"),
                "hop {n} lost the non-secret headers: {head}"
            );
        }
    }

    // LC-733 test 2 (the killer): an OCI registry redirecting a blob GET to a
    // storage backend on ANOTHER origin must NOT be handed the user's registry
    // token. Asserts the absence of the header on the cross-origin hop, and its
    // presence on the initial hop, so a fetch that never authenticated at all
    // cannot pass this test.
    #[test]
    fn authorization_is_stripped_on_a_cross_origin_redirect() {
        // Storage backend on a different loopback host = a different origin.
        let (backend, backend_log) = scripted(Ipv4Addr::new(127, 0, 0, 2), |_addr| {
            vec!["HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi".to_string()]
        });
        let (registry, registry_log) = scripted(Ipv4Addr::LOCALHOST, move |_addr| {
            vec![format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{backend}/blob\r\nContent-Length: 0\r\n\r\n"
            )]
        });
        let (policy, _) = recording_policy(vec![registry.ip(), backend.ip()]);
        let resp = guarded_fetch_with(
            &format!("http://{registry}/v2/lets-chat/blobs/sha256:abc"),
            Some("registry-secret"),
            &[("Accept", "application/octet-stream")],
            false,
            Duration::from_secs(2),
            policy,
        )
        .expect("cross-origin redirect should still complete, just unauthenticated");
        assert_eq!(resp.status(), 200);

        let registry_heads = request_heads(&registry_log);
        assert_eq!(registry_heads.len(), 1);
        assert!(
            registry_heads[0].contains("authorization: bearer registry-secret"),
            "the initial registry hop must be authenticated: {}",
            registry_heads[0]
        );

        let backend_heads = request_heads(&backend_log);
        assert_eq!(backend_heads.len(), 1);
        assert!(
            !backend_heads[0].contains("authorization"),
            "the bearer leaked to a cross-origin redirect target: {}",
            backend_heads[0]
        );
        assert!(
            backend_heads[0].contains("accept: application/octet-stream"),
            "non-secret headers should still follow the redirect: {}",
            backend_heads[0]
        );
    }
}
