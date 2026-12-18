//! HTTP GET for P2Pool's releases (GitHub's API and its
//! downloads, which redirect to a file host) and for the node's local API.
//! HTTPS goes through rustls with the system's certificates (`tls`), as for
//! Fulcrum servers and https nodes; no HTTP library is added for this.
//! Pickaxe's own updates (`crate::update`) fetch through `fetch`, which also
//! sends an ETag, limits where redirects may go and reports progress.
//! With `PICKAXE_PROXY` set (as a node that runs behind Tor or another SOCKS5
//! proxy starts Pickaxe), every request to a host other than this computer
//! goes through that proxy (`Proxy`).
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

/// Redirects followed before giving up.
const MAX_REDIRECTS: usize = 6;

// Requests through a SOCKS5 proxy
// What: `PICKAXE_PROXY` names a SOCKS5 proxy, `socks5h://HOST:PORT` (the
// proxy resolves names, as Tor needs) or `socks5://HOST:PORT` (this computer
// resolves them). Every request this module makes to a host other than
// this computer then goes through it: update checks and downloads, P2Pool
// releases, a P2Pool node API elsewhere. Requests to this computer stay
// direct. Node, Fulcrum, pool and P2Pool peer connections do not use it. A value that is not
// one of these stops the request; it never falls back to a direct
// connection.
// Why: a node behind Tor started Pickaxe, and Pickaxe reached GitHub
// directly, showing the miner's address.
// Look here if: a download fails with "proxy", or a request skips the proxy.
/// The environment variable that names the proxy.
pub const PROXY_ENV: &str = "PICKAXE_PROXY";

/// A SOCKS5 proxy (RFC 1928) without authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxy {
    host: String,
    port: u16,
    /// `socks5h`: the proxy resolves host names, so no lookup leaves here.
    remote_names: bool,
}

impl Proxy {
    /// `host:port`, with an IPv6 host in brackets.
    pub fn address(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// The proxy `value` names; `None` when it is unset or empty.
pub fn proxy_from(value: Option<&str>) -> Result<Option<Proxy>, String> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let bad = || format!("{PROXY_ENV}={value}: use socks5h://HOST:PORT or socks5://HOST:PORT");
    let (remote_names, rest) = if let Some(rest) = value.strip_prefix("socks5h://") {
        (true, rest)
    } else if let Some(rest) = value.strip_prefix("socks5://") {
        (false, rest)
    } else {
        return Err(bad());
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port) = if let Some(bracketed) = rest.strip_prefix('[') {
        let (host, port) = bracketed.split_once("]:").ok_or_else(bad)?;
        host.parse::<std::net::Ipv6Addr>().map_err(|_| bad())?;
        (host, port)
    } else {
        let (host, port) = rest.rsplit_once(':').ok_or_else(bad)?;
        if host.is_empty() || host.contains(['/', '@', ':', '[', ']']) {
            return Err(bad());
        }
        (host, port)
    };
    let port: u16 = port.parse().map_err(|_| bad())?;
    if port == 0 {
        return Err(bad());
    }
    Ok(Some(Proxy {
        host: host.to_owned(),
        port,
        remote_names,
    }))
}

#[cfg(test)]
thread_local! {
    /// A test's proxy in place of the environment's (tests run in parallel,
    /// so they never set the environment).
    static TEST_PROXY: std::cell::RefCell<Option<Option<Proxy>>> =
        const { std::cell::RefCell::new(None) };
}

/// The proxy `PICKAXE_PROXY` names, if any.
fn proxy() -> Result<Option<Proxy>, String> {
    #[cfg(test)]
    if let Some(proxy) = TEST_PROXY.with(|test| test.borrow().clone()) {
        return Ok(proxy);
    }
    proxy_from(std::env::var(PROXY_ENV).ok().as_deref())
}

/// Whether `host` is this computer, which is reached without the proxy.
fn on_this_computer(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The longest host name a SOCKS5 request carries (its length is one byte).
const SOCKS_NAME_MAX: usize = 255;

/// Asks the proxy on `stream` to connect to `host:port` (RFC 1928, no
/// authentication). `host` is a name only when the proxy resolves names.
fn socks5_connect(stream: &mut (impl Read + Write), host: &str, port: u16) -> Result<(), String> {
    let fail = |what: &str| format!("SOCKS5 proxy: {what}");
    stream
        .write_all(&[0x05, 0x01, 0x00])
        .map_err(|error| fail(&error.to_string()))?;
    let mut choice = [0u8; 2];
    stream
        .read_exact(&mut choice)
        .map_err(|error| fail(&error.to_string()))?;
    if choice != [0x05, 0x00] {
        return Err(fail("it wants a login, which Pickaxe does not send"));
    }
    let mut request = vec![0x05, 0x01, 0x00];
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            request.push(0x01);
            request.extend(ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            request.push(0x04);
            request.extend(ip.octets());
        }
        Err(_) => {
            if host.is_empty() || host.len() > SOCKS_NAME_MAX {
                return Err(fail(&format!("the host name {host} is not 1 to 255 bytes")));
            }
            request.push(0x03);
            request.push(host.len() as u8);
            request.extend(host.as_bytes());
        }
    }
    request.extend(port.to_be_bytes());
    stream
        .write_all(&request)
        .map_err(|error| fail(&error.to_string()))?;
    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .map_err(|error| fail(&error.to_string()))?;
    if head[0] != 0x05 {
        return Err(fail("not a SOCKS5 answer"));
    }
    if head[1] != 0x00 {
        return Err(fail(&format!("refused {host}:{port} (code {})", head[1])));
    }
    // The address the proxy bound, then its port; neither is needed.
    let skip = match head[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut length = [0u8; 1];
            stream
                .read_exact(&mut length)
                .map_err(|error| fail(&error.to_string()))?;
            usize::from(length[0]) + 2
        }
        _ => return Err(fail("an unknown address type in its answer")),
    };
    let mut bound = vec![0u8; skip];
    stream
        .read_exact(&mut bound)
        .map_err(|error| fail(&error.to_string()))
}

