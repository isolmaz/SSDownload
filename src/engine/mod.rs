use crate::{
    install, media,
    model::*,
    network::{ConnectionLease, NetworkGovernor},
    paths::AppPaths,
    store::{HeldRecord, Store},
    transfer,
};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Datelike, Local, TimeZone, Timelike, Utc};
use curl::easy::List;
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, RwLock,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use url::Url;
use uuid::Uuid;
use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_TIMEOUT},
    System::Threading::{
        GetProcessTimes, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE,
    },
};

mod completion;
mod finalize;
mod folders;
mod hold;
mod program;
mod refresh;
mod scheduling;
mod sync;
use completion::*;
use finalize::*;
use folders::*;
use hold::*;
use program::{run_for, run_for_finished_files};
use refresh::*;
use scheduling::*;
pub(crate) use sync::verify_file_result;
use sync::*;

type Reply<T> = mpsc::SyncSender<std::result::Result<T, String>>;

#[derive(Clone)]
pub struct Engine {
    inner: Arc<EngineInner>,
}

struct EngineInner {
    sender: mpsc::SyncSender<Message>,
    snapshot: Arc<RwLock<EngineSnapshot>>,
    network: NetworkGovernor,
    actor: Mutex<Option<JoinHandle<()>>>,
    closed: AtomicBool,
    /// When Windows was last asked to shut the computer down.
    shutdown_asked: Arc<Mutex<Option<Instant>>>,
}

/// Commands and worker events that can wait for the actor.
const CHANNEL_CAPACITY: usize = 512;

// Commands cross a bounded actor channel; the largest payload carries Settings/Job
// and boxing every variant would churn every match arm for a stack-sized value.
#[allow(clippy::large_enum_variant)]
enum Message {
    Command(Command),
    Worker(WorkerEvent),
}

enum Command {
    Add(Box<AddRequest>, Reply<Vec<String>>),
    Pause(Vec<String>, Reply<()>),
    Resume(Vec<String>, Reply<()>),
    Remove(Vec<String>, bool, Reply<()>),
    PauseAll(Reply<()>),
    SetSpeedLimit(Vec<String>, u64, Reply<()>),
    Reorder(Vec<String>, bool, Reply<()>),
    MoveBefore(Vec<String>, String, Reply<()>),
    StartNow(String, Reply<()>),
    FinishRecording(String, Reply<()>),
    SetOpenWhenDone(String, bool, Reply<()>),
    Rename(String, String, Reply<()>),
    RetryFailed(Reply<()>),
    ResumeAll(Reply<()>),
    ClearCompleted(Reply<()>),
    UpdateSettings(Box<Settings>, Reply<()>),
    BeginSourceRefresh(String, Reply<SourceRefreshTicket>),
    CompleteSourceRefresh(String, String, Box<AddRequest>, bool, Reply<()>),
    BeginFolderChange(String, PathBuf, Reply<Option<FolderChange>>),
    CreateQueue(String, Reply<String>),
    RenameQueue(String, String, Reply<()>),
    DeleteQueue(String, Reply<()>),
    MoveToQueue(Vec<String>, String, Reply<()>),
    UpdateQueuePolicy(QueuePolicy, Reply<()>),
    CancelCompletionAction(String, Reply<()>),
    SetShutdownWhenDone(bool, Reply<()>),
    RunSynchronization(String, Reply<()>),
    BeginBrowserTransfer(String, u32, u64, bool, Reply<(Job, u64)>),
    BrowserTransferPrepared(String, u64, u64, Reply<()>),
    BrowserTransferJob(String, Reply<(Job, u64)>),
    BrowserTransferProgress(String, u64, u64, Option<u64>, Reply<()>),
    TryBeginBrowserRequest(String, u64, String, Reply<bool>),
    EndBrowserRequest(String, u64, String, Reply<()>),
    PauseBrowserTransfer(String, u64, Reply<()>),
    ReleaseBrowserTransfer(String, u64, Reply<()>),
    FinishBrowserTransfer(String, u64, PathBuf, u64, Reply<()>),
    Shutdown,
}

enum WorkerEvent {
    Progress {
        id: String,
        generation: u64,
        value: TransferProgress,
    },
    Finished {
        id: String,
        generation: u64,
        result: std::result::Result<TransferResult, TransferFailure>,
    },
    SourceRefreshPrepared {
        generation: u64,
        result: std::result::Result<PreparedSourceRefresh, String>,
    },
    SynchronizationFinished {
        policy: SyncPolicy,
        result: std::result::Result<SyncOutcome, String>,
    },
    /// The files of a job whose folder changes have moved, or not.
    FolderChanged {
        id: String,
        result: std::result::Result<(), String>,
        reply: Reply<()>,
    },
    /// The program for finished files did not start.
    ProgramFailed { message: String },
}

#[derive(Debug)]
enum PreparedSourceRefresh {
    Media(media::PreparedSourceRefresh),
    Direct(transfer::PreparedSourceRefresh),
}

struct SyncOutcome {
    etag: Option<String>,
    last_modified: Option<String>,
    content_sha256: Option<String>,
    changed: bool,
    /// The file this run put in its place, if it did.
    file: Option<PathBuf>,
    /// A note on a file that was published although something about it failed.
    warning: Option<String>,
}

struct RunningSynchronization {
    control: TransferControl,
    handle: JoinHandle<()>,
}

#[derive(Debug)]
enum DesiredStop {
    None,
    Pause,
    Resume,
    Remove { delete_file: bool },
    Shutdown,
}

/// Host of a job's source, for the event log (empty when the address has no host).
fn source_host_of(job: &Job) -> String {
    crate::logging::host_of(&job.request.url).unwrap_or_default()
}

/// Failure event for a job: the stable code when the message carries one, the classified
/// stage and kind otherwise, so the log states where the transfer broke.
fn failure_event(job: &Job, message: &str) -> crate::logging::Event {
    let (stage, kind) = crate::media::classify_download_error(message, &job.request);
    // The classifier's stages are parts of a media download; a file transfer has none.
    let stage = if job.request.kind == DownloadKind::File
        && !transfer::request_requires_media_pipeline(&job.request)
    {
        "file"
    } else {
        crate::media::failure_stage_name(stage)
    };
    let detail = format!("stage={stage} kind={kind} {message}");
    match crate::error_codes::from_text(message) {
        Some(code) => {
            crate::logging::Event::failure("job.fail", code, detail).host(source_host_of(job))
        }
        None => crate::logging::Event::new("job.fail", crate::logging::EventLevel::Error)
            .outcome(crate::logging::Outcome::Failed)
            .host(source_host_of(job))
            .detail(detail),
    }
}

/// The word the job log uses for a download kind, whatever the interface language.
fn kind_name(kind: DownloadKind) -> &'static str {
    match kind {
        DownloadKind::Auto => "auto",
        DownloadKind::File => "file",
        DownloadKind::Video => "video",
        DownloadKind::Audio => "audio",
    }
}

/// The word the job log uses for a job state, whatever the interface language.
fn state_name(state: JobState) -> &'static str {
    match state {
        JobState::Queued => "queued",
        JobState::Scheduled => "scheduled",
        JobState::Connecting => "connecting",
        JobState::Downloading => "downloading",
        JobState::Processing => "processing",
        JobState::Paused => "paused",
        JobState::AwaitingSource => "awaiting source",
        JobState::Completed => "completed",
        JobState::Failed => "failed",
        JobState::Cancelled => "cancelled",
    }
}

/// A count that the transfer may not know yet, for the job log.
fn known(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".to_owned(), |value| value.to_string())
}

/// The state and phase of a download as the job log states them when either changes.
fn stage_detail(state: JobState, phase_name: &str, progress: &TransferProgress) -> String {
    format!(
        "state={} phase={phase_name} total={}",
        state_name(state),
        known(progress.total)
    )
}

/// The periodic account of a running transfer in the job log.
fn progress_detail(progress: &TransferProgress) -> String {
    format!(
        "downloaded={} total={} speed={}B/s eta={}",
        progress.downloaded,
        known(progress.total),
        progress.speed,
        progress
            .eta
            .map_or_else(|| "unknown".to_owned(), |seconds| format!("{seconds}s"))
    )
}

/// Short, human-readable summary of what was requested, for `job.add`.
fn job_selection(job: &Job) -> String {
    let request = &job.request;
    let mut parts = vec![format!("kind={}", kind_name(request.kind))];
    if let Some(format) = &request.format_id {
        parts.push(format!("format={format}"));
    }
    if let Some(height) = request.exact_height.or(request.max_height) {
        parts.push(format!("height={height}"));
    }
    if let Some(container) = &request.container {
        parts.push(format!("container={container}"));
    }
    if let Some(language) = &request.audio_language {
        parts.push(format!("audio={language}"));
    }
    if !request.subtitle_languages.is_empty() {
        parts.push(format!(
            "subtitles={}",
            request.subtitle_languages.join(",")
        ));
    }
    parts.push(format!("name={}", job.name));
    parts.join(" ")
}

struct ActiveJob {
    /// Configured direct HTTP Range worker ceiling. Actual sockets acquire the
    /// shared governor individually rather than reserving guessed capacity.
    direct_connections: u8,
    /// The yt-dlp `--concurrent-fragments` value, if this job may use media.
    media_fragment_connections: u8,
    generation: u64,
    control: TransferControl,
    handle: JoinHandle<()>,
    desired: DesiredStop,
    last_persist: Instant,
    /// Last time a periodic progress sample was written to the event log.
    last_log: Instant,
    /// The phase the job log last stated for this attempt.
    phase_name: &'static str,
    /// Start of the current attempt, reported as the age of a progress sample.
    attempt_started: Instant,
    /// Started through "Hemen başlat": exempt from the concurrency limits.
    forced: bool,
}

#[derive(Clone, Copy)]
struct ConnectionAllocation {
    direct: u8,
    media_fragments: u8,
    usage_modes: UsageModes,
}

struct ActiveSourceRefresh {
    id: String,
    control: TransferControl,
    handle: JoinHandle<()>,
    reply: Option<Reply<()>>,
    token: String,
    request: AddRequest,
    restart: bool,
    expected_path: PathBuf,
    expected_work_dir: Option<PathBuf>,
    expected_updated_at: i64,
}

#[derive(Clone)]
struct SourceRefreshGrant {
    token: String,
    expires_at: i64,
    generation: u64,
    request: AddRequest,
}

struct BrowserTransferSender(HANDLE);
unsafe impl Send for BrowserTransferSender {}

impl BrowserTransferSender {
    fn open(pid: u32, started_at: u64) -> Result<Self> {
        if pid == 0 {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı aktarım gönderici işlemi geçersiz",
                    "Browser transfer sender process is invalid"
                )
            );
        }
        let handle = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            )
        };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error()).context(crate::i18n::ui(
                "Tarayıcı aktarım gönderici işlemi açılamadı",
                "The browser transfer sender process could not be opened",
            ));
        }
        let sender = Self(handle);
        if process_started_at(sender.0)? != started_at || !sender.is_alive() {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı aktarım göndericisi artık aynı işlem değil",
                    "The browser transfer sender is no longer the same process"
                )
            );
        }
        Ok(sender)
    }

    fn is_alive(&self) -> bool {
        (unsafe { WaitForSingleObject(self.0, 0) }) == WAIT_TIMEOUT
    }
}

impl Drop for BrowserTransferSender {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

struct BrowserTransferLease {
    generation: u64,
    sender: BrowserTransferSender,
    requests: BTreeMap<String, ConnectionLease>,
    ended_requests: VecDeque<String>,
    sender_exited: bool,
    /// The job was not authorized for a transfer to the browser, such as a download the app's
    /// own downloader had begun: sending it to the browser starts the download over.
    handed_over: bool,
}

fn process_started_at(handle: HANDLE) -> Result<u64> {
    let zero = || FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut created = zero();
    let mut exited = zero();
    let mut kernel = zero();
    let mut user = zero();
    if unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
        return Err(std::io::Error::last_os_error()).context(crate::i18n::ui(
            "Tarayıcı aktarım gönderici başlangıcı okunamadı",
            "The browser transfer sender start time could not be read",
        ));
    }
    Ok(u64::from(created.dwLowDateTime) | (u64::from(created.dwHighDateTime) << 32))
}

struct Actor {
    paths: AppPaths,
    network: NetworkGovernor,
    /// When Windows was last asked to shut the computer down, shared with the handle.
    shutdown_asked: Arc<Mutex<Option<Instant>>>,
    store: Store,
    jobs: BTreeMap<String, Job>,
    settings: Settings,
    snapshot: Arc<RwLock<EngineSnapshot>>,
    sender: mpsc::SyncSender<Message>,
    receiver: mpsc::Receiver<Message>,
    active: HashMap<String, ActiveJob>,
    retry_at: HashMap<String, Instant>,
    retry_connection_caps: HashMap<String, u8>,
    /// The jobs whose next run only finishes what they recorded of a live stream.
    finishing: BTreeSet<String>,
    /// The most bytes each job has retained so far in this session. An attempt is progress
    /// only above it, so work that is discarded and fetched again cannot renew the budget.
    retained_high: HashMap<String, u64>,
    source_refresh: HashMap<String, SourceRefreshGrant>,
    source_refresh_workers: HashMap<u64, ActiveSourceRefresh>,
    browser_transfers: BTreeMap<String, BrowserTransferLease>,
    /// The jobs whose files another thread is taking to a new folder.
    moving: HashMap<String, TransferControl>,
    /// The requested host cap is already applied to new acquisitions, while
    /// this records whether pre-existing actual sockets still need to drain.
    network_limit_pending: bool,
    queue_cursor: usize,
    quota_accounted: HashMap<String, u64>,
    completion_armed: BTreeSet<String>,
    completion_countdown: Option<Countdown>,
    /// When the scheduler last went over the countdown, or began it since.
    countdown_checked: Instant,
    shutdown_when_done: ShutdownWhenDone,
    completion_events: Vec<CompletionEvent>,
    last_event_id: u64,
    synchronization_running: HashMap<String, RunningSynchronization>,
    next_generation: u64,
    stopping: bool,
    persistence_error: Option<String>,
    warning: Option<String>,
    revision: u64,
    last_publish: Instant,
    dirty: bool,
    last_recovery: Instant,
    /// Whether this thread currently asks Windows to stay awake.
    keeping_awake: bool,
    hold: Hold,
    hold_monitor: HoldMonitor,
    /// Last history pruning pass.
    history_checked: Instant,
}

impl Engine {
    pub fn open(paths: AppPaths) -> Result<Self> {
        Self::open_with(paths, Box::new(WindowsSensors), HOLD_POLL)
    }

    fn open_with(paths: AppPaths, sensors: Box<dyn Sensors>, hold_poll: Duration) -> Result<Self> {
        let mut store = Store::open(&paths.database)?;
        let mut settings = store.load_settings()?.unwrap_or_else(Settings::first_run);
        let mut settings_migrated = false;
        if settings.download_dir.as_os_str().is_empty() {
            settings.download_dir = paths.download_dir.clone();
            settings_migrated = true;
        }
        // serde fills an absent Vec with empty for a 1.3.3 record. Introduce the
        // named default queue once without marking onboarding as completed.
        if settings.queues.is_empty() {
            let queue = QueuePolicy {
                concurrency: settings.max_active.max(1),
                ..QueuePolicy::default()
            };
            settings.queues.push(queue);
            settings_migrated = true;
        }
        settings_migrated |= settings.adopt_current_defaults();
        settings_migrated |= settings.proxy.drop_login_in_unused_address();
        if settings_migrated {
            store.save_settings(&settings)?;
        }
        if let Err(error) = validate_settings(&settings) {
            store.warnings.push(crate::i18n::ui_format!(
                "Ayar sınırları düzeltildi: {error}",
                "Settings limits were corrected: {error}",
                error = error
            ));
            repair_settings(&mut settings, &paths);
            store.save_settings(&settings)?;
        }
        store
            .warnings
            .extend(crate::proxy::configure_site_logins(&settings.site_logins));
        if let Err(error) = crate::proxy::configure(&settings.proxy) {
            store.warnings.push(crate::i18n::ui_format!(
                "Proxy ayarı uygulanamadı, doğrudan bağlanılıyor: {error:#}",
                "The proxy setting could not be applied; connecting directly: {error:#}",
                error = error
            ));
        }
        let network = NetworkGovernor::new(settings.per_host_limit);
        if std::fs::create_dir_all(&settings.download_dir).is_err() {
            store
                .warnings
                .push(crate::i18n::ui(
                    "İndirme klasörüne erişilemiyor. Ayarlar'dan yeni bir hedef seçin; mevcut hedef değişmedi.",
                    "The download folder is not accessible. Choose a new destination in Settings; the current destination was unchanged.",
                )
                    .into());
        }
        crate::media::sweep_stale_cookie_jars();
        let mut jobs = store.recover_interrupted()?;
        let queue_ids = settings
            .queues
            .iter()
            .map(|queue| queue.id.as_str())
            .collect::<BTreeSet<_>>();
        let mut queue_migrations = Vec::new();
        for job in &mut jobs {
            if job
                .request
                .queue_id
                .as_deref()
                .is_none_or(|id| !queue_ids.contains(id))
            {
                job.request.queue_id = Some(DEFAULT_QUEUE_ID.into());
                queue_migrations.push(job.clone());
            }
        }
        if !queue_migrations.is_empty() {
            store.save_jobs(&queue_migrations)?;
        }
        let mut removed_ids = BTreeSet::new();
        let mut finished = Vec::new();
        let moves = crate::recovery::begun_moves(&paths);
        for job in &mut jobs {
            if job.remove_requested.is_none() && moves.contains(&job.id) {
                let warning = if job.state == JobState::Completed {
                    crate::recovery::end_move(&paths, &job.id, None)
                        .err()
                        .map(|error| leftovers_text(&error))
                } else {
                    settle_move(&paths, &mut store, job)
                        .unwrap_or_else(|error| Some(format!("{}: {error:#}", job.name)))
                };
                store.warnings.extend(warning);
            }
            if let Some(delete) = job.remove_requested {
                match crate::recovery::remove(&paths, job, delete) {
                    Ok(()) => {
                        store.delete_job(&job.id)?;
                        removed_ids.insert(job.id.clone());
                    }
                    Err(error) => {
                        job.state = JobState::Cancelled;
                        job.error = Some(error.to_string());
                        store.save_job(job)?;
                    }
                }
            } else if job.state != JobState::Completed {
                match crate::recovery::recovered(&paths, &job.id) {
                    Ok(Some(done)) => {
                        complete_job(&paths, job, done, recovered_phase());
                        store.save_job(job)?;
                        crate::logging::record_job(
                            &job.id,
                            crate::logging::Event::info("job.recovered")
                                .host(source_host_of(job))
                                .outcome(crate::logging::Outcome::Ok)
                                .detail(format!(
                                    "completed from the record file={} bytes={}",
                                    crate::logging::file_name(&job.path),
                                    job.downloaded
                                )),
                        );
                        finished.push(job.clone());
                        if let Err(error) = crate::recovery::acknowledge(&paths, job) {
                            store.warnings.push(leftovers_text(&error));
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        job.state = JobState::Paused;
                        job.error = Some(error.to_string());
                        store.save_job(job)?;
                    }
                }
            }
        }
        jobs.retain(|job| !removed_ids.contains(&job.id));
        // Completed records keep no session material (see `AddRequest::forget_session`).
        let mut forgotten = Vec::new();
        for job in jobs
            .iter_mut()
            .filter(|job| job.state == JobState::Completed)
        {
            // Ranges are never stored: a completed job read back has all its bytes.
            job.ranges = Some(Arc::from([(0, job.total.unwrap_or(job.downloaded))]));
            if job.request.holds_session() {
                job.request.forget_session();
                forgotten.push(job.clone());
            }
        }
        if !forgotten.is_empty() {
            store.save_jobs(&forgotten)?;
        }
        let local = Local::now();
        let quota_rolled = refresh_queue_quota_periods_at(&mut settings, &local);
        if quota_rolled {
            settings.settings_revision = settings.settings_revision.wrapping_add(1).max(1);
        }
        let mut scheduling_changes = Vec::new();
        for job in &mut jobs {
            if reconcile_job_scheduling_state_at(&settings, job, &local) {
                scheduling_changes.push(job.clone());
            }
        }
        if quota_rolled || !scheduling_changes.is_empty() {
            store.save_jobs_and_settings(&scheduling_changes, &settings)?;
        }
        let warning = (!store.warnings.is_empty()).then(|| store.warnings.join("\n"));
        let job_map = jobs
            .into_iter()
            .map(|job| (job.id.clone(), job))
            .collect::<BTreeMap<_, _>>();
        let quota_accounted = job_map
            .iter()
            .map(|(id, job)| (id.clone(), job.downloaded))
            .collect::<HashMap<_, _>>();
        let completion_armed = job_map
            .values()
            .filter(|job| !job.state.is_terminal())
            .map(|job| job_queue_id(job).to_owned())
            .collect::<BTreeSet<_>>();
        let mut initial = make_snapshot(&job_map, &settings, None, &[]);
        initial.warning = warning.clone();
        let mut hold_monitor = HoldMonitor::new(sensors, hold_poll);
        initial.hold = hold_monitor.current(&settings);
        let snapshot = Arc::new(RwLock::new(initial));
        let (sender, receiver) = mpsc::sync_channel(CHANNEL_CAPACITY);
        for job in &finished {
            run_for_finished_files(&paths, &settings, job, &sender);
        }
        let actor_sender = sender.clone();
        let actor_snapshot = snapshot.clone();
        let actor_network = network.clone();
        let shutdown_asked = Arc::default();
        let actor_shutdown_asked = Arc::clone(&shutdown_asked);
        let handle = thread::Builder::new()
            .name("ssdownload-engine".into())
            .spawn(move || {
                Actor {
                    paths,
                    network: actor_network,
                    store,
                    jobs: job_map,
                    settings,
                    snapshot: actor_snapshot,
                    shutdown_asked: actor_shutdown_asked,
                    sender: actor_sender,
                    receiver,
                    active: HashMap::new(),
                    retry_at: HashMap::new(),
                    retry_connection_caps: HashMap::new(),
                    finishing: BTreeSet::new(),
                    retained_high: HashMap::new(),
                    source_refresh: HashMap::new(),
                    source_refresh_workers: HashMap::new(),
                    browser_transfers: BTreeMap::new(),
                    moving: HashMap::new(),
                    network_limit_pending: false,
                    queue_cursor: 0,
                    quota_accounted,
                    completion_armed,
                    completion_countdown: None,
                    countdown_checked: Instant::now(),
                    shutdown_when_done: ShutdownWhenDone::default(),
                    completion_events: Vec::new(),
                    last_event_id: 0,
                    synchronization_running: HashMap::new(),
                    next_generation: 1,
                    stopping: false,
                    persistence_error: None,
                    warning,
                    revision: 1,
                    last_publish: Instant::now() - Duration::from_secs(1),
                    dirty: false,
                    last_recovery: Instant::now(),
                    keeping_awake: false,
                    hold: Hold::default(),
                    hold_monitor,
                    history_checked: Instant::now() - Duration::from_secs(7200),
                }
                .run();
            })
            .context(crate::i18n::ui(
                "İndirme motoru başlatılamadı",
                "The download engine could not be started",
            ))?;
        Ok(Self {
            inner: Arc::new(EngineInner {
                sender,
                snapshot,
                network,
                actor: Mutex::new(Some(handle)),
                closed: AtomicBool::new(false),
                shutdown_asked,
            }),
        })
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        match self.inner.snapshot.try_read() {
            Ok(value) => value.clone(),
            Err(_) => self
                .inner
                .snapshot
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
        }
    }

    pub(crate) fn network_governor(&self) -> NetworkGovernor {
        self.inner.network.clone()
    }

    /// Whether a completion action has just asked Windows to shut the computer down. It counts for
    /// a minute, by when Windows has begun or something has called it off.
    pub(crate) fn computer_shuts_down(&self) -> bool {
        self.inner
            .shutdown_asked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|asked| asked.elapsed() < Duration::from_secs(60))
    }

