use super::{subtitle_default_index, subtitle_default_selected};
use crate::model::SubtitleSelection;

fn track(language: &str, automatic: bool) -> crate::model::SubtitleTrack {
    crate::model::SubtitleTrack {
        language: language.into(),
        automatic,
    }
}

#[test]
fn the_wizard_saves_the_theme_it_was_given_with_its_other_answers() {
    use super::wizard_settings;
    use crate::model::{Settings, UiMode, UsageModes, ONBOARDING_VERSION};
    let stored = Settings::first_run();
    let video_only = UsageModes {
        video: true,
        file: false,
        audio: false,
    };
    let modern = wizard_settings(&stored, false, video_only, true);
    assert!(modern.modern_theme());
    assert_eq!(modern.usage_modes, video_only);
    assert_eq!(modern.ui_mode, UiMode::Advanced.as_str());
    assert_eq!(modern.onboarding_version, ONBOARDING_VERSION);
    // The saved profile reads the same theme back.
    let stored_modern: Settings =
        serde_json::from_str(&serde_json::to_string(&modern).unwrap()).unwrap();
    assert!(stored_modern.modern_theme());

    let classic = wizard_settings(&stored_modern, true, video_only, false);
    assert!(!classic.modern_theme());
    assert_eq!(classic.ui_mode, UiMode::Simple.as_str());
    assert!(classic.usage_modes.video && classic.usage_modes.file && classic.usage_modes.audio);
}

#[test]
fn only_a_visible_first_start_opens_the_wizard_before_the_main_window() {
    use super::wizard_opens_first;
    use crate::model::{Settings, ONBOARDING_VERSION};
    let new = Settings::first_run();
    assert!(wizard_opens_first(&new, false, false));
    assert!(
        !wizard_opens_first(&new, true, false),
        "a start in the tray"
    );
    assert!(
        !wizard_opens_first(&new, false, true),
        "the automated opt-out"
    );
    let developer = Settings {
        debug_mode: true,
        ..Settings::first_run()
    };
    assert!(!wizard_opens_first(&developer, false, false));
    let finished = Settings {
        onboarding_version: ONBOARDING_VERSION,
        ..Settings::first_run()
    };
    assert!(!wizard_opens_first(&finished, false, false));
    // A start that skips the wizard builds its windows in the stored
    // theme, which a new profile has as Classic.
    assert!(!new.modern_theme());
}

thread_local! {
    /// What `first_start` does to the wizard once it is up.
    static WIZARD_STEP: std::cell::Cell<Option<unsafe fn(super::HWND)>> =
        const { std::cell::Cell::new(None) };
    /// Whether a first-run wizard was found up, and whether it was still up
    /// when `first_start` gave up on it.
    static WIZARD_SEEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static WIZARD_STUCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The first-run wizard of this thread, if one is up.
unsafe fn thread_wizard() -> Option<super::HWND> {
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumThreadWindows, IsWindowVisible};
    unsafe extern "system" fn find(hwnd: super::HWND, found: isize) -> super::BOOL {
        let mut class = [0u16; 64];
        let length = super::GetClassNameW(hwnd, class.as_mut_ptr(), 64) as usize;
        if IsWindowVisible(hwnd) != 0
            && String::from_utf16_lossy(&class[..length]) == super::CLASS_DIALOG
        {
            *(found as *mut super::HWND) = hwnd;
            return 0;
        }
        1
    }
    let mut found: super::HWND = std::ptr::null_mut();
    EnumThreadWindows(
        GetCurrentThreadId(),
        Some(find),
        &mut found as *mut _ as isize,
    );
    (!found.is_null()).then_some(found)
}

/// A start of a profile that has not finished the wizard, on a private
/// desktop, in the Classic theme: `step` runs on the wizard once it is up. A wizard still up after 10 s is closed and counted as stuck.
/// Returns what `before_main_window` returned (whether the main window
/// would be built in Modern), the theme it set, and whether the wizard was
/// seen and was stuck.
fn first_start(step: unsafe fn(super::HWND)) -> (Option<bool>, bool, bool, bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyWindow, KillTimer, SetTimer};
    unsafe extern "system" fn on_step(_: super::HWND, _: u32, id: usize, _: u32) {
        KillTimer(std::ptr::null_mut(), id);
        if let Some(wizard) = thread_wizard() {
            WIZARD_SEEN.with(|seen| seen.set(true));
            if let Some(step) = WIZARD_STEP.with(std::cell::Cell::get) {
                step(wizard);
            }
        }
    }
    unsafe extern "system" fn on_limit(_: super::HWND, _: u32, id: usize, _: u32) {
        KillTimer(std::ptr::null_mut(), id);
        if let Some(wizard) = thread_wizard() {
            WIZARD_STUCK.with(|stuck| stuck.set(true));
            DestroyWindow(wizard);
        }
    }
    on_private_desktop(|| {
        let root = std::env::temp_dir().join(format!("ssdownload-first-{}", uuid::Uuid::new_v4()));
        let app =
            crate::app::App::open(crate::paths::AppPaths::new(root.clone()).unwrap()).unwrap();
        let mut settings = crate::model::Settings::first_run();
        settings.theme = "classic".into();
        app.update_settings_quiet(settings).unwrap();
        WIZARD_STEP.with(|cell| cell.set(Some(step)));
        let result = unsafe {
            super::register_classes().unwrap();
            SetTimer(std::ptr::null_mut(), 0, 600, Some(on_step));
            SetTimer(std::ptr::null_mut(), 0, 10_000, Some(on_limit));
            super::before_main_window(&app, false, false)
        };
        let outcome = (
            result.map(|snapshot| snapshot.settings.modern_theme()),
            super::modern(),
            WIZARD_SEEN.with(std::cell::Cell::get),
            WIZARD_STUCK.with(std::cell::Cell::get),
        );
        app.shutdown();
        let _ = std::fs::remove_dir_all(root);
        outcome
    })
}

#[test]
fn the_theme_the_first_run_wizard_picks_builds_the_main_window() {
    unsafe fn pick_modern(wizard: super::HWND) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_COMMAND};
        SendMessageW(wizard, WM_COMMAND, super::ID_WIZARD_MODERN as usize, 0);
        SendMessageW(wizard, WM_COMMAND, super::ID_WIZARD_START as usize, 0);
        // The second page, which shows the install of the media tools.
        SendMessageW(wizard, WM_COMMAND, super::D_CANCEL as usize, 0);
    }
    let (main_window, theme, seen, stuck) = first_start(pick_modern);
    assert!(seen && !stuck, "the wizard came up and closed");
    assert_eq!(main_window, Some(true), "the main window is built");
    assert!(theme, "in the Modern theme the wizard picked");
}

#[test]
fn a_quit_request_closes_the_first_run_wizard_and_builds_no_main_window() {
    // `ssdownload --quit` while the wizard is up.
    unsafe fn quit(wizard: super::HWND) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWLP_USERDATA};
        let dialog = GetWindowLongPtrW(wizard, GWLP_USERDATA) as *const super::DialogUi;
        (*dialog).app.dispatch(crate::model::Action::Quit).unwrap();
    }
    unsafe fn quit_on_the_second_page(wizard: super::HWND) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_COMMAND};
        SendMessageW(wizard, WM_COMMAND, super::ID_WIZARD_START as usize, 0);
        quit(wizard);
    }
    for step in [quit, quit_on_the_second_page] {
        let (main_window, _, seen, stuck) = first_start(step);
        assert!(seen, "the wizard came up");
        assert!(!stuck, "the quit request closed it");
        assert_eq!(main_window, None, "no main window is built");
    }
}

#[test]
fn a_page_instead_of_the_file_gets_the_sign_in_hint_whatever_language_recorded_it() {
    use crate::model::{AddRequest, Job, JobState};
    let failed = Job {
        id: "job".into(),
        request: AddRequest {
            page_url: Some("https://site.example/watch".into()),
            ..AddRequest::default()
        },
        name: "file.bin".into(),
        state: JobState::Failed,
        path: "file.bin".into(),
        downloaded: 0,
        total: None,
        speed: 0,
        eta: None,
        error: None,
        phase: String::new(),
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
    };
    let turkish = "SSD-NET-004 Kaynak dosya yerine bir oturum açma veya web sayfasıyla yanıt verdi. Dosyayı tarayıcıda indirin ya da eklentinin sağ tık menüsünden Bu site için oturum çerezlerine izin ver seçeneğini kullanıp bağlantıyı tarayıcıdan yeniden ekleyin (Bağlantıyı SSDownload ile indir).";
    let english = "SSD-NET-004 The source answered with a sign-in or web page instead of the file. Download it in the browser, or choose Allow session cookies for this site in the extension's context menu and add the link again from the browser (Download link with SSDownload).";
    let hint = super::short_error(&failed, turkish);
    assert_eq!(super::short_error(&failed, english), hint, "English record");
    assert_eq!(
        super::short_error(&failed, "SSD-NET-004"),
        hint,
        "code only"
    );
    assert!(
        hint.contains("oturum çerezlerine izin verip bağlantıyı tarayıcıdan yeniden ekleyin"),
        "{hint}"
    );
    crate::i18n::with_language("en", || {
        let hint = super::short_error(&failed, english);
        assert!(
            hint.contains("allow session cookies for this site in the extension and add the link again from the browser"),
            "{hint}"
        );
    });
    assert_ne!(
        super::short_error(&failed, "fragment 7: HTTP Error 403"),
        hint,
        "an expired address keeps its own hint"
    );
}

#[test]
fn a_refused_download_names_the_session_only_for_a_handover_without_cookies() {
    use crate::model::{JobState, ScopedCookie};
    let mut handed_over = job_in(JobState::Failed, "");
    // The host holds the name of a program, which is hidden where it is not the user's own.
    handed_over.request.page_url = Some("https://ffmpeg.example/watch".into());
    let mut with_cookies = handed_over.clone();
    with_cookies.request.session_cookies.push(ScopedCookie {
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
    });
    let typed = job_in(JobState::Failed, "");
    let label = "allow session cookies for ffmpeg.example, then";
    let shown = |job: &crate::model::Job, text: &str| {
        let own = super::job_own_text(job, std::path::Path::new(r"C:\profile"));
        super::without_component_names(text, &own)
    };
    crate::i18n::with_language("en", || {
        for error in [
            "SSD-NET-012 The server returned an HTTP 403 response",
            "SSD-MED-007 Media download failed at the media stage: ERROR: HTTP Error 403: Forbidden",
            "SSD-MED-017 Media download failed at the media stage: ERROR: HTTP Error 401: Unauthorized",
        ] {
            let (code, technical) = error.split_once(' ').unwrap();
            let text = super::failure_text(&handed_over, error);
            assert!(text.starts_with(&format!("{code} ")), "{text}");
            let advice = text.find(label).expect("the site is named");
            assert!(advice < text.find(technical).unwrap(), "{text}");
            assert!(shown(&handed_over, &text).contains(label));
            let hint = super::short_error(&handed_over, error);
            let summary = super::error_summary(&handed_over, error);
            assert!(shown(&handed_over, &summary).contains(label), "{summary}");
            assert!(!summary.contains(hint), "one instruction only: {summary}");
            for job in [&with_cookies, &typed] {
                assert_eq!(super::failure_text(job, error), error);
                let summary = super::error_summary(job, error);
                assert!(!summary.contains("session cookies for"), "{summary}");
                assert!(
                    summary.contains(super::short_error(job, error)),
                    "{summary}"
                );
            }
        }
        let missing = "SSD-NET-005 The server returned an HTTP 404 response";
        assert_eq!(super::failure_text(&handed_over, missing), missing);
    });
}

/// A job in `state` with `phase`, for the text the lists show.
fn job_in(state: crate::model::JobState, phase: &str) -> crate::model::Job {
    crate::model::Job {
        id: "job".into(),
        request: crate::model::AddRequest::default(),
        name: "file.bin".into(),
        state,
        path: "file.bin".into(),
        downloaded: 0,
        total: None,
        speed: 0,
        eta: None,
        error: None,
        phase: phase.into(),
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

#[test]
fn state_label_shows_a_phase_only_when_it_adds_something() {
    use crate::model::JobState;
    let job = job_in;
    let downloading = JobState::Downloading.label();
    assert_eq!(
        super::state_label(&job(JobState::Downloading, downloading)),
        downloading
    );
    assert_eq!(
        super::state_label(&job(JobState::Downloading, " ")),
        downloading
    );
    assert_eq!(
        super::state_label(&job(JobState::Processing, "MP4")),
        format!("{} - MP4", JobState::Processing.label())
    );
    assert_eq!(
        super::state_label(&job(JobState::Paused, "MP4")),
        JobState::Paused.label()
    );
}

#[test]
fn the_job_view_s_status_names_a_phase_that_repeats_the_state_once() {
    use crate::model::JobState;
    for language in crate::i18n::LANGUAGES.iter().map(|info| info.code) {
        crate::i18n::with_language(language, || {
            let mut job = sample_job("job", JobState::Downloading);
            job.phase = crate::i18n::ui("Medya indiriliyor", "Downloading media").into();
            assert_eq!(super::job_status(&job), job.phase, "{language}");
            // A phase that adds something follows the state, as in the list.
            job.phase = "MP4".into();
            assert_eq!(
                super::job_status(&job),
                format!("{} - MP4", JobState::Downloading.label()),
                "{language}"
            );
            job.phase = "8 connections".into();
            assert_eq!(
                super::job_status(&job),
                super::state_label(&job),
                "{language}"
            );
            // A short word inside the state's word ("in" in "Downloading") is no repeat.
            job.phase = "in 8 parts".into();
            assert_eq!(
                super::job_status(&job),
                super::state_label(&job),
                "{language}"
            );
            let mut processing = sample_job("job", JobState::Processing);
            processing.phase = crate::i18n::ui("Medya indiriliyor", "Downloading media").into();
            assert_eq!(
                super::job_status(&processing),
                super::state_label(&processing),
                "{language}: another state's phase"
            );
            // A waiting job's status is its state; the details hold the phase.
            let mut queued = sample_job("job", JobState::Queued);
            queued.phase = JobState::Queued.label().into();
            assert_eq!(
                super::job_status(&queued),
                JobState::Queued.label(),
                "{language}"
            );
        });
    }
}

#[test]
fn the_plain_media_phase_does_not_repeat_the_state_in_any_language() {
    use crate::model::JobState;
    for info in crate::i18n::LANGUAGES.iter() {
        crate::i18n::with_language(info.code, || {
            let code = info.code;
            let downloading = JobState::Downloading.label();
            let processing = JobState::Processing.label();
            let plain = crate::i18n::ui("Medya indiriliyor", "Downloading media");
            let limited = crate::i18n::ui(
                "Medya indiriliyor; sunucu istekleri sınırlıyor",
                "Downloading media; the server is limiting requests",
            );
            assert!(
                limited.starts_with(plain),
                "{code}: the longer phase goes on from the plain one"
            );
            assert_eq!(
                super::state_label(&job_in(JobState::Downloading, plain)),
                downloading,
                "{code}: the plain download phase"
            );
            assert_eq!(
                super::state_label(&job_in(JobState::Downloading, limited)),
                limited,
                "{code}: a phase that goes on from the plain one stands alone"
            );
            assert_eq!(
                super::state_label(&job_in(
                    JobState::Processing,
                    crate::i18n::ui("Medya işleniyor", "Processing media")
                )),
                processing,
                "{code}: the plain processing phase"
            );
            let converting = crate::i18n::ui_format!(
                "Ses {0} biçimine dönüştürülüyor: %{1}",
                "Converting the audio to {0}: {1}%",
                "MP3",
                40
            );
            assert_eq!(
                super::state_label(&job_in(JobState::Processing, &converting)),
                format!("{processing} - {converting}"),
                "{code}: a phase that says more is added to the state"
            );
        });
    }
}

pub(super) fn sample_job(name: &str, state: crate::model::JobState) -> crate::model::Job {
    crate::model::Job {
        id: name.into(),
        request: crate::model::AddRequest::default(),
        name: name.into(),
        state,
        path: name.into(),
        downloaded: 0,
        total: None,
        speed: 0,
        eta: None,
        error: None,
        phase: String::new(),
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

const MIB: u64 = 1024 * 1024;

/// A segmented download of 200 MiB with two parts in: 30 MiB from the
/// start and 20 MiB from the middle.
fn segmented_job(state: crate::model::JobState) -> crate::model::Job {
    let mut job = sample_job("job", state);
    job.request.url = "https://files.example.org/path/file.bin?token=1".into();
    job.total = Some(200 * MIB);
    job.downloaded = 50 * MIB;
    job.speed = MIB;
    job.eta = Some(150);
    job.resumable = Some(true);
    job.ranges = Some(std::sync::Arc::from([
        (0, 30 * MIB),
        (100 * MIB, 120 * MIB),
    ]));
    job
}

#[test]
fn segment_spans_cover_the_parts_that_arrived() {
    use super::segment_spans;
    assert_eq!(
        segment_spans(&[(0, 25), (50, 75)], 100, 100),
        [(0, 25), (50, 75)]
    );
    assert_eq!(segment_spans(&[(0, 50), (50, 100)], 100, 10), [(0, 10)]);
    // A part narrower than a pixel still shows.
    assert_eq!(segment_spans(&[(10, 11)], 1000, 100), [(1, 2)]);
    // Nothing past the end of the bar.
    assert_eq!(segment_spans(&[(90, 200)], 100, 10), [(9, 10)]);
    assert_eq!(segment_spans(&[(0, 10)], 0, 10), []);
}

#[test]
fn the_open_parts_of_a_file_are_counted_between_and_after_the_arrived_ones() {
    use super::unfinished_parts;
    assert_eq!(unfinished_parts(&[(0, 10), (20, 30)], 40), 2);
    assert_eq!(unfinished_parts(&[(5, 10)], 10), 1);
    assert_eq!(unfinished_parts(&[(0, 40)], 40), 0);
    assert_eq!(unfinished_parts(&[], 40), 1);
}

#[test]
fn the_job_view_lists_its_facts_and_a_dash_for_what_it_does_not_know() {
    use super::{format_bytes, format_speed, job_facts, job_source, state_label};
    use crate::model::JobState;
    let running = segmented_job(JobState::Downloading);
    assert_eq!(
        job_facts(&running),
        [
            state_label(&running),
            format_bytes(200 * MIB),
            format!("{} (25.0%)", format_bytes(50 * MIB)),
            format_speed(MIB),
            "00:02:30".to_string(),
            crate::i18n::ui("Evet", "Yes").to_string(),
            "2".to_string(),
        ]
    );
    assert!(job_source(&running).ends_with("files.example.org"));
    // The connections are the open parts, not the arrived ranges: one
    // range with open bytes on both sides leaves two.
    let mut middle = segmented_job(JobState::Downloading);
    middle.ranges = Some(std::sync::Arc::from([(10 * MIB, 30 * MIB)]));
    assert_eq!(job_facts(&middle)[6], "2");
    // A transfer through a tool reports neither ranges nor resumability.
    let mut media = sample_job("media", JobState::Downloading);
    media.downloaded = 1000;
    let facts = job_facts(&media);
    assert_eq!(facts[1], "-", "no size");
    assert_eq!(facts[2], format_bytes(1000));
    assert_eq!(&facts[3..5], ["-", "-"], "no speed and no time left");
    assert_eq!(&facts[5..], ["-", "-"]);
    // A source that refused a range, and a paused download's old ranges.
    let mut single = segmented_job(JobState::Paused);
    single.resumable = Some(false);
    let facts = job_facts(&single);
    assert_eq!(facts[5], crate::i18n::ui("Hayır", "No"));
    assert_eq!(facts[6], "-", "a paused job has no connections");
}

#[test]
fn the_segment_bar_shows_the_reported_ranges_or_one_part_from_the_start() {
    use super::segment_view;
    use crate::model::JobState;
    let running = segment_view(&segmented_job(JobState::Downloading));
    assert_eq!(running.parts, [(0, 30 * MIB), (100 * MIB, 120 * MIB)]);
    assert_eq!(running.total, 200 * MIB);
    // A paused job keeps the ranges of its last report.
    let paused = segment_view(&segmented_job(JobState::Paused));
    assert_eq!(paused.parts, running.parts);
    // Without ranges: as far as the download has come.
    let mut tool = segmented_job(JobState::Downloading);
    tool.ranges = None;
    assert_eq!(segment_view(&tool).parts, [(0, 50 * MIB)]);
    // A stopped or finished job fills the bar.
    for state in [JobState::Failed, JobState::Cancelled, JobState::Completed] {
        assert_eq!(
            segment_view(&segmented_job(state)).parts,
            [(0, 200 * MIB)],
            "{state:?}"
        );
    }
}

/// The 0x00RRGGBB pixel a COLORREF paints.
fn pixel(colour: u32) -> u32 {
    ((colour & 0xff) << 16) | (colour & 0xff00) | ((colour >> 16) & 0xff)
}

#[test]
fn the_segment_bar_fills_the_parts_and_a_failed_job_s_bar_end_to_end_in_both_themes() {
    on_private_desktop(|| {
        use super::*;
        use crate::model::JobState;
        for in_modern in [false, true] {
            unsafe {
                let (raw, hwnd, root) = theme_test_dialog(
                    in_modern,
                    DialogKind::Progress(ProgressFields::new(vec!["job".into()])),
                    640,
                    420,
                );
                let dlg = &*raw;
                let paint = |job: &crate::model::Job| {
                    let view = segment_view(job);
                    let pixels = fluent::on_white(100, |dc| {
                        let bar = RECT {
                            left: 0,
                            top: 0,
                            right: 100,
                            bottom: 12,
                        };
                        paint_segment_bar(dlg, &view, dc, bar);
                    });
                    pixels[6 * 100..7 * 100].to_vec()
                };
                let fill = |state: JobState| {
                    if in_modern {
                        state_fill(&card_palette(hwnd), state)
                    } else {
                        progress_colour(state)
                    }
                };
                // The inner 98 pixels stand for 200 MiB: 30 MiB is 14 of them.
                let running = paint(&segmented_job(JobState::Downloading));
                let blue = pixel(fill(JobState::Downloading));
                assert_eq!(running[1..15], [blue; 14], "modern {in_modern}");
                assert_ne!(running[20], blue, "modern {in_modern}: nothing in between");
                assert_eq!(running[50], blue, "modern {in_modern}: the middle part");
                assert_ne!(running[90], blue, "modern {in_modern}: nothing at the end");
                let failed = paint(&segmented_job(JobState::Failed));
                let red = pixel(fill(JobState::Failed));
                assert_eq!(failed[1..99], [red; 98], "modern {in_modern}");
                close_test_dialog(raw, hwnd, root);
            }
        }
    });
}

#[test]
fn the_job_view_shows_its_details_on_request_or_once_a_job_fails_in_both_themes() {
    on_private_desktop(|| {
        use super::*;
        use crate::model::JobState;
        for in_modern in [false, true] {
            unsafe {
                let (raw, hwnd, root) = theme_test_dialog(
                    in_modern,
                    DialogKind::Progress(ProgressFields::new(vec!["job".into()])),
                    640,
                    420,
                );
                let error = (*raw).error;
                let mut snapshot = (*raw).app.snapshot();
                let mut show = |job: crate::model::Job| {
                    snapshot.jobs = std::sync::Arc::new(vec![job]);
                    if let DialogKind::Progress(f) = &mut (*raw).kind {
                        refresh_job_view(hwnd, error, f, &snapshot, &(*raw).app.paths().base_dir);
                    }
                };
                let height = || {
                    let mut rect: RECT = zeroed();
                    GetWindowRect(hwnd, &mut rect);
                    rect.bottom - rect.top
                };
                let state = || match &(*raw).kind {
                    DialogKind::Progress(f) => (
                        GetWindowLongW(f.status, GWL_STYLE) as u32 & WS_VISIBLE != 0,
                        text(f.details_button),
                        text(f.facts[6]),
                    ),
                    _ => unreachable!(),
                };
                show(segmented_job(JobState::Downloading));
                let (shown, label, connections) = state();
                assert!(!shown, "modern {in_modern}: the details start hidden");
                assert_eq!(label, details_label(false));
                assert_eq!(connections, "2", "modern {in_modern}");
                let closed = height();
                SendMessageW(hwnd, WM_COMMAND, P_DETAILS as usize, 0);
                let (shown, label, _) = state();
                assert!(shown, "modern {in_modern}: Show details shows them");
                assert_eq!(label, details_label(true));
                assert!(
                    height() >= closed + scale(JOB_DETAILS, (*raw).dpi),
                    "modern {in_modern}: the window makes room for them"
                );
                SendMessageW(hwnd, WM_COMMAND, P_DETAILS as usize, 0);
                assert!(!state().0, "modern {in_modern}: Hide details hides them");
                assert_eq!(height(), closed, "modern {in_modern}");
                // A failure opens them once; hidden again, they stay hidden.
                show(segmented_job(JobState::Failed));
                assert!(state().0, "modern {in_modern}: a failure shows its reason");
                if let DialogKind::Progress(f) = &(*raw).kind {
                    assert_eq!(
                        SendMessageW(f.progress, PBM_GETPOS, 0, 0),
                        1000,
                        "modern {in_modern}: the failed job's bar is full"
                    );
                }
                SendMessageW(hwnd, WM_COMMAND, P_DETAILS as usize, 0);
                show(segmented_job(JobState::Failed));
                assert!(!state().0, "modern {in_modern}: the user hid them");
                close_test_dialog(raw, hwnd, root);
            }
        }
    });
}

#[test]
fn the_job_view_s_command_row_keeps_its_commit_group_at_the_end_in_both_themes() {
    on_private_desktop(|| {
        use super::*;
        use crate::model::JobState;
        for in_modern in [false, true] {
            unsafe {
                let (raw, hwnd, root) = theme_test_dialog(
                    in_modern,
                    DialogKind::Progress(ProgressFields::new(vec!["job".into()])),
                    640,
                    420,
                );
                let error = (*raw).error;
                let mut snapshot = (*raw).app.snapshot();
                snapshot.jobs = std::sync::Arc::new(vec![segmented_job(JobState::Downloading)]);
                if let DialogKind::Progress(f) = &mut (*raw).kind {
                    refresh_job_view(hwnd, error, f, &snapshot, &(*raw).app.paths().base_dir);
                }
                let row = [P_OPEN_FILE, P_OPEN_FOLDER, P_ACTION, P_CANCEL, P_CLOSE];
                let rect = |id: i32| {
                    let mut rect: RECT = zeroed();
                    GetWindowRect(GetDlgItem(hwnd, id), &mut rect);
                    rect
                };
                let rects = row.map(rect);
                let walk: Vec<i32> = tab_walk(hwnd)
                    .into_iter()
                    .filter(|id| row.contains(id))
                    .collect();
                let mut client: RECT = zeroed();
                GetClientRect(hwnd, &mut client);
                let mut right = POINT {
                    x: client.right,
                    y: 0,
                };
                ClientToScreen(hwnd, &mut right);
                let dpi = (*raw).dpi;
                let pad = scale(if in_modern { ADD_PAD } else { DIALOG_MARGIN }, dpi);
                close_test_dialog(raw, hwnd, root);
                assert!(
                    rects.windows(2).all(|pair| pair[0].right <= pair[1].left),
                    "modern {in_modern}: left to right in this order"
                );
                let gap = |a: usize, b: usize| rects[b].left - rects[a].right;
                assert!(
                    gap(1, 2) > gap(2, 3) && gap(1, 2) > gap(3, 4),
                    "modern {in_modern}: the commit group stands apart"
                );
                assert!(
                    (right.x - pad - rects[4].right).abs() <= scale(FOCUS_MARGIN, dpi) + 1,
                    "modern {in_modern}: Close ends the row"
                );
                assert_eq!(walk, row, "modern {in_modern}: Tab walks the row in order");
            }
        }
    });
}

#[test]
fn the_job_view_is_titled_by_its_file_and_its_details_add_what_the_facts_do_not_show() {
    on_private_desktop(|| {
        use super::*;
        use crate::model::JobState;
        for in_modern in [false, true] {
            unsafe {
                let (raw, hwnd, root) = theme_test_dialog(
                    in_modern,
                    DialogKind::Progress(ProgressFields::new(vec!["job".into()])),
                    640,
                    420,
                );
                let error = (*raw).error;
                let mut snapshot = (*raw).app.snapshot();
                let profile = std::cell::RefCell::new((*raw).app.paths().base_dir.clone());
                let mut show = |job: crate::model::Job| {
                    snapshot.jobs = std::sync::Arc::new(vec![job]);
                    if let DialogKind::Progress(f) = &mut (*raw).kind {
                        refresh_job_view(hwnd, error, f, &snapshot, &profile.borrow());
                    }
                };
                let details = || match &(*raw).kind {
                    DialogKind::Progress(f) => text(f.status),
                    _ => unreachable!(),
                };
                let save_to =
                    |path: &str| crate::i18n::ui_format!("Kayıt yeri: {0}", "Save to: {0}", path);
                let mut unnamed = segmented_job(JobState::Downloading);
                unnamed.name = String::new();
                show(unnamed);
                assert_eq!(
                    text(hwnd),
                    crate::i18n::ui("İndirme", "Download"),
                    "modern {in_modern}: no name yet"
                );
                let mut running = segmented_job(JobState::Downloading);
                running.name = "report.zip".into();
                show(running);
                assert_eq!(
                    text(hwnd),
                    crate::i18n::ui_format!("İndirme - {0}", "Download - {0}", "report.zip"),
                    "modern {in_modern}"
                );
                // The facts already show the state, size, speed and time left.
                assert_eq!(details(), save_to("job"), "modern {in_modern}");
                let mut connecting = segmented_job(JobState::Downloading);
                connecting.phase = "8 connections".into();
                show(connecting);
                assert_eq!(
                    details(),
                    save_to("job"),
                    "modern {in_modern}: the status shows it"
                );
                let mut media = segmented_job(JobState::Downloading);
                media.phase = crate::i18n::ui("Medya indiriliyor", "Downloading media").into();
                show(media.clone());
                assert_eq!(
                    details(),
                    save_to("job"),
                    "modern {in_modern}: the status shows the phase alone"
                );
                match &(*raw).kind {
                    DialogKind::Progress(f) => {
                        assert_eq!(text(f.facts[0]), media.phase, "modern {in_modern}")
                    }
                    _ => unreachable!(),
                }
                let mut held = segmented_job(JobState::Queued);
                held.phase = "Metered connection: downloads are on hold".into();
                show(held);
                assert_eq!(
                    details(),
                    format!(
                        "{}{}",
                        crate::i18n::ui_format!(
                            "Aşama: {0}\r\n",
                            "Phase: {0}\r\n",
                            "Metered connection: downloads are on hold"
                        ),
                        save_to("job")
                    ),
                    "modern {in_modern}: why it waits"
                );
                let mut failed = segmented_job(JobState::Failed);
                failed.error = Some("the server closed the connection".into());
                show(failed);
                assert_eq!(
                    details(),
                    format!(
                        "{}{}",
                        crate::i18n::ui_format!(
                            "Hata: {message}\r\n",
                            "Error: {message}\r\n",
                            message = "the server closed the connection"
                        ),
                        save_to("job")
                    ),
                    "modern {in_modern}"
                );
                // What a failed program printed names it in any letter case, in a path or an
                // address it quotes too; only the file, the folder and the address of the job
                // and the folder of the profile stay as they are.
                let folder = r"C:\Users\deno\Videos\my ffmpeg tutorial.mp4";
                let address = "https://files.example/yt-dlp-guide.mp4";
                let data = (*raw).app.paths().base_dir.display().to_string();
                let label = |name| crate::tools::component_label(name);
                let glued = |name| label(name).replace(' ', "-");
                let mut raw_failure = segmented_job(JobState::Failed);
                raw_failure.path = folder.into();
                raw_failure.request.url = address.into();
                raw_failure.error = Some(format!(
                    r"ERROR: ffmpeg could not write C:\Users\deno\Videos\.ssdownload-work\jobs\1\x.part for yt-dlp, see {address} and https://github.com/yt-dlp/yt-dlp/issues; {data}\tools\versions\1\ffprobe\ffprobe.exe failed"
                ));
                show(raw_failure);
                assert_eq!(
                    details(),
                    format!(
                        "{}{}",
                        crate::i18n::ui_format!(
                            "Hata: {message}\r\n",
                            "Error: {message}\r\n",
                            message = format!(
                                r"ERROR: {} could not write C:\Users\deno\Videos\.ssdownload-work\jobs\1\x.part for {}, see {address} and https://github.com/{ytdlp}/{ytdlp}/issues; {data}\tools\versions\1\{probe}\{probe}.exe failed",
                                label("ffmpeg"),
                                label("yt-dlp"),
                                ytdlp = glued("yt-dlp"),
                                probe = glued("ffprobe"),
                            )
                        ),
                        save_to(folder)
                    ),
                    "modern {in_modern}"
                );
                let mut waiting = segmented_job(JobState::Queued);
                waiting.path = folder.into();
                waiting.phase = format!("Waiting for ffmpeg, then {folder}");
                show(waiting);
                assert_eq!(
                    details(),
                    format!(
                        "{}{}",
                        crate::i18n::ui_format!(
                            "Aşama: {0}\r\n",
                            "Phase: {0}\r\n",
                            format!("Waiting for {}, then {folder}", label("ffmpeg"))
                        ),
                        save_to(folder)
                    ),
                    "modern {in_modern}"
                );
                // The folder of the profile is the user's own wherever it is: its name stays,
                // the program below it does not.
                let home = std::path::PathBuf::from(r"C:\Users\deno\AppData\Local\SSDownload");
                *profile.borrow_mut() = home.clone();
                let mut tool_failure = segmented_job(JobState::Failed);
                tool_failure.error = Some(format!(
                    r"{}\tools\versions\1\ffprobe\ffprobe.exe could not be started",
                    home.display()
                ));
                show(tool_failure);
                assert_eq!(
                    details(),
                    format!(
                        "{}{}",
                        crate::i18n::ui_format!(
                            "Hata: {message}\r\n",
                            "Error: {message}\r\n",
                            message = format!(
                                r"{}\tools\versions\1\{probe}\{probe}.exe could not be started",
                                home.display(),
                                probe = glued("ffprobe"),
                            )
                        ),
                        save_to("job")
                    ),
                    "modern {in_modern}: the folder of the profile stays"
                );
                let mut saved = segmented_job(JobState::Completed);
                saved.path = folder.into();
                show(saved);
                assert_eq!(
                    details(),
                    crate::i18n::ui_format!("Kayıt: {0}\r\n", "Saved: {0}\r\n", folder).trim_end(),
                    "modern {in_modern}: the saved file keeps the name the user gave it"
                );
                show(segmented_job(JobState::Completed));
                assert_eq!(
                    details(),
                    crate::i18n::ui_format!("Kayıt: {0}\r\n", "Saved: {0}\r\n", "job").trim_end(),
                    "modern {in_modern}"
                );
                // The status takes one line like the other facts.
                let tops = match &(*raw).kind {
                    DialogKind::Progress(f) => f.facts.map(|value| {
                        let mut rect: RECT = zeroed();
                        GetWindowRect(GetWindow(value, GW_HWNDPREV), &mut rect);
                        rect.top
                    }),
                    _ => unreachable!(),
                };
                close_test_dialog(raw, hwnd, root);
                assert_eq!(
                    tops[1] - tops[0],
                    tops[2] - tops[1],
                    "modern {in_modern}: no gap after the status"
                );
            }
        }
    });
}

#[test]
fn a_dialog_error_line_names_no_program_behind_a_component() {
    on_private_desktop(|| {
        use super::*;
        for in_modern in [false, true] {
            unsafe {
                let (raw, hwnd, root) =
                    theme_test_dialog(in_modern, self::add_kind(), 620, add_window_height(false));
                let error = (*raw).error;
                let typed = "https://files.example/yt-dlp-guide.mp4";
                let DialogKind::Add(f) = &(*raw).kind else {
                    unreachable!()
                };
                set_text(f.urls, &format!("https://other.example/clip\r\n{typed}"));
                set_text(f.dir, r"Z:\Videos\my ffmpeg tutorials");
                set_text(f.filename, "my deno clip.mp4");
                let profile = (*raw).app.paths().base_dir.display().to_string();
                let download_dir = (*raw).app.snapshot().settings.download_dir;
                let own = dialog_own_text(&*raw);
                assert_eq!(
                    own.strings,
                    [
                        profile.as_str(),
                        download_dir.to_string_lossy().as_ref(),
                        "https://other.example/clip",
                        typed,
                        r"Z:\Videos\my ffmpeg tutorials",
                        "my deno clip.mp4",
                    ],
                    "modern {in_modern}: the profile and download folders, each address, the folder and the file name typed here"
                );
                assert_eq!(
                    own.tools_dir,
                    std::path::Path::new(&profile).join("tools"),
                    "modern {in_modern}"
                );
                set_dialog_error(
                    hwnd,
                    error,
                    "Install Deno for yt-dlp: ffprobe is missing",
                    null_mut(),
                );
                let shown = text(error);
                set_dialog_error(
                    hwnd,
                    error,
                    &format!(
                        r"The download could not be added: ffmpeg failed for {typed}, see https://github.com/yt-dlp/yt-dlp/issues; {profile}\tools\versions\1\ffmpeg\ffmpeg.exe"
                    ),
                    null_mut(),
                );
                let with_paths = text(error);
                close_test_dialog(raw, hwnd, root);
                assert_eq!(
                    shown,
                    format!(
                        "Install {} for {}: {} is missing",
                        crate::tools::component_label("deno"),
                        crate::tools::component_label("yt-dlp"),
                        crate::tools::component_label("ffprobe")
                    ),
                    "modern {in_modern}"
                );
                let ytdlp = crate::tools::component_label("yt-dlp").replace(' ', "-");
                let ffmpeg = crate::tools::component_label("ffmpeg");
                let joined = ffmpeg.replace(' ', "-");
                assert_eq!(
                    with_paths,
                    format!(
                        r"The download could not be added: {ffmpeg} failed for {typed}, see https://github.com/{ytdlp}/{ytdlp}/issues; {profile}\tools\versions\1\{joined}\{joined}.exe"
                    ),
                    "modern {in_modern}: the address typed here stays, the rest is hidden"
                );
            }
        }
    });
}

#[test]
fn a_status_message_hides_the_programs_of_an_error_and_keeps_the_text_of_the_user() {
    use super::shown_message;
    use crate::model::UserMessage;
    let message = |text: String, error: bool| UserMessage { id: 1, text, error };
    let profile = std::path::Path::new(r"C:\Users\deno\AppData\Local\SSDownload");
    let settings = crate::model::Settings::default();
    let folder = r"C:\Users\deno\Documents\my ffmpeg tutorial\reports";
    let ready = crate::i18n::ui_format!(
        "Hata raporu hazır. Klasör: {0} · ZIP: {1}",
        "Failure report ready. Folder: {0} · ZIP: {1}",
        folder,
        format!("{folder}.zip")
    );
    assert_eq!(
        shown_message(&message(ready.clone(), false), profile, &settings),
        ready
    );
    let found = crate::i18n::ui_format!(
        "Medya bulundu: {0}",
        "Media found: {0}",
        "Deno and ffmpeg: a tutorial"
    );
    assert_eq!(
        shown_message(&message(found.clone(), false), profile, &settings),
        found
    );
    let failed = crate::i18n::ui_format!(
        "Video ve ses desteği: {error:#}",
        "Video and audio support: {error:#}",
        error = format!(
            r"Deno could not start {}\tools\versions\1\deno\deno.exe, see https://github.com/yt-dlp/yt-dlp/issues",
            profile.display()
        )
    );
    let runtime = crate::tools::component_label("deno");
    let (joined, ytdlp) = (
        runtime.replace(' ', "-"),
        crate::tools::component_label("yt-dlp").replace(' ', "-"),
    );
    assert_eq!(
        shown_message(&message(failed, true), profile, &settings),
        crate::i18n::ui_format!(
            "Video ve ses desteği: {error:#}",
            "Video and audio support: {error:#}",
            error = format!(
                r"{runtime} could not start {}\tools\versions\1\{joined}\{joined}.exe, see https://github.com/{ytdlp}/{ytdlp}/issues",
                profile.display()
            )
        ),
        "the folder of the profile stays, the program below it is hidden"
    );
}

#[test]
fn the_message_box_of_a_failed_action_hides_the_programs_and_keeps_the_folders_of_the_user() {
    use super::operation_failed_text;
    let profile = std::path::Path::new(r"C:\Users\deno\AppData\Local\SSDownload");
    let settings = crate::model::Settings {
        download_dir: r"D:\my ffmpeg clips".into(),
        ..Default::default()
    };
    let error = anyhow::anyhow!(
        r"{}\tools\versions\1\ffmpeg\ffmpeg.exe was modified, see D:\my ffmpeg clips",
        profile.display()
    )
    .context("ERROR: Postprocessing: ffprobe and ffmpeg not found, see https://github.com/yt-dlp/yt-dlp/issues");
    let shown =
        crate::i18n::with_language("en", || operation_failed_text(&error, profile, &settings));
    assert_eq!(
        shown,
        format!(
            "The operation could not be completed:\nERROR: Postprocessing: {} and {} not found, see https://github.com/{ytdlp}/{ytdlp}/issues: {}\\tools\\versions\\1\\{converter}\\{converter}.exe was modified, see D:\\my ffmpeg clips",
            crate::i18n::with_language("en", || crate::tools::component_label("ffprobe")),
            crate::i18n::with_language("en", || crate::tools::component_label("ffmpeg")),
            profile.display(),
            ytdlp = crate::i18n::with_language("en", || crate::tools::component_label("yt-dlp").replace(' ', "-")),
            converter = crate::i18n::with_language("en", || crate::tools::component_label("ffmpeg").replace(' ', "-")),
        )
    );
}

#[test]
fn a_status_message_keeps_the_download_and_rule_folders_of_the_user() {
    use super::shown_message;
    use crate::model::{Action, AddRequest, DownloadKind, FolderRule, Settings};
    let root =
        std::env::temp_dir().join(format!("ssdownload-status-test-{}", uuid::Uuid::new_v4()));
    let app = crate::app::App::open(crate::paths::AppPaths::new(root.clone()).unwrap()).unwrap();
    // A folder that is a file cannot be created, so the add fails and the engine names it.
    let downloads = root.join("my deno downloads");
    let blocker = root.join("blocker");
    std::fs::write(&blocker, b"x").unwrap();
    let rule_folder = blocker.join("my yt-dlp rule folder");
    let mut settings = app.snapshot().settings;
    settings.download_dir = downloads.clone();
    settings.folder_rules = vec![FolderRule {
        id: "rule".into(),
        host: "files.example".into(),
        include_subdomains: true,
        kinds: Vec::new(),
        extensions: Vec::new(),
        destination: rule_folder.clone(),
        priority: 1,
        enabled: true,
    }];
    app.dispatch(Action::SetSettings { settings }).unwrap();
    std::fs::remove_dir(&downloads).unwrap();
    std::fs::write(&downloads, b"x").unwrap();
    let base = app.paths().base_dir.clone();
    for (host, folder, program, tail) in [
        ("other.example", &downloads, "deno", "downloads"),
        ("files.example", &rule_folder, "yt-dlp", "rule folder"),
    ] {
        let request = AddRequest {
            url: format!("http://{host}/clip.zip"),
            kind: DownloadKind::File,
            ..Default::default()
        };
        app.dispatch(Action::Add { request }).unwrap_err();
        let snapshot = app.snapshot();
        let item = snapshot
            .messages
            .iter()
            .rev()
            .find(|message| message.error)
            .expect("the failed add is reported on the status line");
        let folder = folder.display().to_string();
        let shown = shown_message(item, &base, &snapshot.settings);
        assert!(shown.contains(&folder), "{host}: {shown}");
        // Without the folder among the settings the name inside it is a program name.
        let hidden = shown_message(item, &base, &Settings::default());
        let label = crate::tools::component_label(program);
        assert!(
            hidden.contains(&format!("my {label} {tail}")),
            "{host}: {hidden}"
        );
    }
    app.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_dialog_error_line_keeps_the_download_folder_the_user_typed() {
    use super::{set_dialog_error, set_text, text, DialogKind, D_ADD_OK};
    let typed_folder = |dialog: &HiddenDialog| {
        // A folder below a file cannot be created, so the engine names the folder it was given.
        let blocker = dialog.root.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        blocker.join("my ffmpeg tutorials").display().to_string()
    };
    with_dialog(add_kind, 620, 340, |dialog| {
        let DialogKind::Add(f) = dialog.kind() else {
            unreachable!()
        };
        let folder = typed_folder(dialog);
        unsafe {
            set_text(f.urls, "http://127.0.0.1:9/clip.zip");
            set_text(f.dir, &folder);
            command(dialog, D_ADD_OK);
            // The worker that adds the download reports to the dialog.
            wait_until("the refused add is shown", || {
                pump_messages();
                !text(dialog.error_line()).is_empty()
            });
            let shown = text(dialog.error_line());
            assert!(dialog.is_open(), "the add failed: {shown}");
            assert!(shown.contains(&folder), "{shown}");
            // A path the user never typed here keeps its folder names too: the word is a path.
            let other = r"Z:\Videos\ffmpeg tutorials";
            let error = format!("The download folder could not be created: {other}");
            set_dialog_error(
                dialog.hwnd,
                dialog.error_line(),
                &error,
                std::ptr::null_mut(),
            );
            assert_eq!(text(dialog.error_line()), error);
        }
    });
    with_dialog(
        || settings_kind(crate::model::UiMode::Advanced),
        720,
        420,
        |dialog| {
            let DialogKind::Settings(f) = dialog.kind() else {
                unreachable!()
            };
            let folder = typed_folder(dialog);
            let error = format!(
                "Settings could not be saved: The download folder could not be created: {folder}"
            );
            unsafe {
                set_text(f.dir, &folder);
                set_dialog_error(
                    dialog.hwnd,
                    dialog.error_line(),
                    &error,
                    std::ptr::null_mut(),
                );
                assert_eq!(text(dialog.error_line()), error);
            }
        },
    );
}

#[test]
fn a_dialog_holds_the_folders_addresses_and_names_typed_in_it_as_the_users_own() {
    use super::{dialog_own_text, set_text, DialogKind};
    let folder = r"Z:\Videos\my ffmpeg tutorials";
    let address = "https://files.example/yt-dlp-guide.zip";
    let name = "my deno clip.mp4";
    // What the dialog holds of the typed `expected` strings: those it leaves out.
    let missing = |dialog: &HiddenDialog, expected: &[&str]| -> Vec<String> {
        let own = unsafe { dialog_own_text(&*dialog.raw).strings };
        expected
            .iter()
            .filter(|text| !own.iter().any(|part| part == *text))
            .map(|text| text.to_string())
            .collect()
    };
    let mut left_out = Vec::new();
    left_out.extend(with_dialog(
        || settings_kind(crate::model::UiMode::Advanced),
        720,
        420,
        |dialog| {
            let DialogKind::Settings(f) = dialog.kind() else {
                unreachable!()
            };
            unsafe { set_text(f.dir, &format!(" {folder} ")) };
            missing(dialog, &[folder])
        },
    ));
    left_out.extend(with_dialog(rules_kind, 700, 470, |dialog| {
        let DialogKind::Rules(f) = dialog.kind() else {
            unreachable!()
        };
        unsafe { set_text(f.dir, folder) };
        missing(dialog, &[folder])
    }));
    left_out.extend(with_dialog(sync_kind, 700, 470, |dialog| {
        let DialogKind::Synchronization(f) = dialog.kind() else {
            unreachable!()
        };
        unsafe {
            set_text(f.dir, folder);
            set_text(f.url, address);
        }
        missing(dialog, &[folder, address])
    }));
    left_out.extend(with_dialog(
        || {
            let mut kind = media_kind();
            if let DialogKind::Media(f) = &mut kind {
                f.base.directory = Some(folder.into());
                f.base.page_url = Some("https://ffmpeg.example/watch".into());
            }
            kind
        },
        640,
        420,
        |dialog| {
            let DialogKind::Media(f) = dialog.kind() else {
                unreachable!()
            };
            unsafe { set_text(f.name, name) };
            missing(dialog, &[folder, name, "ffmpeg.example"])
        },
    ));
    assert!(
        left_out.is_empty(),
        "typed in a dialog but not among the user's own: {left_out:?}"
    );
}

#[test]
fn jobs_sort_by_their_values_and_not_by_the_text_shown() {
    use super::compare_jobs;
    use crate::model::JobState;
    use std::cmp::Ordering::{Greater, Less};
    // Shown as "9.0 KB" and "10.0 MB": text order would put the larger first.
    let mut small = sample_job("a", JobState::Downloading);
    small.speed = 9 * 1024;
    let mut large = sample_job("b", JobState::Downloading);
    large.speed = 10 * 1024 * 1024;
    assert_eq!(compare_jobs(&small, &large, 3), Less);
    small.eta = Some(9 * 60);
    large.eta = Some(70 * 60);
    assert_eq!(compare_jobs(&small, &large, 4), Less);
    // An unknown time left goes after every known one.
    large.eta = None;
    assert_eq!(compare_jobs(&large, &small, 4), Greater);
    // The share done decides progress, then the bytes.
    small.downloaded = 900;
    small.total = Some(1000);
    large.downloaded = 5000;
    large.total = Some(100_000);
    assert_eq!(compare_jobs(&small, &large, 2), Greater);
    // A failed job counts what it downloaded, though its bar is full.
    let failed_empty = sample_job("e", JobState::Failed);
    assert_eq!(compare_jobs(&failed_empty, &large, 2), Less);
    // States follow the lifecycle, not the alphabet of their labels.
    let queued = sample_job("q", JobState::Queued);
    let failed = sample_job("f", JobState::Failed);
    assert_eq!(compare_jobs(&queued, &failed, 1), Less);
    // Names and locations ignore case.
    let upper = sample_job("Zebra", JobState::Queued);
    let lower = sample_job("apple", JobState::Queued);
    assert_eq!(compare_jobs(&upper, &lower, 0), Greater);
    assert_eq!(compare_jobs(&upper, &lower, 5), Greater);
}

/// "Keep the file on disk" holds for a finished file only.
#[test]
fn removing_an_unfinished_job_says_that_its_recording_is_deleted() {
    use super::removal_question;
    use crate::model::JobState;
    let done = sample_job("d", JobState::Completed);
    let paused = sample_job("p", JobState::Paused);
    let warned = |targets: &[&crate::model::Job]| {
        let (body, _) = removal_question(targets);
        body.contains("her iki durumda da silinir")
    };
    assert!(!warned(&[&done]));
    assert!(warned(&[&paused]));
    assert!(warned(&[&done, &paused]));
}

#[test]
fn the_pause_command_toggles_each_job_of_a_mixed_selection() {
    use super::pause_resume_plan;
    use crate::model::JobState;
    let running = sample_job("r", JobState::Downloading);
    let queued = sample_job("q", JobState::Queued);
    let paused = sample_job("p", JobState::Paused);
    let failed = sample_job("f", JobState::Failed);
    let cancelled = sample_job("c", JobState::Cancelled);
    let done = sample_job("d", JobState::Completed);
    let mut removing = sample_job("x", JobState::Downloading);
    removing.remove_requested = Some(false);
    let plan = pause_resume_plan(&[
        &running, &paused, &done, &queued, &failed, &cancelled, &removing,
    ]);
    let expected: Vec<(String, bool)> = vec![
        ("r".into(), false),
        ("p".into(), true),
        ("q".into(), false),
        ("f".into(), true),
        ("c".into(), true),
    ];
    // Running and waiting jobs pause, stopped ones resume, in selection
    // order; a finished job and one being removed are left alone.
    assert_eq!(plan, expected);
    assert!(pause_resume_plan(&[&done]).is_empty());
}

#[test]
fn a_selection_in_a_sorted_view_reaches_commands_in_queue_order() {
    use super::{compare_jobs, in_queue_order, COL_NAME};
    use crate::model::JobState;
    let queue = vec![
        sample_job("a", JobState::Queued),
        sample_job("b", JobState::Queued),
        sample_job("c", JobState::Queued),
        sample_job("d", JobState::Queued),
    ];
    // The list sorted by name, descending: d, c, b, a.
    let mut view: Vec<&crate::model::Job> = queue.iter().collect();
    view.sort_by(|x, y| compare_jobs(x, y, COL_NAME).reverse());
    let shown: Vec<String> = view.iter().map(|job| job.id.clone()).collect();
    assert_eq!(shown, ["d", "c", "b", "a"]);
    // Selecting d, b and a there gives Move to top, Copy addresses and
    // Start now the queue's a, b, d, as in an unsorted list.
    let selected = vec!["d".to_string(), "b".into(), "a".into()];
    assert_eq!(in_queue_order(&queue, selected), ["a", "b", "d"]);
    // A job the queue no longer has goes last instead of being dropped.
    assert_eq!(
        in_queue_order(&queue, vec!["gone".into(), "c".into()]),
        ["c", "gone"]
    );
}

#[test]
fn the_error_line_names_the_code_and_the_short_message_of_every_code() {
    use crate::model::JobState;
    let failed = job_in(JobState::Failed, "");
    for info in crate::i18n::LANGUAGES.iter() {
        crate::i18n::with_language(info.code, || {
            for entry in crate::error_codes::TABLE {
                let error = format!("{} {}", entry.code, "the whole text of the failure");
                let line = super::error_summary(&failed, &error);
                let label = crate::error_codes::labelled_message(entry.code);
                assert!(
                    label.len() > entry.code.to_string().len() + 1,
                    "{} / {}: the code has a message",
                    info.code,
                    entry.code
                );
                assert!(
                    line.starts_with(&label),
                    "{} / {}: {line}",
                    info.code,
                    entry.code
                );
                assert!(
                    !line.contains("the whole text of the failure"),
                    "the full text stays in the error details: {line}"
                );
            }
        });
    }
    let plain = "fragment 7: connection reset";
    assert_eq!(
        super::error_summary(&failed, plain),
        super::short_error(&failed, plain),
        "a failure without a code has the hint only"
    );
}

#[test]
fn sorted_rows_hold_still_until_jobs_come_or_go_or_a_resort_is_asked_for() {
    use super::hold_order;
    let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<Vec<_>>();
    let shown = ids(&["b", "a", "c"]);
    // Faster speeds would put a first now: the rows stay as they are.
    assert_eq!(hold_order(&shown, ids(&["a", "b", "c"]), false), shown);
    // A header click, a filter or F5 sorts again.
    assert_eq!(
        hold_order(&shown, ids(&["a", "b", "c"]), true),
        ids(&["a", "b", "c"])
    );
    // A job that comes or goes sorts again.
    assert_eq!(
        hold_order(&shown, ids(&["a", "d", "b", "c"]), false),
        ids(&["a", "d", "b", "c"])
    );
    assert_eq!(
        hold_order(&shown, ids(&["a", "c"]), false),
        ids(&["a", "c"])
    );
    assert_eq!(
        hold_order(&shown, ids(&["a", "b", "d"]), false),
        ids(&["a", "b", "d"])
    );
}

#[test]
fn new_download_opens_the_picker_only_for_one_address_that_is_not_a_file() {
    use super::add_opens_picker;
    use crate::model::{AddRequest, DownloadKind};
    let request = |url: &str, kind: DownloadKind| AddRequest {
        url: url.into(),
        kind,
        ..AddRequest::default()
    };
    let page = request("https://example.com/watch?v=1", DownloadKind::Auto);
    let file = request("https://example.com/setup.zip", DownloadKind::Auto);
    assert!(add_opens_picker(std::slice::from_ref(&page)));
    assert!(add_opens_picker(&[request(
        "https://example.com/a.zip",
        DownloadKind::Video
    )]));
    assert!(!add_opens_picker(std::slice::from_ref(&file)));
    assert!(!add_opens_picker(&[request(
        "https://example.com/page",
        DownloadKind::File
    )]));
    assert!(!add_opens_picker(&[page, file]));
    assert!(!add_opens_picker(&[]));
}

#[test]
fn an_automatic_address_opens_the_picker_when_the_engine_takes_it_for_media() {
    use super::direct_file_request;
    use crate::model::{AddRequest, DownloadKind, TransferControl};
    use crate::network::NetworkGovernor;
    use crate::test_http::{Config, Document, Server};
    use crate::transfer::prepare_auto;
    // Each address, the content type its server answers with and whether the engine takes
    // it for media.
    let addresses = [
        (
            "/pub/linux/kernel/v1.0/linux-1.0.tar.xz",
            "application/x-xz",
            false,
        ),
        (
            "/pool/tool_1.2-3_amd64.deb",
            "application/vnd.debian.binary-package",
            false,
        ),
        ("/pool/tool-1.2.x86_64.rpm", "application/x-rpm", false),
        ("/images/firmware.bin", "application/octet-stream", false),
        ("/dumps/db.sql.zst", "application/zstd", false),
        ("/dumps/db.tar.bz2", "application/x-bzip2", false),
        ("/setup.zip", "application/zip", false),
        ("/clip.mp4?token=abc", "video/mp4", false),
        ("/watch?v=abc123", "text/html; charset=utf-8", true),
        ("/video/12345", "text/html", true),
        ("/index.html", "text/html", true),
        ("/watch.php?v=1", "text/html", true),
        ("/default.aspx", "text/html", true),
        ("/@john.doe", "text/html", true),
        ("/details/foo.bar", "text/html", true),
        ("/u/jane.smith", "text/html", true),
        ("/live/master.m3u8", "application/vnd.apple.mpegurl", true),
        ("/stream/manifest.mpd", "application/dash+xml", true),
    ];
    let server = Server::start(Config {
        documents: addresses
            .iter()
            .map(|(path, content_type, _)| Document {
                path: (*path).into(),
                status: 200,
                headers: vec![format!("Content-Type: {content_type}")],
                body: b"x".to_vec(),
                unframed: false,
            })
            .collect(),
        ..Config::default()
    });
    let auto = |url: String| AddRequest {
        url,
        kind: DownloadKind::Auto,
        ..AddRequest::default()
    };
    for (path, _, media) in addresses {
        let request = auto(server.url(path));
        let engine = prepare_auto(
            &request,
            &TransferControl::default(),
            &NetworkGovernor::new(4),
        )
        .unwrap()
        .0;
        assert_eq!(engine, media, "the engine's decision for {path}");
        assert_eq!(
            !direct_file_request(&request),
            engine,
            "New download's decision for {path}"
        );
    }
    // An FTP address is a file for both without a request being made.
    let ftp = auto("ftp://files.example/pub/README".into());
    assert!(direct_file_request(&ftp));
    assert!(
        !prepare_auto(&ftp, &TransferControl::default(), &NetworkGovernor::new(4))
            .unwrap()
            .0
    );
}

#[test]
fn the_pause_button_answers_to_the_keys_of_its_other_labels() {
    use super::pause_key_clicks;
    let tr = ["Durakla&t", "&Sürdür", "Durakla&t / Sürdür"];
    // Showing Resume: T (Pause) clicks; S is the dialog manager's.
    assert!(pause_key_clicks("&Sürdür", &tr, 't'));
    assert!(pause_key_clicks("&Sürdür", &tr, 'T'));
    assert!(!pause_key_clicks("&Sürdür", &tr, 's'));
    // Showing Pause: S (Resume) clicks, T does not.
    assert!(pause_key_clicks("Durakla&t", &tr, 'S'));
    assert!(!pause_key_clicks("Durakla&t", &tr, 't'));
    assert!(!pause_key_clicks("Durakla&t", &tr, 'k'));
    let en = ["&Pause", "&Resume", "&Pause / Resume"];
    assert!(pause_key_clicks("&Pause / Resume", &en, 'r'));
    assert!(!pause_key_clicks("&Pause / Resume", &en, 'p'));
    assert!(!pause_key_clicks("&Resume", &en, 'x'));
}

#[test]
fn new_downloads_ok_label_reads_the_links_box_as_ok_does() {
    use super::add_links_open_picker;
    use crate::model::DownloadKind::{Auto, File, Video};
    let page = "https://example.com/watch?v=1";
    assert!(add_links_open_picker(page, Auto));
    // The same address twice is one download.
    assert!(add_links_open_picker(
        &format!("{page}\r\n\r\n {page} "),
        Auto
    ));
    // An address inside other text is found, as OK finds it.
    assert!(add_links_open_picker(&format!("see {page} here"), Auto));
    assert!(!add_links_open_picker(page, File));
    assert!(add_links_open_picker(
        "https://example.com/setup.zip",
        Video
    ));
    assert!(!add_links_open_picker(
        "https://example.com/setup.zip",
        Auto
    ));
    assert!(!add_links_open_picker(
        &format!("{page}\r\nhttps://example.com/watch?v=2"),
        Auto
    ));
    assert!(!add_links_open_picker("not a link", Auto));
    assert!(!add_links_open_picker("", Auto));
}

#[test]
fn modern_field_labels_drop_a_trailing_colon_only() {
    use super::field_label;
    assert_eq!(field_label("Arayüz düzeyi:"), "Arayüz düzeyi");
    assert_eq!(
        field_label("Niveau de l'interface :"),
        "Niveau de l'interface"
    );
    assert_eq!(field_label("Niveau\u{a0}:"), "Niveau");
    assert_eq!(field_label("Başlangıç (SS:DD):"), "Başlangıç (SS:DD)");
    assert_eq!(field_label("المستوى:"), "المستوى");
    assert_eq!(field_label("http://host:8080"), "http://host:8080");
    assert_eq!(field_label("Video"), "Video");
    assert_eq!(field_label(""), "");
}

#[test]
fn settings_fit_a_1080p_screen_at_150_percent_with_the_taskbar() {
    use super::{scale, settings_logical_height, SETTINGS_FRAME};
    // 1080 px less the 48 epx taskbar at 144 dpi.
    let work_area = 1080 - scale(48, 144);
    for modern in [false, true] {
        for simple in [false, true] {
            let window = scale(
                settings_logical_height(modern, simple) + SETTINGS_FRAME,
                144,
            );
            assert!(
                window <= work_area,
                "modern={modern} simple={simple}: {window}"
            );
        }
    }
}

#[test]
fn the_basic_level_has_no_job_log_tab_as_it_has_no_job_log_command() {
    use super::{job_tab_pages, main_command_visible, UiMode, ID_JOB_LOG, JOB_LOG_PAGE};
    assert!(!main_command_visible(UiMode::Simple, false, ID_JOB_LOG));
    assert_eq!(job_tab_pages(UiMode::Simple), [0, 2]);
    assert!(!job_tab_pages(UiMode::Simple).contains(&JOB_LOG_PAGE));
    assert_eq!(job_tab_pages(UiMode::Advanced), [0, 1, 2]);
}

#[test]
fn the_pause_label_names_both_verbs_for_a_mixed_selection() {
    use super::{pause_verb, PauseVerb};
    use crate::model::JobState;
    let running = sample_job("r", JobState::Downloading);
    let paused = sample_job("p", JobState::Paused);
    let failed = sample_job("f", JobState::Failed);
    let done = sample_job("d", JobState::Completed);
    assert_eq!(pause_verb(&[&running]), PauseVerb::Pause);
    assert_eq!(pause_verb(&[&paused, &failed]), PauseVerb::Resume);
    assert_eq!(pause_verb(&[&paused, &running]), PauseVerb::Both);
    // A finished job counts for neither verb.
    assert_eq!(pause_verb(&[&done, &paused]), PauseVerb::Resume);
    assert_eq!(pause_verb(&[&done]), PauseVerb::Pause);
    assert_eq!(pause_verb(&[]), PauseVerb::Pause);
}

#[test]
fn a_header_click_goes_ascending_descending_then_back_to_the_queue() {
    use super::next_sort;
    assert_eq!(next_sort(None, 3), Some((3, true)));
    assert_eq!(next_sort(Some((3, true)), 3), Some((3, false)));
    assert_eq!(next_sort(Some((3, false)), 3), None);
    assert_eq!(next_sort(Some((3, false)), 1), Some((1, true)));
}

#[test]
fn stored_hidden_columns_never_hide_the_name_or_the_state() {
    use super::visible_columns;
    assert_eq!(visible_columns(&[]), [0, 1, 2, 3, 4, 5]);
    let hidden = [
        "name".to_string(),
        "state".into(),
        "speed".into(),
        "unknown".into(),
    ];
    assert_eq!(visible_columns(&hidden), [0, 1, 2, 4, 5]);
}

#[test]
fn search_folds_dotted_and_dotless_i_together() {
    let key = super::search_key;
    // A capital I of an English file name is found by the plain letter.
    assert!(key("IMG_0001.JPG").contains(&key("img")));
    assert!(key("Installer.exe").contains(&key("install")));
    // Turkish capitals and lower-case forms still find each other.
    assert!(key("IŞIK.txt").contains(&key("ışık")));
    assert!(key("İstanbul.pdf").contains(&key("istanbul")));
    assert!(key("istanbul.pdf").contains(&key("İSTANBUL")));
    assert!(!key("Notes.txt").contains(&key("video")));
}

#[test]
fn extract_urls_reads_internet_shortcut_files() {
    let shortcut = "[InternetShortcut]\r\nURL=https://example.com/a.zip?x=1\r\nIconIndex=0\r\n";
    assert_eq!(
        super::extract_urls(shortcut),
        ["https://example.com/a.zip?x=1"]
    );
    // A link that merely carries another link in its query stays whole.
    assert_eq!(
        super::extract_urls("see https://a.example/r?u=https://b.example/"),
        ["https://a.example/r?u=https://b.example/"]
    );
}

#[test]
fn tray_commands_that_open_a_dialog_wait_for_the_open_modal() {
    use super::{
        tray_command_runs_under_modal, ID_BATCH, ID_EXIT, ID_SETTINGS, ID_TRAY_ADD,
        ID_TRAY_CLIPBOARD, ID_TRAY_PAUSE, ID_TRAY_SPEED_CUSTOM,
    };
    for id in [
        ID_SETTINGS,
        ID_TRAY_ADD,
        ID_TRAY_CLIPBOARD,
        ID_BATCH,
        ID_TRAY_SPEED_CUSTOM,
    ] {
        assert!(!tray_command_runs_under_modal(id), "{id} opens a dialog");
    }
    assert!(tray_command_runs_under_modal(ID_TRAY_PAUSE));
    assert!(tray_command_runs_under_modal(ID_EXIT));
}

/// One item of a menu.
struct Entry {
    id: i32,
    separator: bool,
    grayed: bool,
    checked: bool,
    submenu: super::HMENU,
    bitmap: bool,
}

/// The items of `menu`, top level only.
unsafe fn entries(menu: super::HMENU) -> Vec<Entry> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetMenuItemCount, GetMenuItemInfoW, MENUITEMINFOW, MFS_CHECKED, MFS_GRAYED, MFT_SEPARATOR,
        MIIM_BITMAP, MIIM_FTYPE, MIIM_ID, MIIM_STATE, MIIM_SUBMENU,
    };
    (0..GetMenuItemCount(menu))
        .map(|index| {
            let mut info: MENUITEMINFOW = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MENUITEMINFOW>() as u32;
            info.fMask = MIIM_BITMAP | MIIM_FTYPE | MIIM_ID | MIIM_STATE | MIIM_SUBMENU;
            assert_ne!(GetMenuItemInfoW(menu, index as u32, 1, &mut info), 0);
            Entry {
                id: info.wID as i32,
                separator: info.fType & MFT_SEPARATOR != 0,
                grayed: info.fState & MFS_GRAYED != 0,
                checked: info.fState & MFS_CHECKED != 0,
                submenu: info.hSubMenu,
                bitmap: !info.hbmpItem.is_null(),
            }
        })
        .collect()
}

#[test]
fn the_modern_tray_menu_has_a_glyph_on_each_command_without_a_check_and_classic_has_none() {
    use super::{tray_menu, tray_menu_glyphs, ID_TRAY_QUIET, ID_TRAY_SHUTDOWN, TRAY_MENU_GLYPHS};
    use windows_sys::Win32::Graphics::Gdi::DeleteObject;
    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyMenu;

    for language in ["tr", "en"] {
        crate::i18n::with_language(language, || {
            for in_modern in [false, true] {
                for dpi in [96, 144] {
                    super::set_modern(in_modern);
                    let context = format!("{language} modern={in_modern} dpi={dpi}");
                    unsafe {
                        let menu =
                            tray_menu(&crate::model::Settings::default(), None, false, false);
                        let bitmaps = tray_menu_glyphs(menu, std::ptr::null_mut(), dpi);
                        let items = entries(menu);
                        // The checks, which carry their own mark, and the submenu's
                        // arrow leave the glyph column empty.
                        let glyph = |item: &Entry| {
                            in_modern
                                && !item.separator
                                && item.submenu.is_null()
                                && item.id != ID_TRAY_SHUTDOWN
                                && item.id != ID_TRAY_QUIET
                        };
                        for item in &items {
                            assert_eq!(item.bitmap, glyph(item), "{context}: command {}", item.id);
                        }
                        assert_eq!(
                            bitmaps.len(),
                            items.iter().filter(|item| glyph(item)).count(),
                            "{context}"
                        );
                        // A glyph is 16 epx at the scale the menu opens at.
                        for &bitmap in &bitmaps {
                            let mut info: windows_sys::Win32::Graphics::Gdi::BITMAP =
                                std::mem::zeroed();
                            windows_sys::Win32::Graphics::Gdi::GetObjectW(
                                bitmap as _,
                                std::mem::size_of_val(&info) as i32,
                                (&mut info as *mut windows_sys::Win32::Graphics::Gdi::BITMAP)
                                    .cast(),
                            );
                            let size = super::scale(16, dpi);
                            assert_eq!((info.bmWidth, info.bmHeight), (size, size), "{context}");
                        }
                        // Each command of the table is in the menu, but for the update
                        // one that is not on offer.
                        for (id, _) in TRAY_MENU_GLYPHS {
                            let listed = items.iter().any(|item| item.id == id);
                            assert!(
                                listed || id == super::ID_INSTALL_UPDATE,
                                "{context}: command {id} has a glyph but no item"
                            );
                        }
                        DestroyMenu(menu);
                        for bitmap in bitmaps {
                            DeleteObject(bitmap as _);
                        }
                    }
                }
            }
        });
    }
}

/// The menu under `menu` that lists the columns.
unsafe fn columns_menu(menu: super::HMENU) -> Option<super::HMENU> {
    let items = entries(menu);
    if items.iter().any(|item| item.id == super::ID_COLUMN_BASE) {
        return Some(menu);
    }
    items
        .iter()
        .filter(|item| !item.submenu.is_null())
        .find_map(|item| columns_menu(item.submenu))
}

#[test]
fn the_modern_column_menus_set_the_columns_that_stay_apart_from_the_ones_that_switch() {
    use super::{column_fixed, column_menu, create_main_menu, ID_COLUMN_BASE, MAIN_COLUMNS};
    use crate::model::UiMode;
    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyMenu;

    let shown = [0usize, 1, 2, 4];
    for language in ["tr", "en"] {
        crate::i18n::with_language(language, || unsafe {
            // The header's menu in both themes, and the View menu that only Modern has.
            for in_modern in [false, true] {
                super::set_modern(in_modern);
                let header = column_menu(&shown);
                let main = create_main_menu(UiMode::Advanced, false, None);
                let view = columns_menu(main);
                assert_eq!(
                    view.is_some(),
                    in_modern,
                    "{language}: the View menu is Modern's"
                );
                for menu in std::iter::once(header).chain(view) {
                    let items = entries(menu);
                    let context = format!("{language} modern={in_modern}");
                    let columns: Vec<_> = items.iter().filter(|item| !item.separator).collect();
                    assert_eq!(columns.len(), MAIN_COLUMNS.len(), "{context}");
                    let separators: Vec<_> = items
                        .iter()
                        .enumerate()
                        .filter(|(_, item)| item.separator)
                        .map(|(position, _)| position)
                        .collect();
                    // Modern's header menu and View menu set the always-shown columns
                    // apart; Classic's header menu is one list.
                    let apart = (0..MAIN_COLUMNS.len()).filter(|&c| column_fixed(c)).count();
                    assert_eq!(
                        separators,
                        if in_modern { vec![apart] } else { vec![] },
                        "{context}"
                    );
                    for (index, column) in columns.iter().enumerate() {
                        assert_eq!(column.id, ID_COLUMN_BASE + index as i32, "{context}");
                    }
                }
                // The header's menu is built with its states.
                let items = entries(header);
                for (index, column) in items.iter().filter(|item| !item.separator).enumerate() {
                    let context = format!("{language} modern={in_modern} column {index}");
                    assert_eq!(column.grayed, column_fixed(index), "{context}");
                    assert_eq!(column.checked, shown.contains(&index), "{context}");
                }
                DestroyMenu(header);
                DestroyMenu(main);
            }
        });
    }
}

#[test]
fn the_media_tools_report_names_no_program_behind_a_component_in_any_language() {
    use crate::model::{ToolInfo, ToolProgress};
    let versions = [
        ("yt-dlp", "2026.03.17"),
        (
            "FFmpeg",
            "ffmpeg version n9.0-12-gabcdef Copyright (c) 2000-2026 the FFmpeg developers",
        ),
        (
            "ffprobe",
            "ffprobe version n9.0-12-gabcdef Copyright (c) 2000-2026 the FFmpeg developers",
        ),
        (
            "Deno",
            "deno 2.5.6 (stable, release, x86_64-pc-windows-msvc)",
        ),
    ];
    let tools: Vec<_> = versions
        .iter()
        .map(|(name, version)| ToolInfo {
            name: (*name).into(),
            installed: true,
            version: (*version).into(),
            path: std::path::PathBuf::from(format!(r"C:\data\tools\versions\1\{name}\{name}.exe")),
        })
        .collect();
    let progress = ToolProgress {
        name: "FFmpeg".into(),
        message: "Downloading yt-dlp.exe and deno".into(),
        downloaded: 10,
        total: Some(20),
    };
    let folder = std::path::Path::new(r"C:\data\tools");
    for info in crate::i18n::LANGUAGES.iter() {
        crate::i18n::with_language(info.code, || {
            let report = super::tools_report(&tools, Some(&progress), folder);
            let lower = report.to_lowercase();
            for name in ["ffmpeg", "ffprobe", "yt-dlp", "deno"] {
                assert!(!lower.contains(name), "{}: {name} in {report}", info.code);
            }
            for (name, _) in versions {
                assert!(
                    report.contains(&format!("{}\r\n  ", crate::tools::component_title(name))),
                    "{}: {name} is named by what it does: {report}",
                    info.code
                );
            }
            assert_eq!(
                report.matches(r"C:\data\tools").count(),
                4,
                "{}: each component names the folder that holds them: {report}",
                info.code
            );
            for (version, lines) in [("2026.03.17", 1), ("n9.0-12-gabcdef", 2), ("2.5.6", 1)] {
                assert_eq!(
                    report.matches(&format!("{version}\r\n")).count(),
                    lines,
                    "{}: the version line holds the version alone: {report}",
                    info.code
                );
            }
            for banner_text in ["Copyright", "developers", "version"] {
                assert!(
                    !report.contains(banner_text),
                    "{}: {banner_text} of the banner in {report}",
                    info.code
                );
            }
        });
    }
}

#[test]
fn the_message_about_opened_refresh_pages_is_worded_by_count_in_every_language() {
    crate::i18n::assert_worded_by_count(super::refresh_pages_text);
    for (language, start) in [
        ("en", "3 source refresh pages were opened. "),
        ("pl", "Otwarte strony odświeżania źródła: 3. "),
        ("es", "Se han abierto 3 páginas "),
        ("zh", "已打开 3 个"),
    ] {
        let several = crate::i18n::with_language(language, || super::refresh_pages_text(3));
        assert!(several.starts_with(start), "{language}: {several}");
    }
}

#[test]
fn the_question_about_duplicate_addresses_is_worded_for_one_and_for_several_in_every_language() {
    crate::i18n::with_language("en", || {
        assert_eq!(
            super::duplicate_addresses_text(1),
            "This address is already in the download list.\n\nUse the existing job, or download a new copy?"
        );
        assert_eq!(
            super::duplicate_addresses_text(3),
            "3 addresses are already in the download list.\n\nUse the existing jobs, or download new copies?"
        );
    });
    for info in crate::i18n::LANGUAGES.iter() {
        crate::i18n::with_language(info.code, || {
            let (one, several) = (
                super::duplicate_addresses_text(1),
                super::duplicate_addresses_text(3),
            );
            for text in [&one, &several] {
                assert!(
                    !text.contains(['(', '{']),
                    "{}: an ending in parentheses or an unfilled placeholder in {text}",
                    info.code
                );
            }
            assert!(
                !one.contains(|c: char| c.is_ascii_digit()),
                "{}: a single address needs no count: {one}",
                info.code
            );
            assert!(
                several.contains('3'),
                "{}: several addresses state how many: {several}",
                info.code
            );
        });
    }
}

#[test]
fn the_media_tools_report_keeps_the_profile_folder_and_hides_the_programs_below_it() {
    use crate::model::ToolProgress;
    let folder = std::path::Path::new(r"C:\Users\Deno\AppData\Local\SSDownload\tools");
    let progress = ToolProgress {
        name: "yt-dlp".into(),
        message: format!(
            r"Verifying {}\.staging-3\yt-dlp\yt-dlp.exe",
            folder.display()
        ),
        downloaded: 10,
        total: Some(20),
    };
    let report =
        crate::i18n::with_language("en", || super::tools_report(&[], Some(&progress), folder));
    assert!(
        report.contains(&format!(
            r"Verifying {}\.staging-3\media-component\media-component.exe",
            folder.display()
        )),
        "{report}"
    );
    assert_eq!(report.to_lowercase().matches("deno").count(), 1, "{report}");
}

#[test]
fn subtitle_default_prefers_original_captions_and_does_not_force_live_captions() {
    let captions = [track("aa", true), track("tr", true), track("tr-orig", true)];
    let default = subtitle_default_index(&captions, false);
    let selected: Vec<_> = captions
        .iter()
        .enumerate()
        .filter(|(index, track)| {
            subtitle_default_selected(false, &[], track, default == Some(*index))
        })
        .map(|(index, _)| index)
        .collect();
    assert_eq!(selected, [2]);
    assert_eq!(subtitle_default_index(&captions, true), None);
    let manual = [track("en", false), track("tr-orig", true)];
    assert_eq!(subtitle_default_index(&manual, false), Some(0));
    assert_eq!(subtitle_default_index(&[], false), None);
    let explicit = vec![SubtitleSelection {
        language: "aa".into(),
        automatic: true,
    }];
    assert!(subtitle_default_selected(
        false,
        &explicit,
        &captions[0],
        false
    ));
}

#[test]
fn subtitle_default_preselects_one_track_and_respects_explicit_choices() {
    let first = track("tr", false);
    let second = track("en", false);
    let third = track("de", true);

    assert!(subtitle_default_selected(false, &[], &first, true));
    assert!(!subtitle_default_selected(false, &[], &second, false));
    assert!(!subtitle_default_selected(false, &[], &third, false));

    assert!(!subtitle_default_selected(true, &[], &first, true));

    let previous = vec![SubtitleSelection {
        language: "en".into(),
        automatic: false,
    }];
    assert!(!subtitle_default_selected(false, &previous, &first, true));
    assert!(subtitle_default_selected(false, &previous, &second, false));
    assert!(!subtitle_default_selected(false, &previous, &third, false));
}

#[test]
fn the_texts_that_state_a_count_are_worded_for_one_and_for_several_in_every_language() {
    use crate::i18n::assert_worded_by_count;
    use std::path::Path;

    let list = Path::new(r"C:\Users\me\list.txt");
    assert_worded_by_count(|count| super::addresses_exported_text(count, list));
    assert_worded_by_count(|count| super::failed_pages_note(count as u32, "no answer"));
    assert_worded_by_count(super::speed_limit_text);
    for info in crate::i18n::LANGUAGES.iter() {
        crate::i18n::with_language(info.code, || {
            for count in [1, 3] {
                assert!(
                    super::addresses_exported_text(count, list).contains(r"C:\Users\me\list.txt"),
                    "{}: the file is named",
                    info.code
                );
                assert!(
                    super::failed_pages_note(count as u32, "no answer").contains("no answer"),
                    "{}: the reason is given",
                    info.code
                );
            }
            assert_ne!(
                super::speed_limit_text(0),
                super::speed_limit_text(1),
                "{}: the overall limit has a caption of its own",
                info.code
            );
            assert_eq!(super::failed_pages_note(0, "x"), "");
        });
    }
    crate::i18n::with_language("en", || {
        assert_eq!(
            super::addresses_exported_text(1, list),
            r"1 address exported: C:\Users\me\list.txt"
        );
        assert_eq!(
            super::addresses_exported_text(2, list),
            r"2 addresses exported: C:\Users\me\list.txt"
        );
        assert_eq!(
            super::failed_pages_note(1, "no answer"),
            ", 1 page could not be fetched: no answer"
        );
        assert_eq!(
            super::speed_limit_text(1),
            "Speed limit for the selected download (KiB/s, 0 = global limit):"
        );
        assert_eq!(
            super::speed_limit_text(2),
            "Speed limit for the 2 selected downloads (KiB/s, 0 = global limit):"
        );
    });
}

mod dialogs;
mod main_window;
mod takeover;
mod wizard_tools;

mod window_placement {
    use super::on_private_desktop;
    use std::cell::Cell;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    /// Opens a top-level window that is not shown, handled by `proc`, and runs `body` on it.
    unsafe fn with_hidden_window(
        proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
        body: impl FnOnce(HWND),
    ) {
        let instance = GetModuleHandleW(null());
        let class = super::super::wide(&format!("SsdPlacementProbe{}", proc as usize));
        let registration = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
            hIconSm: null_mut(),
        };
        assert!(
            RegisterClassExW(&registration) != 0 || GetLastError() == ERROR_CLASS_ALREADY_EXISTS,
            "the class is registered"
        );
        let window = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            800,
            600,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        assert!(!window.is_null(), "the window is created");
        body(window);
        DestroyWindow(window);
    }

    /// A window procedure that notes a show the way the main window's procedure does; the
    /// window data holds the flag it sets.
    unsafe extern "system" fn noting_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let shown = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Cell<bool>;
        if msg == WM_WINDOWPOSCHANGED && !shown.is_null() {
            super::super::track_shown(&*shown, lparam);
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    unsafe fn flag_in(window: HWND, shown: &Cell<bool>) {
        SetWindowLongPtrW(window, GWLP_USERDATA, shown as *const _ as isize);
    }

    #[test]
    fn a_saved_placement_is_handed_over_in_workspace_coordinates() {
        let normal = super::super::placement_for([200, 150, 900, 600, 0]);
        let maximized = super::super::placement_for([200, 150, 900, 600, 1]);
        for placement in [&normal, &maximized] {
            let rect = placement.rcNormalPosition;
            assert_eq!(
                (rect.left, rect.top, rect.right, rect.bottom),
                (200, 150, 900, 600),
                "the saved rectangle is workspace coordinates, which SetWindowPlacement converts"
            );
            assert_eq!(placement.length as usize, size_of::<WINDOWPLACEMENT>());
        }
        assert_eq!(normal.showCmd, SW_SHOWNORMAL as u32);
        assert_eq!(maximized.showCmd, SW_SHOWMAXIMIZED as u32);
    }

    #[test]
    fn a_window_counts_as_shown_however_it_is_shown() {
        on_private_desktop(|| unsafe {
            for (name, command) in [
                ("SW_SHOW", SW_SHOW),
                ("SW_SHOWNORMAL", SW_SHOWNORMAL),
                ("SW_SHOWNOACTIVATE", SW_SHOWNOACTIVATE),
                ("SW_SHOWMAXIMIZED", SW_SHOWMAXIMIZED),
                ("SW_MAXIMIZE", SW_MAXIMIZE),
            ] {
                with_hidden_window(noting_proc, |window| {
                    let shown = Cell::new(false);
                    flag_in(window, &shown);
                    SetWindowPos(
                        window,
                        null_mut(),
                        10,
                        10,
                        700,
                        500,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    ShowWindow(window, SW_HIDE);
                    assert!(
                        !shown.get(),
                        "{name}: moving or hiding a hidden window shows nothing"
                    );
                    ShowWindow(window, command);
                    assert!(shown.get(), "{name}: the window is shown");
                });
            }
        });
    }

    /// A window procedure that answers the first move of its window by growing it, as the main
    /// window answers `WM_DPICHANGED` when it reaches a monitor with a larger scale. The window
    /// data is not zero until then.
    unsafe extern "system" fn growing_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_WINDOWPOSCHANGED && GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0 {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let place = &*(lparam as *const WINDOWPOS);
            SetWindowPos(
                hwnd,
                null_mut(),
                place.x,
                place.y,
                place.cx * 3 / 2,
                place.cy * 3 / 2,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    #[test]
    fn a_window_saved_on_a_monitor_of_another_scale_opens_as_large_as_it_was() {
        on_private_desktop(|| unsafe {
            use super::super::{placement_to_save, show_window};

            for saved in [[200, 150, 900, 600, 0], [200, 150, 900, 600, 1]] {
                with_hidden_window(growing_proc, |window| {
                    SetWindowLongPtrW(window, GWLP_USERDATA, 1);
                    show_window(window, &Cell::new(Some(saved)));
                    assert_ne!(IsWindowVisible(window), 0);
                    assert_eq!(placement_to_save(window, true), Some(saved));
                });
            }
        });
    }

    #[test]
    fn a_hidden_window_opens_as_saved_on_its_first_show_only() {
        on_private_desktop(|| unsafe {
            use super::super::{placement_to_save, show_window};

            let normal = [200, 150, 900, 600, 0];
            let maximized = [200, 150, 900, 600, 1];
            with_hidden_window(noting_proc, |window| {
                let shown = Cell::new(false);
                flag_in(window, &shown);
                let first_show = Cell::new(Some(normal));
                assert_eq!(
                    placement_to_save(window, shown.get()),
                    None,
                    "a window that started hidden has nothing of the user's to save"
                );
                show_window(window, &first_show);
                assert_ne!(
                    IsWindowVisible(window),
                    0,
                    "the first show shows the window"
                );
                assert_eq!(
                    first_show.get(),
                    None,
                    "the saved placement is applied once"
                );
                assert!(shown.get(), "the show is noted");
                assert_eq!(placement_to_save(window, shown.get()), Some(normal));
                let mut rect = std::mem::zeroed();
                GetWindowRect(window, &mut rect);
                assert_eq!((rect.right - rect.left, rect.bottom - rect.top), (700, 450));

                // The user moves the window and it goes back to the tray: the next show
                // keeps it where it is.
                ShowWindow(window, SW_HIDE);
                SetWindowPos(
                    window,
                    null_mut(),
                    300,
                    250,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                show_window(window, &first_show);
                GetWindowRect(window, &mut rect);
                assert_eq!(
                    (rect.left, rect.top),
                    (300, 250),
                    "later shows keep the place"
                );
            });
            with_hidden_window(noting_proc, |window| {
                let shown = Cell::new(false);
                flag_in(window, &shown);
                show_window(window, &Cell::new(Some(maximized)));
                assert_ne!(IsZoomed(window), 0, "the saved maximized state is applied");
                assert!(shown.get(), "a window shown maximized is noted as shown");
                assert_eq!(
                    placement_to_save(window, shown.get()),
                    Some(maximized),
                    "the restored rectangle stays the saved one"
                );
            });
            with_hidden_window(noting_proc, |window| {
                show_window(window, &Cell::new(None));
                assert_ne!(
                    IsWindowVisible(window),
                    0,
                    "without a saved placement the window is shown where it is"
                );
            });
        });
    }
}

#[test]
fn dialog_labels_draw_an_ampersand_as_text() {
    on_private_desktop(|| {
        use super::{control, dialog_label, SS_NOPREFIX};
        use std::ptr::null_mut;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, GetWindowLongPtrW, GWL_STYLE, WS_POPUP,
        };

        unsafe {
            let parent = control(null_mut(), "STATIC", "", WS_POPUP, 0, 0);
            assert!(!parent.is_null(), "the hidden parent window is created");
            let label = dialog_label(parent, null_mut(), "Tom & Jerry.mp4", 7);
            let style = GetWindowLongPtrW(label, GWL_STYLE) as u32;
            DestroyWindow(parent);
            assert_ne!(
                style & SS_NOPREFIX,
                0,
                "a label without SS_NOPREFIX draws \"Tom  Jerry.mp4\""
            );
        }
    });
}

#[test]
fn the_scroll_keys_reach_the_page_unless_a_field_uses_the_arrows() {
    on_private_desktop(|| {
        use super::{control, wants_arrows, BS_PUSHBUTTON, VK_DOWN};
        use std::ptr::null_mut;
        use windows_sys::Win32::UI::Controls::{
            InitCommonControlsEx, ICC_TAB_CLASSES, INITCOMMONCONTROLSEX,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, MSG, WM_KEYDOWN, WS_CHILD, WS_POPUP,
        };

        unsafe {
            let common = INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_TAB_CLASSES,
            };
            assert_ne!(InitCommonControlsEx(&common), 0);
            let parent = control(null_mut(), "STATIC", "", WS_POPUP, 0, 0);
            let edit = control(parent, "EDIT", "", WS_CHILD, 0, 1);
            let tabs = control(parent, "SysTabControl32", "", WS_CHILD, 0, 2);
            assert!(!tabs.is_null(), "the tab strip is created");
            let button = control(
                parent,
                "BUTTON",
                "OK",
                WS_CHILD | BS_PUSHBUTTON as u32,
                0,
                3,
            );
            let down = |hwnd| MSG {
                hwnd,
                message: WM_KEYDOWN,
                wParam: VK_DOWN as usize,
                lParam: 1,
                ..std::mem::zeroed()
            };
            let (edit_keeps, tabs_keep, button_keeps) = (
                wants_arrows(&down(edit)),
                wants_arrows(&down(tabs)),
                wants_arrows(&down(button)),
            );
            DestroyWindow(parent);
            assert!(edit_keeps, "a text field moves its caret with the arrows");
            assert!(!tabs_keep, "the tab strip leaves the arrows to the page");
            assert!(!button_keeps, "a button leaves the arrows to the page");
        }
    });
}

/// A dialog of `kind` created the way the app creates one, in Modern and
/// hidden, for a profile of its own. `close_test_dialog` releases it.
unsafe fn modern_test_dialog(
    kind: super::DialogKind,
    width: i32,
    height: i32,
) -> (*mut super::DialogUi, super::HWND, std::path::PathBuf) {
    theme_test_dialog(true, kind, width, height)
}

/// `modern_test_dialog` in Modern when `in_modern` is true, else in Classic.
/// Only on a private desktop (`on_private_desktop`): a refresh can show
/// the dialog, and it must never reach the user's screen or keys.
unsafe fn theme_test_dialog(
    in_modern: bool,
    kind: super::DialogKind,
    width: i32,
    height: i32,
) -> (*mut super::DialogUi, super::HWND, std::path::PathBuf) {
    use super::*;
    assert!(
        current_desktop_name().starts_with("ssdownload-test-"),
        "test dialogs are created on a private desktop"
    );
    set_modern(in_modern);
    register_classes().unwrap();
    let root = std::env::temp_dir().join(format!("ssdownload-gui-test-{}", uuid::Uuid::new_v4()));
    let app = App::open(crate::paths::AppPaths::new(root.clone()).unwrap()).unwrap();
    let (raw, hwnd) = create_dialog(
        null_mut(),
        app,
        DialogRequest {
            title: "test",
            width,
            height,
            kind,
            origin: None,
            launch: None,
            modeless: false,
        },
    )
    .unwrap();
    (raw, hwnd, root)
}

unsafe fn close_test_dialog(
    raw: *mut super::DialogUi,
    hwnd: super::HWND,
    root: std::path::PathBuf,
) {
    super::DestroyWindow(hwnd);
    drop(Box::from_raw(raw));
    for _ in 0..10 {
        if std::fs::remove_dir_all(&root).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// The ids of a window's shown tab stops in the order Tab walks them.
unsafe fn tab_walk(window: super::HWND) -> Vec<i32> {
    use super::*;
    let mut ids = Vec::new();
    let mut child = GetWindow(window, GW_CHILD);
    while !child.is_null() {
        let style = GetWindowLongW(child, GWL_STYLE) as u32;
        if style & WS_TABSTOP != 0 && style & WS_VISIBLE != 0 {
            ids.push(GetDlgCtrlID(child));
        }
        child = GetWindow(child, GW_HWNDNEXT);
    }
    ids
}

unsafe fn window_height(window: super::HWND) -> i32 {
    let mut frame: super::RECT = std::mem::zeroed();
    super::GetWindowRect(window, &mut frame);
    frame.bottom - frame.top
}

#[test]
fn modern_s_speed_limit_grows_by_the_lines_its_label_wraps_to() {
    on_private_desktop(|| {
        use super::*;
        unsafe {
            // Narrow enough that the label wraps in every language.
            let height = one_field_height(1) + SETTINGS_FRAME + 3;
            let (raw, hwnd, root) = modern_test_dialog(
                DialogKind::Speed(SpeedFields {
                    ids: Vec::new(),
                    initial: 0,
                    edit: null_mut(),
                    label_lines: 1,
                }),
                240,
                height,
            );
            let lines = match &(*raw).kind {
                DialogKind::Speed(f) => f.label_lines,
                _ => 0,
            };
            let (outer, design) = (window_height(hwnd), (*raw).design.1);
            close_test_dialog(raw, hwnd, root);
            assert!(lines > 1, "{lines} lines");
            assert_eq!(outer, height + (lines - 1) * ADD_LABEL);
            assert_eq!(design, height + (lines - 1) * ADD_LABEL);
        }
    });
}

/// A media picker that has not inspected its page yet.
fn blank_picker() -> super::DialogKind {
    use super::*;
    DialogKind::Media(Box::new(MediaFields {
        base: AddRequest::default(),
        subtitle_none: false,
        session_consent: None,
        summary: null_mut(),
        name: null_mut(),
        kind: null_mut(),
        kind_values: Vec::new(),
        mkv_for_mp4: false,
        format: null_mut(),
        audio: null_mut(),
        audio_tracks: null_mut(),
        subtitles: null_mut(),
        external_url: null_mut(),
        external_language: null_mut(),
        external_label: null_mut(),
        external_default: null_mut(),
        external_list: null_mut(),
        full_verification: null_mut(),
        embed_tags: null_mut(),
        playlist: null_mut(),
        renew_job: null_mut(),
        renew_restart: null_mut(),
        renew_ids: Vec::new(),
        video_formats: Vec::new(),
        audio_values: Vec::new(),
        info: MediaInfo::default(),
        size: null_mut(),
        subtitle_values: Vec::new(),
        external_values: Vec::new(),
        subtitle_gave_way: false,
        loaded_title: String::new(),
        populated: false,
        inspect_generation: 0,
        advanced: false,
        report_shown: false,
        report_error: None,
        host: String::new(),
        auto_queue: false,
        remember: null_mut(),
        from_start: null_mut(),
        from_start_offered: false,
        playlist_items: null_mut(),
        thumbnail: null_mut(),
        thumbnail_requested: false,
        prep_title: null_mut(),
        prep_detail: null_mut(),
        prep_bar: null_mut(),
        title_font: null_mut(),
        held: Vec::new(),
    }))
}

#[test]
fn modern_s_picker_fits_its_window_to_its_rows_and_tabs_in_their_order() {
    on_private_desktop(|| {
        use super::*;
        unsafe {
            // The window size below is the Modern one.
            set_modern(true);
            let (raw, hwnd, root) = modern_test_dialog(
                blank_picker(),
                MEDIA_WIDTH,
                media_window_height(MEDIA_HEIGHT, 420),
            );
            let closed = window_height(hwnd);
            SendMessageW(hwnd, WM_COMMAND, D_ADVANCED as usize, 0);
            let open = window_height(hwnd);
            let scrolls = (*raw).scroll_range.get();
            let mut work: RECT = zeroed();
            SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut work as *mut RECT).cast(), 0);
            let walk = tab_walk(hwnd);
            SendMessageW(hwnd, WM_COMMAND, D_ADVANCED as usize, 0);
            let closed_again = window_height(hwnd);
            let cue = playlist_field_proc(raw);
            close_test_dialog(raw, hwnd, root);
            // Modern draws the playlist field's hint itself.
            assert_eq!(cue, cue_proc as *const () as isize);
            assert!(
                open > closed,
                "the advanced rows grow the window: {closed} -> {open}"
            );
            assert_eq!(closed_again, closed);
            assert!(
                scrolls == 0 || open >= work.bottom - work.top,
                "the open picker scrolls {scrolls} px in a {open} px window"
            );
            let at = |id: i32| walk.iter().position(|&walked| walked == id);
            let before = |a: i32, b: i32| matches!((at(a), at(b)), (Some(a), Some(b)) if a < b);
            // The playlist row sits above the verification row, and Advanced
            // options at the start of the command bar.
            assert!(before(M_PLAYLIST, ID_MEDIA_FULL_VERIFICATION), "{walk:?}");
            assert!(before(D_ADVANCED, M_QUEUE), "{walk:?}");
            assert!(before(M_QUEUE, D_CANCEL), "{walk:?}");
        }
    });
}

#[test]
fn the_picker_names_the_file_from_the_media_title_when_the_browser_name_is_only_the_site() {
    on_private_desktop(|| {
        use super::*;
        unsafe {
            let (raw, hwnd, root) = modern_test_dialog(
                blank_picker(),
                MEDIA_WIDTH,
                media_window_height(MEDIA_HEIGHT, 420),
            );
            let analysed = MediaInfo {
                title: "Real Title".into(),
                extractor: "Generic".into(),
                webpage_url: "https://clips.example/watch".into(),
                ..Default::default()
            };
            let field = |suggested: &str, browser_handoff: bool| {
                let DialogKind::Media(f) = &mut (*raw).kind else {
                    panic!("a media picker");
                };
                f.base.filename = Some(suggested.into());
                f.session_consent = browser_handoff.then_some(false);
                populate_media(hwnd, f, &analysed, "");
                text(f.name)
            };
            let names = [
                field("Clips", true),
                field("Clips", false),
                field("Real Film (2011)", true),
            ];
            close_test_dialog(raw, hwnd, root);
            assert_eq!(names, ["Real Title.mp4", "Clips", "Real Film (2011)"]);
        }
    });
}

/// The analysis of a source that offers an MP4 and a taller Ogg video without naming codecs,
/// an audio track, and a format that reports neither codecs nor a size.
fn mp4_and_ogg_analysis() -> crate::model::MediaInfo {
    use crate::model::{MediaFormat, MediaInfo};
    let video = |id: &str, extension: &str, width: u32, height: u32| MediaFormat {
        id: id.into(),
        extension: extension.into(),
        width: Some(width),
        height: Some(height),
        ..Default::default()
    };
    MediaInfo {
        title: "Real Title".into(),
        extractor: "Generic".into(),
        formats: vec![
            video("0", "mp4", 320, 240),
            video("1", "ogv", 400, 304),
            MediaFormat {
                id: "audio".into(),
                video_codec: Some("none".into()),
                audio_codec: Some("mp3".into()),
                ..Default::default()
            },
            MediaFormat {
                id: "unsized".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

#[test]
fn the_picker_lists_each_video_quality_that_reports_a_size_even_without_codecs() {
    on_private_desktop(|| {
        use super::*;
        unsafe {
            let (raw, hwnd, root) = modern_test_dialog(
                blank_picker(),
                MEDIA_WIDTH,
                media_window_height(MEDIA_HEIGHT, 420),
            );
            let DialogKind::Media(f) = &mut (*raw).kind else {
                panic!("a media picker");
            };
            populate_media(hwnd, f, &mp4_and_ogg_analysis(), "");
            let listed: Vec<Option<String>> = f
                .video_formats
                .iter()
                .map(|format| format.as_ref().map(|format| format.id.clone()))
                .collect();
            let entries = SendMessageW(f.format, CB_GETCOUNT, 0, 0);
            close_test_dialog(raw, hwnd, root);
            // The automatic quality, then the taller quality first.
            assert_eq!(listed, [None, Some("1".into()), Some("0".into())]);
            assert_eq!(entries, 3);
        }
    });
}

#[test]
fn a_remembered_height_preselects_only_a_quality_the_chosen_container_can_hold() {
    on_private_desktop(|| {
        use super::*;
        unsafe {
            let (raw, hwnd, root) = modern_test_dialog(
                blank_picker(),
                MEDIA_WIDTH,
                media_window_height(MEDIA_HEIGHT, 420),
            );
            let DialogKind::Media(f) = &mut (*raw).kind else {
                panic!("a media picker");
            };
            let containers: Vec<Option<String>> =
                f.kind_values.iter().map(|(_, c)| c.clone()).collect();
            let mut preselected = |container: usize| {
                combo_select(f.kind, container as i32);
                f.base.max_height = Some(720);
                populate_media(hwnd, f, &mp4_and_ogg_analysis(), "");
                f.video_formats[combo_index(f.format) as usize]
                    .as_ref()
                    .map(|format| format.id.clone())
            };
            let mp4 = preselected(0);
            let mkv = preselected(1);
            close_test_dialog(raw, hwnd, root);
            assert_eq!(
                containers[..2],
                [Some("mp4".to_string()), Some("mkv".to_string())]
            );
            assert_eq!(mp4.as_deref(), Some("0"), "MP4 cannot hold the Ogg video");
            assert_eq!(mkv.as_deref(), Some("1"), "MKV holds the taller one");
        }
    });
}

#[test]
fn the_picker_names_the_page_it_analysed_when_that_is_not_the_address_it_was_opened_for() {
    on_private_desktop(|| {
        use super::*;
        unsafe {
            let (raw, hwnd, root) = modern_test_dialog(
                blank_picker(),
                MEDIA_WIDTH,
                media_window_height(MEDIA_HEIGHT, 420),
            );
            let summary = |analysed_url: Option<&str>| {
                let analysed = MediaInfo {
                    title: "Real Title".into(),
                    extractor: "Generic".into(),
                    analysed_url: analysed_url.map(Into::into),
                    ..Default::default()
                };
                let DialogKind::Media(f) = &mut (*raw).kind else {
                    panic!("a media picker");
                };
                crate::i18n::with_language("en", || {
                    populate_media(hwnd, f, &analysed, "");
                    text(f.summary)
                })
            };
            let own = summary(None);
            let page = summary(Some("https://clips.example/watch/7?token=SECRET#part"));
            close_test_dialog(raw, hwnd, root);
            assert!(!own.contains("Analyzed page"), "{own}");
            assert!(page.contains("Analyzed page: clips.example"), "{page}");
            assert!(
                !page.contains("SECRET") && !page.contains("/watch/7"),
                "only the host is shown: {page}"
            );
        }
    });
}

#[test]
fn modern_s_queue_manager_tabs_through_its_rows() {
    on_private_desktop(|| {
        use super::*;
        unsafe {
            set_modern(true);
            let (width, height) = form_window(QUEUES_WIDTH, QUEUES_HEIGHT);
            let (raw, hwnd, root) = modern_test_dialog(
                DialogKind::Queues(QueueFields {
                    list: null_mut(),
                    ids: Vec::new(),
                    name: null_mut(),
                    concurrency: null_mut(),
                    completion: null_mut(),
                    countdown: null_mut(),
                    enabled: null_mut(),
                    windows: null_mut(),
                    quota: null_mut(),
                    program: null_mut(),
                    arguments: null_mut(),
                    delay: null_mut(),
                    job_ids: Vec::new(),
                }),
                width,
                height,
            );
            let walk = tab_walk(hwnd);
            close_test_dialog(raw, hwnd, root);
            // The list; the name and its buttons; the policy row; the
            // completion row; the program row; Close.
            let rows = [
                2501, 2502, Q_CREATE, Q_RENAME, Q_DELETE, 2503, 2514, 2517, 2512, 2504, Q_UPDATE,
                Q_MOVE_JOB, 2515, 2516, 2513, D_CANCEL,
            ];
            let walked: Vec<i32> = walk
                .iter()
                .copied()
                .filter(|id| rows.contains(id))
                .collect();
            assert_eq!(walked, rows, "{walk:?}");
        }
    });
}

#[test]
fn modern_s_event_log_lists_its_lines_in_compact_rows() {
    on_private_desktop(|| {
        use super::*;
        unsafe {
            set_modern(true);
            let (width, height) = form_window(FORM_WIDTH, FORM_HEIGHT);
            let (raw, hwnd, root) = modern_test_dialog(
                DialogKind::Events(EventFields {
                    list: null_mut(),
                    rendered: Vec::new(),
                }),
                width,
                height,
            );
            let row = SendMessageW(GetDlgItem(hwnd, E_LIST), LB_GETITEMHEIGHT, 0, 0) as i32;
            close_test_dialog(raw, hwnd, root);
            assert_eq!(row, COMPACT_ROW);
        }
    });
}

/// The window procedure of a picker's playlist field.
unsafe fn playlist_field_proc(raw: *mut super::DialogUi) -> isize {
    match &(*raw).kind {
        super::DialogKind::Media(f) => {
            super::GetWindowLongPtrW(f.playlist_items, super::GWLP_WNDPROC)
        }
        _ => 0,
    }
}

/// A setup wizard with the advanced depth chosen, so all its cards show.
unsafe fn advanced_wizard(
    in_modern: bool,
) -> (*mut super::DialogUi, super::HWND, std::path::PathBuf) {
    use super::*;
    theme_test_dialog(
        in_modern,
        DialogKind::Wizard(WizardFields {
            modes: crate::model::UsageModes::default(),
            simple: false,
            modern: in_modern,
            intro_lines: 1,
            caption_lines: 0,
            video: null_mut(),
            file: null_mut(),
            audio: null_mut(),
            simple_card: null_mut(),
            advanced_card: null_mut(),
            classic_card: null_mut(),
            modern_card: null_mut(),
            note: null_mut(),
            start: null_mut(),
        }),
        WIZARD_WIDTH,
        wizard_content_height(1, 0, in_modern) + SETTINGS_FRAME + 3,
    )
}

#[test]
fn the_wizard_lays_its_cards_out_in_rows_and_tabs_through_them_in_both_themes() {
    on_private_desktop(|| {
        use super::*;
        let cards = [
            ID_WIZARD_SIMPLE,
            ID_WIZARD_ADVANCED,
            ID_WIZARD_CLASSIC,
            ID_WIZARD_MODERN,
            ID_WIZARD_VIDEO,
            ID_WIZARD_FILE,
            ID_WIZARD_AUDIO,
        ];
        // English has rows whose explanations wrap to different lengths.
        for modern in [false, true] {
            crate::i18n::with_language("en", || unsafe {
                let (raw, hwnd, root) = advanced_wizard(modern);
                let walk = tab_walk(hwnd);
                let mut client: RECT = zeroed();
                GetClientRect(hwnd, &mut client);
                let rects: Vec<RECT> = cards
                    .iter()
                    .chain(&[D_CANCEL, ID_WIZARD_START])
                    .map(|&id| child_rect(hwnd, GetDlgItem(hwnd, id)))
                    .collect();
                let titles: Vec<i32> = cards
                    .iter()
                    .map(|&id| title_top(GetDlgItem(hwnd, id), modern))
                    .collect();
                close_test_dialog(raw, hwnd, root);
                // Row by row, then the buttons left to right: Start, then Cancel.
                let mut order = cards.to_vec();
                order.extend([ID_WIZARD_START, D_CANCEL]);
                assert_eq!(walk, order, "modern {modern}");
                let ring = if modern { FOCUS_MARGIN } else { 0 };
                for (index, rect) in rects.iter().enumerate() {
                    assert!(
                        rect.left >= 0
                            && rect.top >= 0
                            && rect.right <= client.right
                            && rect.bottom <= client.bottom,
                        "modern {modern}: {index} at {:?} outside {:?}",
                        (rect.left, rect.top, rect.right, rect.bottom),
                        (client.right, client.bottom)
                    );
                    if index < cards.len() {
                        // One explanation line and whole further ones.
                        let beyond = rect.bottom - rect.top - WIZARD_CARD - 2 * ring;
                        assert!(beyond >= 0 && beyond % CARD_LINE == 0, "{index}: {beyond}");
                    }
                    for other in &rects[index + 1..] {
                        let apart = rect.right <= other.left
                            || other.right <= rect.left
                            || rect.bottom <= other.top
                            || other.bottom <= rect.top;
                        // Modern's focus margins may touch, never its faces.
                        let faces_apart = rect.right - ring <= other.left + ring
                            || other.right - ring <= rect.left + ring
                            || rect.bottom - ring <= other.top + ring
                            || other.bottom - ring <= rect.top + ring;
                        assert!(apart || faces_apart, "modern {modern}: {index} overlaps");
                    }
                }
                // The depth, theme and purpose rows, one under the other, each
                // card as tall as the others of its row.
                assert!(rects[0].bottom <= rects[2].top && rects[2].bottom <= rects[4].top);
                for row in [&rects[0..2], &rects[2..4], &rects[4..7]] {
                    assert!(row
                        .iter()
                        .all(|r| r.bottom - r.top == row[0].bottom - row[0].top));
                }
                // The titles of a row start on one line, whatever their
                // explanations' length; a round letter may reach a pixel above
                // a flat one.
                for row in [&titles[0..2], &titles[2..4], &titles[4..7]] {
                    let (high, low) = (row.iter().min().unwrap(), row.iter().max().unwrap());
                    assert!(*high > 0 && low - high <= 1, "modern {modern}: {titles:?}");
                }
            });
        }
    });
}

/// The first pixel row of `card` with title ink: dark text in the column
/// where its title starts, beside the glyph, below the focus cues.
unsafe fn title_top(card: super::HWND, in_modern: bool) -> i32 {
    use super::*;
    let mut rect: RECT = zeroed();
    GetClientRect(card, &mut rect);
    let dpi = GetDpiForWindow(card).max(96);
    let s = |value: i32| scale(value, dpi);
    let left = if in_modern {
        s(FOCUS_MARGIN) + s(12) + s(20) + s(12)
    } else {
        1 + s(10) + s(20) + s(10)
    };
    let size = rect.right.max(rect.bottom);
    let pixels = on_white(size, |dc| draw_card(card, dc));
    let dark = |pixel: u32| {
        [pixel >> 16, pixel >> 8, pixel]
            .iter()
            .all(|c| c & 0xff < 0x80)
    };
    (s(5)..rect.bottom)
        .find(|&y| (left..left + s(24)).any(|x| dark(pixels[(y * size + x) as usize])))
        .unwrap_or(-1)
}

#[test]
fn the_wizard_s_cards_show_their_whole_text_in_every_language_at_96_and_144_dpi() {
    on_private_desktop(|| {
        use super::*;
        let ids = [
            ID_WIZARD_SIMPLE,
            ID_WIZARD_ADVANCED,
            ID_WIZARD_CLASSIC,
            ID_WIZARD_MODERN,
            ID_WIZARD_VIDEO,
            ID_WIZARD_FILE,
            ID_WIZARD_AUDIO,
        ];
        // The width `text` takes on one line, or its size wrapped at `width`.
        let measure = |font: HFONT, text: &str, width: i32| unsafe {
            let dc = GetDC(null_mut());
            let previous = SelectObject(dc, font as HGDIOBJ);
            let mut text: Vec<u16> = text.encode_utf16().collect();
            let mut area = RECT {
                right: width,
                ..zeroed()
            };
            let format = if width == 0 {
                DT_SINGLELINE
            } else {
                DT_WORDBREAK
            };
            draw_text(dc, &mut text, &mut area, format | DT_NOPREFIX | DT_CALCRECT);
            SelectObject(dc, previous);
            ReleaseDC(null_mut(), dc);
            (area.right, area.bottom)
        };
        let mut cut = Vec::new();
        for code in crate::i18n::LANGUAGES.iter().map(|info| info.code) {
            for modern in [false, true] {
                crate::i18n::with_language(code, || unsafe {
                    let (raw, hwnd, root) = advanced_wizard(modern);
                    let system = GetDpiForWindow(hwnd).max(96);
                    let mut client: RECT = zeroed();
                    GetClientRect(hwnd, &mut client);
                    let error = child_rect(hwnd, GetDlgItem(hwnd, D_ERROR));
                    // Modern's command bar, or Classic's button row.
                    let buttons = if modern {
                        client.bottom - scale(ADD_FOOTER, system)
                    } else {
                        child_rect(hwnd, GetDlgItem(hwnd, D_CANCEL)).top
                    };
                    let cards: Vec<(String, RECT)> = ids
                        .iter()
                        .map(|&id| {
                            let card = GetDlgItem(hwnd, id);
                            (text(card), child_rect(hwnd, card))
                        })
                        .collect();
                    close_test_dialog(raw, hwnd, root);
                    // The window grew for the rows: they end, focus margin and all,
                    // above the error line, and the error line above the buttons.
                    if cards[6].1.bottom > error.top || error.bottom > buttons {
                        cut.push(format!(
                            "{code} modern {modern}: cards end at {}, the error line takes {}-{}, \
                             the buttons start at {buttons}",
                            cards[6].1.bottom, error.top, error.bottom
                        ));
                    }
                    let mut dpis = vec![system, 96, 144];
                    dpis.sort();
                    dpis.dedup();
                    for dpi in dpis {
                        let s = |value: i32| scale(value, dpi);
                        // Modern's face sits inside the focus margin and keeps the
                        // mark at the end of the title's line; Classic's sits
                        // inside a one-pixel frame. The glyph is 20 epx between
                        // two pads.
                        let (face, pad, mark) = if modern {
                            (s(FOCUS_MARGIN), s(12), s(16) + s(8))
                        } else {
                            (1, s(10), 0)
                        };
                        let font = |title: bool| {
                            let (points, weight, faces) = card_font_spec(title, modern);
                            make_face_font(dpi, points, weight, faces)
                        };
                        let (title_font, text_font) = (font(true), font(false));
                        for (whole, rect) in &cards {
                            // Cards laid out at another DPI are as wide in epx.
                            let width = (rect.right - rect.left) * dpi as i32 / system as i32;
                            let room = width - 2 * face - 3 * pad - s(20);
                            let (title, caption) = card_text_parts(whole);
                            let (title_width, _) = measure(title_font, &title, 0);
                            let (caption_width, caption_height) =
                                measure(text_font, &caption, room);
                            let lines = (caption_height + s(CARD_LINE) - 1) / s(CARD_LINE);
                            // At the window's own DPI the card is as tall as its text.
                            let fits = dpi != system
                                || 2 * s(CARD_PAD) + s(CARD_TITLE) + caption_height
                                    <= rect.bottom - rect.top - 2 * face;
                            if title_width > room - mark
                                || caption_width > room
                                || lines > 2
                                || !fits
                            {
                                cut.push(format!(
                                    "{code} modern {modern} {dpi} dpi: {whole:?} in {room} px: \
                                     title {title_width}, explanation {caption_width}x{caption_height}"
                                ));
                            }
                        }
                        DeleteObject(title_font as HGDIOBJ);
                        DeleteObject(text_font as HGDIOBJ);
                    }
                });
            }
        }
        assert!(cut.is_empty(), "{cut:#?}");
    });
}

#[test]
fn classic_s_picker_keeps_its_creation_order_and_its_plain_playlist_field() {
    on_private_desktop(|| {
        use super::*;
        unsafe {
            let (raw, hwnd, root) = theme_test_dialog(false, blank_picker(), 640, 420);
            SendMessageW(hwnd, WM_COMMAND, D_ADVANCED as usize, 0);
            let walk = tab_walk(hwnd);
            let field = playlist_field_proc(raw);
            close_test_dialog(raw, hwnd, root);
            let at = |id: i32| walk.iter().position(|&walked| walked == id);
            // Advanced options, then the commit row as it reads: Download,
            // Download as MP3, Cancel.
            let order = [D_ADVANCED, M_QUEUE, M_MP3, D_CANCEL].map(at);
            assert!(
                order.iter().all(Option::is_some) && order.windows(2).all(|pair| pair[0] < pair[1]),
                "{walk:?}"
            );
            assert_ne!(field, cue_proc as *const () as isize);
        }
    });
}

/// Whatever the picker opens with, the download gets what its check box shows.
#[test]
fn the_picker_asks_for_the_tags_its_check_box_shows() {
    on_private_desktop(|| {
        use super::*;
        for in_modern in [false, true] {
            for (preset, picked) in [
                (Some(true), true),
                (Some(true), false),
                (Some(false), true),
                (Some(false), false),
            ] {
                let mut kind = blank_picker();
                if let DialogKind::Media(f) = &mut kind {
                    f.base = AddRequest {
                        url: "https://media.example.invalid/film".into(),
                        directory: Some(std::env::temp_dir()),
                        // Scheduled for later, so the engine does no network I/O for it.
                        start_at: Some(4_000_000_000),
                        embed_tags: preset,
                        ..AddRequest::default()
                    };
                }
                unsafe {
                    let (raw, hwnd, root) = theme_test_dialog(in_modern, kind, 640, 420);
                    let dialog = &*raw;
                    let mut opened = None;
                    let mut queued = None;
                    if let DialogKind::Media(f) = &dialog.kind {
                        opened = Some(check(f.embed_tags));
                        set_check(f.embed_tags, picked);
                        queued = media_request(hwnd, dialog.error, &dialog.app, f);
                    }
                    let request = queued.expect("the selection is a valid one");
                    dialog.app.dispatch(Action::Add { request }).unwrap();
                    let jobs = dialog.app.snapshot().jobs;
                    let asked: Vec<_> = jobs.iter().map(|job| job.request.embed_tags).collect();
                    close_test_dialog(raw, hwnd, root);
                    assert_eq!(opened, preset, "modern {in_modern}");
                    assert_eq!(asked, [Some(picked)], "modern {in_modern}, {preset:?}");
                }
            }
        }
    });
}

#[test]
fn settings_show_and_store_whether_finished_files_get_tags() {
    on_private_desktop(|| {
        use super::*;
        for in_modern in [false, true] {
            for stored in [false, true] {
                unsafe {
                    let value = Settings {
                        embed_tags: stored,
                        download_dir: std::env::temp_dir(),
                        ..Settings::default()
                    };
                    let simple = UiMode::parse(&value.ui_mode).is_simple();
                    let (raw, hwnd, root) = theme_test_dialog(
                        in_modern,
                        DialogKind::Settings(Box::new(settings_fields(value))),
                        settings_width(),
                        settings_logical_height(in_modern, simple) + SETTINGS_FRAME,
                    );
                    let mut saved = Vec::new();
                    if let DialogKind::Settings(f) = &(*raw).kind {
                        saved.push(collect_settings(f).map(|value| value.embed_tags).ok());
                        set_check(f.embed_tags, !stored);
                        saved.push(collect_settings(f).map(|value| value.embed_tags).ok());
                    }
                    close_test_dialog(raw, hwnd, root);
                    assert_eq!(saved, [Some(stored), Some(!stored)], "modern {in_modern}");
                }
            }
        }
    });
}

#[test]
fn the_settings_theme_box_reads_and_stores_classic_first_then_modern() {
    on_private_desktop(|| {
        use super::*;
        for modern in [false, true] {
            for (stored, shown) in [("classic", 0), ("modern", 1), ("", 0)] {
                unsafe {
                    let value = Settings {
                        theme: stored.into(),
                        download_dir: std::env::temp_dir(),
                        ..Settings::default()
                    };
                    let simple = UiMode::parse(&value.ui_mode).is_simple();
                    let (raw, hwnd, root) = theme_test_dialog(
                        modern,
                        DialogKind::Settings(Box::new(settings_fields(value))),
                        settings_width(),
                        settings_logical_height(modern, simple) + SETTINGS_FRAME,
                    );
                    let mut saved = Vec::new();
                    let mut opened = -1;
                    if let DialogKind::Settings(f) = &(*raw).kind {
                        opened = combo_index(f.theme);
                        for pick in [0, 1] {
                            combo_select(f.theme, pick);
                            saved.push(collect_settings(f).map(|value| value.theme).ok());
                        }
                    }
                    close_test_dialog(raw, hwnd, root);
                    assert_eq!(opened, shown, "modern {modern}, stored {stored:?}");
                    assert_eq!(
                        saved,
                        [Some("classic".to_string()), Some("modern".to_string())]
                    );
                }
            }
        }
    });
}

#[test]
fn the_settings_colour_mode_box_shows_the_stored_mode_and_stores_the_picked_one() {
    on_private_desktop(|| {
        use super::*;
        for modern in [false, true] {
            // (stored color_mode, stored dark flag, entry shown)
            for (stored, dark, shown) in [
                ("light", true, 0),
                ("dark", false, 1),
                ("system", false, 2),
                ("", true, 1),
                ("", false, 0),
            ] {
                unsafe {
                    let value = Settings {
                        color_mode: stored.into(),
                        dark_mode: dark,
                        download_dir: std::env::temp_dir(),
                        ..Settings::default()
                    };
                    let simple = UiMode::parse(&value.ui_mode).is_simple();
                    let (raw, hwnd, root) = theme_test_dialog(
                        modern,
                        DialogKind::Settings(Box::new(settings_fields(value))),
                        settings_width(),
                        settings_logical_height(modern, simple) + SETTINGS_FRAME,
                    );
                    let mut saved = Vec::new();
                    let mut opened = -1;
                    if let DialogKind::Settings(f) = &(*raw).kind {
                        opened = combo_index(f.color_mode);
                        for pick in [0, 1, 2] {
                            combo_select(f.color_mode, pick);
                            saved.push(collect_settings(f).map(|value| value.color_mode()).ok());
                        }
                    }
                    close_test_dialog(raw, hwnd, root);
                    let context = format!("modern {modern}, stored {stored:?}, dark {dark}");
                    assert_eq!(opened, shown, "{context}");
                    assert_eq!(
                        saved,
                        [
                            Some(ColorMode::Light),
                            Some(ColorMode::Dark),
                            Some(ColorMode::System)
                        ],
                        "{context}"
                    );
                }
            }
        }
    });
}

#[test]
fn modern_s_job_view_gives_its_bar_the_state_of_its_job() {
    on_private_desktop(|| {
        use super::*;
        use crate::model::JobState;
        unsafe {
            let (raw, hwnd, root) = modern_test_dialog(
                DialogKind::Progress(ProgressFields::new(vec!["job".into()])),
                MEDIA_WIDTH,
                media_window_height(PROGRESS_HEIGHT, 420),
            );
            let mut snapshot = (*raw).app.snapshot();
            let error = (*raw).error;
            let mut shown = Vec::new();
            for state in [
                JobState::Downloading,
                JobState::Failed,
                JobState::Paused,
                JobState::Cancelled,
                JobState::Completed,
            ] {
                snapshot.jobs = std::sync::Arc::new(vec![sample_job("job", state)]);
                if let DialogKind::Progress(f) = &mut (*raw).kind {
                    refresh_job_view(hwnd, error, f, &snapshot, &(*raw).app.paths().base_dir);
                    shown.push(progress_state(f.progress));
                }
            }
            close_test_dialog(raw, hwnd, root);
            assert_eq!(
                shown,
                [
                    JobState::Downloading,
                    JobState::Failed,
                    JobState::Paused,
                    JobState::Cancelled,
                    JobState::Completed,
                ]
                .map(Some)
            );
        }
    });
}

/// Delivers this thread's messages, timers and paints included, for `ms` milliseconds.
fn run_message_loop(ms: u64) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };
    let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    while std::time::Instant::now() < end {
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// The x of the first pixel of `fill` (a COLORREF) in the middle row of what `bar` shows
/// on screen. The surface is copied as it is: a window that nothing invalidates keeps
/// showing its last frame, unlike `PrintWindow`, which paints a new one.
unsafe fn block_start(bar: super::HWND, fill: u32) -> Option<usize> {
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, SRCCOPY,
    };
    let mut client: super::RECT = std::mem::zeroed();
    super::GetClientRect(bar, &mut client);
    let (width, height) = (client.right, client.bottom);
    let window = GetDC(bar);
    let memory = CreateCompatibleDC(window);
    let bitmap = CreateCompatibleBitmap(window, width, height);
    let previous = SelectObject(memory, bitmap as _);
    BitBlt(memory, 0, 0, width, height, window, 0, 0, SRCCOPY);
    let mut info: BITMAPINFO = std::mem::zeroed();
    info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    info.bmiHeader.biWidth = width;
    info.bmiHeader.biHeight = -height;
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    let mut pixels = vec![0u8; (width * height * 4) as usize];
    GetDIBits(
        memory,
        bitmap,
        0,
        height as u32,
        pixels.as_mut_ptr().cast(),
        &mut info,
        DIB_RGB_COLORS,
    );
    SelectObject(memory, previous);
    DeleteObject(bitmap as _);
    DeleteDC(memory);
    ReleaseDC(bar, window);
    // The bytes of a pixel are blue, green, red.
    let wanted = [(fill >> 16) as u8, (fill >> 8) as u8, fill as u8];
    let row = (height / 2 * width) as usize;
    (0..width as usize).find(|x| pixels[(row + x) * 4..(row + x) * 4 + 3] == wanted)
}

/// Where the block of `bar` starts over a second of the message loop, with nothing else
/// asking the bar to paint.
unsafe fn sweep_positions(bar: super::HWND, fill: u32) -> Vec<Option<usize>> {
    (0..8)
        .map(|_| {
            run_message_loop(125);
            block_start(bar, fill)
        })
        .collect()
}

/// Runs `body` with a shown download window in the look of `in_modern` and `dark`, on a
/// private desktop. `body` gets the window's bar and a function that refreshes the
/// window for a job in the given state. The window's own refresh timer is off: it would
/// replace that job with the engine's empty queue.
fn with_download_window<T: Send>(
    in_modern: bool,
    dark: bool,
    body: impl FnOnce(super::HWND, &dyn Fn(crate::model::JobState)) -> T + Send,
) -> T {
    use super::*;

    on_private_desktop(|| {
        with_common_controls_6(|| unsafe {
            let (raw, hwnd, root) = theme_test_dialog(
                in_modern,
                DialogKind::Progress(ProgressFields::new(vec!["job".into()])),
                MEDIA_WIDTH,
                media_window_height(PROGRESS_HEIGHT, 420),
            );
            apply_scheme(hwnd, dark, || {});
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            KillTimer(hwnd, TIMER_DIALOG);
            let error = (*raw).error;
            let show = |state| {
                let mut snapshot = (*raw).app.snapshot();
                let mut job = sample_job("job", state);
                job.total = Some(1_400_000_000);
                job.downloaded = 1_400_000_000;
                snapshot.jobs = std::sync::Arc::new(vec![job]);
                if let DialogKind::Progress(f) = &mut (*raw).kind {
                    refresh_job_view(hwnd, error, f, &snapshot, &(*raw).app.paths().base_dir);
                }
            };
            let DialogKind::Progress(f) = &(*raw).kind else {
                unreachable!()
            };
            let result = body(f.progress, &show);
            close_test_dialog(raw, hwnd, root);
            result
        })
    })
}

#[test]
fn the_block_of_a_processing_bar_keeps_moving_in_the_download_window_and_the_picker() {
    use super::*;
    use crate::model::JobState;

    // The looks that paint the bar themselves; comctl32 animates the others.
    for (name, in_modern, dark) in [
        ("Modern", true, false),
        ("Modern dark", true, true),
        ("Classic dark", false, true),
    ] {
        let fill = |bar: HWND| unsafe {
            if in_modern {
                card_palette(GetParent(bar)).accent
            } else {
                DARK_ACCENT
            }
        };
        let check = |window: &str, positions: Vec<Option<usize>>| {
            let mut distinct: Vec<_> = positions.iter().flatten().collect();
            distinct.sort();
            distinct.dedup();
            assert!(
                positions.iter().all(Option::is_some) && distinct.len() >= 4,
                "{name}, {window}: the block stays where it was painted: {positions:?}"
            );
        };
        with_download_window(in_modern, dark, |bar, show| unsafe {
            show(JobState::Processing);
            check("download window", sweep_positions(bar, fill(bar)));
        });
        on_private_desktop(|| {
            with_common_controls_6(|| unsafe {
                let (raw, hwnd, root) = theme_test_dialog(in_modern, media_kind(), 640, 420);
                apply_scheme(hwnd, dark, || {});
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                KillTimer(hwnd, TIMER_DIALOG);
                let dlg = &*raw;
                let mut snapshot = dlg.app.snapshot();
                snapshot.inspecting = true;
                let DialogKind::Media(f) = &mut (*raw).kind else {
                    unreachable!()
                };
                refresh_media(dlg, f, &snapshot);
                check("picker", sweep_positions(f.prep_bar, fill(f.prep_bar)));
                close_test_dialog(raw, hwnd, root);
            })
        });
    }
}

/// How many frames `bar` asks for over `ms` milliseconds of the message loop.
unsafe fn frames_asked_for(bar: super::HWND, ms: u64) -> u32 {
    use super::BAR_SWEEP_TIMER;
    use windows_sys::Win32::UI::WindowsAndMessaging::{PeekMessageW, MSG, PM_REMOVE, WM_TIMER};

    let mut asked = 0;
    let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    while std::time::Instant::now() < end {
        let mut msg: MSG = std::mem::zeroed();
        if PeekMessageW(&mut msg, bar, WM_TIMER, WM_TIMER, PM_REMOVE) != 0
            && msg.wParam == BAR_SWEEP_TIMER
        {
            asked += 1;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    asked
}

#[test]
fn a_bar_whose_job_stops_processing_stops_asking_for_frames() {
    use crate::model::JobState;

    for (in_modern, dark) in [(true, false), (false, true)] {
        with_download_window(in_modern, dark, |bar, show| unsafe {
            show(JobState::Processing);
            run_message_loop(300);
            show(JobState::Completed);
            // The frame that is already scheduled still comes.
            run_message_loop(300);
            assert_eq!(
                frames_asked_for(bar, 300),
                0,
                "modern {in_modern}, dark {dark}: a finished job's bar still asks for frames"
            );
        });
    }
}

#[test]
fn a_bar_that_stops_painting_itself_mid_sweep_stops_asking_for_frames() {
    use crate::model::JobState;

    with_download_window(false, true, |bar, show| unsafe {
        show(JobState::Processing);
        run_message_loop(300);
        // A live switch away from the dark scheme: the bar is left to the system.
        let root = windows_sys::Win32::UI::WindowsAndMessaging::GetAncestor(
            bar,
            windows_sys::Win32::UI::WindowsAndMessaging::GA_ROOT,
        );
        super::apply_scheme(root, false, || {});
        // The frame that is already scheduled still comes.
        run_message_loop(300);
        assert_eq!(
            frames_asked_for(bar, 300),
            0,
            "a bar that no longer paints itself keeps asking for frames"
        );
    });
}

/// The private desktops that no test is using. Windows keeps a little kernel
/// memory for every desktop that was created, also after `CloseDesktop`, so
/// the tests share a few desktops that live as long as the process instead of
/// making one per window.
struct DesktopPool(std::sync::Mutex<Vec<usize>>);

static DESKTOPS: DesktopPool = DesktopPool::new();

/// A desktop taken from a pool; it goes back to the pool when the lease
/// ends, also while a panic unwinds.
struct Lease<'a> {
    pool: &'a DesktopPool,
    desktop: usize,
}

impl DesktopPool {
    const fn new() -> Self {
        Self(std::sync::Mutex::new(Vec::new()))
    }

    fn free(&self) -> std::sync::MutexGuard<'_, Vec<usize>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lease(&self) -> Lease<'_> {
        let free = self.free().pop();
        Lease {
            pool: self,
            desktop: free.unwrap_or_else(create_private_desktop),
        }
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.pool.free().push(self.desktop);
    }
}

fn create_private_desktop() -> usize {
    use std::ptr::null;
    use windows_sys::Win32::Foundation::{GetLastError, GENERIC_ALL};
    use windows_sys::Win32::System::StationsAndDesktops::CreateDesktopW;

    let name: Vec<u16> = format!("ssdownload-test-{}\0", uuid::Uuid::new_v4())
        .encode_utf16()
        .collect();
    unsafe {
        let desktop = CreateDesktopW(name.as_ptr(), null(), null(), 0, GENERIC_ALL, null());
        assert!(
            !desktop.is_null(),
            "the private desktop is created (Win32 {})",
            GetLastError()
        );
        desktop as usize
    }
}

/// Runs `body` on a fresh thread attached to a private desktop that no
/// other test is using. A dialog's controls take the focus when they are
/// created, which makes the dialog the foreground window of the process; on
/// a private desktop that never reaches the keys the user is typing.
///
/// The desktop is handed on to the next test once the thread has ended, and
/// a window dies with its thread, so the next test finds the desktop empty:
/// a thread that creates windows must be joined before `body` returns.
pub(super) fn on_private_desktop<T: Send>(body: impl FnOnce() -> T + Send) -> T {
    on_desktop_of(&DESKTOPS, body)
}

fn on_desktop_of<T: Send>(pool: &DesktopPool, body: impl FnOnce() -> T + Send) -> T {
    use windows_sys::Win32::System::StationsAndDesktops::SetThreadDesktop;

    let lease = pool.lease();
    let handle = lease.desktop;
    let result = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                assert_ne!(
                    unsafe { SetThreadDesktop(handle as _) },
                    0,
                    "the thread moves over"
                );
                body()
            })
            .join()
    });
    drop(lease);
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn current_desktop_name() -> String {
    use windows_sys::Win32::System::StationsAndDesktops::{
        GetThreadDesktop, GetUserObjectInformationW, UOI_NAME,
    };
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;

    let mut name = [0u16; 128];
    unsafe {
        let desktop = GetThreadDesktop(GetCurrentThreadId());
        let mut needed = 0u32;
        assert_ne!(
            GetUserObjectInformationW(
                desktop,
                UOI_NAME,
                name.as_mut_ptr().cast(),
                std::mem::size_of_val(&name) as u32,
                &mut needed,
            ),
            0
        );
    }
    String::from_utf16_lossy(&name[..name.iter().position(|c| *c == 0).unwrap_or(0)])
}

#[test]
fn a_private_desktop_is_not_the_one_the_user_works_on() {
    let users = current_desktop_name();
    let private = on_private_desktop(current_desktop_name);
    assert!(
        private.starts_with("ssdownload-test-") && private != users,
        "the body ran on {private:?}, the test thread is on {users:?}"
    );
}

#[test]
fn a_desktop_that_a_test_is_done_with_serves_the_next_test() {
    // The tests below use a pool of their own: the shared one serves every
    // other test at the same time, so what it hands out is not predictable.
    let pool = DesktopPool::new();
    let first = on_desktop_of(&pool, current_desktop_name);
    let second = on_desktop_of(&pool, current_desktop_name);
    assert_eq!(
        first, second,
        "the second body got another desktop than the first"
    );
}

#[test]
fn tests_that_run_at_the_same_time_get_different_desktops() {
    let pool = DesktopPool::new();
    let (outer, inner) = on_desktop_of(&pool, || {
        (
            current_desktop_name(),
            on_desktop_of(&pool, current_desktop_name),
        )
    });
    assert_ne!(
        outer, inner,
        "a nested body shares the desktop of its caller"
    );
    let after = [
        on_desktop_of(&pool, current_desktop_name),
        on_desktop_of(&pool, current_desktop_name),
    ];
    assert!(
        after.iter().all(|name| *name == outer || *name == inner),
        "both desktops are kept for later bodies: {after:?} after {outer:?} and {inner:?}"
    );
}

#[test]
fn a_desktop_is_handed_on_when_its_body_panics() {
    let pool = DesktopPool::new();
    let mut first = String::new();
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        on_desktop_of(&pool, || {
            first = current_desktop_name();
            panic!("the body fails");
        })
    }));
    assert!(failed.is_err(), "the panic of the body reaches the caller");
    assert_eq!(on_desktop_of(&pool, current_desktop_name), first);
}

fn windows_on_this_desktop() -> usize {
    use windows_sys::Win32::System::StationsAndDesktops::{EnumDesktopWindows, GetThreadDesktop};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;

    unsafe extern "system" fn count(_: super::HWND, total: isize) -> super::BOOL {
        *(total as *mut usize) += 1;
        1
    }
    let mut total = 0usize;
    unsafe {
        EnumDesktopWindows(
            GetThreadDesktop(GetCurrentThreadId()),
            Some(count),
            &mut total as *mut usize as isize,
        );
    }
    total
}

#[test]
fn a_window_a_test_leaves_behind_is_gone_when_the_next_test_gets_the_desktop() {
    use windows_sys::Win32::UI::WindowsAndMessaging::WS_POPUP;

    let pool = DesktopPool::new();
    let (name, empty, with_window) = on_desktop_of(&pool, || {
        let empty = windows_on_this_desktop();
        unsafe { super::control(std::ptr::null_mut(), "STATIC", "", WS_POPUP, 0, 0) };
        (current_desktop_name(), empty, windows_on_this_desktop())
    });
    assert!(with_window > empty, "the window is seen on its desktop");
    let (again, now) = on_desktop_of(&pool, || {
        (current_desktop_name(), windows_on_this_desktop())
    });
    assert_eq!(again, name, "the next body got the same desktop");
    assert_eq!(now, empty, "the window of the earlier body is still there");
}

/// Registers the window classes once for the whole test process.
pub(super) fn register_test_classes() {
    static CLASSES: std::sync::Once = std::sync::Once::new();
    CLASSES.call_once(|| unsafe { super::register_classes().unwrap() });
}

/// A dialog window created the way `run_modal` creates it, on an app with a
/// temporary data directory, and never shown. It lives on the thread that
/// created it, so it is only built and dropped inside `with_dialog`.
struct HiddenDialog {
    app: Option<crate::app::App>,
    raw: *mut super::DialogUi,
    hwnd: super::HWND,
    root: std::path::PathBuf,
}

impl HiddenDialog {
    /// `seed` runs on the app before the dialog is created, so the dialog
    /// opens on what it stored.
    fn seeded(
        kind: super::DialogKind,
        width: i32,
        height: i32,
        seed: impl FnOnce(&crate::app::App),
    ) -> Self {
        Self::seeded_by(|_| kind, width, height, seed)
    }

    /// The same, for a kind that is made once `seed` has run.
    fn seeded_by(
        kind: impl FnOnce(&crate::app::App) -> super::DialogKind,
        width: i32,
        height: i32,
        seed: impl FnOnce(&crate::app::App),
    ) -> Self {
        use super::{create_dialog, DialogRequest};
        use std::ptr::null_mut;

        let root = std::env::temp_dir().join(format!("ssdownload-dialog-{}", uuid::Uuid::new_v4()));
        let paths = crate::paths::AppPaths::new(root.clone()).unwrap();
        let app = crate::app::App::open(paths).unwrap();
        seed(&app);
        let kind = kind(&app);
        unsafe {
            register_test_classes();
            let (raw, hwnd) = create_dialog(
                null_mut(),
                app.clone(),
                DialogRequest {
                    title: "Dialog",
                    width,
                    height,
                    kind,
                    origin: None,
                    launch: None,
                    modeless: false,
                },
            )
            .expect("the dialog is created");
            Self {
                app: Some(app),
                raw,
                hwnd,
                root,
            }
        }
    }

    fn kind(&self) -> &super::DialogKind {
        unsafe { &(*self.raw).kind }
    }

    fn app(&self) -> &crate::app::App {
        self.app.as_ref().unwrap()
    }

    fn error_line(&self) -> super::HWND {
        unsafe { (*self.raw).error }
    }

    fn is_open(&self) -> bool {
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindow(self.hwnd) != 0 }
    }

    /// Selects a settings tab and lays the dialog out for it.
    fn show_tab(&self, tab: usize) {
        unsafe {
            (*self.raw).tab.set(tab);
            super::layout_dialog(&*self.raw);
        }
    }
}

impl Drop for HiddenDialog {
    fn drop(&mut self) {
        unsafe {
            if self.is_open() {
                windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
            }
            drop(Box::from_raw(self.raw));
        }
        // The engine keeps the database and the logs open until it has stopped.
        if let Some(app) = self.app.take() {
            app.shutdown();
        }
        for _ in 0..10 {
            if std::fs::remove_dir_all(&self.root).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

/// Runs `body` with a hidden dialog of the kind `make` builds, all on a
/// private desktop. `make` runs there too: a dialog kind holds window
/// handles, which cannot cross threads.
fn with_dialog<T: Send>(
    make: impl FnOnce() -> super::DialogKind + Send,
    width: i32,
    height: i32,
    body: impl FnOnce(&HiddenDialog) -> T + Send,
) -> T {
    with_seeded_dialog(|_| {}, make, width, height, body)
}

/// `with_dialog` on an app that `seed` has filled first.
fn with_seeded_dialog<T: Send>(
    seed: impl FnOnce(&crate::app::App) + Send,
    make: impl FnOnce() -> super::DialogKind + Send,
    width: i32,
    height: i32,
    body: impl FnOnce(&HiddenDialog) -> T + Send,
) -> T {
    on_private_desktop(|| body(&HiddenDialog::seeded(make(), width, height, seed)))
}

/// For each name: the Rename dialog's selection and the client x of the
/// first character in its field, read from a dialog that is created the way
/// `show_rename` creates it and is never shown.
fn rename_fields_after_creation(names: &[&str]) -> Vec<((u32, u32), i16)> {
    use super::{DialogKind, RenameFields};
    use windows_sys::Win32::UI::Controls::{EM_GETSEL, EM_POSFROMCHAR};
    use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;

    names
        .iter()
        .map(|name| {
            with_dialog(
                || {
                    DialogKind::Rename(RenameFields {
                        id: "job".into(),
                        initial: (*name).into(),
                        edit: std::ptr::null_mut(),
                    })
                },
                460,
                150,
                |dialog| {
                    let DialogKind::Rename(f) = dialog.kind() else {
                        unreachable!()
                    };
                    let (mut start, mut end) = (0u32, 0u32);
                    unsafe {
                        SendMessageW(
                            f.edit,
                            EM_GETSEL,
                            &mut start as *mut u32 as usize,
                            &mut end as *mut u32 as isize,
                        );
                        let first = SendMessageW(f.edit, EM_POSFROMCHAR, 0, 0);
                        ((start, end), first as i16)
                    }
                },
            )
        })
        .collect()
}

#[test]
fn rename_field_opens_at_the_start_of_the_name_with_the_stem_selected() {
    let fields = rename_fields_after_creation(&["Holiday video.mp4"]);
    let (selection, first_x) = fields[0];
    assert_eq!(
        selection,
        (0, "Holiday video".len() as u32),
        "the stem is selected and the extension is not"
    );
    assert!(
        first_x >= 0,
        "the name starts {} px left of the field",
        -first_x
    );
}

#[test]
fn rename_selects_the_stem_in_utf16_units_up_to_the_last_dot() {
    let names = ["\u{1F600} clip.mp4", "README", "archive.tar.gz"];
    let selections: Vec<_> = rename_fields_after_creation(&names)
        .into_iter()
        .map(|(selection, _)| selection)
        .collect();
    assert_eq!(selections, [(0, 7), (0, 6), (0, 11)]);
}

fn speed_kind() -> super::DialogKind {
    super::DialogKind::Speed(super::SpeedFields {
        ids: Vec::new(),
        initial: 0,
        edit: std::ptr::null_mut(),
        label_lines: 1,
    })
}

fn rename_kind() -> super::DialogKind {
    super::DialogKind::Rename(super::RenameFields {
        id: "job".into(),
        initial: "clip.mp4".into(),
        edit: std::ptr::null_mut(),
    })
}

fn add_kind() -> super::DialogKind {
    super::DialogKind::Add(super::AddFields {
        urls: std::ptr::null_mut(),
        dir: std::ptr::null_mut(),
        filename: std::ptr::null_mut(),
        kind: std::ptr::null_mut(),
        kind_values: Vec::new(),
        connections: std::ptr::null_mut(),
        checksum: std::ptr::null_mut(),
        schedule: std::ptr::null_mut(),
        initial: String::new(),
        analyze_first: false,
        advanced: false,
        asked: None,
        offered_dir: String::new(),
    })
}

/// Runs a key press through the dialog manager the way the dialogs' message
/// loops do; true when the dialog manager consumed it.
fn press(dialog: &HiddenDialog, key: u16) -> bool {
    press_in(dialog, dialog.hwnd, key)
}

/// The same key press, typed into one control of the dialog.
fn press_in(dialog: &HiddenDialog, target: super::HWND, key: u16) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MSG, WM_KEYDOWN};
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        msg.hwnd = target;
        msg.message = WM_KEYDOWN;
        msg.wParam = key as usize;
        super::dialog_message(dialog.hwnd, &msg)
    }
}

/// Delivers what is waiting in this thread's queue, such as the character
/// `TranslateMessage` posts for a key press.
fn pump_messages() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, MSG, PM_REMOVE,
    };
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            DispatchMessageW(&msg);
        }
    }
}

#[test]
fn enter_presses_the_default_button_of_the_speed_dialog() {
    use super::{set_text, DialogKind};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;

    with_dialog(speed_kind, 420, 150, |dialog| {
        let DialogKind::Speed(f) = dialog.kind() else {
            unreachable!()
        };
        unsafe { set_text(f.edit, "512") };
        assert!(press(dialog, VK_RETURN), "Enter is handled by the dialog");
        assert!(!dialog.is_open(), "Apply closed the dialog");
        assert_eq!(dialog.app().snapshot().settings.speed_limit_kib, 512);
    });
}

#[test]
fn enter_presses_the_default_button_of_the_rename_dialog() {
    use super::{set_text, text, DialogKind};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;

    with_dialog(rename_kind, 460, 150, |dialog| {
        let DialogKind::Rename(f) = dialog.kind() else {
            unreachable!()
        };
        // An empty name is the one answer Rename gives without touching a job.
        unsafe { set_text(f.edit, "") };
        assert!(press(dialog, VK_RETURN), "Enter is handled by the dialog");
        assert_eq!(
            unsafe { text(dialog.error_line()) },
            crate::i18n::ui("Dosya adı boş olamaz.", "The file name cannot be empty."),
            "Rename ran and refused the empty name"
        );
        assert!(dialog.is_open());
    });
}

fn logins_kind() -> super::DialogKind {
    use std::ptr::null_mut;
    super::DialogKind::Logins(super::LoginFields {
        logins: Vec::new(),
        list: null_mut(),
        host: null_mut(),
        user: null_mut(),
        pass: null_mut(),
        allow_http: null_mut(),
    })
}

fn tools_kind() -> super::DialogKind {
    use std::ptr::null_mut;
    super::DialogKind::Tools(super::ToolsFields {
        status: null_mut(),
        progress: null_mut(),
        install: null_mut(),
        update: null_mut(),
        last_render: String::new(),
        installing: false,
    })
}

fn progress_kind() -> super::DialogKind {
    super::DialogKind::Progress(super::ProgressFields::new(Vec::new()))
}

fn media_kind() -> super::DialogKind {
    use std::ptr::null_mut;
    super::DialogKind::Media(Box::new(super::MediaFields {
        base: crate::model::AddRequest::default(),
        subtitle_none: false,
        session_consent: None,
        summary: null_mut(),
        name: null_mut(),
        kind: null_mut(),
        kind_values: Vec::new(),
        mkv_for_mp4: false,
        format: null_mut(),
        audio: null_mut(),
        audio_tracks: null_mut(),
        subtitles: null_mut(),
        external_url: null_mut(),
        external_language: null_mut(),
        external_label: null_mut(),
        external_default: null_mut(),
        external_list: null_mut(),
        full_verification: null_mut(),
        embed_tags: null_mut(),
        playlist: null_mut(),
        renew_job: null_mut(),
        renew_restart: null_mut(),
        renew_ids: Vec::new(),
        video_formats: Vec::new(),
        audio_values: Vec::new(),
        info: crate::model::MediaInfo::default(),
        size: null_mut(),
        subtitle_values: Vec::new(),
        external_values: Vec::new(),
        subtitle_gave_way: false,
        loaded_title: String::new(),
        populated: false,
        inspect_generation: 0,
        advanced: false,
        report_shown: false,
        report_error: None,
        host: String::new(),
        auto_queue: false,
        remember: null_mut(),
        from_start: null_mut(),
        from_start_offered: false,
        playlist_items: null_mut(),
        thumbnail: null_mut(),
        thumbnail_requested: false,
        prep_title: null_mut(),
        prep_detail: null_mut(),
        prep_bar: null_mut(),
        title_font: null_mut(),
        held: Vec::new(),
    }))
}

/// What the dialog manager is told Enter presses: the button id, or zero
/// when the dialog has no default button.
fn default_id(dialog: &HiddenDialog) -> u32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, DM_GETDEFID};
    unsafe { SendMessageW(dialog.hwnd, DM_GETDEFID, 0, 0) as u32 & 0xffff }
}

#[test]
fn enter_in_the_site_logins_form_adds_the_login_it_holds() {
    use super::{set_text, text, DialogKind, L_SAVE};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SetFocus, VK_RETURN};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, LB_GETCOUNT, WM_COMMAND};

    with_dialog(logins_kind, 560, 420, |dialog| {
        let DialogKind::Logins(f) = dialog.kind() else {
            unreachable!()
        };
        let (host, user, pass) = (f.host, f.user, f.pass);
        let password = uuid::Uuid::new_v4().to_string();
        unsafe {
            set_text(host, "Files.Example.test");
            set_text(user, "reader");
            set_text(pass, &password);
            SetFocus(pass);
        }
        assert!(press_in(dialog, pass, VK_RETURN));
        assert!(dialog.is_open(), "Enter did not close the dialog");
        let DialogKind::Logins(f) = dialog.kind() else {
            unreachable!()
        };
        assert_eq!(f.logins.len(), 1, "the typed login was added");
        assert_eq!(f.logins[0].host, "files.example.test");
        assert_eq!(f.logins[0].username, "reader");
        assert!(!f.logins[0].password.is_empty(), "the password was sealed");
        assert_eq!(unsafe { SendMessageW(f.list, LB_GETCOUNT, 0, 0) }, 1);
        assert!(
            unsafe { text(pass) }.is_empty(),
            "the password field was cleared"
        );
        assert!(
            dialog.app().snapshot().settings.site_logins.is_empty(),
            "nothing is stored before Save"
        );
        // The login is not lost on the way to Save.
        unsafe { SendMessageW(dialog.hwnd, WM_COMMAND, L_SAVE as usize, 0) };
        assert!(!dialog.is_open(), "Save closed the dialog");
        let stored = dialog.app().snapshot().settings.site_logins;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].host, "files.example.test");
    });
}

#[test]
fn modern_s_media_tools_lay_their_report_bar_and_buttons_down_the_card() {
    use super::{
        child_rect, modern_progress_proc, ramp_font, scale, text, DialogKind, ADD_FOOTER, ADD_PAD,
        BODY_PX, D_CANCEL, FOCUS_MARGIN, FORM_HEIGHT, FORM_WIDTH, SETTINGS_FRAME, T_BROWSER,
        T_INSTALL, T_UPDATE,
    };
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{DeleteObject, GetObjectW, HGDIOBJ, LOGFONTW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetDlgItem, GetWindow, GetWindowLongPtrW, GetWindowLongW, SendMessageW,
        GWLP_WNDPROC, GWL_STYLE, GW_HWNDPREV, WM_GETFONT, WS_BORDER,
    };
    let themed = || {
        super::set_modern(true);
        tools_kind()
    };
    let logfont = |font: HGDIOBJ| unsafe {
        let mut out: LOGFONTW = std::mem::zeroed();
        GetObjectW(
            font,
            std::mem::size_of::<LOGFONTW>() as i32,
            &mut out as *mut LOGFONTW as *mut _,
        );
        (out.lfHeight, out.lfFaceName)
    };
    with_dialog(
        themed,
        FORM_WIDTH,
        FORM_HEIGHT + SETTINGS_FRAME + 3,
        |dialog| unsafe {
            let DialogKind::Tools(f) = dialog.kind() else {
                unreachable!()
            };
            let dpi = (*dialog.raw).dpi;
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(dialog.hwnd, &mut client);
            let at = |control| child_rect(dialog.hwnd, control);
            let label = GetWindow(f.status, GW_HWNDPREV);
            assert!(
                !text(label).is_empty() && !text(label).ends_with(':'),
                "the caption reads as a Modern label: {}",
                text(label)
            );
            assert_eq!(
                GetWindowLongW(f.status, GWL_STYLE) as u32 & WS_BORDER,
                0,
                "the report is text on the card"
            );
            assert_eq!(
                GetWindowLongPtrW(f.progress, GWLP_WNDPROC),
                modern_progress_proc as *const () as isize,
                "the bar is the Modern bar"
            );
            let body = ramp_font(dpi, BODY_PX, false);
            let expected = logfont(body as HGDIOBJ);
            DeleteObject(body as HGDIOBJ);
            for control in [label, f.status, GetDlgItem(dialog.hwnd, T_INSTALL)] {
                assert_eq!(
                    logfont(SendMessageW(control, WM_GETFONT, 0, 0) as HGDIOBJ),
                    expected,
                    "{} is in the Body style",
                    text(control)
                );
            }
            let (status, bar) = (at(f.status), at(f.progress));
            let buttons =
                [T_INSTALL, T_UPDATE, T_BROWSER].map(|id| at(GetDlgItem(dialog.hwnd, id)));
            let footer = client.bottom - scale(ADD_FOOTER, dpi);
            assert!(
                at(label).bottom <= status.top && status.bottom <= bar.top,
                "the caption, the report and the bar read down the card"
            );
            for pair in buttons.windows(2) {
                assert!(
                    pair[0].right <= pair[1].left && pair[0].top == pair[1].top,
                    "the actions sit in one row, left to right"
                );
            }
            assert!(
                bar.bottom <= buttons[0].top && buttons[0].bottom <= footer,
                "the actions sit under the bar on the card"
            );
            let ring = scale(FOCUS_MARGIN, dpi);
            assert_eq!(
                status.left,
                scale(ADD_PAD, dpi),
                "the report starts at the card's padding"
            );
            assert_eq!(bar.left, status.left);
            assert_eq!(bar.right, status.right);
            assert_eq!(buttons[0].left + ring, status.left);
            let close = at(GetDlgItem(dialog.hwnd, D_CANCEL));
            assert!(
                close.top >= footer && close.bottom <= client.bottom,
                "Close is on the command bar"
            );
            assert_eq!(
                close.right - ring,
                client.right - scale(ADD_PAD, dpi),
                "Close ends the command bar"
            );
        },
    );
}

#[test]
fn modern_s_media_tools_lay_out_at_the_height_of_the_other_form_dialogs() {
    use super::{scale, FORM_HEIGHT, FORM_WIDTH, SETTINGS_FRAME};
    use windows_sys::Win32::{Foundation::RECT, UI::WindowsAndMessaging::GetClientRect};

    // A window shorter than the form scrolls by the height it lacks.
    with_dialog(
        || {
            super::set_modern(true);
            tools_kind()
        },
        FORM_WIDTH,
        FORM_HEIGHT / 2 + SETTINGS_FRAME + 3,
        |dialog| unsafe {
            let dpi = (*dialog.raw).dpi;
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(dialog.hwnd, &mut client);
            assert!(
                client.bottom < scale(FORM_HEIGHT, dpi),
                "the window is shorter than the form"
            );
            assert_eq!(
                (*dialog.raw).scroll_range.get(),
                scale(FORM_HEIGHT, dpi) - client.bottom
            );
        },
    );
}

#[test]
fn the_media_tools_bar_is_empty_while_nothing_runs_in_both_themes() {
    use super::{DialogKind, FORM_HEIGHT, FORM_WIDTH, SETTINGS_FRAME};
    use windows_sys::Win32::UI::Controls::{PBM_GETPOS, PBM_SETPOS};
    use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;

    for modern in [false, true] {
        let theme = if modern { "Modern" } else { "Classic" };
        let (width, height) = if modern {
            (FORM_WIDTH, FORM_HEIGHT + SETTINGS_FRAME + 3)
        } else {
            (700, 470)
        };
        with_dialog(
            move || {
                super::set_modern(modern);
                tools_kind()
            },
            width,
            height,
            |dialog| {
                let DialogKind::Tools(f) = dialog.kind() else {
                    unreachable!()
                };
                let bar = f.progress;
                assert!(
                    dialog.app().snapshot().tool_progress.is_none()
                        && !dialog.app().snapshot().installing_tools,
                    "{theme}: nothing runs"
                );
                unsafe { SendMessageW(bar, PBM_SETPOS, 100, 0) };
                tick(dialog);
                assert_eq!(
                    unsafe { SendMessageW(bar, PBM_GETPOS, 0, 0) },
                    0,
                    "{theme}: an idle bar is empty"
                );
            },
        );
    }
}

#[test]
fn enter_in_the_media_tools_dialog_installs_nothing() {
    use super::{FORM_HEIGHT, FORM_WIDTH, SETTINGS_FRAME};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};

    for modern in [false, true] {
        let theme = if modern { "Modern" } else { "Classic" };
        let (width, height) = if modern {
            (FORM_WIDTH, FORM_HEIGHT + SETTINGS_FRAME + 3)
        } else {
            (700, 470)
        };
        with_dialog(
            move || {
                super::set_modern(modern);
                tools_kind()
            },
            width,
            height,
            |dialog| {
                assert_eq!(default_id(dialog), 0, "{theme}: no button is the default");
                assert!(
                    press(dialog, VK_RETURN),
                    "{theme}: Enter is handled by the dialog"
                );
                assert!(dialog.is_open(), "{theme}");
                assert!(
                    dialog.app().snapshot().tool_progress.is_none(),
                    "{theme}: no install was started"
                );
                assert!(
                    press(dialog, VK_ESCAPE),
                    "{theme}: Escape is handled by the dialog"
                );
                assert!(!dialog.is_open(), "{theme}: Escape still closes the dialog");
            },
        );
    }
}

#[test]
fn enter_in_the_job_view_does_not_pause_the_download() {
    use super::{DialogKind, JobState, P_ACTION};
    use crate::model::{Action, AddRequest};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{IsWindowEnabled, VK_ESCAPE, VK_RETURN};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem;

    with_dialog(progress_kind, 640, 420, |dialog| {
        // Scheduled for later, so the engine does no network I/O for it.
        let added = dialog
            .app()
            .dispatch_result(Action::Add {
                request: AddRequest {
                    url: "https://example.invalid/file.bin".into(),
                    start_at: Some(chrono::Utc::now().timestamp() + 3_600),
                    ..Default::default()
                },
            })
            .unwrap();
        unsafe {
            if let DialogKind::Progress(f) = &mut (*dialog.raw).kind {
                f.ids = added.job_ids.clone();
            }
            super::dialog_timer(&mut *dialog.raw);
            assert_ne!(
                IsWindowEnabled(GetDlgItem(dialog.hwnd, P_ACTION)),
                0,
                "Pause is available for the job"
            );
        }
        assert_eq!(default_id(dialog), 0, "no button is the default");
        assert!(press(dialog, VK_RETURN), "Enter is handled by the dialog");
        let snapshot = dialog.app().snapshot();
        let job = snapshot.jobs.iter().find(|job| job.id == added.job_ids[0]);
        assert_eq!(
            job.map(|job| job.state),
            Some(JobState::Scheduled),
            "Enter did not pause the job"
        );
        assert!(press(dialog, VK_ESCAPE), "Escape is handled by the dialog");
        assert!(!dialog.is_open(), "Escape still closes the dialog");
    });
}

/// Whether a control of a dialog is shown, from its style: a hidden test
/// dialog reports every control invisible.
fn shown(control: super::HWND) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongW, GWL_STYLE, WS_VISIBLE};
    unsafe { GetWindowLongW(control, GWL_STYLE) as u32 & WS_VISIBLE != 0 }
}

/// Runs `body` in English on a media picker of each theme that has not
/// loaded its analysis, with the snapshot it is refreshed from.
fn with_preparing_picker(body: fn(&HiddenDialog, bool, crate::model::AppSnapshot)) {
    for in_modern in [false, true] {
        let themed = move || {
            super::set_modern(in_modern);
            media_kind()
        };
        with_dialog(themed, 640, 420, |dialog| {
            crate::i18n::with_language("en", || {
                let snapshot = dialog.app().snapshot();
                body(dialog, in_modern, snapshot)
            })
        });
    }
}

/// The picker controls a loaded analysis fills in and the preparing state
/// hides.
unsafe fn picker_form(dialog: &HiddenDialog) -> Vec<super::HWND> {
    use super::{DialogKind, M_MP3, M_QUEUE};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem;
    let DialogKind::Media(f) = dialog.kind() else {
        unreachable!()
    };
    vec![
        f.summary,
        f.name,
        f.kind,
        f.format,
        f.remember,
        GetDlgItem(dialog.hwnd, M_QUEUE),
        GetDlgItem(dialog.hwnd, M_MP3),
    ]
}

#[test]
fn the_picker_prepares_in_place_of_its_form_until_the_analysis_loads() {
    with_preparing_picker(|dialog, in_modern, mut snapshot| unsafe {
        use super::{
            child_rect, refresh_media, text, DialogKind, D_ADVANCED, D_CANCEL, M_QUEUE, PBS_MARQUEE,
        };
        use crate::model::{MediaFormat, MediaInfo};
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetDlgItem, GetWindowLongW, GetWindowRect, GWL_STYLE,
        };
        let edges = |rect: RECT| (rect.left, rect.top, rect.right, rect.bottom);
        let dlg = &*dialog.raw;
        let DialogKind::Media(f) = &mut (*dialog.raw).kind else {
            unreachable!()
        };
        snapshot.inspecting = true;
        refresh_media(dlg, f, &snapshot);
        assert_eq!(
            text(f.prep_title),
            "Preparing the download...",
            "modern {in_modern}"
        );
        assert!(
            text(f.prep_detail).starts_with("Getting the video information from the source."),
            "modern {in_modern}: {}",
            text(f.prep_detail)
        );
        for control in [f.prep_title, f.prep_detail, f.prep_bar] {
            assert!(
                shown(control),
                "modern {in_modern}: the preparing state shows"
            );
        }
        assert_ne!(
            GetWindowLongW(f.prep_bar, GWL_STYLE) as u32 & PBS_MARQUEE,
            0,
            "modern {in_modern}: the bar moves"
        );
        for control in picker_form(dialog) {
            assert!(
                !shown(control),
                "modern {in_modern}: the empty form is hidden"
            );
        }
        let cancel = GetDlgItem(dialog.hwnd, D_CANCEL);
        for control in [GetDlgItem(dialog.hwnd, D_ADVANCED), cancel] {
            assert!(shown(control), "modern {in_modern}: the button row stays");
        }
        let at = |control| child_rect(dialog.hwnd, control);
        assert!(
            at(f.prep_title).bottom <= at(f.prep_detail).top
                && at(f.prep_detail).bottom <= at(f.prep_bar).top
                && at(f.prep_bar).bottom <= at(cancel).top,
            "modern {in_modern}: the title, its line and the bar read down to the buttons"
        );
        let place = |window| {
            let mut rect: RECT = std::mem::zeroed();
            GetWindowRect(window, &mut rect);
            edges(rect)
        };
        let (window, button) = (place(dialog.hwnd), place(cancel));

        snapshot.inspecting = false;
        snapshot.media = Some(MediaInfo {
            title: "Clip".into(),
            formats: vec![MediaFormat {
                id: "18".into(),
                extension: "mp4".into(),
                height: Some(360),
                video_codec: Some("avc1".into()),
                audio_codec: Some("mp4a".into()),
                ..Default::default()
            }],
            ..Default::default()
        });
        refresh_media(dlg, f, &snapshot);
        assert!(f.populated, "modern {in_modern}");
        for control in [f.prep_title, f.prep_detail, f.prep_bar] {
            assert!(
                !shown(control),
                "modern {in_modern}: the preparing state is gone"
            );
        }
        for control in picker_form(dialog) {
            assert!(shown(control), "modern {in_modern}: the form shows");
        }
        assert_ne!(
            IsWindowEnabled(GetDlgItem(dialog.hwnd, M_QUEUE)),
            0,
            "modern {in_modern}: the loaded analysis can be downloaded"
        );
        assert_eq!(
            place(dialog.hwnd),
            window,
            "modern {in_modern}: the window stays"
        );
        assert_eq!(place(cancel), button, "modern {in_modern}: Cancel stays");
    });
}

#[test]
fn a_failed_analysis_shows_its_error_and_the_report_action_in_the_preparing_state() {
    with_preparing_picker(|dialog, in_modern, mut snapshot| unsafe {
        use super::{child_rect, refresh_media, text, DialogKind, M_REPORT};
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem;
        let dlg = &*dialog.raw;
        let DialogKind::Media(f) = &mut (*dialog.raw).kind else {
            unreachable!()
        };
        snapshot.inspecting = true;
        refresh_media(dlg, f, &snapshot);
        snapshot.inspecting = false;
        snapshot.inspect_error = Some("The site refused the request.".into());
        refresh_media(dlg, f, &snapshot);
        assert_eq!(
            text(f.prep_title),
            "Downloadable video options could not be verified for this source.",
            "modern {in_modern}"
        );
        assert!(
            text(f.prep_detail).starts_with("The reason is below. Report problem"),
            "modern {in_modern}: {}",
            text(f.prep_detail)
        );
        assert!(
            shown(f.prep_title) && shown(f.prep_detail),
            "modern {in_modern}"
        );
        assert!(
            !shown(f.prep_bar),
            "modern {in_modern}: nothing is moving any more"
        );
        let error = dialog.error_line();
        assert_eq!(
            text(error),
            "The site refused the request.",
            "modern {in_modern}"
        );
        assert!(shown(error), "modern {in_modern}: the reason shows");
        let report = GetDlgItem(dialog.hwnd, M_REPORT);
        assert!(
            shown(report) && IsWindowEnabled(report) != 0,
            "modern {in_modern}: the failure can be reported"
        );
        for control in picker_form(dialog) {
            assert!(!shown(control), "modern {in_modern}: no empty form is left");
        }
        let at = |control| child_rect(dialog.hwnd, control);
        assert!(
            at(f.prep_detail).bottom <= at(error).top && at(error).bottom <= at(report).top,
            "modern {in_modern}: the reason is below the line and above its action"
        );
    });
}

#[test]
fn a_preparing_picker_starts_nothing_and_closes_on_escape_or_cancel() {
    with_preparing_picker(|dialog, in_modern, mut snapshot| unsafe {
        use super::{refresh_media, text, DialogKind, D_CANCEL, M_QUEUE};
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetDlgItem, SendMessageW, BM_CLICK, WM_COMMAND,
        };
        let dlg = &*dialog.raw;
        let DialogKind::Media(f) = &mut (*dialog.raw).kind else {
            unreachable!()
        };
        snapshot.inspecting = true;
        refresh_media(dlg, f, &snapshot);
        let prep_title = f.prep_title;
        assert!(
            press(dialog, VK_RETURN),
            "modern {in_modern}: Enter is handled"
        );
        assert!(
            dialog.is_open(),
            "modern {in_modern}: Enter did not close the picker"
        );
        SendMessageW(dialog.hwnd, WM_COMMAND, M_QUEUE as usize, 0);
        assert!(dialog.is_open(), "modern {in_modern}");
        assert_eq!(
            text(dialog.error_line()),
            "A download cannot start before the analysis loads into this window.",
            "modern {in_modern}: a posted Download is refused"
        );
        assert!(
            dialog.app().snapshot().jobs.is_empty(),
            "modern {in_modern}: nothing was queued"
        );
        assert!(shown(prep_title), "modern {in_modern}: still preparing");
        if in_modern {
            assert!(press(dialog, VK_ESCAPE), "Escape is handled");
        } else {
            SendMessageW(GetDlgItem(dialog.hwnd, D_CANCEL), BM_CLICK, 0, 0);
        }
        assert!(!dialog.is_open(), "modern {in_modern}: the picker closed");
    });
}

#[test]
fn advanced_options_open_the_form_before_the_analysis_loads() {
    with_preparing_picker(|dialog, in_modern, mut snapshot| unsafe {
        use super::{refresh_media, DialogKind, D_ADVANCED, M_RENEW};
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetDlgItem, SendMessageW, WM_COMMAND};
        let dlg = &*dialog.raw;
        let DialogKind::Media(f) = &mut (*dialog.raw).kind else {
            unreachable!()
        };
        snapshot.inspecting = true;
        refresh_media(dlg, f, &snapshot);
        SendMessageW(dialog.hwnd, WM_COMMAND, D_ADVANCED as usize, 0);
        let DialogKind::Media(f) = &mut (*dialog.raw).kind else {
            unreachable!()
        };
        // The source of a pending job can be refreshed without the analysis.
        for control in picker_form(dialog)
            .into_iter()
            .chain([f.renew_job, GetDlgItem(dialog.hwnd, M_RENEW)])
        {
            assert!(shown(control), "modern {in_modern}: the form shows");
        }
        refresh_media(dlg, f, &snapshot);
        for control in [f.prep_title, f.prep_detail, f.prep_bar] {
            assert!(!shown(control), "modern {in_modern}: and stays");
        }
        assert!(shown(f.name), "modern {in_modern}");
    });
}

#[test]
fn enter_in_the_external_subtitle_fields_adds_the_subtitle() {
    use super::{set_text, DialogKind};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SetFocus, VK_RETURN};

    with_dialog(media_kind, 640, 420, |dialog| {
        let DialogKind::Media(f) = dialog.kind() else {
            unreachable!()
        };
        let (url, language) = (f.external_url, f.external_language);
        for (round, field) in [url, language].into_iter().enumerate() {
            unsafe {
                set_text(url, "https://subs.example.test/en.vtt");
                set_text(language, "en");
                SetFocus(field);
            }
            assert!(press_in(dialog, field, VK_RETURN));
            let DialogKind::Media(f) = dialog.kind() else {
                unreachable!()
            };
            assert_eq!(
                f.external_values.len(),
                round + 1,
                "Enter in the field added a subtitle"
            );
        }
    });
}

#[test]
fn enter_presses_the_default_button_of_the_new_download_dialog() {
    use super::text;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;

    with_dialog(add_kind, 620, 340, |dialog| {
        assert!(press(dialog, VK_RETURN), "Enter is handled by the dialog");
        assert!(
            !unsafe { text(dialog.error_line()) }.is_empty(),
            "Continue ran and refused the empty link list"
        );
    });
}

#[test]
fn enter_in_the_links_box_stays_a_new_line() {
    use super::{text, DialogKind};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_RETURN};

    with_dialog(add_kind, 620, 340, |dialog| {
        let DialogKind::Add(f) = dialog.kind() else {
            unreachable!()
        };
        unsafe { SetFocus(f.urls) };
        assert_eq!(unsafe { GetFocus() }, f.urls, "the links box has the focus");
        // The dialog manager hands the key to the box, which turns it into
        // a character once the queue is pumped.
        assert!(press_in(dialog, f.urls, VK_RETURN));
        pump_messages();
        assert_eq!(unsafe { text(f.urls) }, "\r\n", "the box got a new line");
        assert!(
            unsafe { text(dialog.error_line()) }.is_empty(),
            "Continue was not pressed"
        );
    });
}

/// The download windows open for the job `id`.
fn job_windows(id: &str) -> Vec<super::HWND> {
    unsafe {
        super::owned_dialogs(std::ptr::null_mut())
            .into_iter()
            .filter(|&hwnd| {
                let state = super::dialog_state(hwnd);
                !state.is_null()
                    && matches!(&(*state).kind, super::DialogKind::Progress(f) if f.ids == [id])
            })
            .collect()
    }
}

/// New download's OK with `links` and `schedule` typed in; returns the app
/// and the ids of the jobs it added.
fn add_from_new_download(
    dialog: &HiddenDialog,
    links: &str,
    schedule: &str,
) -> (crate::app::App, Vec<String>) {
    use super::{set_text, DialogKind, D_ADD_OK};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_COMMAND};

    let DialogKind::Add(f) = dialog.kind() else {
        unreachable!()
    };
    unsafe {
        set_text(f.urls, links);
        set_text(f.schedule, schedule);
        SendMessageW(dialog.hwnd, WM_COMMAND, D_ADD_OK as usize, 0);
    }
    // The downloads are added on a worker, which tells the dialog when it is done.
    wait_until("OK added the downloads", || {
        pump_messages();
        !dialog.is_open()
    });
    let app = dialog.app().clone();
    let ids = app
        .snapshot()
        .jobs
        .iter()
        .map(|job| job.id.clone())
        .collect();
    (app, ids)
}

#[test]
fn new_download_with_one_link_that_starts_now_opens_one_download_window() {
    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow;

    with_dialog(add_kind, 620, 340, |dialog| {
        // A closed loopback port: the download fails without leaving the machine.
        let (app, ids) = add_from_new_download(dialog, "http://127.0.0.1:9/one.zip", "");
        let [id] = ids.as_slice() else {
            panic!("one download was added: {ids:?}")
        };
        let windows = job_windows(id);
        assert_eq!(windows.len(), 1, "the download has one window");
        unsafe { super::open_job_view(std::ptr::null_mut(), app, vec![id.clone()]) };
        assert_eq!(
            job_windows(id),
            windows,
            "opening it again brings the same window forward"
        );
        for hwnd in windows {
            unsafe { DestroyWindow(hwnd) };
        }
    });
}

#[test]
fn new_download_with_several_links_or_a_later_start_opens_no_download_window() {
    for (links, schedule) in [
        ("http://127.0.0.1:9/a.zip\r\nhttp://127.0.0.1:9/b.zip", ""),
        ("http://127.0.0.1:9/later.zip", "2099-01-01 10:00"),
    ] {
        with_dialog(add_kind, 620, 340, |dialog| {
            let (_, ids) = add_from_new_download(dialog, links, schedule);
            assert!(!ids.is_empty(), "the downloads were added");
            for id in &ids {
                assert!(job_windows(id).is_empty(), "{links} {schedule}: no window");
            }
        });
    }
}

#[test]
fn a_browser_hand_over_opens_one_download_window_and_other_adds_none() {
    use crate::model::{Action, AddRequest, DownloadKind};
    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow;

    with_dialog(add_kind, 620, 340, |dialog| {
        let app = dialog.app().clone();
        let request = |name: &str| AddRequest {
            url: format!("http://127.0.0.1:9/{name}.zip"),
            kind: DownloadKind::File,
            ..Default::default()
        };
        let handed = app
            .dispatch_result(Action::BrowserAdd {
                request: request("handed-over"),
            })
            .unwrap()
            .job_ids;
        let plain = app
            .dispatch_result(Action::Add {
                request: request("plain"),
            })
            .unwrap()
            .job_ids;
        unsafe { super::open_handed_over_job_views(std::ptr::null_mut(), &app) };
        let windows = job_windows(&handed[0]);
        assert_eq!(windows.len(), 1, "the hand-over has one window");
        assert!(job_windows(&plain[0]).is_empty(), "a plain add has none");
        app.dispatch(Action::ResumeAll).unwrap();
        app.dispatch(Action::RetryFailed).unwrap();
        unsafe { super::open_handed_over_job_views(std::ptr::null_mut(), &app) };
        assert_eq!(job_windows(&handed[0]), windows, "it opens once");
        assert!(
            job_windows(&plain[0]).is_empty(),
            "resuming or retrying opens no window"
        );
        for hwnd in windows {
            unsafe { DestroyWindow(hwnd) };
        }
    });
}

fn queues_kind() -> super::DialogKind {
    use std::ptr::null_mut;
    super::DialogKind::Queues(super::QueueFields {
        list: null_mut(),
        ids: Vec::new(),
        name: null_mut(),
        concurrency: null_mut(),
        completion: null_mut(),
        countdown: null_mut(),
        enabled: null_mut(),
        windows: null_mut(),
        quota: null_mut(),
        program: null_mut(),
        arguments: null_mut(),
        delay: null_mut(),
        job_ids: Vec::new(),
    })
}

/// Every multi-line edit control of the dialog.
fn multiline_edits(dialog: &HiddenDialog) -> Vec<super::HWND> {
    use super::{window_class, BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, GetWindowLongPtrW, ES_MULTILINE, GWL_STYLE,
    };

    unsafe extern "system" fn collect(child: HWND, found: LPARAM) -> BOOL {
        let found = &mut *(found as *mut Vec<HWND>);
        let style = GetWindowLongPtrW(child, GWL_STYLE) as u32;
        if window_class(child).eq_ignore_ascii_case("Edit") && style & ES_MULTILINE as u32 != 0 {
            found.push(child);
        }
        1
    }
    let mut found: Vec<HWND> = Vec::new();
    unsafe { EnumChildWindows(dialog.hwnd, Some(collect), &mut found as *mut _ as LPARAM) };
    found
}

/// Shift held down in the key state of this thread, which is where
/// `GetKeyState` reads it, until the value is dropped. No input is sent.
pub(super) struct ShiftHeld([u8; 256]);

impl ShiftHeld {
    pub(super) fn new() -> Self {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            GetKeyboardState, SetKeyboardState, VK_SHIFT,
        };
        let mut state = [0u8; 256];
        unsafe { GetKeyboardState(state.as_mut_ptr()) };
        let before = state;
        state[VK_SHIFT as usize] = 0x80;
        unsafe { SetKeyboardState(state.as_ptr()) };
        Self(before)
    }
}

impl Drop for ShiftHeld {
    fn drop(&mut self) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetKeyboardState;
        unsafe { SetKeyboardState(self.0.as_ptr()) };
    }
}

/// Tab, or Shift+Tab when `backwards`, typed into `edit` moves the focus to
/// the next, or previous, control of the dialog and leaves the text of the
/// box alone.
fn assert_tab_leaves(dialog: &HiddenDialog, edit: super::HWND, what: &str, backwards: bool) {
    use super::text;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_TAB};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetNextDlgTabItem;

    unsafe {
        let before = text(edit);
        SetFocus(edit);
        assert_eq!(GetFocus(), edit, "{what} has the focus");
        let next = GetNextDlgTabItem(dialog.hwnd, edit, backwards.into());
        assert!(!next.is_null() && next != edit, "{what} has a target");
        let _shift = backwards.then(ShiftHeld::new);
        assert!(press_in(dialog, edit, VK_TAB), "{what}: Tab is handled");
        pump_messages();
        assert_eq!(text(edit), before, "{what}: Tab typed nothing");
        assert_eq!(
            GetFocus(),
            next,
            "{what}: Tab moved the focus (backwards: {backwards})"
        );
    }
}

#[test]
fn tab_leaves_the_links_box() {
    use super::DialogKind;

    with_dialog(add_kind, 620, 340, |dialog| {
        let DialogKind::Add(f) = dialog.kind() else {
            unreachable!()
        };
        assert_tab_leaves(dialog, f.urls, "the links box", false);
    });
}

#[test]
fn shift_tab_leaves_the_links_box_backwards() {
    use super::DialogKind;

    with_dialog(add_kind, 620, 340, |dialog| {
        let DialogKind::Add(f) = dialog.kind() else {
            unreachable!()
        };
        assert_tab_leaves(dialog, f.urls, "the links box", true);
    });
}

#[test]
fn tab_leaves_the_time_windows_and_program_arguments_boxes() {
    use super::DialogKind;

    with_dialog(queues_kind, 700, 470, |dialog| {
        let DialogKind::Queues(f) = dialog.kind() else {
            unreachable!()
        };
        assert_tab_leaves(dialog, f.windows, "the time windows box", false);
        assert_tab_leaves(dialog, f.arguments, "the program arguments box", false);
    });
}

#[test]
fn tab_leaves_the_read_only_status_box() {
    use super::DialogKind;

    with_dialog(tools_kind, 700, 470, |dialog| {
        let DialogKind::Tools(f) = dialog.kind() else {
            unreachable!()
        };
        assert_tab_leaves(dialog, f.status, "the status box", false);
    });
}

#[test]
fn tab_leaves_every_multi_line_edit_of_the_dialogs() {
    type Case = (&'static str, fn() -> super::DialogKind, i32, i32, usize);
    let dialogs: [Case; 3] = [
        ("New download", add_kind, 620, 340, 1),
        ("Queues", queues_kind, 700, 470, 2),
        ("Media tools", tools_kind, 700, 470, 1),
    ];
    for (name, make, width, height, boxes) in dialogs {
        with_dialog(make, width, height, |dialog| {
            let edits = multiline_edits(dialog);
            assert_eq!(edits.len(), boxes, "{name}: multi-line edits found");
            for edit in edits {
                assert_tab_leaves(dialog, edit, name, false);
                assert_tab_leaves(dialog, edit, name, true);
            }
        });
    }
}

#[test]
fn enter_in_the_queue_boxes_stays_a_new_line() {
    use super::{text, DialogKind};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SetFocus, VK_RETURN};

    with_dialog(queues_kind, 700, 470, |dialog| {
        let DialogKind::Queues(f) = dialog.kind() else {
            unreachable!()
        };
        for (edit, what) in [
            (f.windows, "the time windows box"),
            (f.arguments, "the program arguments box"),
        ] {
            let before = unsafe { text(edit) };
            unsafe { SetFocus(edit) };
            assert!(press_in(dialog, edit, VK_RETURN));
            pump_messages();
            assert_eq!(
                unsafe { text(edit) },
                format!("\r\n{before}"),
                "{what} got a new line"
            );
        }
        assert!(dialog.is_open(), "no default button was pressed");
    });
}

/// The alert's long body and the job view's details are multi-line edits of
/// windows that are not `CLASS_DIALOG` windows; they come from the same
/// `control`.
#[test]
fn tab_leaves_a_multi_line_edit_outside_the_dialogs() {
    use super::{control, dialog_message};
    use std::ptr::null_mut;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_TAB};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, ES_MULTILINE, ES_READONLY, MSG, WM_KEYDOWN, WS_CHILD, WS_POPUP, WS_TABSTOP,
        WS_VISIBLE,
    };

    on_private_desktop(|| unsafe {
        let parent = control(null_mut(), "STATIC", "", WS_POPUP, 0, 0);
        let details = control(
            parent,
            "EDIT",
            "Select a job.",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_MULTILINE as u32 | ES_READONLY as u32,
            0,
            1,
        );
        let next = control(parent, "EDIT", "", WS_CHILD | WS_VISIBLE | WS_TABSTOP, 0, 2);
        SetFocus(details);
        assert_eq!(GetFocus(), details, "the details box has the focus");
        let mut msg: MSG = std::mem::zeroed();
        msg.hwnd = details;
        msg.message = WM_KEYDOWN;
        msg.wParam = VK_TAB as usize;
        assert!(dialog_message(parent, &msg));
        let focus = GetFocus();
        DestroyWindow(parent);
        assert_eq!(focus, next, "Tab moved the focus on");
    });
}

#[test]
fn enter_presses_the_push_button_that_has_the_focus() {
    use super::{set_text, DialogKind, D_CANCEL};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_RETURN};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem;

    with_dialog(speed_kind, 420, 150, |dialog| {
        let DialogKind::Speed(f) = dialog.kind() else {
            unreachable!()
        };
        unsafe {
            set_text(f.edit, "512");
            let cancel = GetDlgItem(dialog.hwnd, D_CANCEL);
            SetFocus(cancel);
            assert_eq!(GetFocus(), cancel, "Cancel has the focus");
            assert!(press_in(dialog, cancel, VK_RETURN));
        }
        assert!(!dialog.is_open(), "Cancel closed the dialog");
        assert_eq!(
            dialog.app().snapshot().settings.speed_limit_kib,
            0,
            "Apply did not run"
        );
    });
}
/// Clicks a row of a list box the way the mouse does.
fn click_row(list: super::HWND, row: usize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SendMessageW, LB_GETITEMHEIGHT, WM_LBUTTONDOWN, WM_LBUTTONUP,
    };
    unsafe {
        let height = SendMessageW(list, LB_GETITEMHEIGHT, 0, 0) as isize;
        let point = ((row as isize * height + height / 2) << 16) | 8;
        SendMessageW(list, WM_LBUTTONDOWN, 1, point);
        SendMessageW(list, WM_LBUTTONUP, 0, point);
    }
}

/// Presses a button of the dialog.
fn command(dialog: &HiddenDialog, id: i32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_COMMAND};
    unsafe { SendMessageW(dialog.hwnd, WM_COMMAND, id as usize, 0) };
}

/// One tick of the timer that keeps the dialog up to date.
fn tick(dialog: &HiddenDialog) {
    unsafe { super::dialog_timer(&mut *dialog.raw) };
}

fn scratch(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join("ssdownload-list-test").join(name)
}

fn rules_kind() -> super::DialogKind {
    use std::ptr::null_mut;
    super::DialogKind::Rules(super::RuleFields {
        list: null_mut(),
        ids: Vec::new(),
        host: null_mut(),
        extensions: null_mut(),
        dir: null_mut(),
        subdomains: null_mut(),
        file: null_mut(),
        video: null_mut(),
        audio: null_mut(),
        priority: null_mut(),
    })
}

#[test]
fn a_folder_rule_for_file_types_is_saved_without_a_host() {
    use super::{set_text, text, DialogKind, R_SAVE};

    with_dialog(rules_kind, 700, 470, |dialog| {
        let DialogKind::Rules(f) = dialog.kind() else {
            unreachable!()
        };
        unsafe {
            set_text(f.dir, &scratch("archives").to_string_lossy());
            command(dialog, R_SAVE);
            assert!(
                !text(dialog.error_line()).is_empty(),
                "a rule for everything is refused"
            );
            set_text(f.extensions, "*.ZIP; .7z");
            command(dialog, R_SAVE);
            let rules = dialog.app().snapshot().settings.folder_rules;
            assert_eq!(rules.len(), 1, "{}", text(dialog.error_line()));
            assert_eq!(rules[0].host, "");
            assert_eq!(rules[0].extensions, ["zip", "7z"]);
            set_text(f.extensions, "typed");
            click_row(f.list, 0);
            assert_eq!(text(f.extensions), "zip, 7z");
        }
    });
}

/// The New download windows open for a browser hand-over.
fn ask_windows() -> Vec<super::HWND> {
    unsafe {
        super::owned_dialogs(std::ptr::null_mut())
            .into_iter()
            .filter(|&hwnd| {
                let state = super::dialog_state(hwnd);
                !state.is_null()
                    && matches!(&(*state).kind, super::DialogKind::Add(f) if f.asked.is_some())
            })
            .collect()
    }
}

#[test]
fn a_browser_download_is_asked_about_in_new_download_one_window_at_a_time() {
    use super::{set_text, text, DialogKind, D_ADD_OK, D_CANCEL};
    use crate::model::{Action, AddRequest, DownloadKind, JobState};
    use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyWindow, SendMessageW, WM_COMMAND};

    with_dialog(add_kind, 620, 340, |dialog| {
        let app = dialog.app().clone();
        let mut settings = app.snapshot().settings;
        settings.ask_browser_downloads = true;
        app.update_settings_quiet(settings).unwrap();
        let hand_over = |name: &str| {
            app.dispatch_result(Action::BrowserAdd {
                request: AddRequest {
                    url: format!("http://127.0.0.1:9/{name}"),
                    kind: DownloadKind::File,
                    filename: Some(format!("{name}.zip")),
                    referer: Some("http://127.0.0.1:9/page".into()),
                    request_id: Some(name.into()),
                    ..Default::default()
                },
            })
            .unwrap()
        };
        let state = |name: &str| {
            app.dispatch_result(Action::AddStatus {
                request_ids: vec![name.into()],
            })
            .unwrap()
            .add_status
            .unwrap()[0]
                .state
        };
        hand_over("first");
        hand_over("second");
        let open = || unsafe { super::open_browser_ask(std::ptr::null_mut(), &app) };
        open();
        open();
        let [window] = ask_windows()[..] else {
            panic!("one window at a time")
        };
        unsafe {
            let DialogKind::Add(f) = &(*super::dialog_state(window)).kind else {
                unreachable!()
            };
            assert_eq!(text(f.urls), "http://127.0.0.1:9/first");
            assert_eq!(text(f.filename), "first.zip");
            SendMessageW(window, WM_COMMAND, D_CANCEL as usize, 0);
        }
        assert_eq!(state("first"), Some(JobState::Failed), "refused");
        assert!(app.snapshot().jobs.is_empty(), "nothing is left behind");

        open();
        let [window] = ask_windows()[..] else {
            panic!("the next one follows")
        };
        let chosen = dialog.root.join("chosen");
        unsafe {
            let DialogKind::Add(f) = &(*super::dialog_state(window)).kind else {
                unreachable!()
            };
            set_text(f.dir, &chosen.to_string_lossy());
            SendMessageW(window, WM_COMMAND, D_ADD_OK as usize, 0);
        }
        // The download is added on a worker, which tells the window when it is done.
        wait_until("OK added the download", || {
            pump_messages();
            ask_windows().is_empty()
        });
        let jobs = app.snapshot().jobs;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].path, chosen.join("second.zip"));
        assert_eq!(
            jobs[0].request.referer.as_deref(),
            Some("http://127.0.0.1:9/page"),
            "what the browser sent stays with the download"
        );
        assert!(app.browser_ask().is_none());
        for hwnd in job_windows(&jobs[0].id) {
            unsafe { DestroyWindow(hwnd) };
        }
    });
}

#[test]
fn new_download_leaves_the_folder_to_the_rules_until_the_user_changes_it() {
    use super::{collect_add, set_text, DialogKind};

    with_dialog(add_kind, 620, 340, |dialog| {
        let DialogKind::Add(f) = dialog.kind() else {
            unreachable!()
        };
        let folder = || {
            unsafe { collect_add(f, false) }.unwrap()[0]
                .directory
                .clone()
        };
        unsafe { set_text(f.urls, "http://127.0.0.1:9/a.zip") };
        assert_eq!(folder(), None);
        let chosen = dialog.root.join("chosen");
        unsafe { set_text(f.dir, &chosen.to_string_lossy()) };
        assert_eq!(folder(), Some(chosen));
    });
}

#[test]
fn settings_save_the_question_for_browser_downloads_and_the_program_for_files() {
    use super::{collect_settings, set_check, set_text, DialogKind};

    with_dialog(
        || settings_kind(crate::model::UiMode::Advanced),
        720,
        463,
        |dialog| {
            let DialogKind::Settings(f) = dialog.kind() else {
                unreachable!()
            };
            unsafe {
                // The test profile has no download folder of its own, and Settings asks for one.
                set_text(f.dir, &std::env::temp_dir().to_string_lossy());
                let before = collect_settings(f).ok().unwrap();
                assert!(!before.ask_browser_downloads);
                assert!(before.file_program.as_os_str().is_empty());
                assert_eq!(before.file_program_arguments, "{file}");
                set_check(f.ask, true);
                set_text(f.file_program, r"C:\Tools\scan.exe");
                set_text(f.file_arguments, "-quick {file}");
                let after = collect_settings(f).ok().unwrap();
                assert!(after.ask_browser_downloads);
                assert_eq!(
                    after.file_program,
                    std::path::Path::new(r"C:\Tools\scan.exe")
                );
                assert_eq!(after.file_program_arguments, "-quick {file}");
            }
        },
    );
}

#[test]
fn folder_rules_follow_the_selected_row() {
    use super::{check, set_text, text, DialogKind, R_SAVE};
    use crate::model::{Action, DownloadKind, FolderRule};

    let rule = |host: &str, kind, priority| FolderRule {
        id: uuid::Uuid::new_v4().to_string(),
        host: host.into(),
        include_subdomains: true,
        kinds: vec![kind],
        extensions: Vec::new(),
        destination: scratch(host),
        priority,
        enabled: true,
    };
    let seed = |app: &crate::app::App| {
        let mut settings = app.snapshot().settings;
        settings.folder_rules = vec![
            rule("first.example", DownloadKind::File, 1),
            rule("second.example", DownloadKind::Video, 7),
        ];
        app.dispatch(Action::SetSettings { settings }).unwrap();
    };
    with_seeded_dialog(seed, rules_kind, 700, 470, |dialog| {
        let DialogKind::Rules(f) = dialog.kind() else {
            unreachable!()
        };
        let before = dialog.app().snapshot().settings.folder_rules;
        unsafe {
            click_row(f.list, 0);
            assert_eq!(text(f.host), "first.example");
            set_text(f.host, "typed.example");
            tick(dialog);
            assert_eq!(text(f.host), "typed.example", "a tick keeps what was typed");

            click_row(f.list, 1);
            assert_eq!(text(f.host), "second.example", "another row replaces it");
            assert_eq!(text(f.dir), scratch("second.example").to_string_lossy());
            assert_eq!(text(f.priority), "7");
            assert!(check(f.video) && !check(f.file), "the kind is shown");

            command(dialog, R_SAVE);
            assert_eq!(
                dialog.app().snapshot().settings.folder_rules,
                before,
                "saving the selected rule unchanged writes nothing else"
            );

            set_text(f.dir, &scratch("moved").to_string_lossy());
            command(dialog, R_SAVE);
        }
        let rules = dialog.app().snapshot().settings.folder_rules;
        assert_eq!(rules[0], before[0], "the first rule is untouched");
        assert_eq!(rules[1].destination, scratch("moved"));
        assert_eq!(rules[1].host, before[1].host);
        assert_eq!(rules.len(), 2);
    });
}

#[test]
fn sync_records_follow_the_selected_row() {
    use super::{check, set_text, text, DialogKind, SyncFields, Y_SAVE};
    use crate::model::{Action, SyncPolicy};
    use std::ptr::null_mut;

    let policy = |name: &str, minutes| SyncPolicy {
        id: uuid::Uuid::new_v4().to_string(),
        url: format!("https://{name}.example/file.txt"),
        destination: scratch(name),
        enabled: false,
        interval_minutes: minutes,
        ..SyncPolicy::default()
    };
    let seed = |app: &crate::app::App| {
        let mut settings = app.snapshot().settings;
        settings.synchronization_policies = vec![policy("first", 30), policy("second", 90)];
        app.dispatch(Action::SetSettings { settings }).unwrap();
    };
    let kind = || {
        DialogKind::Synchronization(SyncFields {
            list: null_mut(),
            ids: Vec::new(),
            url: null_mut(),
            dir: null_mut(),
            interval: null_mut(),
            overwrite: null_mut(),
            enabled: null_mut(),
        })
    };
    with_seeded_dialog(seed, kind, 700, 470, |dialog| {
        let DialogKind::Synchronization(f) = dialog.kind() else {
            unreachable!()
        };
        let before = dialog.app().snapshot().settings.synchronization_policies;
        unsafe {
            click_row(f.list, 0);
            assert_eq!(text(f.interval), "30");
            set_text(f.interval, "45");
            tick(dialog);
            assert_eq!(text(f.interval), "45", "a tick keeps what was typed");

            click_row(f.list, 1);
            assert_eq!(text(f.url), "https://second.example/file.txt");
            assert_eq!(text(f.interval), "90", "another row replaces it");
            assert!(!check(f.enabled));

            command(dialog, Y_SAVE);
            assert_eq!(
                dialog.app().snapshot().settings.synchronization_policies,
                before,
                "saving the selected record unchanged writes nothing else"
            );

            set_text(f.interval, "15");
            command(dialog, Y_SAVE);
        }
        let policies = dialog.app().snapshot().settings.synchronization_policies;
        assert_eq!(policies[0], before[0], "the first record is untouched");
        assert_eq!(policies[1].interval_minutes, 15);
        assert_eq!(policies[1].url, before[1].url);
        assert_eq!(policies.len(), 2);
    });
}

fn sync_kind() -> super::DialogKind {
    use std::ptr::null_mut;
    super::DialogKind::Synchronization(super::SyncFields {
        list: null_mut(),
        ids: Vec::new(),
        url: null_mut(),
        dir: null_mut(),
        interval: null_mut(),
        overwrite: null_mut(),
        enabled: null_mut(),
    })
}

/// The wizard's second page. Until a test gives it a state it shows a failed install.
fn wizard_tools_kind() -> super::DialogKind {
    super::DialogKind::WizardTools(super::WizardToolsFields::new(None))
}

/// Shows the wizard's second page as it is with a running install at `progress`, one that has
/// failed for the reason `error`, or neither: a finished one.
fn show_tools_install(
    dialog: &HiddenDialog,
    progress: Option<crate::model::ToolProgress>,
    error: Option<String>,
) {
    let mut snapshot = dialog.app().snapshot();
    snapshot.installing_tools = progress.is_some();
    for tool in &mut snapshot.tools {
        tool.installed = error.is_none();
    }
    snapshot.tool_progress = progress;
    snapshot.tools_error = error;
    unsafe {
        let super::DialogKind::WizardTools(f) = &mut (*dialog.raw).kind else {
            unreachable!()
        };
        super::refresh_wizard_tools(&*dialog.raw, f, &snapshot);
    }
}

/// A download that goes on after its connection was lost, the longest step an install shows.
fn tools_install_running(dialog: &HiddenDialog) {
    let progress = crate::model::ToolProgress {
        name: crate::tools::component_title("yt-dlp"),
        message: crate::i18n::ui(
            "Bağlantı kesildi; indirme kaldığı yerden sürdürülüyor",
            "Connection lost; resuming the download",
        )
        .into(),
        downloaded: 45,
        total: Some(100),
    };
    show_tools_install(dialog, Some(progress), None);
}

fn tools_install_failed(dialog: &HiddenDialog) {
    let error = crate::i18n::ui_format!(
        "Video ve ses desteği: {error:#}",
        "Video and audio support: {error:#}",
        error = crate::i18n::ui(
            "Kurulu medya bileşenlerinin bütünlüğü doğrulanamadı; uygulama bunları yeniden indirir",
            "The integrity of the installed media components could not be verified; the app downloads them again",
        )
    );
    show_tools_install(dialog, None, Some(error));
}

fn wizard_kind(simple: bool) -> super::DialogKind {
    use std::ptr::null_mut;
    super::DialogKind::Wizard(super::WizardFields {
        modes: super::UsageModes {
            video: true,
            file: true,
            audio: true,
        },
        simple,
        modern: super::modern(),
        intro_lines: 1,
        caption_lines: 0,
        video: null_mut(),
        file: null_mut(),
        audio: null_mut(),
        simple_card: null_mut(),
        advanced_card: null_mut(),
        classic_card: null_mut(),
        modern_card: null_mut(),
        note: null_mut(),
        start: null_mut(),
    })
}

fn crawler_kind() -> super::DialogKind {
    use std::ptr::null_mut;
    super::DialogKind::Crawler(super::CrawlerFields {
        url: null_mut(),
        depth: null_mut(),
        pages: null_mut(),
        candidates: null_mut(),
        list: null_mut(),
        result: None,
        pending: None,
    })
}

fn page_links_kind() -> super::DialogKind {
    let links = [
        ("https://files.example/part-1.zip", "First part"),
        ("https://files.example/My%20Notes.PDF", ""),
        ("ftp://files.example/disc.iso", "Disc image"),
    ];
    super::DialogKind::PageLinks(super::PageLinksFields::new(crate::model::PageLinks {
        page_url: "https://site.example/list".into(),
        links: links
            .map(|(url, label)| crate::model::PageLink {
                url: url.into(),
                label: label.into(),
            })
            .into(),
        truncated: true,
    }))
}

fn events_kind() -> super::DialogKind {
    super::DialogKind::Events(super::EventFields {
        list: std::ptr::null_mut(),
        rendered: Vec::new(),
    })
}

fn job_log_kind() -> super::DialogKind {
    super::DialogKind::JobLog(super::JobLogFields {
        job: "job".into(),
        list: std::ptr::null_mut(),
        rendered: Vec::new(),
        stamp: None,
    })
}

/// The visible part of every control of a dialog that scrolls under a
/// pinned bar, in client coordinates: its rectangle cut by its window
/// region, if it has one. Pinned controls and hidden ones are left out.
unsafe fn page_parts(dlg: &super::DialogUi) -> Vec<(super::HWND, super::RECT)> {
    use super::*;
    let pinned = pinned_controls(dlg);
    let mut parts = Vec::new();
    let mut child = GetWindow(dlg.hwnd, GW_CHILD);
    while !child.is_null() {
        if !pinned.contains(&child) && GetWindowLongW(child, GWL_STYLE) as u32 & WS_VISIBLE != 0 {
            let mut rect = child_rect(dlg.hwnd, child);
            let mut region: RECT = zeroed();
            if GetWindowRgnBox(child, &mut region) != RGN_ERROR {
                rect.bottom = rect.top + region.bottom.min(rect.bottom - rect.top);
            }
            parts.push((child, rect));
        }
        child = GetWindow(child, GW_HWNDNEXT);
    }
    parts
}

#[test]
fn modern_settings_on_a_short_screen_scroll_their_page_under_a_pinned_command_bar() {
    use super::*;
    for dark in [false, true] {
        with_themed_dialog(
            dark,
            || {
                super::set_modern(true);
                settings_kind(crate::model::UiMode::Advanced)
            },
            720,
            420,
            |dialog| unsafe {
                let dlg = &*dialog.raw;
                let mut client: RECT = zeroed();
                GetClientRect(dialog.hwnd, &mut client);
                let footer = client.bottom - scale(ADD_FOOTER, dlg.dpi);
                let end = page_end(dlg).expect("Modern Settings pin their command bar");
                let range = dlg.scroll_range.get();
                assert!(range > 0, "dark {dark}: the page is taller than the window");
                let edges = |rect: RECT| (rect.left, rect.top, rect.right, rect.bottom);
                let at = |id: i32| edges(child_rect(dialog.hwnd, GetDlgItem(dialog.hwnd, id)));
                let save = at(S_OK);
                let cancel = at(D_CANCEL);
                let error = edges(child_rect(dialog.hwnd, dlg.error));
                // The surface under the bar and the error line spans the window's
                // width from the end of the page down, on top of every control.
                assert_eq!(
                    at(S_BAR),
                    (0, end, client.right, client.bottom),
                    "dark {dark}"
                );
                assert_eq!(
                    GetWindow(dialog.hwnd, GW_CHILD),
                    GetDlgItem(dialog.hwnd, S_BAR),
                    "dark {dark}: the surface is the topmost control"
                );
                assert!(
                    save.1 >= footer && save.3 <= client.bottom && error.1 >= end,
                    "dark {dark}: Save on the bar and the error line under the page"
                );
                let check = |at_: &str| {
                    // The bar and the error line stay where they are.
                    assert_eq!(at(S_OK), save, "dark {dark}, {at_}: Save");
                    assert_eq!(at(D_CANCEL), cancel, "dark {dark}, {at_}: Cancel");
                    assert_eq!(
                        edges(child_rect(dialog.hwnd, dlg.error)),
                        error,
                        "dark {dark}, {at_}: the error line"
                    );
                    assert_eq!(page_end(dlg), Some(end), "dark {dark}, {at_}");
                    // Nothing of the page shows under its end or past the right edge.
                    let parts = page_parts(dlg);
                    assert!(parts.len() > 20, "dark {dark}, {at_}: the page's controls");
                    for (control, part) in parts {
                        let id = GetDlgCtrlID(control);
                        // The surface on top clips what the page paints.
                        assert!(
                            GetWindowLongW(control, GWL_STYLE) as u32 & WS_CLIPSIBLINGS != 0,
                            "dark {dark}, {at_}: control {id} is not clipped by the surface"
                        );
                        assert!(
                            part.bottom <= end || part.bottom <= part.top,
                            "dark {dark}, {at_}: control {id} shows down to {} past the page's end at {end}",
                            part.bottom
                        );
                        assert!(
                            part.right <= client.right,
                            "dark {dark}, {at_}: control {id} reaches {} past {}",
                            part.right,
                            client.right
                        );
                    }
                };
                check("the top");
                let palette = main_palette(dialog.hwnd);
                let card = card_palette(dialog.hwnd).card;
                // What the window paints under the pinned surface: the card down to
                // the bar, its stroke, then the bar. The frame of a field that
                // scrolled half under the surface is not painted there, nor is the
                // dark scheme's scroll thumb. Frames are painted for shown fields
                // only, so the window is shown (on the test's private desktop).
                ShowWindow(dialog.hwnd, SW_SHOWNA);
                let expected = |y: i32| {
                    if y < footer {
                        card
                    } else if y == footer {
                        palette.stroke
                    } else {
                        palette.base
                    }
                };
                let DialogKind::Settings(f) = &dlg.kind else {
                    unreachable!()
                };
                let straddle = settings_inputs(f)
                    .into_iter()
                    .filter(|&input| GetWindowLongW(input, GWL_STYLE) as u32 & WS_VISIBLE != 0)
                    .map(|input| child_rect(dialog.hwnd, input).top - (end - 2))
                    .find(|offset| (0..=range).contains(offset))
                    .expect("a field can be scrolled to the page's end");
                let stray_under_page = |offset: i32| {
                    dlg.scroll_y.set(offset);
                    layout_dialog(dlg);
                    let screen = GetDC(null_mut());
                    let dc = CreateCompatibleDC(screen);
                    let bitmap = CreateCompatibleBitmap(screen, client.right, client.bottom);
                    ReleaseDC(null_mut(), screen);
                    let previous = SelectObject(dc, bitmap as HGDIOBJ);
                    SendMessageW(dialog.hwnd, WM_ERASEBKGND, dc as usize, 0);
                    paint_scroll_thumb(dlg, dc);
                    let stray = (end..client.bottom)
                        .flat_map(|y| (0..client.right).map(move |x| (x, y)))
                        .filter(|&(x, y)| GetPixel(dc, x, y) != expected(y))
                        .count();
                    SelectObject(dc, previous);
                    DeleteObject(bitmap as HGDIOBJ);
                    DeleteDC(dc);
                    stray
                };
                assert_eq!(
                    stray_under_page(straddle),
                    0,
                    "dark {dark}: a field's frame"
                );
                assert_eq!(stray_under_page(range), 0, "dark {dark}: the page's end");
                // The surface paints the same, around the pinned controls on it.
                let bar = GetDlgItem(dialog.hwnd, S_BAR);
                let (width, height) = (client.right, client.bottom - end);
                let screen = GetDC(null_mut());
                let dc = CreateCompatibleDC(screen);
                let bitmap = CreateCompatibleBitmap(screen, width, height);
                ReleaseDC(null_mut(), screen);
                let previous = SelectObject(dc, bitmap as HGDIOBJ);
                let untouched = 0x00ff00ff;
                let brush = CreateSolidBrush(untouched);
                FillRect(
                    dc,
                    &RECT {
                        left: 0,
                        top: 0,
                        right: width,
                        bottom: height,
                    },
                    brush,
                );
                DeleteObject(brush as HGDIOBJ);
                SendMessageW(bar, WM_PRINTCLIENT, dc as usize, PRF_CLIENT as isize);
                let on_bar: Vec<(i32, i32, i32, i32)> = [
                    GetDlgItem(dialog.hwnd, S_OK),
                    GetDlgItem(dialog.hwnd, D_CANCEL),
                    GetDlgItem(dialog.hwnd, ID_SETTINGS_REOPEN_WIZARD),
                    dlg.error,
                ]
                .into_iter()
                .filter(|&control| IsWindowVisible(control) != 0)
                .map(|control| edges(child_rect(dialog.hwnd, control)))
                .collect();
                assert!(
                    on_bar.len() >= 3,
                    "dark {dark}: the bar's buttons are shown"
                );
                let inside = |rect: (i32, i32, i32, i32), x: i32, y: i32| {
                    x >= rect.0 && x < rect.2 && y >= rect.1 && y < rect.3
                };
                let mut wrong = 0;
                let mut kept = 0;
                for y in end..client.bottom {
                    for x in 0..width {
                        let pixel = GetPixel(dc, x, y - end);
                        if on_bar.iter().any(|&rect| inside(rect, x, y)) {
                            kept += usize::from(pixel == untouched);
                        } else if pixel != expected(y) {
                            wrong += 1;
                        }
                    }
                }
                SelectObject(dc, previous);
                DeleteObject(bitmap as HGDIOBJ);
                DeleteDC(dc);
                assert_eq!(wrong, 0, "dark {dark}: the surface's own pixels");
                let pinned_area = on_bar
                    .iter()
                    .map(|r| ((r.2 - r.0) * (r.3 - r.1)) as usize)
                    .sum::<usize>();
                assert_eq!(
                    kept, pinned_area,
                    "dark {dark}: the pinned controls are left alone"
                );
                dlg.scroll_y.set(range);
                layout_dialog(dlg);
                assert_eq!(dlg.scroll_y.get(), range, "dark {dark}");
                check("the end");
                // The focus brings a control into view, below and above.
                dlg.scroll_y.set(0);
                layout_dialog(dlg);
                let lowest = page_parts(dlg)
                    .into_iter()
                    .map(|(control, _)| control)
                    .max_by_key(|&control| child_rect(dialog.hwnd, control).bottom)
                    .unwrap();
                assert!(
                    child_rect(dialog.hwnd, lowest).bottom > end,
                    "dark {dark}: the last control starts past the page's end"
                );
                scroll_into_view(dlg, lowest);
                let shown = child_rect(dialog.hwnd, lowest);
                assert!(
                    shown.top >= 0 && shown.bottom <= end,
                    "dark {dark}: the focused control at {}..{} ends above {end}",
                    shown.top,
                    shown.bottom
                );
                check("the focus");
                let tabs = GetDlgItem(dialog.hwnd, S_TABS);
                scroll_into_view(dlg, tabs);
                assert!(
                    child_rect(dialog.hwnd, tabs).top >= 0,
                    "dark {dark}: the tabs scroll back into view"
                );
                check("the focus back up");
            },
        );
    }
}

#[test]
fn classic_settings_on_a_short_screen_scroll_their_buttons_with_the_page_as_on_main() {
    use super::*;
    with_themed_dialog(
        false,
        || {
            super::set_modern(false);
            settings_kind(crate::model::UiMode::Advanced)
        },
        560,
        300,
        |dialog| unsafe {
            let dlg = &*dialog.raw;
            assert!(pinned_controls(dlg).is_empty());
            assert!(dlg.scroll_range.get() > 0);
            let save = child_rect(dialog.hwnd, GetDlgItem(dialog.hwnd, S_OK));
            dlg.scroll_y.set(dlg.scroll_range.get());
            layout_dialog(dlg);
            let scrolled = child_rect(dialog.hwnd, GetDlgItem(dialog.hwnd, S_OK));
            assert_eq!(scrolled.top, save.top - dlg.scroll_range.get());
        },
    );
}

fn settings_kind(mode: crate::model::UiMode) -> super::DialogKind {
    let value = crate::model::Settings {
        ui_mode: mode.as_str().into(),
        ..crate::model::Settings::default()
    };
    super::DialogKind::Settings(Box::new(super::settings_fields(value)))
}

#[test]
fn a_settings_page_switch_paints_the_dialog_once() {
    use super::*;
    use std::cell::Cell;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, SetWindowLongPtrW, GWLP_WNDPROC, WNDPROC,
    };

    thread_local! {
        static ERASES: Cell<u32> = const { Cell::new(0) };
        static ORIGINAL: Cell<isize> = const { Cell::new(0) };
    }
    unsafe extern "system" fn count(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_ERASEBKGND {
            ERASES.with(|erases| erases.set(erases.get() + 1));
        }
        let original = std::mem::transmute::<isize, WNDPROC>(ORIGINAL.get());
        CallWindowProcW(original, hwnd, msg, wparam, lparam)
    }
    for in_modern in [false, true] {
        for dark in [false, true] {
            let erases = with_themed_dialog(
                dark,
                || {
                    set_modern(in_modern);
                    settings_kind(crate::model::UiMode::Advanced)
                },
                settings_width(),
                settings_logical_height(in_modern, false) + SETTINGS_FRAME,
                |dialog| unsafe {
                    let hwnd = dialog.hwnd;
                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    pump_messages();
                    ORIGINAL.set(SetWindowLongPtrW(
                        hwnd,
                        GWLP_WNDPROC,
                        count as *const () as isize,
                    ));
                    let tabs = GetDlgItem(hwnd, S_TABS);
                    let mut erases = Vec::new();
                    for tab in [1usize, 2, 3, 0] {
                        ERASES.with(|erases| erases.set(0));
                        SendMessageW(tabs, TCM_SETCURSEL, tab, 0);
                        let header = NMHDR {
                            hwndFrom: tabs,
                            idFrom: S_TABS as usize,
                            code: TCN_SELCHANGE,
                        };
                        SendMessageW(
                            hwnd,
                            WM_NOTIFY,
                            S_TABS as usize,
                            &header as *const NMHDR as isize,
                        );
                        pump_messages();
                        erases.push(ERASES.with(Cell::get));
                    }
                    SetWindowLongPtrW(hwnd, GWLP_WNDPROC, ORIGINAL.get());
                    erases
                },
            );
            assert_eq!(
                erases,
                [1, 1, 1, 1],
                "modern {in_modern}, dark {dark}: the surface is painted once per page"
            );
        }
    }
}

/// Answers the "Delete ...?" box of the dialogs on this thread.
fn answer_removal(yes: bool) {
    super::dialog_commands::TEST_REMOVAL_ANSWER.with(|answer| answer.set(Some(yes)));
}

#[test]
fn saving_a_new_rule_twice_keeps_one_rule() {
    use super::{set_check, set_text, DialogKind, R_SAVE};

    with_dialog(rules_kind, 700, 470, |dialog| {
        let DialogKind::Rules(f) = dialog.kind() else {
            unreachable!()
        };
        let (host, dir, priority, video) = (f.host, f.dir, f.priority, f.video);
        let rules = || dialog.app().snapshot().settings.folder_rules;
        unsafe {
            set_text(host, "new.example");
            set_text(dir, &scratch("new.example").to_string_lossy());
            set_text(priority, "3");
            set_check(video, true);
        }
        command(dialog, R_SAVE);
        assert_eq!(rules().len(), 1, "the rule was added");
        let id = rules()[0].id.clone();

        command(dialog, R_SAVE);
        assert_eq!(rules().len(), 1, "saving again updates the rule");
        assert_eq!(rules()[0].id, id);

        unsafe { set_text(priority, "5") };
        command(dialog, R_SAVE);
        assert_eq!(rules().len(), 1);
        assert_eq!((rules()[0].id.clone(), rules()[0].priority), (id, 5));
    });
}

#[test]
fn saving_a_new_sync_record_twice_keeps_one_record() {
    use super::{set_check, set_text, DialogKind, Y_SAVE};

    with_dialog(sync_kind, 700, 470, |dialog| {
        let DialogKind::Synchronization(f) = dialog.kind() else {
            unreachable!()
        };
        let (url, dir, interval, enabled) = (f.url, f.dir, f.interval, f.enabled);
        let records = || dialog.app().snapshot().settings.synchronization_policies;
        unsafe {
            set_text(url, "https://new.example/file.txt");
            set_text(dir, &scratch("new").to_string_lossy());
            set_text(interval, "30");
            // A disabled record is never checked, so no request is sent.
            set_check(enabled, false);
        }
        command(dialog, Y_SAVE);
        assert_eq!(records().len(), 1, "the record was added");
        let id = records()[0].id.clone();

        command(dialog, Y_SAVE);
        assert_eq!(records().len(), 1, "saving again updates the record");
        assert_eq!(records()[0].id, id);

        unsafe { set_text(interval, "45") };
        command(dialog, Y_SAVE);
        assert_eq!(records().len(), 1);
        assert_eq!(
            (records()[0].id.clone(), records()[0].interval_minutes),
            (id, 45)
        );
    });
}

#[test]
fn removing_a_rule_empties_the_form_so_save_cannot_bring_it_back() {
    use super::{text, DialogKind, R_REMOVE, R_SAVE};
    use crate::model::{Action, DownloadKind, FolderRule};

    let rule = |host: &str| FolderRule {
        id: uuid::Uuid::new_v4().to_string(),
        host: host.into(),
        include_subdomains: true,
        kinds: vec![DownloadKind::File],
        extensions: Vec::new(),
        destination: scratch(host),
        priority: 1,
        enabled: true,
    };
    let seed = |app: &crate::app::App| {
        let mut settings = app.snapshot().settings;
        settings.folder_rules = vec![rule("first.example"), rule("second.example")];
        app.dispatch(Action::SetSettings { settings }).unwrap();
    };
    with_seeded_dialog(seed, rules_kind, 700, 470, |dialog| {
        let DialogKind::Rules(f) = dialog.kind() else {
            unreachable!()
        };
        let (host, dir, list) = (f.host, f.dir, f.list);
        let rules = || dialog.app().snapshot().settings.folder_rules;
        answer_removal(true);
        click_row(list, 0);
        command(dialog, R_REMOVE);
        assert_eq!(rules().len(), 1, "the rule was removed");
        assert_eq!(rules()[0].host, "second.example");
        unsafe {
            assert!(
                text(host).is_empty() && text(dir).is_empty(),
                "the form is empty"
            );
        }
        command(dialog, R_SAVE);
        assert_eq!(rules().len(), 1, "Save did not bring the removed rule back");
        assert_eq!(rules()[0].host, "second.example");
    });
}

#[test]
fn removing_a_sync_record_empties_the_form_so_save_cannot_bring_it_back() {
    use super::{text, DialogKind, Y_REMOVE, Y_SAVE};
    use crate::model::{Action, SyncPolicy};

    let policy = |name: &str| SyncPolicy {
        id: uuid::Uuid::new_v4().to_string(),
        url: format!("https://{name}.example/file.txt"),
        destination: scratch(name),
        enabled: false,
        interval_minutes: 30,
        ..SyncPolicy::default()
    };
    let seed = |app: &crate::app::App| {
        let mut settings = app.snapshot().settings;
        settings.synchronization_policies = vec![policy("first"), policy("second")];
        app.dispatch(Action::SetSettings { settings }).unwrap();
    };
    with_seeded_dialog(seed, sync_kind, 700, 470, |dialog| {
        let DialogKind::Synchronization(f) = dialog.kind() else {
            unreachable!()
        };
        let (url, list) = (f.url, f.list);
        let records = || dialog.app().snapshot().settings.synchronization_policies;
        answer_removal(true);
        click_row(list, 0);
        command(dialog, Y_REMOVE);
        assert_eq!(records().len(), 1, "the record was removed");
        assert_eq!(records()[0].url, "https://second.example/file.txt");
        assert!(unsafe { text(url) }.is_empty(), "the form is empty");
        command(dialog, Y_SAVE);
        assert_eq!(
            records().len(),
            1,
            "Save did not bring the removed record back"
        );
        assert_eq!(records()[0].url, "https://second.example/file.txt");
    });
}

#[test]
fn removing_a_site_login_empties_the_form_so_enter_cannot_bring_it_back() {
    use super::{text, DialogKind, LoginFields, L_REMOVE};
    use crate::model::SiteLogin;
    use std::ptr::null_mut;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;

    let login = |host: &str, user: &str| SiteLogin {
        host: host.into(),
        username: user.into(),
        password: crate::secure::seal(uuid::Uuid::new_v4().to_string()).unwrap(),
        allow_http: false,
    };
    let kind = move || {
        DialogKind::Logins(LoginFields {
            logins: vec![
                login("files.example", "alice"),
                login("other.example", "bob"),
            ],
            list: null_mut(),
            host: null_mut(),
            user: null_mut(),
            pass: null_mut(),
            allow_http: null_mut(),
        })
    };
    with_dialog(kind, 700, 470, |dialog| {
        let DialogKind::Logins(f) = dialog.kind() else {
            unreachable!()
        };
        let (host, user, list) = (f.host, f.user, f.list);
        answer_removal(true);
        click_row(list, 0);
        command(dialog, L_REMOVE);
        let DialogKind::Logins(f) = dialog.kind() else {
            unreachable!()
        };
        assert_eq!(f.logins.len(), 1, "the login was removed");
        assert_eq!(f.logins[0].host, "other.example");
        unsafe {
            assert!(
                text(host).is_empty() && text(user).is_empty(),
                "the form is empty"
            );
        }
        // Enter presses Add / update, which must not bring the login back.
        assert!(press(dialog, VK_RETURN));
        let DialogKind::Logins(f) = dialog.kind() else {
            unreachable!()
        };
        assert_eq!(
            f.logins.len(),
            1,
            "Enter did not bring the removed login back"
        );
    });
}

#[test]
fn queues_follow_the_selected_row() {
    use super::{set_text, text, DialogKind, QueueFields, Q_UPDATE};
    use crate::model::Action;
    use std::ptr::null_mut;

    let seed = |app: &crate::app::App| {
        app.dispatch(Action::CreateQueue {
            name: "Night".into(),
        })
        .unwrap();
    };
    let kind = || {
        DialogKind::Queues(QueueFields {
            list: null_mut(),
            ids: Vec::new(),
            name: null_mut(),
            concurrency: null_mut(),
            completion: null_mut(),
            countdown: null_mut(),
            enabled: null_mut(),
            windows: null_mut(),
            quota: null_mut(),
            program: null_mut(),
            arguments: null_mut(),
            delay: null_mut(),
            job_ids: Vec::new(),
        })
    };
    with_seeded_dialog(seed, kind, 700, 470, |dialog| {
        let DialogKind::Queues(f) = dialog.kind() else {
            unreachable!()
        };
        let before = dialog.app().snapshot().settings.queues;
        assert_eq!(before.len(), 2, "the default queue and Night");
        unsafe {
            click_row(f.list, 0);
            assert_eq!(text(f.name), before[0].display_name());
            set_text(f.name, "Typed");
            tick(dialog);
            assert_eq!(text(f.name), "Typed", "a tick keeps what was typed");

            click_row(f.list, 1);
            assert_eq!(text(f.name), "Night", "another row replaces it");

            command(dialog, Q_UPDATE);
            assert_eq!(
                dialog.app().snapshot().settings.queues,
                before,
                "updating the selected queue unchanged writes nothing else"
            );

            set_text(f.name, "Late");
            command(dialog, Q_UPDATE);
        }
        let queues = dialog.app().snapshot().settings.queues;
        assert_eq!(queues[0], before[0], "the default queue is untouched");
        assert_eq!(queues[1].name, "Late");
        assert_eq!(queues[1].id, before[1].id);
        assert_eq!(queues.len(), 2);
    });
}

#[test]
fn site_logins_follow_the_selected_row() {
    use super::{check, set_text, text, DialogKind, LoginFields, L_ADD};
    use crate::model::SiteLogin;
    use std::ptr::null_mut;

    let login = |host: &str, user: &str| SiteLogin {
        host: host.into(),
        username: user.into(),
        password: crate::secure::seal("secret".into()).unwrap(),
        allow_http: host.starts_with("plain"),
    };
    let logins = move || {
        vec![
            login("files.example", "alice"),
            login("plain.example", "bob"),
        ]
    };
    let kind = move || {
        DialogKind::Logins(LoginFields {
            logins: logins(),
            list: null_mut(),
            host: null_mut(),
            user: null_mut(),
            pass: null_mut(),
            allow_http: null_mut(),
        })
    };
    with_dialog(kind, 700, 470, |dialog| {
        let DialogKind::Logins(f) = dialog.kind() else {
            unreachable!()
        };
        let before = f.logins.clone();
        unsafe {
            click_row(f.list, 0);
            assert_eq!(text(f.user), "alice");
            set_text(f.user, "typed");
            tick(dialog);
            assert_eq!(text(f.user), "typed", "a tick keeps what was typed");

            click_row(f.list, 1);
            assert_eq!(text(f.host), "plain.example", "another row replaces it");
            assert_eq!(text(f.user), "bob");
            assert!(check(f.allow_http));

            command(dialog, L_ADD);
        }
        let DialogKind::Logins(f) = dialog.kind() else {
            unreachable!()
        };
        assert_eq!(
            f.logins, before,
            "saving the selected login unchanged writes nothing else"
        );
        unsafe {
            set_text(f.user, "carol");
            command(dialog, L_ADD);
        }
        let DialogKind::Logins(f) = dialog.kind() else {
            unreachable!()
        };
        assert_eq!(f.logins, before, "bob's password does not become carol's");
        unsafe {
            assert!(!text(dialog.error_line()).is_empty());
            set_text(f.pass, "hers");
            command(dialog, L_ADD);
        }
        let DialogKind::Logins(f) = dialog.kind() else {
            unreachable!()
        };
        assert_eq!(f.logins[0], before[0], "the first login is untouched");
        assert_eq!(f.logins[1].username, "carol");
        let hers = crate::secure::unseal(&f.logins[1].password).unwrap();
        assert_eq!(hers, "hers");
        assert_eq!(f.logins[1].host, before[1].host);
        assert_eq!(f.logins.len(), 2);
    });
}
#[test]
fn escape_cancels_a_dialog() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;

    with_dialog(speed_kind, 420, 150, |dialog| {
        assert!(press(dialog, VK_ESCAPE), "Escape is handled by the dialog");
        assert!(!dialog.is_open());
    });
}

/// The ids of the visible controls whose rectangle overlaps the dialog's
/// error line.
fn controls_over_the_error_line(dialog: &HiddenDialog) -> Vec<i32> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::IntersectRect;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetDlgCtrlID, GetWindow, GetWindowLongPtrW, GetWindowRect, GWL_STYLE, GW_CHILD,
        GW_HWNDNEXT, WS_VISIBLE,
    };

    unsafe {
        let mut error: RECT = std::mem::zeroed();
        GetWindowRect(dialog.error_line(), &mut error);
        let mut over = Vec::new();
        let mut child = GetWindow(dialog.hwnd, GW_CHILD);
        while !child.is_null() {
            let style = GetWindowLongPtrW(child, GWL_STYLE) as u32;
            if child != dialog.error_line() && style & WS_VISIBLE != 0 {
                let (mut rect, mut common): (RECT, RECT) = (std::mem::zeroed(), std::mem::zeroed());
                GetWindowRect(child, &mut rect);
                if IntersectRect(&mut common, &rect, &error) != 0 {
                    over.push(GetDlgCtrlID(child));
                }
            }
            child = GetWindow(child, GW_HWNDNEXT);
        }
        over
    }
}

#[test]
fn the_error_line_of_every_dialog_has_its_own_space() {
    use super::{
        CrawlerFields, DialogKind, EventFields, JobLogFields, LoginFields, MediaFields,
        ProgressFields, QueueFields, RuleFields, SyncFields, ToolsFields, RENAME_LOGICAL_HEIGHT,
        SETTINGS_FRAME, SPEED_LOGICAL_HEIGHT, WIZARD_WIDTH,
    };
    use crate::model::{AddRequest, MediaInfo};
    use std::ptr::null_mut;

    fn add(advanced: bool) -> DialogKind {
        match add_kind() {
            DialogKind::Add(mut f) => {
                f.advanced = advanced;
                DialogKind::Add(f)
            }
            _ => unreachable!(),
        }
    }
    fn media() -> DialogKind {
        DialogKind::Media(Box::new(MediaFields {
            base: AddRequest::default(),
            subtitle_none: false,
            session_consent: None,
            summary: null_mut(),
            name: null_mut(),
            kind: null_mut(),
            kind_values: Vec::new(),
            mkv_for_mp4: false,
            format: null_mut(),
            audio: null_mut(),
            audio_tracks: null_mut(),
            subtitles: null_mut(),
            external_url: null_mut(),
            external_language: null_mut(),
            external_label: null_mut(),
            external_default: null_mut(),
            external_list: null_mut(),
            full_verification: null_mut(),
            embed_tags: null_mut(),
            playlist: null_mut(),
            renew_job: null_mut(),
            renew_restart: null_mut(),
            renew_ids: Vec::new(),
            video_formats: Vec::new(),
            audio_values: Vec::new(),
            info: MediaInfo::default(),
            size: null_mut(),
            subtitle_values: Vec::new(),
            external_values: Vec::new(),
            subtitle_gave_way: false,
            loaded_title: String::new(),
            populated: false,
            inspect_generation: 0,
            advanced: false,
            report_shown: false,
            report_error: None,
            host: String::new(),
            auto_queue: false,
            remember: null_mut(),
            from_start: null_mut(),
            from_start_offered: false,
            playlist_items: null_mut(),
            thumbnail: null_mut(),
            thumbnail_requested: false,
            prep_title: null_mut(),
            prep_detail: null_mut(),
            prep_bar: null_mut(),
            title_font: null_mut(),
            held: Vec::new(),
        }))
    }
    type Case = (
        &'static str,
        Box<dyn FnOnce() -> DialogKind + Send>,
        i32,
        i32,
    );
    let wizard_height = super::wizard_content_height(1, 0, super::modern()) + SETTINGS_FRAME + 3;
    let cases: Vec<Case> = vec![
        (
            "wizard, simple",
            Box::new(|| wizard_kind(true)),
            WIZARD_WIDTH,
            wizard_height,
        ),
        (
            "wizard, advanced",
            Box::new(|| wizard_kind(false)),
            WIZARD_WIDTH,
            wizard_height,
        ),
        (
            "wizard, media tools",
            Box::new(wizard_tools_kind),
            WIZARD_WIDTH,
            super::wizard_tools_window_height(super::modern()),
        ),
        (
            "new download",
            Box::new(|| add(false)),
            620,
            super::add_window_height(false),
        ),
        ("new download, advanced", Box::new(|| add(true)), 620, 420),
        (
            "speed limit",
            Box::new(speed_kind),
            420,
            SPEED_LOGICAL_HEIGHT + SETTINGS_FRAME + 1,
        ),
        (
            "rename",
            Box::new(rename_kind),
            460,
            RENAME_LOGICAL_HEIGHT + SETTINGS_FRAME + 1,
        ),
        (
            "site logins",
            Box::new(|| {
                DialogKind::Logins(LoginFields {
                    logins: Vec::new(),
                    list: null_mut(),
                    host: null_mut(),
                    user: null_mut(),
                    pass: null_mut(),
                    allow_http: null_mut(),
                })
            }),
            700,
            470,
        ),
        (
            "queues",
            Box::new(|| {
                DialogKind::Queues(QueueFields {
                    list: null_mut(),
                    ids: Vec::new(),
                    name: null_mut(),
                    concurrency: null_mut(),
                    completion: null_mut(),
                    countdown: null_mut(),
                    enabled: null_mut(),
                    windows: null_mut(),
                    quota: null_mut(),
                    program: null_mut(),
                    arguments: null_mut(),
                    delay: null_mut(),
                    job_ids: Vec::new(),
                })
            }),
            700,
            470,
        ),
        (
            "event log",
            Box::new(|| {
                DialogKind::Events(EventFields {
                    list: null_mut(),
                    rendered: Vec::new(),
                })
            }),
            700,
            470,
        ),
        (
            "job log",
            Box::new(|| {
                DialogKind::JobLog(JobLogFields {
                    job: "job".into(),
                    list: null_mut(),
                    rendered: Vec::new(),
                    stamp: None,
                })
            }),
            700,
            470,
        ),
        (
            "folder rules",
            Box::new(|| {
                DialogKind::Rules(RuleFields {
                    list: null_mut(),
                    ids: Vec::new(),
                    host: null_mut(),
                    extensions: null_mut(),
                    dir: null_mut(),
                    subdomains: null_mut(),
                    file: null_mut(),
                    video: null_mut(),
                    audio: null_mut(),
                    priority: null_mut(),
                })
            }),
            700,
            470,
        ),
        (
            "site crawler",
            Box::new(|| {
                DialogKind::Crawler(CrawlerFields {
                    url: null_mut(),
                    depth: null_mut(),
                    pages: null_mut(),
                    candidates: null_mut(),
                    list: null_mut(),
                    result: None,
                    pending: None,
                })
            }),
            700,
            470,
        ),
        ("page links", Box::new(page_links_kind), 700, 470),
        (
            "file sync",
            Box::new(|| {
                DialogKind::Synchronization(SyncFields {
                    list: null_mut(),
                    ids: Vec::new(),
                    url: null_mut(),
                    dir: null_mut(),
                    interval: null_mut(),
                    overwrite: null_mut(),
                    enabled: null_mut(),
                })
            }),
            700,
            470,
        ),
        ("media picker", Box::new(media), 640, 420),
        (
            "job view",
            Box::new(|| DialogKind::Progress(ProgressFields::new(vec!["job".into()]))),
            640,
            420,
        ),
        (
            "media tools",
            Box::new(|| {
                DialogKind::Tools(ToolsFields {
                    status: null_mut(),
                    progress: null_mut(),
                    install: null_mut(),
                    update: null_mut(),
                    last_render: String::new(),
                    installing: false,
                })
            }),
            700,
            470,
        ),
    ];
    let crowded: Vec<_> = cases
        .into_iter()
        .filter_map(|(name, make, width, height)| {
            let over = with_dialog(make, width, height, controls_over_the_error_line);
            (!over.is_empty()).then_some((name, over))
        })
        .collect();
    assert!(
        crowded.is_empty(),
        "controls (by id) that overlap the error line: {crowded:?}"
    );
}

#[test]
fn the_error_line_of_settings_has_its_own_space_on_every_tab() {
    use super::{modern, settings_logical_height, settings_width, SETTINGS_FRAME};
    use crate::model::UiMode;

    let mut crowded = Vec::new();
    for (mode, tabs) in [(UiMode::Simple, 1), (UiMode::Advanced, 4)] {
        let height = settings_logical_height(modern(), mode.is_simple()) + SETTINGS_FRAME;
        let over = with_dialog(
            move || settings_kind(mode),
            settings_width(),
            height,
            |dialog| {
                (0..tabs)
                    .map(|tab| {
                        dialog.show_tab(tab);
                        (tab, controls_over_the_error_line(dialog))
                    })
                    .filter(|(_, over)| !over.is_empty())
                    .collect::<Vec<_>>()
            },
        );
        if !over.is_empty() {
            crowded.push((mode.as_str(), over));
        }
    }
    assert!(
        crowded.is_empty(),
        "settings tabs with controls (by id) over the error line: {crowded:?}"
    );
}

/// Like `with_dialog`, with the dark scheme on or off in the app's settings.
fn with_themed_dialog<T: Send>(
    dark: bool,
    make: impl FnOnce() -> super::DialogKind + Send,
    width: i32,
    height: i32,
    body: impl FnOnce(&HiddenDialog) -> T + Send,
) -> T {
    with_seeded_dialog(
        |app| {
            let mut settings = app.snapshot().settings.clone();
            settings.set_color_mode(if dark {
                crate::model::ColorMode::Dark
            } else {
                crate::model::ColorMode::Light
            });
            app.update_settings_quiet(settings).unwrap();
        },
        make,
        width,
        height,
        body,
    )
}

/// The top edge of every control of the dialog, by control id, in client
/// coordinates.
unsafe fn control_tops(hwnd: super::HWND) -> Vec<(i32, i32)> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::MapWindowPoints;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetDlgCtrlID, GetWindow, GetWindowRect, GW_CHILD, GW_HWNDNEXT,
    };

    let mut tops = Vec::new();
    let mut child = GetWindow(hwnd, GW_CHILD);
    while !child.is_null() {
        let mut rect: RECT = std::mem::zeroed();
        GetWindowRect(child, &mut rect);
        MapWindowPoints(
            std::ptr::null_mut(),
            hwnd,
            (&mut rect as *mut RECT).cast(),
            2,
        );
        tops.push((GetDlgCtrlID(child), rect.top));
        child = GetWindow(child, GW_HWNDNEXT);
    }
    tops.sort();
    tops
}

/// Scrolls a dialog that is too short for its controls by the wheel and by
/// the arrow keys, and checks after every step that the offset the dialog
/// keeps is the one step asked for and that every control moved up by
/// exactly that offset.
fn assert_scroll_steps_move_the_controls_by_the_offset(
    dark: bool,
    make: impl FnOnce() -> super::DialogKind + Send,
    width: i32,
    height: i32,
    what: &str,
) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_DOWN, VK_UP};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_KEYDOWN, WM_MOUSEWHEEL};

    with_themed_dialog(dark, make, width, height, |dialog| unsafe {
        let dlg = &*dialog.raw;
        assert_eq!(super::dialog_is_dark(dlg), dark, "{what}: the scheme");
        let range = dlg.scroll_range.get();
        let step = super::scale(48, dlg.dpi);
        assert!(range > step, "{what} needs more than one step of scrolling");
        let before = control_tops(dialog.hwnd);
        let notch = |delta: i16| (delta as u16 as usize) << 16;
        // The wheel reports a notch down as a negative delta.
        let steps: [(&str, u32, usize, i32); 5] = [
            ("a wheel notch down", WM_MOUSEWHEEL, notch(-120), 1),
            ("a second notch down", WM_MOUSEWHEEL, notch(-120), 1),
            ("a notch up", WM_MOUSEWHEEL, notch(120), -1),
            ("the Down key", WM_KEYDOWN, VK_DOWN as usize, 1),
            ("the Up key", WM_KEYDOWN, VK_UP as usize, -1),
        ];
        let mut offset = 0;
        for (label, message, wparam, direction) in steps {
            SendMessageW(dialog.hwnd, message, wparam, 0);
            offset = (offset + direction * step).clamp(0, range);
            assert_eq!(
                dlg.scroll_y.get(),
                offset,
                "{what}, dark {dark}: the offset after {label}"
            );
            let moved: Vec<i32> = before
                .iter()
                .zip(control_tops(dialog.hwnd))
                .map(|(was, now)| was.1 - now.1)
                .collect();
            assert!(
                moved.iter().all(|moved| *moved == offset),
                "{what}, dark {dark}: after {label} the offset is {offset} and the controls moved up by {moved:?}"
            );
        }
    });
}

#[test]
fn a_scroll_step_moves_the_controls_by_the_same_amount_in_the_light_and_the_dark_scheme() {
    for dark in [false, true] {
        assert_scroll_steps_move_the_controls_by_the_offset(
            dark,
            speed_kind,
            420,
            90,
            "Speed limit",
        );
        assert_scroll_steps_move_the_controls_by_the_offset(dark, queues_kind, 620, 200, "Queues");
    }
}

thread_local! {
    /// The window procs `record_moves` replaced, by control.
    static SPIED_PROCS: std::cell::RefCell<std::collections::HashMap<isize, isize>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// Every move `record_moves` saw: (control, top).
    static SPIED_MOVES: std::cell::RefCell<Vec<(isize, i32)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

unsafe extern "system" fn record_moves(
    hwnd: super::HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, WINDOWPOS, WM_WINDOWPOSCHANGED,
    };
    if msg == WM_WINDOWPOSCHANGED {
        let pos = &*(lparam as *const WINDOWPOS);
        SPIED_MOVES.with(|moves| moves.borrow_mut().push((hwnd as isize, pos.y)));
    }
    let previous = SPIED_PROCS.with(|procs| procs.borrow()[&(hwnd as isize)]);
    let previous: unsafe extern "system" fn(super::HWND, u32, usize, isize) -> isize =
        std::mem::transmute(previous);
    CallWindowProcW(Some(previous), hwnd, msg, wparam, lparam)
}

/// A wheel notch over a dialog moves every control that scrolls straight from where it was
/// to its scrolled place, in each given theme and both schemes. A control that visits its
/// unscrolled place on the way is painted there for a moment, and the page smears.
fn assert_a_wheel_notch_moves_each_control_straight_to_its_scrolled_place(
    make: fn() -> super::DialogKind,
    width: i32,
    height: i32,
    name: &str,
    themes: &[bool],
) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindow, SendMessageW, SetWindowLongPtrW, GWLP_WNDPROC, GW_CHILD, GW_HWNDNEXT,
        WM_MOUSEWHEEL,
    };
    for &modern in themes {
        for dark in [false, true] {
            with_themed_dialog(
                dark,
                move || {
                    super::set_modern(modern);
                    make()
                },
                width,
                height,
                |dialog| unsafe {
                    let dlg = &*dialog.raw;
                    let what = format!("{name}, modern {modern}, dark {dark}");
                    let step = super::scale(48, dlg.dpi);
                    assert!(dlg.scroll_range.get() > step, "{what}: the page scrolls");
                    let pinned = super::pinned_controls(dlg);
                    let mut spied = Vec::new();
                    let mut child = GetWindow(dialog.hwnd, GW_CHILD);
                    while !child.is_null() {
                        if !pinned.contains(&child) {
                            let previous = SetWindowLongPtrW(
                                child,
                                GWLP_WNDPROC,
                                record_moves as *const () as isize,
                            );
                            SPIED_PROCS
                                .with(|procs| procs.borrow_mut().insert(child as isize, previous));
                            spied.push((child, previous));
                        }
                        child = GetWindow(child, GW_HWNDNEXT);
                    }
                    let before = control_tops(dialog.hwnd);
                    SendMessageW(
                        dialog.hwnd,
                        WM_MOUSEWHEEL,
                        ((-120i16) as u16 as usize) << 16,
                        0,
                    );
                    let moves = SPIED_MOVES.with(|moves| std::mem::take(&mut *moves.borrow_mut()));
                    for (child, previous) in &spied {
                        SetWindowLongPtrW(*child, GWLP_WNDPROC, *previous);
                    }
                    SPIED_PROCS.with(|procs| procs.borrow_mut().clear());
                    assert_eq!(dlg.scroll_y.get(), step, "{what}: the offset");
                    for (child, _) in &spied {
                        let id = super::GetDlgCtrlID(*child);
                        let was = before.iter().find(|(other, _)| *other == id).unwrap().1;
                        let tops: Vec<i32> = moves
                            .iter()
                            .filter(|(hwnd, _)| *hwnd == *child as isize)
                            .map(|(_, top)| *top)
                            .collect();
                        assert!(
                            !tops.is_empty() && tops.iter().all(|top| *top == was - step),
                            "{what}: control {id} moved through the tops {tops:?} from {was}, not straight to {}",
                            was - step
                        );
                    }
                },
            );
        }
    }
}

#[test]
fn a_wheel_notch_moves_each_dialog_control_straight_to_its_scrolled_place() {
    assert_a_wheel_notch_moves_each_control_straight_to_its_scrolled_place(
        || settings_kind(crate::model::UiMode::Advanced),
        620,
        260,
        "Settings",
        &[false, true],
    );
    assert_a_wheel_notch_moves_each_control_straight_to_its_scrolled_place(
        queues_kind,
        620,
        200,
        "Queues",
        &[false, true],
    );
    assert_a_wheel_notch_moves_each_control_straight_to_its_scrolled_place(
        add_kind,
        620,
        200,
        "Add",
        &[false, true],
    );
}

/// A wheel turned over each closed drop-down list of a dialog scrolls the page and leaves
/// the list's selection alone, in each given theme and both schemes.
fn assert_the_wheel_over_a_closed_list_scrolls_the_page_and_keeps_its_value(
    make: fn() -> super::DialogKind,
    width: i32,
    height: i32,
    name: &str,
    themes: &[bool],
    lists: &[i32],
) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetDlgItem, SendMessageW, CB_GETCURSEL, MSG, WM_MOUSEWHEEL,
    };
    for &modern in themes {
        for dark in [false, true] {
            with_themed_dialog(
                dark,
                move || {
                    super::set_modern(modern);
                    make()
                },
                width,
                height,
                |dialog| unsafe {
                    let dlg = &*dialog.raw;
                    let what = format!("{name}, modern {modern}, dark {dark}");
                    let step = super::scale(48, dlg.dpi);
                    for &id in lists {
                        dlg.scroll_y.set(0);
                        super::layout_dialog(dlg);
                        let list = GetDlgItem(dialog.hwnd, id);
                        assert!(!list.is_null(), "{what}: list {id} exists");
                        let selected = SendMessageW(list, CB_GETCURSEL, 0, 0);
                        let mut msg: MSG = std::mem::zeroed();
                        msg.hwnd = list;
                        msg.message = WM_MOUSEWHEEL;
                        msg.wParam = ((-120i16) as u16 as usize) << 16;
                        assert!(
                            super::dialog_message(dialog.hwnd, &msg),
                            "{what}: list {id} hands the wheel on"
                        );
                        assert_eq!(
                            SendMessageW(list, CB_GETCURSEL, 0, 0),
                            selected,
                            "{what}: list {id} kept its value"
                        );
                        assert_eq!(
                            dlg.scroll_y.get(),
                            step,
                            "{what}: list {id} scrolled the page"
                        );
                    }
                },
            );
        }
    }
}

#[test]
fn the_wheel_over_a_closed_dialog_list_scrolls_the_page_and_keeps_its_value() {
    assert_the_wheel_over_a_closed_list_scrolls_the_page_and_keeps_its_value(
        || settings_kind(crate::model::UiMode::Advanced),
        620,
        260,
        "Settings",
        &[false, true],
        &[super::S_UI_LANGUAGE, super::S_THEME],
    );
    assert_the_wheel_over_a_closed_list_scrolls_the_page_and_keeps_its_value(
        queues_kind,
        620,
        200,
        "Queues",
        &[false, true],
        &[super::Q_COMPLETION],
    );
    assert_the_wheel_over_a_closed_list_scrolls_the_page_and_keeps_its_value(
        media_kind,
        620,
        200,
        "Media",
        // Modern's media picker sizes its window to its rows, so its page does not scroll.
        &[false],
        &[super::M_KIND, super::M_FORMAT],
    );
}

/// Scrolls a dialog that is too short for its controls by one wheel notch, changes the
/// scheme in the app's settings and lays the dialog out, which shows or hides its scroll
/// bar. That resizes the client area and lays the dialog out again inside the call that does
/// it. The controls then lie where the same dialog puts them at offset 0 in the new scheme,
/// moved up by the offset once.
fn assert_a_scheme_change_keeps_the_controls_at_the_offset(
    dark: bool,
    make: impl FnOnce() -> super::DialogKind + Send,
    width: i32,
    height: i32,
    what: &str,
) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_MOUSEWHEEL};

    with_themed_dialog(dark, make, width, height, |dialog| unsafe {
        let dlg = &*dialog.raw;
        let step = super::scale(48, dlg.dpi);
        assert!(dlg.scroll_range.get() >= step, "{what} scrolls a step");
        SendMessageW(
            dialog.hwnd,
            WM_MOUSEWHEEL,
            ((-120i16) as u16 as usize) << 16,
            0,
        );
        assert_eq!(dlg.scroll_y.get(), step, "{what}, dark {dark}: the scroll");

        let mut settings = dialog.app().snapshot().settings.clone();
        settings.set_color_mode(if dark {
            crate::model::ColorMode::Light
        } else {
            crate::model::ColorMode::Dark
        });
        dialog.app().update_settings_quiet(settings).unwrap();
        let passes = dlg.layout_pass.get();
        super::layout_dialog(dlg);
        assert!(
            dlg.layout_pass.get().wrapping_sub(passes) >= 2,
            "{what}, dark {dark}: showing or hiding the bar did not lay the dialog out again"
        );
        assert_eq!(super::dialog_is_dark(dlg), !dark, "{what}: the new scheme");
        assert_eq!(
            dlg.scroll_y.get(),
            step,
            "{what}, dark {dark}: the offset is kept"
        );
        let scrolled = control_tops(dialog.hwnd);

        // The new scheme at offset 0, which changes no bar.
        dlg.scroll_y.set(0);
        super::layout_dialog(dlg);
        let moved: Vec<i32> = control_tops(dialog.hwnd)
            .iter()
            .zip(&scrolled)
            .map(|(top, now)| top.1 - now.1)
            .collect();
        assert!(
            moved.iter().all(|moved| *moved == step),
            "{what}, dark {dark} -> {}: the offset is {step} and the controls moved up by {moved:?}",
            !dark
        );
    });
}

#[test]
fn a_scheme_change_while_scrolled_keeps_the_controls_at_the_offset() {
    for dark in [false, true] {
        assert_a_scheme_change_keeps_the_controls_at_the_offset(
            dark,
            speed_kind,
            420,
            90,
            "Speed limit",
        );
        assert_a_scheme_change_keeps_the_controls_at_the_offset(
            dark,
            queues_kind,
            620,
            200,
            "Queues",
        );
    }
}

#[test]
fn an_open_dialog_that_follows_windows_switches_when_windows_changes_its_app_mode() {
    use crate::model::ColorMode;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SendMessageW, GWL_STYLE, WM_SETTINGCHANGE, WS_VSCROLL,
    };

    with_seeded_dialog(
        |app| {
            let mut settings = app.snapshot().settings.clone();
            settings.set_color_mode(ColorMode::System);
            app.update_settings_quiet(settings).unwrap();
        },
        speed_kind,
        420,
        90,
        |dialog| unsafe {
            let area = super::wide("ImmersiveColorSet");
            let scroll_bar = || GetWindowLongPtrW(dialog.hwnd, GWL_STYLE) as u32 & WS_VSCROLL != 0;
            assert!(!super::scheme_dark(dialog.hwnd), "Windows is light");
            assert!(scroll_bar(), "the light page shows the system scroll bar");
            for (value, dark) in [(Some(0), true), (Some(1), false), (None, false)] {
                super::set_apps_use_light_theme(value);
                SendMessageW(dialog.hwnd, WM_SETTINGCHANGE, 0, area.as_ptr() as isize);
                assert_eq!(
                    super::scheme_dark(dialog.hwnd),
                    dark,
                    "AppsUseLightTheme {value:?}: the scheme"
                );
                assert_eq!(
                    dark_caption::stored(dialog.hwnd),
                    Some(dark as i32),
                    "AppsUseLightTheme {value:?}: the title bar"
                );
                assert_eq!(
                    scroll_bar(),
                    !dark,
                    "AppsUseLightTheme {value:?}: the system scroll bar"
                );
            }
        },
    );
}

#[test]
fn an_open_download_window_follows_the_colour_mode_saved_in_settings() {
    use crate::model::ColorMode;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_TIMER};

    with_themed_dialog(false, progress_kind, 640, 420, |dialog| unsafe {
        assert!(!super::scheme_dark(dialog.hwnd), "the window opens light");
        for (mode, dark) in [(ColorMode::Dark, true), (ColorMode::Light, false)] {
            let mut settings = dialog.app().snapshot().settings.clone();
            settings.set_color_mode(mode);
            dialog.app().update_settings_quiet(settings).unwrap();
            SendMessageW(dialog.hwnd, WM_TIMER, super::TIMER_DIALOG, 0);
            assert_eq!(
                super::scheme_dark(dialog.hwnd),
                dark,
                "{mode:?}: the scheme"
            );
            assert_eq!(
                dark_caption::stored(dialog.hwnd),
                Some(dark as i32),
                "{mode:?}: the title bar"
            );
        }
    });
}

/// A dialog that closes with a commit row, and what that row holds.
struct CommitCase {
    name: &'static str,
    make: fn() -> super::DialogKind,
    width: i32,
    height: i32,
    /// The button that does the dialog's work and closes it; none when the
    /// closing button is the only commit button.
    affirmative: Option<i32>,
    /// Further buttons that do work and close the dialog, in the order they
    /// follow the affirmative button.
    also: &'static [i32],
    /// The button that closes the dialog without doing its work.
    closer: i32,
    /// The button that carries `BS_DEFPUSHBUTTON`, the one Enter presses.
    default: Option<i32>,
    /// Puts the dialog into the state the case is about.
    prepare: fn(&HiddenDialog),
}

impl CommitCase {
    fn also(mut self, buttons: &'static [i32]) -> Self {
        self.also = buttons;
        self
    }
}

/// A visible control of a dialog.
struct Shown {
    id: i32,
    rect: windows_sys::Win32::Foundation::RECT,
    tab_stop: bool,
    default: bool,
}

/// The visible controls of the dialog in tab order (the first child is the
/// first control Tab reaches), with their rectangles on the screen.
unsafe fn shown_controls(hwnd: super::HWND) -> Vec<Shown> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetDlgCtrlID, GetWindow, GetWindowLongPtrW, GetWindowRect, BS_DEFPUSHBUTTON, BS_TYPEMASK,
        GWL_STYLE, GW_CHILD, GW_HWNDNEXT, WS_TABSTOP, WS_VISIBLE,
    };

    let mut shown = Vec::new();
    let mut child = GetWindow(hwnd, GW_CHILD);
    while !child.is_null() {
        let style = GetWindowLongPtrW(child, GWL_STYLE) as u32;
        if style & WS_VISIBLE != 0 {
            let mut rect: RECT = std::mem::zeroed();
            GetWindowRect(child, &mut rect);
            shown.push(Shown {
                id: GetDlgCtrlID(child),
                rect,
                tab_stop: style & WS_TABSTOP != 0,
                default: super::window_class(child).eq_ignore_ascii_case("Button")
                    && style & BS_TYPEMASK as u32 == BS_DEFPUSHBUTTON as u32,
            });
        }
        child = GetWindow(child, GW_HWNDNEXT);
    }
    shown
}

/// What is wrong with the dialog's commit row as it is laid out now; empty
/// when the row follows the Windows order. Positions are screen positions,
/// so in a mirrored dialog the row reads from the right and ends at the
/// left edge.
unsafe fn commit_row_problems(
    dialog: &HiddenDialog,
    case: &CommitCase,
    mirrored: bool,
) -> Vec<String> {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetDlgCtrlID, GetDlgItem, GetNextDlgTabItem,
    };

    // The surface under Modern Settings' pinned bar holds the row; it is
    // not one of its controls.
    let shown: Vec<Shown> = shown_controls(dialog.hwnd)
        .into_iter()
        .filter(|control| control.id != super::S_BAR)
        .collect();
    let mut commit: Vec<&Shown> = Vec::new();
    for id in case
        .affirmative
        .into_iter()
        .chain(case.also.iter().copied())
        .chain([case.closer])
    {
        match shown.iter().find(|control| control.id == id) {
            Some(control) => commit.push(control),
            None => return vec![format!("the commit button {id} is not shown")],
        }
    }
    let closer = commit[commit.len() - 1];
    let mut problems = Vec::new();

    for pair in commit.windows(2) {
        let (first, second) = (pair[0], pair[1]);
        let in_order = if mirrored {
            second.rect.right <= first.rect.left
        } else {
            first.rect.right <= second.rect.left
        };
        if !in_order {
            problems.push(format!(
                "the commit button {} (x {}..{}) does not come before the commit button {} (x {}..{})",
                first.id, first.rect.left, first.rect.right, second.id, second.rect.left, second.rect.right
            ));
        }
    }

    let mut client: RECT = std::mem::zeroed();
    GetClientRect(dialog.hwnd, &mut client);
    let mut near = POINT { x: 0, y: 0 };
    let mut far = POINT {
        x: client.right,
        y: 0,
    };
    ClientToScreen(dialog.hwnd, &mut near);
    ClientToScreen(dialog.hwnd, &mut far);
    let dpi = (*dialog.raw).dpi;
    // A Modern button's window reaches its focus ring past the face.
    let margin = if super::modern() {
        super::scale(super::ADD_PAD, dpi) - super::scale(super::FOCUS_MARGIN, dpi)
    } else {
        super::scale(super::DIALOG_MARGIN, dpi)
    };
    let edge = if mirrored {
        closer.rect.left - near.x.min(far.x)
    } else {
        near.x.max(far.x) - closer.rect.right
    };
    if edge != margin {
        problems.push(format!(
            "the closing button is {edge} px from the dialog's trailing edge, not the {margin} px margin"
        ));
    }

    let in_row = |control: &Shown| {
        control.rect.top < closer.rect.bottom && control.rect.bottom > closer.rect.top
    };
    let commit_ids: Vec<i32> = commit.iter().map(|control| control.id).collect();
    let span_left = commit
        .iter()
        .map(|control| control.rect.left)
        .min()
        .unwrap();
    let span_right = commit
        .iter()
        .map(|control| control.rect.right)
        .max()
        .unwrap();
    for other in shown
        .iter()
        .filter(|control| !commit_ids.contains(&control.id) && in_row(control))
    {
        let before_the_commit_buttons = if mirrored {
            other.rect.left >= span_right
        } else {
            other.rect.right <= span_left
        };
        if !before_the_commit_buttons {
            problems.push(format!(
                "control {} stands in the commit row and not before its buttons",
                other.id
            ));
        }
    }

    let row_tab: Vec<i32> = shown
        .iter()
        .filter(|control| control.tab_stop && in_row(control))
        .map(|control| control.id)
        .collect();
    if !row_tab.ends_with(&commit_ids) {
        problems.push(format!(
            "the row is reached in the order {row_tab:?} and does not end with {commit_ids:?}"
        ));
    }
    let enabled = |id: i32| IsWindowEnabled(GetDlgItem(dialog.hwnd, id)) != 0;
    for (index, button) in commit.iter().enumerate() {
        if !enabled(button.id) {
            continue;
        }
        let Some(expected) = commit[index + 1..]
            .iter()
            .find(|control| enabled(control.id))
        else {
            continue;
        };
        let next = GetDlgCtrlID(GetNextDlgTabItem(
            dialog.hwnd,
            GetDlgItem(dialog.hwnd, button.id),
            0,
        ));
        if next != expected.id {
            problems.push(format!(
                "Tab from the commit button {} reaches control {next}, not the commit button {}",
                button.id, expected.id
            ));
        }
    }

    let defaults: Vec<i32> = shown
        .iter()
        .filter(|control| control.default)
        .map(|control| control.id)
        .collect();
    if defaults != case.default.into_iter().collect::<Vec<_>>() {
        problems.push(format!(
            "the default buttons are {defaults:?}, expected {:?}",
            case.default
        ));
    }
    problems
}

/// The job view is not in this table: its command row is not a commit row.
#[test]
fn the_commit_row_of_every_dialog_follows_the_windows_order() {
    use super::{
        add_window_height, settings_logical_height, settings_width, wizard_tools_window_height,
        DialogKind, C_SCAN, D_ADD_OK, D_CANCEL, E_CLOSE, ID_WIZARD_RETRY, ID_WIZARD_START, J_CLOSE,
        K_ADD, L_ADD, L_SAVE, M_MP3, M_QUEUE, RENAME_LOGICAL_HEIGHT, RN_OK, R_SAVE, SETTINGS_FRAME,
        SPEED_LOGICAL_HEIGHT, SP_OK, S_OK, Y_SAVE,
    };
    use crate::model::UiMode;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_LAYOUTRTL,
    };

    fn add_advanced() -> DialogKind {
        match add_kind() {
            DialogKind::Add(mut f) => {
                f.advanced = true;
                DialogKind::Add(f)
            }
            other => other,
        }
    }
    fn media_advanced() -> DialogKind {
        match media_kind() {
            DialogKind::Media(mut f) => {
                f.advanced = true;
                DialogKind::Media(f)
            }
            other => other,
        }
    }
    fn media_loaded() -> DialogKind {
        match media_kind() {
            DialogKind::Media(mut f) => {
                f.populated = true;
                DialogKind::Media(f)
            }
            other => other,
        }
    }
    fn failed_analysis(dialog: &HiddenDialog) {
        unsafe {
            if let DialogKind::Media(f) = &mut (*dialog.raw).kind {
                f.report_shown = true;
            }
            super::layout_dialog(&*dialog.raw);
        }
    }
    let nothing: fn(&HiddenDialog) = |_| {};
    let mut wrong = Vec::new();
    for in_modern in [false, true] {
        // The sizes below are each theme's own, read on this thread.
        super::set_modern(in_modern);
        let basic_height = settings_logical_height(in_modern, true) + SETTINGS_FRAME;
        let advanced_height = settings_logical_height(in_modern, false) + SETTINGS_FRAME;
        let settings_width = settings_width();
        fn case(
            name: &'static str,
            make: fn() -> DialogKind,
            (width, height): (i32, i32),
            (affirmative, closer): (Option<i32>, i32),
            default: Option<i32>,
            prepare: fn(&HiddenDialog),
        ) -> CommitCase {
            CommitCase {
                name,
                make,
                width,
                height,
                affirmative,
                also: &[],
                closer,
                default,
                prepare,
            }
        }
        let cases = [
            case(
                "wizard, basic",
                || wizard_kind(true),
                (576, 412),
                (Some(ID_WIZARD_START), D_CANCEL),
                Some(ID_WIZARD_START),
                nothing,
            ),
            case(
                "wizard, advanced",
                || wizard_kind(false),
                (576, 412),
                (Some(ID_WIZARD_START), D_CANCEL),
                Some(ID_WIZARD_START),
                nothing,
            ),
            case(
                "wizard, media tools",
                wizard_tools_kind,
                (576, wizard_tools_window_height(in_modern)),
                (None, D_CANCEL),
                Some(D_CANCEL),
                tools_install_running,
            ),
            case(
                "wizard, media tools failed",
                wizard_tools_kind,
                (576, wizard_tools_window_height(in_modern)),
                (Some(ID_WIZARD_RETRY), D_CANCEL),
                Some(D_CANCEL),
                tools_install_failed,
            ),
            case(
                "new download",
                add_kind,
                (620, add_window_height(false)),
                (Some(D_ADD_OK), D_CANCEL),
                Some(D_ADD_OK),
                nothing,
            ),
            case(
                "new download, advanced",
                add_advanced,
                (620, add_window_height(true)),
                (Some(D_ADD_OK), D_CANCEL),
                Some(D_ADD_OK),
                nothing,
            ),
            case(
                "settings, basic",
                || settings_kind(UiMode::Simple),
                (settings_width, basic_height),
                (Some(S_OK), D_CANCEL),
                Some(S_OK),
                nothing,
            ),
            case(
                "settings, general",
                || settings_kind(UiMode::Advanced),
                (settings_width, advanced_height),
                (Some(S_OK), D_CANCEL),
                Some(S_OK),
                nothing,
            ),
            case(
                "settings, advanced tab",
                || settings_kind(UiMode::Advanced),
                (settings_width, advanced_height),
                (Some(S_OK), D_CANCEL),
                Some(S_OK),
                |d| d.show_tab(1),
            ),
            case(
                "settings, network tab",
                || settings_kind(UiMode::Advanced),
                (settings_width, advanced_height),
                (Some(S_OK), D_CANCEL),
                Some(S_OK),
                |d| d.show_tab(2),
            ),
            case(
                "settings, behaviour tab",
                || settings_kind(UiMode::Advanced),
                (settings_width, advanced_height),
                (Some(S_OK), D_CANCEL),
                Some(S_OK),
                |d| d.show_tab(3),
            ),
            case(
                "speed limit",
                speed_kind,
                (420, SPEED_LOGICAL_HEIGHT + SETTINGS_FRAME + 1),
                (Some(SP_OK), D_CANCEL),
                Some(SP_OK),
                nothing,
            ),
            case(
                "rename",
                rename_kind,
                (460, RENAME_LOGICAL_HEIGHT + SETTINGS_FRAME + 1),
                (Some(RN_OK), D_CANCEL),
                Some(RN_OK),
                nothing,
            ),
            case(
                "site logins",
                logins_kind,
                (700, 470),
                (Some(L_SAVE), D_CANCEL),
                Some(L_ADD),
                nothing,
            ),
            case(
                "media picker, preparing",
                media_kind,
                (640, 420),
                (None, D_CANCEL),
                None,
                nothing,
            ),
            case(
                "media picker, preparing a failed analysis",
                media_kind,
                (640, 420),
                (None, D_CANCEL),
                None,
                failed_analysis,
            ),
            case(
                "media picker",
                media_loaded,
                (640, 420),
                (Some(M_QUEUE), D_CANCEL),
                Some(M_QUEUE),
                nothing,
            )
            .also(&[M_MP3]),
            case(
                "media picker, advanced",
                media_advanced,
                (640, 730),
                (Some(M_QUEUE), D_CANCEL),
                Some(M_QUEUE),
                nothing,
            )
            .also(&[M_MP3]),
            case(
                "media picker, failed analysis, advanced",
                media_advanced,
                (640, 730),
                (Some(M_QUEUE), D_CANCEL),
                Some(M_QUEUE),
                failed_analysis,
            ),
            case(
                "queues",
                queues_kind,
                (700, 470),
                (None, D_CANCEL),
                None,
                nothing,
            ),
            case(
                "folder rules",
                rules_kind,
                (700, 470),
                (None, D_CANCEL),
                Some(R_SAVE),
                nothing,
            ),
            case(
                "site crawler",
                crawler_kind,
                (700, 470),
                (None, D_CANCEL),
                Some(C_SCAN),
                nothing,
            ),
            case(
                "file sync",
                sync_kind,
                (700, 470),
                (None, D_CANCEL),
                Some(Y_SAVE),
                nothing,
            ),
            case(
                "page links",
                page_links_kind,
                (700, 470),
                (Some(K_ADD), D_CANCEL),
                None,
                nothing,
            ),
            case(
                "event log",
                events_kind,
                (700, 470),
                (None, E_CLOSE),
                None,
                nothing,
            ),
            case(
                "job log",
                job_log_kind,
                (700, 470),
                (None, J_CLOSE),
                None,
                nothing,
            ),
            case(
                "media tools",
                tools_kind,
                (700, 470),
                (None, D_CANCEL),
                None,
                nothing,
            ),
        ];

        for case in cases {
            let make = case.make;
            let themed = move || {
                super::set_modern(in_modern);
                make()
            };
            let found = with_dialog(themed, case.width, case.height, |dialog| unsafe {
                (case.prepare)(dialog);
                let mut found = commit_row_problems(dialog, &case, false);
                let style = GetWindowLongPtrW(dialog.hwnd, GWL_EXSTYLE);
                SetWindowLongPtrW(dialog.hwnd, GWL_EXSTYLE, style | WS_EX_LAYOUTRTL as isize);
                super::layout_dialog(&*dialog.raw);
                let mirrored = commit_row_problems(dialog, &case, true);
                found.extend(
                    mirrored
                        .into_iter()
                        .map(|problem| format!("mirrored: {problem}")),
                );
                found
            });
            if !found.is_empty() {
                wrong.push((in_modern, case.name, found));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "dialogs (modern, name) whose commit row is not in the Windows order: {wrong:#?}"
    );
}

/// A button of an open alert.
struct AlertButton {
    handle: usize,
    id: i32,
    left: i32,
    default: bool,
}

/// Opens an alert with `open` on a private desktop, reads its buttons in
/// tab order from a second thread, lets `act` answer the alert, and returns
/// what `open` returned with the buttons that were read.
fn answer_alert<T: Send>(
    open: impl FnOnce() -> T + Send,
    act: impl FnOnce(usize, &[AlertButton]) + Send,
) -> (T, Vec<AlertButton>) {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::System::StationsAndDesktops::{GetThreadDesktop, SetThreadDesktop};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetDlgCtrlID, GetWindow, GetWindowLongPtrW, GetWindowRect, IsWindow,
        IsWindowVisible, PostMessageW, BS_DEFPUSHBUTTON, BS_TYPEMASK, GWL_STYLE, GW_CHILD,
        GW_HWNDNEXT, WM_CLOSE,
    };

    on_private_desktop(|| unsafe {
        register_test_classes();
        let desktop = GetThreadDesktop(GetCurrentThreadId()) as usize;
        let opened = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let watcher = scope.spawn(|| {
                assert_ne!(SetThreadDesktop(desktop as _), 0, "the thread moves over");
                let class = super::wide(super::CLASS_ALERT);
                let mut alert = 0usize;
                // The alert is shown after its buttons exist; a window that is
                // found earlier has a part of them, and one that opens late is
                // waited for, because nothing else would close it.
                while !opened.load(std::sync::atomic::Ordering::SeqCst) {
                    let found = FindWindowW(class.as_ptr(), std::ptr::null());
                    if !found.is_null() && IsWindowVisible(found) != 0 {
                        alert = found as usize;
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                let mut buttons = Vec::new();
                if alert == 0 {
                    return buttons;
                }
                let mut child = GetWindow(alert as _, GW_CHILD);
                while !child.is_null() {
                    if super::window_class(child).eq_ignore_ascii_case("Button") {
                        let mut rect: RECT = std::mem::zeroed();
                        GetWindowRect(child, &mut rect);
                        let style = GetWindowLongPtrW(child, GWL_STYLE) as u32;
                        buttons.push(AlertButton {
                            handle: child as usize,
                            id: GetDlgCtrlID(child),
                            left: rect.left,
                            default: style & BS_TYPEMASK as u32 == BS_DEFPUSHBUTTON as u32,
                        });
                    }
                    child = GetWindow(child, GW_HWNDNEXT);
                }
                // A panic in `act` is raised after the alert is closed: the test
                // thread would wait for an open alert for good.
                let acted =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| act(alert, &buttons)));
                for _ in 0..100 {
                    if IsWindow(alert as _) == 0 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                if IsWindow(alert as _) != 0 {
                    PostMessageW(alert as _, WM_CLOSE, 0, 0);
                }
                if let Err(panic) = acted {
                    std::panic::resume_unwind(panic);
                }
                buttons
            });
            let result = open();
            opened.store(true, std::sync::atomic::Ordering::SeqCst);
            (result, watcher.join().unwrap())
        })
    })
}

fn press_escape(alert: usize, _: &[AlertButton]) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_KEYDOWN};
    unsafe { PostMessageW(alert as _, WM_KEYDOWN, 0x1B, 0) };
}

/// Answers the alert with its `index`-th button from the left.
fn click_button(index: usize) -> impl FnOnce(usize, &[AlertButton]) + Send {
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, BM_CLICK};
    move |_, buttons| {
        let mut by_position: Vec<_> = buttons.iter().collect();
        by_position.sort_by_key(|button| button.left);
        unsafe { PostMessageW(by_position[index].handle as _, BM_CLICK, 0, 0) };
    }
}

/// The button ids from the left, and the same ids in tab order.
fn alert_order(buttons: &[AlertButton]) -> (Vec<i32>, Vec<i32>) {
    let mut by_position: Vec<_> = buttons.iter().collect();
    by_position.sort_by_key(|button| button.left);
    (
        by_position.iter().map(|button| button.id).collect(),
        buttons.iter().map(|button| button.id).collect(),
    )
}

#[test]
fn the_update_offer_reads_install_skip_this_version_later_and_escape_means_later() {
    use crate::update::{UpdateDecision, UpdateManifest};
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDNO, IDYES};

    let offer = || {
        with_common_controls_6(|| {
            super::offer_update_with(
                &UpdateManifest {
                    version: "9.9.9".into(),
                    url: "https://update.example/setup.exe".into(),
                    sha256: String::new(),
                },
                "9.9.8",
                true,
                "https://releases.example/v9.9.9",
                |_| true,
            )
        })
    };
    let name = |decision: Option<UpdateDecision>| match decision {
        Some(UpdateDecision::Install) => "install",
        Some(UpdateDecision::Skip) => "skip",
        Some(UpdateDecision::Later) => "later",
        None => "none",
    };

    let (decision, buttons) = answer_alert(offer, press_escape);
    assert_eq!(name(decision), "later", "Escape postpones the offer");
    let (from_the_left, tab_order) = alert_order(&buttons);
    assert_eq!(from_the_left.len(), 3);
    assert_eq!(
        (from_the_left[0], from_the_left[2]),
        (IDYES, IDNO),
        "Install first, Later last"
    );
    assert_eq!(tab_order, from_the_left, "Tab follows the buttons");
    assert_eq!(
        buttons
            .iter()
            .filter(|button| button.default)
            .map(|button| button.id)
            .collect::<Vec<_>>(),
        [IDYES],
        "Install is the default button"
    );
    for (index, expected) in ["install", "skip", "later"].into_iter().enumerate() {
        let (decision, _) = answer_alert(offer, click_button(index));
        assert_eq!(name(decision), expected, "button {index} from the left");
    }
}

/// Runs `body` with comctl32 version 6 active on this thread, the way the application's
/// manifest makes it for the whole process. The test executable has no manifest, and the
/// link control exists only in version 6.
pub(super) fn with_common_controls_6<T>(body: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
        ActivateActCtx, CreateActCtxW, DeactivateActCtx, ReleaseActCtx, ACTCTXW,
    };

    const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency><dependentAssembly>
    <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
  </dependentAssembly></dependency>
</assembly>"#;
    let path = std::env::temp_dir().join(format!(
        "ssdownload-common-controls-{}.manifest",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&path, MANIFEST).unwrap();
    let source = super::wide(&path.to_string_lossy());
    unsafe {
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
            "the manifest creates an activation context"
        );
        let mut cookie = 0usize;
        assert_ne!(ActivateActCtx(context, &mut cookie), 0);
        let result = body();
        DeactivateActCtx(0, cookie);
        ReleaseActCtx(context);
        result
    }
}

/// Handle, class and text of every child of an open alert, in tab order.
fn alert_children(alert: usize) -> Vec<(usize, String, String)> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindow, GW_CHILD, GW_HWNDNEXT};

    let mut children = Vec::new();
    unsafe {
        let mut child = GetWindow(alert as _, GW_CHILD);
        while !child.is_null() {
            children.push((
                child as usize,
                super::window_class(child),
                // A link control reports its length with the terminator.
                super::text(child).trim_end_matches('\0').to_string(),
            ));
            child = GetWindow(child, GW_HWNDNEXT);
        }
    }
    children
}

fn screen_rect(window: usize) -> windows_sys::Win32::Foundation::RECT {
    use windows_sys::Win32::{Foundation::RECT, UI::WindowsAndMessaging::GetWindowRect};

    unsafe {
        let mut rect: RECT = std::mem::zeroed();
        GetWindowRect(window as _, &mut rect);
        rect
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..100 {
        if done() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    panic!("timed out waiting until {what}");
}

/// The input state (focus, mouse capture) of the thread that owns `alert`.
fn input_state(alert: usize) -> windows_sys::Win32::UI::WindowsAndMessaging::GUITHREADINFO {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO,
    };

    unsafe {
        let mut info: GUITHREADINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
        GetGUIThreadInfo(
            GetWindowThreadProcessId(alert as _, std::ptr::null_mut()),
            &mut info,
        );
        info
    }
}

/// The window that has the keyboard focus in the thread that owns `alert`.
fn focused_window(alert: usize) -> usize {
    input_state(alert).hwndFocus as usize
}

/// Posts a key press to `window`. A real key goes to the window that has the focus.
fn post_key(window: usize, key: u16) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_KEYDOWN};

    unsafe { PostMessageW(window as _, WM_KEYDOWN, key as usize, 0) };
}

fn is_topmost(window: usize) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, GWL_EXSTYLE, WS_EX_TOPMOST,
    };

    unsafe { GetWindowLongPtrW(window as _, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0 }
}

/// The update offer of the tests in English (offered 9.9.9, running 1.2.3) whose link
/// opens `page` through `open`.
fn english_offer(
    page: &'static str,
    open: fn(&str) -> bool,
) -> Option<crate::update::UpdateDecision> {
    with_common_controls_6(|| {
        crate::i18n::with_language("en", || {
            super::offer_update_with(
                &crate::update::UpdateManifest {
                    version: "9.9.9".into(),
                    url: "https://update.example/setup.exe".into(),
                    sha256: String::new(),
                },
                "1.2.3",
                true,
                page,
                open,
            )
        })
    })
}

/// Presses Tab on the offer until the link has the focus, and returns the link.
fn tab_to_the_link(alert: usize) -> usize {
    let link = alert_children(alert)
        .into_iter()
        .find(|child| child.1 == "SysLink")
        .expect("the offer has a link")
        .0;
    tab_until_focused(alert, link);
    link
}

#[test]
fn the_update_offer_names_both_versions_and_is_as_tall_as_its_text() {
    use crate::update::UpdateManifest;
    use windows_sys::Win32::UI::{
        HiDpi::GetDpiForWindow,
        WindowsAndMessaging::{GetDlgCtrlID, SendMessageW, WM_GETFONT},
    };

    for info in crate::i18n::LANGUAGES.iter() {
        let code = info.code;
        let offer = || {
            with_common_controls_6(|| {
                crate::i18n::with_language(code, || {
                    super::offer_update_with(
                        &UpdateManifest {
                            version: "9.9.9".into(),
                            url: "https://update.example/setup.exe".into(),
                            sha256: String::new(),
                        },
                        "1.2.3",
                        true,
                        "https://releases.example/v9.9.9",
                        |_| true,
                    )
                })
            })
        };
        answer_alert(offer, |alert, buttons| unsafe {
            let children = alert_children(alert);
            let body = children
                .iter()
                .find(|child| GetDlgCtrlID(child.0 as _) == super::ALERT_BODY_ID)
                .unwrap_or_else(|| panic!("{code}: the offer has a body"));
            let link = children
                .iter()
                .find(|child| child.1 == "SysLink")
                .unwrap_or_else(|| panic!("{code}: the offer has a link"));

            assert!(
                children.iter().all(|child| child.1 != "Edit"),
                "{code}: the body would need a scrolling box"
            );
            for (what, text) in [("body", &body.2), ("link", &link.2)] {
                assert!(
                    text.contains("9.9.9"),
                    "{code}: the {what} names the new version"
                );
            }
            assert!(
                body.2.contains("1.2.3"),
                "{code}: the body names the running version"
            );
            match code {
                "en" => {
                    assert_eq!(
                        body.2,
                        "SSDownload 9.9.9 is available. You have 1.2.3.\n\nUpdate now?"
                    );
                    assert_eq!(link.2, "<a>What's new in 9.9.9</a>");
                }
                "tr" => {
                    assert_eq!(
                        body.2,
                        "SSDownload 9.9.9 hazır. Kullandığınız sürüm: 1.2.3.\n\nŞimdi güncellensin mi?"
                    );
                    assert_eq!(link.2, "<a>9.9.9 sürümündeki yenilikler</a>");
                }
                _ => {
                    assert_ne!(
                        body.2, "SSDownload 9.9.9 is available. You have 1.2.3.\n\nUpdate now?",
                        "{code}: the body is translated"
                    );
                    assert_ne!(
                        link.2, "<a>What's new in 9.9.9</a>",
                        "{code}: the link is translated"
                    );
                }
            }

            // The box is as tall as its content: body, link and buttons follow one
            // another one gap apart, and the buttons end one margin above the frame.
            let dpi = GetDpiForWindow(alert as _);
            let (gap, margin) = (super::scale(8, dpi), super::scale(12, dpi));
            let (body_box, link_box) = (screen_rect(body.0), screen_rect(link.0));
            let font = SendMessageW(body.0 as _, WM_GETFONT, 0, 0) as super::HFONT;
            let label = link.2.trim_start_matches("<a>").trim_end_matches("</a>");
            for (what, window, text) in [
                ("body", &body_box, &body.2),
                ("link", &link_box, &label.to_string()),
            ] {
                assert_eq!(
                    window.bottom - window.top,
                    super::wrapped_height(font, text, window.right - window.left),
                    "{code}: the {what} is as tall as its text"
                );
            }
            let button_top = buttons
                .iter()
                .map(|button| screen_rect(button.handle).top)
                .min()
                .unwrap();
            let button_bottom = buttons
                .iter()
                .map(|button| screen_rect(button.handle).bottom)
                .max()
                .unwrap();
            let mut client: windows_sys::Win32::Foundation::RECT = std::mem::zeroed();
            windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(alert as _, &mut client);
            let mut origin = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
            windows_sys::Win32::Graphics::Gdi::ClientToScreen(alert as _, &mut origin);
            assert_eq!(
                link_box.top - body_box.bottom,
                gap,
                "{code}: link under the body"
            );
            assert_eq!(
                button_top - link_box.bottom,
                gap,
                "{code}: buttons under the link"
            );
            assert_eq!(
                origin.y + client.bottom - button_bottom,
                margin,
                "{code}: nothing is left empty under the buttons"
            );
        });
    }
}

#[test]
fn the_release_page_link_takes_tab_focus_and_opens_the_page_it_was_given() {
    use std::sync::Mutex;
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN, VK_SPACE, VK_TAB},
        WindowsAndMessaging::{PostMessageW, IDYES, WM_LBUTTONDOWN, WM_LBUTTONUP},
    };

    static OPENED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn record(address: &str) -> bool {
        OPENED.lock().unwrap().push(address.to_string());
        true
    }
    let opened = || OPENED.lock().unwrap().clone();
    let page = "https://releases.example/v9.9.9";

    answer_alert(
        || english_offer(page, record),
        |alert, buttons| unsafe {
            let link = tab_to_the_link(alert);
            assert!(opened().is_empty(), "moving the focus opens nothing");

            post_key(link, VK_RETURN);
            wait_until("Enter opens the page", || opened().len() == 1);
            post_key(link, VK_SPACE);
            wait_until("Space opens the page", || opened().len() == 2);
            PostMessageW(link as _, WM_LBUTTONDOWN, 1, 3 | (3 << 16));
            PostMessageW(link as _, WM_LBUTTONUP, 0, 3 | (3 << 16));
            wait_until("a click opens the page", || opened().len() == 3);
            assert_eq!(
                opened(),
                [page, page, page],
                "every way in opens the given page"
            );

            let install = buttons
                .iter()
                .find(|button| button.id == IDYES)
                .unwrap()
                .handle;
            post_key(focused_window(alert), VK_TAB);
            wait_until("one Tab leaves the link for Install", || {
                focused_window(alert) == install
            });
            post_key(alert, VK_ESCAPE);
        },
    );
}

#[test]
fn the_offer_steps_back_from_the_top_once_its_link_has_opened_the_page() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};

    answer_alert(
        || english_offer("https://releases.example/v9.9.9", |_| true),
        |alert, _| {
            assert!(
                is_topmost(alert),
                "the offer opens on top of the other windows"
            );
            let link = tab_to_the_link(alert);
            assert!(is_topmost(alert), "moving the focus keeps it there");
            post_key(link, VK_RETURN);
            wait_until("the offer steps back from the top", || !is_topmost(alert));
            post_key(alert, VK_ESCAPE);
        },
    );
}

#[test]
fn a_page_that_cannot_be_opened_is_named_in_a_notice_and_the_offer_stays_on_top() {
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN},
        WindowsAndMessaging::{GetDlgCtrlID, IsWindow},
    };

    let page = "https://releases.example/v9.9.9";
    answer_alert(
        || english_offer(page, |_| false),
        |alert, _| unsafe {
            let link = tab_to_the_link(alert);
            post_key(link, VK_RETURN);

            let mut notice = 0;
            wait_until("a notice opens over the offer", || {
                notice = notice_over(alert);
                notice != 0
            });
            let body = alert_children(notice)
                .into_iter()
                .find(|child| GetDlgCtrlID(child.0 as _) == super::ALERT_BODY_ID)
                .expect("the notice has a body")
                .2;
            assert_eq!(
                body,
                format!(
                    "The release page could not be opened; paste this address into your browser:\n{page}"
                )
            );
            assert!(
                is_topmost(alert),
                "the offer stays on top while the notice shows"
            );

            post_key(notice, VK_ESCAPE);
            wait_until("the notice closes", || IsWindow(notice as _) == 0);
            assert!(is_topmost(alert), "the offer stays on top: no page is open");
            post_key(alert, VK_ESCAPE);
        },
    );
}

/// How many pixels of `window` inside the screen rectangle of `area` are exactly `rgb`,
/// as the window draws itself.
fn pixels_of(window: usize, area: usize, rgb: [u8; 3]) -> usize {
    pixels_in(window, screen_rect(area), rgb)
}

/// How many pixels of `window` inside the screen rectangle `area` are exactly `rgb`,
/// as the window draws itself.
fn pixels_in(window: usize, area: windows_sys::Win32::Foundation::RECT, rgb: [u8; 3]) -> usize {
    use windows_sys::Win32::{
        Graphics::Gdi::{
            CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
            ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
        },
        Storage::Xps::PrintWindow,
    };

    unsafe {
        let frame = screen_rect(window);
        let (width, height) = (frame.right - frame.left, frame.bottom - frame.top);
        let screen = GetDC(std::ptr::null_mut());
        let memory = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let previous = SelectObject(memory, bitmap as _);
        // 2 is PW_RENDERFULLCONTENT.
        PrintWindow(window as _, memory, 2);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = -height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        GetDIBits(
            memory,
            bitmap,
            0,
            height as u32,
            pixels.as_mut_ptr().cast(),
            &mut info,
            DIB_RGB_COLORS,
        );
        SelectObject(memory, previous);
        DeleteObject(bitmap as _);
        DeleteDC(memory);
        ReleaseDC(std::ptr::null_mut(), screen);

        let mut count = 0;
        for y in (area.top - frame.top).max(0)..(area.bottom - frame.top).min(height) {
            for x in (area.left - frame.left).max(0)..(area.right - frame.left).min(width) {
                let at = ((y * width + x) * 4) as usize;
                if pixels[at..at + 3] == [rgb[2], rgb[1], rgb[0]] {
                    count += 1;
                }
            }
        }
        count
    }
}

#[test]
fn the_link_is_drawn_in_the_dark_link_colour_on_the_dark_scheme_and_in_the_system_colour_otherwise()
{
    use windows_sys::Win32::{
        Graphics::Gdi::{GetSysColor, COLOR_HOTLIGHT},
        UI::{
            Input::KeyboardAndMouse::VK_ESCAPE,
            WindowsAndMessaging::{
                DestroyWindow, SetPropW, IDNO, IDYES, MB_ICONQUESTION, WS_POPUP,
            },
        },
    };

    // RGB(96, 205, 255), the colour of DARK_LINK.
    let dark_link = [0x60, 0xcd, 0xff];
    let hotlight = unsafe { GetSysColor(COLOR_HOTLIGHT) };
    let system_link = [
        hotlight as u8,
        (hotlight >> 8) as u8,
        (hotlight >> 16) as u8,
    ];
    for dark in [true, false] {
        let offer = || {
            with_common_controls_6(|| unsafe {
                // The scheme of an alert is the one of its owner.
                let owner = super::control(std::ptr::null_mut(), "STATIC", "", WS_POPUP, 0, 0);
                if dark {
                    SetPropW(owner, super::dark_prop(), 1usize as _);
                }
                let answer = super::run_alert_linked(
                    owner,
                    "Update now?",
                    "Update",
                    MB_ICONQUESTION,
                    Some(&[(IDYES, "Yes"), (IDNO, "No")]),
                    Some(super::AlertLink {
                        label: "What's new in 9.9.9".into(),
                        target: "https://releases.example/v9.9.9".into(),
                        open: |_| true,
                        failure: String::new(),
                    }),
                );
                DestroyWindow(owner);
                answer
            })
        };
        answer_alert(offer, |alert, _| {
            let link = alert_children(alert)
                .into_iter()
                .find(|child| child.1 == "SysLink")
                .expect("the alert has a link")
                .0;
            // The link underlines its whole text, so a link of this length has well over
            // 40 pixels of its colour once it is drawn.
            let mut drawn = (0, 0);
            for _ in 0..40 {
                drawn = (
                    pixels_of(alert, link, dark_link),
                    pixels_of(alert, link, system_link),
                );
                if (if dark { drawn.0 } else { drawn.1 }) >= 40 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            if dark {
                assert!(
                    drawn.0 >= 40,
                    "the dark scheme draws the link in its own colour: {drawn:?}"
                );
                assert_eq!(
                    drawn.1, 0,
                    "no system link blue is left on the dark surface: {drawn:?}"
                );
            } else {
                assert!(
                    drawn.1 >= 40,
                    "the light scheme draws the link in the system colour: {drawn:?}"
                );
                assert_eq!(
                    drawn.0, 0,
                    "the dark link colour does not reach the light scheme: {drawn:?}"
                );
            }
            post_key(alert, VK_ESCAPE);
        });
    }
}

#[test]
fn a_modern_alert_shows_its_message_on_the_card_and_its_buttons_on_the_command_bar() {
    use super::{
        main_palette, ramp_font, scale, ADD_FOOTER, ADD_PAD, ALERT_BODY_ID, BODY_PX, FOCUS_MARGIN,
    };
    use windows_sys::Win32::{
        Foundation::{POINT, RECT},
        Graphics::Gdi::{ClientToScreen, DeleteObject, GetObjectW, HGDIOBJ, LOGFONTW},
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::VK_ESCAPE,
            WindowsAndMessaging::{
                DestroyWindow, GetClientRect, GetDlgCtrlID, SendMessageW, SetPropW,
                MB_ICONQUESTION, WM_GETFONT, WS_POPUP,
            },
        },
    };

    let logfont = |font: HGDIOBJ| unsafe {
        let mut out: LOGFONTW = std::mem::zeroed();
        GetObjectW(
            font,
            std::mem::size_of::<LOGFONTW>() as i32,
            &mut out as *mut LOGFONTW as *mut _,
        );
        (out.lfHeight, out.lfFaceName)
    };
    let rgb = |colour: u32| [colour as u8, (colour >> 8) as u8, (colour >> 16) as u8];
    for dark in [false, true] {
        let offer = || {
            with_common_controls_6(|| unsafe {
                super::set_modern(true);
                // The scheme of an alert is the one of its owner.
                let owner = super::control(std::ptr::null_mut(), "STATIC", "", WS_POPUP, 0, 0);
                if dark {
                    SetPropW(owner, super::dark_prop(), 1usize as _);
                }
                let answer = super::run_alert_linked(
                    owner,
                    "Update now?",
                    "Update",
                    MB_ICONQUESTION,
                    Some(&OFFER_BUTTONS),
                    Some(super::AlertLink {
                        label: "What's new in 9.9.9".into(),
                        target: "https://releases.example/v9.9.9".into(),
                        open: |_| true,
                        failure: String::new(),
                    }),
                );
                DestroyWindow(owner);
                answer
            })
        };
        answer_alert(offer, |alert, buttons| unsafe {
            let dpi = GetDpiForWindow(alert as _);
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(alert as _, &mut client);
            let mut origin = POINT { x: 0, y: 0 };
            ClientToScreen(alert as _, &mut origin);
            let bar = origin.y + client.bottom - scale(ADD_FOOTER, dpi);
            let children = alert_children(alert);
            let body = children
                .iter()
                .find(|child| GetDlgCtrlID(child.0 as _) == ALERT_BODY_ID)
                .expect("the alert has a body")
                .0;
            let link = children
                .iter()
                .find(|child| child.1 == "SysLink")
                .expect("the alert has a link")
                .0;
            let icon = children
                .iter()
                .find(|child| {
                    child.1.eq_ignore_ascii_case("Static")
                        && GetDlgCtrlID(child.0 as _) != ALERT_BODY_ID
                })
                .expect("the alert has an icon")
                .0;
            for (what, window) in [("body", body), ("link", link)] {
                assert!(
                    screen_rect(window).bottom <= bar,
                    "the {what} is on the card above the command bar"
                );
            }
            let expected = {
                let font = ramp_font(dpi, BODY_PX, false);
                let read = logfont(font as HGDIOBJ);
                DeleteObject(font as HGDIOBJ);
                read
            };
            for (what, window) in [
                ("body", body),
                ("link", link),
                ("button", buttons[0].handle),
            ] {
                assert_eq!(
                    logfont(SendMessageW(window as _, WM_GETFONT, 0, 0) as HGDIOBJ),
                    expected,
                    "the {what} is in the Body style"
                );
            }

            assert_eq!(
                alert_order(buttons).0,
                OFFER_BUTTONS.map(|(id, _)| id).to_vec(),
                "the buttons keep their order"
            );
            let ring = scale(FOCUS_MARGIN, dpi);
            let mut faces: Vec<_> = buttons
                .iter()
                .map(|button| {
                    let window = screen_rect(button.handle);
                    RECT {
                        left: window.left + ring,
                        top: window.top + ring,
                        right: window.right - ring,
                        bottom: window.bottom - ring,
                    }
                })
                .collect();
            faces.sort_by_key(|face| face.left);
            for face in &faces {
                assert!(face.top > bar, "the buttons sit on the command bar");
                assert_eq!(
                    face.bottom,
                    origin.y + client.bottom - scale(ADD_PAD, dpi),
                    "the buttons end one padding above the bottom"
                );
                assert!(
                    face.right - face.left >= scale(96, dpi),
                    "a button is at least as wide as a Modern dialog's"
                );
            }
            for pair in faces.windows(2) {
                assert!(pair[0].right < pair[1].left, "the buttons do not overlap");
            }
            assert_eq!(
                faces.last().unwrap().right,
                origin.x + client.right - scale(ADD_PAD, dpi),
                "the last button ends the command bar at its padding"
            );

            let palette = main_palette(alert as _);
            let default = buttons
                .iter()
                .find(|button| button.default)
                .expect("the alert has a default button");
            assert_eq!(default.id, OFFER_BUTTONS[0].0);
            let left = origin.x + client.left;
            let free = RECT {
                left,
                top: bar + 1,
                right: faces[0].left - ring,
                bottom: origin.y + client.bottom,
            };
            let free_pixels = ((free.right - free.left) * (free.bottom - free.top)) as usize;
            let line = |top| RECT {
                left,
                top,
                right: origin.x + client.right,
                bottom: top + 1,
            };
            let width = client.right as usize;
            let mut drawn = (0, 0, 0, 0, 0);
            let mut edges = (0, 0);
            let mut around_icon = 0;
            for _ in 0..40 {
                edges = (
                    pixels_in(alert, line(bar - 1), rgb(palette.card)),
                    pixels_in(alert, line(bar), rgb(palette.stroke)),
                );
                around_icon = pixels_of(alert, icon, rgb(palette.card));
                drawn = (
                    pixels_of(alert, body, rgb(palette.card)),
                    pixels_in(alert, free, rgb(palette.base)),
                    pixels_of(alert, default.handle, rgb(palette.accent)),
                    pixels_of(alert, link, rgb(super::link_colour(&palette))),
                    buttons
                        .iter()
                        .filter(|button| !button.default)
                        .map(|button| pixels_of(alert, button.handle, rgb(palette.accent)))
                        .sum::<usize>(),
                );
                if drawn.0 >= 100
                    && drawn.1 == free_pixels
                    && drawn.2 >= 100
                    && drawn.3 >= 40
                    && edges == (width, width)
                    && around_icon >= 64
                {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            assert!(drawn.0 >= 100, "the message is on the card: {drawn:?}");
            assert_eq!(
                drawn.1, free_pixels,
                "the command bar is in the base colour: {drawn:?}"
            );
            assert_eq!(
                edges,
                (width, width),
                "the card ends on the command bar's top line: {edges:?}"
            );
            assert!(
                drawn.2 >= 100,
                "the default button is the accent button: {drawn:?}"
            );
            assert!(drawn.3 >= 40, "the link is in the link colour: {drawn:?}");
            assert_eq!(
                drawn.4, 0,
                "only the default button is filled with the accent: {drawn:?}"
            );
            assert!(
                around_icon >= 64,
                "the icon's corners are on the card (dark: {dark}): {around_icon}"
            );
            post_key(alert, VK_ESCAPE);
        });
    }
}

#[test]
fn a_modern_alert_answers_like_a_classic_one() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDNO, IDYES, MB_ICONQUESTION};

    let offer = || {
        with_common_controls_6(|| unsafe {
            super::set_modern(true);
            super::run_alert_buttons(
                std::ptr::null_mut(),
                "Body",
                "Title",
                MB_ICONQUESTION,
                Some(&OFFER_BUTTONS),
            )
        })
    };
    assert_eq!(alert_answer(offer, click_button(0)), Some(IDYES));
    assert_eq!(alert_answer(offer, click_button(1)), Some(100));
    assert_eq!(
        alert_answer(offer, press_escape),
        Some(IDNO),
        "Escape is the last button"
    );
}

/// The rectangle an open alert's client area covers on the screen.
fn client_on_screen(alert: usize) -> windows_sys::Win32::Foundation::RECT {
    use windows_sys::Win32::{
        Foundation::{POINT, RECT},
        Graphics::Gdi::ClientToScreen,
        UI::WindowsAndMessaging::GetClientRect,
    };

    unsafe {
        let mut client: RECT = std::mem::zeroed();
        GetClientRect(alert as _, &mut client);
        let mut near = POINT {
            x: client.left,
            y: client.top,
        };
        let mut far = POINT {
            x: client.right,
            y: client.bottom,
        };
        ClientToScreen(alert as _, &mut near);
        ClientToScreen(alert as _, &mut far);
        // A mirrored window counts its x from the right.
        RECT {
            left: near.x.min(far.x),
            top: near.y.min(far.y),
            right: near.x.max(far.x),
            bottom: near.y.max(far.y),
        }
    }
}

#[test]
fn a_modern_alert_is_wide_enough_for_its_buttons_in_every_language_and_scheme() {
    use super::{ramp_font, scale, text, ADD_PAD, BODY_PX, FOCUS_MARGIN};
    use windows_sys::Win32::{
        Foundation::SIZE,
        Graphics::Gdi::{
            DeleteObject, GetDC, GetTextExtentPoint32W, ReleaseDC, SelectObject, HGDIOBJ,
        },
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::VK_ESCAPE,
            WindowsAndMessaging::{
                DestroyWindow, SetPropW, MB_ABORTRETRYIGNORE, MB_CANCELTRYCONTINUE,
                MB_ICONQUESTION, MB_OKCANCEL, MB_YESNOCANCEL, WS_POPUP,
            },
        },
    };

    type Labels = Option<fn() -> Vec<(i32, &'static str)>>;
    let question = MB_ICONQUESTION;
    let cases: [(&str, super::MESSAGEBOX_STYLE, Labels); 7] = [
        ("Abort, Retry, Ignore", MB_ABORTRETRYIGNORE | question, None),
        ("Yes, No, Cancel", MB_YESNOCANCEL | question, None),
        (
            "Cancel, Retry, Continue",
            MB_CANCELTRYCONTINUE | question,
            None,
        ),
        ("OK, Cancel", MB_OKCANCEL | question, None),
        (
            "the question about an address already in the list",
            question,
            Some(|| super::duplicate_address_buttons().to_vec()),
        ),
        (
            "the About box",
            super::ABOUT_FLAGS,
            Some(|| super::about_buttons().to_vec()),
        ),
        (
            "the update offer",
            question,
            Some(|| super::update_offer_buttons(true).to_vec()),
        ),
    ];
    for info in crate::i18n::LANGUAGES.iter() {
        let code = info.code;
        for dark in [false, true] {
            for (name, flags, labels) in cases {
                let open = || {
                    with_common_controls_6(|| {
                        crate::i18n::with_language(code, || unsafe {
                            super::set_modern(true);
                            // The scheme of an alert is the one of its owner.
                            let owner =
                                super::control(std::ptr::null_mut(), "STATIC", "", WS_POPUP, 0, 0);
                            if dark {
                                SetPropW(owner, super::dark_prop(), 1usize as _);
                            }
                            let buttons = labels.map(|labels| labels());
                            let answer = super::run_alert_buttons(
                                owner,
                                "Body",
                                "Title",
                                flags,
                                buttons.as_deref(),
                            );
                            DestroyWindow(owner);
                            answer
                        })
                    })
                };
                answer_alert(open, |alert, buttons| unsafe {
                    let dpi = GetDpiForWindow(alert as _);
                    let client = client_on_screen(alert);
                    let ring = scale(FOCUS_MARGIN, dpi);
                    let pad = scale(ADD_PAD, dpi);
                    let font = ramp_font(dpi, BODY_PX, false);
                    for button in buttons {
                        let window = screen_rect(button.handle);
                        let label = text(button.handle as _);
                        let what = format!("{code} dark={dark} {name}: {label}");
                        assert!(
                            window.left >= client.left && window.right <= client.right,
                            "{what}: the button and its focus ring are inside the window \
                             ({}..{} in {}..{})",
                            window.left,
                            window.right,
                            client.left,
                            client.right
                        );
                        assert!(
                            window.left + ring >= client.left + pad
                                && window.right - ring <= client.right - pad,
                            "{what}: the face keeps the command bar's padding"
                        );
                        let dc = GetDC(std::ptr::null_mut());
                        let previous = SelectObject(dc, font as HGDIOBJ);
                        let mut extent: SIZE = std::mem::zeroed();
                        let characters = super::wide(&label);
                        GetTextExtentPoint32W(
                            dc,
                            characters.as_ptr(),
                            characters.len() as i32 - 1,
                            &mut extent,
                        );
                        SelectObject(dc, previous);
                        ReleaseDC(std::ptr::null_mut(), dc);
                        assert!(
                            window.right - window.left - 2 * ring >= extent.cx + 2 * scale(8, dpi),
                            "{what}: the label fits the face"
                        );
                    }
                    DeleteObject(font as HGDIOBJ);
                    post_key(alert, VK_ESCAPE);
                });
            }
        }
    }
}

#[test]
fn a_modern_alert_shows_a_scrolling_message_flat_on_the_card_and_a_classic_one_in_a_sunken_edge() {
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::VK_ESCAPE,
        WindowsAndMessaging::{
            DestroyWindow, GetWindowLongPtrW, SetPropW, GWL_EXSTYLE, GWL_STYLE, MB_ICONQUESTION,
            WS_BORDER, WS_EX_CLIENTEDGE, WS_POPUP,
        },
    };

    let body = (1..=400)
        .map(|line| format!("Line {line}"))
        .collect::<Vec<_>>()
        .join(
            "
",
        );
    for modern in [false, true] {
        for dark in [false, true] {
            let open = || unsafe {
                super::set_modern(modern);
                // The scheme of an alert is the one of its owner.
                let owner = super::control(std::ptr::null_mut(), "STATIC", "", WS_POPUP, 0, 0);
                if dark {
                    SetPropW(owner, super::dark_prop(), 1usize as _);
                }
                let answer = super::run_alert_buttons(
                    owner,
                    &body,
                    "Title",
                    MB_ICONQUESTION,
                    Some(&OFFER_BUTTONS),
                );
                DestroyWindow(owner);
                answer
            };
            answer_alert(open, |alert, _| unsafe {
                let edit = alert_children(alert)
                    .into_iter()
                    .find(|child| child.1 == "Edit")
                    .expect("a body this long scrolls in an edit")
                    .0;
                let extended = GetWindowLongPtrW(edit as _, GWL_EXSTYLE) as u32;
                let style = GetWindowLongPtrW(edit as _, GWL_STYLE) as u32;
                assert_eq!(
                    extended & WS_EX_CLIENTEDGE != 0,
                    !modern,
                    "modern={modern} dark={dark}: only Classic's text has a sunken edge"
                );
                assert_eq!(
                    style & WS_BORDER,
                    0,
                    "modern={modern} dark={dark}: no frame of any kind"
                );
                post_key(alert, VK_ESCAPE);
            });
        }
    }
}

#[test]
fn the_about_box_ends_with_ok_which_is_the_default_and_the_answer_to_escape() {
    use super::{
        about_buttons, run_alert_buttons, ABOUT_COPY, ABOUT_FLAGS, ABOUT_LICENSES, ABOUT_NOTES,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::IDOK;

    let about = || unsafe {
        run_alert_buttons(
            std::ptr::null_mut(),
            "SSDownload 9.9.9",
            "About SSDownload",
            ABOUT_FLAGS,
            Some(&about_buttons()),
        )
    };
    let (answer, buttons) = answer_alert(about, press_escape);
    assert_eq!(answer, Some(IDOK), "Escape answers OK");
    let (from_the_left, tab_order) = alert_order(&buttons);
    assert_eq!(
        from_the_left,
        [ABOUT_COPY, ABOUT_NOTES, ABOUT_LICENSES, IDOK]
    );
    assert_eq!(tab_order, from_the_left, "Tab follows the buttons");
    assert_eq!(
        buttons
            .iter()
            .filter(|button| button.default)
            .map(|button| button.id)
            .collect::<Vec<_>>(),
        [IDOK],
        "OK is the default button"
    );
    for (index, expected) in [ABOUT_COPY, ABOUT_NOTES, ABOUT_LICENSES, IDOK]
        .into_iter()
        .enumerate()
    {
        let (answer, _) = answer_alert(about, click_button(index));
        assert_eq!(
            answer,
            Some(expected),
            "button {index} from the left closes the box"
        );
    }
}

#[test]
fn the_about_text_is_ssdownload_s_own_and_names_no_other_program() {
    for info in crate::i18n::LANGUAGES.iter() {
        crate::i18n::with_language(info.code, || {
            let text = super::about_text();
            let language = info.code;
            assert!(
                text.starts_with(&format!("SSDownload {}\n", env!("CARGO_PKG_VERSION"))),
                "{language}: {text}"
            );
            assert_eq!(
                text.lines().filter(|line| !line.is_empty()).count(),
                3,
                "{language}: the version, the description and the DRM note only: {text}"
            );
            let lower = text.to_lowercase();
            for name in ["ffmpeg", "ffprobe", "yt-dlp", "deno", "btbn"] {
                assert!(!lower.contains(name), "{language}: {name} in {text}");
            }
        });
    }
}

#[test]
fn the_licenses_button_opens_the_notices_file_of_this_version_that_the_repository_holds() {
    let url = super::licenses_url();
    let path = url
        .strip_prefix(&format!(
            "https://github.com/isolmaz/SSDownload/blob/v{}/",
            env!("CARGO_PKG_VERSION")
        ))
        .unwrap_or_else(|| panic!("not the tag of this version: {url}"));
    assert!(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(path)
            .is_file(),
        "{path} is not in the repository"
    );
}

#[test]
fn the_licenses_button_opens_the_notices_next_to_the_program_when_they_are_there() {
    use super::{licenses_link, licenses_url};
    let folder = crate::test_http::TempDir::new("about-notices");
    assert_eq!(licenses_link(Some(&folder.0)), licenses_url());
    assert_eq!(licenses_link(None), licenses_url());
    let notices = folder.0.join("THIRD-PARTY-NOTICES.txt");
    std::fs::write(&notices, "notices").unwrap();
    assert_eq!(
        licenses_link(Some(&folder.0)),
        notices.display().to_string()
    );
}

#[test]
fn the_about_buttons_open_the_release_notes_and_the_licenses_of_this_version() {
    use super::{about_link, licenses_url, ABOUT_COPY, ABOUT_LICENSES, ABOUT_NOTES};
    use windows_sys::Win32::UI::WindowsAndMessaging::IDOK;
    assert_eq!(
        about_link(ABOUT_NOTES).as_deref(),
        Some("https://ssdownload.isolmaz.com/changelog.html")
    );
    assert_eq!(about_link(ABOUT_LICENSES), Some(licenses_url()));
    assert_eq!(about_link(ABOUT_COPY), None);
    assert_eq!(about_link(IDOK), None);
}

#[test]
fn the_packages_ship_the_third_party_notices_and_only_the_uninstaller_removes_them() {
    let read = |path: &str| {
        std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path))
            .unwrap_or_else(|error| panic!("{path}: {error}"))
    };
    assert!(
        read("scripts/package.ps1")
            .lines()
            .any(|line| line.contains("'THIRD-PARTY-NOTICES.txt'")),
        "the package folder, and with it the portable ZIP, gets the notices"
    );
    let installer = read("packaging/installer.nsi");
    let lines: Vec<&str> = installer.lines().map(str::trim).collect();
    let installed = lines
        .iter()
        .position(|line| *line == r#"File "${STAGE_DIR}\THIRD-PARTY-NOTICES.txt""#)
        .expect("Setup installs the notices");
    let removed: Vec<usize> = (0..lines.len())
        .filter(|&at| lines[at] == r#"Delete "$INSTDIR\THIRD-PARTY-NOTICES.txt""#)
        .collect();
    let uninstaller = lines
        .iter()
        .position(|line| line.starts_with("WriteUninstaller "))
        .expect("Setup writes the uninstaller");
    assert!(installed < uninstaller);
    assert!(
        matches!(removed[..], [at] if at > uninstaller),
        "only the uninstaller deletes the notices: lines {removed:?}"
    );
}

/// Posts a key press to the window that has the focus, or to `alert` while no control has
/// it: the way the keyboard delivers a key.
fn alert_key(alert: usize, key: u16) {
    post_key(
        match focused_window(alert) {
            0 => alert,
            focus => focus,
        },
        key,
    );
}

/// Presses Tab until the window `target` has the focus.
fn tab_until_focused(alert: usize, target: usize) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_TAB;

    for _ in 0..8 {
        let before = focused_window(alert);
        alert_key(alert, VK_TAB);
        wait_until("Tab moves the focus", || focused_window(alert) != before);
        if focused_window(alert) == target {
            return;
        }
    }
    panic!("Tab never reached the window {target}");
}

/// The ids of the buttons that carry the default-button mark right now.
fn default_buttons(buttons: &[AlertButton]) -> Vec<i32> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, BS_DEFPUSHBUTTON, BS_TYPEMASK, GWL_STYLE,
    };

    buttons
        .iter()
        .filter(|button| unsafe {
            GetWindowLongPtrW(button.handle as _, GWL_STYLE) as u32 & BS_TYPEMASK as u32
                == BS_DEFPUSHBUTTON as u32
        })
        .map(|button| button.id)
        .collect()
}

/// Waits until exactly the buttons `expected` carry the default-button mark.
fn wait_for_default(buttons: &[AlertButton], expected: &[i32]) {
    let mut seen = Vec::new();
    for _ in 0..100 {
        seen = default_buttons(buttons);
        if seen == expected {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    panic!("the default-button mark is on {seen:?}, expected {expected:?}");
}

/// The visible alert other than `alert`, or 0 while there is none: the notice an alert
/// opens over itself.
fn notice_over(alert: usize) -> usize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowExW, IsWindowVisible};

    let class = super::wide(super::CLASS_ALERT);
    let mut found = std::ptr::null_mut();
    loop {
        found = unsafe {
            FindWindowExW(
                std::ptr::null_mut(),
                found,
                class.as_ptr(),
                std::ptr::null(),
            )
        };
        if found.is_null() || (found as usize != alert && unsafe { IsWindowVisible(found) } != 0) {
            return found as usize;
        }
    }
}

/// Opens the alert with `open`, lets `act` press its keys and returns what it answered.
fn alert_answer(
    open: impl FnOnce() -> Option<i32> + Send,
    act: impl FnOnce(usize, &[AlertButton]) + Send,
) -> Option<i32> {
    answer_alert(open, act).0
}

/// The buttons of an update offer: the first is the default, Escape means the last.
const OFFER_BUTTONS: [(i32, &str); 3] = [
    (
        windows_sys::Win32::UI::WindowsAndMessaging::IDYES,
        "Install",
    ),
    (100, "Skip"),
    (windows_sys::Win32::UI::WindowsAndMessaging::IDNO, "Later"),
];

#[test]
fn enter_answers_an_alert_with_its_default_button() {
    use super::{run_alert, run_alert_buttons};
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::VK_RETURN,
        WindowsAndMessaging::{IDNO, IDOK, IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_OK, MB_YESNO},
    };

    let enter = |alert: usize, _: &[AlertButton]| alert_key(alert, VK_RETURN);
    for modern in [false, true] {
        let theme = if modern { "Modern" } else { "Classic" };
        let custom = |flags| {
            move || unsafe {
                super::set_modern(modern);
                run_alert_buttons(
                    std::ptr::null_mut(),
                    "Body",
                    "Title",
                    flags,
                    Some(&OFFER_BUTTONS),
                )
            }
        };
        let plain = |flags| {
            move || unsafe {
                super::set_modern(modern);
                run_alert(std::ptr::null_mut(), "Body", "Title", flags)
            }
        };
        assert_eq!(
            alert_answer(custom(MB_ICONQUESTION), enter),
            Some(IDYES),
            "{theme}: the first of three buttons"
        );
        assert_eq!(
            alert_answer(custom(MB_ICONQUESTION | MB_DEFBUTTON2), enter),
            Some(100),
            "{theme}: the button MB_DEFBUTTON2 names"
        );
        assert_eq!(
            alert_answer(plain(MB_YESNO | MB_ICONQUESTION), enter),
            Some(IDYES),
            "{theme}: Yes of a yes/no question, which has no OK"
        );
        assert_eq!(
            alert_answer(plain(MB_YESNO | MB_DEFBUTTON2), enter),
            Some(IDNO),
            "{theme}: No when the question makes it the default"
        );
        assert_eq!(alert_answer(plain(MB_OK), enter), Some(IDOK), "{theme}: OK");
    }
}

#[test]
fn enter_after_tabbing_to_another_button_answers_that_button() {
    use super::run_alert_buttons;
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::VK_RETURN, WindowsAndMessaging::MB_ICONQUESTION,
    };

    for modern in [false, true] {
        let theme = if modern { "Modern" } else { "Classic" };
        for (id, label) in OFFER_BUTTONS {
            let answer = alert_answer(
                || unsafe {
                    super::set_modern(modern);
                    run_alert_buttons(
                        std::ptr::null_mut(),
                        "Body",
                        "Title",
                        MB_ICONQUESTION,
                        Some(&OFFER_BUTTONS),
                    )
                },
                |alert, buttons| {
                    let button = buttons.iter().find(|button| button.id == id).unwrap();
                    tab_until_focused(alert, button.handle);
                    alert_key(alert, VK_RETURN);
                },
            );
            assert_eq!(answer, Some(id), "{theme}: Enter on {label}");
        }
    }
}

#[test]
fn escape_answers_an_alert_with_its_own_action_and_not_its_default_button() {
    use super::{run_alert, run_alert_buttons};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IDCANCEL, IDNO, MB_ICONQUESTION, MB_YESNO, MB_YESNOCANCEL,
    };

    let custom = || unsafe {
        run_alert_buttons(
            std::ptr::null_mut(),
            "Body",
            "Title",
            MB_ICONQUESTION,
            Some(&OFFER_BUTTONS),
        )
    };
    assert_eq!(
        alert_answer(custom, press_escape),
        Some(IDNO),
        "Later, the last of three buttons"
    );
    let plain = |flags| move || unsafe { run_alert(std::ptr::null_mut(), "Body", "Title", flags) };
    assert_eq!(
        alert_answer(plain(MB_YESNO), press_escape),
        Some(IDNO),
        "No of a yes/no question"
    );
    assert_eq!(
        alert_answer(plain(MB_YESNOCANCEL), press_escape),
        Some(IDCANCEL),
        "Cancel when there is one"
    );
}

#[test]
fn the_default_button_is_marked_again_when_the_focus_leaves_the_buttons_for_a_scrolling_body() {
    use super::run_alert_buttons;
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::VK_ESCAPE,
        WindowsAndMessaging::{IDNO, IDYES, MB_ICONQUESTION},
    };

    let body = (1..=400)
        .map(|line| format!("Line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    alert_answer(
        || unsafe {
            run_alert_buttons(
                std::ptr::null_mut(),
                &body,
                "Title",
                MB_ICONQUESTION,
                Some(&OFFER_BUTTONS),
            )
        },
        |alert, buttons| {
            let edit = alert_children(alert)
                .into_iter()
                .find(|child| child.1 == "Edit")
                .expect("a body this long scrolls in an edit")
                .0;
            let handle = |id| {
                buttons
                    .iter()
                    .find(|button| button.id == id)
                    .unwrap()
                    .handle
            };
            assert_eq!(
                default_buttons(buttons),
                [IDYES],
                "Install when the box opens"
            );

            tab_until_focused(alert, handle(IDNO));
            wait_for_default(buttons, &[IDNO]);
            tab_until_focused(alert, edit);
            wait_for_default(buttons, &[IDYES]);
            post_key(alert, VK_ESCAPE);
        },
    );
}

#[test]
fn the_default_button_is_marked_again_when_the_focus_moves_to_the_offers_link() {
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::VK_ESCAPE,
        WindowsAndMessaging::{IDNO, IDYES},
    };

    answer_alert(
        || english_offer("https://releases.example/v9.9.9", |_| true),
        |alert, buttons| {
            let link = alert_children(alert)
                .into_iter()
                .find(|child| child.1 == "SysLink")
                .expect("the offer has a link")
                .0;
            let later = buttons.iter().find(|button| button.id == IDNO).unwrap();
            assert_eq!(
                default_buttons(buttons),
                [IDYES],
                "Install when the box opens"
            );

            tab_until_focused(alert, later.handle);
            wait_for_default(buttons, &[IDNO]);
            tab_until_focused(alert, link);
            wait_for_default(buttons, &[IDYES]);
            post_key(alert, VK_ESCAPE);
        },
    );
}

#[test]
fn a_click_on_a_link_that_cannot_open_its_page_leaves_the_notice_and_the_offer_usable() {
    use crate::update::UpdateDecision;
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::IsWindowEnabled,
        WindowsAndMessaging::{IsWindow, PostMessageW, BM_CLICK, WM_LBUTTONDOWN, WM_LBUTTONUP},
    };

    let (answer, _) = answer_alert(
        || english_offer("https://releases.example/v9.9.9", |_| false),
        |alert, buttons| unsafe {
            let link = alert_children(alert)
                .into_iter()
                .find(|child| child.1 == "SysLink")
                .expect("the offer has a link")
                .0;
            PostMessageW(link as _, WM_LBUTTONDOWN, 1, 3 | (3 << 16));
            PostMessageW(link as _, WM_LBUTTONUP, 0, 3 | (3 << 16));

            let mut notice = 0;
            wait_until("a notice opens over the offer", || {
                notice = notice_over(alert);
                notice != 0
            });
            assert_eq!(
                IsWindowEnabled(alert as _),
                0,
                "the offer waits for the notice"
            );
            assert_eq!(
                input_state(alert).hwndCapture as usize,
                0,
                "no control keeps the mouse, so the notice can be clicked"
            );

            let ok = alert_children(notice)
                .into_iter()
                .find(|child| child.1 == "Button")
                .expect("the notice has OK")
                .0;
            PostMessageW(ok as _, BM_CLICK, 0, 0);
            wait_until("the notice closes", || IsWindow(notice as _) == 0);
            wait_until("the offer is enabled again", || {
                IsWindowEnabled(alert as _) != 0
            });
            click_button(1)(alert, buttons);
        },
    );
    assert!(
        matches!(answer, Some(UpdateDecision::Skip)),
        "the offer still answers its buttons"
    );
}

/// The title bar when the colour scheme is applied to a window.
mod dark_caption {
    use super::{rename_kind, with_dialog};
    use crate::gui::native;
    use std::cell::{Cell, RefCell};
    use std::ptr::null_mut;
    use windows_sys::Win32::Graphics::Dwm::DwmGetWindowAttribute;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetActiveWindow, GetFocus, SetActiveWindow,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    thread_local! {
        static SEEN: RefCell<Vec<(u32, usize)>> = const { RefCell::new(Vec::new()) };
        static STORED: RefCell<Vec<Option<i32>>> = const { RefCell::new(Vec::new()) };
        static ORIGINAL: Cell<isize> = const { Cell::new(0) };
    }

    /// Passes everything on to the window's own procedure and notes the
    /// activation messages on the way, and the title bar setting the window
    /// holds when it is told to draw its title bar.
    unsafe extern "system" fn record(
        hwnd: native::HWND,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        if matches!(
            msg,
            WM_NCACTIVATE | WM_ACTIVATE | WM_SETFOCUS | WM_KILLFOCUS
        ) {
            SEEN.with(|seen| seen.borrow_mut().push((msg, wparam)));
        }
        if msg == WM_NCACTIVATE {
            STORED.with(|held| held.borrow_mut().push(stored(hwnd)));
        }
        let original = std::mem::transmute::<isize, WNDPROC>(ORIGINAL.get());
        CallWindowProcW(original, hwnd, msg, wparam, lparam)
    }

    /// What the window is sent while the scheme is applied to it, the title
    /// bar setting it holds at each `WM_NCACTIVATE`, the active window and the
    /// focus before and after, and whether its frame is drawn active before
    /// and after. `shown` and `active` set the state it is in.
    struct Switch {
        seen: Vec<(u32, usize)>,
        stored: Vec<Option<i32>>,
        before: (usize, usize),
        after: (usize, usize),
        frame: (bool, bool),
    }

    fn switch(shown: bool, active: bool) -> Switch {
        with_dialog(rename_kind, 460, 150, |dialog| unsafe {
            let hwnd = dialog.hwnd;
            // A second window to hold the activation when the dialog must not.
            let other = native::control(null_mut(), "STATIC", "", WS_POPUP, 0, 0);
            if shown {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            ShowWindow(other, SW_SHOWNOACTIVATE);
            SetActiveWindow(if active { hwnd } else { other });
            assert_eq!(
                GetActiveWindow() == hwnd,
                active,
                "the activation is set up"
            );
            ORIGINAL.set(SetWindowLongPtrW(
                hwnd,
                GWLP_WNDPROC,
                record as *const () as isize,
            ));
            SEEN.with(|seen| seen.borrow_mut().clear());
            STORED.with(|held| held.borrow_mut().clear());
            let before = (GetActiveWindow() as usize, GetFocus() as usize);
            let frame_before = frame_is_active(hwnd);
            native::apply_scheme(hwnd, true, || {});
            let after = (GetActiveWindow() as usize, GetFocus() as usize);
            let frame_after = frame_is_active(hwnd);
            let seen = SEEN.with(|seen| seen.borrow().clone());
            let stored = STORED.with(|held| held.borrow().clone());
            DestroyWindow(other);
            Switch {
                seen,
                stored,
                before,
                after,
                frame: (frame_before, frame_after),
            }
        })
    }

    #[test]
    fn a_shown_active_window_is_told_it_lost_and_regained_the_activation() {
        let switch = switch(true, true);
        assert_eq!(
            switch.seen,
            [(WM_NCACTIVATE, 0), (WM_NCACTIVATE, 1)],
            "the title bar is drawn inactive and active again"
        );
        assert_eq!(
            switch.before, switch.after,
            "the active window and the focus stay"
        );
        assert_eq!(switch.frame, (true, true), "the frame stays active");
    }

    #[test]
    fn the_title_bar_setting_is_in_place_before_the_title_bar_is_drawn() {
        assert_eq!(
            switch(true, true).stored,
            [Some(1), Some(1)],
            "both repaints find the new setting"
        );
    }

    #[test]
    fn a_shown_inactive_window_is_told_the_opposite_and_ends_inactive() {
        let switch = switch(true, false);
        assert_eq!(
            switch.seen,
            [(WM_NCACTIVATE, 1), (WM_NCACTIVATE, 0)],
            "the title bar is drawn active and inactive again"
        );
        assert_eq!(
            switch.before, switch.after,
            "the active window and the focus stay"
        );
        assert_eq!(switch.frame, (false, false), "the frame stays inactive");
    }

    #[test]
    fn a_frame_drawn_inactive_stays_inactive_while_the_thread_has_the_window_active() {
        // The state of a window behind another application's window:
        // GetActiveWindow still names it, and its frame is drawn inactive.
        with_dialog(rename_kind, 460, 150, |dialog| unsafe {
            let hwnd = dialog.hwnd;
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            SetActiveWindow(hwnd);
            SendMessageW(hwnd, WM_NCACTIVATE, 0, 0);
            assert!(
                GetActiveWindow() == hwnd && !frame_is_active(hwnd),
                "the window is the thread's active window with an inactive frame"
            );
            native::apply_scheme(hwnd, true, || {});
            assert!(!frame_is_active(hwnd), "the frame is still inactive");
            assert_eq!(GetActiveWindow(), hwnd, "the activation is untouched");
        });
    }

    #[test]
    fn a_window_that_is_not_shown_has_no_title_bar_to_draw() {
        assert_eq!(switch(false, false).seen, []);
    }

    /// Whether the frame of `hwnd` is drawn as the active one.
    unsafe fn frame_is_active(hwnd: native::HWND) -> bool {
        let mut info: WINDOWINFO = std::mem::zeroed();
        info.cbSize = size_of::<WINDOWINFO>() as u32;
        GetWindowInfo(hwnd, &mut info);
        info.dwWindowStatus & WS_ACTIVECAPTION != 0
    }

    /// The title bar setting the window stores.
    pub(super) unsafe fn stored(hwnd: native::HWND) -> Option<i32> {
        let mut value = 0i32;
        let result = DwmGetWindowAttribute(
            hwnd,
            20,
            &mut value as *mut i32 as *mut _,
            size_of::<i32>() as u32,
        );
        (result >= 0).then_some(value)
    }

    #[test]
    fn the_title_bar_setting_reaches_the_window() {
        with_dialog(rename_kind, 460, 150, |dialog| unsafe {
            for dark in [true, false, true] {
                assert!(native::set_dark_caption(dialog.hwnd, dark) >= 0);
                assert_eq!(stored(dialog.hwnd), Some(dark as i32), "dark {dark}");
            }
            assert!(
                native::set_dark_caption(null_mut(), true) < 0,
                "a window that does not exist is refused"
            );
        });
    }

    #[test]
    fn applying_the_scheme_to_a_window_sets_its_title_bar() {
        with_dialog(rename_kind, 460, 150, |dialog| unsafe {
            native::apply_scheme(dialog.hwnd, true, || {});
            assert_eq!(
                stored(dialog.hwnd),
                Some(!native::high_contrast() as i32),
                "dark"
            );
            native::apply_scheme(dialog.hwnd, false, || {});
            assert_eq!(stored(dialog.hwnd), Some(0), "light");
        });
    }

    #[test]
    fn an_alert_takes_the_title_bar_of_the_scheme_of_its_window() {
        use super::{answer_alert, press_escape};
        use std::sync::atomic::{AtomicI32, Ordering};

        for dark in [true, false] {
            let seen = AtomicI32::new(-1);
            let alert_over_a_window = || unsafe {
                let owner = native::control(null_mut(), "STATIC", "", WS_POPUP, 0, 0);
                if dark {
                    SetPropW(owner, native::dark_prop(), 1usize as _);
                }
                let answer = native::run_alert(owner, "A message", "Title", MB_OK);
                DestroyWindow(owner);
                answer
            };
            answer_alert(alert_over_a_window, |alert, buttons| {
                seen.store(
                    unsafe { stored(alert as _) }.unwrap_or(-2),
                    Ordering::SeqCst,
                );
                press_escape(alert, buttons);
            });
            assert_eq!(seen.load(Ordering::SeqCst), dark as i32, "dark {dark}");
        }
    }

    #[test]
    fn an_open_alert_over_a_window_that_follows_windows_switches_when_windows_changes_its_app_mode()
    {
        use super::{answer_alert, press_escape, speed_kind, HiddenDialog};
        use crate::model::ColorMode;
        use windows_sys::Win32::Graphics::Gdi::{
            CreateCompatibleDC, DeleteDC, GetSysColorBrush, COLOR_WINDOW,
        };

        for modern in [false, true] {
            for (from, to) in [(Some(1), Some(0)), (Some(0), Some(1))] {
                let (from_dark, to_dark) = (from == Some(0), to == Some(0));
                let case = format!("modern {modern}, AppsUseLightTheme {from:?} to {to:?}");
                let alert_over_a_dialog = || unsafe {
                    native::set_modern(modern);
                    native::set_apps_use_light_theme(from);
                    native::refresh_apps_use_light_theme();
                    let owner = HiddenDialog::seeded(speed_kind(), 420, 90, |app| {
                        let mut settings = app.snapshot().settings.clone();
                        settings.set_color_mode(ColorMode::System);
                        app.update_settings_quiet(settings).unwrap();
                    });
                    native::set_apps_use_light_theme(to);
                    native::run_alert(owner.hwnd, "A message", "Title", MB_OK)
                };
                answer_alert(alert_over_a_dialog, |alert, buttons| unsafe {
                    let hwnd = alert as native::HWND;
                    assert_eq!(native::scheme_dark(hwnd), from_dark, "{case}: before");
                    let area = native::wide("ImmersiveColorSet");
                    SendMessageW(hwnd, WM_SETTINGCHANGE, 0, area.as_ptr() as isize);
                    assert_eq!(native::scheme_dark(hwnd), to_dark, "{case}: the scheme");
                    assert_eq!(stored(hwnd), Some(to_dark as i32), "{case}: the title bar");
                    if !modern {
                        let dc = CreateCompatibleDC(null_mut());
                        let brush = SendMessageW(hwnd, WM_CTLCOLORSTATIC, dc as usize, 0);
                        DeleteDC(dc);
                        let expected = if to_dark {
                            native::palette_brush(native::DARK_BACKGROUND)
                        } else {
                            GetSysColorBrush(COLOR_WINDOW)
                        };
                        assert_eq!(brush, expected as isize, "{case}: the surface");
                    }
                    press_escape(alert, buttons);
                });
            }
        }
    }
}

/// Check boxes in the dark scheme, painted by the themed button class. The test binary has no manifest, so every test activates the
/// visual styles that the executable's manifest asks for on its own thread.
mod dark_buttons {
    use super::super::{self as native, DARK_BACKGROUND, DARK_MUTED, DARK_TEXT};
    use super::{on_private_desktop, settings_kind, HiddenDialog};
    use crate::model::UiMode;
    use std::{
        mem::{size_of, zeroed},
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::{HWND, RECT, SIZE},
        Graphics::Gdi::*,
        UI::{
            Controls::*,
            Input::KeyboardAndMouse::{EnableWindow, GetFocus, IsWindowEnabled, SetFocus},
            WindowsAndMessaging::*,
        },
    };

    #[repr(C)]
    struct ActCtx {
        size: u32,
        flags: u32,
        source: *const u16,
        architecture: u16,
        language: u16,
        assembly_directory: *const u16,
        resource_name: *const u16,
        application_name: *const u16,
        module: isize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateActCtxW(context: *const ActCtx) -> isize;
        fn ActivateActCtx(context: isize, cookie: *mut usize) -> i32;
        fn DeactivateActCtx(flags: u32, cookie: usize) -> i32;
        fn ReleaseActCtx(context: isize);
    }

    /// The common controls version 6 of the executable's manifest, active on
    /// the current thread: buttons are themed and send NM_CUSTOMDRAW only
    /// under it.
    struct VisualStyles {
        context: isize,
        cookie: usize,
    }

    impl VisualStyles {
        fn activate() -> Self {
            use std::os::windows::ffi::OsStrExt;

            let manifest =
                include_str!("../../../assets/app.manifest").replace("@VERSION_QUAD@", "0.0.0.0");
            let path = std::env::temp_dir().join(format!(
                "ssdownload-visual-styles-{}.manifest",
                uuid::Uuid::new_v4()
            ));
            std::fs::write(&path, manifest).unwrap();
            let source: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            unsafe {
                let request = ActCtx {
                    size: size_of::<ActCtx>() as u32,
                    flags: 0,
                    source: source.as_ptr(),
                    architecture: 0,
                    language: 0,
                    assembly_directory: null(),
                    resource_name: null(),
                    application_name: null(),
                    module: 0,
                };
                let context = CreateActCtxW(&request);
                let _ = std::fs::remove_file(&path);
                assert_ne!(context, -1, "the manifest is accepted");
                let mut cookie = 0usize;
                assert_ne!(
                    ActivateActCtx(context, &mut cookie),
                    0,
                    "the context activates"
                );
                Self { context, cookie }
            }
        }
    }

    impl Drop for VisualStyles {
        fn drop(&mut self) {
            unsafe {
                DeactivateActCtx(0, self.cookie);
                ReleaseActCtx(self.context);
            }
        }
    }

    /// A dialog on a private desktop with the visual styles on its thread
    /// while it is built, drawn and dropped, in the dark scheme or the light
    /// one.
    fn with_styled_dialog<T: Send>(
        dark: bool,
        make: impl FnOnce() -> native::DialogKind + Send,
        width: i32,
        height: i32,
        body: impl FnOnce(&HiddenDialog) -> T + Send,
    ) -> T {
        on_private_desktop(|| {
            let _styles = VisualStyles::activate();
            let dialog = HiddenDialog::seeded(make(), width, height, |app| {
                let mut settings = app.snapshot().settings.clone();
                settings.set_color_mode(if dark {
                    crate::model::ColorMode::Dark
                } else {
                    crate::model::ColorMode::Light
                });
                app.update_settings_quiet(settings).unwrap();
            });
            body(&dialog)
        })
    }

    fn settings_advanced() -> native::DialogKind {
        settings_kind(UiMode::Advanced)
    }

    fn settings_simple() -> native::DialogKind {
        settings_kind(UiMode::Simple)
    }

    /// A picker whose analysis has loaded: the preparing state hides the
    /// form and its check boxes until then.
    fn media_loaded() -> native::DialogKind {
        match super::media_kind() {
            native::DialogKind::Media(mut f) => {
                f.populated = true;
                native::DialogKind::Media(f)
            }
            other => other,
        }
    }

    fn settings_height(simple: bool) -> i32 {
        native::settings_logical_height(native::modern(), simple) + native::SETTINGS_FRAME
    }

    /// A memory device context over a 32-bit bitmap whose pixels are read
    /// back as 0x00RRGGBB.
    struct Canvas {
        dc: HDC,
        bitmap: HBITMAP,
        previous: HGDIOBJ,
        bits: *const u32,
        width: i32,
        height: i32,
    }

    impl Canvas {
        unsafe fn new(width: i32, height: i32, fill: u32) -> Self {
            let mut info: BITMAPINFO = zeroed();
            info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = width;
            info.bmiHeader.biHeight = -height;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            info.bmiHeader.biCompression = BI_RGB;
            let mut bits = null_mut();
            let bitmap =
                CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            assert!(!bitmap.is_null(), "the bitmap is created");
            let dc = CreateCompatibleDC(null_mut());
            let previous = SelectObject(dc, bitmap as HGDIOBJ);
            std::slice::from_raw_parts_mut(bits as *mut u32, (width * height) as usize).fill(fill);
            Self {
                dc,
                bitmap,
                previous,
                bits: bits as *const u32,
                width,
                height,
            }
        }

        unsafe fn face(&self) -> Face {
            GdiFlush();
            Face {
                pixels: std::slice::from_raw_parts(self.bits, (self.width * self.height) as usize)
                    .to_vec(),
                width: self.width,
                height: self.height,
            }
        }
    }

    impl Drop for Canvas {
        fn drop(&mut self) {
            unsafe {
                SelectObject(self.dc, self.previous);
                DeleteObject(self.bitmap as HGDIOBJ);
                DeleteDC(self.dc);
            }
        }
    }

    /// What a control painted into its client area. The top left pixel is
    /// the background.
    #[derive(PartialEq)]
    struct Face {
        pixels: Vec<u32>,
        width: i32,
        height: i32,
    }

    impl Face {
        fn pixel(&self, x: i32, y: i32) -> u32 {
            self.pixels[(y * self.width + x) as usize]
        }

        /// The columns `from..to` as one list of pixels.
        fn columns(&self, from: i32, to: i32) -> Vec<u32> {
            (0..self.height)
                .flat_map(|y| (from..to.min(self.width)).map(move |x| (x, y)))
                .map(|(x, y)| self.pixel(x, y))
                .collect()
        }

        /// The box around the pixels in columns `from..to` that differ from
        /// the background: left, top, right, bottom.
        fn ink(&self, from: i32, to: i32) -> Option<[i32; 4]> {
            let background = self.pixel(0, 0);
            let mut found: Option<[i32; 4]> = None;
            for y in 0..self.height {
                for x in from.max(0)..to.min(self.width) {
                    if self.pixel(x, y) != background {
                        let [left, top, right, bottom] = found.unwrap_or([x, y, x, y]);
                        found = Some([left.min(x), top.min(y), right.max(x), bottom.max(y)]);
                    }
                }
            }
            found
        }

        /// The highest value of each colour channel in columns `from..to`.
        fn brightest(&self, from: i32, to: i32) -> [u32; 3] {
            let mut top = [0; 3];
            for pixel in self.columns(from, to) {
                for (channel, value) in top.iter_mut().enumerate() {
                    *value = (*value).max((pixel >> (16 - 8 * channel)) & 255);
                }
            }
            top
        }

        /// The lowest value of each colour channel in columns `from..to`.
        fn darkest(&self, from: i32, to: i32) -> [u32; 3] {
            let mut bottom = [255; 3];
            for pixel in self.columns(from, to) {
                for (channel, value) in bottom.iter_mut().enumerate() {
                    *value = (*value).min((pixel >> (16 - 8 * channel)) & 255);
                }
            }
            bottom
        }
    }

    /// A COLORREF as red, green and blue.
    fn channels(colour: u32) -> [u32; 3] {
        [colour & 255, (colour >> 8) & 255, (colour >> 16) & 255]
    }

    /// A button's client area as it paints into a device context whose
    /// layout is `layout`.
    unsafe fn paint(button: HWND, layout: u32) -> Face {
        let mut client: RECT = zeroed();
        GetClientRect(button, &mut client);
        let canvas = Canvas::new(client.right, client.bottom, 0x00ff_00ff);
        SetLayout(canvas.dc, layout);
        SendMessageW(
            button,
            WM_PRINTCLIENT,
            canvas.dc as usize,
            PRF_CLIENT as isize,
        );
        canvas.face()
    }

    /// The size the theme gives the box of a check box in `state`.
    unsafe fn box_size(button: HWND, state: i32) -> SIZE {
        let theme = OpenThemeData(button, native::wide("Button").as_ptr());
        assert_ne!(theme, 0, "the button has a theme");
        let dc = GetDC(null_mut());
        let mut size: SIZE = zeroed();
        GetThemePartSize(theme, dc, BP_CHECKBOX, state, null(), TS_DRAW, &mut size);
        ReleaseDC(null_mut(), dc);
        CloseThemeData(theme);
        size
    }

    /// The box of a check box in `state` the way uxtheme draws it on the
    /// dark surface, centred on the control's height.
    unsafe fn themed_box(button: HWND, state: i32) -> Face {
        let mut client: RECT = zeroed();
        GetClientRect(button, &mut client);
        let canvas = Canvas::new(client.right, client.bottom, DARK_BACKGROUND);
        let size = box_size(button, state);
        let top = (client.bottom - size.cy) / 2;
        let area = RECT {
            left: 0,
            top,
            right: size.cx,
            bottom: top + size.cy,
        };
        let theme = OpenThemeData(button, native::wide("Button").as_ptr());
        DrawThemeBackground(theme, canvas.dc, BP_CHECKBOX, state, &area, null());
        CloseThemeData(theme);
        canvas.face()
    }

    /// The visible check boxes the dialog's own code created.
    unsafe fn check_boxes(dialog: HWND) -> Vec<HWND> {
        let mut found = Vec::new();
        let mut child = GetWindow(dialog, GW_CHILD);
        while !child.is_null() {
            let style = GetWindowLongPtrW(child, GWL_STYLE) as u32;
            if style & WS_VISIBLE != 0
                && native::window_class(child).eq_ignore_ascii_case("Button")
                && style & BS_TYPEMASK as u32 == BS_AUTOCHECKBOX as u32
                && style & BS_PUSHLIKE as u32 == 0
            {
                found.push(child);
            }
            child = GetWindow(child, GW_HWNDNEXT);
        }
        found
    }

    /// A button of its own on the dialog, themed like the dialog's controls.
    unsafe fn add_button(
        dialog: &HiddenDialog,
        label: &str,
        style: i32,
        ex_style: u32,
        dark: bool,
    ) -> HWND {
        let dlg = &*dialog.raw;
        let button = native::control(
            dialog.hwnd,
            "BUTTON",
            label,
            WS_CHILD | WS_VISIBLE | style as u32,
            ex_style,
            9000,
        );
        native::apply_font(button, dlg.font);
        MoveWindow(
            button,
            0,
            0,
            native::scale(220, dlg.dpi),
            native::scale(22, dlg.dpi),
            0,
        );
        native::apply_scheme(dialog.hwnd, dark, || {});
        native::theme_child(button, dark as isize);
        button
    }

    /// The answer a dialog gives to a button's NM_CUSTOMDRAW.
    unsafe fn custom_draw_answer(dialog: HWND, button: HWND) -> isize {
        let mut client: RECT = zeroed();
        GetClientRect(button, &mut client);
        let canvas = Canvas::new(client.right, client.bottom, 0);
        let mut draw: NMCUSTOMDRAW = zeroed();
        draw.hdr.hwndFrom = button;
        draw.hdr.idFrom = GetDlgCtrlID(button) as usize;
        draw.hdr.code = NM_CUSTOMDRAW;
        draw.dwDrawStage = CDDS_PREPAINT;
        draw.hdc = canvas.dc;
        draw.rc = client;
        SendMessageW(
            dialog,
            WM_NOTIFY,
            draw.hdr.idFrom,
            &draw as *const NMCUSTOMDRAW as isize,
        )
    }

    /// Shows or hides the keyboard cues of the dialog: the focus rectangle and
    /// the underline of the access letters.
    unsafe fn keyboard_cues(dialog: HWND, shown: bool) {
        let flags = (UISF_HIDEFOCUS | UISF_HIDEACCEL) as usize;
        let action = (if shown { UIS_CLEAR } else { UIS_SET }) as usize;
        SendMessageW(dialog, WM_UPDATEUISTATE, action | (flags << 16), 0);
    }

    /// A dialog that has check boxes: how it is made, its size in logical
    /// pixels and how many tabs it has.
    struct Case {
        name: &'static str,
        make: fn() -> native::DialogKind,
        width: i32,
        height: i32,
        tabs: usize,
    }

    fn dialogs_with_check_boxes() -> [Case; 9] {
        let case = |name, make, width, height, tabs| Case {
            name,
            make,
            width,
            height,
            tabs,
        };
        [
            case(
                "settings",
                settings_advanced,
                560,
                settings_height(false),
                4,
            ),
            case(
                "simple settings",
                settings_simple,
                560,
                settings_height(true),
                1,
            ),
            case("queues", super::queues_kind, 700, 470, 1),
            case("folder rules", super::rules_kind, 700, 470, 1),
            case("file sync", super::sync_kind, 700, 470, 1),
            case("page links", super::page_links_kind, 700, 470, 1),
            case("saved logins", super::logins_kind, 700, 470, 1),
            case("media picker", media_loaded, 640, 420, 1),
            case("job view", super::progress_kind, 700, 470, 1),
        ]
    }

    #[test]
    fn dark_check_box_labels_are_drawn_in_the_scheme_colours_in_every_dialog() {
        let mut wrong = Vec::new();
        for Case {
            name,
            make,
            width,
            height,
            tabs,
        } in dialogs_with_check_boxes()
        {
            let (seen, problems) = with_styled_dialog(true, make, width, height, |dialog| unsafe {
                let mut seen = 0;
                let mut problems = Vec::new();
                for tab in 0..tabs {
                    dialog.show_tab(tab);
                    for (index, button) in check_boxes(dialog.hwnd).into_iter().enumerate() {
                        // Checked and unchecked, enabled and disabled.
                        SendMessageW(button, BM_SETCHECK, index % 2, 0);
                        if index % 3 == 2 {
                            EnableWindow(button, 0);
                        }
                        let wanted = if IsWindowEnabled(button) != 0 {
                            DARK_TEXT
                        } else {
                            DARK_MUTED
                        };
                        let face = paint(button, 0);
                        let from = box_size(button, CBS_UNCHECKEDNORMAL).cx + 1;
                        let got = face.brightest(from, face.width);
                        seen += 1;
                        if got != channels(wanted) {
                            problems.push(format!(
                                "tab {tab}, control {}: the brightest label pixel is {got:02x?}, not {:02x?}",
                                GetDlgCtrlID(button),
                                channels(wanted)
                            ));
                        }
                    }
                }
                (seen, problems)
            });
            assert!(seen > 0, "{name} has check boxes to look at");
            wrong.extend(
                problems
                    .into_iter()
                    .map(|problem| format!("{name}: {problem}")),
            );
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn a_disabled_push_button_is_dimmed_clearly_in_the_dark_scheme_and_left_alone_in_the_light_one()
    {
        for dark in [true, false] {
            with_styled_dialog(
                dark,
                settings_advanced,
                560,
                settings_height(false),
                |dialog| unsafe {
                    let button = add_button(dialog, "Browse", BS_PUSHBUTTON, 0, dark);
                    let skip = CDRF_SKIPDEFAULT as isize;
                    let default = CDRF_DODEFAULT as isize;
                    assert_eq!(
                        custom_draw_answer(dialog.hwnd, button),
                        default,
                        "dark {dark}: an enabled push button is the theme's"
                    );
                    let enabled = paint(button, 0);
                    EnableWindow(button, 0);
                    assert_eq!(
                        custom_draw_answer(dialog.hwnd, button),
                        if dark { skip } else { default },
                        "dark {dark}: a disabled push button"
                    );
                    if !dark {
                        return;
                    }
                    let disabled = paint(button, 0);
                    // The label, away from the border and the corners.
                    let label = |face: &Face| {
                        let mut top = [0; 3];
                        for y in 4..face.height - 4 {
                            for x in 8..face.width - 8 {
                                for (channel, value) in top.iter_mut().enumerate() {
                                    *value = (*value)
                                        .max((face.pixel(x, y) >> (16 - 8 * channel)) & 255);
                                }
                            }
                        }
                        top
                    };
                    assert_eq!(label(&disabled), channels(DARK_MUTED), "the disabled label");
                    let (enabled, disabled) = (label(&enabled), label(&disabled));
                    for channel in 0..3 {
                        assert!(
                            enabled[channel] >= disabled[channel] + 0x30,
                            "the enabled label {enabled:02x?} is clearly brighter than the disabled one {disabled:02x?}"
                        );
                    }
                },
            );
        }
    }

    #[test]
    fn a_disabled_push_button_with_an_icon_a_bitmap_or_wrapped_text_is_left_to_the_theme() {
        with_styled_dialog(
            true,
            settings_advanced,
            560,
            settings_height(false),
            |dialog| unsafe {
                for (what, style) in [
                    ("an icon", BS_PUSHBUTTON | BS_ICON),
                    ("a bitmap", BS_PUSHBUTTON | BS_BITMAP),
                    ("wrapped text", BS_PUSHBUTTON | BS_MULTILINE),
                    (
                        "a default button with wrapped text",
                        BS_DEFPUSHBUTTON | BS_MULTILINE,
                    ),
                ] {
                    let button = add_button(dialog, what, style, 0, true);
                    assert_eq!(
                        GetWindowLongPtrW(button, GWL_STYLE) as u32 & style as u32,
                        style as u32,
                        "{what} has its style"
                    );
                    EnableWindow(button, 0);
                    assert_eq!(
                        custom_draw_answer(dialog.hwnd, button),
                        CDRF_DODEFAULT as isize,
                        "a disabled push button with {what}"
                    );
                    DestroyWindow(button);
                }
            },
        );
    }

    #[test]
    fn only_the_dark_scheme_takes_over_the_drawing_of_check_boxes() {
        for dark in [false, true] {
            with_styled_dialog(
                dark,
                settings_advanced,
                560,
                settings_height(false),
                |dialog| unsafe {
                    dialog.show_tab(0);
                    let boxes = check_boxes(dialog.hwnd);
                    assert!(!boxes.is_empty());
                    let own = (if dark {
                        CDRF_SKIPDEFAULT
                    } else {
                        CDRF_DODEFAULT
                    }) as isize;
                    assert_eq!(
                        custom_draw_answer(dialog.hwnd, boxes[0]),
                        own,
                        "dark {dark}: a check box"
                    );
                    if !dark {
                        // The theme keeps drawing the light labels.
                        let face = paint(boxes[0], 0);
                        let from = box_size(boxes[0], CBS_UNCHECKEDNORMAL).cx + 1;
                        assert_eq!(
                            face.darkest(from, face.width),
                            channels(GetSysColor(COLOR_WINDOWTEXT)),
                            "the light label"
                        );
                    }
                },
            );
        }
    }

    #[test]
    fn buttons_other_than_check_boxes_are_left_to_the_default_drawing() {
        for dark in [false, true] {
            with_styled_dialog(
                dark,
                settings_advanced,
                560,
                settings_height(false),
                |dialog| unsafe {
                    // The cards of the wizard are push-like check boxes that paint
                    // themselves.
                    for (what, style, ex_style) in [
                        ("a push button", BS_PUSHBUTTON, 0),
                        ("a default push button", BS_DEFPUSHBUTTON, 0),
                        ("a push-like check box", BS_AUTOCHECKBOX | BS_PUSHLIKE, 0),
                        ("a radio button", BS_AUTORADIOBUTTON, 0),
                        ("a three-state check box", BS_AUTO3STATE, 0),
                        ("a group box", BS_GROUPBOX, 0),
                        // The label of a check box that is placed another way.
                        (
                            "a check box with its text on the left",
                            BS_AUTOCHECKBOX | BS_LEFTTEXT,
                            0,
                        ),
                        ("a right-aligned check box", BS_AUTOCHECKBOX | BS_RIGHT, 0),
                        ("a centred check box", BS_AUTOCHECKBOX | BS_CENTER, 0),
                        (
                            "a check box with its text at the top",
                            BS_AUTOCHECKBOX | BS_TOP,
                            0,
                        ),
                        (
                            "a check box with its text at the bottom",
                            BS_AUTOCHECKBOX | BS_BOTTOM,
                            0,
                        ),
                        ("a check box with an icon", BS_AUTOCHECKBOX | BS_ICON, 0),
                        ("a check box with a bitmap", BS_AUTOCHECKBOX | BS_BITMAP, 0),
                        (
                            "a check box with a right-aligned window",
                            BS_AUTOCHECKBOX,
                            WS_EX_RIGHT,
                        ),
                        (
                            "a check box that reads right to left",
                            BS_AUTOCHECKBOX,
                            WS_EX_RTLREADING,
                        ),
                    ] {
                        let button = add_button(dialog, what, style, ex_style, dark);
                        // The system can drop an extended style at creation, so
                        // it is set again, and every case must carry its bits.
                        SetWindowLongPtrW(
                            button,
                            GWL_EXSTYLE,
                            GetWindowLongPtrW(button, GWL_EXSTYLE) | ex_style as isize,
                        );
                        assert_eq!(
                            GetWindowLongPtrW(button, GWL_STYLE) as u32 & style as u32,
                            style as u32,
                            "dark {dark}: {what} has its style"
                        );
                        assert_eq!(
                            GetWindowLongPtrW(button, GWL_EXSTYLE) as u32 & ex_style,
                            ex_style,
                            "dark {dark}: {what} has its extended style"
                        );
                        assert_eq!(
                            custom_draw_answer(dialog.hwnd, button),
                            CDRF_DODEFAULT as isize,
                            "dark {dark}: {what}"
                        );
                        DestroyWindow(button);
                    }
                },
            );
        }
    }

    #[test]
    fn dark_check_boxes_keep_the_position_the_theme_gives_them() {
        // Box and label of every check box of the settings, by tab and id: the
        // light scheme is drawn by the theme alone.
        let layout = |dark: bool| {
            with_styled_dialog(
                dark,
                settings_advanced,
                560,
                settings_height(false),
                |dialog| unsafe {
                    let mut found = Vec::new();
                    for tab in 0..4 {
                        dialog.show_tab(tab);
                        for button in check_boxes(dialog.hwnd) {
                            SendMessageW(button, BM_SETCHECK, 0, 0);
                            let face = paint(button, 0);
                            let edge = box_size(button, CBS_UNCHECKEDNORMAL).cx + 1;
                            found.push((
                                (tab, GetDlgCtrlID(button)),
                                face.ink(0, edge),
                                face.ink(edge, face.width),
                            ));
                        }
                    }
                    found
                },
            )
        };
        let (light, dark) = (layout(false), layout(true));
        assert!(light.len() > 15, "the settings have their check boxes");
        assert_eq!(light.len(), dark.len());
        for (themed, mine) in light.iter().zip(&dark) {
            assert_eq!(themed.0, mine.0);
            assert_eq!(themed.1, mine.1, "tab and control {:?}: the box", themed.0);
            let (a, b) = (themed.2.unwrap(), mine.2.unwrap());
            // The last column of a label can hold a faint edge pixel of one
            // scheme only: the same glyph blends differently with another
            // text colour.
            assert!(
                a[0] == b[0] && a[1] == b[1] && a[3] == b[3] && (a[2] - b[2]).abs() <= 1,
                "tab and control {:?}: the label lies at {a:?} in the theme and {b:?} in the scheme",
                themed.0
            );
        }
    }

    /// A state of a check box and the part state uxtheme has for it.
    struct Look {
        what: &'static str,
        check: u32,
        disabled: bool,
        pressed: bool,
        hot: bool,
        state: i32,
    }

    fn looks() -> [Look; 8] {
        let look = |what, check, disabled, pressed, hot, state| Look {
            what,
            check,
            disabled,
            pressed,
            hot,
            state,
        };
        [
            look(
                "unchecked",
                BST_UNCHECKED,
                false,
                false,
                false,
                CBS_UNCHECKEDNORMAL,
            ),
            look(
                "unchecked, hot",
                BST_UNCHECKED,
                false,
                false,
                true,
                CBS_UNCHECKEDHOT,
            ),
            look(
                "unchecked, pressed",
                BST_UNCHECKED,
                false,
                true,
                false,
                CBS_UNCHECKEDPRESSED,
            ),
            look(
                "unchecked, disabled",
                BST_UNCHECKED,
                true,
                false,
                false,
                CBS_UNCHECKEDDISABLED,
            ),
            look(
                "checked",
                BST_CHECKED,
                false,
                false,
                false,
                CBS_CHECKEDNORMAL,
            ),
            look(
                "checked, hot",
                BST_CHECKED,
                false,
                false,
                true,
                CBS_CHECKEDHOT,
            ),
            look(
                "checked, pressed",
                BST_CHECKED,
                false,
                true,
                false,
                CBS_CHECKEDPRESSED,
            ),
            look(
                "checked, disabled",
                BST_CHECKED,
                true,
                false,
                false,
                CBS_CHECKEDDISABLED,
            ),
        ]
    }

    #[test]
    fn dark_check_boxes_draw_the_box_of_their_state_and_a_scheme_label() {
        with_styled_dialog(
            true,
            settings_advanced,
            560,
            settings_height(false),
            |dialog| unsafe {
                let mut drawn: Vec<(&str, Vec<u32>)> = Vec::new();
                for look in looks() {
                    let button = add_button(dialog, "A label to read", BS_AUTOCHECKBOX, 0, true);
                    SendMessageW(button, BM_SETCHECK, look.check as usize, 0);
                    EnableWindow(button, !look.disabled as i32);
                    if look.pressed {
                        SendMessageW(button, BM_SETSTATE, 1, 0);
                    }
                    if look.hot {
                        SendMessageW(button, WM_MOUSEMOVE, 0, 5 | (5 << 16));
                    }
                    let face = paint(button, 0);
                    let size = box_size(button, look.state);
                    let wanted = themed_box(button, look.state);
                    assert!(
                        face.columns(0, size.cx) == wanted.columns(0, size.cx),
                        "{}: the box is not the one uxtheme draws for the state",
                        look.what
                    );
                    let colour = if look.disabled { DARK_MUTED } else { DARK_TEXT };
                    assert_eq!(
                        face.brightest(size.cx + 1, face.width),
                        channels(colour),
                        "{}: the label",
                        look.what
                    );
                    drawn.push((look.what, wanted.columns(0, size.cx)));
                    DestroyWindow(button);
                }
                // The comparison above means something only if uxtheme draws the
                // states differently.
                for (index, (what, pixels)) in drawn.iter().enumerate() {
                    for (other, other_pixels) in &drawn[index + 1..] {
                        assert!(
                            pixels != other_pixels,
                            "uxtheme draws \"{what}\" and \"{other}\" alike"
                        );
                    }
                }
            },
        );
    }

    /// The box around the label of an "&Open it" check box with the keyboard
    /// cues shown, without the focus and with it, in the dark scheme or in the
    /// light one that the theme draws alone.
    fn label_and_focus_ink(dark: bool) -> ([i32; 4], [i32; 4]) {
        with_styled_dialog(
            dark,
            settings_advanced,
            560,
            settings_height(false),
            |dialog| unsafe {
                let button = add_button(dialog, "&Open it", BS_AUTOCHECKBOX, 0, dark);
                let edge = box_size(button, CBS_UNCHECKEDNORMAL).cx + 1;
                SetFocus(null_mut());
                keyboard_cues(dialog.hwnd, true);
                let label = paint(button, 0);
                SetFocus(button);
                let focused = paint(button, 0);
                (
                    label.ink(edge, label.width).unwrap(),
                    focused.ink(edge, focused.width).unwrap(),
                )
            },
        )
    }

    #[test]
    fn dark_check_boxes_show_the_focus_rectangle_and_the_underline_only_with_keyboard_cues() {
        with_styled_dialog(
            true,
            settings_advanced,
            560,
            settings_height(false),
            |dialog| unsafe {
                let button = add_button(dialog, "&Open it", BS_AUTOCHECKBOX, 0, true);
                SetFocus(null_mut());
                keyboard_cues(dialog.hwnd, true);
                let underlined = paint(button, 0);
                keyboard_cues(dialog.hwnd, false);
                let plain = paint(button, 0);
                let rows: std::collections::BTreeSet<i32> = (0..plain.height)
                    .filter(|y| {
                        (0..plain.width).any(|x| plain.pixel(x, *y) != underlined.pixel(x, *y))
                    })
                    .collect();
                assert!(
                    !rows.is_empty() && rows.len() <= 2,
                    "only the access letter's underline appears with the cues: rows {rows:?}"
                );

                SetFocus(button);
                assert_eq!(GetFocus(), button, "the button has the focus");
                let focused_without_cues = paint(button, 0);
                assert!(
                    focused_without_cues == plain,
                    "the focus alone draws nothing while the cues are hidden"
                );
                keyboard_cues(dialog.hwnd, true);
                let focused = paint(button, 0);
                let edge = box_size(button, CBS_UNCHECKEDNORMAL).cx + 1;
                let outline = focused.ink(edge, focused.width).unwrap();
                let text = underlined.ink(edge, underlined.width).unwrap();
                assert!(
                    outline[0] < text[0]
                        && outline[1] < text[1]
                        && outline[2] > text[2]
                        && outline[3] > text[3],
                    "the focus rectangle {outline:?} surrounds the label {text:?}"
                );
                // Where the theme puts it for the same button: close around the
                // label, not stretched to the edge of the control.
                let (light_text, light_outline) = label_and_focus_ink(false);
                assert!(
                    light_outline[0] < light_text[0]
                        && light_outline[1] < light_text[1]
                        && light_outline[2] > light_text[2]
                        && light_outline[3] > light_text[3],
                    "the theme draws a focus rectangle {light_outline:?} around the label {light_text:?}"
                );
                assert_eq!(
                    outline, light_outline,
                    "the focus rectangle lies where the theme draws it"
                );
            },
        );
    }

    #[test]
    fn a_mirrored_dark_check_box_keeps_the_box_on_the_right_and_the_label_in_the_scheme_colour() {
        with_styled_dialog(
            true,
            settings_advanced,
            560,
            settings_height(false),
            |dialog| unsafe {
                let button = add_button(
                    dialog,
                    "A label to read",
                    BS_AUTOCHECKBOX,
                    WS_EX_LAYOUTRTL,
                    true,
                );
                let face = paint(button, LAYOUT_RTL);
                let size = box_size(button, CBS_UNCHECKEDNORMAL);
                let label_end = face.width - size.cx - 1;
                let glyph = face.ink(label_end, face.width).expect("the box is drawn");
                assert_eq!(glyph[2], face.width - 1, "the box touches the right edge");
                let label = face.ink(0, label_end).expect("the label is drawn");
                assert!(label[0] > 0, "the label ends at the box: {label:?}");
                assert_eq!(face.brightest(0, label_end), channels(DARK_TEXT));
            },
        );
    }
}

/// The text of every push button and label fits the space the layout gives
/// it, in every dialog, every alert, every interface language and both
/// schemes, and fitting it keeps the rows aligned.
mod text_fit {
    use super::{
        add_kind, answer_alert, crawler_kind, events_kind, job_log_kind, logins_kind, media_kind,
        on_private_desktop, page_links_kind, press_escape, progress_kind, queues_kind, rename_kind,
        rules_kind, settings_kind, show_tools_install, speed_kind, sync_kind, tools_install_failed,
        tools_install_running, tools_kind, with_common_controls_6, wizard_kind, wizard_tools_kind,
        HiddenDialog,
    };
    use crate::gui::native;
    use crate::model::UiMode;
    use std::{collections::HashMap, mem::zeroed, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::{POINT, RECT, SIZE},
        Graphics::Gdi::{
            ClientToScreen, DeleteObject, DrawTextW, GetDC, GetWindowRgnBox, IntersectRect,
            ReleaseDC, SelectObject, DT_CALCRECT, DT_EDITCONTROL, DT_NOPREFIX, DT_SINGLELINE,
            DT_WORDBREAK, NULLREGION, RGN_ERROR,
        },
        UI::{
            Controls::BCM_GETIDEALSIZE,
            WindowsAndMessaging::{
                CallWindowProcW, GetClientRect, GetDlgCtrlID, GetWindow, GetWindowLongPtrW,
                GetWindowRect, SendMessageW, SetWindowLongPtrW, ShowWindow, BS_AUTOCHECKBOX,
                BS_AUTORADIOBUTTON, BS_CHECKBOX, BS_MULTILINE, BS_PUSHLIKE, BS_RADIOBUTTON,
                BS_TYPEMASK, GWLP_WNDPROC, GWL_EXSTYLE, GWL_STYLE, GW_CHILD, GW_HWNDNEXT, SW_SHOW,
                WM_GETFONT, WS_EX_LAYOUTRTL, WS_VISIBLE,
            },
        },
    };

    /// The static control types that draw text: left, centred and right aligned.
    const SS_TEXT: u32 = 0x1f;

    /// A dialog and the state it is shown in.
    struct Case {
        name: &'static str,
        make: fn() -> native::DialogKind,
        width: i32,
        height: i32,
        prepare: fn(&HiddenDialog),
    }

    fn nothing(_: &HiddenDialog) {}

    /// Whether the dialog can be made shorter than its content and then scrolls
    /// like the others: the job view's window is never shorter than its content,
    /// the picker that prepares its analysis has less than a window of it, and
    /// Modern's settings scroll their page under a pinned command bar.
    fn can_be_short(case: &Case) -> bool {
        !(case.name.starts_with("job view")
            || matches!(case.name, "media picker" | "media picker, failed analysis")
            || native::modern() && case.name.starts_with("settings"))
    }

    fn add_advanced() -> native::DialogKind {
        match add_kind() {
            native::DialogKind::Add(mut f) => {
                f.advanced = true;
                native::DialogKind::Add(f)
            }
            other => other,
        }
    }

    /// The picker once its analysis has loaded and its advanced rows are open:
    /// until then it shows what it is preparing in place of its rows.
    fn loaded_and_advanced(dialog: &HiddenDialog) {
        unsafe {
            if let native::DialogKind::Media(f) = &mut (*dialog.raw).kind {
                native::show_media_form(f);
                f.populated = true;
                f.advanced = true;
            }
            native::layout_dialog(&*dialog.raw);
        }
    }

    fn failed_analysis(dialog: &HiddenDialog) {
        unsafe {
            if let native::DialogKind::Media(f) = &mut (*dialog.raw).kind {
                f.report_shown = true;
            }
            native::layout_dialog(&*dialog.raw);
        }
    }

    /// The picker with a quality selected that is saved as MKV because MP4 cannot hold it.
    fn mkv_for_mp4(dialog: &HiddenDialog) {
        use windows_sys::Win32::UI::WindowsAndMessaging::WM_COMMAND;
        loaded_and_advanced(dialog);
        unsafe {
            if let native::DialogKind::Media(f) = &mut (*dialog.raw).kind {
                let analysis = crate::media::mixed_codec_analysis();
                native::populate_media(dialog.hwnd, f, &analysis, "");
                native::combo_select(f.format, 1);
            }
            SendMessageW(dialog.hwnd, WM_COMMAND, native::M_FORMAT as usize, 0);
        }
    }

    /// The job view with `action` on its first button and the report button shown.
    fn job_view_with(dialog: &HiddenDialog, action: &'static str) {
        unsafe {
            if let native::DialogKind::Progress(f) = dialog.kind() {
                native::set_text(f.action, action);
                ShowWindow(f.report, SW_SHOW);
            }
            native::layout_dialog(&*dialog.raw);
        }
    }

    /// Every dialog kind with the size it opens at in the theme of this
    /// thread, and the states that show other buttons and labels.
    fn cases() -> Vec<Case> {
        let modern = native::modern();
        let basic = native::settings_logical_height(modern, true) + native::SETTINGS_FRAME;
        let advanced = native::settings_logical_height(modern, false) + native::SETTINGS_FRAME;
        let settings_width = native::settings_width();
        let (speed_width, speed) = if modern {
            (
                480,
                native::one_field_height(1) + native::SETTINGS_FRAME + 3,
            )
        } else {
            (
                420,
                native::SPEED_LOGICAL_HEIGHT + native::SETTINGS_FRAME + 1,
            )
        };
        let (rename_width, rename) = if modern {
            (
                520,
                native::one_field_height(1) + native::SETTINGS_FRAME + 3,
            )
        } else {
            (
                460,
                native::RENAME_LOGICAL_HEIGHT + native::SETTINGS_FRAME + 1,
            )
        };
        let wizard = native::wizard_content_height(1, 0, modern) + native::SETTINGS_FRAME + 3;
        let (form_width, form_height) =
            native::form_window(native::FORM_WIDTH, native::FORM_HEIGHT);
        let (queues_width, queues_height) =
            native::form_window(native::QUEUES_WIDTH, native::QUEUES_HEIGHT);
        let media_width = if modern { native::MEDIA_WIDTH } else { 640 };
        let media = native::media_window_height(native::MEDIA_HEIGHT, 420);
        let media_open = native::media_window_height(native::ADD_ADVANCED_HEIGHT, 730);
        let progress = native::media_window_height(native::PROGRESS_HEIGHT, 420);
        let case = |name, make: fn() -> native::DialogKind, width, height, prepare| Case {
            name,
            make,
            width,
            height,
            prepare,
        };
        vec![
            case(
                "wizard, basic",
                || wizard_kind(true),
                native::WIZARD_WIDTH,
                wizard,
                nothing,
            ),
            case(
                "wizard, advanced",
                || wizard_kind(false),
                native::WIZARD_WIDTH,
                wizard,
                nothing,
            ),
            case(
                "wizard, media tools failed",
                wizard_tools_kind,
                native::WIZARD_WIDTH,
                native::wizard_tools_window_height(modern),
                tools_install_failed,
            ),
            case(
                "new download",
                add_kind,
                620,
                native::add_window_height(false),
                nothing,
            ),
            case(
                "new download, advanced",
                add_advanced,
                620,
                native::add_window_height(true),
                nothing,
            ),
            case(
                "settings, basic",
                || settings_kind(UiMode::Simple),
                settings_width,
                basic,
                nothing,
            ),
            case(
                "settings, general",
                || settings_kind(UiMode::Advanced),
                settings_width,
                advanced,
                nothing,
            ),
            case(
                "settings, advanced tab",
                || settings_kind(UiMode::Advanced),
                settings_width,
                advanced,
                |d| d.show_tab(1),
            ),
            case(
                "settings, network tab",
                || settings_kind(UiMode::Advanced),
                settings_width,
                advanced,
                |d| d.show_tab(2),
            ),
            case(
                "settings, behaviour tab",
                || settings_kind(UiMode::Advanced),
                settings_width,
                advanced,
                |d| d.show_tab(3),
            ),
            case("speed limit", speed_kind, speed_width, speed, nothing),
            case("rename", rename_kind, rename_width, rename, nothing),
            case("site logins", logins_kind, form_width, form_height, nothing),
            case("media picker", media_kind, media_width, media, nothing),
            case(
                "media picker, advanced",
                media_kind,
                media_width,
                media_open,
                loaded_and_advanced,
            ),
            case(
                "media picker, saved as MKV",
                media_kind,
                media_width,
                media_open,
                mkv_for_mp4,
            ),
            case(
                "media picker, failed analysis",
                media_kind,
                media_width,
                media,
                failed_analysis,
            ),
            case("queues", queues_kind, queues_width, queues_height, nothing),
            case("folder rules", rules_kind, form_width, form_height, nothing),
            case(
                "site crawler",
                crawler_kind,
                form_width,
                form_height,
                nothing,
            ),
            case(
                "page links",
                page_links_kind,
                form_width,
                form_height,
                nothing,
            ),
            case("file sync", sync_kind, form_width, form_height, nothing),
            case("event log", events_kind, form_width, form_height, nothing),
            case("job log", job_log_kind, form_width, form_height, nothing),
            case("media tools", tools_kind, form_width, form_height, nothing),
            case("job view", progress_kind, media_width, progress, |d| {
                job_view_with(d, crate::i18n::ui("Duraklat", "Pause"))
            }),
            case(
                "job view, resumable",
                progress_kind,
                media_width,
                progress,
                |d| job_view_with(d, crate::i18n::ui("Sürdür", "Resume")),
            ),
            case(
                "job view, failed",
                progress_kind,
                media_width,
                progress,
                |d| job_view_with(d, crate::i18n::ui("Yeniden dene", "Retry")),
            ),
        ]
    }

    /// `cases` and the states of the wizard's second page that have one button, for the tests that
    /// do not Tab from one control to the next.
    fn cases_of_any_button_count() -> Vec<Case> {
        type State = (&'static str, fn(&HiddenDialog));
        let states: [State; 2] = [
            ("wizard, media tools", tools_install_running),
            ("wizard, media tools ready", |d| {
                show_tools_install(d, None, None)
            }),
        ];
        let page = |(name, prepare)| Case {
            name,
            make: wizard_tools_kind,
            width: native::WIZARD_WIDTH,
            height: native::wizard_tools_window_height(native::modern()),
            prepare,
        };
        cases()
            .into_iter()
            .chain(states.into_iter().map(page))
            .collect()
    }

    /// A visible control with its rectangle on the screen and the part of it
    /// that its window region leaves visible.
    struct Shown {
        hwnd: native::HWND,
        id: i32,
        class: String,
        style: u32,
        text: String,
        rect: RECT,
        visible: RECT,
    }

    impl Shown {
        /// Whether any part of the control shows: a dialog that scrolls its
        /// page under a pinned bar cuts the controls below the bar to an
        /// empty region.
        fn seen(&self) -> bool {
            self.visible.right > self.visible.left && self.visible.bottom > self.visible.top
        }

        fn push_button(&self) -> bool {
            self.class.eq_ignore_ascii_case("Button") && self.style & BS_TYPEMASK as u32 <= 1
        }

        fn label(&self) -> bool {
            self.class.eq_ignore_ascii_case("Static")
                && self.style & SS_TEXT <= 2
                && !self.text.is_empty()
        }

        /// A check box or radio button that shows its text on one line.
        fn check_box(&self) -> bool {
            self.class.eq_ignore_ascii_case("Button")
                && matches!(
                    (self.style & BS_TYPEMASK as u32) as i32,
                    BS_CHECKBOX | BS_AUTOCHECKBOX | BS_RADIOBUTTON | BS_AUTORADIOBUTTON
                )
                && self.style & (BS_PUSHLIKE | BS_MULTILINE) as u32 == 0
        }

        /// A card the window draws itself: a push-like check box.
        fn card(&self) -> bool {
            self.class.eq_ignore_ascii_case("Button")
                && (self.style & BS_TYPEMASK as u32) as i32 == BS_AUTOCHECKBOX
                && self.style & BS_PUSHLIKE as u32 != 0
        }

        fn name(&self) -> String {
            format!("{} {} {:?}", self.class, self.id, self.text)
        }
    }

    /// The part of `rect`, the rectangle of `window` on the screen, that the
    /// window's region leaves visible.
    unsafe fn visible_part(window: native::HWND, rect: RECT) -> RECT {
        let empty = RECT {
            left: rect.left,
            top: rect.top,
            right: rect.left,
            bottom: rect.top,
        };
        let mut region: RECT = zeroed();
        match GetWindowRgnBox(window, &mut region) {
            RGN_ERROR => rect,
            NULLREGION => empty,
            _ => {
                let region = RECT {
                    left: rect.left + region.left,
                    top: rect.top + region.top,
                    right: rect.left + region.right,
                    bottom: rect.top + region.bottom,
                };
                let mut part: RECT = zeroed();
                if IntersectRect(&mut part, &rect, &region) != 0 {
                    part
                } else {
                    empty
                }
            }
        }
    }

    unsafe fn shown(parent: native::HWND) -> Vec<Shown> {
        let mut controls = Vec::new();
        let mut child = GetWindow(parent, GW_CHILD);
        while !child.is_null() {
            let style = GetWindowLongPtrW(child, GWL_STYLE) as u32;
            if style & WS_VISIBLE != 0 {
                let mut rect: RECT = zeroed();
                GetWindowRect(child, &mut rect);
                controls.push(Shown {
                    hwnd: child,
                    id: GetDlgCtrlID(child),
                    class: native::window_class(child),
                    style,
                    text: native::text(child).trim_end_matches('\0').to_string(),
                    rect,
                    visible: visible_part(child, rect),
                });
            }
            child = GetWindow(child, GW_HWNDNEXT);
        }
        controls
    }

    /// The left and right edge of the client area on the screen.
    unsafe fn client_span(parent: native::HWND) -> (i32, i32) {
        let mut client: RECT = zeroed();
        GetClientRect(parent, &mut client);
        let mut near = POINT { x: 0, y: 0 };
        let mut far = POINT {
            x: client.right,
            y: 0,
        };
        ClientToScreen(parent, &mut near);
        ClientToScreen(parent, &mut far);
        (near.x.min(far.x), near.x.max(far.x))
    }

    /// The size `text` takes in the font of `window`, wrapped to `width`
    /// when `flags` ask for it.
    unsafe fn extent(window: native::HWND, text: &str, flags: u32, width: i32) -> (i32, i32) {
        let font = SendMessageW(window, WM_GETFONT, 0, 0);
        extent_in(window, font as _, text, flags, width)
    }

    /// `extent` in `font`.
    unsafe fn extent_in(
        window: native::HWND,
        font: native::HFONT,
        text: &str,
        flags: u32,
        width: i32,
    ) -> (i32, i32) {
        let dc = GetDC(window);
        let previous = SelectObject(dc, font as _);
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: 0,
        };
        let mut chars: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        DrawTextW(dc, chars.as_mut_ptr(), -1, &mut rect, DT_CALCRECT | flags);
        SelectObject(dc, previous);
        ReleaseDC(window, dc);
        (rect.right - rect.left, rect.bottom - rect.top)
    }

    /// What of the window's push buttons, check boxes, cards and labels does not
    /// show its whole text: a button narrower than its text and the padding around
    /// it at `dpi`, a check box narrower than the system says its text needs, a card
    /// whose title does not fit one line or whose explanation needs more lines than
    /// its area has height for, a label that needs more lines than its rectangle has
    /// height for.
    unsafe fn clipped(parent: native::HWND, dpi: u32) -> Vec<String> {
        let padding = if native::modern() {
            native::scale(32, dpi)
        } else {
            native::scale(native::BUTTON_TEXT_PADDING, dpi)
        };
        let mut problems = Vec::new();
        for control in shown(parent) {
            let (width, height) = (
                control.rect.right - control.rect.left,
                control.rect.bottom - control.rect.top,
            );
            if control.push_button() {
                let (text, _) = extent(control.hwnd, &control.text, DT_SINGLELINE, 0);
                if text + padding > width {
                    problems.push(format!(
                        "{}: the text takes {text} px and the padding {padding} px, the button is {width} px wide",
                        control.name()
                    ));
                }
            } else if control.check_box() {
                let mut ideal = SIZE { cx: 0, cy: 0 };
                let known = SendMessageW(
                    control.hwnd,
                    BCM_GETIDEALSIZE,
                    0,
                    &mut ideal as *mut SIZE as isize,
                );
                assert_ne!(
                    known,
                    0,
                    "{} reports the width its text needs",
                    control.name()
                );
                if ideal.cx > width {
                    problems.push(format!(
                        "{}: the text needs {} px, the check box is {width} px wide",
                        control.name(),
                        ideal.cx
                    ));
                }
            } else if control.card() {
                let modern = native::modern();
                let (title_area, description_area) = native::card_text_areas(width, dpi, modern, 1);
                let (title, description) = native::card_text_parts(&control.text);
                let (points, weight, faces) = native::card_font_spec(true, modern);
                let font = native::make_face_font(dpi, points, weight, faces);
                let (title_width, _) = extent_in(control.hwnd, font, &title, DT_SINGLELINE, 0);
                DeleteObject(font as _);
                if title_width > title_area.right - title_area.left {
                    problems.push(format!(
                        "{}: the title takes {title_width} px, the card has {} px for it",
                        control.name(),
                        title_area.right - title_area.left
                    ));
                }
                let (points, weight, faces) = native::card_font_spec(false, modern);
                let font = native::make_face_font(dpi, points, weight, faces);
                let (_, needed) = extent_in(
                    control.hwnd,
                    font,
                    &description,
                    DT_WORDBREAK | DT_EDITCONTROL,
                    description_area.right - description_area.left,
                );
                DeleteObject(font as _);
                // What is left of the card's height under the title line,
                // less the space the card keeps below its text.
                let room = height - title_area.top - description_area.top;
                if needed > room {
                    problems.push(format!(
                        "{}: the explanation takes {needed} px of height at {} px wide, the card has {room} px",
                        control.name(),
                        description_area.right - description_area.left
                    ));
                }
            } else if control.label() {
                let flags = DT_WORDBREAK
                    | if control.style & native::SS_NOPREFIX != 0 {
                        DT_NOPREFIX
                    } else {
                        0
                    };
                let (_, needed) = extent(control.hwnd, &control.text, flags, width);
                if needed > height {
                    problems.push(format!(
                        "{}: the text takes {needed} px of height at {width} px wide, the label is {height} px high",
                        control.name()
                    ));
                }
            }
        }
        problems
    }

    /// Whether the window is as wide as the work area of its monitor, so that
    /// nothing can make it wider.
    unsafe fn fills_the_work_area(window: native::HWND) -> bool {
        let mut frame: RECT = zeroed();
        GetWindowRect(window, &mut frame);
        native::work_area(window)
            .is_some_and(|work| frame.right - frame.left >= work.right - work.left)
    }

    /// Buttons that a window as wide as its work area leaves outside its client
    /// area on the 1024 x 768 screen of CI: the row they stand in needs more room
    /// than that screen has at the scale. Each entry is whether the Modern theme
    /// is on, the language, the scale, the name of the window and the id of the
    /// button. Any other button outside the client area is a finding.
    const CUT_BY_A_NARROW_SCREEN: [(bool, &str, u32, &str, i32); 5] = [
        (true, "es", 144, "queues", native::Q_CANCEL_COMPLETION),
        (true, "pt", 144, "queues", native::Q_CANCEL_COMPLETION),
        (true, "fr", 144, "queues", native::Q_CANCEL_COMPLETION),
        (true, "de", 144, "queues", native::Q_CANCEL_COMPLETION),
        (true, "de", 192, "duplicates", native::IDYES),
    ];

    /// The ids of the buttons of `window` that may stand outside its client area
    /// on a screen too narrow for the window at `dpi`. None unless the window is
    /// as wide as its work area, which nothing can make wider.
    unsafe fn cut_by_a_narrow_screen(
        window: native::HWND,
        modern: bool,
        code: &str,
        dpi: u32,
        name: &str,
    ) -> Vec<i32> {
        if !fills_the_work_area(window) {
            return Vec::new();
        }
        CUT_BY_A_NARROW_SCREEN
            .iter()
            .filter(|cut| (cut.0, cut.1, cut.2, cut.3) == (modern, code, dpi, name))
            .map(|cut| cut.4)
            .collect()
    }

    /// What of the window's push buttons, except those with an id in `tolerated`,
    /// leaves the client area, judged by the part of the button that shows.
    unsafe fn outside_the_client(parent: native::HWND, tolerated: &[i32]) -> Vec<String> {
        let (left, right) = client_span(parent);
        shown(parent)
            .iter()
            .filter(|control| control.push_button() && control.seen())
            .filter(|button| !tolerated.contains(&button.id))
            .filter(|button| button.visible.left < left || button.visible.right > right)
            .map(|button| {
                format!(
                    "{} (x {}..{}) leaves the client area (x {left}..{right})",
                    button.name(),
                    button.visible.left,
                    button.visible.right
                )
            })
            .collect()
    }

    /// What of the window's push buttons stands over another control that
    /// draws something, judged by the parts of both that show.
    unsafe fn overlapping(parent: native::HWND) -> Vec<String> {
        let controls = shown(parent);
        let mut problems = Vec::new();
        for button in controls
            .iter()
            .filter(|control| control.push_button() && control.seen())
        {
            for other in controls.iter().filter(|other| {
                other.hwnd != button.hwnd
                    && other.seen()
                    && !(other.class.eq_ignore_ascii_case("Static") && other.text.is_empty())
            }) {
                let (a, b) = (button.visible, other.visible);
                if a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom {
                    problems.push(format!("{} stands over {}", button.name(), other.name()));
                }
            }
        }
        problems
    }

    /// What of the window's push buttons leaves the client area or stands
    /// over another control that draws something.
    unsafe fn crowded(parent: native::HWND) -> Vec<String> {
        let mut problems = outside_the_client(parent, &[]);
        problems.extend(overlapping(parent));
        problems
    }

    /// The push buttons from the leading edge of each row to the trailing
    /// edge, in the order the row reads. A row is the buttons that share a
    /// top.
    unsafe fn reading_order(parent: native::HWND) -> Vec<i32> {
        let (left, right) = client_span(parent);
        let mirrored = GetWindowLongPtrW(parent, GWL_EXSTYLE) as u32 & WS_EX_LAYOUTRTL != 0;
        let mut buttons: Vec<(i32, i32, i32)> = shown(parent)
            .iter()
            .filter(|control| control.push_button())
            .map(|control| {
                let x = if mirrored {
                    right - control.rect.right
                } else {
                    control.rect.left - left
                };
                (control.rect.top, x, control.id)
            })
            .collect();
        buttons.sort();
        buttons.into_iter().map(|(_, _, id)| id).collect()
    }

    /// Runs `body` on a private desktop, reading the texts in `code`, with
    /// the visual styles of the application's manifest.
    fn in_language<T: Send>(code: &str, body: impl FnOnce() -> T + Send) -> T {
        in_theme(code, false, body)
    }

    /// `in_language` in Classic or, with `modern`, in Modern.
    fn in_theme<T: Send>(code: &str, modern: bool, body: impl FnOnce() -> T + Send) -> T {
        on_private_desktop(|| {
            native::set_modern(modern);
            crate::i18n::with_language(code, || with_common_controls_6(body))
        })
    }

    fn theme_name(modern: bool) -> &'static str {
        if modern {
            "modern"
        } else {
            "classic"
        }
    }

    /// Runs `body` in Classic and in Modern, on this thread's setting, and fails
    /// with what each theme found.
    fn for_each_theme(body: impl Fn(bool)) {
        let mut failed = Vec::new();
        for modern in [false, true] {
            native::set_modern(modern);
            if let Err(panic) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(modern)))
            {
                let message = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string()))
                    .unwrap_or_default();
                failed.push(format!("{}: {message}", theme_name(modern)));
            }
        }
        native::set_modern(false);
        assert!(
            failed.is_empty(),
            "{}",
            failed.join(
                "
"
            )
        );
    }

    fn dialog(case: &Case, dark: bool) -> HiddenDialog {
        HiddenDialog::seeded((case.make)(), case.width, case.height, |app| {
            let mut settings = app.snapshot().settings.clone();
            settings.set_color_mode(if dark {
                crate::model::ColorMode::Dark
            } else {
                crate::model::ColorMode::Light
            });
            app.update_settings_quiet(settings).unwrap();
        })
    }

    /// Gives the dialog the scale, the fonts and the size of its design at
    /// `dpi`, as it stands on a monitor at that scale.
    unsafe fn at_dpi(dialog: &HiddenDialog, case: &Case, dpi: u32) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER,
        };
        let ui = &mut *dialog.raw;
        let mut frame: RECT = zeroed();
        GetWindowRect(ui.hwnd, &mut frame);
        ui.dpi = dpi;
        native::CARD_DPI.with(|card_dpi| card_dpi.set(Some(dpi)));
        let font = native::dialog_font(ui);
        let mut child = GetWindow(ui.hwnd, GW_CHILD);
        while !child.is_null() {
            native::apply_font(child, font);
            child = GetWindow(child, GW_HWNDNEXT);
        }
        windows_sys::Win32::Graphics::Gdi::DeleteObject(ui.font as _);
        ui.font = font;
        let tabs = windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem(ui.hwnd, native::S_TABS);
        if native::modern() && !tabs.is_null() {
            native::size_selector_tabs(tabs, dpi);
        }
        SetWindowPos(
            ui.hwnd,
            null_mut(),
            frame.left,
            frame.top,
            native::scale(case.width, dpi),
            native::scale(case.height, dpi),
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }

    #[test]
    fn every_dialog_fits_its_buttons_and_labels_in_every_language_scheme_and_scale() {
        for_each_theme(|modern| {
            let mut wrong = Vec::new();
            for info in crate::i18n::LANGUAGES.iter() {
                for (dark, dpi) in [(false, 96), (true, 96), (false, 144)] {
                    let found = in_theme(info.code, modern, || {
                        let mut found = Vec::new();
                        for case in cases_of_any_button_count() {
                            let dialog = dialog(&case, dark);
                            if dpi != 96 {
                                unsafe { at_dpi(&dialog, &case, dpi) };
                            }
                            (case.prepare)(&dialog);
                            unsafe {
                                assert!(
                                    shown(dialog.hwnd).iter().any(Shown::push_button),
                                    "{} has push buttons to look at",
                                    case.name
                                );
                                let cut = cut_by_a_narrow_screen(
                                    dialog.hwnd,
                                    modern,
                                    info.code,
                                    dpi,
                                    case.name,
                                );
                                for problem in clipped(dialog.hwnd, (*dialog.raw).dpi)
                                    .into_iter()
                                    .chain(overlapping(dialog.hwnd))
                                    .chain(outside_the_client(dialog.hwnd, &cut))
                                {
                                    found.push(format!("{}: {problem}", case.name));
                                }
                            }
                        }
                        found
                    });
                    wrong.extend(found.into_iter().map(|problem| {
                        format!(
                            "{} / {} / {dpi} dpi: {problem}",
                            info.code,
                            if dark { "dark" } else { "light" }
                        )
                    }));
                }
            }
            assert!(wrong.is_empty(), "{} problems: {wrong:#?}", wrong.len());
        });
    }

    /// A window shorter than its content shows the scroll bar, which takes
    /// room from the client area: the rows are laid out for the width the
    /// dialog is designed with, so the window grows by the bar's width.
    #[test]
    fn a_dialog_too_short_for_its_content_keeps_the_width_its_rows_are_laid_out_for() {
        for_each_theme(|modern| {
            use windows_sys::Win32::UI::WindowsAndMessaging::{MINMAXINFO, WM_GETMINMAXINFO};
            let mut wrong = Vec::new();
            for info in crate::i18n::LANGUAGES.iter() {
                let found = in_theme(info.code, modern, || {
                    let mut found = Vec::new();
                    for case in cases_of_any_button_count().into_iter().filter(can_be_short) {
                        let tall = dialog(&case, false);
                        (case.prepare)(&tall);
                        let short_case = Case {
                            height: case.height * 3 / 5,
                            ..case
                        };
                        let short = dialog(&short_case, false);
                        (short_case.prepare)(&short);
                        unsafe {
                            let (left, right) = client_span(tall.hwnd);
                            let (short_left, short_right) = client_span(short.hwnd);
                            if (*short.raw).scroll_range.get() == 0 {
                                found.push(format!("{}: no scroll bar to look at", case.name));
                            }
                            if short_right - short_left != right - left {
                                found.push(format!(
                                "{}: the client area is {} px wide, {} px with the whole height",
                                case.name,
                                short_right - short_left,
                                right - left
                            ));
                            }
                            let mut frame: RECT = zeroed();
                            GetWindowRect(short.hwnd, &mut frame);
                            let mut limits: MINMAXINFO = zeroed();
                            SendMessageW(
                                short.hwnd,
                                WM_GETMINMAXINFO,
                                0,
                                &mut limits as *mut MINMAXINFO as isize,
                            );
                            if limits.ptMinTrackSize.x != frame.right - frame.left {
                                found.push(format!(
                                    "{}: the window is {} px wide, its minimum {} px",
                                    case.name,
                                    frame.right - frame.left,
                                    limits.ptMinTrackSize.x
                                ));
                            }
                            for problem in clipped(short.hwnd, (*short.raw).dpi)
                                .into_iter()
                                .chain(crowded(short.hwnd))
                            {
                                found.push(format!("{}: {problem}", case.name));
                            }
                        }
                    }
                    found
                });
                wrong.extend(
                    found
                        .into_iter()
                        .map(|problem| format!("{}: {problem}", info.code)),
                );
            }
            assert!(wrong.is_empty(), "{} problems: {wrong:#?}", wrong.len());
        });
    }

    /// The part of the screen the client area of `parent` covers.
    unsafe fn client_on_screen(parent: native::HWND) -> RECT {
        let mut client: RECT = zeroed();
        GetClientRect(parent, &mut client);
        let mut origin = POINT { x: 0, y: 0 };
        ClientToScreen(parent, &mut origin);
        RECT {
            left: origin.x,
            top: origin.y,
            right: origin.x + client.right,
            bottom: origin.y + client.bottom,
        }
    }

    /// What is wrong with the control that holds the focus: it has to show
    /// completely, or from its top when it is taller than the window.
    unsafe fn hidden_focus(dialog: &HiddenDialog) -> Option<String> {
        use windows_sys::Win32::UI::{
            Input::KeyboardAndMouse::GetFocus, WindowsAndMessaging::GetParent,
        };
        let mut control = GetFocus();
        while !control.is_null() && GetParent(control) != dialog.hwnd {
            control = GetParent(control);
        }
        let focused = shown(dialog.hwnd)
            .into_iter()
            .find(|shown| shown.hwnd == control)?;
        let view = client_on_screen(dialog.hwnd);
        let (top, bottom) = (focused.rect.top, focused.rect.bottom);
        let fits = top >= view.top && bottom <= view.bottom;
        let tall = bottom - top > view.bottom - view.top;
        (!(fits || tall && top >= view.top && top < view.bottom)).then(|| {
            format!(
                "{} stands at y {top}..{bottom}, the window shows y {}..{}",
                focused.name(),
                view.top,
                view.bottom
            )
        })
    }

    /// Tab, and Shift+Tab, take the focus to a control that a dialog too short
    /// for its content has scrolled out of view: the dialog scrolls it into view.
    #[test]
    fn tabbing_through_a_dialog_too_short_for_its_content_shows_every_control_it_reaches() {
        for_each_theme(|modern| {
            use super::{press_in, ShiftHeld};
            use windows_sys::Win32::UI::{
                Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_TAB},
                WindowsAndMessaging::{WS_DISABLED, WS_TABSTOP},
            };
            let mut wrong = Vec::new();
            for code in ["en", "de"] {
                let found = in_theme(code, modern, || {
                    let mut found = Vec::new();
                    for case in cases().into_iter().filter(can_be_short) {
                        let short_case = Case {
                            height: case.height * 3 / 5,
                            ..case
                        };
                        let short = dialog(&short_case, false);
                        (short_case.prepare)(&short);
                        unsafe {
                            let stops: Vec<_> = shown(short.hwnd)
                                .into_iter()
                                .filter(|control| {
                                    control.style & WS_TABSTOP != 0
                                        && control.style & WS_DISABLED == 0
                                })
                                .collect();
                            if stops.len() < 2 || (*short.raw).scroll_range.get() == 0 {
                                found.push(format!(
                                    "{}: nothing to scroll between",
                                    short_case.name
                                ));
                                continue;
                            }
                            let mut scrolled = 0;
                            for backwards in [false, true] {
                                SetFocus(stops[0].hwnd);
                                let _shift = backwards.then(ShiftHeld::new);
                                for _ in 0..=stops.len() {
                                    assert!(
                                        press_in(&short, GetFocus(), VK_TAB),
                                        "{}: Tab is handled",
                                        short_case.name
                                    );
                                    scrolled = scrolled.max((*short.raw).scroll_y.get());
                                    if let Some(problem) = hidden_focus(&short) {
                                        found.push(format!(
                                            "{} (backwards: {backwards}): {problem}",
                                            short_case.name
                                        ));
                                        break;
                                    }
                                }
                            }
                            if scrolled == 0 {
                                found.push(format!(
                                    "{}: the dialog never scrolled",
                                    short_case.name
                                ));
                            }
                        }
                    }
                    found
                });
                wrong.extend(
                    found
                        .into_iter()
                        .map(|problem| format!("{code}: {problem}")),
                );
            }
            assert!(wrong.is_empty(), "{} problems: {wrong:#?}", wrong.len());
        });
    }

    /// A field that is named in an error gets the focus and shows.
    #[test]
    fn the_field_an_error_names_shows_in_a_dialog_too_short_for_its_content() {
        for_each_theme(|modern| {
            use windows_sys::Win32::UI::WindowsAndMessaging::WS_TABSTOP;
            in_theme("en", modern, || {
                let case = cases()
                    .into_iter()
                    .find(|case| case.name == "settings, advanced tab")
                    .unwrap();
                let short_case = Case {
                    height: case.height * 3 / 5,
                    ..case
                };
                let short = dialog(&short_case, false);
                (short_case.prepare)(&short);
                unsafe {
                    let ui = &*short.raw;
                    assert!(ui.scroll_range.get() > 0, "the dialog scrolls");
                    let pinned = native::pinned_controls(ui);
                    let last = shown(short.hwnd)
                        .into_iter()
                        .filter(|control| {
                            control.style & WS_TABSTOP != 0 && !pinned.contains(&control.hwnd)
                        })
                        .max_by_key(|control| control.rect.top)
                        .unwrap();
                    assert_eq!(ui.scroll_y.get(), 0);
                    native::set_dialog_error(short.hwnd, ui.error, "Wrong", last.hwnd);
                    if let Some(problem) = hidden_focus(&short) {
                        panic!("{problem}");
                    }
                    assert!(ui.scroll_y.get() > 0, "the dialog scrolled to the field");
                }
            });
        });
    }

    /// A long text for the "Keep on top" check box of the job view, which no
    /// row of the dialog has room for.
    const LONG_CHECK_BOX_TEXT: &str =
        "Keep this window above every other window while the download runs, and also when it is minimised";

    /// The window procedure the check box of the next test had before it
    /// stopped answering `BCM_GETIDEALSIZE`.
    static MEASURING_PROC: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

    unsafe extern "system" fn cannot_measure(
        hwnd: native::HWND,
        message: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        if message == BCM_GETIDEALSIZE {
            return 0;
        }
        let proc = MEASURING_PROC.load(std::sync::atomic::Ordering::SeqCst);
        CallWindowProcW(
            std::mem::transmute::<isize, windows_sys::Win32::UI::WindowsAndMessaging::WNDPROC>(
                proc,
            ),
            hwnd,
            message,
            wparam,
            lparam,
        )
    }

    #[test]
    fn a_check_box_the_system_cannot_measure_keeps_its_width_beside_a_wide_button() {
        use windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem;
        in_language("en", || {
            let case = cases()
                .into_iter()
                .find(|case| case.name == "job view")
                .unwrap();
            let dialog = dialog(&case, false);
            unsafe {
                let pin = GetDlgItem(dialog.hwnd, native::P_PIN);
                let mini = GetDlgItem(dialog.hwnd, native::P_MINI);
                let summary = GetDlgItem(dialog.hwnd, native::P_SUMMARY);
                let width_of = |hwnd| {
                    let control = shown(dialog.hwnd)
                        .into_iter()
                        .find(|control| control.hwnd == hwnd)
                        .unwrap();
                    control.rect.right - control.rect.left
                };
                let (pin_before, mini_before) = (width_of(pin), width_of(mini));
                MEASURING_PROC.store(
                    GetWindowLongPtrW(pin, GWLP_WNDPROC),
                    std::sync::atomic::Ordering::SeqCst,
                );
                SetWindowLongPtrW(
                    pin,
                    GWLP_WNDPROC,
                    cannot_measure as *const () as usize as isize,
                );
                // The summary cannot give room, so the check box beside the button is
                // the only thing the button could squeeze.
                native::set_text(
                    summary,
                    &"A summary far too long to give any room to the buttons beside it. ".repeat(4),
                );
                native::set_text(mini, "Shrink to a small card here");
                native::layout_dialog(&*dialog.raw);
                assert!(width_of(mini) > mini_before, "the button grew for its text");
                assert_eq!(
                    width_of(pin),
                    pin_before,
                    "the check box keeps the width the layout gave it"
                );
            }
        });
    }

    #[test]
    fn a_check_box_grows_to_its_text_and_does_not_widen_the_window() {
        use windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem;
        in_language("de", || {
            let case = cases()
                .into_iter()
                .find(|case| case.name == "job view")
                .unwrap();
            let dialog = dialog(&case, false);
            unsafe {
                let pin = GetDlgItem(dialog.hwnd, native::P_PIN);
                let widths = window_widths(dialog.hwnd);
                let width_of = |hwnd| {
                    let control = shown(dialog.hwnd)
                        .into_iter()
                        .find(|control| control.hwnd == hwnd)
                        .unwrap();
                    control.rect.right - control.rect.left
                };
                let (text, _) = extent(pin, &native::text(pin), DT_SINGLELINE, 0);
                assert!(
                    width_of(pin) > text,
                    "the check box shows its own text: {} px for {text} px",
                    width_of(pin)
                );

                native::set_text(pin, LONG_CHECK_BOX_TEXT);
                let before = width_of(pin);
                native::layout_dialog(&*dialog.raw);
                assert!(
                    width_of(pin) > before,
                    "the check box grew from {before} px to {} px",
                    width_of(pin)
                );
                assert_eq!(
                    window_widths(dialog.hwnd),
                    widths,
                    "a check box does not widen the window"
                );
                let problems = crowded(dialog.hwnd);
                assert!(problems.is_empty(), "{problems:?}");
            }
        });
    }

    /// The rename dialog placed by `place` (which gets the size of the window and
    /// answers where its top left corner goes) on a screen whose first monitor is
    /// `work`, with `other` as a second monitor next to it, then resized to a
    /// height of `height`: the window before and after.
    fn resized(
        modern: bool,
        work: RECT,
        other: Option<RECT>,
        place: impl FnOnce(i32, i32) -> (i32, i32) + Send,
        height: i32,
    ) -> (RECT, RECT) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
        };
        in_theme("en", modern, || {
            let case = cases()
                .into_iter()
                .find(|case| case.name == "rename")
                .unwrap();
            let dialog = dialog(&case, false);
            unsafe {
                native::WORK_AREA.with(|area| area.set(Some(work)));
                native::OTHER_MONITOR.with(|area| area.set(other));
                let mut before: RECT = zeroed();
                GetWindowRect(dialog.hwnd, &mut before);
                let (x, y) = place(before.right - before.left, before.bottom - before.top);
                SetWindowPos(
                    dialog.hwnd,
                    null_mut(),
                    x,
                    y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                GetWindowRect(dialog.hwnd, &mut before);
                native::resize_dialog(dialog.hwnd, (*dialog.raw).dpi, height);
                let mut after: RECT = zeroed();
                GetWindowRect(dialog.hwnd, &mut after);
                native::WORK_AREA.with(|area| area.set(None));
                native::OTHER_MONITOR.with(|area| area.set(None));
                (before, after)
            }
        })
    }

    #[test]
    fn a_dialog_that_changes_height_is_pulled_back_into_its_work_area_unless_it_spans_two_monitors()
    {
        for_each_theme(|modern| {
            // Two monitors side by side, 0..1920 and 1920..3840, or one.
            let work = RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            };
            let right = RECT {
                left: 1920,
                top: 0,
                right: 3840,
                bottom: 1080,
            };
            let left = RECT {
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1080,
            };
            let taller = 500;
            let centred = |before: RECT, after: RECT| {
                (before.top + before.bottom) / 2 - (after.bottom - after.top) / 2
            };

            let (before, after) = resized(modern, work, Some(right), |_, _| (1500, 300), taller);
            assert!(before.right > work.right, "the window spans both monitors");
            assert!(after.bottom - after.top > before.bottom - before.top);
            assert_eq!(
                (after.left, after.right - after.left),
                (before.left, before.right - before.left),
                "a window that spans two monitors stays where it is across"
            );
            assert_eq!(after.top, centred(before, after), "it keeps its centre");

            let (before, after) = resized(modern, work, Some(left), |_, _| (-100, 300), taller);
            assert_eq!(
                after.left, -100,
                "a window that overhangs onto the monitor on the left stays"
            );
            assert_eq!(after.top, centred(before, after));

            let (_, after) = resized(modern, work, Some(right), |_, _| (-100, 300), taller);
            assert_eq!(
                after.left, 0,
                "a window that overhangs the left edge with no monitor there is pulled back"
            );

            let (before, after) = resized(modern, work, None, |_, _| (400, -50), taller);
            assert!(after.bottom - after.top > before.bottom - before.top);
            assert_eq!(
                after.top, work.top,
                "a window that overhangs the top edge is pulled back"
            );

            let (before, after) = resized(
                modern,
                work,
                None,
                |_, height| (400, work.bottom - height - 10),
                taller,
            );
            assert!(after.bottom - after.top > before.bottom - before.top);
            assert_eq!(after.left, before.left);
            assert_eq!(
                after.bottom, work.bottom,
                "a window that would leave the monitor ends at its edge"
            );

            let (before, after) = resized(
                modern,
                work,
                None,
                |_, height| (400, work.bottom - height / 2),
                taller,
            );
            assert!(
                before.bottom > work.bottom,
                "the window reaches below the work area"
            );
            assert_eq!(
                after.bottom, work.bottom,
                "a window below the taskbar of a single monitor is pulled back above it"
            );
            assert_eq!(after.left, before.left);

            let (before, after) = resized(
                modern,
                work,
                Some(right),
                |_, height| (1500, work.bottom - height / 2),
                taller,
            );
            assert!(before.bottom > work.bottom);
            assert_eq!(
                after.top,
                centred(before, after),
                "a window that spans two monitors is not pulled up"
            );
        });
    }

    #[test]
    fn fitting_a_language_keeps_the_order_of_the_rows_of_buttons() {
        for_each_theme(|modern| {
            let english = in_theme("en", modern, || {
                cases()
                    .iter()
                    .map(|case| {
                        let dialog = dialog(case, false);
                        (case.prepare)(&dialog);
                        unsafe { reading_order(dialog.hwnd) }
                    })
                    .collect::<Vec<_>>()
            });
            let mut wrong = Vec::new();
            for info in crate::i18n::LANGUAGES.iter() {
                let found = in_theme(info.code, modern, || {
                    cases()
                        .iter()
                        .map(|case| {
                            let dialog = dialog(case, false);
                            (case.prepare)(&dialog);
                            unsafe { reading_order(dialog.hwnd) }
                        })
                        .collect::<Vec<_>>()
                });
                for ((case, expected), got) in cases().iter().zip(&english).zip(&found) {
                    if got != expected {
                        wrong.push(format!(
                            "{} / {}: {got:?}, not {expected:?}",
                            info.code, case.name
                        ));
                    }
                }
            }
            assert!(
                wrong.is_empty(),
                "rows that read in another order: {wrong:#?}"
            );
        });
    }

    /// The rectangles of the visible controls in the client area, as
    /// distances from its left edge.
    unsafe fn client_rects(parent: native::HWND) -> HashMap<usize, (i32, i32)> {
        let (left, _) = client_span(parent);
        shown(parent)
            .iter()
            .map(|control| {
                (
                    control.hwnd as usize,
                    (control.rect.left - left, control.rect.right - left),
                )
            })
            .collect()
    }

    #[test]
    fn a_mirrored_dialog_is_the_mirror_image_of_the_same_dialog() {
        for_each_theme(|modern| {
            let found = in_theme("ar", modern, || {
                let mut found = Vec::new();
                for case in cases_of_any_button_count() {
                    let dialog = dialog(&case, false);
                    (case.prepare)(&dialog);
                    unsafe {
                        let upright = client_rects(dialog.hwnd);
                        let (left, right) = client_span(dialog.hwnd);
                        let width = right - left;
                        let style = GetWindowLongPtrW(dialog.hwnd, GWL_EXSTYLE);
                        SetWindowLongPtrW(
                            dialog.hwnd,
                            GWL_EXSTYLE,
                            style | WS_EX_LAYOUTRTL as isize,
                        );
                        native::layout_dialog(&*dialog.raw);
                        let mirrored = client_rects(dialog.hwnd);
                        if upright.len() != mirrored.len() {
                            found.push(format!(
                                "{}: {} controls, {} mirrored",
                                case.name,
                                upright.len(),
                                mirrored.len()
                            ));
                        }
                        for (control, (from, to)) in &upright {
                            if let Some(got) = mirrored.get(control) {
                                if *got != (width - to, width - from) {
                                    found.push(format!(
                                    "{}: control {control:#x} stands at x {}..{} and mirrored at x {}..{}",
                                    case.name, from, to, got.0, got.1
                                ));
                                }
                            }
                        }
                        for problem in clipped(dialog.hwnd, (*dialog.raw).dpi)
                            .into_iter()
                            .chain(crowded(dialog.hwnd))
                        {
                            found.push(format!("{}, mirrored: {problem}", case.name));
                        }
                    }
                }
                found
            });
            assert!(found.is_empty(), "{} problems: {found:#?}", found.len());
        });
    }

    /// An alert: its name, the buttons it names itself (none for a standard
    /// set) and its flags.
    type AlertCase = (&'static str, Vec<(i32, &'static str)>, u32);

    /// The alerts the application opens: the standard sets of buttons and the ones with
    /// buttons of their own.
    fn alert_cases() -> Vec<AlertCase> {
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        let standard = |name, flags: u32| (name, Vec::new(), flags);
        vec![
            standard("OK", MB_OK),
            standard("OK, Cancel", MB_OKCANCEL),
            standard("Yes, No", MB_YESNO),
            standard("Yes, No, Cancel", MB_YESNOCANCEL),
            standard("Abort, Retry, Ignore", MB_ABORTRETRYIGNORE),
            standard("Retry, Cancel", MB_RETRYCANCEL),
            standard("Cancel, Try again, Continue", MB_CANCELTRYCONTINUE),
            (
                "about",
                native::about_buttons().to_vec(),
                native::ABOUT_FLAGS,
            ),
            (
                "tour",
                vec![
                    (IDOK, crate::i18n::ui("İleri", "Next")),
                    (IDCANCEL, crate::i18n::ui("Atla", "Skip")),
                ],
                MB_ICONINFORMATION,
            ),
            (
                "duplicates",
                vec![
                    (IDYES, crate::i18n::ui("Mevcut işi kullan", "Use existing")),
                    (IDNO, crate::i18n::ui("Yeni kopya indir", "Download a copy")),
                    (IDCANCEL, crate::i18n::ui("İptal", "Cancel")),
                ],
                MB_ICONQUESTION,
            ),
            (
                "update offer",
                vec![
                    (IDYES, crate::i18n::ui("Kur", "Install")),
                    (100, crate::i18n::ui("Bu sürümü atla", "Skip this version")),
                    (IDNO, crate::i18n::ui("Daha sonra", "Later")),
                ],
                MB_ICONQUESTION,
            ),
        ]
    }

    #[test]
    fn every_alert_fits_its_buttons_and_text_in_every_language_and_scheme() {
        for_each_theme(|modern| {
            use std::sync::Mutex;
            use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyWindow, SetPropW, WS_POPUP};

            let mut wrong = Vec::new();
            for (info, dpi) in crate::i18n::LANGUAGES
                .iter()
                .flat_map(|info| [96, 144, 192].map(move |dpi| (info, dpi)))
            {
                for dark in [false, true] {
                    let found = Mutex::new(Vec::new());
                    for (name, buttons, flags) in in_theme(info.code, modern, alert_cases) {
                        let open = || {
                            native::set_modern(modern);
                            with_common_controls_6(|| {
                                crate::i18n::with_language(info.code, || unsafe {
                                    native::ALERT_DPI.with(|alert_dpi| alert_dpi.set(Some(dpi)));
                                    let owner =
                                        native::control(null_mut(), "STATIC", "", WS_POPUP, 0, 0);
                                    if dark {
                                        SetPropW(owner, native::dark_prop(), 1usize as _);
                                    }
                                    let body = "Body of the alert, long enough to wrap onto a second line of the box.";
                                    let answer = native::run_alert_buttons(
                                        owner,
                                        body,
                                        "Title",
                                        flags,
                                        (!buttons.is_empty()).then_some(&buttons[..]),
                                    );
                                    DestroyWindow(owner);
                                    native::ALERT_DPI.with(|alert_dpi| alert_dpi.set(None));
                                    answer
                                })
                            })
                        };
                        answer_alert(open, |alert, buttons| {
                            assert!(!buttons.is_empty(), "{name}: the alert has its buttons");
                            let alert = alert as native::HWND;
                            let cut = unsafe {
                                cut_by_a_narrow_screen(alert, modern, info.code, dpi, name)
                            };
                            let mut problems = unsafe { clipped(alert, dpi) };
                            problems.extend(unsafe { overlapping(alert) });
                            problems.extend(unsafe { outside_the_client(alert, &cut) });
                            found.lock().unwrap().extend(
                                problems
                                    .into_iter()
                                    .map(|problem| format!("{name}: {problem}")),
                            );
                            press_escape(alert as usize, buttons);
                        });
                    }
                    wrong.extend(found.into_inner().unwrap().into_iter().map(|problem| {
                        format!(
                            "{} / {} / {dpi} dpi: {problem}",
                            info.code,
                            if dark { "dark" } else { "light" }
                        )
                    }));
                }
            }
            assert!(wrong.is_empty(), "{} problems: {wrong:#?}", wrong.len());
        });
    }

    /// The size and font height of every control of an alert, by id. The body
    /// takes the height of the client area, which the window's own scale decides.
    unsafe fn alert_shape(alert: native::HWND) -> Vec<(i32, i32, i32, i32)> {
        use windows_sys::Win32::Graphics::Gdi::{GetObjectW, LOGFONTW};
        shown(alert)
            .into_iter()
            .map(|control| {
                let font = SendMessageW(control.hwnd, WM_GETFONT, 0, 0);
                let mut face: LOGFONTW = zeroed();
                if font != 0 {
                    GetObjectW(
                        font as _,
                        size_of::<LOGFONTW>() as i32,
                        &mut face as *mut LOGFONTW as *mut _,
                    );
                }
                let height = if control.id == native::ALERT_BODY_ID {
                    0
                } else {
                    control.rect.bottom - control.rect.top
                };
                (
                    control.id,
                    control.rect.right - control.rect.left,
                    height,
                    face.lfHeight,
                )
            })
            .collect()
    }

    /// What an alert measured for its scale.
    type AlertSizes = (Vec<(i32, i32, i32, i32)>, [i32; 9], RECT);

    /// The shape of an alert made for `dpi` and, when `moved_to` is given,
    /// moved to a monitor of that scale after it was opened.
    fn alert_at(modern: bool, dpi: u32, moved_to: Option<u32>) -> AlertSizes {
        use std::sync::Mutex;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, GWLP_USERDATA, MB_ICONQUESTION, MB_YESNO, WM_DPICHANGED, WS_POPUP,
        };

        let sizes = Mutex::new((Vec::new(), [0; 9], unsafe { zeroed::<RECT>() }));
        let open = || {
            native::set_modern(modern);
            with_common_controls_6(|| {
                crate::i18n::with_language("en", || unsafe {
                    native::ALERT_DPI.with(|alert_dpi| alert_dpi.set(Some(dpi)));
                    let owner = native::control(null_mut(), "STATIC", "", WS_POPUP, 0, 0);
                    let body =
                        "Body of the alert, long enough to wrap onto a second line of the box.";
                    let answer = native::run_alert_buttons(
                        owner,
                        body,
                        "Title",
                        MB_YESNO | MB_ICONQUESTION,
                        None,
                    );
                    DestroyWindow(owner);
                    native::ALERT_DPI.with(|alert_dpi| alert_dpi.set(None));
                    answer
                })
            })
        };
        answer_alert(open, |alert, buttons| unsafe {
            let alert = alert as native::HWND;
            if let Some(to) = moved_to {
                let mut suggested: RECT = zeroed();
                GetWindowRect(alert, &mut suggested);
                SendMessageW(
                    alert,
                    WM_DPICHANGED,
                    ((to << 16) | to) as usize,
                    &suggested as *const RECT as isize,
                );
            }
            let ui = &*(GetWindowLongPtrW(alert, GWLP_USERDATA) as *const native::AlertUi);
            let mut frame: RECT = zeroed();
            GetWindowRect(alert, &mut frame);
            *sizes.lock().unwrap() = (
                alert_shape(alert),
                [
                    ui.dpi as i32,
                    ui.margin,
                    ui.gap,
                    ui.row,
                    ui.bar,
                    ui.icon_column,
                    ui.text_width,
                    ui.body_height,
                    ui.link_height,
                ],
                frame,
            );
            press_escape(alert as usize, buttons);
        });
        sizes.into_inner().unwrap()
    }

    #[test]
    fn an_alert_moved_to_a_monitor_of_another_scale_takes_the_fonts_and_sizes_of_that_scale() {
        for_each_theme(|modern| {
            let mut wrong = Vec::new();
            for (from, to) in [(96, 144), (144, 96), (96, 192)] {
                let (shape, metrics, frame) = alert_at(modern, from, Some(to));
                let (made_shape, made_metrics, _) = alert_at(modern, to, None);
                let (_, _, before_frame) = alert_at(modern, from, None);
                if shape != made_shape {
                    wrong.push(format!(
                    "{from} -> {to} dpi: the controls are {shape:?}, an alert made at {to} dpi has {made_shape:?}"
                ));
                }
                if metrics != made_metrics {
                    wrong.push(format!(
                    "{from} -> {to} dpi: the alert is laid out with {metrics:?}, one made at {to} dpi with {made_metrics:?}"
                ));
                }
                let height = |frame: RECT| frame.bottom - frame.top;
                if (height(frame) > height(before_frame)) != (to > from) {
                    wrong.push(format!(
                        "{from} -> {to} dpi: the window is {} px high, it was {}",
                        height(frame),
                        height(before_frame)
                    ));
                }
            }
            assert!(wrong.is_empty(), "{} problems: {wrong:#?}", wrong.len());
        });
    }

    fn a_job(name: &str, state: crate::model::JobState, error: Option<&str>) -> crate::model::Job {
        crate::model::Job {
            id: "job".into(),
            request: crate::model::AddRequest::default(),
            name: name.into(),
            state,
            path: name.into(),
            downloaded: 0,
            total: None,
            speed: 0,
            eta: None,
            ranges: None,
            resumable: None,
            error: error.map(str::to_string),
            phase: String::new(),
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
        }
    }

    #[test]
    fn the_job_view_fits_its_buttons_when_a_download_fails_in_every_language() {
        for_each_theme(|modern| {
            use crate::model::JobState;

            let failed = a_job(
                "file.bin",
                JobState::Failed,
                Some("The source refused the request."),
            );
            let mut wrong = Vec::new();
            for info in crate::i18n::LANGUAGES.iter() {
                let case = cases()
                    .into_iter()
                    .find(|case| case.name == "job view")
                    .unwrap();
                let found = in_theme(info.code, modern, || {
                    let dialog = dialog(&case, false);
                    unsafe {
                        let mut snapshot = dialog.app().snapshot();
                        std::sync::Arc::make_mut(&mut snapshot.jobs).push(failed.clone());
                        let ui = &mut *dialog.raw;
                        let native::DialogKind::Progress(f) = &mut ui.kind else {
                            unreachable!()
                        };
                        f.ids = vec![failed.id.clone()];
                        native::refresh_job_view(
                            ui.hwnd,
                            ui.error,
                            f,
                            &snapshot,
                            &ui.app.paths().base_dir,
                        );
                        let (action, report) = (f.action, f.report);
                        assert_eq!(
                            native::text(action),
                            crate::i18n::ui("Yeniden dene", "Retry"),
                            "the first button offers the retry"
                        );
                        assert!(
                            shown(dialog.hwnd)
                                .iter()
                                .any(|control| control.hwnd == report),
                            "the report button is shown"
                        );
                        clipped(dialog.hwnd, (*dialog.raw).dpi)
                            .into_iter()
                            .chain(crowded(dialog.hwnd))
                            .collect::<Vec<_>>()
                    }
                });
                wrong.extend(
                    found
                        .into_iter()
                        .map(|problem| format!("{}: {problem}", info.code)),
                );
            }
            assert!(wrong.is_empty(), "{} problems: {wrong:#?}", wrong.len());
        });
    }

    /// The width of the window and the narrowest it may be.
    unsafe fn window_widths(hwnd: native::HWND) -> (i32, i32) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MINMAXINFO, WM_GETMINMAXINFO};
        let mut frame: RECT = zeroed();
        GetWindowRect(hwnd, &mut frame);
        let mut info: MINMAXINFO = zeroed();
        SendMessageW(
            hwnd,
            WM_GETMINMAXINFO,
            0,
            &mut info as *mut MINMAXINFO as isize,
        );
        (frame.right - frame.left, info.ptMinTrackSize.x)
    }

    #[test]
    fn a_label_that_shows_a_long_file_name_does_not_widen_the_window() {
        let long = "A very long file name that a source may well give to a download, with a                         part number, a quality and an extension [1080p] - part 3 of 12.mkv";
        assert!(long.len() > 80);
        // A job view opened for a download of `name`, fitted to what it shows.
        let opened = |name: &'static str| {
            let case = cases()
                .into_iter()
                .find(|case| case.name == "job view")
                .unwrap();
            HiddenDialog::seeded_by(
                |app| {
                    native::DialogKind::Progress(native::ProgressFields::new(vec![app
                        .snapshot()
                        .jobs[0]
                        .id
                        .clone()]))
                },
                case.width,
                case.height,
                |app| {
                    app.dispatch_result(crate::model::Action::Add {
                        request: crate::model::AddRequest {
                            url: "https://example.invalid/file.bin".into(),
                            filename: Some(name.into()),
                            start_at: Some(chrono::Utc::now().timestamp() + 3_600),
                            ..Default::default()
                        },
                    })
                    .unwrap();
                },
            )
        };
        for_each_theme(|modern| {
            let mut wrong = Vec::new();
            for code in ["en", "de"] {
                let found = in_theme(code, modern, || {
                    let short = opened("file.bin");
                    let dialog = opened(long);
                    unsafe {
                        let native::DialogKind::Progress(f) = dialog.kind() else {
                            unreachable!()
                        };
                        assert!(
                            native::text(f.summary).contains(long),
                            "the summary shows the file name"
                        );
                        let mut found = Vec::new();
                        let (before, after) =
                            (window_widths(short.hwnd), window_widths(dialog.hwnd));
                        if after != before {
                            found.push(format!(
                                "the window and its minimum went from {before:?} to {after:?}"
                            ));
                        }
                        found.extend(crowded(dialog.hwnd));
                        found
                    }
                });
                wrong.extend(
                    found
                        .into_iter()
                        .map(|problem| format!("{code}: {problem}")),
                );
            }
            assert!(wrong.is_empty(), "{} problems: {wrong:#?}", wrong.len());
        });
    }

    /// The largest scale up to 144 dpi at which the work area holds the whole
    /// window of `case`; none when it holds it at no scale above 96 dpi.
    unsafe fn largest_scale_the_screen_holds(window: native::HWND, case: &Case) -> Option<u32> {
        let work = native::work_area(window)?;
        let dpi = (96 * (work.right - work.left) / case.width)
            .min(96 * (work.bottom - work.top) / case.height)
            .min(144);
        (dpi > 96).then_some(dpi as u32)
    }

    #[test]
    fn a_dialog_that_changes_its_dpi_keeps_the_width_it_is_designed_for() {
        for_each_theme(|modern| {
            use windows_sys::Win32::UI::WindowsAndMessaging::WM_DPICHANGED;

            let (mut wrong, mut unchecked, mut checked) = (Vec::new(), Vec::new(), 0);
            for (code, name, dark) in [
                ("en", "site logins", false),
                ("en", "queues", false),
                ("de", "site logins", false),
                ("de", "queues", false),
                ("de", "queues", true),
            ] {
                let (found, scale) = in_theme(code, modern, || {
                    let case = cases().into_iter().find(|case| case.name == name).unwrap();
                    let dialog = dialog(&case, dark);
                    unsafe {
                        let before = window_widths(dialog.hwnd);
                        let mut frame: RECT = zeroed();
                        GetWindowRect(dialog.hwnd, &mut frame);

                        // The dialog as it stands on a monitor at the largest scale
                        // the screen holds it at.
                        let Some(dpi) = largest_scale_the_screen_holds(dialog.hwnd, &case) else {
                            return (Vec::new(), None);
                        };
                        at_dpi(&dialog, &case, dpi);
                        let ui = &mut *dialog.raw;
                        if ui.grown.get() != 0 {
                            return (
                                vec![format!(
                                    "{name}: the dialog is {} wider than designed before the change",
                                    ui.grown.get()
                                )],
                                Some(dpi),
                            );
                        }

                        // The monitor changes to 96 dpi: the system suggests the
                        // size of the design there.
                        let suggested = frame;
                        SendMessageW(
                            ui.hwnd,
                            WM_DPICHANGED,
                            (96 << 16) | 96,
                            &suggested as *const RECT as isize,
                        );
                        let after = window_widths(ui.hwnd);
                        let mut found = Vec::new();
                        if after != before || ui.grown.get() != 0 {
                            found.push(format!(
                            "{name} ({}) from {dpi} dpi: the window and its minimum went from {before:?} to {after:?}, {} wider",
                            if dark { "dark" } else { "light" },
                            ui.grown.get()
                        ));
                        }
                        (found, Some(dpi))
                    }
                });
                match scale {
                    Some(_) => checked += 1,
                    None => unchecked.push(format!("{code}: {name}")),
                }
                wrong.extend(
                    found
                        .into_iter()
                        .map(|problem| format!("{code}: {problem}")),
                );
            }
            if !unchecked.is_empty() {
                eprintln!(
                    "{}: the screen holds {} dialogs at no larger scale than 96 dpi: {unchecked:?}",
                    theme_name(modern),
                    unchecked.len()
                );
            }
            assert!(wrong.is_empty(), "{} problems: {wrong:#?}", wrong.len());
            assert!(
                checked > 0,
                "no dialog was checked: the screen holds none of them at a larger scale than 96 dpi"
            );
        });
    }

    /// A work area `height` high, wide enough for any dialog, for the windows
    /// of this thread.
    fn screen_of_height(height: i32) {
        native::WORK_AREA.with(|area| {
            area.set(Some(RECT {
                left: 0,
                top: 0,
                right: 3000,
                bottom: height,
            }))
        });
    }

    /// The size the system suggests for a dialog on the monitor it moved to.
    #[derive(Clone, Copy)]
    enum Suggested {
        /// The size of the dialog's design there, on a screen that holds it.
        Design,
        /// The old width at the new scale and the design's height, on a screen
        /// that holds it.
        OldWidth,
        /// The old size at the new scale, on a screen as short as the old one.
        OldSize,
    }

    /// A dialog on a monitor at `from` dpi whose screen is 3/4 of the height the
    /// dialog needs there, so that it scrolls and the scroll bar widens the
    /// window, after it moved to a monitor at 96 dpi with the size the system
    /// suggested: the window and its minimum width, and whether the page
    /// scrolls. The scale a dialog takes on a move is that of its window, which
    /// is 96 dpi for the windows of a test.
    unsafe fn moved_while_screen_bound(
        case: &Case,
        suggested: Suggested,
        from: u32,
    ) -> ((i32, i32), bool) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, WM_DPICHANGED,
        };
        screen_of_height(2000);
        let dialog = dialog(case, false);
        let mut design: RECT = zeroed();
        GetWindowRect(dialog.hwnd, &mut design);

        at_dpi(&dialog, case, from);
        let short = native::scale(case.height, from) * 3 / 4;
        screen_of_height(short);
        SetWindowPos(
            dialog.hwnd,
            null_mut(),
            0,
            0,
            native::scale(case.width, from),
            short,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let ui = &*dialog.raw;
        assert!(
            ui.scroll_range.get() > 0,
            "{}: the dialog is too short for its content",
            case.name
        );
        let mut bound: RECT = zeroed();
        GetWindowRect(dialog.hwnd, &mut bound);
        assert!(
            bound.right - bound.left > native::scale(case.width, from),
            "{}: the scroll bar widens the window",
            case.name
        );

        // The suggested size is the old size scaled to the nearest pixel.
        let at_96 = |extent: i32| (extent * 96 + from as i32 / 2) / from as i32;
        let suggested = match suggested {
            Suggested::Design => {
                screen_of_height(2000);
                design
            }
            Suggested::OldWidth => {
                screen_of_height(2000);
                RECT {
                    right: bound.left + at_96(bound.right - bound.left),
                    bottom: bound.top + design.bottom - design.top,
                    ..bound
                }
            }
            Suggested::OldSize => {
                screen_of_height(at_96(short));
                RECT {
                    right: bound.left + at_96(bound.right - bound.left),
                    bottom: bound.top + at_96(bound.bottom - bound.top),
                    ..bound
                }
            }
        };
        SendMessageW(
            dialog.hwnd,
            WM_DPICHANGED,
            (96 << 16) | 96,
            &suggested as *const RECT as isize,
        );
        (window_widths(dialog.hwnd), ui.scroll_range.get() > 0)
    }

    #[test]
    fn a_screen_bound_dialog_moved_to_a_monitor_where_it_fits_drops_the_scroll_bars_widening() {
        use windows_sys::Win32::UI::{
            HiDpi::GetSystemMetricsForDpi, WindowsAndMessaging::SM_CXVSCROLL,
        };
        for_each_theme(|modern| {
            let mut wrong = Vec::new();
            // Dialogs of one field, which a short screen makes scroll.
            for name in ["rename", "speed limit"] {
                let found = in_theme("en", modern, || {
                    let case = cases().into_iter().find(|case| case.name == name).unwrap();
                    let mut found = Vec::new();
                    unsafe {
                        screen_of_height(2000);
                        let designed = window_widths(dialog(&case, false).hwnd);
                        let bar = GetSystemMetricsForDpi(SM_CXVSCROLL, 96);

                        // Monitors at 125% and 150%: the old bar's width converts to
                        // 96 dpi only up to rounding.
                        for from in [120, 144] {
                            // The monitor holds the dialog: nothing scrolls, so the
                            // window is as wide as the design.
                            for suggested in [Suggested::Design, Suggested::OldWidth] {
                                let (after, scrolls) =
                                    moved_while_screen_bound(&case, suggested, from);
                                if after != designed || scrolls {
                                    found.push(format!(
                                        "{name}: moved from {from} dpi to a monitor that holds it, the window and its minimum went from {designed:?} to {after:?} and the page scrolls: {scrolls}"
                                    ));
                                }
                            }

                            // The monitor is as short as the screen was: the page still
                            // scrolls, so the bar's width stays.
                            let (after, scrolls) =
                                moved_while_screen_bound(&case, Suggested::OldSize, from);
                            let widened = (designed.0 + bar, designed.1 + bar);
                            if after != widened || !scrolls {
                                found.push(format!(
                                    "{name}: moved from {from} dpi to a monitor that is as short, the window and its minimum are {after:?}, not {widened:?}, and the page scrolls: {scrolls}"
                                ));
                            }
                        }
                    }
                    found
                });
                wrong.extend(found);
            }
            assert!(wrong.is_empty(), "{} problems: {wrong:#?}", wrong.len());
        });
    }
    #[test]
    fn a_dialog_widened_next_to_the_right_edge_of_the_screen_stays_on_it() {
        use windows_sys::Win32::{
            Graphics::Gdi::{
                GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
            },
            UI::WindowsAndMessaging::{
                GetDlgItem, SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
            },
        };

        in_language("en", || {
            let case = cases()
                .into_iter()
                .find(|case| case.name == "rename")
                .unwrap();
            let dialog = dialog(&case, false);
            unsafe {
                let mut monitor: MONITORINFO = zeroed();
                monitor.cbSize = size_of::<MONITORINFO>() as u32;
                GetMonitorInfoW(
                    MonitorFromWindow(dialog.hwnd, MONITOR_DEFAULTTONEAREST),
                    &mut monitor,
                );
                let work = monitor.rcWork;
                let mut frame: RECT = zeroed();
                GetWindowRect(dialog.hwnd, &mut frame);
                let width = frame.right - frame.left;
                SetWindowPos(
                    dialog.hwnd,
                    null_mut(),
                    work.right - width - 10,
                    frame.top,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );

                let cancel = GetDlgItem(dialog.hwnd, native::D_CANCEL);
                native::set_text(
                    cancel,
                    &"A very long label for the closing button ".repeat(3),
                );
                native::layout_dialog(&*dialog.raw);
                GetWindowRect(dialog.hwnd, &mut frame);
                assert!(frame.right - frame.left > width, "the window was widened");
                assert!(
                    frame.right <= work.right && frame.left >= work.left,
                    "the window is at x {}..{} on a work area of x {}..{}",
                    frame.left,
                    frame.right,
                    work.left,
                    work.right
                );
            }
        });
    }

    #[test]
    fn a_row_that_no_longer_fits_widens_the_dialog_and_one_that_fits_does_not() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MINMAXINFO, WM_GETMINMAXINFO};
        in_language("en", || {
            let case = cases()
                .into_iter()
                .find(|case| case.name == "rename")
                .unwrap();
            let dialog = dialog(&case, false);
            unsafe {
                let width = |dialog: &HiddenDialog| {
                    let (left, right) = client_span(dialog.hwnd);
                    right - left
                };
                let cancel = windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem(
                    dialog.hwnd,
                    native::D_CANCEL,
                );
                let before = width(&dialog);

                native::set_text(cancel, "Cancel the rename and close this window");
                native::layout_dialog(&*dialog.raw);
                assert_eq!(
                    width(&dialog),
                    before,
                    "a longer text that fits widens nothing"
                );
                assert_eq!((*dialog.raw).grown.get(), 0);

                native::set_text(
                    cancel,
                    &"A very long label for the closing button ".repeat(3),
                );
                native::layout_dialog(&*dialog.raw);
                let after = width(&dialog);
                assert!(
                    after > before,
                    "the client area went from {before} px to {after} px"
                );
                assert_eq!(
                    (*dialog.raw).grown.get(),
                    after - before,
                    "the window remembers by how much it was widened"
                );
                let problems: Vec<_> = clipped(dialog.hwnd, (*dialog.raw).dpi)
                    .into_iter()
                    .chain(crowded(dialog.hwnd))
                    .collect();
                assert!(problems.is_empty(), "{problems:?}");
                let (_, right) = client_span(dialog.hwnd);
                let closer = shown(dialog.hwnd)
                    .into_iter()
                    .find(|control| control.hwnd == cancel)
                    .unwrap();
                assert_eq!(
                    right - closer.rect.right,
                    native::DIALOG_MARGIN,
                    "the closing button stays at the trailing margin"
                );

                let mut info: MINMAXINFO = zeroed();
                SendMessageW(
                    dialog.hwnd,
                    WM_GETMINMAXINFO,
                    0,
                    &mut info as *mut MINMAXINFO as isize,
                );
                let mut frame: RECT = zeroed();
                GetWindowRect(dialog.hwnd, &mut frame);
                assert!(
                    info.ptMinTrackSize.x >= frame.right - frame.left,
                    "the window cannot be shrunk below the {} px its rows need, minimum {}",
                    frame.right - frame.left,
                    info.ptMinTrackSize.x
                );
            }
        });
    }

    /// The closing button of the rename dialog.
    unsafe fn cancel_of(dialog: &HiddenDialog) -> native::HWND {
        windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem(dialog.hwnd, native::D_CANCEL)
    }

    /// A text for the closing button that no row of the dialog has room for.
    fn long_text(times: usize) -> String {
        "A very long label for the closing button ".repeat(times)
    }

    /// The rename dialog with its closing button given `text`, placed by
    /// `place` (which gets the width of the window and answers where its
    /// left edge goes) on a screen whose first monitor is `work`: the
    /// window before and after the layout.
    fn widened(work: RECT, text: &str, place: impl FnOnce(i32) -> i32 + Send) -> (RECT, RECT) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
        };
        in_language("en", || {
            let case = cases()
                .into_iter()
                .find(|case| case.name == "rename")
                .unwrap();
            let dialog = dialog(&case, false);
            unsafe {
                native::WORK_AREA.with(|area| area.set(Some(work)));
                let mut before: RECT = zeroed();
                GetWindowRect(dialog.hwnd, &mut before);
                SetWindowPos(
                    dialog.hwnd,
                    null_mut(),
                    place(before.right - before.left),
                    before.top,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                GetWindowRect(dialog.hwnd, &mut before);
                native::set_text(cancel_of(&dialog), text);
                native::layout_dialog(&*dialog.raw);
                let mut after: RECT = zeroed();
                GetWindowRect(dialog.hwnd, &mut after);
                native::WORK_AREA.with(|area| area.set(None));
                (before, after)
            }
        })
    }

    #[test]
    fn a_dialog_is_moved_left_only_when_widening_it_pushes_it_off_its_monitor() {
        // Two monitors side by side, 0..1920 and 1920..3840: a window
        // belongs to the one it is nearest to.
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let text = long_text(2);

        let (before, after) = widened(work, &text, |_| 1500);
        assert!(before.right > work.right, "the window spans both monitors");
        assert!(after.right - after.left > before.right - before.left);
        assert_eq!(
            after.left, before.left,
            "a window that spans two monitors stays where it is"
        );

        let (before, after) = widened(work, &text, |_| -100);
        assert!(after.right - after.left > before.right - before.left);
        assert_eq!(
            after.left, -100,
            "a window that overhangs the left edge stays where it is"
        );

        let (before, after) = widened(work, &text, |width| work.right - width - 10);
        assert!(after.right - after.left > before.right - before.left);
        assert_eq!(
            after.right, work.right,
            "a window that would leave the monitor ends at its edge"
        );
    }

    #[test]
    fn a_label_squeezed_by_a_wider_button_keeps_the_width_of_its_text() {
        use windows_sys::Win32::{
            Graphics::Gdi::ScreenToClient,
            UI::WindowsAndMessaging::{MoveWindow, WS_CHILD},
        };
        in_language("en", || {
            let case = cases()
                .into_iter()
                .find(|case| case.name == "rename")
                .unwrap();
            let dialog = dialog(&case, false);
            unsafe {
                let ui = &*dialog.raw;
                let dpi = ui.dpi;
                let (gap, row) = (
                    native::scale(native::DIALOG_GAP, dpi),
                    native::scale(native::DIALOG_ROW, dpi),
                );
                let cancel = cancel_of(&dialog);
                let text = "Cancel the rename and close this window";
                let (cancel_text, _) = extent(cancel, text, DT_SINGLELINE, 0);
                let ok = shown(dialog.hwnd)
                    .into_iter()
                    .find(|control| control.id == native::RN_OK)
                    .unwrap();
                let cancel_now = shown(dialog.hwnd)
                    .into_iter()
                    .find(|control| control.hwnd == cancel)
                    .unwrap();
                let wanted = cancel_text + native::scale(native::BUTTON_TEXT_PADDING, dpi)
                    - (cancel_now.rect.right - cancel_now.rect.left);
                assert!(wanted > 0, "the closing button has to grow");

                // A one-line label in the row of the buttons, with room
                // for its text and half of what the button takes. Its id
                // sorts after the dialog's own labels, which the layout
                // places by order.
                let label = native::control(
                    dialog.hwnd,
                    "STATIC",
                    "Renaming",
                    WS_CHILD | WS_VISIBLE | native::SS_NOPREFIX,
                    0,
                    99_999,
                );
                native::apply_font(label, ui.font);
                let (needs, _) = extent(label, "Renaming", DT_SINGLELINE, 0);
                let mut corner = POINT {
                    x: ok.rect.left,
                    y: ok.rect.top,
                };
                ScreenToClient(dialog.hwnd, &mut corner);
                let margin = native::scale(native::DIALOG_MARGIN, dpi);
                let width = needs + wanted / 2;
                assert!(
                    margin + width + gap <= corner.x,
                    "the label stands left of the button"
                );
                MoveWindow(label, margin, corner.y, width, row, 1);

                native::set_text(cancel, text);
                native::layout_dialog(ui);
                let label = shown(dialog.hwnd)
                    .into_iter()
                    .find(|control| control.hwnd == label)
                    .unwrap();
                let now = label.rect.right - label.rect.left;
                assert!(
                    now < width,
                    "the label was squeezed from {width} px to {now} px"
                );
                let problems: Vec<_> = clipped(dialog.hwnd, ui.dpi)
                    .into_iter()
                    .chain(crowded(dialog.hwnd))
                    .collect();
                assert!(problems.is_empty(), "{problems:?}");
                assert!(now >= needs, "the label is {now} px wide, its text {needs}");
            }
        });
    }

    /// Gives the window the narrowest width it may be given, and returns
    /// its width, that narrowest width and what the rows have asked for.
    unsafe fn shrunk(dialog: &HiddenDialog) -> (i32, i32, i32) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER,
        };
        let mut frame: RECT = zeroed();
        GetWindowRect(dialog.hwnd, &mut frame);
        let (_, least) = window_widths(dialog.hwnd);
        SetWindowPos(
            dialog.hwnd,
            null_mut(),
            0,
            0,
            least,
            frame.bottom - frame.top,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let (width, least) = window_widths(dialog.hwnd);
        (width, least, (*dialog.raw).grown.get())
    }

    #[test]
    fn a_window_as_wide_as_its_monitor_asks_for_the_same_width_however_often_it_shrinks() {
        in_language("en", || {
            let case = cases()
                .into_iter()
                .find(|case| case.name == "rename")
                .unwrap();
            let dialog = dialog(&case, false);
            unsafe {
                let work = RECT {
                    left: 0,
                    top: 0,
                    right: 640,
                    bottom: 1040,
                };
                native::WORK_AREA.with(|area| area.set(Some(work)));
                native::set_text(cancel_of(&dialog), &long_text(4));
                native::layout_dialog(&*dialog.raw);
                let (width, _) = window_widths(dialog.hwnd);
                assert_eq!(
                    width,
                    work.right - work.left,
                    "the window fills the monitor"
                );
                let asked = (*dialog.raw).grown.get();
                for round in 1..=4 {
                    let (width, least, grown) = shrunk(&dialog);
                    assert_eq!(
                        width,
                        work.right - work.left,
                        "round {round}: widened again to the monitor's width"
                    );
                    assert!(
                        least <= width,
                        "round {round}: the window cannot be shrunk below {least} px, it is {width} px"
                    );
                    assert_eq!(grown, asked, "round {round}: what the rows ask for");
                }

                native::WORK_AREA.with(|area| area.set(None));
            }
        });
    }

    #[test]
    fn the_scroll_bar_does_not_widen_a_window_beyond_its_monitor() {
        in_language("en", || {
            let case = cases()
                .into_iter()
                .find(|case| case.name == "rename")
                .unwrap();
            let short = Case {
                height: case.height * 3 / 5,
                ..case
            };
            let dialog = dialog(&short, false);
            unsafe {
                let work = RECT {
                    left: 0,
                    top: 0,
                    right: 640,
                    bottom: 1040,
                };
                native::WORK_AREA.with(|area| area.set(Some(work)));
                native::set_text(cancel_of(&dialog), &long_text(4));
                native::layout_dialog(&*dialog.raw);
                assert!(
                    (*dialog.raw).scroll_range.get() > 0,
                    "the window is too short for its content"
                );
                let (width, least) = window_widths(dialog.hwnd);
                native::WORK_AREA.with(|area| area.set(None));
                assert!(
                    width <= work.right - work.left && least <= width,
                    "the window is {width} px and cannot be shrunk below {least} px on a work area {} px wide",
                    work.right - work.left
                );
            }
        });
    }

    #[test]
    fn a_widened_window_is_at_least_as_wide_as_its_minimum_at_several_scales_and_with_the_scroll_bar(
    ) {
        let work = RECT {
            left: 0,
            top: 0,
            right: 3000,
            bottom: 1040,
        };
        // The window, its minimum and whether the scroll bar shows, with
        // the closing button given the long text and `extra` more letters;
        // the window stays narrower than a small screen can show.
        let state = |dpi: u32, extra: usize, too_short: bool| {
            in_language("en", || {
                let rename = cases()
                    .into_iter()
                    .find(|case| case.name == "rename")
                    .unwrap();
                let case = Case {
                    height: if too_short {
                        rename.height * 3 / 5
                    } else {
                        rename.height
                    },
                    ..rename
                };
                let dialog = dialog(&case, false);
                unsafe {
                    native::WORK_AREA.with(|area| area.set(Some(work)));
                    if dpi != 96 {
                        at_dpi(&dialog, &case, dpi);
                    }
                    native::set_text(
                        cancel_of(&dialog),
                        &format!("{}{}", long_text(2), "i".repeat(extra)),
                    );
                    native::layout_dialog(&*dialog.raw);
                    let mut frame: RECT = zeroed();
                    GetWindowRect(dialog.hwnd, &mut frame);
                    let (least, _) = native::dialog_min_track(&*dialog.raw, dpi);
                    let bar = (*dialog.raw).scroll_range.get() > 0;
                    native::WORK_AREA.with(|area| area.set(None));
                    (frame.right - frame.left, least, bar)
                }
            })
        };
        let mut wrong = Vec::new();
        for dpi in [96, 120, 144] {
            for extra in 0..=4 {
                let (tall, tall_least, tall_bar) = state(dpi, extra, false);
                let (short, short_least, short_bar) = state(dpi, extra, true);
                let what = format!("{dpi} dpi, {extra} more letters");
                if tall_bar || !short_bar {
                    wrong.push(format!(
                        "{what}: the scroll bar shows: {tall_bar} / {short_bar}"
                    ));
                }
                for (name, width, least) in
                    [("tall", tall, tall_least), ("short", short, short_least)]
                {
                    if least > width {
                        wrong.push(format!(
                            "{what}, {name}: the window is {width} px, its minimum {least} px"
                        ));
                    }
                }
                // The scroll bar takes room, so the window grows by exactly
                // that much and no more.
                let bar = unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
                        windows_sys::Win32::UI::WindowsAndMessaging::SM_CXVSCROLL,
                    )
                };
                if dpi == 96 && short - tall != bar {
                    wrong.push(format!("{what}: the window is {tall} px, {short} px with the scroll bar of {bar} px"));
                }
            }
        }
        assert!(wrong.is_empty(), "{} problems: {wrong:#?}", wrong.len());
    }
}

#[test]
fn turning_clipboard_watching_on_announces_a_link_already_on_the_clipboard() {
    use super::link_on_watching_turned_on;
    use crate::model::Settings;

    let off = Settings {
        clipboard_watch: false,
        ..Settings::default()
    };
    let on = Settings {
        clipboard_watch: true,
        ..Settings::default()
    };
    let copied = || "https://media.example/clip.mp4".to_owned();
    let unread = || -> String { panic!("the clipboard is read only when watching turns on") };

    // The refresh that turns watching on runs while the window still shows it off.
    let mut announced = String::new();
    assert!(
        link_on_watching_turned_on(&off, &on, copied, &mut announced),
        "a link copied before watching was turned on"
    );
    assert!(
        !link_on_watching_turned_on(&off, &on, copied, &mut announced),
        "the same link when watching is turned on again"
    );
    let mut announced = String::new();
    assert!(
        !link_on_watching_turned_on(&off, &on, || "no link".to_owned(), &mut announced),
        "text without a link"
    );
    for (shown, next) in [(&on, &on), (&off, &off), (&on, &off)] {
        assert!(!link_on_watching_turned_on(
            shown,
            next,
            unread,
            &mut String::new()
        ));
    }
}

#[test]
fn paint_buffer_copies_pixels_for_ltr_and_rtl_and_handles_null_target() {
    use super::PaintBuffer;
    use std::ptr::null_mut;
    use windows_sys::Win32::{
        Foundation::RECT,
        Graphics::Gdi::{
            CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetPixel,
            ReleaseDC, SelectObject, SetLayout, LAYOUT_RTL,
        },
    };

    unsafe {
        let null_buf = PaintBuffer::new(
            null_mut(),
            RECT {
                left: 0,
                top: 0,
                right: 16,
                bottom: 16,
            },
        );
        assert!(null_buf.dc().is_null());
        drop(null_buf);

        let screen = GetDC(null_mut());
        assert!(!screen.is_null());
        for rtl in [false, true] {
            let target = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, 40, 40);
            let prev = SelectObject(target, bitmap);
            if rtl {
                SetLayout(target, LAYOUT_RTL);
            }
            let bg = RECT {
                left: 0,
                top: 0,
                right: 40,
                bottom: 40,
            };
            super::fill_colour(target, &bg, 0x0010_2030);
            let sub = RECT {
                left: 4,
                top: 8,
                right: 24,
                bottom: 28,
            };
            let first = RECT {
                right: 7,
                bottom: 10,
                ..sub
            };
            let last = RECT {
                left: 22,
                top: 24,
                ..sub
            };
            {
                let buf = PaintBuffer::new(target, sub);
                assert!(!buf.dc().is_null() && buf.dc() != target);
                super::fill_colour(buf.dc(), &sub, 0x0044_5566);
                super::fill_colour(buf.dc(), &first, 0x0077_8899);
                super::fill_colour(buf.dc(), &last, 0x00aa_bbcc);
            }
            let within = |area: &RECT, x: i32, y: i32| {
                (area.left..area.right).contains(&x) && (area.top..area.bottom).contains(&y)
            };
            for y in 0..40 {
                for x in 0..40 {
                    let expected = if within(&first, x, y) {
                        0x0077_8899
                    } else if within(&last, x, y) {
                        0x00aa_bbcc
                    } else if within(&sub, x, y) {
                        0x0044_5566
                    } else {
                        0x0010_2030
                    };
                    assert_eq!(GetPixel(target, x, y), expected, "rtl={rtl} at {x}, {y}");
                }
            }
            SelectObject(target, prev);
            DeleteObject(bitmap);
            DeleteDC(target);
        }
        ReleaseDC(null_mut(), screen);
    }
}

#[test]
fn update_status_writes_warning_once_without_flipping_through_counters() {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static WRITES: Cell<u32> = const { Cell::new(0) };
        static PREV_PROC: Cell<isize> = const { Cell::new(0) };
    }
    unsafe extern "system" fn count_settext(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_SETTEXT {
            WRITES.with(|count| count.set(count.get() + 1));
        }
        let proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
            std::mem::transmute(PREV_PROC.with(Cell::get));
        CallWindowProcW(Some(proc), hwnd, msg, wparam, lparam)
    }

    on_private_desktop(|| {
        with_common_controls_6(|| unsafe {
            register_test_classes();
            let root = std::env::temp_dir().join(format!(
                "ssdownload-status-flicker-{}",
                uuid::Uuid::new_v4()
            ));
            let app = App::open(crate::paths::AppPaths::new(root.clone()).unwrap()).unwrap();
            let mut settings = app.snapshot().settings;
            settings.theme = "modern".into();
            settings.onboarding_version = ONBOARDING_VERSION;
            settings.tour_seen = true;
            settings.global_hotkey = false;
            app.update_settings_quiet(settings).unwrap();
            let snapshot = app.snapshot();
            set_modern(true);
            let (raw, hwnd) = create_main_window(app, &snapshot, true).unwrap();
            KillTimer(hwnd, TIMER_REFRESH);
            (*raw).snapshot.warning = Some("Engine warning active".into());
            update_status(&*raw);
            assert_eq!(text((*raw).status), "Engine warning active");

            WRITES.with(|count| count.set(0));
            PREV_PROC.with(|prev| {
                prev.set(SetWindowLongPtrW(
                    (*raw).status,
                    GWLP_WNDPROC,
                    count_settext as *const () as isize,
                ));
            });
            update_status(&*raw);
            update_status(&*raw);
            SetWindowLongPtrW((*raw).status, GWLP_WNDPROC, PREV_PROC.with(Cell::get));
            assert_eq!(
                WRITES.with(Cell::get),
                0,
                "unchanged warning must not rewrite the status bar"
            );
            DestroyWindow(hwnd);
            drop(Box::from_raw(raw));
            let _ = std::fs::remove_dir_all(root);
        });
    });
}

#[test]
fn wm_paint_menu_paints_strip_without_invalidating_client_area() {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static REPAINTS: Cell<u32> = const { Cell::new(0) };
        static PREV_PROC: Cell<isize> = const { Cell::new(0) };
    }
    unsafe extern "system" fn count_repaints(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if matches!(msg, WM_NCPAINT | WM_ERASEBKGND | WM_PAINT) {
            REPAINTS.with(|count| count.set(count.get() + 1));
        }
        let proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
            std::mem::transmute(PREV_PROC.with(Cell::get));
        CallWindowProcW(Some(proc), hwnd, msg, wparam, lparam)
    }

    on_private_desktop(|| {
        with_common_controls_6(|| unsafe {
            register_test_classes();
            let root = std::env::temp_dir()
                .join(format!("ssdownload-menu-paint-{}", uuid::Uuid::new_v4()));
            let app = App::open(crate::paths::AppPaths::new(root.clone()).unwrap()).unwrap();
            let mut settings = app.snapshot().settings;
            settings.theme = "modern".into();
            settings.color_mode = "dark".into();
            settings.onboarding_version = ONBOARDING_VERSION;
            settings.tour_seen = true;
            settings.global_hotkey = false;
            app.update_settings_quiet(settings).unwrap();
            let snapshot = app.snapshot();
            set_modern(true);
            let (raw, hwnd) = create_main_window(app, &snapshot, true).unwrap();
            KillTimer(hwnd, TIMER_REFRESH);
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            pump_messages();
            ValidateRect(hwnd, null());
            let mut dirty: RECT = zeroed();
            assert_eq!(GetUpdateRect(hwnd, &mut dirty, 0), 0);

            // The strip loses its picture and gets it back.
            let bar = menu_strip(&*raw).expect("the menu bar is measured").bar;
            let foreign = 0x00ff_00ff;
            let foreign_pixels = || {
                let dc = GetWindowDC(hwnd);
                let middle = (bar.top + bar.bottom) / 2;
                let count = (bar.left..bar.right)
                    .filter(|&x| GetPixel(dc, x, middle) == foreign)
                    .count();
                ReleaseDC(hwnd, dc);
                count
            };
            let dc = GetWindowDC(hwnd);
            fill_colour(dc, &bar, foreign);
            ReleaseDC(hwnd, dc);
            assert!(foreign_pixels() > 0);

            REPAINTS.with(|count| count.set(0));
            PREV_PROC.with(|prev| {
                prev.set(SetWindowLongPtrW(
                    hwnd,
                    GWLP_WNDPROC,
                    count_repaints as *const () as isize,
                ));
            });
            SendMessageW(hwnd, WM_PAINT_MENU, 0, 0);
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, PREV_PROC.with(Cell::get));
            assert_eq!(foreign_pixels(), 0, "WM_PAINT_MENU paints the strip");
            assert_eq!(
                REPAINTS.with(Cell::get),
                0,
                "WM_PAINT_MENU must not repaint the frame or the client area"
            );
            assert_eq!(
                GetUpdateRect(hwnd, &mut dirty, 0),
                0,
                "WM_PAINT_MENU must not invalidate the main window client area"
            );
            DestroyWindow(hwnd);
            drop(Box::from_raw(raw));
            let _ = std::fs::remove_dir_all(root);
        });
    });
}

#[test]
fn progress_dialog_skips_redundant_bar_position_and_state_messages() {
    use super::*;
    use crate::model::JobState;
    use std::cell::Cell;

    thread_local! {
        static POS_CALLS: Cell<u32> = const { Cell::new(0) };
        static STATE_CALLS: Cell<u32> = const { Cell::new(0) };
        static PREV_BAR_PROC: Cell<isize> = const { Cell::new(0) };
    }
    unsafe extern "system" fn count_bar(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == PBM_SETPOS {
            POS_CALLS.with(|c| c.set(c.get() + 1));
        } else if msg == PBM_SETSTATE {
            STATE_CALLS.with(|c| c.set(c.get() + 1));
        }
        let proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
            std::mem::transmute(PREV_BAR_PROC.with(Cell::get));
        CallWindowProcW(Some(proc), hwnd, msg, wparam, lparam)
    }

    with_download_window(false, false, |bar, show| unsafe {
        show(JobState::Downloading);
        POS_CALLS.with(|c| c.set(0));
        STATE_CALLS.with(|c| c.set(0));
        PREV_BAR_PROC.with(|p| {
            p.set(SetWindowLongPtrW(
                bar,
                GWLP_WNDPROC,
                count_bar as *const () as isize,
            ));
        });
        show(JobState::Downloading);
        show(JobState::Downloading);
        assert_eq!(
            POS_CALLS.with(Cell::get),
            0,
            "unchanged progress must not resend PBM_SETPOS"
        );
        assert_eq!(
            STATE_CALLS.with(Cell::get),
            0,
            "unchanged state must not resend PBM_SETSTATE"
        );
        show(JobState::Failed);
        assert_eq!(
            STATE_CALLS.with(Cell::get),
            1,
            "state change sends PBM_SETSTATE once"
        );
        SetWindowLongPtrW(bar, GWLP_WNDPROC, PREV_BAR_PROC.with(Cell::get));
    });
}
