use crate::{
    model::{AddRequest, TransferControl, TransferProgress, TransferResult},
    network::{GovernedEasy, NetworkGovernor},
};
use anyhow::{anyhow, bail, Context, Result};
use curl::easy::List;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use url::Url;

const MAX_REDIRECTS: usize = 5;
const MIN_SEGMENT_SIZE: u64 = 2 * 1024 * 1024;
/// The largest range for a worker whose rate is unknown.
const MAX_SEGMENT_SIZE: u64 = 8 * 1024 * 1024;
/// The largest range for any worker.
const MAX_LEASE_SIZE: u64 = 1024 * 1024 * 1024;
/// How long a range is meant to keep a worker whose rate is known. Every range costs a round
/// trip in which its connection carries nothing, and a longer range holds the connection longer
/// when another download waits for it.
const LEASE_SECONDS: u64 = 5;
const MIN_SPLIT_INTERVAL: Duration = Duration::from_millis(25);
/// The smallest piece that is cut off a slow lease, and the time the cut has to save when the
/// piece is smaller than `MIN_SEGMENT_SIZE`.
const MIN_TAIL_PIECE: u64 = 16 * 1024;
const LEAST_TAIL_GAIN: Duration = Duration::from_secs(5);
/// How long a worker waits for a connection slot while another worker of the download has one.
const CONNECTION_WAIT: Duration = Duration::from_secs(2);
/// How often such a worker looks at whether the download has ended.
const CONNECTION_POLL: Duration = Duration::from_millis(200);
/// How long another download has to wait before one that holds no more than its share of the
/// connections to the server gives one up too. It is longer than `CONNECTION_WAIT`, so two
/// downloads that each have their share do not take connections from each other.
const STARVED_AFTER: Duration = Duration::from_secs(3);
/// How long after giving up a connection, or getting none, a download asks for one more, and the
/// least time between two connections given up or added.
const REGAIN_AFTER: Duration = Duration::from_secs(5);
const CONNECTION_STEP: Duration = Duration::from_millis(500);
const MAX_RANGE_ATTEMPTS: u8 = 3;
const RANGE_WORKER_IDLE_TIMEOUT: Duration = Duration::from_millis(200);
/// The most ranges a progress report lists; the narrowest gaps close first beyond it.
const SHOWN_RANGES: usize = 64;
/// How long the probe waits for a `HEAD`, connecting included. A `HEAD` carries no body, so one
/// that has had no answer by then is not going to get one; the ranged `GET` that follows it is
/// given `PROBE_TIMEOUT`, so a server that hangs on both costs the two together.
const HEAD_TIMEOUT: Duration = Duration::from_secs(20);
const PROBE_TIMEOUT: Duration = Duration::from_secs(45);
/// How long a lease has to flow before its rate is taken for the rate it keeps. The bytes of the
/// first moments of a transfer come unevenly (a new connection ramps up, writes arrive in
/// bursts), and a lease cut on a rate seen over less than this is cut on noise. It is longer
/// than the 200 ms between two looks of the scheduler at its leases, so that a rate spans more
/// than one look. Waiting for it delays a cut by this long and the end of the download by about
/// half as much.
const MIN_RATE_SAMPLE: Duration = Duration::from_millis(250);
/// How often a worker that waits for a renewal looks at a stop request.
const RENEWAL_POLL: Duration = Duration::from_millis(100);
const IO_BUFFER: usize = 1024 * 1024;
const STATE_VERSION: u8 = 3;
// A lease is shorter than `MAX_LEASE_SIZE + MIN_SEGMENT_SIZE`, and an `Allowance` counts the
// bytes of a lease in 32 bits.
const _: () = assert!(MAX_LEASE_SIZE + MIN_SEGMENT_SIZE <= u32::MAX as u64);

/// When written data is made durable and the resume state is updated: after `interval`, or
/// once `bytes` are waiting, whichever comes first. A crash or power loss costs about that
/// much transfer. A cycle is a flush of the part file and an atomic write of the state (two
/// more syncs), so it is spaced out in time; the byte limit bounds the data a cycle has to
/// flush and the transfer a crash can cost on a fast link. Pausing, stopping, a lost connection
/// and the end of the transfer run a cycle at once.
#[derive(Debug, Clone, Copy)]
struct Cadence {
    interval: Duration,
    bytes: u64,
}

impl Cadence {
    const DEFAULT: Self = Self {
        interval: Duration::from_secs(5),
        bytes: 64 * 1024 * 1024,
    };

    fn current() -> Self {
        #[cfg(test)]
        if let Some(cadence) = TEST_CADENCE.with(std::cell::Cell::get) {
            return cadence;
        }
        Self::DEFAULT
    }

    /// `since` is when the oldest of the `waiting` bytes was written.
    fn due(self, since: Instant, waiting: u64) -> bool {
        waiting > 0 && (waiting >= self.bytes || since.elapsed() >= self.interval)
    }
}

/// When the next periodic cycle of a download is due. A periodic cycle that fails leaves the
/// last good record in place and is tried again after an interval.
struct Pace {
    cadence: Cadence,
    /// When the oldest byte that is in no cycle yet was written.
    since: Instant,
    failed: Option<Instant>,
}

impl Pace {
    fn new() -> Self {
        Self {
            cadence: Cadence::current(),
            since: Instant::now(),
            failed: None,
        }
    }

    fn restart(&mut self) {
        self.since = Instant::now();
    }

    fn fail(&mut self) {
        self.failed = Some(Instant::now());
    }

    /// `waiting` is the number of bytes written that are in no cycle yet.
    fn due(&mut self, waiting: u64) -> bool {
        if waiting == 0 {
            self.restart();
        }
        let retrying = self
            .failed
            .is_some_and(|at| at.elapsed() < self.cadence.interval);
        !retrying && self.cadence.due(self.since, waiting)
    }
}

/// What the cycles of a download did and in which order ("counted", "flushed", "writer
/// flushed", "recorded" or "failed"), kept for tests.
#[derive(Clone, Default)]
struct Steps(
    #[cfg(test)] Arc<std::sync::Mutex<Vec<&'static str>>>,
    #[cfg(test)] Duration,
);

impl Steps {
    #[cfg(test)]
    fn current() -> Self {
        Self(
            TEST_STEPS.with(Clone::clone),
            TEST_PAUSE.with(std::cell::Cell::get),
        )
    }

    #[cfg(not(test))]
    fn current() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn note(&self, step: &'static str) {
        self.0.lock().unwrap().push(step);
    }

    #[cfg(not(test))]
    fn note(&self, _step: &'static str) {}

    /// Holds a cycle between its flush and its record, so that a test can end the transfer
    /// while a cycle is still running.
    #[cfg(test)]
    fn pause(&self) {
        thread::sleep(self.1);
    }

    #[cfg(not(test))]
    fn pause(&self) {}
}

/// Where the workers of a download wrote, as the offset and length of each write, kept for
/// tests.
#[derive(Clone, Default)]
struct Writes(#[cfg(test)] Arc<std::sync::Mutex<Vec<(u64, u64)>>>);

impl Writes {
    #[cfg(test)]
    fn current() -> Self {
        Self(TEST_WRITES.with(Clone::clone))
    }

    #[cfg(not(test))]
    fn current() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn note(&self, offset: u64, length: u64) {
        self.0.lock().unwrap().push((offset, length));
    }

    #[cfg(not(test))]
    fn note(&self, _offset: u64, _length: u64) {}
}

#[cfg(test)]
thread_local! {
    /// Replaces the cadence of the downloads that the current test thread starts.
    static TEST_CADENCE: std::cell::Cell<Option<Cadence>> = const { std::cell::Cell::new(None) };
    /// The steps of the cycles of the downloads that the current test thread ran.
    static TEST_STEPS: Arc<std::sync::Mutex<Vec<&'static str>>> = Arc::default();
    /// The writes of the workers of the downloads that the current test thread ran.
    static TEST_WRITES: Arc<std::sync::Mutex<Vec<(u64, u64)>>> = Arc::default();
    /// How long the cycles of the downloads that the current test thread starts wait between
    /// their flush and their record.
    static TEST_PAUSE: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    /// How long the range workers of the downloads that the current test thread starts wait,
    /// after they receive a range, before they request it.
    static TEST_START_DELAY: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    /// The sources of the digests that verified the files the current test thread finished.
    static TEST_VERIFIED: RefCell<Vec<digest::Source>> = const { RefCell::new(Vec::new()) };
    /// Replaces `HEAD_TIMEOUT` and `PROBE_TIMEOUT` of the probes that the current test thread
    /// starts.
    static TEST_PROBE_TIMEOUTS: std::cell::Cell<Option<(Duration, Duration)>> = const { std::cell::Cell::new(None) };
}

/// What a cycle does with the record once the part file is durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Record {
    /// A record that cannot be written fails the cycle.
    Required,
    /// The record is tried; when it cannot be written the previous one stays valid.
    Attempted,
}

/// The handles and the record that a cycle works on.
struct Disk {
    /// A handle that no writer uses, so that a flush through it holds back no write.
    flush: File,
    /// Every handle that writes the part file.
    writers: Vec<Arc<File>>,
    state_path: PathBuf,
    /// Added to a failed flush; the error of a failed record write is passed on as it is.
    flush_context: Option<&'static str>,
    steps: Steps,
}

impl Disk {
    /// Flushes through the flush handle, which drains most of the dirty data without holding
    /// back a writer, and then through every writer handle, so that no handle that wrote a byte
    /// the record will claim goes unflushed.
    fn flush(&self) -> Result<()> {
        let describe = |error: std::io::Error| match self.flush_context {
            Some(context) => anyhow!(error).context(context),
            None => anyhow!(error),
        };
        self.flush.sync_all().map_err(describe)?;
        self.steps.note("flushed");
        for writer in &self.writers {
            writer.sync_all().map_err(describe)?;
            self.steps.note("writer flushed");
        }
        Ok(())
    }

    /// Flushes, and only then writes `state`. Returns whether the record was written.
    fn flush_then_record(&self, state: &ResumeState, record: Record) -> Result<bool> {
        if let Err(error) = self.flush() {
            self.steps.note("failed");
            return Err(error);
        }
        self.steps.pause();
        match write_state(&self.state_path, state) {
            Ok(()) => {
                self.steps.note("recorded");
                Ok(true)
            }
            Err(error) => {
                self.steps.note("failed");
                if record == Record::Required {
                    Err(error)
                } else {
                    Ok(false)
                }
            }
        }
    }
}

/// The flush-and-record step of a checkpoint. A periodic one runs on a helper thread, so that
/// neither the writers nor the loop that schedules them wait for the disk, and at most one runs
/// at a time; the ones that must succeed run on the caller's thread after the running one.
/// `covers` is what the running cycle will have made durable and recorded.
struct Cycle<T> {
    disk: Arc<Disk>,
    running: Option<(thread::JoinHandle<Result<()>>, T)>,
}

impl<T> Cycle<T> {
    fn new(
        flush: File,
        writers: Vec<Arc<File>>,
        state_path: &Path,
        flush_context: Option<&'static str>,
    ) -> Self {
        Self {
            disk: Arc::new(Disk {
                flush,
                writers,
                state_path: state_path.to_path_buf(),
                flush_context,
                steps: Steps::current(),
            }),
            running: None,
        }
    }

    fn state_path(&self) -> &Path {
        &self.disk.state_path
    }

    fn note(&self, step: &'static str) {
        self.disk.steps.note(step);
    }

    fn busy(&self) -> bool {
        self.running.is_some()
    }

    fn covers(&self) -> Option<&T> {
        self.running.as_ref().map(|(_, covers)| covers)
    }

    /// Starts a periodic cycle. A thread that cannot be created is a cycle that failed, and is
    /// returned like one.
    fn start(&mut self, state: ResumeState, covers: T) -> Option<(T, Result<()>)> {
        debug_assert!(self.running.is_none(), "one cycle runs at a time");
        let disk = self.disk.clone();
        let spawned = thread::Builder::new()
            .name("checkpoint".into())
            .spawn(move || disk.flush_then_record(&state, Record::Required).map(|_| ()));
        match spawned {
            Ok(handle) => {
                self.running = Some((handle, covers));
                None
            }
            Err(error) => Some(report_periodic(covers, Err(anyhow!(error)))),
        }
    }

    /// The outcome of the running cycle, if it has ended.
    fn poll(&mut self) -> Option<(T, Result<()>)> {
        let ended = self
            .running
            .as_ref()
            .is_some_and(|(handle, _)| handle.is_finished());
        if ended {
            self.wait()
        } else {
            None
        }
    }

    /// The outcome of the running cycle, once it has ended.
    fn wait(&mut self) -> Option<(T, Result<()>)> {
        let (handle, covers) = self.running.take()?;
        let result = handle
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        Some(report_periodic(covers, result))
    }

    /// Runs a cycle on this thread, for the checkpoints that must succeed. Returns whether the
    /// record was written.
    fn run(&self, state: &ResumeState, record: Record) -> Result<bool> {
        self.disk.flush_then_record(state, record)
    }
}

impl<T> Drop for Cycle<T> {
    /// No cycle outlives the transfer: a record written after the transfer ended could
    /// describe a part file that is already gone.
    fn drop(&mut self) {
        if let Some((handle, _)) = self.running.take() {
            let _ = handle.join();
        }
    }
}

/// The outcome of a periodic cycle. A failure does not end the transfer, so it is only logged.
fn report_periodic<T>(covers: T, result: Result<()>) -> (T, Result<()>) {
    if let Err(error) = &result {
        crate::logging::record(
            crate::logging::Event::warn("transfer.checkpoint_failed")
                .outcome(crate::logging::Outcome::Failed)
                .detail(format!("{error:#}")),
        );
    }
    (covers, result)
}

/// How the requests of an attempt are bound to bytes that an earlier attempt left on disk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Retained {
    /// No earlier bytes: a response only must not contradict the validators it is compared with.
    #[default]
    None,
    /// Earlier bytes, and something other than the response already vouches for the record:
    /// this attempt's probe carries an equal validator, or a supplied SHA-256 guards the result.
    Vouched,
    /// Earlier bytes: each ranged response has to carry a validator equal to the record's.
    Unvouched,
    /// Earlier bytes, and this attempt's probe reports an ETag other than the recorded one:
    /// only the recorded strong ETag, carried by the ranged response itself, proves the file.
    Disputed,
}

#[derive(Debug, Clone)]
pub(crate) struct RemoteInfo {
    url: Url,
    credential_origin: (String, String, u16),
    total: Option<u64>,
    etag: Option<String>,
    last_modified: Option<String>,
    retained: Retained,
    content_type: Option<String>,
    /// The answer that `content_type` belongs to was sent as an attachment.
    attachment: bool,
    filename: Option<String>,
    /// A redirect led to `url`, so a web page answering there is a sign-in or interstitial page
    /// and not the file. `download` clears it for a requested name that is a page's.
    refuse_page: bool,
    /// The name the file is saved under unless the answer names it (see `answer_name`), which
    /// `download` sets. With the answer it decides whether a page that no redirect led to is
    /// the file (`page_named_as_file`).
    job_name: Option<String>,
    /// The SHA-256 (hex) that the answer to the probe published in `Repr-Digest`.
    repr_digest: Option<String>,
    /// The status with which the address of the request refused the probe as expired, when `url`
    /// is what its renewal address led to instead (`probe_source`).
    expired: Option<u32>,
}

#[derive(Debug, Clone, Default)]
struct ResponseHeaders {
    status: u32,
    location: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
    content_type: Option<String>,
    attachment: bool,
    filename: Option<String>,
    content_length: Option<u64>,
    content_range: Option<ContentRange>,
    retry_after: Option<Duration>,
    headers_complete: bool,
    http1: bool,
    chunked: bool,
    /// The values of every `Repr-Digest` line, joined.
    repr_digest: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct ContentRange {
    start: u64,
    end: u64,
    total: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct ByteRange {
    /// Inclusive byte offset.
    start: u64,
    /// Exclusive byte offset.
    end: u64,
}

impl ByteRange {
    fn len(self) -> u64 {
        self.end.saturating_sub(self.start)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct ResumeState {
    version: u8,
    /// Version 2 used this URL digest as part of identity. Version 3 retains it
    /// only for explicit, safe migration of old state.
    url: String,
    etag: Option<String>,
    last_modified: Option<String>,
    total: Option<u64>,
    segmented: bool,
    connections: u8,
    checksum: Option<String>,
    /// Durably accepted, nonoverlapping ranges in the sparse part file.
    completed: Vec<ByteRange>,
    /// One-connection transfers: the leading bytes of the part file that were written and then
    /// flushed to disk; the file can be longer. Absent in records of earlier releases, whose
    /// resume point is the length of the part file. Earlier releases ignore the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    synced: Option<u64>,
    /// The SHA-256 (hex) that the source published in `Repr-Digest`: for a one-connection
    /// transfer the answer which delivered the body, once that has arrived whole, and for a
    /// segmented one the answers before the first range. An attempt that finds the whole file on
    /// disk sends no request, so this is the only such digest it can check.
    #[serde(skip_serializing_if = "Option::is_none")]
    repr_digest: Option<String>,
    /// The name that those answers gave the file (`answer_name`), which can come from a
    /// `Content-Disposition` or from the address they redirected to. An attempt that finds the
    /// whole file on disk sends no request, so it publishes the file under this name.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// `repr_digest` and `name` hold what the source said, so that the file can be finished from
    /// the record alone once every byte is in (`recorded_whole`). Records of earlier releases
    /// lack it: they can miss a name or a digest that the source gave.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    finishable: bool,
    /// The whole file is on disk and does not match the digest its source publishes. It is
    /// downloaded again from the beginning and stays until the bytes of that download arrive.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    mismatched: bool,
}

impl Default for ResumeState {
    fn default() -> Self {
        Self {
            version: 0,
            url: String::new(),
            etag: None,
            last_modified: None,
            total: None,
            segmented: false,
            connections: 1,
            checksum: None,
            completed: Vec::new(),
            synced: None,
            repr_digest: None,
            name: None,
            finishable: false,
            mismatched: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ExpectedResponse {
    Full,
    Range {
        start: u64,
        end: Option<u64>,
        total: Option<u64>,
    },
}

#[derive(Debug)]
enum AttemptFailure {
    Interrupted,
    RangeRejected,
    /// A ranged request answered with a full body (200): the server does not honour ranges.
    RangeIgnored,
    ResourceChanged,
    RetryableStatus {
        status: u32,
        retry_after: Option<Duration>,
    },
    RetryableTransport(anyhow::Error),
    Other(anyhow::Error),
}

impl From<anyhow::Error> for AttemptFailure {
    fn from(value: anyhow::Error) -> Self {
        Self::Other(value)
    }
}

#[derive(Debug)]
struct RetryableStatusError {
    status: u32,
    retry_after: Option<Duration>,
}

impl std::fmt::Display for RetryableStatusError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.retry_after {
            Some(delay) => write!(
                formatter,
                "{}",
                crate::i18n::ui_format!(
                    "Sunucu HTTP {0} yanıtını verdi (Retry-After {1} sn)",
                    "The server returned an HTTP {0} response (Retry-After {1} s)",
                    self.status,
                    delay.as_secs()
                )
            ),
            None => write!(
                formatter,
                "{}",
                crate::i18n::ui_format!(
                    "Sunucu HTTP {0} yanıtını verdi",
                    "The server returned an HTTP {0} response",
                    self.status
                )
            ),
        }
    }
}

impl std::error::Error for RetryableStatusError {}

fn retryable_status_error(status: u32, retry_after: Option<Duration>) -> anyhow::Error {
    anyhow!(RetryableStatusError {
        status,
        retry_after,
    })
}

pub(crate) fn retry_after(error: &anyhow::Error) -> Option<Duration> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<RetryableStatusError>()
            .and_then(|status| status.retry_after)
    })
}

/// A final non-success HTTP status. The engine classifies it by `status`, never by the
/// localized sentence, so retry and source-renewal decisions do not depend on the
/// interface language.
#[derive(Debug)]
pub(crate) struct HttpStatusError {
    pub(crate) status: u32,
}

impl std::fmt::Display for HttpStatusError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}",
            crate::i18n::ui_format!(
                "Sunucu HTTP {0} yanıtını verdi",
                "The server returned an HTTP {0} response",
                self.status
            )
        )
    }
}

impl std::error::Error for HttpStatusError {}

/// The address that a kept partial file came from answers with a failure by which it is no
/// longer valid (`lost_to_expiry`). The partial file stays, and a renewed source that proves the
/// identity continues it. It reads and is classified as the status it carries.
#[derive(Debug)]
struct ExpiredAddressError(HttpStatusError);

impl std::fmt::Display for ExpiredAddressError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for ExpiredAddressError {}

/// `error` as an `ExpiredAddressError` when it is an expiry and `output` keeps bytes.
fn expired_with_partial(error: anyhow::Error, output: &Path) -> anyhow::Error {
    match http_status(&error) {
        Some(status)
            if lost_to_expiry(&error)
                && retained_bytes(output).is_some_and(|retained| retained > 0) =>
        {
            anyhow!(ExpiredAddressError(HttpStatusError { status }))
        }
        _ => error,
    }
}

/// Partial data whose source identity is unproven or changed. `download_http` and
/// `download_ftp` restart from zero, and the data goes when the first byte of the new transfer
/// comes. The error reaches the engine only when
/// the transfer was stopped or the restarted attempt fails the same way; the engine treats it
/// as a source-renewal candidate, and a renewed source that proves the identity re-binds the
/// kept data.
#[derive(Debug)]
pub(crate) struct PreservedPartialError {
    message: &'static str,
    /// The failing request was a ranged one that the server answered with a full body.
    ranges_ignored: bool,
}

impl std::fmt::Display for PreservedPartialError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for PreservedPartialError {}

fn preserved_partial(message: &'static str) -> anyhow::Error {
    anyhow!(PreservedPartialError {
        message,
        ranges_ignored: false
    })
}

fn preserved_partial_after(failure: &AttemptFailure, message: &'static str) -> anyhow::Error {
    anyhow!(PreservedPartialError {
        message,
        ranges_ignored: matches!(failure, AttemptFailure::RangeIgnored)
    })
}

fn ranges_ignored(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<PreservedPartialError>()
            .is_some_and(|partial| partial.ranges_ignored)
    })
}

/// A file of this many bytes did not match the digest its source publishes and the one
/// re-download of the job is now used up: `download` fetches the file again from the beginning
/// (`download_again`). It is the only error of a first pass that asks for another pass; a
/// pass whose record says the re-download is used up publishes the file when its bytes are the
/// first pass's and ends with `SSD-TRF-003` otherwise.
#[derive(Debug)]
struct DigestRetry(u64);

impl std::fmt::Display for DigestRetry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(crate::i18n::ui(
            "Özet eşleşmedi; dosya baştan indiriliyor",
            "The digest did not match; downloading the file again",
        ))
    }
}

impl std::error::Error for DigestRetry {}

/// The HTTP status carried anywhere in the error chain.
pub(crate) fn http_status(error: &anyhow::Error) -> Option<u32> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<HttpStatusError>()
            .map(|value| value.status)
            .or_else(|| {
                cause
                    .downcast_ref::<RetryableStatusError>()
                    .map(|value| value.status)
            })
            .or_else(|| {
                cause
                    .downcast_ref::<ExpiredAddressError>()
                    .map(|value| value.0.status)
            })
    })
}

/// The registry code of the network-level failure an error chain ends in: an HTTP status that
/// the server answered, or the libcurl error of a transfer that did not complete. None for an
/// error that already carries a code and for any other failure.
pub(crate) fn network_code(error: &anyhow::Error) -> Option<crate::error_codes::Code> {
    if crate::error_codes::code_of(error).is_some() {
        return None;
    }
    if let Some(status) = http_status(error) {
        return status_code(status);
    }
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<curl::Error>()
            .and_then(|error| curl_code(error.code()))
    })
}

fn status_code(status: u32) -> Option<crate::error_codes::Code> {
    use crate::error_codes::*;
    match status {
        404 => Some(NET_005),
        429 | 503 => Some(NET_006),
        408 => Some(NET_015),
        401 | 403 => Some(NET_012),
        501 => Some(NET_016),
        400..=499 => Some(NET_014),
        500..=599 => Some(NET_013),
        _ => None,
    }
}

/// `CURLE_PROXY`: the handshake with a proxy failed. curl-sys does not name it.
pub(crate) const CURLE_PROXY: curl_sys::CURLcode = 97;

fn curl_code(code: curl_sys::CURLcode) -> Option<crate::error_codes::Code> {
    use crate::error_codes::*;
    match code {
        curl_sys::CURLE_COULDNT_RESOLVE_HOST => Some(NET_001),
        curl_sys::CURLE_COULDNT_RESOLVE_PROXY | CURLE_PROXY => Some(NET_003),
        curl_sys::CURLE_SSL_CONNECT_ERROR
        | curl_sys::CURLE_SSL_CIPHER
        | curl_sys::CURLE_PEER_FAILED_VERIFICATION
        | curl_sys::CURLE_SSL_ISSUER_ERROR
        | curl_sys::CURLE_SSL_PINNEDPUBKEYNOTMATCH
        | curl_sys::CURLE_SSL_INVALIDCERTSTATUS => Some(NET_002),
        curl_sys::CURLE_OPERATION_TIMEDOUT => Some(NET_007),
        curl_sys::CURLE_PARTIAL_FILE
        | curl_sys::CURLE_GOT_NOTHING
        | curl_sys::CURLE_SEND_ERROR
        | curl_sys::CURLE_RECV_ERROR
        | curl_sys::CURLE_HTTP2
        | curl_sys::CURLE_HTTP2_STREAM => Some(NET_008),
        curl_sys::CURLE_COULDNT_CONNECT => Some(NET_011),
        _ => None,
    }
}

/// Why a secure connection was refused, as far as the Windows status in libcurl's message tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TlsFailure {
    UntrustedRoot,
    Expired,
    WrongName,
    Revoked,
    Other,
}

impl TlsFailure {
    /// The reason in the interface language; the system's own sentence about the status is in the
    /// language of Windows and stays in the log.
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::UntrustedRoot => crate::i18n::ui(
                "Sunucunun sertifikası, bu bilgisayarın güvenmediği bir yetkili tarafından verilmiş",
                "The server's certificate was issued by an authority this computer does not trust",
            ),
            Self::Expired => crate::i18n::ui(
                "Sunucunun sertifikasının süresi dolmuş veya henüz geçerli değil",
                "The server's certificate has expired or is not valid yet",
            ),
            Self::WrongName => crate::i18n::ui(
                "Sunucunun sertifikası bu adres için verilmemiş",
                "The server's certificate was not issued for this address",
            ),
            Self::Revoked => crate::i18n::ui(
                "Sunucunun sertifikası iptal edilmiş",
                "The server's certificate has been revoked",
            ),
            Self::Other => crate::i18n::ui(
                "Sunucunun sertifikası veya güvenlik ayarları kabul edilmedi",
                "The server's certificate or security settings were not accepted",
            ),
        }
    }

    /// The reason as an interface shows a refused secure connection, with its registry code.
    pub(crate) fn shown(self) -> String {
        let error = anyhow!("{}", self.text());
        format!(
            "{:#}",
            crate::error_codes::with_code(error, crate::error_codes::NET_002)
        )
    }

    /// The class of a Windows status (`SEC_E_*`, `CERT_E_*`, `CRYPT_E_*`), `Other` when it is none
    /// of the four or unknown.
    fn of_status(status: Option<i32>) -> Self {
        use windows_sys::Win32::Foundation::*;
        match status {
            Some(
                SEC_E_UNTRUSTED_ROOT
                | CERT_E_UNTRUSTEDROOT
                | CERT_E_UNTRUSTEDCA
                | CERT_E_UNTRUSTEDTESTROOT
                | CERT_E_CHAINING,
            ) => Self::UntrustedRoot,
            Some(SEC_E_CERT_EXPIRED | CERT_E_EXPIRED | CERT_E_VALIDITYPERIODNESTING) => {
                Self::Expired
            }
            Some(SEC_E_WRONG_PRINCIPAL | CERT_E_CN_NO_MATCH | CERT_E_INVALID_NAME) => {
                Self::WrongName
            }
            Some(CRYPT_E_REVOKED | CERT_E_REVOKED) => Self::Revoked,
            _ => Self::Other,
        }
    }
}

/// The Windows status libcurl's message names as `(0x80090325)`; the number reads the same in every
/// Windows language.
fn windows_status(message: &str) -> Option<i32> {
    let digits = message.split("(0x").nth(1)?.get(..8)?;
    if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16)
        .ok()
        .map(|status| status as i32)
}

/// What an error chain that ends in a refused secure connection says about the reason, for a
/// failure that has no code of its own yet. None for any other failure.
pub(crate) fn tls_failure(error: &anyhow::Error) -> Option<TlsFailure> {
    if crate::error_codes::code_of(error).is_some() {
        return None;
    }
    error.chain().find_map(|cause| {
        let error = cause.downcast_ref::<curl::Error>()?;
        (curl_code(error.code()) == Some(crate::error_codes::NET_002))
            .then(|| TlsFailure::of_status(error.extra_description().and_then(windows_status)))
    })
}

/// `error` as an interface shows it: a refused secure connection reads as its reason in the
/// language of the application, and the system's own sentence about it, in the language of
/// Windows, goes to the log. Any other error reads as it is.
pub(crate) fn shown_error(error: &anyhow::Error) -> String {
    let Some(tls) = tls_failure(error) else {
        return format!("{error:#}");
    };
    crate::logging::record(
        crate::logging::Event::warn("transfer.tls_refused").detail(format!("{error:#}")),
    );
    tls.shown()
}

/// Whether the chain carries a kept partial file awaiting a proven source.
pub(crate) fn preserves_partial(error: &anyhow::Error) -> bool {
    disproves_partial(error)
        || error
            .chain()
            .any(|cause| cause.downcast_ref::<ExpiredAddressError>().is_some())
}

/// Whether the chain says that the kept partial file cannot be continued from this source.
fn disproves_partial(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<PreservedPartialError>().is_some())
}

/// The bytes of `output` that a later attempt builds on: the ranges the resume state records
/// for a segmented download, the recorded length of the part file for a sequential one, none of
/// a file that is downloaded again because it did not match its digest. Bytes
/// that were received but the state does not record are not counted. `None` while the record
/// exists but cannot be read, or the folder that holds the download cannot be found (a drive or
/// share that is gone), when the amount is unknown.
pub(crate) fn retained_bytes(output: &Path) -> Option<u64> {
    let path = state_path(output);
    if unreadable_state(&path).is_some() {
        return None;
    }
    match read_state(&path) {
        Some(state) if state.mismatched => Some(0),
        Some(state) if state.segmented => {
            Some(state.completed.iter().map(|range| range.len()).sum())
        }
        Some(state) => Some(resume_point(
            &state,
            fs::metadata(part_path(output)).map_or(0, |meta| meta.len()),
        )),
        None => output.parent().is_some_and(Path::is_dir).then_some(0),
    }
}

/// The record of `output` and the size of the file, when the record vouches for every byte of it:
/// all of them are on disk, the source has said what it says of the file, and the checksum that
/// the request asks for is the recorded one. Such a file is finished without its source.
fn recorded_whole(request: &AddRequest, output: &Path) -> Option<(ResumeState, u64)> {
    let state = read_state(&state_path(output))?;
    let total = state.total.filter(|&total| total > 0)?;
    let on_disk = fs::metadata(part_path(output)).ok()?.len();
    (state.version == STATE_VERSION
        && state.finishable
        && recorded_length(&state) == total
        && on_disk >= total
        && state.checksum == normalized_checksum(request.checksum.as_deref()))
    .then_some((state, total))
}

/// How many bytes `state` records as written and flushed.
fn recorded_length(state: &ResumeState) -> u64 {
    if state.segmented {
        state.completed.iter().map(|range| range.len()).sum()
    } else {
        state.synced.unwrap_or(0)
    }
}

/// Whether an Auto job is finished as a file without asking its source: an earlier attempt took
/// it for a file and left all of it on disk (`recorded_whole`), and the request still leaves the
/// kind of download open. Only a direct download writes such a record.
pub(crate) fn holds_whole_file(request: &AddRequest, output: &Path) -> bool {
    validate_source_url(&request.url).is_ok_and(|url| auto_route(request, &url) != Some(true))
        && recorded_whole(request, output).is_some()
}

/// The length of the part file that a one-connection transfer continues from: the flushed
/// length its record states, or the whole file when the record states none (it was written by
/// an earlier release).
fn resume_point(state: &ResumeState, part_bytes: u64) -> u64 {
    state
        .synced
        .map_or(part_bytes, |synced| synced.min(part_bytes))
}

/// Cuts the part file back to `length`, the point a resumed one-connection transfer continues
/// from, and flushes what remains, so the record written next claims only bytes on disk.
fn settle_part(part: &Path, length: u64) -> Result<()> {
    let file = OpenOptions::new().write(true).open(part).with_context(|| {
        crate::i18n::ui_format!(
            "Geçici dosya açılamadı: {0}",
            "The temporary file could not be opened: {0}",
            part.display()
        )
    })?;
    file.set_len(length)?;
    file.sync_all().context(crate::i18n::ui(
        "Kısmi dosya diske yazılamadı",
        "The partial file could not be written to disk",
    ))
}

/// The part file of a one-connection transfer together with its record. A cycle flushes the
/// part file through a second handle and through the sink's own, and only then records the
/// length reached, so `synced` never claims a byte that was not written before the flush.
/// Periodic cycles run beside the transfer and, when one fails, leave the last record in place;
/// `checkpoint` waits for them, has to flush, and writes the record as its `Record` asks.
struct SequentialSink {
    file: Arc<File>,
    cycle: Cycle<u64>,
    state: ResumeState,
    /// Where this transfer began in the part file.
    start: u64,
    written: u64,
    /// The part of `written` that the record covers.
    recorded: u64,
    pace: Pace,
}

impl SequentialSink {
    fn new(
        file: File,
        part: &Path,
        state_path: &Path,
        state: ResumeState,
        start: u64,
    ) -> Result<Self> {
        let flush = OpenOptions::new().write(true).open(part).with_context(|| {
            crate::i18n::ui_format!(
                "Geçici dosya açılamadı: {0}",
                "The temporary file could not be opened: {0}",
                part.display()
            )
        })?;
        let file = Arc::new(file);
        Ok(Self {
            cycle: Cycle::new(flush, vec![file.clone()], state_path, None),
            file,
            state,
            start,
            written: 0,
            recorded: 0,
            pace: Pace::new(),
        })
    }

    /// Bytes written that no cycle covers yet.
    fn waiting(&self) -> u64 {
        self.written - self.cycle.covers().copied().unwrap_or(self.recorded)
    }

    fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.settle();
        if self.waiting() == 0 {
            self.pace.restart();
        }
        (&*self.file).write_all(data)?;
        self.written += data.len() as u64;
        if !self.cycle.busy() && self.pace.due(self.waiting()) {
            self.begin();
        }
        Ok(())
    }

    /// Replaces the record's identity, for a transfer that has written nothing yet.
    fn adopt(&mut self, state: ResumeState) -> Result<()> {
        write_state(self.cycle.state_path(), &state)?;
        self.state = state;
        Ok(())
    }

    /// Drops the bytes of an earlier transfer from the part file, for a transfer from the
    /// beginning that has written nothing yet. The record goes first, so that none claims a byte
    /// that is gone.
    fn replace(&mut self, state: ResumeState) -> Result<()> {
        self.adopt(state)?;
        Ok(self.file.set_len(0)?)
    }

    fn record_of(&self, written: u64) -> ResumeState {
        ResumeState {
            synced: Some(self.start + written),
            ..self.state.clone()
        }
    }

    /// Starts a periodic cycle for everything written so far.
    fn begin(&mut self) {
        self.cycle.note("counted");
        self.pace.restart();
        let record = self.record_of(self.written);
        if let Some(ended) = self.cycle.start(record, self.written) {
            self.absorb(ended);
        }
    }

    /// Takes in the outcome of a periodic cycle that has ended. A failed one changes nothing:
    /// the bytes stay waiting and the next cycle covers them.
    fn settle(&mut self) {
        if let Some(ended) = self.cycle.poll() {
            self.absorb(ended);
        }
    }

    fn absorb(&mut self, (written, result): (u64, Result<()>)) {
        if result.is_ok() {
            self.recorded = written;
            self.state.synced = Some(self.start + written);
        } else {
            self.pace.fail();
        }
    }

    /// Makes everything written so far durable, after any cycle in progress, and records it as
    /// `record` says. Fails when the flush fails, or when a required record cannot be written.
    fn checkpoint(&mut self, record: Record) -> Result<()> {
        if let Some(ended) = self.cycle.wait() {
            self.absorb(ended);
        }
        if self.written == self.recorded {
            return Ok(());
        }
        self.record(record)
    }

    /// Like `checkpoint`, for a body that has arrived whole, with what its answer says of it.
    fn record_complete(
        &mut self,
        repr_digest: Option<String>,
        name: Option<String>,
        record: Record,
    ) -> Result<()> {
        if let Some(ended) = self.cycle.wait() {
            self.absorb(ended);
        }
        self.state.total = Some(self.start + self.written);
        self.state.repr_digest = repr_digest;
        self.state.name = name;
        self.state.finishable = true;
        self.record(record)
    }

    fn record(&mut self, record: Record) -> Result<()> {
        self.cycle.note("counted");
        let written = self.written;
        if self.cycle.run(&self.record_of(written), record)? {
            self.recorded = written;
            self.state.synced = Some(self.start + written);
            self.pace.restart();
        }
        Ok(())
    }
}

pub(crate) fn has_artifacts(output: &Path) -> bool {
    output.exists()
        || crate::media::has_partial_output(output)
        || part_path(output).exists()
        || state_path(output).exists()
        || (0..16).any(|index| segment_path(output, index).exists())
}

pub(crate) fn validate_source_url(value: &str) -> Result<Url> {
    let url = Url::parse(value.trim()).context(crate::i18n::ui(
        "Kaynak adresi geçerli değil",
        "The source URL is not valid",
    ))?;
    match url.scheme() {
        "http" | "https" | "ftp" => {}
        _ => bail!(
            "{}",
            crate::i18n::ui(
                "Yalnızca HTTP, HTTPS ve FTP adresleri desteklenir",
                "Only HTTP, HTTPS and FTP addresses are supported",
            )
        ),
    }
    if url.host_str().is_none() {
        bail!(
            "{}",
            crate::i18n::ui(
                "Kaynak adresinde sunucu adı yok",
                "The source address has no host name",
            )
        );
    }
    if matches!(url.scheme(), "http" | "https")
        && (!url.username().is_empty() || url.password().is_some())
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "HTTP adresindeki kullanıcı bilgileri desteklenmez; yetkilendirme başlığı kullanın",
                "Credentials in HTTP addresses are not supported; use the authorization header",
            )
        );
    }
    Ok(url)
}

/// Auto jobs are sent to the media pipeline only on an explicit media URL or
/// an actual HTTP content type. A failed HEAD does not turn a normal file into
/// media based on a guess.
pub(crate) fn prepare_auto(
    request: &AddRequest,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> Result<(bool, Option<RemoteInfo>)> {
    let url = validate_source_url(&request.url)?;
    if let Some(media) = auto_route(request, &url) {
        return Ok((media, None));
    }
    let info = probe_source(request, url, control, network)?;
    let media = info
        .content_type
        .as_deref()
        .map(is_media_content_type)
        .unwrap_or(false);
    Ok((media, Some(info)))
}

/// Where an Auto request goes when its options and address settle it without asking the server:
/// `Some(true)` is the media pipeline, `Some(false)` a direct download, `None` leaves it to the
/// content type of the server's answer.
fn auto_route(request: &AddRequest, url: &Url) -> Option<bool> {
    // A selected stream, audio, subtitle, container, or playlist must stay in
    // the media pipeline so its mux and verification contract cannot be skipped.
    if request_requires_media_pipeline(request) || media_extension(url) {
        Some(true)
    } else if url.scheme() == "ftp" {
        Some(false)
    } else {
        None
    }
}

/// Whether an Auto request goes to the media pipeline, as far as its options and address show,
/// which is all New download knows before it adds the job. Where `prepare_auto` settles the route
/// without asking, this is that route. Otherwise the server's answer decides there, and here an
/// address whose last part ends in the extension of a known file type counts as a file, which a
/// server answers with the file, and any other address as a page.
pub(crate) fn auto_expects_media(request: &AddRequest) -> bool {
    let Ok(url) = validate_source_url(&request.url) else {
        return true;
    };
    auto_route(request, &url)
        .unwrap_or_else(|| !url_file_name(&url).is_some_and(|name| names_a_known_file(&name)))
}

#[derive(Debug)]
pub(crate) struct PreparedSourceRefresh {
    state_path: Option<PathBuf>,
    state: Option<ResumeState>,
}

/// Performs the cancellable remote identity check without changing retained work.
/// The actor must revalidate its refresh grant before calling `stage_source_refresh`.
pub(crate) fn prepare_source_refresh(
    previous: &AddRequest,
    next: &AddRequest,
    output: &Path,
    restart: bool,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> Result<PreparedSourceRefresh> {
    if request_requires_media_pipeline(previous) || request_requires_media_pipeline(next) {
        bail!(
            "{}",
            crate::i18n::ui(
                "Seçili medya akışı doğrudan dosya yenileme yoluna geçirilemez",
                "The selected media stream cannot use the direct file-refresh path",
            )
        );
    }
    if control.stop_requested() {
        bail!(
            "{}",
            crate::i18n::ui("Kaynak yenileme durduruldu", "Source refresh stopped",)
        );
    }
    if restart
        || !part_path(output).exists()
            && !state_path(output).exists()
            && !legacy_segments_exist(output)
    {
        return Ok(PreparedSourceRefresh {
            state_path: None,
            state: None,
        });
    }
    let mut state = read_state(&state_path(output)).ok_or_else(|| {
        anyhow!(
            "{}",
            crate::i18n::ui(
                "Kısmi dosyaların kaynak kimliği kaydı yok; eserler korundu",
                "The partial files have no source identity record; the artifacts were preserved"
            )
        )
    })?;
    let next_url = validate_source_url(&next.url)?;
    if !matches!(next_url.scheme(), "http" | "https") {
        bail!(
            "{}",
            crate::i18n::ui(
                "Yenilenen doğrudan kaynak için güçlü HTTP içerik kimliği gerekli",
                "Refreshing a direct source requires a strong HTTP content identity",
            )
        );
    }
    let remote = probe_http(next, next_url, control, network)?;
    if control.stop_requested() {
        bail!(
            "{}",
            crate::i18n::ui("Kaynak yenileme durduruldu", "Source refresh stopped",)
        );
    }
    if state.total != remote.total {
        bail!(
            "{}",
            crate::i18n::ui(
                "Yenilenen kaynağın boyutu değişti; kısmi dosyalar korundu",
                "The refreshed source changed size; partial files were kept",
            )
        );
    }
    let same_strong_etag =
        state
            .etag
            .as_deref()
            .zip(remote.etag.as_deref())
            .and_then(|(old, new)| {
                if is_strong_etag(old) && is_strong_etag(new) {
                    Some(old == new)
                } else {
                    None
                }
            });
    let previous_checksum = normalized_checksum(previous.checksum.as_deref());
    let next_checksum = normalized_checksum(next.checksum.as_deref());
    let same_checksum = state.version == STATE_VERSION
        && previous_checksum.is_some()
        && previous_checksum == next_checksum
        && state.checksum == next_checksum;
    if same_strong_etag == Some(false) || (same_strong_etag != Some(true) && !same_checksum) {
        bail!("{}",
            crate::i18n::ui(
                "Yenilenen kaynağın güçlü ETag veya tam SHA-256 kimliği eşleşmedi; kısmi dosyalar korundu",
                "The refreshed source's strong ETag or full SHA-256 identity did not match; partial files were kept",
            ));
    }
    state.url = source_url_digest(&remote.url);
    state.etag = remote.etag;
    state.last_modified = remote.last_modified;
    state.checksum = next_checksum;
    Ok(PreparedSourceRefresh {
        state_path: Some(state_path(output)),
        state: Some(state),
    })
}

/// Applies only the bounded local state update prepared by `prepare_source_refresh`.
pub(crate) fn stage_source_refresh(prepared: &PreparedSourceRefresh) -> Result<bool> {
    match (&prepared.state_path, &prepared.state) {
        (Some(path), Some(state)) => {
            write_state(path, state)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub(crate) fn download(
    request: &AddRequest,
    output: &Path,
    control: &TransferControl,
    network: &NetworkGovernor,
    connections: u8,
    prepared: Option<RemoteInfo>,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<TransferResult> {
    let url = validate_source_url(&request.url)?;
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent).with_context(|| {
            crate::i18n::ui_format!(
                "Hedef klasör oluşturulamadı: {0}",
                "The destination folder could not be created: {0}",
                parent.display()
            )
        })?;
    }
    if control.stop_requested() {
        bail!(
            "{}",
            crate::i18n::ui("İndirme durduruldu", "Download stopped",)
        );
    }

    let first = match recorded_whole(request, output) {
        Some((state, total)) if state.mismatched => Err(anyhow!(DigestRetry(total))),
        Some((state, total)) => {
            finish_recorded(request, output, state, total, control, network, progress)
        }
        None if url.scheme() == "ftp" => {
            download_ftp(request, output, url.clone(), control, network, progress)
        }
        None => download_http_from(
            request,
            url.clone(),
            output,
            control,
            network,
            connections,
            prepared,
            false,
            progress,
        ),
    };
    match first {
        Err(error) if error.is::<DigestRetry>() => download_again(
            request,
            url,
            output,
            control,
            network,
            connections,
            &error,
            progress,
        ),
        done => done,
    }
    .map_err(|error| expired_with_partial(error, output))
}

/// Finishes a file that is on disk whole (`recorded_whole`) from its record.
fn finish_recorded(
    request: &AddRequest,
    output: &Path,
    state: ResumeState,
    total: u64,
    control: &TransferControl,
    network: &NetworkGovernor,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<TransferResult> {
    let part = part_path(output);
    settle_part(&part, total)?;
    finalize_http(
        request,
        state.repr_digest,
        network,
        &final_name(request, output, state.name),
        &part,
        &state_path(output),
        total,
        control,
        &mut checks_of_whole(state.segmented, total, progress),
    )
}

/// Makes the one re-download that a file gets when it does not match the digest its source
/// publishes (`mismatch`). The file stays on disk until the bytes of the new download arrive. When
/// the source refuses to send it again, as an address that works once does, the file is kept with
/// a warning, as it would be with no digest at all.
#[allow(clippy::too_many_arguments)]
fn download_again(
    request: &AddRequest,
    url: Url,
    output: &Path,
    control: &TransferControl,
    network: &NetworkGovernor,
    connections: u8,
    mismatch: &anyhow::Error,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<TransferResult> {
    let total = mismatch.downcast_ref::<DigestRetry>().map(|retry| retry.0);
    announce_restart(total, mismatch.to_string(), control, progress);
    let result = download_http_from(
        request,
        url,
        output,
        control,
        network,
        connections,
        None,
        true,
        progress,
    );
    let refused = result.as_ref().is_err_and(refused_for_good);
    let kept = recorded_whole(request, output).filter(|(state, _)| refused && state.mismatched);
    let Some((state, total)) = kept else {
        return result;
    };
    crate::logging::record(
        crate::logging::Event::warn("transfer.digest_mismatch_unconfirmed")
            .outcome(crate::logging::Outcome::Partial),
    );
    let mut result = publish_part(
        &final_name(request, output, state.name),
        &part_path(output),
        &state_path(output),
        total,
        control,
    )?;
    result.warning = Some(
        crate::i18n::ui(
            "Dosya kaydedildi, ancak kaynağın yayımladığı SHA-256 özetiyle eşleşmiyor; kaynak, denetlemek için ikinci bir indirmeyi reddetti",
            "The file was saved, but it does not match the SHA-256 digest its source publishes; the source refused a second download to check it",
        )
        .into(),
    );
    Ok(result)
}

/// Whether the source refused a request in a way that asking again does not change: a client
/// error other than a timeout or a limit, or a web page in place of the file.
fn refused_for_good(error: &anyhow::Error) -> bool {
    http_status(error)
        .is_some_and(|status| (400..500).contains(&status) && !matches!(status, 408 | 429))
        || crate::error_codes::code_of(error) == Some(crate::error_codes::NET_004)
}

/// Reports that the transfer starts over from byte zero.
fn announce_restart(
    total: Option<u64>,
    phase: String,
    control: &TransferControl,
    progress: &mut dyn FnMut(TransferProgress),
) {
    control.mark_restarted();
    progress(TransferProgress {
        ranges: None,
        resumable: None,
        processing: false,
        downloaded: 0,
        total,
        speed: 0,
        eta: None,
        phase_name: "restarting",
        phase,
    });
}

#[allow(clippy::too_many_arguments)]
fn download_http_from(
    request: &AddRequest,
    url: Url,
    output: &Path,
    control: &TransferControl,
    network: &NetworkGovernor,
    connections: u8,
    prepared: Option<RemoteInfo>,
    restart: bool,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<TransferResult> {
    let mut remote = prepared
        .map(Ok)
        .unwrap_or_else(|| probe_source(request, url, control, network))?;
    if is_html_name(output) {
        remote.refuse_page = false;
    }
    remote.job_name = output
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned);
    if remote.refuse_page && is_web_page(remote.content_type.as_deref(), remote.attachment) {
        return Err(page_instead_of_file());
    }
    download_http(
        request,
        output,
        remote,
        control,
        network,
        connections.clamp(1, 16),
        restart,
        progress,
    )
}

/// Resumes retained work only when the server proves the file is unchanged. When it cannot
/// (no validators, a changed resource, a Range request answered with a full body), and with
/// `restart`, the download starts from zero, so two versions are never mixed. The retained bytes
/// go when the first byte of the new transfer comes: a source that refuses to send the file from
/// the beginning costs nothing. A fresh address in place of an expired one (`probe_source`) that
/// does not prove the file leaves the retained bytes and the refusal of the expired one.
#[allow(clippy::too_many_arguments)]
fn download_http(
    request: &AddRequest,
    output: &Path,
    remote: RemoteInfo,
    control: &TransferControl,
    network: &NetworkGovernor,
    connections: u8,
    restart: bool,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<TransferResult> {
    let refusal = remote
        .expired
        .filter(|_| !restart && retained_bytes(output) != Some(0));
    match download_http_resuming(
        request,
        output,
        remote.clone(),
        control,
        network,
        connections,
        false,
        restart,
        progress,
    ) {
        Err(error) if disproves_partial(&error) && !control.stop_requested() => {
            if let Some(status) = refusal {
                return Err(anyhow!(HttpStatusError { status }));
            }
            announce_restart(remote.total, unproven_source(), control, progress);
            download_http_resuming(
                request,
                output,
                remote,
                control,
                network,
                connections,
                ranges_ignored(&error),
                true,
                progress,
            )
        }
        other => other,
    }
}

fn unproven_source() -> String {
    crate::i18n::ui(
        "Kaynak kimliği kanıtlanamadı; baştan başlıyor",
        "The source identity could not be proven; restarting from the beginning",
    )
    .into()
}

#[allow(clippy::too_many_arguments)]
fn download_http_resuming(
    request: &AddRequest,
    output: &Path,
    mut remote: RemoteInfo,
    control: &TransferControl,
    network: &NetworkGovernor,
    connections: u8,
    ranges_ignored: bool,
    restart: bool,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<TransferResult> {
    // A restart takes nothing from what an earlier transfer left.
    let existing_state = if restart {
        None
    } else {
        read_state(&state_path(output))
    };
    let probe = remote.clone();
    // Retained bytes are bound to the record written with them, not to what the advisory probe
    // reports now: the ranged requests below send the record's validator in `If-Range` and
    // accept only a `Content-Range` with the record's total. Each such response must also
    // carry a validator equal to the record's, unless this attempt's probe or a supplied
    // SHA-256 already vouches for the record; a probe that reports another ETag disputes it
    // (`retention`).
    if let Some(state) = &existing_state {
        remote.total = state.total;
        remote.etag = state.etag.clone();
        remote.last_modified = state.last_modified.clone();
    }
    // Dynamic ranges are reusable only with content identity, not merely a URL,
    // length, or timestamp. A caller-supplied full SHA-256 is proof only when
    // it does not conflict with present strong validators; mixed bytes can never
    // be published unless the final digest matches.
    let mut stable = has_resume_identity(&remote, request.checksum.as_deref());
    let segment_count_for = |remote: &RemoteInfo| {
        // Sockets beyond the per-host cap would only wait for a permit while holding a range.
        let allowed = u64::from(connections).min(u64::from(network.per_host_limit().max(1)));
        // A size the probe did not report is no reason to rule out ranges.
        remote.total.map_or(allowed, |total| {
            (total / MIN_SEGMENT_SIZE).max(1).min(allowed)
        }) as u8
    };
    let mut segment_count = segment_count_for(&remote);

    // With nothing on disk there is no identity to protect: the ranged probe, not the advisory
    // HEAD, describes the file that the following requests fetch.
    let fresh = restart
        || (existing_state.is_none()
            && !part_path(output).exists()
            && !legacy_segments_exist(output));
    let sequential_resume = existing_state.as_ref().is_some_and(|state| {
        state.version == STATE_VERSION && !state.segmented && part_path(output).exists()
    });
    let empty_dynamic_allocation = existing_state.as_ref().is_some_and(|state| {
        state.version == STATE_VERSION
            && state.segmented
            && state.completed.is_empty()
            && state_matches(
                state,
                &remote,
                true,
                state.connections,
                normalized_checksum(request.checksum.as_deref()).as_deref(),
            )
    });
    let reusable_ranges = existing_state
        .as_ref()
        .map(|state| {
            let has_completed = !state.completed.is_empty()
                || (state.version == 2
                    && (part_path(output).exists() || legacy_segments_exist(output)));
            has_completed
                && (state.version == 2 || state.segmented)
                && (state_matches(
                    state,
                    &remote,
                    state.segmented,
                    state.connections,
                    normalized_checksum(request.checksum.as_deref()).as_deref(),
                ) || legacy_state_matches(state, &remote))
        })
        .unwrap_or(false);
    if let Some(state) = existing_state
        .as_ref()
        .filter(|_| reusable_ranges || sequential_resume)
    {
        remote.retained = retention(state, &remote, &probe, request.checksum.as_deref());
    }
    // A fresh download sends the probe unless HEAD reported a size too small to split or an
    // earlier ranged request already showed that the server ignores ranges; its answer
    // supplies the total and the identity that HEAD may lack.
    let probe_wanted = if fresh {
        !ranges_ignored && segment_count > 1
    } else {
        !sequential_resume && stable && remote.total.is_some() && segment_count > 1
    };
    // What this attempt learned of range support, for the progress it reports.
    let mut resumable = ranges_ignored.then_some(false);
    let range_supported = if reusable_ranges {
        resumable = Some(true);
        true
    } else if probe_wanted {
        match verify_range_support(request, &remote, fresh, control, network) {
            Ok(Some(headers)) => {
                resumable = Some(true);
                if fresh {
                    remote.total = headers.content_range.and_then(|range| range.total);
                    remote.etag = headers.etag;
                    remote.last_modified = headers.last_modified;
                    remote.repr_digest = headers
                        .repr_digest
                        .as_deref()
                        .and_then(digest::repr_sha256)
                        .or(remote.repr_digest.take());
                    remote.filename = headers.filename.or(remote.filename.take());
                    segment_count = segment_count_for(&remote);
                    stable = has_resume_identity(&remote, request.checksum.as_deref());
                }
                segment_count > 1 && stable
            }
            Ok(None) => {
                resumable = Some(false);
                false
            }
            Err(AttemptFailure::ResourceChanged) => {
                return Err(preserved_partial(crate::i18n::ui(
                    "Kaynak kimliği değişti; doğrulanmış parçalar kullanılamaz, sonraki deneme indirmeyi baştan başlatır",
                    "The source identity changed; the verified parts cannot be reused and the next attempt restarts the download from the beginning",
                )))
            }
            Err(AttemptFailure::Other(error)) => return Err(error),
            // Probe transport and status failures leave range support unproven, so the
            // download continues over a single connection.
            Err(_) => false,
        }
    } else {
        false
    };
    if !sequential_resume && stable && remote.total.is_some() && range_supported {
        match download_segmented(
            request,
            output,
            &remote,
            control,
            network,
            segment_count,
            restart,
            progress,
        ) {
            Ok(Some(result)) => return Ok(result),
            Ok(None) => {
                return download_http_single(
                    request,
                    output,
                    &remote,
                    control,
                    network,
                    progress,
                    false,
                    Some(false),
                );
            }
            Err(failure @ (AttemptFailure::RangeRejected | AttemptFailure::RangeIgnored)) => {
                return Err(preserved_partial_after(&failure, crate::i18n::ui(
                    "Sunucu byte aralığını reddetti; doğrulanmış parçalar kullanılamaz, sonraki deneme indirmeyi baştan başlatır",
                    "The server rejected the byte range; the verified parts cannot be reused and the next attempt restarts the download from the beginning",
                )))
            }
            Err(AttemptFailure::ResourceChanged) => {
                return Err(preserved_partial(crate::i18n::ui(
                    "Kaynak kimliği değişti; doğrulanmış parçalar kullanılamaz, sonraki deneme indirmeyi baştan başlatır",
                    "The source identity changed; the verified parts cannot be reused and the next attempt restarts the download from the beginning",
                )))
            }
            Err(AttemptFailure::RetryableStatus {
                status,
                retry_after,
            }) => return Err(retryable_status_error(status, retry_after)),
            Err(AttemptFailure::RetryableTransport(error)) | Err(AttemptFailure::Other(error)) => {
                return Err(error)
            }
            Err(AttemptFailure::Interrupted) => bail!(
                "{}",
                crate::i18n::ui("İndirme durduruldu", "Download stopped")
            ),
        }
    }

    download_http_single(
        request,
        output,
        &remote,
        control,
        network,
        progress,
        !restart && !empty_dynamic_allocation,
        resumable,
    )
}

#[allow(clippy::too_many_arguments)]
fn download_http_single(
    request: &AddRequest,
    output: &Path,
    remote: &RemoteInfo,
    control: &TransferControl,
    network: &NetworkGovernor,
    progress: &mut dyn FnMut(TransferProgress),
    // Continue what an earlier transfer left; without it the transfer starts from byte zero.
    resume: bool,
    range_support: Option<bool>,
) -> Result<TransferResult> {
    let part = part_path(output);
    let state_path = state_path(output);
    let part_bytes = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    let (previous, offset) = if resume {
        let previous = read_state(&state_path);
        let offset = previous
            .as_ref()
            .map_or(part_bytes, |state| resume_point(state, part_bytes));
        (previous, offset)
    } else {
        (None, 0)
    };
    let resumable = offset > 0
        && previous
            .as_ref()
            .map(|state| {
                state_matches(
                    state,
                    remote,
                    false,
                    1,
                    normalized_checksum(request.checksum.as_deref()).as_deref(),
                )
            })
            .unwrap_or(false)
        && remote.total.map(|total| offset <= total).unwrap_or(true);
    if !resumable && offset > 0 {
        if let Some(error) = previous
            .is_none()
            .then(|| unreadable_state(&state_path))
            .flatten()
        {
            return Err(error);
        }
        return Err(preserved_partial(crate::i18n::ui(
            "Kısmi dosyanın kaynak kimliği kanıtlanamadı; dosya kullanılamaz, sonraki deneme indirmeyi baştan başlatır",
            "The partial file's source identity could not be proven; it cannot be reused and the next attempt restarts the download from the beginning",
        )));
    }
    if resumable {
        settle_part(&part, offset)?;
    }
    if remote.total == Some(offset) && offset > 0 && resumable {
        let finished = previous.unwrap_or_default();
        return finalize_http(
            request,
            finished.repr_digest.or_else(|| remote.repr_digest.clone()),
            network,
            &final_name(
                request,
                output,
                finished
                    .name
                    .or_else(|| answer_name(request, remote, None, &remote.url)),
            ),
            &part,
            &state_path,
            offset,
            control,
            progress,
        );
    }

    let state = single_state(request, remote, offset);
    // Bytes that this transfer does not continue stay, with their record, until its own first
    // byte comes (`http_to_file`).
    if offset > 0 || part_bytes == 0 {
        write_state(&state_path, &state)?;
    }
    // Whether the next attempt keeps the bytes that `state` describes: it reads the
    // source's identity back from the state and applies the resume rule to it. A resumed
    // request that is answered at all continues where the part file ends.
    let verdict = |state: &ResumeState| {
        let mut next = remote.clone();
        next.etag = state.etag.clone();
        next.last_modified = state.last_modified.clone();
        next.total = state.total;
        let checksum = normalized_checksum(request.checksum.as_deref());
        if !state_matches(state, &next, false, 1, checksum.as_deref()) {
            Some(false)
        } else if resumable {
            Some(true)
        } else {
            range_support
        }
    };
    // A full answer settles the identity with its first byte; until then it is unknown.
    let shown = Cell::new(resumable.then(|| verdict(&state)).flatten());
    let settled = |state: &ResumeState| shown.set(verdict(state));
    let progress = &mut |value: TransferProgress| {
        progress(TransferProgress {
            resumable: shown.get(),
            ..value
        })
    };

    let original = renewal_address(request)?;
    let mut current = remote.url.clone();
    let original_origin = remote.credential_origin.clone();
    let mut redirects = 0usize;
    let mut retries = 0u8;
    let mut refollowed = false;
    let mut asked = remote.clone();
    loop {
        let expected = if offset > 0 {
            ExpectedResponse::Range {
                start: offset,
                end: None,
                total: remote.total,
            }
        } else {
            ExpectedResponse::Full
        };
        let attempt = http_to_file(
            request,
            &current,
            &original_origin,
            &part,
            &state_path,
            offset,
            expected,
            &asked,
            control,
            network,
            1,
            &settled,
            progress,
        );
        match attempt {
            Ok((headers, written)) => {
                if is_redirect(headers.status) {
                    if redirects == MAX_REDIRECTS {
                        bail!(
                            "{}",
                            crate::i18n::ui(
                                "Çok fazla HTTP yönlendirmesi",
                                "Too many HTTP redirects",
                            )
                        );
                    }
                    redirects += 1;
                    current = redirected_url(&current, headers.location.as_deref())?;
                    asked.refuse_page = !is_html_name(output);
                    continue;
                }
                // The parts of a much older release are of no use beside the whole file.
                cleanup_legacy_segments(output);
                return finalize_http(
                    request,
                    published_digest(&headers, remote),
                    network,
                    &final_name(
                        request,
                        output,
                        answer_name(request, remote, Some(&headers), &current),
                    ),
                    &part,
                    &state_path,
                    offset.saturating_add(written),
                    control,
                    progress,
                );
            }
            Err(
                failure @ (AttemptFailure::RangeRejected
                | AttemptFailure::RangeIgnored
                | AttemptFailure::ResourceChanged),
            ) if offset > 0 => {
                return Err(preserved_partial_after(&failure, crate::i18n::ui(
                    "Sürdürme yanıtı kaynak kimliğini kanıtlamadı; kısmi dosya kullanılamaz, sonraki deneme indirmeyi baştan başlatır",
                    "The resume response did not prove the source identity; the partial file cannot be reused and the next attempt restarts the download from the beginning",
                )))
            }
            Err(AttemptFailure::RetryableStatus {
                status,
                retry_after,
            }) if retries + 1 < MAX_RANGE_ATTEMPTS
                && retry_after.unwrap_or_default() <= LONGEST_WAIT_IN_PLACE =>
            {
                let delay = retry_after.unwrap_or_else(|| range_retry_delay(retries));
                progress(TransferProgress {
                    ranges: None,
                    resumable: None,
                    processing: false,
                    downloaded: offset,
                    total: expected_total(expected, &ResponseHeaders::default(), remote),
                    speed: 0,
                    eta: None,
                    phase_name: "retrying with one connection",
                    phase: crate::i18n::ui_format!("HTTP {status}; {0} sn sonra tek bağlantıyla yeniden denenecek", "HTTP {status}; retrying single connection in {0} s", delay.as_secs(), status = status),
                });
                wait_for_retry(control, delay)?;
                retries += 1;
            }
            Err(AttemptFailure::RetryableStatus {
                status,
                retry_after,
            }) => return Err(retryable_status_error(status, retry_after)),
            Err(AttemptFailure::RetryableTransport(_)) if retries + 1 < MAX_RANGE_ATTEMPTS => {
                let delay = range_retry_delay(retries);
                progress(TransferProgress {
                    ranges: None,
                    resumable: None,
                    processing: false,
                    downloaded: offset,
                    total: expected_total(expected, &ResponseHeaders::default(), remote),
                    speed: 0,
                    eta: None,
                    phase_name: "retrying with one connection",
                    phase: crate::i18n::ui_format!("Geçici ağ hatası; {0} sn sonra tek bağlantıyla yeniden denenecek", "Transient network error; retrying single connection in {0} s", delay.as_secs()),
                });
                wait_for_retry(control, delay)?;
                retries += 1;
            }
            Err(AttemptFailure::Interrupted) => bail!(
                "{}",
                crate::i18n::ui("İndirme durduruldu", "Download stopped")
            ),
            // Nothing is written between two requests of this loop, so one request for the
            // original address is all the progress rule allows.
            Err(AttemptFailure::Other(error))
                if !refollowed && current != original && lost_to_expiry(&error) =>
            {
                refollowed = true;
                match refollow(request, &original, &current, &asked, control, network) {
                    Some(fresh) => current = fresh,
                    None if control.stop_requested() => bail!(
                        "{}",
                        crate::i18n::ui("İndirme durduruldu", "Download stopped")
                    ),
                    None => return Err(error),
                }
            }
            Err(AttemptFailure::RetryableTransport(error)) | Err(AttemptFailure::Other(error)) => {
                return Err(error)
            }
            Err(
                AttemptFailure::RangeRejected
                | AttemptFailure::RangeIgnored
                | AttemptFailure::ResourceChanged,
            ) => {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Sunucu geçersiz veya değişmiş bir yanıt gönderdi",
                        "The server sent an invalid or changed response",
                    )
                )
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn http_to_file(
    request: &AddRequest,
    url: &Url,
    original_origin: &(String, String, u16),
    path: &Path,
    state: &Path,
    offset: u64,
    expected: ExpectedResponse,
    remote: &RemoteInfo,
    control: &TransferControl,
    network: &NetworkGovernor,
    divisor: u64,
    // Told the state that describes a full answer's bytes before the first one is written.
    settled: &dyn Fn(&ResumeState),
    progress: &mut dyn FnMut(TransferProgress),
) -> std::result::Result<(ResponseHeaders, u64), AttemptFailure> {
    let mut easy = network
        .easy_for_url(url, control)
        .map_err(AttemptFailure::Other)?;
    configure_easy(&mut easy, url)?;
    easy.follow_location(false).map_err(anyhow::Error::from)?;
    if let ExpectedResponse::Range { start, end, .. } = expected {
        let range = end
            .map(|last| format!("{start}-{last}"))
            .unwrap_or_else(|| format!("{start}-"));
        easy.range(&range).map_err(anyhow::Error::from)?;
    }
    let headers_list = build_headers(
        request,
        url,
        original_origin,
        match expected {
            ExpectedResponse::Range { .. } => range_validator(remote),
            _ => None,
        },
    )?;
    easy.http_headers(headers_list)
        .map_err(anyhow::Error::from)?;

    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(path)
        .with_context(|| {
            crate::i18n::ui_format!(
                "Geçici dosya açılamadı: {0}",
                "The temporary file could not be opened: {0}",
                path.display()
            )
        })
        .map_err(AttemptFailure::Other)?;
    let replaces = offset == 0
        && file
            .metadata()
            .map_err(|e| AttemptFailure::Other(e.into()))?
            .len()
            > 0;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| AttemptFailure::Other(e.into()))?;
    let mut sink = SequentialSink::new(
        file,
        path,
        state,
        single_state(request, remote, offset),
        offset,
    )
    .map_err(AttemptFailure::Other)?;

    let response = Rc::new(RefCell::new(ResponseHeaders::default()));
    let callback_response = response.clone();
    let write_response = response.clone();
    let write_error = RefCell::new(None::<anyhow::Error>);
    let started = Instant::now();
    let mut last_report = Instant::now();
    let mut last_bytes = offset;
    let mut throttle_started = Instant::now();
    let mut throttle_cost = 0u64;

    // Writes bytes of the body to the part file; `false` when that failed.
    let mut write_data = |data: &[u8]| {
        let written = (|| -> Result<()> {
            if sink.written == 0 {
                if let Some(total) = expected_total(expected, &write_response.borrow(), remote) {
                    require_room(path, total, offset)?;
                }
                if matches!(expected, ExpectedResponse::Full) {
                    // The state has to describe the bytes before the first one is written.
                    let adopted = adopt_full_response(remote, &write_response.borrow());
                    let state = single_state(request, &adopted, 0);
                    if replaces {
                        sink.replace(state.clone()).context(unwritable_file())?;
                    } else if adopted.etag != remote.etag
                        || adopted.last_modified != remote.last_modified
                        || adopted.total != remote.total
                    {
                        sink.adopt(state.clone()).context(unwritable_file())?;
                    }
                    settled(&state);
                }
            }
            sink.write(data).context(unwritable_file())
        })();
        if let Err(error) = written {
            *write_error.borrow_mut() = Some(error);
            return false;
        }
        throttle(
            control,
            divisor,
            &mut throttle_started,
            &mut throttle_cost,
            data.len() as u64,
        );
        let now = Instant::now();
        if now.duration_since(last_report) >= Duration::from_millis(200) {
            let elapsed = now.duration_since(last_report).as_secs_f64().max(0.001);
            let current = offset.saturating_add(sink.written);
            let speed = ((current.saturating_sub(last_bytes)) as f64 / elapsed) as u64;
            let total = expected_total(expected, &write_response.borrow(), remote);
            progress(TransferProgress {
                ranges: None,
                resumable: None,
                processing: false,
                downloaded: current,
                total,
                speed,
                eta: eta(total, current, speed),
                phase_name: "downloading",
                phase: crate::i18n::ui("İndiriliyor", "Downloading").into(),
            });
            last_report = now;
            last_bytes = current;
        }
        true
    };
    let mut gate = PageGate::default();

    easy.progress(true).map_err(anyhow::Error::from)?;
    let perform_result = {
        let mut transfer = easy.transfer();
        transfer
            .header_function(move |line| {
                parse_header_line(&mut callback_response.borrow_mut(), line);
                true
            })
            .map_err(anyhow::Error::from)?;
        transfer
            .write_function(|received| {
                if control.stop_requested() {
                    return Ok(0);
                }
                if !response_allows_remote_body(&write_response.borrow(), expected, remote)
                    || page_refused(&write_response.borrow(), remote)
                {
                    return Ok(0);
                }
                // Only a body from its first byte can be looked at.
                let taken = gate.take(received, || {
                    offset == 0 && page_named_as_file(request, &write_response.borrow(), remote)
                });
                match taken {
                    Taken::Held => Ok(received.len()),
                    Taken::Page => Ok(0),
                    Taken::Free(data) => Ok(if write_data(&data) { received.len() } else { 0 }),
                }
            })
            .map_err(anyhow::Error::from)?;
        transfer
            .progress_function(|_, _, _, _| !control.stop_requested())
            .map_err(anyhow::Error::from)?;
        transfer.perform()
    };
    if perform_result.is_ok() {
        if let Some(rest) = gate.finish() {
            write_data(&rest);
        }
    }

    let headers = response.borrow().clone();
    let repr_digest = published_digest(&headers, remote);
    let name = answer_name(request, remote, Some(&headers), url);
    if control.stop_requested() {
        // The stop can come when the last byte is in: the speed limit is applied after a write.
        let whole = sink.written > 0
            && response_allows_remote_body(&headers, expected, remote)
            && match expected_total(expected, &headers, remote) {
                Some(total) => offset + sink.written == total,
                None => perform_result.is_ok() && !close_delimited(&headers),
            };
        if whole {
            sink.record_complete(repr_digest, name, Record::Required)
        } else {
            sink.checkpoint(Record::Required)
        }
        .map_err(|error| {
            AttemptFailure::Other(error.context(crate::i18n::ui(
                "Duraklatılan kısmi dosya diske yazılamadı",
                "The paused partial file could not be written to disk",
            )))
        })?;
        return Err(AttemptFailure::Interrupted);
    }
    if let Some(error) = write_error.borrow_mut().take() {
        return Err(AttemptFailure::Other(error));
    }
    if is_redirect(headers.status) {
        return Ok((headers, 0));
    }
    if matches!(headers.status, 429 | 503) {
        control.mark_throttled();
        return Err(AttemptFailure::RetryableStatus {
            status: headers.status,
            retry_after: headers.retry_after,
        });
    }
    if headers.status == 0 {
        return match perform_result {
            Err(error) => Err(AttemptFailure::RetryableTransport(
                governed_transport_error(
                    &easy,
                    error,
                    crate::i18n::ui(
                        "Ağ aktarımı tamamlanamadı",
                        "The network transfer did not complete",
                    ),
                ),
            )),
            Ok(()) => Err(AttemptFailure::RangeRejected),
        };
    }
    if page_refused(&headers, remote) || gate.page {
        return Err(AttemptFailure::Other(page_instead_of_file()));
    }
    let failed = match expected {
        ExpectedResponse::Full => !(200..300).contains(&headers.status),
        ExpectedResponse::Range { .. } => !concerns_range(headers.status),
    };
    if failed {
        return Err(AttemptFailure::Other(anyhow!(HttpStatusError {
            status: headers.status
        })));
    }
    if identity_changed(&headers, expected, remote) {
        return Err(AttemptFailure::ResourceChanged);
    }
    if !response_allows_body(&headers, expected) {
        return Err(range_refusal(&headers));
    }
    let written = sink.written;
    let current = offset.saturating_add(written);
    let total = expected_total(expected, &headers, remote);
    // A length that the response states is exact. A body that only the closing connection ends
    // can be cut short unnoticed, so it has to reach the length the probe reported.
    let (length, exact) = match total {
        Some(total) => (Some(total), true),
        None if close_delimited(&headers) => (remote.total, false),
        None => (None, true),
    };
    if let Err(error) = short_body_as_partial_file(perform_result, current, length) {
        let error = governed_transport_error(
            &easy,
            error,
            crate::i18n::ui(
                "Ağ aktarımı tamamlanamadı",
                "The network transfer did not complete",
            ),
        );
        if sink.written > 0 {
            sink.checkpoint(Record::Attempted).map_err(|sync_error| {
                AttemptFailure::Other(sync_error.context(crate::i18n::ui(
                    "Kısmi dosya diske yazılamadı",
                    "The partial file could not be written to disk",
                )))
            })?;
            return Err(AttemptFailure::Other(error.context(crate::i18n::ui(
                "Aktarım kesildi; kısmi dosya korundu",
                "The transfer was interrupted; the partial file was kept",
            ))));
        }
        return Err(AttemptFailure::RetryableTransport(error));
    }
    if let Some(length) = length.filter(|&length| exact && current > length) {
        return Err(AttemptFailure::Other(anyhow!(
            "{}",
            crate::i18n::ui_format!(
                "Aktarım eksik kaldı: {bytes}/{total} bayt",
                "Transfer incomplete: {bytes}/{total} bytes",
                bytes = current,
                total = length
            )
        )));
    }
    let replaced = if replaces && written == 0 {
        // The file is empty, so no byte has taken the place of the earlier ones.
        let adopted = adopt_full_response(remote, &headers);
        sink.replace(single_state(request, &adopted, 0))
    } else {
        Ok(())
    };
    replaced
        .and_then(|()| sink.record_complete(repr_digest, name, Record::Attempted))
        .map_err(|error| {
            AttemptFailure::Other(error.context(crate::i18n::ui(
                "Geçici dosya yazılamadı",
                "The temporary file could not be written",
            )))
        })?;
    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    let speed = (written as f64 / elapsed) as u64;
    progress(TransferProgress {
        ranges: None,
        resumable: None,
        processing: false,
        downloaded: current,
        total,
        speed,
        eta: eta(total, current, speed),
        phase_name: "downloading",
        phase: crate::i18n::ui("İndiriliyor", "Downloading").into(),
    });
    Ok((headers, written))
}

fn unwritable_file() -> &'static str {
    crate::i18n::ui(
        "Dosyaya yazılamadı; disk dolu veya erişim engellendi",
        "The file could not be written; the disk is full or access was denied",
    )
}

/// Fails when the rest of a file of `total` bytes does not fit on the disk. What `part` occupies
/// is not needed again: the first `kept` bytes of it are written, and a volume without sparse
/// files gives it all of its size at once.
fn require_room(part: &Path, total: u64, kept: u64) -> Result<()> {
    match total.saturating_sub(allocated_bytes(part).max(kept)) {
        0 => Ok(()),
        needed => crate::output::require_space(part, needed),
    }
}

/// The disk space that the file at `path` occupies; 0 when it is missing.
fn allocated_bytes(path: &Path) -> u64 {
    use windows_sys::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};
    let path = crate::winpath::wide_long(path);
    let mut high = 0u32;
    let low = unsafe { GetCompressedFileSizeW(path.as_ptr(), &mut high) };
    if low == INVALID_FILE_SIZE && std::io::Error::last_os_error().raw_os_error() != Some(0) {
        return 0;
    }
    (u64::from(high) << 32) | u64::from(low)
}

/// The disk space that the unfinished file of `output` occupies already.
pub(crate) fn allocated_part(output: &Path) -> u64 {
    allocated_bytes(&part_path(output))
}

/// The digest that the answer which delivered the file publishes, or else the probe's.
fn published_digest(headers: &ResponseHeaders, remote: &RemoteInfo) -> Option<String> {
    headers
        .repr_digest
        .as_deref()
        .and_then(digest::repr_sha256)
        .or_else(|| remote.repr_digest.clone())
}

fn short_body_as_partial_file(
    performed: std::result::Result<(), curl::Error>,
    received: u64,
    length: Option<u64>,
) -> std::result::Result<(), curl::Error> {
    performed.and_then(|()| match length {
        Some(length) if received < length => Err(curl::Error::new(curl_sys::CURLE_PARTIAL_FILE)),
        _ => Ok(()),
    })
}

#[derive(Debug, Clone, Copy)]
struct RangeWork {
    range: ByteRange,
    attempts: u8,
}

enum RangeCommand {
    /// A range for the worker, and the moment the scheduler handed it over, from which the wait
    /// for its first byte counts.
    Download(RangeWork, Instant),
    /// Close the connection kept for the next range, so that its slot is free.
    Release,
    Stop,
}

enum RangeEvent {
    Complete {
        worker: usize,
        work: RangeWork,
        result: std::result::Result<(), RangeFailure>,
    },
}

/// The rate at which `bytes` arrived in `elapsed`; `None` while no byte has arrived or no time
/// has passed, when there is nothing to compare.
fn bytes_per_second(bytes: u64, elapsed: Duration) -> Option<u64> {
    let seconds = elapsed.as_secs_f64();
    (bytes > 0 && seconds > 0.0).then(|| (bytes as f64 / seconds) as u64)
}

/// What an `Allowance` holds at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Standing {
    /// Bytes the worker has claimed from the front of the lease.
    claimed: u64,
    /// The size of the lease, which a cut shortens.
    size: u64,
}

impl Standing {
    fn pack(self) -> u64 {
        (self.claimed << 32) | self.size
    }

    fn unpack(word: u64) -> Self {
        Self {
            claimed: word >> 32,
            size: word & u64::from(u32::MAX),
        }
    }

    /// Bytes of the lease that the worker has not claimed.
    fn to_come(self) -> u64 {
        self.size - self.claimed
    }

    /// The bytes at the back of the lease that a cut hands to another worker: half of those not
    /// claimed.
    fn back(self) -> u64 {
        self.to_come() / 2
    }

    /// The size to cut the lease to so that its back half goes to another worker. `None` when
    /// that half would be smaller than `MIN_SEGMENT_SIZE`, the smallest piece the scheduler
    /// cuts from a range that no worker has taken (`range_can_split`): a request for less is
    /// worth its round trip only when the lease is slow (`Checkpoints::split`). The worker that
    /// keeps the front keeps at least as much.
    fn cut_size(self) -> Option<u64> {
        let back = self.back();
        (back >= MIN_SEGMENT_SIZE).then(|| self.size - back)
    }
}

/// The part of a lease that its worker may still write, in one word so that the worker
/// claiming bytes and the scheduler cutting the back off the lease are ordered by a single
/// compare-and-swap: a byte belongs to the worker or to the range cut off, never to both,
/// whichever comes first. A worker claims a chunk before it writes it, so the chunk in flight
/// counts as claimed, and it never writes beyond the size at the moment it claims. The high
/// half of the word is the bytes claimed, the low half the size; both count from the start of
/// the lease. Beside the word it holds how long the first byte of the lease took to come, from
/// which the scheduler tells how fast the lease runs once its bytes flow, how much of that wait
/// passed before the request that brought the byte was sent, and whether that request opened a
/// connection.
struct Allowance {
    word: AtomicU64,
    /// How long the worker waited for the first byte of the lease, in nanoseconds plus one; 0
    /// until that byte comes.
    first_byte: AtomicU64,
    /// How long after the worker was handed the lease the request that brought its first byte
    /// was sent, in nanoseconds.
    sent: AtomicU64,
    /// Whether the request for the lease opened a connection instead of reusing one.
    connected: AtomicBool,
}

impl Allowance {
    fn new() -> Self {
        Self {
            word: AtomicU64::new(0),
            first_byte: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            connected: AtomicBool::new(false),
        }
    }

    /// Starts a lease of `size` bytes for the worker, which is idle.
    fn open(&self, size: u64) {
        let size = u32::try_from(size).expect("a lease is shorter than 4 GiB");
        let standing = Standing {
            claimed: 0,
            size: u64::from(size),
        };
        self.first_byte.store(0, Ordering::Release);
        self.sent.store(0, Ordering::Release);
        self.connected.store(false, Ordering::Release);
        self.word.store(standing.pack(), Ordering::Release);
    }

    fn view(&self) -> Standing {
        Standing::unpack(self.word.load(Ordering::Acquire))
    }

    /// Notes that the first byte of the lease came `wait` after the worker was handed it. The
    /// worker calls it before it claims that byte, so a scheduler that sees the byte claimed
    /// sees the wait too.
    fn note_first_byte(&self, wait: Duration) {
        let nanos = u64::try_from(wait.as_nanos()).unwrap_or(u64::MAX - 1);
        self.first_byte.store(nanos + 1, Ordering::Release);
    }

    /// How long the worker waited for the first byte; `None` until it came.
    fn first_byte_wait(&self) -> Option<Duration> {
        match self.first_byte.load(Ordering::Acquire) {
            0 => None,
            stored => Some(Duration::from_nanos(stored - 1)),
        }
    }

    /// Notes that the request that brought the first byte of the lease was sent `after` the
    /// worker was handed the lease. The worker calls it before `note_first_byte`.
    fn note_request(&self, after: Duration) {
        let nanos = u64::try_from(after.as_nanos()).unwrap_or(u64::MAX);
        self.sent.store(nanos, Ordering::Release);
    }

    /// How long the request itself took to get the first byte, out of the `wait` since the
    /// lease was handed over. What passed before the request was sent (a worker that starts
    /// late, an expired address that is renewed) is not part of what another request waits for.
    fn answer_wait(&self, wait: Duration) -> Duration {
        wait.saturating_sub(Duration::from_nanos(self.sent.load(Ordering::Acquire)))
    }

    /// Notes that the request for the lease opened a connection.
    fn note_connection(&self) {
        self.connected.store(true, Ordering::Release);
    }

    fn opened_connection(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// Claims up to `wanted` bytes from the front of what is left and returns how many.
    fn take(&self, wanted: u64) -> u64 {
        let mut word = self.word.load(Ordering::Acquire);
        loop {
            let seen = Standing::unpack(word);
            let granted = wanted.min(seen.to_come());
            if granted == 0 {
                return 0;
            }
            let next = Standing {
                claimed: seen.claimed + granted,
                ..seen
            };
            match self.word.compare_exchange_weak(
                word,
                next.pack(),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return granted,
                Err(current) => word = current,
            }
        }
    }

    /// Cuts the lease to `size` if it still stands as `seen`. `false` when the worker has
    /// claimed more, or the lease was cut, since `seen` was read.
    fn cut(&self, seen: Standing, size: u64) -> bool {
        debug_assert!(seen.claimed <= size && size < seen.size);
        let cut = Standing { size, ..seen };
        self.word
            .compare_exchange(seen.pack(), cut.pack(), Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// How a worker received the last range of at least `MIN_SEGMENT_SIZE` it finished: how long
/// its request took to get the first byte, and the bytes per second from that byte on. A
/// shorter range can arrive in one burst, which shows a rate that no lasting transfer has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Delivery {
    wait: Duration,
    rate: u64,
}

impl Delivery {
    /// Whether a worker that received its last range this way is expected to have the back half
    /// of `lease` before the worker of the lease has all it has left at `lease_rate` bytes per
    /// second: `wait + back / rate < to_come / lease_rate`, multiplied through by both rates and
    /// by a second in nanoseconds so that a rate of 0 needs no division: a worker at 0 never
    /// wins, and any other wins against a lease at 0.
    fn gets_the_back_half_sooner(self, lease: Standing, lease_rate: u64) -> bool {
        const NANOS: u128 = 1_000_000_000;
        let (rate, lease_rate) = (u128::from(self.rate), u128::from(lease_rate));
        // The right side is below 2^127, so a left side that saturates is never smaller.
        let late = self
            .wait
            .as_nanos()
            .saturating_mul(rate)
            .saturating_mul(lease_rate)
            .saturating_add(u128::from(lease.back()) * lease_rate * NANOS);
        late < u128::from(lease.to_come()) * rate * NANOS
    }
}

/// A range handed to a worker, of which the first `taken` bytes are accounted for: they are in
/// the resume state, in the cycle that is running, or waiting for the next one. `range` ends
/// where the worker's allowance does, so a lease that was cut covers only the part it keeps.
struct Lease {
    range: ByteRange,
    taken: u64,
    /// When the range was handed to the worker, from which the wait for its first byte counts.
    started: Instant,
    /// How many times this range has failed before, which the range cut off from it inherits.
    attempts: u8,
}

impl Lease {
    /// How long the bytes of the lease have been flowing at `now`: the time since the range was
    /// handed out, less the `wait` for its first byte.
    fn flowing(&self, wait: Duration, now: Instant) -> Duration {
        now.saturating_duration_since(self.started)
            .saturating_sub(wait)
    }

    /// The part of the range that is not accounted for.
    fn rest(&self) -> Option<ByteRange> {
        let rest = ByteRange {
            start: self.range.start + self.taken,
            end: self.range.end,
        };
        (rest.len() > 0).then_some(rest)
    }
}

/// What a running cycle makes durable: the record it writes, and the ranges that record adds to
/// the previous one.
struct Snapshot {
    completed: Vec<ByteRange>,
    fresh: Vec<ByteRange>,
}

/// What the workers have written to the part file and what the resume state records of it.
///
/// A worker publishes how many bytes of its lease it has written, after each write returns. A
/// cycle starts by reading those counts, then flushes the part file, and only then records the
/// ranges the counts describe; bytes written after the counts were read are not claimed. The
/// state therefore lists only bytes that were written and then flushed.
///
/// Flushed means that every handle that wrote a recorded byte has been flushed. Each worker
/// writes through its own handle and the ledger keeps all of them open until the transfer ends,
/// so a handle is never closed with a recorded byte unflushed, whether its lease finished,
/// dropped or is still running; the cycle flushes each of them before it writes the record. The
/// record does not rest on a flush through one handle covering what another handle wrote.
///
/// The cycle flushes first through one more handle that no worker uses, on a helper thread
/// (`Cycle`), and that flush only keeps the stalls short: a flush holds back every other write
/// on its handle until it returns, about 30 ms for 64 MiB on an SSD and longer on slower disks.
/// Where a flush writes back the dirty data of the whole file, as on NTFS, it drains almost
/// everything and the flushes of the worker handles that follow hold their workers back for
/// well under a millisecond. Where a flush covers only the data of its own handle, each worker
/// waits for the flush of its own data and the record stays correct.
///
/// A running lease can be cut (`split`). Its range then ends where its worker's allowance does,
/// so the record never lists a byte of the lease beyond the cut, and the range cut off is a new
/// lease for an idle worker, with nothing recorded.
struct Checkpoints {
    cycle: Cycle<Snapshot>,
    /// The record's identity; `completed` is filled in at each write.
    state: ResumeState,
    total: u64,
    /// Ranges made durable by a cycle, sorted and merged. The record lists all of them except
    /// those of an end cycle whose record could not be written; the previous record stays then.
    completed: Vec<ByteRange>,
    /// Ranges that are written but in no cycle yet: finished leases and the written part of
    /// leases that dropped.
    unrecorded: Vec<ByteRange>,
    leases: Vec<Option<Lease>>,
    written: Vec<Arc<AtomicU64>>,
    allowances: Vec<Arc<Allowance>>,
    /// How each worker received the last range of at least `MIN_SEGMENT_SIZE` it finished;
    /// `None` before the first.
    deliveries: Vec<Option<Delivery>>,
    /// When each worker finished its last range; `None` before the first.
    idle_since: Vec<Option<Instant>>,
    /// How long the first byte took to come for the latest range that opened a connection;
    /// `None` before the first.
    connection_wait: Option<Duration>,
    pace: Pace,
}

impl Checkpoints {
    fn new(
        flush: File,
        writers: Vec<Arc<File>>,
        state_path: &Path,
        state: ResumeState,
        completed: Vec<ByteRange>,
        total: u64,
    ) -> Self {
        let workers = writers.len();
        Self {
            cycle: Cycle::new(
                flush,
                writers,
                state_path,
                Some(crate::i18n::ui(
                    "Aralık diske yazılamadı",
                    "The range could not be written to disk",
                )),
            ),
            state,
            total,
            completed,
            unrecorded: Vec::new(),
            leases: (0..workers).map(|_| None).collect(),
            written: (0..workers).map(|_| Arc::new(AtomicU64::new(0))).collect(),
            allowances: (0..workers).map(|_| Arc::new(Allowance::new())).collect(),
            deliveries: vec![None; workers],
            idle_since: vec![None; workers],
            connection_wait: None,
            pace: Pace::new(),
        }
    }

    /// The counter that `worker` raises as it writes its lease.
    fn counter(&self, worker: usize) -> Arc<AtomicU64> {
        self.written[worker].clone()
    }

    /// The allowance that bounds what `worker` writes of its lease.
    fn allowance(&self, worker: usize) -> Arc<Allowance> {
        self.allowances[worker].clone()
    }

    /// The size of the next range for `worker`: what it fetches in `LEASE_SECONDS` at the rate of
    /// its last range, up to `share`, its part of the bytes that no worker has taken. It is never
    /// below `first`, the size for a worker whose rate is unknown.
    fn lease_size(&self, worker: usize, first: u64, share: u64) -> u64 {
        self.deliveries[worker].map_or(first, |delivery| {
            delivery
                .rate
                .saturating_mul(LEASE_SECONDS)
                .min(share)
                .clamp(first, MAX_LEASE_SIZE)
        })
    }

    /// Bytes that `worker` has written of its lease, or of its last one.
    fn delivered(&self, worker: usize) -> u64 {
        self.written[worker].load(Ordering::Acquire)
    }

    fn assign(&mut self, worker: usize, work: RangeWork, now: Instant) {
        // The worker is idle, so nothing writes its counter or claims from its allowance while
        // they are reset.
        self.written[worker].store(0, Ordering::Release);
        self.allowances[worker].open(work.range.len());
        self.leases[worker] = Some(Lease {
            range: work.range,
            taken: 0,
            started: now,
            attempts: work.attempts,
        });
    }

    /// Cuts the back half off a running lease for the `idle` worker that fetched its last range
    /// fastest, takes that worker out of `idle` and returns it with the range cut off. A lease
    /// is cut only when it has flowed for `MIN_RATE_SAMPLE` since its first byte, so that its
    /// rate is known, and the idle worker is expected to have the back half before the lease's
    /// own worker would reach the end of its range: the idle worker waits for its first byte as
    /// long as its request for its last range took and then fetches the half at the rate of
    /// that range, while the lease's worker fetches the whole remainder at the rate the lease
    /// has had since its first byte. An idle worker that finished its last range
    /// `RANGE_WORKER_IDLE_TIMEOUT` ago or earlier has closed its socket and has to open a
    /// connection for the half, so it waits at least as long as the request of the latest range
    /// that opened one took. A half smaller than `MIN_SEGMENT_SIZE` is cut only when the idle
    /// worker is expected to have it `LEAST_TAIL_GAIN` sooner, so that a slow connection does not
    /// hold up the end of the download. Of the leases that qualify, the one with the most bytes
    /// still to come is cut; none is when none qualifies, or no idle worker has finished a range
    /// of `MIN_SEGMENT_SIZE` yet, and `idle` is left as it is. The lease
    /// keeps the front: its worker writes no byte beyond the cut, however many are already in
    /// flight, and the cut is never before the last byte it has claimed.
    fn split(&mut self, idle: &mut Vec<usize>, now: Instant) -> Option<(usize, RangeWork)> {
        let (thief, delivery) = idle
            .iter()
            .filter_map(|&worker| Some((worker, self.deliveries[worker]?)))
            .max_by_key(|&(_, delivery)| delivery.rate)?;
        let closed = self.idle_since[thief]
            .is_some_and(|since| now.saturating_duration_since(since) >= RANGE_WORKER_IDLE_TIMEOUT);
        let delivery = match self.connection_wait {
            Some(setup) if closed => Delivery {
                wait: delivery.wait.max(setup),
                ..delivery
            },
            _ => delivery,
        };
        loop {
            let (worker, seen, size) = self
                .leases
                .iter()
                .enumerate()
                .filter_map(|(worker, lease)| {
                    let lease = lease.as_ref()?;
                    let seen = self.allowances[worker].view();
                    let (size, least_gain) = match seen.cut_size() {
                        Some(size) => (size, Duration::ZERO),
                        None if seen.back() >= MIN_TAIL_PIECE => {
                            (seen.size - seen.back(), LEAST_TAIL_GAIN)
                        }
                        None => return None,
                    };
                    let wait = self.allowances[worker].first_byte_wait()?;
                    let flowed = lease.flowing(wait, now);
                    if flowed < MIN_RATE_SAMPLE {
                        return None;
                    }
                    let rate = bytes_per_second(seen.claimed, flowed)?;
                    let delivery = Delivery {
                        wait: delivery.wait.saturating_add(least_gain),
                        ..delivery
                    };
                    delivery
                        .gets_the_back_half_sooner(seen, rate)
                        .then_some((worker, seen, size))
                })
                .max_by_key(|&(_, seen, _)| seen.to_come())?;
            if !self.allowances[worker].cut(seen, size) {
                // The worker claimed more in the meantime; look again.
                continue;
            }
            let lease = self.leases[worker].as_mut()?;
            let back = ByteRange {
                start: lease.range.start + size,
                end: lease.range.end,
            };
            lease.range.end = back.start;
            let work = RangeWork {
                range: back,
                attempts: lease.attempts,
            };
            idle.retain(|&candidate| candidate != thief);
            return Some((thief, work));
        }
    }

    fn downloaded(&self) -> u64 {
        let in_cycle = self.cycle.covers().map_or(0, |snapshot| {
            snapshot.fresh.iter().map(|range| range.len()).sum()
        });
        self.recorded_bytes() + in_cycle + self.waiting()
    }

    fn recorded_bytes(&self) -> u64 {
        self.completed.iter().map(|range| range.len()).sum()
    }

    /// Bytes written that no cycle covers yet: finished and dropped leases, and the untaken
    /// part of the others.
    fn waiting(&self) -> u64 {
        let finished = self.unrecorded.iter().map(|range| range.len()).sum::<u64>();
        let running = self
            .leases
            .iter()
            .zip(&self.written)
            .filter_map(|(lease, written)| {
                let lease = lease.as_ref()?;
                Some(written.load(Ordering::Acquire).saturating_sub(lease.taken))
            })
            .sum::<u64>();
        finished + running
    }

    /// The bytes downloaded and the ranges they are in, from one reading of each worker's
    /// count: what is recorded, in a cycle or waiting for one, and the front of each lease
    /// its worker has written.
    fn view(&self) -> (u64, Arc<[(u64, u64)]>) {
        let fresh: &[ByteRange] = self
            .cycle
            .covers()
            .map_or(&[], |snapshot| snapshot.fresh.as_slice());
        let mut ranges: Vec<ByteRange> = self
            .completed
            .iter()
            .chain(fresh)
            .chain(&self.unrecorded)
            .copied()
            .collect();
        let mut running = 0;
        for (lease, written) in self.leases.iter().zip(&self.written) {
            let Some(lease) = lease else { continue };
            let written = written.load(Ordering::Acquire).max(lease.taken);
            running += written - lease.taken;
            ranges.push(ByteRange {
                start: lease.range.start,
                end: lease.range.start + written,
            });
        }
        let length = |ranges: &[ByteRange]| ranges.iter().map(|range| range.len()).sum::<u64>();
        let downloaded = self.recorded_bytes() + length(fresh) + length(&self.unrecorded) + running;
        (downloaded, shown_ranges(ranges))
    }

    /// Whether a periodic cycle should start now.
    fn due(&mut self) -> bool {
        if self.cycle.busy() {
            return false;
        }
        let waiting = self.waiting();
        self.pace.due(waiting)
    }

    /// The lease of `worker` ended with every byte written.
    fn finish(&mut self, worker: usize, now: Instant) {
        let Some(lease) = self.leases[worker].take() else {
            return;
        };
        self.idle_since[worker] = Some(now);
        if let Some(wait) = self.allowances[worker].first_byte_wait() {
            let answer = self.allowances[worker].answer_wait(wait);
            if self.allowances[worker].opened_connection() {
                self.connection_wait = Some(answer);
            }
            let length = lease.range.len();
            if length >= MIN_SEGMENT_SIZE {
                if let Some(rate) = bytes_per_second(length, lease.flowing(wait, now)) {
                    self.deliveries[worker] = Some(Delivery { wait: answer, rate });
                }
            }
        }
        if let Some(rest) = lease.rest() {
            self.unrecorded.push(rest);
        }
    }

    /// The lease of `worker` ended early. What it wrote waits for the next cycle, and the range
    /// that is returned for another try starts where the lease stopped.
    fn abandon(&mut self, worker: usize) -> Option<ByteRange> {
        let lease = self.leases[worker].take()?;
        let written = self.written[worker]
            .load(Ordering::Acquire)
            .max(lease.taken);
        if written > lease.taken {
            self.unrecorded.push(ByteRange {
                start: lease.range.start + lease.taken,
                end: lease.range.start + written,
            });
        }
        let rest = ByteRange {
            start: lease.range.start + written,
            end: lease.range.end,
        };
        (rest.len() > 0).then_some(rest)
    }

    /// Reads how much every lease has written and takes it, with the ranges that wait, into a
    /// record for the next cycle. `None` when nothing is waiting.
    fn snapshot(&mut self) -> std::result::Result<Option<(ResumeState, Snapshot)>, AttemptFailure> {
        let mut fresh = self.unrecorded.clone();
        let mut counted = Vec::new();
        for (worker, lease) in self.leases.iter().enumerate() {
            let Some(lease) = lease else { continue };
            let written = self.written[worker].load(Ordering::Acquire);
            if written > lease.taken {
                fresh.push(ByteRange {
                    start: lease.range.start + lease.taken,
                    end: lease.range.start + written,
                });
                counted.push((worker, written));
            }
        }
        if fresh.is_empty() {
            self.pace.restart();
            return Ok(None);
        }
        self.cycle.note("counted");
        let mut all = self.completed.clone();
        all.extend(fresh.iter().copied());
        let completed = normalize_completed(&all, self.total)?;
        self.unrecorded.clear();
        for (worker, written) in counted {
            if let Some(lease) = &mut self.leases[worker] {
                lease.taken = written;
            }
        }
        self.pace.restart();
        let record = ResumeState {
            completed: completed.clone(),
            ..self.state.clone()
        };
        Ok(Some((record, Snapshot { completed, fresh })))
    }

    /// Starts a periodic cycle beside the transfer. It fails only when the ranges cannot be
    /// merged into a record.
    fn begin(&mut self) -> std::result::Result<(), AttemptFailure> {
        if let Some((record, snapshot)) = self.snapshot()? {
            if let Some(ended) = self.cycle.start(record, snapshot) {
                let _ = self.absorb(ended);
            }
        }
        Ok(())
    }

    /// Takes in the outcome of a cycle. A failed one leaves the last record in place and its
    /// ranges wait for the next cycle.
    fn absorb(&mut self, (snapshot, result): (Snapshot, Result<()>)) -> Result<()> {
        match result {
            Ok(()) => {
                self.completed = snapshot.completed;
                Ok(())
            }
            Err(error) => {
                self.unrecorded.extend(snapshot.fresh);
                self.pace.fail();
                Err(error)
            }
        }
    }

    /// Takes in a periodic cycle that has ended; its failure does not end the transfer.
    fn poll(&mut self) {
        if let Some(ended) = self.cycle.poll() {
            let _ = self.absorb(ended);
        }
    }

    /// Waits for a periodic cycle in progress and takes it in.
    fn settle(&mut self) {
        if let Some(ended) = self.cycle.wait() {
            let _ = self.absorb(ended);
        }
    }

    /// Makes everything written so far durable, after any cycle in progress, and records it as
    /// `record` says. Fails when the flush fails, when the ranges cannot be merged into a
    /// record, or when a required record cannot be written. No worker may be writing.
    fn checkpoint(&mut self, record: Record) -> std::result::Result<(), AttemptFailure> {
        self.settle();
        let Some((state, snapshot)) = self.snapshot()? else {
            return Ok(());
        };
        let result = self.cycle.run(&state, record).map(|_| ());
        self.absorb((snapshot, result))
            .map_err(AttemptFailure::Other)
    }
}

/// `ranges` sorted and merged where they meet or overlap, as `[start, end)` pairs. Beyond
/// `SHOWN_RANGES` the narrowest gaps are closed, so the list stays short at the cost of showing
/// those few bytes as written.
fn shown_ranges(mut ranges: Vec<ByteRange>) -> Arc<[(u64, u64)]> {
    ranges.retain(|range| range.len() > 0);
    ranges.sort_by_key(|range| range.start);
    let mut merged: Vec<ByteRange> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    if merged.len() > SHOWN_RANGES {
        // Closing a gap leaves the others as wide as they were, so keeping the widest
        // `SHOWN_RANGES - 1` gaps is closing the narrowest ones.
        let mut gaps: Vec<usize> = (0..merged.len() - 1).collect();
        gaps.sort_by_key(|&index| std::cmp::Reverse(merged[index + 1].start - merged[index].end));
        let mut kept = vec![false; merged.len() - 1];
        for &index in &gaps[..SHOWN_RANGES - 1] {
            kept[index] = true;
        }
        let mut coarse: Vec<ByteRange> = Vec::with_capacity(SHOWN_RANGES);
        for (index, range) in merged.into_iter().enumerate() {
            match coarse.last_mut() {
                Some(last) if !kept[index - 1] => last.end = range.end,
                _ => coarse.push(range),
            }
        }
        merged = coarse;
    }
    merged
        .iter()
        .map(|range| (range.start, range.end))
        .collect()
}

/// Whether a download that has `held` connections to a server gives one up for another download
/// that has been waiting for one for `waited`. It does down to half of the `limit`, and to a
/// single connection when the other still waits after `STARVED_AFTER`, because then more than two
/// downloads share the server.
fn hands_a_connection_over(held: usize, limit: u8, waited: Duration) -> bool {
    held > usize::from(limit.max(1)).div_ceil(2) || (held > 1 && waited >= STARVED_AFTER)
}

/// Writes all of `data` at `offset` without relying on the file position.
fn write_all_at(file: &File, mut data: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        let written = file.seek_write(data, offset)?;
        if written == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        data = &data[written..];
        offset += written as u64;
    }
    Ok(())
}

/// Downloads the file in ranges. `None` when the source refuses the ranges, or answers them with
/// another file each time, before one of them is recorded: the file can then only be asked for
/// whole, and starting over discards nothing.
#[allow(clippy::too_many_arguments)]
fn download_segmented(
    request: &AddRequest,
    output: &Path,
    remote: &RemoteInfo,
    control: &TransferControl,
    network: &NetworkGovernor,
    count: u8,
    restart: bool,
    progress: &mut dyn FnMut(TransferProgress),
) -> std::result::Result<Option<TransferResult>, AttemptFailure> {
    // This is the connection allocation granted by the engine. Dynamic workers
    // never exceed it, even if this private entry point is reused later.
    let count = count.clamp(1, 16);
    let total = remote.total.ok_or_else(|| {
        AttemptFailure::Other(anyhow!(
            "{}",
            crate::i18n::ui("Dosya boyutu bilinmiyor", "The file size is unknown")
        ))
    })?;
    let part = part_path(output);
    let state_path = state_path(output);
    let mut state = prepare_dynamic_state(request, output, remote, total, count, restart)?;
    let completed = normalize_completed(&state.completed, total)?;
    state.completed = completed.clone();
    let repr_digest = state
        .repr_digest
        .take()
        .or_else(|| remote.repr_digest.clone());
    let name = state
        .name
        .take()
        .or_else(|| answer_name(request, remote, None, &remote.url));
    state.repr_digest.clone_from(&repr_digest);
    state.name.clone_from(&name);
    state.finishable = true;

    let final_output = final_name(request, output, name);
    let mut pending = missing_ranges(total, &completed);
    let baseline = completed.iter().map(|range| range.len()).sum::<u64>();
    require_room(&part, total, baseline).map_err(AttemptFailure::Other)?;
    let mut takeover = None;
    if !completed.is_empty() {
        write_state(&state_path, &state).map_err(AttemptFailure::Other)?;
    } else if restart && fs::metadata(&part).is_ok_and(|part| part.len() > 0) {
        takeover = Some(Arc::new(Takeover {
            output: output.to_owned(),
            state: state.clone(),
            total,
            done: Mutex::new(false),
        }));
    } else {
        begin_part(output, &state, total).map_err(AttemptFailure::Other)?;
    }
    if baseline == total {
        return finalize_http(
            request,
            repr_digest,
            network,
            &final_output,
            &part,
            &state_path,
            total,
            control,
            &mut checks_of_whole(true, total, progress),
        )
        .map(Some)
        .map_err(AttemptFailure::Other);
    }

    let worker_count = usize::from(count.max(1));
    let lease_size = total
        .div_ceil(u64::from(count.max(1)))
        .clamp(MIN_SEGMENT_SIZE, MAX_SEGMENT_SIZE);
    // Every worker writes through its own handle, the checkpoints keep all of them to flush
    // them, and flush through one more.
    let open_part = || {
        OpenOptions::new()
            .write(true)
            .open(&part)
            .with_context(|| {
                crate::i18n::ui_format!(
                    "Geçici dosya açılamadı: {0}",
                    "The temporary file could not be opened: {0}",
                    part.display()
                )
            })
            .map_err(AttemptFailure::Other)
    };
    let flush_file = open_part()?;
    let worker_files = (0..worker_count)
        .map(|_| open_part().map(Arc::new))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut ledger = Checkpoints::new(
        flush_file,
        worker_files.clone(),
        &state_path,
        state,
        completed,
        total,
    );
    let (event_tx, event_rx) = mpsc::sync_channel::<RangeEvent>(worker_count * 2);
    // Raised when the scheduler gives up, so workers stop their current range at once
    // instead of finishing it for nobody.
    let abort = Arc::new(AtomicBool::new(false));
    // Ranges handed to workers and not yet reported complete; the speed limit is split
    // among them rather than among the planned connections.
    let busy = Arc::new(AtomicUsize::new(0));
    let queued = Arc::new(AtomicUsize::new(0));
    let mut senders = Vec::with_capacity(worker_count);
    let mut handles = Vec::with_capacity(worker_count);
    let writes = Writes::current();
    #[cfg(test)]
    let start_delay = TEST_START_DELAY.with(std::cell::Cell::get);
    let target = Arc::new(Target::new(
        renewal_address(request)
            .ok()
            .filter(|original| *original != remote.url),
        remote.url.clone(),
    ));
    for (worker, file) in worker_files.into_iter().enumerate() {
        let (command_tx, command_rx) = mpsc::sync_channel::<RangeCommand>(1);
        senders.push(command_tx);
        let events = event_tx.clone();
        let request = request.clone();
        let remote = remote.clone();
        let written = ledger.counter(worker);
        let allowance = ledger.allowance(worker);
        let control = control.clone();
        let abort = abort.clone();
        let busy = busy.clone();
        let queued = queued.clone();
        let writes = writes.clone();
        let target = target.clone();
        let takeover = takeover.clone();
        let network = NetworkGovernor::clone(network);
        handles.push(thread::spawn(move || {
            let mut downloader = DynamicRangeWorker {
                easy: None,
                easy_generation: 0,
                network,
                request: &request,
                remote: &remote,
                target: &target,
                takeover: takeover.as_deref(),
                file: &file,
                written: &written,
                allowance: &allowance,
                control: &control,
                abort: &abort,
                busy: &busy,
                queued: &queued,
                writes: &writes,
            };
            loop {
                let command = match command_rx.recv_timeout(RANGE_WORKER_IDLE_TIMEOUT) {
                    Ok(command) => command,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        // A scheduler can leave a completed worker idle while another
                        // worker waits for its first socket. Release this worker's
                        // pooled socket, but retain the handle for consecutive ranges.
                        drop(downloader.easy.take());
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                let (work, handed) = match command {
                    RangeCommand::Download(work, handed) => (work, handed),
                    RangeCommand::Release => {
                        drop(downloader.easy.take());
                        continue;
                    }
                    RangeCommand::Stop => break,
                };
                #[cfg(test)]
                thread::sleep(start_delay);
                let result = downloader.download(work.range, handed);
                if events
                    .send(RangeEvent::Complete {
                        worker,
                        work,
                        result,
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }
    drop(event_tx);

    let started = Instant::now();
    let mut idle = (0..worker_count).rev().collect::<Vec<_>>();
    let mut active = 0usize;
    let mut effective_workers = worker_count;
    // What `effective_workers` can grow back to: fewer than were granted once the server has
    // refused connections beyond a number.
    let mut most_workers = worker_count;
    let mut retry_not_before = Instant::now();
    // The status of the latest answer that asked to wait.
    let mut postponed_by = 0u32;
    // Failures of the server in a row without a byte in between, and the bytes that were in at
    // the last.
    let mut server_failures = 0u8;
    let mut downloaded_at_failure = baseline;
    let mut last_split: Option<Instant> = None;
    let mut successful_since_failure = 0usize;
    // Since when another download has been waiting for a connection to the server.
    let mut contended_since: Option<Instant> = None;
    // When a connection was last handed over to another download, and when to ask for one more.
    let mut handed_over: Option<Instant> = None;
    let mut regain_at: Option<Instant> = None;
    let mut last_time = Instant::now();
    let mut last_downloaded = baseline;
    // The ranges of the last report, which a retry notice shows again.
    let mut last_ranges: Option<Arc<[(u64, u64)]>> = None;
    let outcome = 'scheduler: loop {
        if control.stop_requested() {
            break Err(AttemptFailure::Interrupted);
        }

        let now = Instant::now();
        // A worker of this download that waits for a slot counts in the governor like any other,
        // so while one does, nothing shows whether another download waits too.
        let alone = queued.load(Ordering::Acquire) == 0;
        let contended = alone
            && crate::network::canonical_host(&target.current().0)
                .is_ok_and(|host| network.host_has_waiters(&host));
        contended_since = contended.then(|| contended_since.unwrap_or(now));
        if alone && !contended && regain_at.is_some_and(|at| now >= at) {
            effective_workers = (effective_workers + 1).min(most_workers);
            regain_at = (effective_workers < most_workers).then(|| now + CONNECTION_STEP);
        }
        while active < effective_workers && !idle.is_empty() {
            if now < retry_not_before {
                break;
            }
            let split_recently = last_split
                .map(|last| last.elapsed() < MIN_SPLIT_INTERVAL)
                .unwrap_or(false);
            let (worker, work) = if pending.is_empty() {
                // No range is left to hand out, so the fastest idle worker takes the back of a
                // running lease that it is expected to finish sooner than that lease's worker.
                if split_recently {
                    break;
                }
                let Some(taken) = ledger.split(&mut idle, now) else {
                    break;
                };
                last_split = Some(Instant::now());
                taken
            } else {
                let worker = *idle.last().expect("idle worker disappeared");
                let left = pending.iter().map(|work| work.range.len()).sum::<u64>();
                let share = left / (2 * worker_count as u64);
                let size = ledger.lease_size(worker, lease_size, share);
                let needs_split = pending
                    .iter()
                    .map(|work| work.range.len())
                    .max()
                    .is_some_and(|length| range_can_split(length, size));
                // The connections are opened one after another, so that a server which limits
                // them shows it before all of them have asked. A worker that has finished a
                // range has its connection.
                if needs_split && split_recently && ledger.idle_since[worker].is_none() {
                    break;
                }
                let work = take_largest_range(&mut pending, size);
                if needs_split {
                    last_split = Some(Instant::now());
                }
                idle.pop();
                (worker, work)
            };
            ledger.assign(worker, work, now);
            busy.fetch_add(1, Ordering::AcqRel);
            if senders[worker]
                .send(RangeCommand::Download(work, now))
                .is_err()
            {
                break 'scheduler Err(AttemptFailure::Other(anyhow!(
                    "{}",
                    crate::i18n::ui(
                        "İndirme işçisi beklenmedik biçimde kapandı",
                        "A download worker closed unexpectedly",
                    )
                )));
            }
            active += 1;
        }

        if pending.is_empty() && active == 0 {
            break Ok(());
        }

        let now = Instant::now();
        let split_wait = last_split
            .map(|last| MIN_SPLIT_INTERVAL.saturating_sub(now.duration_since(last)))
            .unwrap_or(Duration::ZERO);
        let retry_wait = retry_not_before.saturating_duration_since(now);
        if active == 0 && retry_wait > LONGEST_WAIT_IN_PLACE {
            break Err(AttemptFailure::RetryableStatus {
                status: postponed_by,
                retry_after: Some(retry_wait),
            });
        }
        // With no range left to hand out, the next cut of a running lease is what an idle worker
        // waits for, and only the split interval can hold it back.
        let can_dispatch = active < effective_workers
            && !idle.is_empty()
            && (!pending.is_empty() || !split_wait.is_zero());
        let wait = if can_dispatch {
            // A live worker must not turn the split interval into a 200 ms
            // dispatch delay; wake as soon as the next eligible lease may start.
            split_wait.max(retry_wait).min(Duration::from_millis(200))
        } else {
            Duration::from_millis(200)
        };
        match event_rx.recv_timeout(wait) {
            Ok(RangeEvent::Complete {
                worker,
                work,
                result,
            }) => {
                let held = active;
                active = active.saturating_sub(1);
                busy.fetch_sub(1, Ordering::AcqRel);
                idle.push(worker);
                // A range that kept arriving until it broke is not one that cannot be fetched, so
                // its failures are not added up, however long the ranges are.
                let attempts = if ledger.delivered(worker) >= MIN_SEGMENT_SIZE {
                    1
                } else {
                    work.attempts + 1
                };
                // A server that is down or out of reach fails every range alike, and the next
                // range handed out is seldom the one that failed. Its failures count together, so
                // that the attempt does not go through all the ranges before it ends.
                let server_failed = match &result {
                    Err(RangeFailure::Attempt(AttemptFailure::RetryableStatus {
                        status, ..
                    })) => !matches!(status, 429 | 503),
                    // Connections often break together. That is one failure, and none while
                    // another connection holds.
                    Err(RangeFailure::Attempt(AttemptFailure::RetryableTransport(_))) => {
                        active == 0
                    }
                    _ => false,
                };
                let failures = if server_failed {
                    let downloaded = ledger.downloaded();
                    if downloaded > downloaded_at_failure {
                        downloaded_at_failure = downloaded;
                        server_failures = 0;
                    }
                    server_failures += 1;
                    attempts.max(server_failures)
                } else {
                    attempts
                };
                match result {
                    Ok(()) => {
                        let now = Instant::now();
                        ledger.finish(worker, now);
                        let waited = contended_since
                            .filter(|_| {
                                handed_over.is_none_or(|last| {
                                    now.saturating_duration_since(last) >= CONNECTION_STEP
                                })
                            })
                            .map(|since| now.saturating_duration_since(since));
                        if waited.is_some_and(|waited| {
                            hands_a_connection_over(held, network.per_host_limit(), waited)
                        }) {
                            effective_workers = effective_workers.min(held - 1);
                            handed_over = Some(now);
                            regain_at = Some(now + REGAIN_AFTER);
                            // The next range goes to a worker that still has its connection.
                            idle.pop();
                            idle.insert(0, worker);
                            let _ = senders[worker].send(RangeCommand::Release);
                        } else if regain_at.is_none() {
                            successful_since_failure += 1;
                            if effective_workers < most_workers
                                && successful_since_failure >= effective_workers.max(1) * 2
                            {
                                effective_workers += 1;
                                successful_since_failure = 0;
                            }
                        }
                    }
                    // The other ranges flow, so the address is good and the server refuses only
                    // this many connections. The range waits until one of them has ended; when
                    // none is left, the refusal is meant for the address.
                    Err(RangeFailure::Refused(_)) if active > 0 => {
                        pending.extend(ledger.abandon(worker).map(|range| RangeWork {
                            range,
                            attempts: work.attempts,
                        }));
                        most_workers = active;
                        effective_workers = effective_workers.min(most_workers);
                        regain_at = None;
                    }
                    Err(RangeFailure::NoConnection) => {
                        pending.extend(ledger.abandon(worker).map(|range| RangeWork {
                            range,
                            attempts: work.attempts,
                        }));
                        effective_workers = effective_workers.min(active.max(1));
                        regain_at = Some(Instant::now() + REGAIN_AFTER);
                    }
                    Err(RangeFailure::Attempt(AttemptFailure::RetryableStatus {
                        status,
                        retry_after,
                    })) if failures < MAX_RANGE_ATTEMPTS => {
                        let retry_after =
                            retry_after.unwrap_or_else(|| range_retry_delay(failures - 1));
                        let Some(not_before) = Instant::now().checked_add(retry_after) else {
                            break 'scheduler Err(AttemptFailure::Other(anyhow!(
                                "{}",
                                crate::i18n::ui(
                                    "Retry-After süresi desteklenen zaman aralığını aşıyor",
                                    "The Retry-After duration exceeds the supported time range",
                                )
                            )));
                        };
                        pending.extend(
                            ledger
                                .abandon(worker)
                                .map(|range| RangeWork { range, attempts }),
                        );
                        effective_workers = (effective_workers / 2).max(1);
                        regain_at = None;
                        successful_since_failure = 0;
                        postponed_by = status;
                        retry_not_before = retry_not_before.max(not_before);
                        progress(TransferProgress {
                            ranges: last_ranges.clone(),
                            resumable: Some(true),
                            processing: false,
                            downloaded: ledger.downloaded(),
                            total: Some(total),
                            speed: 0,
                            eta: None,
                            phase_name: "retrying with fewer connections",
                            phase: crate::i18n::ui_format!(
                                "HTTP {status}; {0} sn sonra {1} bağlantıyla yeniden denenecek",
                                "HTTP {status}; retrying in {0} s using {1} connections",
                                retry_after.as_secs(),
                                effective_workers,
                                status = status
                            ),
                        });
                    }
                    Err(RangeFailure::Attempt(AttemptFailure::RetryableTransport(_error)))
                        if failures < MAX_RANGE_ATTEMPTS =>
                    {
                        let retry_after = range_retry_delay(failures - 1);
                        let Some(not_before) = Instant::now().checked_add(retry_after) else {
                            break 'scheduler Err(AttemptFailure::Other(anyhow!(
                                "{}",
                                crate::i18n::ui(
                                    "Geri çekilme süresi desteklenen zaman aralığını aşıyor",
                                    "The retry backoff duration exceeds the supported time range",
                                )
                            )));
                        };
                        pending.extend(
                            ledger
                                .abandon(worker)
                                .map(|range| RangeWork { range, attempts }),
                        );
                        effective_workers = (effective_workers / 2).max(1);
                        regain_at = None;
                        successful_since_failure = 0;
                        retry_not_before = retry_not_before.max(not_before);
                        progress(TransferProgress {
                            ranges: last_ranges.clone(),
                            resumable: Some(true),
                            processing: false,
                            downloaded: ledger.downloaded(),
                            total: Some(total),
                            speed: 0,
                            eta: None,
                            phase_name: "retrying with fewer connections",
                            phase: crate::i18n::ui_format!(
                                "Geçici ağ hatası; {0} sn sonra {1} bağlantıyla yeniden denenecek",
                                "Transient network error; retrying in {0} s using {1} connections",
                                retry_after.as_secs(),
                                effective_workers
                            ),
                        });
                    }
                    Err(
                        RangeFailure::Attempt(AttemptFailure::RetryableTransport(error))
                        | RangeFailure::Refused(error),
                    ) => break 'scheduler Err(AttemptFailure::Other(error)),
                    Err(RangeFailure::Attempt(failure)) => break Err(failure),
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err(AttemptFailure::Other(anyhow!(
                    "{}",
                    crate::i18n::ui(
                        "Tüm indirme işçileri beklenmedik biçimde kapandı",
                        "All download workers closed unexpectedly",
                    )
                )))
            }
        }

        ledger.poll();
        if ledger.due() {
            if let Err(error) = ledger.begin() {
                break Err(error);
            }
        }

        let now = Instant::now();
        if now.duration_since(last_time) >= Duration::from_millis(200) {
            // The only place the ranges are built: once per report, every 200 ms, never per
            // write.
            let (downloaded, ranges) = ledger.view();
            let elapsed = now.duration_since(last_time).as_secs_f64().max(0.001);
            let speed = ((downloaded.saturating_sub(last_downloaded)) as f64 / elapsed) as u64;
            last_ranges = Some(ranges.clone());
            progress(TransferProgress {
                ranges: Some(ranges),
                resumable: Some(true),
                processing: false,
                downloaded: downloaded.min(total),
                total: Some(total),
                speed,
                eta: eta(Some(total), downloaded.min(total), speed),
                // Shown after the state: "Downloading - 8 connections".
                phase_name: "downloading",
                phase: if effective_workers == 1 {
                    crate::i18n::ui("1 bağlantı", "1 connection").to_string()
                } else {
                    crate::i18n::ui_format!("{0} bağlantı", "{0} connections", effective_workers)
                },
            });
            last_time = now;
            last_downloaded = downloaded;
        }
    };

    if outcome.is_err() {
        abort.store(true, Ordering::Release);
    }
    for sender in &senders {
        let _ = sender.try_send(RangeCommand::Stop);
    }
    drop(senders);
    // Nothing reads events any more: a worker blocked on a full channel with its final
    // result would otherwise never let the join below return.
    drop(event_rx);
    for handle in handles {
        if handle.join().is_err() && outcome.is_ok() {
            return Err(AttemptFailure::Other(anyhow!(
                "{}",
                crate::i18n::ui(
                    "İndirme iş parçacığı beklenmedik biçimde kapandı",
                    "The download thread closed unexpectedly",
                )
            )));
        }
    }
    // Every writer has stopped, so the counts are final. A pause, a stop or a failure keeps
    // what was written, and the record is what lets a resume use it; a source that rejected a
    // range, ignored ranges or changed is about to be discarded, and only what earlier
    // checkpoints recorded stands. The end of the download tries the record, so that a stop
    // before the file is published keeps what was received, and goes on without it: the record
    // is deleted when the file is published.
    let settled = match &outcome {
        Err(
            AttemptFailure::RangeRejected
            | AttemptFailure::RangeIgnored
            | AttemptFailure::ResourceChanged,
        ) => {
            ledger.settle();
            Ok(())
        }
        Ok(()) => ledger.checkpoint(Record::Attempted),
        Err(_) => ledger.checkpoint(Record::Required),
    };
    if let Err(failure) = outcome {
        let refused = match &failure {
            AttemptFailure::RangeRejected
            | AttemptFailure::RangeIgnored
            | AttemptFailure::ResourceChanged => true,
            AttemptFailure::Other(error) => {
                http_status(error).is_some_and(|status| (300..500).contains(&status))
            }
            _ => false,
        };
        return match (failure, settled) {
            (AttemptFailure::Interrupted, Err(error)) => Err(error),
            (_, Ok(())) if refused && ledger.completed.is_empty() => Ok(None),
            (failure, _) => Err(failure),
        };
    }
    settled?;

    if ledger.completed
        != vec![ByteRange {
            start: 0,
            end: total,
        }]
    {
        return Err(AttemptFailure::Other(anyhow!(
            "{}",
            crate::i18n::ui(
                "Kalıcı aralık haritasında boşluk kaldı",
                "Gaps remained in the permanent range map",
            )
        )));
    }
    // The workers have ended, so dropping the ledger closes every handle on the part file before
    // it is renamed.
    drop(ledger);
    progress(TransferProgress {
        ranges: Some(Arc::from([(0, total)])),
        resumable: Some(true),
        processing: false,
        downloaded: total,
        total: Some(total),
        speed: ((total.saturating_sub(baseline)) as f64
            / started.elapsed().as_secs_f64().max(0.001)) as u64,
        eta: Some(0),
        phase_name: "completing",
        phase: crate::i18n::ui("Tamamlanıyor", "Completing").into(),
    });
    cleanup_legacy_segments(output);
    finalize_http(
        request,
        repr_digest,
        network,
        &final_output,
        &part,
        &state_path,
        total,
        control,
        &mut checks_of_whole(true, total, progress),
    )
    .map(Some)
    .map_err(AttemptFailure::Other)
}

/// The address that the requests of a segmented download go to. When it was reached through the
/// redirects of another address (`renewal_address`), it can expire (a signed storage address,
/// for example); a worker whose request it refused like that (`lost_to_expiry`) asks `renew` for a
/// fresh one, which is what asking the original address again yields.
struct Target {
    /// The renewal address; `None` when the download goes to it directly.
    original: Option<Url>,
    state: Mutex<TargetState>,
    /// Signalled when a renewal ends.
    renewed: Condvar,
    /// One more than the newest generation from which a byte was written, 0 before any.
    delivered: AtomicU32,
}

struct TargetState {
    url: Url,
    /// How many times the target has been renewed.
    generation: u32,
    /// When renewing failed or was refused; the refusals that follow stand as they are.
    spent: Option<Instant>,
    /// A worker is asking the original address; the lock is not held meanwhile.
    renewing: bool,
}

impl Target {
    fn new(original: Option<Url>, url: Url) -> Self {
        Self {
            original,
            state: Mutex::new(TargetState {
                url,
                generation: 0,
                spent: None,
                renewing: false,
            }),
            renewed: Condvar::new(),
            delivered: AtomicU32::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TargetState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The address to request now and its generation. It never waits: a worker that is refused
    /// by an address that is being replaced gives its connection up in `renew`.
    fn current(&self) -> (Url, u32) {
        let state = self.lock();
        (state.url.clone(), state.generation)
    }

    /// Notes that a byte of generation `generation` has been written, which a request sent at
    /// `asked` brought. An address that answers a request sent after its renewal failed had not
    /// expired, the refusal was one of the moment (a limit on connections), so it can be renewed
    /// when it does expire.
    fn note_delivery(&self, generation: u32, asked: Instant) {
        self.delivered.fetch_max(generation + 1, Ordering::AcqRel);
        let mut state = self.lock();
        if state.generation == generation && state.spent.is_some_and(|spent| spent < asked) {
            state.spent = None;
        }
    }

    /// Whether the worker whose request to generation `failed` was refused should send it again.
    /// A newer generation is used as it is. Otherwise one worker at a time makes the next one
    /// with `follow`, without the lock, and the others wait for its result, giving up when
    /// `stopped` says so: the first generation is renewed on its first refusal, a later one only
    /// after a byte was written from it, so a source whose fresh addresses are refused at once
    /// ends the transfer with the refusal. A failed renewal is final unless the address delivers
    /// again (`note_delivery`). The caller holds no connection while it waits.
    fn renew(
        &self,
        failed: u32,
        stopped: impl Fn() -> bool,
        follow: impl FnOnce(&Url, &Url) -> Option<Url>,
    ) -> bool {
        let Some(original) = &self.original else {
            return false;
        };
        let mut state = self.lock();
        loop {
            if state.generation != failed {
                return true;
            }
            if state.spent.is_some() || stopped() {
                return false;
            }
            if !state.renewing {
                break;
            }
            state = self
                .renewed
                .wait_timeout(state, RENEWAL_POLL)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
        if failed > 0 && self.delivered.load(Ordering::Acquire) <= failed {
            state.spent = Some(Instant::now());
            return false;
        }
        state.renewing = true;
        let refused = state.url.clone();
        drop(state);
        let ending = RenewalEnd(self);
        let fresh = follow(original, &refused);
        let mut state = self.lock();
        match &fresh {
            Some(url) => {
                state.url = url.clone();
                state.generation += 1;
            }
            None => state.spent = Some(Instant::now()),
        }
        drop(state);
        drop(ending);
        fresh.is_some()
    }
}

/// Ends a renewal however it ends: the workers that wait for it are woken, and a renewal that
/// panicked counts as failed.
struct RenewalEnd<'a>(&'a Target);

impl Drop for RenewalEnd<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.renewing = false;
        if thread::panicking() {
            state.spent = Some(Instant::now());
        }
        drop(state);
        self.0.renewed.notify_all();
    }
}

/// A download that starts over beside the file that an earlier transfer left. That file and its
/// record stay until the first byte of the download comes, and give way to its own then.
struct Takeover {
    output: PathBuf,
    state: ResumeState,
    total: u64,
    done: Mutex<bool>,
}

impl Takeover {
    /// Puts the file and the record of the download in place, once; every worker calls it before
    /// it writes and waits while another one is at it.
    fn complete(&self) -> Result<()> {
        let mut done = self
            .done
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !*done {
            begin_part(&self.output, &self.state, self.total)?;
            *done = true;
        }
        Ok(())
    }
}

struct DynamicRangeWorker<'a> {
    easy: Option<GovernedEasy>,
    /// The generation of the target that `easy` was made for.
    easy_generation: u32,
    network: NetworkGovernor,
    request: &'a AddRequest,
    remote: &'a RemoteInfo,
    target: &'a Target,
    takeover: Option<&'a Takeover>,
    /// This worker's own write handle on the part file.
    file: &'a File,
    /// Bytes of the current lease written so far, read by the scheduler's checkpoints.
    written: &'a AtomicU64,
    /// How much of the current lease this worker may write; the scheduler can cut it short.
    allowance: &'a Allowance,
    control: &'a TransferControl,
    abort: &'a AtomicBool,
    busy: &'a AtomicUsize,
    /// How many of the busy workers wait for a connection slot.
    queued: &'a AtomicUsize,
    writes: &'a Writes,
}

/// Why a worker gave a range back.
#[derive(Debug)]
enum RangeFailure {
    Attempt(AttemptFailure),
    /// The address refused the request (`lost_to_expiry`) and could not be renewed. A server that
    /// limits the connections of a client answers those beyond its limit like that too.
    Refused(anyhow::Error),
    /// No connection slot came free while other workers of the download have theirs.
    NoConnection,
}

impl From<AttemptFailure> for RangeFailure {
    fn from(value: AttemptFailure) -> Self {
        Self::Attempt(value)
    }
}

impl DynamicRangeWorker<'_> {
    fn download(
        &mut self,
        range: ByteRange,
        handed: Instant,
    ) -> std::result::Result<(), RangeFailure> {
        loop {
            let (url, generation) = self.target.current();
            self.connect(&url, generation)?;
            let error = match self.request_range(range, &url, generation, handed) {
                Err(AttemptFailure::Other(error)) if lost_to_expiry(&error) => error,
                other => return other.map_err(RangeFailure::Attempt),
            };
            // The refused handle holds a connection slot that asking the original address may
            // need.
            self.easy = None;
            let (request, remote, control, network) =
                (self.request, self.remote, self.control, &self.network);
            let renewed = self.target.renew(
                generation,
                || control.stop_requested(),
                |original, failed| refollow(request, original, failed, remote, control, network),
            );
            if !renewed {
                return Err(if control.stop_requested() {
                    AttemptFailure::Interrupted.into()
                } else {
                    RangeFailure::Refused(error)
                });
            }
        }
    }

    /// Gets a handle for the target of `generation`, which holds a connection slot. A worker
    /// that has none waits for one, but not longer than `CONNECTION_WAIT` while another worker
    /// has one: that worker can then fetch the range this one holds.
    fn connect(&mut self, url: &Url, generation: u32) -> std::result::Result<(), RangeFailure> {
        if self.easy_generation != generation {
            self.easy = None;
            self.easy_generation = generation;
        }
        if self.easy.is_some() {
            return Ok(());
        }
        self.queued.fetch_add(1, Ordering::AcqRel);
        let connected = self.wait_for_connection(url);
        self.queued.fetch_sub(1, Ordering::AcqRel);
        self.easy = Some(connected?);
        Ok(())
    }

    fn wait_for_connection(&self, url: &Url) -> std::result::Result<GovernedEasy, RangeFailure> {
        let started = Instant::now();
        loop {
            if self.abort.load(Ordering::Acquire) {
                return Err(AttemptFailure::Interrupted.into());
            }
            let deadline = Instant::now() + CONNECTION_POLL;
            match self
                .network
                .easy_for_url_before(url, self.control, deadline)
            {
                Ok(easy) => return Ok(easy),
                Err(_) if self.control.stop_requested() => {
                    return Err(AttemptFailure::Interrupted.into());
                }
                Err(error) if Instant::now() < deadline => {
                    return Err(AttemptFailure::Other(error).into());
                }
                Err(_) => {}
            }
            let connected = self
                .busy
                .load(Ordering::Acquire)
                .saturating_sub(self.queued.load(Ordering::Acquire));
            if connected > 0 && started.elapsed() >= CONNECTION_WAIT {
                return Err(RangeFailure::NoConnection);
            }
        }
    }

    /// `handed` is when the scheduler handed the range to the worker, the moment the lease counts
    /// its wait for the first byte from. The time a worker takes to start is part of that wait:
    /// counted from the request, it would be taken for time in which the lease was flowing, and
    /// the lease would look slow. When the request was sent is noted apart
    /// (`Allowance::note_request`), because a worker that is expected to make a request of its
    /// own does not wait for the time before it.
    fn request_range(
        &mut self,
        range: ByteRange,
        url: &Url,
        generation: u32,
        handed: Instant,
    ) -> std::result::Result<(), AttemptFailure> {
        let abort = self.abort;
        if abort.load(Ordering::Acquire) {
            return Err(AttemptFailure::Interrupted);
        }
        let easy = self.easy.as_mut().expect("range worker handle missing");
        let request = self.request;
        let remote = self.remote;
        let (file, counter) = (self.file, self.written);
        let (allowance, writes) = (self.allowance, self.writes);
        let (control, target) = (self.control, self.target);
        let (busy, takeover) = (self.busy, self.takeover);
        // Do not reset a governed handle: libcurl reset clears its socket callbacks.
        // Reapplying request options preserves callback accounting and lets
        // immediately assigned ranges reuse the connection.
        configure_easy(easy, url)?;
        easy.range(&format!("{}-{}", range.start, range.end - 1))
            .map_err(anyhow::Error::from)?;
        easy.progress(true).map_err(anyhow::Error::from)?;
        easy.http_headers(build_headers(
            request,
            url,
            &remote.credential_origin,
            range_validator(remote),
        )?)
        .map_err(anyhow::Error::from)?;

        let asked = Instant::now();
        let sent = asked.saturating_duration_since(handed);
        let response = Rc::new(RefCell::new(ResponseHeaders::default()));
        let callback_response = response.clone();
        let write_response = response.clone();
        let io_error = Rc::new(RefCell::new(None::<anyhow::Error>));
        let write_error = io_error.clone();
        let mut written = 0u64;
        let mut throttle_started = Instant::now();
        let mut throttle_cost = 0u64;
        let expected = ExpectedResponse::Range {
            start: range.start,
            end: Some(range.end - 1),
            total: remote.total,
        };
        let perform_result = {
            let mut transfer = easy.transfer();
            transfer
                .header_function(move |line| {
                    parse_header_line(&mut callback_response.borrow_mut(), line);
                    true
                })
                .map_err(anyhow::Error::from)?;
            transfer
                .write_function(|data| {
                    if control.stop_requested() || abort.load(Ordering::Acquire) {
                        return Ok(0);
                    }
                    if !response_allows_remote_body(&write_response.borrow(), expected, remote)
                        || ranged_page_refused(request, &write_response.borrow(), remote)
                    {
                        return Ok(0);
                    }
                    let remaining = range.len().saturating_sub(written);
                    if data.len() as u64 > remaining {
                        return Ok(0);
                    }
                    if written == 0 {
                        allowance.note_request(sent);
                        allowance.note_first_byte(handed.elapsed());
                    }
                    // The bytes are claimed before they are written: a cut of the lease then
                    // leaves them to this worker, and what lies beyond the cut is not written.
                    let allowed = allowance.take(data.len() as u64) as usize;
                    if allowed > 0 {
                        let placed = match takeover.filter(|_| written == 0) {
                            Some(takeover) => takeover.complete(),
                            None => Ok(()),
                        };
                        let stored = placed.and_then(|()| {
                            let offset = range.start + written;
                            Ok(write_all_at(file, &data[..allowed], offset)?)
                        });
                        if let Err(error) = stored {
                            *write_error.borrow_mut() = Some(error);
                            return Ok(0);
                        }
                        writes.note(range.start + written, allowed as u64);
                        if written == 0 {
                            target.note_delivery(generation, asked);
                        }
                        written += allowed as u64;
                        counter.store(written, Ordering::Release);
                        throttle(
                            control,
                            busy.load(Ordering::Acquire) as u64,
                            &mut throttle_started,
                            &mut throttle_cost,
                            allowed as u64,
                        );
                    }
                    // Data beyond a cut stops the transfer, and that completes the lease.
                    Ok(if allowed < data.len() { 0 } else { allowed })
                })
                .map_err(anyhow::Error::from)?;
            transfer
                .progress_function(|_, _, _, _| {
                    // A lease that was cut and has everything up to the cut needs nothing more,
                    // however long the server stays silent.
                    let seen = allowance.view();
                    let spent = seen.size < range.len() && seen.to_come() == 0;
                    !control.stop_requested() && !abort.load(Ordering::Acquire) && !spent
                })
                .map_err(anyhow::Error::from)?;
            transfer.perform()
        };
        if easy.num_connects().is_ok_and(|connects| connects > 0) {
            allowance.note_connection();
        }

        let headers = response.borrow().clone();
        if control.stop_requested() || abort.load(Ordering::Acquire) {
            return Err(AttemptFailure::Interrupted);
        }
        if let Some(error) = io_error.borrow_mut().take() {
            return Err(AttemptFailure::Other(error.context(unwritable_file())));
        }
        if matches!(headers.status, 429 | 503) {
            control.mark_throttled();
            return Err(AttemptFailure::RetryableStatus {
                status: headers.status,
                retry_after: headers.retry_after,
            });
        }
        if headers.status == 408 || is_transient_server_error(headers.status) {
            return Err(AttemptFailure::RetryableStatus {
                status: headers.status,
                retry_after: None,
            });
        }
        if headers.status == 0 {
            return match perform_result {
                Err(error) => Err(AttemptFailure::RetryableTransport(
                    governed_transport_error(
                        easy,
                        error,
                        crate::i18n::ui(
                            "Ağ aktarımı tamamlanamadı",
                            "The network transfer did not complete",
                        ),
                    ),
                )),
                Ok(()) => Err(AttemptFailure::RangeRejected),
            };
        }
        if ranged_page_refused(request, &headers, remote) {
            return Err(AttemptFailure::Other(page_instead_of_file()));
        }
        if !concerns_range(headers.status) {
            return Err(AttemptFailure::Other(anyhow!(HttpStatusError {
                status: headers.status
            })));
        }
        if identity_changed(&headers, expected, remote) {
            return Err(AttemptFailure::ResourceChanged);
        }
        if !response_allows_body(&headers, expected) {
            return Err(range_refusal(&headers));
        }
        // The scheduler may have cut the lease short of the range that was requested. The write
        // callback ends the transfer when data arrives beyond a cut, and the progress callback
        // when none is left before it; either completes the lease once every byte up to the cut
        // is written.
        let size = allowance.view().size;
        if size < range.len() && written == size {
            return Ok(());
        }
        // A body whose length the answer does not state ends without an error wherever the
        // connection closes.
        short_body_as_partial_file(perform_result, written, Some(size)).map_err(|error| {
            AttemptFailure::RetryableTransport(governed_transport_error(
                easy,
                error,
                crate::i18n::ui(
                    "Ağ aktarımı tamamlanamadı",
                    "The network transfer did not complete",
                ),
            ))
        })
    }
}

/// The record that a download in ranges goes on from: that of an earlier transfer of the same
/// file, or a new one with nothing in it.
fn prepare_dynamic_state(
    request: &AddRequest,
    output: &Path,
    remote: &RemoteInfo,
    total: u64,
    connections: u8,
    restart: bool,
) -> std::result::Result<ResumeState, AttemptFailure> {
    let part = part_path(output);
    let state_path = state_path(output);
    let checksum = normalized_checksum(request.checksum.as_deref());
    let previous = read_state(&state_path).filter(|_| !restart);
    if let Some(state) = previous {
        if state.version == STATE_VERSION {
            if !state_matches(&state, remote, true, connections, checksum.as_deref()) {
                return Err(AttemptFailure::ResourceChanged);
            }
            if fs::metadata(&part).map(|value| value.len()).ok() != Some(total) {
                return Err(AttemptFailure::Other(preserved_partial(crate::i18n::ui(
                    "Aralık haritasının seyrek dosyası eksik veya kısa; sonraki deneme indirmeyi baştan başlatır",
                    "The range map's sparse file is missing or short; the next attempt restarts the download from the beginning",
                ))));
            }
            return Ok(ResumeState {
                url: source_url_digest(&remote.url),
                etag: remote.etag.clone(),
                last_modified: remote.last_modified.clone(),
                connections,
                checksum,
                ..state
            });
        }
        if state.version == 2 && legacy_state_matches(&state, remote) {
            return migrate_v2_state(output, remote, state, checksum, connections);
        }
        return Err(AttemptFailure::ResourceChanged);
    }
    if !restart && (part.exists() || legacy_segments_exist(output)) {
        if let Some(error) = unreadable_state(&state_path) {
            return Err(AttemptFailure::Other(error));
        }
        return Err(AttemptFailure::Other(preserved_partial(crate::i18n::ui(
            "Kaydı olmayan kısmi dosyaların kimliği kanıtlanamadı; sonraki deneme indirmeyi baştan başlatır",
            "The partial files have no state record, so their identity cannot be proven; the next attempt restarts the download from the beginning",
        ))));
    }
    Ok(ResumeState {
        version: STATE_VERSION,
        url: source_url_digest(&remote.url),
        etag: remote.etag.clone(),
        last_modified: remote.last_modified.clone(),
        total: Some(total),
        segmented: true,
        connections,
        checksum,
        ..ResumeState::default()
    })
}

/// Gives a download in ranges its record and its part file, `total` bytes long with none of them
/// written. What an earlier transfer left goes, the record first, so that none claims a byte that
/// is gone.
fn begin_part(output: &Path, state: &ResumeState, total: u64) -> Result<()> {
    let part = part_path(output);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&part)
        .with_context(|| {
            crate::i18n::ui_format!(
                "Geçici dosya oluşturulamadı: {0}",
                "The temporary file could not be created: {0}",
                part.display()
            )
        })?;
    write_state(&state_path(output), state)?;
    file.set_len(0)?;
    cleanup_legacy_segments(output);
    mark_sparse(&file);
    file.set_len(total).context(crate::i18n::ui(
        "Seyrek geçici dosya ayrılamadı",
        "The sparse temporary file could not be allocated",
    ))?;
    Ok(file.sync_all()?)
}

/// Marks a range file sparse before it is extended, so unwritten ranges occupy no disk
/// space and a write far into the file does not make NTFS zero-fill everything before it.
/// Volumes without sparse support (FAT32, exFAT) keep the plain allocation.
pub(crate) fn mark_sparse(file: &File) {
    set_sparse(file, true);
}

fn set_sparse(file: &File, sparse: bool) {
    use std::os::windows::io::AsRawHandle;
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    // The input is a `FILE_SET_SPARSE_BUFFER`, a single BOOLEAN.
    let wanted = u8::from(sparse);
    let mut returned = 0u32;
    unsafe {
        windows_sys::Win32::System::IO::DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::from_ref(&wanted).cast(),
            1,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        );
    }
}

fn migrate_v2_state(
    output: &Path,
    remote: &RemoteInfo,
    old: ResumeState,
    checksum: Option<String>,
    connections: u8,
) -> std::result::Result<ResumeState, AttemptFailure> {
    let total = remote.total.expect("segmented transfer has total");
    let part = part_path(output);
    let mut completed = Vec::new();
    if old.segmented {
        if fs::metadata(&part).map(|value| value.len()).ok() == Some(total) {
            completed.push(ByteRange {
                start: 0,
                end: total,
            });
        } else {
            let mut target = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .read(true)
                .open(&part)
                .map_err(|error| AttemptFailure::Other(error.into()))?;
            mark_sparse(&target);
            target
                .set_len(total)
                .map_err(|error| AttemptFailure::Other(error.into()))?;
            let mut buffer = vec![0u8; IO_BUFFER];
            for (index, (start, end)) in
                split_ranges(total, old.connections).into_iter().enumerate()
            {
                let source_path = segment_path(output, index);
                let length = fs::metadata(&source_path)
                    .map(|value| value.len())
                    .unwrap_or(0);
                let maximum = end - start + 1;
                if length > maximum {
                    return Err(AttemptFailure::Other(anyhow!(
                        "{}",
                        crate::i18n::ui(
                            "Eski parça sınırını aşıyor; eserler korundu",
                            "The legacy part exceeds its range; the files were kept",
                        )
                    )));
                }
                if length == 0 {
                    continue;
                }
                let mut source = File::open(&source_path)
                    .map_err(|error| AttemptFailure::Other(error.into()))?;
                target
                    .seek(SeekFrom::Start(start))
                    .map_err(|error| AttemptFailure::Other(error.into()))?;
                let mut remaining = length;
                while remaining > 0 {
                    let amount = source
                        .read(&mut buffer[..remaining.min(IO_BUFFER as u64) as usize])
                        .map_err(|error| AttemptFailure::Other(error.into()))?;
                    if amount == 0 {
                        return Err(AttemptFailure::Other(anyhow!(
                            "{}",
                            crate::i18n::ui(
                                "Eski parça beklenmedik biçimde kısa",
                                "The legacy part is unexpectedly short",
                            )
                        )));
                    }
                    target
                        .write_all(&buffer[..amount])
                        .map_err(|error| AttemptFailure::Other(error.into()))?;
                    remaining -= amount as u64;
                }
                completed.push(ByteRange {
                    start,
                    end: start + length,
                });
            }
            target
                .sync_all()
                .map_err(|error| AttemptFailure::Other(error.into()))?;
        }
    } else {
        let length = fs::metadata(&part).map(|value| value.len()).unwrap_or(0);
        if length > total {
            return Err(AttemptFailure::Other(anyhow!(
                "{}",
                crate::i18n::ui(
                    "Eski kısmi dosya beklenen boyutu aşıyor; eser korundu",
                    "The legacy partial file exceeds the expected size; the file was kept",
                )
            )));
        }
        if length > 0 {
            OpenOptions::new()
                .write(true)
                .open(&part)
                .and_then(|file| file.sync_all())
                .map_err(|error| AttemptFailure::Other(error.into()))?;
            completed.push(ByteRange {
                start: 0,
                end: length,
            });
        }
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&part)
            .and_then(|file| {
                mark_sparse(&file);
                file.set_len(total)?;
                file.sync_all()
            })
            .map_err(|error| AttemptFailure::Other(error.into()))?;
    }
    let state = ResumeState {
        version: STATE_VERSION,
        url: source_url_digest(&remote.url),
        etag: remote.etag.clone(),
        last_modified: remote.last_modified.clone(),
        total: Some(total),
        segmented: true,
        connections,
        checksum,
        completed: normalize_completed(&completed, total)?,
        ..ResumeState::default()
    };
    write_state(&state_path(output), &state).map_err(AttemptFailure::Other)?;
    cleanup_legacy_segments(output);
    Ok(state)
}

fn normalize_completed(
    ranges: &[ByteRange],
    total: u64,
) -> std::result::Result<Vec<ByteRange>, AttemptFailure> {
    let mut ranges = ranges.to_vec();
    ranges.sort_by_key(|range| (range.start, range.end));
    let mut normalized: Vec<ByteRange> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if range.start >= range.end || range.end > total {
            return Err(AttemptFailure::Other(anyhow!(
                "{}",
                crate::i18n::ui(
                    "Kalıcı aralık haritası geçersiz",
                    "The permanent range map is invalid",
                )
            )));
        }
        if let Some(previous) = normalized.last_mut() {
            if range.start < previous.end {
                return Err(AttemptFailure::Other(anyhow!(
                    "{}",
                    crate::i18n::ui(
                        "Kalıcı aralık haritasında çakışma var",
                        "The permanent range map has overlapping ranges",
                    )
                )));
            }
            if range.start == previous.end {
                previous.end = range.end;
                continue;
            }
        }
        normalized.push(range);
    }
    Ok(normalized)
}

fn missing_ranges(total: u64, completed: &[ByteRange]) -> Vec<RangeWork> {
    let mut missing = Vec::with_capacity(completed.len() + 1);
    let mut offset = 0;
    for range in completed {
        if offset < range.start {
            missing.push(RangeWork {
                range: ByteRange {
                    start: offset,
                    end: range.start,
                },
                attempts: 0,
            });
        }
        offset = range.end;
    }
    if offset < total {
        missing.push(RangeWork {
            range: ByteRange {
                start: offset,
                end: total,
            },
            attempts: 0,
        });
    }
    missing
}

fn range_can_split(length: u64, maximum: u64) -> bool {
    length > maximum && length - maximum >= MIN_SEGMENT_SIZE
}

fn take_largest_range(pending: &mut Vec<RangeWork>, maximum: u64) -> RangeWork {
    let index = pending
        .iter()
        .enumerate()
        .max_by_key(|(_, work)| work.range.len())
        .map(|(index, _)| index)
        .expect("pending range missing");
    if !range_can_split(pending[index].range.len(), maximum) {
        return pending.swap_remove(index);
    }
    let start = pending[index].range.start;
    pending[index].range.start += maximum;
    RangeWork {
        range: ByteRange {
            start,
            end: start + maximum,
        },
        attempts: pending[index].attempts,
    }
}

fn legacy_segments_exist(output: &Path) -> bool {
    (0..16).any(|index| segment_path(output, index).exists())
}

fn cleanup_legacy_segments(output: &Path) {
    for index in 0..16 {
        remove_if_exists(&segment_path(output, index));
    }
}

fn download_ftp(
    request: &AddRequest,
    output: &Path,
    url: Url,
    control: &TransferControl,
    network: &NetworkGovernor,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<TransferResult> {
    let remote = probe_ftp(request, url, control, network)?;
    match download_ftp_resuming(request, output, &remote, control, network, false, progress) {
        Err(error) if disproves_partial(&error) && !control.stop_requested() => {
            announce_restart(remote.total, unproven_source(), control, progress);
            download_ftp_resuming(request, output, &remote, control, network, true, progress)
        }
        other => other,
    }
}

/// Resumes a retained part only when the server's size and modification time match the
/// recorded state. Anything else (no `MDTM` or `SIZE`, a changed file, a server that refuses
/// `REST`) is an unproven partial that `download_ftp` replaces with a fresh download: with
/// `restart` the transfer starts from byte zero, and the partial goes when its first byte comes.
fn download_ftp_resuming(
    request: &AddRequest,
    output: &Path,
    remote: &RemoteInfo,
    control: &TransferControl,
    network: &NetworkGovernor,
    restart: bool,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<TransferResult> {
    let part = part_path(output);
    let state_path = state_path(output);
    let part_bytes = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    let (previous, offset) = if restart {
        (None, 0)
    } else {
        let previous = read_state(&state_path);
        let offset = previous
            .as_ref()
            .map_or(part_bytes, |state| resume_point(state, part_bytes));
        (previous, offset)
    };
    let may_resume = offset > 0
        && previous
            .as_ref()
            .map(|state| ftp_state_matches(state, remote))
            .unwrap_or(false)
        && remote.last_modified.is_some()
        && remote.total.is_some_and(|total| offset <= total);
    if !may_resume && offset > 0 {
        if let Some(error) = previous
            .is_none()
            .then(|| unreadable_state(&state_path))
            .flatten()
        {
            return Err(error);
        }
        return Err(preserved_partial(crate::i18n::ui(
            "FTP kısmi dosyasının kimliği kanıtlanamadı; dosya kullanılamaz, sonraki deneme indirmeyi baştan başlatır",
            "The FTP partial file's identity could not be proven; it cannot be reused and the next attempt restarts the download from the beginning",
        )));
    }
    if may_resume {
        settle_part(&part, offset)?;
    }
    if may_resume && remote.total == Some(offset) {
        return finalize_part(
            output,
            &part,
            &state_path,
            offset,
            control,
            request.checksum.as_deref(),
            progress,
        );
    }
    if let Some(total) = remote.total {
        require_room(&part, total, offset)?;
    }
    let record = ResumeState {
        version: STATE_VERSION,
        url: hex::encode(Sha256::digest(remote.url.as_str().as_bytes())),
        etag: None,
        last_modified: remote.last_modified.clone(),
        total: remote.total,
        segmented: false,
        connections: 1,
        checksum: normalized_checksum(request.checksum.as_deref()),
        synced: Some(offset),
        ..ResumeState::default()
    };
    let replaces = offset == 0 && part_bytes > 0;
    if !replaces {
        write_state(&state_path, &record)?;
    }

    let mut easy = network.ftp_easy(&remote.url, control)?;
    configure_easy(&mut easy, &remote.url)?;
    easy.http_headers(build_headers(
        request,
        &remote.url,
        &origin(&remote.url),
        None,
    )?)?;
    if offset > 0 {
        easy.resume_from(offset)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&part)
        .with_context(|| {
            crate::i18n::ui_format!(
                "Geçici dosya açılamadı: {0}",
                "The temporary file could not be opened: {0}",
                part.display()
            )
        })?;
    file.seek(SeekFrom::Start(offset))?;
    let mut sink = SequentialSink::new(file, &part, &state_path, record.clone(), offset)?;
    let mut last = Instant::now();
    let mut last_bytes = offset;
    let mut throttle_started = Instant::now();
    let mut throttle_cost = 0u64;
    let mut write_error = None::<anyhow::Error>;
    easy.progress(true)?;
    let result = {
        let mut transfer = easy.transfer();
        transfer.write_function(|data| {
            if control.stop_requested() {
                return Ok(0);
            }
            let replaced = if replaces && sink.written == 0 {
                sink.replace(record.clone())
            } else {
                Ok(())
            };
            if let Err(error) = replaced.and_then(|()| Ok(sink.write(data)?)) {
                write_error = Some(error.context(unwritable_file()));
                return Ok(0);
            }
            throttle(
                control,
                1,
                &mut throttle_started,
                &mut throttle_cost,
                data.len() as u64,
            );
            let now = Instant::now();
            if now.duration_since(last) >= Duration::from_millis(200) {
                let current = offset + sink.written;
                let elapsed = now.duration_since(last).as_secs_f64().max(0.001);
                let speed = ((current - last_bytes) as f64 / elapsed) as u64;
                progress(TransferProgress {
                    ranges: None,
                    resumable: None,
                    processing: false,
                    downloaded: current,
                    total: remote.total,
                    speed,
                    eta: eta(remote.total, current, speed),
                    phase_name: "downloading over ftp",
                    phase: crate::i18n::ui("FTP indiriliyor", "Downloading over FTP").into(),
                });
                last = now;
                last_bytes = current;
            }
            Ok(data.len())
        })?;
        transfer.progress_function(|_, _, _, _| !control.stop_requested())?;
        transfer.perform()
    };
    let bytes = offset + sink.written;
    if control.stop_requested() {
        // The stop can come when the last byte is in: the speed limit is applied after a write.
        if remote.total == Some(bytes) {
            sink.record_complete(None, None, Record::Required)
        } else {
            sink.checkpoint(Record::Required)
        }
        .context(crate::i18n::ui(
            "Duraklatılan FTP dosyası diske yazılamadı",
            "The paused FTP file could not be written to disk",
        ))?;
        bail!(
            "{}",
            crate::i18n::ui("İndirme durduruldu", "Download stopped",)
        );
    }
    if let Some(error) = write_error {
        return Err(error);
    }
    if let Err(error) = result {
        if offset > 0 && error.code() == curl_sys::CURLE_FTP_COULDNT_USE_REST {
            return Err(preserved_partial(crate::i18n::ui(
                "FTP sunucusu kaldığı yerden sürdürmeyi kabul etmedi; sonraki deneme indirmeyi baştan başlatır",
                "The FTP server refused to resume; the next attempt restarts the download from the beginning",
            )));
        }
        sink.checkpoint(Record::Attempted).context(crate::i18n::ui(
            "Kısmi dosya diske yazılamadı",
            "The partial file could not be written to disk",
        ))?;
        return Err(governed_transport_error(
            &easy,
            error,
            crate::i18n::ui(
                "FTP aktarımı tamamlanamadı",
                "The FTP transfer did not complete",
            ),
        ));
    }
    let whole = remote.total.is_none_or(|total| total == bytes);
    let replaced = if whole && replaces && sink.written == 0 {
        // The file is empty, so no byte has taken the place of the earlier ones.
        sink.replace(record)
    } else {
        Ok(())
    };
    replaced
        .and_then(|()| {
            if whole {
                sink.record_complete(None, None, Record::Attempted)
            } else {
                sink.checkpoint(Record::Attempted)
            }
        })
        .context(crate::i18n::ui(
            "Kısmi dosya diske yazılamadı",
            "The partial file could not be written to disk",
        ))?;
    if let Some(total) = remote.total {
        if !whole {
            bail!(
                "{}",
                crate::i18n::ui_format!(
                    "FTP aktarımı eksik kaldı: {bytes}/{total} bayt",
                    "FTP transfer incomplete: {bytes}/{total} bytes",
                    bytes = bytes,
                    total = total
                )
            );
        }
    }
    drop(sink);
    finalize_part(
        output,
        &part,
        &state_path,
        bytes,
        control,
        request.checksum.as_deref(),
        progress,
    )
}

/// Whether a failed `HEAD` got no answer from a server that was reached: an empty reply, a reset
/// connection, a request that could not be sent to the open connection, an HTTP/2 error before
/// the response (libcurl ignores one after the response headers of a `HEAD`), or a timeout
/// with nothing received (`hung`). A server that does not handle `HEAD` can do any of
/// these, and a ranged `GET` can still succeed. Through an HTTPS proxy, a `CONNECT` that the
/// proxy aborts is reported as a reset too, so the server may never have been reached; the `GET`
/// then fails at once in the same way. A failure to resolve a name, connect or secure the
/// connection, a timeout before the connection was made, and a stop are not this: the `GET`
/// would fail the same way and take as long again.
fn head_unanswered(error: &curl::Error, hung: bool) -> bool {
    error.is_got_nothing()
        || error.is_recv_error()
        || error.is_send_error()
        || error.is_http2_error()
        || error.is_http2_stream_error()
        || (error.is_operation_timedout() && hung)
}

/// Whether the connection to the server was made, and secured when the address is HTTPS.
/// libcurl notes these times when the step has finished, so a connect or a handshake that timed
/// out leaves none.
fn connection_made(easy: &GovernedEasy, url: &Url) -> bool {
    let time = if url.scheme() == "https" {
        easy.appconnect_time()
    } else {
        easy.connect_time()
    };
    time.is_ok_and(|time| !time.is_zero())
}

fn probe_timeout(head: bool) -> Duration {
    #[cfg(test)]
    if let Some((head_timeout, get_timeout)) = TEST_PROBE_TIMEOUTS.with(std::cell::Cell::get) {
        return if head { head_timeout } else { get_timeout };
    }
    if head {
        HEAD_TIMEOUT
    } else {
        PROBE_TIMEOUT
    }
}

/// Asks `url`, and the addresses its redirects lead to, for the metadata of the file. The headers
/// and cookies of the request belong to the origin of its own address, whichever address `url` is.
fn probe_http(
    request: &AddRequest,
    mut url: Url,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> Result<RemoteInfo> {
    let credential_origin = origin(&validate_source_url(&request.url)?);
    let mut use_get = false;
    let mut redirects = 0;
    loop {
        if control.stop_requested() {
            bail!(
                "{}",
                crate::i18n::ui("İndirme durduruldu", "Download stopped",)
            );
        }
        let mut easy = network.easy_for_url(&url, control)?;
        configure_easy(&mut easy, &url)?;
        easy.nobody(!use_get)?;
        if use_get {
            easy.range("0-0")?;
        }
        easy.progress(true)?;
        easy.timeout(probe_timeout(!use_get))?;
        easy.follow_location(false)?;
        easy.http_headers(build_headers(request, &url, &credential_origin, None)?)?;
        let response = Rc::new(RefCell::new(ResponseHeaders::default()));
        let callback = response.clone();
        let result = {
            let mut transfer = easy.transfer();
            transfer.header_function(move |line| {
                parse_header_line(&mut callback.borrow_mut(), line);
                true
            })?;
            // Metadata only: intentionally abort at the first body chunk even if Range is ignored.
            transfer.write_function(|_| Ok(0))?;
            transfer.progress_function(|_, _, _, _| !control.stop_requested())?;
            transfer.perform()
        };
        if control.stop_requested() {
            bail!(
                "{}",
                crate::i18n::ui("İndirme durduruldu", "Download stopped",)
            );
        }
        let headers = response.borrow().clone();
        if is_redirect(headers.status) {
            if redirects == MAX_REDIRECTS {
                bail!(
                    "{}",
                    crate::i18n::ui("Çok fazla HTTP yönlendirmesi", "Too many HTTP redirects",)
                );
            }
            url = redirected_url(&url, headers.location.as_deref())?;
            redirects += 1;
            continue;
        }
        // A server that has no answer to a `HEAD` can refuse it with any status, so only the `GET`
        // shows whether it has the file. A request for fewer requests is honoured at once.
        if !use_get && headers.status >= 300 && !matches!(headers.status, 429 | 503) {
            use_get = true;
            continue;
        }
        if let Err(error) = result {
            if !use_get {
                let hung = headers.status == 0 && connection_made(&easy, &url);
                if head_unanswered(&error, hung) {
                    use_get = true;
                    continue;
                }
            }
            if !(use_get && error.is_write_error() && headers.headers_complete) {
                return Err(governed_transport_error(
                    &easy,
                    error,
                    crate::i18n::ui(
                        "Sunucu bilgileri alınamadı",
                        "The server information could not be retrieved",
                    ),
                ));
            }
        }
        if matches!(headers.status, 429 | 503) {
            control.mark_throttled();
            return Err(retryable_status_error(headers.status, headers.retry_after));
        }
        if !(200..300).contains(&headers.status) {
            return Err(anyhow!(HttpStatusError {
                status: headers.status
            }));
        }
        let total = if headers.status == 206 {
            headers.content_range.and_then(|r| r.total)
        } else {
            headers.content_length
        };
        return Ok(RemoteInfo {
            url,
            credential_origin,
            total,
            etag: headers.etag,
            last_modified: headers.last_modified,
            retained: Retained::None,
            content_type: headers.content_type,
            attachment: headers.attachment,
            filename: headers.filename,
            refuse_page: redirects > 0,
            job_name: None,
            repr_digest: headers.repr_digest.as_deref().and_then(digest::repr_sha256),
            expired: None,
        });
    }
}

fn probe_ftp(
    request: &AddRequest,
    url: Url,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> Result<RemoteInfo> {
    let mut easy = network.ftp_easy(&url, control)?;
    configure_easy(&mut easy, &url)?;
    easy.nobody(true)?;
    easy.progress(true)?;
    easy.timeout(Duration::from_secs(45))?;
    let signal = control.clone();
    easy.progress_function(move |_, _, _, _| !signal.stop_requested())?;
    easy.fetch_filetime(true)?;
    easy.http_headers(build_headers(request, &url, &origin(&url), None)?)?;
    if let Err(error) = easy.perform() {
        return Err(governed_transport_error(
            &easy,
            error,
            crate::i18n::ui(
                "FTP sunucu bilgileri alınamadı",
                "The FTP server information could not be retrieved",
            ),
        ));
    }
    let length = easy
        .content_length_download()
        .ok()
        .filter(|v| *v >= 0.0)
        .map(|v| v as u64);
    let modified = easy.filetime().ok().flatten().map(|v| v.to_string());
    let credential_origin = origin(&url);
    Ok(RemoteInfo {
        url,
        credential_origin,
        total: length,
        etag: None,
        last_modified: modified,
        retained: Retained::None,
        content_type: None,
        attachment: false,
        filename: None,
        refuse_page: false,
        job_name: None,
        repr_digest: None,
        expired: None,
    })
}

/// Asks for the first byte. Range support is proven only by a 206 whose `Content-Range` names
/// that byte and a known total; `Accept-Ranges` and the answer to HEAD prove nothing. Returns
/// the response headers of such an answer. A 200 is not read: the body is abandoned at its
/// first chunk, so the download that follows is the only transfer of the full body.
///
/// With `fresh` nothing is on disk, so the request carries no `If-Range` and the answer's total
/// and validators are the caller's to adopt. Otherwise the answer has to match `remote`.
fn verify_range_support(
    request: &AddRequest,
    remote: &RemoteInfo,
    fresh: bool,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> std::result::Result<Option<ResponseHeaders>, AttemptFailure> {
    let mut easy = network
        .easy_for_url(&remote.url, control)
        .map_err(AttemptFailure::Other)?;
    configure_easy(&mut easy, &remote.url)?;
    easy.range("0-0").map_err(anyhow::Error::from)?;
    easy.progress(true).map_err(anyhow::Error::from)?;
    easy.timeout(Duration::from_secs(30))
        .map_err(anyhow::Error::from)?;
    easy.follow_location(false).map_err(anyhow::Error::from)?;
    easy.http_headers(build_headers(
        request,
        &remote.url,
        &remote.credential_origin,
        range_validator(remote).filter(|_| !fresh),
    )?)
    .map_err(anyhow::Error::from)?;
    let response = Rc::new(RefCell::new(ResponseHeaders::default()));
    let header_callback = response.clone();
    let body_response = response.clone();
    let expected = ExpectedResponse::Range {
        start: 0,
        end: Some(0),
        total: remote.total.filter(|_| !fresh),
    };
    let result = {
        let mut transfer = easy.transfer();
        transfer
            .progress_function(|_, _, _, _| !control.stop_requested())
            .map_err(anyhow::Error::from)?;
        transfer
            .header_function(move |line| {
                parse_header_line(&mut header_callback.borrow_mut(), line);
                true
            })
            .map_err(anyhow::Error::from)?;
        transfer
            .write_function(move |data| {
                let headers = body_response.borrow();
                let allowed = if fresh {
                    response_allows_body(&headers, expected)
                } else {
                    response_allows_remote_body(&headers, expected, remote)
                };
                Ok(if allowed { data.len() } else { 0 })
            })
            .map_err(anyhow::Error::from)?;
        transfer.perform()
    };
    let headers = response.borrow().clone();
    if matches!(headers.status, 429 | 503) {
        control.mark_throttled();
    }
    if page_refused(&headers, remote) {
        return Err(AttemptFailure::Other(page_instead_of_file()));
    }
    if !fresh && validators_changed(&headers, remote) {
        return Err(AttemptFailure::ResourceChanged);
    }
    if page_named_as_file(request, &headers, remote) {
        // One byte cannot be looked at. The transfer over one connection reads the start of the
        // body and decides.
        return Ok(None);
    }
    let known_total = headers
        .content_range
        .is_some_and(|range| range.total.is_some());
    Ok(
        (result.is_ok() && known_total && response_allows_body(&headers, expected))
            .then_some(headers),
    )
}

/// Whether a request to an address that gave a part of the file failed because the address is no
/// longer valid. Servers say that with many statuses: a signed address that expired answers 400,
/// 403 or 410, and one whose session ended 401 or a redirect to a sign-in page. A missing file,
/// a refused range and a temporary refusal are not this.
fn lost_to_expiry(error: &anyhow::Error) -> bool {
    http_status(error).is_some_and(|status| {
        (300..500).contains(&status) && !matches!(status, 404 | 408 | 416 | 429)
    })
}

/// The address that is asked for a fresh one when the address of the file expires: the one whose
/// redirects led the browser to the address of the request, or else the address of the request.
fn renewal_address(request: &AddRequest) -> Result<Url> {
    request
        .original_url
        .as_deref()
        .and_then(|original| validate_source_url(original).ok())
        .filter(|original| matches!(original.scheme(), "http" | "https"))
        .map_or_else(|| validate_source_url(&request.url), Ok)
}

/// Probes `url`, the address of the request. When it has expired (`lost_to_expiry`), as it can have
/// before a job starts or resumes, the renewal address is probed instead. The refusal stands when
/// that leads to a web page or to no usable address.
fn probe_source(
    request: &AddRequest,
    url: Url,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> Result<RemoteInfo> {
    let original = renewal_address(request)?;
    let refusal = match probe_http(request, url.clone(), control, network) {
        Err(error) if original != url && lost_to_expiry(&error) => error,
        probed => return probed,
    };
    let fresh = probe_original(request, &original, &url, control, network)
        .filter(|fresh| !is_web_page(fresh.content_type.as_deref(), fresh.attachment));
    match fresh {
        Some(fresh) => Ok(RemoteInfo {
            refuse_page: true,
            expired: http_status(&refusal),
            ..fresh
        }),
        None if control.stop_requested() => bail!(
            "{}",
            crate::i18n::ui("İndirme durduruldu", "Download stopped")
        ),
        None => Err(refusal),
    }
}

/// What `original` leads to now that `failed` has expired; `None` when that cannot be told or is
/// less secure than `failed`.
fn probe_original(
    request: &AddRequest,
    original: &Url,
    failed: &Url,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> Option<RemoteInfo> {
    probe_http(request, original.clone(), control, network)
        .ok()
        .filter(|fresh| failed.scheme() != "https" || fresh.url.scheme() == "https")
}

/// Requests `original` once more after `failed`, an address that its redirects led to, stopped
/// answering for the file (`lost_to_expiry`), and returns the fresh address its redirects lead to
/// now. The fresh address is
/// used only if it is not less secure than `failed` and a ranged request with `If-Range` shows it
/// to be the file that `record` describes: an equal strong ETag, or an equal `Last-Modified` with
/// the recorded size. Any failure, a page, or another identity gives `None`.
fn refollow(
    request: &AddRequest,
    original: &Url,
    failed: &Url,
    record: &RemoteInfo,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> Option<Url> {
    let fresh = probe_original(request, original, failed, control, network)?;
    // Bytes are already on disk, so the response itself has to vouch for them, whatever the
    // record was vouched by when the transfer began.
    let candidate = RemoteInfo {
        url: fresh.url.clone(),
        retained: if record.retained == Retained::Disputed {
            Retained::Disputed
        } else {
            Retained::Unvouched
        },
        refuse_page: record.refuse_page && fresh.refuse_page,
        ..record.clone()
    };
    let Ok(Some(headers)) = verify_range_support(request, &candidate, false, control, network)
    else {
        return None;
    };
    // The check enforces the identity as the body arrives, and a one-byte answer may have none.
    let expected = ExpectedResponse::Range {
        start: 0,
        end: Some(0),
        total: candidate.total,
    };
    (!identity_changed(&headers, expected, &candidate)).then_some(fresh.url)
}

pub(crate) fn configure_easy(easy: &mut GovernedEasy, url: &Url) -> Result<()> {
    easy.url(url.as_str())?;
    easy.useragent(concat!("SSDownload/", env!("CARGO_PKG_VERSION")))?;
    easy.connect_timeout(Duration::from_secs(20))?;
    easy.low_speed_limit(1)?;
    easy.low_speed_time(Duration::from_secs(45))?;
    easy.ssl_verify_peer(true)?;
    easy.ssl_verify_host(true)?;
    easy.fail_on_error(false)?;
    easy.follow_location(false)?;
    // Through an HTTP proxy the CONNECT reply would otherwise reach the header callback and
    // read as the response itself (`status 200`), hiding a failed TLS handshake behind it.
    // CURLOPT_SUPPRESS_CONNECT_HEADERS is not wrapped by the curl crate.
    const CURLOPT_SUPPRESS_CONNECT_HEADERS: curl_sys::CURLoption = curl_sys::CURLOPTTYPE_LONG + 265;
    let code = unsafe {
        curl_sys::curl_easy_setopt(
            easy.raw(),
            CURLOPT_SUPPRESS_CONNECT_HEADERS,
            1 as std::os::raw::c_long,
        )
    };
    if code != curl_sys::CURLE_OK {
        bail!(
            "{}",
            crate::i18n::ui(
                "libcurl CONNECT başlıklarını gizleyemedi",
                "libcurl could not suppress the CONNECT headers",
            )
        );
    }
    // Site logins answer only for their own host (see `proxy::site_login`); every
    // redirect hop configures a new handle for its own URL, so credentials never follow.
    if let Some((username, password)) = crate::proxy::site_login(url) {
        let mut auth = curl::easy::Auth::new();
        auth.basic(true);
        easy.http_auth(&auth)?;
        easy.username(&username)?;
        easy.password(&password)?;
    }
    Ok(())
}

pub(crate) fn governed_transport_error(
    easy: &GovernedEasy,
    error: curl::Error,
    context: &'static str,
) -> anyhow::Error {
    let error = anyhow!(easy.reported_error(error)).context(context);
    match easy.network_error() {
        Some(failure) => error.context(failure),
        None => error,
    }
}

fn build_headers(
    request: &AddRequest,
    current: &Url,
    original_origin: &(String, String, u16),
    if_range: Option<&str>,
) -> Result<List> {
    let same_origin = &origin(current) == original_origin;
    let mut list = List::new();
    for (name, value) in &request.headers {
        let lower = name.trim().to_ascii_lowercase();
        if name.contains(['\r', '\n', ':']) || value.contains(['\r', '\n']) {
            bail!(
                "{}",
                crate::i18n::ui("Geçersiz HTTP başlığı", "Invalid HTTP header",)
            );
        }
        if matches!(
            lower.as_str(),
            "host" | "content-length" | "range" | "if-range"
        ) {
            continue;
        }
        if !header_is_safe_across_origin(&lower, same_origin) {
            continue;
        }
        list.append(&format!("{}: {}", name.trim(), value))?;
    }
    if same_origin {
        if let Some(referer) = request.referer.as_deref() {
            if !referer.contains(['\r', '\n']) {
                list.append(&format!("Referer: {referer}"))?;
            }
        }
    }
    // Cookies the user consented to in the browser travel like the other session
    // headers: same origin only, and only the ones that apply to this exact URL.
    if same_origin
        && !request
            .headers
            .keys()
            .any(|name| name.trim().eq_ignore_ascii_case("cookie"))
    {
        let mut applicable = request
            .session_cookies
            .iter()
            .filter(|cookie| {
                !cookie.name.is_empty()
                    && !cookie.name.contains(['=', ';', '\r', '\n'])
                    && !cookie.value.contains([';', '\r', '\n'])
                    && crate::media::scoped_cookie_applies(cookie, current)
            })
            .collect::<Vec<_>>();
        applicable.sort_by_key(|cookie| std::cmp::Reverse(cookie.path.len()));
        if !applicable.is_empty() {
            let cookies = applicable
                .iter()
                .map(|cookie| format!("{}={}", cookie.name, cookie.value))
                .collect::<Vec<_>>()
                .join("; ");
            list.append(&format!("Cookie: {cookies}"))?;
        }
    }
    if let Some(validator) = if_range {
        list.append(&format!("If-Range: {validator}"))?;
    }
    Ok(list)
}

/// Credentials and site-specific request metadata must never follow a redirect
/// to another origin.  The short allow-list contains only browser-neutral
/// negotiation headers.
pub(crate) fn header_is_safe_across_origin(name: &str, same_origin: bool) -> bool {
    same_origin || matches!(name, "accept" | "accept-language" | "user-agent")
}

/// A header line as text. A line that is not UTF-8 is read as ISO-8859-1, one character per byte,
/// except that an address keeps such bytes as percent escapes: it has to be asked for with the
/// very bytes the server sent.
pub(crate) fn header_text(line: &[u8]) -> Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(line) {
        return Cow::Borrowed(text);
    }
    let address = line
        .get(..9)
        .is_some_and(|name| name.eq_ignore_ascii_case(b"location:"));
    let mut text = String::with_capacity(line.len() * 2);
    for &byte in line {
        if address && !byte.is_ascii() {
            text.push_str(&format!("%{byte:02X}"));
        } else {
            text.push(char::from(byte));
        }
    }
    Cow::Owned(text)
}

fn parse_header_line(headers: &mut ResponseHeaders, bytes: &[u8]) {
    let line = header_text(bytes);
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.starts_with("HTTP/") {
        *headers = ResponseHeaders::default();
        headers.http1 = trimmed.starts_with("HTTP/1.");
        headers.status = trimmed
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        return;
    }
    if trimmed.is_empty() {
        headers.headers_complete = true;
        return;
    }
    let Some((name, value)) = trimmed.split_once(':') else {
        return;
    };
    let value = value.trim();
    // An empty validator says nothing about the file, like a missing one.
    let validator = || (!value.is_empty()).then(|| value.to_owned());
    match name.trim().to_ascii_lowercase().as_str() {
        "location" => headers.location = Some(value.into()),
        "etag" => headers.etag = validator(),
        "last-modified" => headers.last_modified = validator(),
        "content-disposition" => {
            headers.filename = disposition_name(value);
            headers.attachment = value
                .split(';')
                .next()
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("attachment"));
        }
        "content-type" => {
            headers.content_type = Some(
                value
                    .split(';')
                    .next()
                    .unwrap_or(value)
                    .trim()
                    .to_ascii_lowercase(),
            )
        }
        "content-length" => headers.content_length = value.parse().ok(),
        "transfer-encoding" => {
            headers.chunked = value.to_ascii_lowercase().contains("chunked");
        }
        "content-range" => headers.content_range = parse_content_range(value),
        "repr-digest" => {
            headers.repr_digest = Some(match headers.repr_digest.take() {
                Some(earlier) => format!("{earlier}, {value}"),
                None => value.into(),
            })
        }
        "retry-after" => headers.retry_after = parse_retry_after(value),
        _ => {}
    }
}

/// Longest server-requested pause honoured before a retry; a larger `Retry-After` is
/// clamped so a server cannot park a job indefinitely.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(3600);

/// The longest wait before a retry that an attempt sits out itself. An attempt that waits holds
/// its place among the running downloads, so after a longer `Retry-After` it ends and the engine
/// starts the next one when the delay has passed.
const LONGEST_WAIT_IN_PLACE: Duration = Duration::from_secs(10);

pub(crate) fn parse_retry_after(value: &str) -> Option<Duration> {
    let delay = if let Ok(seconds) = value.trim().parse::<u64>() {
        Duration::from_secs(seconds)
    } else {
        let deadline = chrono::DateTime::parse_from_rfc2822(value.trim()).ok()?;
        let seconds = deadline
            .timestamp()
            .saturating_sub(chrono::Utc::now().timestamp());
        Duration::from_secs(seconds.max(0) as u64)
    };
    Some(delay.min(MAX_RETRY_AFTER))
}

fn range_retry_delay(attempt: u8) -> Duration {
    Duration::from_secs(1u64 << attempt.min(6))
}

fn wait_for_retry(control: &TransferControl, delay: Duration) -> Result<()> {
    let deadline = Instant::now().checked_add(delay).context(crate::i18n::ui(
        "Retry-After süresi desteklenen zaman aralığını aşıyor",
        "The Retry-After delay exceeds the supported time range",
    ))?;
    loop {
        if control.stop_requested() {
            bail!(
                "{}",
                crate::i18n::ui("İndirme durduruldu", "Download stopped",)
            );
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        thread::sleep(remaining.min(Duration::from_millis(200)));
    }
}

fn parse_content_range(value: &str) -> Option<ContentRange> {
    let value = value.trim();
    let rest = value.strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.parse().ok()?;
    let end = end.parse().ok()?;
    if end < start {
        return None;
    }
    let total = if total == "*" {
        None
    } else {
        total.parse().ok()
    };
    if total.map(|length| end >= length).unwrap_or(false) {
        return None;
    }
    Some(ContentRange { start, end, total })
}

fn response_allows_body(headers: &ResponseHeaders, expected: ExpectedResponse) -> bool {
    if !headers.headers_complete {
        return false;
    }
    match expected {
        ExpectedResponse::Full => headers.status == 200,
        ExpectedResponse::Range { start, end, total } => {
            if headers.status != 206 {
                return false;
            }
            let Some(range) = headers.content_range else {
                return false;
            };
            range.start == start
                && end
                    .map(|expected_end| range.end == expected_end)
                    .unwrap_or(range.end >= start)
                && total
                    .map(|expected_total| range.total == Some(expected_total))
                    .unwrap_or(true)
        }
    }
}

fn response_allows_remote_body(
    headers: &ResponseHeaders,
    expected: ExpectedResponse,
    remote: &RemoteInfo,
) -> bool {
    response_allows_body(headers, expected) && !identity_changed(headers, expected, remote)
}

/// A full response starts the file from nothing, so nothing on disk depends on the probe's
/// validators and the response's own are adopted (`adopt_full_response`). Every ranged
/// response continues bytes that are already on disk and has to match them.
fn identity_changed(
    headers: &ResponseHeaders,
    expected: ExpectedResponse,
    remote: &RemoteInfo,
) -> bool {
    let (etag, last_modified) = (headers.etag.as_deref(), headers.last_modified.as_deref());
    let total = headers.content_range.and_then(|range| range.total);
    matches!(expected, ExpectedResponse::Range { .. })
        && (validators_changed(headers, remote)
            || match remote.retained {
                Retained::None | Retained::Vouched => false,
                Retained::Unvouched => !vouches_for_record(remote, etag, last_modified, total),
                Retained::Disputed => !saved_etag_matches(remote, etag),
            })
}

/// Whether the recorded ETag is strong and `etag` equals it.
fn saved_etag_matches(remote: &RemoteInfo, etag: Option<&str>) -> bool {
    remote.etag.as_deref().is_some_and(is_strong_etag) && etag == remote.etag.as_deref()
}

/// Whether the given validators and total positively identify the file that `remote` records:
/// an equal strong ETag, or an equal Last-Modified with the exact recorded total and no
/// ETag that disagrees with the recorded one (as in `modification_identity`). A missing
/// validator proves nothing.
fn vouches_for_record(
    remote: &RemoteInfo,
    etag: Option<&str>,
    last_modified: Option<&str>,
    total: Option<u64>,
) -> bool {
    let etags_disagree = remote
        .etag
        .as_deref()
        .zip(etag)
        .is_some_and(|(recorded, given)| recorded != given);
    let dated = remote
        .last_modified
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
        && last_modified == remote.last_modified.as_deref()
        && remote.total.is_some()
        && total == remote.total
        && !etags_disagree;
    saved_etag_matches(remote, etag) || dated
}

/// How the requests of an attempt that continues the bytes recorded in `state` are bound to
/// them. `record` is the remote filled from the state, `probe` is this attempt's HEAD.
///
/// A probe that reports another ETag disputes the record, and then neither a date, a
/// validator-less answer nor the probe itself proves anything. A supplied SHA-256 guards the
/// result, except against a strong ETag that conflicts with the recorded strong one.
fn retention(
    state: &ResumeState,
    record: &RemoteInfo,
    probe: &RemoteInfo,
    checksum: Option<&str>,
) -> Retained {
    let disputed = record
        .etag
        .as_deref()
        .zip(probe.etag.as_deref())
        .is_some_and(|(recorded, reported)| recorded != reported);
    let strong_conflict = disputed
        && record.etag.as_deref().is_some_and(is_strong_etag)
        && probe.etag.as_deref().is_some_and(is_strong_etag);
    let digest_guards = !strong_conflict
        && normalized_checksum(checksum)
            .is_some_and(|digest| state.checksum.as_deref() == Some(digest.as_str()));
    if digest_guards {
        Retained::Vouched
    } else if disputed {
        Retained::Disputed
    } else if vouches_for_record(
        record,
        probe.etag.as_deref(),
        probe.last_modified.as_deref(),
        probe.total,
    ) {
        Retained::Vouched
    } else {
        Retained::Unvouched
    }
}

/// A 200 whose end is marked only by the closing connection: nothing in the response tells a
/// complete body from a truncated one.
fn close_delimited(headers: &ResponseHeaders) -> bool {
    headers.http1 && headers.status == 200 && headers.content_length.is_none() && !headers.chunked
}

/// The file as a full response describes it. A length the response leaves out stays unknown;
/// the probe's, which may come from a HEAD, is not a substitute.
fn adopt_full_response(remote: &RemoteInfo, headers: &ResponseHeaders) -> RemoteInfo {
    RemoteInfo {
        total: headers.content_length,
        etag: headers.etag.clone(),
        last_modified: headers.last_modified.clone(),
        ..remote.clone()
    }
}

/// The size of the file as far as the answer to the request in flight knows it: a full
/// response states its own; a ranged one continues the file the record describes. When the
/// record has no size, the range that the answer names tells it, or at least where the body has
/// to end.
fn expected_total(
    expected: ExpectedResponse,
    headers: &ResponseHeaders,
    remote: &RemoteInfo,
) -> Option<u64> {
    match expected {
        ExpectedResponse::Full => headers.content_length,
        ExpectedResponse::Range { .. } => remote.total.or_else(|| {
            let range = headers.content_range?;
            Some(range.total.unwrap_or(range.end.saturating_add(1)))
        }),
    }
}

/// Whether the status of an answer to a ranged request speaks of the range or of the file it is
/// from: a 206 or a 200 delivers one, a 416 refuses the range, and a server that does not
/// implement ranges may answer 501. Any other status says nothing about the bytes on disk.
fn concerns_range(status: u32) -> bool {
    matches!(status, 200 | 206 | 416 | 501)
}

/// Why a ranged request that did not conflict with the stored validators got no usable
/// partial answer: a 200 means the server does not honour ranges.
fn range_refusal(headers: &ResponseHeaders) -> AttemptFailure {
    if headers.status == 200 {
        AttemptFailure::RangeIgnored
    } else {
        AttemptFailure::RangeRejected
    }
}

fn single_state(request: &AddRequest, remote: &RemoteInfo, synced: u64) -> ResumeState {
    ResumeState {
        version: STATE_VERSION,
        url: source_url_digest(&remote.url),
        etag: remote.etag.clone(),
        last_modified: remote.last_modified.clone(),
        total: remote.total,
        segmented: false,
        connections: 1,
        checksum: normalized_checksum(request.checksum.as_deref()),
        synced: Some(synced),
        ..ResumeState::default()
    }
}

/// A missing validator neither proves nor disproves remote identity. Only two
/// present validators that disagree are a resource change.
fn validators_changed(headers: &ResponseHeaders, remote: &RemoteInfo) -> bool {
    remote
        .etag
        .as_ref()
        .zip(headers.etag.as_ref())
        .map(|(a, b)| a != b)
        .unwrap_or(false)
        || remote
            .last_modified
            .as_ref()
            .zip(headers.last_modified.as_ref())
            .map(|(a, b)| a != b)
            .unwrap_or(false)
}

fn state_matches(
    state: &ResumeState,
    remote: &RemoteInfo,
    segmented: bool,
    connections: u8,
    checksum: Option<&str>,
) -> bool {
    if state.segmented != segmented || state.total != remote.total {
        return false;
    }
    if state.version == 2 {
        return state.connections == connections && legacy_state_matches(state, remote);
    }
    if state.version != STATE_VERSION {
        return false;
    }
    let strong_etag = state
        .etag
        .as_deref()
        .zip(remote.etag.as_deref())
        .and_then(|(old, new)| {
            if is_strong_etag(old) && is_strong_etag(new) {
                Some(old == new)
            } else {
                None
            }
        });
    if strong_etag == Some(false) {
        return false;
    }
    let checksum = checksum
        .zip(state.checksum.as_deref())
        .map(|(old, new)| old.eq_ignore_ascii_case(new))
        .unwrap_or(false);
    strong_etag == Some(true) || checksum || modification_identity(state, remote)
}

/// The weaker identity many servers offer: the same `Last-Modified` and the same length,
/// with no disagreeing ETag of any kind. Every range request that relies on it carries
/// `If-Range`, so a changed resource answers with a full body the range check rejects.
fn modification_identity(state: &ResumeState, remote: &RemoteInfo) -> bool {
    let etags_disagree = state
        .etag
        .as_deref()
        .zip(remote.etag.as_deref())
        .is_some_and(|(old, new)| old != new);
    !etags_disagree
        && state.total.is_some()
        && state.total == remote.total
        && state
            .last_modified
            .as_deref()
            .zip(remote.last_modified.as_deref())
            .is_some_and(|(old, new)| !old.trim().is_empty() && old == new)
}

/// Whether the remote offers any identity a resumed or segmented transfer can be bound
/// to: a strong ETag, a caller checksum, or `Last-Modified` with a known length.
fn has_resume_identity(remote: &RemoteInfo, checksum: Option<&str>) -> bool {
    remote.etag.as_deref().is_some_and(is_strong_etag)
        || normalized_checksum(checksum).is_some()
        || (remote.total.is_some()
            && remote
                .last_modified
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty()))
}

fn legacy_state_matches(state: &ResumeState, remote: &RemoteInfo) -> bool {
    state.version == 2
        && state.url == source_url_digest(&remote.url)
        && state.total == remote.total
        && state
            .etag
            .as_deref()
            .zip(remote.etag.as_deref())
            .map(|(old, new)| is_strong_etag(old) && is_strong_etag(new) && old == new)
            .unwrap_or(false)
}

fn ftp_state_matches(state: &ResumeState, remote: &RemoteInfo) -> bool {
    (state.version == 2 || state.version == STATE_VERSION)
        && state.url == source_url_digest(&remote.url)
        && state.total == remote.total
        && state.last_modified == remote.last_modified
        && !state.segmented
}

fn source_url_digest(url: &Url) -> String {
    hex::encode(Sha256::digest(url.as_str().as_bytes()))
}

fn normalized_checksum(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    let value = value.strip_prefix("sha256:").unwrap_or(value).trim();
    (value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

fn split_ranges(total: u64, count: u8) -> Vec<(u64, u64)> {
    let count = count.max(1) as u64;
    let base = total / count;
    let remainder = total % count;
    let mut ranges = Vec::with_capacity(count as usize);
    let mut start = 0u64;
    for index in 0..count {
        let length = base + u64::from(index < remainder);
        if length == 0 {
            continue;
        }
        ranges.push((start, start + length - 1));
        start += length;
    }
    ranges
}

fn read_state(path: &Path) -> Option<ResumeState> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The error for a state file that exists but cannot be read (a virus scanner holds it for a
/// moment): it says nothing about the partial files beside it, so they are kept, and the I/O
/// error stays in the chain for the retry rules. A missing state file, or one that reads but does
/// not parse, cannot prove the partial files, so the caller restarts them.
fn unreadable_state(path: &Path) -> Option<anyhow::Error> {
    let error = fs::read(path)
        .err()
        .filter(|error| error.kind() != std::io::ErrorKind::NotFound)?;
    Some(anyhow::Error::new(error).context(crate::i18n::ui(
        "Devam kaydı okunamadı; kısmi dosyalar olduğu gibi korundu",
        "The resume record could not be read; the partial files were kept as they are",
    )))
}

fn write_state(path: &Path, state: &ResumeState) -> Result<()> {
    crate::recovery::atomic_write(path, &serde_json::to_vec(state)?)
}

fn finalize_part(
    output: &Path,
    part: &Path,
    state: &Path,
    bytes: u64,
    control: &TransferControl,
    checksum: Option<&str>,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<TransferResult> {
    verify_checksum(part, bytes, checksum, control, progress).inspect_err(|error| {
        // The part holds exactly the bytes that failed; keeping it would make every retry
        // verify the same bytes again instead of downloading them anew.
        if crate::error_codes::code_of(error) == Some(crate::error_codes::TRF_003) {
            remove_if_exists(part);
            remove_if_exists(state);
        }
    })?;
    publish_part(output, part, state, bytes, control)
}

/// Finishes an HTTP download. A SHA-256 the user gave decides alone and nothing else is
/// requested. Without one, the digest that the source publishes does: `header`, the
/// `Repr-Digest` of the response that delivered the bytes, or failing that a file next to the
/// address the download was given. With no digest the file is published as it is, without reading
/// it again. A file that does not match the digest is downloaded once more; if that gives the
/// same bytes the file is published with a warning, and if it gives other bytes the job fails.
#[allow(clippy::too_many_arguments)]
fn finalize_http(
    request: &AddRequest,
    header: Option<String>,
    network: &NetworkGovernor,
    output: &Path,
    part: &Path,
    state: &Path,
    bytes: u64,
    control: &TransferControl,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<TransferResult> {
    if request
        .checksum
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        return finalize_part(
            output,
            part,
            state,
            bytes,
            control,
            request.checksum.as_deref(),
            progress,
        );
    }
    if header.is_some() || bytes >= digest::MIN_LOOKUP_BYTES {
        progress(verifying(bytes, 0));
    }
    let Some(published) = digest::published(request, header, bytes, control, network) else {
        return publish_part(output, part, state, bytes, control);
    };
    let actual = sha256_of(part, bytes, control, progress)?;
    if actual.eq_ignore_ascii_case(&published.sha256) {
        note_verified(published.source);
        crate::logging::record(
            crate::logging::Event::info("transfer.digest_verified")
                .outcome(crate::logging::Outcome::Ok)
                .detail(format!("source={}", published.source.label())),
        );
        return publish_part(output, part, state, bytes, control);
    }
    // A second download that gives the very bytes of the first rules out damage in transit, a
    // truncated body and a fault in assembling the segments: what is left is a digest that is
    // stale or describes another file, or a copy damaged on the server itself, which the
    // client cannot tell apart. The file is kept, as it would be with no digest at all.
    let record = digest::retry_record(state);
    if digest::first_download(&record).as_deref() == Some(actual.as_str()) {
        crate::logging::record(
            crate::logging::Event::warn("transfer.digest_mismatch_consistent")
                .outcome(crate::logging::Outcome::Partial)
                .detail(format!("source={}", published.source.label())),
        );
        let mut result = publish_part(output, part, state, bytes, control)?;
        result.warning = Some(crate::i18n::ui_format!(
            "Dosya kaydedildi, ancak kaynağın yayımladığı SHA-256 özetiyle ({0}) eşleşmiyor; iki indirme aynı baytları verdi",
            "The file was saved, but it does not match the SHA-256 digest its source publishes ({0}); two downloads gave the same bytes",
            published.source.label()
        ));
        return Ok(result);
    }
    Err(digest_mismatch(
        published.source,
        part,
        state,
        bytes,
        &actual,
    ))
}

/// Rejects bytes with the SHA-256 `actual` that do not match the digest their source publishes.
/// The first mismatch of a job grants one fetch from the beginning. The bytes are marked in their
/// record first, so that no later attempt takes them for the bytes of that fetch, and stay until
/// it brings its own; the grant, with their SHA-256, is recorded durably, so no restart can grant
/// another. A mismatch with the grant used up, whose bytes differ from the first download's,
/// discards them, ends the job with `SSD-TRF-003` and clears the record, so that retrying the
/// failed job starts anew.
fn digest_mismatch(
    source: digest::Source,
    part: &Path,
    state: &Path,
    bytes: u64,
    actual: &str,
) -> anyhow::Error {
    let record = digest::retry_record(state);
    let used = record.exists();
    let kept = !used && mark_mismatched(state, bytes);
    let granted = digest::grant_retry(&record, actual);
    if !(kept && granted) {
        remove_if_exists(part);
        remove_if_exists(state);
    }
    crate::logging::record(
        crate::logging::Event::warn("transfer.digest_mismatch")
            .outcome(if granted {
                crate::logging::Outcome::Retry
            } else {
                crate::logging::Outcome::Failed
            })
            .detail(format!("source={}", source.label())),
    );
    if granted {
        return anyhow!(DigestRetry(bytes));
    }
    remove_if_exists(&record);
    let message = if used {
        crate::i18n::ui_format!(
            "Dosya, kaynağın yayımladığı SHA-256 özetiyle ({0}) eşleşmedi ve iki indirme farklı bayt verdi; kısmi dosya silindi, yeniden denemede dosya baştan indirilir",
            "The file does not match the SHA-256 digest its source publishes ({0}), and two downloads gave different bytes; the partial file was deleted and a retry downloads it again",
            source.label()
        )
    } else {
        crate::i18n::ui(
            "SHA-256 doğrulaması başarısız oldu; kısmi dosya silindi, yeniden denemede dosya baştan indirilir",
            "SHA-256 verification failed; the partial file was deleted and a retry downloads it again",
        )
        .to_owned()
    };
    crate::error_codes::coded(crate::error_codes::TRF_003, message)
}

/// Notes in the record at `state` that the whole file beside it, `bytes` long, does not match its
/// digest. `false` when the record does not vouch for all of the file or cannot be written.
fn mark_mismatched(state: &Path, bytes: u64) -> bool {
    read_state(state)
        .filter(|record| recorded_length(record) == bytes)
        .is_some_and(|record| {
            let marked = ResumeState {
                finishable: true,
                mismatched: true,
                ..record
            };
            write_state(state, &marked).is_ok()
        })
}

fn publish_part(
    output: &Path,
    part: &Path,
    state: &Path,
    bytes: u64,
    control: &TransferControl,
) -> Result<TransferResult> {
    if control.stop_requested() {
        bail!(
            "{}",
            crate::i18n::ui("İndirme durduruldu", "Download stopped",)
        )
    }
    let file = OpenOptions::new().write(true).open(part)?;
    // The whole file is written, so it has no holes, and Windows can refuse to mount a disc image
    // that is marked sparse.
    set_sparse(&file, false);
    file.sync_all()?;
    drop(file);
    let actual = crate::output::publish(part, output)?;
    remove_if_exists(state);
    remove_if_exists(&digest::retry_record(state));
    Ok(TransferResult {
        path: actual,
        bytes,
        warning: None,
    })
}

#[cfg(test)]
fn note_verified(source: digest::Source) {
    TEST_VERIFIED.with(|verified| verified.borrow_mut().push(source));
}

#[cfg(not(test))]
fn note_verified(_source: digest::Source) {}

/// Reports that the whole file, `bytes` long, is being checked and that `checked` bytes of it
/// have been.
fn verifying(bytes: u64, checked: u64) -> TransferProgress {
    TransferProgress {
        ranges: None,
        resumable: Some(true),
        processing: true,
        downloaded: bytes,
        total: Some(bytes),
        speed: 0,
        eta: None,
        phase_name: "verifying",
        phase: crate::i18n::ui_format!(
            "Doğrulanıyor: %{0}",
            "Verifying: {0}%",
            checked.saturating_mul(100) / bytes.max(1)
        ),
    }
}

/// `progress` for the checks of a file of `total` bytes that is whole on disk. When it came in over
/// ranged connections (`ranged`), the reports go on showing its ranges.
fn checks_of_whole<'a>(
    ranged: bool,
    total: u64,
    progress: &'a mut dyn FnMut(TransferProgress),
) -> impl FnMut(TransferProgress) + 'a {
    let ranges: Option<Arc<[(u64, u64)]>> = ranged.then(|| Arc::from([(0, total)]));
    move |value| {
        progress(TransferProgress {
            ranges: ranges.clone(),
            ..value
        })
    }
}

fn verify_checksum(
    path: &Path,
    bytes: u64,
    checksum: Option<&str>,
    control: &TransferControl,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<()> {
    let Some(value) = checksum.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(());
    };
    let expected = value.strip_prefix("sha256:").unwrap_or(value).trim();
    if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!(
            "{}",
            crate::i18n::ui(
                "SHA-256 sağlama toplamı 64 onaltılık karakter olmalıdır",
                "The SHA-256 checksum must be 64 hexadecimal characters",
            )
        );
    }
    let actual = sha256_of(path, bytes, control, progress)?;
    if !actual.eq_ignore_ascii_case(expected) {
        crate::bail_code!(
            crate::error_codes::TRF_003,
            "{}",
            crate::i18n::ui(
                "SHA-256 doğrulaması başarısız oldu; kısmi dosya silindi, yeniden denemede dosya baştan indirilir",
                "SHA-256 verification failed; the partial file was deleted and a retry downloads it again",
            )
        );
    }
    Ok(())
}

/// The SHA-256 of the file at `path`, `bytes` long, as lower-case hex; a stop request ends the
/// reading.
fn sha256_of(
    path: &Path,
    bytes: u64,
    control: &TransferControl,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<String> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; IO_BUFFER];
    let mut checked = 0u64;
    let mut last_report = Instant::now();
    progress(verifying(bytes, checked));
    loop {
        if control.stop_requested() {
            bail!(
                "{}",
                crate::i18n::ui("Doğrulama durduruldu", "Verification stopped",)
            )
        }
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        checked += read as u64;
        if last_report.elapsed() >= Duration::from_millis(200) {
            progress(verifying(bytes, checked));
            last_report = Instant::now();
        }
    }
    Ok(hex::encode(digest.finalize()))
}

fn part_path(output: &Path) -> PathBuf {
    append_suffix(output, ".ssdownload.part")
}
fn state_path(output: &Path) -> PathBuf {
    append_suffix(output, ".ssdownload.state")
}
fn segment_path(output: &Path, index: usize) -> PathBuf {
    append_suffix(output, &format!(".ssdownload.part.{index:03}"))
}
fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}
fn remove_if_exists(path: &Path) {
    let _ = fs::remove_file(path);
}

pub(crate) fn redirected_url(current: &Url, location: Option<&str>) -> Result<Url> {
    let location = location.ok_or_else(|| {
        anyhow!(
            "{}",
            crate::i18n::ui("Yönlendirme hedefi eksik", "The redirect target is missing")
        )
    })?;
    let next = current.join(location).context(crate::i18n::ui(
        "Yönlendirme hedefi geçersiz",
        "The redirect target is invalid",
    ))?;
    if current.scheme() == "https" && next.scheme() != "https" {
        bail!(
            "{}",
            crate::i18n::ui(
                "HTTPS bağlantısının şifresiz bir adrese yönlendirilmesi reddedildi.",
                "Redirecting an HTTPS connection to an insecure address was rejected.",
            )
        );
    }
    match next.scheme() {
        "http" | "https" => {}
        _ => bail!(
            "{}",
            crate::i18n::ui(
                "Güvenli olmayan yönlendirme reddedildi",
                "Unsafe redirect rejected",
            )
        ),
    }
    if next.host_str().is_none() {
        bail!(
            "{}",
            crate::i18n::ui(
                "Yönlendirme sunucusu eksik",
                "The redirect address has no host name",
            )
        );
    }
    Ok(next)
}

fn origin(url: &Url) -> (String, String, u16) {
    (
        url.scheme().to_ascii_lowercase(),
        url.host_str().unwrap_or_default().to_ascii_lowercase(),
        url.port_or_known_default().unwrap_or(0),
    )
}
fn is_redirect(status: u32) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}
/// A server failure that a later attempt can get past. 501 is left out: a server that does
/// not implement ranges may answer a Range request with it, which is a range rejection.
pub(crate) fn is_transient_server_error(status: u32) -> bool {
    (500..=599).contains(&status) && status != 501
}
/// An empty tag is the same for every file, so it identifies none.
fn is_strong_etag(value: &str) -> bool {
    let value = value.trim();
    !value.starts_with("W/") && !matches!(value, "" | "\"\"")
}
fn range_validator(remote: &RemoteInfo) -> Option<&str> {
    remote
        .etag
        .as_deref()
        .filter(|etag| is_strong_etag(etag))
        .or(remote.last_modified.as_deref())
}
pub(crate) fn request_requires_media_pipeline(request: &AddRequest) -> bool {
    request.format_id.is_some()
        || request.video_format_id.is_some()
        || request.container.is_some()
        || request.max_height.is_some()
        || request.exact_height.is_some()
        || request.audio_format_id.is_some()
        || request.audio_language.is_some()
        || !request.audio_tracks.is_empty()
        || request.subtitle_mode.is_some()
        || !request.external_subtitles.is_empty()
        || !request.subtitle_languages.is_empty()
        || !request.subtitle_tracks.is_empty()
        || request.audio_format.is_some()
        || request.expected_audio.is_some()
        || request.playlist
}

fn media_extension(url: &Url) -> bool {
    let path = url.path().to_ascii_lowercase();
    path.ends_with(".m3u8") || path.ends_with(".mpd")
}
fn is_media_content_type(value: &str) -> bool {
    matches!(
        value,
        "text/html"
            | "application/xhtml+xml"
            | "application/vnd.apple.mpegurl"
            | "application/x-mpegurl"
            | "audio/mpegurl"
            | "audio/x-mpegurl"
            | "application/dash+xml"
    )
}

/// An answer that is a web page and not a file: HTML that the server did not send as an
/// attachment.
fn is_web_page(content_type: Option<&str>, attachment: bool) -> bool {
    !attachment && matches!(content_type, Some("text/html" | "application/xhtml+xml"))
}

fn is_html_name(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["htm", "html", "xhtml", "shtml", "mhtml"]
                .iter()
                .any(|html| extension.eq_ignore_ascii_case(html))
        })
}

/// Whether `headers` answer a file download with the web page that a redirect led it to. Such
/// a page is where a site sends a request that lacks the session, so it is never saved as the
/// file.
fn page_refused(headers: &ResponseHeaders, remote: &RemoteInfo) -> bool {
    remote.refuse_page
        && (200..300).contains(&headers.status)
        && is_web_page(headers.content_type.as_deref(), headers.attachment)
}

/// Whether the answer to a request that no redirect led through is a web page that stands in for
/// a file: the page is not an attachment and the name the file is saved under, the one the
/// answer's `Content-Disposition` gives when the job's name is not fixed (`answer_name`), has the
/// extension of a file that is not a page's. A name that is a page's, or has no such extension,
/// takes the page.
fn page_named_as_file(
    request: &AddRequest,
    headers: &ResponseHeaders,
    remote: &RemoteInfo,
) -> bool {
    if !(200..300).contains(&headers.status)
        || !is_web_page(headers.content_type.as_deref(), headers.attachment)
    {
        return false;
    }
    let suggested = headers
        .filename
        .as_deref()
        .or(remote.filename.as_deref())
        .filter(|_| request.filename.is_none())
        .map(|name| crate::engine::safe_filename(name, "download"));
    suggested
        .or_else(|| remote.job_name.clone())
        .is_some_and(|name| !is_html_name(Path::new(&name)) && names_a_file(&name))
}

/// Whether a ranged answer is a page that is not the file. A ranged transfer begins only after
/// an answer that was no such page, and a range from the middle of a file has no start to look
/// at, so the page's type and the name decide.
fn ranged_page_refused(
    request: &AddRequest,
    headers: &ResponseHeaders,
    remote: &RemoteInfo,
) -> bool {
    page_refused(headers, remote) || page_named_as_file(request, headers, remote)
}

/// How many bytes from the start of a body show whether it is a web page.
const PAGE_SNIFF_BYTES: usize = 1024;

#[derive(Debug, PartialEq, Eq)]
enum Sniffed {
    Page,
    File,
    /// What came so far could still become either.
    Undecided,
}

/// The tags that open a page in the WHATWG MIME Sniffing standard's list for `text/html`, and the
/// doctype. The rule differs from the standard in three ways, because the server has declared a
/// page already and only the file's own bytes are in question: a tag name also ends at the other
/// white space and `/`, as the HTML tokenizer ends it; `<!--` needs no byte after it; and a byte
/// order mark before the first tag is skipped.
const PAGE_OPENINGS: [&[u8]; 16] = [
    b"<!doctype html",
    b"<html",
    b"<head",
    b"<script",
    b"<iframe",
    b"<h1",
    b"<div",
    b"<font",
    b"<table",
    b"<a",
    b"<style",
    b"<title",
    b"<b",
    b"<body",
    b"<br",
    b"<p",
];
const TAG_NAME_END: &[u8] = b"\t\n\x0C\r />";

/// Whether `body` begins with `pattern`, ignoring case: `Page` when it does, `File` when it does
/// not, `Undecided` when it is shorter and so far the same.
fn begins_with(body: &[u8], pattern: &[u8]) -> Sniffed {
    let shared = body.len().min(pattern.len());
    if !body[..shared].eq_ignore_ascii_case(&pattern[..shared]) {
        Sniffed::File
    } else if body.len() < pattern.len() {
        Sniffed::Undecided
    } else {
        Sniffed::Page
    }
}

/// Like `begins_with`, with a tag name that ends where `pattern` does: `<header` and `<titles>`
/// do not begin with `<head` and `<title`.
fn begins_with_tag(body: &[u8], pattern: &[u8]) -> Sniffed {
    match begins_with(body, pattern) {
        Sniffed::Page => match body.get(pattern.len()) {
            Some(byte) if TAG_NAME_END.contains(byte) => Sniffed::Page,
            Some(_) => Sniffed::File,
            None => Sniffed::Undecided,
        },
        other => other,
    }
}

/// `Page` if any verdict is, else `Undecided` if any is, else `File`.
fn strongest(verdicts: impl IntoIterator<Item = Sniffed>) -> Sniffed {
    let mut strongest = Sniffed::File;
    for verdict in verdicts {
        match verdict {
            Sniffed::Page => return Sniffed::Page,
            Sniffed::Undecided => strongest = Sniffed::Undecided,
            Sniffed::File => {}
        }
    }
    strongest
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Whether `body`, an XML document, is an XHTML page: after its declaration, white space,
/// comments and processing instructions, the document type or the root element is `html`. The
/// standard has no such rule.
fn xhtml_page(body: &[u8]) -> Sniffed {
    match begins_with(body, b"<?xml") {
        Sniffed::Page => {}
        other => return other,
    }
    let Some(end) = find(body, b"?>") else {
        return Sniffed::Undecided;
    };
    let mut rest = &body[end + 2..];
    loop {
        rest = rest.trim_ascii_start();
        let (open, close) = if begins_with(rest, b"<!--") == Sniffed::File {
            (&b"<?"[..], &b"?>"[..])
        } else {
            (&b"<!--"[..], &b"-->"[..])
        };
        match begins_with(rest, open) {
            Sniffed::File => break,
            Sniffed::Undecided => return Sniffed::Undecided,
            Sniffed::Page => match find(&rest[open.len()..], close) {
                Some(end) => rest = &rest[open.len() + end + close.len()..],
                None => return Sniffed::Undecided,
            },
        }
    }
    strongest([
        begins_with_tag(rest, b"<!doctype html"),
        begins_with_tag(rest, b"<html"),
    ])
}

/// Whether `start`, the first bytes of a body, is a web page: after a byte order mark and white
/// space it opens with a comment, one of the tags in `PAGE_OPENINGS`, or an XML declaration that
/// an `html` document follows (`xhtml_page`). A text, CSV, JSON or XML file does not.
fn sniff_page(start: &[u8]) -> Sniffed {
    const BOM: &[u8] = b"\xEF\xBB\xBF";
    if !start.is_empty() && start.len() < BOM.len() && BOM.starts_with(start) {
        return Sniffed::Undecided;
    }
    let body = start.strip_prefix(BOM).unwrap_or(start).trim_ascii_start();
    strongest(
        PAGE_OPENINGS
            .iter()
            .map(|tag| begins_with_tag(body, tag))
            .chain([begins_with(body, b"<!--"), xhtml_page(body)]),
    )
}

/// Holds back the start of the body of a page that is named as a file until its first bytes show
/// whether it is a page: a file served with a page's type is no page and is saved, and a page
/// is refused before a byte of it is written.
#[derive(Default)]
struct PageGate {
    checked: bool,
    holding: bool,
    held: Vec<u8>,
    page: bool,
}

enum Taken<'a> {
    Held,
    Page,
    Free(Cow<'a, [u8]>),
}

impl PageGate {
    /// What the first `PAGE_SNIFF_BYTES` held tell, however the body was cut into pieces.
    fn verdict(&self) -> Sniffed {
        sniff_page(&self.held[..self.held.len().min(PAGE_SNIFF_BYTES)])
    }

    /// Takes the next bytes of the body. `candidate` is asked once, at the first bytes, whether
    /// the body is one to look at.
    fn take<'a>(&mut self, received: &'a [u8], candidate: impl FnOnce() -> bool) -> Taken<'a> {
        if !self.checked {
            self.checked = true;
            self.holding = candidate();
        }
        if !self.holding {
            return Taken::Free(Cow::Borrowed(received));
        }
        self.held.extend_from_slice(received);
        match self.verdict() {
            Sniffed::Undecided if self.held.len() < PAGE_SNIFF_BYTES => Taken::Held,
            Sniffed::Page => {
                self.page = true;
                Taken::Page
            }
            _ => {
                self.holding = false;
                Taken::Free(Cow::Owned(std::mem::take(&mut self.held)))
            }
        }
    }

    /// The body has ended: the bytes held back so far are all of it, or `None` when they are a
    /// page.
    fn finish(&mut self) -> Option<Vec<u8>> {
        if !std::mem::take(&mut self.holding) {
            return None;
        }
        if self.verdict() == Sniffed::Page {
            self.page = true;
            return None;
        }
        Some(std::mem::take(&mut self.held)).filter(|held| !held.is_empty())
    }
}

fn page_instead_of_file() -> anyhow::Error {
    crate::error_codes::coded(
        crate::error_codes::NET_004,
        crate::i18n::ui(
            "Kaynak dosya yerine bir oturum açma veya web sayfasıyla yanıt verdi. Dosyayı tarayıcıda indirin ya da eklentinin sağ tık menüsünden Bu site için oturum çerezlerine izin ver seçeneğini kullanıp bağlantıyı tarayıcıdan yeniden ekleyin (Bağlantıyı SSDownload ile indir).",
            "The source answered with a sign-in or web page instead of the file. Download it in the browser, or choose Allow session cookies for this site in the extension's context menu and add the link again from the browser (Download link with SSDownload).",
        ),
    )
}
fn eta(total: Option<u64>, downloaded: u64, speed: u64) -> Option<u64> {
    total
        .filter(|total| *total >= downloaded)
        .and_then(|total| (total - downloaded).checked_div(speed))
}
/// Paces a write of `written` bytes to a `workers`-th share of the speed limit. `cost` adds
/// each chunk's length times the worker count in force when it was written, so a change in
/// the number of busy workers never turns bytes counted under the old share into credit
/// that would let the aggregate rate exceed the limit.
pub(crate) fn throttle(
    control: &TransferControl,
    workers: u64,
    started: &mut Instant,
    cost: &mut u64,
    written: u64,
) {
    *cost = cost.saturating_add(written.saturating_mul(workers.max(1)));
    #[cfg(test)]
    if control.speed_limit() != 0 {
        control.paced_by.lock().unwrap().push(workers.max(1));
    }
    loop {
        let limit = control.speed_limit();
        if limit == 0 || control.stop_requested() {
            *started = Instant::now();
            *cost = 0;
            return;
        }
        let expected = Duration::from_secs_f64(*cost as f64 / limit as f64);
        let elapsed = started.elapsed();
        if expected <= elapsed {
            break;
        }
        thread::sleep((expected - elapsed).min(Duration::from_millis(50)));
    }
    if started.elapsed() >= Duration::from_secs(1) {
        *started = Instant::now();
        *cost = 0;
    }
}

/// The name the server gives a finished download, none when the user chose the name or the
/// browser handed it over. It comes from the `Content-Disposition` of the answer that delivered
/// the file (`response`) or of the probe, then from the file name of `source`, the address the
/// bytes came from, or of the address the probe ended at.
fn answer_name(
    request: &AddRequest,
    remote: &RemoteInfo,
    response: Option<&ResponseHeaders>,
    source: &Url,
) -> Option<String> {
    if request.filename.is_some() {
        return None;
    }
    response
        .and_then(|headers| headers.filename.clone())
        .or_else(|| remote.filename.clone())
        .or_else(|| redirected_file_name(request, source))
        .or_else(|| redirected_file_name(request, &remote.url))
}

/// The path a finished download is published at: `output` renamed to `name` (`answer_name`),
/// and without a name, or when the user chose one, `output`, the name the job was added with.
fn final_name(request: &AddRequest, output: &Path, name: Option<String>) -> PathBuf {
    name.filter(|_| request.filename.is_none()).map_or_else(
        || output.to_owned(),
        |name| output.with_file_name(crate::engine::safe_filename(&name, "download")),
    )
}

/// The last path segment of `source`, the address a download's redirects led to, when the
/// requested address names no file and that segment does. A segment names a file when its
/// extension has a letter in it: the `.2` of `v1.2` is a version, not a type. A requested
/// segment that names a file (`report.pdf`) is a name already, so nothing a redirect leads to
/// replaces it.
fn redirected_file_name(request: &AddRequest, source: &Url) -> Option<String> {
    let requested = validate_source_url(&request.url)
        .ok()
        .and_then(|url| url_file_name(&url));
    if requested.is_some_and(|name| names_a_file(&name)) {
        return None;
    }
    let name = url_file_name(source)?;
    names_a_file(&name).then_some(name)
}

fn names_a_file(name: &str) -> bool {
    crate::output::real_extension(Path::new(name))
        .is_some_and(|extension| extension.chars().any(char::is_alphabetic))
}

/// The extensions of the files that a server sends as a download, whatever their site: archives
/// and compressed files, packages and installers, binaries and data, documents, images, audio
/// and video. The extension of a web page (`html`, `php`, `aspx`) and an unknown one are not
/// here, and neither are the playlists `m3u8` and `mpd`, which belong to the media pipeline.
const FILE_EXTENSIONS: &[&str] = &[
    "7z", "bz2", "cab", "gz", "lz", "lzma", "rar", "tar", "tbz2", "tgz", "txz", "xz", "zip", "zst",
    "apk", "appx", "deb", "dmg", "exe", "img", "iso", "jar", "msi", "msix", "pkg", "rpm", "bin",
    "dat", "csv", "doc", "docx", "epub", "json", "md", "odp", "ods", "odt", "pdf", "ppt", "pptx",
    "rtf", "txt", "xls", "xlsx", "xml", "avif", "bmp", "gif", "heic", "ico", "jpeg", "jpg", "png",
    "svg", "tif", "tiff", "webp", "aac", "flac", "m4a", "mka", "mp3", "oga", "ogg", "opus", "wav",
    "wma", "3gp", "avi", "flv", "m4v", "mkv", "mov", "mp4", "mpeg", "mpg", "ts", "webm", "wmv",
];

/// Whether `name` ends in the extension of a known file type (`linux-1.0.tar.xz`, `setup.exe`).
fn names_a_known_file(name: &str) -> bool {
    crate::output::real_extension(Path::new(name)).is_some_and(|extension| {
        FILE_EXTENSIONS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(extension))
    })
}

/// Decodes `%XX` escapes; `None` when an escape is malformed or the bytes are not UTF-8.
fn percent_decode_utf8(value: &str) -> Option<String> {
    let input = value.as_bytes();
    let mut bytes = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] == b'%' {
            let high = (*input.get(index + 1)? as char).to_digit(16)?;
            let low = (*input.get(index + 2)? as char).to_digit(16)?;
            bytes.push((high * 16 + low) as u8);
            index += 3;
        } else {
            bytes.push(input[index]);
            index += 1;
        }
    }
    String::from_utf8(bytes).ok()
}

/// The last path segment of a URL as a file name. A parsed `Url` keeps its segments
/// percent-encoded, so `My%20File.pdf` must be decoded or the escapes would end up in
/// the name on disk.
pub(crate) fn url_file_name(url: &Url) -> Option<String> {
    let segment = url
        .path_segments()?
        .next_back()
        .filter(|segment| !segment.is_empty())?;
    Some(percent_decode_utf8(segment).unwrap_or_else(|| segment.to_owned()))
}

fn disposition_name(value: &str) -> Option<String> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (index, ch) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if quoted && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            quoted = !quoted;
        }
        if ch == ';' && !quoted {
            parts.push(&value[start..index]);
            start = index + 1;
        }
    }
    parts.push(&value[start..]);
    let mut plain = None;
    for part in parts.into_iter().skip(1) {
        let Some((key, value)) = part.trim().split_once('=') else {
            continue;
        };
        let value = value.trim();
        if key.eq_ignore_ascii_case("filename*") {
            let Some((charset, tail)) = value.split_once('\'') else {
                continue;
            };
            let Some((_, encoded)) = tail.split_once('\'') else {
                continue;
            };
            if !charset.eq_ignore_ascii_case("utf-8") {
                continue;
            }
            if let Some(name) = percent_decode_utf8(encoded).filter(|name| !name.is_empty()) {
                return Some(name);
            }
        } else if key.eq_ignore_ascii_case("filename") {
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(value);
            let mut name = String::new();
            let mut escape = false;
            for ch in value.chars() {
                if !escape && ch == '\\' {
                    escape = true;
                    continue;
                }
                name.push(ch);
                escape = false;
            }
            // Some servers send the plain name percent-encoded, and browsers decode it.
            let name = percent_decode_utf8(&name).unwrap_or(name);
            if !name.is_empty() {
                plain = Some(name);
            }
        }
    }
    plain
}

/// Moves only the named legacy partial set under the job's owned scratch directory.
/// An interrupted migration is repeatable; never replace an existing scratch file.
pub(crate) fn migrate_legacy_parts(original: &Path, scratch: &Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    let mut candidates = vec![part_path(original)];
    candidates.extend((0..16).map(|index| segment_path(original, index)));
    candidates.push(state_path(original));
    for source in candidates {
        if !source.exists() {
            continue;
        }
        let metadata = fs::symlink_metadata(&source)?;
        if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0 {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Eski parça dosyası güvenle taşınamıyor",
                    "The legacy partial file cannot be moved safely",
                )
            );
        }
        let target = scratch
            .parent()
            .context(crate::i18n::ui(
                "Çalışma klasörü eksik",
                "The working folder is missing",
            ))?
            .join(source.file_name().context(crate::i18n::ui(
                "Parça adı eksik",
                "The part name is missing",
            ))?);
        if target.exists() {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Eski ve yeni çalışma dosyaları çakışıyor; dosyalar korundu",
                    "The legacy and new working files collide; the files were kept",
                )
            );
        }
        fs::rename(&source, &target).context(crate::i18n::ui(
            "Eski parça çalışma klasörüne taşınamadı",
            "The old part could not be moved to the working folder",
        ))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::Sequence;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{SocketAddr, TcpListener, TcpStream},
        sync::{mpsc, Mutex},
        time::SystemTime,
    };

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let stamp = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "ssdownload-transfer-{label}-{}-{stamp}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn read_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 1024];
        while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = stream.read(&mut buffer).unwrap();
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
        }
        String::from_utf8(bytes).unwrap()
    }

    fn response(stream: &mut TcpStream, status: &str, headers: &[&str], body: &[u8]) {
        let mut head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
        for header in headers {
            head.push_str(header);
            head.push_str("\r\n");
        }
        head.push_str("Connection: close\r\n\r\n");
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        stream.flush().unwrap();
    }

    fn local_request(url: String) -> AddRequest {
        AddRequest {
            url,
            ..Default::default()
        }
    }

    fn remote_with_etag(etag: Option<&str>) -> RemoteInfo {
        let url = validate_source_url("https://example.test/payload.bin").unwrap();
        RemoteInfo {
            credential_origin: origin(&url),
            url,
            total: Some(100),
            etag: etag.map(str::to_owned),
            last_modified: None,
            retained: Retained::None,
            content_type: None,
            attachment: false,
            filename: None,
            refuse_page: false,
            job_name: None,
            repr_digest: None,
            expired: None,
        }
    }

    #[test]
    fn rejects_malformed_and_out_of_bounds_content_ranges() {
        assert!(parse_content_range("bytes 10-19/20").is_some());
        assert!(parse_content_range("bytes 20-10/30").is_none());
        assert!(parse_content_range("bytes 0-20/20").is_none());
        assert!(parse_content_range("items 0-1/2").is_none());
    }

    #[test]
    fn libcurl_errors_map_to_the_network_code_of_what_went_wrong() {
        use crate::error_codes::*;
        // The chain a failed transfer carries: the libcurl error under the transfer's context.
        let failed = |code| {
            network_code(
                &anyhow::Error::new(curl::Error::new(code))
                    .context("The network transfer did not complete"),
            )
        };
        for (curl, code) in [
            (curl_sys::CURLE_COULDNT_RESOLVE_HOST, NET_001),
            (curl_sys::CURLE_COULDNT_RESOLVE_PROXY, NET_003),
            (CURLE_PROXY, NET_003),
            (curl_sys::CURLE_COULDNT_CONNECT, NET_011),
            (curl_sys::CURLE_OPERATION_TIMEDOUT, NET_007),
            (curl_sys::CURLE_SSL_CONNECT_ERROR, NET_002),
            (curl_sys::CURLE_PEER_FAILED_VERIFICATION, NET_002),
            (curl_sys::CURLE_SSL_CIPHER, NET_002),
            (curl_sys::CURLE_SSL_ISSUER_ERROR, NET_002),
            (curl_sys::CURLE_GOT_NOTHING, NET_008),
            (curl_sys::CURLE_SEND_ERROR, NET_008),
            (curl_sys::CURLE_RECV_ERROR, NET_008),
            (curl_sys::CURLE_PARTIAL_FILE, NET_008),
            (curl_sys::CURLE_HTTP2, NET_008),
            (curl_sys::CURLE_HTTP2_STREAM, NET_008),
        ] {
            assert_eq!(failed(curl), Some(code), "curl error {curl}");
        }
        // A bad address, a write that failed, a stop and a redirect loop are no network failure.
        for curl in [
            curl_sys::CURLE_URL_MALFORMAT,
            curl_sys::CURLE_WRITE_ERROR,
            curl_sys::CURLE_ABORTED_BY_CALLBACK,
            curl_sys::CURLE_TOO_MANY_REDIRECTS,
        ] {
            assert_eq!(failed(curl), None, "curl error {curl}");
        }
    }

    #[test]
    fn http_statuses_map_to_the_network_code_of_the_answer() {
        use crate::error_codes::*;
        let answered = |status| network_code(&anyhow::Error::new(HttpStatusError { status }));
        for (status, code) in [
            (404, NET_005),
            (408, NET_015),
            (401, NET_012),
            (403, NET_012),
            (400, NET_014),
            (410, NET_014),
            (416, NET_014),
            (500, NET_013),
            (501, NET_016),
            (502, NET_013),
            (504, NET_013),
            (599, NET_013),
        ] {
            assert_eq!(answered(status), Some(code), "HTTP {status}");
        }
        // The throttling answers reach the engine as a retryable status.
        for status in [429, 503] {
            let throttled = retryable_status_error(status, Some(Duration::from_secs(3)));
            assert_eq!(network_code(&throttled), Some(NET_006), "HTTP {status}");
        }
        for status in [0, 200, 304, 399, 600] {
            assert_eq!(answered(status), None, "HTTP {status}");
        }
    }

    #[test]
    fn an_error_that_already_carries_a_code_gets_no_network_code() {
        use crate::error_codes::*;
        let reset = || anyhow::Error::new(curl::Error::new(curl_sys::CURLE_RECV_ERROR));
        assert_eq!(network_code(&reset()), Some(NET_008));
        assert_eq!(network_code(&with_code(reset(), TRF_003)), None);
        assert_eq!(network_code(&coded_default(NET_004)), None);
        assert_eq!(network_code(&anyhow!("The disk is full")), None);
    }

    #[test]
    fn range_response_must_match_the_exact_requested_segment() {
        let mut headers = ResponseHeaders {
            status: 206,
            headers_complete: true,
            ..Default::default()
        };
        headers.content_range = parse_content_range("bytes 0-9/100");
        assert!(response_allows_body(
            &headers,
            ExpectedResponse::Range {
                start: 0,
                end: Some(9),
                total: Some(100)
            }
        ));
        assert!(!response_allows_body(
            &headers,
            ExpectedResponse::Range {
                start: 10,
                end: Some(19),
                total: Some(100)
            }
        ));
        headers.status = 200;
        assert!(!response_allows_body(
            &headers,
            ExpectedResponse::Range {
                start: 0,
                end: Some(9),
                total: Some(100)
            }
        ));
    }

    #[test]
    fn valid_range_rejects_a_conflicting_remote_validator() {
        let remote = remote_with_etag(Some("\"fixture-v1\""));
        let mut headers = ResponseHeaders {
            status: 206,
            etag: Some("\"fixture-v2\"".into()),
            headers_complete: true,
            ..Default::default()
        };
        headers.content_range = parse_content_range("bytes 0-0/100");
        let expected = ExpectedResponse::Range {
            start: 0,
            end: Some(0),
            total: Some(100),
        };
        assert!(response_allows_body(&headers, expected));
        assert!(!response_allows_remote_body(&headers, expected, &remote));

        headers.etag = Some("\"fixture-v1\"".into());
        assert!(response_allows_remote_body(&headers, expected, &remote));
        headers.etag = None;
        assert!(response_allows_remote_body(&headers, expected, &remote));
    }

    #[test]
    fn bytes_left_by_an_earlier_attempt_need_a_validator_equal_to_the_record() {
        let expected = ExpectedResponse::Range {
            start: 10,
            end: None,
            total: Some(100),
        };
        let partial = |etag: Option<&str>, last_modified: Option<&str>| {
            let mut headers = ResponseHeaders {
                status: 206,
                etag: etag.map(str::to_owned),
                last_modified: last_modified.map(str::to_owned),
                headers_complete: true,
                ..Default::default()
            };
            headers.content_range = parse_content_range("bytes 10-99/100");
            headers
        };
        let date = "Wed, 01 Jan 2026 00:00:00 GMT";
        let with = |retained, etag: Option<&str>, last_modified: Option<&str>| RemoteInfo {
            retained,
            last_modified: last_modified.map(str::to_owned),
            ..remote_with_etag(etag)
        };

        // Without earlier bytes a missing validator disproves nothing.
        let fresh = with(Retained::None, Some("\"v1\""), None);
        assert!(!identity_changed(&partial(None, None), expected, &fresh));

        let unvouched = with(Retained::Unvouched, Some("\"v1\""), None);
        assert!(identity_changed(&partial(None, None), expected, &unvouched));
        assert!(identity_changed(
            &partial(Some("W/\"v1\""), None),
            expected,
            &unvouched
        ));
        assert!(identity_changed(
            &partial(Some("\"v2\""), None),
            expected,
            &unvouched
        ));
        assert!(!identity_changed(
            &partial(Some("\"v1\""), None),
            expected,
            &unvouched
        ));

        // A date vouches only for the recorded length, and a weak ETag is no identity.
        let dated = with(Retained::Unvouched, Some("W/\"a\""), Some(date));
        assert!(!identity_changed(
            &partial(None, Some(date)),
            expected,
            &dated
        ));
        assert!(identity_changed(
            &partial(None, Some("Thu, 02 Jan 2026 00:00:00 GMT")),
            expected,
            &dated
        ));
        let mut shorter = partial(None, Some(date));
        shorter.content_range = parse_content_range("bytes 10-99/101");
        assert!(identity_changed(&shorter, expected, &dated));

        // The probe of this attempt may vouch instead.
        let vouched = with(Retained::Vouched, Some("\"v1\""), None);
        assert!(!identity_changed(&partial(None, None), expected, &vouched));
        assert!(identity_changed(
            &partial(Some("\"v2\""), None),
            expected,
            &vouched
        ));
    }

    #[test]
    fn a_date_never_proves_a_file_whose_etag_disagrees() {
        let date = "Wed, 01 Jan 2026 00:00:00 GMT";
        let record = |etag: &str| RemoteInfo {
            last_modified: Some(date.into()),
            ..remote_with_etag(Some(etag))
        };
        let proves = |recorded: &str, etag: Option<&str>| {
            vouches_for_record(&record(recorded), etag, Some(date), Some(100))
        };
        assert!(proves("\"v1\"", None));
        assert!(proves("\"v1\"", Some("\"v1\"")));
        assert!(!proves("\"v1\"", Some("\"v2\"")));
        assert!(!proves("W/\"v1\"", Some("W/\"v2\"")));
        assert!(proves("W/\"v1\"", None));

        // Once the probe reports another ETag, only the recorded strong ETag on the ranged
        // answer proves the file.
        let mut disputed = record("\"v1\"");
        disputed.retained = Retained::Disputed;
        let partial = |etag: Option<&str>| {
            let mut headers = ResponseHeaders {
                status: 206,
                etag: etag.map(str::to_owned),
                last_modified: Some(date.into()),
                headers_complete: true,
                ..Default::default()
            };
            headers.content_range = parse_content_range("bytes 10-99/100");
            headers
        };
        let expected = ExpectedResponse::Range {
            start: 10,
            end: None,
            total: Some(100),
        };
        assert!(!identity_changed(
            &partial(Some("\"v1\"")),
            expected,
            &disputed
        ));
        assert!(identity_changed(&partial(None), expected, &disputed));
        disputed.etag = Some("W/\"v1\"".into());
        assert!(identity_changed(
            &partial(Some("W/\"v1\"")),
            expected,
            &disputed
        ));
    }

    #[test]
    fn a_probe_that_reports_another_etag_disputes_the_record() {
        let date = "Wed, 01 Jan 2026 00:00:00 GMT";
        let digest = "ab".repeat(32);
        let state = |etag: Option<&str>, checksum: Option<&str>| ResumeState {
            version: STATE_VERSION,
            etag: etag.map(str::to_owned),
            last_modified: Some(date.into()),
            total: Some(100),
            checksum: checksum.map(str::to_owned),
            ..Default::default()
        };
        let retention_of =
            |state: &ResumeState, probe_etag: Option<&str>, supplied: Option<&str>| {
                let record = RemoteInfo {
                    last_modified: state.last_modified.clone(),
                    ..remote_with_etag(state.etag.as_deref())
                };
                let probe = RemoteInfo {
                    last_modified: Some(date.into()),
                    ..remote_with_etag(probe_etag)
                };
                retention(state, &record, &probe, supplied)
            };
        let strong = state(Some("\"v1\""), None);
        assert_eq!(
            retention_of(&strong, Some("\"v1\""), None),
            Retained::Vouched
        );
        assert_eq!(retention_of(&strong, None, None), Retained::Vouched);
        assert_eq!(
            retention_of(&strong, Some("\"v2\""), None),
            Retained::Disputed
        );
        let weak = state(Some("W/\"v1\""), None);
        assert_eq!(
            retention_of(&weak, Some("W/\"v2\""), None),
            Retained::Disputed
        );

        // A digest guards the result, but not against a conflicting strong ETag.
        let guarded = state(Some("\"v1\""), Some(&digest));
        assert_eq!(
            retention_of(&guarded, Some("\"v2\""), Some(&digest)),
            Retained::Disputed
        );
        assert_eq!(
            retention_of(&guarded, Some("W/\"v2\""), Some(&digest)),
            Retained::Vouched
        );
        assert_eq!(
            retention_of(&guarded, Some("\"v2\""), Some(&"cd".repeat(32))),
            Retained::Disputed
        );
        let undated = ResumeState {
            etag: None,
            last_modified: None,
            ..state(None, Some(&digest))
        };
        assert_eq!(
            retention_of(&undated, Some("\"v2\""), Some(&digest)),
            Retained::Vouched
        );
    }

    #[test]
    fn a_ranged_answer_tells_the_size_that_the_record_lacks() {
        let open_range = ExpectedResponse::Range {
            start: 10,
            end: None,
            total: None,
        };
        let size = |recorded: Option<u64>, answered: &str| {
            let remote = RemoteInfo {
                total: recorded,
                ..remote_with_etag(Some("\"v1\""))
            };
            let headers = ResponseHeaders {
                content_range: parse_content_range(answered),
                ..Default::default()
            };
            expected_total(open_range, &headers, &remote)
        };
        assert_eq!(size(None, "bytes 10-49/100"), Some(100));
        assert_eq!(size(None, "bytes 10-99/*"), Some(100));
        assert_eq!(size(Some(100), "bytes 10-49/*"), Some(100));
        assert_eq!(size(None, ""), None);
    }

    #[test]
    fn only_a_response_with_http1_framing_that_names_no_end_is_close_delimited() {
        let parse = |lines: &[&str]| {
            let mut headers = ResponseHeaders::default();
            for line in lines {
                parse_header_line(&mut headers, format!("{line}\r\n").as_bytes());
            }
            headers
        };
        assert!(close_delimited(&parse(&["HTTP/1.1 200 OK"])));
        assert!(!close_delimited(&parse(&[
            "HTTP/1.1 200 OK",
            "Content-Length: 5"
        ])));
        assert!(!close_delimited(&parse(&[
            "HTTP/1.1 200 OK",
            "Transfer-Encoding: chunked"
        ])));
        assert!(!close_delimited(&parse(&["HTTP/2 200"])));
        assert!(!close_delimited(&parse(&["HTTP/1.1 206 Partial Content"])));
    }

    #[test]
    fn strong_etag_conflict_cannot_be_overridden_by_checksum() {
        let checksum = "ab".repeat(32);
        let state = ResumeState {
            version: STATE_VERSION,
            url: String::new(),
            etag: Some("\"fixture-v1\"".into()),
            last_modified: None,
            total: Some(100),
            segmented: false,
            connections: 1,
            checksum: Some(checksum.clone()),
            completed: Vec::new(),
            synced: None,
            repr_digest: None,
            name: None,
            finishable: false,
            mismatched: false,
        };
        assert!(!state_matches(
            &state,
            &remote_with_etag(Some("\"fixture-v2\"")),
            false,
            1,
            Some(&checksum),
        ));
        assert!(state_matches(
            &state,
            &remote_with_etag(Some("\"fixture-v1\"")),
            false,
            1,
            Some(&checksum),
        ));
        assert!(state_matches(
            &state,
            &remote_with_etag(None),
            false,
            1,
            Some(&checksum),
        ));
        // Last-Modified plus length is an identity; a changed date or a disagreeing weak
        // ETag is not.
        let dated = ResumeState {
            etag: None,
            last_modified: Some("Wed, 01 Jan 2026 00:00:00 GMT".into()),
            checksum: None,
            ..state
        };
        let mut remote = remote_with_etag(None);
        remote.last_modified = dated.last_modified.clone();
        assert!(state_matches(&dated, &remote, false, 1, None));
        remote.last_modified = Some("Thu, 02 Jan 2026 00:00:00 GMT".into());
        assert!(!state_matches(&dated, &remote, false, 1, None));
        remote.last_modified = dated.last_modified.clone();
        let weak = ResumeState {
            etag: Some("W/\"a\"".into()),
            ..dated
        };
        remote.etag = Some("W/\"b\"".into());
        assert!(!state_matches(&weak, &remote, false, 1, None));
    }

    #[test]
    fn selected_video_and_subtitle_tracks_require_media_pipeline() {
        let mut request = AddRequest {
            video_format_id: Some("video-1".into()),
            ..Default::default()
        };
        assert!(request_requires_media_pipeline(&request));
        request.video_format_id = None;
        request.subtitle_tracks.push(Default::default());
        assert!(request_requires_media_pipeline(&request));
    }

    #[test]
    fn split_ranges_cover_each_byte_once() {
        assert_eq!(split_ranges(10, 3), vec![(0, 3), (4, 6), (7, 9)]);
        assert_eq!(split_ranges(2, 4), vec![(0, 0), (1, 1)]);
    }

    #[test]
    fn only_supported_network_schemes_are_accepted() {
        assert!(validate_source_url("https://example.test/file").is_ok());
        assert!(validate_source_url("ftp://example.test/file").is_ok());
        assert!(validate_source_url("file:///C:/secret.txt").is_err());
        assert!(validate_source_url("data:text/plain,secret").is_err());
    }

    #[test]
    fn content_disposition_prefers_utf8_and_handles_quoted_semicolons() {
        assert_eq!(
            disposition_name(
                "attachment; filename=plain.txt; filename*=UTF-8''rapor%20%C3%B6zel.txt"
            ),
            Some("rapor özel.txt".into())
        );
        assert_eq!(
            disposition_name("attachment; filename=\"one; two.txt\""),
            Some("one; two.txt".into())
        );
        assert_eq!(
            disposition_name("attachment; filename*=ISO-8859-1''bad"),
            None
        );
    }

    fn headers_of(lines: &[&str]) -> ResponseHeaders {
        let mut headers = ResponseHeaders::default();
        for line in lines {
            parse_header_line(&mut headers, format!("{line}\r\n").as_bytes());
        }
        headers
    }

    #[test]
    fn only_a_disposition_of_type_attachment_marks_an_attachment() {
        let attachment = |value: &str| {
            let line = format!("Content-Disposition: {value}");
            headers_of(&[line.as_str()]).attachment
        };
        assert!(attachment("attachment"));
        assert!(attachment("Attachment; filename=\"a.bin\""));
        assert!(attachment("  ATTACHMENT ;filename=a.bin"));
        assert!(!attachment("inline; filename=\"attachment\""));
        assert!(!attachment("inline"));
        assert!(!attachment("form-data; name=\"attachment\""));
        assert!(!headers_of(&["Content-Type: text/html"]).attachment);
        // A new status line starts a new answer: a redirect's disposition is not the page's.
        let mut headers = headers_of(&["HTTP/1.1 302 Found", "Content-Disposition: attachment"]);
        parse_header_line(&mut headers, b"HTTP/1.1 200 OK\r\n");
        assert!(!headers.attachment);
    }

    #[test]
    fn a_web_page_is_html_that_is_not_an_attachment() {
        assert!(is_web_page(Some("text/html"), false));
        assert!(is_web_page(Some("application/xhtml+xml"), false));
        assert!(!is_web_page(Some("text/html"), true));
        assert!(!is_web_page(Some("text/plain"), false));
        assert!(!is_web_page(Some("application/octet-stream"), false));
        assert!(!is_web_page(Some("application/vnd.apple.mpegurl"), false));
        assert!(!is_web_page(None, false));
        // The type is lowercased and cut at its parameters when the header is read.
        let page = headers_of(&["Content-Type: Text/HTML; charset=UTF-8"]);
        assert!(is_web_page(page.content_type.as_deref(), page.attachment));
    }

    #[test]
    fn a_requested_name_is_a_page_name_by_its_extension_only() {
        for name in [
            "a.htm",
            "a.html",
            "a.xhtml",
            "a.shtml",
            "a.mhtml",
            "A.HTML",
            "page (1).Htm",
            "x.y.html",
        ] {
            assert!(is_html_name(Path::new(name)), "{name}");
        }
        for name in [
            "html",
            "a.html.bin",
            "a.htmlx",
            "a.php",
            "a.pdf",
            "uc",
            "a.html ",
        ] {
            assert!(!is_html_name(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn an_automatic_address_is_a_file_only_by_the_extension_of_a_known_file_type() {
        let expects_media = |url: &str| auto_expects_media(&local_request(url.into()));
        for name in [
            "a.zip",
            "a.7z",
            "a.rar",
            "a.tar",
            "a.gz",
            "a.tgz",
            "linux-1.0.tar.xz",
            "db.sql.zst",
            "a.bz2",
            "a.lz",
            "a.lzma",
            "a.cab",
            "setup.exe",
            "SETUP.EXE",
            "a.msi",
            "a.msix",
            "a.appx",
            "tool_1.2-3_amd64.deb",
            "tool-1.2.x86_64.rpm",
            "a.apk",
            "a.dmg",
            "a.pkg",
            "a.iso",
            "a.img",
            "firmware.bin",
            "a.dat",
            "a.pdf",
            "a.docx",
            "a.xlsx",
            "a.pptx",
            "a.odt",
            "a.epub",
            "a.txt",
            "a.csv",
            "a.json",
            "a.jpg",
            "a.jpeg",
            "a.png",
            "a.gif",
            "a.webp",
            "a.svg",
            "clip.mp4",
            "a.mkv",
            "a.webm",
            "a.mp3",
            "a.m4a",
        ] {
            assert!(
                !expects_media(&format!("https://files.example/pub/{name}?token=1")),
                "{name}"
            );
        }
        for name in [
            "watch.php",
            "default.aspx",
            "page.asp",
            "index.jsp",
            "view.cgi",
            "index.cfm",
            "run.pl",
            "app.py",
            "index.html",
            "index.htm",
            "@john.doe",
            "jane.smith",
            "foo.bar",
            "archive.unknown",
            "v1.2",
            "12345",
            "",
        ] {
            assert!(
                expects_media(&format!("https://site.example/u/{name}?v=1")),
                "{name}"
            );
        }
        assert!(expects_media("https://site.example/"));
        // A name with a known extension still goes to the media tools when the options need
        // them, and a playlist's name does so whatever the options.
        let playlist = AddRequest {
            playlist: true,
            ..local_request("https://files.example/a.zip".into())
        };
        assert!(auto_expects_media(&playlist));
        assert!(expects_media("https://files.example/live/master.m3u8"));
        assert!(expects_media("https://files.example/stream/manifest.mpd"));
        assert!(!expects_media("ftp://files.example/pub/README"));
    }

    #[test]
    fn a_page_is_refused_only_for_a_redirect_and_only_when_the_server_sends_it_as_a_page() {
        let answer = |status: u32, content_type: Option<&str>, attachment: bool| ResponseHeaders {
            status,
            content_type: content_type.map(str::to_owned),
            attachment,
            ..Default::default()
        };
        let redirected = RemoteInfo {
            refuse_page: true,
            ..remote_with_etag(None)
        };
        let direct = remote_with_etag(None);
        for status in [200, 206] {
            assert!(page_refused(
                &answer(status, Some("text/html"), false),
                &redirected
            ));
            assert!(!page_refused(
                &answer(status, Some("text/html"), false),
                &direct
            ));
            assert!(!page_refused(
                &answer(status, Some("text/html"), true),
                &redirected
            ));
            assert!(!page_refused(
                &answer(status, Some("application/pdf"), false),
                &redirected
            ));
        }
        // An error status or a redirect has its own handling; a page there is not the file.
        for status in [0, 302, 403, 404, 503] {
            assert!(!page_refused(
                &answer(status, Some("text/html"), false),
                &redirected
            ));
        }
    }

    #[test]
    fn a_page_is_a_file_when_the_name_it_is_saved_under_says_so() {
        let page = |disposition: Option<&str>| ResponseHeaders {
            status: 200,
            content_type: Some("text/html".into()),
            filename: disposition.map(str::to_owned),
            ..Default::default()
        };
        let job = |name: &str| RemoteInfo {
            job_name: Some(name.to_owned()),
            ..remote_with_etag(None)
        };
        let typed = |name: &str| AddRequest {
            filename: Some(name.to_owned()),
            ..local_request("https://example.test/download".into())
        };
        let untyped = local_request("https://example.test/download".into());

        // The job's name, when no answer names the file.
        assert!(page_named_as_file(
            &untyped,
            &page(None),
            &job("report.pdf")
        ));
        assert!(page_named_as_file(&untyped, &page(None), &job("setup.EXE")));
        assert!(!page_named_as_file(&untyped, &page(None), &job("download")));
        assert!(!page_named_as_file(&untyped, &page(None), &job("v1.2")));
        assert!(!page_named_as_file(
            &untyped,
            &page(None),
            &job("page.html")
        ));
        assert!(!page_named_as_file(
            &untyped,
            &page(None),
            &job("page.mhtml")
        ));
        assert!(!page_named_as_file(
            &untyped,
            &page(None),
            &remote_with_etag(None)
        ));

        // The name the answer suggests wins over the job's name when the name is not fixed.
        assert!(page_named_as_file(
            &untyped,
            &page(Some("report.pdf")),
            &job("download")
        ));
        assert!(!page_named_as_file(
            &untyped,
            &page(Some("saved.html")),
            &job("report.pdf")
        ));
        // The probe's suggestion counts when the answer itself has none, and the answer's wins.
        let probed = RemoteInfo {
            filename: Some("report.pdf".into()),
            ..job("download")
        };
        assert!(page_named_as_file(&untyped, &page(None), &probed));
        assert!(!page_named_as_file(
            &untyped,
            &page(Some("saved.html")),
            &probed
        ));
        // A suggestion is cleaned like any file name before its extension is read.
        assert!(page_named_as_file(
            &untyped,
            &page(Some("dir\\report.pdf. ")),
            &job("download")
        ));

        // A name the user or the browser fixed ignores what the answer suggests.
        assert!(page_named_as_file(
            &typed("report.pdf"),
            &page(Some("saved.html")),
            &job("report.pdf")
        ));
        assert!(!page_named_as_file(
            &typed("saved.html"),
            &page(Some("report.pdf")),
            &job("saved.html")
        ));
        assert!(!page_named_as_file(
            &typed("download"),
            &page(Some("report.pdf")),
            &job("download")
        ));

        // Only a web page that is not an attachment is in question.
        let mut other = page(None);
        other.content_type = Some("application/pdf".into());
        assert!(!page_named_as_file(&untyped, &other, &job("report.pdf")));
        other.content_type = Some("text/html".into());
        other.attachment = true;
        assert!(!page_named_as_file(&untyped, &other, &job("report.pdf")));
        for status in [0, 302, 404, 503] {
            let mut error = page(None);
            error.status = status;
            assert!(
                !page_named_as_file(&untyped, &error, &job("report.pdf")),
                "{status}"
            );
        }
    }

    #[test]
    fn the_start_of_a_body_is_a_page_only_when_it_opens_like_one() {
        // The browser extension's relay applies the same rule to the same cases
        // (`browser/tests/relay-content.test.js`).
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../browser/tests/page-sniff-cases.json")).unwrap();
        for (group, expected) in [
            ("page", Sniffed::Page),
            ("file", Sniffed::File),
            ("undecided", Sniffed::Undecided),
        ] {
            let starts = cases[group].as_array().unwrap();
            assert!(!starts.is_empty(), "{group}");
            for start in starts {
                let start = start.as_str().unwrap();
                assert_eq!(sniff_page(start.as_bytes()), expected, "{group}: {start:?}");
            }
        }
        assert_eq!(sniff_page(&[0xFF, 0xFE, b'<']), Sniffed::File);
        assert_eq!(sniff_page(&[0xEF]), Sniffed::Undecided);
        assert_eq!(sniff_page(&[0xEF, 0xBB]), Sniffed::Undecided);
        assert_eq!(sniff_page(&[0xEF, 0xBB, 0x41]), Sniffed::File);
    }

    #[test]
    fn the_gate_decides_on_the_start_of_the_body_however_it_arrives() {
        let run = |chunks: &[&[u8]], candidate: bool| {
            let mut gate = PageGate::default();
            let mut passed = Vec::new();
            for chunk in chunks {
                match gate.take(chunk, || candidate) {
                    Taken::Held => {}
                    Taken::Page => return (true, passed),
                    Taken::Free(bytes) => passed.extend_from_slice(&bytes),
                }
            }
            match gate.finish() {
                Some(rest) => passed.extend_from_slice(&rest),
                None if gate.page => return (true, passed),
                None => {}
            }
            (false, passed)
        };
        let bytes = |text: &str| text.as_bytes().to_vec();
        // A page is stopped however its opening is cut up, and nothing of it is passed on.
        let page = b"  <!DOCTYPE html><html><body>Sign in</body></html>";
        for cut in 1..page.len() {
            let (refused, passed) = run(&[&page[..cut], &page[cut..]], true);
            assert!(refused && passed.is_empty(), "cut at {cut}");
        }
        let byte_by_byte = page.chunks(1).collect::<Vec<_>>();
        assert!(run(&byte_by_byte, true).0);
        // A file is passed on whole, whether the first bytes decide it or the end of the body does.
        for body in [
            "id,name\n1,a\n",
            "<",
            "<!doc",
            "  ",
            "<?xml version=\"1.0\"?><a/>",
        ] {
            let one = body.as_bytes().chunks(1).collect::<Vec<_>>();
            assert_eq!(run(&one, true), (false, bytes(body)), "{body:?}");
            assert_eq!(
                run(&[body.as_bytes()], true),
                (false, bytes(body)),
                "{body:?}"
            );
        }
        // A body that stays undecided is passed on once the window is full.
        let blank = " ".repeat(PAGE_SNIFF_BYTES + 10);
        let (refused, passed) = run(&[blank.as_bytes()], true);
        assert!(!refused && passed == blank.as_bytes());
        // So is a body whose XHTML prologue does not end within the window.
        let long = format!(
            "<?xml version=\"1.0\"?><!--{}--><html>",
            "x".repeat(PAGE_SNIFF_BYTES)
        );
        let (refused, passed) = run(&[long.as_bytes()], true);
        assert!(!refused && passed == long.as_bytes());
        // Nothing is looked at unless asked.
        assert_eq!(run(&[&page[..]], false), (false, page.to_vec()));
        assert_eq!(run(&[], true), (false, Vec::new()));
    }

    #[test]
    fn the_refusal_of_a_page_is_the_authorization_code_and_no_transient_failure() {
        let error = page_instead_of_file();
        assert_eq!(
            crate::error_codes::code_of_text(&error),
            Some(crate::error_codes::NET_004)
        );
        assert!(format!("{error:#}").starts_with("SSD-NET-004 "));
        assert!(
            format!("{error:#}").contains("bağlantıyı tarayıcıdan yeniden ekleyin"),
            "{error:#}"
        );
        let english = crate::i18n::with_language("en", || format!("{:#}", page_instead_of_file()));
        assert!(
            english
                .ends_with("add the link again from the browser (Download link with SSDownload)."),
            "{english}"
        );
        assert!(retry_after(&error).is_none() && http_status(&error).is_none());
        assert!(!preserves_partial(&error));
    }

    #[test]
    fn consented_session_cookies_reach_only_the_matching_same_origin_request() {
        let cookie =
            |name: &str, domain: &str, path: &str, secure: bool| crate::model::ScopedCookie {
                name: name.into(),
                value: format!("{name}-value"),
                domain: domain.into(),
                path: path.into(),
                secure,
                host_only: true,
                ..Default::default()
            };
        let request = AddRequest {
            session_cookies: vec![
                cookie("site", "example.test", "/", false),
                cookie("deep", "example.test", "/files", false),
                cookie("elsewhere", "other.test", "/", false),
                cookie("tls-only", "example.test", "/", true),
            ],
            ..Default::default()
        };
        let headers = |url: &str, origin_url: &str| {
            let current = Url::parse(url).unwrap();
            build_headers(
                &request,
                &current,
                &origin(&Url::parse(origin_url).unwrap()),
                None,
            )
            .unwrap()
            .iter()
            .map(|line| String::from_utf8_lossy(line).into_owned())
            .collect::<Vec<_>>()
        };
        assert_eq!(
            headers(
                "http://example.test/files/a.bin",
                "http://example.test/files/a.bin"
            ),
            vec!["Cookie: deep=deep-value; site=site-value".to_owned()]
        );
        assert_eq!(
            headers("https://example.test/a.bin", "https://example.test/a.bin"),
            vec!["Cookie: site=site-value; tls-only=tls-only-value".to_owned()]
        );
        // A redirect to another origin never carries the session.
        assert!(headers("http://cdn.example.test/a.bin", "http://example.test/a.bin").is_empty());
    }

    #[test]
    fn url_file_names_are_percent_decoded() {
        let name = |value: &str| url_file_name(&Url::parse(value).unwrap());
        assert_eq!(
            name("https://example.test/a/My%20Report%20%281%29.pdf?token=a%20b"),
            Some("My Report (1).pdf".into())
        );
        assert_eq!(
            name("https://example.test/%C3%BCr%C3%BCn.zip"),
            Some("ürün.zip".into())
        );
        // Parsing already percent-encodes characters typed straight into the address.
        assert_eq!(
            name("https://example.test/ürün listesi.zip"),
            Some("ürün listesi.zip".into())
        );
        // A malformed or non-UTF-8 escape keeps the segment as received.
        assert_eq!(
            name("https://example.test/100%.txt"),
            Some("100%.txt".into())
        );
        assert_eq!(
            name("https://example.test/a%FF.bin"),
            Some("a%FF.bin".into())
        );
        assert_eq!(name("https://example.test/folder/"), None);
    }

    #[test]
    fn a_redirect_never_leads_from_https_to_plain_http() {
        let secure = Url::parse("https://cdn.example/a/0.ts").unwrap();
        let plain = Url::parse("http://cdn.example/a/0.ts").unwrap();
        let followed = |current: &Url, location: &str| {
            redirected_url(current, Some(location)).map(|next| next.to_string())
        };
        assert!(followed(&secure, "http://mirror.example/0.ts").is_err());
        assert!(followed(&secure, "ftp://mirror.example/0.ts").is_err());
        assert!(redirected_url(&secure, None).is_err());
        assert_eq!(
            followed(&secure, "//mirror.example/0.ts").unwrap(),
            "https://mirror.example/0.ts"
        );
        assert_eq!(
            followed(&secure, "/b/0.ts").unwrap(),
            "https://cdn.example/b/0.ts"
        );
        assert_eq!(
            followed(&plain, "https://mirror.example/0.ts").unwrap(),
            "https://mirror.example/0.ts"
        );
        assert_eq!(
            followed(&plain, "http://mirror.example/0.ts").unwrap(),
            "http://mirror.example/0.ts"
        );
    }

    #[test]
    fn redirect_never_allows_site_credentials_to_cross_origins() {
        assert!(header_is_safe_across_origin("authorization", true));
        assert!(!header_is_safe_across_origin("authorization", false));
        assert!(!header_is_safe_across_origin("cookie", false));
        assert!(!header_is_safe_across_origin("x-site-token", false));
        assert!(header_is_safe_across_origin("accept", false));
        assert!(header_is_safe_across_origin("accept-language", false));
    }

    #[test]
    fn a_checksum_mismatch_discards_the_part_and_state_but_a_malformed_digest_keeps_them() {
        let directory = TestDirectory::new("checksum");
        let output = directory.0.join("payload.bin");
        let (part, state) = (part_path(&output), state_path(&output));
        let control = TransferControl::default();
        let code = |error: &anyhow::Error| crate::error_codes::code_of(error);
        let finalize = |checksum: &str| {
            let checksum = Some(checksum);
            finalize_part(&output, &part, &state, 7, &control, checksum, &mut |_| {})
        };

        fs::write(&part, b"payload").unwrap();
        fs::write(&state, b"{}").unwrap();
        let error = finalize(&"0".repeat(64)).unwrap_err();
        assert_eq!(code(&error), Some(crate::error_codes::TRF_003), "{error:#}");
        assert!(!part.exists() && !state.exists());
        assert!(!output.exists());
        assert_eq!(retained_bytes(&output), Some(0));

        // A checksum that is not a digest says nothing about the downloaded bytes.
        fs::write(&part, b"payload").unwrap();
        fs::write(&state, b"{}").unwrap();
        let error = finalize("not-a-digest").unwrap_err();
        assert_ne!(code(&error), Some(crate::error_codes::TRF_003), "{error:#}");
        assert!(part.exists() && state.exists());
        assert!(!output.exists());
    }

    #[test]
    fn a_changed_worker_count_does_not_turn_earlier_bytes_into_credit() {
        let control = TransferControl::default();
        control.set_speed_limit(100_000);
        // 45 000 bytes written while two workers shared the limit use up 0.9 s of a
        // 50 000 B/s share.
        let mut started = Instant::now() - Duration::from_millis(900);
        let mut cost = 0u64;
        throttle(&control, 2, &mut started, &mut cost, 45_000);

        // Alone, the same worker may write at the whole limit from now on, but the bytes
        // written earlier stay charged at the old share: another 45 000 bytes still wait
        // about 0.45 s instead of arriving at once.
        let before = Instant::now();
        throttle(&control, 1, &mut started, &mut cost, 45_000);
        assert!(
            before.elapsed() >= Duration::from_millis(400),
            "{:?}",
            before.elapsed()
        );
    }

    #[test]
    fn source_refresh_preparation_is_cancellable_and_does_not_stage_early() {
        let directory = TestDirectory::new("refresh-stage");
        let output = directory.0.join("payload.bin");
        fs::write(part_path(&output), b"x").unwrap();
        let previous = AddRequest {
            url: "https://old.example.test/payload.bin".into(),
            ..Default::default()
        };
        let old_state = ResumeState {
            version: STATE_VERSION,
            url: source_url_digest(&validate_source_url(&previous.url).unwrap()),
            etag: Some("\"stable-v1\"".into()),
            total: Some(4),
            segmented: false,
            connections: 1,
            checksum: None,
            completed: vec![ByteRange { start: 0, end: 1 }],
            last_modified: None,
            synced: None,
            repr_digest: None,
            name: None,
            finishable: false,
            mismatched: false,
        };
        write_state(&state_path(&output), &old_state).unwrap();
        let before = fs::read(state_path(&output)).unwrap();

        let network = NetworkGovernor::new(16);
        let cancelled = TransferControl::default();
        cancelled.cancel();
        assert!(
            prepare_source_refresh(&previous, &previous, &output, false, &cancelled, &network)
                .is_err()
        );
        assert_eq!(fs::read(state_path(&output)).unwrap(), before);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            assert!(request.starts_with("HEAD "));
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nETag: \"stable-v1\"\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            stream.flush().unwrap();
        });
        let next = AddRequest {
            url: format!("http://{address}/payload.bin"),
            ..Default::default()
        };
        let prepared = prepare_source_refresh(
            &previous,
            &next,
            &output,
            false,
            &TransferControl::default(),
            &network,
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(state_path(&output)).unwrap(), before);
        assert!(stage_source_refresh(&prepared).unwrap());
        let staged = read_state(&state_path(&output)).unwrap();
        assert_eq!(
            staged.url,
            source_url_digest(&validate_source_url(&next.url).unwrap())
        );
    }

    #[test]
    fn a_refused_secure_connection_is_shown_in_the_words_of_the_app_and_any_other_error_as_it_is() {
        use TlsFailure::*;
        // What libcurl reports for a certificate that Windows refuses, with the sentence Windows
        // adds in its own language.
        let refused = |code, status: &str| {
            let mut error = curl::Error::new(code);
            error.set_extra(format!(
                "schannel: {status} - Sertifika zinciri güvenilmeyen bir yetkili tarafından verildi."
            ));
            anyhow::Error::new(error).context("The HTTPS transfer failed")
        };
        let peer = curl_sys::CURLE_PEER_FAILED_VERIFICATION;
        for info in crate::i18n::LANGUAGES.iter() {
            crate::i18n::with_language(info.code, || {
                for (status, reason) in [
                    ("SEC_E_UNTRUSTED_ROOT (0x80090325)", UntrustedRoot),
                    ("SEC_E_CERT_EXPIRED (0x80090328)", Expired),
                    ("SEC_E_WRONG_PRINCIPAL (0x80090322)", WrongName),
                    ("CRYPT_E_REVOKED (0x80092010)", Revoked),
                    ("SEC_E_CERT_UNKNOWN (0x80090327)", Other),
                ] {
                    let shown = shown_error(&refused(peer, status));
                    assert_eq!(shown, reason.shown(), "{}: {status}", info.code);
                    assert!(
                        shown.starts_with("SSD-NET-002 ")
                            && shown.ends_with(reason.text())
                            && !shown.contains("Sertifika zinciri")
                            && !shown.contains("schannel"),
                        "{}: {shown}",
                        info.code
                    );
                }
            });
        }
        let timed_out = refused(
            curl_sys::CURLE_OPERATION_TIMEDOUT,
            "SEC_E_UNTRUSTED_ROOT (0x80090325)",
        );
        assert_eq!(shown_error(&timed_out), format!("{timed_out:#}"));
        let plain = anyhow!("The disk is full");
        assert_eq!(shown_error(&plain), "The disk is full");
    }

    #[test]
    fn a_failed_head_goes_on_to_the_ranged_get_only_when_a_server_that_was_reached_gave_no_answer()
    {
        let unanswered = |code, hung| head_unanswered(&curl::Error::new(code), hung);
        // The connection was made and the request went out, and nothing came back: an empty
        // reply, a reset, a request that the open connection refused, an HTTP/2 stream or
        // session that ended before the response.
        for code in [
            curl_sys::CURLE_GOT_NOTHING,
            curl_sys::CURLE_RECV_ERROR,
            curl_sys::CURLE_SEND_ERROR,
            curl_sys::CURLE_HTTP2,
            curl_sys::CURLE_HTTP2_STREAM,
        ] {
            assert!(unanswered(code, false), "curl error {code}");
        }
        // A timeout is this only when the connection was made and the server sent nothing.
        assert!(unanswered(curl_sys::CURLE_OPERATION_TIMEDOUT, true));
        assert!(!unanswered(curl_sys::CURLE_OPERATION_TIMEDOUT, false));
        // The GET would fail the same way and take as long again, whether or not a server hung.
        for code in [
            curl_sys::CURLE_COULDNT_RESOLVE_PROXY,
            curl_sys::CURLE_COULDNT_RESOLVE_HOST,
            curl_sys::CURLE_COULDNT_CONNECT,
            curl_sys::CURLE_SSL_CONNECT_ERROR,
            curl_sys::CURLE_PEER_FAILED_VERIFICATION,
            curl_sys::CURLE_ABORTED_BY_CALLBACK,
        ] {
            assert!(!unanswered(code, false), "curl error {code}");
            assert!(!unanswered(code, true), "curl error {code} after a hang");
        }
    }

    /// A server that resets the connection of a `HEAD` by closing it with the request unread, and
    /// serves the one-byte ranged `GET` that follows. Returns the address and, once the `GET` has
    /// been served, the requests the server saw.
    fn head_resetting_server() -> (SocketAddr, mpsc::Receiver<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (done, seen) = mpsc::channel();
        thread::spawn(move || {
            let mut resets = Vec::new();
            loop {
                let (mut stream, _) = listener.accept().unwrap();
                let mut first = [0u8; 5];
                let read = loop {
                    let read = stream.peek(&mut first).unwrap_or(0);
                    if read == 0 || read == first.len() {
                        break read;
                    }
                    thread::sleep(Duration::from_millis(2));
                };
                if read == 0 {
                    continue;
                }
                if &first == b"HEAD " {
                    resets.push("HEAD".to_owned());
                    drop(stream);
                    continue;
                }
                let request = read_request(&mut stream);
                response(
                    &mut stream,
                    "206 Partial Content",
                    &["Content-Range: bytes 0-0/13", "ETag: \"reset-v1\""],
                    b"x",
                );
                resets.push(request);
                done.send(resets).unwrap();
                return;
            }
        });
        (address, seen)
    }

    #[test]
    fn a_head_that_the_server_resets_goes_on_to_the_ranged_get_in_the_same_attempt() {
        let (address, seen) = head_resetting_server();
        let url = format!("http://{address}/payload.bin");

        // A `HEAD` to this server fails as a reset or a request that could not be sent, not as an
        // empty reply, which `head_dropped` in the loopback tests covers.
        let mut easy = curl::easy::Easy::new();
        easy.url(&url).unwrap();
        easy.proxy("").unwrap();
        easy.nobody(true).unwrap();
        let error = easy.perform().unwrap_err();
        assert!(
            error.is_recv_error() || error.is_send_error(),
            "curl error {error}"
        );
        assert!(head_unanswered(&error, false));

        let probed = probe_http(
            &local_request(url),
            validate_source_url(&format!("http://{address}/payload.bin")).unwrap(),
            &TransferControl::default(),
            &NetworkGovernor::new(4),
        )
        .unwrap();
        assert_eq!(probed.total, Some(13));
        assert_eq!(probed.etag.as_deref(), Some("\"reset-v1\""));
        let requests = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        // The raw `HEAD`, the probe's `HEAD` and then its ranged `GET`.
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert!(requests[2].starts_with("GET ") && requests[2].contains("Range: bytes=0-0"));
    }

    #[test]
    fn head_rejection_falls_back_to_ranged_get_and_uses_server_filename() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let payload = b"fallback-data".to_vec();
        let served = payload.clone();
        let (server_done, server_result) = mpsc::channel();
        thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                seen.push(request.clone());
                if request.starts_with("HEAD ") {
                    response(&mut stream, "405 Method Not Allowed", &[], b"");
                } else if request.contains("Range: bytes=0-0") {
                    response(
                        &mut stream,
                        "206 Partial Content",
                        &[
                            "Content-Range: bytes 0-0/13",
                            "Accept-Ranges: bytes",
                            "ETag: \"fixture-v1\"",
                        ],
                        &served[..1],
                    );
                } else {
                    response(
                        &mut stream,
                        "200 OK",
                        &[
                            "Accept-Ranges: bytes",
                            "ETag: \"fixture-v1\"",
                            "Content-Disposition: attachment; filename*=UTF-8''rapor%20%C3%B6zel.txt",
                        ],
                        &served,
                    );
                }
            }
            server_done.send(seen).unwrap();
        });

        let url = format!("http://{address}/file");
        let request = local_request(url);
        let control = TransferControl::default();
        let network = NetworkGovernor::new(16);
        let (media, prepared) = prepare_auto(&request, &control, &network).unwrap();
        assert!(!media);
        let directory = TestDirectory::new("head-fallback");
        let output = directory.0.join("chosen-name.bin");
        let result = download(
            &request,
            &output,
            &control,
            &network,
            1,
            prepared,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(fs::read(&result.path).unwrap(), payload);
        assert_eq!(
            result.path.file_name().unwrap().to_string_lossy(),
            "rapor özel.txt"
        );
        let seen = server_result.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(seen[0].starts_with("HEAD "));
        assert!(seen[1].starts_with("GET "));
        assert!(seen[1].contains("Range: bytes=0-0"));
    }

    #[test]
    fn interrupted_http_transfer_resumes_with_an_exact_range() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let payload: Vec<u8> = (0..128).collect();
        let served = payload.clone();
        let (server_done, server_result) = mpsc::channel();
        thread::spawn(move || {
            let mut requests = Vec::new();
            for index in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                requests.push(request.clone());
                match index {
                    0 | 2 => {
                        stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\nAccept-Ranges: bytes\r\nETag: \"resume-v1\"\r\nConnection: close\r\n\r\n",
                            )
                            .unwrap();
                        stream.flush().unwrap();
                    }
                    1 => {
                        stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\nAccept-Ranges: bytes\r\nETag: \"resume-v1\"\r\nConnection: close\r\n\r\n"
                            )
                            .unwrap();
                        stream.write_all(&served[..31]).unwrap();
                        stream.flush().unwrap();
                    }
                    _ => {
                        response(
                            &mut stream,
                            "206 Partial Content",
                            &["Content-Range: bytes 31-127/128", "ETag: \"resume-v1\""],
                            &served[31..],
                        );
                    }
                }
            }
            server_done.send(requests).unwrap();
        });

        let request = local_request(format!("http://{address}/resume"));
        let control = TransferControl::default();
        let network = NetworkGovernor::new(16);
        let directory = TestDirectory::new("resume");
        let output = directory.0.join("resume.bin");
        assert!(download(&request, &output, &control, &network, 1, None, &mut |_| {}).is_err());
        assert_eq!(fs::metadata(part_path(&output)).unwrap().len(), 31);
        let result = download(&request, &output, &control, &network, 1, None, &mut |_| {});
        let requests = server_result.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(result.is_ok(), "resume request sequence was {requests:#?}");
        let result = result.unwrap();
        assert_eq!(fs::read(result.path).unwrap(), payload);
        assert!(requests[3].contains("Range: bytes=31-"));
    }

    #[test]
    fn a_partial_without_any_validator_restarts_from_zero_instead_of_failing() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let payload: Vec<u8> = (0..128).collect();
        let served = payload.clone();
        let (server_done, server_result) = mpsc::channel();
        thread::spawn(move || {
            let mut requests = Vec::new();
            for index in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                requests.push(request);
                let head =
                    b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n";
                stream.write_all(head).unwrap();
                if index == 1 {
                    stream.write_all(&served[..31]).unwrap();
                } else if index == 3 {
                    stream.write_all(&served).unwrap();
                }
                stream.flush().unwrap();
            }
            server_done.send(requests).unwrap();
        });
        let request = local_request(format!("http://{address}/no-validators"));
        let control = TransferControl::default();
        let network = NetworkGovernor::new(16);
        let directory = TestDirectory::new("restart-unproven");
        let output = directory.0.join("payload.bin");
        assert!(download(&request, &output, &control, &network, 1, None, &mut |_| {}).is_err());
        assert_eq!(fs::metadata(part_path(&output)).unwrap().len(), 31);
        let result = download(&request, &output, &control, &network, 1, None, &mut |_| {}).unwrap();
        assert_eq!(fs::read(result.path).unwrap(), payload);
        let requests = server_result.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!requests[3].to_ascii_lowercase().contains("range:"));
        assert!(!part_path(&output).exists());
    }

    #[test]
    fn cross_origin_redirect_strips_credentials_during_probe_and_download() {
        let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target_address = target_listener.local_addr().unwrap();
        let (target_done, target_requests) = mpsc::channel();
        thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = target_listener.accept().unwrap();
                let request = read_request(&mut stream);
                requests.push(request);
                response(
                    &mut stream,
                    "200 OK",
                    &["Content-Type: application/octet-stream"],
                    b"safe",
                );
            }
            target_done.send(requests).unwrap();
        });

        let source_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let source_address = source_listener.local_addr().unwrap();
        let (source_done, source_request) = mpsc::channel();
        thread::spawn(move || {
            let (mut stream, _) = source_listener.accept().unwrap();
            let request = read_request(&mut stream);
            response(
                &mut stream,
                "302 Found",
                &[&format!("Location: http://{target_address}/target")],
                b"",
            );
            source_done.send(request).unwrap();
        });

        let mut request = local_request(format!("http://{source_address}/source"));
        request
            .headers
            .insert("Authorization".into(), "Bearer secret".into());
        request
            .headers
            .insert("Cookie".into(), "sid=private".into());
        request
            .headers
            .insert("X-Site-Token".into(), "do-not-forward".into());
        request.headers.insert("Accept".into(), "*/*".into());
        let control = TransferControl::default();
        let network = NetworkGovernor::new(16);
        let (_media, prepared) = prepare_auto(&request, &control, &network).unwrap();
        let directory = TestDirectory::new("redirect-headers");
        let result = download(
            &request,
            &directory.0.join("redirect.bin"),
            &control,
            &network,
            1,
            prepared,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(fs::read(result.path).unwrap(), b"safe");

        let source = source_request.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(source.contains("Authorization: Bearer secret"));
        let target = target_requests
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        for request in target {
            let lower = request.to_ascii_lowercase();
            assert!(!lower.contains("authorization:"));
            assert!(!lower.contains("cookie:"));
            assert!(!lower.contains("x-site-token:"));
            assert!(lower.contains("accept: */*"));
        }
    }

    #[test]
    fn stable_large_resource_downloads_exactly_once_per_range_then_merges() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let payload: Vec<u8> = (0..(MIN_SEGMENT_SIZE * 2 + 257))
            .map(|index| (index % 251) as u8)
            .collect();
        let total = payload.len();
        let served = std::sync::Arc::new(payload.clone());
        let (server_done, server_requests) = mpsc::channel();
        thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                if request.starts_with("HEAD ") {
                    stream
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: \"segmented-v1\"\r\nConnection: close\r\n\r\n"
                            )
                            .as_bytes(),
                        )
                        .unwrap();
                    stream.flush().unwrap();
                } else {
                    let value = request
                        .lines()
                        .find(|line| line.to_ascii_lowercase().starts_with("range:"))
                        .expect("ranged request")
                        .split_once(':')
                        .unwrap()
                        .1
                        .trim()
                        .strip_prefix("bytes=")
                        .unwrap();
                    let (start, end) = value.split_once('-').unwrap();
                    let start: usize = start.parse().unwrap();
                    let end: usize = if end.is_empty() {
                        total - 1
                    } else {
                        end.parse().unwrap()
                    };
                    assert!(start <= end && end < total);
                    response(
                        &mut stream,
                        "206 Partial Content",
                        &[
                            &format!("Content-Range: bytes {start}-{end}/{total}"),
                            "Accept-Ranges: bytes",
                            "ETag: \"segmented-v1\"",
                        ],
                        &served[start..=end],
                    );
                }
                requests.push(request);
            }
            server_done.send(requests).unwrap();
        });

        let request = local_request(format!("http://{address}/large"));
        let control = TransferControl::default();
        let network = NetworkGovernor::new(16);
        let (_media, prepared) = prepare_auto(&request, &control, &network).unwrap();
        let directory = TestDirectory::new("segmented");
        let output = directory.0.join("large.bin");
        let result = download(
            &request,
            &output,
            &control,
            &network,
            2,
            prepared,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(fs::read(result.path).unwrap(), payload);
        assert!(!part_path(&output).exists());
        assert!(!segment_path(&output, 0).exists());
        assert!(!segment_path(&output, 1).exists());
        let requests = server_requests
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.starts_with("HEAD "))
                .count(),
            1
        );
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.contains("Range:"))
                .count(),
            3
        );
    }

    #[test]
    fn a_failed_range_does_not_hang_the_scheduler_while_another_worker_keeps_reporting() {
        fn serve(stream: &mut TcpStream, payload: &[u8]) {
            let request = read_request(stream);
            let total = payload.len();
            if request.starts_with("HEAD ") {
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: \"range-failure-v1\"\r\nConnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .unwrap();
                return;
            }
            let Some(range) = request
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("range:"))
                .map(|line| line.split_once(':').unwrap().1.trim().to_owned())
            else {
                response(
                    stream,
                    "200 OK",
                    &["Accept-Ranges: bytes", "ETag: \"range-failure-v1\""],
                    payload,
                );
                return;
            };
            let (start, end) = range
                .strip_prefix("bytes=")
                .and_then(|value| value.split_once('-'))
                .unwrap();
            let start: usize = start.parse().unwrap();
            let end: usize = end.parse().unwrap();
            if start == 0 && end > 0 {
                response(stream, "416 Range Not Satisfiable", &[], b"");
                return;
            }
            let body = &payload[start..=end];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{total}\r\nAccept-Ranges: bytes\r\nETag: \"range-failure-v1\"\r\nConnection: close\r\n\r\n",
                body.len()
            );
            if stream.write_all(head.as_bytes()).is_err() {
                return;
            }
            // Every range after the first is served slowly, so its worker keeps reporting
            // progress long after the first range has already failed.
            for chunk in body.chunks(32 * 1024) {
                if stream.write_all(chunk).is_err() {
                    return;
                }
                if start > 0 {
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..MIN_SEGMENT_SIZE * 3)
                .map(|index| (index % 251) as u8)
                .collect(),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let server = {
            let payload = payload.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            let payload = payload.clone();
                            thread::spawn(move || serve(&mut stream, &payload));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        let directory = TestDirectory::new("range-failure");
        let output = directory.0.join("large.bin");
        let (finished, outcome) = mpsc::channel();
        {
            let output = output.clone();
            thread::spawn(move || {
                let result = download(
                    &local_request(format!("http://{address}/large")),
                    &output,
                    &TransferControl::default(),
                    &NetworkGovernor::new(16),
                    2,
                    None,
                    &mut |_| {},
                )
                .map(|result| fs::read(result.path).unwrap())
                .map_err(|error| format!("{error:#}"));
                let _ = finished.send(result);
            });
        }
        let outcome = outcome
            .recv_timeout(Duration::from_secs(30))
            .expect("the segmented scheduler hung after one range failed");
        stop.store(true, Ordering::Release);
        server.join().unwrap();
        assert_eq!(outcome.unwrap(), *payload);
    }

    /// How the server answers the lease that waits for the other lease to write.
    #[derive(Clone, Copy, Debug)]
    enum LateAnswer {
        Rejected,
        Ignored,
        Changed,
    }

    /// One of two leases streams; the other is answered only after the first has written some
    /// bytes, and then discards the ranges. Nothing records those bytes, because no cycle can
    /// start, so the download has to fall back to one connection and finish in one attempt.
    fn a_discarded_range_leaves_the_bytes_of_the_other_lease_unrecorded(late: LateAnswer) {
        fn serve(stream: &mut TcpStream, payload: &[u8], streamed: &AtomicBool, late: LateAnswer) {
            let request = read_request(stream);
            let total = payload.len();
            if request.starts_with("HEAD ") {
                let _ = stream.write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: \"discard-v1\"\r\nConnection: close\r\n\r\n").as_bytes(),
                );
                return;
            }
            let Some(range) = request
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("range:"))
                .map(|line| line.split_once(':').unwrap().1.trim().to_owned())
            else {
                let _ = stream.write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: \"discard-v1\"\r\nConnection: close\r\n\r\n").as_bytes(),
                );
                let _ = stream.write_all(payload);
                return;
            };
            let (start, end) = range
                .strip_prefix("bytes=")
                .and_then(|value| value.split_once('-'))
                .unwrap();
            let start: usize = start.parse().unwrap();
            let end: usize = end.parse().unwrap();
            let (status, etag, body) = if start > 0 {
                let deadline = Instant::now() + Duration::from_secs(20);
                while !streamed.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                match late {
                    LateAnswer::Rejected => {
                        let _ = stream.write_all(
                            b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        return;
                    }
                    LateAnswer::Ignored => {
                        let _ = stream.write_all(
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: \"discard-v1\"\r\nConnection: close\r\n\r\n").as_bytes(),
                        );
                        let _ = stream.write_all(payload);
                        return;
                    }
                    LateAnswer::Changed => {
                        ("206 Partial Content", "discard-v2", &payload[start..=end])
                    }
                }
            } else {
                ("206 Partial Content", "discard-v1", &payload[start..=end])
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{total}\r\nAccept-Ranges: bytes\r\nETag: \"{etag}\"\r\nConnection: close\r\n\r\n",
                body.len()
            );
            if stream.write_all(head.as_bytes()).is_err() {
                return;
            }
            for chunk in body.chunks(32 * 1024) {
                if stream.write_all(chunk).is_err() {
                    return;
                }
                // The first lease streams slowly; the probe is one byte.
                if end > 0 {
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..MIN_SEGMENT_SIZE * 3)
                .map(|index| (index % 251) as u8)
                .collect(),
        );
        let streamed = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let server = {
            let (payload, streamed, stop) = (payload.clone(), streamed.clone(), stop.clone());
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            let (payload, streamed) = (payload.clone(), streamed.clone());
                            thread::spawn(move || serve(&mut stream, &payload, &streamed, late));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        let directory = TestDirectory::new("discarded-range");
        let output = directory.0.join("large.bin");
        let (finished, outcome) = mpsc::channel();
        {
            let (output, streamed) = (output.clone(), streamed.clone());
            thread::spawn(move || {
                // No cycle can start, so only the end of the attempt could record the bytes.
                TEST_CADENCE.with(|cadence| {
                    cadence.set(Some(Cadence {
                        interval: Duration::from_secs(3600),
                        bytes: u64::MAX,
                    }))
                });
                let control = TransferControl::default();
                let result = download(
                    &local_request(format!("http://{address}/large")),
                    &output,
                    &control,
                    &NetworkGovernor::new(16),
                    2,
                    None,
                    &mut |progress| {
                        if progress.downloaded >= 256 * 1024 {
                            streamed.store(true, Ordering::Release);
                        }
                    },
                )
                .map(|result| fs::read(result.path).unwrap())
                .map_err(|error| format!("{error:#}"));
                let _ = finished.send((result, control.restarted()));
            });
        }
        let (outcome, restarted) = outcome
            .recv_timeout(Duration::from_secs(60))
            .expect("the segmented scheduler hung after a range was discarded");
        stop.store(true, Ordering::Release);
        server.join().unwrap();
        assert_eq!(
            outcome.unwrap_or_else(|error| panic!("{late:?}: {error}")),
            *payload,
            "{late:?}"
        );
        // A recorded range would have kept the one-connection fallback from running and made the
        // download start over from byte zero instead.
        assert!(!restarted, "{late:?}: the download started over");
    }

    #[test]
    fn a_rejected_range_does_not_record_what_the_other_lease_wrote() {
        a_discarded_range_leaves_the_bytes_of_the_other_lease_unrecorded(LateAnswer::Rejected);
    }

    #[test]
    fn an_ignored_range_does_not_record_what_the_other_lease_wrote() {
        a_discarded_range_leaves_the_bytes_of_the_other_lease_unrecorded(LateAnswer::Ignored);
    }

    #[test]
    fn a_changed_source_does_not_record_what_the_other_lease_wrote() {
        a_discarded_range_leaves_the_bytes_of_the_other_lease_unrecorded(LateAnswer::Changed);
    }

    #[test]
    fn a_gateway_error_on_a_later_range_is_a_retryable_http_status_not_a_range_rejection() {
        // 522 stands for the proxy and CDN statuses (520-524) that no fixed list names.
        for (status, line) in [(502, "502 Bad Gateway"), (522, "522 Connection Timed Out")] {
            later_range_server_error_keeps_the_recorded_range(status, line);
        }
    }

    /// Returns the progress the download reported.
    fn later_range_server_error_keeps_the_recorded_range(
        status: u32,
        line: &'static str,
    ) -> Vec<TransferProgress> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..MIN_SEGMENT_SIZE * 3)
                .map(|index| (index % 251) as u8)
                .collect(),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let server = {
            let payload = payload.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            let payload = payload.clone();
                            thread::spawn(move || {
                                let request = read_request(&mut stream);
                                let total = payload.len();
                                if request.starts_with("HEAD ") {
                                    let _ = stream.write_all(
                                        format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: \"gateway-v1\"\r\nConnection: close\r\n\r\n").as_bytes(),
                                    );
                                    return;
                                }
                                let range = request
                                    .lines()
                                    .find(|line| line.to_ascii_lowercase().starts_with("range:"))
                                    .and_then(|line| {
                                        line.split_once("bytes=").map(|v| v.1.trim().to_owned())
                                    })
                                    .expect("ranged request");
                                let (start, end) = range.split_once('-').unwrap();
                                let (start, end): (usize, usize) =
                                    (start.parse().unwrap(), end.parse().unwrap());
                                if start > 0 {
                                    // The first range has finished and been recorded by now.
                                    thread::sleep(Duration::from_millis(400));
                                    let _ = stream.write_all(
                                        format!("HTTP/1.1 {line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes(),
                                    );
                                    return;
                                }
                                let body = &payload[start..=end];
                                let _ = stream.write_all(
                                    format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{total}\r\nETag: \"gateway-v1\"\r\nConnection: close\r\n\r\n", body.len()).as_bytes(),
                                );
                                let _ = stream.write_all(body);
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        let directory = TestDirectory::new(&format!("range-gateway-{status}"));
        let output = directory.0.join("large.bin");
        let mut events = Vec::new();
        let error = download(
            &local_request(format!("http://{address}/large")),
            &output,
            &TransferControl::default(),
            &NetworkGovernor::new(16),
            2,
            None,
            &mut |event| events.push(event),
        )
        .unwrap_err();
        stop.store(true, Ordering::Release);
        server.join().unwrap();
        assert_eq!(http_status(&error), Some(status), "{error:#}");
        assert!(!preserves_partial(&error), "{error:#}");
        // The first range was durably recorded, so the retry resumes instead of restarting.
        let state = read_state(&state_path(&output)).unwrap();
        assert_eq!(
            state.completed,
            vec![ByteRange {
                start: 0,
                end: MIN_SEGMENT_SIZE * 3 / 2
            }]
        );
        events
    }

    #[test]
    fn a_retry_notice_is_reported_at_once_with_the_ranges_of_the_last_report() {
        // A 503 is retried by the range scheduler, which says so before it waits.
        let events = later_range_server_error_keeps_the_recorded_range(
            503,
            "503 Service Unavailable\r\nRetry-After: 1",
        );
        let at = events
            .iter()
            .position(|event| {
                event.phase.contains("retrying in") || event.phase.contains("yeniden denenecek")
            })
            .unwrap_or_else(|| {
                let phases: Vec<&str> = events.iter().map(|event| event.phase.as_str()).collect();
                panic!("no retry notice in {phases:?}")
            });
        let notice = &events[at];
        assert_eq!((notice.speed, notice.eta), (0, None), "{notice:?}");
        let last = events[..at]
            .iter()
            .rev()
            .find_map(|event| event.ranges.as_ref())
            .expect("a report before the notice");
        // Every 200 ms report builds its own ranges; a notice made at once shows the last ones.
        assert!(
            notice
                .ranges
                .as_ref()
                .is_some_and(|ranges| Arc::ptr_eq(ranges, last)),
            "{notice:?}"
        );
    }

    #[test]
    fn cancellation_stops_an_in_progress_http_download_and_preserves_the_part() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let payload = vec![0x5a; 512 * 1024];
        thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let _request = read_request(&mut stream);
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 524288\r\nAccept-Ranges: bytes\r\nETag: \"cancel-v1\"\r\nConnection: close\r\n\r\n",
                    )
                    .unwrap();
                stream.flush().unwrap();
                if index == 0 {
                    continue;
                }
                for chunk in payload.chunks(16 * 1024) {
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                    let _ = stream.flush();
                    thread::sleep(Duration::from_millis(20));
                }
            }
        });

        let request = local_request(format!("http://{address}/cancel"));
        let control = TransferControl::default();
        let network = NetworkGovernor::new(16);
        let cancel = control.clone();
        let directory = TestDirectory::new("cancel");
        let output = directory.0.join("cancel.bin");
        let error = download(
            &request,
            &output,
            &control,
            &network,
            1,
            None,
            &mut |progress| {
                if progress.downloaded > 0 {
                    cancel.cancel();
                }
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("durduruldu"));
        assert!(fs::metadata(part_path(&output)).unwrap().len() > 0);
        assert!(!output.exists());
    }

    fn patterned(length: u64) -> Vec<u8> {
        (0..length).map(|index| (index % 251) as u8).collect()
    }

    /// Serves one payload over HTTP with `HEAD`, ranged and plain `GET`, on a fresh
    /// connection per request, until it is dropped. A server without ranges answers every
    /// `GET` with the whole payload.
    struct PayloadServer {
        address: SocketAddr,
        requests: Arc<Mutex<Vec<String>>>,
        payload: Arc<Mutex<Arc<Vec<u8>>>>,
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl PayloadServer {
        fn start(payload: Vec<u8>, etag: &'static str) -> Self {
            Self::start_with(payload, etag, true)
        }

        fn start_with(payload: Vec<u8>, etag: &'static str, ranges: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let payload = Arc::new(Mutex::new(Arc::new(payload)));
            let stop = Arc::new(AtomicBool::new(false));
            let thread = {
                let (requests, payload, stop) = (requests.clone(), payload.clone(), stop.clone());
                thread::spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                stream.set_nonblocking(false).unwrap();
                                let body = payload.lock().unwrap().clone();
                                let requests = requests.clone();
                                thread::spawn(move || {
                                    serve_payload(&mut stream, &body, etag, ranges, &requests)
                                });
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            Self {
                address,
                requests,
                payload,
                stop,
                thread: Some(thread),
            }
        }

        fn url(&self) -> String {
            format!("http://{}/payload.bin", self.address)
        }

        fn serve(&self, payload: Vec<u8>) {
            *self.payload.lock().unwrap() = Arc::new(payload);
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for PayloadServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn serve_payload(
        stream: &mut TcpStream,
        payload: &[u8],
        etag: &str,
        ranges: bool,
        requests: &Mutex<Vec<String>>,
    ) {
        let request = read_request(stream);
        requests.lock().unwrap().push(request.clone());
        let total = payload.len();
        let accepts = if ranges {
            "Accept-Ranges: bytes\r\n"
        } else {
            ""
        };
        let identity = format!("{accepts}ETag: {etag}\r\nConnection: close\r\n");
        if request.starts_with("HEAD ") {
            let _ = stream.write_all(
                format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n{identity}\r\n").as_bytes(),
            );
            return;
        }
        let range = request
            .lines()
            .filter(|_| ranges)
            .find(|line| line.to_ascii_lowercase().starts_with("range:"))
            .and_then(|line| line.split_once("bytes="))
            .and_then(|(_, value)| value.trim().split_once('-'));
        let (head, body) = match range {
            Some((start, end)) => {
                let start: usize = start.parse().unwrap();
                let end: usize = end.parse().unwrap_or(total - 1);
                (
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{total}\r\n{identity}\r\n",
                        end - start + 1
                    ),
                    &payload[start..=end],
                )
            }
            None => (
                format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n{identity}\r\n"),
                payload,
            ),
        };
        if stream.write_all(head.as_bytes()).is_ok() {
            let _ = stream.write_all(body);
        }
    }

    /// A segmented-download state as a previous run would have left it.
    fn segmented_state(
        url: &str,
        etag: &str,
        total: u64,
        completed: Vec<ByteRange>,
    ) -> ResumeState {
        ResumeState {
            version: STATE_VERSION,
            url: source_url_digest(&Url::parse(url).unwrap()),
            etag: Some(etag.into()),
            last_modified: None,
            total: Some(total),
            segmented: true,
            connections: 2,
            checksum: None,
            completed,
            synced: None,
            repr_digest: None,
            name: None,
            finishable: false,
            mismatched: false,
        }
    }

    #[test]
    fn a_segmented_state_without_its_full_sparse_file_restarts_instead_of_failing_forever() {
        let payload = patterned(MIN_SEGMENT_SIZE * 2 + 257);
        let total = payload.len() as u64;
        let server = PayloadServer::start(payload.clone(), "\"sparse-v1\"");
        let request = local_request(server.url());
        for (label, existing_part) in [("missing", None), ("short", Some(10usize))] {
            let directory = TestDirectory::new(&format!("sparse-{label}"));
            let output = directory.0.join("large.bin");
            write_state(
                &state_path(&output),
                &segmented_state(
                    &request.url,
                    "\"sparse-v1\"",
                    total,
                    vec![ByteRange {
                        start: 0,
                        end: 1024,
                    }],
                ),
            )
            .unwrap();
            if let Some(length) = existing_part {
                fs::write(part_path(&output), vec![0u8; length]).unwrap();
            }
            let result = download(
                &request,
                &output,
                &TransferControl::default(),
                &NetworkGovernor::new(16),
                2,
                None,
                &mut |_| {},
            )
            .unwrap_or_else(|error| panic!("{label} sparse file: {error:#}"));
            assert_eq!(fs::read(result.path).unwrap(), payload, "{label}");
            assert!(!part_path(&output).exists() && !state_path(&output).exists());
        }
    }

    #[test]
    fn a_part_without_a_state_record_restarts_instead_of_failing_forever() {
        // A crash after the sparse file was created and before the first state write.
        let payload = patterned(MIN_SEGMENT_SIZE * 2 + 257);
        let server = PayloadServer::start(payload.clone(), "\"orphan-v1\"");
        let directory = TestDirectory::new("orphan-part");
        let output = directory.0.join("large.bin");
        let orphan = File::create(part_path(&output)).unwrap();
        orphan.set_len(payload.len() as u64).unwrap();
        drop(orphan);
        let result = download(
            &local_request(server.url()),
            &output,
            &TransferControl::default(),
            &NetworkGovernor::new(16),
            2,
            None,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(fs::read(result.path).unwrap(), payload);
        assert!(!part_path(&output).exists() && !state_path(&output).exists());
    }

    #[test]
    fn a_retry_after_a_checksum_mismatch_downloads_the_file_again() {
        let good: Vec<u8> = (0..128).collect();
        let mut corrupt = good.clone();
        corrupt[5] ^= 0xff;
        let server = PayloadServer::start(corrupt, "\"digest-v1\"");
        let mut request = local_request(server.url());
        request.checksum = Some(hex::encode(Sha256::digest(&good)));
        let control = TransferControl::default();
        let network = NetworkGovernor::new(16);
        let directory = TestDirectory::new("digest-retry");
        let output = directory.0.join("payload.bin");

        let error =
            download(&request, &output, &control, &network, 1, None, &mut |_| {}).unwrap_err();
        assert_eq!(
            crate::error_codes::code_of(&error),
            Some(crate::error_codes::TRF_003),
            "{error:#}"
        );
        assert!(!part_path(&output).exists() && !state_path(&output).exists());

        server.serve(good.clone());
        let result = download(&request, &output, &control, &network, 1, None, &mut |_| {}).unwrap();
        assert_eq!(fs::read(result.path).unwrap(), good);
        let body_requests = server
            .requests()
            .iter()
            .filter(|request| request.starts_with("GET "))
            .count();
        assert_eq!(body_requests, 2);
    }

    #[test]
    fn a_single_remaining_range_may_use_the_whole_speed_limit() {
        let payload = patterned(MIN_SEGMENT_SIZE * 4);
        let total = payload.len() as u64;
        let server = PayloadServer::start(payload.clone(), "\"limit-v1\"");
        let request = local_request(server.url());
        let directory = TestDirectory::new("limit-tail");
        let output = directory.0.join("large.bin");
        // Everything but the last 2 MiB is already durable, so one of four planned
        // connections downloads the tail.
        let done = total - MIN_SEGMENT_SIZE;
        let mut part = File::create(part_path(&output)).unwrap();
        part.write_all(&payload[..done as usize]).unwrap();
        part.set_len(total).unwrap();
        drop(part);
        let mut state = segmented_state(
            &request.url,
            "\"limit-v1\"",
            total,
            vec![ByteRange {
                start: 0,
                end: done,
            }],
        );
        state.connections = 4;
        write_state(&state_path(&output), &state).unwrap();

        let control = TransferControl::default();
        control.set_speed_limit(MIN_SEGMENT_SIZE);
        let started = Instant::now();
        let result = download(
            &request,
            &output,
            &control,
            &NetworkGovernor::new(16),
            4,
            None,
            &mut |_| {},
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(fs::read(result.path).unwrap(), payload);
        // 2 MiB at 2 MiB/s: never faster than the limit.
        assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
        // The one worker that is left divides the limit by itself, not by the four connections
        // planned.
        let widest = control.paced_by.lock().unwrap().iter().copied().max();
        assert_eq!(widest, Some(1), "the limit was divided by {widest:?}");
    }

    /// Every report that lists ranges lists them sorted, apart, inside the file and adding
    /// up to the bytes it reports downloaded.
    fn check_ranges(events: &[TransferProgress], total: u64) {
        for event in events {
            let Some(ranges) = &event.ranges else {
                continue;
            };
            assert_eq!(event.resumable, Some(true), "{event:?}");
            assert!(
                ranges
                    .iter()
                    .all(|&(start, end)| start < end && end <= total),
                "{ranges:?}"
            );
            assert!(
                ranges.windows(2).all(|pair| pair[0].1 < pair[1].0),
                "{ranges:?}"
            );
            let written: u64 = ranges.iter().map(|&(start, end)| end - start).sum();
            assert_eq!(written, event.downloaded, "{ranges:?}");
        }
    }

    #[test]
    fn more_pieces_than_the_bar_shows_are_joined_across_their_narrowest_gaps() {
        // 1000 pieces of 500 bytes, each gap a different width (7919 and 1009 are coprime).
        let mut pieces = Vec::new();
        let mut gaps = Vec::new();
        let mut at = 0u64;
        for index in 0..1000u64 {
            pieces.push(ByteRange {
                start: at,
                end: at + 500,
            });
            let gap = 1 + index * 7919 % 1009;
            gaps.push((at + 500, at + 500 + gap));
            at += 500 + gap;
        }
        gaps.pop();
        // Given out of order and with a piece that is already inside another.
        pieces.reverse();
        pieces.push(ByteRange { start: 10, end: 20 });
        let shown = shown_ranges(pieces.clone());

        assert_eq!(shown.len(), SHOWN_RANGES);
        assert!(
            shown.windows(2).all(|pair| pair[0].1 < pair[1].0),
            "sorted and apart"
        );
        for piece in &pieces {
            assert!(
                shown
                    .iter()
                    .any(|&(start, end)| start <= piece.start && piece.end <= end),
                "{piece:?} is covered"
            );
        }
        let left: Vec<(u64, u64)> = shown
            .windows(2)
            .map(|pair| (pair[0].1, pair[1].0))
            .collect();
        gaps.sort_by_key(|&(start, end)| std::cmp::Reverse(end - start));
        let mut widest = gaps[..SHOWN_RANGES - 1].to_vec();
        widest.sort();
        assert_eq!(left, widest, "only the widest gaps stay open");
    }

    #[test]
    fn a_segmented_download_reports_where_its_bytes_are() {
        let payload = patterned(MIN_SEGMENT_SIZE * 4);
        let total = payload.len() as u64;
        let server = PayloadServer::start(payload.clone(), "\"ranges-v1\"");
        let directory = TestDirectory::new("ranges-shown");
        let output = directory.0.join("large.bin");
        let control = TransferControl::default();
        // Slow enough for reports while the leases are written.
        control.set_speed_limit(total);
        let mut events = Vec::new();
        let result = download(
            &local_request(server.url()),
            &output,
            &control,
            &NetworkGovernor::new(16),
            4,
            None,
            &mut |event| events.push(event),
        )
        .unwrap();
        assert_eq!(fs::read(result.path).unwrap(), payload);
        check_ranges(&events, total);
        assert!(
            events
                .iter()
                .any(|event| event.ranges.as_ref().is_some_and(|ranges| ranges.len() > 1)),
            "no report showed the leases apart: {events:#?}"
        );
        let last = events.last().unwrap();
        assert_eq!(last.ranges.as_deref(), Some(&[(0, total)][..]));
    }

    #[test]
    fn a_download_from_a_server_without_ranges_reports_no_ranges_and_no_resume() {
        let payload = patterned(MIN_SEGMENT_SIZE * 2);
        let server = PayloadServer::start_with(payload.clone(), "\"whole-v1\"", false);
        let directory = TestDirectory::new("ranges-none");
        let output = directory.0.join("whole.bin");
        let mut events = Vec::new();
        let result = download(
            &local_request(server.url()),
            &output,
            &TransferControl::default(),
            &NetworkGovernor::new(16),
            4,
            None,
            &mut |event| events.push(event),
        )
        .unwrap();
        assert_eq!(fs::read(result.path).unwrap(), payload);
        assert!(!events.is_empty());
        for event in &events {
            assert!(event.ranges.is_none(), "{event:?}");
            assert_eq!(event.resumable, Some(false), "{event:?}");
        }
    }

    #[test]
    fn a_source_with_ranges_but_no_identity_reports_that_its_bytes_are_not_kept() {
        // Ranges, but only a weak ETag and no Last-Modified: a later attempt cannot prove
        // that the part file still belongs to this source, so it starts over.
        let payload = patterned(MIN_SEGMENT_SIZE * 2);
        let server = PayloadServer::start(payload.clone(), "W/\"weak-v1\"");
        let directory = TestDirectory::new("ranges-no-identity");
        let output = directory.0.join("weak.bin");
        let mut events = Vec::new();
        let result = download(
            &local_request(server.url()),
            &output,
            &TransferControl::default(),
            &NetworkGovernor::new(16),
            4,
            None,
            &mut |event| events.push(event),
        )
        .unwrap();
        assert_eq!(fs::read(result.path).unwrap(), payload);
        assert!(
            server
                .requests()
                .iter()
                .any(|request| request.to_ascii_lowercase().contains("range: bytes=")),
            "the server was asked for a range"
        );
        assert!(!events.is_empty());
        for event in &events {
            assert_eq!(event.resumable, Some(false), "{event:?}");
        }
    }

    #[test]
    fn a_resumed_download_shows_the_bytes_it_kept_in_every_report() {
        let payload = patterned(MIN_SEGMENT_SIZE * 4);
        let total = payload.len() as u64;
        let server = PayloadServer::start(payload.clone(), "\"kept-v1\"");
        let request = local_request(server.url());
        let directory = TestDirectory::new("ranges-kept");
        let output = directory.0.join("large.bin");
        let kept = MIN_SEGMENT_SIZE + 4096;
        let mut part = File::create(part_path(&output)).unwrap();
        part.write_all(&payload[..kept as usize]).unwrap();
        part.set_len(total).unwrap();
        drop(part);
        let mut state = segmented_state(
            &request.url,
            "\"kept-v1\"",
            total,
            vec![ByteRange {
                start: 0,
                end: kept,
            }],
        );
        state.connections = 4;
        write_state(&state_path(&output), &state).unwrap();
        let control = TransferControl::default();
        // Slow enough for reports while the rest is written.
        control.set_speed_limit(total);
        let mut events = Vec::new();
        let result = download(
            &request,
            &output,
            &control,
            &NetworkGovernor::new(16),
            4,
            None,
            &mut |event| events.push(event),
        )
        .unwrap();
        assert_eq!(fs::read(result.path).unwrap(), payload);
        check_ranges(&events, total);
        let (last, running) = events.split_last().unwrap();
        assert_eq!(last.ranges.as_deref(), Some(&[(0, total)][..]));
        assert!(
            running.iter().any(|event| event.ranges.is_some()),
            "no report while the download ran: {events:#?}"
        );
        for event in events.iter().filter(|event| event.ranges.is_some()) {
            let ranges = event.ranges.as_deref().unwrap();
            assert!(
                ranges
                    .first()
                    .is_some_and(|&(start, end)| start == 0 && end >= kept),
                "a report does not show the kept bytes: {event:?}"
            );
        }
    }

    struct FtpBehavior {
        modification_time: bool,
        resume: bool,
        /// Ends the first transfer after this many bytes.
        cut_first_transfer: Option<usize>,
        /// What `SIZE` answers when it should differ from the length of the file.
        reported_size: Option<u64>,
    }

    /// A scripted FTP server on loopback: anonymous login, passive transfers, and the
    /// optional `MDTM` and `REST` commands.
    struct FtpFixture {
        address: SocketAddr,
        commands: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl FtpFixture {
        fn start(payload: Vec<u8>, behavior: FtpBehavior) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let commands = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let payload = Arc::new(payload);
            let behavior = Arc::new((
                behavior.modification_time,
                behavior.resume,
                Mutex::new(behavior.cut_first_transfer),
                behavior.reported_size.unwrap_or(payload.len() as u64),
            ));
            let thread = {
                let (commands, stop) = (commands.clone(), stop.clone());
                thread::spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                stream.set_nonblocking(false).unwrap();
                                let (payload, behavior, commands) =
                                    (payload.clone(), behavior.clone(), commands.clone());
                                thread::spawn(move || {
                                    ftp_session(stream, &payload, &behavior, &commands)
                                });
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            Self {
                address,
                commands,
                stop,
                thread: Some(thread),
            }
        }

        fn url(&self) -> String {
            format!("ftp://{}/payload.bin", self.address)
        }

        fn commands(&self) -> Vec<String> {
            self.commands.lock().unwrap().clone()
        }
    }

    impl Drop for FtpFixture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn ftp_session(
        stream: TcpStream,
        payload: &[u8],
        behavior: &(bool, bool, Mutex<Option<usize>>, u64),
        commands: &Mutex<Vec<String>>,
    ) {
        let (modification_time, resume, cut_first_transfer, reported_size) = behavior;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let mut send = |line: &str| {
            let _ = writer.write_all(format!("{line}\r\n").as_bytes());
        };
        send("220 fixture ready");
        let mut data_listener = None;
        let mut rest = 0usize;
        let mut line = String::new();
        loop {
            line.clear();
            if !matches!(reader.read_line(&mut line), Ok(read) if read > 0) {
                return;
            }
            let command = line.trim_end().to_owned();
            commands.lock().unwrap().push(command.clone());
            let (verb, argument) = command.split_once(' ').unwrap_or((command.as_str(), ""));
            match verb.to_ascii_uppercase().as_str() {
                "USER" => send("230 logged in"),
                "PWD" => send("257 \"/\" is the current directory"),
                "CWD" => send("250 directory changed"),
                "TYPE" => send("200 type set"),
                "MDTM" if *modification_time => send("213 20260101000000"),
                "SIZE" => send(&format!("213 {reported_size}")),
                "REST" if *resume => {
                    rest = argument.parse().unwrap();
                    send("350 restarting");
                }
                "EPSV" => {
                    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                    let port = listener.local_addr().unwrap().port();
                    data_listener = Some(listener);
                    send(&format!("229 Entering Extended Passive Mode (|||{port}|)"));
                }
                "RETR" => {
                    let Some(listener) = data_listener.take() else {
                        send("425 no data connection");
                        continue;
                    };
                    send("150 opening data connection");
                    let (mut data, _) = listener.accept().unwrap();
                    let body = &payload[rest.min(payload.len())..];
                    match cut_first_transfer.lock().unwrap().take() {
                        Some(length) => {
                            let _ = data.write_all(&body[..length.min(body.len())]);
                            drop(data);
                            send("426 transfer aborted");
                        }
                        None => {
                            let _ = data.write_all(body);
                            drop(data);
                            send("226 transfer complete");
                        }
                    }
                }
                "QUIT" => {
                    send("221 bye");
                    return;
                }
                _ => send("502 command not implemented"),
            }
        }
    }

    fn ftp_download(server: &FtpFixture, output: &Path) -> Result<TransferResult> {
        download(
            &local_request(server.url()),
            output,
            &TransferControl::default(),
            &NetworkGovernor::new(16),
            1,
            None,
            &mut |_| {},
        )
    }

    #[test]
    fn an_ftp_file_that_does_not_fit_is_refused_before_it_is_transferred() {
        let server = FtpFixture::start(
            patterned(128),
            FtpBehavior {
                modification_time: true,
                resume: true,
                cut_first_transfer: None,
                reported_size: Some(1 << 60),
            },
        );
        let directory = TestDirectory::new("ftp-no-room");
        ftp_download(&server, &directory.0.join("payload.bin")).unwrap_err();
        assert!(
            !server
                .commands()
                .iter()
                .any(|command| command.starts_with("RETR")),
            "{:#?}",
            server.commands()
        );
    }

    #[test]
    fn an_ftp_file_that_is_whole_on_disk_is_finished_when_its_server_has_gone() {
        let payload = patterned(128);
        let server = FtpFixture::start(
            payload.clone(),
            FtpBehavior {
                modification_time: true,
                resume: true,
                cut_first_transfer: None,
                reported_size: None,
            },
        );
        let directory = TestDirectory::new("ftp-whole");
        let output = directory.0.join("payload.bin");
        let request = AddRequest {
            checksum: Some(hex::encode(Sha256::digest(&payload))),
            ..local_request(server.url())
        };
        let attempt = |control: &TransferControl| {
            download(
                &request,
                &output,
                control,
                &NetworkGovernor::new(16),
                1,
                None,
                &mut |progress| {
                    // The check of the finished file is what the first attempt is paused in.
                    if progress.phase_name == "verifying" {
                        control.pause();
                    }
                },
            )
        };
        attempt(&TransferControl::default()).unwrap_err();
        assert_eq!(retained_bytes(&output), Some(128));
        drop(server);

        let result = download(
            &request,
            &output,
            &TransferControl::default(),
            &NetworkGovernor::new(16),
            1,
            None,
            &mut |_| {},
        )
        .unwrap_or_else(|error| panic!("{error:#}"));
        assert_eq!(fs::read(result.path).unwrap(), payload);
    }

    #[test]
    fn an_ftp_partial_without_a_modification_time_restarts_from_zero() {
        let payload = patterned(128);
        let server = FtpFixture::start(
            payload.clone(),
            FtpBehavior {
                modification_time: false,
                resume: true,
                cut_first_transfer: Some(31),
                reported_size: None,
            },
        );
        let directory = TestDirectory::new("ftp-no-mdtm");
        let output = directory.0.join("payload.bin");
        assert!(ftp_download(&server, &output).is_err());
        assert_eq!(fs::metadata(part_path(&output)).unwrap().len(), 31);

        let result = ftp_download(&server, &output).unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(fs::read(result.path).unwrap(), payload);
        assert!(!part_path(&output).exists() && !state_path(&output).exists());
        // libcurl's metadata probe sends `REST 0`; a resumed transfer would send the offset.
        assert!(
            !server
                .commands()
                .iter()
                .any(|command| command.starts_with("REST ") && command != "REST 0"),
            "{:#?}",
            server.commands()
        );
    }

    #[test]
    fn an_ftp_server_that_refuses_rest_restarts_from_zero() {
        let payload = patterned(128);
        let server = FtpFixture::start(
            payload.clone(),
            FtpBehavior {
                modification_time: true,
                resume: false,
                cut_first_transfer: Some(31),
                reported_size: None,
            },
        );
        let directory = TestDirectory::new("ftp-no-rest");
        let output = directory.0.join("payload.bin");
        assert!(ftp_download(&server, &output).is_err());
        assert_eq!(fs::metadata(part_path(&output)).unwrap().len(), 31);

        let result = ftp_download(&server, &output).unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(fs::read(result.path).unwrap(), payload);
        assert!(!part_path(&output).exists() && !state_path(&output).exists());
        let commands = server.commands();
        assert!(
            commands.iter().any(|command| command == "REST 31"),
            "{commands:#?}"
        );
        // The refused `REST` ends the resumed attempt before `RETR`; only the cut first
        // transfer and the restarted one retrieve the file.
        assert_eq!(
            commands
                .iter()
                .filter(|command| command.starts_with("RETR"))
                .count(),
            2,
            "{commands:#?}"
        );
    }

    #[test]
    fn an_ftp_part_longer_than_its_recorded_length_is_cut_back_on_resume() {
        let payload = patterned(128);
        let server = FtpFixture::start(
            payload.clone(),
            FtpBehavior {
                modification_time: true,
                resume: true,
                cut_first_transfer: Some(31),
                reported_size: None,
            },
        );
        let directory = TestDirectory::new("ftp-longer-part");
        let output = directory.0.join("payload.bin");
        assert!(ftp_download(&server, &output).is_err());
        assert_eq!(read_state(&state_path(&output)).unwrap().synced, Some(31));
        let mut part = OpenOptions::new()
            .append(true)
            .open(part_path(&output))
            .unwrap();
        part.write_all(&[0xAA; 200]).unwrap();
        drop(part);
        assert_eq!(retained_bytes(&output), Some(31));

        let result = ftp_download(&server, &output).unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(fs::read(result.path).unwrap(), payload);
        assert!(
            server.commands().iter().any(|command| command == "REST 31"),
            "{:#?}",
            server.commands()
        );
    }

    #[test]
    fn an_ftp_part_that_already_holds_every_byte_is_finalized_without_a_transfer() {
        let payload = patterned(128);
        let server = FtpFixture::start(
            payload.clone(),
            FtpBehavior {
                modification_time: true,
                resume: true,
                cut_first_transfer: None,
                reported_size: None,
            },
        );
        let directory = TestDirectory::new("ftp-complete");
        let output = directory.0.join("payload.bin");
        let request = local_request(server.url());
        let remote = probe_ftp(
            &request,
            Url::parse(&request.url).unwrap(),
            &TransferControl::default(),
            &NetworkGovernor::new(16),
        )
        .unwrap();
        assert!(remote.last_modified.is_some());
        fs::write(part_path(&output), &payload).unwrap();
        write_state(
            &state_path(&output),
            &ResumeState {
                version: STATE_VERSION,
                url: source_url_digest(&remote.url),
                etag: None,
                last_modified: remote.last_modified.clone(),
                total: remote.total,
                segmented: false,
                connections: 1,
                checksum: None,
                ..ResumeState::default()
            },
        )
        .unwrap();

        let result = ftp_download(&server, &output).unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(fs::read(result.path).unwrap(), payload);
        assert!(!part_path(&output).exists() && !state_path(&output).exists());
        assert!(
            !server
                .commands()
                .iter()
                .any(|command| command.starts_with("RETR")),
            "{:#?}",
            server.commands()
        );
    }

    /// Holds a file open without sharing, as a virus scanner does for a moment: it exists but
    /// cannot be read.
    fn hold_exclusively(path: &Path) -> File {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    }

    #[test]
    fn retained_bytes_are_unknown_while_the_resume_record_cannot_be_read() {
        let directory = TestDirectory::new("retained-unknown");
        let output = directory.0.join("payload.bin");
        assert_eq!(retained_bytes(&output), Some(0));
        fs::write(part_path(&output), b"payload").unwrap();
        write_state(
            &state_path(&output),
            &ResumeState {
                version: STATE_VERSION,
                ..ResumeState::default()
            },
        )
        .unwrap();
        assert_eq!(retained_bytes(&output), Some(7));

        let held = hold_exclusively(&state_path(&output));
        assert_eq!(retained_bytes(&output), None);
        drop(held);
        assert_eq!(retained_bytes(&output), Some(7));
    }

    #[test]
    fn retained_bytes_are_unknown_while_the_folder_of_the_download_cannot_be_found() {
        // A folder that does not exist stands in for a drive or share that is gone.
        let directory = TestDirectory::new("retained-folder-gone");
        let output = directory.0.join("work").join("payload.bin");
        assert_eq!(retained_bytes(&output), None);
        fs::create_dir_all(output.parent().unwrap()).unwrap();
        assert_eq!(retained_bytes(&output), Some(0));
    }

    #[test]
    fn a_segmented_partial_survives_a_state_record_that_cannot_be_read_for_a_moment() {
        let payload = patterned(MIN_SEGMENT_SIZE * 4);
        let total = payload.len() as u64;
        let server = PayloadServer::start(payload.clone(), "\"held-v1\"");
        let request = local_request(server.url());
        let directory = TestDirectory::new("held-state-segmented");
        let output = directory.0.join("large.bin");
        let done = total - MIN_SEGMENT_SIZE;
        let mut part = File::create(part_path(&output)).unwrap();
        part.write_all(&payload[..done as usize]).unwrap();
        part.set_len(total).unwrap();
        drop(part);
        let mut state = segmented_state(
            &request.url,
            "\"held-v1\"",
            total,
            vec![ByteRange {
                start: 0,
                end: done,
            }],
        );
        state.connections = 4;
        write_state(&state_path(&output), &state).unwrap();
        let recorded = fs::read(state_path(&output)).unwrap();
        let attempt = || {
            download(
                &request,
                &output,
                &TransferControl::default(),
                &NetworkGovernor::new(16),
                4,
                None,
                &mut |_| {},
            )
        };

        let held = hold_exclusively(&state_path(&output));
        let error = attempt().unwrap_err();
        assert!(!preserves_partial(&error), "{error:#}");
        drop(held);
        assert_eq!(fs::read(state_path(&output)).unwrap(), recorded);
        assert!(
            fs::read(part_path(&output)).unwrap()[..done as usize] == payload[..done as usize],
            "the verified bytes of the part were replaced"
        );

        let requests_before = server.requests().len();
        let result = attempt().unwrap_or_else(|error| panic!("{error:#}"));
        assert!(
            fs::read(result.path).unwrap() == payload,
            "the resumed download differs from the payload"
        );
        // The bytes before `done` were kept, so only the tail was requested again.
        let resumed_from_zero = server.requests()[requests_before..]
            .iter()
            .filter(|request| request.starts_with("GET "))
            .any(|request| request.to_ascii_lowercase().contains("range: bytes=0-"));
        assert!(!resumed_from_zero, "{:#?}", server.requests());
    }

    #[test]
    fn a_single_connection_partial_survives_a_state_record_that_cannot_be_read_for_a_moment() {
        let payload = patterned(MIN_SEGMENT_SIZE * 4);
        let total = payload.len() as u64;
        let server = PayloadServer::start(payload.clone(), "\"held-v1\"");
        let request = local_request(server.url());
        let directory = TestDirectory::new("held-state-single");
        let output = directory.0.join("large.bin");
        let done = total - MIN_SEGMENT_SIZE;
        let mut part = File::create(part_path(&output)).unwrap();
        part.write_all(&payload[..done as usize]).unwrap();
        part.set_len(total).unwrap();
        drop(part);
        let state = segmented_state(
            &request.url,
            "\"held-v1\"",
            total,
            vec![ByteRange {
                start: 0,
                end: done,
            }],
        );
        write_state(&state_path(&output), &state).unwrap();

        let held = hold_exclusively(&state_path(&output));
        // One connection: the per-file setting, or a retry the engine capped to one.
        let error = download(
            &request,
            &output,
            &TransferControl::default(),
            &NetworkGovernor::new(16),
            1,
            None,
            &mut |_| {},
        )
        .unwrap_err();
        drop(held);

        assert!(!preserves_partial(&error), "{error:#}");
        assert!(
            error.chain().any(|cause| cause
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::raw_os_error)
                == Some(32)),
            "the sharing violation reaches the retry rules: {error:#}"
        );
        assert!(
            fs::read(part_path(&output)).unwrap()[..done as usize] == payload[..done as usize],
            "the verified bytes of the part were replaced"
        );
    }

    #[test]
    fn an_ftp_partial_survives_a_state_record_that_cannot_be_read_for_a_moment() {
        let payload = patterned(128);
        let server = FtpFixture::start(
            payload.clone(),
            FtpBehavior {
                modification_time: true,
                resume: true,
                cut_first_transfer: Some(31),
                reported_size: None,
            },
        );
        let directory = TestDirectory::new("held-state-ftp");
        let output = directory.0.join("payload.bin");
        assert!(ftp_download(&server, &output).is_err());
        assert_eq!(fs::metadata(part_path(&output)).unwrap().len(), 31);
        let recorded = fs::read(state_path(&output)).unwrap();

        let held = hold_exclusively(&state_path(&output));
        let error = ftp_download(&server, &output).unwrap_err();
        assert!(!preserves_partial(&error), "{error:#}");
        drop(held);
        assert_eq!(fs::read(state_path(&output)).unwrap(), recorded);
        assert_eq!(
            fs::read(part_path(&output)).expect("the partial file was kept"),
            payload[..31]
        );

        let result = ftp_download(&server, &output).unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(fs::read(result.path).unwrap(), payload);
        assert!(
            server.commands().iter().any(|command| command == "REST 31"),
            "{:#?}",
            server.commands()
        );
    }

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn a_lease_is_cut_only_while_its_back_half_is_worth_a_request() {
        let standing = |to_come: u64| Standing {
            claimed: 5,
            size: 5 + to_come,
        };
        assert_eq!(standing(0).cut_size(), None);
        assert_eq!(standing(2 * MIN_SEGMENT_SIZE - 1).cut_size(), None);
        // The back half is exactly the smallest piece that is cut from a range no worker has
        // taken: the worker that keeps the front keeps as much.
        assert_eq!(
            standing(2 * MIN_SEGMENT_SIZE).cut_size(),
            Some(5 + MIN_SEGMENT_SIZE)
        );
        // An odd byte stays with the worker that keeps the front.
        assert_eq!(
            standing(2 * MIN_SEGMENT_SIZE + 1).cut_size(),
            Some(5 + MIN_SEGMENT_SIZE + 1)
        );
    }

    #[test]
    fn a_worker_claims_nothing_beyond_the_size_its_lease_was_cut_to() {
        let allowance = Allowance::new();
        allowance.open(10 * MIB);
        assert_eq!(allowance.take(3 * MIB), 3 * MIB);
        let seen = allowance.view();
        assert!(allowance.cut(seen, 7 * MIB));
        assert_eq!(
            allowance.view(),
            Standing {
                claimed: 3 * MIB,
                size: 7 * MIB
            }
        );
        // A chunk that crosses the cut is granted only up to it, and nothing after that.
        assert_eq!(allowance.take(100 * MIB), 4 * MIB);
        assert_eq!(allowance.take(1), 0);
    }

    #[test]
    fn a_cut_made_on_a_view_that_is_out_of_date_is_refused() {
        let allowance = Allowance::new();
        allowance.open(10 * MIB);
        let seen = allowance.view();
        // The worker claims a chunk after the scheduler looked and before it cuts.
        assert_eq!(allowance.take(6 * MIB), 6 * MIB);
        assert!(!allowance.cut(seen, 5 * MIB));
        assert_eq!(
            allowance.view(),
            Standing {
                claimed: 6 * MIB,
                size: 10 * MIB
            }
        );
        // A view taken afterwards is cut beyond the claim.
        let seen = allowance.view();
        let size = seen.cut_size().unwrap();
        assert!(allowance.cut(seen, size));
        assert!(size >= 6 * MIB);
    }

    #[test]
    fn a_cut_lease_cannot_be_cut_twice_from_one_view() {
        let allowance = Allowance::new();
        allowance.open(12 * MIB);
        let seen = allowance.view();
        assert!(allowance.cut(seen, 9 * MIB));
        assert!(!allowance.cut(seen, 8 * MIB));
        assert_eq!(allowance.view().size, 9 * MIB);
    }

    #[test]
    fn the_claims_of_a_worker_and_the_range_cut_off_make_the_lease_exactly_once() {
        let mut random = Sequence::new(0x2545_F491_4F6C_DD1D);
        let mut cuts = 0;
        for _ in 0..300 {
            let size = 2 * MIN_SEGMENT_SIZE + random.below(6 * MIN_SEGMENT_SIZE);
            let allowance = Allowance::new();
            allowance.open(size);
            let mut claims = Vec::new();
            let mut position = 0;
            let mut claim = |allowance: &Allowance, position: &mut u64, wanted: u64| {
                let granted = allowance.take(wanted);
                claims.push((*position, granted));
                *position += granted;
                granted
            };
            // The scheduler looks after the worker has claimed an arbitrary number of chunks.
            let before_the_look = random.below(size / 2);
            while position < before_the_look {
                claim(&allowance, &mut position, 1 + random.below(65_536));
            }
            let seen = allowance.view();
            let Some(point) = seen.cut_size() else {
                continue;
            };
            cuts += 1;
            assert!(
                point >= position,
                "the cut {point} is before the claim {position}"
            );
            assert!(allowance.cut(seen, point));
            while claim(&allowance, &mut position, 1 + random.below(65_536)) > 0 {}
            // The worker's claims end exactly at the cut; the range cut off starts there.
            let mut tiles = claims
                .into_iter()
                .filter(|&(_, length)| length > 0)
                .collect::<Vec<_>>();
            tiles.push((point, size - point));
            let mut next = 0;
            for (start, length) in tiles {
                assert_eq!(start, next);
                next = start + length;
            }
            assert_eq!(next, size);
        }
        assert!(cuts > 100, "only {cuts} of 300 leases could be cut");
    }

    #[test]
    fn a_cut_that_races_with_the_claims_of_a_worker_never_gives_a_byte_to_both() {
        let mut random = Sequence::new(0x9E37_79B9_7F4A_7C15);
        let mut cuts = 0;
        for _ in 0..400 {
            let size = 8 * MIB;
            let allowance = Arc::new(Allowance::new());
            allowance.open(size);
            let chunks = Arc::new(AtomicU64::new(0));
            let worker = {
                let (allowance, chunks) = (allowance.clone(), chunks.clone());
                let mut random = Sequence::new(random.next_u64());
                thread::spawn(move || {
                    let mut claimed = 0;
                    loop {
                        let granted = allowance.take(1 + random.below(2_048));
                        if granted == 0 {
                            return claimed;
                        }
                        claimed += granted;
                        chunks.fetch_add(1, Ordering::AcqRel);
                    }
                })
            };
            // The scheduler cuts once the worker has claimed an arbitrary number of chunks,
            // while the worker goes on claiming on its own thread.
            let after = random.below(2_000);
            while chunks.load(Ordering::Acquire) < after {
                std::hint::spin_loop();
            }
            let cut = loop {
                let seen = allowance.view();
                let Some(point) = seen.cut_size() else {
                    break None;
                };
                if allowance.cut(seen, point) {
                    break Some(point);
                }
            };
            let claimed = worker.join().unwrap();
            match cut {
                Some(point) => {
                    cuts += 1;
                    assert_eq!(claimed, point, "the worker and the cut disagree");
                }
                None => assert_eq!(claimed, size),
            }
        }
        assert!(cuts > 100, "only {cuts} of 400 races ended in a cut");
    }

    /// A ledger of `workers` writers over one part file.
    fn ledger_over(directory: &TestDirectory, workers: usize, total: u64) -> Checkpoints {
        let part = directory.0.join("payload.bin.ssdownload.part");
        let open = || {
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&part)
                .unwrap()
        };
        Checkpoints::new(
            open(),
            (0..workers).map(|_| Arc::new(open())).collect(),
            &directory.0.join("payload.bin.ssdownload.state"),
            ResumeState::default(),
            Vec::new(),
            total,
        )
    }

    fn range(start: u64, end: u64) -> ByteRange {
        ByteRange { start, end }
    }

    fn work(start: u64, end: u64) -> RangeWork {
        RangeWork {
            range: range(start, end),
            attempts: 0,
        }
    }

    /// What `Checkpoints::split` hands out, as values that compare: the worker, the range and
    /// its attempts.
    fn stolen(
        ledger: &mut Checkpoints,
        idle: &[usize],
        now: Instant,
    ) -> Option<(usize, ByteRange, u8)> {
        ledger
            .split(&mut idle.to_vec(), now)
            .map(|(worker, work)| (worker, work.range, work.attempts))
    }

    /// What a worker looks like that received its last range at `rate` bytes per second without
    /// a wait for the first byte.
    fn without_wait(rate: u64) -> Option<Delivery> {
        Some(Delivery {
            wait: Duration::ZERO,
            rate,
        })
    }

    /// Hands `work` to `worker` at `start`; its first byte comes at once.
    fn start_lease(ledger: &mut Checkpoints, worker: usize, work: RangeWork, start: Instant) {
        ledger.assign(worker, work, start);
        ledger.allowance(worker).note_first_byte(Duration::ZERO);
    }

    /// A ledger of four workers, of which worker 0 has held `[0, 8 MiB)` since `start` and
    /// claimed 2 MiB of it: a second later it fetches 2 MiB/s, with 6 MiB to come. The others
    /// are idle.
    fn ledger_with_a_lease(directory: &TestDirectory, start: Instant) -> Checkpoints {
        let mut ledger = ledger_over(directory, 4, 8 * MIB);
        start_lease(&mut ledger, 0, work(0, 8 * MIB), start);
        assert_eq!(ledger.allowance(0).take(2 * MIB), 2 * MIB);
        ledger
    }

    #[test]
    fn the_lease_with_the_most_bytes_to_come_is_cut_and_its_back_half_is_returned() {
        let directory = TestDirectory::new("split-largest");
        let mut ledger = ledger_over(&directory, 4, 25 * MIB);
        let start = Instant::now();
        let now = start + Duration::from_secs(2);
        start_lease(&mut ledger, 0, work(0, 8 * MIB), start);
        start_lease(&mut ledger, 1, work(8 * MIB, 16 * MIB), start);
        start_lease(&mut ledger, 2, work(16 * MIB, 25 * MIB), start);
        assert_eq!(ledger.allowance(0).take(3 * MIB), 3 * MIB);
        assert_eq!(ledger.allowance(1).take(6 * MIB), 6 * MIB);
        assert_eq!(ledger.allowance(2).take(MIB), MIB);
        // Worker 3 fetched its last range at 4 MiB/s, faster than any of the leases runs.
        ledger.deliveries[3] = without_wait(4 * MIB);

        // Worker 2 has the most to come, 8 MiB: it keeps the front half.
        assert_eq!(
            stolen(&mut ledger, &[3], now),
            Some((3, range(21 * MIB, 25 * MIB), 0))
        );
        assert_eq!(
            ledger.leases[2].as_ref().unwrap().range,
            range(16 * MIB, 21 * MIB)
        );
        assert_eq!(ledger.allowance(2).view().size, 5 * MIB);
        // Now worker 0 has the most to come, 5 MiB; the odd half goes to the worker that
        // keeps the front.
        assert_eq!(
            stolen(&mut ledger, &[3], now),
            Some((3, range(5 * MIB + MIB / 2, 8 * MIB), 0))
        );
        // Worker 2 has 4 MiB to come, and its back half is 2 MiB.
        assert_eq!(
            stolen(&mut ledger, &[3], now),
            Some((3, range(19 * MIB, 21 * MIB), 0))
        );
        // No lease has 4 MiB to come any more.
        assert_eq!(stolen(&mut ledger, &[3], now), None);
    }

    #[test]
    fn a_cut_lease_is_recorded_and_asked_for_again_only_up_to_its_cut() {
        let directory = TestDirectory::new("split-record");
        let start = Instant::now();
        let now = start + Duration::from_secs(1);
        let whole = work(0, 8 * MIB);
        // With 1 MiB claimed, 7 MiB are to come and the back 3.5 MiB are cut off.
        let cut_at = 4 * MIB + MIB / 2;
        let back = range(cut_at, 8 * MIB);

        let mut ledger = ledger_over(&directory, 2, 8 * MIB);
        ledger.deliveries[1] = without_wait(MIB);
        start_lease(&mut ledger, 0, whole, start);
        assert_eq!(ledger.allowance(0).take(MIB), MIB);
        ledger.counter(0).store(MIB, Ordering::Release);
        assert_eq!(stolen(&mut ledger, &[1], now), Some((1, back, 0)));
        // The range cut off is a lease of its own with nothing recorded, and a record lists
        // each lease from its start up to what it wrote, never beyond the cut.
        ledger.assign(1, work(cut_at, 8 * MIB), now);
        ledger.counter(1).store(MIB, Ordering::Release);
        assert_eq!(ledger.allowance(1).take(MIB), MIB);
        ledger.allowance(0).take(MIB);
        ledger.counter(0).store(2 * MIB, Ordering::Release);
        let (record, _) = ledger.snapshot().unwrap().unwrap();
        assert_eq!(
            record.completed,
            [range(0, 2 * MIB), range(cut_at, cut_at + MIB)]
        );
        // The cut lease fails: only the part before the cut is asked for again.
        assert_eq!(ledger.abandon(0), Some(range(2 * MIB, cut_at)));

        // A cut lease that completes puts its front part, and no more, among the ranges that
        // wait for the next cycle.
        let mut ledger = ledger_over(&directory, 2, 8 * MIB);
        ledger.deliveries[1] = without_wait(MIB);
        start_lease(&mut ledger, 0, whole, start);
        assert_eq!(ledger.allowance(0).take(MIB), MIB);
        assert_eq!(stolen(&mut ledger, &[1], now), Some((1, back, 0)));
        assert_eq!(ledger.allowance(0).take(8 * MIB), cut_at - MIB);
        ledger.counter(0).store(cut_at, Ordering::Release);
        ledger.finish(0, now);
        assert_eq!(ledger.unrecorded, [range(0, cut_at)]);
    }

    #[test]
    fn a_chunk_in_flight_counts_as_claimed_when_a_lease_is_cut() {
        let directory = TestDirectory::new("split-in-flight");
        let start = Instant::now();
        let now = start + Duration::from_secs(1);
        let mut ledger = ledger_over(&directory, 2, 8 * MIB);
        ledger.deliveries[1] = without_wait(8 * MIB);
        start_lease(&mut ledger, 0, work(0, 8 * MIB), start);
        // A 5 MiB chunk is claimed and not yet written, so the published count is still 0; only
        // 3 MiB of the lease are left to come, too few to cut.
        assert_eq!(ledger.allowance(0).take(5 * MIB), 5 * MIB);
        assert_eq!(ledger.counter(0).load(Ordering::Acquire), 0);
        assert_eq!(stolen(&mut ledger, &[1], now), None);

        // With a 3 MiB chunk in flight 5 MiB are left, and the cut lies beyond the chunk.
        let mut ledger = ledger_over(&directory, 2, 8 * MIB);
        ledger.deliveries[1] = without_wait(8 * MIB);
        start_lease(&mut ledger, 0, work(0, 8 * MIB), start);
        assert_eq!(ledger.allowance(0).take(3 * MIB), 3 * MIB);
        assert_eq!(ledger.counter(0).load(Ordering::Acquire), 0);
        let (_, back, _) = stolen(&mut ledger, &[1], now).expect("5 MiB are left to come");
        assert!(
            back.start >= 3 * MIB,
            "{back:?} overlaps the chunk in flight"
        );
        assert_eq!(back.end, 8 * MIB);
    }

    #[test]
    fn a_lease_is_cut_only_for_a_worker_that_fetches_the_back_half_sooner_than_the_lease_ends() {
        let directory = TestDirectory::new("split-rate");
        let start = Instant::now();
        let now = start + Duration::from_secs(1);
        // The lease fetches 2 MiB/s with 6 MiB to come, so the back half is 3 MiB. A worker at
        // half that rate needs as long for the half as the lease needs for all of it: no gain.
        let cases = [
            (None, false),
            (Some(0), false),
            (Some(MIB), false),
            (Some(MIB + 1), true),
            (Some(8 * MIB), true),
        ];
        for (rate, cuts) in cases {
            let mut ledger = ledger_with_a_lease(&directory, start);
            ledger.deliveries[1] = rate.and_then(without_wait);
            assert_eq!(
                stolen(&mut ledger, &[1], now).is_some(),
                cuts,
                "an idle worker at {rate:?} bytes per second"
            );
            if !cuts {
                assert_eq!(ledger.allowance(0).view().size, 8 * MIB);
                assert_eq!(ledger.leases[0].as_ref().unwrap().range, range(0, 8 * MIB));
            }
        }
    }

    #[test]
    fn the_wait_of_the_idle_worker_for_a_first_byte_counts_against_the_cut() {
        let directory = TestDirectory::new("split-wait");
        let start = Instant::now();
        let now = start + Duration::from_secs(1);
        // The lease fetches 2 MiB/s with 6 MiB to come and would need 3 s for them. The idle
        // worker fetches 6 MiB/s, so the back half of 3 MiB takes it half a second once its first
        // byte has come: it has the half sooner than the lease ends only if it waits less than
        // 2.5 s for that byte, to the nanosecond.
        let cases = [
            (Duration::ZERO, true),
            (Duration::from_secs(2), true),
            (Duration::from_nanos(2_499_999_999), true),
            (Duration::from_millis(2_500), false),
            (Duration::from_nanos(2_500_000_001), false),
            (Duration::from_secs(60), false),
        ];
        for (wait, cuts) in cases {
            let mut ledger = ledger_with_a_lease(&directory, start);
            ledger.deliveries[1] = Some(Delivery {
                wait,
                rate: 6 * MIB,
            });
            assert_eq!(
                stolen(&mut ledger, &[1], now).is_some(),
                cuts,
                "an idle worker that waited {wait:?} for its first byte"
            );
            if !cuts {
                assert_eq!(ledger.allowance(0).view().size, 8 * MIB);
            }
        }
    }

    #[test]
    fn a_lease_runs_at_the_rate_it_has_had_since_its_first_byte() {
        let directory = TestDirectory::new("split-from-first-byte");
        let start = Instant::now();
        let now = start + Duration::from_secs(4);
        // The lease was handed out four seconds ago, waited three for its first byte and has
        // fetched 2 MiB in the second since: it runs at 2 MiB/s, not at the 0.5 MiB/s of the four
        // seconds, and an idle worker at 0.5 MiB/s is too slow to take the back half of it.
        for (rate, cuts) in [(MIB / 2, false), (MIB + MIB / 2, true)] {
            let mut ledger = ledger_over(&directory, 2, 8 * MIB);
            ledger.deliveries[1] = without_wait(rate);
            ledger.assign(0, work(0, 8 * MIB), start);
            ledger.allowance(0).note_first_byte(Duration::from_secs(3));
            assert_eq!(ledger.allowance(0).take(2 * MIB), 2 * MIB);
            assert_eq!(
                stolen(&mut ledger, &[1], now).is_some(),
                cuts,
                "an idle worker at {rate} bytes per second"
            );
        }
    }

    #[test]
    fn a_lease_whose_rate_is_not_known_is_not_cut() {
        let directory = TestDirectory::new("split-unknown-rate");
        let start = Instant::now();
        let mut ledger = ledger_over(&directory, 2, 8 * MIB);
        ledger.deliveries[1] = without_wait(8 * MIB);
        ledger.assign(0, work(0, 8 * MIB), start);
        // Nothing has arrived, however long it has been.
        let minute = start + Duration::from_secs(60);
        assert_eq!(stolen(&mut ledger, &[1], minute), None);
        // Bytes are claimed that no first byte was noted for: they show no rate either.
        assert_eq!(ledger.allowance(0).take(MIB), MIB);
        assert_eq!(stolen(&mut ledger, &[1], minute), None);
        // The first byte came after five seconds, and no time has passed since.
        ledger.allowance(0).note_first_byte(Duration::from_secs(5));
        assert_eq!(
            stolen(&mut ledger, &[1], start + Duration::from_secs(5)),
            None
        );
        assert!(stolen(&mut ledger, &[1], start + Duration::from_secs(6)).is_some());
    }

    #[test]
    fn a_finished_lease_sets_the_wait_of_its_worker_from_the_request_that_brought_the_first_byte() {
        let directory = TestDirectory::new("split-finish-request");
        let start = Instant::now();
        let mut ledger = ledger_over(&directory, 2, 16 * MIB);
        // The worker was handed the lease and sent its request three seconds later, say after
        // it renewed an expired address; the first byte came a second after that. The lease flowed
        // for the two seconds from the first byte to the end, at 4 MiB/s. A request of the worker
        // for another lease waits a second for its first byte, not four.
        ledger.assign(0, work(0, 8 * MIB), start);
        let allowance = ledger.allowance(0);
        allowance.note_connection();
        allowance.note_request(Duration::from_secs(3));
        allowance.note_first_byte(Duration::from_secs(4));
        ledger.finish(0, start + Duration::from_secs(6));
        assert_eq!(
            ledger.deliveries[0],
            Some(Delivery {
                wait: Duration::from_secs(1),
                rate: 4 * MIB
            })
        );
        assert_eq!(ledger.connection_wait, Some(Duration::from_secs(1)));

        // A lease that is opened again forgets when its last request was sent.
        let allowance = Allowance::new();
        allowance.note_request(Duration::from_secs(3));
        allowance.open(8 * MIB);
        assert_eq!(
            allowance.answer_wait(Duration::from_secs(4)),
            Duration::from_secs(4)
        );
    }

    #[test]
    fn a_lease_that_is_opened_again_has_no_first_byte_until_one_is_noted() {
        let allowance = Allowance::new();
        assert_eq!(allowance.first_byte_wait(), None);
        allowance.open(8 * MIB);
        allowance.note_first_byte(Duration::from_millis(1_500));
        assert_eq!(
            allowance.first_byte_wait(),
            Some(Duration::from_millis(1_500))
        );
        // A byte that came at once is a wait of nothing, not a missing byte.
        allowance.note_first_byte(Duration::ZERO);
        assert_eq!(allowance.first_byte_wait(), Some(Duration::ZERO));
        allowance.open(4 * MIB);
        assert_eq!(allowance.first_byte_wait(), None);
    }

    #[test]
    fn the_comparison_of_waits_and_rates_cannot_overflow_or_divide_by_zero() {
        let lease = Standing {
            claimed: 0,
            size: u64::from(u32::MAX),
        };
        let longest = Delivery {
            wait: Duration::MAX,
            rate: u64::MAX,
        };
        assert!(!longest.gets_the_back_half_sooner(lease, u64::MAX));
        // A lease at 0 bytes per second is beaten by a worker with any rate, and a worker
        // at 0 beats nothing.
        assert!(longest.gets_the_back_half_sooner(lease, 0));
        assert!(!without_wait(0).unwrap().gets_the_back_half_sooner(lease, 0));
        assert!(!without_wait(0)
            .unwrap()
            .gets_the_back_half_sooner(lease, u64::MAX));
    }

    #[test]
    fn the_idle_worker_that_fetched_its_last_range_fastest_takes_the_back_half() {
        let directory = TestDirectory::new("split-fastest");
        let start = Instant::now();
        let now = start + Duration::from_secs(1);
        // Only worker 2 is fast enough for the lease at 2 MiB/s; worker 3 has not finished a
        // range. The worker that takes the half is no longer idle, and the others still are.
        for order in [[1, 2, 3], [3, 2, 1], [2, 3, 1]] {
            let mut ledger = ledger_with_a_lease(&directory, start);
            ledger.deliveries[1] = without_wait(MIB / 2);
            ledger.deliveries[2] = without_wait(4 * MIB);
            let mut idle = order.to_vec();
            let (worker, work) = ledger
                .split(&mut idle, now)
                .expect("worker 2 is fast enough");
            assert_eq!((worker, work.range), (2, range(5 * MIB, 8 * MIB)));
            let mut others = order.to_vec();
            others.retain(|&other| other != 2);
            assert_eq!(idle, others, "idle workers {order:?}");
        }
        let mut ledger = ledger_with_a_lease(&directory, start);
        let mut idle = vec![1, 2, 3];
        assert!(ledger.split(&mut idle, now).is_none());
        assert_eq!(idle, [1, 2, 3]);
    }

    #[test]
    fn a_lease_that_the_idle_worker_would_not_finish_sooner_is_passed_over_for_one_it_would() {
        let directory = TestDirectory::new("split-passed-over");
        let start = Instant::now();
        let now = start + Duration::from_millis(250);
        let mut ledger = ledger_over(&directory, 3, 15 * MIB);
        // Worker 0 fetches 8 MiB/s with 7 MiB to come, more than worker 1 has. The idle worker
        // fetches 3 MiB/s, which is less than half of that, and more than half of the 4 MiB/s of
        // worker 1.
        start_lease(&mut ledger, 0, work(0, 9 * MIB), start);
        start_lease(&mut ledger, 1, work(9 * MIB, 15 * MIB), start);
        assert_eq!(ledger.allowance(0).take(2 * MIB), 2 * MIB);
        assert_eq!(ledger.allowance(1).take(MIB), MIB);
        ledger.deliveries[2] = without_wait(3 * MIB);
        assert_eq!(
            stolen(&mut ledger, &[2], now),
            Some((2, range(12 * MIB + MIB / 2, 15 * MIB), 0))
        );
        assert_eq!(ledger.allowance(0).view().size, 9 * MIB);
    }

    #[test]
    fn a_lease_is_cut_only_once_it_has_flowed_long_enough_for_its_rate_to_count() {
        let directory = TestDirectory::new("split-sample");
        let start = Instant::now();
        // The first byte comes after a second, and 64 KiB of the lease come in the first moments
        // after it: a rate of 0.25 MiB/s, which a worker that fetched its last range at 64 MiB/s
        // beats by far. The time that counts is the time since the first byte.
        let wait = Duration::from_secs(1);
        for (flowed, cuts) in [
            (Duration::ZERO, false),
            (MIN_RATE_SAMPLE - Duration::from_nanos(1), false),
            (MIN_RATE_SAMPLE, true),
        ] {
            let mut ledger = ledger_over(&directory, 2, 8 * MIB);
            ledger.deliveries[1] = without_wait(64 * MIB);
            ledger.assign(0, work(0, 8 * MIB), start);
            ledger.allowance(0).note_first_byte(wait);
            assert_eq!(ledger.allowance(0).take(64 * 1024), 64 * 1024);
            assert_eq!(
                stolen(&mut ledger, &[1], start + wait + flowed).is_some(),
                cuts,
                "a lease that has flowed for {flowed:?}"
            );
        }
    }

    #[test]
    fn the_range_cut_off_a_lease_keeps_the_attempts_of_the_lease() {
        let directory = TestDirectory::new("split-attempts");
        let start = Instant::now();
        let mut ledger = ledger_over(&directory, 2, 8 * MIB);
        ledger.deliveries[1] = without_wait(8 * MIB);
        let retried = RangeWork {
            range: range(0, 8 * MIB),
            attempts: 2,
        };
        start_lease(&mut ledger, 0, retried, start);
        assert_eq!(ledger.allowance(0).take(2 * MIB), 2 * MIB);
        assert_eq!(
            stolen(&mut ledger, &[1], start + Duration::from_secs(1)),
            Some((1, range(5 * MIB, 8 * MIB), 2))
        );
    }

    #[test]
    fn a_finished_lease_sets_the_wait_and_the_rate_of_its_worker_from_its_first_byte() {
        let directory = TestDirectory::new("split-finish-delivery");
        let start = Instant::now();
        let mut ledger = ledger_over(&directory, 2, 16 * MIB);
        assert_eq!(ledger.deliveries[0], None);
        // A lease that ends the moment its first byte comes shows no rate.
        ledger.assign(0, work(0, 8 * MIB), start);
        ledger.allowance(0).note_first_byte(Duration::from_secs(1));
        ledger.finish(0, start + Duration::from_secs(1));
        assert_eq!(ledger.deliveries[0], None);

        // The first byte of 8 MiB came after a second and the last after three: 4 MiB/s once the
        // bytes flowed.
        ledger.assign(0, work(0, 8 * MIB), start);
        ledger.allowance(0).note_first_byte(Duration::from_secs(1));
        ledger.finish(0, start + Duration::from_secs(3));
        assert_eq!(
            ledger.deliveries[0],
            Some(Delivery {
                wait: Duration::from_secs(1),
                rate: 4 * MIB
            })
        );

        // A lease that was cut kept 5 MiB of its 8 and fetched them in 5 s.
        ledger.deliveries[1] = without_wait(4 * MIB);
        start_lease(&mut ledger, 0, work(8 * MIB, 16 * MIB), start);
        assert_eq!(ledger.allowance(0).take(2 * MIB), 2 * MIB);
        assert_eq!(
            stolen(&mut ledger, &[1], start + Duration::from_secs(1)),
            Some((1, range(13 * MIB, 16 * MIB), 0))
        );
        assert_eq!(ledger.allowance(0).take(8 * MIB), 3 * MIB);
        ledger.finish(0, start + Duration::from_secs(5));
        assert_eq!(ledger.deliveries[0], without_wait(MIB));
    }

    #[test]
    fn a_lease_shorter_than_a_minimum_segment_leaves_the_delivery_of_its_worker_as_it_was() {
        let directory = TestDirectory::new("split-finish-short");
        let start = Instant::now();
        // The first byte comes after 100 ms and the last a millisecond later: a rate of a few
        // GiB/s, which no lasting transfer has.
        let finished = start + Duration::from_millis(101);
        for (length, sets) in [
            (MIN_SEGMENT_SIZE - 1, false),
            (MIN_SEGMENT_SIZE, true),
            (MIN_SEGMENT_SIZE + 1, true),
        ] {
            let mut ledger = ledger_over(&directory, 1, 16 * MIB);
            ledger.assign(0, work(0, length), start);
            ledger
                .allowance(0)
                .note_first_byte(Duration::from_millis(100));
            ledger.finish(0, finished);
            assert_eq!(
                ledger.deliveries[0].is_some(),
                sets,
                "a lease of {length} bytes"
            );
        }

        let mut ledger = ledger_over(&directory, 1, 16 * MIB);
        let before = Delivery {
            wait: Duration::from_secs(1),
            rate: 4 * MIB,
        };
        ledger.deliveries[0] = Some(before);
        ledger.assign(0, work(8 * MIB, 8 * MIB + 64 * 1024), start);
        ledger.allowance(0).note_first_byte(Duration::ZERO);
        ledger.finish(0, start + Duration::from_millis(1));
        assert_eq!(ledger.deliveries[0], Some(before));
    }

    #[test]
    fn a_finished_lease_notes_when_its_worker_went_idle_and_how_long_a_new_connection_waited() {
        let directory = TestDirectory::new("split-finish-connection");
        let start = Instant::now();
        let mut ledger = ledger_over(&directory, 2, 16 * MIB);
        assert_eq!((ledger.idle_since[0], ledger.connection_wait), (None, None));

        // A lease that reused a connection leaves what a new connection waited as it was, and
        // a lease with no first byte is not a wait at all, but both leave their worker idle.
        ledger.assign(0, work(0, 8 * MIB), start);
        ledger
            .allowance(0)
            .note_first_byte(Duration::from_millis(300));
        ledger.finish(0, start + Duration::from_secs(2));
        assert_eq!(ledger.idle_since[0], Some(start + Duration::from_secs(2)));
        assert_eq!(ledger.connection_wait, None);
        ledger.assign(1, work(8 * MIB, 16 * MIB), start);
        ledger.allowance(1).note_connection();
        ledger.finish(1, start + Duration::from_secs(3));
        assert_eq!(ledger.idle_since[1], Some(start + Duration::from_secs(3)));
        assert_eq!(ledger.connection_wait, None);

        // A lease that opened a connection sets it, however short, and the latest sets it again.
        ledger.assign(1, work(8 * MIB, 8 * MIB + 64 * 1024), start);
        ledger
            .allowance(1)
            .note_first_byte(Duration::from_millis(700));
        ledger.allowance(1).note_connection();
        ledger.finish(1, start + Duration::from_secs(4));
        assert_eq!(ledger.connection_wait, Some(Duration::from_millis(700)));
        ledger.assign(0, work(0, 8 * MIB), start);
        ledger
            .allowance(0)
            .note_first_byte(Duration::from_millis(500));
        ledger.allowance(0).note_connection();
        ledger.finish(0, start + Duration::from_secs(5));
        assert_eq!(ledger.connection_wait, Some(Duration::from_millis(500)));

        // Whether a lease opened a connection is noted for that lease alone.
        ledger.assign(0, work(0, 8 * MIB), start);
        ledger
            .allowance(0)
            .note_first_byte(Duration::from_millis(900));
        ledger.finish(0, start + Duration::from_secs(6));
        assert_eq!(ledger.connection_wait, Some(Duration::from_millis(500)));
    }

    #[test]
    fn an_idle_worker_that_has_closed_its_socket_waits_as_long_as_a_new_connection_did() {
        let directory = TestDirectory::new("split-closed-socket");
        let start = Instant::now();
        let now = start + Duration::from_secs(1);
        // As in the test of the wait for a first byte: the lease needs 3 s for the 6 MiB to
        // come, and the idle worker at 6 MiB/s has the back half sooner only if it waits less
        // than 2.5 s for its first byte, to the nanosecond.
        let setup = Some(Duration::from_millis(2_500));
        let cases = [
            (Duration::ZERO, true),
            (RANGE_WORKER_IDLE_TIMEOUT - Duration::from_nanos(1), true),
            (RANGE_WORKER_IDLE_TIMEOUT, false),
            (RANGE_WORKER_IDLE_TIMEOUT + Duration::from_nanos(1), false),
            (Duration::from_secs(1), false),
        ];
        for (idle, cuts) in cases {
            let mut ledger = ledger_with_a_lease(&directory, start);
            ledger.deliveries[1] = without_wait(6 * MIB);
            ledger.idle_since[1] = Some(now - idle);
            ledger.connection_wait = setup;
            assert_eq!(
                stolen(&mut ledger, &[1], now).is_some(),
                cuts,
                "an idle worker that finished its last range {idle:?} ago"
            );
        }

        // Its wait is the longer of the two, not the sum, and the setup to the nanosecond.
        let cases = [
            (None, Duration::from_millis(2_400), true),
            (None, Duration::from_millis(2_500), false),
            (
                Some(Duration::from_secs(1)),
                Duration::from_millis(2_400),
                true,
            ),
            (
                Some(Duration::from_secs(1)),
                Duration::from_millis(2_500),
                false,
            ),
            (Some(Duration::from_millis(2_400)), Duration::ZERO, true),
            (
                Some(Duration::from_nanos(2_499_999_999)),
                Duration::ZERO,
                true,
            ),
            (Some(Duration::from_millis(2_500)), Duration::ZERO, false),
            (Some(Duration::MAX), Duration::ZERO, false),
        ];
        for (setup, wait, cuts) in cases {
            let mut ledger = ledger_with_a_lease(&directory, start);
            ledger.deliveries[1] = Some(Delivery {
                wait,
                rate: 6 * MIB,
            });
            ledger.idle_since[1] = Some(start);
            ledger.connection_wait = setup;
            assert_eq!(
                stolen(&mut ledger, &[1], now).is_some(),
                cuts,
                "a closed socket after a wait of {wait:?} and a setup of {setup:?}"
            );
        }

        // A worker that finished after `now`, or never, has not closed its socket.
        for since in [Some(now + Duration::from_secs(1)), None] {
            let mut ledger = ledger_with_a_lease(&directory, start);
            ledger.deliveries[1] = without_wait(6 * MIB);
            ledger.idle_since[1] = since;
            ledger.connection_wait = setup;
            assert!(stolen(&mut ledger, &[1], now).is_some(), "{since:?}");
        }
    }

    fn address(name: &str) -> Url {
        Url::parse(&format!("http://files.example/{name}")).unwrap()
    }

    #[test]
    fn a_target_is_renewed_once_per_generation_and_a_later_one_only_after_a_byte_came_from_it() {
        let asked = AtomicUsize::new(0);
        let follow = |from: &'static str, to: &'static str| {
            let asked = &asked;
            move |original: &Url, failed: &Url| {
                assert_eq!(original, &address("file"));
                assert_eq!(failed, &address(from));
                asked.fetch_add(1, Ordering::AcqRel);
                Some(address(to))
            }
        };
        let target = Target::new(Some(address("file")), address("a"));

        // The first address is renewed on its first refusal, without a byte having come.
        assert!(target.renew(0, || false, follow("a", "b")));
        assert_eq!(target.current(), (address("b"), 1));
        // A worker whose request to the first address was refused later uses the new one
        // without another request for the source.
        assert!(target.renew(0, || false, |_, _| panic!("asked again")));
        assert_eq!(asked.load(Ordering::Acquire), 1);
        // The new address has delivered nothing: it is not renewed, and stays refused.
        assert!(!target.renew(1, || false, |_, _| panic!("renewed without progress")));
        assert!(!target.renew(1, || false, |_, _| panic!("renewed without progress")));
        assert_eq!(target.current(), (address("b"), 1));

        // A byte from an older generation does not count for the newer one.
        let target = Target::new(Some(address("file")), address("a"));
        target.note_delivery(0, Instant::now());
        assert!(target.renew(0, || false, follow("a", "b")));
        assert!(!target.renew(1, || false, |_, _| panic!("renewed on an older delivery")));

        // A byte from the new address allows the next renewal.
        let target = Target::new(Some(address("file")), address("a"));
        assert!(target.renew(0, || false, follow("a", "b")));
        target.note_delivery(1, Instant::now());
        assert!(target.renew(1, || false, follow("b", "c")));
        assert_eq!(target.current(), (address("c"), 2));
        assert!(!target.renew(2, || false, |_, _| panic!("renewed without progress")));
    }

    #[test]
    fn a_renewal_that_fails_is_final_and_a_direct_address_is_never_renewed() {
        let target = Target::new(Some(address("file")), address("a"));
        assert!(!target.renew(0, || false, |_, _| None));
        assert!(!target.renew(0, || false, |_, _| panic!("asked again after a failure")));
        assert_eq!(target.current(), (address("a"), 0));

        let direct = Target::new(None, address("file"));
        assert!(!direct.renew(
            0,
            || false,
            |_, _| panic!("a direct address has no source to ask")
        ));
    }

    #[test]
    fn workers_that_are_refused_together_renew_the_target_once() {
        let target = Arc::new(Target::new(Some(address("file")), address("a")));
        let asked = Arc::new(AtomicUsize::new(0));
        let workers = (0..8)
            .map(|_| {
                let (target, asked) = (target.clone(), asked.clone());
                thread::spawn(move || {
                    target.renew(
                        0,
                        || false,
                        |_, _| {
                            asked.fetch_add(1, Ordering::AcqRel);
                            thread::sleep(Duration::from_millis(20));
                            Some(address("b"))
                        },
                    )
                })
            })
            .collect::<Vec<_>>();
        for worker in workers {
            assert!(worker.join().unwrap());
        }
        assert_eq!(asked.load(Ordering::Acquire), 1);
        assert_eq!(target.current(), (address("b"), 1));
    }

    const ENOUGH: Duration = Duration::from_secs(5);

    /// A renewal that is under way: it has begun and ends when `release` is sent.
    struct Renewal {
        release: mpsc::Sender<()>,
        worker: thread::JoinHandle<bool>,
    }

    impl Renewal {
        fn begin(target: &Arc<Target>, panics: bool) -> Self {
            let (started_tx, started_rx) = mpsc::channel();
            let (release, release_rx) = mpsc::channel::<()>();
            let target = target.clone();
            let worker = thread::spawn(move || {
                target.renew(
                    0,
                    || false,
                    |_, _| {
                        started_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        assert!(!panics, "the renewal panics");
                        Some(address("b"))
                    },
                )
            });
            started_rx.recv_timeout(ENOUGH).unwrap();
            Self { release, worker }
        }

        fn end(self) -> thread::Result<bool> {
            self.release.send(()).unwrap();
            self.worker.join()
        }
    }

    /// Runs `work` on another thread, so that a call that waits fails the test by `ENOUGH`
    /// instead of hanging it.
    fn on_a_thread<T: Send + 'static>(
        work: impl FnOnce() -> T + Send + 'static,
    ) -> mpsc::Receiver<T> {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(work());
        });
        rx
    }

    #[test]
    fn a_renewal_in_progress_holds_no_lock_and_makes_no_worker_wait_for_the_address() {
        let target = Arc::new(Target::new(Some(address("file")), address("a")));
        let renewal = Renewal::begin(&target, false);
        let asked = on_a_thread({
            let target = target.clone();
            move || target.current()
        });
        let got = asked.recv_timeout(ENOUGH);
        // Released before the check, so that a failure does not leave the renewal waiting.
        assert!(renewal.end().unwrap());
        assert_eq!(got, Ok((address("a"), 0)));
        assert_eq!(target.current(), (address("b"), 1));
    }

    #[test]
    fn a_worker_refused_during_a_renewal_waits_for_its_result() {
        let target = Arc::new(Target::new(Some(address("file")), address("a")));
        let renewal = Renewal::begin(&target, false);
        let waiter = on_a_thread({
            let target = target.clone();
            move || target.renew(0, || false, |_, _| panic!("a second renewal began"))
        });
        // It has no result to use yet, however long it waits.
        assert!(waiter.recv_timeout(Duration::from_millis(500)).is_err());
        assert!(renewal.end().unwrap());
        assert_eq!(waiter.recv_timeout(ENOUGH), Ok(true));
    }

    #[test]
    fn a_worker_that_waits_for_a_renewal_gives_up_when_the_transfer_is_stopped() {
        let target = Arc::new(Target::new(Some(address("file")), address("a")));
        let renewal = Renewal::begin(&target, false);
        let stopped = Arc::new(AtomicBool::new(false));
        let waiter = on_a_thread({
            let (target, stopped) = (target.clone(), stopped.clone());
            move || {
                target.renew(
                    0,
                    || stopped.load(Ordering::Acquire),
                    |_, _| panic!("a second renewal began"),
                )
            }
        });
        assert!(waiter.recv_timeout(Duration::from_millis(300)).is_err());
        stopped.store(true, Ordering::Release);
        let got = waiter.recv_timeout(ENOUGH);
        assert!(renewal.end().unwrap());
        assert_eq!(got, Ok(false));
    }

    #[test]
    fn a_renewal_that_panics_wakes_its_waiters_and_counts_as_failed() {
        let target = Arc::new(Target::new(Some(address("file")), address("a")));
        let renewal = Renewal::begin(&target, true);
        let waiter = on_a_thread({
            let target = target.clone();
            move || target.renew(0, || false, |_, _| panic!("a second renewal began"))
        });
        assert!(waiter.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(renewal.end().is_err());
        assert_eq!(waiter.recv_timeout(ENOUGH), Ok(false));
        assert!(!target.renew(0, || false, |_, _| panic!("asked again after a panic")));
    }
}

mod digest;
#[cfg(test)]
mod loopback;
