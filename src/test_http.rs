//! A configurable HTTP/1.1 loopback server for tests. It speaks keep-alive, serves a
//! deterministic patterned body for any path, and records every request.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

/// How long a stalled response waits for a request to take part of its range.
const STALL_LIMIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeSupport {
    /// Single ranges answer 206; an unsatisfiable range answers 416.
    Honour,
    /// `Range` is ignored and the full body answers 200.
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EtagKind {
    Strong,
    Weak,
    Absent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetryAfter {
    Seconds(u64),
    HttpDate(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverLimit {
    /// Answers 503 and closes the connection.
    Unavailable(Option<RetryAfter>),
    /// Closes the socket without reading the request, which resets the connection when the
    /// request has already arrived.
    Reset,
}

/// Cuts the connection after `after_bytes` body bytes on each of the first `responses`
/// responses that carry a longer body.
#[derive(Clone, Copy, Debug)]
pub struct CutBody {
    pub after_bytes: u64,
    pub responses: usize,
}

/// How many requests the server admits. A refused request is answered `status` with an empty
/// body.
#[derive(Clone, Debug)]
pub struct RequestLimit {
    pub kind: Limit,
    pub status: u16,
    /// A refusal carries `Retry-After` with the whole seconds, rounded up, until the limit admits
    /// a request again: one second for `Limit::InFlight`, which cannot know.
    pub retry_after: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum Limit {
    /// An admitted request takes a token. Tokens come back at `rate` per second up to `burst`,
    /// and the bucket starts full. A refused request takes none.
    TokenBucket { rate: f64, burst: f64 },
    /// At most `requests` in any `window`, refused requests counted too.
    SlidingWindow { requests: usize, window: Duration },
    /// At most `requests` admitted in each `window`, the windows following each other from the
    /// first request on.
    FixedWindow { requests: usize, window: Duration },
    /// At most `requests` admitted requests are answered at once.
    InFlight { requests: usize },
}

/// One scripted answer with an empty body. The script is consumed in order, one entry per
/// request of any method, before normal service resumes.
#[derive(Clone, Debug)]
pub struct Scripted {
    pub status: u16,
    pub retry_after: Option<RetryAfter>,
}

/// `from` redirects to `target`, which serves normally for its first
/// `target_requests_before_403` requests and answers 403 afterwards. Once the target has
/// refused a request, `from` redirects to `fresh_target`, which serves normally.
#[derive(Clone, Debug)]
pub struct Redirect {
    pub from: String,
    pub target: String,
    pub fresh_target: String,
    pub target_requests_before_403: usize,
}

/// A fixed answer for one path, served instead of the patterned body to any method.
#[derive(Clone, Debug)]
pub struct Document {
    pub path: String,
    pub status: u16,
    /// Header lines, such as `Location: /elsewhere`.
    pub headers: Vec<String>,
    pub body: Vec<u8>,
    /// Sent without `Content-Length`; the closing connection ends the body.
    pub unframed: bool,
}

/// What one signed address allows: it answers normally for `lifetime` after it was issued and
/// for `requests` requests, then as expired (see `Config::expiry`).
#[derive(Clone, Copy, Debug)]
pub struct Validity {
    pub lifetime: Duration,
    pub requests: usize,
}

/// A request for `from` is answered 302 to a new signed address, as a download link that leads to a
/// time-limited storage address is. The k-th address issued (from 0) has the k-th `validity`; the
/// last entry applies to every later one. The address names its own deadline, so any server that
/// has `expiry` set can tell when it has passed.
#[derive(Clone, Debug)]
pub struct Signing {
    pub from: String,
    /// Scheme and authority of the server that serves the addresses; empty for this server.
    pub origin: String,
    pub validity: Vec<Validity>,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub size: u64,
    pub ranges: RangeSupport,
    pub accept_ranges_header: bool,
    /// `Content-Length` of the `HEAD` answer when it should differ from the body size.
    pub head_content_length: Option<u64>,
    pub head_not_allowed: bool,
    /// The `HEAD` answer carries this `ETag` instead of the one a `GET` gets.
    pub head_etag: Option<String>,
    /// The `HEAD` answer carries no validators and no `Content-Length`.
    pub head_bare: bool,
    /// A `HEAD` is read and the connection is then closed without an answer, as a server that
    /// cannot handle the method does. The request is logged with status 0 and no answer time.
    pub head_dropped: bool,
    /// A `HEAD` is read and then never answered, as a server that swallows the method does: the
    /// connection stays silent until the client closes it or `STALL_LIMIT` has passed. The
    /// request is logged with status 0 and no answer time.
    pub head_hung: bool,
    /// Without it a `GET` answer has no `Content-Length` and its body ends with the connection.
    pub get_length_header: bool,
    /// A 206 answer has no `Content-Length` and its body ends with the connection.
    pub partial_unframed: bool,
    pub etag: EtagKind,
    /// Every request gets its own ETag for the same body.
    pub vary_etag: bool,
    pub last_modified: bool,
    /// Requests from this index on (counting every request, from 0) get the second body
    /// version and its validators.
    pub switch_version_after: Option<usize>,
    /// Requests from the n-th `HEAD` (counting from 0) on get the second body version and its
    /// validators. Every pass of a download opens with a `HEAD`, so this separates passes
    /// whatever else is requested in between.
    pub switch_version_at_head: Option<usize>,
    /// A `Range` request is answered 206 whatever its `If-Range` says.
    pub ignore_if_range: bool,
    /// A 206 answer to a request with `If-Range` carries no `ETag` and no `Last-Modified`.
    pub partial_without_validators: bool,
    /// A 206 answer to a request with `If-Range` carries no `ETag` but keeps `Last-Modified`.
    pub partial_without_etag: bool,
    /// Both body versions carry the first version's `Last-Modified`.
    pub last_modified_fixed: bool,
    /// Bytes per second on every connection.
    pub throttle: Option<u64>,
    /// Bytes per second on the k-th admitted connection (from 0, counted in the order the log
    /// records their first requests) whose first request is a GET with a `Range` starting
    /// above 0, replacing `throttle` there. Probes, refused connections and connections that
    /// start otherwise do not count.
    pub slow_connection: Option<(usize, u64)>,
    /// The body of the k-th connection, counted as for `slow_connection`, stops after this many
    /// bytes. It goes on once a request for a range that starts inside the body arrives, the
    /// client closes the connection, or `STALL_LIMIT` has passed.
    pub stall: Option<(usize, u64)>,
    /// A stalled body, once a request takes part of its range, goes on only up to the start of
    /// that part and then stays silent until the client closes the connection or `STALL_LIMIT`
    /// has passed.
    pub hold_at_takeover: bool,
    /// A `GET` with a `Range` header, the probe among them, is answered only after this long,
    /// so that the first byte of every ranged response is late.
    pub first_byte_delay: Option<Duration>,
    /// A `GET` whose `Range` starts at or after the offset is answered after the duration
    /// instead of `first_byte_delay`.
    pub late_first_byte_from: Option<(u64, Duration)>,
    /// The first request on every connection, whatever it asks for, is answered only after this
    /// long, as if the connection took that long to set up; later requests on it are not held
    /// back.
    pub connection_delay: Option<Duration>,
    /// Every answer, a refusal under `limit` too, is sent only after this long, as a distant
    /// server's answers come.
    pub latency: Option<Duration>,
    /// The first this many bytes of a body without a stall are sent at once, and `throttle` and
    /// `slow_connection` pace only what follows.
    pub burst: u64,
    pub max_connections: Option<usize>,
    pub over_limit: OverLimit,
    /// Applies to every request on an admitted connection, before anything else answers it.
    pub limit: Option<RequestLimit>,
    pub cut_body: Option<CutBody>,
    /// Each cut response lets this many more body bytes through than the one before it.
    pub cut_growth: u64,
    /// Only responses whose body starts at or after this offset are cut.
    pub cut_from: u64,
    /// The ETag changes after every this many `HEAD` requests, so that the requests of one
    /// attempt (a `HEAD` and the transfers after it) share a tag.
    pub etag_rotation_heads: Option<usize>,
    pub scripted: Vec<Scripted>,
    pub redirect: Option<Redirect>,
    pub signing: Option<Signing>,
    /// A request for a signed address that has expired is answered with this status and no body;
    /// a redirect leads to `/login`.
    pub expiry: Option<u16>,
    /// The signed addresses issued from this ordinal on answer as a web page (text/html).
    pub signed_pages_from: Option<usize>,
    /// The signed addresses issued from this ordinal on name this origin instead of the signing one.
    pub signed_origin_from: Option<(usize, String)>,
    /// A `GET` for `bytes=0-0` is answered 206 with its `Content-Range` and no body.
    pub bodiless_probe: bool,
    /// Every `GET`, and every `HEAD` unless `head_not_redirected` is set, is answered 302 to this
    /// address, which can name another server.
    pub redirect_to: Option<String>,
    pub head_not_redirected: bool,
    /// `Content-Type` of every `HEAD` and `GET` answer that carries the file's headers.
    pub content_type: Option<String>,
    /// Requests from this index on (counting every request, from 0) answer with this
    /// `Content-Type` instead of `content_type`.
    pub content_type_from: Option<(usize, String)>,
    /// `Content-Disposition` of every such answer.
    pub content_disposition: Option<String>,
    /// The first bytes of every body version, in place of the pattern's.
    pub body_start: Vec<u8>,
    /// Header lines added to every `HEAD` and `GET` answer that carries the file's headers.
    pub extra_headers: Vec<String>,
    /// Header lines added to the `HEAD` answer only.
    pub head_extra_headers: Vec<String>,
    /// The n-th `HEAD` (from 0) is answered with this status and no body when its entry is
    /// `Some`; the others are served as usual.
    pub head_statuses: Vec<Option<u16>>,
    /// The requests with these indexes (counting every request, from 0) are answered with the
    /// status beside them and no body.
    pub statuses: Vec<(usize, u16)>,
    /// From the n-th `HEAD` (counting from 1) on, a `GET` for a range other than `bytes=0-0` is
    /// answered with the status beside it and no body.
    pub ranges_refused: Option<(usize, u16)>,
    /// Like `ranges_refused`, for every `GET` but one for `bytes=0-0`.
    pub bodies_refused: Option<(usize, u16)>,
    /// The requests with this index (counting every request, from 0) and above get no answer: the
    /// connection is closed.
    pub gone_from: Option<usize>,
    /// The connection stays open after a request that asks for it to be closed, and the answer
    /// does not say so.
    pub ignores_close: bool,
    /// Header lines are sent with one byte per character (ISO-8859-1) instead of as UTF-8.
    pub latin1_headers: bool,
    pub documents: Vec<Document>,
    /// A request for a digest file (see `Server::lookups`) is answered only after this long.
    pub lookup_delay: Option<Duration>,
    /// Request headers copied into the log, matched case-insensitively.
    pub logged_headers: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            size: 0,
            ranges: RangeSupport::Honour,
            accept_ranges_header: true,
            head_content_length: None,
            head_not_allowed: false,
            head_etag: None,
            head_bare: false,
            head_dropped: false,
            head_hung: false,
            get_length_header: true,
            partial_unframed: false,
            etag: EtagKind::Strong,
            vary_etag: false,
            last_modified: true,
            switch_version_after: None,
            switch_version_at_head: None,
            ignore_if_range: false,
            partial_without_validators: false,
            partial_without_etag: false,
            last_modified_fixed: false,
            throttle: None,
            slow_connection: None,
            stall: None,
            hold_at_takeover: false,
            first_byte_delay: None,
            late_first_byte_from: None,
            connection_delay: None,
            latency: None,
            burst: 0,
            max_connections: None,
            over_limit: OverLimit::Unavailable(None),
            limit: None,
            cut_body: None,
            cut_growth: 0,
            cut_from: 0,
            etag_rotation_heads: None,
            scripted: Vec::new(),
            redirect: None,
            signing: None,
            expiry: None,
            signed_pages_from: None,
            signed_origin_from: None,
            bodiless_probe: false,
            redirect_to: None,
            head_not_redirected: false,
            content_type: None,
            content_type_from: None,
            content_disposition: None,
            body_start: Vec::new(),
            extra_headers: Vec::new(),
            head_extra_headers: Vec::new(),
            head_statuses: Vec::new(),
            statuses: Vec::new(),
            ranges_refused: None,
            bodies_refused: None,
            gone_from: None,
            ignores_close: false,
            latin1_headers: false,
            documents: Vec::new(),
            lookup_delay: None,
            logged_headers: vec!["authorization".into(), "cookie".into(), "referer".into()],
        }
    }
}

/// One received request and the status it was answered with.
#[derive(Clone, Debug)]
pub struct Logged {
    /// Index of the TCP connection, from 0 in accept order.
    pub connection: usize,
    pub method: String,
    pub path: String,
    pub range: Option<String>,
    pub if_range: Option<String>,
    pub headers: Vec<(String, String)>,
    pub status: u16,
    pub body_cut: bool,
    /// When the request arrived, and when its answer went out, after every delay the
    /// configuration adds; `None` until then.
    pub arrived: Instant,
    pub answered: Option<Instant>,
}

impl Logged {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

struct Shared {
    config: Config,
    requests: AtomicUsize,
    cuts: AtomicUsize,
    heads: AtomicUsize,
    head_requests: AtomicUsize,
    scripted: AtomicUsize,
    target_requests: AtomicUsize,
    /// Signed addresses issued so far.
    signed: AtomicUsize,
    /// Requests seen per signed address, by the number in the address.
    signed_uses: Mutex<HashMap<u64, usize>>,
    ranged_connections: AtomicUsize,
    /// Silent bodies that ended because the client closed the connection.
    abandoned: AtomicUsize,
    /// Index of the first request that gets the second body version.
    switch_from: AtomicUsize,
    open: AtomicUsize,
    body_bytes: AtomicU64,
    stop: AtomicBool,
    log: Mutex<Vec<Logged>>,
    sockets: Mutex<Vec<TcpStream>>,
    limiter: Mutex<Limiter>,
}

/// What `Config::limit` has counted so far. Its times are given, so that a test can also run it
/// on a virtual clock.
pub struct Limiter {
    tokens: f64,
    /// When `tokens` was last brought up to date.
    updated: Instant,
    /// The times of the requests in the sliding window.
    arrivals: VecDeque<Instant>,
    /// When the first fixed window began, and how many requests it and the current window admitted.
    windows: Option<(Instant, u64, usize)>,
    in_flight: usize,
}

impl Limiter {
    /// Starts counting `limit` at `now`; a token bucket starts full.
    pub fn new(limit: Option<Limit>, now: Instant) -> Self {
        let tokens = match limit {
            Some(Limit::TokenBucket { burst, .. }) => burst,
            _ => 0.0,
        };
        Self {
            tokens,
            updated: now,
            arrivals: VecDeque::new(),
            windows: None,
            in_flight: 0,
        }
    }

    /// Admits a request now, or tells how long until the limit admits one.
    pub fn admit(&mut self, limit: Limit, now: Instant) -> Result<(), Duration> {
        match limit {
            Limit::TokenBucket { rate, burst } => {
                self.tokens = (self.tokens + rate * now.duration_since(self.updated).as_secs_f64())
                    .min(burst);
                self.updated = now;
                if self.tokens < 1.0 {
                    return Err(Duration::from_secs_f64((1.0 - self.tokens) / rate));
                }
                self.tokens -= 1.0;
            }
            Limit::SlidingWindow { requests, window } => {
                while self
                    .arrivals
                    .front()
                    .is_some_and(|at| now.duration_since(*at) >= window)
                {
                    self.arrivals.pop_front();
                }
                self.arrivals.push_back(now);
                let counted = self.arrivals.len();
                if counted > requests {
                    // Admitted again once all but `requests - 1` of the counted ones have left.
                    let leaves = self.arrivals[counted - requests] + window;
                    return Err(leaves.saturating_duration_since(now));
                }
            }
            Limit::FixedWindow { requests, window } => {
                let (first, current, admitted) = self.windows.get_or_insert((now, 0, 0));
                let index = (now.duration_since(*first).as_nanos() / window.as_nanos()) as u64;
                if index != *current {
                    (*current, *admitted) = (index, 0);
                }
                if *admitted >= requests {
                    let ends = *first + window * (index as u32 + 1);
                    return Err(ends.saturating_duration_since(now));
                }
                *admitted += 1;
            }
            Limit::InFlight { requests } => {
                if self.in_flight >= requests {
                    return Err(Duration::from_secs(1));
                }
                self.in_flight += 1;
            }
        }
        Ok(())
    }

    /// Gives back the `Limit::InFlight` place of an admitted request that has been answered.
    pub fn answered(&mut self) {
        self.in_flight -= 1;
    }
}

/// The `Retry-After` of a refusal whose limit admits a request again after `wait`: whole
/// seconds, rounded up.
pub fn retry_after_seconds(wait: Duration) -> u64 {
    wait.as_secs() + u64::from(wait.subsec_nanos() > 0)
}

/// Gives an admitted request's `Limit::InFlight` place back once it has been answered.
struct InFlight<'a>(Option<&'a Shared>);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if let Some(shared) = self.0 {
            shared.limiter.lock().unwrap().answered();
        }
    }
}

pub struct Server {
    address: SocketAddr,
    shared: Arc<Shared>,
    accept: Option<thread::JoinHandle<()>>,
}

impl Server {
    pub fn start(config: Config) -> Self {
        Self::start_on(TcpListener::bind("127.0.0.1:0").unwrap(), config)
    }

    /// Serves on `listener`, so that another server can be given this one's address before it
    /// starts.
    pub fn start_on(listener: TcpListener, config: Config) -> Self {
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let switch_from = AtomicUsize::new(config.switch_version_after.unwrap_or(usize::MAX));
        let shared = Arc::new(Shared {
            limiter: Mutex::new(Limiter::new(
                config.limit.as_ref().map(|limit| limit.kind),
                Instant::now(),
            )),
            config,
            switch_from,
            requests: AtomicUsize::new(0),
            cuts: AtomicUsize::new(0),
            heads: AtomicUsize::new(0),
            head_requests: AtomicUsize::new(0),
            scripted: AtomicUsize::new(0),
            target_requests: AtomicUsize::new(0),
            signed: AtomicUsize::new(0),
            signed_uses: Mutex::new(HashMap::new()),
            ranged_connections: AtomicUsize::new(0),
            abandoned: AtomicUsize::new(0),
            open: AtomicUsize::new(0),
            body_bytes: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            log: Mutex::new(Vec::new()),
            sockets: Mutex::new(Vec::new()),
        });
        let accept = {
            let shared = shared.clone();
            thread::spawn(move || accept_loop(listener, shared))
        };
        Self {
            address,
            shared,
            accept: Some(accept),
        }
    }

    /// The address of `path`, which starts with `/`.
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    /// Every request except the lookups of digest files, which `lookups` lists: a download of a
    /// file of at least 1 MiB ends with them, and they are no part of its own traffic.
    pub fn log(&self) -> Vec<Logged> {
        let mut log = self.requests();
        log.retain(|entry| !is_lookup(&entry.path));
        log
    }

    /// The requests for `.sha256` and `SHA256SUMS` files.
    pub fn lookups(&self) -> Vec<Logged> {
        let mut log = self.requests();
        log.retain(|entry| is_lookup(&entry.path));
        log
    }

    /// Every request, in the order the server answered them.
    pub fn requests(&self) -> Vec<Logged> {
        self.shared.log.lock().unwrap().clone()
    }

    /// Every request from now on gets the second body version and its validators.
    pub fn switch_version_now(&self) {
        let seen = self.shared.requests.load(Ordering::Acquire);
        self.shared.switch_from.store(seen, Ordering::Release);
    }

    /// Body bytes written to sockets so far, whether or not the client read them.
    pub fn body_bytes_sent(&self) -> u64 {
        self.shared.body_bytes.load(Ordering::Acquire)
    }

    /// How many bodies that `hold_at_takeover` left silent ended because the client closed the
    /// connection rather than because `STALL_LIMIT` passed.
    pub fn abandoned_holds(&self) -> usize {
        self.shared.abandoned.load(Ordering::Acquire)
    }

    /// Blocks until every connection has closed and no request has arrived for a moment, so
    /// that the log holds every request the client sent before it stopped.
    pub fn wait_idle(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = usize::MAX;
        let mut settled = 0;
        while settled < 3 {
            let requests = self.shared.requests.load(Ordering::Acquire);
            if self.shared.open.load(Ordering::Acquire) == 0 && requests == seen {
                settled += 1;
            } else {
                settled = 0;
            }
            seen = requests;
            assert!(Instant::now() < deadline, "the server never went idle");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
        for socket in self.shared.sockets.lock().unwrap().iter() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

fn is_lookup(path: &str) -> bool {
    path.ends_with(".sha256") || path.ends_with("/SHA256SUMS")
}

/// The byte at `offset` of body `version` (1 or 2). Every offset differs between versions.
fn pattern_byte(version: u8, offset: u64) -> u8 {
    ((offset ^ (offset >> 17))
        .wrapping_add(u64::from(version))
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        >> 56) as u8
}

fn fill(version: u8, offset: u64, out: &mut [u8]) {
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = pattern_byte(version, offset + index as u64);
    }
}

pub fn pattern(version: u8, size: u64) -> Vec<u8> {
    let mut body = vec![0; size as usize];
    fill(version, 0, &mut body);
    body
}

pub fn pattern_sha256(version: u8, size: u64) -> String {
    let mut hasher = Sha256::new();
    let mut chunk = vec![0; 1 << 20];
    let mut offset = 0;
    while offset < size {
        let length = (size - offset).min(chunk.len() as u64) as usize;
        fill(version, offset, &mut chunk[..length]);
        hasher.update(&chunk[..length]);
        offset += length as u64;
    }
    hex::encode(hasher.finalize())
}

/// A `Repr-Digest` header line (RFC 9530) that states the SHA-256 of `size` bytes of body
/// `version`.
pub fn repr_digest_header(version: u8, size: u64) -> String {
    let digest = hex::decode(pattern_sha256(version, size)).unwrap();
    format!("Repr-Digest: sha-256=:{}:", STANDARD.encode(digest))
}

/// A loopback server that answers the first connection with plain text instead of a TLS
/// handshake, so an `https` request to the returned address fails in the handshake. The thread
/// ends with that connection.
pub fn tls_refuser() -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = stream.read(&mut [0u8; 1024]);
        let _ = stream.write_all(b"HTTP/1.0 400 Bad Request\r\n\r\nnot a TLS server");
        let _ = stream.flush();
    });
    (format!("https://{address}/"), server)
}

