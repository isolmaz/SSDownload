//! Timer-driven refresh of open dialogs: job view, media picker population and queueing.

use super::*;
use std::ffi::OsString;

/// The part of a site scan's summary that names the pages that could not be fetched, after the
/// reason of the last failure; empty when none failed.
pub(super) fn failed_pages_note(pages: u32, last_failure: &str) -> String {
    match pages {
        0 => String::new(),
        1 => crate::i18n::ui_format!(
            ", 1 sayfa alınamadı: {0}",
            ", 1 page could not be fetched: {0}",
            last_failure
        ),
        pages => crate::i18n::ui_format!(
            ", {0} sayfa alınamadı: {1}",
            ", {0} pages could not be fetched: {1}",
            pages,
            last_failure
        ),
    }
}

/// The main window has the dialogs follow a saved mode. The first-run wizard can be open before
/// there is a main window, while the command line saves one.
unsafe fn follow_saved_color_mode(dlg: &DialogUi, settings: &Settings) {
    let dark = settings_dark(settings);
    if dark != scheme_dark(dlg.hwnd) {
        apply_dialog_scheme(dlg, dark);
    }
}

pub(super) unsafe fn dialog_timer(dlg: &mut DialogUi) {
    let snapshot = dlg.app.snapshot();
    follow_saved_color_mode(dlg, &snapshot.settings);
    let (hwnd, error) = (dlg.hwnd, dlg.error);
    let adding = match &mut dlg.adding {
        Some(adding) => {
            adding.show(hwnd, error);
            true
        }
        None => false,
    };
    let dlg_ptr = dlg as *mut DialogUi;
    match &mut (*dlg_ptr).kind {
        // The first page runs this timer only when it opens before the main window.
        DialogKind::Wizard(_) | DialogKind::WizardTools(_) if snapshot.quit_requested => {
            DestroyWindow(dlg.hwnd);
            return;
        }
        DialogKind::WizardTools(f) => refresh_wizard_tools(dlg, f, &snapshot),
        DialogKind::Queues(f) => refresh_completion_countdown(dlg.hwnd, f, &snapshot),
        DialogKind::Crawler(f) if !adding => {
            if let Some((_, receiver)) = &f.pending {
                let received = receiver.try_recv();
                match received {
                    Ok(result) => {
                        f.pending = None;
                        enable_control(GetDlgItem(dlg.hwnd, C_SCAN), true);
                        match result {
                            Ok(result) => {
                                SendMessageW(f.list, LB_RESETCONTENT, 0, 0);
                                for candidate in &result.candidates {
                                    let kind = match candidate.kind {
                                        DownloadKind::Video => crate::i18n::ui("Video", "Video"),
                                        DownloadKind::Audio => crate::i18n::ui("Ses", "Audio"),
                                        _ => crate::i18n::ui("Dosya", "File"),
                                    };
                                    let label = wide(&format!("{kind} · {}", candidate.url));
                                    SendMessageW(f.list, LB_ADDSTRING, 0, label.as_ptr() as isize);
                                }
                                let truncated_note = if result.truncated {
                                    crate::i18n::ui(" (sınırda durdu)", " (stopped at the limit)")
                                } else {
                                    ""
                                };
                                let failed_note = failed_pages_note(
                                    result.failed_pages,
                                    result.last_failure.as_deref().unwrap_or_default(),
                                );
                                set_text(dlg.error,&crate::i18n::ui_format!("{0} sayfa, {1} aday, {2} bayt tarandı{truncated_note}{failed_note}; yalnız seçilen adaylar eklenir.", "Scanned {0} pages, {1} candidates, {2} bytes{truncated_note}{failed_note}; only the selected candidates are added.", result.pages_scanned, result.candidates.len(), result.bytes_scanned, failed_note = failed_note, truncated_note = truncated_note));
                                enable_control(
                                    GetDlgItem(dlg.hwnd, C_ADD),
                                    !result.candidates.is_empty(),
                                );
                                f.result = Some(result);
                            }
                            Err(error) => set_dialog_error(dlg.hwnd, dlg.error, &error, null_mut()),
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        f.pending = None;
                        enable_control(GetDlgItem(dlg.hwnd, C_SCAN), true);
                        set_dialog_error(
                            dlg.hwnd,
                            dlg.error,
                            crate::i18n::ui(
                                "Site tarama işçisi kapanmış; işlem tamamlandı sayılmadı.",
                                "The site scan worker exited; the operation was not counted as complete.",
                            ),
                            null_mut(),
                        );
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                }
            }
        }
        DialogKind::Tools(f) => {
            let body = tools_report(
                &snapshot.tools,
                snapshot.tool_progress.as_ref(),
                &dlg.app.paths().tools_dir,
            );
            let percent = snapshot
                .tool_progress
                .as_ref()
                .and_then(|p| {
                    p.total
                        .filter(|t| *t > 0)
                        .map(|t| (p.downloaded.saturating_mul(100) / t).min(100) as usize)
                })
                .unwrap_or(0);
            if SendMessageW(f.progress, PBM_GETPOS, 0, 0) as usize != percent {
                SendMessageW(f.progress, PBM_SETPOS, percent, 0);
            }
            if body != f.last_render {
                set_text(f.status, &body);
                // Modern shows the report's scroll bar only while the text overflows.
                if modern() {
                    sync_edit_scrollbar(f.status);
                }
                f.last_render = body;
            }
            enable_control(f.install, !snapshot.installing_tools);
            enable_control(f.update, !snapshot.installing_tools);
            // Only this line's own text is taken back: an error stays until the next action.
            if snapshot.installing_tools != f.installing {
                f.installing = snapshot.installing_tools;
                set_text(
                    dlg.error,
                    if f.installing {
                        crate::i18n::ui(
                            "Araç işlemi arka planda sürüyor; pencereyi açık bırakmanız gerekmez.",
                            "The tool operation is running in the background; you can leave this window open or close it.",
                        )
                    } else {
                        ""
                    },
                );
            }
        }
        DialogKind::Media(f) => {
            if snapshot.inspect_generation != f.inspect_generation {
                // A newer handoff or analysis replaced this picker: it must not
                // queue or rebind a stale selection. The generation, not the
                // reusable request id, decides which round is current.
                (*dlg_ptr).superseded.set(true);
                DestroyWindow(dlg.hwnd);
                return;
            }
            // The selection holds still while its download is added.
            if !adding {
                refresh_media(dlg, f, &snapshot);
            }
        }
        DialogKind::Progress(f) => {
            refresh_job_view(dlg.hwnd, dlg.error, f, &snapshot, &dlg.app.paths().base_dir)
        }
        DialogKind::Events(f) => refresh_event_list(f),
        DialogKind::JobLog(f) => refresh_job_log(f),
        _ => {}
    }
    // The same handoff repeated while its window is open, whether it still
    // shows the selection or the running download: come forward instead of
    // analysing again or opening a second window for one request. The counter,
    // not the sequence, decides - a repeat keeps the launch's own sequence
    // number, so only this window knows it happened.
    if let Some(launch) = snapshot.media_launch.as_ref() {
        if dlg.launch == Some(launch.seq) && launch.raise_seq > dlg.raise_seq {
            dlg.raise_seq = launch.raise_seq;
            activate_window(dlg.hwnd);
        }
    }
}
/// Whether the bar of a job in `state` is red.
fn bar_stopped(state: JobState) -> bool {
    matches!(state, JobState::Failed | JobState::Cancelled)
}

/// Shows `position` on a progress bar in the colour of `state`; `None` is work without a size,
/// for which the bar moves.
pub(super) unsafe fn show_bar(bar: HWND, position: Option<usize>, state: Option<JobState>) {
    let moving = position.is_none();
    let style = GetWindowLongW(bar, GWL_STYLE) as u32;
    if (style & PBS_MARQUEE != 0) != moving {
        let style = if moving {
            style | PBS_MARQUEE
        } else {
            style & !PBS_MARQUEE
        };
        SetWindowLongW(bar, GWL_STYLE, style as i32);
        SendMessageW(
            bar,
            PBM_SETMARQUEE,
            moving as usize,
            SWEEP_FRAME_MS as isize,
        );
    }
    if let Some(position) = position {
        if SendMessageW(bar, PBM_GETPOS, 0, 0) as usize != position {
            SendMessageW(bar, PBM_SETPOS, position, 0);
        }
    }
    if modern() {
        set_progress_state(bar, state);
    } else {
        let bar_state = if state.is_some_and(bar_stopped) {
            PBST_ERROR
        } else {
            PBST_NORMAL
        };
        if SendMessageW(bar, PBM_GETSTATE, 0, 0) as u32 != bar_state {
            SendMessageW(bar, PBM_SETSTATE, bar_state as usize, 0);
        }
    }
}

/// The job this window is showing: the entry at the selected row of the exact
/// ids its handoff queued, in the engine's own order. Never a list position of
/// the main window and never the newest job.
pub(super) fn job_view_job<'a>(snapshot: &'a AppSnapshot, f: &ProgressFields) -> Option<&'a Job> {
    let id = f.ids.get(f.selected)?;
    snapshot.jobs.iter().find(|job| &job.id == id)
}

