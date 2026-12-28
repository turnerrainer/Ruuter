use crate::config::AppConfig;
use crate::{Result, RuuterError};
use async_trait::async_trait;
use futures::StreamExt;
use once_cell::sync::OnceCell;
use reqwest::{Client, Method};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub mod uds;
pub mod uds_pool;

use uds_pool::UdsPool;

/// h2ck.me v1 T-3 — outcome of `HttpClient::check_ssrf`. When the URL
/// passed validation but required a DNS lookup, the picked
/// address(es) come back so the caller can pin the outbound reqwest
/// client to those exact IPs via `reqwest::ClientBuilder::resolve`.
/// This closes the DNS-rebinding TOCTOU: an attacker-controlled
/// resolver that returns a public IP for the SSRF check and a
/// private IP for the subsequent reqwest connect cannot flip the
/// answer because reqwest is bound to the pre-approved addr.
/// When no lookup was needed (IP-literal URL, allowlist opt-in, or
/// `block_private_networks=false`), the caller uses the shared
/// `HttpClient::client` unchanged.
#[derive(Debug, Clone)]
pub(crate) enum SsrfResolution {
    /// No DNS pinning needed — either the URL host is an IP literal,
    /// the SSRF block wasn't active, or an allowlist approved the
    /// request explicitly.
    NoPinning,
    /// URL host resolved and every candidate address passed the
    /// private-network check. The caller must build a fresh reqwest
    /// client with `.resolve(host, addr)` per addr so the connect
    /// uses these pinned addresses.
    Pinned {
        host: String,
        addrs: Vec<SocketAddr>,
    },
}

/// Task 044 — implemented by the framework's DSL router so
/// `HttpClient` can dispatch `http.<verb>` self-calls back through
/// the router in-process instead of over the network. Lives on the
/// `http_client` module (not `router`) to avoid a `router → http_client
/// → router` cyclic dependency at the type level.
///
/// The router-side implementation preserves guards, CSRF, path-param
/// resolution, and the OpenAPI-visible response shape — a self-call
/// is byte-identical to a loopback TCP call, just faster.
#[async_trait]
pub trait SelfCallHandler: Send + Sync {
    async fn execute_by_url(
        &self,
        method: &str,
        url_path: &str,
        query: HashMap<String, Value>,
        headers: HashMap<String, String>,
        body: HashMap<String, Value>,
    ) -> Result<HttpResponse>;
}

/// Task 044 — set of "URLs that are actually us." Compared against
/// each outbound `http.<verb>` URL; a match fires the short-circuit
/// dispatch through the [`SelfCallHandler`].
#[derive(Debug, Default, Clone)]
pub struct SelfOrigins {
    /// TCP endpoints — `(host, port)` pairs. Includes every literal
    /// listener bind plus the well-known localhost/127.0.0.1
    /// synonyms so DSLs that write `http://localhost:8080/…` still
    /// match a listener bound to `0.0.0.0`.
    pub tcp: HashSet<(String, u16)>,
}

impl SelfOrigins {
    /// Build the set from an AppConfig at boot. Registers every
    /// loopback synonym on the configured `port` AND on every
    /// explicit TCP listener from `config.listeners`. UDS listeners
    /// are not represented here (they can't be reached by a
    /// TCP-URL self-call anyway).
    pub fn from_config(config: &AppConfig) -> Self {
        let mut tcp: HashSet<(String, u16)> = HashSet::new();
        let synonyms = ["localhost", "127.0.0.1", "0.0.0.0", "[::1]", "::1"];
        let add_port = |set: &mut HashSet<(String, u16)>, port: u16| {
            for h in synonyms {
                set.insert((h.to_string(), port));
            }
        };
        if config.listeners.is_empty() {
            add_port(&mut tcp, config.port);
        } else {
            for l in &config.listeners {
                if let Some(bind) = &l.bind {
                    if let Some((h, p)) = split_host_port(bind) {
                        tcp.insert((h, p));
                        add_port(&mut tcp, p);
                    }
                }
            }
        }
        Self { tcp }
    }

    /// True when `url` targets one of our own listeners.
    pub fn matches(&self, url: &str) -> bool {
        let Ok(parsed) = url::Url::parse(url) else {
            return false;
        };
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return false;
        }
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let port = match parsed.port() {
            Some(p) => p,
            None => match parsed.scheme() {
                "http" => 80,
                "https" => 443,
                _ => return false,
            },
        };
        self.tcp.contains(&(host.to_string(), port))
    }
}

/// Parse "host:port" (or "[::1]:port"). Used by both SelfOrigins
/// (task 044) and the multi-listener boot code (task 043).
fn split_host_port(s: &str) -> Option<(String, u16)> {
    if let Some(stripped) = s.strip_prefix('[') {
        // IPv6 form
        let end = stripped.find(']')?;
        let host = &stripped[..end];
        let rest = &stripped[end + 1..];
        let port = rest.strip_prefix(':')?.parse::<u16>().ok()?;
        Some((format!("[{}]", host), port))
    } else {
        let (h, p) = s.rsplit_once(':')?;
        Some((h.to_string(), p.parse::<u16>().ok()?))
    }
}

#[derive(Clone)]
pub struct HttpClient {
    client: Client,
    pub default_timeout: Duration,
    /// Upper bound on the size of an upstream response body. Requests
    /// exceeding this are aborted mid-read and the caller sees an error
    /// instead of an OOM. `None` = unbounded (matches Java behavior).
    response_size_limit: Option<usize>,
    /// Whitelist of upstream response statuses. Empty = accept everything.
    status_allow_list: Vec<u16>,
    /// Outbound-call posture. If `disabled`, every request errors immediately.
    /// If `allowed_urls` is non-empty, the URL must match one of the prefixes.
    /// If `allowed_ips` is non-empty, the URL's host must be a bare IP in the
    /// list (host-name resolution is deliberately not performed — that would
    /// need DNS-rebinding protection to be safe).
    outbound_disabled: bool,
    allowed_url_prefixes: Vec<String>,
    allowed_ip_hosts: Vec<String>,
    /// h2ck.me N4 — reject TCP outbounds targeting loopback,
    /// link-local, unspecified, or RFC-1918 / ULA ranges. Applied
    /// AFTER the allowlist checks so an operator who explicitly puts
    /// a private IP in `allowed_ips` / `allowed_urls` opts back in
    /// for that host. Doesn't apply to self-call short-circuits or
    /// UDS transports.
    block_private_networks: bool,
    /// Task 043 — host → UDS socket path aliases. When an outbound
    /// URL's host matches a key here, the request goes over the
    /// mapped Unix socket instead of TCP. Shared via `Arc` so clones
    /// don't duplicate the map.
    unix_socket_map: Arc<HashMap<String, PathBuf>>,
    /// Task 050 — pooled UDS client. Every unique socket path gets
    /// its own hyper-util `Client` with keep-alive pooling; requests
    /// to that socket reuse warm connections instead of doing a
    /// fresh handshake per request (the v1 UDS behaviour that made
    /// pooled TCP loopback beat UDS in the v0.6.0 A/B bench).
    uds_pool: UdsPool,
    /// Task 044 — set of hosts+ports that are actually our own
    /// listener. When a target URL matches, the request short-
    /// circuits into the router in-process.
    self_origins: Arc<SelfOrigins>,
    /// Task 044 — router handle. Filled AFTER the router is built
    /// (via `set_self_call_handler`), so the http_client → router →
    /// http_client cycle never actually exists at construction time.
    /// `OnceCell` inside `Arc` so every clone of this client sees
    /// the same one-shot slot.
    router_handle: Arc<OnceCell<Arc<dyn SelfCallHandler>>>,
}

