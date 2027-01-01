use crate::validation::{validate_headers, validate_settings, validate_url};
use crate::{engine::Engine, install, media, model::*, paths::AppPaths, tools};
use anyhow::{bail, Context, Result};
use sha2::Digest;
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

#[derive(Clone)]
pub struct App {
    inner: Arc<Inner>,
}
struct Inner {
    paths: AppPaths,
    engine: Engine,
    ui: Mutex<UiState>,
    shutdown: AtomicBool,
    updates: crate::update::UpdateState,
}
/// A browser hand-over for which the user chose a download that was in the list already.
struct AnsweredAsk {
    request_id: String,
    job_id: String,
    /// What the download had received by then, perhaps from an address that gives no more.
    downloaded: u64,
}

impl AnsweredAsk {
    /// None for a download that brings no file: a cancelled one, or a completed one whose file is
    /// gone.
    fn new(request_id: &str, job: &Job) -> Option<Self> {
        let gone = match job.state {
            JobState::Cancelled => true,
            JobState::Completed => !job.path.exists(),
            _ => false,
        };
        (!gone).then(|| Self {
            request_id: request_id.to_owned(),
            job_id: job.id.clone(),
            downloaded: job.downloaded,
        })
    }

    /// The extension deletes the browser's copy once bytes are received. Only those that came
    /// after the answer count, and none of a download that ended without its file.
    fn status(&self, job: &Job) -> AddJobStatus {
        let ended = matches!(job.state, JobState::Failed | JobState::AwaitingSource);
        AddJobStatus {
            received: job.state == JobState::Completed
                || (!ended && job.downloaded > self.downloaded),
            ..AddJobStatus::of_job(job, &self.request_id)
        }
    }
}

struct UiState {
    media: Option<MediaInfo>,
    inspecting: bool,
    inspect_id: Option<String>,
    /// Monotonic identity of the newest analysis. A caller may reuse its request
    /// id (the browser handoff does), so the id alone cannot tell an old worker
    /// from the current one; only a worker holding the current token publishes.
    inspect_token: u64,
    inspect_error: Option<String>,
    inspect_error_code: Option<String>,
    inspect_control: Option<TransferControl>,
    tools: Vec<ToolInfo>,
    installing_tools: bool,
    tool_progress: Option<ToolProgress>,
    tools_id: Option<String>,
    tools_error: Option<String>,
    /// Cancels the running tool install when the application shuts down.
    tools_control: Option<TransferControl>,
    messages: Vec<UserMessage>,
    next_message: u64,
    show_window_seq: u64,
    /// Browser hand-overs whose download window the main window has not opened yet.
    job_views: Vec<String>,
    /// Browser hand-overs that wait for the user in a New download window, oldest first, each with
    /// the monitor the browser was on.
    browser_asks: Vec<(AddRequest, Option<[i32; 4]>)>,
    /// The request ids of the hand-overs whose window closed while it was adding the download.
    closing_asks: Vec<String>,
    /// The request ids of the hand-overs whose window added nothing, newest last.
    refused_asks: Vec<String>,
    /// The hand-overs that a download already in the list answers, newest last.
    answered_asks: Vec<AnsweredAsk>,
    /// The newest page whose links the browser handed over, and the monitor the browser is on,
    /// until the main window shows them.
    page_links: Option<(PageLinks, Option<[i32; 4]>)>,
    quit_requested: bool,
    /// Current browser handoff. The native picker opens from this and ends with it.
    media_launch: Option<MediaLaunch>,
    /// Monotonic handoff sequence. It never restarts when a launch ends, so a
    /// later handoff can never reuse the sequence the picker already opened
    /// from.
    launch_seq: u64,
    crawl_session: Option<SiteCrawlResult>,
    /// The newest site scan while it runs: its request id and what stops it.
    crawl_running: Option<(String, TransferControl)>,
    /// Session preference shared with the native media dialog: the user chose to
    /// embed no subtitle track, so later analyses must not preselect one.
    subtitle_none: bool,
    /// How often each stable code failed in this session, for the repeat hint.
    error_counts: std::collections::HashMap<&'static str, u32>,
}
/// Developer mode requested for this process. `--debug` exports
/// `SSDOWNLOAD_DEBUG=1` before the application opens, and automated runs may
/// set the variable directly; an explicit `0`/`false` turns it off again.
pub fn debug_mode_override() -> Option<bool> {
    let value = std::env::var("SSDOWNLOAD_DEBUG").ok()?;
    let value = value.trim();
    Some(
        !(value.is_empty()
            || value == "0"
            || value.eq_ignore_ascii_case("false")
            || value.eq_ignore_ascii_case("no")),
    )
}

