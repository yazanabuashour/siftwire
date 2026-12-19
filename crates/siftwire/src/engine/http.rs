use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ureq::Agent;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};
use url::Url;

const USER_AGENT: &str = "siftwire/0";
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
// Receipt: receipts/http-response-size.json.
const MAX_DECODED_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_IDLE_CONNECTIONS: usize = 32;
const MAX_IDLE_CONNECTIONS_PER_HOST: usize = 6;
const MAX_IDLE_CONNECTION_AGE: Duration = Duration::from_secs(30);
const GOOGLE_NEWS_MIN_INTERVAL: Duration = Duration::from_millis(100);
const RATE_LIMIT_DEFAULT_BACKOFF: Duration = Duration::from_millis(500);
const RATE_LIMIT_MAX_BACKOFF: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug)]
pub struct HttpConditionalHeaders<'a> {
    pub etag: &'a str,
    pub last_modified: &'a str,
}

#[derive(Debug)]
pub enum ConditionalResponse {
    NotModified {
        etag: Option<String>,
        last_modified: Option<String>,
    },
    Modified {
        body: Vec<u8>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

#[derive(Clone)]
pub struct HttpClient {
    agent: Agent,
    limiter: Arc<HostLimiter>,
}

impl HttpClient {
    pub fn new() -> Self {
        Self::with_resolver(PublicResolver::default())
    }

    fn with_resolver(resolver: impl Resolver + 'static) -> Self {
        let config = Agent::config_builder()
            .timeout_global(Some(HTTP_TIMEOUT))
            .timeout_connect(Some(HTTP_CONNECT_TIMEOUT))
            .user_agent(USER_AGENT)
            .proxy(None)
            .redirect_auth_headers(ureq::config::RedirectAuthHeaders::Never)
            .http_status_as_error(false)
            .max_idle_connections(MAX_IDLE_CONNECTIONS)
            .max_idle_connections_per_host(MAX_IDLE_CONNECTIONS_PER_HOST)
            .max_idle_age(MAX_IDLE_CONNECTION_AGE)
            .build();
        Self {
            agent: Agent::with_parts(config, DefaultConnector::default(), resolver),
            limiter: Arc::new(HostLimiter::default()),
        }
    }

    /// Fetches an endpoint with extra request headers (e.g. Riot's `x-api-key`).
    pub fn get_with_headers(&self, endpoint: &str, headers: &[(&str, &str)]) -> Result<Vec<u8>> {
        match self.get_conditional(endpoint, headers, None)? {
            ConditionalResponse::Modified { body, .. } => Ok(body),
            ConditionalResponse::NotModified { .. } => {
                bail!("unexpected HTTP 304 without conditional headers for {endpoint}")
            }
        }
    }

    /// Fetches an endpoint with optional HTTP conditional GET validators (`ETag`/`Last-Modified`).
    pub fn get_conditional(
        &self,
        endpoint: &str,
        headers: &[(&str, &str)],
        validator: Option<HttpConditionalHeaders<'_>>,
    ) -> Result<ConditionalResponse> {
        let parsed = Url::parse(endpoint).ok();
        if let Some(parsed) = &parsed
            && parsed.scheme() == "file"
        {
            return Ok(ConditionalResponse::Modified {
                body: read_eval_file(parsed)?,
                etag: None,
                last_modified: None,
            });
        }
        let host = parsed
            .as_ref()
            .and_then(Url::host_str)
            .map(str::to_ascii_lowercase);
        let sent_conditional = validator.is_some_and(|conditional| {
            !conditional.etag.is_empty() || !conditional.last_modified.is_empty()
        });
        for attempt in 0..=1_u8 {
            let permit = host.as_ref().map(|host| self.limiter.acquire(host.clone()));
            let mut request = self.agent.get(endpoint);
            for (header, value) in headers {
                request = request.header(*header, *value);
            }
            if let Some(validator) = validator {
                if !validator.etag.is_empty() {
                    request = request.header("if-none-match", validator.etag);
                }
                if !validator.last_modified.is_empty() {
                    request = request.header("if-modified-since", validator.last_modified);
                }
            }
            let mut response = request
                .call()
                .map_err(|error| anyhow!("fetch {endpoint}: {error}"))?;
            let status = response.status();
            if status.as_u16() == 429 && attempt == 0 {
                let delay = retry_after_delay(&response);
                drop(response);
                if let Some(host) = &host {
                    self.limiter.backoff(host, delay);
                }
                drop(permit);
                continue;
            }
            if status.is_client_error() || status.is_server_error() {
                bail!("HTTP {} for {endpoint}", status.as_u16());
            }
            let etag = header_value(&response, "etag");
            let last_modified = header_value(&response, "last-modified");
            if status.as_u16() == 304 {
                if !sent_conditional {
                    bail!("unexpected HTTP 304 without conditional headers for {endpoint}");
                }
                return Ok(ConditionalResponse::NotModified {
                    etag,
                    last_modified,
                });
            }
            let body = read_response(&mut response)
                .with_context(|| format!("read response from {endpoint}"))?;
            return Ok(ConditionalResponse::Modified {
                body,
                etag,
                last_modified,
            });
        }
        bail!("HTTP 429 for {endpoint}")
    }
}

fn retry_after_delay(response: &ureq::http::Response<ureq::Body>) -> Duration {
    header_value(response, "retry-after")
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(RATE_LIMIT_DEFAULT_BACKOFF, |seconds| {
            Duration::from_secs(seconds).min(RATE_LIMIT_MAX_BACKOFF)
        })
        .max(RATE_LIMIT_DEFAULT_BACKOFF)
}

fn header_value(response: &ureq::http::Response<ureq::Body>, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

#[derive(Clone, Copy)]
struct HostPolicy {
    max_concurrent: usize,
    min_interval: Duration,
}

fn host_policy(host: &str) -> HostPolicy {
    match host {
        "news.google.com" => HostPolicy {
            max_concurrent: 1,
            min_interval: GOOGLE_NEWS_MIN_INTERVAL,
        },
        "api.github.com" => HostPolicy {
            max_concurrent: 4,
            min_interval: Duration::ZERO,
        },
        _ => HostPolicy {
            max_concurrent: 3,
            min_interval: Duration::ZERO,
        },
    }
}

#[derive(Default)]
struct HostSlot {
    in_flight: usize,
    next_allowed: Option<Instant>,
}

#[derive(Default)]
struct HostLimiter {
    state: Mutex<HashMap<String, HostSlot>>,
    changed: Condvar,
}

impl HostLimiter {
    fn backoff(&self, host: &str, delay: Duration) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = guard.entry(host.to_owned()).or_default();
        if let Some(target) = Instant::now().checked_add(delay) {
            slot.next_allowed = Some(
                slot.next_allowed
                    .map_or(target, |existing| existing.max(target)),
            );
        }
        drop(guard);
        self.changed.notify_all();
    }

    fn acquire(self: &Arc<Self>, host: String) -> HostPermit {
        let policy = host_policy(&host);
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let slot = guard.entry(host.clone()).or_default();
            if slot.in_flight < policy.max_concurrent {
                let now = Instant::now();
                if let Some(next_allowed) = slot.next_allowed
                    && now < next_allowed
                {
                    let wait = next_allowed.saturating_duration_since(now);
                    let (next_guard, _timeout) = self
                        .changed
                        .wait_timeout(guard, wait)
                        .unwrap_or_else(PoisonError::into_inner);
                    guard = next_guard;
                    continue;
                }
                slot.in_flight = slot.in_flight.saturating_add(1);
                if !policy.min_interval.is_zero() {
                    slot.next_allowed = now.checked_add(policy.min_interval);
                }
                drop(guard);
                return HostPermit {
                    limiter: Arc::clone(self),
                    host,
                };
            }
            guard = self
                .changed
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

struct HostPermit {
    limiter: Arc<HostLimiter>,
    host: String,
}

impl Drop for HostPermit {
    fn drop(&mut self) {
        let mut guard = self
            .limiter
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = guard.get_mut(&self.host) {
            slot.in_flight = slot.in_flight.saturating_sub(1);
        }
        drop(guard);
        self.limiter.changed.notify_all();
    }
}

fn read_response(response: &mut ureq::http::Response<ureq::Body>) -> Result<Vec<u8>> {
    read_limited(response.body_mut().as_reader(), MAX_DECODED_RESPONSE_BYTES)
        .context("read HTTP response body")
}

fn read_limited(reader: impl Read, limit: usize) -> Result<Vec<u8>> {
    let read_limit = u64::try_from(limit)
        .context("response size limit exceeds u64")?
        .checked_add(1)
        .context("response size limit exceeds u64")?;
    let mut bytes = Vec::new();
    let _byte_count = reader
        .take(read_limit)
        .read_to_end(&mut bytes)
        .context("read decoded response body")?;
    if bytes.len() > limit {
        bail!("decoded response body exceeds {limit}-byte limit");
    }
    Ok(bytes)
}

struct PublicResolver<R = DefaultResolver> {
    inner: R,
}

impl Default for PublicResolver {
    fn default() -> Self {
        Self {
            inner: DefaultResolver::default(),
        }
    }
}

impl<R: fmt::Debug> fmt::Debug for PublicResolver<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublicResolver").finish()
    }
}

impl<R: Resolver> Resolver for PublicResolver<R> {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let resolved = self.inner.resolve(uri, config, timeout)?;
        let mut public = self.empty();
        for address in resolved
            .iter()
            .copied()
            .filter(|address| is_public_ip(address.ip()))
        {
            public.push(address);
        }
        if public.is_empty() {
            Err(ureq::Error::HostNotFound)
        } else {
            Ok(public)
        }
    }
}

const fn is_public_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => is_public_ipv6(address),
    }
}

