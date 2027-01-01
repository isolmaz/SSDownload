use crate::model::TransferControl;
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use curl::easy::Easy;
use std::{
    collections::HashMap,
    ffi::{c_void, CStr},
    io::{self, Read, Write},
    mem::size_of,
    net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    os::{
        raw::{c_char, c_int, c_long},
        windows::io::{AsRawSocket, FromRawSocket},
    },
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use url::{Host, Url};
use uuid::Uuid;
use windows_sys::Win32::Networking::WinSock::{
    closesocket, connect, getsockopt, ioctlsocket, socket, WSAGetLastError, WSAPoll,
    WSASetLastError, WSASocketW, AF_INET, AF_INET6, FIONBIO, IN6_ADDR, IN6_ADDR_0, INVALID_SOCKET,
    IN_ADDR, IN_ADDR_0, POLLERR, POLLHUP, POLLNVAL, POLLOUT, POLLRDNORM, SOCKADDR, SOCKADDR_IN,
    SOCKADDR_IN6, SOCKADDR_IN6_0, SOCKADDR_INET, SOCKET, SOCK_STREAM, SOL_SOCKET, SO_ERROR,
    WSAEALREADY, WSAECANCELLED, WSAEINPROGRESS, WSAEINVAL, WSAEISCONN, WSAETIMEDOUT,
    WSAEWOULDBLOCK, WSAPOLLFD, WSA_FLAG_NO_HANDLE_INHERIT, WSA_FLAG_OVERLAPPED,
};

pub(crate) const GLOBAL_CONNECTION_BUDGET: usize = 32;
/// How long a proxy tunnel waits for a slot before answering 503, polled in short steps. A
/// throttled source can hold a fragment's tunnel for many seconds, so the bound is generous
/// while staying far below the downloader's own connect timeout.
const TUNNEL_WAIT: Duration = Duration::from_secs(10);
/// Slots a metadata inspection may take above the per-host bound.
const INSPECTION_HEADROOM: usize = 2;
/// Slots a live recording may take above the per-host bound, see
/// `ExternalProxy::spawn_for_live_recording`.
const LIVE_RECORDING_HEADROOM: usize = 2;
const TUNNEL_WAIT_STEP: Duration = Duration::from_millis(50);
/// A tunnel whose last bytes were the server's and that has been silent this long gives its
/// slot back while it stays open, and takes a slot again before the client's next bytes are
/// forwarded. Pooled HTTP clients keep idle connections open per host; counted, they fill the
/// budgets while the next request is refused. The proxy cannot see inside TLS, so a server
/// that pauses mid-answer, or a request whose TLS 1.3 session ticket arrived after it, also
/// gives its slot back: that briefly admits one request more than the bound, it never cuts
/// a transfer.
const IDLE_SLOT_RELEASE_AFTER: Duration = Duration::from_secs(1);
const RELAY_BUFFER: usize = 64 * 1024;
const RELAY_POLL: Duration = Duration::from_millis(250);
const ACQUIRE_POLL: Duration = Duration::from_millis(50);
/// A request refused without waiting counts as waiting this long after the refusal. Such a
/// requester asks again on its own: a browser transfer asks for its permit again at most a
/// second later.
const REFUSAL_WAITS_FOR: Duration = Duration::from_secs(2);
const DEFAULT_CURL_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// The most one address of a host gets to connect while others are left to try: long enough for
/// Windows to repeat a request that was lost, short enough that a dead address costs little.
const ADDRESS_SHARE: Duration = Duration::from_secs(3);
/// How much unused speed limit the tunnels of a proxy may catch up on, in seconds. A tunnel that
/// waits wakes up some milliseconds late, and without this each delay would be lost speed.
const PACING_CREDIT: f64 = 0.1;
const PROXY_HEAD_LIMIT: usize = 16 * 1024;
const PROXY_CLIENT_LIMIT: usize = 64;
const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const PROXY_HEAD_TIMEOUT: Duration = Duration::from_secs(15);
const PROXY_RELAY_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Clone)]
pub(crate) struct NetworkGovernor {
    inner: Arc<GovernorInner>,
}

struct GovernorInner {
    state: Mutex<GovernorState>,
    available: Condvar,
}

struct GovernorState {
    per_host_limit: usize,
    active: usize,
    hosts: HashMap<String, usize>,
    wildcards: usize,
    /// Requesters waiting for a slot of each host, and for a wildcard slot, which waits on
    /// every host.
    waiting: HashMap<String, usize>,
    waiting_wildcards: usize,
    /// The last refusal of a request that does not wait, for each host and for a wildcard
    /// slot. A refusal drops the hosts refused longer than `REFUSAL_WAITS_FOR` ago.
    refused: HashMap<String, Instant>,
    refused_wildcard: Option<Instant>,
}

/// Counts a requester as waiting for its scope until it is dropped.
struct Waiter<'a> {
    governor: &'a NetworkGovernor,
    /// `None` for a wildcard.
    host: Option<String>,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        let mut state = self.governor.lock_state();
        match self.host.take() {
            Some(host) => {
                if let Some(count) = state.waiting.get_mut(&host) {
                    *count -= 1;
                    if *count == 0 {
                        state.waiting.remove(&host);
                    }
                }
            }
            None => state.waiting_wildcards -= 1,
        }
    }
}

#[derive(Debug)]
enum LeaseScope {
    Host(String),
    Wildcard,
}

/// A counted network capacity unit. It is deliberately non-cloneable: a permit
/// follows the socket or explicit FTP reservation that owns it until that owner
/// has closed.
#[derive(Debug)]
pub(crate) struct ConnectionLease {
    governor: NetworkGovernor,
    scope: Option<LeaseScope>,
    units: usize,
}

impl std::fmt::Debug for NetworkGovernor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.lock_state();
        formatter
            .debug_struct("NetworkGovernor")
            .field("active", &state.active)
            .field("per_host_limit", &state.per_host_limit)
            .field("wildcards", &state.wildcards)
            .finish()
    }
}

impl NetworkGovernor {
    pub(crate) fn new(per_host_limit: u8) -> Self {
        Self {
            inner: Arc::new(GovernorInner {
                state: Mutex::new(GovernorState {
                    per_host_limit: usize::from(per_host_limit.max(1)),
                    active: 0,
                    hosts: HashMap::new(),
                    wildcards: 0,
                    waiting: HashMap::new(),
                    waiting_wildcards: 0,
                    refused: HashMap::new(),
                    refused_wildcard: None,
                }),
                available: Condvar::new(),
            }),
        }
    }

    pub(crate) fn set_per_host_limit(&self, per_host_limit: u8) {
        let mut state = self.lock_state();
        state.per_host_limit = usize::from(per_host_limit.max(1));
        self.inner.available.notify_all();
    }

    /// A lowered host cap applies immediately to new sockets. Existing actual
    /// sockets are never lied about or force-released; callers can surface this
    /// state until their real close callbacks drain below the new bound.
    pub(crate) fn per_host_limit_pending(&self) -> bool {
        let state = self.lock_state();
        state.wildcards > state.per_host_limit
            || state
                .hosts
                .values()
                .any(|count| count.saturating_add(state.wildcards) > state.per_host_limit)
    }

    /// Current per-host tunnel bound. Media jobs clamp their fragment
    /// parallelism to this so a child never requests tunnels the governor
    /// must reject with 503.
    pub(crate) fn per_host_limit(&self) -> u8 {
        self.lock_state().per_host_limit.min(u8::MAX as usize) as u8
    }

    pub(crate) fn try_acquire_host(&self, host: String) -> Option<ConnectionLease> {
        self.try_acquire(LeaseScope::Host(host), 1)
    }

    /// Whether a requester waits for a slot of `host`, or was refused one without waiting in
    /// the last `REFUSAL_WAITS_FOR`: a connection kept open between requests to it should then
    /// give its slot up. A requester counts for every host when it is after a wildcard slot,
    /// and while the global budget has no room for the largest request (an FTP reservation of
    /// two slots).
    pub(crate) fn host_has_waiters(&self, host: &str) -> bool {
        let state = self.lock_state();
        let now = Instant::now();
        let recent = |at: &Instant| now.saturating_duration_since(*at) < REFUSAL_WAITS_FOR;
        let wildcard =
            state.waiting_wildcards > 0 || state.refused_wildcard.as_ref().is_some_and(recent);
        let anyone = !state.waiting.is_empty() || state.refused.values().any(recent);
        wildcard
            || state.waiting.contains_key(host)
            || state.refused.get(host).is_some_and(recent)
            || (anyone && state.active + 2 > GLOBAL_CONNECTION_BUDGET)
    }

