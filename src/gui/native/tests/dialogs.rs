//! What the dialogs do for the person in front of them: the keyboard, names for screen readers,
//! colours, waits and answers, on private desktops.

use super::super::*;
use super::main_window::{
    announced, in_each_theme, on_main_window, other_window, row_colours, run_until, small_files,
    thread_windows, when_shown, MainWindow,
};
use super::{
    add_kind, command, crawler_kind, events_kind, job_log_kind, job_windows, logins_kind,
    media_kind, mp4_and_ogg_analysis, on_private_desktop, progress_kind, pump_messages,
    queues_kind, rename_kind, rules_kind, sample_job, settings_kind, speed_kind, sync_kind, tick,
    tools_kind, with_common_controls_6, with_dialog, with_seeded_dialog, with_themed_dialog,
    wizard_kind, wizard_tools_kind, HiddenDialog,
};
use crate::model::CompletionCountdown;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, SetActiveWindow};

/// Runs `body` in English on a dialog of `kind` in each theme.
fn in_both_themes(
    kind: fn() -> DialogKind,
    width: i32,
    height: i32,
    body: impl Fn(&HiddenDialog, bool) + Sync,
) {
    for in_modern in [false, true] {
        let themed = move || {
            set_modern(in_modern);
            kind()
        };
        with_dialog(themed, width, height, |dialog| {
            crate::i18n::with_language("en", || body(dialog, in_modern))
        });
    }
}