    pub fn add(&self, request: AddRequest) -> Result<Vec<String>> {
        // Creating the destination folder can be slow (a network share, a waking disk).
        // It happens here, on the caller's thread, so the actor that also serves every
        // running transfer only finds the folder in place. The actor still decides and
        // validates the final path.
        if let Ok(url) = Url::parse(&request.url) {
            let settings = self.snapshot().settings;
            let directory = request
                .directory
                .clone()
                .filter(|directory| is_safe_folder(directory))
                .unwrap_or_else(|| default_folder(&settings, &request, &url));
            let _ = std::fs::create_dir_all(directory);
        }
        self.request(|reply| Command::Add(Box::new(request), reply))
    }
    /// Why `add` would refuse `request`, if it would, and the folder it would save to.
    pub(crate) fn preview(&self, request: &AddRequest) -> Result<PathBuf> {
        let settings = self.snapshot().settings;
        let mut request = request.clone();
        let url = check_request(&settings, &mut request)?;
        Ok(request
            .directory
            .take()
            .unwrap_or_else(|| default_folder(&settings, &request, &url)))
    }
    pub fn pause(&self, id: &str) -> Result<()> {
        self.pause_jobs(vec![id.into()])
    }
    pub fn resume(&self, id: &str) -> Result<()> {
        self.resume_jobs(vec![id.into()])
    }
    pub fn remove(&self, id: &str, delete_file: bool) -> Result<()> {
        self.remove_jobs(vec![id.into()], delete_file)
    }
    /// Pauses the listed jobs. One that cannot be paused is left out; the call fails when that is
    /// every one of them. `resume_jobs` does the same.
    pub fn pause_jobs(&self, ids: Vec<String>) -> Result<()> {
        self.request(|reply| Command::Pause(ids, reply))
    }
    pub fn resume_jobs(&self, ids: Vec<String>) -> Result<()> {
        self.request(|reply| Command::Resume(ids, reply))
    }
    /// Removes the listed jobs, and with `delete_file` their files. A job whose files cannot be
    /// deleted stays in the list with the error, which the call returns.
    pub fn remove_jobs(&self, ids: Vec<String>, delete_file: bool) -> Result<()> {
        self.request(|reply| Command::Remove(ids, delete_file, reply))
    }
    pub fn pause_all(&self) -> Result<()> {
        self.request(Command::PauseAll)
    }
    pub fn set_speed_limit(&self, ids: Vec<String>, kib: u64) -> Result<()> {
        self.request(|reply| Command::SetSpeedLimit(ids, kib, reply))
    }
    pub fn reorder(&self, ids: Vec<String>, top: bool) -> Result<()> {
        self.request(|reply| Command::Reorder(ids, top, reply))
    }
    pub fn move_before(&self, ids: Vec<String>, target: String) -> Result<()> {
        self.request(|reply| Command::MoveBefore(ids, target, reply))
    }
    pub fn start_now(&self, id: &str) -> Result<()> {
        self.request(|reply| Command::StartNow(id.into(), reply))
    }
    pub fn finish_recording(&self, id: &str) -> Result<()> {
        self.request(|reply| Command::FinishRecording(id.into(), reply))
    }
    pub fn set_open_when_done(&self, id: &str, value: bool) -> Result<()> {
        self.request(|reply| Command::SetOpenWhenDone(id.into(), value, reply))
    }
    pub fn rename(&self, id: &str, name: &str) -> Result<()> {
        self.request(|reply| Command::Rename(id.into(), name.into(), reply))
    }
    pub fn retry_failed(&self) -> Result<()> {
        self.request(Command::RetryFailed)
    }
    pub fn resume_all(&self) -> Result<()> {
        self.request(Command::ResumeAll)
    }
    pub fn clear_completed(&self) -> Result<()> {
        self.request(Command::ClearCompleted)
    }
    pub fn update_settings(&self, settings: Settings) -> Result<()> {
        self.request(|reply| Command::UpdateSettings(Box::new(settings), reply))
    }
    pub fn begin_source_refresh(&self, id: &str) -> Result<SourceRefreshTicket> {
        self.request(|reply| Command::BeginSourceRefresh(id.into(), reply))
    }
    pub fn complete_source_refresh(
        &self,
        id: &str,
        token: &str,
        request: AddRequest,
        restart: bool,
    ) -> Result<()> {
        self.request(|reply| {
            Command::CompleteSourceRefresh(
                id.into(),
                token.into(),
                Box::new(request),
                restart,
                reply,
            )
        })
    }
    pub fn create_queue(&self, name: String) -> Result<String> {
        self.request(|reply| Command::CreateQueue(name, reply))
    }
    pub fn rename_queue(&self, id: String, name: String) -> Result<()> {
        self.request(|reply| Command::RenameQueue(id, name, reply))
    }
    pub fn delete_queue(&self, id: String) -> Result<()> {
        self.request(|reply| Command::DeleteQueue(id, reply))
    }
    pub fn move_to_queue(&self, ids: Vec<String>, queue_id: String) -> Result<()> {
        self.request(|reply| Command::MoveToQueue(ids, queue_id, reply))
    }
    pub fn update_queue_policy(&self, queue: QueuePolicy) -> Result<()> {
        self.request(|reply| Command::UpdateQueuePolicy(queue, reply))
    }
    pub fn cancel_completion_action(&self, queue_id: String) -> Result<()> {
        self.request(|reply| Command::CancelCompletionAction(queue_id, reply))
    }
    pub fn set_shutdown_when_done(&self, enabled: bool) -> Result<()> {
        self.request(|reply| Command::SetShutdownWhenDone(enabled, reply))
    }
    pub fn run_synchronization(&self, id: String) -> Result<()> {
        self.request(|reply| Command::RunSynchronization(id, reply))
    }
    pub fn begin_browser_transfer(
        &self,
        id: &str,
        sender_pid: u32,
        sender_started_at: u64,
        restart: bool,
    ) -> Result<(Job, u64)> {
        self.request(|reply| {
            Command::BeginBrowserTransfer(id.into(), sender_pid, sender_started_at, restart, reply)
        })
    }
    /// The receiver has the transfer's work ready and goes on from the `committed` bytes it
    /// holds of it.
    pub fn browser_transfer_prepared(
        &self,
        id: &str,
        generation: u64,
        committed: u64,
    ) -> Result<()> {
        self.request(|reply| {
            Command::BrowserTransferPrepared(id.into(), generation, committed, reply)
        })
    }
    pub fn browser_transfer_job(&self, id: &str) -> Result<(Job, u64)> {
        self.request(|reply| Command::BrowserTransferJob(id.into(), reply))
    }
    pub fn browser_transfer_progress(
        &self,
        id: &str,
        generation: u64,
        downloaded: u64,
        total: Option<u64>,
    ) -> Result<()> {
        self.request(|reply| {
            Command::BrowserTransferProgress(id.into(), generation, downloaded, total, reply)
        })
    }
    pub(crate) fn try_begin_browser_request(
        &self,
        id: &str,
        generation: u64,
        request_id: &str,
    ) -> Result<bool> {
        self.request(|reply| {
            Command::TryBeginBrowserRequest(id.into(), generation, request_id.into(), reply)
        })
    }
    pub(crate) fn end_browser_request(
        &self,
        id: &str,
        generation: u64,
        request_id: &str,
    ) -> Result<()> {
        self.request(|reply| {
            Command::EndBrowserRequest(id.into(), generation, request_id.into(), reply)
        })
    }
    pub fn pause_browser_transfer(&self, id: &str, generation: u64) -> Result<()> {
        self.request(|reply| Command::PauseBrowserTransfer(id.into(), generation, reply))
    }
    pub fn release_browser_transfer(&self, id: &str, generation: u64) -> Result<()> {
        self.request(|reply| Command::ReleaseBrowserTransfer(id.into(), generation, reply))
    }
    pub fn finish_browser_transfer(
        &self,
        id: &str,
        generation: u64,
        path: PathBuf,
        bytes: u64,
    ) -> Result<()> {
        self.request(|reply| {
            Command::FinishBrowserTransfer(id.into(), generation, path, bytes, reply)
        })
    }

    pub fn shutdown(&self) {
        if !self.inner.closed.swap(true, Ordering::AcqRel) {
            let _ = self.inner.sender.send(Message::Command(Command::Shutdown));
        }
        let mut actor = self.inner.actor.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = actor.take() {
            let _ = handle.join();
        }
    }

    fn request<T>(&self, make: impl FnOnce(Reply<T>) -> Command) -> Result<T> {
        if self.inner.closed.load(Ordering::Acquire) {
            bail!(
                "{}",
                crate::i18n::ui("İndirme motoru kapalı", "The download engine is closed")
            );
        }
        self.ask(|reply| Message::Command(make(reply)))
    }

    /// Sends the actor a message and waits for its answer.
    fn ask<T>(&self, make: impl FnOnce(Reply<T>) -> Message) -> Result<T> {
        let (sender, receiver) = mpsc::sync_channel(1);
        self.inner.sender.send(make(sender)).map_err(|_| {
            anyhow!(
                "{}",
                crate::i18n::ui("İndirme motoru kapalı", "The download engine is closed")
            )
        })?;
        receiver
            .recv()
            .map_err(|_| {
                anyhow!(
                    "{}",
                    crate::i18n::ui(
                        "İndirme motoru yanıt vermedi",
                        "The download engine did not respond"
                    )
                )
            })?
            .map_err(anyhow::Error::msg)
    }
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.sender.send(Message::Command(Command::Shutdown));
        }
        let mut actor = self.actor.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = actor.take() {
            let _ = handle.join();
        }
    }
}