/// Rewrites the job view from the engine's own state.
///
/// Status, progress, speed and the remaining time come from the tracked job
/// itself, the buttons are enabled for the state it reports, and only
/// `JobState::Completed` arms the output actions: a job that reached its last
/// byte while it is still processing is not a finished download. A job that is
/// no longer in the queue - removed from the main window, or cancelled here -
/// is reported as gone instead of being shown as if it were still running.
pub(super) unsafe fn refresh_job_view(
    hwnd: HWND,
    error: HWND,
    f: &mut ProgressFields,
    snapshot: &AppSnapshot,
    profile: &Path,
) {
    if f.ids.is_empty() {
        set_text(
            error,
            crate::i18n::ui(
                "Bu pencereye bağlı bir indirme yok.",
                "No download is attached to this window.",
            ),
        );
        enable_control(f.action, false);
        enable_control(f.cancel, false);
        enable_control(f.open_file, false);
        enable_control(f.open_folder, false);
        return;
    }
    if f.selected >= f.ids.len() {
        f.selected = f.ids.len() - 1;
    }
    let mut completed = 0usize;
    let mut active = 0usize;
    let mut failed = 0usize;
    let mut cancelled = 0usize;
    let mut missing = 0usize;
    for id in &f.ids {
        match snapshot.jobs.iter().find(|job| &job.id == id) {
            None => missing += 1,
            Some(job) => match job.state {
                JobState::Completed => completed += 1,
                JobState::Failed => failed += 1,
                JobState::Cancelled => cancelled += 1,
                state if state.is_active() => active += 1,
                _ => {}
            },
        }
    }
    let waiting = completed + failed + cancelled + missing < f.ids.len();
    // One line for the whole handoff, so several queued items are never
    // summarised as whichever one happened to be first.
    let mut summary = String::new();
    if f.ids.len() == 1 {
        match job_view_job(snapshot, f) {
            Some(job) => summary.push_str(&job.name),
            None => summary.push_str(crate::i18n::ui(
                "İş artık kuyrukta değil",
                "The job is no longer in the queue",
            )),
        }
    } else {
        summary.push_str(&crate::i18n::ui_format!(
            "{0} indirme",
            "{0} downloads",
            f.ids.len()
        ));
        for (count, label) in [
            (completed, crate::i18n::ui("tamamlandı", "completed")),
            (active, crate::i18n::ui("sürüyor", "running")),
            (failed, crate::i18n::ui("başarısız", "failed")),
            (cancelled, crate::i18n::ui("iptal", "cancelled")),
            (missing, crate::i18n::ui("kuyrukta yok", "not in the queue")),
        ] {
            if count > 0 {
                summary.push_str(&format!(" · {count} {label}"));
            }
        }
    }
    // Whether what the window shows needs another height: a text takes another number of lines, or
    // the details open.
    let mut refit = false;
    let mut write = |label: HWND, value: &str| {
        if text(label) != value {
            let before = text_height(label);
            set_text(label, value);
            refit |= text_height(label) != before;
        }
    };
    write(f.summary, &summary);
    let title = job_view_title(snapshot, &f.ids);
    if text(hwnd) != title {
        set_text(hwnd, &title);
    }
    let shown = job_view_job(snapshot, f);
    write(f.source, &shown.map(job_source).unwrap_or_default());
    let facts = shown.map(job_facts).unwrap_or_default();
    for (value, fact) in f.facts.iter().zip(&facts) {
        write(*value, fact);
    }
    let segments = shown.map(segment_view).unwrap_or_default();
    if segments != f.segments {
        f.segments = segments;
        InvalidateRect(f.segment_bar, null(), 0);
    }
    // A failure shows its reason, which only the details hold, once.
    let failed = shown.is_some_and(|job| job.state == JobState::Failed);
    if failed && !f.failure_shown && !f.details {
        switch_job_details(f);
        refit = true;
    }
    f.failure_shown = failed;

    let mut detail = String::new();
    let action_label: &str;
    let can_control: bool;
    let can_cancel: bool;
    let can_open: bool;
    let mut percent = 0usize;
    let mut processing = false;
    match job_view_job(snapshot, f) {
        None => {
            detail.push_str(&crate::i18n::ui_format!("Bu iş artık kuyrukta değil.\r\nKimlik: {0}\r\n\r\nBaşka bir pencereden kaldırılmış ya da tamamlanmış kayıtlar temizlenmiş olabilir.", "This job is no longer in the queue.\r\nId: {0}\r\n\r\nIt may have been removed from another window, or completed entries may have been cleaned up.", f.ids[f.selected]));
            action_label = crate::i18n::ui("Duraklat", "Pause");
            can_control = false;
            can_cancel = false;
            can_open = false;
        }
        Some(job) => {
            // What the facts above do not show: a phase the status leaves out
            // (why a waiting download waits), the failure, and where the file
            // is saved.
            let phase = job.phase.trim();
            if !phase.is_empty() && !job_status(job).ends_with(phase) {
                detail.push_str(&crate::i18n::ui_format!(
                    "Aşama: {0}\r\n",
                    "Phase: {0}\r\n",
                    without_component_names(phase, &job_own_text(job, profile))
                ));
            }
            if let Some(message) = job.error.as_deref() {
                // The failure and its own text, so the reason is readable here
                // instead of only in the main window's log.
                detail.push_str(&crate::i18n::ui_format!(
                    "Hata: {message}\r\n",
                    "Error: {message}\r\n",
                    message = without_component_names(
                        &failure_text(job, message),
                        &job_own_text(job, profile)
                    )
                ));
            }
            if job.state == JobState::Completed {
                detail.push_str(&crate::i18n::ui_format!(
                    "Kayıt: {0}\r\n",
                    "Saved: {0}\r\n",
                    job.path.display()
                ));
                detail.truncate(detail.trim_end().len());
                percent = 1000;
            } else {
                detail.push_str(&crate::i18n::ui_format!(
                    "Kayıt yeri: {0}",
                    "Save to: {0}",
                    job.path.display()
                ));
                if let Some(total) = job.total.filter(|total| *total > 0) {
                    percent = ((job.downloaded.min(total) as u128 * 1000) / total as u128) as usize;
                }
            }
            processing = job.state == JobState::Processing;
            action_label = match job.state {
                JobState::Failed => crate::i18n::ui("Yeniden dene", "Retry"),
                JobState::Paused | JobState::Cancelled => crate::i18n::ui("Sürdür", "Resume"),
                _ => crate::i18n::ui("Duraklat", "Pause"),
            };
            can_control = can_pause_or_resume(job);
            can_cancel = job.remove_requested.is_none()
                && !matches!(job.state, JobState::Completed | JobState::Cancelled);
            can_open = job.state == JobState::Completed && job.remove_requested.is_none();
        }
    }
    if detail != f.rendered {
        set_text(f.status, &detail);
        // Modern shows the status's scroll bar only while the text overflows.
        if modern() {
            sync_edit_scrollbar(f.status);
        }
        f.rendered = detail;
    }
    // The width of a button follows its text, so a new text or a button that
    // appears is laid out again.
    let mut relayout = false;
    if action_label != f.action_label {
        set_text(f.action, action_label);
        f.action_label = action_label.to_string();
        relayout = true;
    }
    // A failed or cancelled job's bar is full, as in the main list. The work after the download
    // has no size: a full bar would look finished, so the bar moves instead.
    let state = job_view_job(snapshot, f).map(|job| job.state);
    let position = if state.is_some_and(bar_stopped) {
        1000
    } else {
        percent
    };
    show_bar(f.progress, (!processing).then_some(position), state);
    enable_control(f.action, can_control);
    enable_control(f.cancel, can_cancel);
    enable_control(f.open_file, can_open);
    enable_control(f.open_folder, can_open);
    // A failure is the only thing worth reporting, so the button is invisible -
    // not merely disabled - for every other state of the watched job.
    let reportable = job_view_job(snapshot, f)
        .is_some_and(|job| job.state == JobState::Failed || job.error.is_some());
    let was_shown = GetWindowLongPtrW(f.report, GWL_STYLE) as u32 & WS_VISIBLE != 0;
    show_control(f.report, reportable);
    enable_control(f.report, reportable);
    if reportable != was_shown {
        relayout = true;
    }
    if relayout || refit {
        let dlg = dialog_state(hwnd);
        if !dlg.is_null() {
            if refit {
                refit_job_view(&mut *dlg);
            }
            // The window can have its height already, or no room for more.
            layout_dialog(&*dlg);
        }
    }

    // A playlist keeps its own rows in step with the same state the detail
    // shows, so several items can be followed at once. The rows are rewritten
    // only when their text changed, and the row the user picked is selected
    // again afterwards.
    if f.ids.len() > 1 {
        let mut rows = String::new();
        for id in &f.ids {
            match snapshot.jobs.iter().find(|job| job.id == *id) {
                Some(job) => rows.push_str(&format!(
                    "{} - {} · {}\r\n",
                    job.name,
                    state_label(job),
                    format_progress(job)
                )),
                None => rows.push_str(&crate::i18n::ui_format!(
                    "{id}: kuyrukta değil\r\n",
                    "{id}: not in the queue\r\n",
                    id = id
                )),
            }
        }
        if rows != f.rendered_rows {
            let top = SendMessageW(f.list, LB_GETTOPINDEX, 0, 0);
            fill_list(
                f.list,
                rows.split("\r\n").filter(|line| !line.is_empty()),
                f.selected as isize,
                top,
            );
            f.rendered_rows = rows;
        }
    }

    // One notice, when the last item this window still waited for is done. The user may be
    // typing in another program or another window of the app, so the window asks for attention
    // and leaves the foreground alone.
    if f.waiting && !waiting && completed > 0 {
        ask_for_attention(hwnd);
    }
    f.waiting = waiting;
}