/// The contrast ratio of two COLORREFs.
fn contrast(a: u32, b: u32) -> f64 {
    let luminance = |colour: u32| {
        let part = |shift: u32| {
            let value = f64::from((colour >> shift) & 0xff) / 255.0;
            if value <= 0.03928 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * part(0) + 0.7152 * part(8) + 0.0722 * part(16)
    };
    let (a, b) = (luminance(a) + 0.05, luminance(b) + 0.05);
    a.max(b) / a.min(b)
}

/// Shows a dialog as the active window.
unsafe fn show(dialog: &HiddenDialog) {
    ShowWindow(dialog.hwnd, SW_SHOW);
    SetActiveWindow(dialog.hwnd);
}

/// Whether keys reach a control of the dialog that can take them.
unsafe fn keyboard_works(dialog: &HiddenDialog) -> bool {
    let focus = GetFocus();
    !focus.is_null()
        && IsChild(dialog.hwnd, focus) != 0
        && IsWindowEnabled(focus) != 0
        && IsWindowVisible(focus) != 0
}

pub(super) fn job(id: &str, state: JobState, downloaded: u64) -> Job {
    Job {
        downloaded,
        total: Some(1000),
        ..sample_job(id, state)
    }
}

/// Refreshes a download window from `jobs`.
pub(super) unsafe fn refresh_with(dialog: &HiddenDialog, jobs: Vec<Job>) {
    let mut snapshot = dialog.app().snapshot();
    snapshot.jobs = std::sync::Arc::new(jobs);
    let DialogKind::Progress(f) = &mut (*dialog.raw).kind else {
        unreachable!()
    };
    let profile = &dialog.app().paths().base_dir;
    refresh_job_view(dialog.hwnd, (*dialog.raw).error, f, &snapshot, profile);
}

/// Whether `upper` stands above `lower` on the desktop.
unsafe fn stands_above(upper: HWND, lower: HWND) -> bool {
    let mut window = upper;
    while !window.is_null() {
        window = GetWindow(window, GW_HWNDNEXT);
        if window == lower {
            return true;
        }
    }
    false
}

/// What `window` paints when it is asked for its picture, as COLORREFs row by row.
unsafe fn printed(window: HWND) -> Vec<u32> {
    let mut client: RECT = zeroed();
    GetClientRect(window, &mut client);
    let screen = GetDC(null_mut());
    let dc = CreateCompatibleDC(screen);
    let bitmap = CreateCompatibleBitmap(screen, client.right, client.bottom);
    let previous = SelectObject(dc, bitmap as HGDIOBJ);
    SendMessageW(window, WM_PRINTCLIENT, dc as usize, PRF_CLIENT as LPARAM);
    let mut pixels = Vec::new();
    for y in 0..client.bottom {
        pixels.extend((0..client.right).map(|x| GetPixel(dc, x, y)));
    }
    SelectObject(dc, previous);
    DeleteObject(bitmap as HGDIOBJ);
    DeleteDC(dc);
    ReleaseDC(null_mut(), screen);
    pixels
}

#[test]
fn an_alert_opens_on_its_default_button_and_keeps_its_place_across_a_window_switch() {
    in_each_theme(|window| unsafe {
        let focused = Rc::new(RefCell::new(Vec::new()));
        let seen = focused.clone();
        when_shown(CLASS_ALERT, move |alert| {
            seen.borrow_mut().push(GetDlgCtrlID(GetFocus()));
            SetFocus(GetDlgItem(alert, IDYES));
            let other = other_window();
            SetActiveWindow(other);
            SetActiveWindow(alert);
            seen.borrow_mut().push(GetDlgCtrlID(GetFocus()));
            DestroyWindow(other);
            SendMessageW(alert, WM_COMMAND, IDNO as usize, 0);
        });
        message(
            window.hwnd,
            "Delete the download?",
            "SSDownload",
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        );
        assert_eq!(*focused.borrow(), [IDNO, IDYES]);
    });
}

#[test]
fn a_download_window_stays_behind_the_program_in_use_when_its_downloads_finish() {
    let kind = || DialogKind::Progress(ProgressFields::new(vec!["a".into(), "b".into()]));
    in_both_themes(kind, 640, 420, |dialog, in_modern| unsafe {
        let running = |id| job(id, JobState::Downloading, 10);
        let done = |id| job(id, JobState::Completed, 1000);
        ShowWindow(dialog.hwnd, SW_SHOW);
        refresh_with(dialog, vec![running("a"), running("b")]);
        let other = other_window();
        SetActiveWindow(other);
        for jobs in [
            vec![done("a"), running("b")],
            vec![done("a"), done("b")],
            vec![done("a"), done("b")],
        ] {
            refresh_with(dialog, jobs);
            assert_eq!(GetActiveWindow(), other, "modern {in_modern}");
            assert!(stands_above(other, dialog.hwnd), "modern {in_modern}");
        }
        DestroyWindow(other);
    });
}

#[test]
fn the_keyboard_stays_in_a_download_window_whose_button_goes_off() {
    let kind = || DialogKind::Progress(ProgressFields::new(vec!["a".into()]));
    in_both_themes(kind, 640, 420, |dialog, in_modern| unsafe {
        show(dialog);
        refresh_with(dialog, vec![job("a", JobState::Downloading, 10)]);
        let pause = GetDlgItem(dialog.hwnd, P_ACTION);
        SetFocus(pause);
        assert_eq!(GetFocus(), pause, "Pause has the keyboard");
        refresh_with(dialog, vec![job("a", JobState::Completed, 1000)]);
        assert!(keyboard_works(dialog), "modern {in_modern}");
    });
}

#[test]
fn the_keyboard_stays_in_the_queue_manager_when_the_countdown_ends() {
    in_both_themes(queues_kind, 760, 560, |dialog, in_modern| unsafe {
        show(dialog);
        let mut snapshot = dialog.app().snapshot();
        snapshot.completion_countdown = Some(CompletionCountdown {
            queue_id: "default".into(),
            deadline: 0,
            remaining_seconds: 30,
            action: CompletionAction::Notify,
        });
        let DialogKind::Queues(f) = dialog.kind() else {
            unreachable!()
        };
        refresh_completion_countdown(dialog.hwnd, f, &snapshot);
        let cancel = GetDlgItem(dialog.hwnd, Q_CANCEL_COMPLETION);
        SetFocus(cancel);
        assert_eq!(GetFocus(), cancel, "Cancel countdown has the keyboard");
        snapshot.completion_countdown = None;
        refresh_completion_countdown(dialog.hwnd, f, &snapshot);
        assert!(keyboard_works(dialog), "modern {in_modern}");
    });
}

#[test]
fn the_keyboard_stays_in_the_site_explorer_while_it_scans() {
    in_both_themes(crawler_kind, 640, 425, |dialog, in_modern| unsafe {
        show(dialog);
        let DialogKind::Crawler(f) = dialog.kind() else {
            unreachable!()
        };
        // Nothing listens there, so the scan ends by itself.
        set_text(f.url, "http://127.0.0.1:9/");
        let scan = GetDlgItem(dialog.hwnd, C_SCAN);
        SetFocus(scan);
        command(dialog, C_SCAN);
        assert_eq!(IsWindowEnabled(scan), 0, "the scan runs");
        assert!(keyboard_works(dialog), "modern {in_modern}");
    });
}

/// The fields of a shown dialog that a screen reader has no name for, by control id. A field that
/// goes by the error line counts as well: that is no name.
unsafe fn nameless_fields(dialog: &HiddenDialog) -> Vec<i32> {
    let error = dialog.error_line();
    set_text(error, "the error line");
    let mut nameless = Vec::new();
    let mut child = GetWindow(dialog.hwnd, GW_CHILD);
    while !child.is_null() {
        let style = GetWindowLongPtrW(child, GWL_STYLE) as u32;
        if style & (WS_TABSTOP | WS_VISIBLE) == WS_TABSTOP | WS_VISIBLE {
            let (name, _) = announced(child);
            if name.trim().is_empty() || name == "the error line" {
                nameless.push(GetDlgCtrlID(child));
            }
        }
        child = GetWindow(child, GW_HWNDNEXT);
    }
    set_text(error, "");
    nameless
}

/// A dialog's title and what opens it.
pub(super) type Opened = (&'static str, fn() -> DialogKind);

pub(super) fn every_dialog() -> [Opened; 17] {
    let simple = || settings_kind(UiMode::Simple);
    let advanced = || settings_kind(UiMode::Advanced);
    let playlist = || DialogKind::Progress(ProgressFields::new(vec!["a".into(), "b".into()]));
    let wizard = || wizard_kind(false);
    [
        ("New download", add_kind),
        ("Settings, basic", simple),
        ("Settings, advanced", advanced),
        ("Setup", wizard),
        ("Setup, media tools", wizard_tools_kind),
        ("Media tools", tools_kind),
        ("Queue manager", queues_kind),
        ("Folder rules", rules_kind),
        ("Site explorer", crawler_kind),
        ("Synchronization", sync_kind),
        ("Event log", events_kind),
        ("Job log", job_log_kind),
        ("Picker", media_kind),
        ("Speed limit", speed_kind),
        ("Rename", rename_kind),
        ("Site logins", logins_kind),
        ("Download", playlist),
    ]
}

/// Lays the dialog out with everything it can show.
pub(super) unsafe fn unfold(dialog: &HiddenDialog) {
    match &mut (*dialog.raw).kind {
        DialogKind::Media(f) => {
            show_media_form(f);
            f.advanced = true;
        }
        DialogKind::Add(f) => f.advanced = true,
        DialogKind::Progress(f) => toggle_job_details(dialog.hwnd, f),
        _ => {}
    }
    layout_dialog(&*dialog.raw);
}

#[test]
fn every_field_of_every_dialog_has_a_name_for_screen_readers() {
    let mut wrong: Vec<String> = Vec::new();
    for (title, kind) in every_dialog() {
        for in_modern in [false, true] {
            wrong.extend(on_private_desktop(|| {
                crate::i18n::with_language("en", || unsafe {
                    OleInitialize(null());
                    set_modern(in_modern);
                    let dialog = HiddenDialog::seeded(kind(), 760, 620, |_| {});
                    unfold(&dialog);
                    ShowWindow(dialog.hwnd, SW_SHOWNOACTIVATE);
                    let tabs = GetDlgItem(dialog.hwnd, S_TABS);
                    let pages = SendMessageW(tabs, TCM_GETITEMCOUNT, 0, 0).max(1) as usize;
                    let mut found = Vec::new();
                    for page in 0..pages {
                        dialog.show_tab(page);
                        let nameless = nameless_fields(&dialog);
                        if !nameless.is_empty() {
                            found.push(format!(
                                "{title}, modern {in_modern}, page {page}: {nameless:?}"
                            ));
                        }
                    }
                    drop(dialog);
                    OleUninitialize();
                    found
                })
            }));
        }
    }
    assert!(wrong.is_empty(), "fields without a name: {wrong:#?}");
}

#[test]
fn the_fields_of_settings_go_by_the_labels_beside_them() {
    for in_modern in [false, true] {
        on_private_desktop(|| {
            crate::i18n::with_language("en", || unsafe {
                OleInitialize(null());
                set_modern(in_modern);
                let dialog =
                    HiddenDialog::seeded(settings_kind(UiMode::Advanced), 760, 620, |_| {});
                ShowWindow(dialog.hwnd, SW_SHOWNOACTIVATE);
                let DialogKind::Settings(f) = dialog.kind() else {
                    unreachable!()
                };
                for (field, label) in [
                    (f.ui_mode, "Interface level"),
                    (f.ui_language, "Interface language"),
                    (f.dir, "Default download folder"),
                    (f.color_mode, "Color mode"),
                    (f.theme, "Theme"),
                ] {
                    let (name, _) = announced(field);
                    assert!(
                        name.starts_with(label),
                        "modern {in_modern}: {label} is announced as {name:?}"
                    );
                }
                drop(dialog);
                OleUninitialize();
            })
        });
    }
}

#[test]
fn the_scroll_bar_of_a_dark_classic_list_shows_as_soon_as_the_list_does() {
    with_themed_dialog(true, crawler_kind, 640, 425, |dialog| unsafe {
        let DialogKind::Crawler(f) = dialog.kind() else {
            unreachable!()
        };
        for row in 0..200 {
            let row = wide(&format!("https://site.example/{row}"));
            SendMessageW(f.list, LB_ADDSTRING, 0, row.as_ptr() as LPARAM);
        }
        ShowWindow(dialog.hwnd, SW_SHOWNOACTIVATE);
        pump_messages();
        let mut bar: SCROLLBARINFO = zeroed();
        bar.cbSize = size_of::<SCROLLBARINFO>() as u32;
        assert_ne!(GetScrollBarInfo(f.list, OBJID_VSCROLL, &mut bar), 0);
        let area = bar.rcScrollBar;
        assert!(area.bottom - area.top > 50, "the list scrolls");
        let mut window: RECT = zeroed();
        GetWindowRect(f.list, &mut window);
        let x = (area.left + area.right) / 2 - window.left;
        let dc = GetWindowDC(f.list);
        let colours: BTreeSet<u32> = (area.top..area.bottom)
            .map(|y| GetPixel(dc, x, y - window.top))
            .collect();
        ReleaseDC(f.list, dc);
        // Its arrows and its thumb stand out from its track.
        assert!(colours.len() > 1, "one flat strip of {colours:x?}");
    });
}

#[test]
fn a_playlist_scrolled_by_the_reader_stays_there_while_it_downloads() {
    let kind = || {
        let ids = (0..60).map(|index| format!("item {index}")).collect();
        DialogKind::Progress(ProgressFields::new(ids))
    };
    in_both_themes(kind, 640, 420, |dialog, in_modern| unsafe {
        let at = |downloaded| {
            (0..60)
                .map(|index| job(&format!("item {index}"), JobState::Downloading, downloaded))
                .collect::<Vec<Job>>()
        };
        ShowWindow(dialog.hwnd, SW_SHOWNOACTIVATE);
        refresh_with(dialog, at(10));
        let list = GetDlgItem(dialog.hwnd, P_LIST);
        SendMessageW(list, LB_SETTOPINDEX, 30, 0);
        let row = SendMessageW(list, LB_GETTOPINDEX, 0, 0);
        assert!(row > 0, "the list scrolls");
        refresh_with(dialog, at(500));
        assert_eq!(
            SendMessageW(list, LB_GETTOPINDEX, 0, 0),
            row,
            "modern {in_modern}: the rows in view stay"
        );
        assert_eq!(SendMessageW(list, LB_GETCURSEL, 0, 0), 0, "and the row");
    });
}

#[test]
fn saving_site_logins_keeps_the_one_typed_and_not_added() {
    in_both_themes(logins_kind, 640, 425, |dialog, in_modern| unsafe {
        let DialogKind::Logins(f) = dialog.kind() else {
            unreachable!()
        };
        // An entry that is not valid keeps the dialog open and says why.
        set_text(f.host, "not a host");
        set_text(f.user, "reader");
        set_text(f.pass, "secret");
        command(dialog, L_SAVE);
        assert!(dialog.is_open(), "modern {in_modern}: the entry is wrong");
        assert!(!text(dialog.error_line()).is_empty());
        set_text(f.host, "files.example");
        command(dialog, L_SAVE);
        assert!(!dialog.is_open(), "modern {in_modern}: the entry is saved");
        let logins = dialog.app().snapshot().settings.site_logins;
        let hosts: Vec<_> = logins
            .iter()
            .map(|login| (login.host.as_str(), login.username.as_str()))
            .collect();
        assert_eq!(hosts, [("files.example", "reader")], "modern {in_modern}");
        assert!(!logins[0].password.is_empty(), "with its password");
    });
}

#[test]
fn a_saved_proxy_password_stays_only_with_its_address_and_user_name() {
    let saved = crate::model::ProxySettings {
        mode: "manual".into(),
        url: "http://a.example:8080".into(),
        username: "me".into(),
        password: crate::secure::seal("secret".into()).unwrap(),
    };
    let stored = saved.clone();
    let kind = move || {
        let mut kind = settings_kind(UiMode::Advanced);
        if let DialogKind::Settings(f) = &mut kind {
            f.value.proxy = stored.clone();
        }
        kind
    };
    let height = settings_logical_height(modern(), false) + SETTINGS_FRAME;
    with_dialog(kind, settings_width(), height, |dialog| unsafe {
        let DialogKind::Settings(f) = dialog.kind() else {
            unreachable!()
        };
        set_text(f.dir, &std::env::temp_dir().to_string_lossy());
        let password = |url: &str, user: &str, typed: &str| {
            set_text(f.proxy_url, url);
            set_text(f.proxy_user, user);
            set_text(f.proxy_pass, typed);
            let settings = collect_settings(f).map_err(|(error, field)| {
                assert!(!error.is_empty());
                field
            });
            settings.map(|settings| settings.proxy.password)
        };
        assert_eq!(password(&saved.url, "me", ""), Ok(saved.password.clone()));
        for (url, user) in [("http://b.example:8080", "me"), (&saved.url, "you")] {
            assert_eq!(password(url, user, ""), Err(f.proxy_pass), "{url} {user}");
        }
        assert_eq!(password(&saved.url, "", ""), Ok(String::new()));
        // The address stays for later while no proxy is used, and so does the rule.
        combo_select(f.proxy_mode, 1);
        assert_eq!(password(&saved.url, "you", ""), Err(f.proxy_pass));
        assert_eq!(password(&saved.url, "me", ""), Ok(saved.password.clone()));
        combo_select(f.proxy_mode, 2);
        let typed = password("http://b.example:8080", "me", "other").unwrap();
        assert_eq!(crate::secure::unseal(&typed).unwrap(), "other");
    });
}

/// Loads an analysis with two qualities into a picker.
unsafe fn load_analysis(dialog: &HiddenDialog) {
    load(dialog, &mp4_and_ogg_analysis());
}

/// Loads an analysis with H.264, VP9, AV1, AAC and Opus into a picker set to MP4.
unsafe fn load_mixed_codecs(dialog: &HiddenDialog) {
    load(dialog, &crate::media::mixed_codec_analysis());
}

unsafe fn load(dialog: &HiddenDialog, info: &MediaInfo) {
    let DialogKind::Media(f) = &mut (*dialog.raw).kind else {
        unreachable!()
    };
    show_media_form(f);
    populate_media(dialog.hwnd, f, info, "");
    f.populated = true;
    layout_dialog(&*dialog.raw);
}

/// Selects `index` in the picker's list `id` the way a user does.
unsafe fn pick(dialog: &HiddenDialog, id: i32, index: usize) {
    combo_select(GetDlgItem(dialog.hwnd, id), index as i32);
    let changed = (CBN_SELCHANGE as usize) << 16 | id as usize;
    SendMessageW(dialog.hwnd, WM_COMMAND, changed, 0);
}

unsafe fn selected_text(combo: HWND) -> String {
    let index = combo_index(combo) as usize;
    let length = SendMessageW(combo, CB_GETLBTEXTLEN, index, 0) as usize;
    let mut buffer = vec![0u16; length + 1];
    SendMessageW(combo, CB_GETLBTEXT, index, buffer.as_mut_ptr() as isize);
    String::from_utf16_lossy(&buffer[..length])
}

/// The picker's fields, and the row of the format `id` in its quality list.
unsafe fn picker<'a>(dialog: &'a HiddenDialog, id: &str) -> (&'a MediaFields, usize) {
    let DialogKind::Media(f) = dialog.kind() else {
        unreachable!()
    };
    let row = f
        .video_formats
        .iter()
        .position(|format| format.as_ref().is_some_and(|format| format.id == id));
    (f, row.unwrap())
}

unsafe fn asked_for(dialog: &HiddenDialog, f: &MediaFields) -> AddRequest {
    media_request(dialog.hwnd, dialog.error_line(), dialog.app(), f).unwrap()
}

const SAVED_AS_MKV: &str = "Saved as MKV";

#[test]
fn every_quality_the_picker_lists_shows_the_container_it_is_saved_in() {
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        load_mixed_codecs(dialog);
        let DialogKind::Media(f) = dialog.kind() else {
            unreachable!()
        };
        // Up and down the list, so that every quality follows one of each kind.
        let rows = 0..f.video_formats.len();
        for row in rows.clone().chain(rows.rev()) {
            pick(dialog, M_FORMAT, row);
            let label = selected_text(f.format);
            let context = format!("modern {in_modern}: {label}");
            let vp9 = f.video_formats[row]
                .as_ref()
                .is_some_and(|format| format.video_codec.as_deref() == Some("vp9"));
            let container = if vp9 { "mkv" } else { "mp4" };
            assert_eq!(label.contains("MKV only"), vp9, "{context}");
            let output = selected_text(f.kind);
            assert_eq!(output, format!("{} video", container.to_uppercase()));
            assert_eq!(text(f.name), format!("Film.{container}"), "{context}");
            assert_eq!(text(f.size).contains(SAVED_AS_MKV), vp9, "{context}");
            let request = asked_for(dialog, f);
            assert_eq!(request.container.as_deref(), Some(container), "{context}");
            assert_eq!(
                request.filename.as_deref(),
                Some(format!("Film.{container}").as_str()),
                "{context}"
            );
            assert!(!crate::media::needs_mkv(&request, &f.info), "{context}");
            assert!(
                !crate::media::selected_formats(&request, &f.info).is_empty(),
                "{context}"
            );
        }
    });
}