/// A connection to `host:port`, through `proxy` unless `host` is this
/// computer.
fn open(host: &str, port: u16, budget: Budget, proxy: Option<&Proxy>) -> Result<TcpStream, String> {
    let connect = |host: &str, port: u16| {
        addresses(host, port, budget)?
            .into_iter()
            .find_map(|address| TcpStream::connect_timeout(&address, budget.step()?).ok())
            .ok_or_else(|| format!("nothing answers at {host}:{port}"))
    };
    let Some(proxy) = proxy.filter(|_| !on_this_computer(host)) else {
        return connect(host, port);
    };
    // With socks5://, this computer resolves the name and hands over an
    // address; with socks5h://, the name goes to the proxy.
    let target = if proxy.remote_names || host.parse::<IpAddr>().is_ok() {
        host.to_owned()
    } else {
        addresses(host, port, budget)?
            .first()
            .map(|address| address.ip().to_string())
            .ok_or_else(|| format!("{host}: no address"))?
    };
    let stream = connect(&proxy.host, proxy.port)
        .map_err(|error| format!("SOCKS5 proxy {}:{}: {error}", proxy.host, proxy.port))?;
    if let Budget::Each(timeout) = budget {
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
    }
    let mut bounded = Bounded { stream, budget };
    socks5_connect(&mut bounded, &target, port)?;
    Ok(bounded.stream)
}

/// Room for the status line and headers above the body limit.
const HEADER_ROOM: usize = 64 << 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The body when the status is 2xx; otherwise an error naming it.
    pub fn ok(self, what: &str) -> Result<Vec<u8>, String> {
        if (200..300).contains(&self.status) {
            Ok(self.body)
        } else {
            Err(format!("{what}: HTTP {}", self.status))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Url {
    secure: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse_url(url: &str) -> Result<Url, String> {
    let (secure, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err(format!("{url}: only http and https URLs"));
    };
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(split);
    if authority.contains('@') {
        return Err(format!("{url}: no logins in download URLs"));
    }
    let path = match path {
        "" => "/".to_owned(),
        path if path.starts_with('?') => format!("/{path}"),
        path => path.to_owned(),
    };
    let default = if secure { 443 } else { 80 };
    let port_of = |port: &str| {
        port.parse::<u16>()
            .map_err(|_| format!("{url}: bad port {port}"))
    };
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, after) = bracketed
            .split_once(']')
            .ok_or_else(|| format!("{url}: unclosed IPv6 bracket"))?;
        match after.strip_prefix(':') {
            Some(port) => (host, port_of(port)?),
            None if after.is_empty() => (host, default),
            None => return Err(format!("{url}: bad host")),
        }
    } else if authority.matches(':').count() > 1 {
        return Err(format!("{url}: IPv6 hosts need brackets"));
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host, port_of(port)?),
            None => (authority, default),
        }
    };
    if host.is_empty() {
        return Err(format!("{url}: no host"));
    }
    Ok(Url {
        secure,
        host: host.to_owned(),
        port,
        path,
    })
}