    /// Counts a requester of `scope` as waiting, while the caller holds the state lock.
    fn waiter(&self, state: &mut GovernorState, scope: &LeaseScope) -> Waiter<'_> {
        let host = match scope {
            LeaseScope::Host(host) => {
                *state.waiting.entry(host.clone()).or_insert(0) += 1;
                Some(host.clone())
            }
            LeaseScope::Wildcard => {
                state.waiting_wildcards += 1;
                None
            }
        };
        Waiter {
            governor: self,
            host,
        }
    }

    /// Admission for one proxy tunnel: wait briefly for a finished fragment to release its slot
    /// before answering the client with a retryable 503. The wait is bounded, so a child that
    /// holds every slot of a host still gets its refusal instead of deadlocking the proxy.
    pub(crate) fn acquire_host_for_tunnel(
        &self,
        host: String,
        timeout: Duration,
        headroom: usize,
    ) -> Option<ConnectionLease> {
        let deadline = Instant::now() + timeout;
        let mut waiter = None;
        loop {
            if let Some(lease) = self.try_acquire_host_with_headroom(host.clone(), headroom) {
                return Some(lease);
            }
            if Instant::now() >= deadline {
                return None;
            }
            let mut state = self.lock_state();
            waiter.get_or_insert_with(|| self.waiter(&mut state, &LeaseScope::Host(host.clone())));
            let (next, _) = self
                .inner
                .available
                .wait_timeout(state, TUNNEL_WAIT_STEP)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            drop(next);
        }
    }

    /// A host permit that may exceed the per-host bound by `headroom` slots. The permit
    /// still counts at its host, so downloads see it; only the admission is wider.
    fn try_acquire_host_with_headroom(
        &self,
        host: String,
        headroom: usize,
    ) -> Option<ConnectionLease> {
        let mut state = self.lock_state();
        let count = state.hosts.get(&host).copied().unwrap_or(0);
        let admitted = state.active < GLOBAL_CONNECTION_BUDGET
            && count.saturating_add(state.wildcards)
                < state.per_host_limit.saturating_add(headroom);
        if !admitted {
            return None;
        }
        let scope = LeaseScope::Host(host);
        grant(&mut state, &scope, 1);
        Some(ConnectionLease {
            governor: self.clone(),
            scope: Some(scope),
            units: 1,
        })
    }

    /// `host=<n> wildcards=<n> active=<n> limit=<n>` for a refused admission's log line.
    pub(crate) fn usage_summary(&self, host: &str) -> String {
        let state = self.lock_state();
        format!(
            "host={} wildcards={} active={} limit={}",
            state.hosts.get(host).copied().unwrap_or(0),
            state.wildcards,
            state.active,
            state.per_host_limit
        )
    }

    pub(crate) fn try_acquire_wildcard(&self) -> Option<ConnectionLease> {
        self.try_acquire(LeaseScope::Wildcard, 1)
    }

    /// Waits only before an Easy owns its first socket. This runs in a transfer
    /// worker, never the actor, and checks cancellation while other independent
    /// handles make progress and release capacity.
    fn acquire_host(&self, host: String, control: &TransferControl) -> Result<ConnectionLease> {
        self.acquire(LeaseScope::Host(host), control, None)
    }

    fn acquire_wildcard(&self, control: &TransferControl) -> Result<ConnectionLease> {
        self.acquire(LeaseScope::Wildcard, control, None)
    }

    /// Waits for capacity until `deadline`, when there is one.
    fn acquire(
        &self,
        scope: LeaseScope,
        control: &TransferControl,
        deadline: Option<Instant>,
    ) -> Result<ConnectionLease> {
        let mut waiter = None;
        loop {
            if control.stop_requested() {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Ağ bağlantısı kapasite beklerken durduruldu",
                        "The network connection was stopped while waiting for capacity"
                    )
                );
            }
            let mut state = self.lock_state();
            if can_acquire(&state, &scope, 1) {
                grant(&mut state, &scope, 1);
                return Ok(ConnectionLease {
                    governor: self.clone(),
                    scope: Some(scope),
                    units: 1,
                });
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Ağ bağlantısı için zamanında kapasite açılmadı",
                        "No capacity for the network connection became free in time"
                    )
                );
            }
            waiter.get_or_insert_with(|| self.waiter(&mut state, &scope));
            let (next, _) = self
                .inner
                .available
                .wait_timeout(state, ACQUIRE_POLL)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            drop(next);
        }
    }

    /// FTP needs its control and data sockets concurrently. Reserving both slots
    /// before libcurl opens control prevents two FTP transfers from each holding a
    /// control socket forever while waiting for their data sockets. The reservation
    /// is conservative and is released only after the easy handle has closed.
    pub(crate) fn reserve_ftp(
        &self,
        host: String,
        control: &TransferControl,
    ) -> Result<ConnectionLease> {
        let mut waiter = None;
        loop {
            if control.stop_requested() {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "FTP bağlantısı kapasite beklerken durduruldu",
                        "The FTP connection was stopped while waiting for capacity"
                    )
                );
            }
            let mut state = self.lock_state();
            if state.per_host_limit < 2 {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "FTP aktarımı aynı anda denetim ve veri soketi gerektirir; sunucu başına bağlantı sınırı en az 2 olmalıdır",
                        "An FTP transfer needs a control and a data socket at the same time; the per-server connection limit must be at least 2"
                    )
                );
            }
            let scope = LeaseScope::Host(host.clone());
            if can_acquire(&state, &scope, 2) {
                grant(&mut state, &scope, 2);
                return Ok(ConnectionLease {
                    governor: self.clone(),
                    scope: Some(scope),
                    units: 2,
                });
            }
            waiter.get_or_insert_with(|| self.waiter(&mut state, &scope));
            let (next, _) = self
                .inner
                .available
                .wait_timeout(state, ACQUIRE_POLL)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            drop(next);
        }
    }

    pub(crate) fn easy_for_url(
        &self,
        url: &Url,
        control: &TransferControl,
    ) -> Result<GovernedEasy> {
        self.easy_for_url_by(url, control, None)
    }

    /// Like `easy_for_url`, but fails once `deadline` has passed while the host has no free slot.
    pub(crate) fn easy_for_url_before(
        &self,
        url: &Url,
        control: &TransferControl,
        deadline: Instant,
    ) -> Result<GovernedEasy> {
        self.easy_for_url_by(url, control, Some(deadline))
    }

    fn easy_for_url_by(
        &self,
        url: &Url,
        control: &TransferControl,
        deadline: Option<Instant>,
    ) -> Result<GovernedEasy> {
        let host = canonical_host(url)?;
        // Acquire before libcurl starts its connect/Happy-Eyeballs timers.
        // Waiting inside the first open-socket callback can make a later
        // alternate-address attempt see the first socket's sole host permit.
        let first_socket = self.acquire(LeaseScope::Host(host.clone()), control, deadline)?;
        let mut easy = GovernedEasy::new(
            self.clone(),
            CurlScope::Host(host.clone()),
            control.clone(),
            Some(first_socket),
        )?;
        crate::proxy::current().apply(&mut easy, &host, false);
        Ok(easy)
    }

    /// A handle for `url` that follows redirects on its own. Automatic curl redirects
    /// have no safe hostname hand-off point before the next socket callback. A wildcard
    /// slot conservatively counts against every currently known host, so an undisclosed
    /// redirect cannot bypass a host cap.
    pub(crate) fn wildcard_easy(
        &self,
        url: &str,
        control: &TransferControl,
    ) -> Result<GovernedEasy> {
        let url = Url::parse(url).context(crate::i18n::ui("URL geçersiz", "The URL is invalid"))?;
        let host = canonical_host(&url)?;
        let first_socket = self.acquire_wildcard(control)?;
        let mut easy = GovernedEasy::new(
            self.clone(),
            CurlScope::Wildcard,
            control.clone(),
            Some(first_socket),
        )?;
        crate::proxy::current().apply_with_redirects(&mut easy, &host);
        Ok(easy)
    }

    pub(crate) fn ftp_easy(&self, url: &Url, control: &TransferControl) -> Result<GovernedEasy> {
        let host = canonical_host(url)?;
        let reservation = self.reserve_ftp(host.clone(), control)?;
        let mut easy = GovernedEasy::new(self.clone(), CurlScope::Ftp, control.clone(), None)
            .map(|easy| easy.with_ftp_reservation(reservation))?;
        crate::proxy::current().apply(&mut easy, &host, true);
        Ok(easy)
    }

    fn try_acquire(&self, scope: LeaseScope, units: usize) -> Option<ConnectionLease> {
        let mut state = self.lock_state();
        if !can_acquire(&state, &scope, units) {
            let now = Instant::now();
            state
                .refused
                .retain(|_, at| now.saturating_duration_since(*at) < REFUSAL_WAITS_FOR);
            match scope {
                LeaseScope::Host(host) => {
                    state.refused.insert(host, now);
                }
                LeaseScope::Wildcard => state.refused_wildcard = Some(now),
            }
            return None;
        }
        grant(&mut state, &scope, units);
        Some(ConnectionLease {
            governor: self.clone(),
            scope: Some(scope),
            units,
        })
    }

    fn release(&self, scope: LeaseScope, units: usize) {
        let mut state = self.lock_state();
        match scope {
            LeaseScope::Host(host) => {
                let remove = if let Some(count) = state.hosts.get_mut(&host) {
                    *count = count.saturating_sub(units);
                    *count == 0
                } else {
                    false
                };
                if remove {
                    state.hosts.remove(&host);
                }
            }
            LeaseScope::Wildcard => {
                state.wildcards = state.wildcards.saturating_sub(units);
            }
        }
        state.active = state.active.saturating_sub(units);
        self.inner.available.notify_all();
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, GovernorState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Drop for ConnectionLease {
    fn drop(&mut self) {
        if let Some(scope) = self.scope.take() {
            self.governor.release(scope, self.units);
        }
    }
}

fn can_acquire(state: &GovernorState, scope: &LeaseScope, units: usize) -> bool {
    if units == 0 || state.active.saturating_add(units) > GLOBAL_CONNECTION_BUDGET {
        return false;
    }
    match scope {
        LeaseScope::Host(host) => {
            state
                .hosts
                .get(host)
                .copied()
                .unwrap_or(0)
                .saturating_add(state.wildcards)
                .saturating_add(units)
                <= state.per_host_limit
        }
        LeaseScope::Wildcard => {
            // A wildcard is conservatively present at every host, including a
            // host not yet observed. The independent check is therefore needed
            // even while `hosts` is empty.
            units == 1
                && state.wildcards.saturating_add(units) <= state.per_host_limit
                && state.hosts.values().all(|count| {
                    count.saturating_add(state.wildcards).saturating_add(units)
                        <= state.per_host_limit
                })
        }
    }
}

fn grant(state: &mut GovernorState, scope: &LeaseScope, units: usize) {
    state.active = state.active.saturating_add(units);
    match scope {
        LeaseScope::Host(host) => {
            *state.hosts.entry(host.clone()).or_insert(0) += units;
        }
        LeaseScope::Wildcard => state.wildcards = state.wildcards.saturating_add(units),
    }
}

pub(crate) fn canonical_host(url: &Url) -> Result<String> {
    // Do not derive identity from `host_str()`: its IPv6 serialization includes
    // brackets, while a DNS name needs trailing-dot normalization. `Url` has
    // already applied IDNA and parsed address literals structurally.
    url.host()
        .and_then(canonical_host_form)
        .context(crate::i18n::ui(
            "Ağ adresinde sunucu adı yok",
            "The network address has no host name",
        ))
}

/// The canonical form of a host name typed in the settings: `bücher.example`,
/// `BÜCHER.example` and `xn--bcher-kva.example.` all become `xn--bcher-kva.example`.
pub(crate) fn canonical_host_name(name: &str) -> Option<String> {
    canonical_host_form(Host::parse(name.trim()).ok()?)
}

fn canonical_host_form<S: AsRef<str>>(host: Host<S>) -> Option<String> {
    match host {
        Host::Domain(domain) => {
            let host = domain.as_ref().trim_end_matches('.').to_ascii_lowercase();
            (!host.is_empty()).then_some(host)
        }
        Host::Ipv4(address) => Some(address.to_string()),
        Host::Ipv6(address) => Some(address.to_string()),
    }
}

#[derive(Clone)]
enum CurlScope {
    Host(String),
    Wildcard,
    Ftp,
}

struct SocketEntry {
    lease: Option<ConnectionLease>,
    preconnected: bool,
}

impl SocketEntry {
    fn lease(lease: ConnectionLease) -> Self {
        Self {
            lease: Some(lease),
            preconnected: false,
        }
    }

    fn ftp_reservation() -> Self {
        Self {
            lease: None,
            preconnected: false,
        }
    }
}

/// The addresses libcurl has tried for one connection.
struct ConnectRound {
    started: Instant,
    tried: Vec<IpAddr>,
}

struct CurlSocketState {
    governor: NetworkGovernor,
    scope: CurlScope,
    control: TransferControl,
    /// The handle the callbacks belong to; it calls them, so it is alive in each of them.
    handle: AtomicPtr<curl_sys::CURL>,
    round: Mutex<ConnectRound>,
    connect_timeout_ms: AtomicU64,
    /// The latest connection attempt of the pre-connect callback ran out of `connect_timeout_ms`.
    /// libcurl is only handed a socket it could not get then, and reports that it could not
    /// connect. Every attempt starts with the flag cleared.
    connect_timed_out: AtomicBool,
    // The first permit is acquired before libcurl starts its timers, then
    // transferred to the first actual socket opened by this Easy.
    primed: Mutex<Option<ConnectionLease>>,
    sockets: Mutex<HashMap<curl_sys::curl_socket_t, SocketEntry>>,
    failure: Mutex<Option<String>>,
}

struct CurlSocketCallbacks {
    state: Arc<CurlSocketState>,
}

/// An `Easy` whose socket callbacks are installed for its complete lifetime.
/// Its drop order is intentional: libcurl closes every socket while callback
/// state and its leases are still alive, then any defensively retained mapping
/// is released after `Easy` itself is gone.
pub(crate) struct GovernedEasy {
    easy: Option<Easy>,
    callbacks: CurlSocketCallbacks,
    ftp_reservation: Option<ConnectionLease>,
}

impl GovernedEasy {
    fn new(
        governor: NetworkGovernor,
        scope: CurlScope,
        control: TransferControl,
        first_socket: Option<ConnectionLease>,
    ) -> Result<Self> {
        let state = Arc::new(CurlSocketState {
            governor,
            scope,
            control,
            handle: AtomicPtr::new(std::ptr::null_mut()),
            round: Mutex::new(ConnectRound {
                started: Instant::now(),
                tried: Vec::new(),
            }),
            connect_timeout_ms: AtomicU64::new(DEFAULT_CURL_CONNECT_TIMEOUT.as_millis() as u64),
            connect_timed_out: AtomicBool::new(false),
            primed: Mutex::new(first_socket),
            sockets: Mutex::new(HashMap::new()),
            failure: Mutex::new(None),
        });
        let callbacks = CurlSocketCallbacks { state };
        let mut easy = Easy::new();
        callbacks.install(&mut easy)?;
        Ok(Self {
            easy: Some(easy),
            callbacks,
            ftp_reservation: None,
        })
    }

    fn with_ftp_reservation(mut self, reservation: ConnectionLease) -> Self {
        self.ftp_reservation = Some(reservation);
        self
    }

    /// Keeps the pre-connect callback bounded by the same timeout callers set
    /// on libcurl before a transfer starts.
    pub(crate) fn connect_timeout(
        &mut self,
        timeout: Duration,
    ) -> std::result::Result<(), curl::Error> {
        let milliseconds = timeout.as_millis().min(u64::MAX as u128) as u64;
        self.callbacks
            .state
            .connect_timeout_ms
            .store(milliseconds.max(1), Ordering::Release);
        self.easy_mut().connect_timeout(timeout)
    }

    /// The error a failed transfer reports instead of libcurl's "could not connect": the timeout
    /// when the connect ran out of time in the pre-connect callback, and a failed proxy handshake
    /// when a proxy answered the `CONNECT` request with anything but success. With
    /// `fail_on_error`, libcurl calls that an HTTP error although no server has answered.
    pub(crate) fn reported_error(&self, error: curl::Error) -> curl::Error {
        let unanswered = error.is_http_returned_error()
            && self.easy().response_code().is_ok_and(|status| status == 0);
        if !error.is_couldnt_connect() && !unanswered {
            return error;
        }
        if self
            .callbacks
            .state
            .connect_timed_out
            .load(Ordering::Acquire)
        {
            return curl::Error::new(curl_sys::CURLE_OPERATION_TIMEDOUT);
        }
        if self
            .easy()
            .http_connectcode()
            .is_ok_and(|status| status >= 300)
        {
            let mut refused = curl::Error::new(crate::transfer::CURLE_PROXY);
            if let Some(detail) = error.extra_description() {
                refused.set_extra(detail.to_owned());
            }
            return refused;
        }
        error
    }

    pub(crate) fn network_error(&self) -> Option<String> {
        self.callbacks
            .state
            .failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn easy(&self) -> &Easy {
        self.easy.as_ref().expect("governed curl handle dropped")
    }

    fn easy_mut(&mut self) -> &mut Easy {
        self.easy.as_mut().expect("governed curl handle dropped")
    }
}

impl std::ops::Deref for GovernedEasy {
    type Target = Easy;

    fn deref(&self) -> &Self::Target {
        self.easy()
    }
}

impl std::ops::DerefMut for GovernedEasy {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.easy_mut()
    }
}

impl Drop for GovernedEasy {
    fn drop(&mut self) {
        drop(self.easy.take());
        self.callbacks.release_unclosed();
        drop(self.ftp_reservation.take());
    }
}

impl CurlSocketCallbacks {
    fn install(&self, easy: &mut Easy) -> Result<()> {
        self.state.handle.store(easy.raw(), Ordering::Release);
        let data = Arc::as_ptr(&self.state) as *mut c_void;
        let open: curl_sys::curl_opensocket_callback = curl_open_socket;
        let close: CloseSocketCallback = curl_close_socket;
        let sockopt: SockOptCallback = curl_socket_options;
        for (option, value) in [
            (
                curl_sys::CURLOPT_OPENSOCKETFUNCTION,
                open as *const () as *const c_void,
            ),
            (
                curl_sys::CURLOPT_CLOSESOCKETFUNCTION,
                close as *const () as *const c_void,
            ),
            (
                curl_sys::CURLOPT_SOCKOPTFUNCTION,
                sockopt as *const () as *const c_void,
            ),
        ] {
            let code = unsafe { curl_sys::curl_easy_setopt(easy.raw(), option, value) };
            if code != curl_sys::CURLE_OK {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "libcurl soket yaşam döngüsü aracılığı etkinleştirilemedi",
                        "The libcurl socket lifecycle hook could not be enabled"
                    )
                );
            }
        }
        for option in [
            curl_sys::CURLOPT_OPENSOCKETDATA,
            curl_sys::CURLOPT_CLOSESOCKETDATA,
            curl_sys::CURLOPT_SOCKOPTDATA,
        ] {
            let code = unsafe { curl_sys::curl_easy_setopt(easy.raw(), option, data) };
            if code != curl_sys::CURLE_OK {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "libcurl soket yaşam döngüsü verisi ayarlanamadı",
                        "The libcurl socket lifecycle data could not be set"
                    )
                );
            }
        }
        Ok(())
    }

    fn release_unclosed(&self) {
        let mut sockets = self
            .state
            .sockets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for mut entry in sockets.drain().map(|(_, entry)| entry) {
            drop(entry.lease.take());
        }
        drop(sockets);
        drop(
            self.state
                .primed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take(),
        );
    }
}

type CloseSocketCallback = extern "C" fn(*mut c_void, curl_sys::curl_socket_t) -> c_int;
type SockOptCallback =
    extern "C" fn(*mut c_void, curl_sys::curl_socket_t, curl_sys::curlsocktype) -> c_int;

// curl-sys exposes the option but not these C callback return constants.
const CURL_SOCKOPT_OK: c_int = 0;
const CURL_SOCKOPT_ERROR: c_int = 1;
const CURL_SOCKOPT_ALREADY_CONNECTED: c_int = 2;

extern "C" fn curl_open_socket(
    data: *mut c_void,
    purpose: curl_sys::curlsocktype,
    address: *mut curl_sys::curl_sockaddr,
) -> curl_sys::curl_socket_t {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        if data.is_null() || address.is_null() {
            return curl_sys::CURL_SOCKET_BAD;
        }
        let state = &*(data as *const CurlSocketState);
        state.connect_timed_out.store(false, Ordering::Release);
        if purpose != curl_sys::CURLSOCKTYPE_IPCXN {
            state.fail(crate::i18n::ui(
                "libcurl desteklenmeyen bir soket türü istedi",
                "libcurl requested an unsupported socket type",
            ));
            return curl_sys::CURL_SOCKET_BAD;
        }
        let family = (*address).family;
        let socktype = (*address).socktype;
        if !matches!(family, value if value == AF_INET as i32 || value == AF_INET6 as i32)
            || socktype != SOCK_STREAM
        {
            state.fail(crate::i18n::ui(
                "libcurl desteklenmeyen ağ soketi türü istedi",
                "libcurl requested an unsupported network socket type",
            ));
            return curl_sys::CURL_SOCKET_BAD;
        }

        // Connect before transferring descriptor ownership to libcurl. Its
        // Happy Eyeballs filter otherwise starts another address while the
        // first one is still pending; a host limit of one must serialize those
        // actual sockets rather than reject a valid fallback.
        let entry = state.try_open_entry();
        let mut entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                state.fail(&crate::i18n::ui_format!(
                    "Ağ bağlantısı açılamadı: {error:#}",
                    "The network connection could not be opened: {error:#}",
                    error = error
                ));
                return curl_sys::CURL_SOCKET_BAD;
            }
        };

        let socket = socket(family, socktype, (*address).protocol);
        if socket == INVALID_SOCKET {
            state.fail(crate::i18n::ui(
                "Ağ soketi açılamadı",
                "The network socket could not be opened",
            ));
            drop(entry);
            return curl_sys::CURL_SOCKET_BAD;
        }
        let socket = socket as curl_sys::curl_socket_t;
        if state.preconnects_http() {
            let connected = state.connect_before_curl(socket, address);
            if connected == Err(WSAETIMEDOUT) {
                state.connect_timed_out.store(true, Ordering::Release);
            }
            match connected {
                Ok(()) => entry.preconnected = true,
                Err(error) => {
                    // libcurl has not received this descriptor, so this close
                    // cannot race its close callback or a descriptor reuse.
                    let _ = closesocket(socket as _);
                    drop(entry);
                    WSASetLastError(error);
                    if state.control.stop_requested() {
                        state.fail(crate::i18n::ui(
                            "Ağ bağlantısı açılırken durduruldu",
                            "The network connection was stopped while opening",
                        ));
                    }
                    return curl_sys::CURL_SOCKET_BAD;
                }
            }
        }
        let mut sockets = state
            .sockets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if sockets.contains_key(&socket) {
            // Do not replace the old entry: if libcurl ever reports a reused
            // descriptor before its close callback, replacing it would release
            // the old lease while its lifetime is still uncertain.
            drop(sockets);
            let _ = closesocket(socket as _);
            drop(entry);
            state.fail(crate::i18n::ui(
                "libcurl soket tanıtıcısını yeniden kullandı",
                "libcurl reused a socket handle",
            ));
            return curl_sys::CURL_SOCKET_BAD;
        }
        sockets.insert(socket, entry);
        socket
    }))
    .unwrap_or(curl_sys::CURL_SOCKET_BAD)
}