pub fn file_sha256(path: &Path) -> String {
    let mut file = File::open(path).unwrap();
    let mut hasher = Sha256::new();
    let mut chunk = vec![0; 1 << 20];
    loop {
        let read = file.read(&mut chunk).unwrap();
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    hex::encode(hasher.finalize())
}

/// A deterministic generator for tests that vary their input: a seed gives the same numbers on
/// every run.
pub struct Sequence(u64);

impl Sequence {
    pub fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A number below `bound`, which must not be 0.
    pub fn below(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }
}

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        // Tests that start together with the same label must not share a directory.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ssdownload-loopback-{label}-{}-{stamp}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    let mut next_connection = 0;
    while !shared.stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                let _ = stream.set_nodelay(true);
                let connection = next_connection;
                next_connection += 1;
                let open = shared.open.fetch_add(1, Ordering::AcqRel) + 1;
                let over_limit = shared
                    .config
                    .max_connections
                    .is_some_and(|maximum| open > maximum);
                if over_limit && shared.config.over_limit == OverLimit::Reset {
                    shared.open.fetch_sub(1, Ordering::AcqRel);
                    drop(stream);
                    continue;
                }
                if let Ok(registered) = stream.try_clone() {
                    shared.sockets.lock().unwrap().push(registered);
                }
                let shared = shared.clone();
                thread::spawn(move || {
                    serve(&shared, stream, connection, over_limit);
                    shared.open.fetch_sub(1, Ordering::AcqRel);
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(_) => break,
        }
    }
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn read_request(reader: &mut BufReader<TcpStream>) -> Option<Request> {
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut headers = Vec::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            return Some(Request {
                method,
                path,
                headers,
            });
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
}

fn serve(shared: &Shared, stream: TcpStream, connection: usize, over_limit: bool) {
    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader_stream);
    let mut stream = stream;
    let mut place = None;
    while let Some(request) = read_request(&mut reader) {
        if !answer(
            shared,
            &mut stream,
            connection,
            &request,
            over_limit,
            &mut place,
        ) {
            break;
        }
    }
    let _ = stream.shutdown(Shutdown::Write);
}