/// Flashes the title bar and the taskbar button of `hwnd` until it comes to the front.
unsafe fn ask_for_attention(hwnd: HWND) {
    if GetForegroundWindow() == hwnd {
        return;
    }
    FlashWindowEx(&FLASHWINFO {
        cbSize: size_of::<FLASHWINFO>() as u32,
        hwnd,
        dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG,
        uCount: 0,
        dwTimeout: 0,
    });
}
pub(super) fn media_stream_present(codec: Option<&str>) -> bool {
    codec.is_some_and(|value| value != "none" && value != "unknown")
}

/// Whether the quality list offers `format`: it carries a video stream, or the extractor named
/// no codecs but reported a size, which only a video has.
fn is_video_quality(format: &MediaFormat) -> bool {
    !format.has_drm
        && (media_stream_present(format.video_codec.as_deref())
            || (format.video_codec.is_none()
                && (format.height.is_some() || format.width.is_some())))
}

/// Shows the analysis of this picker's generation: what it is doing while it
/// runs, the form once it has loaded, the error when it failed.
pub(super) unsafe fn refresh_media(dlg: &DialogUi, f: &mut MediaFields, snapshot: &AppSnapshot) {
    refresh_media_renew_jobs(f, snapshot);
    let status = media_status_suffix(f, snapshot);
    // The report button is invisible, not merely disabled, while there
    // is nothing to report, so the normal picker looks unchanged.
    let failed = snapshot.inspect_error.is_some();
    if f.report_shown != failed {
        f.report_shown = failed;
        layout_dialog(dlg);
    }
    if !failed {
        // A report failure the user has read past is dropped as soon as
        // the picker leaves the failed state.
        f.report_error = None;
    }
    enable_control(GetDlgItem(dlg.hwnd, M_REPORT), failed);
    if snapshot.inspecting {
        set_text(
            f.summary,
            &crate::i18n::ui_format!(
                "Video ve çözünürlükler hazırlanıyor.{status}",
                "Preparing videos and resolutions.{status}",
                status = status
            ),
        );
        show_preparing(
            dlg,
            f,
            crate::i18n::ui("İndirme hazırlanıyor...", "Preparing the download..."),
            &crate::i18n::ui_format!(
                "Video bilgileri kaynaktan alınıyor.{status}",
                "Getting the video information from the source.{status}",
                status = status
            ),
            true,
        );
        enable_control(GetDlgItem(dlg.hwnd, M_QUEUE), false);
    } else if let Some(info) = snapshot.media.as_ref() {
        // Filled once, from the analysis of the generation this dialog
        // was created for; the enable below also requires that state.
        if !f.populated {
            // The form takes the preparing state's place in one repaint.
            let shown = IsWindowVisible(dlg.hwnd) != 0;
            if shown {
                SendMessageW(dlg.hwnd, WM_SETREDRAW, 0, 0);
            }
            show_media_form(f);
            populate_media(dlg.hwnd, f, info, &status);
            f.populated = true;
            let audio_allowed = f
                .kind_values
                .iter()
                .any(|(kind, _)| *kind == DownloadKind::Audio);
            enable_control(GetDlgItem(dlg.hwnd, M_MP3), audio_allowed);
            if !f.thumbnail_requested {
                f.thumbnail_requested = true;
                if let Some(url) = info.thumbnail.clone() {
                    load_thumbnail(dlg.hwnd, dlg.app.clone(), url);
                }
            }
            fit_media_picker(dlg);
            layout_dialog(dlg);
            if shown {
                paint_again(dlg.hwnd);
            }
            // "Bir daha sorma": the remembered choice goes straight to the queue, unless this
            // video cannot be saved in its container.
            if f.auto_queue && !f.mkv_for_mp4 {
                PostMessageW(dlg.hwnd, WM_COMMAND, M_QUEUE as usize, 0);
            }
        }
    } else {
        set_text(
            f.summary,
            &crate::i18n::ui_format!(
                "Bu kaynak için indirilebilir video seçenekleri doğrulanamadı.{status}",
                "Downloadable video options could not be verified for this source.{status}",
                status = status
            ),
        );
        // What the user can do with a failed analysis, then the same notes
        // the summary carries.
        let detail = if failed {
            format!(
                "{}{status}",
                crate::i18n::ui(
                    "Nedeni aşağıda. Hata bildir bunun için bir rapor yazar ve klasörünü açar.",
                    "The reason is below. Report problem writes a report on it and opens its folder.",
                )
            )
        } else {
            status.trim_start().to_string()
        };
        show_preparing(
            dlg,
            f,
            &crate::i18n::ui_format!(
                "Bu kaynak için indirilebilir video seçenekleri doğrulanamadı.{status}",
                "Downloadable video options could not be verified for this source.{status}",
                status = ""
            ),
            &detail,
            false,
        );
        f.video_formats.clear();
        enable_control(GetDlgItem(dlg.hwnd, M_QUEUE), false);
        // A failed report keeps its own text on the line until the
        // picker leaves this state; the inspection error would
        // otherwise overwrite it on the next tick.
        if let Some(error) = f
            .report_error
            .as_deref()
            .or(snapshot.inspect_error.as_deref())
        {
            set_dialog_error(dlg.hwnd, dlg.error, error, null_mut());
        }
    }
    update_media_queue_enabled(dlg.hwnd, f, snapshot);
}

/// Puts `title` and `detail` in the picker's preparing state, with its bar
/// moving while `moving` and hidden otherwise. Nothing changes once the form
/// shows.
unsafe fn show_preparing(dlg: &DialogUi, f: &MediaFields, title: &str, detail: &str, moving: bool) {
    if f.held.is_empty() {
        return;
    }
    let bar_shown = GetWindowLongW(f.prep_bar, GWL_STYLE) as u32 & WS_VISIBLE != 0;
    if text(f.prep_title) == title && text(f.prep_detail) == detail && bar_shown == moving {
        return;
    }
    set_text(f.prep_title, title);
    set_text(f.prep_detail, detail);
    show_control(f.prep_bar, moving);
    SendMessageW(
        f.prep_bar,
        PBM_SETMARQUEE,
        moving as usize,
        SWEEP_FRAME_MS as isize,
    );
    layout_dialog(dlg);
}

/// Hides the picker's form behind its preparing state: every shown control
/// but the preparing ones, Advanced options, Cancel and the error line.
pub(super) unsafe fn hold_media_form(hwnd: HWND, error: HWND, f: &mut MediaFields) {
    let kept = [
        f.prep_title,
        f.prep_detail,
        f.prep_bar,
        error,
        GetDlgItem(hwnd, D_ADVANCED),
        GetDlgItem(hwnd, D_CANCEL),
    ];
    let mut child = GetWindow(hwnd, GW_CHILD);
    while !child.is_null() {
        if !kept.contains(&child) && GetWindowLongW(child, GWL_STYLE) as u32 & WS_VISIBLE != 0 {
            show_control(child, false);
            f.held.push(child);
        }
        child = GetWindow(child, GW_HWNDNEXT);
    }
}

/// Ends the preparing state: its controls go and the form it held back shows.
pub(super) unsafe fn show_media_form(f: &mut MediaFields) {
    if f.held.is_empty() {
        return;
    }
    SendMessageW(f.prep_bar, PBM_SETMARQUEE, 0, 0);
    for control in [f.prep_title, f.prep_detail, f.prep_bar] {
        show_control(control, false);
    }
    for control in f.held.drain(..) {
        show_control(control, true);
    }
}

/// Extra picker status lines: the browser session state this handoff carried and
/// the pending source refresh it can serve. Kept out of the layout so the
/// recorded 640x420 geometry stays intact.
pub(super) fn media_status_suffix(f: &MediaFields, snapshot: &AppSnapshot) -> String {
    let mut parts: Vec<String> = Vec::new();
    match f.session_consent {
        Some(true) => {
            parts.push(crate::i18n::ui("Site oturumu: dahil", "Site session: included").to_string())
        }
        Some(false) => {
            parts.push(crate::i18n::ui("Site oturumu: yok", "Site session: none").to_string())
        }
        None => {}
    }
    if let Some(job) = snapshot
        .jobs
        .iter()
        .find(|job| f.renew_ids.iter().any(|id| id == &job.id))
    {
        parts.push(crate::i18n::ui_format!(
            "Bekleyen iş: {0} · kaynağı yenilemek için Gelişmiş seçenekler",
            "Pending job: {0} · use Advanced options to refresh the source",
            job.name
        ));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("\r\n{}", parts.join(" · "))
    }
}

/// Pending source refresh jobs this picker can rebind, in snapshot order.
pub(super) fn media_renew_jobs(snapshot: &AppSnapshot) -> Vec<(String, String)> {
    snapshot
        .jobs
        .iter()
        .filter(|job| job.state == JobState::AwaitingSource && source_refresh_available(job))
        .map(|job| (job.id.clone(), job.name.clone()))
        .collect()
}