impl HttpClient {
    pub fn new(config: &AppConfig) -> Self {
        let default_timeout = Duration::from_millis(config.http_request_timeout);
        let client = Client::builder()
            .timeout(default_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        Self {
            client,
            default_timeout,
            response_size_limit: config.http_response_size_limit,
            status_allow_list: config.http_codes_allow_list.clone(),
            outbound_disabled: config.internal_requests.disabled,
            allowed_url_prefixes: config.internal_requests.allowed_urls.clone(),
            allowed_ip_hosts: config.internal_requests.allowed_ips.clone(),
            block_private_networks: config.internal_requests.block_private_networks,
            unix_socket_map: Arc::new(config.unix_socket_map.clone()),
            uds_pool: UdsPool::with_version(
                std::time::Duration::from_secs(30),
                32,
                config.uds_http_version.into(),
            ),
            self_origins: Arc::new(SelfOrigins::from_config(config)),
            router_handle: Arc::new(OnceCell::new()),
        }
    }

    /// Test-only builder: replaces the UDS alias map. Returns a fresh
    /// client rather than mutating in place because the field is
    /// `Arc`-shared with existing clones.
    pub fn with_unix_socket_map(mut self, map: HashMap<String, PathBuf>) -> Self {
        self.unix_socket_map = Arc::new(map);
        self
    }

    /// Test-only builder: set the outbound response-body cap. Every
    /// transport (TCP, UDS, pooled UDS) honours this cap; see
    /// h2ck.me v1 T-1 (default) and T-2 (UDS mid-stream enforcement).
    pub fn with_response_size_limit(mut self, limit: Option<usize>) -> Self {
        self.response_size_limit = limit;
        self
    }

    /// Task 044 — one-shot wiring: register the router as the
    /// SelfCallHandler this client will dispatch to when an outbound
    /// URL matches a self-origin. Called from `main.rs` after the
    /// router is constructed. Returns `Err` (silently, via log) if
    /// called twice — first-write-wins semantics via OnceCell.
    pub fn set_self_call_handler(&self, handler: Arc<dyn SelfCallHandler>) {
        if self.router_handle.set(handler).is_err() {
            tracing::warn!("HttpClient::set_self_call_handler called twice — ignoring second");
        }
    }

    /// Test-only builder: install a bare SelfOrigins for the client.
    /// Used by self-call tests that don't want to spin up a full
    /// AppConfig just to configure a listener.
    pub fn with_self_origins(mut self, origins: SelfOrigins) -> Self {
        self.self_origins = Arc::new(origins);
        self
    }

    /// Bare constructor for tests / callers that don't want to build a full
    /// AppConfig just to spin up an HttpClient.
    pub fn with_timeout_ms(default_timeout_ms: u64) -> Self {
        let default_timeout = Duration::from_millis(default_timeout_ms);
        let client = Client::builder()
            .timeout(default_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        Self {
            client,
            default_timeout,
            response_size_limit: None,
            status_allow_list: Vec::new(),
            outbound_disabled: false,
            allowed_url_prefixes: Vec::new(),
            allowed_ip_hosts: Vec::new(),
            // Test-only bare client keeps the pre-v0.7 permissive
            // default so the many existing tests that use
            // `with_timeout_ms` and hit loopback fixtures continue to
            // work. Production clients built via `HttpClient::new` pull
            // this flag from `AppConfig` and default to true.
            block_private_networks: false,
            unix_socket_map: Arc::new(HashMap::new()),
            uds_pool: UdsPool::default(),
            self_origins: Arc::new(SelfOrigins::default()),
            router_handle: Arc::new(OnceCell::new()),
        }
    }

    /// Diagnostic accessor — exposes the shared UDS pool so tests
    /// can inspect its state (e.g. "did the same client get reused").
    pub fn uds_pool(&self) -> &UdsPool {
        &self.uds_pool
    }

    /// Issue #134 — pass-through proxy routes reuse the same SSRF
    /// posture as the `http.*` step (allowlists, private-network
    /// block, DNS-rebinding close). Exposed `pub(crate)` so
    /// `router::proxy` can call it without going through
    /// `request_with_ct` (which assumes JSON-oriented body handling).
    pub(crate) async fn check_ssrf(&self, url: &str) -> Result<SsrfResolution> {
        if self.outbound_disabled {
            return Err(RuuterError::HttpRequest(
                "outbound HTTP is disabled by internal_requests.disabled".into(),
            ));
        }
        if !self.allowed_url_prefixes.is_empty() {
            let parsed = url::Url::parse(url).map_err(|e| {
                RuuterError::HttpRequest(format!(
                    "url not in internal_requests.allowed_urls (unparseable '{}'): {}",
                    url, e
                ))
            })?;
            let req_origin = url_origin(&parsed).ok_or_else(|| {
                RuuterError::HttpRequest(format!(
                    "url not in internal_requests.allowed_urls (no origin): {}",
                    url
                ))
            })?;
            let ok = self
                .allowed_url_prefixes
                .iter()
                .any(|entry| allow_entry_matches(entry, &req_origin, &parsed));
            if !ok {
                return Err(RuuterError::HttpRequest(format!(
                    "url not in internal_requests.allowed_urls: {}",
                    url
                )));
            }
        }
        if !self.allowed_ip_hosts.is_empty() {
            let parsed = url::Url::parse(url)
                .map_err(|e| RuuterError::HttpRequest(format!("invalid url '{}': {}", url, e)))?;
            let host = parsed
                .host_str()
                .ok_or_else(|| RuuterError::HttpRequest(format!("url has no host: {}", url)))?;
            if !self.allowed_ip_hosts.iter().any(|ip| ip == host) {
                return Err(RuuterError::HttpRequest(format!(
                    "url host '{}' not in internal_requests.allowed_ips",
                    host
                )));
            }
        }
        // h2ck.me N4 / F2 / v1 T-3 — reject targets in loopback /
        // link-local / private ranges when no explicit allowlist has
        // already approved them. An operator who intentionally allows
        // a private target via `allowed_ips` or `allowed_urls` opts
        // out of this check for that host — the allowlist branches
        // above return early on hit, so we only reach here for a
        // permissive config (both allowlists empty), which is
        // exactly the cloud-metadata SSRF exposure documented in
        // N4/F2.
        //
        // F2 extension over N4: hostnames MUST also be checked. The
        // original N4 fix only parsed the URL host as an `IpAddr`,
        // so `http://localhost/`, `http://metadata.google.internal/`,
        // and any attacker-controlled DNS name slipped past. We
        // resolve the host via `tokio::net::lookup_host` and check
        // every returned address against `is_private_or_local`. A
        // single private hit rejects the request.
        //
        // v1 T-3 (DNS-rebinding close): the resolved addresses are
        // now returned as `SsrfResolution::Pinned` so the caller
        // can build a per-request reqwest client with
        // `.resolve(host, addr)` for each addr. Pre-fix, reqwest
        // performed a FRESH resolve at connect time — an attacker
        // controlling the DNS record could flip the answer between
        // check and connect (`public → check pass → connect fires
        // → private`). Post-fix, reqwest is bound to the exact IP
        // that passed the check; a fresh DNS answer at connect time
        // cannot flip it.
        if self.block_private_networks
            && self.allowed_url_prefixes.is_empty()
            && self.allowed_ip_hosts.is_empty()
        {
            let parsed = url::Url::parse(url)
                .map_err(|e| RuuterError::HttpRequest(format!("invalid url '{}': {}", url, e)))?;
            let host = parsed
                .host_str()
                .ok_or_else(|| RuuterError::HttpRequest(format!("url has no host: {}", url)))?;
            let port = parsed.port_or_known_default().unwrap_or(0);
            if let Ok(ip) = host.parse::<IpAddr>() {
                if is_private_or_local(ip) {
                    return Err(RuuterError::HttpRequest(format!(
                        "outbound to private / link-local target '{}' blocked \
                         (set internal_requests.block_private_networks=false or \
                         add the host to internal_requests.allowed_ips to opt in)",
                        host
                    )));
                }
                // IP-literal URL — no DNS to pin.
                return Ok(SsrfResolution::NoPinning);
            }
            // Hostname — resolve and check every candidate address.
            // A single private hit rejects the whole request; that
            // matches the operator's mental model of the flag
            // ("nothing that resolves to a private range"). ALL
            // returned addrs are pinned so multi-A-record hosts
            // still function under failover.
            let lookup_target = format!("{}:{}", host, port);
            let mut collected: Vec<SocketAddr> = Vec::new();
            let addrs = tokio::net::lookup_host(lookup_target.as_str())
                .await
                .map_err(|e| {
                    RuuterError::HttpRequest(format!("dns lookup for '{}' failed: {}", host, e))
                })?;
            for a in addrs {
                if is_private_or_local(a.ip()) {
                    return Err(RuuterError::HttpRequest(format!(
                        "outbound to '{}' blocked: DNS resolved to private / link-local {} \
                         (set internal_requests.block_private_networks=false or \
                         add the host to internal_requests.allowed_ips to opt in)",
                        host,
                        a.ip()
                    )));
                }
                collected.push(a);
            }
            if collected.is_empty() {
                // Shouldn't happen — lookup_host returning zero addrs
                // is unusual, but if it does, reject rather than fall
                // through to an unpinned connect.
                return Err(RuuterError::HttpRequest(format!(
                    "outbound to '{}' blocked: DNS returned no addresses",
                    host
                )));
            }
            return Ok(SsrfResolution::Pinned {
                host: host.to_string(),
                addrs: collected,
            });
        }
        Ok(SsrfResolution::NoPinning)
    }

    /// h2ck.me T-34 — allowlist gate for the two transports that
    /// short-circuit around the main `check_ssrf` path: the explicit
    /// `unix://` scheme and the `host_alias_map` host-rewrite. Both
    /// end up at a UDS without going through the operator's
    /// `allowed_urls` list, which is the single source of truth for
    /// "what outbound reach is permitted". Pre-fix, an attacker who
    /// could control the URL string (via a DSL whose `url:` field was
    /// a bare `${…}`) could reach any socket on disk regardless of
    /// the allowlist.
    ///
    /// **Policy**: if the operator has not configured any
    /// `allowed_url_prefixes` entries, this is a no-op (back-compat).
    /// Once they HAVE set entries, every outbound URL — regardless of
    /// scheme — must match at least one. For `unix://` URLs the
    /// allowlist entry is a literal prefix match on the URL string
    /// (e.g. an operator who wants to permit a specific UDS writes
    /// `allowed_urls: ["unix:///run/resql.sock"]` — `unix://` URLs
    /// going elsewhere are rejected). `http://`/`https://` URLs are
    /// matched via the structured `allow_entry_matches` logic the
    /// main `check_ssrf` path uses so a path-scoped alias entry
    /// (e.g. `http://trusted-alias/v1/`) keeps working.
    fn enforce_allowlist_for_non_http(&self, url: &str) -> Result<()> {
        if self.allowed_url_prefixes.is_empty() {
            return Ok(());
        }
        // For a parseable http / https URL, delegate to the same
        // allow_entry_matches logic check_ssrf uses so alias URLs
        // are matched structurally. For unix:// (and anything else
        // url::Url::parse can handle), fall back to a literal prefix
        // match — the one type-safe primitive available for a URL
        // shape without an origin.
        if let Ok(parsed) = url::Url::parse(url) {
            if let Some(req_origin) = url_origin(&parsed) {
                let ok = self
                    .allowed_url_prefixes
                    .iter()
                    .any(|entry| allow_entry_matches(entry, &req_origin, &parsed));
                if !ok {
                    return Err(RuuterError::HttpRequest(format!(
                        "url not in internal_requests.allowed_urls: {}",
                        url
                    )));
                }
                return Ok(());
            }
        }
        for entry in &self.allowed_url_prefixes {
            if url.starts_with(entry) {
                return Ok(());
            }
        }
        Err(RuuterError::HttpRequest(format!(
            "url not in internal_requests.allowed_urls: {}",
            url
        )))
    }

    /// h2ck.me v1 T-3 — pick the reqwest client to use for this
    /// request. When `check_ssrf` returned `Pinned`, build a fresh
    /// per-request client with every resolved address wired via
    /// `.resolve()`, so reqwest connects only to those addresses and
    /// cannot flip to a fresh (attacker-controlled) DNS answer at
    /// connect time. Falls back to the shared pooled client in the
    /// no-pinning case (IP-literal URL, allowlist opt-in, or
    /// block_private_networks disabled).
    fn build_pinned_client(
        &self,
        resolution: &SsrfResolution,
        per_request_timeout: Duration,
    ) -> Result<Client> {
        match resolution {
            SsrfResolution::NoPinning => Ok(self.client.clone()),
            SsrfResolution::Pinned { host, addrs } => {
                let mut builder = Client::builder()
                    .timeout(per_request_timeout)
                    .redirect(reqwest::redirect::Policy::none());
                for addr in addrs {
                    builder = builder.resolve(host, *addr);
                }
                builder.build().map_err(|e| {
                    RuuterError::HttpRequest(format!(
                        "failed to build DNS-pinned client for '{}': {}",
                        host, e
                    ))
                })
            }
        }
    }

    pub async fn request(
        &self,
        method: Method,
        url: &str,
        body: Option<&Value>,
        query: Option<&HashMap<String, Value>>,
        headers: Option<&HashMap<String, Value>>,
        timeout: Option<Duration>,
    ) -> Result<HttpResponse> {
        self.request_with_ct(method, url, body, query, headers, timeout, None)
            .await
    }

    /// Audit finding 11 (outbound half) — request variant that
    /// honours a DSL-supplied `content_type:` on the HttpStep.
    /// `None` = JSON (current default). Recognised values (Java-parity):
    ///   `plaintext`  → text/plain body: `body["text"]` or first
    ///                  string value in the map, else the whole map
    ///                  stringified.
    ///   `formdata`   → application/x-www-form-urlencoded when no
    ///                  key starts with `file:`; otherwise
    ///                  multipart/form-data with the `file:<field>:<name>`
    ///                  entries turned into file parts (matches
    ///                  Java's HttpHelper).
    ///   `json_override` → JSON body, but the response
    ///                     `Content-Type` is forced to
    ///                     `application/json` (matches Java's
    ///                     filter chain).
    ///   `dynamicBody` → send `body["dynamicBody"]` verbatim as
    ///                   JSON (raw value, not wrapped in an object).
    ///   anything else → JSON (default).
    #[allow(clippy::too_many_arguments)]
    pub async fn request_with_ct(
        &self,
        method: Method,
        url: &str,
        body: Option<&Value>,
        query: Option<&HashMap<String, Value>>,
        headers: Option<&HashMap<String, Value>>,
        timeout: Option<Duration>,
        content_type: Option<&str>,
    ) -> Result<HttpResponse> {
        // h2ck.me v1 T-14 — `RUUTER_OFFLINE=true` short-circuits
        // every outbound before check_ssrf / dial / UDS. Same stub
        // shape as issue #89's transport-error path so DSL authors
        // can pin their `check_*` switches (`${result.response.status
        // == 0}` or `${result.response.error == 'offline'}`) once and
        // have them fire in offline mode too. `main.rs` emits a boot
        // WARN when the env is set so ops know the process is in
        // offline mode.
        if ruuter_offline_env_active() {
            return Ok(offline_stub_response());
        }

        // Test-only URL rewriting (see `rewrite_url_for_tests`). Applied
        // BEFORE SSRF checks so tests can point at a local mock without
        // punching a hole in the allowlist.
        let rewritten = rewrite_url_for_tests(url);
        let url = rewritten.as_deref().unwrap_or(url);

        // Combined dispatch (tasks 043 + 044). Order matters:
        //   1. Self-call short-circuit (task 044) — cheapest for the
        //      common case where a DSL fans out to its own routes;
        //      skips URL re-parsing at the reqwest layer.
        //   2. UDS explicit `unix://` scheme (task 043).
        //   3. UDS host alias map (task 043).
        //   4. Fall through to reqwest over TCP.
        //
        // Self-call check gracefully falls through when the router
        // handle isn't wired (bare `with_timeout_ms` test builds) —
        // matching a self-origin without a handler isn't a failure,
        // just a missed optimisation.
        //
        // v0.7.0 (h2ck.me S3 fix): the self-call short-circuit and
        // UDS transports now honour `internal_requests.disabled`.
        // The operator's mental model — "disabled means no HTTP
        // steps" — must hold for every transport, not just the TCP
        // path. Self-calls never leave the process but they DO run
        // sibling DSLs with side effects (state writes, ws_send,
        // template invocations); if the operator has walled the DSL
        // off from all outbound HTTP, that intent is defeated by
        // letting the self-call fire. Fail closed instead.
        if self.outbound_disabled {
            return Err(RuuterError::HttpRequest(
                "outbound HTTP is disabled by internal_requests.disabled".into(),
            ));
        }
        if self.self_origins.matches(url) {
            if let Some(handler) = self.router_handle.get() {
                return self
                    .self_call_dispatch(handler.as_ref(), method, url, body, query, headers)
                    .await;
            }
        }
        // h2ck.me T-34 — pre-fix, both UDS short-circuits ran BEFORE
        // `check_ssrf`, so an attacker-controlled URL (e.g. a DSL
        // `url: "${incoming.body.target}"` pattern) could submit
        // `unix:///var/run/sensitive.sock` and bypass the operator's
        // `allowed_urls` allowlist entirely. Same gap for a
        // `http://<alias>` URL that matches an entry in
        // `host_alias_map` — the alias routed to a UDS without ever
        // consulting `allowed_urls`.
        //
        // Fix: when an operator HAS set `allowed_url_prefixes`, every
        // outbound URL — including `unix://` and alias-rewritten URLs
        // — must match one of the entries. Backward-compat: an
        // operator with no allowlist (empty `allowed_url_prefixes`)
        // keeps the old permissive behaviour for the UDS paths. The
        // `allowed_urls` entry shape for `unix://` is a literal
        // prefix match on the URL string (e.g.
        // `unix:///run/resql.sock`); that mirrors how operators
        // already write `http://host/path/` entries.
        if url.starts_with("unix://") {
            self.enforce_allowlist_for_non_http(url)?;
            return self
                .uds_request_from_unix_url(url, method, body, query, headers, timeout)
                .await;
        }
        if let Some(sock_path) = self.host_alias_lookup(url) {
            self.enforce_allowlist_for_non_http(url)?;
            return self
                .uds_request_from_alias(&sock_path, url, method, body, query, headers, timeout)
                .await;
        }

        // h2ck.me v1 T-3 — perform the SSRF check first and pick the
        // reqwest client accordingly. `SsrfResolution::Pinned` builds
        // a fresh per-request client with `.resolve()` wired to the
        // exact IP(s) that passed the check; the actual connect can
        // no longer flip to a fresh (attacker-controlled) DNS answer.
        let ssrf = self.check_ssrf(url).await?;
        let per_request_timeout = timeout.unwrap_or(self.default_timeout);
        let effective_client = self.build_pinned_client(&ssrf, per_request_timeout)?;

        let mut request = effective_client
            .request(method, url)
            .timeout(per_request_timeout);

        if let Some(q) = query {
            for (k, v) in q {
                // Issue #57 — a `null`/`undefined` query value drops
                // the parameter, matching the header path and JS
                // spec (no `?foo=null` on the wire for a missing
                // binding — the caller wanted "no value").
                if matches!(v, Value::Null) {
                    continue;
                }
                let s = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                request = request.query(&[(k.as_str(), s)]);
            }
        }

        if let Some(h) = headers {
            for (k, v) in h {
                // Issue #57 — drop null-valued headers instead of
                // emitting `X-Foo: null`; HTTP has no null-valued
                // header and template composition often produces
                // `${maybe_absent}` bindings.
                if matches!(v, Value::Null) {
                    continue;
                }
                let s = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                request = request.header(k.as_str(), s);
            }
        }

        // Audit finding 11 — outbound content_type dispatch.
        let force_json_response = matches!(content_type, Some("json_override"));
        if let Some(b) = body {
            match content_type {
                Some("plaintext") => {
                    // Serialize body to a plain string. If the body is
                    // an object with a `text` key or a `plaintext` key
                    // (Java convention), send that string; else
                    // stringify the whole value.
                    //
                    // Issue #63 — `Value::Null` used to hit the
                    // fallback `serde_json::to_string(Value::Null)`
                    // which returns the literal string `"null"`. Sent
                    // on the wire as text/plain, that surfaced on the
                    // receiving service as the four bytes n-u-l-l.
                    // Now: null → empty body, matching JS spec and
                    // HTTP realities (null is "absent", not the word
                    // "null" as a payload).
                    let text = if let Value::Object(map) = b {
                        map.get("text")
                            .or_else(|| map.get("plaintext"))
                            .and_then(|v| v.as_str())
                            .map(String::from)
                            .unwrap_or_else(|| serde_json::to_string(b).unwrap_or_default())
                    } else if let Value::String(s) = b {
                        s.clone()
                    } else if matches!(b, Value::Null) {
                        String::new()
                    } else {
                        serde_json::to_string(b).unwrap_or_default()
                    };
                    request = request.header("content-type", "text/plain").body(text);
                }
                Some("formdata") => {
                    let map = match b {
                        Value::Object(m) => m,
                        _ => {
                            return Err(RuuterError::HttpRequest(
                                "content_type: formdata requires body to be an object".into(),
                            ));
                        }
                    };
                    let has_file = map.keys().any(|k| k.starts_with("file:"));
                    if has_file {
                        // multipart/form-data with file: prefix parts.
                        let mut form = reqwest::multipart::Form::new();
                        for (k, v) in map {
                            if let Some(rest) = k.strip_prefix("file:") {
                                // Java shape: file:<fieldname>:<filename>
                                let (fieldname, filename) = match rest.split_once(':') {
                                    Some((f, n)) => (f.to_string(), n.to_string()),
                                    None => (rest.to_string(), rest.to_string()),
                                };
                                let bytes = v
                                    .as_str()
                                    .map(|s| s.as_bytes().to_vec())
                                    .unwrap_or_default();
                                let part =
                                    reqwest::multipart::Part::bytes(bytes).file_name(filename);
                                form = form.part(fieldname, part);
                            } else {
                                let s = v
                                    .as_str()
                                    .map(String::from)
                                    .unwrap_or_else(|| v.to_string());
                                form = form.text(k.clone(), s);
                            }
                        }
                        request = request.multipart(form);
                    } else {
                        // application/x-www-form-urlencoded
                        let form: Vec<(String, String)> = map
                            .iter()
                            .map(|(k, v)| {
                                let s = v
                                    .as_str()
                                    .map(String::from)
                                    .unwrap_or_else(|| v.to_string());
                                (k.clone(), s)
                            })
                            .collect();
                        request = request.form(&form);
                    }
                }
                Some("dynamicBody") => {
                    // Java: bypass the body wrapper — send body["dynamicBody"] raw.
                    let payload = if let Value::Object(map) = b {
                        map.get("dynamicBody").cloned().unwrap_or(Value::Null)
                    } else {
                        b.clone()
                    };
                    request = request.json(&payload);
                }
                _ => {
                    // JSON (default and json_override paths)
                    request = request.json(b);
                }
            }
        }

        // Issue #89 — surface transport-layer failures (DNS, connect
        // refused, TLS handshake, read/write timeout, request-build)
        // as an in-band stub `HttpResponse { status: 0, error:
        // Some(kind) }` instead of raising. Pre-fix, `.send().await?`
        // propagated `reqwest::Error` up as `RuuterError::Http`, which
        // aborted the whole run and produced Ruuter's generic 500
        // response — the DSL author never got a chance to run a
        // `check_*` switch that would have emitted a semantic 502.
        //
        // Post-fix, `HttpStepExecutor` observes `response.error ==
        // Some(kind)`, binds the stub to the DSL's `result:`, and
        // either routes to `error:` (if set) or falls through to
        // `next:` — matching what the DSL author's mental model of
        // "check the response status" already expects.
        //
        // Policy-level rejections (SSRF blocked, method disallowed,
        // URL invalid, host-allowlist denial) still raise via the
        // `RuuterError::HttpRequest` returns above — those are ops
        // config decisions, not upstream availability events, and
        // making them catchable would let a DSL probe the private
        // network.
        let response = match request.send().await {
            Ok(r) => r,
            Err(err) => {
                let kind = classify_transport_error(&err);
                // Issue #89 — surface the FULL cause chain in
                // `body.message`, not just the top-level reqwest
                // Display (which hides the actual OS/DNS/TLS
                // reason inside `.source()`). Matches what
                // `logging::error_chain` does for raised errors,
                // so the DSL author sees the same detail either
                // way.
                //
                // Issue #160 — reqwest's Display embeds the full
                // request URL in every error message (`error sending
                // request for url (...)`). If that URL was built
                // from a `[#CONST]` constant, the resolved value
                // would leak into this WARN. `without_url()` strips
                // the URL from the error AND all nested sources;
                // operators correlate via the per-step INFO line
                // which carries the symbolic form in `url=`.
                let err = err.without_url();
                let full_message = format!("{}{}", err, crate::logging::error_chain(&err));
                tracing::warn!(
                    http.error.kind = %kind,
                    http.error.message = %full_message,
                    "outbound http transport failure — binding stub result"
                );
                return Ok(HttpResponse {
                    status: 0,
                    body: Some(serde_json::json!({
                        "error": kind.clone(),
                        "message": full_message,
                    })),
                    headers: HashMap::new(),
                    error: Some(kind),
                });
            }
        };
        let status = response.status().as_u16();

        // Audit finding 04: the `http_codes_allow_list` check moved
        // out of the transport into the caller (HttpStepExecutor).
        // The transport returns the raw response — the step decides
        // whether to route to its `error:` handler or propagate.
        // Callers that don't want to distinguish just call
        // `is_status_allowed` themselves and error out.

        let mut response_headers: HashMap<String, String> = response
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
            .collect();

        // Audit finding 11 — json_override forces the response
        // content-type header to application/json regardless of what
        // the upstream sent (matches Java's WebClient filter chain).
        if force_json_response {
            response_headers.insert("content-type".to_string(), "application/json".to_string());
        }

        // Enforce response-body cap by streaming and tallying rather than
        // reading the whole body into memory. `Content-Length` is honored
        // upfront when the server sends it — chunked responses fall through
        // to the streaming check.
        if let Some(cap) = self.response_size_limit {
            if let Some(len_str) = response_headers.get("content-length") {
                if let Ok(declared) = len_str.parse::<usize>() {
                    if declared > cap {
                        return Err(RuuterError::HttpRequest(format!(
                            "upstream response body {} bytes exceeds http_response_size_limit {}",
                            declared, cap
                        )));
                    }
                }
            }
        }

        // Issue #89 — a body-read failure (upstream disconnected
        // mid-stream, read timeout during chunked read, etc.) is a
        // transport-flavored event: the DSL author who's branching
        // on `${result.response.status == 0}` expects to catch it,
        // just like a connect-refused. Both stream and non-stream
        // paths below convert `reqwest::Error` to the same stub-
        // response shape produced by the `.send().await` catch
        // above. The `http_response_size_limit` breach path stays a
        // raise — it's a policy decision (upstream tried to send
        // more than the operator allows), not an availability
        // event.
        let bytes = if let Some(cap) = self.response_size_limit {
            let mut stream = response.bytes_stream();
            let mut buf: Vec<u8> = Vec::new();
            loop {
                match stream.next().await {
                    None => break,
                    Some(Err(e)) => {
                        let kind = classify_transport_error(&e);
                        let e = e.without_url();
                        let full_message = format!("{}{}", e, crate::logging::error_chain(&e));
                        tracing::warn!(
                            http.error.kind = %kind,
                            http.error.message = %full_message,
                            "upstream body-read failure — binding stub result"
                        );
                        return Ok(HttpResponse {
                            status: 0,
                            body: Some(serde_json::json!({
                                "error": kind.clone(),
                                "message": full_message,
                            })),
                            headers: HashMap::new(),
                            error: Some(kind),
                        });
                    }
                    Some(Ok(chunk)) => {
                        if buf.len() + chunk.len() > cap {
                            return Err(RuuterError::HttpRequest(format!(
                                "upstream response body exceeded http_response_size_limit {}",
                                cap
                            )));
                        }
                        buf.extend_from_slice(&chunk);
                    }
                }
            }
            buf
        } else {
            match response.bytes().await {
                Ok(b) => b.to_vec(),
                Err(e) => {
                    let kind = classify_transport_error(&e);
                    let e = e.without_url();
                    let full_message = format!("{}{}", e, crate::logging::error_chain(&e));
                    tracing::warn!(
                        http.error.kind = %kind,
                        http.error.message = %full_message,
                        "upstream body-read failure — binding stub result"
                    );
                    return Ok(HttpResponse {
                        status: 0,
                        body: Some(serde_json::json!({
                            "error": kind.clone(),
                            "message": full_message,
                        })),
                        headers: HashMap::new(),
                        error: Some(kind),
                    });
                }
            }
        };

        // Issue #98 — Content-Type-driven decode. See
        // `decode_response_body` for the full matrix; the summary is
        // "parse JSON only when the upstream declared JSON; otherwise
        // pass the raw UTF-8 text through." Preserves #23 (non-JSON
        // upstreams reach the DSL as `Value::String`, not `null`) and
        // #63 (empty body binds as `""`, not `null`).
        let body: Option<Value> = decode_response_body(&bytes, &response_headers);

        Ok(HttpResponse {
            status,
            body,
            headers: response_headers,
            error: None,
        })
    }

    /// If `url` is a TCP-shaped URL (`http://host/...`) whose host
    /// matches a `unix_socket_map` alias, return the socket path.
    /// `None` otherwise — caller should proceed with the TCP path.
    fn host_alias_lookup(&self, url: &str) -> Option<PathBuf> {
        if self.unix_socket_map.is_empty() {
            return None;
        }
        // Parse just enough to extract the host; a full url::Url parse
        // rejects some quirks (missing path) that we want to allow.
        let parsed = url::Url::parse(url).ok()?;
        let host = parsed.host_str()?;
        self.unix_socket_map.get(host).cloned()
    }

    async fn uds_request_from_unix_url(
        &self,
        url: &str,
        method: Method,
        body: Option<&Value>,
        query: Option<&HashMap<String, Value>>,
        headers: Option<&HashMap<String, Value>>,
        timeout: Option<Duration>,
    ) -> Result<HttpResponse> {
        let (socket_path, mut path_and_query) = uds::parse_unix_url(url)?;
        // Append query params if the caller passed any and the URL
        // didn't already have a query string.
        path_and_query = merge_query_params(&path_and_query, query);
        let resp = uds_pool::request_over_unix_pooled(
            &self.uds_pool,
            &socket_path,
            "localhost",
            &path_and_query,
            hyper_method(method),
            body,
            headers,
            timeout.unwrap_or(self.default_timeout),
            self.response_size_limit,
        )
        .await?;
        Ok(resp)
    }

    // Mirrors the underlying `request_over_unix_pooled` shape; folding
    // these into a struct would add plumbing without simplifying the
    // single call site.
    #[allow(clippy::too_many_arguments)]
    async fn uds_request_from_alias(
        &self,
        socket_path: &std::path::Path,
        url: &str,
        method: Method,
        body: Option<&Value>,
        query: Option<&HashMap<String, Value>>,
        headers: Option<&HashMap<String, Value>>,
        timeout: Option<Duration>,
    ) -> Result<HttpResponse> {
        let parsed = url::Url::parse(url).map_err(|e| {
            RuuterError::HttpRequest(format!("invalid aliased url '{}': {}", url, e))
        })?;
        let origin_host = parsed.host_str().unwrap_or("localhost").to_string();
        // Combine URL's own path+query with any extra `query` argument
        let base = if let Some(q) = parsed.query() {
            format!("{}?{}", parsed.path(), q)
        } else {
            parsed.path().to_string()
        };
        let path_and_query = merge_query_params(&base, query);
        let resp = uds_pool::request_over_unix_pooled(
            &self.uds_pool,
            socket_path,
            &origin_host,
            &path_and_query,
            hyper_method(method),
            body,
            headers,
            timeout.unwrap_or(self.default_timeout),
            self.response_size_limit,
        )
        .await?;
        Ok(resp)
    }

    /// Audit finding 04: expose the allow-list decision so callers
    /// can decide whether to route to a step-local `error:` handler
    /// or propagate the failure. Empty allow-list = accept
    /// everything.
    pub fn is_status_allowed(&self, status: u16) -> bool {
        self.status_allow_list.is_empty() || self.status_allow_list.contains(&status)
    }
}

/// Issue #98 — true when a raw HTTP `Content-Type` value declares
/// JSON. Matches `application/json`, any `application/…+json` (e.g.
/// `application/problem+json`, `application/vnd.api+json`), and
/// tolerates a media-type parameter (`; charset=utf-8`, `; q=…`).
/// Case-insensitive on both the type and subtree, per RFC 9110 §8.3.1.
///
/// Missing or unrelated Content-Type (`text/*`, `application/xml`,
/// `application/octet-stream`, `image/*`, empty string, …) returns
/// `false` — the caller will pass the raw bytes through as a string.
pub fn content_type_is_json(ct: &str) -> bool {
    let mime = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime == "application/json" {
        return true;
    }
    if let Some(subtype) = mime.strip_prefix("application/") {
        return subtype.ends_with("+json");
    }
    false
}

/// Issue #98 — decode the upstream response bytes into a
/// DSL-visible `Value` using the response `Content-Type` to decide
/// the shape.
///
/// | Response `Content-Type`           | Result                     |
/// |-----------------------------------|----------------------------|
/// | `application/json` (+ `; …`)      | parsed JSON                |
/// | `application/*+json`              | parsed JSON                |
/// | anything else / missing           | UTF-8 lossy string         |
/// | (any Content-Type) empty bytes    | `Value::String("")` (#63)  |
///
/// When Content-Type declares JSON but the body fails to parse
/// (gateway 502s that lie about Content-Type are a real pattern),
/// emit a WARN naming the parse error and fall back to the raw
/// string. The DSL author can still branch on the payload; the
/// operator sees the mismatch in the log stream.
///
/// UTF-8 fallback is lossy so a binary blob (unlikely under a
/// non-JSON Content-Type but not disallowed) doesn't crash the
/// step — invalid sequences map to U+FFFD.
///
/// Preserves the #23 fix (non-JSON upstream reaches the DSL as
/// `Value::String`, not `null`) and the #63 fix (empty body →
/// `""`, not `null`).
pub fn decode_response_body(bytes: &[u8], headers: &HashMap<String, String>) -> Option<Value> {
    if bytes.is_empty() {
        return Some(Value::String(String::new()));
    }
    let content_type = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    if content_type_is_json(content_type) {
        match serde_json::from_slice::<Value>(bytes) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(
                    http.response.content_type = %content_type,
                    http.response.decode_error = %e,
                    "upstream declared Content-Type: application/json but the body \
                     failed JSON parse — binding raw string so the DSL can still \
                     inspect / forward it"
                );
                Some(Value::String(String::from_utf8_lossy(bytes).into_owned()))
            }
        }
    } else {
        Some(Value::String(String::from_utf8_lossy(bytes).into_owned()))
    }
}