impl Actor {
    fn run(mut self) {
        self.refresh_hold();
        self.publish();
        while !self.stopping {
            let received = self.receiver.recv_timeout(Duration::from_millis(150));
            // One faulty message must not end the engine: a panic is recorded, surfaced as a
            // warning and the loop keeps serving. A command's caller sees its reply dropped.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                match received {
                    Ok(message) => self.receive(message),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => self.begin_shutdown(),
                }
                // Messages that wait already share one scheduling pass. Their number is bounded, so
                // a steady stream of reports cannot keep the pass from running.
                for _ in 1..CHANNEL_CAPACITY {
                    if self.stopping {
                        break;
                    }
                    match self.receiver.try_recv() {
                        Ok(message) => self.receive(message),
                        Err(_) => break,
                    }
                }
                if self.dirty && self.last_publish.elapsed() >= Duration::from_millis(200) {
                    self.publish();
                }
                if !self.stopping {
                    self.schedule();
                    self.rebalance_speed_limits();
                }
            }));
            if let Err(panic) = outcome {
                self.record_panic(panic.as_ref());
            }
        }
        let live_deadline = Instant::now() + LIVE_FINISH_BUDGET;
        while !self.active.is_empty()
            || !self.source_refresh_workers.is_empty()
            || !self.synchronization_running.is_empty()
            || !self.moving.is_empty()
        {
            if Instant::now() >= live_deadline {
                for active in self.active.values() {
                    active.control.cancel();
                }
            }
            match self.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(Message::Worker(event)) => self.worker_event(event),
                Ok(Message::Command(_)) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => break,
            }
        }
        self.finish_shutdown();
    }

    fn receive(&mut self, message: Message) {
        match message {
            Message::Command(command) => self.command(command),
            Message::Worker(event) => self.worker_event(event),
        }
    }

    fn record_panic(&mut self, panic: &(dyn std::any::Any + Send)) {
        crate::logging::record(crate::logging::Event::panic("engine.panic", panic));
        self.warning = Some(
            crate::i18n::ui(
                "İndirme motorunda beklenmeyen bir hata oluştu; motor çalışmaya devam ediyor. Tanılama paketi oluşturup bildirin.",
                "The download engine hit an unexpected error and keeps running. Create a diagnostic package and report it.",
            )
            .into(),
        );
        self.dirty = true;
    }

    fn command(&mut self, command: Command) {
        self.last_publish = Instant::now() - Duration::from_secs(1);
        match command {
            Command::Add(request, reply) => respond(reply, self.add(*request)),
            Command::Pause(ids, reply) => respond(reply, self.transition(ids, true)),
            Command::Resume(ids, reply) => respond(reply, self.transition(ids, false)),
            Command::Remove(ids, delete, reply) => respond(reply, self.remove(ids, delete)),
            Command::PauseAll(reply) => respond(reply, self.pause_all()),
            Command::SetSpeedLimit(ids, kib, reply) => {
                respond(reply, self.set_speed_limit(ids, kib))
            }
            Command::Reorder(ids, top, reply) => respond(reply, self.reorder(ids, top)),
            Command::MoveBefore(ids, target, reply) => {
                respond(reply, self.move_before(ids, &target))
            }
            Command::StartNow(id, reply) => respond(reply, self.start_now(&id)),
            Command::FinishRecording(id, reply) => respond(reply, self.finish_recording(&id)),
            Command::SetOpenWhenDone(id, value, reply) => {
                respond(reply, self.set_open_when_done(&id, value))
            }
            Command::Rename(id, name, reply) => respond(reply, self.rename(&id, &name)),
            Command::RetryFailed(reply) => respond(reply, self.retry_failed()),
            Command::ResumeAll(reply) => respond(reply, self.resume_all()),
            Command::ClearCompleted(reply) => respond(reply, self.clear_completed()),
            Command::UpdateSettings(settings, reply) => {
                respond(reply, self.update_settings(*settings))
            }
            Command::BeginSourceRefresh(id, reply) => {
                respond(reply, self.begin_source_refresh(&id))
            }
            Command::CompleteSourceRefresh(id, token, request, restart, reply) => {
                self.start_source_refresh(id, token, *request, restart, reply)
            }
            Command::BeginFolderChange(id, folder, reply) => {
                respond(reply, self.begin_folder_change(&id, &folder))
            }
            Command::CreateQueue(name, reply) => respond(reply, self.create_queue(name)),
            Command::RenameQueue(id, name, reply) => respond(reply, self.rename_queue(&id, name)),
            Command::DeleteQueue(id, reply) => respond(reply, self.delete_queue(&id)),
            Command::MoveToQueue(ids, queue_id, reply) => {
                respond(reply, self.move_to_queue(ids, &queue_id))
            }
            Command::UpdateQueuePolicy(queue, reply) => {
                respond(reply, self.update_queue_policy(queue))
            }
            Command::CancelCompletionAction(queue_id, reply) => {
                respond(reply, self.cancel_completion_action(&queue_id))
            }
            Command::SetShutdownWhenDone(enabled, reply) => {
                respond(reply, self.set_shutdown_when_done(enabled))
            }
            Command::RunSynchronization(id, reply) => respond(reply, self.run_synchronization(&id)),
            Command::BeginBrowserTransfer(id, sender_pid, sender_started_at, restart, reply) => {
                respond(
                    reply,
                    self.begin_browser_transfer(&id, sender_pid, sender_started_at, restart),
                )
            }
            Command::BrowserTransferPrepared(id, generation, committed, reply) => respond(
                reply,
                self.browser_transfer_prepared(&id, generation, committed),
            ),
            Command::BrowserTransferJob(id, reply) => {
                respond(reply, self.browser_transfer_job(&id))
            }
            Command::BrowserTransferProgress(id, generation, downloaded, total, reply) => respond(
                reply,
                self.browser_transfer_progress(&id, generation, downloaded, total),
            ),
            Command::TryBeginBrowserRequest(id, generation, request_id, reply) => respond(
                reply,
                self.try_begin_browser_request(&id, generation, &request_id),
            ),
            Command::EndBrowserRequest(id, generation, request_id, reply) => respond(
                reply,
                self.end_browser_request(&id, generation, &request_id),
            ),
            Command::PauseBrowserTransfer(id, generation, reply) => {
                respond(reply, self.pause_browser_transfer(&id, generation))
            }
            Command::ReleaseBrowserTransfer(id, generation, reply) => {
                respond(reply, self.release_browser_transfer(&id, generation))
            }
            Command::FinishBrowserTransfer(id, generation, path, bytes, reply) => respond(
                reply,
                self.finish_browser_transfer(&id, generation, path, bytes),
            ),
            Command::Shutdown => self.begin_shutdown(),
        }
    }

    fn add(&mut self, mut request: AddRequest) -> Result<Vec<String>> {
        let url = check_request(&self.settings, &mut request)?;
        if let Some(key) = &request.request_id {
            if let Some(existing) = self
                .jobs
                .values()
                .find(|job| job.request.request_id.as_ref() == Some(key))
            {
                // The user can choose another folder after the submission.
                let options = |request: &AddRequest| {
                    serde_json::to_value(AddRequest {
                        directory: None,
                        // Left open, it is what the setting said when the job was added.
                        embed_tags: request.embed_tags.or(existing.request.embed_tags),
                        ..request.idempotency_view()
                    })
                };
                if options(&existing.request)? != options(&request)? {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Bu istek kimliği başka indirme seçenekleri için kullanılmış",
                            "This request id was already used for different download options"
                        )
                    );
                }
                return Ok(vec![existing.id.clone()]);
            }
        }
        // Decided once, so that a job that is resumed later gives the same file.
        request.embed_tags = request
            .embed_tags
            .or(self.settings.embed_tags.then_some(true));
        let id = Uuid::new_v4().to_string();
        if request.request_id.is_none() {
            request.request_id = Some(id.clone());
        }
        let directory = request
            .directory
            .clone()
            .unwrap_or_else(|| default_folder(&self.settings, &request, &url));
        std::fs::create_dir_all(&directory).with_context(|| {
            crate::i18n::ui_format!(
                "İndirme klasörü oluşturulamadı: {0}",
                "The download folder could not be created: {0}",
                directory.display()
            )
        })?;
        let suggested = request
            .filename
            .as_deref()
            .map(str::to_owned)
            .or_else(|| transfer::url_file_name(&url))
            .unwrap_or_else(|| format!("download-{}", &id[..8]));
        let name = safe_filename(&suggested, &id);
        let desired = if request.playlist {
            crate::output::without_real_extension(&directory.join(&name))
        } else {
            directory.join(&name)
        };
        let path = self.reserve_name(&desired, &id)?;
        let local = Local::now();
        let now = local.timestamp();
        let state = job_scheduling_state_at(&self.settings, &request, &local);
        let sequence = self
            .jobs
            .values()
            .map(|job| job.sequence)
            .max()
            .unwrap_or(0)
            + 1;
        let job = Job {
            id: id.clone(),
            request,
            name: path
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or(&name)
                .to_owned(),
            state,
            path: path.clone(),
            downloaded: 0,
            total: None,
            speed: 0,
            eta: None,
            error: None,
            phase: if state == JobState::Scheduled {
                crate::i18n::ui("Zamanlandı", "Scheduled").into()
            } else {
                crate::i18n::ui("Sırada", "Queued").into()
            },
            created_at: now,
            updated_at: now,
            attempts: 0,
            claim: Some(path.clone()),
            legacy_completed: false,
            browser_transfer_authorized: false,
            work_dir: Some(crate::recovery::work_dir(&path, &id)),
            remove_requested: None,
            priority: 0,
            force_start: false,
            open_when_done: false,
            live: false,
            sequence,
            ranges: None,
            resumable: None,
        };
        if let Err(error) = self.store.save_job(&job) {
            let _ = crate::recovery::release(&job.path, &id);
            return Err(error);
        }
        let queue_id = job_queue_id(&job).to_owned();
        crate::logging::record_job(
            &id,
            crate::logging::Event::info("job.add")
                .host(source_host_of(&job))
                .detail(job_selection(&job))
                .outcome(crate::logging::Outcome::Ok),
        );
        self.quota_accounted.insert(id.clone(), 0);
        self.jobs.insert(id.clone(), job);
        self.completion_armed.insert(queue_id);
        self.publish();
        Ok(vec![id])
    }

    /// Claims `desired` for the job `id`, or the first numbered name after it that is free.
    fn reserve_name(&self, desired: &Path, id: &str) -> Result<PathBuf> {
        let mut path = self.available_path(desired);
        for attempt in 1..10_000 {
            match crate::recovery::claim(&path, id) {
                Ok(()) => return Ok(path),
                Err(error) if !crate::recovery::is_taken(&error) => return Err(error),
                Err(_) => {
                    path = self.available_path(&crate::output::numbered(desired, attempt));
                }
            }
        }
        bail!(
            "{}",
            crate::i18n::ui(
                "Hedef adı ayrılamadı; klasör erişimini kontrol edin",
                "The target name could not be reserved; check folder access"
            )
        )
    }

    /// The job as a pause or resume finds it, `None` when it has nothing to pause or to resume, or
    /// why it cannot take the command.
    fn transition_candidate(&self, id: &str, pause: bool) -> Result<Option<Job>> {
        let job = self
            .jobs
            .get(id)
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        if job.state == JobState::Completed || job.remove_requested.is_some() {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Bu işin durumu değiştirilemez",
                    "The state of this job cannot be changed"
                )
            )
        }
        if pause {
            // A job that ended without its file is not running or waiting.
            return Ok((!job.state.is_terminal()).then(|| job.clone()));
        }
        // A job that a browser transfer was begun for belongs to that transfer until it ends.
        // Before the receiver is ready, the job is neither authorized nor awaiting a source.
        if job.browser_transfer_authorized || self.browser_transfers.contains_key(id) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Bu işi kaynak sekmesindeki tarayıcı aktarımından sürdürün; aktarım yöntemi değiştirilmedi.",
                    "Resume this job from the browser transfer on its source tab; the transfer method was not changed."
                )
            );
        }
        if job.state == JobState::AwaitingSource {
            return Err(source_refresh_required());
        }
        // A worker that is neither stopping nor stopped has nothing to resume.
        let running = self
            .active
            .get(id)
            .is_some_and(|active| matches!(active.desired, DesiredStop::None));
        Ok((!running).then(|| job.clone()))
    }

    /// Pauses or resumes jobs with one commit. Those that cannot take the command are left out;
    /// it fails when that is every one of them.
    fn transition(&mut self, ids: Vec<String>, pause: bool) -> Result<()> {
        let local = Local::now();
        let now = local.timestamp();
        let mut changed = Vec::new();
        let mut accepted = false;
        let mut refusal = None;
        for id in &ids {
            let mut job = match self.transition_candidate(id, pause) {
                Ok(candidate) => {
                    accepted = true;
                    match candidate {
                        Some(job) => job,
                        None => continue,
                    }
                }
                Err(error) => {
                    refusal.get_or_insert(error);
                    continue;
                }
            };
            job.force_start = false;
            job.state = if pause {
                JobState::Paused
            } else {
                job_scheduling_state_at(&self.settings, &job.request, &local)
            };
            job.speed = 0;
            job.eta = None;
            job.updated_at = now;
            job.phase = job.state.label().into();
            if !pause {
                job.error = None;
                job.attempts = 0;
            }
            changed.push(job);
        }
        if let Some(error) = refusal.filter(|_| !accepted) {
            return Err(error);
        }
        self.store.save_jobs(&changed)?;
        for job in changed {
            if pause {
                self.remove_browser_transfer(&job.id);
                self.cancel_source_refresh_workers(&job.id);
                self.source_refresh.remove(&job.id);
            }
            if let Some(active) = self.active.get_mut(&job.id) {
                active.forced = false;
                if pause {
                    active.control.pause();
                    active.desired = DesiredStop::Pause;
                } else {
                    active.desired = DesiredStop::Resume;
                }
            }
            if pause {
                self.retry_at.remove(&job.id);
            } else {
                self.rearm(&job);
            }
            crate::logging::record_job(
                &job.id,
                crate::logging::Event::info(if pause { "job.paused" } else { "job.resumed" })
                    .host(source_host_of(&job))
                    .detail(format!("state={}", state_name(job.state))),
            );
            self.jobs.insert(job.id.clone(), job);
        }
        self.publish();
        Ok(())
    }

    /// What a job the user starts again gets back: its whole retry budget, an attempt at a server
    /// that was out of reach, and the completion action of its queue, which a failure withdraws.
    fn rearm(&mut self, job: &Job) {
        self.hold_monitor.try_again(&job.request.url);
        self.completion_armed.insert(job_queue_id(job).to_owned());
        self.forget_retry_state(&job.id);
        self.retry_at.remove(&job.id);
    }

    /// Moves jobs to the top or bottom of the start order; the list shows the same order.
    fn reorder(&mut self, ids: Vec<String>, top: bool) -> Result<()> {
        let bound = if top {
            self.jobs
                .values()
                .map(|job| job.priority)
                .max()
                .unwrap_or(0)
                + 1
        } else {
            self.jobs
                .values()
                .map(|job| job.priority)
                .min()
                .unwrap_or(0)
                - 1
        };
        let mut changed = Vec::new();
        for (offset, id) in ids.iter().enumerate() {
            let job = self
                .jobs
                .get_mut(id)
                .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
            // Keep the selection's own order: the first id ends up first.
            job.priority = if top {
                bound + (ids.len() - offset) as i64
            } else {
                bound - offset as i64
            };
            changed.push(job.clone());
        }
        self.store.save_jobs(&changed)?;
        self.publish();
        Ok(())
    }

    /// Renumbers the whole queue order so `ids` sit right before `target`.
    fn move_before(&mut self, ids: Vec<String>, target: &str) -> Result<()> {
        if ids.iter().any(|id| id == target) {
            return Ok(());
        }
        let mut order = self.jobs.values().collect::<Vec<_>>();
        order.sort_by(|left, right| left.order_key().cmp(&right.order_key()));
        let mut order = order
            .into_iter()
            .map(|job| job.id.clone())
            .filter(|id| !ids.contains(id))
            .collect::<Vec<_>>();
        let at = order
            .iter()
            .position(|id| id == target)
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        for (offset, id) in ids.iter().enumerate() {
            if !self.jobs.contains_key(id) {
                bail!("{}", crate::i18n::ui("İş bulunamadı", "Job not found"));
            }
            order.insert(at + offset, id.clone());
        }
        let count = order.len() as i64;
        let mut changed = Vec::new();
        for (index, id) in order.iter().enumerate() {
            if let Some(job) = self.jobs.get_mut(id) {
                let priority = count - index as i64;
                if job.priority != priority {
                    job.priority = priority;
                    changed.push(job.clone());
                }
            }
        }
        self.store.save_jobs(&changed)?;
        self.publish();
        Ok(())
    }

    fn start_now(&mut self, id: &str) -> Result<()> {
        let job = self
            .jobs
            .get(id)
            .cloned()
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        // A job that a browser transfer was begun for belongs to that transfer until it ends (see
        // `transition`).
        if job.state.is_terminal() && job.state != JobState::Failed
            || job.remove_requested.is_some()
            || job.browser_transfer_authorized
            || self.browser_transfers.contains_key(id)
        {
            bail!(
                "{}",
                crate::i18n::ui("Bu iş hemen başlatılamaz", "This job cannot be started now")
            );
        }
        if self
            .active
            .get(id)
            .is_some_and(|active| matches!(active.desired, DesiredStop::None))
        {
            return Ok(());
        }
        if job.state == JobState::AwaitingSource {
            return Err(source_refresh_required());
        }
        self.start_first(job)
    }

    /// Starts `job` outside every window, quota and concurrency limit.
    fn start_first(&mut self, mut job: Job) -> Result<()> {
        job.force_start = true;
        job.state = JobState::Queued;
        job.request.start_at = None;
        job.error = None;
        job.attempts = 0;
        job.phase = crate::i18n::ui("Hemen başlatılıyor", "Starting now").into();
        self.store.save_job(&job)?;
        self.rearm(&job);
        // A run that is still ending makes way for the new one.
        if let Some(active) = self.active.get_mut(&job.id) {
            active.desired = DesiredStop::Resume;
        }
        self.jobs.insert(job.id.clone(), job);
        self.publish();
        Ok(())
    }

    /// Ends a live recording now and keeps what it holds. A job that does not run is started for
    /// that, and asks its source for nothing.
    fn finish_recording(&mut self, id: &str) -> Result<()> {
        let running = self
            .active
            .get(id)
            .filter(|active| matches!(active.desired, DesiredStop::None));
        if let Some(active) = running.filter(|active| keepable_recording(active)) {
            active.control.finish_recording_for_user();
        } else {
            let recording = self.jobs.get(id).filter(|job| {
                running.is_none()
                    && job.live
                    && job.remove_requested.is_none()
                    && (job.state == JobState::Failed || !job.state.is_terminal())
            });
            let Some(job) = recording.cloned() else {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Bu iş şu an canlı yayın kaydetmiyor",
                        "This job is not recording a live stream right now"
                    )
                );
            };
            self.start_first(job)?;
            self.finishing.insert(id.into());
            // A new address is not needed any more.
            self.cancel_source_refresh_workers(id);
            self.source_refresh.remove(id);
        }
        crate::logging::record_job(id, crate::logging::Event::info("job.live_finish"));
        Ok(())
    }

    fn set_open_when_done(&mut self, id: &str, value: bool) -> Result<()> {
        let job = self
            .jobs
            .get_mut(id)
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        job.open_when_done = value;
        let job = job.clone();
        self.store.save_job(&job)?;
        self.publish();
        Ok(())
    }

    /// Renames a completed download in its own folder, never over an existing file,
    /// and moves the publication journal with it.
    fn rename(&mut self, id: &str, name: &str) -> Result<()> {
        let job = self
            .jobs
            .get(id)
            .cloned()
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        if job.state != JobState::Completed || !job.path.is_file() {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Yalnız tamamlanmış dosyalar yeniden adlandırılabilir.",
                    "Only completed files can be renamed."
                )
            );
        }
        let name = safe_filename(name.trim(), id);
        let target = job.path.with_file_name(&name);
        if target == job.path {
            return Ok(());
        }
        if let Err(error) = move_file(&job.path, &target, false) {
            if target.exists() {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Bu adla bir dosya zaten var.",
                        "A file with this name already exists."
                    )
                );
            }
            return Err(error).context(crate::i18n::ui(
                "Dosya yeniden adlandırılamadı",
                "The file could not be renamed",
            ));
        }
        if let Err(error) = crate::recovery::retarget(&self.paths, id, &target) {
            self.warning = Some(error.to_string());
        }
        let job = self
            .jobs
            .get_mut(id)
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        job.path = target;
        job.name = name;
        let job = job.clone();
        self.store.save_job(&job)?;
        self.publish();
        Ok(())
    }

    fn retry_failed(&mut self) -> Result<()> {
        let ids = self
            .jobs
            .values()
            .filter(|job| {
                job.state == JobState::Failed
                    && job.remove_requested.is_none()
                    && !job.browser_transfer_authorized
            })
            .map(|job| job.id.clone())
            .collect::<Vec<_>>();
        if ids.is_empty() {
            return Ok(());
        }
        self.transition(ids, false)
    }

    /// Takes the hold the sensors report now; a change reaches the event log and the snapshot.
    fn refresh_hold(&mut self) {
        let waiting = self
            .jobs
            .values()
            .filter(|job| job.state == JobState::Queued || job.state.is_active())
            .map(|job| job.request.url.as_str());
        self.hold_monitor.keep_waited_for(waiting);
        let hold = self.hold_monitor.current(&self.settings);
        if hold == self.hold {
            return;
        }
        self.hold = hold;
        crate::logging::record(crate::logging::Event::info("engine.hold").detail(format!(
            "metered={} battery_saver={} offline={}",
            hold.metered, hold.battery_saver, hold.offline
        )));
        self.publish();
    }

    /// Removes completed jobs older than `history_days` from the list; files stay.
    fn prune_history(&mut self) {
        if self.settings.history_days == 0
            || self.history_checked.elapsed() < Duration::from_secs(3600)
        {
            return;
        }
        self.history_checked = Instant::now();
        let cutoff = Utc::now().timestamp() - i64::from(self.settings.history_days) * 86_400;
        let old = self
            .jobs
            .values()
            .filter(|job| job.state == JobState::Completed && job.updated_at < cutoff)
            .map(|job| job.id.clone())
            .collect::<Vec<_>>();
        if !old.is_empty() && self.drop_completed(old).is_ok() {
            self.publish();
        }
    }

    /// Takes completed jobs out of the list; their files stay. A clean-up that failed when a job
    /// completed is tried once more: afterwards nothing leads to its work files.
    fn drop_completed(&mut self, ids: Vec<String>) -> Result<()> {
        let mut warning = None;
        for job in ids.iter().filter_map(|id| self.jobs.get(id)) {
            if let Err(error) = crate::recovery::acknowledge(&self.paths, job) {
                warning = Some(crate::i18n::ui_format!(
                    "Geçici dosyalar temizlenemedi: {error}",
                    "Temporary files could not be cleaned up: {error}",
                    error = error
                ));
            }
        }
        self.store.delete_jobs(&ids)?;
        let mut queues = BTreeSet::new();
        for id in ids {
            if let Some(job) = self.jobs.remove(&id) {
                queues.insert(job_queue_id(&job).to_owned());
            }
            self.quota_accounted.remove(&id);
            if let Err(error) = crate::recovery::forget(&self.paths, &id) {
                warning = Some(crate::i18n::ui_format!(
                    "Eski tamamlama kaydı silinemedi: {error}",
                    "The old completion record could not be deleted: {error}",
                    error = error
                ));
            }
        }
        for queue_id in &queues {
            self.disarm_if_empty(queue_id);
        }
        if warning.is_some() {
            self.warning = warning;
        }
        Ok(())
    }

    fn set_speed_limit(&mut self, ids: Vec<String>, kib: u64) -> Result<()> {
        if kib > u64::MAX / 1024 {
            bail!(
                "{}",
                crate::i18n::ui("Hız sınırı çok büyük.", "The speed limit is too large.")
            );
        }
        let mut changed = Vec::new();
        for id in &ids {
            let job = self
                .jobs
                .get_mut(id)
                .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
            job.request.speed_limit_kib = (kib > 0).then_some(kib);
            changed.push(job.clone());
        }
        self.store.save_jobs(&changed)?;
        self.rebalance_speed_limits();
        self.publish();
        Ok(())
    }

    fn pause_all(&mut self) -> Result<()> {
        let ids = self
            .jobs
            .values()
            .filter(|j| {
                !j.state.is_terminal()
                    && j.state != JobState::AwaitingSource
                    && j.remove_requested.is_none()
            })
            .map(|j| j.id.clone())
            .collect();
        self.transition(ids, true)?;
        // A job waiting for a new source stays that way, but a refresh still running for it
        // must not re-queue it after Pause all.
        let awaiting_source = self
            .jobs
            .values()
            .filter(|j| j.state == JobState::AwaitingSource)
            .map(|j| j.id.clone())
            .collect::<Vec<_>>();
        for id in awaiting_source {
            self.cancel_source_refresh_workers(&id);
            self.source_refresh.remove(&id);
        }
        Ok(())
    }
    fn resume_all(&mut self) -> Result<()> {
        let ids = self
            .jobs
            .values()
            .filter(|j| {
                matches!(
                    j.state,
                    JobState::Paused | JobState::Failed | JobState::Cancelled
                ) && j.remove_requested.is_none()
                    && !j.browser_transfer_authorized
            })
            .map(|j| j.id.clone())
            .collect();
        self.transition(ids, false)
    }
    /// Removes jobs. The intent is saved with one commit before any file is touched, so an
    /// interrupted removal is finished at the next start.
    fn remove(&mut self, ids: Vec<String>, delete_file: bool) -> Result<()> {
        let mut removed = Vec::new();
        for id in ids.iter().collect::<BTreeSet<_>>() {
            let Some(mut job) = self.jobs.get(id).cloned() else {
                continue;
            };
            job.legacy_completed |= job.work_dir.is_none() && job.state == JobState::Completed;
            job.remove_requested = Some(delete_file);
            job.state = JobState::Cancelled;
            job.phase = crate::i18n::ui("Kaldırılıyor", "Removing").into();
            removed.push(job);
        }
        if removed.is_empty() && !ids.is_empty() {
            bail!("{}", crate::i18n::ui("İş bulunamadı", "Job not found"));
        }
        self.store.save_jobs(&removed)?;
        let mut idle = Vec::new();
        for job in removed {
            let id = job.id.clone();
            self.retry_at.remove(&id);
            self.forget_retry_state(&id);
            crate::logging::record_job(
                &id,
                crate::logging::Event::info("job.cancelled")
                    .host(source_host_of(&job))
                    .outcome(crate::logging::Outcome::Skipped)
                    .detail(if delete_file {
                        "removed, the file will be deleted"
                    } else {
                        "removed, the file will be kept"
                    }),
            );
            self.jobs.insert(id.clone(), job);
            let refresh_running = self
                .source_refresh_workers
                .values()
                .any(|active| active.id == id);
            self.cancel_source_refresh_workers(&id);
            self.source_refresh.remove(&id);
            self.remove_browser_transfer(&id);
            self.quota_accounted.remove(&id);
            if let Some(active) = self.active.get_mut(&id) {
                active.control.cancel();
                active.desired = DesiredStop::Remove { delete_file };
            } else if let Some(control) = self.moving.get(&id) {
                control.cancel();
            } else if !refresh_running {
                idle.push(id);
            }
        }
        self.finish_removals(idle, delete_file)
    }

    /// Deletes the files of jobs whose removal is saved, and then the jobs with one commit. The
    /// queues are judged once, by the jobs that are left at the end.
    fn finish_removals(&mut self, ids: Vec<String>, delete_file: bool) -> Result<()> {
        let mut gone = Vec::new();
        let mut kept = Vec::new();
        let mut failure = None;
        for id in ids {
            let Some(job) = self.jobs.get_mut(&id) else {
                continue;
            };
            match crate::recovery::remove(&self.paths, job, delete_file) {
                Ok(()) => gone.push(id),
                Err(error) => {
                    job.error = Some(error.to_string());
                    job.phase = crate::i18n::ui(
                        "Silinemedi; yeniden deneyebilirsiniz",
                        "Could not be deleted; try again",
                    )
                    .into();
                    kept.push(job.clone());
                    failure.get_or_insert(error);
                }
            }
        }
        if !kept.is_empty() {
            if let Err(error) = self.store.save_jobs(&kept) {
                self.persistence_error = Some(queue_save_stopped(&error));
            }
        }
        if let Err(error) = self.store.delete_jobs(&gone) {
            self.publish();
            return Err(error);
        }
        let mut queues = BTreeSet::new();
        for id in gone {
            if let Some(job) = self.jobs.remove(&id) {
                queues.insert(job_queue_id(&job).to_owned());
            }
            if let Err(error) = crate::recovery::forget(&self.paths, &id) {
                self.warning = Some(crate::i18n::ui_format!(
                    "Eski tamamlama kaydı silinemedi: {error}",
                    "The old completion record could not be deleted: {error}",
                    error = error
                ));
            }
        }
        for queue_id in &queues {
            self.disarm_if_empty(queue_id);
        }
        if !queues.is_empty() {
            self.maybe_begin_completions();
        }
        self.publish();
        failure.map_or(Ok(()), Err)
    }

    fn disarm_if_empty(&mut self, queue_id: &str) {
        if self.jobs.values().any(|job| job_queue_id(job) == queue_id) {
            return;
        }
        self.completion_armed.remove(queue_id);
        // An empty list ends the countdown of "Shut down when done" as well.
        if self
            .completion_countdown
            .as_ref()
            .is_some_and(|countdown| countdown.queue_id == queue_id || self.jobs.is_empty())
        {
            self.completion_countdown = None;
        }
    }

    fn clear_completed(&mut self) -> Result<()> {
        let completed = self
            .jobs
            .values()
            .filter(|job| job.state == JobState::Completed)
            .map(|job| job.id.clone())
            .collect();
        self.drop_completed(completed)?;
        self.publish();
        Ok(())
    }

    fn update_settings(&mut self, mut settings: Settings) -> Result<()> {
        if settings.download_dir.as_os_str().is_empty() {
            settings.download_dir = self.paths.download_dir.clone();
        }
        settings.onboarding_version = settings
            .onboarding_version
            .max(self.settings.onboarding_version);
        settings.defaults_version = self.settings.defaults_version;
        // Quota consumption and synchronization validators are engine-owned runtime
        // state. A settings dialog may have been open while they advanced; copying
        // that stale snapshot back must not grant bytes or forget remote identity.
        for queue in &mut settings.queues {
            if let Some(saved) = self
                .settings
                .queues
                .iter()
                .find(|saved| saved.id == queue.id)
            {
                if let (Some(incoming), Some(authoritative)) = (&mut queue.quota, &saved.quota) {
                    incoming.consumed_bytes = authoritative.consumed_bytes;
                    incoming.period_key = authoritative.period_key.clone();
                }
            }
        }
        for policy in &mut settings.synchronization_policies {
            if let Some(saved) = self
                .settings
                .synchronization_policies
                .iter()
                .find(|saved| same_sync_source(saved, policy))
            {
                policy.etag = saved.etag.clone();
                policy.last_modified = saved.last_modified.clone();
                policy.content_sha256 = saved.content_sha256.clone();
                policy.last_checked_at = saved.last_checked_at;
                policy.version = saved.version;
                policy.last_error = saved.last_error.clone();
            }
        }
        settings.settings_revision = self.settings.settings_revision.wrapping_add(1).max(1);
        settings.proxy.drop_login_in_unused_address();
        validate_settings(&settings)?;
        let queue_ids = settings
            .queues
            .iter()
            .map(|queue| queue.id.as_str())
            .collect::<BTreeSet<_>>();
        if self
            .jobs
            .values()
            .any(|job| !queue_ids.contains(job_queue_id(job)))
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "İşi bulunan bir kuyruk Ayarlar üzerinden kaldırılamaz; Kuyruğu Sil eylemini kullanın.",
                    "A queue that contains jobs cannot be removed from Settings; use the Delete Queue action."
                )
            );
        }
        std::fs::create_dir_all(&settings.download_dir).with_context(|| {
            crate::i18n::ui_format!(
                "İndirme klasörü oluşturulamadı: {0}",
                "The download folder could not be created: {0}",
                settings.download_dir.display()
            )
        })?;
        let local = Local::now();
        refresh_queue_quota_periods_at(&mut settings, &local);
        let scheduling_changes = self
            .jobs
            .values()
            .filter(|job| !self.active.contains_key(&job.id))
            .filter_map(|job| {
                let mut updated = job.clone();
                reconcile_job_scheduling_state_at(&settings, &mut updated, &local)
                    .then_some(updated)
            })
            .collect::<Vec<_>>();
        let proxy_changed = settings.proxy != self.settings.proxy;
        if proxy_changed {
            if let Err(error) = crate::proxy::configure(&settings.proxy) {
                let _ = crate::proxy::configure(&self.settings.proxy);
                return Err(error.context(crate::i18n::ui(
                    "Proxy ayarı uygulanamadı",
                    "The proxy setting could not be applied",
                )));
            }
        }
        if let Err(error) = self
            .store
            .save_jobs_and_settings(&scheduling_changes, &settings)
        {
            if proxy_changed {
                let _ = crate::proxy::configure(&self.settings.proxy);
            }
            return Err(error);
        }
        if self.completion_countdown.as_ref().is_some_and(|countdown| {
            !countdown.queue_id.is_empty()
                && settings
                    .queues
                    .iter()
                    .find(|queue| queue.id == countdown.queue_id)
                    .is_none_or(|queue| !queue.enabled || queue.completion != countdown.action)
        }) {
            self.completion_countdown = None;
        }
        for job in scheduling_changes {
            self.jobs.insert(job.id.clone(), job);
        }
        self.network.set_per_host_limit(settings.per_host_limit);
        self.network_limit_pending = self.network.per_host_limit_pending();
        if let Some(warning) = crate::proxy::configure_site_logins(&settings.site_logins) {
            self.warning = Some(warning);
        }
        self.settings = settings;
        self.rebalance_speed_limits();
        self.publish();
        Ok(())
    }

    fn begin_source_refresh(&mut self, id: &str) -> Result<SourceRefreshTicket> {
        let now = Utc::now().timestamp();
        let mut job = self
            .jobs
            .get(id)
            .cloned()
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        if job.state == JobState::Completed
            || job.remove_requested.is_some()
            || self.active.contains_key(id)
            || self.moving.contains_key(id)
            || self.browser_transfers.contains_key(id)
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Etkin, tamamlanmış veya kaldırılan işin kaynağı yenilenemez.",
                    "The source of an active, completed, or removed job cannot be refreshed."
                )
            );
        }
        let page_url = job
            .request
            .source_identity
            .as_ref()
            .map(|identity| identity.page_url.clone())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                job.request
                    .page_url
                    .clone()
                    .filter(|value| !value.is_empty())
            })
            .context(crate::i18n::ui(
                "Bu iş için yenilenebilecek kaynak sayfası kaydedilmemiş.",
                "No refreshable source page was saved for this job.",
            ))?;
        crate::validation::validate_url(&page_url, true)?;
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let grant = SourceRefreshGrant {
            token: Uuid::new_v4().to_string(),
            expires_at: now + 5 * 60,
            generation,
            request: job.request.clone(),
        };
        job.state = JobState::AwaitingSource;
        job.speed = 0;
        job.eta = None;
        job.phase = crate::i18n::ui(
            "Kaynak adresinin yenilenmesi bekleniyor",
            "Waiting for the source address to be refreshed",
        )
        .into();
        job.updated_at = now;
        self.store.save_job(&job)?;
        let mut request = grant.request.clone();
        if let Some(name) = request.publish_as.take() {
            request.filename = Some(name);
        }
        let ticket = SourceRefreshTicket {
            job_id: id.into(),
            token: grant.token.clone(),
            expires_at: grant.expires_at,
            page_url,
            request: Box::new(request),
        };
        self.jobs.insert(id.into(), job);
        self.cancel_source_refresh_workers(id);
        self.source_refresh.insert(id.into(), grant);
        self.publish();
        Ok(ticket)
    }

    fn start_source_refresh(
        &mut self,
        id: String,
        token: String,
        request: AddRequest,
        restart: bool,
        reply: Reply<()>,
    ) {
        match self.spawn_source_refresh(id, token, request, restart) {
            Ok((generation, mut active)) => {
                active.reply = Some(reply);
                self.source_refresh_workers.insert(generation, active);
            }
            Err(error) => respond(reply, Err(error)),
        }
    }

    fn spawn_source_refresh(
        &mut self,
        id: String,
        token: String,
        mut request: AddRequest,
        restart: bool,
    ) -> Result<(u64, ActiveSourceRefresh)> {
        let now = Utc::now().timestamp();
        let grant = self
            .source_refresh
            .get(&id)
            .cloned()
            .context(crate::i18n::ui(
                "Kaynak yenileme isteği bulunamadı",
                "The source refresh request was not found",
            ))?;
        if grant.token != token || grant.expires_at <= now {
            self.source_refresh.remove(&id);
            bail!(
                "{}",
                crate::i18n::ui(
                    "Kaynak yenileme anahtarı geçersiz veya süresi dolmuş.",
                    "The source-refresh grant is invalid or expired."
                )
            );
        }
        if self.source_refresh_workers.contains_key(&grant.generation) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Bu işin kaynak yenileme denetimi zaten sürüyor.",
                    "A source-refresh check for this job is already running."
                )
            );
        }
        let job = self
            .jobs
            .get(&id)
            .cloned()
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        if job.state != JobState::AwaitingSource
            || job.remove_requested.is_some()
            || self.moving.contains_key(&id)
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "İş artık kaynak yenileme beklemiyor.",
                    "The job is no longer waiting for a source refresh."
                )
            );
        }
        crate::validation::validate_url(&request.url, false)?;
        request.url = transfer::validate_source_url(&request.url)?.to_string();
        validate_request_headers(&request)?;
        crate::validation::validate_headers(&request.headers)?;
        media::validate_options(&request)?;
        if !refresh_identity_matches(&grant.request, &request) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Yeni kaynak farklı bir sayfa, oynatıcı, tarayıcı profili veya indirme seçimine ait.",
                    "The new source belongs to a different page, player, browser profile, or download selection."
                )
            );
        }
        preserve_refresh_contract(&grant.request, &mut request);

        let output = refresh_output_path(&job)?;
        let use_media = job.live || uses_media_refresh(&request);
        let control = TransferControl::default();
        if job.live {
            control.mark_live();
        }
        let thread_control = control.clone();
        let paths = self.paths.clone();
        let network = self.network.clone();
        let previous = grant.request.clone();
        let next = request.clone();
        let worker_output = output.clone();
        let sender = self.sender.clone();
        let generation = grant.generation;
        let error_request = request.clone();
        let handle = thread::Builder::new()
            .name(format!("ssdownload-refresh-{}", &id[..id.len().min(8)]))
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if use_media {
                        media::prepare_source_refresh(
                            &paths,
                            &previous,
                            &next,
                            &worker_output,
                            restart,
                            &thread_control,
                            &network,
                        )
                        .map(PreparedSourceRefresh::Media)
                    } else {
                        transfer::prepare_source_refresh(
                            &previous,
                            &next,
                            &worker_output,
                            restart,
                            &thread_control,
                            &network,
                        )
                        .map(PreparedSourceRefresh::Direct)
                    }
                }))
                .unwrap_or_else(|panic| {
                    crate::logging::record(crate::logging::Event::panic(
                        "refresh.panic",
                        panic.as_ref(),
                    ));
                    Err(anyhow!(
                        "{}",
                        crate::i18n::ui(
                            "Kaynak yenileme işçisi beklenmedik şekilde durdu",
                            "The source refresh worker stopped unexpectedly"
                        )
                    ))
                })
                .map_err(|error| {
                    let message = safe_error(&error_request, &format!("{error:#}"));
                    safe_error(&previous, &message)
                });
                let _ = sender.send(Message::Worker(WorkerEvent::SourceRefreshPrepared {
                    generation,
                    result,
                }));
            })
            .context(crate::i18n::ui(
                "Kaynak yenileme işçisi başlatılamadı",
                "The source refresh worker could not be started",
            ))?;
        Ok((
            generation,
            ActiveSourceRefresh {
                id,
                control,
                handle,
                reply: None,
                token,
                request,
                restart,
                expected_path: job.path,
                expected_work_dir: job.work_dir,
                expected_updated_at: job.updated_at,
            },
        ))
    }

    fn commit_source_refresh(
        &mut self,
        generation: u64,
        active: &ActiveSourceRefresh,
        prepared: PreparedSourceRefresh,
    ) -> Result<()> {
        let local = Local::now();
        let now = local.timestamp();
        let grant = self
            .source_refresh
            .get(&active.id)
            .cloned()
            .context(crate::i18n::ui(
                "Kaynak yenileme isteği artık geçerli değil",
                "The source refresh request is no longer valid",
            ))?;
        let job = self.jobs.get(&active.id).cloned().context(crate::i18n::ui(
            "İş artık bulunamadı",
            "The job is no longer found",
        ))?;
        if self.stopping
            || grant.generation != generation
            || grant.token != active.token
            || grant.expires_at <= now
            || job.state != JobState::AwaitingSource
            || job.remove_requested.is_some()
            || job.path != active.expected_path
            || job.work_dir != active.expected_work_dir
            || job.updated_at != active.expected_updated_at
            || !refresh_identity_matches(&grant.request, &active.request)
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Kaynak yenileme hazırlığı artık geçerli değil; çalışma verileri değiştirilmedi.",
                    "The source-refresh preparation is no longer valid; work data was not modified."
                )
            );
        }
        let output = refresh_output_path(&job)?;
        let state_path = append_path_suffix(&output, ".ssdownload.state");
        // What no download brings back stays, and so the job starts nothing over.
        let restart = active.restart
            && !matches!(&prepared, PreparedSourceRefresh::Media(prepared) if prepared.keeps_the_work());
        let state_backup = (!restart && state_path.exists())
            .then(|| {
                fs::read(&state_path).context(crate::i18n::ui(
                    "Kaynak kimliği kaydı yedeklenemedi",
                    "The source identity record could not be backed up",
                ))
            })
            .transpose()?;

        let (media_staged, direct_staged) = match &prepared {
            PreparedSourceRefresh::Media(prepared) => {
                (media::stage_source_refresh(prepared)?, false)
            }
            PreparedSourceRefresh::Direct(prepared) if !restart => {
                (false, transfer::stage_source_refresh(prepared)?)
            }
            PreparedSourceRefresh::Direct(_) => (false, false),
        };
        let archive = if restart {
            archive_refresh_artifacts(&job, &output)?
        } else {
            None
        };

        let mut updated = job;
        let current = std::mem::replace(&mut updated.request, active.request.clone());
        // The user can move the job and change its limit while the refresh is open.
        updated.request.queue_id = current.queue_id;
        updated.request.directory = current.directory;
        updated.request.speed_limit_kib = current.speed_limit_kib;
        updated.request.start_at = current.start_at;
        updated.name = match &updated.request.publish_as {
            Some(name) => safe_filename(name, &updated.id),
            None => updated
                .path
                .file_name()
                .map_or(updated.name, |name| name.to_string_lossy().into_owned()),
        };
        updated.browser_transfer_authorized = false;
        updated.state = job_scheduling_state_at(&self.settings, &updated.request, &local);
        updated.error = None;
        updated.attempts = 0;
        updated.downloaded = if restart { 0 } else { updated.downloaded };
        updated.total = if restart { None } else { updated.total };
        if restart {
            updated.ranges = None;
        }
        // The new source's range support and identity are unknown until it is fetched.
        updated.resumable = None;
        updated.phase = if updated.state == JobState::Scheduled {
            updated.state.label().into()
        } else if restart {
            crate::i18n::ui(
                "Kaynak yenilendi; önceki parçalar arşivlendi, baştan başlayacak",
                "The source was refreshed; the previous parts were archived and the download will start over",
            )
            .into()
        } else {
            crate::i18n::ui(
                "Kaynak yenilendi; indirme yeniden planlandı.",
                "The source was refreshed; the download was rescheduled.",
            )
            .into()
        };
        updated.updated_at = now;
        if let Err(save_error) = self.store.save_job(&updated) {
            let mut rollback_error = None;
            if let Some(archive) = &archive {
                if let Err(error) = restore_refresh_archive(archive) {
                    rollback_error = Some(error);
                }
            }
            if media_staged {
                if let Err(error) = media::cancel_source_refresh(&output) {
                    rollback_error = Some(error);
                }
            } else if direct_staged && archive.is_none() {
                let rollback = match state_backup {
                    Some(bytes) => crate::recovery::atomic_write(&state_path, &bytes),
                    None => match fs::remove_file(&state_path) {
                        Ok(()) => Ok(()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        Err(error) => Err(error.into()),
                    },
                };
                if let Err(error) = rollback {
                    rollback_error = Some(error);
                }
            }
            if let Some(error) = rollback_error {
                return Err(save_error).context(crate::i18n::ui_format!("Kaynak yenileme kaydedilemedi ve çalışma durumu geri alınamadı: {error:#}", "The source refresh could not be saved and the work state could not be restored: {error:#}", error = error));
            }
            return Err(save_error).context(crate::i18n::ui(
                "Kaynak yenileme atomik olarak kaydedilemedi",
                "The source refresh could not be saved atomically",
            ));
        }

        let finalization_error = if media_staged {
            media::finish_source_refresh(&output).err().map(|error| {
                crate::i18n::ui_format!("Kaynak yenileme kaydedildi ancak medya çalışma kaydı henüz tamamlanamadı: {error:#}", "The source refresh was saved but the media work record is not finished yet: {error:#}", error = error)
            })
        } else {
            None
        };
        if let Some(message) = &finalization_error {
            updated.state = JobState::Paused;
            updated.error = Some(message.clone());
            updated.phase = crate::i18n::ui(
                "Kaynak yenileme kaydı tamamlanamadı; iş güvenle duraklatıldı",
                "The source refresh record could not be finished; the job was safely paused",
            )
            .into();
            updated.updated_at = Utc::now().timestamp();
            if let Err(error) = self.store.save_job(&updated) {
                self.warning = Some(crate::i18n::ui_format!(
                    "{message} Ayrıca güvenli duraklatma kaydedilemedi: {error:#}",
                    "{message} The safe pause could not be saved either: {error:#}",
                    error = error,
                    message = message
                ));
            }
        }

        // A refresh that starts the download over starts its count again; any other goes on from
        // the most the job has counted, which its last report can be below.
        let counted = if restart {
            0
        } else {
            self.quota_accounted
                .get(&active.id)
                .copied()
                .unwrap_or(0)
                .max(updated.downloaded)
        };
        self.quota_accounted.insert(active.id.clone(), counted);
        let queue_id = job_queue_id(&updated).to_owned();
        self.jobs.insert(active.id.clone(), updated);
        self.source_refresh.remove(&active.id);
        self.forget_retry_state(&active.id);
        self.completion_armed.insert(queue_id);
        self.publish();
        if let Some(message) = finalization_error {
            bail!(message);
        }
        Ok(())
    }

    fn cancel_source_refresh_workers(&self, id: &str) {
        for active in self
            .source_refresh_workers
            .values()
            .filter(|active| active.id == id)
        {
            active.control.cancel();
        }
    }

    fn create_queue(&mut self, name: String) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let queue = QueuePolicy {
            id: id.clone(),
            name: name.trim().to_owned(),
            concurrency: self.settings.max_active.max(1),
            ..QueuePolicy::default()
        };
        crate::validation::validate_queue(&queue)?;
        let mut settings = self.settings.clone();
        settings.queues.push(queue);
        settings.settings_revision = settings.settings_revision.wrapping_add(1).max(1);
        validate_settings(&settings)?;
        self.store.save_settings(&settings)?;
        self.settings = settings;
        self.publish();
        Ok(id)
    }

    fn rename_queue(&mut self, id: &str, name: String) -> Result<()> {
        let mut settings = self.settings.clone();
        let queue = settings
            .queues
            .iter_mut()
            .find(|queue| queue.id == id)
            .context(crate::i18n::ui("Kuyruk bulunamadı", "Queue not found"))?;
        queue.name = name.trim().to_owned();
        crate::validation::validate_queue(queue)?;
        settings.settings_revision = settings.settings_revision.wrapping_add(1).max(1);
        self.store.save_settings(&settings)?;
        self.settings = settings;
        self.publish();
        Ok(())
    }

    fn delete_queue(&mut self, id: &str) -> Result<()> {
        if id == DEFAULT_QUEUE_ID {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Varsayılan kuyruk silinemez.",
                    "The default queue cannot be deleted."
                )
            );
        }
        if self
            .active
            .keys()
            .chain(self.browser_transfers.keys())
            .any(|job_id| {
                self.jobs
                    .get(job_id)
                    .is_some_and(|job| job_queue_id(job) == id)
            })
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Etkin işi bulunan kuyruk silinmeden önce işler duraklatılmalı.",
                    "Jobs must be paused before deleting a queue that has active jobs."
                )
            );
        }
        let mut settings = self.settings.clone();
        let before = settings.queues.len();
        settings.queues.retain(|queue| queue.id != id);
        if settings.queues.len() == before {
            bail!(
                "{}",
                crate::i18n::ui("Kuyruk bulunamadı.", "Queue not found.")
            );
        }
        settings.settings_revision = settings.settings_revision.wrapping_add(1).max(1);
        let local = Local::now();
        let now = local.timestamp();
        let mut changed = Vec::new();
        for job in self.jobs.values() {
            if job_queue_id(job) == id {
                let mut moved = job.clone();
                moved.request.queue_id = Some(DEFAULT_QUEUE_ID.into());
                if !reconcile_job_scheduling_state_at(&settings, &mut moved, &local) {
                    moved.updated_at = now;
                }
                changed.push(moved);
            }
        }
        self.store.save_jobs_and_settings(&changed, &settings)?;
        let moved_pending = changed.iter().any(|job| !job.state.is_terminal());
        for job in changed {
            self.jobs.insert(job.id.clone(), job);
        }
        self.settings = settings;
        self.completion_armed.remove(id);
        if moved_pending {
            self.completion_armed.insert(DEFAULT_QUEUE_ID.into());
        }
        if self
            .completion_countdown
            .as_ref()
            .is_some_and(|countdown| countdown.queue_id == id)
        {
            self.completion_countdown = None;
        }
        self.publish();
        Ok(())
    }

    fn move_to_queue(&mut self, ids: Vec<String>, queue_id: &str) -> Result<()> {
        if !self
            .settings
            .queues
            .iter()
            .any(|queue| queue.id == queue_id)
        {
            bail!(
                "{}",
                crate::i18n::ui("Hedef kuyruk bulunamadı.", "Target queue not found.")
            );
        }
        let unique = ids.into_iter().collect::<BTreeSet<_>>();
        if unique.is_empty() {
            bail!(
                "{}",
                crate::i18n::ui("Taşınacak iş seçilmedi.", "No jobs were selected to move.")
            );
        }
        let local = Local::now();
        let now = local.timestamp();
        let mut changed = Vec::new();
        let mut source_queues = BTreeSet::new();
        for id in unique {
            if self.active.contains_key(&id) || self.browser_transfers.contains_key(&id) {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Etkin iş kuyruklar arasında taşınmadan önce duraklatılmalı.",
                        "Active jobs must be paused before moving them between queues."
                    )
                );
            }
            let mut job = self
                .jobs
                .get(&id)
                .cloned()
                .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
            source_queues.insert(job_queue_id(&job).to_owned());
            job.request.queue_id = Some(queue_id.into());
            if !reconcile_job_scheduling_state_at(&self.settings, &mut job, &local) {
                job.updated_at = now;
            }
            changed.push(job);
        }
        self.store.save_jobs(&changed)?;
        let moved_pending = changed.iter().any(|job| !job.state.is_terminal());
        for job in changed {
            self.jobs.insert(job.id.clone(), job);
        }
        for source_queue in source_queues
            .into_iter()
            .filter(|source| source != queue_id)
        {
            self.disarm_if_empty(&source_queue);
        }
        if moved_pending {
            self.completion_armed.insert(queue_id.into());
        }
        self.maybe_begin_completions();
        self.publish();
        Ok(())
    }

    fn update_queue_policy(&mut self, mut queue: QueuePolicy) -> Result<()> {
        let mut settings = self.settings.clone();
        let saved = settings
            .queues
            .iter_mut()
            .find(|saved| saved.id == queue.id)
            .context(crate::i18n::ui("Kuyruk bulunamadı", "Queue not found"))?;
        if let (Some(incoming), Some(authoritative)) = (&mut queue.quota, &saved.quota) {
            incoming.consumed_bytes = authoritative.consumed_bytes;
            incoming.period_key = authoritative.period_key.clone();
        }
        crate::validation::validate_queue(&queue)?;
        let completion_changed = saved.completion != queue.completion || !queue.enabled;
        let queue_id = saved.id.clone();
        *saved = queue;
        settings.settings_revision = settings.settings_revision.wrapping_add(1).max(1);
        validate_settings(&settings)?;
        let local = Local::now();
        refresh_queue_quota_periods_at(&mut settings, &local);
        let scheduling_changes = self
            .jobs
            .values()
            .filter(|job| !self.active.contains_key(&job.id))
            .filter_map(|job| {
                let mut updated = job.clone();
                reconcile_job_scheduling_state_at(&settings, &mut updated, &local)
                    .then_some(updated)
            })
            .collect::<Vec<_>>();
        self.store
            .save_jobs_and_settings(&scheduling_changes, &settings)?;
        if completion_changed
            && self
                .completion_countdown
                .as_ref()
                .is_some_and(|countdown| countdown.queue_id == queue_id)
        {
            self.completion_countdown = None;
            self.completion_armed.remove(&queue_id);
        }
        for job in scheduling_changes {
            self.jobs.insert(job.id.clone(), job);
        }
        self.settings = settings;
        self.publish();
        Ok(())
    }

    fn cancel_completion_action(&mut self, queue_id: &str) -> Result<()> {
        if self
            .completion_countdown
            .as_ref()
            .is_none_or(|countdown| countdown.queue_id != queue_id)
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Bu kuyruk için etkin bitiş geri sayımı yok.",
                    "There is no active completion countdown for this queue."
                )
            );
        }
        self.completion_countdown = None;
        // Cancelling also cancels the shutdown and program actions waiting behind this one, so
        // none of them starts in its place.
        self.shutdown_when_done = ShutdownWhenDone::default();
        self.completion_armed.remove(queue_id);
        for queue in &self.settings.queues {
            if matches!(
                queue.completion,
                CompletionAction::ShutdownComputer { .. } | CompletionAction::RunProgram { .. }
            ) {
                self.completion_armed.remove(&queue.id);
            }
        }
        self.push_completion_event(
            queue_id,
            crate::i18n::ui(
                "Bitiş eylemi kullanıcı tarafından iptal edildi.",
                "The completion action was cancelled by the user.",
            )
            .into(),
        );
        self.publish();
        Ok(())
    }

    fn set_shutdown_when_done(&mut self, enabled: bool) -> Result<()> {
        if self.shutdown_when_done.enabled != enabled {
            self.shutdown_when_done = ShutdownWhenDone {
                enabled,
                work_seen: false,
            };
            if self
                .completion_countdown
                .as_ref()
                .is_some_and(|countdown| countdown.queue_id.is_empty())
            {
                self.completion_countdown = None;
            }
        }
        self.publish();
        Ok(())
    }

    fn begin_browser_transfer(
        &mut self,
        id: &str,
        sender_pid: u32,
        sender_started_at: u64,
        restart: bool,
    ) -> Result<(Job, u64)> {
        // These refusals carry SSD-TRF-014, which tells the extension in any interface
        // language to stop resuming the job.
        if !self.settings.experimental_browser_transfer {
            crate::bail_code!(
                crate::error_codes::TRF_014,
                "{}",
                crate::i18n::ui(
                    "Deneysel tarayıcı aktarımı bu profilde açık değil.",
                    "Experimental browser transfer is not enabled for this profile."
                )
            );
        }
        let Some(mut job) = self.jobs.get(id).cloned() else {
            crate::bail_code!(
                crate::error_codes::TRF_014,
                "{}",
                crate::i18n::ui("İş bulunamadı", "Job not found")
            );
        };
        // The file of the browser would take the place of what a recording or a playlist has.
        if job.state == JobState::Completed
            || job.live
            || job.request.playlist
            || job.remove_requested.is_some()
            || self.active.contains_key(id)
            || self.moving.contains_key(id)
            || self.browser_transfers.contains_key(id)
        {
            crate::bail_code!(
                crate::error_codes::TRF_014,
                "{}",
                crate::i18n::ui(
                    "Bu iş tarayıcı aktarımı için ayrılamaz.",
                    "This job cannot be set aside for a browser transfer."
                )
            );
        }
        if !job.browser_transfer_authorized
            && !self
                .source_refresh
                .get(id)
                .is_some_and(|grant| grant.expires_at > Utc::now().timestamp())
        {
            crate::bail_code!(
                crate::error_codes::TRF_014,
                "{}",
                crate::i18n::ui(
                    "Tarayıcı aktarımı önce masaüstünde bu iş için yetkilendirilmeli.",
                    "Browser transfer must be authorized on the desktop for this job first."
                )
            );
        }
        let queue_id = job_queue_id(&job).to_owned();
        let local = Local::now();
        if job_scheduling_state_at(&self.settings, &job.request, &local) != JobState::Queued {
            bail!(
                "{}",
                crate::i18n::ui(
                    "İşin başlangıç zamanı, günlük pencere veya kuyruk politikası henüz çalışmaya izin vermiyor.",
                    "The job's start time, daily window, or queue policy does not allow it to run yet."
                )
            );
        }
        let queue_limit = self
            .settings
            .queues
            .iter()
            .find(|queue| queue.id == queue_id)
            .map(|queue| queue.concurrency.max(1) as usize)
            .unwrap_or(1);
        if self.active.len() + self.browser_transfers.len()
            >= self.settings.max_active.max(1) as usize
            || self
                .active_queue_counts()
                .get(&queue_id)
                .copied()
                .unwrap_or(0)
                >= queue_limit
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Etkin iş veya kuyruk eşzamanlılık sınırı dolu.",
                    "The active-job or queue concurrency limit is reached."
                )
            );
        }
        let host = job_host(&job.request.url);
        if self.active_host_counts().get(&host).copied().unwrap_or(0)
            >= self.settings.per_host_limit.max(1) as usize
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Bu sunucu için etkin iş sınırı dolu.",
                    "The active-job limit for this server is reached."
                )
            );
        }
        let sender = BrowserTransferSender::open(sender_pid, sender_started_at)?;
        // A restart of a job authorized for a transfer starts the download over at once: its size
        // and count go to 0. Sending a job that is not authorized to the browser starts it over
        // as well, once the receiver is ready, which authorizes the job and uses up its grant.
        // Until then the job's record keeps the state it has now, whatever saves the job: after a
        // begin that ends early, also when the app closes, the job is as it was, and the next
        // start does not run it on its own.
        let handed_over = !job.browser_transfer_authorized;
        if handed_over {
            self.store.hold(&job);
        }
        let restarted = restart && !handed_over;
        if restarted {
            job.downloaded = 0;
            job.ranges = None;
            job.resumable = None;
        }
        job.state = JobState::Downloading;
        job.phase = crate::i18n::ui(
            "Yetkili tarayıcı aktarımı bekleniyor",
            "Waiting for authorized browser transfer",
        )
        .into();
        job.error = None;
        job.updated_at = Utc::now().timestamp();
        if !handed_over {
            self.store.save_job(&job)?;
        }
        if restarted {
            self.quota_accounted.insert(id.into(), 0);
        }
        self.jobs.insert(id.into(), job.clone());
        self.cancel_source_refresh_workers(id);
        // The receiver's state and the extension keep a transfer's generation after the app
        // closes, so a transfer draws a random one: a later session gives the same one again
        // only by chance, about once in 2^53. The extension takes it only as a safe integer,
        // below 2^53.
        let generation = (Uuid::new_v4().as_u128() as u64 & ((1 << 53) - 1)).max(1);
        self.browser_transfers.insert(
            id.into(),
            BrowserTransferLease {
                generation,
                sender,
                requests: BTreeMap::new(),
                ended_requests: VecDeque::new(),
                sender_exited: false,
                handed_over,
            },
        );
        self.completion_armed.insert(queue_id);
        self.publish();
        Ok((job, generation))
    }

    fn browser_transfer_prepared(
        &mut self,
        id: &str,
        generation: u64,
        committed: u64,
    ) -> Result<()> {
        let Some(handed_over) = self
            .browser_transfers
            .get(id)
            .filter(|transfer| transfer.generation == generation)
            .map(|transfer| transfer.handed_over)
        else {
            bail!(
                "{}",
                crate::i18n::ui(
                    "İş için etkin tarayıcı aktarımı yok.",
                    "There is no active browser transfer for this job."
                )
            );
        };
        // The app's own downloader runs the job; a transfer does not take it over.
        if self.active.contains_key(id) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı aktarımı artık bu işe yazamaz.",
                    "The browser transfer can no longer write to this job."
                )
            );
        }
        let mut job = self
            .jobs
            .get(id)
            .cloned()
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        let accounted = self
            .quota_accounted
            .get(id)
            .copied()
            .unwrap_or(job.downloaded);
        job.browser_transfer_authorized = true;
        job.downloaded = committed;
        // The receiver's bytes are not the ones the app's own download placed.
        job.ranges = None;
        job.resumable = None;
        job.updated_at = Utc::now().timestamp();
        self.store.save_job(&job)?;
        self.jobs.insert(id.into(), job);
        // The bytes the receiver goes on from were counted when they came. A job sent to the
        // browser starts its download over, so every byte the transfer fetches beyond them counts
        // again; any other transfer goes on from the most the job counted.
        let counted = if handed_over {
            committed
        } else {
            accounted.max(committed)
        };
        self.quota_accounted.insert(id.into(), counted);
        self.source_refresh.remove(id);
        self.publish();
        Ok(())
    }

    fn browser_transfer_job(&mut self, id: &str) -> Result<(Job, u64)> {
        if !self.browser_transfers.contains_key(id) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "İş için etkin tarayıcı aktarımı yok.",
                    "There is no active browser transfer for this job."
                )
            );
        }
        let job = self
            .jobs
            .get(id)
            .cloned()
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        if job.remove_requested.is_some()
            || job.state == JobState::Completed
            || self.active.contains_key(id)
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı aktarımı artık bu işe yazamaz.",
                    "The browser transfer can no longer write to this job."
                )
            );
        }
        Ok((job, self.browser_transfers[id].generation))
    }

    fn try_begin_browser_request(
        &mut self,
        id: &str,
        generation: u64,
        request_id: &str,
    ) -> Result<bool> {
        if generation == 0 {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı aktarım nesli geçersiz",
                    "Invalid browser transfer generation"
                )
            );
        }
        validate_browser_request_id(request_id)?;
        let job = self
            .jobs
            .get(id)
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        if job.remove_requested.is_some()
            || job.state == JobState::Completed
            || self.active.contains_key(id)
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı isteği artık bu işe ait değil.",
                    "The browser request no longer belongs to this job."
                )
            );
        }
        let transfer = self
            .browser_transfers
            .get_mut(id)
            .filter(|transfer| transfer.generation == generation)
            .context(crate::i18n::ui(
                "İş için etkin tarayıcı aktarımı yok.",
                "There is no active browser transfer for this job.",
            ))?;
        if transfer.sender_exited || !transfer.sender.is_alive() {
            transfer.sender_exited = true;
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı aktarım göndericisi kapandı; yeni istek yetkisi verilemez.",
                    "The browser transfer sender exited; a new request cannot be authorized."
                )
            );
        }
        if transfer.requests.contains_key(request_id) {
            return Ok(true);
        }
        if transfer
            .ended_requests
            .iter()
            .any(|known| known == request_id)
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı istek kimliği yeniden kullanılamaz.",
                    "The browser request id cannot be reused."
                )
            );
        }
        let Some(lease) = self.network.try_acquire_wildcard() else {
            return Ok(false);
        };
        transfer.requests.insert(request_id.to_owned(), lease);
        Ok(true)
    }

    fn end_browser_request(&mut self, id: &str, generation: u64, request_id: &str) -> Result<()> {
        if generation == 0 {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı aktarım nesli geçersiz",
                    "Invalid browser transfer generation"
                )
            );
        }
        validate_browser_request_id(request_id)?;
        let transfer = self
            .browser_transfers
            .get_mut(id)
            .filter(|transfer| transfer.generation == generation)
            .context(crate::i18n::ui(
                "İş için etkin tarayıcı aktarımı yok.",
                "There is no active browser transfer for this job.",
            ))?;
        if let Some(lease) = transfer.requests.remove(request_id) {
            // Dropping only after the browser reports body consumption/cancel
            // closes this conservative wildcard reservation.
            drop(lease);
            transfer.ended_requests.push_back(request_id.to_owned());
            while transfer.ended_requests.len() > 1024 {
                transfer.ended_requests.pop_front();
            }
        }
        // A lost native-messaging response can retry an already-ended request,
        // and an uncertain Begin can be ended safely. Generation validation above
        // prevents either case from releasing a newer transfer's capacity.
        Ok(())
    }

    fn browser_transfer_progress(
        &mut self,
        id: &str,
        generation: u64,
        downloaded: u64,
        total: Option<u64>,
    ) -> Result<()> {
        // A chunk of an earlier transfer can still report after the next one began.
        if self
            .browser_transfers
            .get(id)
            .is_none_or(|transfer| transfer.generation != generation)
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "İş için etkin tarayıcı aktarımı yok.",
                    "There is no active browser transfer for this job."
                )
            );
        }
        let mut job = self
            .jobs
            .get(id)
            .cloned()
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        if total.is_some_and(|total| downloaded > total) || downloaded < job.downloaded {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı aktarım ilerlemesi geriye gidemez veya toplamı aşamaz.",
                    "Browser transfer progress cannot go backwards or exceed the total."
                )
            );
        }
        let queue_id = job_queue_id(&job).to_owned();
        let local = Local::now();
        let accounted = self
            .quota_accounted
            .get(id)
            .copied()
            .unwrap_or(job.downloaded);
        consume_queue_bytes_at(
            &mut self.settings,
            &queue_id,
            downloaded.saturating_sub(accounted),
            &local,
        );
        job.downloaded = downloaded;
        job.total = total;
        job.speed = 0;
        job.eta = None;
        let queue_limit = self
            .settings
            .queues
            .iter()
            .find(|queue| queue.id == queue_id)
            .map(|queue| queue.concurrency.max(1) as usize)
            .unwrap_or(1);
        let host = job_host(&job.request.url);
        let transfer_complete = total == Some(downloaded) && downloaded > 0;
        let accepts_more = transfer_complete
            || job_scheduling_state_at(&self.settings, &job.request, &local) == JobState::Queued
                && self.active.len() + self.browser_transfers.len()
                    <= self.settings.max_active.max(1) as usize
                && self
                    .active_queue_counts()
                    .get(&queue_id)
                    .copied()
                    .unwrap_or(0)
                    <= queue_limit
                && self.active_host_counts().get(&host).copied().unwrap_or(0)
                    <= self.settings.per_host_limit.max(1) as usize;
        job.phase = if accepts_more {
            crate::i18n::ui(
                "Tarayıcıdan güvenli aktarım alınıyor",
                "Receiving the browser transfer securely",
            )
            .into()
        } else {
            crate::i18n::ui(
                "Tarayıcı aktarımı kuyruk kotası, zaman veya eşzamanlılık sınırında durdu",
                "The browser transfer stopped at the queue quota, time, or concurrency limit",
            )
            .into()
        };
        if !accepts_more {
            job.state = job_scheduling_state_at(&self.settings, &job.request, &local);
            job.speed = 0;
            job.eta = None;
        }
        job.updated_at = Utc::now().timestamp();
        self.store.save_job_and_settings(&job, &self.settings)?;
        // A transfer can report fewer bytes than the job counted (its receiver lost the bytes it
        // had committed, or the app's own downloader got further); the count goes on from the
        // most it has reached.
        self.quota_accounted
            .insert(id.into(), downloaded.max(accounted));
        self.jobs.insert(id.into(), job);
        if !accepts_more {
            self.remove_browser_transfer(id);
        }
        self.publish();
        if !accepts_more {
            crate::bail_code!(crate::error_codes::TRF_013);
        }
        Ok(())
    }

    /// Ends the transfer and with it every network permit it still holds. The extension's
    /// late `end_request` for that generation is refused, so nothing else could release them.
    /// The job's record is no longer held either; the record it kept is returned.
    fn remove_browser_transfer(&mut self, id: &str) -> Option<HeldRecord> {
        self.browser_transfers.remove(id);
        self.store.release(id)
    }

    /// Sets the state of a job whose browser transfer ended without a result. A job that waited
    /// for a new source address, and was not yet authorized for the transfer, is as it was
    /// before the transfer began (`held`): the address it waits for was not delivered, and a
    /// restart of the app leaves it that way too. Any other job is paused with `paused_phase`.
    fn leave_browser_transfer(job: &mut Job, held: Option<HeldRecord>, paused_phase: String) {
        match held {
            Some((JobState::AwaitingSource, phase, error)) if !job.browser_transfer_authorized => {
                job.state = JobState::AwaitingSource;
                job.phase = phase;
                job.error = error;
            }
            _ => {
                job.state = JobState::Paused;
                job.phase = paused_phase;
            }
        }
        job.speed = 0;
        job.eta = None;
        job.updated_at = Utc::now().timestamp();
    }

    fn revoke_exited_browser_transfer(&mut self, id: &str, generation: u64) -> Result<()> {
        if self
            .browser_transfers
            .get(id)
            .is_none_or(|transfer| transfer.generation != generation)
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "İş için etkin tarayıcı aktarımı yok.",
                    "There is no active browser transfer for this job."
                )
            );
        }
        let held = self.remove_browser_transfer(id);
        let job = self
            .jobs
            .get_mut(id)
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        Self::leave_browser_transfer(
            job,
            held,
            crate::i18n::ui(
                "Tarayıcı aktarım göndericisi kapandı; yetki geri alındı",
                "The browser transfer sender exited; the authorization was revoked",
            )
            .into(),
        );
        // With no granted request there is no Fetch body whose authorization
        // must survive the native sender. Revoke this generation instead of
        // leaving a later native connection able to revive it implicitly.
        job.browser_transfer_authorized = false;
        self.store.save_job(job)?;
        self.publish();
        Ok(())
    }

    fn pause_browser_transfer(&mut self, id: &str, generation: u64) -> Result<()> {
        if self
            .browser_transfers
            .get(id)
            .is_none_or(|transfer| transfer.generation != generation)
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "İş için etkin tarayıcı aktarımı yok.",
                    "There is no active browser transfer for this job."
                )
            );
        }
        let held = self.remove_browser_transfer(id);
        let job = self
            .jobs
            .get_mut(id)
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        Self::leave_browser_transfer(
            job,
            held,
            crate::i18n::ui(
                "Tarayıcı aktarımı duraklatıldı",
                "The browser transfer was paused",
            )
            .into(),
        );
        self.store.save_job(job)?;
        self.publish();
        Ok(())
    }

    fn release_browser_transfer(&mut self, id: &str, generation: u64) -> Result<()> {
        if self
            .browser_transfers
            .get(id)
            .is_none_or(|transfer| transfer.generation != generation)
        {
            return Ok(());
        }
        let held = self.remove_browser_transfer(id);
        let job = self
            .jobs
            .get_mut(id)
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        Self::leave_browser_transfer(
            job,
            held,
            crate::i18n::ui(
                "Tarayıcı bağlantısı koptu; açıkça sürdürmeniz gerekiyor",
                "The browser connection was lost; resume it explicitly",
            )
            .into(),
        );
        let saved = self.store.save_job(job);
        self.publish();
        saved?;
        Ok(())
    }

    fn finish_browser_transfer(
        &mut self,
        id: &str,
        generation: u64,
        path: PathBuf,
        bytes: u64,
    ) -> Result<()> {
        if self
            .browser_transfers
            .get(id)
            .is_none_or(|transfer| transfer.generation != generation)
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "İş için yetkili tarayıcı aktarımı yok.",
                    "There is no authorized browser transfer for this job."
                )
            );
        }
        let job = self
            .jobs
            .get(id)
            .cloned()
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        let work = job.work_dir.as_ref().context(crate::i18n::ui(
            "İş çalışma klasörü eksik",
            "The job work folder is missing",
        ))?;
        let canonical_work = crate::winpath::resolved(work).context(crate::i18n::ui(
            "İş çalışma klasörü bulunamadı",
            "The job work folder was not found",
        ))?;
        let canonical_path = crate::winpath::resolved(&path).context(crate::i18n::ui(
            "Tarayıcı aktarım dosyası bulunamadı",
            "The browser transfer file was not found",
        ))?;
        if !canonical_path.starts_with(&canonical_work) || !canonical_path.is_file() {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı aktarımı yalnız işe ait çalışma dosyasını tamamlayabilir.",
                    "Browser transfer can only complete the job's own work file."
                )
            );
        }
        let actual = std::fs::metadata(&canonical_path)?.len();
        if actual != bytes || bytes == 0 {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Tarayıcı aktarımı boyutu doğrulanamadı.",
                    "The browser transfer size could not be verified."
                )
            );
        }
        let published = crate::recovery::publish(
            &self.paths,
            &job,
            TransferResult {
                path: canonical_path,
                bytes,
                warning: None,
            },
        )?;
        self.remove_browser_transfer(id);
        self.finish_job(id, Ok(published));
        self.publish();
        Ok(())
    }

    fn run_synchronization(&mut self, id: &str) -> Result<()> {
        let policy = self
            .settings
            .synchronization_policies
            .iter()
            .find(|policy| policy.id == id)
            .cloned()
            .context(crate::i18n::ui(
                "Senkronizasyon bulunamadı",
                "Synchronization not found",
            ))?;
        self.start_synchronization(policy)
    }

    fn schedule_synchronizations(&mut self, _force: bool) {
        let now = Utc::now().timestamp();
        let due = self
            .settings
            .synchronization_policies
            .iter()
            .filter(|policy| {
                policy.enabled
                    && !self.synchronization_running.contains_key(&policy.id)
                    && policy.last_checked_at.is_none_or(|checked| {
                        // A check in the future was recorded while the clock was ahead.
                        checked > now
                            || now.saturating_sub(checked)
                                >= i64::from(policy.interval_minutes) * 60
                    })
            })
            .cloned()
            .collect::<Vec<_>>();
        for policy in due {
            if let Err(error) = self.start_synchronization(policy) {
                self.warning = Some(error.to_string());
            }
        }
    }

    fn start_synchronization(&mut self, policy: SyncPolicy) -> Result<()> {
        if self.synchronization_running.contains_key(&policy.id) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Senkronizasyon zaten çalışıyor.",
                    "Synchronization is already running."
                )
            );
        }
        crate::validation::validate_url(&policy.url, true)?;
        let id = policy.id.clone();
        let sender = self.sender.clone();
        let network = self.network.clone();
        let control = TransferControl::default();
        let thread_control = control.clone();
        let handle = thread::Builder::new()
            .name(format!("ssdownload-sync-{}", &id[..id.len().min(8)]))
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    perform_synchronization(&policy, &network, &thread_control)
                }))
                .unwrap_or_else(|panic| {
                    crate::logging::record(crate::logging::Event::panic(
                        "sync.panic",
                        panic.as_ref(),
                    ));
                    Err(anyhow!(
                        "{}",
                        crate::i18n::ui(
                            "İndirme işçisi beklenmedik şekilde durdu",
                            "The download worker stopped unexpectedly"
                        )
                    ))
                })
                .map_err(|error| format!("{error:#}"));
                let _ = sender.send(Message::Worker(WorkerEvent::SynchronizationFinished {
                    policy,
                    result,
                }));
            })
            .context(crate::i18n::ui(
                "Senkronizasyon işçisi başlatılamadı",
                "The synchronization worker could not be started",
            ))?;
        self.synchronization_running
            .insert(id, RunningSynchronization { control, handle });
        Ok(())
    }

    fn refresh_quota_periods(&mut self, now: &DateTime<Local>) -> bool {
        let changed = refresh_queue_quota_periods_at(&mut self.settings, now);
        if changed {
            self.settings.settings_revision =
                self.settings.settings_revision.wrapping_add(1).max(1);
        }
        changed
    }

    /// A shutdown or program action waits for every queue to be idle, so a queue that finished
    /// earlier is started by whichever job completes last, not only by its own.
    fn maybe_begin_completions(&mut self) {
        for queue_id in self.completion_armed.clone() {
            self.maybe_begin_completion(&queue_id);
        }
    }

    fn maybe_begin_completion(&mut self, queue_id: &str) {
        if !self.completion_armed.contains(queue_id)
            || !queue_completed_successfully(&self.jobs, queue_id)
        {
            return;
        }
        let Some(queue) = self
            .settings
            .queues
            .iter()
            .find(|queue| queue.id == queue_id)
        else {
            return;
        };
        if !queue.enabled {
            self.completion_armed.remove(queue_id);
            return;
        }
        match queue.completion.clone() {
            CompletionAction::None => {
                self.completion_armed.remove(queue_id);
            }
            CompletionAction::Notify => {
                let message = crate::i18n::ui_format!(
                    "{0} kuyruğu tamamlandı.",
                    "The {0} queue has finished.",
                    queue.display_name()
                );
                self.push_completion_event(queue_id, message);
                self.completion_armed.remove(queue_id);
            }
            action @ (CompletionAction::ShutdownComputer { .. }
            | CompletionAction::RunProgram { .. }) => {
                // Destructive/external actions wait until every job in the list has completed. A
                // countdown that is already running blocks the trigger as well; the other armed
                // queues are evaluated again when it expires.
                if self.completion_countdown.is_none() && self.every_job_completed() {
                    self.completion_countdown = Some(Countdown::new(queue_id, action));
                    self.countdown_checked = Instant::now();
                }
            }
        }
    }

    /// A queued, active, paused, waiting-source, failed or cancelled job keeps the list from
    /// being done.
    fn every_job_completed(&self) -> bool {
        self.active.is_empty()
            && self.browser_transfers.is_empty()
            && self
                .jobs
                .values()
                .all(|job| job.state == JobState::Completed)
    }

    /// Starts the countdown of "Shut down when done" once the downloads it waited for have all
    /// completed. The action of a queue goes first.
    fn consider_shutdown_when_done(&mut self) {
        if !self.shutdown_when_done.enabled {
            return;
        }
        if !self.every_job_completed() {
            self.shutdown_when_done.work_seen = true;
        } else if self.shutdown_when_done.work_seen
            && self.completion_countdown.is_none()
            && !self.jobs.is_empty()
        {
            self.completion_countdown = Some(Countdown::when_done());
            self.publish();
        }
    }

    fn process_completion_countdown(&mut self) {
        let passed = std::mem::replace(&mut self.countdown_checked, Instant::now()).elapsed();
        let Some(mut countdown) = self.completion_countdown.take() else {
            return;
        };
        if !self.every_job_completed() {
            self.publish();
            return;
        }
        let shown = countdown.remaining_seconds();
        if !countdown.tick(passed) {
            let changed = countdown.remaining_seconds() != shown;
            self.completion_countdown = Some(countdown);
            if changed {
                self.publish();
            }
            return;
        }
        self.completion_armed.remove(&countdown.queue_id);
        let outcome = match countdown.action {
            CompletionAction::ShutdownComputer { .. } => {
                self.shutdown_when_done = ShutdownWhenDone::default();
                shut_down_computer().map(|()| {
                    *self
                        .shutdown_asked
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                    crate::i18n::ui(
                        "Bilgisayarı kapatma isteği Windows'a gönderildi.",
                        "The shutdown request was sent to Windows.",
                    )
                    .to_owned()
                })
            }
            CompletionAction::RunProgram {
                program, arguments, ..
            } => std::process::Command::new(program)
                .args(arguments)
                .spawn()
                .map(|_| {
                    crate::i18n::ui(
                        "Kuyruk bitiş programı başlatıldı.",
                        "The queue completion program was started.",
                    )
                    .to_owned()
                }),
            _ => return,
        };
        let message = outcome.unwrap_or_else(|error| {
            crate::i18n::ui_format!(
                "Bitiş eylemi başlatılamadı: {error}",
                "The completion action could not be started: {error}",
                error = error
            )
        });
        self.push_completion_event(&countdown.queue_id, message);
        self.maybe_begin_completions();
        self.publish();
    }

    /// Adds an event to the last 32, which the snapshot carries.
    fn push_completion_event(&mut self, queue_id: &str, message: String) {
        self.last_event_id += 1;
        self.completion_events.push(CompletionEvent {
            id: self.last_event_id,
            queue_id: queue_id.into(),
            occurred_at: Utc::now().timestamp(),
            message,
        });
        if self.completion_events.len() > 32 {
            self.completion_events.remove(0);
        }
    }

    fn worker_event(&mut self, event: WorkerEvent) {
        match event {
            WorkerEvent::Progress {
                id,
                generation,
                value,
            } => {
                let Some(active) = self.active.get_mut(&id) else {
                    return;
                };
                if active.generation != generation || !matches!(active.desired, DesiredStop::None) {
                    return;
                }
                let Some(job) = self.jobs.get_mut(&id) else {
                    return;
                };
                let queue_id = job_queue_id(job).to_owned();
                let accounted = self
                    .quota_accounted
                    .get(&id)
                    .copied()
                    .unwrap_or(job.downloaded);
                let delta = value.downloaded.saturating_sub(accounted);
                let state = if value.processing {
                    JobState::Processing
                } else {
                    JobState::Downloading
                };
                let phase_name = if value.phase_name.is_empty() {
                    state_name(state)
                } else {
                    value.phase_name
                };
                let stage_changed = job.state != state || active.phase_name != phase_name;
                job.downloaded = value.downloaded;
                job.total = value.total;
                job.speed = value.speed;
                if value.speed > 0 {
                    self.hold_monitor.try_again(&job.request.url);
                }
                job.eta = value.eta;
                job.ranges = value.ranges.clone();
                job.resumable = value.resumable;
                job.phase = value.phase.clone();
                job.live = active.control.is_live();
                job.state = state;
                job.updated_at = Utc::now().timestamp();
                // A downloader that starts again reports from the bytes it kept, fewer than this job
                // may have counted; the count goes on from the most it has reached. Every run of a
                // live recording records new content into a file of its own, so the count follows
                // its reports: they go on from what the runs before it recorded, or begin at zero
                // in a playlist.
                let counted = if job.live {
                    value.downloaded
                } else {
                    value.downloaded.max(accounted)
                };
                self.quota_accounted.insert(id.clone(), counted);
                consume_queue_bytes(&mut self.settings, &queue_id, delta);
                // Progress (and the quota bytes it consumed) is persisted at most once a
                // second per job: a crash can forget at most that last second, while every
                // progress event no longer costs a DPAPI seal and a synchronous commit.
                // While the queue cannot be saved, `recover_persistence` alone tries again: a locked
                // database holds up every attempt for seconds.
                if self.persistence_error.is_none()
                    && active.last_persist.elapsed() >= Duration::from_secs(1)
                {
                    if let Err(error) = self.store.save_job_and_settings(job, &self.settings) {
                        self.persistence_error = Some(queue_save_stopped(&error));
                    }
                    active.last_persist = Instant::now();
                }
                if stage_changed {
                    active.phase_name = phase_name;
                    crate::logging::record_job(
                        &id,
                        crate::logging::Event::info("job.stage")
                            .host(source_host_of(job))
                            .detail(stage_detail(job.state, phase_name, &value)),
                    );
                } else if active.last_log.elapsed() >= Duration::from_secs(15) {
                    active.last_log = Instant::now();
                    crate::logging::record_job(
                        &id,
                        crate::logging::Event::debug("job.progress")
                            .host(source_host_of(job))
                            .ms(active.attempt_started.elapsed().as_millis() as u64)
                            .detail(progress_detail(&value)),
                    );
                }
                self.publish();
            }
            WorkerEvent::Finished {
                id,
                generation,
                mut result,
            } => {
                let Some(active) = self.active.remove(&id) else {
                    return;
                };
                if active.generation != generation {
                    self.active.insert(id, active);
                    return;
                }
                let retry_connection_cap = active
                    .direct_connections
                    .max(active.media_fragment_connections)
                    .max(1);
                let configured_connections =
                    self.jobs.get(&id).map_or(retry_connection_cap, |job| {
                        let uncapped = self.allocation_with_cap(&job.request, None);
                        uncapped.direct.max(uncapped.media_fragments).max(1)
                    });
                if result.is_err() {
                    if let Some(job) = self.jobs.get_mut(&id) {
                        job.live = active.control.is_live();
                    }
                }
                let progressed = attempt_progressed(&mut self.retained_high, &id, &active.control);
                let kept_nothing = matches!(active.control.retained(), Some((_, 0)));
                if result.is_ok() || matches!(active.desired, DesiredStop::Remove { .. }) {
                    self.forget_retry_state(&id);
                }
                let _ = active.handle.join();
                match active.desired {
                    DesiredStop::Remove { delete_file, .. } => {
                        if let Err(error) = self.finish_removals(vec![id], delete_file) {
                            self.warning = Some(error.to_string());
                        }
                    }
                    DesiredStop::Shutdown if result.is_ok() => self.finish_job(&id, result),
                    DesiredStop::Shutdown => {}
                    DesiredStop::Pause if result.is_ok() => self.finish_job(&id, result),
                    DesiredStop::Resume if result.is_ok() => self.finish_job(&id, result),
                    DesiredStop::Pause => {
                        if let Some(job) = self.jobs.get_mut(&id) {
                            job.state = JobState::Paused;
                            job.speed = 0;
                            job.eta = None;
                            job.updated_at = Utc::now().timestamp();
                            if let Err(error) = self.store.save_job(job) {
                                self.persistence_error = Some(queue_save_stopped(&error));
                            }
                        }
                    }
                    DesiredStop::Resume => {
                        if let Some(job) = self.jobs.get_mut(&id) {
                            let local = Local::now();
                            job.force_start |= active.forced;
                            let state = waiting_state_at(&self.settings, job, &local);
                            job.state = state;
                            job.speed = 0;
                            job.eta = None;
                            job.phase = state.label().into();
                            job.updated_at = local.timestamp();
                            if let Err(error) = self.store.save_job(job) {
                                self.persistence_error = Some(queue_save_stopped(&error));
                            }
                        }
                    }
                    DesiredStop::None => {
                        if let Err(failure) = &mut result {
                            failure.progressed = progressed;
                            failure.kept_nothing = kept_nothing;
                            failure.offline = failure.unanswered
                                && self.jobs.get(&id).is_some_and(|job| {
                                    self.hold_monitor.out_of_reach(&job.request.url)
                                });
                        }
                        if let Some(job) = self.jobs.get_mut(&id) {
                            job.force_start = active.forced;
                        }
                        // An attempt without a connection says nothing about the server.
                        if !matches!(&result, Err(failure) if failure.offline) {
                            self.update_retry_connection_cap(
                                &id,
                                retry_connection_cap,
                                configured_connections,
                                &result,
                            );
                        }
                        self.finish_job(&id, result)
                    }
                }
                self.publish();
            }
            WorkerEvent::SourceRefreshPrepared { generation, result } => {
                let Some(mut active) = self.source_refresh_workers.remove(&generation) else {
                    return;
                };
                let outcome = match result {
                    Ok(prepared) => self.commit_source_refresh(generation, &active, prepared),
                    Err(error) => Err(anyhow!(error)),
                };
                let _ = active.handle.join();
                if let Some(reply) = active.reply.take() {
                    respond(reply, outcome);
                }
                let deferred_remove = self
                    .jobs
                    .get(&active.id)
                    .and_then(|job| job.remove_requested);
                let another_refresh = self
                    .source_refresh_workers
                    .values()
                    .any(|other| other.id == active.id);
                if let Some(delete_file) = deferred_remove.filter(|_| !another_refresh) {
                    if let Err(error) = self.finish_removals(vec![active.id], delete_file) {
                        self.warning = Some(error.to_string());
                    }
                }
            }
            WorkerEvent::FolderChanged { id, result, reply } => {
                // The caller waits, as for a command, and then reads the snapshot.
                self.last_publish = Instant::now() - Duration::from_secs(1);
                let outcome = self.finish_folder_change(&id, result);
                respond(reply, outcome);
            }
            WorkerEvent::ProgramFailed { message } => {
                self.warning = Some(message);
                self.publish();
            }
            WorkerEvent::SynchronizationFinished {
                policy: started,
                result,
            } => {
                if let Some(running) = self.synchronization_running.remove(&started.id) {
                    let _ = running.handle.join();
                }
                if let Ok(SyncOutcome {
                    file: Some(file), ..
                }) = &result
                {
                    run_for(&self.settings, vec![file.clone()], None, &self.sender);
                }
                // A run that the exit of the app cut short says nothing about its source.
                if self.stopping && result.is_err() {
                    return;
                }
                if let Some(policy) = self
                    .settings
                    .synchronization_policies
                    .iter_mut()
                    .find(|policy| same_sync_source(policy, &started))
                {
                    policy.last_checked_at = Some(Utc::now().timestamp());
                    match result {
                        Ok(outcome) => {
                            policy.etag = outcome.etag.or_else(|| policy.etag.clone());
                            policy.last_modified = outcome
                                .last_modified
                                .or_else(|| policy.last_modified.clone());
                            policy.content_sha256 = outcome
                                .content_sha256
                                .or_else(|| policy.content_sha256.clone());
                            if outcome.changed {
                                policy.version = policy.version.saturating_add(1);
                            }
                            policy.last_error = outcome.warning;
                        }
                        Err(error) => policy.last_error = Some(error),
                    }
                    self.settings.settings_revision =
                        self.settings.settings_revision.wrapping_add(1).max(1);
                    if let Err(error) = self.store.save_settings(&self.settings) {
                        self.persistence_error = Some(queue_save_stopped(&error));
                    }
                }
                self.publish();
            }
        }
    }

    fn forget_retry_state(&mut self, id: &str) {
        self.finishing.remove(id);
        self.retry_connection_caps.remove(id);
        self.retained_high.remove(id);
    }

    fn update_retry_connection_cap(
        &mut self,
        id: &str,
        attempted_connections: u8,
        configured_connections: u8,
        result: &std::result::Result<TransferResult, TransferFailure>,
    ) {
        match result {
            Ok(_)
            | Err(TransferFailure {
                retryable: false, ..
            }) => {
                self.forget_retry_state(id);
            }
            Err(TransferFailure {
                retryable: true,
                progressed,
                throttled,
                ..
            }) => {
                let current = self.retry_connection_caps.get(id).copied();
                match retry_connection_cap_after(
                    current,
                    attempted_connections,
                    configured_connections,
                    *progressed,
                    *throttled,
                ) {
                    Some(cap) => {
                        self.retry_connection_caps.insert(id.into(), cap);
                    }
                    None => {
                        self.retry_connection_caps.remove(id);
                    }
                }
            }
        }
    }

    fn finish_job(
        &mut self,
        id: &str,
        result: std::result::Result<TransferResult, TransferFailure>,
    ) {
        let Some(mut job) = self.jobs.get(id).cloned() else {
            return;
        };
        let now = Utc::now().timestamp();
        let queue_id = job_queue_id(&job).to_owned();
        match result {
            Ok(result) => {
                let accounted = self
                    .quota_accounted
                    .get(id)
                    .copied()
                    .unwrap_or(job.downloaded);
                consume_queue_bytes(
                    &mut self.settings,
                    &queue_id,
                    uncounted_result_bytes(job.state, accounted, result.bytes),
                );
                self.quota_accounted.insert(id.into(), result.bytes);
                complete_job(&self.paths, &mut job, result, JobState::Completed.label());
                self.retry_at.remove(id);
                let elapsed = now.saturating_sub(job.created_at).max(0) as u64 * 1000;
                crate::logging::record_job(
                    id,
                    crate::logging::Event::info("job.done")
                        .host(source_host_of(&job))
                        .ms(elapsed)
                        .outcome(crate::logging::Outcome::Ok)
                        .detail(format!(
                            "file={} bytes={} attempts={}",
                            crate::logging::file_name(&job.path),
                            job.downloaded,
                            job.attempts.saturating_add(1)
                        )),
                );
            }
            // The job waits in the queue until the connection is back, and the attempt takes none
            // of its retries.
            Err(failure) if failure.offline => {
                if failure.progressed {
                    job.attempts = 0;
                }
                job.speed = 0;
                job.eta = None;
                job.error = None;
                job.state = JobState::Queued;
                job.phase = job.state.label().into();
                self.retry_at.remove(id);
                crate::logging::record_job(
                    id,
                    failure_event(&job, &failure.logged)
                        .outcome(crate::logging::Outcome::Retry)
                        .detail(format!("{} (waits for the connection)", failure.logged)),
                );
            }
            Err(failure) => {
                let retryable = failure.retryable;
                let retry_after = failure.retry_after;
                let message = failure.message;
                let logged = failure.logged;
                job.speed = 0;
                job.eta = None;
                job.error = Some(message.clone());
                // The retry limit counts retries in a row that kept nothing new. An attempt that
                // kept bytes starts the count at one: the failure that the retries follow. With
                // a limit of 0 nothing is retried, whatever the attempt kept.
                if retryable {
                    job.attempts = if failure.progressed {
                        1
                    } else {
                        job.attempts.saturating_add(1)
                    };
                }
                if failure.source_refresh {
                    job.state = JobState::AwaitingSource;
                    job.phase = crate::i18n::ui(
                        "Kaynak adresinin yenilenmesi gerekiyor",
                        "The source URL needs to be refreshed",
                    )
                    .into();
                    self.retry_at.remove(id);
                    crate::logging::record_job(
                        id,
                        crate::logging::Event::warn("job.source_lost")
                            .host(source_host_of(&job))
                            .outcome(crate::logging::Outcome::Failed)
                            .detail(logged.clone()),
                    );
                } else if retryable && job.attempts <= self.settings.retry_limit as u32 {
                    let delay = retry_after.unwrap_or_else(|| {
                        Duration::from_secs(
                            1u64.checked_shl(job.attempts.saturating_sub(1).min(6))
                                .unwrap_or(60)
                                .min(60),
                        )
                    });
                    if let Some(retry_at) = Instant::now().checked_add(delay) {
                        self.retry_at.insert(id.into(), retry_at);
                        job.state = JobState::Queued;
                        job.phase = crate::i18n::ui_format!(
                            "{0} saniye sonra yeniden denenecek",
                            "Retrying in {0} seconds",
                            delay.as_secs()
                        );
                        crate::logging::record_job(
                            id,
                            failure_event(&job, &logged)
                                .outcome(crate::logging::Outcome::Retry)
                                .detail(format!(
                                    "{logged} (retry in {} s, attempt {})",
                                    delay.as_secs(),
                                    job.attempts
                                )),
                        );
                    } else {
                        job.state = JobState::Failed;
                        job.phase = crate::i18n::ui(
                            "Sunucu yeniden deneme süresi desteklenen aralığı aşıyor",
                            "The server's retry delay exceeds the supported range",
                        )
                        .into();
                        self.retry_at.remove(id);
                    }
                } else {
                    job.state = JobState::Failed;
                    job.phase = crate::i18n::ui("Başarısız", "Failed").into();
                    self.retry_at.remove(id);
                    crate::logging::record_job(id, failure_event(&job, &logged));
                }
                // Only the user starts a failed job again, and with nothing kept it downloads from
                // the beginning: a new download, which its queue's quota counts again.
                if job.state == JobState::Failed && failure.kept_nothing {
                    job.downloaded = 0;
                    job.ranges = None;
                    job.resumable = None;
                    self.quota_accounted.insert(id.into(), 0);
                }
            }
        }
        // An automatic retry goes on under the terms its job was started with.
        job.force_start &= job.state == JobState::Queued;
        if job.state == JobState::Failed {
            self.forget_retry_state(id);
            self.completion_armed.remove(&queue_id);
            if self
                .completion_countdown
                .as_ref()
                .is_some_and(|countdown| countdown.queue_id == queue_id)
            {
                self.completion_countdown = None;
            }
        }
        job.updated_at = now;
        match self.store.save_job_and_settings(&job, &self.settings) {
            Ok(()) => {
                self.jobs.insert(id.into(), job.clone());
                if job.state == JobState::Completed {
                    run_for_finished_files(&self.paths, &self.settings, &job, &self.sender);
                    if let Err(error) = crate::recovery::acknowledge(&self.paths, &job) {
                        let leftovers = leftovers_text(&error);
                        job.error = Some(match job.error.take() {
                            Some(note) => format!("{note}; {leftovers}"),
                            None => leftovers.clone(),
                        });
                        self.warning = Some(leftovers);
                        self.jobs.insert(id.into(), job.clone());
                        if let Err(error) = self.store.save_job(&job) {
                            self.persistence_error = Some(queue_save_stopped(&error));
                        }
                    }
                    self.maybe_begin_completions();
                }
            }
            Err(error) => {
                // `recover_persistence` completes the job again from the journal of its file.
                if job.state == JobState::Completed {
                    job.state = JobState::Paused;
                    job.phase = crate::i18n::ui(
                        "Tamamlama kaydı bekliyor",
                        "Waiting for the completion record",
                    )
                    .into();
                }
                self.jobs.insert(id.into(), job);
                self.persistence_error = Some(crate::i18n::ui_format!(
                    "Kuyruk kaydedilemedi: {error}. Son dosya kurtarma kaydı korundu.",
                    "Queue could not be saved: {error}. Last recovery record was kept.",
                    error = error
                ));
            }
        }
    }

    fn pause_exited_browser_senders(&mut self) {
        // Native-host death is not evidence that Chrome stopped a Fetch body.
        // Keep every granted wildcard permit until the authenticated background
        // explicitly ends it. A sender with no request grants has nothing that
        // Chrome could still be fetching, so revoke that generation immediately.
        let mut grantless = Vec::new();
        let mut newly_orphaned = 0usize;
        for (id, transfer) in &mut self.browser_transfers {
            if !transfer.sender_exited && !transfer.sender.is_alive() {
                transfer.sender_exited = true;
                if transfer.requests.is_empty() {
                    grantless.push((id.clone(), transfer.generation));
                } else {
                    newly_orphaned = newly_orphaned.saturating_add(transfer.requests.len());
                }
            }
        }
        for (id, generation) in grantless {
            if let Err(error) = self.revoke_exited_browser_transfer(&id, generation) {
                self.persistence_error = Some(crate::i18n::ui_format!(
                    "Kapanan tarayıcı aktarımı duraklatılamadı: {error}",
                    "The closed browser transfer could not be paused: {error}",
                    error = error
                ));
                self.publish();
            }
        }
        if newly_orphaned > 0 {
            self.warning = Some(orphaned_permits_text(newly_orphaned));
        }
    }

    fn refresh_network_limit_pending(&mut self) -> bool {
        let pending = self.network.per_host_limit_pending();
        if pending == self.network_limit_pending {
            return false;
        }
        self.network_limit_pending = pending;
        true
    }

    fn schedule(&mut self) {
        self.pause_exited_browser_senders();
        if self.refresh_network_limit_pending() {
            self.publish();
        }
        self.process_completion_countdown();
        self.consider_shutdown_when_done();
        let local = Local::now();
        let now = local.timestamp();
        self.source_refresh
            .retain(|_, grant| grant.expires_at >= now);
        let quota_rolled = self.refresh_quota_periods(&local);
        self.schedule_synchronizations(false);
        if self.persistence_error.is_some() {
            self.stop_until_saved();
            self.recover_persistence();
            self.publish();
            return;
        }
        self.prune_history();
        self.refresh_hold();
        let schedule_open =
            daily_schedule_open_at(&self.settings, &local) && !self.hold.is_active();
        let mut state_changes = Vec::new();
        for job in self.jobs.values_mut() {
            if !self.active.contains_key(&job.id)
                && reconcile_job_scheduling_state_at(&self.settings, job, &local)
            {
                state_changes.push(job.clone());
            }
        }
        if quota_rolled || !state_changes.is_empty() {
            if let Err(error) = self
                .store
                .save_jobs_and_settings(&state_changes, &self.settings)
            {
                self.persistence_error = Some(queue_save_stopped(&error));
            }
            self.publish();
        }
        if self.persistence_error.is_some() {
            return;
        }
        self.enforce_running_limits(&local);
        if self.persistence_error.is_some() {
            return;
        }
        // "Hemen başlat" jobs start now, outside every window, quota and concurrency limit.
        let forced = self
            .jobs
            .values()
            .filter(|job| {
                job.force_start
                    && job.state == JobState::Queued
                    && self.may_try_now(job)
                    && !self.active.contains_key(&job.id)
                    && !self.moving.contains_key(&job.id)
                    && !self.browser_transfers.contains_key(&job.id)
            })
            .map(|job| job.id.clone())
            .collect::<Vec<_>>();
        for id in forced {
            if self.persistence_error.is_some() {
                return;
            }
            if self.hold_for_disk_space(&id) || self.hold_for_running_downloads(&id) {
                continue;
            }
            if let Err(error) = self.start_job(&id) {
                self.fail_start(&id, error);
            }
        }
        if !schedule_open {
            return;
        }

        let capacity = self.settings.max_active.max(1) as usize;
        while self.persistence_error.is_none()
            && self.active.len() + self.browser_transfers.len() < capacity
        {
            let host_counts = self.active_host_counts();
            let queue_counts = self.active_queue_counts();
            let queue_len = self.settings.queues.len();
            let mut selected = None;
            for offset in 0..queue_len {
                let index = (self.queue_cursor + offset) % queue_len;
                let queue = &self.settings.queues[index];
                if !queue_accepts_work(&self.settings, &queue.id, &local)
                    || queue_counts.get(&queue.id).copied().unwrap_or(0)
                        >= queue.concurrency.max(1) as usize
                {
                    continue;
                }
                let candidate = self
                    .jobs
                    .values()
                    .filter(|job| {
                        job.state == JobState::Queued
                            && !job.browser_transfer_authorized
                            && job.remove_requested.is_none()
                            && !self.active.contains_key(&job.id)
                            && !self.moving.contains_key(&job.id)
                            && !self.browser_transfers.contains_key(&job.id)
                            && job_queue_id(job) == queue.id
                    })
                    .filter(|job| job.request.start_at.map(|at| at <= now).unwrap_or(true))
                    .filter(|job| self.may_try_now(job))
                    .filter(|job| {
                        let host = job_host(&job.request.url);
                        host_counts.get(&host).copied().unwrap_or(0)
                            < self.settings.per_host_limit.max(1) as usize
                    })
                    .min_by(|left, right| left.order_key().cmp(&right.order_key()))
                    .map(|job| job.id.clone());
                if let Some(id) = candidate {
                    self.queue_cursor = (index + 1) % queue_len.max(1);
                    selected = Some(id);
                    break;
                }
            }
            let Some(id) = selected else {
                break;
            };
            if self.hold_for_disk_space(&id) || self.hold_for_running_downloads(&id) {
                continue;
            }
            if let Err(error) = self.start_job(&id) {
                self.fail_start(&id, error);
            }
        }
    }

    /// Sends the running jobs back to the queue while it cannot be saved. A live recording, which
    /// would miss what the stream shows until then, keeps running: the journal keeps its file.
    fn stop_until_saved(&mut self) {
        for (id, active) in &mut self.active {
            if !matches!(active.desired, DesiredStop::None) || active.control.is_live() {
                continue;
            }
            active.control.pause();
            active.desired = DesiredStop::Resume;
            if let Some(job) = self.jobs.get_mut(id) {
                job.state = JobState::Queued;
                job.speed = 0;
                job.eta = None;
            }
        }
    }

    /// Tries to save the queue again, at most every three seconds. Once that succeeds, the jobs in
    /// it run again, and those whose completion could not be saved are completed.
    fn recover_persistence(&mut self) {
        if self.last_recovery.elapsed() <= Duration::from_secs(3) {
            return;
        }
        self.last_recovery = Instant::now();
        let mut jobs = self.jobs.clone();
        let mut completed = Vec::new();
        for job in jobs.values_mut().filter(|job| {
            job.state != JobState::Completed
                && job.remove_requested.is_none()
                && !self.active.contains_key(&job.id)
                && !self.moving.contains_key(&job.id)
        }) {
            if let Ok(Some(done)) = crate::recovery::recovered(&self.paths, &job.id) {
                complete_job(&self.paths, job, done, recovered_phase());
                completed.push(job.id.clone());
            }
        }
        if self
            .store
            .save_jobs_and_settings(&jobs.values().cloned().collect::<Vec<_>>(), &self.settings)
            .is_err()
        {
            return;
        }
        self.jobs = jobs;
        self.persistence_error = None;
        for id in completed {
            self.retry_at.remove(&id);
            let job = &self.jobs[&id];
            run_for_finished_files(&self.paths, &self.settings, job, &self.sender);
            if let Err(error) = crate::recovery::acknowledge(&self.paths, job) {
                self.warning = Some(error.to_string());
            }
        }
        self.maybe_begin_completions();
    }

    /// Whether the time of a job's automatic retry has come and its server is not out of reach.
    fn may_try_now(&self, job: &Job) -> bool {
        self.retry_at
            .get(&job.id)
            .is_none_or(|at| Instant::now() >= *at)
            && !self.hold_monitor.waits(&job.request.url)
    }

    fn fail_start(&mut self, id: &str, error: anyhow::Error) {
        if let Some(job) = self.jobs.get_mut(id) {
            job.state = JobState::Failed;
            job.force_start = false;
            job.error = Some(safe_error(&job.request, &format!("{error:#}")));
            job.phase = crate::i18n::ui("Başlatılamadı", "Could not start").into();
            job.updated_at = Utc::now().timestamp();
            self.completion_armed.remove(job_queue_id(job));
            if let Err(error) = self.store.save_job(job) {
                self.persistence_error = Some(queue_save_stopped(&error));
            }
        }
        self.publish();
    }

    /// Pauses a job that would start on a destination without room for it.
    fn hold_for_disk_space(&mut self, id: &str) -> bool {
        let Some(job) = self.jobs.get(id) else {
            return false;
        };
        let remaining = needed_to_start(job);
        let Some(free) = free_space(&job.path) else {
            return false;
        };
        if free >= remaining {
            return false;
        }
        let message = crate::i18n::ui_format!("Hedef diskte yeterli yer yok: {0} MiB gerekli, {1} MiB boş. Yer açıp sürdürün.", "Not enough space on the destination disk: {0} MiB needed, {1} MiB free. Free some space and resume.", remaining.div_ceil(1024 * 1024), free / (1024 * 1024));
        if let Some(job) = self.jobs.get_mut(id) {
            job.state = JobState::Paused;
            job.force_start = false;
            job.error = Some(message.clone());
            job.phase = crate::i18n::ui("Disk alanı yetersiz", "Not enough disk space").into();
            job.updated_at = Utc::now().timestamp();
            let job = job.clone();
            if let Err(error) = self.store.save_job(&job) {
                self.persistence_error = Some(error.to_string());
            }
        }
        self.warning = Some(message);
        self.publish();
        true
    }

    /// Pauses a job that would start on space the running downloads still need.
    fn hold_for_running_downloads(&mut self, id: &str) -> bool {
        let Some(job) = self.jobs.get(id) else {
            return false;
        };
        let running = self
            .active
            .iter()
            .filter(|(_, active)| matches!(active.desired, DesiredStop::None))
            .map(|(id, _)| id)
            .chain(self.browser_transfers.keys())
            .filter_map(|id| self.jobs.get(id));
        let reserved = reserved_by_running_jobs(running, &job.path);
        if reserved == 0 {
            return false;
        }
        let needed = needed_to_start(job);
        let Some(free) = free_space(&job.path) else {
            return false;
        };
        if needed == 0 || free >= needed.saturating_add(reserved) {
            return false;
        }
        let mib = |bytes: u64| bytes.div_ceil(1024 * 1024);
        let message = crate::i18n::ui_format!("Hedef diskte yeterli yer yok: {0} MiB gerekli, {1} MiB boş; süren indirmeler bunun {2} MiB kadarını kullanacak. Yer açın veya onların bitmesini bekleyip sürdürün.", "Not enough space on the destination disk: {0} MiB needed, {1} MiB free, and running downloads will use {2} MiB of it. Free some space or let them finish, then resume.", mib(needed), free / (1024 * 1024), mib(reserved));
        if let Some(job) = self.jobs.get_mut(id) {
            job.state = JobState::Paused;
            job.force_start = false;
            job.error = Some(message.clone());
            job.phase = crate::i18n::ui("Disk alanı yetersiz", "Not enough disk space").into();
            job.updated_at = Utc::now().timestamp();
            if let Err(error) = self.store.save_job(job) {
                self.persistence_error = Some(queue_save_stopped(&error));
            }
        }
        self.warning = Some(message);
        self.publish();
        true
    }

    fn start_job(&mut self, id: &str) -> Result<()> {
        if let Some(leftovers) = self.settle_move(id)? {
            self.warning = Some(leftovers);
        }
        let allocation = {
            let request = &self
                .jobs
                .get(id)
                .ok_or_else(|| anyhow!("{}", crate::i18n::ui("İş bulunamadı", "Job not found")))?
                .request;
            self.connection_allocation(id, request)
        };
        let job = self
            .jobs
            .get_mut(id)
            .ok_or_else(|| anyhow!("{}", crate::i18n::ui("İş bulunamadı", "Job not found")))?;
        let forced = std::mem::take(&mut job.force_start);
        if job.work_dir.is_none() {
            let marker = crate::recovery::claim_path(&job.path);
            if std::fs::read_to_string(&marker).ok().as_deref() != Some(&job.id) {
                crate::recovery::claim(&job.path, &job.id)?;
            }
            job.claim = Some(job.path.clone());
            job.work_dir = Some(crate::recovery::work_dir(&job.path, &job.id));
        }
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let control = TransferControl::default();
        if job.live {
            control.mark_live();
        }
        if self.finishing.contains(id) {
            control.finish_recording_for_user();
        }
        #[cfg(test)]
        if tests::pretends_live(id) {
            control.mark_live();
            tests::note_start(id, control.finish_requested_by_user());
        }
        job.state = JobState::Connecting;
        job.phase = crate::i18n::ui("Bağlanıyor", "Connecting").into();
        crate::logging::record_job(
            id,
            crate::logging::Event::info("job.stage")
                .host(source_host_of(job))
                .detail(format!(
                    "state={} attempt={}",
                    state_name(JobState::Connecting),
                    job.attempts.saturating_add(1)
                )),
        );
        job.error = None;
        job.speed = 0;
        job.eta = None;
        job.updated_at = Utc::now().timestamp();
        if let Err(error) = self.store.save_job(job) {
            // The job waits like those that `stop_until_saved` stops.
            job.state = JobState::Queued;
            job.phase = job.state.label().into();
            job.force_start = forced;
            self.persistence_error = Some(queue_save_stopped(&error));
            self.publish();
            return Ok(());
        }
        let job_copy = job.clone();
        let paths = self.paths.clone();
        let snapshot = self.snapshot.clone();
        let network = self.network.clone();
        let thread_control = control.clone();
        let sender = self.sender.clone();
        let worker_id = id.to_owned();
        let handle = thread::Builder::new()
            .name(format!("ssdownload-{}", &id[..id.len().min(8)]))
            .spawn(move || {
                let progress_id = worker_id.clone();
                let mut progress = |value: TransferProgress| {
                    let _ = sender.try_send(Message::Worker(WorkerEvent::Progress {
                        id: progress_id.clone(),
                        generation,
                        value,
                    }));
                };
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let settings = || {
                        let snapshot = snapshot.read().unwrap_or_else(|e| e.into_inner());
                        snapshot.settings.clone()
                    };
                    run_job(
                        &paths,
                        &job_copy,
                        &settings,
                        &thread_control,
                        &network,
                        allocation,
                        &mut progress,
                    )
                }))
                .unwrap_or_else(|panic| {
                    crate::logging::record_job(
                        &job_copy.id,
                        crate::logging::Event::panic("job.panic", panic.as_ref()),
                    );
                    Err(anyhow!(
                        "{}",
                        crate::i18n::ui(
                            "İndirme işçisi beklenmedik şekilde durdu",
                            "The download worker stopped unexpectedly"
                        )
                    ))
                })
                .map_err(|error| attempt_failure(&job_copy.request, error, &thread_control));
                let _ = sender.send(Message::Worker(WorkerEvent::Finished {
                    id: worker_id,
                    generation,
                    result,
                }));
            })
            .context(crate::i18n::ui(
                "İndirme işçisi başlatılamadı",
                "The download worker could not be started",
            ))?;
        self.active.insert(
            id.into(),
            ActiveJob {
                direct_connections: allocation.direct,
                media_fragment_connections: allocation.media_fragments,
                generation,
                control,
                handle,
                desired: DesiredStop::None,
                last_persist: Instant::now(),
                last_log: Instant::now(),
                phase_name: "",
                attempt_started: Instant::now(),
                forced,
            },
        );
        self.retry_at.remove(id);
        self.publish();
        Ok(())
    }

    /// Sends the running jobs that no limit, window, quota or hold allows back to the queue. A
    /// stopped live recording misses what the stream shows until it goes on, so only the user ends
    /// one: it is no candidate, and counts against the limits as a transfer of the browser does.
    fn enforce_running_limits(&mut self, local: &DateTime<Local>) {
        let now = local.timestamp();
        let limited = || {
            self.active
                .iter()
                .filter(|(_, active)| matches!(active.desired, DesiredStop::None) && !active.forced)
        };
        let mut candidates = limited()
            .filter(|(_, active)| !active.control.is_live())
            .filter_map(|(id, _)| {
                self.jobs.get(id).map(|job| {
                    (
                        (-job.priority, job.created_at, job.sequence),
                        id.clone(),
                        job_host(&job.request.url),
                    )
                })
            })
            .collect::<Vec<_>>();
        candidates.sort_by_key(|(order, id, _)| (*order, id.clone()));
        let mut kept = 0;
        let mut hosts = HashMap::<String, usize>::new();
        let mut queues = HashMap::<String, usize>::new();
        let recordings = limited()
            .filter(|(_, active)| active.control.is_live())
            .map(|(id, _)| id);
        for id in self.browser_transfers.keys().chain(recordings) {
            kept += 1;
            if let Some(job) = self.jobs.get(id) {
                *hosts.entry(job_host(&job.request.url)).or_insert(0) += 1;
                *queues.entry(job_queue_id(job).to_owned()).or_insert(0) += 1;
            }
        }
        let mut stop = Vec::new();
        for (_, id, host) in candidates {
            let host_count = hosts.get(&host).copied().unwrap_or(0);
            let queue_id = self
                .jobs
                .get(&id)
                .map(job_queue_id)
                .unwrap_or(DEFAULT_QUEUE_ID);
            let queue_count = queues.get(queue_id).copied().unwrap_or(0);
            let queue_limit = self
                .settings
                .queues
                .iter()
                .find(|queue| queue.id == queue_id)
                .map(|queue| queue.concurrency.max(1) as usize)
                .unwrap_or(1);
            let allowed = !self.hold.is_active()
                && daily_schedule_open_at(&self.settings, local)
                && queue_accepts_work(&self.settings, queue_id, local)
                && kept < self.settings.max_active.max(1) as usize
                && queue_count < queue_limit
                && host_count < self.settings.per_host_limit.max(1) as usize;
            if allowed {
                kept += 1;
                *hosts.entry(host).or_insert(0) += 1;
                *queues.entry(queue_id.to_owned()).or_insert(0) += 1;
            } else {
                stop.push(id);
            }
        }
        if stop.is_empty() {
            return;
        }
        let mut changed = Vec::new();
        for id in stop {
            if let Some(active) = self.active.get_mut(&id) {
                active.control.pause();
                active.desired = DesiredStop::Resume;
            }
            if let Some(job) = self.jobs.get_mut(&id) {
                let state = job_scheduling_state_at(&self.settings, &job.request, local);
                job.state = state;
                job.speed = 0;
                job.eta = None;
                job.phase = if state == JobState::Scheduled {
                    state.label().into()
                } else {
                    crate::i18n::ui("Sınır nedeniyle sırada", "Queued because of a limit").into()
                };
                job.updated_at = now;
                changed.push(job.clone());
            }
        }
        if !changed.is_empty() {
            if let Err(error) = self.store.save_jobs(&changed) {
                self.persistence_error = Some(queue_save_stopped(&error));
            }
            self.publish();
        }
    }

    fn active_host_counts(&self) -> HashMap<String, usize> {
        let mut counts = HashMap::new();
        for (id, active) in &self.active {
            if !matches!(active.desired, DesiredStop::None) {
                continue;
            }
            if let Some(job) = self.jobs.get(id) {
                *counts.entry(job_host(&job.request.url)).or_insert(0) += 1;
            }
        }
        for id in self.browser_transfers.keys() {
            if let Some(job) = self.jobs.get(id) {
                *counts.entry(job_host(&job.request.url)).or_insert(0) += 1;
            }
        }
        counts
    }

    fn active_queue_counts(&self) -> HashMap<String, usize> {
        let mut counts = HashMap::new();
        for (id, active) in &self.active {
            if !matches!(active.desired, DesiredStop::None) {
                continue;
            }
            if let Some(job) = self.jobs.get(id) {
                *counts.entry(job_queue_id(job).to_owned()).or_insert(0) += 1;
            }
        }
        for id in self.browser_transfers.keys() {
            if let Some(job) = self.jobs.get(id) {
                *counts.entry(job_queue_id(job).to_owned()).or_insert(0) += 1;
            }
        }
        counts
    }

    fn connection_allocation(&self, id: &str, request: &AddRequest) -> ConnectionAllocation {
        self.allocation_with_cap(request, self.retry_connection_caps.get(id).copied())
    }

    fn allocation_with_cap(
        &self,
        request: &AddRequest,
        retry_cap: Option<u8>,
    ) -> ConnectionAllocation {
        let direct =
            requested_connection_count(request.connections, self.settings.connections, retry_cap);
        let media_fragments = requested_connection_count(
            request.connections,
            self.settings.media_fragment_connections,
            retry_cap,
        );
        match request.kind {
            DownloadKind::File if !transfer::request_requires_media_pipeline(request) => {
                ConnectionAllocation {
                    direct,
                    media_fragments: 0,
                    usage_modes: self.settings.usage_modes,
                }
            }
            DownloadKind::Video | DownloadKind::Audio | DownloadKind::File => {
                ConnectionAllocation {
                    direct: 0,
                    media_fragments,
                    usage_modes: self.settings.usage_modes,
                }
            }
            // Classification occurs in the worker so actor command processing
            // never waits for a socket permit. The inactive ceiling is ignored.
            DownloadKind::Auto => ConnectionAllocation {
                direct,
                media_fragments,
                usage_modes: self.settings.usage_modes,
            },
        }
    }

    /// The global limit in force now: the scheduled window's limit while it is open,
    /// otherwise the ordinary one (both KiB/s, 0 = unlimited).
    fn effective_speed_limit_kib(&self) -> u64 {
        let settings = &self.settings;
        if settings.speed_schedule_enabled {
            let now = Local::now();
            let minute = now.hour() * 60 + now.minute();
            if let (Some(start), Some(end)) = (
                parse_minute(&settings.speed_schedule_start),
                parse_minute(&settings.speed_schedule_end),
            ) {
                if window_contains(start, end, minute) {
                    return settings.speed_schedule_kib;
                }
            }
        }
        settings.speed_limit_kib
    }

    /// Gives every transferring job its part of the global limit. A job that only merges or
    /// verifies takes none; a playlist goes on to its next entry, so it always does.
    fn rebalance_speed_limits(&mut self) {
        let global = self.effective_speed_limit_kib().saturating_mul(1024);
        let mut transferring = Vec::new();
        for (id, active) in &self.active {
            if !matches!(active.desired, DesiredStop::None) {
                active.control.set_speed_limit(0);
                continue;
            }
            let Some(job) = self.jobs.get(id) else {
                continue;
            };
            if job.state != JobState::Processing || job.request.playlist {
                let own = job.request.speed_limit_kib.filter(|kib| *kib > 0);
                transferring.push((&active.control, own.map(|kib| kib.saturating_mul(1024))));
            }
        }
        let own = transferring.iter().map(|(_, own)| *own).collect::<Vec<_>>();
        for ((control, _), limit) in transferring.iter().zip(split_speed_limit(global, &own)) {
            control.set_speed_limit(limit);
        }
        self.update_keep_awake();
    }

    /// Asks Windows to stay awake while downloads are under way, and no longer when none is.
    fn update_keep_awake(&mut self) {
        let running = !self.browser_transfers.is_empty()
            || self.active.keys().any(|id| {
                self.jobs.get(id).is_none_or(|job| {
                    // A conversion needs no connection.
                    job.state == JobState::Processing
                        || self.hold_monitor.keeps_awake_for(&job.request.url)
                })
            });
        let wanted = self.settings.keep_awake
            && !self.stopping
            && (running
                || self.hold_monitor.keeps_awake()
                || retry_is_ahead(&self.retry_at, Instant::now()));
        if wanted == self.keeping_awake {
            return;
        }
        self.keeping_awake = wanted;
        self.hold_monitor.keep_awake(wanted);
    }

    fn available_path(&self, desired: &Path) -> PathBuf {
        // One pass over the queue per call instead of one per numbered candidate.
        let parent_key = desired
            .parent()
            .map(|parent| parent.to_string_lossy().to_lowercase());
        let queued = self
            .jobs
            .values()
            .filter(|job| {
                job.path
                    .parent()
                    .map(|parent| parent.to_string_lossy().to_lowercase())
                    == parent_key
            })
            .map(|job| job.path.to_string_lossy().to_lowercase())
            .collect::<std::collections::HashSet<_>>();
        let occupied = |path: &Path| {
            queued.contains(&path.to_string_lossy().to_lowercase())
                || transfer::has_artifacts(path)
                || crate::recovery::is_claimed(path)
        };
        if !occupied(desired) {
            return desired.to_path_buf();
        }
        let parent = desired.parent().unwrap_or_else(|| Path::new("."));
        for index in 1..10_000usize {
            let candidate = crate::output::numbered(desired, index);
            if !occupied(&candidate) {
                return candidate;
            }
        }
        let name = desired
            .file_name()
            .and_then(|v| v.to_str())
            .unwrap_or("download");
        parent.join(format!("{name}-{}", Uuid::new_v4()))
    }

    /// What keeps a queued job from starting besides its turn: the queue cannot be saved, a guard
    /// holds it or its server is out of reach.
    fn waiting_notice(&self, job: &Job) -> Option<&str> {
        if let Some(error) = &self.persistence_error {
            return Some(error);
        }
        if self.hold.is_active() && !job.force_start {
            return self.hold.notice();
        }
        let offline = Hold {
            offline: self.hold_monitor.waits(&job.request.url),
            ..Hold::default()
        };
        offline.notice()
    }

    fn publish(&mut self) {
        if self.last_publish.elapsed() < Duration::from_millis(200) {
            self.dirty = true;
            return;
        }
        self.dirty = false;
        self.last_publish = Instant::now();
        self.revision = self.revision.wrapping_add(1);
        let mut value = make_snapshot(
            &self.jobs,
            &self.settings,
            self.completion_countdown.as_ref().map(Countdown::published),
            &self.completion_events,
        );
        value.revision = self.revision;
        value.shutdown_when_done = self.shutdown_when_done.enabled;
        value.hold = self.hold;
        // A running job is never Queued. A job that was stopped to wait is Queued from that moment,
        // while its worker is still ending and the job is still in `active`.
        let waiting = Arc::make_mut(&mut value.jobs)
            .iter_mut()
            .filter(|job| job.state == JobState::Queued);
        for job in waiting {
            if let Some(notice) = self.waiting_notice(job) {
                job.phase = notice.into();
            }
        }
        if !self.moving.is_empty() {
            for job in Arc::make_mut(&mut value.jobs) {
                if self.moving.contains_key(&job.id) {
                    job.phase =
                        crate::i18n::ui("Klasörü değiştiriliyor", "Changing its folder").into();
                }
            }
        }
        let mut warnings = Vec::new();
        if let Some(warning) = &self.persistence_error {
            warnings.push(warning.clone());
        }
        if let Some(warning) = &self.warning {
            warnings.push(warning.clone());
        }
        if self.network_limit_pending {
            let limit = self.settings.per_host_limit;
            warnings.push(crate::i18n::ui_format!("Sunucu başına {limit} bağlantı sınırı yeni bağlantılara uygulanıyor; açık aktarım soketleri kapanana kadar tam olarak yürürlükte değil", "The limit of {limit} connections per server applies to new connections; it is not fully in effect until open transfer sockets close", limit = limit));
        }
        value.warning = (!warnings.is_empty()).then(|| warnings.join("\n"));
        match self.snapshot.write() {
            Ok(mut snapshot) => *snapshot = value,
            Err(poisoned) => *poisoned.into_inner() = value,
        }
    }

    fn begin_shutdown(&mut self) {
        self.stopping = true;
        for active in self.source_refresh_workers.values() {
            active.control.cancel();
        }
        for running in self.synchronization_running.values() {
            running.control.cancel();
        }
        for control in self.moving.values() {
            control.cancel();
        }
        let now = Utc::now().timestamp();
        let mut changed = Vec::new();
        for (id, active) in &mut self.active {
            if keepable_recording(active)
                && self
                    .jobs
                    .get(id)
                    .is_some_and(|job| ends_with_the_app(&job.request, job.state))
            {
                active.control.finish_recording();
            } else {
                active.control.cancel();
            }
            if matches!(
                active.desired,
                DesiredStop::Pause | DesiredStop::Remove { .. }
            ) {
                continue;
            }
            active.desired = DesiredStop::Shutdown;
            if let Some(job) = self.jobs.get_mut(id) {
                job.state = JobState::Queued;
                job.speed = 0;
                job.eta = None;
                job.phase = crate::i18n::ui(
                    "Uygulama yeniden açılınca devam edecek",
                    "Will continue when the app is reopened",
                )
                .into();
                job.updated_at = now;
                changed.push(job.clone());
            }
        }
        if !changed.is_empty() {
            if let Err(error) = self.store.save_jobs(&changed) {
                self.persistence_error = Some(queue_save_stopped(&error));
            }
            self.publish();
        }
    }

    fn finish_shutdown(&mut self) {
        let active = std::mem::take(&mut self.active);
        for (_, job) in active {
            job.control.cancel();
            let _ = job.handle.join();
        }
        let refreshes = std::mem::take(&mut self.source_refresh_workers);
        for (_, mut refresh) in refreshes {
            refresh.control.cancel();
            let _ = refresh.handle.join();
            if let Some(reply) = refresh.reply.take() {
                respond(
                    reply,
                    Err(anyhow!(
                        "{}",
                        crate::i18n::ui("İndirme motoru kapalı", "The download engine is closed")
                    )),
                );
            }
        }
        if let Err(error) = self.store.flush() {
            self.persistence_error = Some(error.to_string());
            self.publish();
        }
    }
}