thread_local! {
    /// The windows whose text a screen reader was told of.
    static ALERTS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "system" fn keep_alert(
    _: HWINEVENTHOOK,
    _: u32,
    hwnd: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    ALERTS.with_borrow_mut(|alerts| alerts.push(hwnd));
}

#[test]
fn picking_mp4_for_a_quality_it_cannot_hold_keeps_mkv_and_says_why() {
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        load_mixed_codecs(dialog);
        let (f, vp9) = picker(dialog, "313");
        let (_, avc) = picker(dialog, "137");
        let shown = || (selected_text(f.kind), text(f.size).contains(SAVED_AS_MKV));
        let hook = SetWinEventHook(
            EVENT_SYSTEM_ALERT,
            EVENT_SYSTEM_ALERT,
            GetModuleHandleW(null()),
            Some(keep_alert),
            GetCurrentProcessId(),
            GetCurrentThreadId(),
            WINEVENT_INCONTEXT,
        );
        assert!(!hook.is_null());
        // How often the reason was read out since the last call.
        let read_out = || {
            ALERTS
                .take()
                .into_iter()
                .filter(|window| *window == f.size)
                .count()
        };
        read_out();
        pick(dialog, M_FORMAT, vp9);
        assert_eq!(shown(), ("MKV video".into(), true));
        assert_eq!(read_out(), 1, "modern {in_modern}");
        pick(dialog, M_KIND, 0);
        assert_eq!(shown(), ("MKV video".into(), true), "modern {in_modern}");
        assert_eq!(read_out(), 1, "modern {in_modern}");
        // Closing the list or leaving it is not a choice.
        for code in [CBN_CLOSEUP, CBN_KILLFOCUS] {
            let notice = (code as usize) << 16 | M_KIND as usize;
            SendMessageW(dialog.hwnd, WM_COMMAND, notice, 0);
        }
        assert_eq!(read_out(), 0, "modern {in_modern}");
        pick(dialog, M_FORMAT, avc);
        assert_eq!(shown(), ("MP4 video".into(), false));

        // MKV the user picked stays for every quality.
        pick(dialog, M_KIND, 1);
        for row in [vp9, avc, 0] {
            pick(dialog, M_FORMAT, row);
            assert_eq!(shown(), ("MKV video".into(), false));
            assert_eq!(text(f.name), "Film.mkv");
        }
        assert_eq!(read_out(), 0, "modern {in_modern}");
        UnhookWinEvent(hook);
    });
}

#[test]
fn an_opus_track_moves_an_mp4_video_to_mkv_and_back() {
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        load_mixed_codecs(dialog);
        let (f, avc) = picker(dialog, "137");
        pick(dialog, M_FORMAT, avc);
        let track = |id: &str| f.audio_values.iter().position(|value| value.id == id);
        let select = |id: &str, selected: usize| {
            SendMessageW(
                f.audio_tracks,
                LB_SETSEL,
                selected,
                track(id).unwrap() as isize,
            );
            let changed = (LBN_SELCHANGE as usize) << 16 | ID_MEDIA_AUDIO_TRACKS as usize;
            SendMessageW(dialog.hwnd, WM_COMMAND, changed, 0);
            asked_for(dialog, f).container
        };
        assert_eq!(select("251", 1).as_deref(), Some("mkv"), "{in_modern}");
        assert!(text(f.size).contains(SAVED_AS_MKV), "{in_modern}");
        assert_eq!(select("140", 1).as_deref(), Some("mkv"), "{in_modern}");
        assert_eq!(select("251", 0).as_deref(), Some("mp4"), "{in_modern}");
    });
}

#[test]
fn a_playlist_keeps_mp4_for_a_quality_that_only_limits_its_height() {
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        load_mixed_codecs(dialog);
        let (f, vp9) = picker(dialog, "313");
        pick(dialog, M_FORMAT, vp9);
        set_text(f.playlist_items, "1-3");
        assert_eq!(selected_text(f.kind), "MP4 video", "modern {in_modern}");
        let request = asked_for(dialog, f);
        assert_eq!(request.container.as_deref(), Some("mp4"));
        assert_eq!(request.max_height, Some(2160));
        set_text(f.playlist_items, "");
        assert_eq!(selected_text(f.kind), "MKV video", "modern {in_modern}");
    });
}

#[test]
fn mkv_that_took_the_place_of_mp4_is_not_the_container_of_the_next_video() {
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        load_mixed_codecs(dialog);
        let DialogKind::Media(f) = &mut (*dialog.raw).kind else {
            unreachable!()
        };
        f.host = "video.example".into();
        set_check(f.remember, true);
        let (f, vp9) = picker(dialog, "313");
        let remembered = || {
            let request = asked_for(dialog, f);
            assert_eq!(request.container.as_deref(), Some("mkv"));
            keep_media_choice(dialog.hwnd, dialog.app(), f, &request);
            let settings = dialog.app().snapshot().settings;
            let site = &settings.site_media_defaults[0];
            assert_eq!(site.host, "video.example");
            assert_eq!(site.container, settings.last_video_container);
            settings.last_video_container
        };
        pick(dialog, M_FORMAT, vp9);
        assert_eq!(remembered(), "mp4", "modern {in_modern}");
        pick(dialog, M_KIND, 1);
        assert_eq!(remembered(), "mkv", "modern {in_modern}");
    });
}

#[test]
fn a_remembered_mp4_choice_is_queued_by_itself_only_for_a_video_mp4_can_hold() {
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        let mut only_vp9 = crate::media::mixed_codec_analysis();
        only_vp9
            .formats
            .retain(|format| ["251", "313"].contains(&format.id.as_str()));
        for (info, output, queued) in [
            (only_vp9, "MKV video", false),
            (crate::media::mixed_codec_analysis(), "MP4 video", true),
        ] {
            let DialogKind::Media(f) = &mut (*dialog.raw).kind else {
                unreachable!()
            };
            f.auto_queue = true;
            f.populated = false;
            combo_select(f.kind, 0);
            let mut snapshot = dialog.app().snapshot();
            snapshot.media = Some(info);
            f.inspect_generation = snapshot.inspect_generation;
            refresh_media(&*dialog.raw, f, &snapshot);
            assert_eq!(selected_text(f.kind), output, "modern {in_modern}");
            let mut posted: MSG = zeroed();
            let found = PeekMessageW(&mut posted, dialog.hwnd, WM_COMMAND, WM_COMMAND, PM_REMOVE)
                != 0
                && posted.wParam == M_QUEUE as usize;
            assert_eq!(found, queued, "modern {in_modern}: {output}");
        }
    });
}

#[test]
fn a_subtitle_typed_in_the_picker_and_not_added_is_part_of_the_download() {
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        load_analysis(dialog);
        let DialogKind::Media(f) = dialog.kind() else {
            unreachable!()
        };
        // A name that is refused keeps the picker open, with the subtitle on its list.
        set_text(f.name, "a/b");
        set_text(f.external_url, "https://files.example/subtitle.vtt");
        set_text(f.external_language, "en");
        command(dialog, M_QUEUE);
        assert!(dialog.is_open(), "modern {in_modern}");
        let DialogKind::Media(f) = dialog.kind() else {
            unreachable!()
        };
        let urls: Vec<_> = f.external_values.iter().map(|value| &value.url).collect();
        assert_eq!(
            urls,
            ["https://files.example/subtitle.vtt"],
            "modern {in_modern}"
        );
    });
}

/// The subtitle a page hands over with its video.
fn page_subtitle() -> ExternalSubtitle {
    ExternalSubtitle {
        url: "https://files.example/page.vtt".into(),
        language: "en".into(),
        label: "English".into(),
        kind: "subtitles".into(),
        ..ExternalSubtitle::default()
    }
}

/// An analysis with embedded subtitles in `languages`.
fn with_embedded_subtitles(languages: &[&str]) -> MediaInfo {
    let mut info = crate::media::mixed_codec_analysis();
    info.subtitle_tracks = languages
        .iter()
        .map(|language| SubtitleTrack {
            language: language.to_string(),
            automatic: false,
        })
        .collect();
    info
}

/// Loads `info` into a picker that `prepare` set up, at a quality the analysis lists.
unsafe fn load_prepared<'a>(
    dialog: &'a HiddenDialog,
    info: &MediaInfo,
    prepare: impl FnOnce(&mut MediaFields),
) -> &'a MediaFields {
    let DialogKind::Media(f) = &mut (*dialog.raw).kind else {
        unreachable!()
    };
    prepare(f);
    load(dialog, info);
    let (f, avc) = picker(dialog, "137");
    pick(dialog, M_FORMAT, avc);
    f
}

/// Selects or clears the row `index` of a list that takes several, as a click does.
unsafe fn mark(list: HWND, index: usize, selected: bool) {
    SendMessageW(list, LB_SETSEL, selected as usize, index as isize);
}