/// The quality list's text of `format`; `mkv_only` when MP4 cannot hold a download of it.
pub(super) fn media_format_label(format: &MediaFormat, mkv_only: bool) -> String {
    let dimensions = match (format.width, format.height) {
        (Some(width), Some(height)) => format!("{width}×{height}"),
        (_, Some(height)) => format!("{height}p"),
        _ => crate::i18n::ui("çözünürlük bilinmiyor", "resolution unknown").to_string(),
    };
    let fps = format
        .fps
        .map(|value| format!(" · {value:.2} FPS"))
        .unwrap_or_else(|| crate::i18n::ui(" · FPS bilinmiyor", " · FPS unknown").to_string());
    let codec = format
        .video_codec
        .as_deref()
        .filter(|value| media_stream_present(Some(value)))
        .map(|value| format!(" · {value}"))
        .unwrap_or_default();
    let range = format
        .dynamic_range
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(|value| format!(" · {value}"))
        .unwrap_or_default();
    let size = format
        .filesize
        .map(|value| format!(" · {}", size_text(value, format.size_estimated)))
        .unwrap_or_default();
    let container = if mkv_only {
        crate::i18n::ui(" · yalnız MKV", " · MKV only")
    } else {
        ""
    };
    format!(
        "{} - {} · {}{}{}{}{}{}",
        format.id, dimensions, format.extension, container, fps, codec, range, size
    )
}

fn size_text(bytes: u64, estimated: bool) -> String {
    format!(
        "{}{}",
        if estimated { "≈ " } else { "" },
        format_bytes(bytes)
    )
}

/// The size the selected video and audio streams add up to, and whether any part of it is an
/// estimate; without a video format, the audio alone. A format that carries its own audio
/// stands alone; separate audio formats add their sizes where known. An HLS variant's bitrate
/// already covers its audio renditions, which carry none.
pub(super) fn selected_media_size(
    video: Option<&MediaFormat>,
    audio: &[&MediaFormat],
) -> Option<(u64, bool)> {
    let Some(video) = video else {
        let sizes = audio
            .iter()
            .filter_map(|format| format.filesize)
            .collect::<Vec<_>>();
        return (!sizes.is_empty()).then(|| {
            (
                sizes.iter().sum(),
                audio.iter().any(|format| format.size_estimated),
            )
        });
    };
    let mut total = video.filesize?;
    let mut estimated = video.size_estimated;
    if !media_stream_present(video.audio_codec.as_deref()) {
        for format in audio {
            if let Some(size) = format.filesize {
                total += size;
                estimated |= format.size_estimated;
            }
        }
    }
    Some((total, estimated))
}

fn choose_quality(request: &mut AddRequest, format: Option<&MediaFormat>) {
    request.video_format_id = format.map(|format| format.id.clone());
    request.exact_height = format.and_then(|format| format.height);
    request.max_height = request.exact_height;
}

/// A playlist takes the height bound and the audio language for every item; item-specific format
/// and track ids do not apply across items.
fn drop_item_choices(request: &mut AddRequest) {
    request.playlist = true;
    request.video_format_id = None;
    request.exact_height = None;
    request.audio_format_id = None;
    request.audio_tracks.clear();
    request.external_subtitles.clear();
}

/// Shows the container the selected streams go into: MKV where MP4 is chosen and cannot hold
/// them, and MP4 again once it can. The file name's extension follows, and the size line says
/// why MKV took the place of MP4.
pub(super) unsafe fn fit_media_output(f: &mut MediaFields) {
    let shown = f
        .kind_values
        .get(combo_index(f.kind).max(0) as usize)
        .and_then(|(_, container)| container.clone());
    let mp4_chosen = match shown.as_deref() {
        Some("mkv") => f.mkv_for_mp4,
        container => container == Some("mp4"),
    };
    let replaced = f.mkv_for_mp4;
    f.mkv_for_mp4 = mp4_chosen && {
        let mut request = chosen_streams(f, DownloadKind::Video, Some("mp4".into()));
        if check(f.playlist) || !text(f.playlist_items).trim().is_empty() {
            drop_item_choices(&mut request);
        }
        crate::media::needs_mkv(&request, &f.info)
    };
    let container = match shown.as_deref() {
        _ if f.mkv_for_mp4 => Some("mkv"),
        _ if mp4_chosen => Some("mp4"),
        container => container,
    };
    if container != shown.as_deref() {
        let index = f
            .kind_values
            .iter()
            .position(|(_, value)| value.as_deref() == container);
        if let Some(index) = index {
            combo_select(f.kind, index as i32);
        }
    }
    if let Some(container) = container {
        let name = text(f.name);
        let renamed = f
            .kind_values
            .iter()
            .filter_map(|(_, other)| other.as_deref())
            .filter(|other| *other != container)
            .find_map(|other| {
                let stem = name.len().checked_sub(other.len() + 1)?;
                name.get(stem..)?
                    .eq_ignore_ascii_case(&format!(".{other}"))
                    .then(|| format!("{}.{container}", &name[..stem]))
            });
        if let Some(renamed) = renamed {
            set_text(f.name, &renamed);
        }
    }
    refresh_media_size(f);
    if f.mkv_for_mp4 && !replaced {
        // The size line never has the focus, so a screen reader has to be told of it.
        NotifyWinEvent(
            EVENT_SYSTEM_ALERT,
            f.size,
            OBJID_CLIENT,
            CHILDID_SELF as i32,
        );
    }
}

/// `f.base` with the output kind, the quality and the audio tracks chosen in the picker.
unsafe fn chosen_streams(
    f: &MediaFields,
    kind: DownloadKind,
    container: Option<String>,
) -> AddRequest {
    let mut request = f.base.clone();
    request.kind = kind;
    request.format_id = None;
    request.video_format_id = None;
    request.max_height = None;
    request.exact_height = None;
    request.audio_format_id = None;
    request.audio_language = None;
    request.audio_tracks.clear();
    request.container = None;
    if kind == DownloadKind::Video {
        let selected_format = f
            .video_formats
            .get(combo_index(f.format).max(0) as usize)
            .and_then(|format| format.as_ref());
        choose_quality(&mut request, selected_format);
        request.container = container;
    }
    let mut audio: Vec<AudioSelection> = selected_list_indexes(f.audio_tracks)
        .into_iter()
        .filter_map(|index| f.audio_values.get(index).cloned())
        .collect();
    if audio.len() == 1 {
        let selection = audio.remove(0);
        request.audio_format_id = Some(selection.id);
        request.audio_language = selection.language;
    } else if kind == DownloadKind::Video {
        request.audio_tracks = audio;
    }
    request
}

pub(super) unsafe fn refresh_media_size(f: &MediaFields) {
    // The streams the download will take, so the automatic quality counts what the selector
    // picks for the chosen container rather than the first listed quality.
    let total = f
        .kind_values
        .get(combo_index(f.kind).max(0) as usize)
        .cloned()
        .and_then(|(kind, container)| {
            let request = chosen_streams(f, kind, container);
            let formats = crate::media::selected_formats(&request, &f.info);
            if kind != DownloadKind::Video {
                return selected_media_size(None, &formats);
            }
            let (video, audio): (Vec<_>, Vec<_>) = formats
                .into_iter()
                .partition(|format| format.video_codec.as_deref() != Some("none"));
            selected_media_size(Some(video.first()?), &audio)
        });
    let size = total
        .map(|(bytes, estimated)| size_text(bytes, estimated))
        .unwrap_or_else(|| crate::i18n::ui("bilinmiyor", "unknown").into());
    let mut line =
        crate::i18n::ui_format!("Toplam boyut: {size}", "Total size: {size}", size = size);
    if f.mkv_for_mp4 {
        line.push_str(crate::i18n::ui(
            " · MKV olarak kaydedilir: MP4 bu seçimi tutamaz",
            " · Saved as MKV: MP4 cannot hold this selection",
        ));
    }
    set_text(f.size, &line);
}

pub(super) unsafe fn refresh_external_subtitle_list(f: &MediaFields) {
    SendMessageW(f.external_list, LB_RESETCONTENT, 0, 0);
    for subtitle in &f.external_values {
        let label = format!(
            "{} · {}{}",
            subtitle.language,
            if subtitle.label.trim().is_empty() {
                &subtitle.url
            } else {
                &subtitle.label
            },
            if subtitle.is_default {
                crate::i18n::ui(" · varsayılan", " · default")
            } else {
                ""
            }
        );
        let value = wide(&label);
        SendMessageW(f.external_list, LB_ADDSTRING, 0, value.as_ptr() as isize);
    }
}

pub(super) unsafe fn selected_list_indexes(list: HWND) -> Vec<usize> {
    let count = SendMessageW(list, LB_GETSELCOUNT, 0, 0) as i32;
    if count <= 0 {
        return Vec::new();
    }
    let mut indexes = vec![0i32; count as usize];
    SendMessageW(
        list,
        LB_GETSELITEMS,
        count as usize,
        indexes.as_mut_ptr() as isize,
    );
    indexes
        .into_iter()
        .filter(|index| *index >= 0)
        .map(|index| index as usize)
        .collect()
}

/// A live/processing broadcast has no finished caption track to require by default.
/// For finite media, prefer authored captions, then the extractor's original-language
/// ASR track rather than an alphabetically first on-demand translation (e.g. Afar).
pub(super) fn subtitle_default_index(tracks: &[SubtitleTrack], is_live: bool) -> Option<usize> {
    if is_live {
        return None;
    }
    tracks
        .iter()
        .position(|track| !track.automatic)
        .or_else(|| {
            tracks
                .iter()
                .position(|track| track.language.ends_with("-orig"))
        })
        .or_else(|| (!tracks.is_empty()).then_some(0))
}