/// Where a range request starts.
fn range_start(spec: &str) -> Option<u64> {
    spec.strip_prefix("bytes=")?
        .split('-')
        .next()?
        .trim()
        .parse()
        .ok()
}

/// Judged on an admitted connection's first request: its place, from 0, among the connections
/// that start with a GET whose range begins above 0; `None` for any other connection.
fn ranged_place(shared: &Shared, request: &Request) -> Option<usize> {
    let above_zero = request.method == "GET"
        && request
            .header("range")
            .and_then(range_start)
            .is_some_and(|start| start > 0);
    above_zero.then(|| shared.ranged_connections.fetch_add(1, Ordering::AcqRel))
}

/// Whether the client has closed a non-blocking connection.
fn closed_by_client(stream: &TcpStream) -> bool {
    match stream.peek(&mut [0]) {
        Ok(0) => true,
        Err(error) => error.kind() != std::io::ErrorKind::WouldBlock,
        Ok(_) => false,
    }
}

/// Holds a response, whose body is `start..end` and whose request is logged at `position`, until
/// another request has been logged for a range that starts inside the body, or `STALL_LIMIT` has
/// passed. Returns where the part taken starts, or `end` after the limit; `None` when the client
/// closed the connection meanwhile.
fn wait_for_takeover(
    shared: &Shared,
    stream: &TcpStream,
    position: usize,
    start: u64,
    end: u64,
) -> Option<u64> {
    let deadline = Instant::now() + STALL_LIMIT;
    let _ = stream.set_nonblocking(true);
    let taken = loop {
        let taken = shared
            .log
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != position)
            .filter_map(|(_, entry)| entry.range.as_deref().and_then(range_start))
            .filter(|&from| from > start && from < end)
            .min();
        if taken.is_some() {
            break taken;
        }
        if Instant::now() >= deadline {
            break Some(end);
        }
        if closed_by_client(stream) {
            break None;
        }
        thread::sleep(Duration::from_millis(2));
    };
    let _ = stream.set_nonblocking(false);
    taken
}

/// Keeps a response silent until the client closes the connection, which is counted, or
/// `STALL_LIMIT` has passed.
fn hold(shared: &Shared, stream: &TcpStream) {
    let deadline = Instant::now() + STALL_LIMIT;
    let _ = stream.set_nonblocking(true);
    while Instant::now() < deadline {
        if closed_by_client(stream) {
            shared.abandoned.fetch_add(1, Ordering::AcqRel);
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let _ = stream.set_nonblocking(false);
}

struct Reply {
    status: u16,
    headers: Vec<String>,
    length: u64,
    /// Offset and length of the body bytes that follow the head.
    body: Option<(u64, u64)>,
    version: u8,
    close: bool,
    omit_length: bool,
    /// A fixed body sent after the head, to any method but `HEAD`.
    document: Option<Vec<u8>>,
    /// Nothing is sent and the connection is closed.
    dropped: bool,
    /// Nothing is sent and the connection stays open.
    hung: bool,
}

impl Reply {
    fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            length: 0,
            body: None,
            version: 1,
            close: false,
            omit_length: false,
            document: None,
            dropped: false,
            hung: false,
        }
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        302 => "Found",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        410 => "Gone",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Status",
    }
}

fn retry_after_header(value: &RetryAfter) -> String {
    match value {
        RetryAfter::Seconds(seconds) => format!("Retry-After: {seconds}"),
        RetryAfter::HttpDate(date) => format!("Retry-After: {date}"),
    }
}

enum Wanted {
    Full,
    Part(u64, u64),
    Unsatisfiable,
}

/// A single `bytes=` range; anything else is served as the full body, as a server may.
fn wanted(spec: &str, size: u64) -> Wanted {
    let Some(spec) = spec.trim().strip_prefix("bytes=") else {
        return Wanted::Full;
    };
    let Some((first, last)) = spec.split_once('-') else {
        return Wanted::Full;
    };
    match (first.trim(), last.trim()) {
        ("", suffix) => match suffix.parse::<u64>() {
            Ok(0) => Wanted::Unsatisfiable,
            Ok(_) if size == 0 => Wanted::Unsatisfiable,
            Ok(count) => Wanted::Part(size.saturating_sub(count), size - 1),
            Err(_) => Wanted::Full,
        },
        (first, last) => {
            let Ok(start) = first.parse::<u64>() else {
                return Wanted::Full;
            };
            let end = if last.is_empty() {
                u64::MAX
            } else if let Ok(end) = last.parse::<u64>() {
                end
            } else {
                return Wanted::Full;
            };
            if end < start {
                Wanted::Full
            } else if start >= size {
                Wanted::Unsatisfiable
            } else {
                Wanted::Part(start, end.min(size - 1))
            }
        }
    }
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

/// Whether `path` is a signed address (it names a deadline) whose deadline has passed or that has
/// been asked for more often than it allows. A request counts even when it is refused.
fn signed_address_expired(shared: &Shared, path: &str) -> bool {
    let Some((_, query)) = path.split_once('?') else {
        return false;
    };
    let parameter = |name: &str| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
            .and_then(|value| value.parse::<u128>().ok())
    };
    let (Some(deadline), Some(number), Some(allowed)) =
        (parameter("exp"), parameter("n"), parameter("max"))
    else {
        return false;
    };
    let mut uses = shared.signed_uses.lock().unwrap();
    let used = uses.entry(number as u64).or_insert(0);
    *used += 1;
    unix_millis() >= deadline || *used as u128 > allowed
}