/// Issue #89 — classify a reqwest transport error into a stable
/// short kind that DSL authors can branch on via
/// `${result.response.error == 'timeout'}` etc. Never localised;
/// new kinds may be added over time but existing ones do not change.
///
/// | Kind        | Cause                                              |
/// |-------------|----------------------------------------------------|
/// | `timeout`   | Read/write timeout or reqwest client-level timeout |
/// | `connect`   | TCP connect refused, TLS handshake failed, DNS     |
/// | `request`   | Request-build error (e.g. bad url that slipped     |
/// |             | past pre-flight, malformed headers)                |
/// | `body`      | Failure reading the response body                  |
/// | `decode`    | Response-body decode error                         |
/// | `unknown`   | Anything else reqwest surfaces                     |
///
/// The rich reqwest error is not exposed — the caller-visible view
/// is `{error, message}`, where `message` is `err.to_string()`.
pub(crate) fn classify_transport_error(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        "timeout".to_string()
    } else if err.is_connect() {
        "connect".to_string()
    } else if err.is_request() {
        "request".to_string()
    } else if err.is_body() {
        "body".to_string()
    } else if err.is_decode() {
        "decode".to_string()
    } else {
        "unknown".to_string()
    }
}

/// True when `ip` sits in a range that must never be reachable from
/// an internet-exposed outbound (loopback, link-local, unspecified,
/// RFC-1918 IPv4, ULA IPv6). Used by the default SSRF blocklist to
/// close the cloud-metadata exposure (`169.254.169.254` and friends)
/// even when no allowlist has been configured.
fn is_private_or_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || v4.is_broadcast() {
                return true;
            }
            let [a, b, _, _] = v4.octets();
            match a {
                10 => true,
                172 => (16..=31).contains(&b),
                192 => b == 168,
                // Carrier-grade NAT (RFC 6598); operator-facing
                // outbounds have no legitimate reason to touch it.
                100 => (64..=127).contains(&b),
                _ => false,
            }
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() {
                return true;
            }
            // IPv4-mapped: apply the v4 rules on the wrapped address.
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_private_or_local(IpAddr::V4(mapped));
            }
            let seg = v6.segments()[0];
            // Link-local (fe80::/10).
            if seg & 0xffc0 == 0xfe80 {
                return true;
            }
            // Unique-local (fc00::/7).
            if seg & 0xfe00 == 0xfc00 {
                return true;
            }
            false
        }
    }
}