/// `location` (absolute, or a path on `base`'s server) as a URL.
fn resolve(base: &str, location: &str) -> Result<String, String> {
    if location.starts_with("https://") || location.starts_with("http://") {
        return Ok(location.to_owned());
    }
    let base = parse_url(base)?;
    if !location.starts_with('/') {
        return Err(format!("unsupported redirect to {location}"));
    }
    let host = if base.host.contains(':') {
        format!("[{}]", base.host)
    } else {
        base.host
    };
    Ok(format!(
        "{}://{host}:{}{location}",
        if base.secure { "https" } else { "http" },
        base.port
    ))
}

/// GETs `url`, following redirects, with a body of at most `limit` bytes.
/// An https URL never redirects to plain http.
pub fn get(url: &str, accept: &str, limit: usize, timeout: Duration) -> Result<Response, String> {
    fetch(
        url,
        &Fetch {
            accept,
            limit,
            timeout,
            etag: None,
            allowed: &|_| Ok(()),
            progress: None,
        },
    )
}

/// How `fetch` gets a URL.
pub struct Fetch<'a> {
    pub accept: &'a str,
    /// The largest body taken.
    pub limit: usize,
    /// The wait for each step (the connection, a read, a write).
    pub timeout: Duration,
    /// Sent as `If-None-Match`; a 304 answer then means unchanged.
    pub etag: Option<&'a str>,
    /// Whether a URL, the first one and each redirect, may be fetched.
    pub allowed: &'a dyn Fn(&str) -> Result<(), String>,
    /// Told the bytes received so far, headers included, as they arrive.
    pub progress: Option<&'a dyn Fn(usize)>,
}

/// GETs `url` as `how` says, following redirects that `how.allowed`
/// accepts. An https URL never redirects to plain http.
pub fn fetch(url: &str, how: &Fetch<'_>) -> Result<Response, String> {
    let extra = match how.etag {
        // A header value never carries a line break or other control
        // character into the request.
        Some(etag) if etag.chars().any(char::is_control) => {
            return Err("the saved ETag is not a header value".into())
        }
        Some(etag) => format!("If-None-Match: {etag}\r\n"),
        None => String::new(),
    };
    let mut url = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        (how.allowed)(&url)?;
        let response = request_once(
            &url,
            "GET",
            how.accept,
            &extra,
            None,
            how.limit,
            Budget::Each(how.timeout),
            how.progress,
        )?;
        if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        let location = response
            .header("location")
            .ok_or_else(|| format!("{url}: redirect without a location"))?;
        let next = resolve(&url, location)?;
        if url.starts_with("https://") && !next.starts_with("https://") {
            return Err(format!("{url}: refusing a redirect from https to {next}"));
        }
        url = next;
    }
    Err(format!("{url}: too many redirects"))
}

/// The host a URL names, as `fetch`'s callers check it.
pub fn host_of(url: &str) -> Result<(bool, String), String> {
    parse_url(url).map(|url| (url.secure, url.host))
}

/// POST a bounded preparation request. No redirect can forward its identity
/// or token to another service. Authentication remains the API's responsibility.
/// `budget` is the whole request's: the name lookup, the connection, TLS,
/// the request and every read of the reply end within it.
pub fn post_json(
    url: &str,
    body: &[u8],
    limit: usize,
    budget: Duration,
) -> Result<Response, String> {
    validate_preparation_url(url)?;
    if body.len() > 8192 {
        return Err("P2Pool preparation request is too large".into());
    }
    request_once(
        url,
        "POST",
        "application/json",
        "",
        Some(body),
        limit,
        Budget::Until(Instant::now() + budget),
        None,
    )
    .map_err(|_| "P2Pool preparation connection or response failed".to_owned())
}

// One deadline for a preparation request
// What: a P2Pool preparation request has one deadline for all of it: the
// name lookup (on its own thread, abandoned when the deadline passes), the
// connection, the TLS handshake, the request and every read of the reply.
// Downloads and the node's local API keep their wait per step.
// Why: a slow or silent helper held the miner's offer for 3 s per read, and
// the name lookup had no limit at all.
// Look here if: a preparation takes longer than its budget, or lookups fail
// with "still running".
#[derive(Clone, Copy)]
enum Budget {
    /// Each step (the connection, a read, a write) may take this long.
    Each(Duration),
    /// Everything ends by then.
    Until(Instant),
}

impl Budget {
    /// How long the next step may wait; nothing once the deadline passed.
    fn step(self) -> Option<Duration> {
        match self {
            Self::Each(timeout) => Some(timeout),
            Self::Until(deadline) => Some(deadline.saturating_duration_since(Instant::now()))
                .filter(|left| !left.is_zero()),
        }
    }
}

/// A stream whose reads and writes wait at most for the budget's next step.
struct Bounded {
    stream: TcpStream,
    budget: Budget,
}