impl UiState {
    /// The answer to the browser hand-over `request_id`, and the download of `jobs` it names.
    fn answered<'a>(&self, request_id: &str, jobs: &'a [Job]) -> Option<(&AnsweredAsk, &'a Job)> {
        let answer = self
            .answered_asks
            .iter()
            .find(|answer| answer.request_id == request_id)?;
        let job = jobs.iter().find(|job| job.id == answer.job_id)?;
        Some((answer, job))
    }
}
impl App {
    pub fn open(paths: AppPaths) -> Result<Self> {
        // The log starts first: opening the queue completes downloads and can fail.
        let stored = crate::store::Store::stored_settings(&paths.database);
        let unreadable = stored.is_none() && paths.database.exists();
        let log_config = if unreadable {
            crate::logging::Config::SILENT
        } else {
            crate::logging::Config::of(&stored.unwrap_or_default())
        };
        let session = crate::logging::Session {
            id: uuid::Uuid::new_v4().to_string()[..8].to_string(),
            channel: "app",
            version: env!("CARGO_PKG_VERSION"),
        };
        let log_error = crate::logging::start(&paths, session, log_config).err();
        Self::open_profile(paths, log_error, unreadable).inspect_err(|error| {
            let mut event =
                crate::logging::Event::new("app.start_failed", crate::logging::EventLevel::Error)
                    .outcome(crate::logging::Outcome::Failed)
                    .detail(format!("{error:#}"));
            if let Some(code) = crate::error_codes::code_of(error) {
                event = event.code(code);
            }
            crate::logging::record(event);
        })
    }
    /// `configure_log`: the log started without the choices of the profile, which are known once
    /// the engine has opened or repaired its settings.
    fn open_profile(
        paths: AppPaths,
        log_error: Option<anyhow::Error>,
        configure_log: bool,
    ) -> Result<Self> {
        let installed = tools::status(&paths);
        let engine = Engine::open(paths.clone())?;
        let mut settings = engine.snapshot().settings;
        if configure_log {
            let config = crate::logging::Config::of(&settings);
            crate::logging::reconfigure(config.level, config.hosts);
        }
        // The stored interface language applies before the first frame.
        crate::i18n::set_language(&settings.ui_language);
        let actual_autostart = install::autostart_enabled(&paths)?;
        let mut startup_warning = None;
        let mut settings_dirty = false;
        if settings.start_with_windows != actual_autostart {
            settings.start_with_windows = actual_autostart;
            settings_dirty = true;
        }
        // Developer mode is requested before startup (`--debug` exports
        // `SSDOWNLOAD_DEBUG=1`) and is persisted, so the choice survives the
        // next ordinary launch. `SSDOWNLOAD_DEBUG=0` clears it again.
        if let Some(enabled) = debug_mode_override() {
            if settings.debug_mode != enabled {
                settings.debug_mode = enabled;
                settings_dirty = true;
            }
        }
        if settings_dirty {
            if let Err(error) = engine.update_settings(settings) {
                startup_warning = Some(crate::i18n::ui_format!(
                    "Başlangıç ayarı eşitlenemedi: {error}",
                    "Startup setting could not be applied: {error}",
                    error = error
                ));
            }
        }
        let app = Self {
            inner: Arc::new(Inner {
                paths,
                engine,
                shutdown: AtomicBool::new(false),
                updates: crate::update::UpdateState::default(),
                ui: Mutex::new(UiState {
                    media: None,
                    inspecting: false,
                    inspect_id: None,
                    inspect_token: 0,
                    inspect_error: None,
                    inspect_error_code: None,
                    inspect_control: None,
                    tools: installed,
                    installing_tools: false,
                    tool_progress: None,
                    tools_id: None,
                    tools_error: None,
                    tools_control: None,
                    messages: Vec::new(),
                    next_message: 1,
                    show_window_seq: 0,
                    job_views: Vec::new(),
                    browser_asks: Vec::new(),
                    closing_asks: Vec::new(),
                    refused_asks: Vec::new(),
                    answered_asks: Vec::new(),
                    page_links: None,
                    quit_requested: false,
                    media_launch: None,
                    launch_seq: 0,
                    crawl_session: None,
                    crawl_running: None,
                    subtitle_none: false,
                    error_counts: std::collections::HashMap::new(),
                }),
            }),
        };
        if let Some(warning) = startup_warning {
            app.message(warning, true);
        }
        // The installer helper must keep the staged Setup until the silent
        // install finishes, so leftovers from a completed or aborted update
        // move into the quarantine folder here, with the path reported.
        match crate::update::reconcile_update_staging(app.paths()) {
            Ok(Some(folder)) => app.message(
                crate::i18n::ui_format!(
                    "Önceki güncelleme dosyası karantinaya taşındı:\n{0}",
                    "The previous update file was moved to quarantine:\n{0}",
                    folder.display()
                ),
                false,
            ),
            Ok(None) => {}
            Err(error) => app.message(
                crate::i18n::ui_format!(
                    "Güncelleme klasörü uzlaştırılamadı: {error:#}",
                    "The update folder could not be reconciled: {error:#}",
                    error = error
                ),
                true,
            ),
        }
        if let Some(error) = log_error {
            app.message(
                crate::i18n::ui_format!(
                    "Olay günlüğü başlatılamadı: {error:#}",
                    "The event log could not be started: {error:#}",
                    error = error
                ),
                true,
            );
        }
        Ok(app)
    }
    pub fn paths(&self) -> &AppPaths {
        &self.inner.paths
    }
    /// Asks the main window to exit, as `Action::Quit` does, for the app itself: an update that
    /// this exit installs stays.
    pub(crate) fn request_quit(&self) {
        self.inner
            .ui
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .quit_requested = true;
    }
    pub(crate) fn updates(&self) -> &crate::update::UpdateState {
        &self.inner.updates
    }
    /// Whether the computer shuts down or the user signs out, also when only a completion action
    /// has asked for it so far.
    pub(crate) fn computer_shuts_down(&self) -> bool {
        crate::update::session_ending() || self.inner.engine.computer_shuts_down()
    }
    pub(crate) fn quit_requested(&self) -> bool {
        self.inner
            .ui
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .quit_requested
    }
    /// Session-level "embed no subtitles" preference, shared with the popup's
    /// equivalent setting.
    pub(crate) fn subtitle_none(&self) -> bool {
        self.inner
            .ui
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .subtitle_none
    }
    pub(crate) fn set_subtitle_none(&self, value: bool) {
        self.inner
            .ui
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .subtitle_none = value;
    }
    pub fn snapshot(&self) -> AppSnapshot {
        let engine = self.inner.engine.snapshot();
        let ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
        AppSnapshot {
            total_jobs: engine.jobs.len(),
            jobs: engine.jobs,
            revision: engine.revision,
            warning: engine.warning,
            next_offset: None,
            settings: engine.settings,
            completion_countdown: engine.completion_countdown,
            completion_events: engine.completion_events,
            shutdown_when_done: engine.shutdown_when_done,
            hold: engine.hold,
            media: ui.media.clone(),
            media_launch: ui.media_launch.clone(),
            inspecting: ui.inspecting,
            inspect_id: ui.inspect_id.clone(),
            inspect_generation: ui.inspect_token,
            inspect_error: ui.inspect_error.clone(),
            inspect_error_code: ui.inspect_error_code.clone(),
            tools: ui.tools.clone(),
            installing_tools: ui.installing_tools,
            tool_progress: ui.tool_progress.clone(),
            tools_id: ui.tools_id.clone(),
            tools_error: ui.tools_error.clone(),
            messages: ui.messages.clone(),
            show_window_seq: ui.show_window_seq,
            quit_requested: ui.quit_requested,
        }
    }
    /// One page of the list, or of the jobs in `ids` when it names any.
    pub(crate) fn snapshot_page(&self, offset: usize, limit: usize, ids: &[String]) -> AppSnapshot {
        let mut snapshot = self.snapshot();
        let listed: Vec<&Job> = snapshot
            .jobs
            .iter()
            .filter(|job| ids.is_empty() || ids.contains(&job.id))
            .collect();
        let total = listed.len();
        let end = offset.saturating_add(limit.min(500)).min(total);
        let page = listed.get(offset..end).unwrap_or_default();
        let page: Vec<Job> = page.iter().map(|job| (*job).clone()).collect();
        snapshot.jobs = Arc::new(page);
        snapshot.next_offset = (end < total).then_some(end);
        snapshot.total_jobs = total;
        snapshot
    }
    pub fn dispatch(&self, action: Action) -> Result<()> {
        self.dispatch_result(action).map(|_| ())
    }
    /// Takes the jobs whose download window a browser hand-over asked for.
    pub(crate) fn take_job_views(&self) -> Vec<String> {
        let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut ui.job_views)
    }
    /// Keeps a browser hand-over for its New download window, once however often it is sent.
    /// Returns the job when one was made of it already or the user chose one for it.
    fn ask_about(&self, request: &AddRequest) -> Result<Option<String>> {
        self.inner.engine.preview(request)?;
        let same = |other: &AddRequest| other.request_id == request.request_id;
        let snapshot = self.inner.engine.snapshot();
        let origin = crate::gui::foreground_monitor();
        let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
        let answer = request
            .request_id
            .as_deref()
            .and_then(|id| Some(ui.answered(id, &snapshot.jobs)?.1));
        if let Some(job) = answer.or_else(|| snapshot.jobs.iter().find(|job| same(&job.request))) {
            return Ok(Some(job.id.clone()));
        }
        ui.refused_asks
            .retain(|id| request.request_id.as_ref() != Some(id));
        let closing = |id: &String| ui.closing_asks.contains(id);
        if !ui.browser_asks.iter().any(|(other, _)| same(other))
            && !request.request_id.as_ref().is_some_and(closing)
        {
            ui.browser_asks.push((request.clone(), origin));
        }
        Ok(None)
    }
    /// The oldest browser hand-over that waits for its New download window, and the monitor the
    /// browser was on.
    pub(crate) fn browser_ask(&self) -> Option<(AddRequest, Option<[i32; 4]>)> {
        let ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
        ui.browser_asks.first().cloned()
    }
    /// The user wants the download `job_id`, which is in the list already, for the browser
    /// hand-over `request_id`. The extension hears of that download from now on, or of a refusal
    /// when that download brings no file.
    pub(crate) fn answer_browser_ask(&self, request_id: &str, job_id: &str) {
        let snapshot = self.inner.engine.snapshot();
        let chosen = snapshot.jobs.iter().find(|job| job.id == job_id);
        let Some(answer) = chosen.and_then(|job| AnsweredAsk::new(request_id, job)) else {
            return;
        };
        let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
        ui.answered_asks.push(answer);
        // The extension asks about at most 100 of its downloads.
        if ui.answered_asks.len() > 100 {
            ui.answered_asks.remove(0);
        }
    }
    /// The New download window of a browser hand-over has closed. When it added no job, the
    /// extension learns that the download was refused and leaves it to the browser.
    pub(crate) fn end_browser_ask(&self, request_id: Option<&str>) {
        let Some(request_id) = request_id else {
            return;
        };
        let snapshot = self.inner.engine.snapshot();
        let added = AddJobStatus::of(&snapshot.jobs, request_id).found;
        let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
        ui.browser_asks
            .retain(|(request, _)| request.request_id.as_deref() != Some(request_id));
        ui.closing_asks.retain(|id| id != request_id);
        if !added && ui.answered(request_id, &snapshot.jobs).is_none() {
            ui.refused_asks.push(request_id.to_owned());
            // The extension asks about at most 100 of its downloads.
            if ui.refused_asks.len() > 100 {
                ui.refused_asks.remove(0);
            }
        }
    }
    /// As `end_browser_ask`, for a window that closed while the thread `adding` was adding its
    /// download: only the end of that thread tells whether there is a job.
    pub(crate) fn end_browser_ask_after(
        &self,
        request_id: Option<&str>,
        adding: std::thread::JoinHandle<()>,
    ) {
        let Some(request_id) = request_id.map(str::to_owned) else {
            return;
        };
        {
            let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
            ui.browser_asks
                .retain(|(request, _)| request.request_id.as_ref() != Some(&request_id));
            ui.closing_asks.push(request_id.clone());
        }
        let app = self.clone();
        std::thread::spawn(move || {
            let _ = adding.join();
            app.end_browser_ask(Some(&request_id));
        });
    }
    /// What became of the hand-over `request_id`: a job, a window that still waits for the user, or
    /// a refusal.
    fn add_status(&self, jobs: &[Job], request_id: &str) -> AddJobStatus {
        let mut status = AddJobStatus::of(jobs, request_id);
        if !status.found {
            let ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((answer, job)) = ui.answered(request_id, jobs) {
                return answer.status(job);
            }
            let waits = ui
                .browser_asks
                .iter()
                .any(|(request, _)| request.request_id.as_deref() == Some(request_id))
                || ui.closing_asks.iter().any(|id| id == request_id);
            if !waits && ui.refused_asks.iter().any(|id| id == request_id) {
                status.state = Some(JobState::Failed);
            }
            status.found = waits || status.state.is_some();
        }
        status
    }
    /// The folder a new download goes to unless the user chooses another.
    pub(crate) fn folder_for(&self, request: &AddRequest) -> std::path::PathBuf {
        self.inner
            .engine
            .preview(request)
            .unwrap_or_else(|_| self.inner.engine.snapshot().settings.download_dir)
    }
    /// Takes the page whose links the browser handed over, and the monitor the browser is on.
    pub(crate) fn take_page_links(&self) -> Option<(PageLinks, Option<[i32; 4]>)> {
        let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
        ui.page_links.take()
    }
    /// Ends a browser handoff once its picker closes, so the next click starts fresh.
    pub(crate) fn clear_media_launch(&self, launch_seq: u64) {
        let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
        if ui
            .media_launch
            .as_ref()
            .is_some_and(|launch| launch.seq == launch_seq)
        {
            ui.media_launch = None;
        }
    }
    /// Starts one media analysis. A browser handoff also records the launch its
    /// native picker opens from, and repeating that launch only raises the
    /// picker: no second analysis and no second window.
    fn begin_inspection(
        &self,
        mut request: InspectRequest,
        launch: Option<(String, Box<AddRequest>, bool)>,
    ) -> Result<()> {
        if !self
            .inner
            .engine
            .snapshot()
            .settings
            .usage_modes
            .allows_inspection()
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Video ve ses inceleme kullanım amacınızda kapalı.",
                    "Video and audio inspection is disabled for your usage purpose."
                )
            );
        }
        validate_url(&request.url, true)?;
        validate_headers(&request.headers)?;
        let request_id = request
            .request_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if request_id.is_empty() || request_id.len() > 128 {
            bail!(
                "{}",
                crate::i18n::ui("Geçersiz istek kimliği", "Invalid request id")
            );
        }
        request.request_id = Some(request_id.clone());
        let control = TransferControl::default();
        // Identity of this analysis, readable after the guard is dropped.
        let inspect_token: u64;
        {
            let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
            match &launch {
                // The launch is still current: raise its picker, keep its analysis.
                Some((launch_id, ..)) => {
                    if let Some(current) = ui.media_launch.as_mut() {
                        if current.id == *launch_id {
                            current.raise_seq = current.raise_seq.wrapping_add(1);
                            return Ok(());
                        }
                    }
                }
                None if ui.inspect_id.as_deref() == Some(request_id.as_str()) => return Ok(()),
                None => {}
            }
            // A background refresh of an installed toolchain keeps the current tools
            // usable; only a missing toolchain has to finish installing first.
            if ui.installing_tools && !ui.tools.iter().all(|tool| tool.installed) {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Önce medya araçlarının kurulmasını bekleyin.",
                        "Wait for the media tools installation to finish first."
                    )
                );
            }
            if let Some(previous) = ui.inspect_control.take() {
                previous.cancel();
            }
            ui.inspecting = true;
            ui.inspect_id = Some(request_id.clone());
            ui.inspect_token = ui.inspect_token.wrapping_add(1);
            inspect_token = ui.inspect_token;
            ui.inspect_error = None;
            ui.inspect_error_code = None;
            ui.inspect_control = Some(control.clone());
            ui.media = None;
            match launch {
                Some((launch_id, launch_request, session_consent)) => {
                    ui.launch_seq = ui.launch_seq.wrapping_add(1);
                    let seq = ui.launch_seq;
                    ui.media_launch = Some(MediaLaunch {
                        id: launch_id,
                        request: *launch_request,
                        session_consent,
                        seq,
                        raise_seq: 0,
                        // The browser that handed this off owns the foreground
                        // now; the picker belongs on that monitor.
                        origin: crate::gui::foreground_monitor(),
                    });
                }
                // A plain inspection replaces whatever handoff was current; its
                // picker closes when it notices the changed selection.
                None => ui.media_launch = None,
            }
        }
        let governor = self.inner.engine.network_governor();
        let app = self.clone();
        std::thread::Builder::new()
            .name("media-inspect".into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    media::inspect_controlled(app.paths(), &request, &control, &governor)
                }));
                let result = outcome.unwrap_or_else(|panic| {
                    crate::logging::record(crate::logging::Event::panic(
                        "inspect.panic",
                        panic.as_ref(),
                    ));
                    Err(anyhow::anyhow!(
                        "{}",
                        crate::i18n::ui(
                            "Medya analizi beklenmeyen bir hatayla durdu.",
                            "Media analysis stopped because of an unexpected error."
                        )
                    ))
                });
                let text = {
                    let mut ui = app.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
                    if ui.inspect_token != inspect_token {
                        // A newer analysis owns the result state; this worker is
                        // stale even when its request id was reused.
                        return;
                    }
                    if ui.inspect_id.as_deref() != Some(request_id.as_str()) {
                        return;
                    }
                    ui.inspecting = false;
                    ui.inspect_control = None;
                    match result {
                        Ok(info) => {
                            let text = crate::i18n::ui_format!(
                                "Medya bulundu: {0}",
                                "Media found: {0}",
                                info.title
                            );
                            ui.media = Some(info);
                            (text.clone(), text, false)
                        }
                        Err(error) => {
                            let code =
                                crate::error_codes::code_of(&error).map(|code| code.to_string());
                            let (text, logged) = analysis_failure_texts(&error, &request);
                            let text = crate::logging::sanitize(&text);
                            ui.inspect_error = Some(text.clone());
                            ui.inspect_error_code = code;
                            (text, logged, true)
                        }
                    }
                };
                app.message_logged_as(&text.0, &text.1, text.2);
            })
            .inspect_err(|_error| {
                let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
                if ui.inspect_token == inspect_token {
                    ui.inspecting = false;
                }
            })?;
        Ok(())
    }
    pub(crate) fn network_governor(&self) -> crate::network::NetworkGovernor {
        self.inner.engine.network_governor()
    }
    /// Persists settings without a user-visible reply path. Used by the
    /// background updater for its check-stamp and skip-version bookkeeping.
    pub(crate) fn update_settings_quiet(&self, settings: Settings) -> Result<()> {
        self.inner.engine.update_settings(settings)
    }
    pub(crate) fn dispatch_result(
        &self,
        mut action: Action,
    ) -> Result<crate::model::CommandResult> {
        match action {
            // Another program asks: a Setup, winget or an uninstall. It counts during an exit too.
            Action::Quit => {
                self.inner.updates.withdraw();
                self.request_quit();
                return Ok(crate::model::CommandResult::default());
            }
            Action::ShowWindow | Action::Status => {
                crate::update::report_install_failure(self.paths());
            }
            _ => {}
        }
        let result = (|| {
            if self.inner.shutdown.load(Ordering::Acquire) {
                bail!(
                    "{}",
                    crate::i18n::ui("Uygulama kapanıyor", "The application is shutting down")
                );
            }
            let mut result = crate::model::CommandResult::default();
            let browser = matches!(action, Action::BrowserAdd { .. });
            match &mut action {
                Action::Add { request } | Action::BrowserAdd { request } => {
                    validate_url(&request.url, false)?;
                    if let Some(original) = &request.original_url {
                        validate_url(original, false)?;
                    }
                    if browser
                        && request.starts_now()
                        && self.inner.engine.snapshot().settings.ask_browser_downloads
                    {
                        request
                            .request_id
                            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
                        result.request_id = request.request_id.clone();
                        result.job_ids.extend(self.ask_about(request)?);
                        return Ok(result);
                    }
                    result.request_id = request.request_id.clone();
                    result.job_ids = self.inner.engine.add(request.clone())?;
                    if let [id] = result.job_ids.as_slice() {
                        if browser && request.starts_now() {
                            let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
                            ui.job_views.push(id.clone());
                        }
                    }
                    self.message(downloads_added_text(result.job_ids.len()), false);
                    return Ok(result);
                }
                Action::Inspect { request } => {
                    let id = request
                        .request_id
                        .get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
                    result.request_id = Some(id.clone());
                }
                Action::BrowserMedia { launch_id, .. } => {
                    result.request_id = Some(launch_id.clone());
                }
                Action::InstallTools { request_id, .. } => {
                    let id = request_id.get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
                    result.request_id = Some(id.clone());
                }
                Action::Log { request } => {
                    crate::validation::validate_relay_events(&request.events)?;
                    let (accepted, rejected) = self.record_relay_events(&request.events);
                    result.log = Some(LogReceipt { accepted, rejected });
                    return Ok(result);
                }
                Action::Diagnose { hours } => {
                    let hours = hours.unwrap_or(24).clamp(1, 24 * 30) as i64;
                    result.diagnose = Some(crate::diagnose::summary(self.paths(), hours)?);
                    return Ok(result);
                }
                Action::Capabilities => {
                    let snapshot = self.inner.engine.snapshot();
                    result.capabilities = Some(Capabilities {
                        protocol: 2,
                        capability_version: CAPABILITY_VERSION,
                        usage_modes: snapshot.settings.usage_modes,
                        onboarding_version: snapshot.settings.onboarding_version,
                        settings_revision: snapshot.settings.settings_revision,
                        source_refresh_jobs: snapshot
                            .jobs
                            .iter()
                            .filter(|job| job.state == JobState::AwaitingSource)
                            .filter_map(|job| {
                                let page = job
                                    .request
                                    .source_identity
                                    .as_ref()
                                    .map(|identity| identity.page_url.as_str())
                                    .or(job.request.page_url.as_deref())?;
                                Some(SourceRefreshSummary {
                                    id: job.id.clone(),
                                    page_url: public_page_url(page)?,
                                    title: job.name.clone(),
                                })
                            })
                            .collect(),
                        site_entries: snapshot.settings.site_entries,
                        browser_takeover: snapshot.settings.browser_takeover,
                        takeover_extensions: Some(
                            snapshot
                                .settings
                                .takeover_extensions
                                .iter()
                                .map(|extension| extension.to_ascii_lowercase())
                                .collect(),
                        ),
                        takeover_excluded_hosts: Some(
                            snapshot
                                .settings
                                .takeover_excluded_hosts
                                .iter()
                                .filter_map(|host| crate::network::canonical_host_name(host))
                                .collect(),
                        ),
                        add_status: true,
                        page_links: true,
                        cross_site_partitions: true,
                        completed_jobs: snapshot
                            .jobs
                            .iter()
                            .filter(|job| job.state == JobState::Completed)
                            .count() as u64,
                        language: crate::i18n::code_of(&snapshot.settings.ui_language).to_owned(),
                    });
                    return Ok(result);
                }
                Action::AddStatus { request_ids } => {
                    let jobs = self.inner.engine.snapshot().jobs;
                    result.add_status = Some(
                        request_ids
                            .iter()
                            .map(|request_id| self.add_status(&jobs, request_id))
                            .collect(),
                    );
                    return Ok(result);
                }
                Action::BeginSourceRefresh { id } => {
                    result.source_refresh = Some(self.inner.engine.begin_source_refresh(id)?);
                    return Ok(result);
                }
                Action::CompleteSourceRefresh {
                    id,
                    token,
                    request,
                    restart,
                } => {
                    let mut request = (**request).clone();
                    // It led to the address that this one replaces.
                    request.original_url = None;
                    self.inner
                        .engine
                        .complete_source_refresh(id, token, request, *restart)?;
                    return Ok(result);
                }
                Action::CreateQueue { name } => {
                    result
                        .queue_ids
                        .push(self.inner.engine.create_queue(name.clone())?);
                    return Ok(result);
                }
                Action::RenameQueue { id, name } => {
                    self.inner.engine.rename_queue(id.clone(), name.clone())?;
                    return Ok(result);
                }
                Action::DeleteQueue { id } => {
                    self.inner.engine.delete_queue(id.clone())?;
                    return Ok(result);
                }
                Action::MoveToQueue { ids, queue_id } => {
                    self.inner
                        .engine
                        .move_to_queue(ids.clone(), queue_id.clone())?;
                    return Ok(result);
                }
                Action::UpdateQueuePolicy { queue } => {
                    self.inner.engine.update_queue_policy(queue.clone())?;
                    return Ok(result);
                }
                Action::CancelCompletionAction { queue_id } => {
                    self.inner
                        .engine
                        .cancel_completion_action(queue_id.clone())?;
                    return Ok(result);
                }
                Action::RunSynchronization { id } => {
                    self.inner.engine.run_synchronization(id.clone())?;
                    return Ok(result);
                }
                Action::CrawlSite { request } => {
                    let crawl = self.scan_site(request.clone())?;
                    result.request_id = Some(crawl.request_id.clone());
                    result.crawl = Some(crawl);
                    return Ok(result);
                }
                Action::AddCrawlCandidates {
                    request_id,
                    candidate_ids,
                    queue_id,
                    directory,
                } => {
                    result.job_ids = self.add_crawl_candidates(
                        request_id,
                        candidate_ids,
                        queue_id.clone(),
                        directory.clone(),
                    )?;
                    return Ok(result);
                }
                Action::BrowserTransfer { command } => {
                    result.browser_transfer = Some(crate::browser_transfer::dispatch(
                        self.paths(),
                        &self.inner.engine,
                        command.clone(),
                    )?);
                    return Ok(result);
                }
                _ => {}
            }
            self.dispatch_inner(action)?;
            Ok(result)
        })();
        if let Err(error) = &result {
            self.message(format!("{error:#}"), !error.is::<ScanStopped>());
        }
        result
    }
    fn dispatch_inner(&self, action: Action) -> Result<()> {
        if self.inner.shutdown.load(Ordering::Acquire) {
            bail!(
                "{}",
                crate::i18n::ui("Uygulama kapanıyor", "The application is shutting down")
            );
        }
        match action {
            // Result-producing actions and the quit are handled by `dispatch_result`.
            Action::Log { .. } | Action::Diagnose { .. } | Action::Quit => {}
            Action::Capabilities
            | Action::AddStatus { .. }
            | Action::BeginSourceRefresh { .. }
            | Action::CompleteSourceRefresh { .. }
            | Action::CreateQueue { .. }
            | Action::RenameQueue { .. }
            | Action::DeleteQueue { .. }
            | Action::MoveToQueue { .. }
            | Action::UpdateQueuePolicy { .. }
            | Action::CancelCompletionAction { .. }
            | Action::RunSynchronization { .. }
            | Action::CrawlSite { .. }
            | Action::AddCrawlCandidates { .. }
            | Action::BrowserAdd { .. }
            | Action::BrowserTransfer { .. } => {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Bu eylem sonuçlu komut yolundan çağrılmalı.",
                        "This action must be called through the result-producing command path."
                    )
                )
            }
            Action::Status => {}
            Action::StatusPage { limit, .. } => {
                if limit == 0 || limit > 500 {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Sayfa büyüklüğü 1–500 olmalı",
                            "Page size must be between 1 and 500"
                        )
                    );
                }
            }
            Action::ToolsStatus { request_id } => {
                let ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
                if ui.tools_id.as_deref() != Some(request_id.as_str()) {
                    bail!(
                        "{}",
                        crate::i18n::ui("Araç işlemi değişti", "The tools operation changed")
                    )
                }
            }
            Action::Add { request } => {
                validate_url(&request.url, false)?;
                let count = self.inner.engine.add(request)?.len();
                self.message(downloads_queued_text(count), false);
            }
            Action::Pause { id } => self.inner.engine.pause(&id)?,
            Action::Resume { id } => self.inner.engine.resume(&id)?,
            Action::Remove { id, delete_file } => self.inner.engine.remove(&id, delete_file)?,
            Action::PauseJobs { ids } => self.inner.engine.pause_jobs(ids)?,
            Action::ResumeJobs { ids } => self.inner.engine.resume_jobs(ids)?,
            Action::RemoveJobs { ids, delete_file } => {
                self.inner.engine.remove_jobs(ids, delete_file)?
            }
            Action::SetShutdownWhenDone { enabled } => {
                self.inner.engine.set_shutdown_when_done(enabled)?
            }
            Action::PauseAll => self.inner.engine.pause_all()?,
            Action::SetSpeedLimit { ids, kib } => self.inner.engine.set_speed_limit(ids, kib)?,
            Action::Reorder { ids, top } => self.inner.engine.reorder(ids, top)?,
            Action::MoveBefore { ids, target } => self.inner.engine.move_before(ids, target)?,
            Action::StartNow { id } => self.inner.engine.start_now(&id)?,
            Action::FinishRecording { id } => self.inner.engine.finish_recording(&id)?,
            Action::SetOpenWhenDone { id, value } => {
                self.inner.engine.set_open_when_done(&id, value)?
            }
            Action::Rename { id, name } => self.inner.engine.rename(&id, &name)?,
            Action::ChangeFolder { ids, folder } => {
                self.inner.engine.change_folder(ids, &folder)?
            }
            Action::RetryFailed => self.inner.engine.retry_failed()?,
            Action::ResumeAll => self.inner.engine.resume_all()?,
            Action::ClearCompleted => self.inner.engine.clear_completed()?,
            Action::SetSettings { settings } => {
                validate_settings(&settings)?;
                let log_level = crate::logging::Level::parse(&settings.logging_level)
                    .unwrap_or(crate::logging::Level::Detailed);
                let logging_hosts = settings.logging_hosts;
                std::fs::create_dir_all(&settings.download_dir).context(crate::i18n::ui(
                    "İndirme klasörü oluşturulamadı",
                    "The download directory could not be created",
                ))?;
                let previous = self.inner.engine.snapshot().settings;
                let changed = previous.start_with_windows != settings.start_with_windows;
                if changed {
                    install::set_autostart(self.paths(), settings.start_with_windows)?;
                }
                let ui_language = settings.ui_language.clone();
                if let Err(error) = self.inner.engine.update_settings(settings) {
                    if changed {
                        if let Err(rollback) =
                            install::set_autostart(self.paths(), previous.start_with_windows)
                        {
                            let detail = format!(
                                "The autostart setting could not be rolled back: {rollback:#}"
                            );
                            crate::logging::record(
                                crate::logging::Event::warn("app.autostart_rollback")
                                    .detail(detail),
                            );
                        }
                    }
                    return Err(error);
                }
                // The language switch applies to the running session at once;
                // the next start reads it back from the store.
                crate::i18n::set_language(&ui_language);
                crate::logging::reconfigure(log_level, logging_hosts);
                self.message(
                    crate::i18n::ui("Ayarlar kaydedildi.", "Settings saved.").into(),
                    false,
                );
            }
            Action::InspectStatus { request_id } => {
                let ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
                if ui.inspect_id.as_deref() != Some(request_id.as_str()) {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Kaynak seçimi değişti. Kaynağı yeniden seçin.",
                            "The source selection changed. Select the source again."
                        )
                    );
                }
            }
            Action::Inspect { request } => {
                self.begin_inspection(request, None)?;
            }
            Action::BrowserMedia {
                launch_id,
                request,
                session_consent,
            } => {
                if launch_id.is_empty() || launch_id.len() > 128 {
                    bail!(
                        "{}",
                        crate::i18n::ui("Geçersiz istek kimliği", "Invalid request id")
                    );
                }
                let inspection = InspectRequest {
                    url: request.url.clone(),
                    request_id: None,
                    headers: request.headers.clone(),
                    session_cookies: request.session_cookies.clone(),
                    referer: request.referer.clone(),
                    page_url: request.page_url.clone(),
                    top_page_url: request.top_page_url.clone(),
                    playlist: request.playlist,
                    live_from_start: false,
                };
                self.begin_inspection(inspection, Some((launch_id, request, session_consent)))?;
            }
            Action::InstallTools {
                force_update,
                automatic,
                request_id,
            } => {
                let request_id = request_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                if request_id.is_empty() || request_id.len() > 128 {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Geçersiz araç işlem kimliği",
                            "Invalid tools operation id"
                        )
                    );
                }
                if self
                    .inner
                    .engine
                    .snapshot()
                    .jobs
                    .iter()
                    .any(|job| job.state.is_active() && job.request.kind != DownloadKind::File)
                {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Video/ses desteğini değiştirmeden önce etkin indirmeleri duraklatın.",
                            "Pause active downloads before changing video/audio support."
                        )
                    );
                }
                let tools_control = TransferControl::default();
                // An automatic refresh of a working set shows no progress and no result.
                let quiet = automatic && tools::status(self.paths()).iter().all(|t| t.installed);
                let last_error;
                {
                    let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
                    if ui.installing_tools {
                        bail!(
                            "{}",
                            crate::i18n::ui(
                                "Video/ses desteği zaten hazırlanıyor.",
                                "Video/audio support is already being prepared."
                            )
                        );
                    }
                    if ui.inspecting {
                        bail!(
                            "{}",
                            crate::i18n::ui(
                                "Önce medya analizinin bitmesini bekleyin.",
                                "Wait for the media analysis to finish first."
                            )
                        );
                    }
                    ui.tools_id = Some(request_id);
                    last_error = ui.tools_error.take();
                    ui.installing_tools = true;
                    ui.tools_control = Some(tools_control.clone());
                    ui.tool_progress = (!quiet).then(|| ToolProgress {
                        message: crate::i18n::ui(
                            "Yayın bilgileri kontrol ediliyor…",
                            "Checking release information…",
                        )
                        .into(),
                        ..Default::default()
                    });
                }
                let governor = self.inner.engine.network_governor();
                let app = self.clone();
                std::thread::Builder::new()
                    .name("media-tools".into())
                    .spawn(move || {
                        let outcome =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                tools::ensure(
                                    app.paths(),
                                    force_update,
                                    automatic,
                                    &governor,
                                    &tools_control,
                                    &mut |progress| {
                                        if quiet {
                                            return;
                                        }
                                        app.inner
                                            .ui
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .tool_progress = Some(progress);
                                    },
                                )
                            }));
                        let result = outcome.unwrap_or_else(|panic| {
                            crate::logging::record(crate::logging::Event::panic(
                                "tools.panic",
                                panic.as_ref(),
                            ));
                            Err(anyhow::anyhow!(
                                "{}",
                                crate::i18n::ui(
                                    "Video/ses desteği hazırlığı beklenmeyen bir hatayla durdu.",
                                    "Video/audio setup stopped because of an unexpected error."
                                )
                            ))
                        });
                        let text = {
                            let mut ui = app.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
                            ui.installing_tools = false;
                            ui.tools_control = None;
                            ui.tools = tools::status(app.paths());
                            match result {
                                Ok(installed) if quiet => {
                                    ui.tools = installed;
                                    return;
                                }
                                Ok(installed) => {
                                    ui.tools = installed;
                                    ui.tool_progress = Some(ToolProgress {
                                        message: crate::i18n::ui(
                                            "Video ve ses desteği hazır.",
                                            "Video and audio support is ready.",
                                        )
                                        .into(),
                                        ..Default::default()
                                    });
                                    (
                                        crate::i18n::ui(
                                            "Video ve ses desteği hazır.",
                                            "Video and audio support is ready.",
                                        )
                                        .into(),
                                        false,
                                    )
                                }
                                Err(error) => {
                                    let text = media_support_failure_text(&error);
                                    ui.tools_error = Some(text.clone());
                                    // The hourly attempts of a PC without a connection report
                                    // the same failure once.
                                    if automatic && last_error.as_ref() == Some(&text) {
                                        return;
                                    }
                                    (text, true)
                                }
                            }
                        };
                        app.message(text.0, text.1);
                    })
                    .inspect_err(|_error| {
                        let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
                        ui.installing_tools = false;
                        ui.tools_control = None;
                    })?;
            }
            Action::OpenFolder { id } => {
                let snapshot = self.inner.engine.snapshot();
                let folder = if let Some(id) = id {
                    let job = snapshot
                        .jobs
                        .iter()
                        .find(|job| job.id == id)
                        .context(crate::i18n::ui("İndirme bulunamadı", "Download not found"))?;
                    if job.path.is_dir() {
                        job.path.clone()
                    } else {
                        job.path
                            .parent()
                            .context(crate::i18n::ui(
                                "İndirme klasörü bulunamadı",
                                "Download directory not found",
                            ))?
                            .to_path_buf()
                    }
                } else {
                    snapshot.settings.download_dir
                };
                std::fs::create_dir_all(&folder)?;
                open_path(&folder)?;
            }
            Action::OpenFile { id } => {
                let snapshot = self.inner.engine.snapshot();
                let job = snapshot
                    .jobs
                    .iter()
                    .find(|job| job.id == id)
                    .context(crate::i18n::ui("İndirme bulunamadı", "Download not found"))?;
                if job.state != JobState::Completed || !job.path.is_file() {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Yalnızca tamamlanmış ve diskte bulunan bir dosya açılabilir.",
                            "Only a completed file that exists on disk can be opened."
                        )
                    );
                }
                open_path(&job.path)?;
            }
            Action::ExportDiagnostics => {
                let snapshot = self.snapshot();
                let jobs = snapshot.jobs.iter().map(diagnostic_job).collect::<Vec<_>>();
                let sites = job_sites(&snapshot.jobs);
                let app = self.clone();
                std::thread::Builder::new()
                    .name("diagnostics".into())
                    .spawn(move || {
                        let package = crate::diagnose::package(app.paths(), &jobs, &sites, 24);
                        match package {
                            Ok(package) => {
                                app.message(
                                    crate::i18n::ui_format!(
                                        "Teşhis paketi hazır. Klasör: {0} · ZIP: {1}",
                                        "Diagnostic package ready. Folder: {0} · ZIP: {1}",
                                        package.folder.display(),
                                        package.zip.display()
                                    ),
                                    false,
                                );
                                if let Err(error) = open_path(&package.folder) {
                                    app.message(format!("{error:#}"), true);
                                }
                            }
                            Err(error) => app.message(
                                crate::i18n::ui_format!(
                                    "Teşhis paketi oluşturulamadı: {e:#}",
                                    "The diagnostic package could not be created: {e:#}",
                                    e = error
                                ),
                                true,
                            ),
                        }
                    })?;
            }
            Action::Report { job_id } => {
                let snapshot = self.snapshot();
                let (message, code, job_id, job_name, request) =
                    match job_id {
                        Some(id) => {
                            let job = snapshot.jobs.iter().find(|job| job.id == id).with_context(
                                || {
                                    crate::i18n::ui_format!(
                                        "İndirme bulunamadı: {id}",
                                        "Download not found: {id}",
                                        id = id
                                    )
                                },
                            )?;
                            (
                                job.error.clone().unwrap_or_default(),
                                job.error
                                    .as_deref()
                                    .and_then(crate::error_codes::from_text)
                                    .map(|code| code.to_string()),
                                Some(job.id.clone()),
                                Some(job.name.clone()),
                                job.request.clone(),
                            )
                        }
                        None => {
                            let ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
                            let launch = ui.media_launch.clone();
                            let message = ui.inspect_error.clone().unwrap_or_default();
                            let code = ui.inspect_error_code.clone();
                            drop(ui);
                            let Some(launch) = launch else {
                                bail!(
                                    "{}",
                                    crate::i18n::ui(
                                        "Bildirilecek bir hata bulunamadı",
                                        "No failure was found to report"
                                    )
                                );
                            };
                            (
                                message,
                                code,
                                None,
                                launch.request.filename.clone().or_else(|| {
                                    Some(crate::i18n::ui("Medya analizi", "Media analysis").into())
                                }),
                                launch.request,
                            )
                        }
                    };
                if message.trim().is_empty() {
                    bail!(
                        "{}",
                        crate::i18n::ui(
                            "Bildirilecek bir hata bulunamadı",
                            "No failure was found to report"
                        )
                    );
                }
                // The page a failure came from: a picker-queued media job keeps it
                // in its source identity, a browser handoff in the request. Either
                // way the report stores the redacted address, and only that one is
                // ever read back.
                let site_url = request
                    .source_identity
                    .as_ref()
                    .map(|identity| identity.page_url.as_str())
                    .filter(|value| !value.is_empty())
                    .or_else(|| {
                        request
                            .page_url
                            .as_deref()
                            .filter(|value| !value.is_empty())
                    })
                    .map(|value| {
                        public_page_url(value).unwrap_or_else(|| crate::logging::sanitize(value))
                    });
                let jobs = snapshot.jobs.iter().map(diagnostic_job).collect::<Vec<_>>();
                let mut sites = job_sites(&snapshot.jobs);
                sites.extend(request_sites(&request));
                // The report may have to read the page itself, so it runs off
                // the window thread: a click must never freeze the interface,
                // and the folder opens when the files are written.
                let app = self.clone();
                let paths = self.paths().clone();
                let handoff_html = request.page_html.clone();
                std::thread::Builder::new()
                    .name("failure-report".into())
                    .spawn(move || {
                        let (page_html, page_html_source, page_html_status) = match handoff_html {
                            Some(html) => (Some(html.to_string()), Some("handoff"), None),
                            None => match site_url.as_deref().and_then(|url| {
                                crate::diagnose::fetch_page_markup(
                                    &app.inner.engine.network_governor(),
                                    url,
                                )
                            }) {
                                Some(page) => (Some(page.html), Some("desktop"), Some(page.status)),
                                None => (None, None, None),
                            },
                        };
                        let context = crate::diagnose::ReportContext {
                            code,
                            message,
                            job_id,
                            job_name,
                            site_url,
                            page_title: None,
                            page_html,
                            page_html_source,
                            page_html_status,
                        };
                        match crate::diagnose::report(&paths, &jobs, &sites, 24, &context) {
                            Ok(package) => {
                                app.message(
                                    crate::i18n::ui_format!(
                                        "Hata raporu hazır. Klasör: {0} · ZIP: {1}",
                                        "Failure report ready. Folder: {0} · ZIP: {1}",
                                        package.folder.display(),
                                        package.zip.display()
                                    ),
                                    false,
                                );
                                if let Err(error) = open_path(&package.folder) {
                                    app.message(
                                        crate::i18n::ui_format!(
                                            "Rapor klasörü açılamadı: {error:#}",
                                            "The report folder could not be opened: {error:#}",
                                            error = error
                                        ),
                                        true,
                                    );
                                }
                            }
                            Err(error) => app.message(
                                crate::i18n::ui_format!(
                                    "Hata raporu oluşturulamadı: {error:#}",
                                    "The failure report could not be created: {error:#}",
                                    error = error
                                ),
                                true,
                            ),
                        }
                    })
                    .context(crate::i18n::ui(
                        "Hata raporu başlatılamadı",
                        "The failure report could not be started",
                    ))?;
            }
            Action::BrowserSetup => install::open_browser_setup(self.paths())?,
            Action::PageLinks { request } => {
                crate::validation::validate_page_links(&request)?;
                let origin = crate::gui::foreground_monitor();
                let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
                ui.page_links = Some((request, origin));
            }
            Action::ShowWindow => {
                let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
                ui.show_window_seq = ui.show_window_seq.wrapping_add(1);
            }
        }
        Ok(())
    }
    /// Scans a site and keeps the result for `add_crawl_candidates`. A new scan stops the one
    /// that runs, and a stopped scan stores nothing.
    fn scan_site(&self, mut request: SiteCrawlRequest) -> Result<SiteCrawlResult> {
        let id = request
            .request_id
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .clone();
        let control = TransferControl::default();
        {
            let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, running)) = ui.crawl_running.replace((id, control.clone())) {
                running.cancel();
            }
        }
        let outcome = crawl_site(
            request,
            &self.inner.engine.snapshot().settings,
            &self.inner.engine.network_governor(),
            &control,
        );
        let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
        if control.stop_requested() {
            return Err(ScanStopped.into());
        }
        ui.crawl_running = None;
        let crawl = outcome?;
        ui.crawl_session = Some(crawl.clone());
        Ok(crawl)
    }
    /// Stops the site scan that was started under `request_id` if it still runs.
    pub(crate) fn stop_scan(&self, request_id: &str) {
        let ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((id, control)) = &ui.crawl_running {
            if id == request_id {
                control.cancel();
            }
        }
    }
    fn add_crawl_candidates(
        &self,
        request_id: &str,
        candidate_ids: &[String],
        queue_id: Option<String>,
        directory: Option<std::path::PathBuf>,
    ) -> Result<Vec<String>> {
        let session = self
            .inner
            .ui
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .crawl_session
            .clone()
            .context(crate::i18n::ui(
                "Site tarama oturumu bulunamadı",
                "Site-crawl session not found",
            ))?;
        if session.request_id != request_id || session.expires_at < chrono::Utc::now().timestamp() {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Site tarama oturumu değişti veya süresi doldu.",
                    "The site-crawl session changed or expired."
                )
            );
        }
        let selected = candidate_ids
            .iter()
            .collect::<std::collections::BTreeSet<_>>();
        if selected.is_empty() || selected.len() != candidate_ids.len() {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Aday seçimi boş veya yinelenmiş.",
                    "The candidate selection is empty or contains duplicates."
                )
            );
        }
        let mut requests = Vec::with_capacity(selected.len());
        for id in selected {
            let candidate = session
                .candidates
                .iter()
                .find(|candidate| &candidate.id == id)
                .context(crate::i18n::ui(
                    "Seçilen site adayı bu taramaya ait değil",
                    "The selected candidate does not belong to this crawl",
                ))?;
            requests.push(AddRequest {
                url: candidate.url.clone(),
                kind: candidate.kind,
                queue_id: queue_id.clone(),
                directory: directory.clone(),
                request_id: Some(format!("crawl:{}:{}", request_id, candidate.id)),
                page_url: Some(candidate.source_page.clone()),
                ..AddRequest::default()
            });
        }
        self.add_listed(requests, |_| true)
    }
    /// Adds the links the user chose on a page, each as the browser's own link entry would. It
    /// writes every download to the disk, so it does not belong on the window's thread. `go_on` is
    /// asked before each link, with the number of those before it, and ends the work with `false`.
    pub(crate) fn add_page_links(
        &self,
        page_url: &str,
        urls: Vec<String>,
        queue_id: Option<String>,
        directory: Option<std::path::PathBuf>,
        go_on: impl FnMut(usize) -> bool,
    ) -> Result<Vec<String>> {
        let requests = urls
            .into_iter()
            .map(|url| AddRequest {
                url,
                kind: DownloadKind::File,
                queue_id: queue_id.clone(),
                directory: directory.clone(),
                page_url: Some(page_url.to_owned()),
                ..AddRequest::default()
            })
            .collect();
        let added = self.add_listed(requests, go_on);
        if let Err(error) = &added {
            self.message(format!("{error:#}"), true);
        }
        added
    }
    /// Adds the downloads chosen from a list of links. An address the app already has a download
    /// for is left out and counted in the message. `go_on` is as in `add_page_links`.
    fn add_listed(
        &self,
        requests: Vec<AddRequest>,
        mut go_on: impl FnMut(usize) -> bool,
    ) -> Result<Vec<String>> {
        let existing = self.inner.engine.snapshot().jobs;
        let known: std::collections::HashSet<&str> = existing
            .iter()
            .map(|job| job.request.url.as_str())
            .collect();
        let mut jobs = Vec::new();
        let mut skipped = 0usize;
        for (before, request) in requests.into_iter().enumerate() {
            if !go_on(before) {
                break;
            }
            if known.contains(request.url.as_str()) {
                skipped += 1;
                continue;
            }
            jobs.extend(self.inner.engine.add(request)?);
        }
        self.message(crawl_added_text(jobs.len(), skipped), false);
        Ok(jobs)
    }

    pub fn shutdown(&self) {
        if self.inner.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        {
            let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
            ui.quit_requested = true;
            if let Some(control) = ui.inspect_control.take() {
                control.cancel();
            }
            if let Some(control) = ui.tools_control.take() {
                control.cancel();
            }
            if let Some((_, control)) = ui.crawl_running.take() {
                control.cancel();
            }
        }
        self.inner.engine.shutdown();
    }
    /// Records extension events in the session log. A malformed field rejects only its own
    /// event; the batch still lands so one bad entry cannot silence a whole report.
    fn record_relay_events(&self, events: &[crate::model::RelayEvent]) -> (usize, usize) {
        let mut accepted = 0;
        let mut rejected = 0;
        for relayed in events {
            let code = relayed
                .code
                .as_deref()
                .and_then(crate::error_codes::from_text);
            if !crate::logging::valid_event_name(&relayed.event) {
                rejected += 1;
                continue;
            }
            let level = crate::logging::parse_level(relayed.level.as_deref().unwrap_or("info"));
            let mut event = crate::logging::Event::external(relayed.event.clone(), level);
            if let Some(code) = code {
                event = event.code(code);
            }
            if let Some(outcome) = relayed
                .outcome
                .as_deref()
                .and_then(crate::logging::parse_outcome)
            {
                event = event.outcome(outcome);
            }
            if let Some(host) = &relayed.host {
                event = event.host(host.clone());
            }
            if let Some(detail) = &relayed.detail {
                event = event.detail(detail.clone());
            }
            if !HAND_OVER_EVENTS
                .iter()
                .any(|name| relayed.event.starts_with(name))
            {
                event = event.without_site();
            }
            match relayed.job.as_deref() {
                Some(job) if !job.is_empty() => crate::logging::record_job(job, event),
                _ => crate::logging::record(event),
            }
            accepted += 1;
        }
        (accepted, rejected)
    }
    pub(crate) fn message(&self, text: String, error: bool) {
        self.message_logged_as(&text, &text, error);
    }
    /// Tells the user `text` and keeps `logged` of it in the log.
    fn message_logged_as(&self, text: &str, logged: &str, error: bool) {
        let text = crate::logging::sanitize(text);
        let logged = crate::logging::sanitize(logged);
        let code = crate::error_codes::from_text(&text);
        {
            let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
            let id = ui.next_message;
            ui.next_message = ui.next_message.wrapping_add(1);
            ui.messages.push(UserMessage { id, text, error });
            if ui.messages.len() > 80 {
                ui.messages.remove(0);
            }
        }
        match (error, code) {
            (true, Some(code)) => {
                crate::logging::record(crate::logging::Event::failure("app.message", code, logged))
            }
            (true, None) => {
                crate::logging::record(crate::logging::Event::warn("app.message").detail(logged))
            }
            (false, Some(code)) => crate::logging::record(
                crate::logging::Event::info("app.message")
                    .code(code)
                    .outcome(crate::logging::Outcome::Ok)
                    .detail(logged),
            ),
            (false, None) => {
                crate::logging::record(crate::logging::Event::info("app.message").detail(logged))
            }
        }
        self.hint_when_repeated(code);
    }
    /// The same code failing three times in one session earns its registry advice, so the
    /// user is not left guessing after the third identical failure.
    fn hint_when_repeated(&self, code: Option<crate::error_codes::Code>) {
        let Some(code) = code else {
            return;
        };
        use crate::error_codes::Action;
        let advice = match crate::error_codes::definition(code).map(|entry| entry.action) {
            Some(Action::Retry) => crate::i18n::ui(
                "Yeniden deneyin; aynı hata sürerse kaynağı yenileyin",
                "Try again; refresh the source if the same error persists",
            ),
            Some(Action::Refresh) => crate::i18n::ui(
                "Kaynağı yenileyip yeniden deneyin",
                "Refresh the source and try again",
            ),
            Some(Action::OpenApp) => crate::i18n::ui(
                "SSDownload penceresini açıp durumu denetleyin",
                "Open SSDownload and check its status",
            ),
            Some(Action::OpenPage) => crate::i18n::ui(
                "Videoyu sayfada oynatıp yeniden deneyin",
                "Play the video on the page and try again",
            ),
            Some(Action::Settings) => {
                crate::i18n::ui("Ayarları gözden geçirin", "Review the settings")
            }
            Some(Action::Update) => crate::i18n::ui(
                "Uygulamayı ve eklentiyi güncelleyin",
                "Update the application and extension",
            ),
            Some(Action::Unsupported) => crate::i18n::ui(
                "Bu kaynak desteklenmiyor; başka bir kaynak deneyin",
                "This source is not supported; try another source",
            ),
            Some(Action::Report) => crate::i18n::ui(
                "Tanı paketini oluşturup bu hatayı bildirin",
                "Create a diagnostic package and report this error",
            ),
            Some(Action::None) | None => return,
        };
        let count = {
            let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
            let count = ui.error_counts.entry(code.0).or_insert(0);
            *count += 1;
            *count
        };
        if count != 3 {
            return;
        }
        let text = crate::logging::sanitize(&crate::i18n::ui_format!(
            "{code} bu oturumda üç kez tekrarlandı: {advice}",
            "{code} has occurred three times in this session: {advice}",
            advice = advice,
            code = code
        ));
        {
            let mut ui = self.inner.ui.lock().unwrap_or_else(|e| e.into_inner());
            let id = ui.next_message;
            ui.next_message = ui.next_message.wrapping_add(1);
            ui.messages.push(UserMessage {
                id,
                text: text.clone(),
                error: false,
            });
            if ui.messages.len() > 80 {
                ui.messages.remove(0);
            }
        }
        crate::logging::record(
            crate::logging::Event::info("hint.repeat")
                .code(code)
                .detail(text),
        );
    }
}