/// The checks of a request before a job is made of it. The address gets the form the job keeps, and
/// a request without a queue goes to the default one.
fn check_request(settings: &Settings, request: &mut AddRequest) -> Result<Url> {
    crate::validation::validate_url(&request.url, false)?;
    let url = transfer::validate_source_url(&request.url)?;
    request.url = url.to_string();
    request.publish_as = None;
    validate_request_headers(request)?;
    crate::validation::validate_headers(&request.headers)?;
    if request
        .connections
        .is_some_and(|v| v == 0 || v > crate::validation::MAX_CONNECTIONS)
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Bağlantı sayısı 1–16 olmalıdır",
                "Connection count must be between 1 and 16"
            )
        )
    }
    media::validate_options(request)?;
    if request.queue_id.is_none() {
        request.queue_id = Some(DEFAULT_QUEUE_ID.into());
    }
    crate::validation::validate_new_job(settings, request)?;
    if request
        .request_id
        .as_ref()
        .is_some_and(|key| key.is_empty() || key.len() > 128)
    {
        bail!(
            "{}",
            crate::i18n::ui("Geçersiz istek kimliği", "Invalid request id")
        );
    }
    if let Some(checksum) = request.checksum.as_deref() {
        checksum_hex(checksum)?;
    }
    if request
        .directory
        .as_deref()
        .is_some_and(|directory| !is_safe_folder(directory))
    {
        bail!("{}", unsafe_folder_text());
    }
    Ok(url)
}