const fn is_public_ipv4(address: Ipv4Addr) -> bool {
    let [first, second, third, _fourth] = address.octets();
    !(matches!(first, 0 | 10 | 127 | 224..=u8::MAX)
        || (first == 100 && matches!(second, 64..=127))
        || (first == 169 && second == 254)
        || (first == 172 && matches!(second, 16..=31))
        || (first == 192
            && ((second == 0 && matches!(third, 0 | 2))
                || (second == 88 && third == 99)
                || second == 168))
        || (first == 198 && matches!(second, 18..=19))
        || (first == 198 && second == 51 && third == 100)
        || (first == 203 && second == 0 && third == 113))
}

const fn is_public_ipv6(address: Ipv6Addr) -> bool {
    if let Some(mapped) = address.to_ipv4_mapped() {
        return is_public_ipv4(mapped);
    }
    let [
        first,
        second,
        _third,
        _fourth,
        _fifth,
        _sixth,
        _seventh,
        _eighth,
    ] = address.segments();
    matches!(first, 0x2000..=0x3fff)
        && !(first == 0x2001 && second <= 0x01ff)
        && !(first == 0x2001 && second == 0x0db8)
        && first != 0x2002
        && first != 0x3ffe
        && !(first == 0x3fff && second <= 0x0fff)
}