extern "C" fn curl_socket_options(
    data: *mut c_void,
    socket: curl_sys::curl_socket_t,
    purpose: curl_sys::curlsocktype,
) -> c_int {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        if data.is_null() {
            return CURL_SOCKOPT_ERROR;
        }
        let state = &*(data as *const CurlSocketState);
        if purpose != curl_sys::CURLSOCKTYPE_IPCXN {
            state.fail(crate::i18n::ui(
                "libcurl desteklenmeyen soket seçeneği istedi",
                "libcurl requested an unsupported socket option",
            ));
            return CURL_SOCKOPT_ERROR;
        }
        let preconnected = state
            .sockets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&socket)
            .map(|entry| entry.preconnected);
        match preconnected {
            Some(true) => CURL_SOCKOPT_ALREADY_CONNECTED,
            Some(false) => CURL_SOCKOPT_OK,
            None => {
                state.fail(crate::i18n::ui(
                    "libcurl kayıtsız soket seçeneği istedi",
                    "libcurl requested an unregistered socket option",
                ));
                CURL_SOCKOPT_ERROR
            }
        }
    }))
    .unwrap_or(CURL_SOCKOPT_ERROR)
}

extern "C" fn curl_close_socket(data: *mut c_void, socket: curl_sys::curl_socket_t) -> c_int {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        let close_result = closesocket(socket as _);
        if !data.is_null() {
            let state = &*(data as *const CurlSocketState);
            let entry = state
                .sockets
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&socket);
            if let Some(mut entry) = entry {
                drop(entry.lease.take());
            }
        }
        close_result
    }))
    .unwrap_or(-1)
}

impl CurlSocketState {
    fn preconnects_http(&self) -> bool {
        !matches!(&self.scope, CurlScope::Ftp)
    }

    /// Establishes one address candidate while this callback still owns the
    /// descriptor. A failed candidate is closed before returning
    /// `CURL_SOCKET_BAD`, letting libcurl advance DNS without two live sockets
    /// for the same governed host.
    unsafe fn connect_before_curl(
        &self,
        socket: curl_sys::curl_socket_t,
        address: *const curl_sys::curl_sockaddr,
    ) -> std::result::Result<(), c_int> {
        let length = (*address).addrlen;
        if length > i32::MAX as u32 {
            return Err(WSAEINVAL);
        }
        let name = std::ptr::addr_of!((*address).addr).cast::<SOCKADDR>();
        let current = ip_address(name, (*address).family);
        let limit = Duration::from_millis(self.connect_timeout_ms.load(Ordering::Acquire));
        let left = {
            let mut round = self.lock_round();
            if round.tried.contains(&current) || round.started.elapsed() >= limit {
                round.tried.clear();
            }
            if round.tried.is_empty() {
                round.started = Instant::now();
            }
            round.tried.push(current);
            limit.saturating_sub(round.started.elapsed())
        };
        // libcurl gives up the whole connection at `limit`, so an address that does not answer
        // leaves some of it to the next one. Whether there is one is only looked up for an
        // address that has used its share.
        let share = address_share(left);
        let mut asked = false;
        let out_of_time = |spent: Duration| {
            if spent >= left {
                return true;
            }
            if asked || spent < share {
                return false;
            }
            asked = true;
            self.another_address_left(current, Instant::now() + (left - spent))
        };
        let stop = || self.control.stop_requested();
        connect_in_steps(socket as _, name, length as i32, &stop, out_of_time)?;
        self.lock_round().tried.clear();
        Ok(())
    }

    /// Whether libcurl has an address to try after `current`. It does not tell, so the name is
    /// looked up again, which Windows answers from its cache; no answer by `deadline` counts as
    /// none left. The name of a host behind a proxy is the proxy's to look up.
    fn another_address_left(&self, current: IpAddr, deadline: Instant) -> bool {
        let proxy = crate::proxy::current();
        let requested;
        let peer = if self.through_proxy() {
            proxy.server()
        } else {
            requested = self.requested_host();
            requested.as_deref()
        };
        let Some(peer) = peer else {
            return false;
        };
        let stop = || self.control.stop_requested() || Instant::now() >= deadline;
        let found = crate::proxy::lookup(peer, 0, &stop).unwrap_or_default();
        let round = self.lock_round();
        found.iter().any(|address| address.ip() == current)
            && found
                .iter()
                .any(|address| !round.tried.contains(&address.ip()))
    }

    /// Whether libcurl makes the connection it opens now to the proxy. It decides that itself for
    /// each redirect it follows, by a list that is not exactly the one of `bypasses`.
    fn through_proxy(&self) -> bool {
        const CURLINFO_USED_PROXY: curl_sys::CURLINFO = curl_sys::CURLINFO_LONG + 66;
        let mut used: c_long = 0;
        let code = unsafe {
            curl_sys::curl_easy_getinfo(
                self.handle.load(Ordering::Acquire),
                CURLINFO_USED_PROXY,
                std::ptr::addr_of_mut!(used),
            )
        };
        code != curl_sys::CURLE_OK || used != 0
    }

    /// The host of the address libcurl fetches now, after the redirects it followed on its own.
    fn requested_host(&self) -> Option<String> {
        let mut url: *const c_char = std::ptr::null();
        let url = unsafe {
            let handle = self.handle.load(Ordering::Acquire);
            let code = curl_sys::curl_easy_getinfo(
                handle,
                curl_sys::CURLINFO_EFFECTIVE_URL,
                std::ptr::addr_of_mut!(url),
            );
            if code != curl_sys::CURLE_OK || url.is_null() {
                return None;
            }
            CStr::from_ptr(url).to_str().ok()?
        };
        canonical_host(&Url::parse(url).ok()?).ok()
    }

    fn lock_round(&self) -> std::sync::MutexGuard<'_, ConnectRound> {
        self.round
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn try_open_entry(&self) -> Result<SocketEntry> {
        if self.control.stop_requested() {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Ağ bağlantısı açılmadan durduruldu",
                    "The network connection was stopped before opening"
                )
            );
        }
        if let Some(lease) = self
            .primed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            return Ok(SocketEntry::lease(lease));
        }
        let owns_socket = !self
            .sockets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty();
        let entry = match &self.scope {
            CurlScope::Host(host) if owns_socket => self
                .governor
                .try_acquire_host(host.clone())
                .map(SocketEntry::lease)
                .context(crate::i18n::ui(
                    "Aynı libcurl aktarımı ek bağlantı kapasitesini bekleyemez",
                    "The same libcurl transfer cannot wait for additional connection capacity",
                )),
            CurlScope::Host(host) => self
                .governor
                .acquire_host(host.clone(), &self.control)
                .map(SocketEntry::lease),
            CurlScope::Wildcard if owns_socket => self
                .governor
                .try_acquire_wildcard()
                .map(SocketEntry::lease)
                .context(crate::i18n::ui(
                    "Aynı libcurl aktarımı ek bağlantı kapasitesini bekleyemez",
                    "The same libcurl transfer cannot wait for additional connection capacity",
                )),
            CurlScope::Wildcard => self
                .governor
                .acquire_wildcard(&self.control)
                .map(SocketEntry::lease),
            CurlScope::Ftp => {
                let sockets = self
                    .sockets
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if sockets.len() >= 2 {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "FTP iki eşzamanlı soket sınırını aştı",
                            "FTP exceeded the limit of two concurrent sockets"
                        )
                    );
                }
                Ok(SocketEntry::ftp_reservation())
            }
        };
        entry
    }

    fn fail(&self, message: &str) {
        let mut failure = self
            .failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if failure.is_none() {
            *failure = Some(message.to_string());
        }
    }
}

/// The time an address gets out of the `left` of a connect limit while others are left to try.
pub(crate) fn address_share(left: Duration) -> Duration {
    ADDRESS_SHARE.min(left / 2)
}

/// The IP address of a socket address of `family`, `AF_INET6` or else `AF_INET`.
unsafe fn ip_address(name: *const SOCKADDR, family: c_int) -> IpAddr {
    if family == c_int::from(AF_INET6) {
        let name = name.cast::<SOCKADDR_IN6>().read_unaligned();
        IpAddr::from(name.sin6_addr.u.Byte)
    } else {
        let name = name.cast::<SOCKADDR_IN>().read_unaligned();
        IpAddr::from(name.sin_addr.S_un.S_addr.to_ne_bytes())
    }
}

/// `address` as Winsock takes it, and its length.
fn socket_name(address: &SocketAddr) -> (SOCKADDR_INET, c_int) {
    match address {
        SocketAddr::V4(address) => {
            let name = SOCKADDR_IN {
                sin_family: AF_INET,
                sin_port: address.port().to_be(),
                sin_addr: IN_ADDR {
                    S_un: IN_ADDR_0 {
                        S_addr: u32::from_ne_bytes(address.ip().octets()),
                    },
                },
                sin_zero: [0; 8],
            };
            let length = size_of::<SOCKADDR_IN>() as c_int;
            (SOCKADDR_INET { Ipv4: name }, length)
        }
        SocketAddr::V6(address) => {
            let name = SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                sin6_port: address.port().to_be(),
                sin6_flowinfo: address.flowinfo(),
                sin6_addr: IN6_ADDR {
                    u: IN6_ADDR_0 {
                        Byte: address.ip().octets(),
                    },
                },
                Anonymous: SOCKADDR_IN6_0 {
                    sin6_scope_id: address.scope_id(),
                },
            };
            let length = size_of::<SOCKADDR_IN6>() as c_int;
            (SOCKADDR_INET { Ipv6: name }, length)
        }
    }
}

/// Connects `socket`, which it makes non-blocking, and waits for the answer in short steps until
/// `stop`, or until `out_of_time` for the time spent so far. A failure is a Winsock error code.
unsafe fn connect_in_steps(
    socket: SOCKET,
    name: *const SOCKADDR,
    length: c_int,
    stop: &dyn Fn() -> bool,
    mut out_of_time: impl FnMut(Duration) -> bool,
) -> std::result::Result<(), c_int> {
    let mut nonblocking = 1u32;
    if ioctlsocket(socket, FIONBIO, &mut nonblocking) != 0 {
        return Err(WSAGetLastError());
    }
    let started = Instant::now();
    if connect(socket, name, length) == 0 {
        return Ok(());
    }
    let error = WSAGetLastError();
    if error == WSAEISCONN {
        return Ok(());
    }
    if !matches!(error, WSAEWOULDBLOCK | WSAEINPROGRESS | WSAEALREADY) {
        return Err(error);
    }
    loop {
        if stop() {
            return Err(WSAECANCELLED);
        }
        if out_of_time(started.elapsed()) {
            return Err(WSAETIMEDOUT);
        }
        let mut poll = WSAPOLLFD {
            fd: socket,
            events: POLLOUT,
            revents: 0,
        };
        let ready = WSAPoll(&mut poll, 1, ACQUIRE_POLL.as_millis() as c_int);
        if ready < 0 {
            return Err(WSAGetLastError());
        }
        if ready == 0 || poll.revents & (POLLOUT | POLLERR | POLLHUP | POLLNVAL) == 0 {
            continue;
        }
        if stop() {
            return Err(WSAECANCELLED);
        }
        let mut socket_error = 0i32;
        let mut length = size_of::<i32>() as c_int;
        if getsockopt(
            socket,
            SOL_SOCKET,
            SO_ERROR,
            std::ptr::addr_of_mut!(socket_error).cast(),
            &mut length,
        ) != 0
        {
            return Err(WSAGetLastError());
        }
        return if socket_error == 0 {
            Ok(())
        } else {
            Err(socket_error)
        };
    }
}

/// `TcpStream::connect_timeout` that `stop` ends early.
pub(crate) fn connect_address(
    address: &SocketAddr,
    limit: Duration,
    stop: &dyn Fn() -> bool,
) -> io::Result<TcpStream> {
    let (name, length) = socket_name(address);
    let family = if address.is_ipv6() { AF_INET6 } else { AF_INET };
    let connected = unsafe {
        let socket = WSASocketW(
            c_int::from(family),
            SOCK_STREAM,
            0,
            std::ptr::null(),
            0,
            WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
        );
        if socket == INVALID_SOCKET {
            return Err(io::Error::from_raw_os_error(WSAGetLastError()));
        }
        // The stream closes the socket however the attempt ends.
        let stream = TcpStream::from_raw_socket(socket as _);
        let name = std::ptr::addr_of!(name).cast();
        connect_in_steps(socket, name, length, stop, |spent| spent >= limit).map(|()| stream)
    };
    let stream = connected.map_err(io::Error::from_raw_os_error)?;
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// Waits in short steps until `stream` has bytes to read or is closed, at most until `deadline`
/// and only while there is no `stop`: a stop from another thread does not wake a blocked read.
pub(crate) fn wait_readable(
    stream: &TcpStream,
    deadline: Instant,
    stop: &dyn Fn() -> bool,
) -> io::Result<()> {
    loop {
        if stop() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut poll = WSAPOLLFD {
            fd: stream.as_raw_socket() as _,
            events: POLLRDNORM,
            revents: 0,
        };
        let ready = unsafe { WSAPoll(&mut poll, 1, ACQUIRE_POLL.as_millis() as c_int) };
        if ready < 0 {
            return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
        }
        if ready > 0 {
            return Ok(());
        }
    }
}

/// The time from `now` to `deadline` as a curl timeout, or `None` when less than a millisecond
/// is left. The curl crate hands libcurl whole milliseconds and libcurl reads 0 as no total limit
/// (and as its 300 s default for the connect limit), so a shorter remainder would not expire.
pub(crate) fn time_left(deadline: Instant, now: Instant) -> Option<Duration> {
    let left = deadline.saturating_duration_since(now);
    (left >= Duration::from_millis(1)).then_some(left)
}

/// A private loopback HTTP CONNECT proxy for one child process. It does not
/// decrypt TLS and only creates an outbound socket after authenticating the
/// capability passed to that child. Every outbound socket owns a governor lease.
/// Epoch milliseconds shared by the proxy and the child liveness watchdog.
pub(crate) fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) struct ExternalProxy {
    shared: Arc<ProxyShared>,
    accept_thread: Option<JoinHandle<()>>,
    proxy_url: String,
}

struct ProxyShared {
    governor: NetworkGovernor,
    /// Extra per-host admission for this child (metadata inspection), see
    /// `NetworkGovernor::acquire_host_for_tunnel`.
    headroom: usize,
    control: TransferControl,
    /// Whether the child keeps to the speed limit of `control`.
    paced: bool,
    pacer: Pacer,
    capability: Vec<u8>,
    stopping: AtomicBool,
    active_clients: AtomicUsize,
    next_tunnel: AtomicU64,
    /// When the child last asked this proxy for an outbound connection. A fragment
    /// retry loop keeps attempting at most a backoff apart, so this stays fresh
    /// while the downloader itself is deliberately silent.
    last_outbound_at: Arc<AtomicU64>,
    tunnels: Mutex<HashMap<u64, TcpStream>>,
}

impl Drop for ProxyShared {
    fn drop(&mut self) {
        self.capability.fill(0);
    }
}

/// The speed limit of a child, shared by all tunnels of its proxy. A tunnel takes an allowance
/// before it reads from its server, so a limit that changes applies to the very next read.
struct Pacer {
    state: Mutex<PacerState>,
}