/// Downloads the file of `job` and publishes it. `settings` are read when the file is finished.
fn run_job(
    paths: &AppPaths,
    job: &Job,
    settings: &dyn Fn() -> Settings,
    control: &TransferControl,
    network: &NetworkGovernor,
    allocation: ConnectionAllocation,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<TransferResult> {
    let output = job.path.as_path();
    // The output lock names the folder by its canonical path, so a destination the user
    // deleted or renamed since the job was queued must be recreated first.
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent).with_context(|| {
            crate::i18n::ui_format!(
                "Hedef klasör oluşturulamadı: {0}",
                "The destination folder could not be created: {0}",
                parent.display()
            )
        })?;
    }
    let _original_lock = crate::output::OutputLock::acquire(output)?;
    if let Some(done) = crate::recovery::recovered(paths, &job.id)? {
        return Ok(done);
    }
    let scratch = if job.work_dir.is_some() {
        let scratch = crate::recovery::prepare_work(job)?;
        if let Some(done) = crate::recovery::finished_result(job)? {
            let settings = settings();
            find_missing_kind(job, &done.path, &settings, control, network)?;
            return publish_result(paths, job, done, &settings, control);
        }
        scratch
    } else {
        output.to_owned()
    };
    if scratch != output {
        transfer::migrate_legacy_parts(output, &scratch)?;
    }
    let output = scratch.as_path();
    let _output_lock = crate::output::OutputLock::acquire(output)?;
    let mut request = job.request.clone();
    let (use_media, prepared) = match request.kind {
        DownloadKind::Video | DownloadKind::Audio => (true, None),
        DownloadKind::File => (transfer::request_requires_media_pipeline(&request), None),
        // Only the media tools record, and the address need not answer any more.
        DownloadKind::Auto if control.finish_requested() => (true, None),
        DownloadKind::Auto if transfer::holds_whole_file(&request, output) => (false, None),
        DownloadKind::Auto => transfer::prepare_auto(&request, control, network)?,
    };
    if request.kind == DownloadKind::Auto
        && ((!use_media && !allocation.usage_modes.file)
            || (use_media && !allocation.usage_modes.video))
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Otomatik kaynak, kullanım amacı ayarlarında izin verilmeyen bir indirme türü olarak çözümlendi",
                "The automatic source resolved to a download type that is not allowed by your usage purpose settings"
            )
        );
    }
    if request.kind == DownloadKind::Auto {
        record_found_kind(job, use_media)?;
    }
    let retained = |output: &Path| {
        if use_media {
            media::retained_bytes(output)
        } else {
            transfer::retained_bytes(output)
        }
    };
    let retained_before = retained(output);
    let result = if use_media {
        request.connections = Some(allocation.media_fragments);
        media::download(paths, &request, output, control, network, progress, &job.id)
    } else {
        request.connections = Some(allocation.direct);
        transfer::download(
            &request,
            output,
            control,
            network,
            allocation.direct,
            prepared,
            progress,
        )
    };
    if result.is_err() {
        if let (Some(before), Some(after)) = (retained_before, retained(output)) {
            control.set_retained(before, after);
        }
    }
    let result = result?;
    if job.work_dir.is_some() {
        publish_result(paths, job, result, &settings(), control)
    } else {
        Ok(result)
    }
}

