use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex,
    },
};

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DownloadKind {
    #[default]
    Auto,
    File,
    Video,
    Audio,
}

/// Checked by the browser extension: changing it blocks the release until both sides accept the
/// previous value as well (CONTRIBUTING.md, "App and extension compatibility").
pub const CAPABILITY_VERSION: u32 = 3;
pub const ONBOARDING_VERSION: u32 = 1;
/// Generation of the default settings values a stored profile has been brought to.
const DEFAULTS_VERSION: u32 = 1;
pub const DEFAULT_QUEUE_ID: &str = "default";
/// The file types the extension hands over unless the user lists others. The extension has the
/// same list for an app that sends none (`TAKEOVER_EXTENSIONS` in `background.js`).
pub const TAKEOVER_EXTENSIONS: &[&str] = &[
    "7z", "aac", "apk", "avi", "bin", "bz2", "cab", "deb", "dmg", "doc", "docx", "epub", "exe",
    "flac", "gz", "img", "iso", "jar", "m4a", "mkv", "mov", "mp3", "mp4", "msi", "msix", "ogg",
    "pdf", "pkg", "ppt", "pptx", "rar", "rpm", "tar", "tgz", "torrent", "wav", "webm", "xls",
    "xlsx", "xz", "zip", "zst",
];

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UsageModes {
    pub video: bool,
    pub file: bool,
    pub audio: bool,
}
impl Default for UsageModes {
    fn default() -> Self {
        Self {
            video: true,
            file: true,
            audio: true,
        }
    }
}
impl UsageModes {
    pub fn validate(self) -> std::result::Result<(), &'static str> {
        if self.video || self.file || self.audio {
            Ok(())
        } else {
            Err(crate::i18n::ui(
                "En az bir kullanım amacı seçin.",
                "Select at least one usage purpose.",
            ))
        }
    }

    /// Checks public, newly-created work only. Video's internal audio and existing
    /// accepted jobs intentionally do not pass through this gate.
    pub fn allows(self, kind: DownloadKind) -> bool {
        match kind {
            DownloadKind::Auto => self.video || self.file,
            DownloadKind::File => self.file,
            DownloadKind::Video => self.video,
            DownloadKind::Audio => self.audio,
        }
    }

    pub fn allows_inspection(self) -> bool {
        self.video || self.audio
    }
}

/// Desktop surface depth, chosen on the first run and switchable from Settings.
/// `Simple` keeps the download flow only; `Advanced` shows the full window and
/// menu set. Stored as a tolerant string so an unreadable value can never
/// quarantine the whole settings record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiMode {
    Simple,
    Advanced,
}

impl UiMode {
    /// Anything that is not exactly `simple` reads as `advanced`, matching the
    /// pre-existing surface a stored profile already shows.
    pub fn parse(value: &str) -> Self {
        if value.trim().eq_ignore_ascii_case("simple") {
            Self::Simple
        } else {
            Self::Advanced
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::Advanced => "advanced",
        }
    }

    pub fn is_simple(self) -> bool {
        self == Self::Simple
    }
}

/// Whether the desktop windows are light, dark, or follow the light or dark mode Windows sets
/// for apps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    Light,
    Dark,
    System,
}