/// The text of a failed analysis. A site can stop working because the extractor is out of date, so
/// a failure of the extractor names the entry that brings the newest one. A refusal that the
/// site's session may lift says so instead.
///
/// The second text is the one for the log. The advice names the site outside an address, where
/// the log does not find a host it has to hide, so the log gets the failure without it.
fn analysis_failure_texts(error: &anyhow::Error, request: &InspectRequest) -> (String, String) {
    let text = format!("{error:#}");
    if let Some(advised) =
        media::with_session_advice(&text, request.page_url.as_deref(), &request.session_cookies)
    {
        return (advised, text);
    }
    if crate::error_codes::code_of(error) != Some(crate::error_codes::MED_006) {
        return (text.clone(), text);
    }
    let text = crate::i18n::ui_format!(
        "{error:#} · Site daha önce çalışıyorduysa Araçlar > Medya desteğini kur veya güncelle ile en yeni bileşenleri alın.",
        "{error:#} · If the site used to work, get the newest components with Tools > Install or update media support.",
        error = error
    );
    (text.clone(), text)
}

/// What the video and audio support says when it could not be prepared. A refused secure
/// connection is told in the words of the application; the system's own sentence about it goes
/// to the log.
fn media_support_failure_text(error: &anyhow::Error) -> String {
    crate::i18n::ui_format!(
        "Video ve ses desteği: {error:#}",
        "Video and audio support: {error:#}",
        error = crate::transfer::shown_error(error)
    )
}