/// The embedded subtitle the picker selects by itself. A download takes embedded or external
/// subtitles, so there is none beside the ones the page handed over or the user added.
pub(super) fn own_subtitle_default(f: &MediaFields) -> Option<usize> {
    if f.subtitle_none || !f.base.subtitle_tracks.is_empty() || !f.external_values.is_empty() {
        return None;
    }
    subtitle_default_index(&f.subtitle_values, f.info.is_live)
}

/// Explicit session choices take precedence over automatic preselection.
pub(super) fn subtitle_default_selected(
    subtitle_none: bool,
    previous: &[SubtitleSelection],
    track: &SubtitleTrack,
    is_default: bool,
) -> bool {
    if subtitle_none {
        return false;
    }
    if previous.is_empty() {
        return is_default;
    }
    previous
        .iter()
        .any(|current| current.language == track.language && current.automatic == track.automatic)
}

/// Extension a name without one ends with, for the kind currently chosen.
pub(super) unsafe fn media_extension(f: &MediaFields) -> String {
    let kind = f
        .kind_values
        .get(combo_index(f.kind).max(0) as usize)
        .map(|(kind, _)| *kind);
    match kind {
        Some(DownloadKind::Audio) => f.base.audio_format.clone().unwrap_or_else(|| "m4a".into()),
        _ => f.base.container.clone().unwrap_or_else(|| "mp4".into()),
    }
}

/// The picker's editable name. An empty field keeps the derived default; a name
/// without an extension gets the selected container's. A separator is refused
/// the same way the desktop's own add dialog refuses it.
pub(super) unsafe fn edited_media_name(
    f: &MediaFields,
    extension: &str,
) -> std::result::Result<Option<String>, (String, HWND)> {
    let value = text(f.name).trim().to_string();
    if value.is_empty() {
        return Ok(None);
    }
    if value
        .chars()
        .any(|character| matches!(character, '\\' | '/'))
    {
        return Err((
            crate::i18n::ui(
                "Dosya adı klasör ayırıcı içeremez.",
                "The file name cannot contain a folder separator.",
            )
            .to_string(),
            f.name,
        ));
    }
    let leaf = value.rsplit(['/', '\\']).next().unwrap_or("");
    if leaf.contains('.') {
        Ok(Some(value))
    } else {
        Ok(Some(format!("{value}.{extension}")))
    }
}

/// Names the page the analysis was made for when it is not the address the picker was opened
/// for, so that a video of the embedding page is never taken for the one that was clicked.
fn analysed_page_note(info: &MediaInfo) -> String {
    info.analysed_url
        .as_deref()
        .and_then(|address| url::Url::parse(address).ok())
        .and_then(|address| address.host_str().map(str::to_owned))
        .map(|host| {
            crate::i18n::ui_format!(" · Analiz edilen sayfa: {0}", " · Analyzed page: {0}", host)
        })
        .unwrap_or_default()
}