/// Whether closing the app may end what a job of `request` in `state` records. Until its first
/// report a run may still be analysing its source, and a playlist would be complete without the
/// items still to come.
fn ends_with_the_app(request: &AddRequest, state: JobState) -> bool {
    !request.playlist || state != JobState::Connecting
}

/// Whether `active` records a live stream that can be ended now and kept.
fn keepable_recording(active: &ActiveJob) -> bool {
    active.control.is_live() && matches!(active.desired, DesiredStop::None)
}

fn job_queue_id(job: &Job) -> &str {
    job.request
        .queue_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .unwrap_or(DEFAULT_QUEUE_ID)
}

fn queue_completed_successfully(jobs: &BTreeMap<String, Job>, queue_id: &str) -> bool {
    let mut found = false;
    for job in jobs.values().filter(|job| job_queue_id(job) == queue_id) {
        found = true;
        if job.state != JobState::Completed {
            return false;
        }
    }
    found
}

fn uses_media_refresh(request: &AddRequest) -> bool {
    let source_path = Url::parse(&request.url)
        .ok()
        .map(|url| url.path().to_ascii_lowercase())
        .unwrap_or_default();
    matches!(request.kind, DownloadKind::Video | DownloadKind::Audio)
        || transfer::request_requires_media_pipeline(request)
        || source_path.ends_with(".m3u8")
        || source_path.ends_with(".mpd")
}