impl Bounded {
    fn arm(&self, read: bool) -> io::Result<()> {
        if let Budget::Until(_) = self.budget {
            let left = self
                .budget
                .step()
                .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))?;
            if read {
                self.stream.set_read_timeout(Some(left))?;
            } else {
                self.stream.set_write_timeout(Some(left))?;
            }
        }
        Ok(())
    }
}

impl Read for Bounded {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.arm(true)?;
        self.stream.read(buffer)
    }
}

impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.arm(false)?;
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Lookups that may still run past their deadline; beyond this many, new
/// ones are refused.
const MAX_LOOKUPS: usize = 4;
static LOOKUPS: AtomicUsize = AtomicUsize::new(0);

/// `host`'s addresses; under a deadline the lookup runs on its own thread.
fn addresses(host: &str, port: u16, budget: Budget) -> Result<Vec<SocketAddr>, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    match budget {
        Budget::Each(_) => (host, port)
            .to_socket_addrs()
            .map(Iterator::collect)
            .map_err(|error| format!("{host}: {error}")),
        Budget::Until(deadline) => {
            let name = host.to_owned();
            lookup_within(deadline, move || {
                (name.as_str(), port)
                    .to_socket_addrs()
                    .map(Iterator::collect)
            })
            .map_err(|error| format!("{host}: {error}"))
        }
    }
}

/// Runs `lookup` on its own thread, waiting for it until `deadline`.
fn lookup_within<F>(deadline: Instant, lookup: F) -> Result<Vec<SocketAddr>, String>
where
    F: FnOnce() -> io::Result<Vec<SocketAddr>> + Send + 'static,
{
    if LOOKUPS.fetch_add(1, Ordering::SeqCst) >= MAX_LOOKUPS {
        LOOKUPS.fetch_sub(1, Ordering::SeqCst);
        return Err("earlier name lookups are still running".into());
    }
    let (send, receive) = mpsc::sync_channel(1);
    let started = thread::Builder::new()
        .name("pickaxe-lookup".into())
        .spawn(move || {
            let found = lookup();
            LOOKUPS.fetch_sub(1, Ordering::SeqCst);
            let _ = send.send(found);
        });
    if started.is_err() {
        LOOKUPS.fetch_sub(1, Ordering::SeqCst);
        return Err("cannot start the name lookup".into());
    }
    match receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(found) => found.map_err(|error| error.to_string()),
        Err(_) => Err("the name lookup did not finish in time".into()),
    }
}

/// Remote preparation carries job tokens and identities; require authenticated
/// TLS. Plain HTTP is only for a helper on this computer, never a public node.
pub fn validate_preparation_url(url: &str) -> Result<(), String> {
    crate::config::validate_p2pool_preparation_url(url)
}

/// One request; `extra` holds whole header lines (each ending in CRLF).
#[allow(clippy::too_many_arguments)]
fn request_once(
    url: &str,
    method: &str,
    accept: &str,
    extra: &str,
    body: Option<&[u8]>,
    limit: usize,
    budget: Budget,
    progress: Option<&dyn Fn(usize)>,
) -> Result<Response, String> {
    let target = parse_url(url)?;
    let stream = open(&target.host, target.port, budget, proxy()?.as_ref())?;
    if let Budget::Each(timeout) = budget {
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
    }
    let stream = Bounded { stream, budget };
    let host = if target.host.contains(':') {
        format!("[{}]", target.host)
    } else {
        target.host.clone()
    };
    let host = match (target.secure, target.port) {
        (true, 443) | (false, 80) => host,
        (_, port) => format!("{host}:{port}"),
    };
    let content = body.map_or_else(String::new, |body| {
        format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        )
    });
    let request = format!(
        "{method} {} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: pickaxe-miner/{}\r\nAccept: {accept}\r\n\
         Accept-Encoding: identity\r\n{extra}{content}Connection: close\r\n\r\n",
        target.path,
        env!("CARGO_PKG_VERSION"),
    );
    let mut request = request.into_bytes();
    if let Some(body) = body {
        request.extend(body);
    }
    let raw = if target.secure {
        let mut tls = crate::tls::connect(&target.host, stream)?;
        tls.write_all(&request)
            .map_err(|error| format!("{url}: {error}"))?;
        read_capped(&mut tls, limit + HEADER_ROOM, progress)
    } else {
        let mut stream = stream;
        stream
            .write_all(&request)
            .map_err(|error| format!("{url}: {error}"))?;
        read_capped(&mut stream, limit + HEADER_ROOM, progress)
    }
    .map_err(|error| format!("{url}: {error}"))?;
    parse_response(&raw, limit).map_err(|error| format!("{url}: {error}"))
}