/// Compute the origin string (`scheme://host:port`) for an already-parsed
/// URL. Returns `None` for schemes we won't match against the SSRF
/// allowlist (anything other than http/https). Ports are always
/// materialised even when the URL omitted the default, so
/// `http://x` and `http://x:80` compare equal.
fn url_origin(u: &url::Url) -> Option<String> {
    let scheme = u.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = u.host_str()?;
    let port = u.port_or_known_default()?;
    Some(format!("{}://{}:{}", scheme, host, port))
}
/// Decide whether an allow-list entry matches a parsed request URL.
///
/// Two accepted forms:
/// 1. **Path-scoped** — entry contains a path (anything after the
///    origin, including a bare trailing slash: `http://api.example/`,
///    `https://api.example/v1/`). Match via string `starts_with`, so
///    an operator can pin the request to a specific path prefix. The
///    origin part of the entry is still normalised to a canonical
///    origin before comparison so `http://api.example` and
///    `http://api.example:80` are treated identically.
/// 2. **Bare origin** — entry is just an origin, no path
///    (`http://api.example.com`, `https://api.example.com:8443`).
///    Match by exact origin equality against the parsed request
///    origin. This is the S2 fix: a bare `http://api.example.com`
///    entry must NOT match `http://api.example.com.evil.tld/...`.
fn allow_entry_matches(entry: &str, req_origin: &str, req_url: &url::Url) -> bool {
    let Ok(entry_url) = url::Url::parse(entry) else {
        return false;
    };
    let Some(entry_origin) = url_origin(&entry_url) else {
        return false;
    };
    // Path-scoped iff the entry text has any path beyond the bare
    // origin. `Url::path()` returns "/" for `http://x`, `http://x/`,
    // and `http://x:80` alike — so we look at the entry text itself
    // to distinguish "no path written" from "path is exactly /".
    //
    // Rule: if the entry, after its `scheme://authority`, has
    // *anything* left (even a single `/`), treat it as path-scoped.
    // A bare `http://host` (no trailing slash, no path) is origin-only.
    let path_written = has_path_component(entry);
    if path_written {
        // Origin must match exactly; then prefix-match on the
        // whole normalised request URL against the whole entry.
        if entry_origin != req_origin {
            return false;
        }
        // Compare origin-plus-path so query/fragment on the request
        // never smuggle a match. Entry's own query/fragment are
        // included in the prefix — operators can pin those too if
        // they want.
        let req_full = format!("{}{}", req_origin, req_url_path_query(req_url));
        let entry_tail = &entry[entry_scheme_authority_len(entry)..];
        let entry_full = format!("{}{}", entry_origin, entry_tail);
        if !req_full.starts_with(&entry_full) {
            return false;
        }
        // h2ck.me N1 — enforce a path-segment boundary at the end of
        // the entry. Without this, an entry of `/v1` matches a request
        // to `/v1anything`, reproducing the S2 substring-confusion bug
        // inside the path segment.
        //
        // h2ck.me F1 — the boundary is closed two ways:
        //   1. the ENTRY itself ends at a URL delimiter (`/`, `?`,
        //      `#`) — the delimiter was consumed by `starts_with`, so
        //      any tail past that point sits in the next segment
        //      already (`.../v1/` + `legit` = `.../v1/legit`, valid).
        //   2. the entry ends mid-segment (`.../v1`) — the char
        //      immediately after the entry in the request URL MUST be
        //      a URL delimiter or end-of-string; otherwise the entry
        //      is a prefix of a longer segment (`.../v1anything`,
        //      invalid).
        let entry_closed_at_boundary =
            matches!(entry_full.chars().last(), Some('/') | Some('?') | Some('#'));
        if entry_closed_at_boundary {
            return true;
        }
        let tail = &req_full[entry_full.len()..];
        // Delimiter set covers path (`/`), path→query (`?`),
        // path→fragment (`#`), and query-parameter split (`&`) — the
        // last matters for entries that pin a query value, e.g.
        // `http://host/v1?tok=X` should admit both itself and
        // `http://host/v1?tok=X&extra=1`.
        tail.is_empty()
            || tail.starts_with('/')
            || tail.starts_with('?')
            || tail.starts_with('#')
            || tail.starts_with('&')
    } else {
        entry_origin == req_origin
    }
}