struct PacerState {
    /// The bytes read beyond what the limit allowed until `at`; below zero, how many it still
    /// allows.
    ahead: f64,
    at: Instant,
}

impl Pacer {
    fn new() -> Self {
        Self {
            state: Mutex::new(PacerState {
                ahead: 0.0,
                at: Instant::now(),
            }),
        }
    }

    /// How many bytes a tunnel may read now under `limit` bytes per second (0 is no limit), or
    /// how long it waits before it asks again. What it leaves unread goes to `give_back`.
    fn take(&self, limit: u64) -> std::result::Result<usize, Duration> {
        if limit == 0 {
            return Ok(RELAY_BUFFER);
        }
        let rate = limit as f64;
        let mut state = self.lock();
        let now = Instant::now();
        let allowed = now.saturating_duration_since(state.at).as_secs_f64() * rate;
        state.at = now;
        state.ahead = (state.ahead - allowed).max(-rate * PACING_CREDIT);
        if state.ahead > 0.0 {
            return Err(Duration::from_secs_f64(state.ahead / rate).min(ACQUIRE_POLL));
        }
        // Small reads keep the bytes flowing in every tunnel under a low limit.
        let bytes = (limit / 16).clamp(1024, RELAY_BUFFER as u64) as usize;
        state.ahead += bytes as f64;
        Ok(bytes)
    }

    fn give_back(&self, bytes: usize) {
        self.lock().ahead -= bytes as f64;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PacerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl ExternalProxy {
    /// A proxy for a media download, whose child keeps to the speed limit of `control`.
    pub(crate) fn spawn(governor: NetworkGovernor, control: TransferControl) -> Result<Self> {
        Self::spawn_with(governor, control, 0, true)
    }

    /// A proxy for a short metadata inspection. Inspection opens only a few requests,
    /// so it is admitted `INSPECTION_HEADROOM` slots above the per-host bound: a running
    /// download from the same host, or browser permits, cannot starve it. The speed limit
    /// is for downloads; an inspection does not wait for it.
    pub(crate) fn spawn_for_inspection(
        governor: NetworkGovernor,
        control: TransferControl,
    ) -> Result<Self> {
        Self::spawn_with(governor, control, INSPECTION_HEADROOM, false)
    }

    /// A proxy for a live stream recording. Its reader keeps a socket to the playlist it
    /// reloads and one or two to the segments, often on the same host, next to the tool's
    /// own kept-alive socket; within the bare per-host bound its next request is refused
    /// and the recording stalls. One stream is recorded at its own pace, so the few extra
    /// slots do not add download pressure on the host. It keeps to the speed limit like a
    /// download.
    pub(crate) fn spawn_for_live_recording(
        governor: NetworkGovernor,
        control: TransferControl,
    ) -> Result<Self> {
        Self::spawn_with(governor, control, LIVE_RECORDING_HEADROOM, true)
    }

    fn spawn_with(
        governor: NetworkGovernor,
        control: TransferControl,
        headroom: usize,
        paced: bool,
    ) -> Result<Self> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).context(
            crate::i18n::ui(
                "Yerel medya aracısı başlatılamadı",
                "The local media proxy could not be started",
            ),
        )?;
        listener.set_nonblocking(true).context(crate::i18n::ui(
            "Yerel medya aracısı dinleme kipine alınamadı",
            "The local media proxy could not be set to listening mode",
        ))?;
        let address = listener.local_addr().context(crate::i18n::ui(
            "Yerel medya aracısı adresi okunamadı",
            "The local media proxy address could not be read",
        ))?;
        let capability = Uuid::new_v4().simple().to_string().into_bytes();
        let proxy_url = format!(
            "http://ssdownload:{}@{}:{}",
            String::from_utf8_lossy(&capability),
            address.ip(),
            address.port()
        );
        let shared = Arc::new(ProxyShared {
            governor,
            headroom,
            control,
            paced,
            pacer: Pacer::new(),
            capability,
            stopping: AtomicBool::new(false),
            active_clients: AtomicUsize::new(0),
            next_tunnel: AtomicU64::new(1),
            last_outbound_at: Arc::new(AtomicU64::new(now_epoch_ms())),
            tunnels: Mutex::new(HashMap::new()),
        });
        let server = Arc::clone(&shared);
        let accept_thread = thread::Builder::new()
            .name("media-network-proxy".into())
            .spawn(move || proxy_accept_loop(listener, server))
            .context(crate::i18n::ui(
                "Yerel medya aracısı iş parçacığı başlatılamadı",
                "The local media proxy thread could not be started",
            ))?;
        Ok(Self {
            shared,
            accept_thread: Some(accept_thread),
            proxy_url,
        })
    }

    pub(crate) fn proxy_url(&self) -> &str {
        &self.proxy_url
    }

    /// Shared timestamp of the child's most recent outbound connection attempt.
    pub(crate) fn outbound_ping(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.shared.last_outbound_at)
    }

    pub(crate) fn apply_environment(&self, command: &mut Command) {
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "FTP_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "ftp_proxy",
            "NO_PROXY",
            "no_proxy",
        ] {
            command.env_remove(name);
        }
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "FTP_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "ftp_proxy",
        ] {
            command.env(name, &self.proxy_url);
        }
    }

    /// yt-dlp reads this from its private stdin configuration rather than a
    /// persistent config file. Callers must redact the proxy URL from every
    /// captured diagnostic; the child environment also reaches FFmpeg and Deno
    /// descendants.
    pub(crate) fn append_ytdlp_configuration(&self, config: &mut Vec<u8>) -> Result<()> {
        let quote =
            |value: &str| format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""));
        writeln!(config, "--proxy")?;
        writeln!(config, "{}", quote(&self.proxy_url))?;
        // FFmpeg can be selected by yt-dlp for HLS/DASH. Its inherited proxy
        // environment is supplemented by the documented input option, so it
        // has no direct HTTP fallback path.
        writeln!(config, "--downloader-args")?;
        writeln!(
            config,
            "{}",
            quote(&format!("ffmpeg_i:-http_proxy {}", self.proxy_url))
        )?;
        Ok(())
    }

    pub(crate) fn stop(&self) {
        if !self.shared.stopping.swap(true, Ordering::AcqRel) {
            self.shared.close_tunnels();
        }
    }
}

impl Drop for ExternalProxy {
    fn drop(&mut self) {
        self.stop();
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
        // String guarantees UTF-8 here because the capability is ASCII. This
        // is the standard-library escape hatch needed to overwrite its backing
        // allocation before release.
        unsafe { self.proxy_url.as_mut_vec().fill(0) };
    }
}

fn proxy_accept_loop(listener: TcpListener, shared: Arc<ProxyShared>) {
    let mut workers = Vec::new();
    while !shared.is_stopping() {
        match listener.accept() {
            Ok((stream, _)) => {
                // Winsock can inherit the listener's nonblocking state. Relay
                // uses blocking Read/Write plus timeouts, so explicitly reset
                // each accepted child socket before handing it to a worker.
                // Otherwise a transient WouldBlock is treated as EOF and can
                // make an HTTP client observe a curl 52 empty reply.
                if stream.set_nonblocking(false).is_err() {
                    let _ = write_proxy_error(
                        stream,
                        503,
                        crate::i18n::ui(
                            "Yerel ağ aracısı başlatılamadı",
                            "The local network proxy could not be started",
                        ),
                    );
                    continue;
                }
                if shared.active_clients.fetch_add(1, Ordering::AcqRel) >= PROXY_CLIENT_LIMIT {
                    shared.active_clients.fetch_sub(1, Ordering::AcqRel);
                    let _ = write_proxy_error(
                        stream,
                        503,
                        crate::i18n::ui("Yerel ağ aracısı dolu", "The local network proxy is full"),
                    );
                } else {
                    let worker_shared = Arc::clone(&shared);
                    match thread::Builder::new()
                        .name("media-network-tunnel".into())
                        .spawn(move || {
                            proxy_client(stream, &worker_shared);
                            worker_shared.active_clients.fetch_sub(1, Ordering::AcqRel);
                        }) {
                        Ok(worker) => workers.push(worker),
                        Err(_) => {
                            shared.active_clients.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break,
        }
        let mut index = 0;
        while index < workers.len() {
            if workers[index].is_finished() {
                let worker = workers.swap_remove(index);
                let _ = worker.join();
            } else {
                index += 1;
            }
        }
    }
    shared.stopping.store(true, Ordering::Release);
    shared.close_tunnels();
    for worker in workers {
        let _ = worker.join();
    }
}

/// The loopback proxy's capability credential is missing, duplicated or wrong. Answered
/// with 407 so a client that waits for the challenge retries with its credentials.
#[derive(Debug)]
struct ProxyAuthRejected(&'static str);

impl std::fmt::Display for ProxyAuthRejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for ProxyAuthRejected {}

/// Serves a client until its connection ends. A client keeps the connection for its next plain
/// request, which can be for another server.
fn proxy_client(mut client: TcpStream, shared: &Arc<ProxyShared>) {
    let mut received = Some(Vec::with_capacity(2048));
    while let Some(start) = received {
        received = proxy_request(&mut client, start, shared);
    }
}

/// Serves the request that begins with `received`, and returns the start of the one that the
/// client sends after it on the same connection.
fn proxy_request(
    client: &mut TcpStream,
    received: Vec<u8>,
    shared: &Arc<ProxyShared>,
) -> Option<Vec<u8>> {
    let head = read_proxy_head(client, received, &|| shared.is_stopping());
    let parsed = match head.and_then(|head| parse_proxy_request(shared, &head)) {
        Ok(request) => request,
        Err(error) => {
            let status = if error.is::<ProxyAuthRejected>() {
                407
            } else {
                400
            };
            let _ = write_proxy_error(
                client,
                status,
                crate::i18n::ui(
                    "Yerel ağ aracısı isteği reddedildi",
                    "The local network proxy rejected the request",
                ),
            );
            return None;
        }
    };
    if shared.is_stopping() {
        let _ = write_proxy_error(
            client,
            503,
            crate::i18n::ui(
                "Yerel ağ aracısı durduruldu",
                "The local network proxy was stopped",
            ),
        );
        return None;
    }

    // A fragment that just finished releases its slot, so a saturated request waits briefly
    // instead of pushing the downloader straight into its retry path; past the bound it still
    // receives a retryable proxy response and no live tunnel is released early.
    let deadline = Instant::now() + TUNNEL_WAIT;
    let lease = match acquire_tunnel_slot(shared, &parsed.host, Some(deadline)) {
        Some(lease) => lease,
        // The child of a proxy that stops is gone.
        None if shared.is_stopping() => return None,
        None => {
            crate::logging::record(
                crate::logging::Event::warn("proxy.reject")
                    .host(parsed.host.clone())
                    .detail(format!(
                        "The local network helper has no tunnel capacity left; the request was rejected after waiting ({} open={})",
                        shared.governor.usage_summary(&parsed.host),
                        shared.open_tunnels()
                    )),
            );
            let _ = write_proxy_error(
                client,
                503,
                crate::i18n::ui(
                    "Ağ bağlantısı kapasitesi dolu",
                    "Network connection capacity is full",
                ),
            );
            return None;
        }
    };
    let mut upstream = match connect_target(&parsed.host, parsed.port, shared) {
        Ok(stream) => stream,
        Err(_) => {
            let _ = write_proxy_error(
                client,
                502,
                crate::i18n::ui(
                    "Uzak ağ bağlantısı açılamadı",
                    "The remote network connection could not be opened",
                ),
            );
            return None;
        }
    };

    let registration = match TunnelRegistration::new(shared, client, &upstream) {
        Ok(registration) => registration,
        Err(_) => {
            let _ = write_proxy_error(
                client,
                503,
                crate::i18n::ui(
                    "Yerel ağ aracısı tünel açamadı",
                    "The local network proxy could not open the tunnel",
                ),
            );
            return None;
        }
    };
    if parsed.body.is_none() {
        if client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .is_err()
        {
            return None;
        }
    } else if upstream.write_all(&parsed.forward_head).is_err() {
        let _ = write_proxy_error(
            client,
            502,
            crate::i18n::ui(
                "Uzak ağ isteği gönderilemedi",
                "The remote network request could not be sent",
            ),
        );
        return None;
    }
    if !parsed.trailing.is_empty() && upstream.write_all(&parsed.trailing).is_err() {
        return None;
    }
    let body = parsed
        .body
        .map(|length| length - parsed.trailing.len() as u64);
    let next = relay(client, upstream, lease, shared, &parsed.host, body);
    drop(registration);
    next
}

struct ProxyRequest {
    host: String,
    port: u16,
    /// The length of the body of a plain request; `None` for a tunnel, which has no end.
    body: Option<u64>,
    forward_head: Vec<u8>,
    trailing: Vec<u8>,
}

struct ProxyFrame {
    head: Vec<u8>,
    trailing: Vec<u8>,
}

fn read_proxy_head(
    client: &mut TcpStream,
    mut buffer: Vec<u8>,
    stop: &dyn Fn() -> bool,
) -> Result<ProxyFrame> {
    let deadline = Instant::now() + PROXY_HEAD_TIMEOUT;
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let trailing = buffer.split_off(end + 4);
            return Ok(ProxyFrame {
                head: buffer,
                trailing,
            });
        }
        let read = wait_readable(client, deadline, stop)
            .and_then(|()| client.read(&mut chunk))
            .context(crate::i18n::ui(
                "Yerel ağ aracısı isteği okunamadı",
                "The local network proxy request could not be read",
            ))?;
        if read == 0 {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Yerel ağ aracısı isteği erken kapandı",
                    "The local network proxy request closed early"
                )
            );
        }
        if buffer.len().saturating_add(read) > PROXY_HEAD_LIMIT {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Yerel ağ aracısı başlık sınırı aşıldı",
                    "The local network proxy header limit was exceeded"
                )
            );
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn parse_proxy_request(shared: &ProxyShared, frame: &ProxyFrame) -> Result<ProxyRequest> {
    let head = std::str::from_utf8(&frame.head).context(crate::i18n::ui(
        "Yerel ağ aracısı başlığı UTF-8 değil",
        "The local network proxy header is not UTF-8",
    ))?;
    let mut lines = head.strip_suffix("\r\n\r\n").unwrap_or(head).split("\r\n");
    let request_line = lines.next().context(crate::i18n::ui(
        "Yerel ağ aracısı istek satırı eksik",
        "The local network proxy request line is missing",
    ))?;
    let mut fields = request_line.split_ascii_whitespace();
    let method = fields.next().context(crate::i18n::ui(
        "Yerel ağ aracısı yöntemi eksik",
        "The local network proxy method is missing",
    ))?;
    let target = fields.next().context(crate::i18n::ui(
        "Yerel ağ aracısı hedefi eksik",
        "The local network proxy target is missing",
    ))?;
    let version = fields.next().context(crate::i18n::ui(
        "Yerel ağ aracısı HTTP sürümü eksik",
        "The local network proxy HTTP version is missing",
    ))?;
    if fields.next().is_some()
        || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
        || method.is_empty()
        || !method.bytes().all(|byte| byte.is_ascii_uppercase())
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Yerel ağ aracısı istek satırı geçersiz",
                "The local network proxy request line is invalid"
            )
        );
    }

    let mut proxy_authorization = None;
    let mut connection_options = Vec::new();
    let mut retained = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').context(crate::i18n::ui(
            "Yerel ağ aracısı başlığı geçersiz",
            "The local network proxy header is invalid",
        ))?;
        if name.is_empty()
            || !is_http_token(name)
            || value
                .bytes()
                .any(|byte| byte == 0 || byte == 0x7f || (byte < 0x20 && byte != b'\t'))
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Yerel ağ aracısı başlığı geçersiz",
                    "The local network proxy header is invalid"
                )
            );
        }
        let value = value.trim();
        if name.eq_ignore_ascii_case("proxy-authorization") {
            if proxy_authorization.replace(value.to_string()).is_some() {
                return Err(ProxyAuthRejected(crate::i18n::ui(
                    "Yerel ağ aracısı kimlik başlığı yinelenmiş",
                    "The local network proxy authentication header is duplicated",
                ))
                .into());
            }
            continue;
        }
        if name.eq_ignore_ascii_case("connection") || name.eq_ignore_ascii_case("proxy-connection")
        {
            for option in value.split(',').map(str::trim) {
                if !is_http_token(option) {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Yerel ağ aracısı bağlantı başlığı geçersiz",
                            "The local network proxy connection header is invalid"
                        )
                    );
                }
                connection_options.push(option.to_ascii_lowercase());
            }
            continue;
        }
        retained.push((name, value));
    }
    if !proxy_authorization
        .as_deref()
        .is_some_and(|value| capability_matches(shared, value))
    {
        return Err(ProxyAuthRejected(crate::i18n::ui(
            "Yerel ağ aracısı kimliği doğrulanamadı",
            "The local network proxy authentication failed",
        ))
        .into());
    }

    if method == "CONNECT" {
        let (host, port) = proxy_authority(target)?;
        return Ok(ProxyRequest {
            host,
            port,
            body: None,
            forward_head: Vec::new(),
            trailing: frame.trailing.clone(),
        });
    }

    let target_url = Url::parse(target).context(crate::i18n::ui(
        "Yerel ağ aracısı HTTP hedefi geçersiz",
        "The local network proxy HTTP target is invalid",
    ))?;
    if target_url.scheme() != "http"
        || target_url.host_str().is_none()
        || !target_url.username().is_empty()
        || target_url.password().is_some()
        || target_url.fragment().is_some()
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Yerel ağ aracısı yalnız HTTP veya CONNECT hedefi kabul eder",
                "The local network proxy accepts only HTTP or CONNECT targets"
            )
        );
    }
    let host = canonical_host(&target_url)?;
    let port = target_url.port_or_known_default().context(crate::i18n::ui(
        "Yerel ağ aracısı HTTP bağlantı noktası geçersiz",
        "The local network proxy HTTP port is invalid",
    ))?;
    let mut path = target_url.path().to_string();
    if path.is_empty() {
        path.push('/');
    }
    if let Some(query) = target_url.query() {
        path.push('?');
        path.push_str(query);
    }
    let authority = match target_url.host().context(crate::i18n::ui(
        "Yerel ağ aracısı HTTP sunucusu eksik",
        "The local network proxy HTTP host is missing",
    ))? {
        Host::Domain(value) => value.to_owned(),
        Host::Ipv4(value) => value.to_string(),
        Host::Ipv6(value) => format!("[{value}]"),
    };
    let authority = if target_url.port().is_some() {
        format!("{authority}:{port}")
    } else {
        authority
    };
    let body = plain_body_length(&retained)
        .filter(|length| frame.trailing.len() as u64 <= *length)
        .context(crate::i18n::ui(
            "Yerel ağ aracısı başlığı geçersiz",
            "The local network proxy header is invalid",
        ))?;
    let mut forward_head =
        format!("{method} {path} {version}\r\nHost: {authority}\r\n").into_bytes();
    for (name, value) in retained {
        if strip_proxy_header(name, &connection_options) {
            continue;
        }
        forward_head.extend_from_slice(name.as_bytes());
        forward_head.extend_from_slice(b": ");
        forward_head.extend_from_slice(value.as_bytes());
        forward_head.extend_from_slice(b"\r\n");
    }
    forward_head.extend_from_slice(b"Connection: close\r\n\r\n");
    Ok(ProxyRequest {
        host,
        port,
        body: Some(body),
        forward_head,
        trailing: frame.trailing.clone(),
    })
}