/// Whether a failed job should wait for a renewed source instead of failing. The decision
/// uses the typed failure (HTTP status, kept partial data) and the external tools' own
/// English diagnostics, never the localized sentence, so it is the same in every
/// interface language.
fn source_refresh_needed(request: &AddRequest, error: &anyhow::Error) -> bool {
    let has_refresh_page = request
        .source_identity
        .as_ref()
        .map(|identity| identity.page_url.as_str())
        .or(request.page_url.as_deref())
        .and_then(normalized_page_identity)
        .is_some();
    if !has_refresh_page {
        return false;
    }
    if transfer::preserves_partial(error)
        || transfer::http_status(error).is_some_and(|status| matches!(status, 401 | 403 | 410))
    {
        return true;
    }
    let message = format!("{error:#}").to_ascii_lowercase();
    [
        "http error 401",
        "http error: 401",
        "http error 403",
        "http error: 403",
        "http error 410",
        "http error: 410",
        "forbidden",
        "unauthorized",
        "signature expired",
        "signature has expired",
        "url expired",
        "token expired",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

fn make_snapshot(
    jobs: &BTreeMap<String, Job>,
    settings: &Settings,
    completion_countdown: Option<CompletionCountdown>,
    completion_events: &[CompletionEvent],
) -> EngineSnapshot {
    let mut jobs = jobs.values().cloned().collect::<Vec<_>>();
    // Queue order: explicit priority first (higher first), then creation order.
    jobs.sort_by(|left, right| left.order_key().cmp(&right.order_key()));
    EngineSnapshot {
        revision: 0,
        warning: None,
        jobs: Arc::new(jobs),
        settings: settings.clone(),
        completion_countdown,
        completion_events: completion_events.to_vec(),
        shutdown_when_done: false,
        hold: Hold::default(),
    }
}

fn respond<T>(reply: Reply<T>, result: Result<T>) {
    let _ = reply.send(result.map_err(|error| format!("{error:#}")));
}

/// Repairs exactly the fields that fail validation, leaving every valid choice (a working
/// schedule included) as the user set it.
fn repair_settings(settings: &mut Settings, paths: &AppPaths) {
    let defaults = Settings::default();
    settings.max_active = settings.max_active.clamp(1, 16);
    settings.connections = settings.connections.clamp(1, 16);
    settings.media_fragment_connections = settings.media_fragment_connections.clamp(1, 16);
    settings.per_host_limit = settings.per_host_limit.clamp(1, 16);
    settings.retry_limit = settings.retry_limit.min(20);
    settings.speed_limit_kib = settings.speed_limit_kib.min(u64::MAX / 1024);
    if settings.download_dir.as_os_str().is_empty() {
        settings.download_dir = paths.download_dir.clone();
    } else if !settings.download_dir.is_absolute() {
        settings.download_dir = paths.base_dir.join(&settings.download_dir);
    }
    if !matches!(settings.last_video_container.as_str(), "mp4" | "mkv") {
        settings.last_video_container = defaults.last_video_container.clone();
    }
    if settings
        .last_video_height
        .is_some_and(|height| height == 0 || height > 16384)
    {
        settings.last_video_height = None;
    }
    if crate::logging::Level::parse(&settings.logging_level).is_none() {
        settings.logging_level = defaults.logging_level.clone();
    }
    let valid_time = |value: &str| chrono::NaiveTime::parse_from_str(value, "%H:%M").is_ok();
    if !valid_time(&settings.schedule_start) || !valid_time(&settings.schedule_end) {
        settings.schedule_enabled = false;
        settings.schedule_start = defaults.schedule_start.clone();
        settings.schedule_end = defaults.schedule_end.clone();
    }
    if settings.usage_modes.validate().is_err() {
        settings.usage_modes = defaults.usage_modes;
    }
    // The first login of a server wins, as it does when a URL looks one up.
    let mut login_hosts = BTreeSet::new();
    settings.site_logins.retain(|login| {
        crate::network::canonical_host_name(&login.host).is_none_or(|host| login_hosts.insert(host))
    });
}

fn validate_settings(settings: &Settings) -> Result<()> {
    crate::validation::validate_settings(settings)
}

fn daily_schedule_open_at<Tz: TimeZone>(settings: &Settings, now: &DateTime<Tz>) -> bool {
    schedule_open_at(settings, now.hour() * 60 + now.minute())
}

fn schedule_open_at(settings: &Settings, current: u32) -> bool {
    if !settings.schedule_enabled {
        return true;
    }
    let (Some(start), Some(end)) = (
        parse_minute(&settings.schedule_start),
        parse_minute(&settings.schedule_end),
    ) else {
        return false;
    };
    window_contains(start, end, current)
}

/// Daily window membership in minutes: start inclusive, end exclusive, `start > end`
/// crosses midnight and equal endpoints mean the whole day.
fn window_contains(start: u32, end: u32, current: u32) -> bool {
    if start == end {
        return true;
    }
    if start < end {
        current >= start && current < end
    } else {
        current >= start || current < end
    }
}

fn requested_connection_count(requested: Option<u8>, default: u8, retry_cap: Option<u8>) -> u8 {
    requested
        .unwrap_or(default)
        .clamp(1, crate::validation::MAX_CONNECTIONS)
        .min(
            retry_cap
                .unwrap_or(crate::validation::MAX_CONNECTIONS)
                .max(1),
        )
}

fn parse_minute(value: &str) -> Option<u32> {
    let (hour, minute) = value.trim().split_once(':')?;
    let hour: u32 = hour.parse().ok()?;
    let minute: u32 = minute.parse().ok()?;
    (hour < 24 && minute < 60).then_some(hour * 60 + minute)
}

fn validate_request_headers(request: &AddRequest) -> Result<()> {
    for (name, value) in &request.headers {
        if name.trim().is_empty()
            || name.contains(['\r', '\n', ':'])
            || value.contains(['\r', '\n'])
        {
            bail!(
                "{}",
                crate::i18n::ui("Geçersiz HTTP başlığı", "Invalid HTTP header")
            );
        }
    }
    for value in [request.referer.as_deref(), request.page_url.as_deref()]
        .into_iter()
        .flatten()
    {
        let parsed = Url::parse(value).context(crate::i18n::ui(
            "Sayfa adresi geçersiz",
            "The page address is invalid",
        ))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Sayfa adresi HTTP veya HTTPS olmalıdır",
                    "The page URL must be HTTP or HTTPS"
                )
            );
        }
    }
    Ok(())
}