fn plan(shared: &Shared, request: &Request, index: usize, over_limit: bool) -> Reply {
    let config = &shared.config;
    if over_limit {
        let mut reply = Reply::empty(503);
        if let OverLimit::Unavailable(Some(retry_after)) = &config.over_limit {
            reply.headers.push(retry_after_header(retry_after));
        }
        reply.close = true;
        return reply;
    }
    let step = shared.scripted.fetch_add(1, Ordering::AcqRel);
    if let Some(scripted) = config.scripted.get(step) {
        let mut reply = Reply::empty(scripted.status);
        if let Some(retry_after) = &scripted.retry_after {
            reply.headers.push(retry_after_header(retry_after));
        }
        return reply;
    }
    if let Some(signing) = &config.signing {
        if request.path == signing.from {
            let ordinal = shared.signed.fetch_add(1, Ordering::AcqRel);
            let validity = signing.validity[ordinal.min(signing.validity.len() - 1)];
            let deadline = unix_millis() + validity.lifetime.as_millis();
            let page = config.signed_pages_from.is_some_and(|from| ordinal >= from);
            let mut reply = Reply::empty(302);
            reply.headers.push(format!(
                "Location: {}/signed?exp={deadline}&n={ordinal}&max={}{}",
                config
                    .signed_origin_from
                    .as_ref()
                    .filter(|(from, _)| ordinal >= *from)
                    .map_or(signing.origin.as_str(), |(_, origin)| origin.as_str()),
                validity.requests,
                if page { "&page=1" } else { "" }
            ));
            return reply;
        }
    }
    if let Some(status) = config.expiry {
        if signed_address_expired(shared, &request.path) {
            let mut reply = Reply::empty(status);
            if (300..400).contains(&status) {
                reply.headers.push("Location: /login".into());
            }
            return reply;
        }
    }
    if let Some(document) = config
        .documents
        .iter()
        .find(|document| document.path == request.path)
    {
        return Reply {
            headers: document.headers.clone(),
            length: document.body.len() as u64,
            document: Some(document.body.clone()),
            close: document.unframed,
            omit_length: document.unframed,
            ..Reply::empty(document.status)
        };
    }
    if let Some(target) = &config.redirect_to {
        if request.method != "HEAD" || !config.head_not_redirected {
            let mut reply = Reply::empty(302);
            reply.headers.push(format!("Location: {target}"));
            return reply;
        }
    }
    if let Some(redirect) = &config.redirect {
        if request.path == redirect.from {
            let refused = shared.target_requests.load(Ordering::Acquire)
                > redirect.target_requests_before_403;
            let location = if refused {
                &redirect.fresh_target
            } else {
                &redirect.target
            };
            let mut reply = Reply::empty(302);
            reply.headers.push(format!("Location: {location}"));
            return reply;
        }
        if request.path == redirect.target
            && shared.target_requests.fetch_add(1, Ordering::AcqRel)
                >= redirect.target_requests_before_403
        {
            return Reply::empty(403);
        }
    }

    let heads_seen = if request.method == "HEAD" {
        shared.head_requests.fetch_add(1, Ordering::AcqRel) + 1
    } else {
        shared.head_requests.load(Ordering::Acquire)
    };
    if request.method == "HEAD" {
        if let Some(Some(status)) = config.head_statuses.get(heads_seen - 1) {
            return Reply::empty(*status);
        }
    }
    if let Some((_, status)) = config.statuses.iter().find(|(at, _)| *at == index) {
        return Reply::empty(*status);
    }
    if config.gone_from.is_some_and(|from| index >= from) {
        return Reply {
            dropped: true,
            ..Reply::empty(0)
        };
    }
    let range = request.header("range");
    if request.method == "GET" && range != Some("bytes=0-0") {
        let refusals = [
            config.ranges_refused.filter(|_| range.is_some()),
            config.bodies_refused,
        ];
        let refused = refusals
            .into_iter()
            .flatten()
            .find(|(from, _)| heads_seen >= *from);
        if let Some((_, status)) = refused {
            return Reply::empty(status);
        }
    }
    let version = if index >= shared.switch_from.load(Ordering::Acquire)
        || config
            .switch_version_at_head
            .is_some_and(|first| heads_seen > first)
    {
        2
    } else {
        1
    };
    let etag = match config.etag {
        EtagKind::Absent => None,
        kind => {
            let weak = if kind == EtagKind::Weak { "W/" } else { "" };
            let unique = if config.vary_etag {
                format!("-{index}")
            } else if let Some(every) = config.etag_rotation_heads {
                let heads = if request.method == "HEAD" {
                    shared.heads.fetch_add(1, Ordering::AcqRel) + 1
                } else {
                    shared.heads.load(Ordering::Acquire)
                };
                format!("-e{}", heads.saturating_sub(1) / every)
            } else {
                String::new()
            };
            Some(format!("{weak}\"v{version}{unique}\""))
        }
    };
    let last_modified =
        config
            .last_modified
            .then_some(if version == 1 || config.last_modified_fixed {
                "Mon, 01 Jan 2024 00:00:00 GMT"
            } else {
                "Tue, 02 Jan 2024 00:00:00 GMT"
            });
    let mut identity = Vec::new();
    if config.accept_ranges_header {
        identity.push("Accept-Ranges: bytes".to_owned());
    }
    if let Some(etag) = &etag {
        identity.push(format!("ETag: {etag}"));
    }
    if let Some(date) = last_modified {
        identity.push(format!("Last-Modified: {date}"));
    }
    let page = "text/html".to_owned();
    let content_type = if request.path.contains("&page=1") {
        Some(&page)
    } else {
        config
            .content_type_from
            .as_ref()
            .filter(|(from, _)| index >= *from)
            .map(|(_, value)| value)
            .or(config.content_type.as_ref())
    };
    if let Some(value) = content_type {
        identity.push(format!("Content-Type: {value}"));
    }
    if let Some(value) = &config.content_disposition {
        identity.push(format!("Content-Disposition: {value}"));
    }
    identity.extend(config.extra_headers.iter().cloned());

    let size = config.size;
    match request.method.as_str() {
        "HEAD" if config.head_dropped => Reply {
            dropped: true,
            ..Reply::empty(0)
        },
        "HEAD" if config.head_hung => Reply {
            hung: true,
            ..Reply::empty(0)
        },
        "HEAD" if config.head_not_allowed => {
            let mut reply = Reply::empty(405);
            reply.headers.push("Allow: GET".into());
            reply
        }
        "HEAD" if config.head_bare => Reply {
            omit_length: true,
            ..Reply::empty(200)
        },
        "HEAD" => {
            let mut headers = match &config.head_etag {
                Some(head_etag) => identity
                    .into_iter()
                    .map(|header| {
                        if header.starts_with("ETag:") {
                            format!("ETag: {head_etag}")
                        } else {
                            header
                        }
                    })
                    .collect(),
                None => identity,
            };
            headers.extend(config.head_extra_headers.iter().cloned());
            Reply {
                headers,
                length: config.head_content_length.unwrap_or(size),
                version,
                ..Reply::empty(200)
            }
        }
        "GET" => {
            let if_range_holds = config.ignore_if_range
                || request.header("if-range").is_none_or(|validator| {
                    if validator.starts_with('"') {
                        etag.as_deref() == Some(validator)
                    } else {
                        last_modified == Some(validator)
                    }
                });
            let slice = match request.header("range") {
                Some(spec) if config.ranges == RangeSupport::Honour && if_range_holds => {
                    wanted(spec, size)
                }
                _ => Wanted::Full,
            };
            match slice {
                Wanted::Full => Reply {
                    headers: identity,
                    length: size,
                    body: Some((0, size)),
                    version,
                    close: !config.get_length_header,
                    omit_length: !config.get_length_header,
                    ..Reply::empty(200)
                },
                Wanted::Part(start, end) => {
                    let mut headers = identity;
                    if config.partial_without_validators && request.header("if-range").is_some() {
                        headers.retain(|header| header.starts_with("Accept-Ranges"));
                    }
                    if config.partial_without_etag && request.header("if-range").is_some() {
                        headers.retain(|header| !header.starts_with("ETag:"));
                    }
                    headers.push(format!("Content-Range: bytes {start}-{end}/{size}"));
                    let bodiless = config.bodiless_probe && (start, end) == (0, 0);
                    Reply {
                        headers,
                        length: if bodiless { 0 } else { end - start + 1 },
                        body: (!bodiless).then_some((start, end - start + 1)),
                        version,
                        close: config.partial_unframed,
                        omit_length: config.partial_unframed,
                        ..Reply::empty(206)
                    }
                }
                Wanted::Unsatisfiable => {
                    let mut reply = Reply::empty(416);
                    reply.headers.push(format!("Content-Range: bytes */{size}"));
                    reply
                }
            }
        }
        _ => Reply::empty(405),
    }
}