impl ColorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
            Self::System => "system",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ScopedCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub host_only: bool,
    pub expires: Option<f64>,
    pub store_id: Option<String>,
    pub partition_key: Option<String>,
    /// The partition is that of a frame with a cross-site ancestor below the site in
    /// `partition_key`, another one than the site's own.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub partition_cross_site: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SourceIdentity {
    pub video_id: String,
    pub frame_id: i64,
    pub document_id: Option<String>,
    pub page_url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AudioSelection {
    pub id: String,
    pub language: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SubtitleSelection {
    pub language: String,
    pub automatic: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ExternalSubtitle {
    pub url: String,
    pub language: String,
    pub label: String,
    pub kind: String,
    pub is_default: bool,
    pub headers: BTreeMap<String, String>,
    pub referer: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AddRequest {
    pub url: String,
    /// The address whose redirects led the browser to `url` before it handed the download over.
    /// `url` can expire; this one leads to a fresh one. Left out of the record while absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_url: Option<String>,
    pub kind: DownloadKind,
    pub filename: Option<String>,
    pub directory: Option<PathBuf>,
    pub queue_id: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub session_cookies: Vec<ScopedCookie>,
    pub referer: Option<String>,
    /// The page this download was handed off from: cookie/source context only, never an
    /// HTTP Referer. `referer` keeps the network value exactly as the browser observed it.
    pub page_url: Option<String>,
    /// The tab's own address when the media sits in a frame of it (`page_url` is then the
    /// frame's): the page that embeds a player the media tool cannot use by its own address.
    /// Left out of the record while absent, so earlier jobs keep their record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_page_url: Option<String>,
    /// Page markup the browser captured at handoff time, already bounded by the
    /// extension. It can carry session-bound markup, so it stays inside the
    /// profile: the job record seals it like the rest of the job, no
    /// browser-facing response carries it (`public_snapshot`, the request copy of a
    /// browser transfer, the ticket of a source refresh) and neither the log nor the
    /// events dialog shows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_html: Option<Arc<str>>,
    pub source_identity: Option<SourceIdentity>,
    pub format_id: Option<String>,
    pub video_format_id: Option<String>,
    pub container: Option<String>,
    pub max_height: Option<u32>,
    pub exact_height: Option<u32>,
    pub audio_format_id: Option<String>,
    pub audio_language: Option<String>,
    pub audio_tracks: Vec<AudioSelection>,
    pub subtitle_mode: Option<String>,
    pub external_subtitles: Vec<ExternalSubtitle>,
    pub request_id: Option<String>,
    pub audio_format: Option<String>,
    /// An earlier inspection observed audio; later source changes must not silently remove it.
    pub expected_audio: Option<bool>,
    pub subtitle_languages: Vec<String>,
    pub subtitle_tracks: Vec<SubtitleSelection>,
    pub playlist: bool,
    pub connections: Option<u8>,
    pub checksum: Option<String>,
    pub start_at: Option<i64>,
    /// yt-dlp `--playlist-items` selection (`1-10,15`), for playlist requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist_items: Option<String>,
    /// The name the user gave the download while its source was refreshed. The work files keep
    /// the job's name; the finished file gets this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_as: Option<String>,
    /// Per-job speed limit in KiB/s; `None` or `0` follows the global limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_limit_kib: Option<u64>,
    pub full_verification: bool,
    /// A live stream is downloaded from its beginning instead of from the moment the job
    /// starts. Left out of the record while false, so earlier jobs keep their fingerprint.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live_from_start: bool,
    /// Writes the source's title, artist, album, date, page address, cover and chapters into the
    /// finished audio or video file. `None` in a new request follows `Settings::embed_tags`, in a
    /// job it means no.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embed_tags: Option<bool>,
}
impl AddRequest {
    /// Whether the download starts as soon as it is added: it has no start time
    /// in the future.
    pub fn starts_now(&self) -> bool {
        self.start_at
            .is_none_or(|at| at <= chrono::Utc::now().timestamp())
    }
    /// Drops the session material a finished job no longer needs: request headers, session
    /// cookies, subtitle headers and captured page markup. Only a completed job forgets
    /// them; paused, failed and waiting jobs keep them for resume, renewal and reports.
    pub(crate) fn forget_session(&mut self) {
        self.headers.clear();
        self.session_cookies.clear();
        self.page_html = None;
        for subtitle in &mut self.external_subtitles {
            subtitle.headers.clear();
        }
    }

    /// Whether any session material that `forget_session` removes is present.
    pub(crate) fn holds_session(&self) -> bool {
        !self.headers.is_empty()
            || !self.session_cookies.is_empty()
            || self.page_html.is_some()
            || self
                .external_subtitles
                .iter()
                .any(|subtitle| !subtitle.headers.is_empty())
    }

    /// The request as the duplicate-request check compares it: identical options, with the
    /// session material that `forget_session` removes left out on both sides.
    pub(crate) fn idempotency_view(&self) -> Self {
        let mut view = self.clone();
        view.forget_session();
        // A per-job speed limit and a new name are given after submission and are no options.
        view.speed_limit_kib = None;
        view.publish_as = None;
        view
    }
}

impl Default for AddRequest {
    fn default() -> Self {
        Self {
            url: String::new(),
            original_url: None,
            kind: DownloadKind::Auto,
            filename: None,
            directory: None,
            queue_id: None,
            headers: BTreeMap::new(),
            session_cookies: Vec::new(),
            referer: None,
            page_url: None,
            top_page_url: None,
            page_html: None,
            source_identity: None,
            format_id: None,
            video_format_id: None,
            container: None,
            max_height: None,
            exact_height: None,
            audio_format_id: None,
            audio_language: None,
            audio_tracks: Vec::new(),
            subtitle_mode: None,
            external_subtitles: Vec::new(),
            request_id: None,
            audio_format: None,
            expected_audio: None,
            subtitle_languages: Vec::new(),
            subtitle_tracks: Vec::new(),
            playlist: false,
            connections: None,
            checksum: None,
            start_at: None,
            speed_limit_kib: None,
            playlist_items: None,
            publish_as: None,
            full_verification: false,
            live_from_start: false,
            embed_tags: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct InspectRequest {
    pub url: String,
    pub request_id: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub session_cookies: Vec<ScopedCookie>,
    pub referer: Option<String>,
    /// The page this analysis was handed off from: cookie/source context only. It authorizes
    /// partition cookies and is never sent as an HTTP Referer; `referer` stays the observed
    /// network value, and neither substitutes for the other.
    pub page_url: Option<String>,
    /// The page that embeds the frame `url` belongs to. When the media tool does not support
    /// `url`, the analysis runs once more for this page.
    pub top_page_url: Option<String>,
    pub playlist: bool,
    /// Analyze a live stream as downloaded from its beginning (yt-dlp `--live-from-start`).
    pub live_from_start: bool,
}

/// One browser-originated media handoff. The extension cannot open the selection UI
/// itself any more, so it hands the desktop the whole request context and the desktop
/// opens its own picker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaLaunch {
    /// Launch identity: dedupes repeated clicks and supersedes an older launch.
    pub id: String,
    /// The picker starts from this exact request; dropped fields cannot be recovered later.
    pub request: AddRequest,
    /// The extension included this site's session cookies under an explicit user grant.
    #[serde(default)]
    pub session_consent: bool,
    /// Bumped for every accepted launch; the window opens on a change.
    #[serde(default)]
    pub seq: u64,
    /// Bumped when the same launch repeats while it is current; an open picker raises itself.
    #[serde(default)]
    pub raise_seq: u64,
    /// Desktop-internal: the originating monitor, captured when the handoff
    /// arrived so the picker opens where the browser is. Never on the wire.
    #[serde(skip)]
    pub origin: Option<[i32; 4]>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Scheduled,
    Connecting,
    Downloading,
    Processing,
    Paused,
    AwaitingSource,
    Completed,
    Failed,
    Cancelled,
}
impl JobState {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Connecting | Self::Downloading | Self::Processing
        )
    }
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
    /// What a media transfer calls its phase while it only does what this state says. A
    /// longer phase that starts with it states the same activity and adds to it.
    pub fn plain_phase(self) -> Option<&'static str> {
        match self {
            Self::Downloading => Some(crate::i18n::ui("Medya indiriliyor", "Downloading media")),
            Self::Processing => Some(processing_phase()),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => crate::i18n::ui("Sırada", "Queued"),
            Self::Scheduled => crate::i18n::ui("Zamanlandı", "Scheduled"),
            Self::Connecting => crate::i18n::ui("Bağlanıyor", "Connecting"),
            Self::Downloading => crate::i18n::ui("İndiriliyor", "Downloading"),
            Self::Processing => crate::i18n::ui("İşleniyor", "Processing"),
            Self::Paused => crate::i18n::ui("Duraklatıldı", "Paused"),
            Self::AwaitingSource => {
                crate::i18n::ui("Kaynak yenileme bekleniyor", "Awaiting source")
            }
            Self::Completed => crate::i18n::ui("Tamamlandı", "Completed"),
            Self::Failed => crate::i18n::ui("Başarısız", "Failed"),
            Self::Cancelled => crate::i18n::ui("İptal edildi", "Cancelled"),
        }
    }
}

/// The phase every media transfer reports while it only processes; `JobState::plain_phase` of
/// `Processing`, so the list shows the state once.
pub fn processing_phase() -> &'static str {
    crate::i18n::ui("Medya işleniyor", "Processing media")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub request: AddRequest,
    pub name: String,
    pub state: JobState,
    pub path: PathBuf,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub speed: u64,
    pub eta: Option<u64>,
    pub error: Option<String>,
    pub phase: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// Attempts in a row since the last progress, that attempt included: 1 after a retryable
    /// failure that kept new bytes, one more for each such failure that kept nothing. A manual
    /// resume, "Start now" and a source refresh start the count again at 0.
    pub attempts: u32,
    #[serde(default)]
    pub work_dir: Option<PathBuf>,
    #[serde(default)]
    pub remove_requested: Option<bool>,
    #[serde(default)]
    pub claim: Option<PathBuf>,
    #[serde(default)]
    pub legacy_completed: bool,
    #[serde(default)]
    pub browser_transfer_authorized: bool,
    /// Queue order: a higher value starts first; equal values keep creation order.
    #[serde(default)]
    pub priority: i64,
    /// Started at the next scheduling pass regardless of windows, quotas and concurrency limits.
    #[serde(default)]
    pub force_start: bool,
    /// The desktop opens the file once this job completes.
    #[serde(default)]
    pub open_when_done: bool,
    /// The running download records a live stream, which can be finished early and kept.
    #[serde(default)]
    pub live: bool,
    /// Order in which jobs were added; settles jobs created within the same second.
    #[serde(default)]
    pub sequence: u64,
    /// The last `TransferProgress::ranges` of the job's transfer: kept through a pause or a
    /// failure (the part file still holds those bytes) and through a source refresh that
    /// keeps the bytes, `[(0, total)]` once the job is completed, and cleared when its bytes
    /// are dropped (a restart from zero, a browser hand-over). An attempt that starts over
    /// inside the transfer (a fall back to one connection, a stop as a part is set aside)
    /// shows the earlier values until its first report, at most 200 ms. Never stored.
    #[serde(skip)]
    pub ranges: Option<Arc<[(u64, u64)]>>,
    /// The last `TransferProgress::resumable` of the job's transfer: kept through a pause or
    /// a failure, and cleared when its bytes are dropped or its source is replaced. Never
    /// stored.
    #[serde(skip)]
    pub resumable: Option<bool>,
}

impl Job {
    /// Start and display order: a higher priority first, then creation order.
    pub fn order_key(&self) -> (i64, i64, u64, &str) {
        (-self.priority, self.created_at, self.sequence, &self.id)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompletionAction {
    #[default]
    None,
    Notify,
    ShutdownComputer {
        countdown_seconds: u32,
    },
    RunProgram {
        program: PathBuf,
        #[serde(default)]
        arguments: Vec<String>,
        countdown_seconds: u32,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct QueueWindow {
    /// Monday = 0 through Sunday = 6. Empty means every day.
    pub weekdays: Vec<u8>,
    pub start: String,
    pub end: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct QueueQuota {
    pub limit_bytes: u64,
    pub consumed_bytes: u64,
    /// Identifies the concrete local-time schedule occurrence which owns consumed_bytes.
    pub period_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct QueuePolicy {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub concurrency: u8,
    pub windows: Vec<QueueWindow>,
    pub quota: Option<QueueQuota>,
    pub completion: CompletionAction,
}
impl QueuePolicy {
    /// The name to show. The built-in queue keeps its stored Turkish name and is shown in the interface language
    /// until the user renames it.
    pub fn display_name(&self) -> &str {
        if self.id == DEFAULT_QUEUE_ID && self.name == DEFAULT_QUEUE_NAME {
            crate::i18n::ui(DEFAULT_QUEUE_NAME, "Default")
        } else {
            &self.name
        }
    }
}

const DEFAULT_QUEUE_NAME: &str = "Varsayılan";

impl Default for QueuePolicy {
    fn default() -> Self {
        Self {
            id: DEFAULT_QUEUE_ID.into(),
            name: DEFAULT_QUEUE_NAME.into(),
            enabled: true,
            concurrency: 3,
            windows: Vec::new(),
            quota: None,
            completion: CompletionAction::None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct FolderRule {
    pub id: String,
    pub host: String,
    pub include_subdomains: bool,
    /// Empty means every kind.
    pub kinds: Vec<DownloadKind>,
    /// File name extensions without their first dot, such as `zip` or `tar.gz`; empty means every
    /// file.
    pub extensions: Vec<String>,
    pub destination: PathBuf,
    pub priority: i32,
    pub enabled: bool,
}
impl FolderRule {
    /// Whether the rule takes a file called `name`, `None` while the name is unknown.
    pub(crate) fn takes_name(&self, name: Option<&str>) -> bool {
        if self.extensions.is_empty() {
            return true;
        }
        let name = name.unwrap_or_default().to_lowercase();
        self.extensions.iter().any(|extension| {
            name.strip_suffix(&extension.to_lowercase())
                .is_some_and(|stem| stem.len() > 1 && stem.ends_with('.'))
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SyncPolicy {
    pub id: String,
    pub url: String,
    pub destination: PathBuf,
    pub enabled: bool,
    pub interval_minutes: u32,
    pub overwrite: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_sha256: Option<String>,
    pub last_checked_at: Option<i64>,
    pub version: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SiteCrawlerPolicy {
    pub max_depth: u8,
    pub same_host_only: bool,
    pub allowed_kinds: Vec<DownloadKind>,
    pub max_pages: u32,
    pub max_candidates: u32,
    pub max_response_bytes: u64,
    pub max_total_bytes: u64,
}
impl Default for SiteCrawlerPolicy {
    fn default() -> Self {
        Self {
            max_depth: 2,
            same_host_only: true,
            allowed_kinds: vec![DownloadKind::File],
            max_pages: 100,
            max_candidates: 500,
            max_response_bytes: 2 * 1024 * 1024,
            max_total_bytes: 32 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub download_dir: PathBuf,
    pub max_active: u8,
    pub connections: u8,
    pub media_fragment_connections: u8,
    pub per_host_limit: u8,
    pub speed_limit_kib: u64,
    pub retry_limit: u8,
    pub clipboard_watch: bool,
    pub close_to_tray: bool,
    pub start_with_windows: bool,
    pub notify_completion: bool,
    pub schedule_enabled: bool,
    pub schedule_start: String,
    pub schedule_end: String,
    /// Dark windows, the only colour setting builds without `color_mode` read. It keeps the
    /// last Light or Dark choice and decides while `color_mode` holds no known value.
    pub dark_mode: bool,
    /// Light or dark windows: `light` | `dark` | `system` (follows Windows). Read through
    /// `color_mode()`.
    pub color_mode: String,
    /// Look of the desktop windows: `modern` | `classic`. Read when the app starts.
    pub theme: String,
    pub last_video_container: String,
    pub last_video_height: Option<u32>,
    pub usage_modes: UsageModes,
    pub onboarding_version: u32,
    pub settings_revision: u64,
    /// The generation of default values this profile has been moved to; owned by the engine.
    pub defaults_version: u32,
    pub queues: Vec<QueuePolicy>,
    pub folder_rules: Vec<FolderRule>,
    pub synchronization_policies: Vec<SyncPolicy>,
    pub crawler_policy: SiteCrawlerPolicy,
    pub experimental_browser_transfer: bool,
    pub update_check_enabled: bool,
    pub last_update_check: i64,
    pub skipped_update_version: Option<String>,
    pub extension_offer_seen: bool,
    /// Event log detail: `off` | `error` | `normal` | `detailed`.
    pub logging_level: String,
    /// Records site host names in the event log.
    pub logging_hosts: bool,
    /// Desktop surface depth: `simple` | `advanced`.
    pub ui_mode: String,
    /// Interface language: a code of `i18n::LANGUAGES`. A new profile starts with the Windows
    /// display language.
    pub ui_language: String,
    /// Developer mode: suppresses the first-run wizard and keeps the
    /// diagnostics, media-tools and raw tool-name surfaces visible.
    pub debug_mode: bool,
    /// The browser extension offers site-level download entries.
    pub site_entries: bool,
    /// A second speed limit that replaces `speed_limit_kib` inside a daily window.
    pub speed_schedule_enabled: bool,
    pub speed_schedule_start: String,
    pub speed_schedule_end: String,
    pub speed_schedule_kib: u64,
    /// Outbound proxy for every transfer and the media tools' loopback proxy.
    pub proxy: ProxySettings,
    /// Per-host HTTP Basic credentials for file transfers.
    pub site_logins: Vec<SiteLogin>,
    /// Keeps Windows from sleeping while a download is active.
    pub keep_awake: bool,
    /// Plays the system completion sound when a download finishes.
    pub completion_sound: bool,
    /// The extension hands ordinary browser downloads over to SSDownload.
    pub browser_takeover: bool,
    /// The file types it hands over, without the dot.
    pub takeover_extensions: Vec<String>,
    /// Host names, each with its subdomains, whose downloads stay in the browser.
    pub takeover_excluded_hosts: Vec<String>,
    /// A browser download that would start now opens the New download window instead.
    pub ask_browser_downloads: bool,
    /// The program started for each finished file; empty: none.
    pub file_program: PathBuf,
    /// The arguments of `file_program` as on a command line; `{file}` is the path of the file.
    pub file_program_arguments: String,
    /// Finished audio and video files get the source's tags, cover and chapters.
    pub embed_tags: bool,
    /// Completed jobs older than this many days leave the list (files stay); 0 = never.
    pub history_days: u32,
    /// Double-click on a completed row: `open` the file or show it in its `folder`.
    pub double_click: String,
    /// Shows a small card with open actions when a download completes.
    pub completion_card: bool,
    /// Ctrl+Shift+D adds the clipboard's links from anywhere.
    pub global_hotkey: bool,
    /// No new work and running downloads wait while Windows reports a metered network.
    pub pause_on_metered: bool,
    /// No new work and running downloads wait while Windows Battery saver is on.
    pub pause_on_battery_saver: bool,
    /// The short first-run tour was shown.
    pub tour_seen: bool,
    /// Remembered media choices per site.
    pub site_media_defaults: Vec<SiteMediaDefault>,
    /// Main window placement: left, top, right, bottom, maximized (0/1).
    pub window_placement: Option<[i32; 5]>,
    /// Last top-left position of the media picker.
    pub picker_position: Option<[i32; 2]>,
    /// Height of the main window's tab page in 96-dpi pixels; None keeps the default.
    pub details_height: Option<i32>,
    /// Main list columns the user hid, by key: state, progress, speed, remaining, location.
    pub hidden_columns: Vec<String>,
    /// Main list sort: column key and ascending; None keeps the queue order.
    pub list_sort: Option<(String, bool)>,
    /// Main list column widths in 96-dpi pixels, in the order name, state, progress, speed,
    /// remaining, location; 0 or a missing entry keeps the default.
    pub column_widths: Vec<i32>,
}

/// Remembered media selection for one host. With `auto`, a handoff from this host
/// queues the remembered choice as soon as the analysis is ready.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SiteMediaDefault {
    pub host: String,
    pub height: Option<u32>,
    pub container: String,
    pub audio_only: bool,
    pub auto: bool,
}

/// Proxy selection: `system` (Windows static proxy), `none`, or `manual` with an
/// `http://` / `socks5://` address. The password is stored DPAPI-sealed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProxySettings {
    pub mode: String,
    pub url: String,
    pub username: String,
    pub password: String,
}
impl Default for ProxySettings {
    fn default() -> Self {
        Self {
            mode: "system".into(),
            url: String::new(),
            username: String::new(),
            password: String::new(),
        }
    }
}
impl ProxySettings {
    /// Takes a user name and password out of an address that is not in use: it is saved and shown
    /// unencrypted. The manual mode refuses such an address. Returns whether there was one.
    pub(crate) fn drop_login_in_unused_address(&mut self) -> bool {
        let start = self.url.find("://").map_or(0, |scheme| scheme + 3);
        match self.url[start..].rfind('@') {
            Some(at) if self.mode != "manual" => {
                self.url.replace_range(start..=start + at, "");
                true
            }
            _ => false,
        }
    }
}

/// One host's HTTP Basic credentials. `host` matches the request host exactly
/// (case-insensitive); plain HTTP is used only when `allow_http` is set. The password
/// is stored DPAPI-sealed.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SiteLogin {
    pub host: String,
    pub username: String,
    pub password: String,
    pub allow_http: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: PathBuf::new(),
            max_active: 3,
            connections: 8,
            media_fragment_connections: 4,
            per_host_limit: 8,
            speed_limit_kib: 0,
            retry_limit: 3,
            clipboard_watch: false,
            close_to_tray: true,
            start_with_windows: false,
            notify_completion: true,
            schedule_enabled: false,
            schedule_start: "00:00".into(),
            schedule_end: "23:59".into(),
            dark_mode: false,
            color_mode: String::new(),
            theme: "classic".into(),
            last_video_container: "mp4".into(),
            last_video_height: None,
            usage_modes: UsageModes::default(),
            onboarding_version: 0,
            settings_revision: 0,
            defaults_version: 0,
            queues: vec![QueuePolicy::default()],
            folder_rules: Vec::new(),
            synchronization_policies: Vec::new(),
            crawler_policy: SiteCrawlerPolicy::default(),
            experimental_browser_transfer: false,
            update_check_enabled: true,
            last_update_check: 0,
            skipped_update_version: None,
            extension_offer_seen: false,
            logging_level: "detailed".into(),
            logging_hosts: true,
            ui_mode: "advanced".into(),
            ui_language: "tr".into(),
            debug_mode: false,
            site_entries: false,
            speed_schedule_enabled: false,
            speed_schedule_start: "09:00".into(),
            speed_schedule_end: "18:00".into(),
            speed_schedule_kib: 0,
            proxy: ProxySettings::default(),
            site_logins: Vec::new(),
            keep_awake: true,
            completion_sound: true,
            browser_takeover: false,
            ask_browser_downloads: false,
            file_program: PathBuf::new(),
            file_program_arguments: "{file}".into(),
            takeover_extensions: TAKEOVER_EXTENSIONS
                .iter()
                .map(|extension| (*extension).to_owned())
                .collect(),
            takeover_excluded_hosts: Vec::new(),
            embed_tags: false,
            history_days: 0,
            double_click: "open".into(),
            completion_card: true,
            global_hotkey: true,
            pause_on_metered: false,
            pause_on_battery_saver: false,
            tour_seen: false,
            site_media_defaults: Vec::new(),
            window_placement: None,
            picker_position: None,
            details_height: None,
            hidden_columns: Vec::new(),
            list_sort: None,
            column_widths: Vec::new(),
        }
    }
}

impl Settings {
    /// True only when the stored theme is `modern`: Classic is the default, and an
    /// unknown value reads as the default.
    pub fn modern_theme(&self) -> bool {
        self.theme == "modern"
    }

    /// The stored colour mode. A profile without `color_mode`, or with a value no build writes,
    /// keeps the look of its `dark_mode` flag.
    pub fn color_mode(&self) -> ColorMode {
        match self.color_mode.as_str() {
            "light" => ColorMode::Light,
            "dark" => ColorMode::Dark,
            "system" => ColorMode::System,
            _ if self.dark_mode => ColorMode::Dark,
            _ => ColorMode::Light,
        }
    }

    /// Stores `mode`. Light and Dark also set `dark_mode`, so a build that reads only that flag
    /// shows the last explicit choice.
    pub fn set_color_mode(&mut self, mode: ColorMode) {
        self.color_mode = mode.as_str().into();
        match mode {
            ColorMode::Light => self.dark_mode = false,
            ColorMode::Dark => self.dark_mode = true,
            ColorMode::System => {}
        }
    }

    /// Empties every password, for a copy that leaves the process.
    pub fn clear_passwords(&mut self) {
        self.proxy.password.clear();
        for login in &mut self.site_logins {
            login.password.clear();
        }
    }

    /// Fills each empty password from `saved` when it belongs to the same address and user name:
    /// another proxy, host or account never gets one that was saved for this one.
    pub fn keep_passwords(&mut self, saved: &Settings) {
        let (proxy, known) = (&mut self.proxy, &saved.proxy);
        if proxy.password.is_empty() && proxy.url == known.url && proxy.username == known.username {
            proxy.password.clone_from(&known.password);
        }
        for login in &mut self.site_logins {
            let known = saved.site_logins.iter().find(|known| {
                known.username == login.username
                    && crate::proxy::same_host(&known.host, &login.host)
            });
            if let Some(known) = known.filter(|_| login.password.is_empty()) {
                login.password.clone_from(&known.password);
            }
        }
    }

    /// The settings of a profile that has none stored yet: the defaults, in the Windows display
    /// language, following Windows' light or dark mode and without the global Ctrl+Shift+D, which
    /// browsers use themselves. `Default` stays Turkish, light and with the key, so a stored value
    /// that predates `ui_language`, `color_mode` or `global_hotkey` reads as it always did.
    pub(crate) fn first_run() -> Self {
        Self {
            ui_language: crate::i18n::system_language().into(),
            color_mode: ColorMode::System.as_str().into(),
            global_hotkey: false,
            ..Self::default()
        }
    }

    /// Brings a stored profile to the current default values, once. Each field moves on its
    /// own and only when it holds its own earlier default (4 connections per file, 2 per host;
    /// both become 8); every other stored value is the user's choice. Returns whether the
    /// settings changed.
    pub(crate) fn adopt_current_defaults(&mut self) -> bool {
        if self.defaults_version >= DEFAULTS_VERSION {
            return false;
        }
        if self.connections == 4 {
            self.connections = 8;
        }
        if self.per_host_limit == 2 {
            self.per_host_limit = 8;
        }
        self.defaults_version = DEFAULTS_VERSION;
        true
    }
}

/// What holds the queue right now: a guard counts only while its setting is on and Windows reports
/// its condition. While a guard holds, no download starts and running ones wait, except a live
/// recording, which would miss what the stream shows meanwhile.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub metered: bool,
    pub battery_saver: bool,
    /// Windows reports no connection to the servers of some downloads. Only those wait, and none
    /// of their retries is used up.
    #[serde(default)]
    pub offline: bool,
}

impl Hold {
    /// Whether a guard holds the whole queue.
    pub fn is_active(self) -> bool {
        self.metered || self.battery_saver
    }

    /// Why downloads are waiting, for the status line and the phase of a held job.
    pub fn notice(self) -> Option<&'static str> {
        match (self.metered, self.battery_saver) {
            (false, false) => self.offline.then(|| {
                crate::i18n::ui(
                    "Bağlantı yok: indirmeler bağlantının geri gelmesini bekliyor",
                    "No connection: downloads are waiting for it to come back",
                )
            }),
            (true, false) => Some(crate::i18n::ui(
                "Ölçülü bağlantı: indirmeler bekletiliyor",
                "Metered connection: downloads are on hold",
            )),
            (false, true) => Some(crate::i18n::ui(
                "Pil tasarrufu açık: indirmeler bekletiliyor",
                "Battery saver is on: downloads are on hold",
            )),
            (true, true) => Some(crate::i18n::ui(
                "Ölçülü bağlantı ve pil tasarrufu: indirmeler bekletiliyor",
                "Metered connection and Battery saver: downloads are on hold",
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineSnapshot {
    pub revision: u64,
    pub warning: Option<String>,
    pub jobs: Arc<Vec<Job>>,
    pub settings: Settings,
    #[serde(default)]
    pub completion_countdown: Option<CompletionCountdown>,
    #[serde(default)]
    pub completion_events: Vec<CompletionEvent>,
    /// "Shut down when done" is on (`Action::SetShutdownWhenDone`).
    #[serde(default)]
    pub shutdown_when_done: bool,
    #[serde(default)]
    pub hold: Hold,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceRefreshTicket {
    pub job_id: String,
    pub token: String,
    pub expires_at: i64,
    pub page_url: String,
    pub request: Box<AddRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Capabilities {
    pub protocol: u32,
    pub capability_version: u32,
    pub usage_modes: UsageModes,
    pub onboarding_version: u32,
    pub settings_revision: u64,
    pub source_refresh_jobs: Vec<SourceRefreshSummary>,
    /// Whether the extension may offer site-level download entries. Owned by
    /// Settings; defaults to off so a page never grows an entry the user did
    /// not ask for.
    #[serde(default)]
    pub site_entries: bool,
    /// Whether the extension hands ordinary browser downloads over to the desktop.
    #[serde(default)]
    pub browser_takeover: bool,
    /// The file types the takeover covers, in lower case, and the hosts it leaves out, in their
    /// canonical ASCII form. Absent from an app that predates them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub takeover_extensions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub takeover_excluded_hosts: Option<Vec<String>>,
    /// The app answers `add_status`, so the extension can keep its own copy of a download until
    /// the app has received the file. Absent from an app that predates the action.
    #[serde(default)]
    pub add_status: bool,
    /// The app takes `page_links`. Absent from an app that predates the action.
    #[serde(default)]
    pub page_links: bool,
    /// The app knows `ScopedCookie::partition_cross_site`. Absent from an app that predates it.
    #[serde(default)]
    pub cross_site_partitions: bool,
    /// Number of completed jobs in the queue; the extension badges an increase.
    #[serde(default)]
    pub completed_jobs: u64,
    /// The interface language code of the app (one of `i18n::LANGUAGES`); the extension shows its
    /// own text in it.
    #[serde(default)]
    pub language: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceRefreshSummary {
    pub id: String,
    pub page_url: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionCountdown {
    /// The queue whose completion action this is; empty for "Shut down when done". It names the
    /// countdown in `Action::CancelCompletionAction` either way.
    pub queue_id: String,
    /// When the action starts by the clock of the computer; `remaining_seconds` is what counts.
    pub deadline: i64,
    #[serde(default)]
    pub remaining_seconds: u32,
    pub action: CompletionAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionEvent {
    /// Goes up by one with each event of a session, starting at 1.
    #[serde(default)]
    pub id: u64,
    pub queue_id: String,
    pub occurred_at: i64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteCrawlRequest {
    pub url: String,
    pub request_id: Option<String>,
    pub policy: Option<SiteCrawlerPolicy>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrawlCandidate {
    pub id: String,
    pub url: String,
    pub kind: DownloadKind,
    pub source_page: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteCrawlResult {
    pub request_id: String,
    pub root_url: String,
    pub candidates: Vec<CrawlCandidate>,
    pub pages_scanned: u32,
    pub bytes_scanned: u64,
    /// Pages whose response could not be read; the crawl still returns the
    /// candidates it did find.
    #[serde(default)]
    pub failed_pages: u32,
    #[serde(default)]
    pub last_failure: Option<String>,
    pub truncated: bool,
    pub expires_at: i64,
}

/// The links of a page that the user asked the browser extension for.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PageLinks {
    pub page_url: String,
    pub links: Vec<PageLink>,
    /// The page has more links than the extension hands over.
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PageLink {
    pub url: String,
    /// The text the page gives the link; empty when it has none.
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaFormat {
    pub id: String,
    pub label: String,
    pub extension: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub filesize: Option<u64>,
    /// `filesize` is the extractor's estimate or the stream's bitrate over its duration.
    pub size_estimated: bool,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub language: Option<String>,
    pub audio_channels: Option<u32>,
    pub dynamic_range: Option<String>,
    pub has_drm: bool,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubtitleTrack {
    pub language: String,
    pub automatic: bool,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaInfo {
    pub title: String,
    pub webpage_url: String,
    pub duration: Option<f64>,
    pub duration_tolerance: Option<f64>,
    /// Lengths the finished source playlists of the selected video and audio streams declare;
    /// both are empty when the source does not declare them.
    pub declared_video_durations: Vec<f64>,
    pub declared_audio_durations: Vec<f64>,
    /// How many seconds the declared lengths may be off because the playlists list whole seconds;
    /// 0 where they list fractions.
    pub declared_rounding: f64,
    pub thumbnail: Option<String>,
    pub formats: Vec<MediaFormat>,
    pub subtitles: Vec<String>,
    pub subtitle_tracks: Vec<SubtitleTrack>,
    pub playlist_count: Option<usize>,
    pub is_live: bool,
    pub extractor: String,
    /// The address the media tool analysed when it is not the one asked for: the page that
    /// embeds the requested frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysed_url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    pub installed: bool,
    pub version: String,
    pub path: PathBuf,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolProgress {
    pub name: String,
    pub message: String,
    pub downloaded: u64,
    pub total: Option<u64>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TransferProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
    pub speed: u64,
    pub eta: Option<u64>,
    pub phase: String,
    /// The English name of the phase for the job log: the same for as long as the phase lasts
    /// (`phase` may carry counts and percentages) and in every interface language. Empty when
    /// the phase has no name of its own; the log then names the state.
    #[serde(skip)]
    pub phase_name: &'static str,
    /// The bytes are in and the result is being processed (joined, converted, checked); the
    /// job shows the processing state rather than a nearly full download.
    #[serde(default)]
    pub processing: bool,
    /// The bytes of the output that are in, as merged `[start, end)` ranges, while the transfer
    /// runs over ranged connections: what earlier attempts kept and what each connection has
    /// written since. At most 64 ranges: beyond that the narrowest gaps are closed, so a few
    /// bytes not yet written show as written. `None` for a transfer that is not split into
    /// ranges. Never stored.
    #[serde(skip)]
    pub ranges: Option<Arc<[(u64, u64)]>>,
    /// Whether a later attempt keeps the bytes written so far: `Some(true)` when the
    /// engine's resume rule holds for them (the server answers ranges and the source has an
    /// identity the next attempt can check), `Some(false)` when that attempt starts over,
    /// `None` while unknown. Never stored.
    #[serde(skip)]
    pub resumable: Option<bool>,
}
#[derive(Debug, Clone)]
pub struct TransferResult {
    pub path: PathBuf,
    pub bytes: u64,
    /// A note for the finished job when the file was kept although a check did not pass.
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TransferControl {
    state: Arc<AtomicU8>,
    speed_limit: Arc<AtomicU64>,
    /// The transfer records a live stream, set by the media download for the engine. Set from the
    /// start for a job whose last run recorded one.
    live: Arc<AtomicBool>,
    /// End a live recording now and keep what was recorded. Kept apart from the stop state,
    /// which would also stop the verification that runs on the kept file.
    finish: Arc<AtomicBool>,
    /// The user asked for that end, and not the app that closes.
    finish_by_user: Arc<AtomicBool>,
    /// The transfer discarded the bytes it had retained and started over.
    restarted: Arc<AtomicBool>,
    /// The bytes the attempt retained when it began and when it ended, when both are known.
    retained: Arc<Mutex<Option<(u64, u64)>>>,
    /// A request of the attempt was answered 429 or 503.
    throttled: Arc<AtomicBool>,
    /// The number of busy workers each paced write divided the speed limit by, for tests.
    #[cfg(test)]
    pub(crate) paced_by: Arc<Mutex<Vec<u64>>>,
}
impl TransferControl {
    pub fn pause(&self) {
        // Cancellation is terminal. A late pause notification must not turn a
        // remove/shutdown cancellation back into a resumable pause.
        let _ = self
            .state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
    }
    pub fn cancel(&self) {
        self.state.store(2, Ordering::Release);
    }
    pub fn is_paused(&self) -> bool {
        self.state.load(Ordering::Acquire) == 1
    }
    pub fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == 2
    }
    pub fn stop_requested(&self) -> bool {
        self.state.load(Ordering::Acquire) != 0
    }
    pub fn set_speed_limit(&self, bytes_per_sec: u64) {
        self.speed_limit.store(bytes_per_sec, Ordering::Release);
    }
    pub fn speed_limit(&self) -> u64 {
        self.speed_limit.load(Ordering::Acquire)
    }
    pub fn mark_live(&self) {
        self.live.store(true, Ordering::Release);
    }
    /// The source of a job that has recorded a live stream is not live any more.
    pub fn unmark_live(&self) {
        self.live.store(false, Ordering::Release);
    }
    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }
    pub fn finish_recording(&self) {
        self.finish.store(true, Ordering::Release);
    }
    pub fn finish_requested(&self) -> bool {
        self.finish.load(Ordering::Acquire)
    }
    pub fn finish_recording_for_user(&self) {
        self.finish_by_user.store(true, Ordering::Release);
        self.finish_recording();
    }
    pub fn finish_requested_by_user(&self) -> bool {
        self.finish_by_user.load(Ordering::Acquire)
    }
    pub fn mark_restarted(&self) {
        self.restarted.store(true, Ordering::Release);
    }
    pub fn restarted(&self) -> bool {
        self.restarted.load(Ordering::Acquire)
    }
    pub fn set_retained(&self, before: u64, after: u64) {
        *self.retained.lock().unwrap_or_else(|e| e.into_inner()) = Some((before, after));
    }
    pub fn retained(&self) -> Option<(u64, u64)> {
        *self.retained.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn mark_throttled(&self) {
        self.throttled.store(true, Ordering::Release);
    }
    pub fn throttled(&self) -> bool {
        self.throttled.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserMessage {
    pub id: u64,
    pub text: String,
    pub error: bool,
}

#[cfg(test)]
mod tests {
    use super::TransferControl;
    use super::UiMode;
    use std::thread;

    #[test]
    fn each_hold_has_its_own_reason_and_none_without_a_hold() {
        let notice = |metered, battery_saver, offline| {
            super::Hold {
                metered,
                battery_saver,
                offline,
            }
            .notice()
        };
        assert_eq!(notice(false, false, false), None);
        let reasons = [
            notice(true, false, false),
            notice(false, true, false),
            notice(true, true, false),
            notice(false, false, true),
        ];
        for (index, reason) in reasons.iter().enumerate() {
            assert!(reason.is_some_and(|text| !text.is_empty()));
            assert!(
                !reasons[index + 1..].contains(reason),
                "two holds share one text"
            );
        }
    }

    #[test]
    fn an_install_request_is_explicit_unless_it_says_it_is_automatic() {
        let parse = |json: &str| match serde_json::from_str::<super::Action>(json).unwrap() {
            super::Action::InstallTools {
                force_update,
                automatic,
                ..
            } => (force_update, automatic),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            parse(r#"{"type":"install_tools","force_update":true}"#),
            (true, false)
        );
        assert_eq!(
            parse(r#"{"type":"install_tools","force_update":false,"automatic":true}"#),
            (false, true)
        );
    }

    #[test]
    fn default_settings_use_eight_connections_per_file_and_per_host() {
        let settings = super::Settings::default();
        assert_eq!(settings.connections, 8);
        assert_eq!(settings.per_host_limit, 8);
        let valid = super::Settings {
            download_dir: std::env::temp_dir(),
            ..settings
        };
        crate::validation::validate_settings(&valid).unwrap();
    }

    /// The extension falls back to its own list with an app that sends none, so the default has
    /// to be that list, also in a profile that was saved without one.
    #[test]
    fn the_default_takeover_types_are_the_ones_built_into_the_extension() {
        let script = include_str!("../browser/chromium/background.js");
        let (_, list) = script
            .split_once("const TAKEOVER_EXTENSIONS = new Set(")
            .unwrap();
        let (list, _) = list.split_once(')').unwrap();
        let built_in: Vec<String> = serde_json::from_str(list).unwrap();
        let old: super::Settings = serde_json::from_str(r#"{"browser_takeover":true}"#).unwrap();
        assert_eq!(old.takeover_extensions, built_in);
        assert!(old.takeover_excluded_hosts.is_empty());
    }

    #[test]
    fn each_field_with_its_old_default_moves_to_the_current_default_on_its_own() {
        for (connections, per_host_limit, expected) in [
            (4, 2, (8, 8)),
            (16, 2, (16, 8)),
            (4, 5, (8, 5)),
            (2, 2, (2, 8)),
            (3, 6, (3, 6)),
            (8, 2, (8, 8)),
            (2, 4, (2, 4)),
            (1, 1, (1, 1)),
            (16, 16, (16, 16)),
        ] {
            let mut settings = super::Settings {
                connections,
                per_host_limit,
                ..Default::default()
            };
            assert!(settings.adopt_current_defaults());
            assert_eq!(
                (settings.connections, settings.per_host_limit),
                expected,
                "stored {connections}/{per_host_limit}"
            );
            settings.connections = connections;
            settings.per_host_limit = per_host_limit;
            assert!(!settings.adopt_current_defaults());
            assert_eq!(
                (settings.connections, settings.per_host_limit),
                (connections, per_host_limit)
            );
        }
    }

    #[test]
    fn the_defaults_marker_survives_a_json_round_trip_and_is_absent_in_old_records() {
        let mut settings = super::Settings::default();
        assert!(settings.adopt_current_defaults());
        let stored = serde_json::to_string(&settings).unwrap();
        let mut loaded: super::Settings = serde_json::from_str(&stored).unwrap();
        assert_eq!(loaded.defaults_version, settings.defaults_version);
        assert!(!loaded.adopt_current_defaults());

        let mut old: super::Settings =
            serde_json::from_str(r#"{"connections":4,"per_host_limit":2}"#).unwrap();
        assert!(old.adopt_current_defaults());
        assert_eq!((old.connections, old.per_host_limit), (8, 8));
    }

    #[test]
    fn the_theme_is_classic_by_default_and_a_stored_modern_survives_a_round_trip() {
        assert!(!super::Settings::default().modern_theme());
        assert!(!super::Settings::first_run().modern_theme());
        // A profile written before the theme setting existed.
        let old: super::Settings = serde_json::from_str(r#"{"connections":4}"#).unwrap();
        assert!(!old.modern_theme());
        let modern = super::Settings {
            theme: "modern".into(),
            ..super::Settings::default()
        };
        let stored = serde_json::to_string(&modern).unwrap();
        let loaded: super::Settings = serde_json::from_str(&stored).unwrap();
        assert!(loaded.modern_theme());
        // A value no build writes reads as the default.
        let unknown: super::Settings = serde_json::from_str(r#"{"theme":"neon"}"#).unwrap();
        assert!(!unknown.modern_theme());
    }

    #[test]
    fn a_stored_dark_flag_without_a_colour_mode_keeps_its_look() {
        use super::{ColorMode, Settings};
        for (stored, expected) in [
            (r#"{"dark_mode":true}"#, ColorMode::Dark),
            (r#"{"dark_mode":false}"#, ColorMode::Light),
            (r#"{"connections":4}"#, ColorMode::Light),
            // A value no build writes falls back to the flag.
            (r#"{"dark_mode":true,"color_mode":"neon"}"#, ColorMode::Dark),
            (r#"{"dark_mode":false,"color_mode":""}"#, ColorMode::Light),
        ] {
            let settings: Settings = serde_json::from_str(stored).unwrap();
            assert_eq!(settings.color_mode(), expected, "{stored}");
        }
    }

    #[test]
    fn a_stored_colour_mode_wins_over_the_dark_flag() {
        use super::{ColorMode, Settings};
        for (stored, expected) in [
            (
                r#"{"dark_mode":true,"color_mode":"light"}"#,
                ColorMode::Light,
            ),
            (
                r#"{"dark_mode":false,"color_mode":"dark"}"#,
                ColorMode::Dark,
            ),
            (
                r#"{"dark_mode":true,"color_mode":"system"}"#,
                ColorMode::System,
            ),
            (
                r#"{"dark_mode":false,"color_mode":"system"}"#,
                ColorMode::System,
            ),
        ] {
            let settings: Settings = serde_json::from_str(stored).unwrap();
            assert_eq!(settings.color_mode(), expected, "{stored}");
        }
    }

    #[test]
    fn a_new_profile_follows_windows_and_the_default_stays_light() {
        use super::{ColorMode, Settings};
        assert_eq!(Settings::first_run().color_mode(), ColorMode::System);
        assert_eq!(Settings::default().color_mode(), ColorMode::Light);
    }

    #[test]
    fn each_colour_mode_survives_a_round_trip_and_leaves_the_flag_an_older_build_reads() {
        use super::{ColorMode, Settings};
        // (chosen mode, dark flag before, dark flag stored)
        for (mode, before, flag) in [
            (ColorMode::Light, true, false),
            (ColorMode::Dark, false, true),
            (ColorMode::System, true, true),
            (ColorMode::System, false, false),
        ] {
            let mut settings = Settings {
                dark_mode: before,
                ..Settings::default()
            };
            settings.set_color_mode(mode);
            let stored = serde_json::to_value(&settings).unwrap();
            assert_eq!(stored["color_mode"], mode.as_str(), "{mode:?}");
            assert_eq!(stored["dark_mode"], flag, "{mode:?} after dark {before}");
            let loaded: Settings = serde_json::from_value(stored).unwrap();
            assert_eq!(loaded.color_mode(), mode);
        }
    }

    #[test]
    fn an_unreadable_surface_value_reads_as_advanced() {
        // The stored value is a tolerant string: a profile written by any other
        // build must never quarantine the settings record over this field.
        assert!(UiMode::parse("simple").is_simple());
        assert!(UiMode::parse("  Simple ").is_simple());
        for value in ["advanced", "", "gelişmiş", "SIMPLE2"] {
            assert_eq!(
                UiMode::parse(value),
                UiMode::Advanced,
                "{value} must read as advanced"
            );
        }
    }

    #[test]
    fn cancellation_wins_over_late_pause_requests() {
        let control = TransferControl::default();
        control.cancel();
        control.pause();
        assert!(control.is_cancelled());
        assert!(!control.is_paused());
    }

    #[test]
    fn concurrent_pause_and_cancel_never_restore_a_cancelled_job() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let control = TransferControl::default();
        let cancelled = AtomicBool::new(false);
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    // Pausing races the cancellation, then keeps going after it.
                    while !cancelled.load(Ordering::Acquire) {
                        control.pause();
                    }
                    for _ in 0..1000 {
                        control.pause();
                    }
                });
            }
            scope.spawn(|| {
                control.cancel();
                cancelled.store(true, Ordering::Release);
            });
        });
        assert!(control.is_cancelled());
    }

    mod add_status {
        use super::super::{AddJobStatus, AddRequest, CommandResult, Job, JobState};

        const ALL_STATES: [JobState; 10] = [
            JobState::Queued,
            JobState::Scheduled,
            JobState::Connecting,
            JobState::Downloading,
            JobState::Processing,
            JobState::Paused,
            JobState::AwaitingSource,
            JobState::Completed,
            JobState::Failed,
            JobState::Cancelled,
        ];

        fn job(request_id: &str, state: JobState, downloaded: u64, error: Option<&str>) -> Job {
            Job {
                id: format!("job-of-{request_id}"),
                request: AddRequest {
                    url: "https://files.example/SECRET-ADDRESS/report.zip?token=SECRET".into(),
                    referer: Some("https://site.example/SECRET-PAGE".into()),
                    request_id: Some(request_id.into()),
                    ..Default::default()
                },
                name: "SECRET-NAME.zip".into(),
                state,
                path: std::path::PathBuf::from(r"C:\SECRET-FOLDER\SECRET-NAME.zip"),
                downloaded,
                total: Some(1_000),
                speed: 0,
                eta: None,
                error: error.map(str::to_owned),
                phase: "SECRET-PHASE".into(),
                created_at: 0,
                updated_at: 0,
                attempts: 0,
                work_dir: None,
                remove_requested: None,
                claim: None,
                legacy_completed: false,
                browser_transfer_authorized: false,
                priority: 0,
                force_start: false,
                open_when_done: false,
                live: false,
                sequence: 0,
                ranges: None,
                resumable: None,
            }
        }

        fn status(state: JobState, downloaded: u64, error: Option<&str>) -> AddJobStatus {
            AddJobStatus::of(&[job("mine", state, downloaded, error)], "mine")
        }

        #[test]
        fn a_request_id_that_no_job_carries_is_not_found() {
            let jobs = [job("someone-else", JobState::Downloading, 10, None)];
            let missing = AddJobStatus::of(&jobs, "mine");
            assert_eq!(
                missing,
                AddJobStatus {
                    request_id: "mine".into(),
                    found: false,
                    state: None,
                    received: false,
                    error_code: None
                }
            );
            assert_eq!(AddJobStatus::of(&[], "mine"), missing);
            assert!(!AddJobStatus::of(&jobs, "Someone-Else").found);
        }

        #[test]
        fn the_status_carries_the_id_it_was_asked_about() {
            assert_eq!(status(JobState::Queued, 0, None).request_id, "mine");
            assert_eq!(AddJobStatus::of(&[], "unknown-id").request_id, "unknown-id");
        }

        #[test]
        fn the_job_is_found_by_the_request_id_it_carries_among_others() {
            let jobs = [
                job("first", JobState::Queued, 0, None),
                job("mine", JobState::Paused, 5, None),
                job("last", JobState::Failed, 0, None),
            ];
            let found = AddJobStatus::of(&jobs, "mine");
            assert!(found.found);
            assert_eq!(found.state, Some(JobState::Paused));
            assert!(found.received);
        }

        #[test]
        fn bytes_are_received_once_some_arrived_or_the_job_completed() {
            for state in ALL_STATES {
                assert_eq!(
                    status(state, 0, None).received,
                    state == JobState::Completed,
                    "{state:?} without a byte"
                );
                assert!(status(state, 1, None).received, "{state:?} with a byte");
            }
        }

        #[test]
        fn the_state_is_the_jobs_own() {
            for state in ALL_STATES {
                assert_eq!(status(state, 0, None).state, Some(state));
            }
        }

        #[test]
        fn only_a_job_that_ended_without_its_file_reports_the_code_of_its_failure() {
            let coded = Some("SSD-NET-004 Kaynak dosya yerine bir sayfayla yanıt verdi");
            assert_eq!(
                status(JobState::Failed, 0, coded).error_code.as_deref(),
                Some("SSD-NET-004")
            );
            assert_eq!(
                status(JobState::AwaitingSource, 0, coded)
                    .error_code
                    .as_deref(),
                Some("SSD-NET-004")
            );
            // A retrying job keeps its last error, and a finished one can carry a warning.
            for state in [
                JobState::Queued,
                JobState::Connecting,
                JobState::Downloading,
                JobState::Paused,
                JobState::Completed,
                JobState::Cancelled,
            ] {
                assert_eq!(status(state, 0, coded).error_code, None, "{state:?}");
            }
            assert_eq!(status(JobState::Failed, 0, None).error_code, None);
            assert_eq!(
                status(JobState::Failed, 0, Some("Ağ aktarımı tamamlanamadı")).error_code,
                None
            );
            assert_eq!(
                status(JobState::Failed, 0, Some("SSD-XXX-999 unknown")).error_code,
                None,
                "only a code of the registry is reported"
            );
        }

        #[test]
        fn the_wire_form_carries_only_the_allowed_fields() {
            let result = |statuses: Vec<AddJobStatus>| {
                serde_json::to_string(&CommandResult {
                    add_status: Some(statuses),
                    ..Default::default()
                })
                .unwrap()
            };
            assert_eq!(
                result(vec![status(
                    JobState::Failed,
                    0,
                    Some("SSD-NET-004 SECRET-MESSAGE")
                )]),
                r#"{"add_status":[{"request_id":"mine","found":true,"state":"failed","received":false,"error_code":"SSD-NET-004"}]}"#
            );
            assert_eq!(
                result(vec![
                    status(JobState::AwaitingSource, 0, None),
                    AddJobStatus::of(&[], "mine")
                ]),
                concat!(
                    r#"{"add_status":[{"request_id":"mine","found":true,"state":"awaiting_source","received":false},"#,
                    r#"{"request_id":"mine","found":false,"received":false}]}"#
                )
            );
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSnapshot {
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub warning: Option<String>,
    #[serde(default)]
    pub next_offset: Option<usize>,
    #[serde(default)]
    pub total_jobs: usize,
    #[serde(default)]
    pub tools_id: Option<String>,
    #[serde(default)]
    pub tools_error: Option<String>,
    pub jobs: Arc<Vec<Job>>,
    pub settings: Settings,
    #[serde(default)]
    pub completion_countdown: Option<CompletionCountdown>,
    #[serde(default)]
    pub completion_events: Vec<CompletionEvent>,
    /// "Shut down when done" is on (`Action::SetShutdownWhenDone`).
    #[serde(default)]
    pub shutdown_when_done: bool,
    #[serde(default)]
    pub hold: Hold,
    pub media: Option<MediaInfo>,
    /// Current browser handoff: present while its picker session lives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_launch: Option<MediaLaunch>,
    pub inspecting: bool,
    #[serde(default)]
    pub inspect_id: Option<String>,
    /// Monotonic identity of the newest analysis. The request id can be reused
    /// (a browser handoff keeps one id per player), so a later round compares
    /// this generation to tell its own result from a replaced one.
    #[serde(default)]
    pub inspect_generation: u64,
    #[serde(default)]
    pub inspect_error: Option<String>,
    /// Stable code for the failed inspection (`SSD-MED-002`), when the failure carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspect_error_code: Option<String>,
    pub tools: Vec<ToolInfo>,
    pub installing_tools: bool,
    pub tool_progress: Option<ToolProgress>,
    pub messages: Vec<UserMessage>,
    pub show_window_seq: u64,
    pub quit_requested: bool,
}

/// One event relayed by the browser extension. Every field is bounded and validated by the
/// bridge before the application records it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayEvent {
    pub event: String,
    #[serde(default)]
    pub level: Option<String>,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub job: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

/// One batch of relayed extension events: `{"type":"log","request":{"events":[…]}}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogBatch {
    pub events: Vec<RelayEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
// Public wire/API value; avoid changing all callers for a one-shot stack allocation.
#[allow(clippy::large_enum_variant)]
pub enum Action {
    Add {
        request: AddRequest,
    },
    /// An add the browser extension handed over: the native host turns the
    /// extension's add into this one, and the desktop opens the download window
    /// of a single download that starts now.
    BrowserAdd {
        request: AddRequest,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    Remove {
        id: String,
        delete_file: bool,
    },
    /// Pauses the listed jobs with one save, leaving out those that cannot be paused.
    PauseJobs {
        ids: Vec<String>,
    },
    /// Resumes the listed jobs with one save, leaving out those that cannot be resumed.
    ResumeJobs {
        ids: Vec<String>,
    },
    /// Removes the listed jobs with one save, and with `delete_file` their files.
    RemoveJobs {
        ids: Vec<String>,
        delete_file: bool,
    },
    PauseAll,
    ResumeAll,
    /// Moves the listed jobs to the top (`top`) or the bottom of the queue order.
    Reorder {
        ids: Vec<String>,
        top: bool,
    },
    /// Places the listed jobs just before `target` in the queue order (drag and drop).
    MoveBefore {
        ids: Vec<String>,
        target: String,
    },
    /// Starts a queued job now, regardless of the concurrency limits.
    StartNow {
        id: String,
    },
    /// Ends a live recording now and keeps what it recorded.
    FinishRecording {
        id: String,
    },
    /// Opens the file when the job completes.
    SetOpenWhenDone {
        id: String,
        value: bool,
    },
    /// Renames a completed download's file in its folder.
    Rename {
        id: String,
        name: String,
    },
    /// Moves the listed downloads, none of them running or complete, to another folder with what
    /// they have downloaded.
    ChangeFolder {
        ids: Vec<String>,
        folder: PathBuf,
    },
    /// Retries every failed job.
    RetryFailed,
    /// Sets the per-job speed limit (KiB/s, 0 = global) of the listed jobs.
    SetSpeedLimit {
        ids: Vec<String>,
        kib: u64,
    },
    ClearCompleted,
    SetSettings {
        settings: Settings,
    },
    Capabilities,
    BeginSourceRefresh {
        id: String,
    },
    CompleteSourceRefresh {
        id: String,
        token: String,
        request: Box<AddRequest>,
        restart: bool,
    },
    CreateQueue {
        name: String,
    },
    RenameQueue {
        id: String,
        name: String,
    },
    DeleteQueue {
        id: String,
    },
    MoveToQueue {
        ids: Vec<String>,
        queue_id: String,
    },
    UpdateQueuePolicy {
        queue: QueuePolicy,
    },
    /// Cancels the countdown of `CompletionCountdown::queue_id` and what waits behind it.
    CancelCompletionAction {
        queue_id: String,
    },
    /// Shuts the computer down once, after every download in the list has completed.
    SetShutdownWhenDone {
        enabled: bool,
    },
    RunSynchronization {
        id: String,
    },
    CrawlSite {
        request: SiteCrawlRequest,
    },
    AddCrawlCandidates {
        request_id: String,
        candidate_ids: Vec<String>,
        queue_id: Option<String>,
        directory: Option<PathBuf>,
    },
    /// The extension's list of a page's links: the desktop shows it for the user to choose from.
    PageLinks {
        request: PageLinks,
    },
    BrowserTransfer {
        command: crate::browser_transfer::Command,
    },
    Inspect {
        request: InspectRequest,
    },
    /// Browser handoff: the desktop opens its own media picker for this request.
    BrowserMedia {
        launch_id: String,
        request: Box<AddRequest>,
        #[serde(default)]
        session_consent: bool,
    },
    InspectStatus {
        request_id: String,
    },
    /// What became of the jobs the `Add`s with these request ids created, one `AddJobStatus` per
    /// id in the order asked.
    AddStatus {
        request_ids: Vec<String>,
    },
    InstallTools {
        force_update: bool,
        /// The application starts the install or refresh itself, without a request from the
        /// user. Only an explicit request takes a yt-dlp release younger than the waiting period.
        #[serde(default)]
        automatic: bool,
        #[serde(default)]
        request_id: Option<String>,
    },
    ToolsStatus {
        request_id: String,
    },
    StatusPage {
        offset: usize,
        limit: usize,
        /// Only these jobs; empty for the whole list.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        ids: Vec<String>,
    },
    OpenFolder {
        id: Option<String>,
    },
    OpenFile {
        id: String,
    },
    BrowserSetup,
    /// Events forwarded by the browser extension for the session log.
    Log {
        request: LogBatch,
    },
    /// Summary of the recorded events, for the CLI.
    Diagnose {
        #[serde(default)]
        hours: Option<u32>,
    },
    ExportDiagnostics,
    /// Writes a local failure report for the most recent failure in this window
    /// (a media analysis or one job) and opens its folder. Nothing is uploaded;
    /// the file exists so the user can attach it by hand.
    Report {
        #[serde(default)]
        job_id: Option<String>,
    },
    Status,
    ShowWindow,
    Quit,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<CommandResult>,
    pub ok: bool,
    pub message: String,
    pub snapshot: Option<AppSnapshot>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CommandResult {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub job_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queue_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_refresh: Option<SourceRefreshTicket>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crawl: Option<SiteCrawlResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_transfer: Option<crate::browser_transfer::Response>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<LogReceipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnose: Option<crate::diagnose::Summary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub add_status: Option<Vec<AddJobStatus>>,
}

/// The only facts about a job that the browser extension may learn from its own request id: no
/// address, name, path or request data. `request_id` is the id the extension asked about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddJobStatus {
    pub request_id: String,
    pub found: bool,
    /// None for an unknown id, and while a New download window asks the user about the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<JobState>,
    /// File bytes have arrived. `Job::downloaded` only counts bytes that a transfer wrote after
    /// its page check let the response through, and a completed job has delivered its file.
    pub received: bool,
    /// The registry code of the failure that ended the job; only a failed job, or one that waits
    /// for a new source address, carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

impl AddJobStatus {
    pub fn of(jobs: &[Job], request_id: &str) -> Self {
        let Some(job) = jobs
            .iter()
            .find(|job| job.request.request_id.as_deref() == Some(request_id))
        else {
            return Self {
                request_id: request_id.to_owned(),
                found: false,
                state: None,
                received: false,
                error_code: None,
            };
        };
        Self::of_job(job, request_id)
    }

    /// The status of `job` as the answer to `request_id`, whichever id it carries itself.
    pub fn of_job(job: &Job, request_id: &str) -> Self {
        let failed = matches!(job.state, JobState::Failed | JobState::AwaitingSource);
        Self {
            request_id: request_id.to_owned(),
            found: true,
            state: Some(job.state),
            received: job.downloaded > 0 || job.state == JobState::Completed,
            error_code: job
                .error
                .as_deref()
                .filter(|_| failed)
                .and_then(crate::error_codes::from_text)
                .map(|code| code.0.to_owned()),
        }
    }
}

/// Outcome of accepting relayed extension events.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogReceipt {
    pub accepted: usize,
    pub rejected: usize,
}

impl CommandResult {
    pub fn log(accepted: usize, rejected: usize) -> Self {
        Self {
            log: Some(LogReceipt { accepted, rejected }),
            ..Self::default()
        }
    }
}