/// What the status line says after `count` downloads were added; the form for one is a text of
/// its own so every language words it itself.
pub(crate) fn downloads_added_text(count: usize) -> String {
    if count == 1 {
        crate::i18n::ui("1 indirme eklendi", "1 download added").to_owned()
    } else {
        crate::i18n::ui_format!(
            "{count} indirme eklendi",
            "{count} downloads added",
            count = count
        )
    }
}

fn downloads_queued_text(count: usize) -> String {
    if count == 1 {
        crate::i18n::ui(
            "1 indirme kuyruğa eklendi.",
            "1 download added to the queue.",
        )
        .to_owned()
    } else {
        crate::i18n::ui_format!(
            "{count} indirme kuyruğa eklendi.",
            "{count} downloads added to the queue.",
            count = count
        )
    }
}

/// What the status line says after the candidates of a site scan were added: `skipped` of them
/// were already in the list.
fn crawl_added_text(added: usize, skipped: usize) -> String {
    let mut text = downloads_added_text(added);
    if skipped > 0 {
        text.push_str(". ");
        text.push_str(&addresses_in_list_text(skipped));
    }
    text
}

fn addresses_in_list_text(count: usize) -> String {
    if count == 1 {
        crate::i18n::ui("1 adres zaten listede", "1 address is already in the list").to_owned()
    } else {
        crate::i18n::ui_format!(
            "{count} adres zaten listede",
            "{count} addresses are already in the list",
            count = count
        )
    }
}

fn public_page_url(value: &str) -> Option<String> {
    let mut url = url::Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

/// A site scan ended because its window was closed, a newer scan began or the app is closing.
#[derive(Debug)]
struct ScanStopped;

impl std::fmt::Display for ScanStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(crate::i18n::ui(
            "Site taraması durduruldu.",
            "The site scan was stopped.",
        ))
    }
}

impl std::error::Error for ScanStopped {}

fn crawl_site(
    request: SiteCrawlRequest,
    settings: &Settings,
    governor: &crate::network::NetworkGovernor,
    control: &TransferControl,
) -> Result<SiteCrawlResult> {
    validate_url(&request.url, true)?;
    let policy = request
        .policy
        .unwrap_or_else(|| settings.crawler_policy.clone());
    crate::validation::validate_crawler_policy(&policy)?;
    for kind in &policy.allowed_kinds {
        if !settings.usage_modes.allows(*kind) {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Site tarayıcı kapalı bir kullanım türünü isteyemez.",
                    "The site browser cannot request a disabled usage purpose."
                )
            );
        }
    }
    let root = url::Url::parse(&request.url)?;
    if !root.username().is_empty() || root.password().is_some() {
        bail!(
            "{}",
            crate::i18n::ui(
                "Site tarayıcı kullanıcı bilgisi içeren adresleri açmaz.",
                "The site browser does not open addresses carrying credentials."
            )
        );
    }
    let mut root_host = root
        .host_str()
        .context(crate::i18n::ui(
            "Site host adı eksik",
            "The site host name is missing",
        ))?
        .to_ascii_lowercase();
    let request_id = request
        .request_id
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if request_id.is_empty() || request_id.len() > 128 {
        bail!(
            "{}",
            crate::i18n::ui("Geçersiz site tarama kimliği.", "Invalid site-crawl id.")
        );
    }
    // Each entry is (page, link depth, redirect hops already taken to reach it).
    let mut pending = std::collections::VecDeque::from([(root.clone(), 0u8, 0u8)]);
    let mut visited = std::collections::BTreeSet::new();
    let mut candidate_urls = std::collections::BTreeSet::new();
    let mut candidates = Vec::new();
    let mut pages = 0u32;
    let mut total_bytes = 0u64;
    let mut failed_pages = 0u32;
    let mut last_failure: Option<String> = None;
    let mut truncated = false;
    while let Some((mut page, depth, hops)) = pending.pop_front() {
        if control.stop_requested() {
            return Err(ScanStopped.into());
        }
        page.set_fragment(None);
        if !visited.insert(page.to_string()) {
            continue;
        }
        if pages >= policy.max_pages || total_bytes >= policy.max_total_bytes {
            truncated = true;
            break;
        }
        let mut body = Vec::new();
        let cap = policy
            .max_response_bytes
            .min(policy.max_total_bytes.saturating_sub(total_bytes)) as usize;
        let mut easy = governor.easy_for_url(&page, control)?;
        // The governor only reserves capacity; the transfer still needs its URL.
        easy.url(page.as_str())?;
        easy.follow_location(false)?;
        easy.fail_on_error(true)?;
        easy.useragent("SSDownload-SiteCrawler/1")?;
        easy.timeout(std::time::Duration::from_secs(20))?;
        easy.progress(true)?;
        let mut location: Option<String> = None;
        let failure = {
            let mut transfer = easy.transfer();
            transfer.write_function(|chunk| {
                let remaining = cap.saturating_sub(body.len());
                let count = remaining.min(chunk.len());
                body.extend_from_slice(&chunk[..count]);
                Ok(count)
            })?;
            transfer.progress_function(|_, _, _, _| !control.stop_requested())?;
            transfer.header_function(|line| {
                if let Some((name, value)) = std::str::from_utf8(line)
                    .ok()
                    .and_then(|line| line.split_once(':'))
                {
                    if name.eq_ignore_ascii_case("location") {
                        location = Some(value.trim().to_string());
                    }
                }
                true
            })?;
            transfer.perform().err()
        };
        pages += 1;
        total_bytes = total_bytes.saturating_add(body.len() as u64);
        let status = easy.response_code().unwrap_or(0);
        if failure.is_none() && matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some(value) = location.as_deref() {
                // The redirect is the answer: its body carries no links worth
                // reading, and the target is judged by the same host policy as
                // any link before it is fetched.
                match redirect_target(&page, value, &root_host, policy.same_host_only) {
                    Ok(next) if hops < MAX_CRAWL_REDIRECTS => {
                        // A hop is not a scanned page: the target takes its place.
                        pages -= 1;
                        // Only the start page tells where the site is.
                        if let Some(host) = next.host_str().filter(|_| depth == 0) {
                            root_host = host.to_ascii_lowercase();
                        }
                        pending.push_front((next, depth, hops + 1));
                    }
                    Ok(_) => {
                        failed_pages += 1;
                        last_failure = Some(
                            crate::i18n::ui("Çok fazla yönlendirme", "Too many redirects").into(),
                        );
                    }
                    Err(reason) => {
                        failed_pages += 1;
                        last_failure = Some(reason);
                    }
                }
                continue;
            }
        }
        // The write callback stops at the cap, which libcurl reports as a write error: a
        // page larger than the cap is scanned up to it, not failed.
        let capped =
            body.len() >= cap && failure.as_ref().is_some_and(|error| error.is_write_error());
        if let Some(error) = failure.filter(|_| !capped) {
            failed_pages += 1;
            last_failure = Some(crate::transfer::shown_error(&anyhow::Error::new(error)));
            if body.len() < cap {
                continue;
            }
        }
        if body.len() >= cap {
            truncated = true;
        }
        let text = String::from_utf8_lossy(&body);
        for link in html_links(&text) {
            let Ok(mut target) = page.join(&link) else {
                continue;
            };
            target.set_fragment(None);
            if !matches!(target.scheme(), "http" | "https")
                || !target.username().is_empty()
                || target.password().is_some()
            {
                continue;
            }
            let same_host = target
                .host_str()
                .is_some_and(|host| same_crawl_site(host, &root_host));
            if policy.same_host_only && !same_host {
                continue;
            }
            if let Some(kind) = candidate_kind(&target, &policy.allowed_kinds) {
                if candidates.len() >= policy.max_candidates as usize {
                    truncated = true;
                    continue;
                }
                if candidate_urls.insert(target.to_string()) {
                    let id = hex::encode(sha2::Sha256::digest(target.as_str().as_bytes()));
                    candidates.push(CrawlCandidate {
                        id,
                        url: target.to_string(),
                        kind,
                        source_page: public_page_url(page.as_str())
                            .unwrap_or_else(|| page.to_string()),
                    });
                }
            } else if same_host && depth < policy.max_depth {
                pending.push_back((target, depth + 1, 0));
            }
        }
    }
    if pages > 0 && pages == failed_pages {
        bail!(
            "{}",
            crate::i18n::ui_format!(
                "Site taranamadı: {0}",
                "Site could not be scanned: {0}",
                last_failure.as_deref().unwrap_or(crate::i18n::ui(
                    "sayfalar alınamadı",
                    "pages could not be fetched"
                ))
            )
        );
    }
    Ok(SiteCrawlResult {
        request_id,
        root_url: public_page_url(root.as_str()).unwrap_or_else(|| root.to_string()),
        candidates,
        pages_scanned: pages,
        bytes_scanned: total_bytes,
        failed_pages,
        last_failure,
        truncated,
        expires_at: chrono::Utc::now().timestamp() + 10 * 60,
    })
}

/// Redirects one page may take before the scan gives up on it.
const MAX_CRAWL_REDIRECTS: u8 = 5;

/// Whether two hosts are the same site for the crawler: equal, or equal once a
/// leading `www.` is ignored, so `example.com` and `www.example.com` link and
/// redirect to each other without leaving the scan's host policy.
fn same_crawl_site(left: &str, right: &str) -> bool {
    let strip = |host: &str| {
        host.to_ascii_lowercase()
            .trim_start_matches("www.")
            .to_owned()
    };
    strip(left) == strip(right)
}

/// Resolves a redirect `Location` against the page that answered, applying the
/// link rules (HTTP/HTTPS, no credentials) and the same-host policy. The error
/// is the reason the redirect is not followed, ready for the scan result.
fn redirect_target(
    page: &url::Url,
    location: &str,
    root_host: &str,
    same_host_only: bool,
) -> std::result::Result<url::Url, String> {
    let unsupported = || {
        crate::i18n::ui(
            "Desteklenmeyen yönlendirme adresi",
            "Unsupported redirect address",
        )
        .to_string()
    };
    let mut target = page.join(location).map_err(|_| unsupported())?;
    target.set_fragment(None);
    if !matches!(target.scheme(), "http" | "https")
        || !target.username().is_empty()
        || target.password().is_some()
    {
        return Err(unsupported());
    }
    let host = target.host_str().ok_or_else(unsupported)?.to_owned();
    if same_host_only && !same_crawl_site(&host, root_host) {
        return Err(crate::i18n::ui_format!(
            "Başka bir siteye yönlendirme izlenmedi: {host}",
            "A redirect to another site was not followed: {host}",
            host = host
        ));
    }
    Ok(target)
}