/// Answers one request; `false` when the connection must not be used again.
fn answer(
    shared: &Shared,
    stream: &mut TcpStream,
    connection: usize,
    request: &Request,
    over_limit: bool,
    place: &mut Option<Option<usize>>,
) -> bool {
    let arrived = Instant::now();
    let config = &shared.config;
    let index = shared.requests.fetch_add(1, Ordering::AcqRel);
    let limit = config.limit.as_ref().filter(|_| !over_limit);
    let refusal = limit.and_then(|limit| {
        let wait = shared
            .limiter
            .lock()
            .unwrap()
            .admit(limit.kind, Instant::now())
            .err()?;
        let mut reply = Reply::empty(limit.status);
        if limit.retry_after {
            reply.headers.push(retry_after_header(&RetryAfter::Seconds(
                retry_after_seconds(wait),
            )));
        }
        Some(reply)
    });
    let _in_flight = InFlight(
        limit
            .filter(|limit| refusal.is_none() && matches!(limit.kind, Limit::InFlight { .. }))
            .map(|_| shared),
    );
    let mut reply = refusal.unwrap_or_else(|| plan(shared, request, index, over_limit));
    let cut_after = config.cut_body.and_then(|cut| {
        let (start, length) = reply.body?;
        if start < config.cut_from || length <= cut.after_bytes {
            return None;
        }
        let cut_index = shared.cuts.fetch_add(1, Ordering::AcqRel);
        (cut_index < cut.responses)
            .then(|| (cut.after_bytes + cut_index as u64 * config.cut_growth).min(length))
    });
    let first_on_connection = place.is_none();
    let mut log = shared.log.lock().unwrap();
    let place = *place.get_or_insert_with(|| {
        (!over_limit)
            .then(|| ranged_place(shared, request))
            .flatten()
    });
    let position = log.len();
    log.push(Logged {
        connection,
        method: request.method.clone(),
        path: request.path.clone(),
        range: request.header("range").map(str::to_owned),
        if_range: request.header("if-range").map(str::to_owned),
        headers: config
            .logged_headers
            .iter()
            .filter_map(|name| {
                let name = name.to_ascii_lowercase();
                request.header(&name).map(|value| (name, value.to_owned()))
            })
            .collect(),
        status: reply.status,
        body_cut: cut_after.is_some(),
        arrived,
        answered: None,
    });
    drop(log);

    if let Some(delay) = config.connection_delay.filter(|_| first_on_connection) {
        thread::sleep(delay);
    }
    if let Some(delay) = config.latency {
        thread::sleep(delay);
    }
    if request.method == "GET" {
        if let Some(spec) = request.header("range") {
            let late = config
                .late_first_byte_from
                .filter(|(from, _)| range_start(spec).is_some_and(|start| start >= *from))
                .map(|(_, delay)| delay);
            if let Some(delay) = late.or(config.first_byte_delay) {
                thread::sleep(delay);
            }
        }
    }
    if let Some(delay) = config.lookup_delay.filter(|_| is_lookup(&request.path)) {
        thread::sleep(delay);
    }
    if reply.dropped {
        return false;
    }
    if reply.hung {
        hold(shared, stream);
        return false;
    }
    // A server ends the connection of a client that asks for it, which the media proxy relies on.
    reply.close |= !config.ignores_close
        && request
            .header("connection")
            .is_some_and(|options| options.eq_ignore_ascii_case("close"));
    // Noted before the answer goes out, so that a client that has its answer finds it logged.
    shared.log.lock().unwrap()[position].answered = Some(Instant::now());
    let mut head = format!("HTTP/1.1 {} {}\r\n", reply.status, reason(reply.status));
    for header in &reply.headers {
        head.push_str(header);
        head.push_str("\r\n");
    }
    if !reply.omit_length {
        head.push_str(&format!("Content-Length: {}\r\n", reply.length));
    }
    if reply.close {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    let head: Vec<u8> = if config.latin1_headers {
        head.chars().map(|character| character as u8).collect()
    } else {
        head.into_bytes()
    };
    if stream.write_all(&head).is_err() {
        return false;
    }
    if let Some(document) = &reply.document {
        if request.method != "HEAD" && stream.write_all(document).is_err() {
            return false;
        }
        return !reply.close;
    }
    let Some((start, length)) = reply.body else {
        return !reply.close;
    };
    let rate = match config.slow_connection {
        Some((slow, rate)) if place == Some(slow) => Some(rate),
        _ => config.throttle,
    };
    let sent = cut_after.unwrap_or(length);
    let stall = config
        .stall
        .filter(|&(stalled, after)| place == Some(stalled) && after < sent)
        .map(|(_, after)| after);
    let body = &shared.body_bytes;
    let lead = config.body_start.as_slice();
    let delivered = match stall {
        Some(after) => {
            write_body(stream, body, (reply.version, lead), start, after, rate)
                && match wait_for_takeover(shared, stream, position, start, start + length) {
                    None => false,
                    Some(taken) if config.hold_at_takeover => {
                        let until = taken.saturating_sub(start + after);
                        if write_body(
                            stream,
                            body,
                            (reply.version, lead),
                            start + after,
                            until,
                            rate,
                        ) {
                            hold(shared, stream);
                        }
                        false
                    }
                    Some(_) => write_body(
                        stream,
                        body,
                        (reply.version, lead),
                        start + after,
                        sent - after,
                        rate,
                    ),
                }
        }
        None => {
            let burst = config.burst.min(sent);
            let (after, rest) = (start + burst, sent - burst);
            write_body(stream, body, (reply.version, lead), start, burst, None)
                && write_body(stream, body, (reply.version, lead), after, rest, rate)
        }
    };
    delivered && sent == length && !reply.close
}

/// Sends `length` body bytes from `start`: body `version` of the pattern, except that its first
/// bytes are `lead` when that is given.
fn write_body(
    stream: &mut TcpStream,
    counter: &AtomicU64,
    (version, lead): (u8, &[u8]),
    start: u64,
    length: u64,
    rate: Option<u64>,
) -> bool {
    let chunk_size = match rate {
        Some(rate) => (rate / 50).clamp(1024, 64 * 1024) as usize,
        None => 256 * 1024,
    };
    let mut chunk = vec![0; chunk_size];
    let began = Instant::now();
    let mut sent = 0;
    while sent < length {
        let count = (length - sent).min(chunk_size as u64) as usize;
        fill(version, start + sent, &mut chunk[..count]);
        if let Some(from) = usize::try_from(start + sent)
            .ok()
            .filter(|from| *from < lead.len())
        {
            let covered = (lead.len() - from).min(count);
            chunk[..covered].copy_from_slice(&lead[from..from + covered]);
        }
        if stream.write_all(&chunk[..count]).is_err() {
            return false;
        }
        counter.fetch_add(count as u64, Ordering::AcqRel);
        sent += count as u64;
        if let Some(rate) = rate {
            let due = Duration::from_secs_f64(sent as f64 / rate as f64);
            if let Some(wait) = due.checked_sub(began.elapsed()) {
                thread::sleep(wait);
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Answer {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Answer {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }
    }

    fn connect(server: &Server) -> BufReader<TcpStream> {
        let stream = TcpStream::connect(server.address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        BufReader::new(stream)
    }

    fn read_head(connection: &mut BufReader<TcpStream>) -> Option<(u16, Vec<(String, String)>)> {
        let mut line = String::new();
        if connection.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let status = line.split_whitespace().nth(1)?.parse().ok()?;
        let mut headers = Vec::new();
        loop {
            line.clear();
            connection.read_line(&mut line).ok()?;
            let line = line.trim_end();
            if line.is_empty() {
                return Some((status, headers));
            }
            let (name, value) = line.split_once(':')?;
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }

    /// Sends one request and reads its answer, or `None` when the connection ends first.
    fn try_request(
        connection: &mut BufReader<TcpStream>,
        method: &str,
        path: &str,
        headers: &[&str],
    ) -> Option<Answer> {
        let mut text = format!("{method} {path} HTTP/1.1\r\nHost: test\r\n");
        for header in headers {
            text.push_str(header);
            text.push_str("\r\n");
        }
        text.push_str("\r\n");
        connection.get_mut().write_all(text.as_bytes()).ok()?;
        let (status, headers) = read_head(connection)?;
        let length = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0; if method == "HEAD" { 0 } else { length }];
        connection.read_exact(&mut body).ok()?;
        Some(Answer {
            status,
            headers,
            body,
        })
    }

    fn request(
        connection: &mut BufReader<TcpStream>,
        method: &str,
        path: &str,
        headers: &[&str],
    ) -> Answer {
        try_request(connection, method, path, headers).expect("the server closed the connection")
    }

    fn config(size: u64) -> Config {
        Config {
            size,
            ..Config::default()
        }
    }

    #[test]
    fn head_and_get_serve_the_patterned_body_over_one_keep_alive_connection() {
        let server = Server::start(Config {
            logged_headers: vec!["Authorization".into(), "Referer".into()],
            ..config(1000)
        });
        let mut connection = connect(&server);
        let head = request(&mut connection, "HEAD", "/a.bin", &[]);
        assert_eq!(head.status, 200);
        assert_eq!(head.header("Content-Length"), Some("1000"));
        assert_eq!(head.header("Accept-Ranges"), Some("bytes"));
        assert_eq!(head.header("ETag"), Some("\"v1\""));
        assert!(head.header("Last-Modified").is_some());
        assert!(head.body.is_empty());
        let get = request(
            &mut connection,
            "GET",
            "/a.bin",
            &["Authorization: Bearer t", "Cookie: hidden=1"],
        );
        assert_eq!(get.status, 200);
        assert_eq!(get.body, pattern(1, 1000));
        let other = request(&mut connect(&server), "GET", "/b.bin", &[]);
        assert_eq!(other.body, pattern(1, 1000));

        let log = server.log();
        assert_eq!(
            log.iter()
                .map(|entry| (entry.connection, entry.method.as_str(), entry.path.as_str()))
                .collect::<Vec<_>>(),
            [
                (0, "HEAD", "/a.bin"),
                (0, "GET", "/a.bin"),
                (1, "GET", "/b.bin")
            ]
        );
        assert_eq!(log[1].header("authorization"), Some("Bearer t"));
        assert_eq!(log[1].header("cookie"), None);
        assert_eq!(log[1].status, 200);
    }

    #[test]
    fn pattern_hash_matches_the_bytes_and_versions_differ_everywhere() {
        let size = (1 << 20) + 17;
        let body = pattern(1, size);
        assert_eq!(pattern_sha256(1, size), hex::encode(Sha256::digest(&body)));
        let second = pattern(2, size);
        assert!(body
            .iter()
            .zip(&second)
            .all(|(first, second)| first != second));
    }

    #[test]
    fn single_ranges_answer_206_and_unsatisfiable_ones_416() {
        let server = Server::start(config(1000));
        let mut connection = connect(&server);
        let body = pattern(1, 1000);
        for (spec, start, end) in [
            ("bytes=10-19", 10, 19),
            ("bytes=990-", 990, 999),
            ("bytes=-5", 995, 999),
            ("bytes=995-5000", 995, 999),
        ] {
            let answer = request(&mut connection, "GET", "/", &[&format!("Range: {spec}")]);
            assert_eq!(answer.status, 206, "{spec}");
            assert_eq!(
                answer.header("Content-Range"),
                Some(format!("bytes {start}-{end}/1000").as_str())
            );
            assert_eq!(answer.body, body[start..=end], "{spec}");
        }
        for spec in ["bytes=1000-", "bytes=2000-3000", "bytes=-0"] {
            let answer = request(&mut connection, "GET", "/", &[&format!("Range: {spec}")]);
            assert_eq!(answer.status, 416, "{spec}");
            assert_eq!(answer.header("Content-Range"), Some("bytes */1000"));
        }
        let multiple = request(&mut connection, "GET", "/", &["Range: bytes=0-1,5-6"]);
        assert_eq!((multiple.status, multiple.body.len()), (200, 1000));
        let log = server.log();
        assert_eq!(log[0].range.as_deref(), Some("bytes=10-19"));
        assert_eq!(log[4].status, 416);
    }

    #[test]
    fn ignored_ranges_answer_the_full_body() {
        let server = Server::start(Config {
            ranges: RangeSupport::Ignore,
            ..config(1000)
        });
        let answer = request(&mut connect(&server), "GET", "/", &["Range: bytes=10-19"]);
        assert_eq!(answer.status, 200);
        assert_eq!(answer.body, pattern(1, 1000));
        assert_eq!(answer.header("Accept-Ranges"), Some("bytes"));
    }

    #[test]
    fn body_bytes_sent_counts_the_body_of_every_get_and_nothing_of_a_head() {
        let server = Server::start(config(1000));
        let mut connection = connect(&server);
        request(&mut connection, "HEAD", "/", &[]);
        request(&mut connection, "GET", "/", &["Range: bytes=0-9"]);
        request(&mut connection, "GET", "/", &[]);
        // The server counts a chunk after it has written it, so the client may see the last
        // answer first; a closed connection and an idle server leave the count final.
        drop(connection);
        server.wait_idle();
        assert_eq!(server.body_bytes_sent(), 1010);
    }

    #[test]
    fn head_and_get_answers_can_disagree_or_leave_out_their_framing() {
        let server = Server::start(Config {
            head_etag: Some("\"head\"".into()),
            ..config(100)
        });
        let mut connection = connect(&server);
        assert_eq!(
            request(&mut connection, "HEAD", "/", &[]).header("ETag"),
            Some("\"head\"")
        );
        assert_eq!(
            request(&mut connection, "GET", "/", &[]).header("ETag"),
            Some("\"v1\"")
        );

        let bare = Server::start(Config {
            head_bare: true,
            ..config(100)
        });
        let answer = request(&mut connect(&bare), "HEAD", "/", &[]);
        assert_eq!(answer.status, 200);
        assert_eq!(answer.header("Content-Length"), None);
        assert_eq!(answer.header("ETag"), None);
        assert_eq!(answer.header("Last-Modified"), None);

        let unframed = Server::start(Config {
            get_length_header: false,
            ..config(100)
        });
        let mut connection = connect(&unframed);
        let (status, headers) = {
            connection
                .get_mut()
                .write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
                .unwrap();
            read_head(&mut connection).unwrap()
        };
        assert_eq!(status, 200);
        assert!(headers
            .iter()
            .all(|(name, _)| !name.eq_ignore_ascii_case("content-length")));
        let mut body = Vec::new();
        connection.read_to_end(&mut body).unwrap();
        assert_eq!(body, pattern(1, 100));
    }

    #[test]
    fn if_range_must_match_a_strong_etag_or_the_last_modified_date() {
        let server = Server::start(config(100));
        let mut connection = connect(&server);
        let date = request(&mut connection, "HEAD", "/", &[])
            .header("Last-Modified")
            .unwrap()
            .to_owned();
        for (validator, status) in [
            ("\"v1\"", 206),
            ("\"other\"", 200),
            ("W/\"v1\"", 200),
            (date.as_str(), 206),
            ("Sun, 31 Dec 2023 00:00:00 GMT", 200),
        ] {
            let answer = request(
                &mut connection,
                "GET",
                "/",
                &["Range: bytes=10-19", &format!("If-Range: {validator}")],
            );
            assert_eq!(answer.status, status, "{validator}");
        }
        assert_eq!(server.log()[1].if_range.as_deref(), Some("\"v1\""));

        let weak = Server::start(Config {
            etag: EtagKind::Weak,
            ..config(100)
        });
        let answer = request(
            &mut connect(&weak),
            "GET",
            "/",
            &["Range: bytes=10-19", "If-Range: W/\"v1\""],
        );
        assert_eq!(answer.status, 200);
    }

    #[test]
    fn advertised_ranges_head_length_and_head_support_are_independent_of_range_service() {
        let server = Server::start(Config {
            accept_ranges_header: false,
            head_content_length: Some(7),
            ..config(1000)
        });
        let mut connection = connect(&server);
        let head = request(&mut connection, "HEAD", "/", &[]);
        assert_eq!(head.header("Content-Length"), Some("7"));
        assert_eq!(head.header("Accept-Ranges"), None);
        let part = request(&mut connection, "GET", "/", &["Range: bytes=0-9"]);
        assert_eq!((part.status, part.body.len()), (206, 10));
        assert_eq!(part.header("Accept-Ranges"), None);
        assert_eq!(request(&mut connection, "GET", "/", &[]).body.len(), 1000);

        let refusing = Server::start(Config {
            head_not_allowed: true,
            ..config(1000)
        });
        let mut connection = connect(&refusing);
        assert_eq!(request(&mut connection, "HEAD", "/", &[]).status, 405);
        assert_eq!(request(&mut connection, "GET", "/", &[]).status, 200);
    }

    #[test]
    fn a_dropped_head_gets_no_answer_and_every_other_request_is_served() {
        let server = Server::start(Config {
            head_dropped: true,
            ..config(1000)
        });
        assert!(try_request(&mut connect(&server), "HEAD", "/", &[]).is_none());
        let part = request(&mut connect(&server), "GET", "/", &["Range: bytes=0-0"]);
        assert_eq!((part.status, part.body.len()), (206, 1));

        let log = server.log();
        assert_eq!((log[0].method.as_str(), log[0].status), ("HEAD", 0));
        assert!(log[0].answered.is_none());
        assert_eq!((log[1].method.as_str(), log[1].status), ("GET", 206));
    }

    #[test]
    fn a_hung_head_gets_no_answer_until_the_client_gives_up_and_every_other_request_is_served() {
        let server = Server::start(Config {
            head_hung: true,
            ..config(1000)
        });
        let mut waiting = connect(&server);
        waiting
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        assert!(try_request(&mut waiting, "HEAD", "/", &[]).is_none());
        drop(waiting);
        let part = request(&mut connect(&server), "GET", "/", &["Range: bytes=0-0"]);
        assert_eq!((part.status, part.body.len()), (206, 1));

        let log = server.log();
        assert_eq!((log[0].method.as_str(), log[0].status), ("HEAD", 0));
        assert!(log[0].answered.is_none());
        assert_eq!((log[1].method.as_str(), log[1].status), ("GET", 206));
    }

    #[test]
    fn validators_follow_the_configuration_and_the_body_version() {
        let weak = Server::start(Config {
            etag: EtagKind::Weak,
            ..config(10)
        });
        assert_eq!(
            request(&mut connect(&weak), "HEAD", "/", &[]).header("ETag"),
            Some("W/\"v1\"")
        );

        let bare = Server::start(Config {
            etag: EtagKind::Absent,
            last_modified: false,
            ..config(10)
        });
        let answer = request(&mut connect(&bare), "HEAD", "/", &[]);
        assert_eq!(answer.header("ETag"), None);
        assert_eq!(answer.header("Last-Modified"), None);

        let varying = Server::start(Config {
            vary_etag: true,
            ..config(10)
        });
        let mut connection = connect(&varying);
        let first = request(&mut connection, "HEAD", "/", &[]);
        let second = request(&mut connection, "HEAD", "/", &[]);
        assert_ne!(first.header("ETag"), second.header("ETag"));

        let switching = Server::start(Config {
            switch_version_after: Some(2),
            ..config(64)
        });
        let mut connection = connect(&switching);
        let before = request(&mut connection, "GET", "/", &[]);
        request(&mut connection, "HEAD", "/", &[]);
        let after = request(&mut connection, "GET", "/", &[]);
        assert_eq!(before.body, pattern(1, 64));
        assert_eq!(after.body, pattern(2, 64));
        assert_ne!(before.header("ETag"), after.header("ETag"));
        assert_ne!(
            before.header("Last-Modified"),
            after.header("Last-Modified")
        );
    }

    #[test]
    fn throttles_every_connection_and_a_chosen_slow_one() {
        // Sleeping only lengthens a transfer, so only lower bounds are asserted.
        let timed = |connection: &mut BufReader<TcpStream>| {
            let began = Instant::now();
            assert_eq!(request(connection, "GET", "/", &[]).body.len(), 16 * 1024);
            began.elapsed()
        };
        let throttled = Server::start(Config {
            throttle: Some(32 * 1024),
            ..config(16 * 1024)
        });
        assert!(timed(&mut connect(&throttled)) >= Duration::from_millis(450));

        // Only a connection that starts with a GET whose range begins above 0 can be slow, and
        // the index counts those connections alone.
        let one_slow = Server::start(Config {
            slow_connection: Some((1, 32 * 1024)),
            ..config(64 * 1024)
        });
        request(&mut connect(&one_slow), "HEAD", "/", &[]);
        request(&mut connect(&one_slow), "GET", "/", &["Range: bytes=0-0"]);
        let mut first_ranged = connect(&one_slow);
        request(&mut first_ranged, "GET", "/", &["Range: bytes=1-10"]);
        let mut second_ranged = connect(&one_slow);
        let began = Instant::now();
        let slow = request(&mut second_ranged, "GET", "/", &["Range: bytes=100-16483"]);
        assert_eq!(slow.body.len(), 16 * 1024);
        assert!(began.elapsed() >= Duration::from_millis(450));
        assert_eq!(one_slow.log()[3].connection, 3);
    }

    #[test]
    fn a_refused_connection_does_not_take_the_slow_slot() {
        let server = Server::start(Config {
            slow_connection: Some((0, 32 * 1024)),
            max_connections: Some(1),
            ..config(64 * 1024)
        });
        // Admitted first, but it sends its first request after the refused one.
        let mut admitted = connect(&server);
        let refused = request(&mut connect(&server), "GET", "/", &["Range: bytes=1-10"]);
        assert_eq!(refused.status, 503);
        let began = Instant::now();
        let slow = request(&mut admitted, "GET", "/", &["Range: bytes=1-16384"]);
        assert_eq!(slow.body.len(), 16 * 1024);
        assert!(began.elapsed() >= Duration::from_millis(450));
    }

    /// Sends a GET for `range` and reads the head of the answer.
    fn start_ranged_get(connection: &mut BufReader<TcpStream>, range: &str) {
        connection
            .get_mut()
            .write_all(
                format!("GET / HTTP/1.1\r\nHost: test\r\nRange: bytes={range}\r\n\r\n").as_bytes(),
            )
            .unwrap();
        assert_eq!(read_head(connection).unwrap().0, 206);
    }

    fn is_silent(connection: &mut BufReader<TcpStream>) -> bool {
        connection
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let silent = connection.fill_buf().is_err();
        connection
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        silent
    }

    #[test]
    fn a_stalled_body_goes_on_when_a_request_takes_a_range_inside_it() {
        let server = Server::start(Config {
            stall: Some((0, 10)),
            ..config(1000)
        });
        let body = pattern(1, 1000);
        let mut stalled = connect(&server);
        start_ranged_get(&mut stalled, "100-399");
        let mut first = [0; 10];
        stalled.read_exact(&mut first).unwrap();
        assert_eq!(first, body[100..110]);
        assert!(is_silent(&mut stalled));

        // Only the first connection that starts with a range above 0 stalls, and a range that
        // starts outside the body does not release it.
        request(&mut connect(&server), "GET", "/", &["Range: bytes=500-599"]);
        assert!(is_silent(&mut stalled));
        request(&mut connect(&server), "GET", "/", &["Range: bytes=300-399"]);
        let mut rest = vec![0; 290];
        stalled.read_exact(&mut rest).unwrap();
        assert_eq!(rest, body[110..400]);
    }

    #[test]
    fn a_stalled_body_ends_when_the_client_closes_the_connection() {
        let server = Server::start(Config {
            stall: Some((0, 10)),
            ..config(1000)
        });
        let mut stalled = connect(&server);
        start_ranged_get(&mut stalled, "100-399");
        let mut first = [0; 10];
        stalled.read_exact(&mut first).unwrap();
        drop(stalled);
        let began = Instant::now();
        server.wait_idle();
        assert!(began.elapsed() < STALL_LIMIT / 2);
    }

    #[test]
    fn a_held_body_stops_where_the_part_taken_starts_and_ends_when_the_client_closes() {
        let server = Server::start(Config {
            stall: Some((0, 10)),
            hold_at_takeover: true,
            ..config(1000)
        });
        let body = pattern(1, 1000);
        let mut held = connect(&server);
        start_ranged_get(&mut held, "100-399");
        let mut first = [0; 10];
        held.read_exact(&mut first).unwrap();
        assert!(is_silent(&mut held));

        request(&mut connect(&server), "GET", "/", &["Range: bytes=300-399"]);
        let mut rest = vec![0; 190];
        held.read_exact(&mut rest).unwrap();
        assert_eq!(rest, body[110..300]);
        assert!(is_silent(&mut held));
        assert_eq!(server.abandoned_holds(), 0);

        drop(held);
        let began = Instant::now();
        server.wait_idle();
        assert!(began.elapsed() < STALL_LIMIT / 2);
        assert_eq!(server.abandoned_holds(), 1);
    }

    #[test]
    fn a_ranged_get_is_answered_only_after_the_first_byte_delay() {
        let delay = Duration::from_millis(300);
        let server = Server::start(Config {
            first_byte_delay: Some(delay),
            ..config(1000)
        });
        let began = Instant::now();
        let answer = request(&mut connect(&server), "GET", "/", &["Range: bytes=10-19"]);
        assert!(began.elapsed() >= delay);
        assert_eq!(
            (answer.status, answer.body),
            (206, pattern(1, 1000)[10..20].to_vec())
        );
    }

    #[test]
    fn a_ranged_get_from_the_late_offset_is_answered_after_its_own_delay() {
        let early = Duration::from_millis(100);
        let late = Duration::from_millis(1500);
        let server = Server::start(Config {
            first_byte_delay: Some(early),
            late_first_byte_from: Some((500, late)),
            ..config(1000)
        });
        let mut connection = connect(&server);
        request(&mut connection, "GET", "/", &["Range: bytes=10-19"]);
        request(&mut connection, "GET", "/", &["Range: bytes=500-509"]);
        let log = server.log();
        let waited = |entry: &Logged| entry.answered.unwrap() - entry.arrived;
        // The upper bound is what tells the early offset from the late one. The server measures
        // the wait itself, from a request's arrival to its answer, so only a stall of its own
        // thread can lift the early wait over `early`, and `late` lies 1.4 s above that.
        assert!(waited(&log[0]) >= early && waited(&log[0]) < late);
        assert!(waited(&log[1]) >= late);
    }

    #[test]
    fn only_the_first_request_on_a_connection_waits_for_the_connection_delay() {
        let delay = Duration::from_millis(400);
        let server = Server::start(Config {
            connection_delay: Some(delay),
            ..config(1000)
        });
        let mut connection = connect(&server);
        let began = Instant::now();
        assert_eq!(request(&mut connection, "HEAD", "/", &[]).status, 200);
        assert!(began.elapsed() >= delay);

        let began = Instant::now();
        let ranged = request(&mut connection, "GET", "/", &["Range: bytes=10-19"]);
        assert_eq!(ranged.body, pattern(1, 1000)[10..20]);
        assert!(began.elapsed() < delay);

        let began = Instant::now();
        let fresh = request(&mut connect(&server), "GET", "/", &["Range: bytes=10-19"]);
        assert_eq!(fresh.body, pattern(1, 1000)[10..20]);
        assert!(began.elapsed() >= delay);
    }

    #[test]
    fn every_answer_on_a_connection_waits_for_the_latency() {
        let delay = Duration::from_millis(200);
        let server = Server::start(Config {
            latency: Some(delay),
            ..config(10)
        });
        let mut connection = connect(&server);
        for _ in 0..2 {
            let began = Instant::now();
            assert_eq!(request(&mut connection, "GET", "/", &[]).status, 200);
            assert!(began.elapsed() >= delay);
        }
        // The log tells when each request came and when its answer went out.
        for entry in server.log() {
            assert!(entry.answered.expect("the answer went out") - entry.arrived >= delay);
        }
    }

    #[test]
    fn a_burst_is_sent_at_once_and_the_rest_of_the_body_is_paced() {
        // A body of 64 KiB at 32 KiB/s takes two seconds. With 48 KiB of it sent at once, the
        // 16 KiB that follow take half a second.
        let server = Server::start(Config {
            throttle: Some(32 * 1024),
            burst: 48 * 1024,
            ..config(64 * 1024)
        });
        let began = Instant::now();
        assert_eq!(
            request(&mut connect(&server), "GET", "/", &[]).body.len(),
            64 * 1024
        );
        let elapsed = began.elapsed();
        assert!(elapsed >= Duration::from_millis(450), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(1500), "{elapsed:?}");
    }

    #[test]
    fn wait_idle_returns_after_a_request_that_was_sent_and_abandoned_is_logged() {
        let server = Server::start(config(10));
        let mut connection = connect(&server);
        connection
            .get_mut()
            .write_all(
                b"GET /late HTTP/1.1
Host: test

",
            )
            .unwrap();
        drop(connection);
        server.wait_idle();
        assert_eq!(
            server
                .log()
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["/late"]
        );
    }

    #[test]
    fn connections_beyond_the_maximum_get_503_with_retry_after() {
        for (retry_after, expected) in [
            (None, None),
            (Some(RetryAfter::Seconds(7)), Some("7")),
            (
                Some(RetryAfter::HttpDate("Wed, 01 Jan 2031 00:00:00 GMT".into())),
                Some("Wed, 01 Jan 2031 00:00:00 GMT"),
            ),
        ] {
            let server = Server::start(Config {
                max_connections: Some(1),
                over_limit: OverLimit::Unavailable(retry_after),
                ..config(10)
            });
            let mut admitted = connect(&server);
            assert_eq!(request(&mut admitted, "GET", "/", &[]).status, 200);
            let refused = request(&mut connect(&server), "GET", "/", &[]);
            assert_eq!(refused.status, 503);
            assert_eq!(refused.header("Retry-After"), expected);
            assert_eq!(request(&mut admitted, "GET", "/", &[]).status, 200);
        }
    }

    #[test]
    fn connections_beyond_the_maximum_can_be_reset() {
        let server = Server::start(Config {
            max_connections: Some(1),
            over_limit: OverLimit::Reset,
            ..config(10)
        });
        let mut admitted = connect(&server);
        assert_eq!(request(&mut admitted, "GET", "/", &[]).status, 200);
        assert!(try_request(&mut connect(&server), "GET", "/", &[]).is_none());
        assert_eq!(request(&mut admitted, "GET", "/", &[]).status, 200);
        assert_eq!(server.log().len(), 2);
    }

    #[test]
    fn the_first_responses_are_cut_after_the_configured_body_bytes() {
        let server = Server::start(Config {
            cut_body: Some(CutBody {
                after_bytes: 100,
                responses: 2,
            }),
            ..config(1000)
        });
        // A response that is not longer than the cut point is never cut and uses no slot.
        let short = request(&mut connect(&server), "GET", "/", &["Range: bytes=0-49"]);
        assert_eq!(short.body, pattern(1, 1000)[..50]);
        for _ in 0..2 {
            let mut connection = connect(&server);
            let (status, _) = {
                connection
                    .get_mut()
                    .write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
                    .unwrap();
                read_head(&mut connection).unwrap()
            };
            assert_eq!(status, 200);
            let mut body = Vec::new();
            connection.read_to_end(&mut body).unwrap();
            assert_eq!(body, pattern(1, 1000)[..100]);
        }
        let full = request(&mut connect(&server), "GET", "/", &[]);
        assert_eq!(full.body, pattern(1, 1000));
        assert_eq!(
            server
                .log()
                .iter()
                .map(|entry| entry.body_cut)
                .collect::<Vec<_>>(),
            [false, true, true, false]
        );
    }

    #[test]
    fn scripted_answers_come_first_then_normal_service_resumes() {
        let server = Server::start(Config {
            scripted: vec![
                Scripted {
                    status: 429,
                    retry_after: Some(RetryAfter::Seconds(3)),
                },
                Scripted {
                    status: 502,
                    retry_after: None,
                },
            ],
            ..config(10)
        });
        let mut connection = connect(&server);
        let throttled = request(&mut connection, "GET", "/", &[]);
        assert_eq!(throttled.status, 429);
        assert_eq!(throttled.header("Retry-After"), Some("3"));
        let bad_gateway = request(&mut connection, "HEAD", "/", &[]);
        assert_eq!(bad_gateway.status, 502);
        assert_eq!(bad_gateway.header("Retry-After"), None);
        assert_eq!(request(&mut connection, "GET", "/", &[]).status, 200);
    }

    #[test]
    fn each_request_limit_admits_what_its_model_allows_and_says_when_to_return() {
        let limited = |kind: Limit, status: u16| {
            Server::start(Config {
                limit: Some(RequestLimit {
                    kind,
                    status,
                    retry_after: true,
                }),
                ..config(10)
            })
        };
        let answers = |server: &Server, count: usize| {
            let mut connection = connect(server);
            (0..count)
                .map(|_| {
                    let answer = request(&mut connection, "GET", "/", &[]);
                    let retry_after = answer.header("Retry-After").map(str::to_owned);
                    (answer.status, retry_after)
                })
                .collect::<Vec<_>>()
        };
        let admitted = (200, None);
        let refused = |seconds: &str| (429, Some(seconds.to_owned()));

        // Two tokens at the start, one more per second; the refused requests take none.
        let bucket = limited(
            Limit::TokenBucket {
                rate: 1.0,
                burst: 2.0,
            },
            429,
        );
        assert_eq!(
            answers(&bucket, 5),
            [
                admitted.clone(),
                admitted.clone(),
                refused("1"),
                refused("1"),
                refused("1")
            ]
        );
        // The refused ones count in this window: once the first request has left it, the refusal
        // that came later still fills it.
        let window = limited(
            Limit::SlidingWindow {
                requests: 1,
                window: Duration::from_secs(2),
            },
            429,
        );
        assert_eq!(answers(&window, 2), [admitted.clone(), refused("2")]);
        let fixed = limited(
            Limit::FixedWindow {
                requests: 2,
                window: Duration::from_secs(1),
            },
            429,
        );
        assert_eq!(
            answers(&fixed, 3),
            [admitted.clone(), admitted.clone(), refused("1")]
        );
        thread::sleep(Duration::from_millis(1300));
        assert_eq!(answers(&bucket, 2), [admitted.clone(), refused("1")]);
        assert_eq!(answers(&window, 1), [refused("2")]);
        assert_eq!(answers(&fixed, 1), [admitted]);
        thread::sleep(Duration::from_millis(1000));
        assert_eq!(answers(&window, 1), [refused("2")]);

        // One answer at a time: a request that arrives while another is answered is refused.
        let server = Server::start(Config {
            limit: Some(RequestLimit {
                kind: Limit::InFlight { requests: 1 },
                status: 503,
                retry_after: true,
            }),
            connection_delay: Some(Duration::from_millis(600)),
            ..config(10)
        });
        let slow = {
            let mut connection = connect(&server);
            thread::spawn(move || request(&mut connection, "GET", "/", &[]).status)
        };
        thread::sleep(Duration::from_millis(200));
        let mut connection = connect(&server);
        let busy = request(&mut connection, "GET", "/", &[]);
        assert_eq!((busy.status, busy.header("Retry-After")), (503, Some("1")));
        assert_eq!(slow.join().unwrap(), 200);
        assert_eq!(request(&mut connection, "GET", "/", &[]).status, 200);
    }

    #[test]
    fn content_headers_follow_the_configuration_and_change_from_a_chosen_request() {
        let server = Server::start(Config {
            content_type: Some("application/octet-stream".into()),
            content_type_from: Some((2, "text/html".into())),
            content_disposition: Some("attachment; filename=\"a.bin\"".into()),
            ..config(10)
        });
        let mut connection = connect(&server);
        let types = |connection: &mut BufReader<TcpStream>, method: &str| {
            let answer = request(connection, method, "/", &[]);
            (
                answer.header("Content-Type").map(str::to_owned),
                answer.header("Content-Disposition").map(str::to_owned),
            )
        };
        let (kind, disposition) = types(&mut connection, "HEAD");
        assert_eq!(kind.as_deref(), Some("application/octet-stream"));
        assert_eq!(
            disposition.as_deref(),
            Some("attachment; filename=\"a.bin\"")
        );
        assert_eq!(
            types(&mut connection, "GET").0.as_deref(),
            Some("application/octet-stream")
        );
        assert_eq!(
            types(&mut connection, "GET").0.as_deref(),
            Some("text/html")
        );

        let plain = Server::start(config(10));
        let answer = request(&mut connect(&plain), "GET", "/", &[]);
        assert_eq!(answer.header("Content-Type"), None);
        assert_eq!(answer.header("Content-Disposition"), None);
    }

    #[test]
    fn a_redirect_away_names_another_address_and_can_spare_the_head() {
        let away = "http://other.example/file";
        let server = Server::start(Config {
            redirect_to: Some(away.into()),
            ..config(10)
        });
        let mut connection = connect(&server);
        for method in ["GET", "HEAD"] {
            let answer = request(&mut connection, method, "/a.bin", &[]);
            assert_eq!(
                (answer.status, answer.header("Location")),
                (302, Some(away)),
                "{method}"
            );
        }

        let spared = Server::start(Config {
            redirect_to: Some(away.into()),
            head_not_redirected: true,
            ..config(10)
        });
        let mut connection = connect(&spared);
        assert_eq!(request(&mut connection, "HEAD", "/a.bin", &[]).status, 200);
        let get = request(&mut connection, "GET", "/a.bin", &[]);
        assert_eq!((get.status, get.header("Location")), (302, Some(away)));
    }

    #[test]
    fn a_redirect_target_expires_and_the_source_points_to_a_fresh_one() {
        let server = Server::start(Config {
            redirect: Some(Redirect {
                from: "/file".into(),
                target: "/old".into(),
                fresh_target: "/new".into(),
                target_requests_before_403: 2,
            }),
            ..config(10)
        });
        let mut connection = connect(&server);
        let location = |answer: &Answer| answer.header("Location").map(str::to_owned);
        let first = request(&mut connection, "GET", "/file", &[]);
        assert_eq!(
            (first.status, location(&first).as_deref()),
            (302, Some("/old"))
        );
        assert_eq!(request(&mut connection, "GET", "/old", &[]).status, 200);
        let again = request(&mut connection, "GET", "/file", &[]);
        assert_eq!(location(&again).as_deref(), Some("/old"));
        assert_eq!(request(&mut connection, "HEAD", "/old", &[]).status, 200);
        assert_eq!(request(&mut connection, "GET", "/old", &[]).status, 403);
        let fresh = request(&mut connection, "GET", "/file", &[]);
        assert_eq!(
            (fresh.status, location(&fresh).as_deref()),
            (302, Some("/new"))
        );
        assert_eq!(
            request(&mut connection, "GET", "/new", &[]).body,
            pattern(1, 10)
        );
    }

    #[test]
    fn a_signing_path_issues_a_new_address_per_request_and_each_address_expires_on_its_own() {
        let server = Server::start(Config {
            signing: Some(Signing {
                from: "/file".into(),
                origin: String::new(),
                validity: vec![
                    Validity {
                        lifetime: Duration::from_millis(200),
                        requests: 2,
                    },
                    Validity {
                        lifetime: Duration::ZERO,
                        requests: usize::MAX,
                    },
                ],
            }),
            expiry: Some(410),
            ..config(10)
        });
        let mut connection = connect(&server);
        let address = |connection: &mut BufReader<TcpStream>| {
            let answer = request(connection, "GET", "/file", &[]);
            assert_eq!(answer.status, 302);
            answer.header("Location").unwrap().to_owned()
        };
        let first = address(&mut connection);
        assert!(
            first.starts_with("/signed?exp=") && first.contains("&n=0&"),
            "{first}"
        );
        // The address allows two requests, and refuses the third whatever its deadline says.
        assert_eq!(request(&mut connection, "HEAD", &first, &[]).status, 200);
        assert_eq!(request(&mut connection, "GET", &first, &[]).status, 200);
        assert_eq!(request(&mut connection, "GET", &first, &[]).status, 410);

        let second = address(&mut connection);
        assert!(second.contains("&n=1&"), "{second}");
        assert_eq!(request(&mut connection, "GET", &second, &[]).status, 410);
        assert_eq!(request(&mut connection, "GET", "/plain", &[]).status, 200);

        let timed = Server::start(Config {
            signing: Some(Signing {
                from: "/file".into(),
                origin: String::new(),
                validity: vec![Validity {
                    lifetime: Duration::from_millis(150),
                    requests: usize::MAX,
                }],
            }),
            expiry: Some(401),
            ..config(10)
        });
        let mut connection = connect(&timed);
        let address = address(&mut connection);
        assert_eq!(request(&mut connection, "GET", &address, &[]).status, 200);
        thread::sleep(Duration::from_millis(250));
        assert_eq!(request(&mut connection, "GET", &address, &[]).status, 401);
    }
}