/// The embedded languages and the external addresses of the request the picker makes, which the
/// download has to accept. `None` when the picker refuses it.
unsafe fn subtitles_asked_for(
    dialog: &HiddenDialog,
    f: &MediaFields,
) -> Option<(Vec<String>, Vec<String>)> {
    let request = media_request(dialog.hwnd, dialog.error_line(), dialog.app(), f)?;
    crate::media::validate_options(&request).unwrap();
    assert!(!crate::media::selected_formats(&request, &f.info).is_empty());
    let tracks = request.subtitle_tracks.into_iter();
    let embedded = request
        .subtitle_languages
        .into_iter()
        .chain(tracks.map(|track| track.language));
    let external = request.external_subtitles.into_iter();
    Some((
        embedded.collect(),
        external.map(|value| value.url).collect(),
    ))
}

/// What `subtitles_asked_for` answers for these subtitles.
fn subtitles(embedded: &[&str], external: &[&str]) -> Option<(Vec<String>, Vec<String>)> {
    let owned = |values: &[&str]| values.iter().map(|value| value.to_string()).collect();
    Some((owned(embedded), owned(external)))
}

#[test]
fn the_subtitles_the_picker_selects_by_itself_are_a_download_it_accepts() {
    const PAGE: &str = "https://files.example/page.vtt";
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        let both: &[&str] = &["en", "tr"];
        // The embedded languages, whether the page hands a subtitle over, whether the last video
        // was taken without subtitles, the language asked for before, and what is downloaded.
        for (embedded, page, none, asked, expected) in [
            (both, true, false, None, subtitles(&[], &[PAGE])),
            (both, true, true, None, subtitles(&[], &[PAGE])),
            (&[], true, false, None, subtitles(&[], &[PAGE])),
            (both, false, false, None, subtitles(&["en"], &[])),
            (both, false, false, Some("tr"), subtitles(&["tr"], &[])),
            (both, false, true, None, subtitles(&[], &[])),
            (&[], false, false, None, subtitles(&[], &[])),
        ] {
            let f = load_prepared(dialog, &with_embedded_subtitles(embedded), |f| {
                f.external_values = page.then(page_subtitle).into_iter().collect();
                f.subtitle_none = none;
                f.base.subtitle_tracks = asked
                    .map(|language: &str| SubtitleSelection {
                        language: language.into(),
                        automatic: false,
                    })
                    .into_iter()
                    .collect();
            });
            assert_eq!(
                subtitles_asked_for(dialog, f),
                expected,
                "modern {in_modern}: {embedded:?}, page {page}, none {none}, asked {asked:?}: {}",
                text(dialog.error_line())
            );
        }
    });
}

#[test]
fn an_external_subtitle_the_user_adds_takes_the_place_of_the_preselected_one_only() {
    const ADDED: &str = "https://files.example/added.vtt";
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        let info = with_embedded_subtitles(&["en", "tr"]);
        let add = |picked: Option<usize>| {
            let f = load_prepared(dialog, &info, |f| f.external_values.clear());
            if let Some(index) = picked {
                mark(f.subtitles, 0, false);
                mark(f.subtitles, index, true);
            }
            set_text(f.external_url, ADDED);
            set_text(f.external_language, "de");
            command(dialog, ID_MEDIA_EXTERNAL_ADD);
            f
        };
        let f = add(None);
        assert_eq!(
            subtitles_asked_for(dialog, f),
            subtitles(&[], &[ADDED]),
            "modern {in_modern}"
        );
        // A subtitle the user picked stays selected, and the refusal says what to clear.
        let f = add(Some(1));
        assert_eq!(selected_list_indexes(f.subtitles), [1], "{in_modern}");
        assert_eq!(subtitles_asked_for(dialog, f), None, "modern {in_modern}");
        let refusal = text(dialog.error_line());
        assert!(
            refusal.contains("Clear the embedded") && refusal.contains("remove the external"),
            "modern {in_modern}: {refusal}"
        );
        SendMessageW(f.external_list, LB_SETCURSEL, 0, 0);
        command(dialog, ID_MEDIA_EXTERNAL_REMOVE);
        assert_eq!(
            subtitles_asked_for(dialog, f),
            subtitles(&["tr"], &[]),
            "modern {in_modern}"
        );
    });
}

#[test]
fn a_playlist_takes_the_embedded_subtitle_whatever_the_page_handed_over() {
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        let f = load_prepared(dialog, &with_embedded_subtitles(&["en", "tr"]), |f| {
            f.external_values = vec![page_subtitle()];
        });
        mark(f.subtitles, 1, true);
        set_text(f.playlist_items, "1-3");
        assert_eq!(
            subtitles_asked_for(dialog, f),
            subtitles(&["tr"], &[]),
            "modern {in_modern}: {}",
            text(dialog.error_line())
        );
    });
}

#[test]
fn an_external_subtitle_is_listed_by_its_language_and_its_label_or_address() {
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        let f = load_prepared(dialog, &with_embedded_subtitles(&[]), |f| {
            f.external_values = vec![page_subtitle()];
        });
        set_text(f.external_url, "https://files.example/added.vtt");
        set_text(f.external_language, "de");
        command(dialog, ID_MEDIA_EXTERNAL_ADD);
        let row = |index: usize| {
            let length = SendMessageW(f.external_list, LB_GETTEXTLEN, index, 0) as usize;
            let mut buffer = vec![0u16; length + 1];
            SendMessageW(
                f.external_list,
                LB_GETTEXT,
                index,
                buffer.as_mut_ptr() as isize,
            );
            String::from_utf16_lossy(&buffer[..length])
        };
        assert_eq!(
            [row(0), row(1)],
            ["en · English", "de · https://files.example/added.vtt"],
            "modern {in_modern}"
        );
    });
}

#[test]
fn the_preselected_subtitle_comes_back_once_the_added_ones_are_removed() {
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        let info = with_embedded_subtitles(&["en", "tr"]);
        let add = |f: &MediaFields, name: &str| {
            set_text(f.external_url, &format!("https://files.example/{name}.vtt"));
            set_text(f.external_language, "de");
            command(dialog, ID_MEDIA_EXTERNAL_ADD);
        };
        let remove = |f: &MediaFields| {
            SendMessageW(f.external_list, LB_SETCURSEL, 0, 0);
            command(dialog, ID_MEDIA_EXTERNAL_REMOVE);
        };
        // What is selected when the user adds a subtitle and removes it, and the memory after.
        for (selected, none) in [(Some(0), false), (Some(1), false), (None, true)] {
            dialog.app().set_subtitle_none(false);
            let f = load_prepared(dialog, &info, |_| {});
            mark(f.subtitles, 0, selected == Some(0));
            mark(f.subtitles, 1, selected == Some(1));
            add(f, "added");
            remove(f);
            let left: Vec<usize> = selected.into_iter().collect();
            assert_eq!(selected_list_indexes(f.subtitles), left, "{in_modern}");
            let request = asked_for(dialog, f);
            keep_media_choice(dialog.hwnd, dialog.app(), f, &request);
            assert_eq!(
                dialog.app().subtitle_none(),
                none,
                "modern {in_modern}: {selected:?}"
            );
        }
        // One of two leaves the other in the download.
        let f = load_prepared(dialog, &info, |_| {});
        add(f, "first");
        add(f, "second");
        remove(f);
        let second = "https://files.example/second.vtt";
        assert_eq!(subtitles_asked_for(dialog, f), subtitles(&[], &[second]));
        remove(f);
        assert_eq!(subtitles_asked_for(dialog, f), subtitles(&["en"], &[]));
        // Added before the analysis loaded, so that nothing was preselected beside it.
        let DialogKind::Media(f) = &mut (*dialog.raw).kind else {
            unreachable!()
        };
        f.populated = false;
        f.subtitle_values.clear();
        SendMessageW(f.subtitles, LB_RESETCONTENT, 0, 0);
        add(f, "early");
        let f = load_prepared(dialog, &info, |_| {});
        remove(f);
        assert_eq!(subtitles_asked_for(dialog, f), subtitles(&["en"], &[]));
    });
}

#[test]
fn only_the_user_s_own_choice_of_no_subtitles_is_remembered() {
    let untouched: unsafe fn(&HiddenDialog, &MediaFields) = |_, _| {};
    let as_playlist: unsafe fn(&HiddenDialog, &MediaFields) =
        |_, f| unsafe { set_text(f.playlist_items, "1-3") };
    let embedded_cleared: unsafe fn(&HiddenDialog, &MediaFields) =
        |_, f| unsafe { mark(f.subtitles, 0, false) };
    let embedded_picked: unsafe fn(&HiddenDialog, &MediaFields) =
        |_, f| unsafe { mark(f.subtitles, 1, true) };
    let external_removed: unsafe fn(&HiddenDialog, &MediaFields) = |dialog, f| unsafe {
        SendMessageW(f.external_list, LB_SETCURSEL, 0, 0);
        command(dialog, ID_MEDIA_EXTERNAL_REMOVE);
    };
    let both: &[&str] = &["en", "tr"];
    // The case, the memory before, the embedded languages, whether the page hands a subtitle over,
    // whether the source is live, what the user does, and the memory after.
    let cases = [
        (
            "no subtitles",
            false,
            &[][..],
            false,
            false,
            untouched,
            false,
        ),
        ("live", false, both, false, true, untouched, false),
        (
            "page, playlist",
            false,
            both,
            true,
            false,
            as_playlist,
            false,
        ),
        ("preselected", false, both, false, false, untouched, false),
        ("cleared", false, both, false, false, embedded_cleared, true),
        ("removed", false, both, true, false, external_removed, true),
        ("kept", true, both, false, false, untouched, true),
        ("kept without any", true, &[], false, false, untouched, true),
        ("picked", true, both, false, false, embedded_picked, false),
    ];
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        let mut wrong = Vec::new();
        for (name, before, embedded, page, live, act, after) in cases {
            dialog.app().set_subtitle_none(before);
            let mut info = with_embedded_subtitles(embedded);
            info.is_live = live;
            let f = load_prepared(dialog, &info, |f| {
                f.subtitle_none = before;
                f.base.external_subtitles = page.then(page_subtitle).into_iter().collect();
                f.external_values = f.base.external_subtitles.clone();
                refresh_external_subtitle_list(f);
                set_text(f.playlist_items, "");
            });
            act(dialog, f);
            let request = asked_for(dialog, f);
            keep_media_choice(dialog.hwnd, dialog.app(), f, &request);
            if dialog.app().subtitle_none() != after {
                wrong.push(name);
            }
        }
        assert!(wrong.is_empty(), "modern {in_modern}: {wrong:?}");
    });
}