/// Reads until the server closes, refusing more than `cap` bytes. A TLS
/// server that closes without a close_notify still ends the response.
fn read_capped(
    reader: &mut impl Read,
    cap: usize,
    progress: Option<&dyn Fn(usize)>,
) -> Result<Vec<u8>, String> {
    let mut raw = Vec::new();
    let mut buffer = vec![0u8; 64 << 10];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(raw),
            Ok(read) => {
                raw.extend_from_slice(&buffer[..read]);
                if raw.len() > cap {
                    return Err(format!("the response is larger than {cap} bytes"));
                }
                if let Some(progress) = progress {
                    progress(raw.len());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => {
                return Ok(raw)
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Splits a whole HTTP/1.x response into status, headers and body, decoding
/// a chunked body and checking a declared length.
pub(crate) fn parse_response(raw: &[u8], limit: usize) -> Result<Response, String> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("no end of headers")?;
    let head = std::str::from_utf8(&raw[..split]).map_err(|_| "headers are not text")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    if !parts
        .next()
        .is_some_and(|version| version.starts_with("HTTP/1."))
    {
        return Err(format!("not an HTTP response: {status_line}"));
    }
    let status = parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("no status in {status_line}"))?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect();
    let mut response = Response {
        status,
        headers,
        body: Vec::new(),
    };
    let body = &raw[split + 4..];
    response.body = if response
        .header("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        dechunk(body)?
    } else if let Some(length) = response.header("content-length") {
        let length: usize = length
            .parse()
            .map_err(|_| format!("bad content-length {length}"))?;
        if body.len() < length {
            return Err(format!(
                "the body ended after {} of {length} bytes",
                body.len()
            ));
        }
        body[..length].to_vec()
    } else {
        body.to_vec()
    };
    if response.body.len() > limit {
        return Err(format!("the body is larger than {limit} bytes"));
    }
    Ok(response)
}

fn dechunk(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or("a chunk size line has no end")?;
        let size_text = std::str::from_utf8(&body[..line_end]).map_err(|_| "bad chunk size")?;
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| format!("bad chunk size {size_text}"))?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size + 2 {
            return Err("the body ended inside a chunk".into());
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::net::TcpListener;

    /// Serves each of `answers` to one connection in turn on 127.0.0.1 and
    /// returns its port; each answer may name `{port}` for redirects.
    pub(crate) fn serve(answers: Vec<Vec<u8>>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for answer in answers {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let answer = String::from_utf8_lossy(&answer)
                    .replace("{port}", &port.to_string())
                    .into_bytes();
                let _ = stream.write_all(&answer);
            }
        });
        port
    }

    #[test]
    fn urls_parse_with_default_ports_paths_and_brackets() {
        assert_eq!(
            parse_url("https://api.github.com/repos/a/b/releases?per_page=30").unwrap(),
            Url {
                secure: true,
                host: "api.github.com".into(),
                port: 443,
                path: "/repos/a/b/releases?per_page=30".into(),
            }
        );
        let local = parse_url("http://127.0.0.1:46860/health").unwrap();
        assert_eq!(
            (local.secure, local.port, local.path.as_str()),
            (false, 46860, "/health")
        );
        assert_eq!(parse_url("http://[::1]:8080").unwrap().host, "::1");
        assert_eq!(parse_url("https://[::1]/x").unwrap().port, 443);
        assert!(parse_url("http://::1:80/").is_err());
        assert!(parse_url("ftp://example.com").is_err());
        assert!(parse_url("https://user:pass@example.com/").is_err());
        assert_eq!(
            resolve("https://a.example:443/x", "/y?z").unwrap(),
            "https://a.example:443/y?z"
        );
    }

    #[test]
    fn chunked_and_sized_bodies_decode_and_short_or_large_bodies_fail() {
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;x=y\r\n world\r\n0\r\n\r\n";
        assert_eq!(parse_response(chunked, 100).unwrap().body, b"hello world");
        let sized = b"HTTP/1.1 404 Not Found\r\nContent-Length: 3\r\n\r\nabcEXTRA";
        let response = parse_response(sized, 100).unwrap();
        assert_eq!(
            (response.status, response.body.as_slice()),
            (404, &b"abc"[..])
        );
        assert!(response.ok("thing").unwrap_err().contains("HTTP 404"));
        assert!(
            parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nabc", 100)
                .unwrap_err()
                .contains("3 of 9")
        );
        assert!(parse_response(b"HTTP/1.1 200 OK\r\n\r\n0123456789", 5)
            .unwrap_err()
            .contains("larger than 5"));
        assert!(parse_response(b"SSH-2.0\r\n\r\n", 5).is_err());
    }

    #[test]
    fn a_proxy_address_keeps_ipv6_brackets() {
        let address = |value| proxy_from(Some(value)).unwrap().unwrap().address();
        assert_eq!(address("socks5h://[::1]:9050"), "[::1]:9050");
        assert_eq!(address("socks5://tor.lan:9150"), "tor.lan:9150");
        assert_eq!(address("socks5h://127.0.0.1:9050"), "127.0.0.1:9050");
    }

    #[test]
    fn a_proxy_setting_is_socks5_or_socks5h_with_a_port() {
        let proxy = |host: &str, port, remote_names| {
            Ok(Some(Proxy {
                host: host.into(),
                port,
                remote_names,
            }))
        };
        assert_eq!(proxy_from(None), Ok(None));
        assert_eq!(proxy_from(Some("  ")), Ok(None));
        assert_eq!(
            proxy_from(Some("socks5h://127.0.0.1:9050")),
            proxy("127.0.0.1", 9050, true)
        );
        assert_eq!(
            proxy_from(Some("socks5://tor.lan:9150/")),
            proxy("tor.lan", 9150, false)
        );
        assert_eq!(
            proxy_from(Some("socks5h://[::1]:9050")),
            proxy("::1", 9050, true)
        );
        assert_eq!(
            proxy_from(Some("socks5h://[fe80:0:0:0:0:0:0:1]:1")),
            proxy("fe80:0:0:0:0:0:0:1", 1, true)
        );
        assert_eq!(
            proxy_from(Some("socks5h://h:65535")),
            proxy("h", 65535, true)
        );
        for bad in [
            "127.0.0.1:9050",
            "http://127.0.0.1:9050",
            "socks4://127.0.0.1:9050",
            "socks5h://127.0.0.1",
            "socks5h://:9050",
            "socks5h://127.0.0.1:0",
            "socks5h://127.0.0.1:65536",
            "socks5h://user@127.0.0.1:9050",
            "socks5h://::1:9050",
            "socks5h://[not-ip]:9050",
        ] {
            assert!(proxy_from(Some(bad)).is_err(), "{bad}");
        }
    }

    /// Reads from `answer` and keeps what is written.
    struct Scripted {
        answer: io::Cursor<Vec<u8>>,
        sent: Vec<u8>,
    }

    impl Read for Scripted {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.answer.read(buffer)
        }
    }

    impl Write for Scripted {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.sent.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn scripted(answer: &[u8]) -> Scripted {
        Scripted {
            answer: io::Cursor::new(answer.to_vec()),
            sent: Vec::new(),
        }
    }

    /// Accepted, and the proxy bound an IPv4 address.
    const GRANTED: [u8; 12] = [5, 0, 5, 0, 0, 1, 0, 0, 0, 0, 0, 0];

    #[test]
    fn a_socks5_host_name_carries_255_bytes_and_not_256() {
        let name = "a".repeat(SOCKS_NAME_MAX);
        let mut stream = scripted(&GRANTED);
        socks5_connect(&mut stream, &name, 443).unwrap();
        assert_eq!(&stream.sent[..3], [5, 1, 0]);
        assert_eq!(&stream.sent[3..8], [5, 1, 0, 3, 255]);
        assert_eq!(stream.sent.len(), 3 + 5 + 255 + 2);
        assert_eq!(&stream.sent[stream.sent.len() - 2..], 443u16.to_be_bytes());
        let mut stream = scripted(&GRANTED);
        let error = socks5_connect(&mut stream, &format!("{name}a"), 443).unwrap_err();
        assert!(error.contains("1 to 255 bytes"), "{error}");
        // Only the greeting went out; the over-long name never did.
        assert_eq!(stream.sent, [5, 1, 0]);
        // Addresses go as addresses.
        let mut stream = scripted(&GRANTED);
        socks5_connect(&mut stream, "192.0.2.7", 80).unwrap();
        assert_eq!(&stream.sent[3..], [5, 1, 0, 1, 192, 0, 2, 7, 0, 80]);
        let mut stream = scripted(&GRANTED);
        socks5_connect(&mut stream, "2001:db8::1", 80).unwrap();
        assert_eq!(&stream.sent[3..7], [5, 1, 0, 4]);
        assert_eq!(stream.sent.len(), 3 + 4 + 16 + 2);
    }

    #[test]
    fn a_socks5_proxy_that_wants_a_login_or_refuses_stops_the_request() {
        let error = socks5_connect(&mut scripted(&[5, 0xff]), "github.com", 443).unwrap_err();
        assert!(error.contains("login"), "{error}");
        let error =
            socks5_connect(&mut scripted(&[5, 0, 5, 5, 0, 1]), "github.com", 443).unwrap_err();
        assert!(error.contains("refused github.com:443 (code 5)"), "{error}");
        let error =
            socks5_connect(&mut scripted(&[5, 0, 4, 0, 0, 1]), "github.com", 443).unwrap_err();
        assert!(error.contains("not a SOCKS5 answer"), "{error}");
        // A proxy that closes early is an error, not a hang.
        assert!(socks5_connect(&mut scripted(&[5, 0, 5, 0]), "github.com", 443).is_err());
        // The bound address may be a name: its length byte is honoured.
        let mut answer = vec![5, 0, 5, 0, 0, 3, 4];
        answer.extend(b"tor1");
        answer.extend([0, 0]);
        socks5_connect(&mut scripted(&answer), "github.com", 443).unwrap();
    }

    /// A SOCKS5 proxy on 127.0.0.1 that sends every connection to
    /// `127.0.0.1:upstream` and reports the host and port each asked for.
    fn socks_proxy(upstream: u16) -> (u16, mpsc::Receiver<(String, u16)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(mut client) = client else { return };
                let mut greeting = [0u8; 3];
                client.read_exact(&mut greeting).unwrap();
                client.write_all(&[5, 0]).unwrap();
                let mut head = [0u8; 4];
                client.read_exact(&mut head).unwrap();
                let host = match head[3] {
                    1 => {
                        let mut ip = [0u8; 4];
                        client.read_exact(&mut ip).unwrap();
                        std::net::Ipv4Addr::from(ip).to_string()
                    }
                    3 => {
                        let mut length = [0u8; 1];
                        client.read_exact(&mut length).unwrap();
                        let mut name = vec![0u8; usize::from(length[0])];
                        client.read_exact(&mut name).unwrap();
                        String::from_utf8(name).unwrap()
                    }
                    other => panic!("address type {other}"),
                };
                let mut asked = [0u8; 2];
                client.read_exact(&mut asked).unwrap();
                send.send((host, u16::from_be_bytes(asked))).unwrap();
                let server = TcpStream::connect(("127.0.0.1", upstream)).unwrap();
                client.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).unwrap();
                let (mut up_read, mut up_write) = (server.try_clone().unwrap(), server);
                let (mut down_read, mut down_write) = (client.try_clone().unwrap(), client);
                std::thread::spawn(move || {
                    let _ = io::copy(&mut down_read, &mut up_write);
                    let _ = up_write.shutdown(std::net::Shutdown::Write);
                });
                let _ = io::copy(&mut up_read, &mut down_write);
                // The server closed: close the client too (its clone above
                // still holds the socket open).
                let _ = down_write.shutdown(std::net::Shutdown::Both);
            }
        });
        (port, receive)
    }

    fn with_proxy<T>(proxy: Option<Proxy>, run: impl FnOnce() -> T) -> T {
        TEST_PROXY.with(|test| *test.borrow_mut() = Some(proxy));
        let out = run();
        TEST_PROXY.with(|test| *test.borrow_mut() = None);
        out
    }

    #[test]
    fn requests_go_through_the_socks5_proxy_and_this_computer_stays_direct() {
        let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndata".to_vec();
        let upstream = serve(vec![answer.clone(), answer.clone()]);
        let (socks, asked) = socks_proxy(upstream);
        let through = |remote_names| Proxy {
            host: "127.0.0.1".into(),
            port: socks,
            remote_names,
        };
        // socks5h: the name goes to the proxy, never to a lookup here.
        let response = with_proxy(Some(through(true)), || {
            get(
                "http://releases.pickaxe.invalid:8080/asset",
                "*/*",
                100,
                Duration::from_secs(5),
            )
        })
        .unwrap();
        assert_eq!(response.body, b"data");
        assert_eq!(
            asked.recv_timeout(Duration::from_secs(5)).unwrap(),
            ("releases.pickaxe.invalid".to_owned(), 8080)
        );
        // An address goes through as an address.
        let response = with_proxy(Some(through(false)), || {
            get("http://192.0.2.9/asset", "*/*", 100, Duration::from_secs(5))
        })
        .unwrap();
        assert_eq!(response.body, b"data");
        assert_eq!(
            asked.recv_timeout(Duration::from_secs(5)).unwrap(),
            ("192.0.2.9".to_owned(), 80)
        );
        // This computer is reached directly, proxy or not.
        let direct = serve(vec![answer]);
        let response = with_proxy(Some(through(true)), || {
            get(
                &format!("http://127.0.0.1:{direct}/api"),
                "*/*",
                100,
                Duration::from_secs(5),
            )
        })
        .unwrap();
        assert_eq!(response.body, b"data");
        assert!(asked.recv_timeout(Duration::from_millis(300)).is_err());
        // A proxy that does not answer stops the request: no direct try.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = closed.local_addr().unwrap().port();
        drop(closed);
        let error = with_proxy(
            Some(Proxy {
                host: "127.0.0.1".into(),
                port: dead,
                remote_names: true,
            }),
            || get("http://192.0.2.9/asset", "*/*", 100, Duration::from_secs(2)),
        )
        .unwrap_err();
        assert!(error.contains("SOCKS5 proxy 127.0.0.1"), "{error}");
    }

    #[test]
    fn get_follows_a_redirect_to_the_file() {
        let port = serve(vec![
            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/file\r\nContent-Length: 0\r\n\r\n"
                .to_vec(),
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndata".to_vec(),
        ]);
        let response = get(
            &format!("http://127.0.0.1:{port}/asset"),
            "*/*",
            100,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(response.body, b"data");
    }
}