/// True if `entry` has any characters after `scheme://authority`
/// (i.e. contains a path, query, or fragment).
fn has_path_component(entry: &str) -> bool {
    let after_scheme = match entry.find("://") {
        Some(idx) => &entry[idx + 3..],
        None => return false,
    };
    // Authority ends at the first `/`, `?`, or `#`.
    after_scheme.find(['/', '?', '#']).is_some()
}

/// Length of `scheme://authority` inside `entry`. Anything from this
/// offset onwards is the path/query/fragment tail.
fn entry_scheme_authority_len(entry: &str) -> usize {
    let scheme_end = match entry.find("://") {
        Some(idx) => idx + 3,
        None => return entry.len(),
    };
    let tail = &entry[scheme_end..];
    match tail.find(['/', '?', '#']) {
        Some(off) => scheme_end + off,
        None => entry.len(),
    }
}

/// Path + optional query for a parsed URL, without the fragment.
fn req_url_path_query(u: &url::Url) -> String {
    let mut s = String::from(u.path());
    if let Some(q) = u.query() {
        s.push('?');
        s.push_str(q);
    }
    s
}

fn hyper_method(m: Method) -> http::Method {
    // reqwest::Method and http::Method are the same underlying crate;
    // we're just re-exporting through different names. Since 0.12,
    // reqwest::Method IS http::Method (re-export). Direct pass through.
    m
}