#[test]
fn separate_audio_for_a_quality_with_sound_is_refused_in_the_picker() {
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        let mut info = crate::media::mixed_codec_analysis();
        let silent = info.formats.iter().find(|format| format.id == "137");
        let with_sound = MediaFormat {
            id: "with-sound".into(),
            audio_codec: Some("mp4a.40.2".into()),
            ..silent.unwrap().clone()
        };
        info.formats.push(with_sound);
        load(dialog, &info);
        let (f, silent) = picker(dialog, "137");
        let (_, with_sound) = picker(dialog, "with-sound");
        let refused = || {
            set_text(dialog.error_line(), "");
            let request = media_request(dialog.hwnd, dialog.error_line(), dialog.app(), f);
            if let Some(request) = &request {
                assert!(!crate::media::selected_formats(request, &f.info).is_empty());
            }
            assert_eq!(request.is_none(), !text(dialog.error_line()).is_empty());
            request.is_none()
        };
        let mut answers = Vec::new();
        for tracks in 0..=2 {
            if tracks > 0 {
                mark(f.audio_tracks, tracks - 1, true);
            }
            for quality in [with_sound, silent] {
                pick(dialog, M_FORMAT, quality);
                answers.push(refused());
            }
        }
        assert_eq!(
            answers,
            [false, false, true, false, true, false],
            "modern {in_modern}"
        );
        // A playlist takes neither the quality nor the tracks of this one video.
        pick(dialog, M_FORMAT, with_sound);
        set_text(f.playlist_items, "1-3");
        assert!(!refused(), "modern {in_modern}");
    });
}

#[test]
fn only_selected_downloads_stand_out_in_the_dark_classic_list() {
    on_main_window(
        false,
        |app| {
            let mut settings = app.snapshot().settings;
            settings.set_color_mode(ColorMode::Dark);
            app.update_settings_quiet(settings).unwrap();
        },
        |window| unsafe {
            let jobs: Vec<Job> = (0..3)
                .map(|index| job(&format!("{index}.bin"), JobState::Paused, 10))
                .collect();
            let middle = jobs[1].id.clone();
            window.show_jobs(jobs);
            let stands_out = || {
                RedrawWindow(
                    window.list(),
                    null(),
                    null_mut(),
                    RDW_INVALIDATE | RDW_UPDATENOW,
                );
                [0, 1, 2].map(|row| {
                    let area = window.row_area(row);
                    let colours = row_colours(window.list(), (area.top + area.bottom) / 2);
                    // The mark at the start of the row and the fill beside it.
                    let marked = contrast(colours[1], DARK_BACKGROUND) >= 3.0;
                    let filled = colours[6] != DARK_BACKGROUND;
                    assert_eq!(marked, filled, "row {row}");
                    marked
                })
            };
            assert_eq!(stands_out(), [false; 3], "nothing is selected");
            window.select_all();
            assert_eq!(stands_out(), [true; 3], "everything is selected");
            window.select_only(&middle);
            assert_eq!(stands_out(), [false, true, false], "one is selected");
        },
    );
}

/// A start far enough away that a download added by a test never begins.
fn later() -> String {
    let start = Local::now() + chrono::Duration::days(30);
    start.format("%Y-%m-%d 12:00").to_string()
}

#[test]
fn a_long_addition_leaves_the_window_free_and_ends_with_it() {
    with_dialog(add_kind, 620, 340, |dialog| unsafe {
        let DialogKind::Add(f) = dialog.kind() else {
            unreachable!()
        };
        let links: Vec<String> = (0..300)
            .map(|index| format!("https://files.example/{index}.bin"))
            .collect();
        set_text(f.urls, &links.join("\r\n"));
        set_text(f.schedule, &later());
        command(dialog, D_ADD_OK);
        assert!(dialog.is_open(), "the window does not wait for the disk");
        // Another OK meanwhile adds nothing again.
        command(dialog, D_ADD_OK);
        command(dialog, D_CANCEL);
        assert!(!dialog.is_open(), "Cancel closes it at once");
        let added = || dialog.app().snapshot().jobs.len();
        let mut count = added();
        loop {
            std::thread::sleep(Duration::from_millis(400));
            if added() == count {
                break;
            }
            count = added();
        }
        assert!(count < links.len(), "the rest was not added: {count}");
        let snapshot = dialog.app().snapshot();
        let addresses: BTreeSet<&str> = snapshot
            .jobs
            .iter()
            .map(|job| job.request.url.as_str())
            .collect();
        assert_eq!(addresses.len(), count, "no download is there twice");
    });
}

#[test]
fn media_tools_keeps_an_error_until_the_next_action() {
    in_both_themes(tools_kind, 640, 425, |dialog, in_modern| unsafe {
        tick(dialog);
        set_dialog_error(
            dialog.hwnd,
            dialog.error_line(),
            "The installation could not be started: no room",
            null_mut(),
        );
        tick(dialog);
        assert_eq!(
            text(dialog.error_line()),
            "The installation could not be started: no room",
            "modern {in_modern}"
        );
    });
}

#[test]
fn a_refused_field_in_the_folded_options_of_the_picker_unfolds_them() {
    in_both_themes(media_kind, 640, 420, |dialog, in_modern| unsafe {
        show(dialog);
        load_analysis(dialog);
        let DialogKind::Media(f) = dialog.kind() else {
            unreachable!()
        };
        for (field, wrong) in [(f.playlist_items, "a-b"), (f.external_url, "no address")] {
            let case = format!("modern {in_modern}, {wrong:?}");
            set_text(field, wrong);
            assert_eq!(IsWindowVisible(field), 0, "{case}: the options are folded");
            // The second time the field is visible already.
            for time in ["first", "second"] {
                command(dialog, M_QUEUE);
                assert!(dialog.is_open(), "{case}: nothing is added");
                assert!(!text(dialog.error_line()).is_empty(), "{case}");
                assert_ne!(IsWindowVisible(field), 0, "{case}, {time}: it is shown");
                assert_eq!(GetFocus(), field, "{case}, {time}");
            }
            set_text(field, "");
            command(dialog, D_ADVANCED);
        }
        // A field above the options leaves them folded.
        set_text(f.name, "a/b");
        command(dialog, M_QUEUE);
        assert_eq!(GetFocus(), f.name, "modern {in_modern}");
        assert_eq!(IsWindowVisible(f.playlist_items), 0, "modern {in_modern}");
    });
}

#[test]
fn a_choice_is_remembered_for_a_site_only_once_its_download_is_queued() {
    in_both_themes(media_kind, 640, 730, |dialog, in_modern| unsafe {
        load_analysis(dialog);
        let DialogKind::Media(f) = &mut (*dialog.raw).kind else {
            unreachable!()
        };
        f.host = "video.example".into();
        set_check(f.remember, true);
        set_text(f.name, "a/b");
        command(dialog, M_QUEUE);
        assert!(dialog.is_open(), "modern {in_modern}: the name is refused");
        assert!(
            dialog
                .app()
                .snapshot()
                .settings
                .site_media_defaults
                .is_empty(),
            "modern {in_modern}: nothing is remembered"
        );
    });
}

/// Seeds a download of `https://files.example/there.bin` that starts far in the future.
fn one_download(app: &App) {
    app.dispatch_result(Action::Add {
        request: AddRequest {
            url: "https://files.example/there.bin".into(),
            kind: DownloadKind::File,
            start_at: Some(chrono::Utc::now().timestamp() + 36_000),
            ..Default::default()
        },
    })
    .unwrap();
}

#[test]
fn use_existing_opens_the_window_of_the_download_that_is_there() {
    with_seeded_dialog(one_download, add_kind, 620, 340, |dialog| unsafe {
        let DialogKind::Add(f) = dialog.kind() else {
            unreachable!()
        };
        set_text(f.urls, "https://files.example/there.bin");
        let asked = when_shown(CLASS_ALERT, |alert| {
            SendMessageW(alert, WM_COMMAND, IDYES as usize, 0);
        });
        command(dialog, D_ADD_OK);
        assert!(asked.get(), "the address is known");
        assert!(!dialog.is_open());
        let snapshot = dialog.app().snapshot();
        assert_eq!(snapshot.jobs.len(), 1, "nothing was added");
        let windows = job_windows(&snapshot.jobs[0].id);
        assert_eq!(windows.len(), 1, "its window answers");
        DestroyWindow(windows[0]);
    });
}

#[test]
fn use_existing_answers_the_browser_with_the_download_that_is_there() {
    with_seeded_dialog(one_download, add_kind, 620, 340, |dialog| unsafe {
        let app = dialog.app().clone();
        let mut settings = app.snapshot().settings;
        settings.ask_browser_downloads = true;
        app.update_settings_quiet(settings).unwrap();
        let there = app.snapshot().jobs[0].clone();
        let hand_over = || {
            let request = AddRequest {
                url: there.request.url.clone(),
                kind: DownloadKind::File,
                request_id: Some("from-the-browser".into()),
                ..Default::default()
            };
            app.dispatch_result(Action::BrowserAdd { request }).unwrap()
        };
        assert!(hand_over().job_ids.is_empty(), "the user is asked first");
        open_browser_ask(null_mut(), &app);
        let [ask] = super::ask_windows()[..] else {
            panic!("one window asks")
        };
        when_shown(CLASS_ALERT, |alert| {
            SendMessageW(alert, WM_COMMAND, IDYES as usize, 0);
        });
        SendMessageW(ask, WM_COMMAND, D_ADD_OK as usize, 0);
        assert!(super::ask_windows().is_empty(), "the question is answered");
        assert_eq!(app.snapshot().jobs.len(), 1, "nothing was added");
        let status = app
            .dispatch_result(Action::AddStatus {
                request_ids: vec!["from-the-browser".into()],
            })
            .unwrap()
            .add_status
            .unwrap()
            .remove(0);
        // "Failed" would make the browser download the file itself.
        assert!(status.found);
        assert_eq!(status.state, Some(there.state));
        assert_eq!(status.request_id, "from-the-browser");
        assert_eq!(
            hand_over().job_ids,
            std::slice::from_ref(&there.id),
            "sent once more"
        );
        assert!(app.browser_ask().is_none(), "it is not asked again");
        for window in job_windows(&there.id) {
            DestroyWindow(window);
        }
    });
}

/// Types `value` over what `field` holds, as the keyboard does.
pub(super) unsafe fn type_over(field: HWND, value: &str) {
    SendMessageW(field, EM_SETSEL, 0, -1);
    let value = wide(value);
    SendMessageW(field, EM_REPLACESEL, 1, value.as_ptr() as LPARAM);
}