fn read_eval_file(url: &Url) -> Result<Vec<u8>> {
    if std::env::var("SIFTWIRE_EVAL_ALLOW_FILE_URLS").as_deref() != Ok("1") {
        bail!("file URLs are only available for isolated eval fixtures");
    }
    let path = url
        .to_file_path()
        .map_err(|()| anyhow!("file URL must include a path"))?;
    fs::read(path).context("read eval feed fixture")
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::panic_in_result_fn,
        reason = "HTTP behavior tests return Result for setup while assertions report contract failures"
    )]

    use std::io::{Cursor, Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::thread;

    use anyhow::{Context, Result, bail};
    use ureq::Timeout;
    use ureq::config::Config;
    use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
    use ureq::unversioned::transport::NextTimeout;
    use ureq::unversioned::transport::time::Duration;

    use super::{
        ConditionalResponse, HttpClient, HttpConditionalHeaders, PublicResolver, is_public_ip,
        read_limited,
    };

    #[derive(Debug)]
    struct StaticResolver {
        addresses: Vec<SocketAddr>,
    }

    impl Resolver for StaticResolver {
        fn resolve(
            &self,
            _uri: &ureq::http::Uri,
            _config: &Config,
            _timeout: NextTimeout,
        ) -> std::result::Result<ResolvedSocketAddrs, ureq::Error> {
            let mut resolved = self.empty();
            for address in &self.addresses {
                resolved.push(*address);
            }
            Ok(resolved)
        }
    }

    #[derive(Debug)]
    struct RedirectResolver;

    impl Resolver for RedirectResolver {
        fn resolve(
            &self,
            uri: &ureq::http::Uri,
            _config: &Config,
            _timeout: NextTimeout,
        ) -> std::result::Result<ResolvedSocketAddrs, ureq::Error> {
            let address = match uri.host() {
                Some("public.example") => "93.184.216.34:80",
                Some("redirect.example") => "169.254.169.254:80",
                _ => return Err(ureq::Error::HostNotFound),
            }
            .parse()
            .map_err(|_error| ureq::Error::HostNotFound)?;
            let mut resolved = self.empty();
            resolved.push(address);
            Ok(resolved)
        }
    }

    fn timeout() -> NextTimeout {
        NextTimeout {
            after: Duration::NotHappening,
            reason: Timeout::Resolve,
            per_read: None,
            per_write: None,
        }
    }

    #[test]
    fn private_literal_cannot_connect() -> Result<()> {
        let Err(error) = HttpClient::new().get_with_headers("http://127.0.0.1:9/private", &[])
        else {
            bail!("private literal unexpectedly connected");
        };
        assert!(
            error.to_string().contains("host not found"),
            "private literal returned the wrong error: {error}"
        );
        Ok(())
    }

    #[test]
    fn resolver_keeps_only_public_dns_results() -> Result<()> {
        let resolver = PublicResolver {
            inner: StaticResolver {
                addresses: [
                    "10.0.0.1:80",
                    "169.254.169.254:80",
                    "93.184.216.34:80",
                    "[2606:4700:4700::1111]:443",
                ]
                .into_iter()
                .map(str::parse)
                .collect::<std::result::Result<Vec<_>, _>>()?,
            },
        };
        let uri = "https://feed.example/".parse()?;
        let filtered = resolver.resolve(&uri, &Config::default(), timeout())?;
        let addresses = filtered.iter().copied().collect::<Vec<_>>();
        assert_eq!(
            addresses,
            [
                "93.184.216.34:80".parse()?,
                "[2606:4700:4700::1111]:443".parse()?
            ],
            "resolver did not remove every private address"
        );
        Ok(())
    }

    #[test]
    fn redirect_target_resolution_filters_metadata_address() -> Result<()> {
        let resolver = PublicResolver {
            inner: RedirectResolver,
        };
        let initial = "http://public.example/start".parse()?;
        assert!(
            resolver
                .resolve(&initial, &Config::default(), timeout())
                .is_ok(),
            "public redirect source was filtered"
        );
        let target = "http://redirect.example/latest/meta-data".parse()?;
        let Err(error) = resolver.resolve(&target, &Config::default(), timeout()) else {
            bail!("private redirect target was accepted");
        };
        assert!(
            matches!(error, ureq::Error::HostNotFound),
            "private redirect target returned the wrong error: {error}"
        );
        Ok(())
    }

    #[test]
    fn public_address_classifier_rejects_non_public_ranges() -> Result<()> {
        for address in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.0.0.1",
            "192.168.0.1",
            "198.18.0.1",
            "224.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "2001:db8::1",
            "fc00::1",
            "fe80::1",
        ] {
            let parsed = address
                .parse()
                .with_context(|| format!("parse test IP address {address}"))?;
            assert!(!is_public_ip(parsed), "accepted non-public IP {address}");
        }
        for address in ["8.8.8.8", "93.184.216.34", "2606:4700:4700::1111"] {
            let parsed = address
                .parse()
                .with_context(|| format!("parse test IP address {address}"))?;
            assert!(is_public_ip(parsed), "filtered public IP {address}");
        }
        Ok(())
    }

    #[test]
    fn conditional_get_handles_304_retries_429_and_strips_auth_on_redirect() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let server = thread::spawn(move || -> Result<Vec<String>> {
            let responses = [
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 302 Found\r\nLocation: /redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nLast-Modified: Fri, 18 Dec 2026 20:00:00 GMT\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                "HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n",
            ];
            let mut seen = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept()?;
                let mut buf = [0_u8; 1024];
                let n = stream.read(&mut buf)?;
                seen.push(String::from_utf8_lossy(buf.get(..n).unwrap_or_default()).into_owned());
                stream.write_all(response.as_bytes())?;
            }
            Ok(seen)
        });
        let client = HttpClient::with_resolver(StaticResolver {
            addresses: vec![address],
        });
        let url = format!("http://fixture.example:{}/feed", address.port());
        let first = client.get_conditional(&url, &[("authorization", "Bearer tok")], None)?;
        let ConditionalResponse::Modified {
            body,
            etag,
            last_modified,
        } = first
        else {
            bail!("initial fetch returned unexpected 304");
        };
        assert_eq!(body, b"ok", "429 retry + redirect did not recover 200 body");
        assert_eq!(etag.as_deref(), Some("\"v1\""), "missing ETag");
        assert_eq!(
            last_modified.as_deref(),
            Some("Fri, 18 Dec 2026 20:00:00 GMT"),
            "missing Last-Modified"
        );
        let second = client.get_conditional(
            &url,
            &[],
            Some(HttpConditionalHeaders {
                etag: "\"v1\"",
                last_modified: "Fri, 18 Dec 2026 20:00:00 GMT",
            }),
        )?;
        assert!(
            matches!(
                second,
                ConditionalResponse::NotModified {
                    etag: Some(ref value),
                    ..
                } if value == "\"v1\""
            ),
            "304 response was not preserved: {second:?}"
        );
        let spurious = client
            .get_conditional(&url, &[], None)
            .err()
            .context("unconditional 304 was accepted")?;
        assert!(
            spurious.to_string().contains("unexpected HTTP 304"),
            "spurious 304 returned wrong error: {spurious}"
        );
        let requests = server
            .join()
            .map_err(|_panic| anyhow::anyhow!("fixture HTTP server panicked"))??;
        let retry_req = requests.get(1).context("retry request")?;
        assert!(
            retry_req
                .to_ascii_lowercase()
                .contains("authorization: bearer tok"),
            "retry dropped request headers: {retry_req}"
        );
        let redirected_req = requests.get(2).context("redirected request")?;
        assert!(
            !redirected_req
                .to_ascii_lowercase()
                .contains("authorization:"),
            "redirect leaked authorization header: {redirected_req}"
        );
        let conditional_req = requests.get(3).context("conditional request")?;
        assert!(
            conditional_req
                .to_ascii_lowercase()
                .contains("if-none-match: \"v1\"")
                && conditional_req
                    .to_ascii_lowercase()
                    .contains("if-modified-since: fri, 18 dec 2026 20:00:00 gmt"),
            "conditional headers were not sent: {conditional_req}"
        );
        Ok(())
    }

    #[test]
    fn decoded_body_overflow_is_rejected() -> Result<()> {
        let Err(error) = read_limited(Cursor::new(b"12345"), 4) else {
            bail!("oversized decoded body was accepted");
        };
        assert!(
            error
                .to_string()
                .contains("decoded response body exceeds 4-byte limit"),
            "decoded overflow returned the wrong error: {error}"
        );
        Ok(())
    }
}