fn merge_query_params(path_and_query: &str, extra: Option<&HashMap<String, Value>>) -> String {
    let Some(q) = extra else {
        return path_and_query.to_string();
    };
    if q.is_empty() {
        return path_and_query.to_string();
    }
    let sep = if path_and_query.contains('?') {
        '&'
    } else {
        '?'
    };
    let parts: Vec<String> = q
        .iter()
        .map(|(k, v)| {
            let s = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            format!("{}={}", urlencoding_encode(k), urlencoding_encode(&s))
        })
        .collect();
    format!("{}{}{}", path_and_query, sep, parts.join("&"))
}

fn urlencoding_encode(s: &str) -> String {
    // Minimal %-encoding for query values: encode reserved chars
    // sufficient for URL query strings. Full encoder isn't required
    // because typical UDS callees are internal and see simple values.
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

impl HttpClient {
    /// Task 044 — invoke the router in-process for a URL whose
    /// origin matches one of our own listeners. Result is packaged
    /// into the same `HttpResponse` shape a network call would
    /// produce so DSL callers can't tell the difference.
    async fn self_call_dispatch(
        &self,
        handler: &dyn SelfCallHandler,
        method: Method,
        url: &str,
        body: Option<&Value>,
        query: Option<&HashMap<String, Value>>,
        headers: Option<&HashMap<String, Value>>,
    ) -> Result<HttpResponse> {
        let parsed = url::Url::parse(url).map_err(|e| {
            RuuterError::HttpRequest(format!("invalid self-call url '{}': {}", url, e))
        })?;
        let path = parsed.path().to_string();

        // Merge URL query params with any explicit `query` argument.
        let mut merged_query: HashMap<String, Value> = HashMap::new();
        for (k, v) in parsed.query_pairs() {
            merged_query.insert(k.to_string(), Value::String(v.to_string()));
        }
        if let Some(q) = query {
            for (k, v) in q {
                merged_query.insert(k.clone(), v.clone());
            }
        }

        // Header map: normalise values to String. Downstream DslRouter
        // takes HashMap<String, String>.
        let mut header_strings: HashMap<String, String> = HashMap::new();
        if let Some(h) = headers {
            for (k, v) in h {
                let s = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                header_strings.insert(k.to_lowercase(), s);
            }
        }

        // Body: HashMap<String, Value>. Non-object bodies wrap
        // under `_body` so DSLs that expect that structure can
        // still access them.
        let body_map: HashMap<String, Value> = match body {
            Some(Value::Object(map)) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            Some(other) => {
                let mut m = HashMap::new();
                m.insert("_body".to_string(), other.clone());
                m
            }
            None => HashMap::new(),
        };

        let resp = handler
            .execute_by_url(
                method.as_str(),
                &path,
                merged_query,
                header_strings,
                body_map,
            )
            .await?;
        // Audit finding 04: allow-list check moved to caller (see
        // `is_status_allowed`). Self-call path returns the raw
        // response like the network path — HttpStepExecutor decides
        // whether to route to `error:` or propagate.
        Ok(resp)
    }
}

/// Test-only URL rewriting. When the env var
/// `RUUTER_HTTP_REWRITE` is set to a comma-separated list of
/// `from=to` pairs, any outbound URL whose origin matches a `from`
/// origin has its origin replaced with the corresponding `to`. Path,
/// query, and headers are preserved.
///
/// Example: `RUUTER_HTTP_REWRITE=https://jsonplaceholder.typicode.com=http://127.0.0.1:9999`
///
/// **h2ck.me v1 T-6 — Cargo-feature gated.** The rewriter is
/// compiled ONLY when `debug_assertions` is on (i.e. debug / test
/// builds) OR the `dev-http-rewrite` Cargo feature is explicitly
/// enabled. Release binaries built without the feature contain no
/// rewriter code at all — an operator who accidentally sets
/// `RUUTER_HTTP_REWRITE` in prod gets no behaviour change (pre-T-6
/// the same setting silently disabled SSRF for the rewritten
/// origin, closed only by a boot WARN as a M2 mitigation).
///
/// Env-var name for [`rewrite_url_for_tests`] and
/// [`rewrite_env_is_active_in_release`].
pub const RUUTER_HTTP_REWRITE_ENV: &str = "RUUTER_HTTP_REWRITE";

/// h2ck.me v1 T-14 — env var that short-circuits every outbound
/// HTTP call into a stub response (matches the #89 transport-error
/// shape). Set to any truthy string (`true`, `1`, `yes`, `on`) to
/// enable. Intended for staging / integration harnesses; ops emits
/// a boot WARN whenever it's set.
pub const RUUTER_OFFLINE_ENV: &str = "RUUTER_OFFLINE";

/// h2ck.me v1 T-14 — true when `RUUTER_OFFLINE` is set to a truthy
/// value. Case-insensitive on `true`, `1`, `yes`, `on`. Empty /
/// unset / falsey → false. Public so `main.rs` can wire the boot
/// WARN using the same predicate the request path uses.
pub fn ruuter_offline_env_active() -> bool {
    let Ok(v) = std::env::var(RUUTER_OFFLINE_ENV) else {
        return false;
    };
    let trimmed = v.trim().to_ascii_lowercase();
    matches!(trimmed.as_str(), "true" | "1" | "yes" | "on")
}

/// h2ck.me v1 T-14 — the stub response every outbound gets in
/// offline mode. Same shape as issue #89's transport-error stub
/// (`status: 0`, `error: Some("offline")`) so DSL `check_*` switches
/// keyed on `${result.response.status == 0}` fire in offline mode
/// too. Body carries a machine-readable `{"error":"offline"}` so
/// DSLs that inspect the body see a self-describing marker.
pub fn offline_stub_response() -> HttpResponse {
    HttpResponse {
        status: 0,
        body: Some(serde_json::json!({
            "error": "offline",
            "message": "outbound HTTP is disabled by RUUTER_OFFLINE (h2ck.me v1 T-14)",
        })),
        headers: HashMap::new(),
        error: Some("offline".to_string()),
    }
}

/// h2ck.me M2 / v1 T-6 — surface whether `RUUTER_HTTP_REWRITE` is
/// set in a posture where it could silently disable SSRF checks.
/// Feature-gated behind `dev-http-rewrite` in release builds; the
/// non-feature branch always returns `false`, so the release WARN
/// site short-circuits to a no-op.
#[cfg(any(debug_assertions, feature = "dev-http-rewrite"))]
pub fn rewrite_env_is_active_in_release() -> bool {
    if cfg!(debug_assertions) {
        return false;
    }
    std::env::var(RUUTER_HTTP_REWRITE_ENV)
        .ok()
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

/// h2ck.me v1 T-6 — release build without the `dev-http-rewrite`
/// feature: the rewriter code path is not compiled in, so the WARN
/// helper always returns `false`. Keeping the public signature
/// stable lets `main.rs` call it unconditionally.
#[cfg(not(any(debug_assertions, feature = "dev-http-rewrite")))]
pub fn rewrite_env_is_active_in_release() -> bool {
    false
}

/// h2ck.me v1 T-6 — real rewrite implementation. Only compiled in
/// debug builds or when the `dev-http-rewrite` feature is on. See
/// `RUUTER_HTTP_REWRITE_ENV` for the env-var syntax.
#[cfg(any(debug_assertions, feature = "dev-http-rewrite"))]
pub(crate) fn rewrite_url_for_tests(url: &str) -> Option<String> {
    let raw = std::env::var(RUUTER_HTTP_REWRITE_ENV).ok()?;
    if raw.is_empty() {
        return None;
    }
    for pair in raw.split(',') {
        let mut parts = pair.splitn(2, '=');
        let from = parts.next()?.trim();
        let to = parts.next()?.trim();
        if from.is_empty() || to.is_empty() {
            continue;
        }
        if let Some(rest) = url.strip_prefix(from) {
            return Some(format!("{}{}", to, rest));
        }
    }
    None
}

/// h2ck.me v1 T-6 — stub for release builds without the
/// `dev-http-rewrite` feature. `_url` is intentionally ignored;
/// returning `None` unconditionally means the request path uses
/// the URL as-provided, and no env-var-driven bypass can affect
/// SSRF checks.
#[cfg(not(any(debug_assertions, feature = "dev-http-rewrite")))]
pub(crate) fn rewrite_url_for_tests(_url: &str) -> Option<String> {
    None
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Option<Value>,
    pub headers: HashMap<String, String>,
    /// Issue #89 — transport-failure marker. `None` on a real
    /// upstream response (any HTTP status the upstream actually
    /// produced, including 4xx/5xx). `Some(kind)` when the request
    /// never reached a responsive upstream — DNS, connect refused,
    /// TLS handshake, read/write timeout, request-build error.
    /// Callers (HttpStepExecutor) surface this into the DSL result
    /// binding at `response.error` so a `check_*` switch can branch
    /// on `${result.response.status == 0}` or
    /// `${result.response.error == 'timeout'}` instead of aborting
    /// the entire run.
    ///
    /// Kinds are stable strings (never localised): `timeout`,
    /// `connect`, `request`, `body`, `decode`, `unknown`. New kinds
    /// may be added; existing ones do not change.
    pub error: Option<String>,
}