#[test]
fn the_folder_new_download_offers_wins_over_the_rules_once_the_user_puts_it_in() {
    in_both_themes(add_kind, 620, 340, |dialog, in_modern| unsafe {
        let DialogKind::Add(f) = dialog.kind() else {
            unreachable!()
        };
        set_text(f.urls, "https://files.example/a.zip");
        let folder = || collect_add(f, false).unwrap()[0].directory.clone();
        assert_eq!(folder(), None, "modern {in_modern}: the rules decide");
        let offered = text(f.dir);
        let chosen = Some(PathBuf::from(&offered));
        type_over(f.dir, &offered);
        assert_eq!(folder(), chosen, "modern {in_modern}: typed");
        // `set_text` writes nothing that the field holds already.
        set_text(f.dir, "");
        set_text(f.dir, &offered);
        assert_eq!(folder(), None, "modern {in_modern}: offered anew");
        put_folder(f.dir, Path::new(&offered));
        assert_eq!(folder(), chosen, "modern {in_modern}: picked with Browse");
    });
}

/// The text of the alert that New download shows for `links`, answered with Cancel.
unsafe fn question_about(dialog: &HiddenDialog, links: &str) -> Option<String> {
    let DialogKind::Add(f) = dialog.kind() else {
        unreachable!()
    };
    set_text(f.urls, links);
    set_text(f.schedule, &later());
    let body = Rc::new(RefCell::new(None));
    let read = body.clone();
    when_shown(CLASS_ALERT, move |alert| {
        *read.borrow_mut() = Some(text(GetDlgItem(alert, ALERT_BODY_ID)));
        SendMessageW(alert, WM_COMMAND, IDCANCEL as usize, 0);
    });
    command(dialog, D_ADD_OK);
    body.take()
}

#[test]
fn lines_without_a_link_are_named_before_the_rest_is_added() {
    in_both_themes(add_kind, 620, 340, |dialog, in_modern| unsafe {
        let question = question_about(
            dialog,
            "https://a.example/a.zip\r\nhttps//b.example/b.zip\r\n\r\nftp://c.example/c.zip",
        )
        .expect("the wrong line is asked about");
        assert!(
            question.contains("https//b.example/b.zip"),
            "modern {in_modern}: {question}"
        );
        assert!(
            !question.contains("a.zip"),
            "modern {in_modern}: {question}"
        );
        assert!(dialog.is_open(), "modern {in_modern}: Cancel goes back");
        assert!(dialog.app().snapshot().jobs.is_empty());
    });
}

/// The face name and the weight of a font.
pub(super) unsafe fn face_of(font: HFONT) -> (String, i32) {
    let mut face: LOGFONTW = zeroed();
    GetObjectW(
        font as HGDIOBJ,
        size_of::<LOGFONTW>() as i32,
        (&mut face as *mut LOGFONTW).cast(),
    );
    let length = face.lfFaceName.iter().position(|&unit| unit == 0);
    let name = String::from_utf16_lossy(&face.lfFaceName[..length.unwrap_or(0)]);
    (name, face.lfWeight)
}

#[test]
fn a_change_of_scale_keeps_the_title_of_a_download_window_semibold() {
    in_both_themes(progress_kind, 640, 420, |dialog, in_modern| unsafe {
        let dlg = &mut *dialog.raw;
        dialog_dpi(dlg);
        let DialogKind::Progress(f) = &dlg.kind else {
            unreachable!()
        };
        let font = SendMessageW(f.summary, WM_GETFONT, 0, 0) as HFONT;
        let (_, weight) = face_of(font);
        assert!(weight >= 600, "modern {in_modern}: {weight}");
        assert_eq!(f.title_font, font, "the font it is measured with");
    });
}

#[test]
fn the_classic_tabs_show_that_they_have_the_keyboard() {
    for dark in [false, true] {
        let kind = || settings_kind(UiMode::Advanced);
        with_themed_dialog(dark, kind, 760, 620, |dialog| unsafe {
            show(dialog);
            let DialogKind::Settings(f) = dialog.kind() else {
                unreachable!()
            };
            let tabs = GetDlgItem(dialog.hwnd, S_TABS);
            let cues = (UISF_HIDEFOCUS << 16) | UIS_CLEAR;
            SendMessageW(tabs, WM_UPDATEUISTATE, cues as usize, 0);
            SetFocus(f.dir);
            let without = printed(tabs);
            SetFocus(tabs);
            assert_ne!(without, printed(tabs), "dark {dark}");
        });
    }
}

#[test]
fn settings_keeps_a_change_made_elsewhere_while_the_setup_was_open() {
    for in_modern in [false, true] {
        on_private_desktop(|| unsafe {
            set_modern(in_modern);
            let stored = |app: &App| {
                let settings = app.snapshot().settings;
                DialogKind::Settings(Box::new(settings_fields(settings)))
            };
            let dialog = HiddenDialog::seeded_by(stored, 760, 620, |_| {});
            let app = dialog.app().clone();
            when_shown(CLASS_DIALOG, move |wizard| {
                // A speed preset of the tray menu.
                let mut settings = app.snapshot().settings;
                settings.speed_limit_kib = 777;
                app.update_settings_quiet(settings).unwrap();
                DestroyWindow(wizard);
            });
            command(&dialog, ID_SETTINGS_REOPEN_WIZARD);
            command(&dialog, S_OK);
            assert!(
                !dialog.is_open(),
                "modern {in_modern}: the settings are saved"
            );
            let limit = dialog.app().snapshot().settings.speed_limit_kib;
            assert_eq!(limit, 777, "modern {in_modern}");
        });
    }
}

#[test]
fn a_live_change_to_chinese_gives_the_classic_window_a_chinese_face() {
    let faces = |window: &MainWindow| unsafe {
        let ui = &*window.raw;
        [ui.list, ui.search, ui.details]
            .map(|control| face_of(SendMessageW(control, WM_GETFONT, 0, 0) as HFONT).0)
    };
    on_main_window(
        false,
        |_| {},
        |window| {
            assert_eq!(faces(window), ["Segoe UI"; 3]);
            crate::i18n::with_language("zh", || unsafe {
                let wanted = make_font(96, 9, FW_NORMAL as i32);
                let (chinese, _) = face_of(wanted);
                DeleteObject(wanted as HGDIOBJ);
                let mut snapshot = window.app.snapshot();
                snapshot.settings.ui_language = "zh".into();
                apply_menu_mode(&mut *window.raw, &snapshot);
                assert_eq!(faces(window), [chinese.as_str(); 3]);
            });
        },
    );
}

/// The client area of a shown window as it stands on the screen now, as COLORREFs row by row.
pub(super) unsafe fn picture(window: HWND) -> Vec<u32> {
    let mut client: RECT = zeroed();
    GetClientRect(window, &mut client);
    let (width, height) = (client.right, client.bottom);
    let source = GetDCEx(window, null_mut(), DCX_CACHE);
    let dc = CreateCompatibleDC(source);
    let bitmap = CreateCompatibleBitmap(source, width, height);
    let previous = SelectObject(dc, bitmap as HGDIOBJ);
    BitBlt(dc, 0, 0, width, height, source, 0, 0, SRCCOPY);
    SelectObject(dc, previous);
    let mut info: BITMAPINFO = zeroed();
    info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    info.bmiHeader.biWidth = width;
    info.bmiHeader.biHeight = -height;
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    let mut pixels = vec![0u32; (width * height) as usize];
    GetDIBits(
        dc,
        bitmap,
        0,
        height as u32,
        pixels.as_mut_ptr().cast(),
        &mut info,
        DIB_RGB_COLORS,
    );
    DeleteDC(dc);
    DeleteObject(bitmap as HGDIOBJ);
    ReleaseDC(window, source);
    // A bitmap has blue in the lowest byte, a COLORREF red.
    for pixel in &mut pixels {
        *pixel = (*pixel & 0xff00) | ((*pixel & 0xff) << 16) | ((*pixel >> 16) & 0xff);
    }
    pixels
}

/// How much of a picture, in percent, has the brightness of the scheme that is not `dark`. Text and
/// marks take little room; a surface of the other scheme takes much.
pub(super) fn foreign_share(pixels: &[u32], dark: bool) -> f64 {
    let foreign = pixels.iter().filter(|pixel| {
        let mut parts = pixel.to_le_bytes().into_iter().take(3);
        if dark {
            parts.all(|part| part > 0xb0)
        } else {
            parts.all(|part| part < 0x50)
        }
    });
    foreign.count() as f64 * 100.0 / pixels.len() as f64
}

/// Checks the picture a window has right after something changed it, before it handles another
/// message: that is what the screen can show next. It has to be the finished one, in the colours
/// of the scheme.
unsafe fn assert_finished(window: HWND, dark: bool, what: &str) {
    let shown = picture(window);
    pump_messages();
    let finished = picture(window);
    let percent = |count: usize| count as f64 * 100.0 / finished.len() as f64;
    let open = shown.iter().zip(&finished).filter(|(a, b)| a != b).count();
    assert!(
        percent(open) < 0.5,
        "{what}: {:.1} % of the window was still to be drawn",
        percent(open)
    );
    let foreign = foreign_share(&shown, dark);
    assert!(
        foreign < 15.0,
        "{what}: {foreign:.1} % has the colours of the other scheme"
    );
}

#[test]
fn settings_never_shows_an_unfinished_or_wrongly_coloured_picture() {
    for in_modern in [false, true] {
        for dark in [false, true] {
            on_private_desktop(|| {
                with_common_controls_6(|| unsafe {
                    set_modern(in_modern);
                    let use_scheme = |app: &App, dark: bool| {
                        let mut settings = app.snapshot().settings;
                        settings.ui_mode = UiMode::Advanced.as_str().into();
                        settings.set_color_mode(if dark {
                            ColorMode::Dark
                        } else {
                            ColorMode::Light
                        });
                        app.update_settings_quiet(settings).unwrap();
                    };
                    let kind = |app: &App| {
                        let settings = app.snapshot().settings;
                        DialogKind::Settings(Box::new(settings_fields(settings)))
                    };
                    let height = settings_logical_height(in_modern, false) + SETTINGS_FRAME;
                    let dialog = HiddenDialog::seeded_by(kind, settings_width(), height, |app| {
                        use_scheme(app, dark)
                    });
                    let theme = format!("modern {in_modern}, dark {dark}");
                    show_painted(dialog.hwnd);
                    assert_finished(dialog.hwnd, dark, &format!("{theme}, opening"));
                    let tabs = GetDlgItem(dialog.hwnd, S_TABS);
                    for page in [1usize, 2, 3, 0] {
                        SendMessageW(tabs, TCM_SETCURSEL, page, 0);
                        let header = NMHDR {
                            hwndFrom: tabs,
                            idFrom: S_TABS as usize,
                            code: TCN_SELCHANGE,
                        };
                        SendMessageW(
                            dialog.hwnd,
                            WM_NOTIFY,
                            S_TABS as usize,
                            &header as *const NMHDR as LPARAM,
                        );
                        assert_finished(dialog.hwnd, dark, &format!("{theme}, page {page}"));
                    }
                    for now_dark in [!dark, dark] {
                        use_scheme(dialog.app(), now_dark);
                        tick(&dialog);
                        assert_finished(
                            dialog.hwnd,
                            now_dark,
                            &format!("{theme}, changed to dark {now_dark}"),
                        );
                    }
                })
            });
        }
    }
}

