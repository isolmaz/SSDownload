//! What the dialogs do for the person in front of them: the keyboard, names for screen readers,
//! colours, waits and answers, on private desktops.

use super::super::*;
use super::main_window::{
    announced, in_each_theme, on_main_window, other_window, row_colours, when_shown, MainWindow,
};
use super::{
    add_kind, command, crawler_kind, events_kind, job_log_kind, job_windows, logins_kind,
    media_kind, mp4_and_ogg_analysis, on_private_desktop, progress_kind, pump_messages,
    queues_kind, rename_kind, rules_kind, sample_job, settings_kind, speed_kind, sync_kind, tick,
    tools_kind, with_dialog, with_seeded_dialog, with_themed_dialog, wizard_kind, HiddenDialog,
};
use crate::model::CompletionCountdown;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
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

fn job(id: &str, state: JobState, downloaded: u64) -> Job {
    Job {
        downloaded,
        total: Some(1000),
        ..sample_job(id, state)
    }
}

/// Refreshes a download window from `jobs`.
unsafe fn refresh_with(dialog: &HiddenDialog, jobs: Vec<Job>) {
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

#[test]
fn every_field_of_every_dialog_has_a_name_for_screen_readers() {
    let simple = || settings_kind(UiMode::Simple);
    let advanced = || settings_kind(UiMode::Advanced);
    let playlist = || DialogKind::Progress(ProgressFields::new(vec!["a".into(), "b".into()]));
    let wizard = || wizard_kind(false);
    let kinds: [(&str, fn() -> DialogKind); 16] = [
        ("New download", add_kind),
        ("Settings, basic", simple),
        ("Settings, advanced", advanced),
        ("Setup", wizard),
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
    ];
    let mut wrong: Vec<String> = Vec::new();
    for (title, kind) in kinds {
        for in_modern in [false, true] {
            wrong.extend(on_private_desktop(|| {
                crate::i18n::with_language("en", || unsafe {
                    OleInitialize(null());
                    set_modern(in_modern);
                    let dialog = HiddenDialog::seeded(kind(), 760, 620, |_| {});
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

/// Loads an analysis with two qualities into a picker.
unsafe fn load_analysis(dialog: &HiddenDialog) {
    let DialogKind::Media(f) = &mut (*dialog.raw).kind else {
        unreachable!()
    };
    show_media_form(f);
    populate_media(dialog.hwnd, f, &mp4_and_ogg_analysis(), "");
    f.populated = true;
    layout_dialog(&*dialog.raw);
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

#[test]
fn every_selected_download_stands_out_in_the_dark_classic_list() {
    on_main_window(
        false,
        |app| {
            let mut settings = app.snapshot().settings;
            settings.set_color_mode(ColorMode::Dark);
            app.update_settings_quiet(settings).unwrap();
        },
        |window| unsafe {
            window.show_jobs(
                (0..3)
                    .map(|index| job(&format!("{index}.bin"), JobState::Paused, 10))
                    .collect(),
            );
            window.select_all();
            RedrawWindow(
                window.list(),
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_UPDATENOW,
            );
            for row in 0..3 {
                let area = window.row_area(row);
                let colours = row_colours(window.list(), (area.top + area.bottom) / 2);
                let start = contrast(colours[1], DARK_BACKGROUND);
                assert!(start >= 3.0, "row {row}: {start:.2}:1 at its start");
            }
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
        assert!(!question.contains("a.zip"), "modern {in_modern}: {question}");
        assert!(dialog.is_open(), "modern {in_modern}: Cancel goes back");
        assert!(dialog.app().snapshot().jobs.is_empty());
    });
}

/// The face name and the weight of a font.
unsafe fn face_of(font: HFONT) -> (String, i32) {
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
            assert!(!dialog.is_open(), "modern {in_modern}: the settings are saved");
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