/// The length of the body of a request with these headers. `None` when they do not state it in
/// one plain way: only a known end keeps the next request of the connection from the server of
/// this one.
fn plain_body_length(headers: &[(&str, &str)]) -> Option<u64> {
    let of = |wanted: &str| {
        headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| *value)
            .collect::<Vec<_>>()
    };
    if !of("transfer-encoding").is_empty() {
        return None;
    }
    match of("content-length")[..] {
        [] => Some(0),
        [length] if length.bytes().all(|byte| byte.is_ascii_digit()) => length.parse().ok(),
        _ => None,
    }
}

fn is_http_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

fn strip_proxy_header(name: &str, connection_options: &[String]) -> bool {
    // A proxy terminates its own connection semantics. In particular, Chrome
    // impersonation sends h2c Upgrade/HTTP2-Settings through curl_cffi; sending
    // those after replacing Connection with `close` makes an HTTP/1 origin
    // legitimately tear down the request without a response.
    name.eq_ignore_ascii_case("host")
        || name.eq_ignore_ascii_case("connection")
        || name.eq_ignore_ascii_case("proxy-connection")
        || name.eq_ignore_ascii_case("proxy-authenticate")
        || name.eq_ignore_ascii_case("proxy-authorization")
        || name.eq_ignore_ascii_case("keep-alive")
        || name.eq_ignore_ascii_case("te")
        || name.eq_ignore_ascii_case("trailer")
        || name.eq_ignore_ascii_case("upgrade")
        || name.eq_ignore_ascii_case("http2-settings")
        || connection_options
            .iter()
            .any(|option| name.eq_ignore_ascii_case(option))
}

fn proxy_authority(value: &str) -> Result<(String, u16)> {
    if value.len() > 512
        || value.contains(['/', '?', '#', '@', '\\'])
        || value
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Yerel ağ aracısı CONNECT hedefi geçersiz",
                "The local network proxy CONNECT target is invalid"
            )
        );
    }

    // `Url::port()` deliberately erases a scheme's explicit default (for
    // example CONNECT `example.test:80`), but CONNECT requires an explicit
    // authority port. Split it before asking `Url` to validate the host.
    let (host_text, port_text, bracketed) = if let Some(rest) = value.strip_prefix('[') {
        let end = rest.find(']').context(crate::i18n::ui(
            "Yerel ağ aracısı CONNECT IPv6 hedefi geçersiz",
            "The local network proxy CONNECT IPv6 target is invalid",
        ))?;
        let host = &rest[..end];
        let port = rest[end + 1..].strip_prefix(':').context(crate::i18n::ui(
            "Yerel ağ aracısı CONNECT bağlantı noktası eksik",
            "The local network proxy CONNECT port is missing",
        ))?;
        if port.contains(':') {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Yerel ağ aracısı CONNECT bağlantı noktası geçersiz",
                    "The local network proxy CONNECT port is invalid"
                )
            );
        }
        (host, port, true)
    } else {
        let (host, port) = value.rsplit_once(':').context(crate::i18n::ui(
            "Yerel ağ aracısı CONNECT bağlantı noktası eksik",
            "The local network proxy CONNECT port is missing",
        ))?;
        if host.is_empty() || host.contains(':') {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Yerel ağ aracısı CONNECT hedefi geçersiz",
                    "The local network proxy CONNECT target is invalid"
                )
            );
        }
        (host, port, false)
    };
    let port: u16 = port_text.parse().context(crate::i18n::ui(
        "Yerel ağ aracısı CONNECT bağlantı noktası geçersiz",
        "The local network proxy CONNECT port is invalid",
    ))?;
    if port == 0 {
        bail!(
            "{}",
            crate::i18n::ui(
                "Yerel ağ aracısı CONNECT bağlantı noktası geçersiz",
                "The local network proxy CONNECT port is invalid"
            )
        );
    }
    let authority = if bracketed {
        format!("[{host_text}]")
    } else {
        host_text.to_owned()
    };
    let target = Url::parse(&format!("http://{authority}/")).context(crate::i18n::ui(
        "Yerel ağ aracısı CONNECT hedefi geçersiz",
        "The local network proxy CONNECT target is invalid",
    ))?;
    if target.username() != "" || target.password().is_some() || target.path() != "/" {
        bail!(
            "{}",
            crate::i18n::ui(
                "Yerel ağ aracısı CONNECT hedefi geçersiz",
                "The local network proxy CONNECT target is invalid"
            )
        );
    }
    Ok((canonical_host(&target)?, port))
}

fn connect_target(host: &str, port: u16, shared: &ProxyShared) -> Result<TcpStream> {
    shared
        .last_outbound_at
        .store(now_epoch_ms(), Ordering::Release);
    // The configured outbound proxy (direct, HTTP CONNECT or SOCKS5) opens the tunnel.
    let stop = || shared.is_stopping();
    crate::proxy::current().connect(host, port, PROXY_CONNECT_TIMEOUT, &stop)
}

struct TunnelRegistration {
    shared: Arc<ProxyShared>,
    client: u64,
    upstream: u64,
}

impl TunnelRegistration {
    fn new(shared: &Arc<ProxyShared>, client: &TcpStream, upstream: &TcpStream) -> Result<Self> {
        // Complete both fallible clones before mutating the shutdown registry;
        // otherwise a failed upstream clone would strand the client entry.
        let client_clone = client.try_clone()?;
        let upstream_clone = upstream.try_clone()?;
        let client_id = shared.next_tunnel.fetch_add(1, Ordering::Relaxed);
        let upstream_id = shared.next_tunnel.fetch_add(1, Ordering::Relaxed);
        let mut tunnels = shared
            .tunnels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tunnels.insert(client_id, client_clone);
        tunnels.insert(upstream_id, upstream_clone);
        Ok(Self {
            shared: Arc::clone(shared),
            client: client_id,
            upstream: upstream_id,
        })
    }
}

impl Drop for TunnelRegistration {
    fn drop(&mut self) {
        let mut tunnels = self
            .shared
            .tunnels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tunnels.remove(&self.client);
        tunnels.remove(&self.upstream);
    }
}