fn checksum_hex(value: &str) -> Result<&str> {
    let value = value
        .trim()
        .strip_prefix("sha256:")
        .unwrap_or(value.trim())
        .trim();
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!(
            "{}",
            crate::i18n::ui(
                "SHA-256 sağlama toplamı 64 onaltılık karakter olmalıdır",
                "The SHA-256 checksum must be 64 hexadecimal characters"
            )
        );
    }
    Ok(value)
}

/// Moves `source` to `destination` on the same volume. Without `replace` the move fails while
/// `destination` exists, where `fs::rename` would replace it.
fn move_file(source: &Path, destination: &Path, replace: bool) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let flags = if replace {
        MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
    } else {
        MOVEFILE_WRITE_THROUGH
    };
    let source = crate::winpath::wide_long(source);
    let destination = crate::winpath::wide_long(destination);
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Unicode format characters (category Cf) that draw nothing or reorder what is drawn, so a name
/// that holds one reads differently from what it is: the bidirectional controls make a name
/// that ends in `.exe` read as one that ends in `.txt`. Not listed: the zero width (non-)joiners
/// U+200C and U+200D, which the spelling of Persian, the Indic scripts and emoji sequences
/// needs; the prepended concatenation marks (the Arabic number sign and the like), which are
/// drawn before the digits they belong to; and the tag characters that spell a flag emoji, which
/// `safe_filename` keeps after U+1F3F4 although this list holds them.
const FORMAT_CONTROLS: &[(char, char)] = &[
    ('\u{00AD}', '\u{00AD}'),
    ('\u{061C}', '\u{061C}'),
    ('\u{180E}', '\u{180E}'),
    ('\u{200B}', '\u{200B}'),
    ('\u{200E}', '\u{200F}'),
    ('\u{202A}', '\u{202E}'),
    ('\u{2060}', '\u{2064}'),
    ('\u{2066}', '\u{206F}'),
    ('\u{FEFF}', '\u{FEFF}'),
    ('\u{FFF9}', '\u{FFFB}'),
    ('\u{13430}', '\u{1343F}'),
    ('\u{1BCA0}', '\u{1BCA3}'),
    ('\u{1D173}', '\u{1D17A}'),
    ('\u{E0001}', '\u{E0001}'),
    ('\u{E0020}', '\u{E007F}'),
];

/// U+1F3F4 followed by tag characters up to the cancel tag is the flag of a region (England,
/// Scotland, Wales).
const FLAG_EMOJI_BASE: char = '\u{1F3F4}';
const CANCEL_TAG: char = '\u{E007F}';

fn is_tag_character(character: char) -> bool {
    ('\u{E0020}'..=CANCEL_TAG).contains(&character)
}

fn is_name_control(character: char) -> bool {
    character.is_control()
        || FORMAT_CONTROLS
            .iter()
            .any(|&(first, last)| (first..=last).contains(&character))
}

/// The longest file name the app gives a download, in the UTF-16 units Windows counts. Windows
/// allows 255, and the app adds to a name: a number (` (9999)`), a container's extension and the
/// endings of its work files (`.ssdownload.part.015`).
const MAX_NAME_UNITS: usize = 180;

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// The start of `value` that takes at most `units` UTF-16 units, cut between two characters.
fn cut_to_units(value: &str, units: usize) -> &str {
    let mut used = 0;
    let end = value.char_indices().find(|(_, character)| {
        used += character.len_utf16();
        used > units
    });
    end.map_or(value, |(end, _)| &value[..end])
}

/// The file name of a title. A `/` or `\` in a title is text, so it becomes `_` like the other
/// characters a name cannot hold, where `safe_filename` takes the part after the last one for a
/// name that may carry a path.
pub(crate) fn safe_title_filename(title: &str, id: &str) -> String {
    safe_filename(&title.replace(['/', '\\'], "_"), id)
}

pub(crate) fn safe_filename(suggested: &str, id: &str) -> String {
    let leaf = suggested.rsplit(['/', '\\']).next().unwrap_or("");
    let mut in_flag = false;
    let mut value = leaf
        .chars()
        .map(|character| {
            let flag_tag = in_flag && is_tag_character(character);
            in_flag = character == FLAG_EMOJI_BASE || (flag_tag && character != CANCEL_TAG);
            if (is_name_control(character) && !flag_tag)
                || matches!(
                    character,
                    '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
                )
            {
                '_'
            } else {
                character
            }
        })
        .collect::<String>();
    value = value.trim_matches([' ', '.']).to_owned();
    if utf16_len(&value) > MAX_NAME_UNITS {
        // Shorten the stem, never the extension: a clipped `.mp4` would leave a file
        // Windows cannot open by type. An implausibly long "extension" is ordinary text.
        let (stem, extension) = match value.rsplit_once('.') {
            Some((stem, extension))
                if !stem.is_empty()
                    && (1..=16).contains(&extension.chars().count())
                    && extension.chars().all(char::is_alphanumeric) =>
            {
                (stem.to_owned(), Some(extension.to_owned()))
            }
            _ => (value.clone(), None),
        };
        let left = MAX_NAME_UNITS - extension.as_ref().map_or(0, |ext| utf16_len(ext) + 1);
        let stem = cut_to_units(&stem, left).trim_end_matches([' ', '.']);
        value = match extension {
            Some(extension) => format!("{stem}.{extension}"),
            None => stem.to_owned(),
        };
    }
    let base = value
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_uppercase();
    let reserved = matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ((base.starts_with("COM") || base.starts_with("LPT"))
        && base.chars().count() == 4
        && base
            .chars()
            .nth(3)
            .is_some_and(|digit| digit.is_ascii_digit() || matches!(digit, '¹' | '²' | '³')));
    if value.is_empty() || value == "." || value == ".." {
        format!("download-{}", &id[..id.len().min(8)])
    } else if reserved {
        format!("_{value}")
    } else {
        value
    }
}

fn validate_browser_request_id(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 256
        || value
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        bail!(
            "{}",
            crate::i18n::ui(
                "Tarayıcı ağ istek kimliği geçersiz",
                "Invalid browser network request id"
            )
        );
    }
    Ok(())
}

fn job_host(value: &str) -> String {
    Url::parse(value)
        .ok()
        .and_then(|url| crate::network::canonical_host(&url).ok())
        .unwrap_or_default()
}

fn source_refresh_required() -> anyhow::Error {
    anyhow!(
        "{}",
        crate::i18n::ui(
            "Bu iş devam etmeden önce kaynak adresi yenilenmeli.",
            "The source URL must be refreshed before this job can continue."
        )
    )
}

/// The phase of a job whose finished file was found through its journal.
fn recovered_phase() -> &'static str {
    crate::i18n::ui("Tamamlandı (kurtarıldı)", "Completed (recovered)")
}

/// The persistence failure that stops downloads, in the interface language.
fn queue_save_stopped(error: &impl std::fmt::Display) -> String {
    crate::i18n::ui_format!(
        "Kuyruk kaydedilemedi: {error}. İndirmeler durduruldu.",
        "The queue could not be saved: {error}. Downloads were stopped.",
        error = error
    )
}

fn safe_error(request: &AddRequest, message: &str) -> String {
    let mut value = message.replace(
        &request.url,
        crate::i18n::ui("[kaynak adresi]", "[source address]"),
    );
    for secret in request
        .headers
        .values()
        .chain(request.session_cookies.iter().map(|cookie| &cookie.value))
    {
        if !secret.is_empty() {
            value = value.replace(secret, crate::i18n::ui("[gizli]", "[hidden]"));
        }
    }
    if let Some(value_to_hide) = request.referer.as_deref() {
        value = value.replace(
            value_to_hide,
            crate::i18n::ui("[yönlendiren]", "[referrer]"),
        );
    }
    // The head carries the yt-dlp argument list (which selection was requested) and the tail the
    // traceback, so both get room: an earlier 300/650 split dropped exactly the part that says
    // why a download could not be satisfied.
    if value.chars().nth(3400).is_some() {
        let head_end = value
            .char_indices()
            .nth(1800)
            .map_or(value.len(), |(index, _)| index);
        let tail_start = value
            .char_indices()
            .rev()
            .nth(1199)
            .map_or(0, |(index, _)| index);
        value = format!(
            "{}\n[... {} ...]\n{}",
            &value[..head_end],
            crate::i18n::ui("hata ayrıntısı kısaltıldı", "error detail truncated"),
            &value[tail_start..]
        );
    }
    value
}

/// Least free space a job with an unknown size needs to start.
const MIN_FREE_SPACE: u64 = 256 * 1024 * 1024;

/// How long the exit waits for running live recordings to end with a file. Windows ends an app
/// that takes about five seconds to close when the session ends.
const LIVE_FINISH_BUDGET: Duration = Duration::from_secs(4);

/// Free bytes on the volume holding `path` (its folder), when Windows can tell.
fn free_space(path: &Path) -> Option<u64> {
    let folder = path.parent()?;
    let wide = crate::winpath::wide_long(folder);
    let mut available = 0u64;
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(available)
}

/// The disk space that the unfinished file of a job occupies.
fn occupied_space(job: &Job) -> u64 {
    match (&job.work_dir, job.path.file_name()) {
        (Some(work), Some(name)) => transfer::allocated_part(&work.join(name)),
        _ => transfer::allocated_part(&job.path),
    }
}

/// The disk space a job still needs, as far as its size is known. What its unfinished file
/// occupies is not needed again: a volume without sparse files gives it all of its size at once.
fn needed_space(job: &Job, occupied: u64) -> u64 {
    job.total.map_or(0, |total| {
        total.saturating_sub(job.downloaded.max(occupied))
    })
}

/// The disk space that has to be free for a job to start: what it still needs, but at least
/// `MIN_FREE_SPACE`, and nothing once its unfinished file has all of its size.
fn needed_to_start(job: &Job) -> u64 {
    let occupied = occupied_space(job);
    match needed_space(job, occupied) {
        0 if occupied > 0 && job.total.is_some() => 0,
        needed => needed.max(MIN_FREE_SPACE),
    }
}

/// The disk space that the `running` jobs still need on the volume that holds `path`.
fn reserved_by_running_jobs<'a>(running: impl Iterator<Item = &'a Job>, path: &Path) -> u64 {
    let Some(volume) = volume_of(path) else {
        return 0;
    };
    running
        .map(|job| (job, needed_space(job, occupied_space(job))))
        .filter(|(job, needed)| *needed > 0 && volume_of(&job.path).as_ref() == Some(&volume))
        .map(|(_, needed)| needed)
        .fold(0, u64::saturating_add)
}

/// The mount point of the volume holding `path` (its folder, which need not exist yet), when
/// Windows can tell.
fn volume_of(path: &Path) -> Option<String> {
    let folder = crate::winpath::wide_long(path.parent()?);
    let mut mount = vec![0u16; folder.len() + 1];
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW(
            folder.as_ptr(),
            mount.as_mut_ptr(),
            mount.len() as u32,
        )
    };
    let length = mount.iter().position(|unit| *unit == 0)?;
    // The answer has the prefix of the question, which `wide_long` gives no drive root.
    (ok != 0).then(|| {
        crate::winpath::without_prefix(&String::from_utf16_lossy(&mount[..length])).to_lowercase()
    })
}

/// Divides the global limit among jobs with these own limits, all in bytes per second (0 = no
/// limit). Each job gets an equal share; one whose own limit is lower keeps that, and the others
/// divide what it leaves. Jobs with the same share get the very same number.
fn split_speed_limit(global: u64, own: &[Option<u64>]) -> Vec<u64> {
    let mut limits = own.iter().map(|own| own.unwrap_or(0)).collect::<Vec<_>>();
    if global == 0 {
        return limits;
    }
    let mut order = (0..own.len()).collect::<Vec<_>>();
    order.sort_by_key(|index| own[*index].unwrap_or(u64::MAX));
    let mut left = global;
    for (position, index) in order.iter().enumerate() {
        let share = (left / (order.len() - position) as u64).max(1);
        match own[*index].filter(|own| *own < share) {
            Some(own) => left -= own,
            None => {
                for index in &order[position..] {
                    limits[*index] = share;
                }
                break;
            }
        }
    }
    limits
}

/// Whether a job waits for an automatic retry that is still to come.
fn retry_is_ahead(retry_at: &HashMap<String, Instant>, now: Instant) -> bool {
    retry_at.values().any(|at| *at > now)
}

#[cfg(test)]
mod tests;

#[derive(Debug)]
struct TransferFailure {
    /// What the job shows as its error.
    message: String,
    /// What the job log records: the whole error, with the system's own wording of a refused
    /// secure connection, which is in the language of Windows.
    logged: String,
    retryable: bool,
    retry_after: Option<Duration>,
    source_refresh: bool,
    /// The attempt ended above the most the job had retained before; the engine judges it when
    /// the attempt ends.
    progressed: bool,
    /// The attempt left nothing on disk for a later one to continue from; the engine measures
    /// it when the attempt ends.
    kept_nothing: bool,
    /// The server answered 429 or 503.
    throttled: bool,
    /// The connection failed before a server answered.
    unanswered: bool,
    /// The attempt was unanswered because the computer has no connection to the server; the
    /// engine judges it when the attempt ends.
    offline: bool,
}

/// The warning after the sender of a browser transfer exited while it held `permits` (at least
/// one) network permits.
fn orphaned_permits_text(permits: usize) -> String {
    if permits == 1 {
        crate::i18n::ui(
            "Tarayıcı aktarım göndericisi kapandı; Chrome isteği doğrulanana kadar 1 ağ izni güvenli olarak tutuluyor",
            "The browser transfer sender exited; 1 network permit is kept safely until the Chrome request is confirmed",
        )
        .to_owned()
    } else {
        crate::i18n::ui_format!("Tarayıcı aktarım göndericisi kapandı; Chrome isteği doğrulanana kadar {newly_orphaned} ağ izni güvenli olarak tutuluyor", "The browser transfer sender exited; {newly_orphaned} network permits are kept safely until the Chrome request is confirmed", newly_orphaned = permits)
    }
}

fn transfer_failure(request: &AddRequest, error: anyhow::Error) -> TransferFailure {
    let tls = transfer::tls_failure(&error);
    let error = match transfer::network_code(&error) {
        Some(code) => crate::error_codes::with_code(error, code),
        None => error,
    };
    let detail = format!("{error:#}");
    let shown = tls.map_or_else(|| detail.clone(), transfer::TlsFailure::shown);
    let status =
        transfer::http_status(&error).or_else(|| http_status_in_text(&detail.to_lowercase()));
    let retryable = retryable_error(&error);
    TransferFailure {
        retryable,
        retry_after: transfer::retry_after(&error),
        source_refresh: source_refresh_needed(request, &error),
        message: safe_error(request, &shown),
        logged: safe_error(request, &detail),
        progressed: false,
        kept_nothing: false,
        throttled: status.is_some_and(|status| matches!(status, 429 | 503)),
        unanswered: retryable
            && status.is_none()
            && !error
                .chain()
                .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
                .any(is_lock_violation),
        offline: false,
    }
}

/// What a failed attempt reports to the engine: the transfer's own flags join the error.
fn attempt_failure(
    request: &AddRequest,
    error: anyhow::Error,
    control: &TransferControl,
) -> TransferFailure {
    let mut failure = transfer_failure(request, error);
    // A job that recorded a live stream and still holds something.
    if control.is_live() && matches!(control.retained(), Some((_, kept)) if kept > 0) {
        failure.message = format!(
            "{} {}",
            failure.message,
            crate::i18n::ui(
                "Kaydedilenler duruyor: “Canlı kaydı bitir ve kaydet” onları kaynağa sormadan kaydeder.",
                "What was recorded is kept: “Finish live recording and keep it” saves it without asking the source.",
            )
        );
    }
    TransferFailure {
        throttled: failure.throttled || control.throttled(),
        ..failure
    }
}

/// Whether an attempt that just ended kept more bytes than this job has retained before. A
/// restart from the beginning, a live recording and an amount that could not be measured never
/// count. `high` remembers the most the job has retained.
fn attempt_progressed(
    high: &mut HashMap<String, u64>,
    id: &str,
    control: &TransferControl,
) -> bool {
    let Some((before, after)) = control.retained() else {
        return false;
    };
    let floor = high.get(id).copied().unwrap_or(0).max(before);
    high.insert(id.into(), floor.max(after));
    after > floor && !control.restarted() && !control.is_live()
}

/// The connection cap for a job's next attempt after `attempted` connections ended
/// retryably. An attempt that kept new bytes and met no 429 or 503 gives one step of the
/// current cap back (doubling, up to the configured count, which is no cap); any other halves it.
fn retry_connection_cap_after(
    current: Option<u8>,
    attempted: u8,
    configured: u8,
    progressed: bool,
    throttled: bool,
) -> Option<u8> {
    if progressed && !throttled {
        let restored = current?.saturating_mul(2);
        return (restored < configured).then_some(restored);
    }
    let reduced = (attempted / 2).max(1);
    Some(current.map_or(reduced, |cap| cap.min(reduced)))
}

fn retryable_status(status: u32) -> bool {
    matches!(status, 408 | 429) || transfer::is_transient_server_error(status)
}

/// The first status written as "HTTP Error 522" (yt-dlp) or "HTTP 522" in an error message
/// that has already been lowercased.
fn http_status_in_text(message: &str) -> Option<u32> {
    message.match_indices("http ").find_map(|(index, needle)| {
        let rest = &message[index + needle.len()..];
        let rest = rest.strip_prefix("error ").unwrap_or(rest);
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        rest[..digits].parse().ok().filter(|_| digits == 3)
    })
}

/// The curl errors that a connection or the server's way of answering can cause again later:
/// a refused or unresolvable connection, a transfer cut short, a timeout, an empty reply, a
/// failed send or receive, an HTTP/2 error and a failed proxy handshake.
fn retryable_curl_code(code: i32) -> bool {
    matches!(code, 5 | 6 | 7 | 16 | 18 | 28 | 52 | 55 | 56 | 92 | 97)
}

/// The codes of the curl errors a tool prints in its message (`curl: (52) Empty reply from
/// server`), in a message that has already been lowercased.
fn curl_codes_in_text(message: &str) -> impl Iterator<Item = i32> + '_ {
    message
        .match_indices("curl: (")
        .filter_map(|(index, needle)| {
            let rest = &message[index + needle.len()..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            rest[digits..]
                .starts_with(')')
                .then(|| rest[..digits].parse().ok())
                .flatten()
        })
}

/// ERROR_SHARING_VIOLATION / ERROR_LOCK_VIOLATION: a virus scanner or indexer holds the file for a
/// moment, the same retry later succeeds.
fn is_lock_violation(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(32 | 33))
}

pub(crate) fn retryable_error(error: &anyhow::Error) -> bool {
    if transfer::http_status(error).is_some_and(retryable_status) {
        return true;
    }
    for cause in error.chain() {
        if let Some(error) = cause.downcast_ref::<std::io::Error>() {
            if is_lock_violation(error) {
                return true;
            }
            if matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::ConnectionRefused
            ) {
                return true;
            }
        }
        if let Some(error) = cause.downcast_ref::<curl::Error>() {
            return retryable_curl_code(error.code());
        }
    }
    let message = format!("{error:#}").to_lowercase();
    // yt-dlp fragment and webpage failures surface as "HTTP Error <code>" after exhausting
    // its own retries; they get the same job-level retry as a typed status.
    http_status_in_text(&message).is_some_and(retryable_status)
        || curl_codes_in_text(&message).any(retryable_curl_code)
        || [
            // Local proxy saturation and tunnel failures surface verbatim from
            // the child's urllib stack; they are transient by construction.
            "tunnel connection failed",
            "unable to connect to proxy",
            "503 service unavailable",
            "timed out",
            "temporary failure",
            "connection reset",
            // A refused, reset or aborted connection as the tool's Python words it on Windows
            // (WinError 10061, 10054, 10053) and on Linux (`[Errno 111] Connection refused`,
            // `[Errno 103] Software caused connection abort`); curl's are 7 and 56.
            "connection refused",
            "actively refused",
            "forcibly closed",
            "connection was aborted",
            "software caused connection abort",
            // A failed name lookup as Python's sockets word it, per platform; `Temporary failure
            // in name resolution` is matched above.
            "getaddrinfo failed",
            "name or service not known",
            // No route to the server (WSAENETUNREACH, WSAEHOSTUNREACH), as the tool's Python words
            // it on Windows, in the language of Windows after the number, and on Linux.
            "winerror 10051",
            "winerror 10065",
            "network is unreachable",
            "no route to host",
            "nodename nor servname provided",
            // Python's wording of an empty reply, as curl's is `curl: (52)`.
            "remote end closed connection without response",
        ]
        .iter()
        .any(|needle| message.contains(needle))
}