/// The addresses that the `href` attributes of a page name.
fn html_links(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut links = Vec::new();
    let mut offset = 0usize;
    // Whether `offset` lies inside a tag. A value without quotes counts only there: a script
    // assigns to an `href` as well.
    let mut in_tag = false;
    while let Some(found) = lower[offset..].find("href") {
        let name = offset + found;
        if let Some(edge) = lower[offset..name].rfind(['<', '>']) {
            in_tag = bytes[offset + edge] == b'<';
        }
        let mut index = name + 4;
        while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
            index += 1;
        }
        if bytes.get(index) != Some(&b'=') {
            offset = index;
            continue;
        }
        index += 1;
        while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
            index += 1;
        }
        let value = match bytes.get(index).copied() {
            Some(quote @ (b'\'' | b'"')) => {
                let start = index + 1;
                let Some(length) = bytes[start..].iter().position(|byte| *byte == quote) else {
                    break;
                };
                offset = start + length + 1;
                &text[start..start + length]
            }
            Some(_) if in_tag && name > 0 && bytes[name - 1].is_ascii_whitespace() => {
                let length = bytes[index..]
                    .iter()
                    .position(|byte| byte.is_ascii_whitespace() || *byte == b'>')
                    .unwrap_or(bytes.len() - index);
                offset = index + length;
                &text[index..offset]
            }
            _ => {
                offset = index;
                continue;
            }
        };
        if value.len() <= 32 * 1024 {
            links.push(attribute_text(value));
        }
    }
    links
}

/// The text an attribute value stands for: its character references decoded. An `&` that begins
/// none, or one of another name, stands for itself.
fn attribute_text(value: &str) -> String {
    /// `&#x10FFFF;`, the longest reference that is decoded.
    const LONGEST: usize = 10;
    let mut text = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.find('&') {
        text.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.bytes().take(LONGEST).position(|byte| byte == b';');
        let decoded = end.and_then(|end| Some((referenced_character(&rest[1..end])?, end + 1)));
        let (character, length) = decoded.unwrap_or(('&', 1));
        text.push(character);
        rest = &rest[length..];
    }
    text.push_str(rest);
    text
}

fn referenced_character(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(digits) => u32::from_str_radix(digits, 16),
            None => number.parse(),
        };
        return char::from_u32(code.ok()?);
    }
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => None,
    }
}

fn candidate_kind(url: &url::Url, allowed: &[DownloadKind]) -> Option<DownloadKind> {
    // Only the last path segment carries an extension; a segment without one is a
    // page to walk into, not a file to offer.
    let segment = url.path().rsplit('/').next()?;
    let extension = segment.rsplit_once('.')?.1.to_ascii_lowercase();
    let kind = if matches!(extension.as_str(), "mp4" | "mkv" | "webm" | "m3u8" | "mpd") {
        DownloadKind::Video
    } else if matches!(
        extension.as_str(),
        "mp3" | "m4a" | "aac" | "flac" | "ogg" | "wav"
    ) {
        DownloadKind::Audio
    } else if matches!(
        extension.as_str(),
        "html" | "htm" | "php" | "asp" | "aspx" | "jsp"
    ) {
        return None;
    } else {
        DownloadKind::File
    };
    allowed.contains(&kind).then_some(kind)
}

fn open_path(path: &Path) -> Result<()> {
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    // The shell refuses verbatim paths and answers an unusable target with its own dialog,
    // which the application could neither log nor explain; report it here instead.
    let target = crate::winpath::shell_target(path).map_err(anyhow::Error::msg)?;
    crate::logging::record(
        crate::logging::Event::info("shell.open").detail(format!("path={target}")),
    );
    // A test opens no window of the shell.
    if cfg!(test) {
        return Ok(());
    }
    let value: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            value.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize <= 32 {
        let code = result as isize;
        bail!(
            "{}",
            crate::i18n::ui_format!(
                "Dosya/klasör açılamadı (Windows kodu {code}).",
                "The file/folder could not be opened (Windows code {code}).",
                code = code
            )
        );
    }
    Ok(())
}
/// How the names of the extension's events begin that are about something the user handed to the
/// app. Its other events come from any page that is open, so the log does not keep their site.
const HAND_OVER_EVENTS: [&str; 6] = [
    "ext.submit",
    "ext.inspect.",
    "ext.media.",
    "ext.menu.",
    "ext.relay.",
    "ext.takeover.",
];

/// The hosts of the addresses a download came with: its own and those of its pages.
fn request_sites(request: &AddRequest) -> impl Iterator<Item = String> + '_ {
    [
        Some(request.url.as_str()),
        request.original_url.as_deref(),
        request.page_url.as_deref(),
        request.top_page_url.as_deref(),
        request.referer.as_deref(),
        request
            .source_identity
            .as_ref()
            .map(|identity| identity.page_url.as_str()),
    ]
    .into_iter()
    .flatten()
    .filter_map(crate::logging::host_of)
}
fn job_sites(jobs: &[Job]) -> std::collections::BTreeSet<String> {
    jobs.iter()
        .flat_map(|job| request_sites(&job.request))
        .collect()
}
fn diagnostic_job(job: &Job) -> serde_json::Value {
    let context = job
        .error
        .as_deref()
        .map(|error| media::classify_download_error(error, &job.request));
    let phase = context.map(|value| value.0);
    let header_present = |name: &str| {
        job.request
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case(name))
    };
    serde_json::json!({
        "error_code": job
            .error
            .as_deref()
            .and_then(crate::error_codes::from_text)
            .map(|code| code.0),
        "failed_stage": phase.map(diagnostic_failure_stage),
        "request_role": diagnostic_request_role(phase, job.request.kind),
        "error_kind": context.map(|value| diagnostic_error_kind(value.1)),
        "header_presence": {
            "accept": header_present("accept"),
            "accept_language": header_present("accept-language"),
            "user_agent": header_present("user-agent"),
            "origin": header_present("origin"),
            "referer": job.request.referer.is_some() || header_present("referer"),
            "authorization": header_present("authorization"),
            "cookie": header_present("cookie") || !job.request.session_cookies.is_empty(),
            "other": job.request.headers.keys().any(|name| !["accept", "accept-language", "user-agent", "origin", "referer", "authorization", "cookie"].iter().any(|known| name.eq_ignore_ascii_case(known)))
        }
    })
}

fn diagnostic_failure_stage(phase: &str) -> &'static str {
    match phase {
        "keşif" => "discovery",
        "ana liste" | "alt liste" => "manifest",
        "seçilen ses" => "audio",
        "altyazı" => "subtitle",
        "başlatma parçası" => "initialization",
        "medya parçası" => "segment",
        "doğrulama" => "validation",
        _ => "source",
    }
}

fn diagnostic_request_role(phase: Option<&str>, kind: DownloadKind) -> &'static str {
    match phase {
        Some("keşif") => "discovery",
        Some("ana liste") => "manifest_root",
        Some("alt liste") => "manifest_child",
        Some("seçilen ses") => "audio",
        Some("altyazı") => "subtitle",
        Some("başlatma parçası") => "initialization",
        Some("medya parçası") => "media_segment",
        Some("doğrulama") => "output",
        _ if kind == DownloadKind::File => "file",
        _ => "source",
    }
}