pub(super) unsafe fn populate_media(
    hwnd: HWND,
    f: &mut MediaFields,
    info: &MediaInfo,
    status: &str,
) {
    f.loaded_title = info.title.clone();
    f.from_start_offered = info.is_live;
    if info
        .formats
        .iter()
        .any(|format| media_stream_present(format.audio_codec.as_deref()))
    {
        f.base.expected_audio = Some(true);
    }
    let duration = info
        .duration
        .map(|d| {
            crate::i18n::ui_format!(
                " · Süre {0:02}:{1:02}:{2:02}",
                " · Duration {0:02}:{1:02}:{2:02}",
                d as u64 / 3600,
                (d as u64 / 60) % 60,
                d as u64 % 60
            )
        })
        .unwrap_or_else(|| {
            crate::i18n::ui(" · Süre bilinmiyor", " · Duration unknown").to_string()
        });
    let tolerance = info
        .duration_tolerance
        .map(|value| {
            crate::i18n::ui_format!(
                " · doğrulama toleransı ±{value:.1} sn",
                " · verification tolerance ±{value:.1} s",
                value = value
            )
        })
        .unwrap_or_default();
    let live_note = if info.is_live {
        crate::i18n::ui(" · Canlı yayın", " · Live")
    } else {
        ""
    };
    let playlist_note = info
        .playlist_count
        .map(|n| crate::i18n::ui_format!(" · Playlist: {n} öğe", " · Playlist: {n} items", n = n))
        .unwrap_or_default();
    let status = format!("{}{status}", analysed_page_note(info));
    set_text(
        f.summary,
        &crate::i18n::ui_format!(
            "{0}{1}{2}\r\nKaynak: {3}{live_note}{playlist_note}{status}",
            "{0}{1}{2}\r\nSource: {3}{live_note}{playlist_note}{status}",
            info.title,
            duration,
            tolerance,
            info.extractor,
            live_note = live_note,
            playlist_note = playlist_note,
            status = status
        ),
    );

    SendMessageW(f.format, CB_RESETCONTENT, 0, 0);
    f.video_formats.clear();
    // Only a browser handoff carries a session consent, and only its name comes from a page.
    let chosen = crate::media::picker_file_name(
        &f.base,
        f.session_consent.is_some(),
        info,
        &media_extension(f),
    );
    set_text(f.name, &chosen);
    combo_add(
        f.format,
        crate::i18n::ui("En iyi kalite (otomatik)", "Best quality (automatic)"),
    );
    f.video_formats.push(None);
    let mut formats: Vec<MediaFormat> = info
        .formats
        .iter()
        .filter(|value| is_video_quality(value))
        .cloned()
        .collect();
    formats.sort_by(|left, right| {
        right.height.cmp(&left.height).then_with(|| {
            right
                .fps
                .partial_cmp(&left.fps)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    let mut row = AddRequest {
        url: f.base.url.clone(),
        kind: DownloadKind::Video,
        container: Some("mp4".into()),
        ..AddRequest::default()
    };
    for format in formats {
        choose_quality(&mut row, Some(&format));
        let mkv_only = crate::media::needs_mkv(&row, info);
        combo_add(f.format, &media_format_label(&format, mkv_only));
        f.video_formats.push(Some(format));
    }
    // A remembered height never preselects a quality the chosen container cannot hold.
    let container = f
        .kind_values
        .get(combo_index(f.kind).max(0) as usize)
        .and_then(|(_, container)| container.clone());
    let fits =
        |value: &MediaFormat| crate::media::format_fits_container(value, container.as_deref());
    let preferred = f
        .base
        .video_format_id
        .as_deref()
        .and_then(|id| {
            f.video_formats
                .iter()
                .position(|format| format.as_ref().is_some_and(|value| value.id == id))
        })
        .or_else(|| {
            f.base.max_height.and_then(|height| {
                f.video_formats
                    .iter()
                    .position(|format| {
                        format
                            .as_ref()
                            .is_some_and(|value| fits(value) && value.height == Some(height))
                    })
                    // The formats run from the highest down: the first one at or
                    // below the remembered height is the closest match.
                    .or_else(|| {
                        f.video_formats.iter().position(|format| {
                            format.as_ref().is_some_and(|value| {
                                fits(value) && value.height.is_some_and(|value| value <= height)
                            })
                        })
                    })
            })
        })
        .unwrap_or(0);
    combo_select(f.format, preferred as i32);

    SendMessageW(f.audio_tracks, LB_RESETCONTENT, 0, 0);
    f.audio_values.clear();
    f.info = info.clone();
    for format in info.formats.iter().filter(|value| {
        !value.has_drm
            && value.video_codec.as_deref() == Some("none")
            && value.audio_codec.as_deref() != Some("none")
    }) {
        if f.audio_values
            .iter()
            .any(|selection| selection.id == format.id)
        {
            continue;
        }
        let selection = AudioSelection {
            id: format.id.clone(),
            language: format.language.clone(),
        };
        let label = format!(
            "{} - {}{}{}",
            format.id,
            format
                .language
                .as_deref()
                .unwrap_or(crate::i18n::ui("dil bilinmiyor", "language unknown")),
            format
                .audio_codec
                .as_deref()
                .map(|codec| format!(" · {codec}"))
                .unwrap_or_default(),
            format
                .audio_channels
                .map(|channels| crate::i18n::ui_format!(
                    " · {channels} kanal",
                    " · {channels} ch",
                    channels = channels
                ))
                .unwrap_or_default()
        );
        let value = wide(&label);
        let index = SendMessageW(f.audio_tracks, LB_ADDSTRING, 0, value.as_ptr() as isize) as usize;
        if f.base
            .audio_tracks
            .iter()
            .any(|current| current == &selection)
            || (f.base.audio_tracks.is_empty()
                && f.base.audio_format_id.as_deref() == Some(selection.id.as_str()))
        {
            SendMessageW(f.audio_tracks, LB_SETSEL, 1, index as isize);
        }
        f.audio_values.push(selection);
    }
    fit_media_output(f);

    SendMessageW(f.subtitles, LB_RESETCONTENT, 0, 0);
    f.subtitle_values = if info.subtitle_tracks.is_empty() {
        info.subtitles
            .iter()
            .map(|language| SubtitleTrack {
                language: language.clone(),
                automatic: false,
            })
            .collect()
    } else {
        info.subtitle_tracks.clone()
    };
    let default_subtitle = own_subtitle_default(f);
    for (index, subtitle) in f.subtitle_values.iter().enumerate() {
        let value = wide(&format!(
            "{} - {}",
            subtitle.language,
            if subtitle.automatic {
                crate::i18n::ui("otomatik", "automatic")
            } else {
                crate::i18n::ui("elle", "manual")
            }
        ));
        SendMessageW(f.subtitles, LB_ADDSTRING, 0, value.as_ptr() as isize);
        if subtitle_default_selected(
            f.subtitle_none,
            &f.base.subtitle_tracks,
            subtitle,
            default_subtitle == Some(index),
        ) {
            SendMessageW(f.subtitles, LB_SETSEL, 1, index as isize);
        }
    }
    let has_downloadable = info.formats.iter().any(|value| {
        !value.has_drm
            && (value.video_codec.as_deref() != Some("none")
                || value.audio_codec.as_deref() != Some("none"))
    });
    enable_control(GetDlgItem(hwnd, M_QUEUE), has_downloadable);
    enable_control(f.playlist, true);
}
pub(super) unsafe fn update_media_queue_enabled(
    hwnd: HWND,
    f: &MediaFields,
    snapshot: &AppSnapshot,
) {
    let kind = f
        .kind_values
        .get(combo_index(f.kind).max(0) as usize)
        .map(|(kind, _)| *kind);
    let downloadable = snapshot.media.as_ref().is_some_and(|info| {
        info.formats.iter().any(|format| {
            !format.has_drm
                && (format.video_codec.as_deref() != Some("none")
                    || format.audio_codec.as_deref() != Some("none"))
        })
    });
    // The button offers a selection only once the controls show the analysis
    // this dialog's generation produced.
    let ready = f.populated && f.inspect_generation == snapshot.inspect_generation;
    let enabled = ready
        && downloadable
        && kind.is_some_and(|kind| mode_allows_new_job(snapshot.settings.usage_modes, kind));
    enable_control(GetDlgItem(hwnd, M_QUEUE), enabled);
}
/// The download the selection this picker shows asks for. `None` means it is not
/// a valid one: the selection stays on screen with the reason in the error line.
pub(super) unsafe fn media_request(
    hwnd: HWND,
    error: HWND,
    app: &App,
    f: &MediaFields,
) -> Option<AddRequest> {
    let Some((kind, container)) = f
        .kind_values
        .get(combo_index(f.kind).max(0) as usize)
        .cloned()
    else {
        set_dialog_error(
            hwnd,
            error,
            crate::i18n::ui(
                "Bu kullanım profili için medya çıktısı kapalı.",
                "Media output is disabled for this usage profile.",
            ),
            f.kind,
        );
        return None;
    };
    if !mode_allows_new_job(app.snapshot().settings.usage_modes, kind) {
        set_dialog_error(hwnd, error, mode_error(kind), f.kind);
        return None;
    }
    if kind != DownloadKind::Video && selected_list_indexes(f.audio_tracks).len() > 1 {
        set_dialog_error(
            hwnd,
            error,
            crate::i18n::ui(
                "Yalnız ses çıktısında tam olarak bir ses parçası seçilebilir.",
                "Exactly one audio track can be selected for audio-only output.",
            ),
            f.audio_tracks,
        );
        return None;
    }
    let mut request = chosen_streams(f, kind, container);
    request.live_from_start = f.from_start_offered && check(f.from_start);
    request.subtitle_languages.clear();
    request.subtitle_mode = None;
    request.subtitle_tracks.clear();
    request.external_subtitles.clear();

    if kind == DownloadKind::Video {
        request.audio_format = None;
        let selected_subtitles: Vec<SubtitleSelection> = selected_list_indexes(f.subtitles)
            .into_iter()
            .filter_map(|index| f.subtitle_values.get(index))
            .map(|track| SubtitleSelection {
                language: track.language.clone(),
                automatic: track.automatic,
            })
            .collect();
        if selected_subtitles.len() == 1 {
            let subtitle = &selected_subtitles[0];
            request.subtitle_languages = vec![subtitle.language.clone()];
            let mode = if subtitle.automatic {
                "automatic"
            } else {
                "manual"
            };
            request.subtitle_mode = Some(mode.into());
        } else {
            request.subtitle_tracks = selected_subtitles;
        }
        request.external_subtitles = f.external_values.clone();
    } else {
        request.audio_format = match combo_index(f.audio) {
            1 => Some("mp3".into()),
            2 => Some("m4a".into()),
            3 => Some("opus".into()),
            4 => Some("flac".into()),
            _ => None,
        };
    }
    request.full_verification = check(f.full_verification);
    request.embed_tags = Some(check(f.embed_tags));
    request.playlist = check(f.playlist);
    let items = text(f.playlist_items).trim().replace(' ', "");
    if items.is_empty() {
        request.playlist_items = None;
    } else {
        if !items
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ',' | '-' | ':'))
            || items.len() > 200
        {
            set_dialog_error(
                hwnd,
                error,
                crate::i18n::ui(
                    "Playlist öğeleri 1-10,15 biçiminde olmalı.",
                    "Playlist items must look like 1-10,15.",
                ),
                f.playlist_items,
            );
            return None;
        }
        request.playlist = true;
        request.playlist_items = Some(items);
    }
    if request.playlist {
        drop_item_choices(&mut request);
    }
    if (!request.subtitle_tracks.is_empty() || !request.subtitle_languages.is_empty())
        && !request.external_subtitles.is_empty()
    {
        set_dialog_error(
            hwnd,
            error,
            crate::i18n::ui(
                "Yerleşik altyazı seçimini temizleyin veya harici altyazıları kaldırın; ikisi birlikte indirilemez.",
                "Clear the embedded subtitles or remove the external ones; one download cannot take both.",
            ),
            f.subtitles,
        );
        return None;
    }
    let quality_with_sound = request.video_format_id.as_ref().is_some_and(|id| {
        f.info
            .formats
            .iter()
            .any(|format| format.id == *id && media_stream_present(format.audio_codec.as_deref()))
    });
    if quality_with_sound && (request.audio_format_id.is_some() || !request.audio_tracks.is_empty())
    {
        set_dialog_error(
            hwnd,
            error,
            crate::i18n::ui(
                "Ayrı ses parçaları yalnız ses içermeyen bir görüntü biçimiyle birleştirilebilir",
                "Separate audio tracks can only be merged with a video format that has no audio",
            ),
            f.audio_tracks,
        );
        return None;
    }
    request.request_id = Some(
        f.base
            .request_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
    );
    // The editable name wins; the derived title name is the fallback when the
    // field was cleared.
    let extension = request
        .container
        .as_deref()
        .or(request.audio_format.as_deref())
        .unwrap_or("m4a")
        .to_owned();
    match edited_media_name(f, &extension) {
        Err((message, control)) => {
            set_dialog_error(hwnd, error, &message, control);
            return None;
        }
        Ok(Some(name)) => request.filename = Some(name),
        Ok(None) => {
            if !f.loaded_title.is_empty() {
                let title = crate::engine::safe_title_filename(&f.loaded_title, "video");
                request.filename = Some(format!("{title}.{extension}"));
            }
        }
    }
    Some(request)
}

/// Keeps what the picker chose for `request`, once that download is in the queue: the site's
/// remembered choice, no subtitles for the session, and the container and quality of the last
/// video.
pub(super) unsafe fn keep_media_choice(
    hwnd: HWND,
    app: &App,
    f: &MediaFields,
    request: &AddRequest,
) {
    remember_site_choice(app, f, request);
    if request.kind != DownloadKind::Video {
        return;
    }
    // "Altyazı yok" sticks for the session once the user turned down a subtitle that the picker
    // preselects or the page handed over. A page's subtitle that a playlist leaves out is still
    // on the list.
    let offered = !f.base.external_subtitles.is_empty()
        || subtitle_default_index(&f.subtitle_values, f.info.is_live).is_some();
    if !request.subtitle_tracks.is_empty()
        || !request.subtitle_languages.is_empty()
        || !request.external_subtitles.is_empty()
    {
        app.set_subtitle_none(false);
    } else if offered && f.external_values.is_empty() {
        app.set_subtitle_none(true);
    }
    let mut settings = app.snapshot().settings;
    // MKV that took the place of MP4 for this one video is not a choice for the next one.
    settings.last_video_container = match &request.container {
        Some(container) if !f.mkv_for_mp4 => container.clone(),
        _ => "mp4".into(),
    };
    settings.last_video_height = f
        .video_formats
        .get(combo_index(f.format).max(0) as usize)
        .and_then(|format| format.as_ref())
        .and_then(|format| format.height);
    // Quiet: the "Settings saved." line would replace the
    // "download added" confirmation the status bar shows.
    if let Err(error) = app.update_settings_quiet(settings) {
        message(
            hwnd,
            &crate::i18n::ui_format!(
                "İndirme eklendi; tercihler kaydedilemedi: {error}",
                "The download was added; preferences could not be saved: {error}",
                error = error
            ),
            crate::i18n::ui("Video tercihi", "Video preferences"),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

/// Keeps the renewal combo in step with the jobs that await a source refresh.
pub(super) unsafe fn refresh_media_renew_jobs(f: &mut MediaFields, snapshot: &AppSnapshot) {
    let jobs = media_renew_jobs(snapshot);
    let ids: Vec<String> = jobs.iter().map(|(id, _)| id.clone()).collect();
    if ids != f.renew_ids {
        let previous = combo_index(f.renew_job).max(0) as usize;
        let previous_id = f.renew_ids.get(previous).cloned();
        SendMessageW(f.renew_job, CB_RESETCONTENT, 0, 0);
        f.renew_ids = ids;
        if f.renew_ids.is_empty() {
            combo_add(
                f.renew_job,
                crate::i18n::ui("Bekleyen iş yok", "No pending job"),
            );
            combo_select(f.renew_job, 0);
        } else {
            for (_, name) in &jobs {
                combo_add(
                    f.renew_job,
                    &crate::i18n::ui_format!(
                        "Bekleyen iş: {name}",
                        "Pending job: {name}",
                        name = name
                    ),
                );
            }
            let index = previous_id
                .and_then(|id| f.renew_ids.iter().position(|current| current == &id))
                .unwrap_or(0);
            combo_select(f.renew_job, index as i32);
        }
    }
    let ready = !f.renew_ids.is_empty();
    enable_control(f.renew_job, ready);
    enable_control(f.renew_restart, ready);
    enable_control(GetDlgItem(GetParent(f.renew_job), M_RENEW), ready);
}

/// Rebinds the selected awaiting-source job to this handoff.
///
/// `BeginSourceRefresh` hands out the token plus the job's exact stored
/// selection, and `CompleteSourceRefresh` delivers the fresh source URL and
/// browser context under it: the job keeps its contract and no second download
/// is queued for the same selection. The preparation probes the new source, so
/// it runs off the UI thread; the picker closes and the job list reports the
/// outcome.
pub(super) unsafe fn renew_source(hwnd: HWND, error: HWND, app: App, f: &MediaFields) {
    let index = combo_index(f.renew_job).max(0) as usize;
    let Some(id) = f.renew_ids.get(index).cloned() else {
        set_dialog_error(
            hwnd,
            error,
            crate::i18n::ui(
                "Kaynağı yenilenecek bekleyen iş yok.",
                "There is no pending job whose source can be refreshed.",
            ),
            f.renew_job,
        );
        return;
    };
    let restart = check(f.renew_restart);
    let url = f.base.url.clone();
    let headers = f.base.headers.clone();
    let session_cookies = f.base.session_cookies.clone();
    let referer = f.base.referer.clone();
    let top_page_url = f.base.top_page_url.clone();
    // The same editable name the queue path forwards: a rebind renames the
    // pending job's target instead of keeping the stale one.
    let extension = f
        .base
        .container
        .as_deref()
        .or(f.base.audio_format.as_deref())
        .unwrap_or("m4a")
        .to_owned();
    let rename = match edited_media_name(f, &extension) {
        Err((message, control)) => {
            set_dialog_error(hwnd, error, &message, control);
            return;
        }
        Ok(value) => value,
    };
    let spawned = std::thread::Builder::new()
        .name("source-refresh-dialog".into())
        .spawn(move || {
            let ticket = match app.dispatch_result(Action::BeginSourceRefresh { id: id.clone() }) {
                Ok(result) => match result.source_refresh {
                    Some(ticket) => ticket,
                    None => {
                        app.message(
                            crate::i18n::ui(
                                "Kaynak yenileme bağlantısı alınamadı.",
                                "The source refresh link could not be obtained.",
                            )
                            .to_string(),
                            true,
                        );
                        return;
                    }
                },
                Err(_) => return,
            };
            let mut request = ticket.request.clone();
            request.url = url;
            request.headers = headers;
            request.session_cookies = session_cookies;
            request.referer = referer;
            request.top_page_url = top_page_url;
            if let Some(name) = rename {
                request.filename = Some(name);
            }
            let _ = app.dispatch(Action::CompleteSourceRefresh {
                id,
                token: ticket.token,
                request,
                restart,
            });
        });
    if spawned.is_err() {
        set_dialog_error(
            hwnd,
            error,
            crate::i18n::ui(
                "Kaynak yenileme işçisi başlatılamadı.",
                "The source refresh worker could not be started.",
            ),
            null_mut(),
        );
        return;
    }
    DestroyWindow(hwnd);
}

pub(super) fn direct_file_request(request: &AddRequest) -> bool {
    match request.kind {
        DownloadKind::File => true,
        DownloadKind::Auto => !crate::transfer::auto_expects_media(request),
        DownloadKind::Video | DownloadKind::Audio => false,
    }
}

/// Stores or clears this site's remembered choice from the picker's switch.
unsafe fn remember_site_choice(app: &App, f: &MediaFields, request: &AddRequest) {
    if f.host.is_empty() {
        return;
    }
    let mut settings = app.snapshot().settings;
    let before = settings.site_media_defaults.clone();
    settings
        .site_media_defaults
        .retain(|entry| !entry.host.eq_ignore_ascii_case(&f.host));
    if check(f.remember) {
        settings
            .site_media_defaults
            .push(crate::model::SiteMediaDefault {
                host: f.host.clone(),
                height: request.exact_height,
                container: match &request.container {
                    // MKV took the place of MP4 for this one video only.
                    Some(_) if f.mkv_for_mp4 => "mp4".into(),
                    container => container.clone().unwrap_or_default(),
                },
                audio_only: request.kind == DownloadKind::Audio,
                auto: true,
            });
        // Bounded: the oldest remembered sites leave first.
        let excess = settings.site_media_defaults.len().saturating_sub(100);
        settings.site_media_defaults.drain(..excess);
    }
    if settings.site_media_defaults != before {
        let _ = app.update_settings_quiet(settings);
    }
}

/// Fetches a thumbnail off the window thread, converts it with the verified FFmpeg
/// to a small bitmap and posts it to the picker, which shows it next to the summary.
pub(super) fn load_thumbnail(hwnd: HWND, app: App, url: String) {
    let target = hwnd as isize;
    let _ = std::thread::Builder::new()
        .name("media-thumbnail".into())
        .spawn(move || {
            let Some(bitmap) = fetch_thumbnail(&app, &url) else {
                return;
            };
            unsafe {
                if PostMessageW(target as HWND, WM_THUMBNAIL, 0, bitmap as LPARAM) == 0 {
                    DeleteObject(bitmap as HGDIOBJ);
                }
            }
        });
}

/// The demuxers that may read a downloaded thumbnail: the image formats and the MP4 family
/// (AVIF). FFmpeg probes the bytes itself, which is the only way it recognizes AVIF.
const THUMBNAIL_DEMUXERS: &str = "image2,jpeg_pipe,png_pipe,webp_pipe,webp_anim,gif,bmp_pipe,mov";

fn thumbnail_args(input: &Path, output: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        THUMBNAIL_DEMUXERS,
        "-i",
    ]
    .map(OsString::from)
    .into();
    args.push(input.into());
    args.extend(
        [
            "-vf",
            "scale=100:56:force_original_aspect_ratio=decrease",
            "-frames:v",
            "1",
            "-pix_fmt",
            "bgr24",
        ]
        .map(OsString::from),
    );
    args.push(output.into());
    args
}

/// Runs FFmpeg on the downloaded bytes inside a job that dies with it. Only image demuxers
/// may read them, so a playlist or concat script in the bytes is never interpreted, and only
/// the local file protocol is allowed.
fn convert_thumbnail(ffmpeg: &Path, input: &Path, output: &Path) -> Option<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    let mut child = std::process::Command::new(ffmpeg)
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .args(thumbnail_args(input, output))
        .spawn()
        .ok()?;
    let Ok(job) = crate::process::ProcessJob::assign(&child) else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().ok()? {
            break status;
        }
        if started.elapsed() >= Duration::from_secs(20) {
            job.terminate();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    status.success().then_some(())
}

fn fetch_thumbnail(app: &App, url: &str) -> Option<HBITMAP> {
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return None;
    }
    let control = crate::model::TransferControl::default();
    let mut easy = app
        .network_governor()
        .easy_for_url(&parsed, &control)
        .ok()?;
    easy.url(parsed.as_str()).ok()?;
    easy.follow_location(true).ok()?;
    easy.max_redirections(3).ok()?;
    easy.timeout(Duration::from_secs(10)).ok()?;
    let mut data = Vec::new();
    {
        let mut transfer = easy.transfer();
        transfer
            .write_function(|chunk| {
                if data.len() + chunk.len() > 4 * 1024 * 1024 {
                    return Ok(0);
                }
                data.extend_from_slice(chunk);
                Ok(chunk.len())
            })
            .ok()?;
        transfer.perform().ok()?;
    }
    if easy.response_code().ok()? / 100 != 2 || data.is_empty() {
        return None;
    }
    drop(easy);
    let tools = crate::tools::verified_toolchain(app.paths(), &control).ok()?;
    let folder = std::env::temp_dir().join(format!("ssdownload-thumb-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&folder).ok()?;
    let input = folder.join("thumbnail.img");
    let output = folder.join("thumbnail.bmp");
    let result = (|| {
        std::fs::write(&input, &data).ok()?;
        convert_thumbnail(&tools.ffmpeg, &input, &output)?;
        let path = wide(&output.to_string_lossy());
        let bitmap = unsafe {
            LoadImageW(
                null_mut(),
                path.as_ptr(),
                IMAGE_BITMAP,
                0,
                0,
                LR_LOADFROMFILE,
            )
        };
        (!bitmap.is_null()).then_some(bitmap as HBITMAP)
    })();
    let _ = std::fs::remove_dir_all(&folder);
    result
}

/// The media tools report: each component by what it does, and the folder that holds them
/// instead of the file of each.
pub(super) fn tools_report(
    tools: &[crate::model::ToolInfo],
    progress: Option<&ToolProgress>,
    tools_dir: &Path,
) -> String {
    let own = OwnText::tools_folder(tools_dir);
    let mut body = String::new();
    for tool in tools {
        body.push_str(&crate::i18n::ui_format!(
            "{0}\r\n  Durum: {1}\r\n  Sürüm: {2}\r\n  Konum: {3}\r\n\r\n",
            "{0}\r\n  Status: {1}\r\n  Version: {2}\r\n  Location: {3}\r\n\r\n",
            crate::tools::component_title(&tool.name),
            if tool.installed {
                crate::i18n::ui("Kurulu", "Installed")
            } else {
                crate::i18n::ui("Kurulu değil", "Not installed")
            },
            if tool.version.is_empty() {
                "-".to_string()
            } else {
                without_component_names(&crate::tools::version_number(&tool.version), &own)
            },
            tools_dir.display()
        ));
    }
    if body.is_empty() {
        body.push_str(crate::i18n::ui(
            "Henüz araç bilgisi bulunmuyor. Eksikleri kur düğmesi güvenli upstream sürümlerini indirir.",
            "No tool information yet. The install button downloads safe upstream versions for anything missing.",
        ));
    }
    if let Some(p) = progress {
        body.push_str(&crate::i18n::ui_format!(
            "\r\n{0}: {1}\r\nİndirilen: {2}{3}",
            "\r\n{0}: {1}\r\nDownloaded: {2}{3}",
            without_component_names(&p.name, &own),
            without_component_names(&p.message, &own),
            format_bytes(p.downloaded),
            p.total
                .map(|t| format!(" / {}", format_bytes(t)))
                .unwrap_or_default()
        ));
    }
    body
}

/// Where the job view's job comes from: the host of its address.
pub(super) fn job_source(job: &Job) -> String {
    let host = url::Url::parse(job.request.url.trim())
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| job.request.url.trim().to_owned());
    crate::i18n::ui_format!("Kaynak: {0}", "Source: {0}", host)
}

/// The values of `JOB_FACTS` for `job`, "-" where it has none.
pub(super) fn job_facts(job: &Job) -> [String; JOB_FACTS.len()] {
    let none = || "-".to_string();
    let downloaded = match job.total.filter(|total| *total > 0) {
        Some(total) => format!(
            "{} ({:.1}%)",
            format_bytes(job.downloaded),
            job.downloaded.min(total) as f64 * 100.0 / total as f64
        ),
        None => format_bytes(job.downloaded),
    };
    let resume = match job.resumable {
        Some(true) => crate::i18n::ui("Evet", "Yes").to_string(),
        Some(false) => crate::i18n::ui("Hayır", "No").to_string(),
        None => none(),
    };
    // The ranges stay from the last report while a job waits; only a running
    // transfer has connections.
    let connections = match (&job.ranges, job.total) {
        (Some(ranges), Some(total)) if job.state == JobState::Downloading => {
            unfinished_parts(ranges, total).to_string()
        }
        _ => none(),
    };
    [
        job_status(job),
        job.total.map(format_bytes).unwrap_or_else(none),
        downloaded,
        format_speed(job.speed),
        format_eta(job.eta),
        resume,
        connections,
    ]
}

/// The job view's status: `state_label`, except that a phase which already
/// says what the state says ("Downloading media" while downloading) is shown
/// alone instead of after the state. A phase repeats the state when one of its
/// words holds the state's longest word, or the other way round. The longest
/// word is the one naming the action: the others are auxiliaries such as
/// "Wird" or "جارٍ" that every running state shares. Shorter phase words than
/// four letters never match.
pub(super) fn job_status(job: &Job) -> String {
    let phase = job.phase.trim();
    if !job.state.is_active() || phase.is_empty() || phase == job.state.label() {
        return job.state.label().to_string();
    }
    let label = state_label(job);
    let words = |text: &str| -> Vec<String> {
        text.split_whitespace()
            .map(|word| {
                word.chars()
                    .flat_map(char::to_lowercase)
                    .filter(|c| c.is_alphanumeric())
                    .collect::<String>()
            })
            .collect()
    };
    let Some(action) = words(job.state.label())
        .into_iter()
        .max_by_key(|word| word.chars().count())
    else {
        return label;
    };
    let repeats = words(phase).iter().any(|word| {
        word.chars().count() >= 4 && (word.contains(&action) || action.contains(word.as_str()))
    });
    if repeats {
        phase.to_string()
    } else {
        label
    }
}

/// The parts of a `total`-byte file that the arrived ranges (sorted, apart)
/// leave open: each is where a connection still has bytes to fetch.
pub(super) fn unfinished_parts(ranges: &[(u64, u64)], total: u64) -> usize {
    let mut next = 0;
    let mut parts = 0;
    for &(start, end) in ranges {
        if start > next {
            parts += 1;
        }
        next = next.max(end);
    }
    parts + usize::from(next < total)
}

/// What the segment bar shows for `job`: the ranges a segmented transfer
/// reported, or one part from the start as far as it has come. A paused job
/// keeps the ranges of its last report, which are the parts it has kept.
pub(super) fn segment_view(job: &Job) -> SegmentView {
    let total = match job.state {
        JobState::Completed => job.total.unwrap_or(job.downloaded).max(1),
        _ => job.total.unwrap_or(0),
    };
    let parts = match (&job.ranges, job.state) {
        (_, JobState::Completed | JobState::Failed | JobState::Cancelled) => vec![(0, total)],
        (Some(ranges), _) => ranges.to_vec(),
        (None, _) => vec![(0, job.downloaded.min(total))],
    };
    SegmentView {
        parts,
        total,
        state: Some(job.state),
    }
}

/// Shows or hides the job view's status text.
unsafe fn switch_job_details(f: &mut ProgressFields) {
    f.details = !f.details;
    set_text(f.details_button, details_label(f.details));
    show_control(f.status, f.details);
}

/// Shows or hides the job view's status text and fits the window to it.
pub(super) unsafe fn toggle_job_details(hwnd: HWND, f: &mut ProgressFields) {
    switch_job_details(f);
    let dlg = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut DialogUi;
    if !dlg.is_null() {
        fit_job_view(&mut *dlg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_total_size_adds_separate_audio_and_marks_estimates() {
        let format = |size: Option<u64>, estimated: bool, video: &str, audio: &str| MediaFormat {
            filesize: size,
            size_estimated: estimated,
            video_codec: Some(video.into()),
            audio_codec: Some(audio.into()),
            ..MediaFormat::default()
        };
        let video_only = format(Some(900), false, "avc1", "none");
        let english = format(Some(60), false, "none", "mp4a");
        let turkish = format(Some(40), true, "none", "mp4a");
        let hls_rendition = format(None, false, "none", "mp4a");
        assert_eq!(
            selected_media_size(Some(&video_only), &[&english]),
            Some((960, false))
        );
        assert_eq!(
            selected_media_size(Some(&video_only), &[&english, &turkish]),
            Some((1000, true))
        );
        // An HLS variant's bitrate covers its audio renditions, which carry no size.
        let variant = format(Some(1900), true, "avc1", "none");
        assert_eq!(
            selected_media_size(Some(&variant), &[&hls_rendition]),
            Some((1900, true))
        );
        // A format with its own audio stands alone.
        let muxed = format(Some(700), false, "avc1", "mp4a");
        assert_eq!(
            selected_media_size(Some(&muxed), &[&english]),
            Some((700, false))
        );
        assert_eq!(
            selected_media_size(Some(&format(None, false, "avc1", "none")), &[&english]),
            None
        );
        // Audio alone: the selected audio formats' known sizes.
        assert_eq!(
            selected_media_size(None, &[&english, &turkish, &hls_rendition]),
            Some((100, true))
        );
        assert_eq!(selected_media_size(None, &[&hls_rendition]), None);
        crate::i18n::with_language("en", || {
            assert_eq!(size_text(2 * 1024 * 1024 * 1024, true), "≈ 2.0 GB");
            assert_eq!(size_text(1536, false), "1.5 KB");
        });
        crate::i18n::with_language("de", || assert_eq!(size_text(1536, false), "1,5 KB"));
    }

    #[test]
    fn a_thumbnail_is_opened_only_by_image_demuxers_and_the_local_file_protocol() {
        let args = thumbnail_args(Path::new(r"C:\t\thumbnail.img"), Path::new(r"C:\t\out.bmp"));
        let args: Vec<&str> = args.iter().filter_map(|arg| arg.to_str()).collect();
        let input = args.iter().position(|arg| *arg == "-i").unwrap();
        let input_option = |name: &str| {
            let at = args.iter().position(|arg| *arg == name)?;
            (at < input).then(|| args[at + 1])
        };

        assert_eq!(input_option("-protocol_whitelist"), Some("file"));
        assert_eq!(input_option("-format_whitelist"), Some(THUMBNAIL_DEMUXERS));
        assert_eq!(args[input + 1], r"C:\t\thumbnail.img");
        assert_eq!(args.last(), Some(&r"C:\t\out.bmp"));
        assert!(
            !args.contains(&"-f"),
            "a forced demuxer cannot detect AVIF; the whitelist restricts the probe instead"
        );
        let demuxers: Vec<&str> = THUMBNAIL_DEMUXERS.split(',').collect();
        for accepted in ["image2", "png_pipe", "webp_pipe", "gif", "bmp_pipe", "mov"] {
            assert!(demuxers.contains(&accepted), "{accepted}");
        }
        for refused in ["concat", "hls", "sdp"] {
            assert!(!demuxers.contains(&refused), "{refused}");
        }
    }
}