#[test]
fn a_download_window_opens_with_its_picture_finished() {
    for in_modern in [false, true] {
        let kind = move || {
            set_modern(in_modern);
            add_kind()
        };
        with_seeded_dialog(one_download, kind, 620, 340, |dialog| unsafe {
            let app = dialog.app().clone();
            let id = app.snapshot().jobs[0].id.clone();
            let dark = settings_dark(&app.snapshot().settings);
            open_job_view(null_mut(), app, vec![id.clone()]);
            let windows = job_windows(&id);
            assert_eq!(windows.len(), 1);
            assert_finished(windows[0], dark, &format!("modern {in_modern}"));
            DestroyWindow(windows[0]);
        });
    }
}

thread_local! {
    /// The procedure of the window `count_blinks` stands before, and the changes of its title bar.
    static WATCHED: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static BLINKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

unsafe extern "system" fn count_blinks(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCACTIVATE {
        BLINKS.set(BLINKS.get() + 1);
    }
    let watched = std::mem::transmute::<isize, WNDPROC>(WATCHED.get());
    CallWindowProcW(watched, hwnd, msg, wparam, lparam)
}

#[test]
fn a_download_window_blinks_once_all_its_downloads_are_done() {
    let kind = || DialogKind::Progress(ProgressFields::new(vec!["a".into(), "b".into()]));
    in_both_themes(kind, 640, 420, |dialog, in_modern| unsafe {
        let running = |id| job(id, JobState::Downloading, 10);
        ShowWindow(dialog.hwnd, SW_SHOW);
        refresh_with(dialog, vec![running("a"), running("b")]);
        let other = other_window();
        SetActiveWindow(other);
        WATCHED.set(SetWindowLongPtrW(
            dialog.hwnd,
            GWLP_WNDPROC,
            count_blinks as *const () as isize,
        ));
        BLINKS.set(0);
        let done = job("a", JobState::Completed, 1000);
        refresh_with(dialog, vec![done.clone(), running("b")]);
        assert_eq!(BLINKS.get(), 0, "modern {in_modern}: one is still running");
        refresh_with(dialog, vec![done, job("b", JobState::Failed, 10)]);
        assert_ne!(
            BLINKS.get(),
            0,
            "modern {in_modern}: nothing is left to wait for"
        );
        SetWindowLongPtrW(dialog.hwnd, GWLP_WNDPROC, WATCHED.get());
        DestroyWindow(other);
    });
}

#[test]
fn a_long_addition_says_how_far_it_is_and_leaves_cancel_to_the_keyboard() {
    in_both_themes(add_kind, 620, 340, |dialog, in_modern| unsafe {
        show(dialog);
        let DialogKind::Add(f) = dialog.kind() else {
            unreachable!()
        };
        let links: Vec<String> = (0..300)
            .map(|index| format!("https://files.example/{index}.bin"))
            .collect();
        set_text(f.urls, &links.join("\r\n"));
        set_text(f.schedule, &later());
        SetFocus(f.urls);
        command(dialog, D_ADD_OK);
        tick(dialog);
        let line = text(dialog.error_line());
        assert!(
            line.starts_with("Adding ") && line.contains("300"),
            "modern {in_modern}: {line:?}"
        );
        assert_eq!(IsWindowEnabled(GetDlgItem(dialog.hwnd, D_ADD_OK)), 0);
        assert!(keyboard_works(dialog), "modern {in_modern}");
        assert_eq!(GetDlgCtrlID(GetFocus()), D_CANCEL, "modern {in_modern}");
        command(dialog, D_CANCEL);
    });
}

#[test]
fn a_refused_addition_gives_the_form_back_with_what_is_left() {
    in_both_themes(add_kind, 620, 340, |dialog, in_modern| unsafe {
        show(dialog);
        let DialogKind::Add(f) = dialog.kind() else {
            unreachable!()
        };
        let links = "https://files.example/a.bin\r\nhttps://files.example/b.bin";
        set_text(f.urls, links);
        set_text(f.schedule, &later());
        // A folder has to be a full path.
        set_text(f.dir, "folder");
        command(dialog, D_ADD_OK);
        tick(dialog);
        run_until("the answer is there", || (*dialog.raw).adding.is_none());
        assert!(dialog.is_open(), "modern {in_modern}");
        assert!(!text(dialog.error_line()).is_empty(), "modern {in_modern}");
        assert_eq!(text(f.urls), links, "modern {in_modern}");
        assert_ne!(IsWindowEnabled(GetDlgItem(dialog.hwnd, D_ADD_OK)), 0);
    });
}

#[test]
fn an_addition_whose_worker_panics_gives_the_form_back_with_an_error() {
    in_both_themes(add_kind, 620, 340, |dialog, in_modern| unsafe {
        show(dialog);
        let DialogKind::Add(f) = dialog.kind() else {
            unreachable!()
        };
        let adding = Adding::run(dialog.hwnd, 1, |_| panic!("the worker of a test"));
        (*dialog.raw).adding = Some(adding.unwrap());
        tick(dialog);
        assert_eq!(text(dialog.error_line()), "Adding...");
        assert_eq!(IsWindowEnabled(f.urls), 0, "modern {in_modern}: it waits");
        run_until("the answer is there", || (*dialog.raw).adding.is_none());
        let line = text(dialog.error_line());
        assert!(
            line.starts_with("The download could not be added: "),
            "modern {in_modern}: {line:?}"
        );
        assert_ne!(IsWindowEnabled(f.urls), 0, "modern {in_modern}");
    });
}

#[test]
fn a_refused_setting_opens_its_page_and_gets_the_keyboard() {
    let kind = || settings_kind(UiMode::Advanced);
    let height = settings_logical_height(true, false) + SETTINGS_FRAME;
    in_both_themes(kind, 720, height, |dialog, in_modern| unsafe {
        show(dialog);
        let DialogKind::Settings(f) = dialog.kind() else {
            unreachable!()
        };
        set_text(f.dir, &std::env::temp_dir().to_string_lossy());
        combo_select(f.proxy_mode, 2);
        let tabs = GetDlgItem(dialog.hwnd, S_TABS);
        // Each refused field is on another page than the one the case before it opened.
        for (field, wrong, right, page) in [
            (f.proxy_url, "no address", "http://127.0.0.1:8080", 2),
            (f.history, "a year", "0", 3),
            (f.per_host, "99", "4", 1),
            (f.start, "25:00", "01:00", 0),
            (f.speed_end, "25:00", "07:00", 2),
        ] {
            let case = format!("modern {in_modern}, page {page}, {wrong:?}");
            set_text(field, wrong);
            assert_eq!(IsWindowVisible(field), 0, "{case}: another page is open");
            command(dialog, S_OK);
            assert!(dialog.is_open(), "{case}: nothing is saved");
            assert!(!text(dialog.error_line()).is_empty(), "{case}");
            assert_eq!(SendMessageW(tabs, TCM_GETCURSEL, 0, 0), page, "{case}");
            assert_ne!(IsWindowVisible(field), 0, "{case}: the field is shown");
            assert_eq!(GetFocus(), field, "{case}");
            set_text(field, right);
        }
    });
}

#[test]
fn a_refused_field_in_the_folded_options_of_new_download_unfolds_them() {
    #[derive(PartialEq)]
    struct State {
        height: i32,
        /// The visible controls and where they are.
        places: Vec<(i32, [i32; 4])>,
        /// The text and the picture of the button that folds.
        button: (String, Vec<u32>),
    }
    unsafe fn state(dialog: &HiddenDialog) -> State {
        pump_messages();
        let mut window: RECT = zeroed();
        GetWindowRect(dialog.hwnd, &mut window);
        let mut places = Vec::new();
        let mut child = GetWindow(dialog.hwnd, GW_CHILD);
        while !child.is_null() {
            if IsWindowVisible(child) != 0 {
                let mut area: RECT = zeroed();
                GetWindowRect(child, &mut area);
                MapWindowPoints(null_mut(), dialog.hwnd, (&mut area as *mut RECT).cast(), 2);
                places.push((
                    GetDlgCtrlID(child),
                    [area.left, area.top, area.right, area.bottom],
                ));
            }
            child = GetWindow(child, GW_HWNDNEXT);
        }
        let button = GetDlgItem(dialog.hwnd, D_ADVANCED);
        State {
            height: window.bottom - window.top,
            places,
            button: (text(button), picture(button)),
        }
    }
    in_both_themes(add_kind, 620, 340, |dialog, in_modern| unsafe {
        show(dialog);
        let DialogKind::Add(f) = dialog.kind() else {
            unreachable!()
        };
        set_text(f.urls, "https://files.example/a.bin");
        // What a press on the button makes of the window, with the button painted anew.
        let pressed = |unfolded: bool| {
            command(dialog, D_ADVANCED);
            assert_eq!(IsWindowVisible(f.connections) != 0, unfolded);
            InvalidateRect(GetDlgItem(dialog.hwnd, D_ADVANCED), null(), 0);
            state(dialog)
        };
        let unfolded = pressed(true);
        let folded = pressed(false);
        assert!(unfolded.height > folded.height, "modern {in_modern}");
        for (field, wrong) in [
            (f.connections, "99"),
            (f.checksum, "abc"),
            (f.schedule, "tomorrow"),
        ] {
            let case = format!("modern {in_modern}, {wrong:?}");
            set_text(field, wrong);
            assert_eq!(IsWindowVisible(field), 0, "{case}: the options are folded");
            // The second time the field is visible already.
            for time in ["first", "second"] {
                command(dialog, D_ADD_OK);
                assert!(dialog.is_open(), "{case}: nothing is added");
                assert!(!text(dialog.error_line()).is_empty(), "{case}");
                assert_ne!(IsWindowVisible(field), 0, "{case}, {time}: it is shown");
                assert_eq!(GetFocus(), field, "{case}, {time}");
                assert!(state(dialog) == unfolded, "{case}, {time}: as pressed");
            }
            set_text(field, "");
            command(dialog, D_ADVANCED);
        }
        // A field above the options leaves them folded.
        set_text(f.filename, "a/b");
        command(dialog, D_ADD_OK);
        assert_eq!(GetFocus(), f.filename, "modern {in_modern}");
        assert_eq!(IsWindowVisible(f.connections), 0, "modern {in_modern}");
        assert!(state(dialog) == folded, "modern {in_modern}: still folded");
    });
}

/// The picture of every visible control of a shown dialog.
unsafe fn control_pictures(dialog: HWND) -> Vec<(i32, String, Vec<u32>)> {
    let mut found = Vec::new();
    let mut child = GetWindow(dialog, GW_CHILD);
    while !child.is_null() {
        if IsWindowVisible(child) != 0 {
            found.push((GetDlgCtrlID(child), window_class(child), picture(child)));
        }
        child = GetWindow(child, GW_HWNDNEXT);
    }
    found
}

#[test]
fn the_job_view_that_follows_the_picker_has_the_colours_of_its_scheme() {
    for in_modern in [false, true] {
        for mode in [ColorMode::Dark, ColorMode::Light] {
            on_private_desktop(|| {
                with_common_controls_6(|| unsafe {
                    set_modern(in_modern);
                    let dialog = HiddenDialog::seeded(media_kind(), 760, 620, |app| {
                        one_download(app);
                        let mut settings = app.snapshot().settings;
                        settings.set_color_mode(mode);
                        app.update_settings_quiet(settings).unwrap();
                    });
                    show(&dialog);
                    let id = dialog.app().snapshot().jobs[0].id.clone();
                    begin_job_view(&mut *dialog.raw, vec![id]);
                    KillTimer(dialog.hwnd, TIMER_DIALOG);
                    pump_messages();
                    let whole = picture(dialog.hwnd);
                    let given = control_pictures(dialog.hwnd);
                    assert!(given.len() > 5, "the job view has its controls");

                    // Colouring every control once more changes nothing.
                    clear_scheme_stamp(dialog.hwnd);
                    apply_dialog_scheme(&*dialog.raw, mode == ColorMode::Dark);
                    pump_messages();
                    let wanted = control_pictures(dialog.hwnd);
                    let wrong: Vec<_> = given
                        .iter()
                        .zip(&wanted)
                        .filter(|(given, wanted)| given != wanted)
                        .map(|((id, class, _), _)| (id, class))
                        .collect();
                    let case = format!("modern {in_modern}, dark {}", mode == ColorMode::Dark);
                    assert!(wrong.is_empty(), "{case}: {wrong:?}");
                    // The frames of the controls lie outside of their own pictures.
                    assert!(whole == picture(dialog.hwnd), "{case}: a frame");
                })
            });
        }
    }
}

#[test]
fn a_log_follows_its_end_only_for_a_reader_who_is_there() {
    in_both_themes(events_kind, 640, 425, |dialog, in_modern| unsafe {
        KillTimer(dialog.hwnd, TIMER_DIALOG);
        ShowWindow(dialog.hwnd, SW_SHOWNOACTIVATE);
        let list = GetDlgItem(dialog.hwnd, E_LIST);
        let lines = |range: std::ops::Range<usize>| -> Vec<String> {
            range.map(|index| format!("line {index}")).collect()
        };
        let shown = |row: isize| {
            let mut line = [0u16; 32];
            SendMessageW(list, LB_GETTEXT, row as usize, line.as_mut_ptr() as LPARAM);
            let length = line.iter().position(|&unit| unit == 0).unwrap_or(0);
            String::from_utf16_lossy(&line[..length])
        };
        let top = || shown(SendMessageW(list, LB_GETTOPINDEX, 0, 0));
        let mut rendered = Vec::new();
        SendMessageW(list, LB_RESETCONTENT, 0, 0);
        follow_log(list, &mut rendered, lines(0..100));
        let end = top();
        assert_ne!(end, "line 0", "a log opens on its newest lines");
        follow_log(list, &mut rendered, lines(0..101));
        assert_ne!(top(), end, "modern {in_modern}: a new line comes into view");
        // A reader in the middle keeps the lines, also when the oldest drop out.
        SendMessageW(list, LB_SETCURSEL, 42, 0);
        SendMessageW(list, LB_SETTOPINDEX, 40, 0);
        assert_eq!(top(), "line 40");
        follow_log(list, &mut rendered, lines(10..130));
        assert_eq!(top(), "line 40", "modern {in_modern}");
        let selected = shown(SendMessageW(list, LB_GETCURSEL, 0, 0));
        assert_eq!(selected, "line 42", "modern {in_modern}");
    });
}

#[test]
fn every_selected_download_moves_to_the_queue() {
    in_both_themes(queues_kind, 760, 560, |dialog, in_modern| unsafe {
        let app = dialog.app().clone();
        for _ in 0..2 {
            one_download(&app);
        }
        app.dispatch(Action::CreateQueue {
            name: "Second".into(),
        })
        .unwrap();
        let snapshot = app.snapshot();
        let DialogKind::Queues(f) = &mut (*dialog.raw).kind else {
            unreachable!()
        };
        f.job_ids = snapshot.jobs.iter().map(|job| job.id.clone()).collect();
        refresh_queue_controls(dialog.hwnd, f, &snapshot).unwrap();
        let queues = &snapshot.settings.queues;
        let second = queues.iter().position(|queue| queue.name == "Second");
        let second = second.expect("the new queue is listed");
        SendMessageW(f.list, LB_SETCURSEL, second, 0);
        command(dialog, Q_MOVE_JOB);
        let moved = app.snapshot();
        assert_eq!(moved.jobs.len(), 2);
        for job in moved.jobs.iter() {
            assert_eq!(
                job.request.queue_id.as_ref(),
                Some(&queues[second].id),
                "modern {in_modern}"
            );
        }
    });
}

#[test]
fn a_completion_card_leaves_a_full_screen_program_alone_and_is_read_out_otherwise() {
    use windows_sys::Win32::UI::Accessibility::ROLE_SYSTEM_ALERT;
    for (state, expected) in [
        (QUNS_RUNNING_D3D_FULL_SCREEN, 0),
        (QUNS_BUSY, 0),
        (QUNS_PRESENTATION_MODE, 0),
        (QUNS_QUIET_TIME, 0),
        (QUNS_ACCEPTS_NOTIFICATIONS, 1),
    ] {
        on_main_window(
            false,
            |app| {
                let mut settings = app.snapshot().settings;
                settings.completion_card = true;
                app.update_settings_quiet(settings).unwrap();
            },
            |window| unsafe {
                NOTIFICATION_STATE.set(state);
                let server = small_files();
                let id = window.finish_a_download(&server);
                refresh(&mut *window.raw, true);
                let cards = thread_windows(CLASS_CARD);
                assert_eq!(cards.len(), expected, "state {state}");
                let ui = &*window.raw;
                assert!(ui.visible_ids.contains(&id), "the main window lists it");
                for card in cards {
                    let (name, role) = announced(card);
                    assert_eq!(role, ROLE_SYSTEM_ALERT);
                    assert!(!name.is_empty(), "there is something to read out");
                    DestroyWindow(card);
                }
            },
        );
    }
}

#[test]
fn high_contrast_reaches_the_classic_error_line_and_the_setup_cards() {
    let kind = || {
        HIGH_CONTRAST.set(true);
        wizard_kind(true)
    };
    with_dialog(kind, 640, 480, |dialog| unsafe {
        ShowWindow(dialog.hwnd, SW_SHOWNOACTIVATE);
        let dc = GetDC(dialog.hwnd);
        SendMessageW(
            dialog.hwnd,
            WM_CTLCOLORSTATIC,
            dc as usize,
            dialog.error_line() as LPARAM,
        );
        assert_eq!(GetTextColor(dc), GetSysColor(COLOR_WINDOWTEXT));
        ReleaseDC(dialog.hwnd, dc);
        let DialogKind::Wizard(f) = dialog.kind() else {
            unreachable!()
        };
        for (card, surface) in [
            (f.simple_card, COLOR_HIGHLIGHT),
            (f.advanced_card, COLOR_WINDOW),
        ] {
            let mut client: RECT = zeroed();
            GetClientRect(card, &mut client);
            // Near the lower right corner nothing is written.
            let at = (client.bottom - 6) * client.right + client.right - 12;
            assert_eq!(printed(card)[at as usize], GetSysColor(surface));
        }
    });
}

#[test]
fn edges_and_bars_of_the_classic_theme_stand_out_from_what_is_around_them() {
    assert!(contrast(DARK_FIELD_BORDER, DARK_BACKGROUND) >= 3.0);
    assert!(contrast(DARK_ACCENT, DARK_SURFACE) >= 3.0);
    for state in [
        JobState::Downloading,
        JobState::Completed,
        JobState::Paused,
        JobState::Failed,
    ] {
        for around in [DARK_BACKGROUND, 0xffffff] {
            let ratio = contrast(progress_colour(state), around);
            assert!(ratio >= 3.0, "{state:?} on {around:06x}: {ratio:.2}:1");
        }
    }
    for dark in [false, true] {
        let kind = || wizard_kind(true);
        with_themed_dialog(dark, kind, 640, 480, |dialog| unsafe {
            let DialogKind::Wizard(f) = dialog.kind() else {
                unreachable!()
            };
            let mut client: RECT = zeroed();
            GetClientRect(f.advanced_card, &mut client);
            let edge = printed(f.advanced_card)[(client.bottom / 2 * client.right + 1) as usize];
            let around = if dark { DARK_BACKGROUND } else { 0xffffff };
            let ratio = contrast(edge, around);
            assert!(ratio >= 3.0, "dark {dark}: {ratio:.2}:1");
        });
    }
}

#[test]
fn an_alert_gets_the_frame_of_its_own_scale() {
    unsafe {
        let ex_style = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;
        let frame = |dpi| alert_window_size(400, 200, ex_style, dpi).1 - 200;
        // Two lines of body text are lost when a frame is measured at half its scale.
        assert!(frame(192) > frame(96) + 20);
    }
}

#[test]
fn a_recording_can_be_finished_until_it_is_being_saved_or_complete() {
    for (state, offered) in [
        (JobState::Queued, true),
        (JobState::Scheduled, true),
        (JobState::Connecting, true),
        (JobState::Downloading, true),
        (JobState::Processing, false),
        (JobState::Paused, true),
        (JobState::AwaitingSource, true),
        (JobState::Completed, false),
        (JobState::Failed, true),
        (JobState::Cancelled, false),
    ] {
        let live = Job {
            live: true,
            ..job("recording", state, 0)
        };
        assert_eq!(recording_finishable(&live), offered, "{state:?}");
        assert!(
            !recording_finishable(&job("download", state, 0)),
            "{state:?}"
        );
    }
}