#[cfg(test)]
mod preparation_tests {
    use super::*;

    #[test]
    fn preparation_transport_requires_tls_or_literal_loopback_and_never_logs_login() {
        assert!(validate_preparation_url("https://pool.example/jd_prepare").is_ok());
        assert!(validate_preparation_url("http://127.0.0.1:8000/jd_prepare").is_ok());
        assert!(validate_preparation_url("http://[::1]:8000/jd_prepare").is_ok());
        assert!(validate_preparation_url("http://pool.example/jd_prepare").is_err());
        assert!(validate_preparation_url("http://127.0.0.1.example/jd_prepare").is_err());
        let error =
            validate_preparation_url("https://owner:secret@pool.example/jd_prepare").unwrap_err();
        assert!(!error.contains("secret"));
        assert!(validate_preparation_url("https://pool.example/jd_prepare\r\nOther: bad").is_err());
    }

    #[test]
    fn preparation_never_follows_redirects_or_sends_an_oversized_body() {
        let port=tests::serve(vec![b"HTTP/1.1 307 Redirect\r\nLocation: https://other.example/\r\nContent-Length: 0\r\n\r\n".to_vec()]);
        let response = post_json(
            &format!("http://127.0.0.1:{port}/jd_prepare"),
            b"{}",
            100,
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(response.status, 307);
        assert!(post_json(
            "http://127.0.0.1:1/jd_prepare",
            &vec![0; 8193],
            100,
            Duration::from_secs(1)
        )
        .unwrap_err()
        .contains("too large"));
    }

    /// A helper on 127.0.0.1 that reads one request, then either says
    /// nothing or sends a byte every 50 ms, for 3 s.
    fn slow_helper(trickle: bool) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer);
            let until = Instant::now() + Duration::from_secs(3);
            if trickle {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n");
            }
            while Instant::now() < until {
                if trickle && stream.write_all(b"X").is_err() {
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
        });
        port
    }

    // What: a helper that answers nothing, or a byte at a time, fails the
    // preparation at its one deadline, not a wait per read.
    // Look here if: Budget or Bounded changes.
    #[test]
    fn a_silent_or_trickling_helper_fails_at_the_one_deadline() {
        for trickle in [false, true] {
            let port = slow_helper(trickle);
            let start = Instant::now();
            let error = post_json(
                &format!("http://127.0.0.1:{port}/jd_prepare"),
                b"{}",
                100_000,
                Duration::from_millis(400),
            )
            .unwrap_err();
            let took = start.elapsed();
            assert!(error.contains("failed"), "{error}");
            assert!(
                took >= Duration::from_millis(350) && took < Duration::from_millis(2500),
                "trickle={trickle}: {took:?}"
            );
        }
    }

    // What: a name lookup that hangs is abandoned at the request's deadline;
    // a literal address needs no lookup.
    // Look here if: lookup_within or addresses changes.
    #[test]
    fn a_hung_name_lookup_ends_at_the_deadline() {
        let start = Instant::now();
        let error = lookup_within(start + Duration::from_millis(150), || {
            thread::sleep(Duration::from_secs(2));
            Ok(Vec::new())
        })
        .unwrap_err();
        assert!(error.contains("in time"), "{error}");
        assert!(start.elapsed() < Duration::from_millis(1500));
        let found = lookup_within(Instant::now() + Duration::from_secs(1), || {
            Ok(vec!["127.0.0.1:9".parse().unwrap()])
        })
        .unwrap();
        assert_eq!(found, vec!["127.0.0.1:9".parse::<SocketAddr>().unwrap()]);
        assert_eq!(
            addresses("::1", 80, Budget::Until(Instant::now())).unwrap(),
            vec!["[::1]:80".parse::<SocketAddr>().unwrap()]
        );
    }
}