impl ProxyShared {
    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire) || self.control.stop_requested()
    }

    /// The bytes per second that all tunnels together may pass on to the child; 0 is no limit.
    fn speed_limit(&self) -> u64 {
        if self.paced {
            self.control.speed_limit()
        } else {
            0
        }
    }

    /// Tunnels this child keeps open, idle ones included, for a refused admission's log line.
    fn open_tunnels(&self) -> usize {
        self.tunnels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
            / 2
    }

    fn close_tunnels(&self) {
        let tunnels = self
            .tunnels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for stream in tunnels.values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

/// Passes bytes between the client and the server until one of them ends the connection. `body` is
/// what is left of the body of a plain request: nothing after it goes to the server, and the
/// start of the client's next request is returned. A tunnel has no `body` and passes on all that
/// comes.
fn relay(
    client: &mut TcpStream,
    mut upstream: TcpStream,
    lease: ConnectionLease,
    shared: &ProxyShared,
    host: &str,
    mut body: Option<u64>,
) -> Option<Vec<u8>> {
    // The child owns application-level retries, but each relay is also bounded
    // so a silent tunnel cannot consume a worker forever. Readiness is polled in
    // short steps because a blocked Winsock recv is not woken by a shutdown
    // issued from another thread; cancellation is checked between steps.
    let _ = upstream.set_write_timeout(Some(PROXY_RELAY_IDLE_TIMEOUT));
    // The server's bytes wait in `answer` until the client takes them: a client that leaves an
    // answer unread (a demuxer that opened every rendition of a stream) moves no bytes, and its
    // tunnel gives the slot back like one that went quiet after the answer. Without a slot the
    // tunnel still hands over what it holds, and takes a slot again before it passes on more
    // bytes from either side; a closed end needs none.
    if client.set_nonblocking(true).is_err() {
        return None;
    }
    let mut answer = vec![0u8; RELAY_BUFFER];
    let mut pending = 0..0;
    let mut request = vec![0u8; RELAY_BUFFER];
    let mut lease = Some(lease);
    let mut client_open = true;
    let mut upstream_spoke_last = false;
    let mut last_traffic = Instant::now();
    while !shared.stopping.load(Ordering::Acquire)
        && last_traffic.elapsed() < PROXY_RELAY_IDLE_TIMEOUT
    {
        if upstream_spoke_last && last_traffic.elapsed() >= IDLE_SLOT_RELEASE_AFTER {
            lease = None;
        }
        let client_events = (if client_open { POLLRDNORM } else { 0 })
            | (if pending.is_empty() { 0 } else { POLLOUT });
        let mut polls = [
            (&upstream, if pending.is_empty() { POLLRDNORM } else { 0 }),
            (&*client, client_events),
        ]
        .map(|(stream, events)| WSAPOLLFD {
            fd: stream.as_raw_socket() as _,
            events: events as _,
            revents: 0,
        });
        let watched = if client_events == 0 { 1 } else { 2 };
        let ready = unsafe { WSAPoll(polls.as_mut_ptr(), watched, RELAY_POLL.as_millis() as i32) };
        if ready < 0 {
            return None;
        }
        if ready == 0 {
            continue;
        }
        let mut moved = false;
        let mut pause = ACQUIRE_POLL;
        if pending.is_empty() && polls[0].revents != 0 {
            let limit = shared.speed_limit();
            match shared.pacer.take(limit) {
                Ok(allowed) => {
                    let read = upstream.read(&mut answer[..allowed]);
                    if limit != 0 {
                        let unread = allowed - read.as_ref().map_or(0, |read| *read);
                        shared.pacer.give_back(unread);
                    }
                    // The server's end closes the tunnel: nothing it sends can follow.
                    let read = match read {
                        Ok(0) | Err(_) => return None,
                        Ok(read) => read,
                    };
                    if lease.is_none() {
                        lease = acquire_tunnel_slot(shared, host, None);
                        lease.as_ref()?;
                    }
                    pending = 0..read;
                    upstream_spoke_last = true;
                    last_traffic = Instant::now();
                    moved = true;
                }
                // The server's bytes are here and only the speed limit holds them back: the
                // tunnel is neither idle nor silent.
                Err(wait) => {
                    last_traffic = Instant::now();
                    pause = wait;
                }
            }
        }
        if !pending.is_empty() {
            match client.write(&answer[pending.clone()]) {
                Ok(0) => return None,
                Ok(written) => {
                    pending.start += written;
                    last_traffic = Instant::now();
                    moved = true;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return None,
            }
        }
        if client_open && polls[1].revents & (POLLRDNORM | POLLHUP | POLLERR) != 0 {
            // A read ends where the body does, so what follows the body is read on its own.
            let most = match body {
                Some(left @ 1..) => left.min(RELAY_BUFFER as u64) as usize,
                _ => RELAY_BUFFER,
            };
            let forwarded = match client.read(&mut request[..most]) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => Some(false),
                Ok(0) | Err(_) => None,
                Ok(read) if body == Some(0) => {
                    // The next request comes when the client has the whole answer. One that comes
                    // sooner ends the connection.
                    let answered =
                        upstream_spoke_last && pending.is_empty() && polls[0].revents == 0;
                    let blocking = client.set_nonblocking(false).is_ok();
                    return (answered && blocking).then(|| request[..read].to_vec());
                }
                Ok(read) => {
                    if lease.is_none() {
                        lease = acquire_tunnel_slot(shared, host, None);
                        lease.as_ref()?;
                    }
                    body = body.map(|left| left - read as u64);
                    upstream.write_all(&request[..read]).ok().map(|()| true)
                }
            };
            match forwarded {
                Some(false) => {}
                Some(true) => {
                    upstream_spoke_last = false;
                    last_traffic = Instant::now();
                    moved = true;
                }
                None => {
                    // A client half-close still lets the server finish its answer.
                    client_open = false;
                    let _ = upstream.shutdown(Shutdown::Write);
                    upstream_spoke_last = false;
                    last_traffic = Instant::now();
                    moved = true;
                }
            }
        }
        // A closed client is reported ready on every poll while it still has bytes to take, and
        // so is a server whose bytes the speed limit holds back.
        if !moved {
            thread::sleep(pause);
        }
    }
    None
}

/// Waits for a slot for a tunnel until `deadline`, or for an open tunnel that moves bytes again
/// without one; `None` also once the proxy stops. The tunnel holds no slot meanwhile, so the
/// wait cannot block the transfers it waits for.
fn acquire_tunnel_slot(
    shared: &ProxyShared,
    host: &str,
    deadline: Option<Instant>,
) -> Option<ConnectionLease> {
    while !shared.is_stopping() {
        let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let step = left.map_or(RELAY_POLL, |left| left.min(RELAY_POLL));
        let headroom = shared.headroom;
        let lease = shared
            .governor
            .acquire_host_for_tunnel(host.to_owned(), step, headroom);
        if lease.is_some() || left == Some(Duration::ZERO) {
            return lease;
        }
    }
    None
}

fn write_proxy_error(mut client: impl Write, status: u16, message: &str) -> io::Result<()> {
    // Status lines are protocol tokens, not user-facing diagnostics. Keeping
    // this ASCII avoids a client treating a localized reason phrase as an
    // empty/malformed proxy reply and hiding the actionable response body.
    let status_text = match status {
        400 => "Bad Request",
        407 => "Proxy Authentication Required",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Proxy Error",
    };
    let body = message.as_bytes();
    write!(
        client,
        "HTTP/1.1 {status} {status_text}\r\nConnection: close\r\n"
    )?;
    if status == 407 {
        // Some HTTP clients only attach URL credentials after the standard
        // challenge, while others send them preemptively.
        client.write_all(b"Proxy-Authenticate: Basic realm=\"SSDownload\"\r\n")?;
    }
    write!(client, "Content-Length: {}\r\n\r\n", body.len())?;
    client.write_all(body)
}

fn capability_matches(shared: &ProxyShared, value: &str) -> bool {
    let Some((scheme, encoded)) =
        value.split_once(|character: char| character.is_ascii_whitespace())
    else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("Basic") {
        return false;
    }
    let Ok(decoded) = STANDARD.decode(encoded.trim()) else {
        return false;
    };
    let mut expected = b"ssdownload:".to_vec();
    expected.extend_from_slice(&shared.capability);
    if decoded.len() != expected.len() {
        return false;
    }
    decoded
        .iter()
        .zip(expected)
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0
}

#[cfg(test)]
mod tests {
    use super::{ExternalProxy, NetworkGovernor, GLOBAL_CONNECTION_BUDGET, REFUSAL_WAITS_FOR};
    use crate::{
        model::TransferControl,
        test_http::{Config, Server},
    };
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use std::{
        io::{ErrorKind, Read, Write},
        net::{Ipv6Addr, SocketAddr, TcpListener, TcpStream},
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc,
        },
        thread,
        time::{Duration, Instant},
    };

    /// libcurl puts the text of a Windows error (a failed certificate check, say) into its error
    /// buffer as `FormatMessageA` writes it, in the process's ANSI code page, and the curl crate
    /// reads the buffer as UTF-8: on a machine whose code page is not UTF-8 the text turns to
    /// replacement characters. The manifest makes UTF-8 the code page, which Windows reads from it.
    #[test]
    fn the_manifest_makes_utf8_the_ansi_code_page() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
            CreateActCtxW, QueryActCtxSettingsW, ReleaseActCtx, ACTCTXW,
        };

        let manifest = include_str!("../assets/app.manifest").replace("@VERSION_QUAD@", "0.0.0.0");
        let path = std::env::temp_dir().join(format!(
            "ssdownload-code-page-{}.manifest",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, manifest).unwrap();
        let source: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let namespace = wide("http://schemas.microsoft.com/SMI/2019/WindowsSettings");
        let name = wide("activeCodePage");
        let mut value = [0u16; 16];
        let mut written = 0usize;
        let found = unsafe {
            let context = CreateActCtxW(&ACTCTXW {
                cbSize: std::mem::size_of::<ACTCTXW>() as u32,
                dwFlags: 0,
                lpSource: source.as_ptr(),
                wProcessorArchitecture: 0,
                wLangId: 0,
                lpAssemblyDirectory: std::ptr::null(),
                lpResourceName: std::ptr::null(),
                lpApplicationName: std::ptr::null(),
                hModule: std::ptr::null_mut(),
            });
            let _ = std::fs::remove_file(&path);
            assert!(
                context as isize != -1,
                "Windows accepts the manifest as an activation context"
            );
            let found = QueryActCtxSettingsW(
                0,
                context,
                namespace.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr(),
                value.len(),
                &mut written,
            );
            ReleaseActCtx(context);
            found
        };
        assert_ne!(found, 0, "the manifest sets activeCodePage");
        assert_eq!(
            String::from_utf16_lossy(&value[..written.saturating_sub(1)]),
            "UTF-8"
        );
    }

    /// A connection to the proxy and the `Proxy-Authorization` header its requests need.
    fn connect_to(proxy: &ExternalProxy) -> (TcpStream, String) {
        let (credentials, address) = proxy
            .proxy_url()
            .strip_prefix("http://")
            .and_then(|rest| rest.rsplit_once('@'))
            .expect("proxy url");
        let stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let credentials = STANDARD.encode(credentials);
        (stream, format!("Proxy-Authorization: Basic {credentials}"))
    }

    /// Asks the proxy for a CONNECT tunnel to `target`.
    fn request_tunnel(proxy: &ExternalProxy, target: &str) -> TcpStream {
        let (mut stream, authorization) = connect_to(proxy);
        write!(
            stream,
            "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n{authorization}\r\n\r\n"
        )
        .unwrap();
        stream
    }

    /// Reads up to the end of the next message head.
    fn read_head(stream: &mut TcpStream) -> String {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).unwrap() == 0 {
                break;
            }
            head.push(byte[0]);
        }
        String::from_utf8_lossy(&head).into_owned()
    }

    /// Asks for `url` with a plain request through the proxy, on a connection that may have
    /// carried others, and returns the length of the body it is answered with.
    fn get_through(stream: &mut TcpStream, authorization: &str, url: &str, cookie: &str) -> usize {
        write!(
            stream,
            "GET {url} HTTP/1.1\r\nHost: any\r\nCookie: {cookie}\r\n{authorization}\r\n\r\n"
        )
        .unwrap();
        let head = read_head(stream);
        assert!(head.starts_with("HTTP/1.1 200 "), "{url}: {head:?}");
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .and_then(|length| length.parse().ok())
            .expect("a length");
        stream.read_exact(&mut vec![0; length]).unwrap();
        length
    }

    /// A server that keeps its connections open although it is asked to close them.
    fn keeping_server(size: u64) -> Server {
        Server::start(Config {
            size,
            ignores_close: true,
            logged_headers: vec!["cookie".into(), "proxy-authorization".into()],
            ..Config::default()
        })
    }

    #[test]
    fn each_plain_request_on_a_kept_connection_goes_to_its_own_server() {
        let first = keeping_server(10);
        let second = keeping_server(20);
        let other_host = second.url("/second").replace("127.0.0.1", "localhost");
        let proxy =
            ExternalProxy::spawn(NetworkGovernor::new(2), TransferControl::default()).unwrap();
        let (mut stream, authorization) = connect_to(&proxy);
        let mut get = |url: &str, cookie| get_through(&mut stream, &authorization, url, cookie);
        assert_eq!(get(&first.url("/first"), "session=first"), 10);
        assert_eq!(get(&other_host, "session=second"), 20);
        assert_eq!(get(&first.url("/again"), "session=first"), 10);

        let asked = |server: &Server| {
            server
                .log()
                .iter()
                .map(|entry| {
                    assert_eq!(entry.header("proxy-authorization"), None);
                    let cookie = entry.header("cookie").unwrap_or_default().to_owned();
                    (entry.path.clone(), cookie)
                })
                .collect::<Vec<_>>()
        };
        let entry = |path: &str, cookie: &str| (path.to_owned(), cookie.to_owned());
        assert_eq!(
            asked(&first),
            [
                entry("/first", "session=first"),
                entry("/again", "session=first")
            ]
        );
        assert_eq!(asked(&second), [entry("/second", "session=second")]);
    }

    #[test]
    fn a_plain_request_with_a_body_reaches_its_server_whole_and_nothing_follows_it() {
        // The server asks for the body, answers, and then listens for more until it is closed.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = format!("http://{}/upload", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let head = read_head(&mut stream);
            stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
            let mut body = [0u8; 5];
            stream.read_exact(&mut body).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest);
            (head, body, rest)
        });
        let next = keeping_server(20);
        let proxy =
            ExternalProxy::spawn(NetworkGovernor::new(2), TransferControl::default()).unwrap();
        let (mut stream, authorization) = connect_to(&proxy);
        write!(
            stream,
            "POST {target} HTTP/1.1\r\nHost: any\r\n{authorization}\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\n"
        )
        .unwrap();
        assert!(read_head(&mut stream).starts_with("HTTP/1.1 100 "));
        stream.write_all(b"hello").unwrap();
        assert!(read_head(&mut stream).starts_with("HTTP/1.1 200 "));

        let length = get_through(&mut stream, &authorization, &next.url("/next"), "a=b");
        assert_eq!(length, 20);
        let (head, body, rest) = server.join().unwrap();
        assert!(head.starts_with("POST /upload HTTP/1.1\r\n"), "{head}");
        assert_eq!(&body, b"hello");
        assert_eq!(String::from_utf8_lossy(&rest), "");
    }

    #[test]
    fn a_plain_request_whose_body_has_no_stated_length_is_refused() {
        let server = keeping_server(10);
        let proxy =
            ExternalProxy::spawn(NetworkGovernor::new(2), TransferControl::default()).unwrap();
        let (mut stream, authorization) = connect_to(&proxy);
        write!(
            stream,
            "POST {} HTTP/1.1\r\nHost: any\r\n{authorization}\r\nTransfer-Encoding: chunked\r\n\r\n",
            server.url("/upload")
        )
        .unwrap();
        let head = read_head(&mut stream);
        assert!(head.starts_with("HTTP/1.1 400 "), "{head:?}");
        assert!(server.log().is_empty(), "{:?}", server.log());
    }

    /// Opens a CONNECT tunnel through the proxy and returns the stream with the status line.
    fn open_tunnel(proxy: &ExternalProxy, target: &str) -> (TcpStream, String) {
        let mut stream = request_tunnel(proxy, target);
        let head = read_head(&mut stream);
        let status = head.lines().next().unwrap_or_default().to_owned();
        (stream, status)
    }

    /// A server that answers every read with "pong" and keeps the connection open.
    fn answering_server() -> String {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = format!("127.0.0.1:{}", server.local_addr().unwrap().port());
        thread::spawn(move || {
            for stream in server.incoming() {
                let Ok(mut stream) = stream else { return };
                thread::spawn(move || {
                    let mut buffer = [0u8; 64];
                    while let Ok(read) = stream.read(&mut buffer) {
                        if read == 0 || stream.write_all(b"pong").is_err() {
                            return;
                        }
                    }
                });
            }
        });
        target
    }

    fn exchange(stream: &mut TcpStream) {
        stream.write_all(b"ping").unwrap();
        let mut reply = [0u8; 4];
        stream.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"pong");
    }

    fn eventually(condition: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn an_answered_idle_tunnel_gives_its_slot_back_and_stays_open() {
        let target = answering_server();
        let host = || "127.0.0.1".to_owned();
        let governor = NetworkGovernor::new(1);
        let proxy = ExternalProxy::spawn(governor.clone(), TransferControl::default()).unwrap();
        let (mut pooled, status) = open_tunnel(&proxy, &target);
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        exchange(&mut pooled);

        // Silent after its answer, the open tunnel no longer counts against the host.
        assert!(
            eventually(|| governor.try_acquire_host(host()).is_some()),
            "the idle tunnel kept its slot"
        );
        let held = governor.try_acquire_host(host()).expect("free slot");

        // Its next request waits for a slot instead of exceeding the bound.
        pooled
            .set_read_timeout(Some(Duration::from_millis(700)))
            .unwrap();
        pooled.write_all(b"ping").unwrap();
        let mut reply = [0u8; 4];
        let early = pooled.read(&mut reply);
        assert!(
            matches!(&early, Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)),
            "{early:?}"
        );
        drop(held);
        pooled
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        pooled.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"pong");

        // A second tunnel to the same host is admitted while the first stays open.
        assert!(eventually(|| governor.try_acquire_host(host()).is_some()));
        let (mut second, status) = open_tunnel(&proxy, &target);
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        exchange(&mut second);
        assert!(eventually(|| governor.try_acquire_host(host()).is_some()));
        exchange(&mut pooled);
    }

    #[test]
    fn a_tunnel_waiting_for_its_answer_keeps_its_slot() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = format!("127.0.0.1:{}", server.local_addr().unwrap().port());
        let (accepted, silent) = std::sync::mpsc::channel();
        thread::spawn(move || {
            if let Ok((stream, _)) = server.accept() {
                let _ = accepted.send(stream);
            }
        });
        let governor = NetworkGovernor::new(1);
        let proxy = ExternalProxy::spawn(governor.clone(), TransferControl::default()).unwrap();
        let (mut waiting, status) = open_tunnel(&proxy, &target);
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        let _upstream = silent.recv_timeout(Duration::from_secs(5)).unwrap();
        waiting.write_all(b"ping").unwrap();
        assert!(!eventually(|| governor
            .try_acquire_host("127.0.0.1".into())
            .is_some()));
    }

    #[test]
    fn a_tunnel_waiting_for_a_slot_closes_when_the_proxy_stops() {
        let target = answering_server();
        let governor = NetworkGovernor::new(1);
        let proxy = ExternalProxy::spawn(governor.clone(), TransferControl::default()).unwrap();
        let (mut pooled, status) = open_tunnel(&proxy, &target);
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        exchange(&mut pooled);
        assert!(eventually(|| governor
            .try_acquire_host("127.0.0.1".into())
            .is_some()));
        let _held = governor.try_acquire_host("127.0.0.1".into()).unwrap();
        pooled.write_all(b"ping").unwrap();

        // Stopping ends the wait: the proxy shuts down and the request is never forwarded.
        let (stopped, done) = std::sync::mpsc::channel();
        thread::spawn(move || {
            drop(proxy);
            let _ = stopped.send(());
        });
        done.recv_timeout(Duration::from_secs(5))
            .expect("the proxy stopped");
        let mut reply = [0u8; 4];
        let read = pooled.read(&mut reply);
        assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    }

    /// A listener that answers no connection request, like a host that is down: with
    /// `SO_CONDITIONAL_ACCEPT` Windows leaves a request pending until the program accepts it.
    fn silent_listener(address: SocketAddr) -> TcpListener {
        use std::{os::windows::io::FromRawSocket, ptr::addr_of};
        use windows_sys::Win32::Networking::WinSock::{
            bind, listen, setsockopt, socket, AF_INET, AF_INET6, INVALID_SOCKET, SOCK_STREAM,
            SOL_SOCKET, SO_CONDITIONAL_ACCEPT,
        };

        // The first std socket of a process starts Winsock.
        drop(TcpListener::bind("127.0.0.1:0").unwrap());
        let family = if address.is_ipv6() { AF_INET6 } else { AF_INET };
        let accept_later = 1i32;
        unsafe {
            let listener = socket(i32::from(family), SOCK_STREAM, 0);
            assert_ne!(listener, INVALID_SOCKET);
            let option = addr_of!(accept_later).cast();
            let set = setsockopt(listener, SOL_SOCKET, SO_CONDITIONAL_ACCEPT, option, 4);
            assert_eq!(set, 0);
            let (name, length) = super::socket_name(&address);
            let bound = bind(listener, addr_of!(name).cast(), length);
            assert_eq!(bound, 0, "{}", std::io::Error::last_os_error());
            assert_eq!(listen(listener, 16), 0);
            TcpListener::from_raw_socket(listener as _)
        }
    }

    /// `localhost` as a host with two addresses, `::1` and then 127.0.0.1, whose server answers
    /// at the second alone. The first refuses connections, or leaves them unanswered for as long
    /// as the returned listener lives.
    fn server_behind_the_second_address(first_is_silent: bool) -> (u16, Option<TcpListener>) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        thread::spawn(move || {
            for stream in server.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut buffer) {
                        Ok(read @ 1..) => request.extend_from_slice(&buffer[..read]),
                        _ => break,
                    }
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });
        let first = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
        (port, first_is_silent.then(|| silent_listener(first)))
    }

    /// Fetches from `localhost` with a budget of one connection, like a download does.
    fn fetch_from_localhost(port: u16, connect_timeout: Duration) -> Result<u32, curl::Error> {
        let url = url::Url::parse(&format!("http://localhost:{port}/")).unwrap();
        let mut easy = NetworkGovernor::new(1)
            .easy_for_url(&url, &TransferControl::default())
            .unwrap();
        easy.url(url.as_str()).unwrap();
        easy.connect_timeout(connect_timeout).unwrap();
        easy.write_function(|data| Ok(data.len())).unwrap();
        easy.perform()?;
        easy.response_code()
    }

    /// Fetches from `localhost` through a tunnel of a media proxy with one slot per host.
    fn fetch_through_a_tunnel(port: u16) -> String {
        let proxy =
            ExternalProxy::spawn(NetworkGovernor::new(1), TransferControl::default()).unwrap();
        let (mut tunnel, status) = open_tunnel(&proxy, &format!("localhost:{port}"));
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        tunnel
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut answer = String::new();
        tunnel.read_to_string(&mut answer).unwrap();
        answer
    }

    #[test]
    fn a_download_goes_on_to_the_next_address_when_the_first_is_dead() {
        let (port, _silent) = server_behind_the_second_address(true);
        let status = fetch_from_localhost(port, Duration::from_secs(8));
        assert_eq!(status.unwrap(), 200);
    }

    #[test]
    fn a_host_behind_a_silent_proxy_is_not_looked_up_on_this_computer() {
        use crate::proxy::tests::{LOOKED_UP, SYSTEM_ENTRY};
        let silent = silent_listener(SocketAddr::from(([127, 0, 0, 1], 0)));
        // The proxy has moved: Windows names another address than the one the handle connects to.
        SYSTEM_ENTRY.set(Some(("192.0.2.1:8080".into(), String::new())));
        crate::proxy::configure(&Default::default()).unwrap();
        let url = url::Url::parse("http://files.example/a").unwrap();
        let mut easy = NetworkGovernor::new(1)
            .easy_for_url(&url, &TransferControl::default())
            .unwrap();
        easy.url(url.as_str()).unwrap();
        easy.proxy(&format!("http://{}", silent.local_addr().unwrap()))
            .unwrap();
        easy.connect_timeout(Duration::from_millis(600)).unwrap();
        LOOKED_UP.take();
        assert!(easy.perform().is_err());
        assert_eq!(LOOKED_UP.take(), ["192.0.2.1"]);
        SYSTEM_ENTRY.take();
    }

    /// Fetches with a handle that follows redirects from a host behind a proxy to `target`, where
    /// nothing answers, neither at the proxy nor at `target` itself, and returns the names that
    /// were looked up meanwhile. `exceptions` are the hosts Windows reaches without the proxy.
    fn looked_up_after_a_redirect(target: &str, exceptions: &str) -> Vec<String> {
        use crate::proxy::tests::{LOOKED_UP, SYSTEM_ENTRY};
        let proxy = silent_listener(SocketAddr::from(([127, 0, 0, 1], 0)));
        let server = silent_listener(SocketAddr::from(([127, 0, 0, 1], 0)));
        let port = server.local_addr().unwrap().port();
        let entry = (proxy.local_addr().unwrap().to_string(), exceptions.into());
        SYSTEM_ENTRY.set(Some(entry));
        crate::proxy::configure(&Default::default()).unwrap();
        let answer = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{target}:{port}/b\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let redirect = thread::spawn(move || {
            let (mut stream, _) = proxy.accept().unwrap();
            let mut request = [0u8; 4096];
            assert!(stream.read(&mut request).unwrap() > 0);
            stream.write_all(answer.as_bytes()).unwrap();
            proxy
        });
        let mut easy = NetworkGovernor::new(4)
            .wildcard_easy("http://files.example/a", &TransferControl::default())
            .unwrap();
        easy.url("http://files.example/a").unwrap();
        easy.follow_location(true).unwrap();
        let mut hosts = curl::easy::List::new();
        hosts.append(&format!("{target}:{port}:127.0.0.1")).unwrap();
        easy.resolve(hosts).unwrap();
        easy.connect_timeout(Duration::from_millis(800)).unwrap();
        LOOKED_UP.take();
        assert!(easy.perform().is_err());
        redirect.join().unwrap();
        SYSTEM_ENTRY.take();
        LOOKED_UP.take()
    }

    #[test]
    fn after_a_redirect_the_name_of_the_host_libcurl_connects_to_is_looked_up() {
        // libcurl takes an exception for the hosts below it too, and reaches them directly.
        let direct = looked_up_after_a_redirect("sub.site.example", "site.example");
        assert_eq!(direct, ["sub.site.example"]);
        // `<local>` is no exception it knows: the name is the proxy's to look up.
        let through_proxy = looked_up_after_a_redirect("nas", "<local>");
        assert_eq!(through_proxy, ["127.0.0.1"]);
    }

    #[test]
    fn a_tunnel_goes_on_to_the_next_address_soon_after_a_dead_one() {
        let (port, _silent) = server_behind_the_second_address(true);
        let started = Instant::now();
        let answer = fetch_through_a_tunnel(port);
        assert!(answer.ends_with("\r\n\r\nok"), "{answer}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_refused_first_address_is_followed_by_the_next_one() {
        let (port, _) = server_behind_the_second_address(false);
        let status = fetch_from_localhost(port, Duration::from_secs(15));
        assert_eq!(status.unwrap(), 200);
        let answer = fetch_through_a_tunnel(port);
        assert!(answer.ends_with("\r\n\r\nok"), "{answer}");
    }

    /// Whether the proxy stops within five seconds. It stops on another thread, so a stop that
    /// hangs fails the test instead of holding it up.
    fn stops_soon(proxy: ExternalProxy) -> bool {
        let (stopped, done) = std::sync::mpsc::channel();
        thread::spawn(move || {
            drop(proxy);
            let _ = stopped.send(());
        });
        done.recv_timeout(Duration::from_secs(5)).is_ok()
    }

    #[test]
    fn a_proxy_stops_while_a_tunnel_still_connects() {
        let silent = silent_listener(SocketAddr::from(([127, 0, 0, 1], 0)));
        let target = silent.local_addr().unwrap().to_string();
        let governor = NetworkGovernor::new(1);
        let proxy = ExternalProxy::spawn(governor.clone(), TransferControl::default()).unwrap();
        let _tunnel = request_tunnel(&proxy, &target);
        assert!(eventually(|| governor
            .try_acquire_host("127.0.0.1".into())
            .is_none()));
        assert!(stops_soon(proxy));
    }

    #[test]
    fn a_proxy_stops_while_a_new_tunnel_waits_for_a_slot() {
        let target = answering_server();
        let governor = NetworkGovernor::new(1);
        let proxy = ExternalProxy::spawn(governor.clone(), TransferControl::default()).unwrap();
        let _held = governor.try_acquire_host("127.0.0.1".into()).unwrap();
        let _tunnel = request_tunnel(&proxy, &target);
        assert!(eventually(|| governor.host_has_waiters("127.0.0.1")));
        assert!(stops_soon(proxy));
    }

    /// Opens `count` tunnels to a server that sends without end and counts what arrives.
    fn endless_answers(proxy: &ExternalProxy, count: usize) -> Arc<AtomicU64> {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = server.local_addr().unwrap().to_string();
        thread::spawn(move || {
            for stream in server.incoming().take(count) {
                let Ok(mut stream) = stream else { return };
                thread::spawn(move || {
                    let data = vec![7u8; 64 * 1024];
                    while stream.write_all(&data).is_ok() {}
                });
            }
        });
        let received = Arc::new(AtomicU64::new(0));
        for _ in 0..count {
            let (mut tunnel, status) = open_tunnel(proxy, &target);
            assert!(status.starts_with("HTTP/1.1 200"), "{status}");
            let received = Arc::clone(&received);
            thread::spawn(move || {
                let mut buffer = vec![0u8; 64 * 1024];
                while let Ok(read @ 1..) = tunnel.read(&mut buffer) {
                    received.fetch_add(read as u64, Ordering::Relaxed);
                }
            });
        }
        received
    }

    const LIMIT: u64 = 512 * 1024;

    /// The bytes per second that arrive during `window`, as a multiple of `LIMIT`.
    fn rate(received: &AtomicU64, window: Duration) -> f64 {
        let before = received.load(Ordering::Relaxed);
        let started = Instant::now();
        thread::sleep(window);
        let arrived = received.load(Ordering::Relaxed) - before;
        arrived as f64 / started.elapsed().as_secs_f64() / LIMIT as f64
    }

    #[test]
    fn the_tunnels_of_a_proxy_share_its_speed_limit_and_follow_a_change_of_it() {
        let control = TransferControl::default();
        control.set_speed_limit(LIMIT);
        let proxy = ExternalProxy::spawn(NetworkGovernor::new(4), control.clone()).unwrap();
        let received = endless_answers(&proxy, 4);
        let limited = rate(&received, Duration::from_secs(3));
        assert!((0.5..1.5).contains(&limited), "{limited}");

        control.set_speed_limit(0);
        let unlimited = rate(&received, Duration::from_secs(2));
        assert!(unlimited > 5.0, "{unlimited}");

        control.set_speed_limit(LIMIT);
        thread::sleep(Duration::from_secs(1));
        let limited = rate(&received, Duration::from_secs(3));
        assert!((0.5..1.5).contains(&limited), "{limited}");
    }

    #[test]
    fn a_live_recording_keeps_to_the_speed_limit_and_an_inspection_does_not() {
        let control = TransferControl::default();
        control.set_speed_limit(LIMIT);
        let governor = NetworkGovernor::new(4);
        let live =
            ExternalProxy::spawn_for_live_recording(governor.clone(), control.clone()).unwrap();
        let recorded = rate(&endless_answers(&live, 2), Duration::from_secs(3));
        assert!((0.5..1.5).contains(&recorded), "{recorded}");

        let inspection = ExternalProxy::spawn_for_inspection(governor, control).unwrap();
        let inspected = rate(&endless_answers(&inspection, 2), Duration::from_secs(2));
        assert!(inspected > 5.0, "{inspected}");
    }

    #[test]
    fn a_tunnel_held_back_by_the_speed_limit_keeps_its_slot_until_the_answer_is_through() {
        const ANSWER: usize = 3 * 1024;
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = server.local_addr().unwrap().to_string();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = server.accept() {
                let _ = stream.write_all(&[7u8; ANSWER]);
                thread::sleep(Duration::from_secs(30));
            }
        });
        let control = TransferControl::default();
        control.set_speed_limit(512);
        let governor = NetworkGovernor::new(1);
        let proxy = ExternalProxy::spawn(governor.clone(), control).unwrap();
        let (mut tunnel, status) = open_tunnel(&proxy, &target);
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");

        let mut answer = [0u8; ANSWER];
        tunnel.read_exact(&mut answer[..1]).unwrap();
        // Longer than a tunnel that went quiet after its answer keeps its slot.
        thread::sleep(super::IDLE_SLOT_RELEASE_AFTER + Duration::from_millis(500));
        assert!(governor.try_acquire_host("127.0.0.1".into()).is_none());
        tunnel.read_exact(&mut answer[1..]).unwrap();
        assert_eq!(answer, [7u8; ANSWER]);
        assert!(stops_soon(proxy));
    }

    #[test]
    fn open_tunnels_counts_each_relayed_tunnel_once() {
        let target = answering_server();
        let proxy =
            ExternalProxy::spawn(NetworkGovernor::new(4), TransferControl::default()).unwrap();
        let (mut first, _) = open_tunnel(&proxy, &target);
        let (mut second, _) = open_tunnel(&proxy, &target);
        exchange(&mut first);
        exchange(&mut second);
        assert_eq!(proxy.shared.open_tunnels(), 2);
        drop(first);
        assert!(eventually(|| proxy.shared.open_tunnels() == 1));
    }

    #[test]
    fn a_tunnel_refused_after_the_wait_gets_a_retryable_503() {
        let target = answering_server();
        let governor = NetworkGovernor::new(1);
        let proxy = ExternalProxy::spawn(governor.clone(), TransferControl::default()).unwrap();
        let _held = governor.try_acquire_host("127.0.0.1".into()).unwrap();
        let started = Instant::now();
        let (_, status) = open_tunnel(&proxy, &target);
        assert!(status.starts_with("HTTP/1.1 503"), "{status}");
        assert!(started.elapsed() >= super::TUNNEL_WAIT);
    }

    /// Whether `easy_for_url_before` gets a handle. It is asked from another thread, so that a
    /// wait that never ends fails the test instead of hanging it.
    fn gets_a_handle(
        governor: &NetworkGovernor,
        url: &url::Url,
        control: &TransferControl,
        deadline: Instant,
    ) -> bool {
        let (answer, receiver) = std::sync::mpsc::channel();
        let (governor, url, control) = (governor.clone(), url.clone(), control.clone());
        thread::spawn(move || {
            let _ = answer.send(
                governor
                    .easy_for_url_before(&url, &control, deadline)
                    .is_ok(),
            );
        });
        receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the wait for a slot never ended")
    }

    #[test]
    fn an_easy_handle_waits_for_a_free_slot_only_until_its_deadline() {
        let governor = NetworkGovernor::new(1);
        let url = url::Url::parse("http://127.0.0.1:9/file").unwrap();
        let control = TransferControl::default();
        let held = governor.try_acquire_host("127.0.0.1".into()).unwrap();

        let started = Instant::now();
        let deadline = started + Duration::from_millis(300);
        assert!(!gets_a_handle(&governor, &url, &control, deadline));
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(300), "{waited:?}");
        assert!(waited < Duration::from_secs(3), "{waited:?}");

        // A slot that comes free before the deadline is taken.
        let releasing = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            drop(held);
        });
        let deadline = Instant::now() + Duration::from_secs(8);
        assert!(gets_a_handle(&governor, &url, &control, deadline));
        releasing.join().unwrap();
    }

    #[test]
    fn a_stop_ends_the_wait_for_a_slot_before_its_deadline() {
        let governor = NetworkGovernor::new(1);
        let url = url::Url::parse("http://127.0.0.1:9/file").unwrap();
        let control = TransferControl::default();
        let _held = governor.try_acquire_host("127.0.0.1".into()).unwrap();
        let stopping = control.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            stopping.pause();
        });
        let started = Instant::now();
        let deadline = started + Duration::from_secs(8);
        assert!(!gets_a_handle(&governor, &url, &control, deadline));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_tunnel_whose_client_leaves_the_answer_unread_gives_its_slot_back() {
        const ANSWER: usize = 32 * 1024 * 1024;
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = format!("127.0.0.1:{}", server.local_addr().unwrap().port());
        thread::spawn(move || {
            if let Ok((mut stream, _)) = server.accept() {
                let mut request = [0u8; 4];
                if stream.read_exact(&mut request).is_ok() {
                    let _ = stream.write_all(&vec![7u8; ANSWER]);
                }
                thread::sleep(Duration::from_secs(30));
            }
        });
        let governor = NetworkGovernor::new(1);
        let proxy = ExternalProxy::spawn(governor.clone(), TransferControl::default()).unwrap();
        let (mut unread, status) = open_tunnel(&proxy, &target);
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        unread.write_all(b"ping").unwrap();

        // The answer fills the socket buffers while the client reads none of it, as a demuxer
        // does with a rendition it opened and does not need yet.
        assert!(
            eventually(|| governor.try_acquire_host("127.0.0.1".into()).is_some()),
            "the tunnel kept its slot while its client was not reading"
        );

        // With its slot taken meanwhile, the tunnel hands over what it holds and waits for a
        // slot before it passes on more of the answer.
        let held = governor
            .try_acquire_host("127.0.0.1".into())
            .expect("free slot");
        unread
            .set_read_timeout(Some(Duration::from_millis(700)))
            .unwrap();
        let mut received = 0;
        let mut buffer = vec![0u8; 1024 * 1024];
        loop {
            match unread.read(&mut buffer) {
                Ok(read) => {
                    assert!(read > 0, "the tunnel closed after {received} bytes");
                    assert!(buffer[..read].iter().all(|&byte| byte == 7));
                    received += read;
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    break
                }
                Err(error) => panic!("{error}"),
            }
        }
        assert!(received < ANSWER, "the whole answer passed without a slot");

        // The open tunnel still delivers the whole answer once a slot is free.
        drop(held);
        unread
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        while received < ANSWER {
            let read = unread.read(&mut buffer).unwrap();
            assert!(read > 0, "the tunnel closed after {received} bytes");
            assert!(buffer[..read].iter().all(|&byte| byte == 7));
            received += read;
        }
        assert_eq!(received, ANSWER);
    }

    #[test]
    fn a_tunnel_without_a_slot_closes_with_its_client_without_waiting_for_one() {
        let target = answering_server();
        let governor = NetworkGovernor::new(1);
        let proxy = ExternalProxy::spawn(governor.clone(), TransferControl::default()).unwrap();
        let (mut pooled, status) = open_tunnel(&proxy, &target);
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        exchange(&mut pooled);
        assert!(eventually(|| governor
            .try_acquire_host("127.0.0.1".into())
            .is_some()));
        let _held = governor.try_acquire_host("127.0.0.1".into()).unwrap();
        drop(pooled);
        assert!(
            eventually(|| proxy.shared.open_tunnels() == 0),
            "the closed tunnel waited for a slot"
        );
    }

    fn proxy_reply(proxy: &ExternalProxy, request: &str) -> String {
        let address = proxy
            .proxy_url()
            .rsplit('@')
            .next()
            .expect("proxy address")
            .to_owned();
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply
    }

    #[test]
    fn the_loopback_proxy_challenges_a_missing_or_wrong_credential_with_407() {
        let proxy =
            ExternalProxy::spawn(NetworkGovernor::new(2), TransferControl::default()).unwrap();
        let missing = proxy_reply(
            &proxy,
            "CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\n\r\n",
        );
        assert!(missing.starts_with("HTTP/1.1 407 "), "{missing}");
        assert!(missing.contains("Proxy-Authenticate: Basic"), "{missing}");
        let wrong = proxy_reply(
            &proxy,
            "CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\nProxy-Authorization: Basic c3Nkb3dubG9hZDp3cm9uZw==\r\n\r\n",
        );
        assert!(wrong.starts_with("HTTP/1.1 407 "), "{wrong}");
        let malformed = proxy_reply(&proxy, "NOT A REQUEST\r\n\r\n");
        assert!(malformed.starts_with("HTTP/1.1 400 "), "{malformed}");
    }

    #[test]
    fn a_full_host_waits_for_a_slot_before_the_proxy_refuses() {
        let limited = NetworkGovernor::new(1);
        let held = limited
            .try_acquire_host("example.test".into())
            .expect("first slot");
        let started = Instant::now();
        assert!(limited
            .acquire_host_for_tunnel("example.test".into(), Duration::from_millis(200), 0)
            .is_none());
        assert!(started.elapsed() >= Duration::from_millis(150));
        drop(held);
        assert!(limited
            .acquire_host_for_tunnel("example.test".into(), Duration::from_millis(500), 0)
            .is_some());
    }

    #[test]
    fn a_requester_counts_as_waiting_for_its_host_until_it_has_a_slot_or_gives_up() {
        let governor = NetworkGovernor::new(1);
        let held = governor
            .try_acquire_host("example.test".into())
            .expect("first slot");
        let control = TransferControl::default();
        thread::scope(|scope| {
            let tunnel = scope.spawn(|| {
                governor.acquire_host_for_tunnel("example.test".into(), Duration::from_secs(5), 0)
            });
            assert!(eventually(|| governor.host_has_waiters("example.test")));
            assert!(!governor.host_has_waiters("other.test"));
            drop(held);
            let lease = tunnel.join().unwrap().expect("the freed slot");
            assert!(!governor.host_has_waiters("example.test"));

            // A wildcard waits on every host, a requester that gives up stops waiting.
            let wildcard = scope.spawn(|| governor.acquire_wildcard(&control));
            assert!(eventually(|| governor.host_has_waiters("other.test")));
            control.cancel();
            assert!(wildcard.join().unwrap().is_err());
            assert!(!governor.host_has_waiters("other.test"));
            drop(lease);
        });
    }

    #[test]
    fn a_request_refused_without_waiting_counts_as_waiting_for_a_while() {
        let governor = NetworkGovernor::new(1);
        let _held = governor
            .try_acquire_host("example.test".into())
            .expect("first slot");
        assert!(!governor.host_has_waiters("example.test"));

        // A refused host slot counts for its host; a refused wildcard slot, a browser
        // transfer's permit, for every host.
        assert!(governor.try_acquire_host("example.test".into()).is_none());
        assert!(governor.host_has_waiters("example.test"));
        assert!(!governor.host_has_waiters("other.test"));
        assert!(governor.try_acquire_wildcard().is_none());
        assert!(governor.host_has_waiters("other.test"));

        let long_ago = Instant::now().checked_sub(REFUSAL_WAITS_FOR).unwrap();
        {
            let mut state = governor.lock_state();
            state.refused.values_mut().for_each(|at| *at = long_ago);
            state.refused_wildcard = Some(long_ago);
        }
        assert!(!governor.host_has_waiters("example.test"));
        assert!(!governor.host_has_waiters("other.test"));
    }

    #[test]
    fn a_requester_held_back_by_the_global_budget_counts_for_every_host() {
        let governor = NetworkGovernor::new(16);
        let held = ["a.test", "b.test"]
            .into_iter()
            .flat_map(|host| (0..16).map(move |_| host))
            .map(|host| governor.try_acquire_host(host.into()).expect("a slot"))
            .collect::<Vec<_>>();
        assert_eq!(held.len(), GLOBAL_CONNECTION_BUDGET);
        assert!(!governor.host_has_waiters("a.test"));
        thread::scope(|scope| {
            let tunnel = scope.spawn(|| {
                governor.acquire_host_for_tunnel("c.test".into(), Duration::from_secs(5), 0)
            });
            assert!(eventually(|| governor.host_has_waiters("a.test")));
            drop(held);
            assert!(tunnel.join().unwrap().is_some());
        });
        assert!(!governor.host_has_waiters("a.test"));
    }

    #[test]
    fn an_ftp_reservation_counts_as_waiting_for_its_host_until_it_has_both_slots() {
        let governor = NetworkGovernor::new(2);
        let held = governor
            .try_acquire_host("ftp.test".into())
            .expect("one slot");
        let control = TransferControl::default();
        thread::scope(|scope| {
            let reservation = scope.spawn(|| governor.reserve_ftp("ftp.test".into(), &control));
            assert!(eventually(|| governor.host_has_waiters("ftp.test")));
            drop(held);
            assert!(reservation.join().unwrap().is_ok());
        });
        assert!(!governor.host_has_waiters("ftp.test"));
    }

    #[test]
    fn per_host_limit_accessor_reports_the_active_bound() {
        let governor = NetworkGovernor::new(2);
        assert_eq!(governor.per_host_limit(), 2);
        governor.set_per_host_limit(9);
        assert_eq!(governor.per_host_limit(), 9);
        // A zero bound is normalized to one like every admission path.
        governor.set_per_host_limit(0);
        assert_eq!(governor.per_host_limit(), 1);
    }

    #[test]
    fn wildcard_admission_counts_empty_and_named_hosts() {
        let governor = NetworkGovernor::new(2);
        let first = governor
            .try_acquire_wildcard()
            .expect("first wildcard request has capacity");
        let second = governor
            .try_acquire_wildcard()
            .expect("second wildcard request has capacity");
        assert!(governor.try_acquire_wildcard().is_none());

        drop(second);
        let replacement = governor
            .try_acquire_wildcard()
            .expect("releasing wildcard capacity admits another request");
        drop(replacement);

        let named = governor
            .try_acquire_host("media.example".into())
            .expect("named host shares remaining wildcard capacity");
        assert!(governor.try_acquire_host("media.example".into()).is_none());

        drop(first);
        assert!(governor.try_acquire_host("media.example".into()).is_some());
        drop(named);
    }

    #[test]
    fn host_names_typed_in_the_settings_share_the_canonical_form_of_a_url_host() {
        let from_url = |url: &str| super::canonical_host(&url::Url::parse(url).unwrap()).unwrap();
        for typed in [
            "bücher.example",
            "BÜCHER.example",
            "xn--bcher-kva.example.",
            " Xn--Bcher-Kva.Example ",
        ] {
            assert_eq!(
                super::canonical_host_name(typed).as_deref(),
                Some("xn--bcher-kva.example"),
                "{typed}"
            );
        }
        assert_eq!(
            from_url("https://BÜCHER.example./a"),
            "xn--bcher-kva.example"
        );
        assert_eq!(
            super::canonical_host_name("[0:0:0:0:0:0:0:1]").as_deref(),
            Some("::1")
        );
        assert_eq!(
            super::canonical_host_name("10.0.0.1").unwrap(),
            from_url("http://10.0.0.1/")
        );
        for invalid in ["", ".", "a b", "a/b"] {
            assert_eq!(super::canonical_host_name(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn less_than_a_millisecond_left_is_no_time_left() {
        let now = Instant::now();
        let left = |left: Duration| super::time_left(now + left, now);
        assert_eq!(left(Duration::ZERO), None);
        assert_eq!(left(Duration::from_nanos(1)), None);
        assert_eq!(left(Duration::from_micros(999)), None);
        assert_eq!(
            left(Duration::from_millis(1)),
            Some(Duration::from_millis(1))
        );
        assert_eq!(
            left(Duration::from_micros(1500)),
            Some(Duration::from_micros(1500))
        );
        assert_eq!(left(Duration::from_secs(30)), Some(Duration::from_secs(30)));
        assert_eq!(
            super::time_left(now, now + Duration::from_secs(1)),
            None,
            "a deadline in the past"
        );
    }

    /// What libcurl says when `perform` fails for `url` with the pre-connect callback allowed
    /// `connect_timeout_ms` to connect, and the error the download reports for it.
    fn connect_failure(url: &url::Url, connect_timeout_ms: u64) -> (curl::Error, anyhow::Error) {
        let governor = NetworkGovernor::new(1);
        let mut easy = governor
            .easy_for_url(url, &TransferControl::default())
            .unwrap();
        easy.url(url.as_str()).unwrap();
        easy.callbacks
            .state
            .connect_timeout_ms
            .store(connect_timeout_ms, std::sync::atomic::Ordering::Release);
        let error = easy.perform().unwrap_err();
        let reported = crate::transfer::governed_transport_error(&easy, error.clone(), "test");
        (error, reported)
    }

    #[test]
    fn a_connect_that_runs_out_of_time_in_the_pre_connect_callback_is_reported_as_a_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = url::Url::parse(&format!(
            "http://127.0.0.1:{}/",
            listener.local_addr().unwrap().port()
        ))
        .unwrap();

        let (libcurl, reported) = connect_failure(&url, 0);
        assert!(libcurl.is_couldnt_connect(), "{libcurl}");
        assert_eq!(
            crate::transfer::network_code(&reported),
            Some(crate::error_codes::NET_007),
            "{reported:#}"
        );
    }

    #[test]
    fn a_refused_connect_is_still_a_failed_connect() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = url::Url::parse(&format!(
            "http://127.0.0.1:{}/",
            closed.local_addr().unwrap().port()
        ))
        .unwrap();
        drop(closed);

        let (libcurl, reported) = connect_failure(&url, 15_000);
        assert!(libcurl.is_couldnt_connect(), "{libcurl}");
        assert_eq!(
            crate::transfer::network_code(&reported),
            Some(crate::error_codes::NET_011),
            "{reported:#}"
        );
    }

    /// What libcurl says when `perform` fails for an HTTPS address through an HTTP proxy that
    /// answers its `CONNECT` request with `reply` (`None`: it closes the connection instead), and
    /// the error the download reports for it.
    fn tunnel_failure(reply: Option<&'static str>) -> (curl::Error, anyhow::Error) {
        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = proxy.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = proxy.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap_or(0) == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            if let Some(reply) = reply {
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        let url = url::Url::parse("https://download.example/file.bin").unwrap();
        let mut easy = NetworkGovernor::new(1)
            .easy_for_url(&url, &TransferControl::default())
            .unwrap();
        easy.url(url.as_str()).unwrap();
        easy.proxy(&format!("http://127.0.0.1:{port}")).unwrap();
        let error = easy.perform().unwrap_err();
        let reported = crate::transfer::governed_transport_error(&easy, error.clone(), "test");
        server.join().unwrap();
        (error, reported)
    }

    #[test]
    fn a_proxy_that_refuses_the_tunnel_is_reported_as_a_proxy_failure() {
        for (status, reply) in [
            (403, "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n"),
            (
                407,
                "HTTP/1.1 407 Proxy Authentication Required\r\n\
                 Proxy-Authenticate: Basic realm=\"proxy\"\r\nContent-Length: 0\r\n\r\n",
            ),
            (502, "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n"),
        ] {
            let (libcurl, reported) = tunnel_failure(Some(reply));
            assert!(libcurl.is_couldnt_connect(), "{status}: {libcurl}");
            assert_eq!(
                crate::transfer::network_code(&reported),
                Some(crate::error_codes::NET_003),
                "{status}: {reported:#}"
            );
            assert!(
                format!("{reported:#}").contains(&format!("response {status}")),
                "the proxy's answer stays in the message: {reported:#}"
            );
        }
    }

    #[test]
    fn a_proxy_that_drops_the_tunnel_without_an_answer_is_a_closed_connection() {
        let (_, reported) = tunnel_failure(None);
        assert_eq!(
            crate::transfer::network_code(&reported),
            Some(crate::error_codes::NET_008),
            "{reported:#}"
        );
    }

    #[test]
    fn a_connect_that_fails_without_a_timeout_after_one_that_timed_out_is_not_a_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = url::Url::parse(&format!(
            "http://127.0.0.1:{}/",
            listener.local_addr().unwrap().port()
        ))
        .unwrap();
        let control = TransferControl::default();
        let mut easy = NetworkGovernor::new(1)
            .easy_for_url(&url, &control)
            .unwrap();
        easy.url(url.as_str()).unwrap();
        easy.callbacks
            .state
            .connect_timeout_ms
            .store(0, std::sync::atomic::Ordering::Release);

        let timed_out = easy.perform().unwrap_err();
        assert!(timed_out.is_couldnt_connect(), "{timed_out}");
        assert!(easy.reported_error(timed_out).is_operation_timedout());

        // The next attempt is stopped before it connects: no connect ran out of time.
        control.cancel();
        let stopped = easy.perform().unwrap_err();
        assert!(stopped.is_couldnt_connect(), "{stopped}");
        let reported = easy.reported_error(stopped);
        assert!(reported.is_couldnt_connect(), "{reported}");
    }
}