fn diagnostic_error_kind(kind: &str) -> &'static str {
    match kind {
        "tls" => "tls",
        "dns" => "dns",
        "access_denied" => "access_denied",
        "not_found" => "not_found",
        "timeout" => "timeout",
        "verification" => "verification",
        "merge" => "merge",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The session log writer keeps its files open for the process lifetime, so a test that
    /// deletes its data directory can race with an append. Cleanup is best effort; the directory
    /// lives in the system temp folder.
    fn cleanup(root: std::path::PathBuf) {
        for _ in 0..10 {
            if std::fs::remove_dir_all(&root).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    fn isolated_app() -> (App, std::path::PathBuf) {
        let root =
            std::env::temp_dir().join(format!("ssdownload-app-test-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::new(root.clone()).unwrap();
        (App::open(paths).unwrap(), root)
    }

    #[test]
    fn a_browser_download_waits_for_the_user_when_the_folder_is_asked() {
        let (app, root) = isolated_app();
        let mut settings = app.snapshot().settings;
        settings.ask_browser_downloads = true;
        settings.usage_modes = UsageModes {
            video: false,
            file: true,
            audio: false,
        };
        app.update_settings_quiet(settings).unwrap();
        let hand_over = |id: &str, kind: DownloadKind| {
            app.dispatch_result(Action::BrowserAdd {
                request: AddRequest {
                    url: "http://127.0.0.1:9/a.zip".into(),
                    kind,
                    request_id: Some(id.into()),
                    ..Default::default()
                },
            })
        };
        let status = |id: &str| {
            app.dispatch_result(Action::AddStatus {
                request_ids: vec![id.into()],
            })
            .unwrap()
            .add_status
            .unwrap()
            .remove(0)
        };
        let waiting = || {
            app.browser_ask()
                .and_then(|(request, _)| request.request_id)
        };

        for _ in 0..2 {
            assert!(hand_over("one", DownloadKind::File)
                .unwrap()
                .job_ids
                .is_empty());
        }
        assert!(app.snapshot().jobs.is_empty());
        assert!(app.take_job_views().is_empty());
        assert_eq!(waiting().as_deref(), Some("one"));
        // Known, but without a job: a state would tell the extension that the user has confirmed.
        assert_eq!((status("one").found, status("one").state), (true, None));

        // The window closes without a download: the extension gives the file back to the browser.
        app.end_browser_ask(Some("one"));
        assert_eq!(waiting(), None);
        let refused = status("one");
        assert_eq!(refused.state, Some(JobState::Failed));
        assert!(refused.found && !refused.received);
        assert!(app.snapshot().jobs.is_empty());

        // Sent again and accepted, with a folder and a later start.
        hand_over("one", DownloadKind::File).unwrap();
        let (request, _) = app.browser_ask().unwrap();
        app.dispatch(Action::Add {
            request: AddRequest {
                directory: Some(root.join("chosen")),
                start_at: Some(chrono::Utc::now().timestamp() + 3_600),
                ..request
            },
        })
        .unwrap();
        app.end_browser_ask(Some("one"));
        assert_eq!(waiting(), None);
        assert_eq!(status("one").state, Some(JobState::Scheduled));
        let job = app.snapshot().jobs[0].id.clone();
        assert_eq!(hand_over("one", DownloadKind::File).unwrap().job_ids, [job]);

        // The window closes while its download is being added: the extension hears of a refusal
        // only when that ends without a job.
        for (id, adds) in [("late", true), ("never", false)] {
            hand_over(id, DownloadKind::File).unwrap();
            let (request, _) = app.browser_ask().unwrap();
            let (go, wait) = std::sync::mpsc::channel::<()>();
            let adder = app.clone();
            let adding = std::thread::spawn(move || {
                wait.recv().unwrap();
                if adds {
                    adder.dispatch(Action::Add { request }).unwrap();
                }
            });
            app.end_browser_ask_after(Some(id), adding);
            assert_eq!(waiting(), None, "{id}: no second window opens");
            assert_eq!((status(id).found, status(id).state), (true, None), "{id}");
            hand_over(id, DownloadKind::File).unwrap();
            assert_eq!(waiting(), None, "{id}: nor when it is sent again");
            go.send(()).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            let settled = || app.inner.ui.lock().unwrap().closing_asks.is_empty();
            while !settled() {
                assert!(std::time::Instant::now() < deadline, "{id}");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let jobs = app.snapshot().jobs;
            let added = jobs
                .iter()
                .any(|job| job.request.request_id.as_deref() == Some(id));
            assert_eq!(added, adds, "{id}");
            if !adds {
                assert_eq!(status(id).state, Some(JobState::Failed));
            }
        }

        // The user takes a download of the list instead: the extension hears of that one, also
        // when it asks again, until the download is gone.
        let jobs = app.snapshot().jobs;
        let there = jobs.iter().find(|job| job.state == JobState::Scheduled);
        let there = there.unwrap().clone();
        hand_over("same", DownloadKind::File).unwrap();
        app.answer_browser_ask("same", &there.id);
        app.end_browser_ask(Some("same"));
        assert_eq!(waiting(), None);
        assert_eq!(status("same").state, Some(there.state));
        // Bytes of an earlier attempt do not bring the file once that download has ended.
        for state in [JobState::Failed, JobState::AwaitingSource] {
            let mut ended = there.clone();
            ended.state = state;
            ended.downloaded = 500;
            let status = app.add_status(&[ended], "same");
            assert_eq!((status.state, status.received), (Some(state), false));
        }
        let again = hand_over("same", DownloadKind::File).unwrap();
        assert_eq!(again.job_ids, std::slice::from_ref(&there.id));
        assert_eq!(waiting(), None);
        app.dispatch(Action::RemoveJobs {
            ids: vec![there.id],
            delete_file: false,
        })
        .unwrap();
        assert!(!status("same").found);

        // What a download could not start with is refused at once, without a window.
        assert!(hand_over("two", DownloadKind::Audio).is_err());
        assert_eq!(waiting(), None);
        assert!(!status("two").found);

        app.shutdown();
        cleanup(root);
    }

    #[test]
    fn a_download_of_the_list_answers_a_browser_download_with_what_it_brings_from_then_on() {
        let (app, root) = isolated_app();
        app.dispatch(Action::Add {
            request: AddRequest {
                url: "http://127.0.0.1:9/a.zip".into(),
                kind: DownloadKind::File,
                start_at: Some(chrono::Utc::now().timestamp() + 3_600),
                ..Default::default()
            },
        })
        .unwrap();
        let listed = app.snapshot().jobs[0].clone();
        let job = |state: JobState, downloaded: u64| {
            let mut job = listed.clone();
            job.state = state;
            job.downloaded = downloaded;
            job
        };

        let answer = AnsweredAsk::new("ask", &job(JobState::Failed, 500)).unwrap();
        for (state, downloaded, received) in [
            (JobState::Failed, 500, false),
            // Started once more, it has not brought a byte yet.
            (JobState::Queued, 500, false),
            (JobState::Downloading, 500, false),
            (JobState::Downloading, 501, true),
            (JobState::Failed, 501, false),
            (JobState::Completed, 500, true),
        ] {
            let status = answer.status(&job(state, downloaded));
            assert_eq!(status.request_id, "ask");
            assert_eq!(
                (status.state, status.received),
                (Some(state), received),
                "{state:?} with {downloaded} bytes"
            );
        }

        assert!(AnsweredAsk::new("ask", &job(JobState::Cancelled, 500)).is_none());
        let mut completed = job(JobState::Completed, 500);
        completed.path = root.join("a.zip");
        assert!(
            AnsweredAsk::new("ask", &completed).is_none(),
            "the user has deleted the file"
        );
        std::fs::write(&completed.path, b"file").unwrap();
        assert!(AnsweredAsk::new("ask", &completed).is_some());

        app.shutdown();
        cleanup(root);
    }

    #[test]
    fn only_a_failure_of_the_extractor_names_the_entry_that_updates_it() {
        crate::i18n::with_language("en", || {
            let hint = "Tools > Install or update media support";
            let extractor = crate::error_codes::coded(
                crate::error_codes::MED_006,
                "ERROR: Unable to extract the player",
            );
            let typed = InspectRequest::default();
            let (text, _) = analysis_failure_texts(&extractor.context("Media analysis"), &typed);
            assert!(text.contains("Unable to extract the player"), "{text}");
            assert!(text.contains(hint), "{text}");
            let offline = crate::error_codes::coded(crate::error_codes::NET_001, "no route");
            assert!(!analysis_failure_texts(&offline, &typed).0.contains(hint));
        });
    }

    #[test]
    fn a_refused_analysis_names_the_session_only_for_a_handover_without_cookies() {
        let handed_over = InspectRequest {
            url: "https://site.example/api/master.m3u8".into(),
            page_url: Some("https://site.example/embed/7".into()),
            ..InspectRequest::default()
        };
        let with_cookies = InspectRequest {
            session_cookies: vec![ScopedCookie {
                name: "session".into(),
                value: "private".into(),
                domain: "site.example".into(),
                path: "/".into(),
                secure: true,
                http_only: true,
                host_only: true,
                expires: None,
                store_id: Some("0".into()),
                partition_key: None,
                partition_cross_site: false,
            }],
            ..handed_over.clone()
        };
        let typed = InspectRequest {
            page_url: None,
            ..handed_over.clone()
        };
        let label = "allow session cookies for site.example, then";
        crate::i18n::with_language("en", || {
            for (status, code) in [
                ("401: Unauthorized", crate::error_codes::MED_006),
                ("403: Forbidden", crate::error_codes::MED_007),
            ] {
                let technical =
                    format!("ERROR: [generic] Unable to download webpage: HTTP Error {status}");
                let error = media::inspection_failure(&technical, &[]);
                let (text, _) = analysis_failure_texts(&error, &handed_over);
                assert!(text.starts_with(&format!("{code} ")), "{text}");
                let advice = text.find(label).expect("the site is named");
                assert!(advice < text.find(&technical).unwrap(), "{text}");
                assert!(!text.contains("newest components"), "{text}");
                for request in [&with_cookies, &typed] {
                    let (text, _) = analysis_failure_texts(&error, request);
                    assert!(text.contains(&technical), "{text}");
                    assert!(!text.contains("session cookies"), "{text}");
                }
            }
            let missing = media::inspection_failure("ERROR: HTTP Error 404: Not Found", &[]);
            let (text, _) = analysis_failure_texts(&missing, &handed_over);
            assert!(!text.contains("session cookies"), "{text}");
        });
    }

    #[test]
    fn the_site_an_advice_names_reaches_the_user_and_stays_out_of_a_log_without_hosts() {
        let (app, root) = isolated_app();
        for (page, site) in [
            ("https://www.site.example:8443/embed/7", "www.site.example"),
            ("http://[2001:db8::7]:8080/embed/7", "2001:db8::7"),
        ] {
            let request = InspectRequest {
                url: page.into(),
                page_url: Some(page.into()),
                ..InspectRequest::default()
            };
            let technical =
                "ERROR: [generic] Unable to download webpage: HTTP Error 403: Forbidden";
            let error = media::inspection_failure(technical, &[]);
            let (text, logged) = analysis_failure_texts(&error, &request);
            app.message_logged_as(&text, &logged, true);

            let told = app.snapshot().messages.pop().unwrap().text;
            assert!(told.contains(site), "{told}");
            let event = crate::logging::recorded_events().pop().unwrap();
            assert_eq!(event.event, "app.message");
            let kept = event.without_site().detail.unwrap();
            assert!(kept.contains(technical), "{kept}");
            assert!(!kept.contains(site), "{kept}");
        }
        app.shutdown();
        cleanup(root);
    }

    /// Regression: the crawler reserved governor capacity but never set the request URL,
    /// so every page failed instantly and the crawl reported an empty result.
    #[test]
    fn site_crawl_fetches_pages_and_reports_candidates() {
        use std::io::{Read as _, Write as _};
        use std::time::{Duration, Instant};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let body: &[u8] = b"<html><body><a href=\"/movie.mp4\">video</a><a href=\"/page2.html\">next</a></body></html>";
        let served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server = {
            use std::sync::atomic::Ordering as AtomicOrdering;
            let served = served.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut handlers = Vec::new();
                while served.load(AtomicOrdering::Relaxed) < 2 && Instant::now() < deadline {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    // One handler per connection: the transfer governor can pre-open a
                    // socket and use it a moment later, so a connection that has not sent
                    // anything yet must stay open instead of aborting its peer.
                    let served = served.clone();
                    let stop = stop.clone();
                    handlers.push(std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                        let mut request = Vec::new();
                        let mut buffer = [0u8; 512];
                        while !stop.load(AtomicOrdering::Relaxed) {
                            match stream.read(&mut buffer) {
                                Ok(0) => break,
                                Ok(count) => {
                                    request.extend_from_slice(&buffer[..count]);
                                    if !request.windows(4).any(|window| window == b"\r\n\r\n") {
                                        continue;
                                    }
                                    let head = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        body.len()
                                    );
                                    if stream.write_all(head.as_bytes()).is_ok()
                                        && stream.write_all(body).is_ok()
                                        && stream.flush().is_ok()
                                    {
                                        served.fetch_add(1, AtomicOrdering::Relaxed);
                                    }
                                    break;
                                }
                                Err(_) => {}
                            }
                        }
                    }));
                }
                let served = served.load(AtomicOrdering::Relaxed);
                stop.store(true, AtomicOrdering::Relaxed);
                for handler in handlers {
                    let _ = handler.join();
                }
                served
            })
        };

        let settings = Settings::default();
        let governor = crate::network::NetworkGovernor::new(2);
        let result = crawl_site(
            SiteCrawlRequest {
                url: format!("http://{address}/index.html"),
                request_id: Some("crawl-regression".into()),
                policy: Some(SiteCrawlerPolicy {
                    max_depth: 1,
                    same_host_only: true,
                    allowed_kinds: vec![DownloadKind::File, DownloadKind::Video],
                    max_pages: 4,
                    max_candidates: 10,
                    max_response_bytes: 256 * 1024,
                    max_total_bytes: 1024 * 1024,
                }),
            },
            &settings,
            &governor,
            &TransferControl::default(),
        )
        .expect("crawl should reach the local server");

        assert_eq!(result.failed_pages, 0, "{:?}", result.last_failure);
        assert!(result.pages_scanned >= 2, "walked the linked page too");
        assert!(
            result
                .candidates
                .iter()
                .any(|candidate| candidate.url.ends_with("/movie.mp4")),
            "expected the linked media candidate: {:?}",
            result.candidates
        );
        assert!(server.join().unwrap() >= 2, "server served both pages");
    }

    /// Regression: the extension was cut from the whole path, so an extensionless page
    /// ("/about") or a dotted folder ("/v1.2/docs") became a file candidate and the crawl
    /// never walked into it.
    #[test]
    fn crawl_candidates_are_judged_by_the_last_segment_only() {
        let allowed = [DownloadKind::File, DownloadKind::Video, DownloadKind::Audio];
        let kind = |value: &str| candidate_kind(&url::Url::parse(value).unwrap(), &allowed);
        assert_eq!(kind("https://site.example/about"), None);
        assert_eq!(kind("https://site.example/docs/"), None);
        assert_eq!(kind("https://site.example/v1.2/docs"), None);
        assert_eq!(kind("https://site.example/"), None);
        assert_eq!(
            kind("https://site.example/v1.2/setup.ZIP"),
            Some(DownloadKind::File)
        );
        assert_eq!(
            kind("https://site.example/a/clip.mp4"),
            Some(DownloadKind::Video)
        );
        assert_eq!(
            kind("https://site.example/a/song.flac"),
            Some(DownloadKind::Audio)
        );
        assert_eq!(kind("https://site.example/a/page.html"), None);
    }

    #[test]
    fn crawl_redirects_follow_the_host_policy() {
        let page = url::Url::parse("http://example.com/start").unwrap();
        let follow = |location: &str, same_host_only: bool| {
            redirect_target(&page, location, "example.com", same_host_only)
        };
        assert_eq!(
            follow("https://example.com/start", true).unwrap().as_str(),
            "https://example.com/start"
        );
        assert_eq!(
            follow("https://www.example.com/home#top", true)
                .unwrap()
                .as_str(),
            "https://www.example.com/home"
        );
        assert_eq!(
            follow("/next", true).unwrap().as_str(),
            "http://example.com/next"
        );
        assert!(follow("https://other.example.org/", true).is_err());
        assert!(follow("https://notexample.com/", true).is_err());
        assert!(follow("https://other.example.org/", false).is_ok());
        assert!(follow("ftp://example.com/file", true).is_err());
        assert!(follow("https://user:pw@example.com/", true).is_err());
    }

    #[test]
    fn site_crawl_follows_a_redirect_to_the_real_page() {
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use std::time::{Duration, Instant};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let server = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !stop.load(AtomicOrdering::Relaxed) && Instant::now() < deadline {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    let stop = stop.clone();
                    std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                        let mut request = Vec::new();
                        let mut buffer = [0u8; 512];
                        while !stop.load(AtomicOrdering::Relaxed) {
                            match stream.read(&mut buffer) {
                                Ok(0) => break,
                                Ok(count) => {
                                    request.extend_from_slice(&buffer[..count]);
                                    if !request.windows(4).any(|window| window == b"\r\n\r\n") {
                                        continue;
                                    }
                                    let head = String::from_utf8_lossy(&request);
                                    let reply = if head.starts_with("GET /start ") {
                                        "HTTP/1.1 301 Moved Permanently\r\nLocation: /final.html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                                    } else {
                                        let body = "<a href=\"/movie.mp4\">video</a>";
                                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                                    };
                                    let _ = stream.write_all(reply.as_bytes());
                                    let _ = stream.flush();
                                    break;
                                }
                                Err(_) => {}
                            }
                        }
                    });
                }
            })
        };
        let result = crawl_site(
            SiteCrawlRequest {
                url: format!("http://{address}/start"),
                request_id: Some("crawl-redirect".into()),
                policy: Some(SiteCrawlerPolicy {
                    max_depth: 1,
                    same_host_only: true,
                    allowed_kinds: vec![DownloadKind::File, DownloadKind::Video],
                    max_pages: 1,
                    max_candidates: 10,
                    max_response_bytes: 256 * 1024,
                    max_total_bytes: 1024 * 1024,
                }),
            },
            &Settings::default(),
            &crate::network::NetworkGovernor::new(2),
            &TransferControl::default(),
        );
        stop.store(true, AtomicOrdering::Relaxed);
        server.join().unwrap();
        let result = result.expect("the redirect should be followed");
        assert_eq!(result.failed_pages, 0, "{:?}", result.last_failure);
        assert_eq!(result.pages_scanned, 1, "the hop is not a scanned page");
        assert!(
            result
                .candidates
                .iter()
                .any(|candidate| candidate.url.ends_with("/movie.mp4")),
            "{:?}",
            result.candidates
        );
    }

    /// Scans `http://localhost/start` on a server that has `pages` (path and body, or path and
    /// `Location`), with `:0` in them for its port; libcurl leads every name below `localhost` to
    /// this computer. Returns the paths of the candidates and of the pages it asked for.
    fn crawl_localhost(pages: &[(&str, &str)], same_host_only: bool) -> (Vec<String>, Vec<String>) {
        use crate::test_http::{Config, Document, Server};
        let listener = std::net::TcpListener::bind("[::1]:0").unwrap();
        let port = format!(":{}", listener.local_addr().unwrap().port());
        let documents = pages.iter().map(|(path, text)| {
            let text = text.replace(":0", &port);
            let redirect = text.starts_with("http");
            Document {
                path: (*path).into(),
                status: if redirect { 301 } else { 200 },
                headers: redirect
                    .then(|| format!("Location: {text}"))
                    .into_iter()
                    .collect(),
                body: if redirect { Vec::new() } else { text.into() },
                unframed: false,
            }
        });
        let server = Server::start_on(
            listener,
            Config {
                documents: documents.collect(),
                ..Config::default()
            },
        );
        let result = crawl_site(
            SiteCrawlRequest {
                url: format!("http://localhost{port}/start"),
                request_id: None,
                policy: Some(SiteCrawlerPolicy {
                    same_host_only,
                    ..SiteCrawlerPolicy::default()
                }),
            },
            &Settings::default(),
            &crate::network::NetworkGovernor::new(2),
            &TransferControl::default(),
        )
        .unwrap();
        assert_eq!(result.failed_pages, 0, "{:?}", result.last_failure);
        let candidates = result.candidates.iter().map(|candidate| {
            let url = url::Url::parse(&candidate.url).unwrap();
            url.path().to_owned()
        });
        let asked = server.requests().into_iter().map(|request| request.path);
        (candidates.collect(), asked.collect())
    }

    #[test]
    fn site_crawl_takes_a_name_with_www_and_the_one_without_for_one_site() {
        let (candidates, asked) = crawl_localhost(
            &[
                ("/start", "http://www.localhost:0/home"),
                (
                    "/home",
                    r#"<a href="http://localhost:0/bare.zip">a</a>
                       <a href="/own.zip">b</a>
                       <a href="http://cdn.localhost:0/other.zip">c</a>
                       <a href="http://localhost:0/more">d</a>"#,
                ),
                (
                    "/more",
                    r#"<a href="http://www.localhost:0/deep.zip">e</a>"#,
                ),
            ],
            true,
        );
        assert_eq!(candidates, ["/bare.zip", "/own.zip", "/deep.zip"]);
        assert_eq!(asked, ["/start", "/home", "/more"]);
    }

    #[test]
    fn site_crawl_stays_on_the_start_site_when_a_page_of_it_redirects_away() {
        let (_, asked) = crawl_localhost(
            &[
                ("/start", r#"<a href="/away">a</a>"#),
                ("/away", "http://other.localhost:0/there"),
                (
                    "/there",
                    r#"<a href="http://localhost:0/back">b</a>
                       <a href="http://other.localhost:0/further">c</a>"#,
                ),
                ("/back", "home again"),
                ("/further", "another site"),
            ],
            false,
        );
        assert_eq!(asked, ["/start", "/away", "/there", "/back"]);
    }

    #[test]
    fn site_crawl_reports_a_refused_secure_connection_in_the_words_of_the_app() {
        let (url, server) = crate::test_http::tls_refuser();
        let result = crawl_site(
            SiteCrawlRequest {
                url,
                request_id: Some("crawl-tls".into()),
                policy: Some(SiteCrawlerPolicy {
                    max_depth: 0,
                    same_host_only: true,
                    allowed_kinds: vec![DownloadKind::File],
                    max_pages: 1,
                    max_candidates: 10,
                    max_response_bytes: 4096,
                    max_total_bytes: 1024 * 1024,
                }),
            },
            &Settings::default(),
            &crate::network::NetworkGovernor::new(2),
            &TransferControl::default(),
        );
        server.join().unwrap();
        let text = format!("{:#}", result.expect_err("the only page cannot be fetched"));
        assert!(
            text.contains(&crate::transfer::TlsFailure::Other.shown())
                && !text.to_lowercase().contains("schannel"),
            "{text}"
        );
    }

    #[test]
    fn the_media_support_failure_names_a_refused_secure_connection_in_the_words_of_the_app() {
        let mut refused = curl::Error::new(curl_sys::CURLE_PEER_FAILED_VERIFICATION);
        refused.set_extra("schannel: SEC_E_UNTRUSTED_ROOT (0x80090325) - Sertifika zinciri".into());
        let error = anyhow::Error::new(refused).context("The HTTPS transfer failed");
        crate::i18n::with_language("en", || {
            let text = media_support_failure_text(&error);
            assert_eq!(
                text,
                format!(
                    "Video and audio support: {}",
                    crate::transfer::TlsFailure::UntrustedRoot.shown()
                )
            );
            assert_eq!(
                media_support_failure_text(&anyhow::anyhow!("The disk is full")),
                "Video and audio support: The disk is full"
            );
        });
    }

    #[test]
    fn site_crawl_scans_a_page_larger_than_the_cap_up_to_the_cap() {
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use std::time::{Duration, Instant};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let server = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !stop.load(AtomicOrdering::Relaxed) && Instant::now() < deadline {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    let stop = stop.clone();
                    std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                        let mut request = Vec::new();
                        let mut buffer = [0u8; 512];
                        while !stop.load(AtomicOrdering::Relaxed) {
                            match stream.read(&mut buffer) {
                                Ok(0) => break,
                                Ok(count) => {
                                    request.extend_from_slice(&buffer[..count]);
                                    if !request.windows(4).any(|window| window == b"\r\n\r\n") {
                                        continue;
                                    }
                                    // The link sits inside the cap; the padding is far beyond it.
                                    let body = format!(
                                        "<a href=\"/movie.mp4\">video</a>{}",
                                        " ".repeat(256 * 1024)
                                    );
                                    let head = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        body.len()
                                    );
                                    let _ = stream.write_all(head.as_bytes());
                                    let _ = stream.write_all(body.as_bytes());
                                    let _ = stream.flush();
                                    break;
                                }
                                Err(_) => {}
                            }
                        }
                    });
                }
            })
        };
        let result = crawl_site(
            SiteCrawlRequest {
                url: format!("http://{address}/index.html"),
                request_id: Some("crawl-capped".into()),
                policy: Some(SiteCrawlerPolicy {
                    max_depth: 0,
                    same_host_only: true,
                    allowed_kinds: vec![DownloadKind::File, DownloadKind::Video],
                    max_pages: 1,
                    max_candidates: 10,
                    max_response_bytes: 4096,
                    max_total_bytes: 1024 * 1024,
                }),
            },
            &Settings::default(),
            &crate::network::NetworkGovernor::new(2),
            &TransferControl::default(),
        );
        stop.store(true, AtomicOrdering::Relaxed);
        server.join().unwrap();
        let result = result.expect("a page over the cap is still scanned");
        assert_eq!(result.failed_pages, 0, "{:?}", result.last_failure);
        assert_eq!(result.pages_scanned, 1);
        assert!(result.truncated);
        assert!(
            result
                .candidates
                .iter()
                .any(|candidate| candidate.url.ends_with("/movie.mp4")),
            "{:?}",
            result.candidates
        );
    }

    #[test]
    fn the_status_texts_about_added_downloads_and_known_addresses_are_worded_for_one_and_for_several(
    ) {
        use crate::i18n::assert_worded_by_count;

        assert_worded_by_count(downloads_added_text);
        assert_worded_by_count(downloads_queued_text);
        assert_worded_by_count(addresses_in_list_text);
        crate::i18n::with_language("en", || {
            assert_eq!(downloads_added_text(1), "1 download added");
            assert_eq!(downloads_added_text(2), "2 downloads added");
            assert_eq!(downloads_queued_text(1), "1 download added to the queue.");
            assert_eq!(
                addresses_in_list_text(1),
                "1 address is already in the list"
            );
            assert_eq!(crawl_added_text(2, 0), "2 downloads added");
            assert_eq!(
                crawl_added_text(1, 3),
                "1 download added. 3 addresses are already in the list"
            );
        });
        for info in crate::i18n::LANGUAGES.iter() {
            crate::i18n::with_language(info.code, || {
                assert_eq!(
                    crawl_added_text(2, 0),
                    downloads_added_text(2),
                    "{}: nothing known, nothing said",
                    info.code
                );
                let both = crawl_added_text(2, 3);
                assert!(
                    both.starts_with(&downloads_added_text(2))
                        && both.ends_with(&addresses_in_list_text(3)),
                    "{}: {both}",
                    info.code
                );
            });
        }
    }

    #[test]
    fn add_ack_returns_a_stable_job_id_for_the_same_request_id() {
        let (app, root) = isolated_app();
        let request = AddRequest {
            url: "https://example.invalid/scheduled-file.bin".into(),
            request_id: Some("repeatable-add".into()),
            // Keep this test hermetic: the engine schedules the job and performs no network I/O.
            start_at: Some(chrono::Utc::now().timestamp() + 3_600),
            ..Default::default()
        };
        let first = app
            .dispatch_result(Action::Add {
                request: request.clone(),
            })
            .unwrap();
        let repeated = app.dispatch_result(Action::Add { request }).unwrap();
        assert_eq!(first.request_id.as_deref(), Some("repeatable-add"));
        assert_eq!(first.job_ids.len(), 1);
        assert_eq!(first.job_ids, repeated.job_ids);

        app.shutdown();
        cleanup(root);
    }

    /// The job downloads from the address it was given and keeps the one that led there until a
    /// source refresh gives it another address.
    #[test]
    fn a_job_keeps_the_address_it_was_redirected_from_until_its_source_is_refreshed() {
        let (app, root) = isolated_app();
        let request = |original: &str| AddRequest {
            url: "https://cdn.example.invalid/file.bin?signature=1".into(),
            original_url: Some(original.into()),
            kind: DownloadKind::File,
            page_url: Some("https://site.example.invalid/files".into()),
            // The job waits for its time and performs no network I/O.
            start_at: Some(chrono::Utc::now().timestamp() + 3_600),
            ..Default::default()
        };
        assert!(app
            .dispatch_result(Action::Add {
                request: request("file:///C:/secret.txt"),
            })
            .is_err());
        assert!(app.snapshot().jobs.is_empty());

        let original = "https://site.example.invalid/get/1";
        let id = app
            .dispatch_result(Action::Add {
                request: request(original),
            })
            .unwrap()
            .job_ids
            .remove(0);
        let stored = || app.snapshot().jobs[0].request.clone();
        assert_eq!(
            stored().url,
            "https://cdn.example.invalid/file.bin?signature=1"
        );
        assert_eq!(stored().original_url.as_deref(), Some(original));

        let ticket = app
            .dispatch_result(Action::BeginSourceRefresh { id: id.clone() })
            .unwrap()
            .source_refresh
            .unwrap();
        let mut refreshed = ticket.request;
        refreshed.url = "https://cdn.example.invalid/file.bin?signature=2".into();
        app.dispatch_result(Action::CompleteSourceRefresh {
            id,
            token: ticket.token,
            request: refreshed,
            restart: true,
        })
        .unwrap();
        assert_eq!(
            stored().url,
            "https://cdn.example.invalid/file.bin?signature=2"
        );
        assert_eq!(stored().original_url, None);

        app.shutdown();
        cleanup(root);
    }

    #[test]
    fn capabilities_announce_add_status_and_keep_the_versions_the_released_extension_accepts() {
        let (app, root) = isolated_app();
        let capabilities = app
            .dispatch_result(Action::Capabilities)
            .unwrap()
            .capabilities
            .unwrap();
        assert!(capabilities.add_status);
        assert_eq!(
            serde_json::to_value(&capabilities).unwrap()["add_status"],
            true
        );
        assert!(capabilities.cross_site_partitions);
        // The released extension accepts exactly this pair; an additive field needs no new one.
        assert_eq!(
            (capabilities.protocol, capabilities.capability_version),
            (2, 3)
        );
        app.shutdown();
        cleanup(root);
    }

    #[test]
    fn capabilities_hand_the_takeover_lists_over_in_the_form_the_extension_compares() {
        let (app, root) = isolated_app();
        let capabilities = || {
            let result = app.dispatch_result(Action::Capabilities).unwrap();
            serde_json::to_value(result.capabilities.unwrap()).unwrap()
        };
        let defaults = capabilities();
        assert_eq!(
            defaults["takeover_extensions"],
            serde_json::json!(TAKEOVER_EXTENSIONS)
        );
        assert_eq!(
            defaults["takeover_excluded_hosts"],
            serde_json::json!([]),
            "an empty list still tells the extension to drop the one it kept"
        );

        let mut settings = app.snapshot().settings;
        settings.takeover_extensions = vec!["ZIP".into(), "ts".into()];
        settings.takeover_excluded_hosts = ["Bank.Example.", "b\u{fc}cher.example", "[::1]"]
            .map(str::to_owned)
            .into();
        app.dispatch(Action::SetSettings { settings }).unwrap();
        let changed = capabilities();
        assert_eq!(
            changed["takeover_extensions"],
            serde_json::json!(["zip", "ts"])
        );
        assert_eq!(
            changed["takeover_excluded_hosts"],
            serde_json::json!(["bank.example", "xn--bcher-kva.example", "::1"])
        );
        app.shutdown();
        cleanup(root);
    }

    fn page_links(urls: &[&str]) -> PageLinks {
        PageLinks {
            page_url: "https://site.example/list".into(),
            links: urls
                .iter()
                .map(|url| PageLink {
                    url: (*url).into(),
                    label: String::new(),
                })
                .collect(),
            truncated: false,
        }
    }

    #[test]
    fn a_page_handed_over_waits_for_its_window_and_downloads_nothing() {
        let (app, root) = isolated_app();
        let offered = app.dispatch_result(Action::Capabilities).unwrap();
        assert!(offered.capabilities.unwrap().page_links);
        for urls in [["https://a.example/1.zip"], ["https://a.example/2.zip"]] {
            app.dispatch(Action::PageLinks {
                request: page_links(&urls),
            })
            .unwrap();
        }
        let (page, _) = app
            .take_page_links()
            .expect("the window has a page to show");
        assert_eq!(page.links[0].url, "https://a.example/2.zip", "the newest");
        assert!(app.take_page_links().is_none(), "one window for a page");
        assert!(app.snapshot().jobs.is_empty());

        let refused = Action::PageLinks {
            request: page_links(&["file:///C:/secret.txt"]),
        };
        assert!(app.dispatch(refused).is_err());
        assert!(app.take_page_links().is_none());
        app.shutdown();
        cleanup(root);
    }

    #[test]
    fn links_of_a_page_are_added_like_a_single_link_and_known_addresses_only_once() {
        let (app, root) = isolated_app();
        let page = "https://site.example/list";
        let first = "http://127.0.0.1:9/a.zip".to_string();
        let second = "http://127.0.0.1:9/b.zip".to_string();
        let folder = root.join("chosen");
        let added = app
            .add_page_links(
                page,
                vec![first.clone(), second.clone()],
                None,
                Some(folder.clone()),
                |before| before < 1,
            )
            .unwrap();
        assert_eq!(added.len(), 1, "it is stopped before the second");
        let again = app
            .add_page_links(
                page,
                vec![first, second.clone()],
                None,
                Some(folder.clone()),
                |_| true,
            )
            .unwrap();
        assert_eq!(again.len(), 1, "the first address has a download already");
        let snapshot = app.snapshot();
        assert_eq!(snapshot.jobs.len(), 2);
        let job = snapshot.jobs.iter().find(|job| job.id == again[0]).unwrap();
        assert_eq!(job.request.url, second);
        assert_eq!(job.request.page_url.as_deref(), Some(page));
        assert_eq!(job.request.referer, None);
        assert_eq!(job.path.parent(), Some(folder.as_path()));
        app.shutdown();
        cleanup(root);
    }

    #[test]
    fn add_status_reports_the_job_of_the_request_id_and_nothing_of_its_request() {
        let (app, root) = isolated_app();
        for id in ["takeover-1", "takeover-3"] {
            app.dispatch_result(Action::Add {
                request: AddRequest {
                    url: format!("https://example.invalid/SECRET-ADDRESS/{id}.bin"),
                    request_id: Some(id.into()),
                    start_at: Some(chrono::Utc::now().timestamp() + 3_600),
                    ..Default::default()
                },
            })
            .unwrap();
        }
        let ask = |ids: &[&str]| {
            app.dispatch_result(Action::AddStatus {
                request_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
            })
            .unwrap()
        };
        let status = |id: &str| ask(&[id]);
        let scheduled = |id: &str| AddJobStatus {
            request_id: id.into(),
            found: true,
            state: Some(JobState::Scheduled),
            received: false,
            error_code: None,
        };
        let known = status("takeover-1");
        assert_eq!(known.add_status, Some(vec![scheduled("takeover-1")]));
        assert!(known.job_ids.is_empty() && known.request_id.is_none());
        assert!(!status("takeover-2").add_status.unwrap()[0].found);

        let batch = ask(&[
            "takeover-3",
            "takeover-3",
            "takeover-2",
            "takeover-1",
            "takeover-3",
        ]);
        assert_eq!(
            batch.add_status,
            Some(vec![
                scheduled("takeover-3"),
                scheduled("takeover-3"),
                AddJobStatus::of(&[], "takeover-2"),
                scheduled("takeover-1"),
                scheduled("takeover-3"),
            ]),
            "one entry per id, in the order asked"
        );

        app.dispatch_result(Action::Remove {
            id: app
                .snapshot()
                .jobs
                .iter()
                .find(|job| job.request.request_id.as_deref() == Some("takeover-1"))
                .unwrap()
                .id
                .clone(),
            delete_file: true,
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while status("takeover-1").add_status.unwrap()[0].found {
            assert!(
                std::time::Instant::now() < deadline,
                "the removed job is still reported"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        app.shutdown();
        cleanup(root);
    }

    #[test]
    fn diagnostic_export_contains_only_stable_failure_metadata() {
        let (app, root) = isolated_app();
        let added = app
            .dispatch_result(Action::Add {
                request: AddRequest {
                    url: "https://example.invalid/file.bin".into(),
                    kind: DownloadKind::File,
                    start_at: Some(chrono::Utc::now().timestamp() + 3_600),
                    ..Default::default()
                },
            })
            .unwrap();
        let mut job = app
            .snapshot()
            .jobs
            .iter()
            .find(|job| job.id == added.job_ids[0])
            .cloned()
            .unwrap();
        app.shutdown();
        cleanup(root);

        job.name = "SENSITIVE-NAME.bin".into();
        job.path = std::path::PathBuf::from(r"C:\SENSITIVE-DIRECTORY\SENSITIVE-NAME.bin");
        job.request.url = "https://example.invalid/file.bin?token=SENSITIVE-URL".into();
        job.request.filename = Some("SENSITIVE-NAME.bin".into());
        job.request.directory = Some(std::path::PathBuf::from(r"C:\SENSITIVE-DIRECTORY"));
        job.request.request_id = Some("SENSITIVE-REQUEST-ID".into());
        job.request.referer =
            Some("https://example.invalid/watch?session=SENSITIVE-REFERER".into());
        job.request.page_url = Some("https://example.invalid/page?token=SENSITIVE-PAGE".into());
        job.request.source_identity = Some(SourceIdentity {
            video_id: "SENSITIVE-VIDEO-ID".into(),
            frame_id: 7,
            document_id: Some("SENSITIVE-DOCUMENT-ID".into()),
            page_url: "https://example.invalid/source?token=SENSITIVE-SOURCE".into(),
        });
        job.request.headers = [
            ("accept".into(), "SENSITIVE-ACCEPT".into()),
            ("accept-language".into(), "SENSITIVE-LANGUAGE".into()),
            ("user-agent".into(), "SENSITIVE-AGENT".into()),
            (
                "origin".into(),
                "https://example.invalid/SENSITIVE-ORIGIN".into(),
            ),
            ("authorization".into(), "SENSITIVE-AUTHORIZATION".into()),
            ("x-private".into(), "SENSITIVE-HEADER".into()),
        ]
        .into();
        job.request.session_cookies = vec![ScopedCookie {
            name: "SENSITIVE-COOKIE-NAME".into(),
            value: "SENSITIVE-COOKIE-VALUE".into(),
            domain: "sensitive.example.invalid".into(),
            path: "/SENSITIVE-COOKIE-PATH".into(),
            secure: true,
            http_only: true,
            host_only: true,
            expires: None,
            store_id: Some("SENSITIVE-COOKIE-STORE".into()),
            partition_key: Some("https://sensitive.example.invalid".into()),
            partition_cross_site: false,
        }];
        job.request.external_subtitles = vec![ExternalSubtitle {
            url: "https://example.invalid/subtitle?token=SENSITIVE-SUBTITLE".into(),
            language: "en".into(),
            label: "SENSITIVE-SUBTITLE-LABEL".into(),
            kind: "subtitles".into(),
            is_default: true,
            headers: [(
                "x-subtitle-private".into(),
                "SENSITIVE-SUBTITLE-HEADER".into(),
            )]
            .into(),
            referer: Some(
                "https://example.invalid/subtitle-page?token=SENSITIVE-SUBTITLE-REFERER".into(),
            ),
        }];
        job.error = Some(
            "fragment 7: HTTP Error 403: https://cdn.example/part?token=SENSITIVE-ERROR".into(),
        );

        let exported = diagnostic_job(&job);
        assert_eq!(exported.as_object().unwrap().len(), 5);
        assert_eq!(exported["error_code"], serde_json::Value::Null);
        assert_eq!(exported["failed_stage"], "segment");
        assert_eq!(exported["error_kind"], "access_denied");
        assert_eq!(exported["request_role"], "media_segment");
        assert_eq!(exported["header_presence"].as_object().unwrap().len(), 8);
        assert_eq!(exported["header_presence"]["accept"], true);
        assert_eq!(exported["header_presence"]["accept_language"], true);
        assert_eq!(exported["header_presence"]["user_agent"], true);
        assert_eq!(exported["header_presence"]["origin"], true);
        assert_eq!(exported["header_presence"]["referer"], true);
        assert_eq!(exported["header_presence"]["authorization"], true);
        assert_eq!(exported["header_presence"]["cookie"], true);
        assert_eq!(exported["header_presence"]["other"], true);
        assert!(!exported.to_string().contains("SENSITIVE-"));

        job.error = Some("SSD-TRF-003 parça doğrulaması başarısız".into());
        assert_eq!(diagnostic_job(&job)["error_code"], "SSD-TRF-003");

        for (error, stage, role, kind) in [
            (
                "manifest HTTP Error 404",
                "manifest",
                "manifest_root",
                "not_found",
            ),
            ("seçilen ses timed out", "audio", "audio", "timeout"),
            (
                "initialization TLS failure",
                "initialization",
                "initialization",
                "tls",
            ),
            (
                "fragment HTTP Error 403",
                "segment",
                "media_segment",
                "access_denied",
            ),
            (
                "verification checksum mismatch",
                "validation",
                "output",
                "verification",
            ),
            (
                "medya analizi başarısız: resolve host",
                "discovery",
                "discovery",
                "dns",
            ),
        ] {
            job.request.url = if stage == "discovery" {
                "https://page.example/watch".into()
            } else {
                "https://cdn.example/master.m3u8".into()
            };
            job.error = Some(error.into());
            let exported = diagnostic_job(&job);
            assert_eq!(exported["failed_stage"], stage);
            assert_eq!(exported["request_role"], role);
            assert_eq!(exported["error_kind"], kind);
        }

        job.request.kind = DownloadKind::Video;
        job.error = Some("connection reset for https://cdn.example/403404.bin".into());
        let exported = diagnostic_job(&job);
        assert_eq!(exported["failed_stage"], "source");
        assert_eq!(exported["request_role"], "source");
        assert_eq!(exported["error_kind"], "other");

        job.error = Some("SSD-TRF-002 The video and audio streams could not be merged losslessly: [matroska @ 0] Error muxing a packet".into());
        let exported = diagnostic_job(&job);
        assert_eq!(exported["failed_stage"], "source");
        assert_eq!(exported["error_kind"], "merge");
    }

    #[test]
    fn status_page_enforces_the_public_page_limit() {
        let (app, root) = isolated_app();
        assert!(app
            .dispatch_result(Action::StatusPage {
                offset: 0,
                limit: 1,
                ids: Vec::new(),
            })
            .is_ok());
        assert!(app
            .dispatch_result(Action::StatusPage {
                offset: 0,
                limit: 0,
                ids: Vec::new(),
            })
            .is_err());
        assert!(app
            .dispatch_result(Action::StatusPage {
                offset: 0,
                limit: 501,
                ids: Vec::new(),
            })
            .is_err());

        app.shutdown();
        cleanup(root);
    }

    #[test]
    fn a_status_page_holds_only_the_jobs_it_is_asked_for() {
        let (app, root) = isolated_app();
        let ids: Vec<String> = (0..3)
            .map(|index| {
                let request = AddRequest {
                    url: format!("https://files.example/{index}.zip"),
                    kind: DownloadKind::File,
                    // The job waits for its time and performs no network I/O.
                    start_at: Some(chrono::Utc::now().timestamp() + 3_600),
                    ..Default::default()
                };
                let added = app.dispatch_result(Action::Add { request }).unwrap();
                added.job_ids[0].clone()
            })
            .collect();
        let listed = |offset: usize, limit: usize, asked: &[String]| {
            let page = app.snapshot_page(offset, limit, asked);
            let ids: Vec<String> = page.jobs.iter().map(|job| job.id.clone()).collect();
            (ids, page.next_offset, page.total_jobs)
        };
        assert_eq!(listed(0, 100, &[]).0.len(), 3);
        let asked = [ids[2].clone(), "removed".into(), ids[0].clone()];
        let (mut both, next, total) = listed(0, 100, &asked);
        both.sort();
        let mut expected = vec![ids[0].clone(), ids[2].clone()];
        expected.sort();
        assert_eq!((both, next, total), (expected, None, 2));
        assert_eq!(listed(0, 1, &asked).1, Some(1));
        assert_eq!(listed(1, 1, &asked).1, None);

        app.shutdown();
        cleanup(root);
    }

    /// The newest line the process-global session writer rendered that contains `marker`. The
    /// writer is started once per process, so the shared ring of recent lines is the
    /// observation that holds whichever test started it and whichever data directory it uses.
    fn relay_line(marker: &str) -> Option<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if let Some(line) = crate::logging::recent(200)
                .into_iter()
                .rev()
                .find(|line| line.contains(marker))
            {
                return Some(line);
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    #[test]
    fn relay_log_receipt_and_lines_cover_accepted_events() {
        let (app, root) = isolated_app();
        let job = "relayjob0001";
        let result = app
            .dispatch_result(Action::Log {
                request: LogBatch {
                    events: vec![
                        RelayEvent {
                            event: "ext.relay.capture.ok".into(),
                            level: Some("info".into()),
                            outcome: Some("ok".into()),
                            code: Some("SSD-EXT-010".into()),
                            host: Some("site.example".into()),
                            job: Some(job.into()),
                            detail: Some("capture relayed from the extension".into()),
                        },
                        RelayEvent {
                            event: "ext.relay.page.scanned".into(),
                            level: Some("warn".into()),
                            outcome: Some("partial".into()),
                            code: None,
                            host: Some("cdn.example".into()),
                            job: None,
                            detail: None,
                        },
                    ],
                },
            })
            .unwrap();
        let receipt = result.log.expect("relay batches return a receipt");
        assert_eq!(receipt.accepted, 2);
        assert_eq!(receipt.rejected, 0);
        assert!(
            crate::logging::session_id().is_some(),
            "opening the app starts the session log"
        );

        let captured = relay_line("ext.relay.capture.ok")
            .expect("the relayed event should reach the session writer");
        assert!(captured.contains("SSD-EXT-010"), "{captured}");
        assert!(captured.contains("site=site.example"), "{captured}");
        assert!(captured.contains(&format!("job={job}")), "{captured}");
        let scanned = relay_line("ext.relay.page.scanned")
            .expect("the second relayed event should reach the session writer");
        assert!(scanned.contains("site=cdn.example"), "{scanned}");

        app.shutdown();
        cleanup(root);
    }

    /// Released extensions name the site of every page the user opens in their events. Only what
    /// the user hands over may name one.
    #[test]
    fn a_page_event_of_the_extension_is_recorded_without_its_site() {
        let (app, root) = isolated_app();
        let event = |name: &str, host: &str, detail: String| RelayEvent {
            event: name.into(),
            level: Some("info".into()),
            outcome: Some("ok".into()),
            code: None,
            host: Some(host.into()),
            job: None,
            detail: Some(detail),
        };
        app.dispatch_result(Action::Log {
            request: LogBatch {
                events: vec![
                    event(
                        "ext.content.session",
                        "private-page.example",
                        "page-mark-7f1c https://private-page.example/a".into(),
                    ),
                    event(
                        "content.session",
                        "private-page.example",
                        "unnamed-mark-7f1c".into(),
                    ),
                    event(
                        "ext.takeover.refused",
                        "handed-over.example",
                        "handover-mark-7f1c".into(),
                    ),
                ],
            },
        })
        .unwrap();
        let page = relay_line("page-mark-7f1c").expect("the event itself is recorded");
        assert!(page.contains("ext.content.session"), "{page}");
        assert!(!page.contains("private-page.example"), "{page}");
        let unnamed = relay_line("unnamed-mark-7f1c").expect("the event itself is recorded");
        assert!(!unnamed.contains("private-page.example"), "{unnamed}");
        let handover = relay_line("handover-mark-7f1c").expect("the event is recorded");
        assert!(handover.contains("site=handed-over.example"), "{handover}");

        app.shutdown();
        cleanup(root);
    }

    #[test]
    fn a_scanned_link_is_the_address_its_html_stands_for() {
        let page = url::Url::parse("https://files.example/list/").unwrap();
        let resolved = |html: &str| {
            html_links(html)
                .iter()
                .map(|link| page.join(link).unwrap().to_string())
                .collect::<Vec<_>>()
        };
        for (html, expected) in [
            (
                r#"<a href="Tom%20&amp;%20Jerry.mp4">"#,
                "https://files.example/list/Tom%20&%20Jerry.mp4",
            ),
            (
                "<a href='get.zip?id=7&#038;token=a&#x26;n=1'>",
                "https://files.example/list/get.zip?id=7&token=a&n=1",
            ),
            (
                "<a class=file href=/bare.zip>",
                "https://files.example/bare.zip",
            ),
            (
                "<a href=bare.zip?a=1&amp;b=2 class=file>",
                "https://files.example/list/bare.zip?a=1&b=2",
            ),
            // An ampersand that begins no reference stands for itself.
            (
                r#"<a href="a.zip?x=1&copy=2&y;z&">"#,
                "https://files.example/list/a.zip?x=1&copy=2&y;z&",
            ),
        ] {
            assert_eq!(resolved(html), [expected], "{html}");
        }
        assert!(
            resolved("<script>if (a) location.href=next;</script>").is_empty(),
            "a script that assigns an address is no link"
        );
    }

    /// A site of one page with a link to `/file.zip`. It answers once `open` is set.
    struct PageServer {
        url: String,
        asked: Arc<std::sync::atomic::AtomicUsize>,
        open: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
    }

    impl PageServer {
        fn start(open: bool) -> Self {
            use std::io::{Read as _, Write as _};
            use std::time::Duration;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let server = Self {
                url: format!("http://{}/index.html", listener.local_addr().unwrap()),
                asked: Arc::default(),
                open: Arc::new(AtomicBool::new(open)),
                stop: Arc::default(),
            };
            let (asked, open, stop) = (
                server.asked.clone(),
                server.open.clone(),
                server.stop.clone(),
            );
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    let (asked, open, stop) = (asked.clone(), open.clone(), stop.clone());
                    std::thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                        let mut request = Vec::new();
                        let mut buffer = [0u8; 512];
                        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                            match stream.read(&mut buffer) {
                                Ok(0) => return,
                                Ok(count) => request.extend_from_slice(&buffer[..count]),
                                Err(_) if stop.load(Ordering::Acquire) => return,
                                Err(_) => {}
                            }
                        }
                        asked.fetch_add(1, Ordering::AcqRel);
                        while !open.load(Ordering::Acquire) {
                            if stop.load(Ordering::Acquire) {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        let body = "<a href=\"/file.zip\">file</a>";
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    });
                }
            });
            server
        }

        fn wait_until_asked(&self) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while self.asked.load(Ordering::Acquire) == 0 {
                assert!(std::time::Instant::now() < deadline, "no request arrived");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        fn request(&self, id: &str) -> SiteCrawlRequest {
            SiteCrawlRequest {
                url: self.url.clone(),
                request_id: Some(id.into()),
                policy: None,
            }
        }
    }

    impl Drop for PageServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
        }
    }

    #[test]
    fn a_scan_that_a_newer_one_replaced_leaves_the_newer_result_alone() {
        let (app, root) = isolated_app();
        let (slow, quick) = (PageServer::start(false), PageServer::start(true));
        let older = {
            let app = app.clone();
            let request = slow.request("older");
            std::thread::spawn(move || app.dispatch_result(Action::CrawlSite { request }))
        };
        slow.wait_until_asked();
        let newer = app
            .dispatch_result(Action::CrawlSite {
                request: quick.request("newer"),
            })
            .unwrap()
            .crawl
            .unwrap();
        slow.open.store(true, Ordering::Release);
        let _ = older.join().unwrap();

        let added = app
            .dispatch_result(Action::AddCrawlCandidates {
                request_id: newer.request_id,
                candidate_ids: vec![newer.candidates[0].id.clone()],
                queue_id: None,
                directory: None,
            })
            .expect("the newer scan can still be added from");
        assert_eq!(added.job_ids.len(), 1);
        app.shutdown();
        cleanup(root);
    }

    #[test]
    fn a_scan_ends_when_its_window_or_the_app_closes() {
        let (app, root) = isolated_app();
        // The page is never answered.
        let site = PageServer::start(false);
        let scan = |id: &str| {
            let app = app.clone();
            let request = site.request(id);
            std::thread::spawn(move || app.dispatch_result(Action::CrawlSite { request }))
        };
        let stopped = |scan: std::thread::JoinHandle<Result<CommandResult>>| {
            let error = scan.join().unwrap().expect_err("the scan has no result");
            assert!(error.is::<ScanStopped>(), "{error:#}");
        };

        let closed = scan("closed");
        site.wait_until_asked();
        app.stop_scan("another");
        assert!(
            !closed.is_finished(),
            "closing another scan's window ends no scan"
        );
        app.stop_scan("closed");
        stopped(closed);
        let told = app.snapshot().messages.pop().unwrap();
        assert!(!told.error, "the user ended it: {}", told.text);

        site.asked.store(0, Ordering::Release);
        let running = scan("running");
        site.wait_until_asked();
        app.shutdown();
        stopped(running);
        cleanup(root);
    }

    /// A stored job with the fields every release has written; the rest take their defaults.
    fn stored_job(root: &Path, state: &str, error: Option<&str>) -> Job {
        let id = uuid::Uuid::new_v4().to_string();
        let path = root.join("out").join("file.bin");
        serde_json::from_value(serde_json::json!({
            "id": id,
            "request": {"url": "https://files.example/file.bin", "kind": "file"},
            "name": "file.bin",
            "state": state,
            "path": path,
            "claim": path,
            "work_dir": crate::recovery::work_dir(&path, &id),
            "downloaded": 0,
            "speed": 0,
            "error": error,
            "phase": "",
            "created_at": 1,
            "updated_at": 1,
            "attempts": 1,
        }))
        .unwrap()
    }

    fn wait_for_message(app: &App, part: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !app
            .snapshot()
            .messages
            .iter()
            .any(|message| message.text.contains(part))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "no message names {part}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn a_report_about_a_download_carries_the_code_of_that_download() {
        let root =
            std::env::temp_dir().join(format!("ssdownload-app-test-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::new(root.clone()).unwrap();
        let job = stored_job(
            &root,
            "failed",
            Some("SSD-NET-005 The server does not have the file"),
        );
        let mut store = crate::store::Store::open(&paths.database).unwrap();
        store.save_settings(&Settings::default()).unwrap();
        store.save_job(&job).unwrap();
        drop(store);
        let app = App::open(paths).unwrap();
        // An analysis of another address failed before.
        app.inner.ui.lock().unwrap().inspect_error_code = Some("SSD-MED-007".into());

        app.dispatch(Action::Report {
            job_id: Some(job.id.clone()),
        })
        .unwrap();
        wait_for_message(&app, "SSDownload-hata-");
        let failure = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|entry| entry.path().join("hata.json"))
            .find(|file| file.is_file())
            .expect("the report folder holds the failure");
        let failure: serde_json::Value =
            serde_json::from_slice(&std::fs::read(failure).unwrap()).unwrap();
        assert_eq!(failure["job_id"], job.id);
        assert_eq!(failure["code"], "SSD-NET-005");

        app.shutdown();
        cleanup(root);
    }

    /// The extension names the site of a page in its events. The log of a profile keeps them; a
    /// package that is made to be handed on holds those of the downloads only.
    #[test]
    fn a_diagnostics_package_names_no_site_that_no_download_is_about() {
        let root =
            std::env::temp_dir().join(format!("ssdownload-app-test-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::new(root.clone()).unwrap();
        let mut store = crate::store::Store::open(&paths.database).unwrap();
        store.save_settings(&Settings::default()).unwrap();
        store
            .save_job(&stored_job(&root, "failed", Some("SSD-NET-005 Not found")))
            .unwrap();
        drop(store);
        let now = chrono::Local::now();
        let day = now.format("%Y%m%d");
        let (mut events, mut lines) = (String::new(), String::new());
        for (event, host) in [
            ("ext.content.session", "visited.example"),
            ("ext.submit", "files.example"),
            ("job.stage", "cdn.example"),
        ] {
            let entry = serde_json::json!({
                "ts": now.to_rfc3339(),
                "session": "a",
                "channel": "app",
                "event": event,
                "level": "info",
                "outcome": "ok",
                "host": host,
            });
            events.push_str(&format!("{entry}\n"));
            lines.push_str(&format!(
                "{} INFO  app | {event} | ok | site={host}\n",
                now.format("%Y-%m-%d %H:%M:%S")
            ));
        }
        let logs = root.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join(format!("events-{day}.jsonl")), events).unwrap();
        std::fs::write(logs.join(format!("ssdownload-{day}.log")), lines).unwrap();
        let app = App::open(paths).unwrap();

        app.dispatch(Action::ExportDiagnostics).unwrap();
        wait_for_message(&app, "SSDownload-teshis-");
        let package = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.is_dir() && path.to_string_lossy().contains("SSDownload-teshis-"))
            .expect("the package folder");
        for file in [
            format!("logs/events-{day}.jsonl"),
            format!("logs/ssdownload-{day}.log"),
            "session.json".into(),
        ] {
            let text = std::fs::read_to_string(package.join(&file)).unwrap();
            for kept in ["files.example", "cdn.example"] {
                assert!(text.contains(kept), "{file} lost {kept}: {text}");
            }
            assert!(!text.contains("visited.example"), "{file}: {text}");
        }

        app.shutdown();
        cleanup(root);
    }

    /// Names the profile the test process of `in_own_process` opens.
    const PROFILE_TO_OPEN: &str = "SSDOWNLOAD_TEST_PROFILE";

    /// The event log belongs to the process and starts once, so what a starting app writes is
    /// read from a process of its own: the calling test runs itself again, where this opens the
    /// profile, waits until its log holds `event` and returns `None`. The first run gets the
    /// events the other one logged.
    fn in_own_process(test: &str, root: &Path, event: &str) -> Option<Vec<serde_json::Value>> {
        let logged = |root: &Path| {
            let mut events = Vec::new();
            for entry in std::fs::read_dir(root.join("logs")).into_iter().flatten() {
                let path = entry.unwrap().path();
                if path
                    .extension()
                    .is_some_and(|extension| extension == "jsonl")
                {
                    let text = std::fs::read_to_string(path).unwrap();
                    events.extend(
                        text.lines()
                            .filter_map(|line| serde_json::from_str(line).ok()),
                    );
                }
            }
            events
        };
        if let Some(profile) = std::env::var_os(PROFILE_TO_OPEN) {
            let profile = std::path::PathBuf::from(profile);
            let app = App::open(AppPaths::new(profile.clone()).unwrap());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline
                && !logged(&profile)
                    .iter()
                    .any(|entry: &serde_json::Value| entry["event"] == event)
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if let Ok(app) = app {
                app.shutdown();
            }
            return None;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("app::tests::{test}")])
            .env(PROFILE_TO_OPEN, root)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        Some(logged(root))
    }

    #[test]
    fn a_starting_app_logs_the_download_it_completes_from_its_record() {
        let root =
            std::env::temp_dir().join(format!("ssdownload-app-test-{}", uuid::Uuid::new_v4()));
        if std::env::var_os(PROFILE_TO_OPEN).is_none() {
            let paths = AppPaths::new(root.clone()).unwrap();
            let mut store = crate::store::Store::open(&paths.database).unwrap();
            store.save_settings(&Settings::default()).unwrap();
            let job = stored_job(&root, "downloading", None);
            store.save_job(&job).unwrap();
            // The app stopped after the finished file was placed and before the job was saved.
            std::fs::create_dir_all(job.path.parent().unwrap()).unwrap();
            crate::recovery::claim(&job.path, &job.id).unwrap();
            let work_file = crate::recovery::prepare_work(&job).unwrap();
            std::fs::write(&work_file, b"bytes").unwrap();
            let finished = TransferResult {
                path: work_file,
                bytes: 5,
                warning: None,
            };
            crate::recovery::publish(&paths, &job, finished).unwrap();
        }
        let Some(events) = in_own_process(
            "a_starting_app_logs_the_download_it_completes_from_its_record",
            &root,
            "job.recovered",
        ) else {
            return;
        };
        assert!(
            events.iter().any(|event| event["event"] == "job.recovered"),
            "{events:?}"
        );
        cleanup(root);
    }

    #[test]
    fn an_app_that_cannot_open_its_queue_logs_why() {
        let root =
            std::env::temp_dir().join(format!("ssdownload-app-test-{}", uuid::Uuid::new_v4()));
        if std::env::var_os(PROFILE_TO_OPEN).is_none() {
            let paths = AppPaths::new(root.clone()).unwrap();
            crate::store::Store::open(&paths.database)
                .unwrap()
                .save_settings(&Settings::default())
                .unwrap();
            // A database of a later version is refused.
            rusqlite::Connection::open(&paths.database)
                .unwrap()
                .pragma_update(None, "user_version", 9_999)
                .unwrap();
        }
        let Some(events) = in_own_process(
            "an_app_that_cannot_open_its_queue_logs_why",
            &root,
            "app.start_failed",
        ) else {
            return;
        };
        let failure = events
            .iter()
            .find(|event| event["event"] == "app.start_failed")
            .unwrap_or_else(|| panic!("no reason in {events:?}"));
        assert_eq!(failure["outcome"], "failed");
        assert!(failure["detail"]
            .as_str()
            .is_some_and(|text| !text.is_empty()));
        cleanup(root);
    }

    /// One malformed event name is counted as rejected while the rest of the batch is still
    /// recorded: a single bad entry must not silence a whole report.
    #[test]
    fn relay_log_counts_a_malformed_event_name_as_rejected() {
        let (app, root) = isolated_app();
        let receipt = app
            .dispatch_result(Action::Log {
                request: LogBatch {
                    events: vec![
                        RelayEvent {
                            event: "relay.capture.partial".into(),
                            level: None,
                            outcome: Some("partial".into()),
                            code: Some("SSD-EXT-010".into()),
                            host: None,
                            job: None,
                            detail: None,
                        },
                        RelayEvent {
                            event: "Site.Event".into(),
                            level: None,
                            outcome: None,
                            code: None,
                            host: None,
                            job: None,
                            detail: None,
                        },
                    ],
                },
            })
            .expect("a malformed name must not refuse the batch");
        assert_eq!(
            receipt.log.as_ref().map(|log| (log.accepted, log.rejected)),
            Some((1, 1))
        );

        app.shutdown();
        cleanup(root);
    }
}
