//! The New download window that asks about a download of the browser, while its owner is minimized.

use super::*;

/// Every window of this thread that asks about a browser download, also one that is hidden.
unsafe fn questions() -> Vec<HWND> {
    unsafe extern "system" fn collect(hwnd: HWND, found: LPARAM) -> BOOL {
        (*(found as *mut Vec<HWND>)).push(hwnd);
        1
    }
    let mut found: Vec<HWND> = Vec::new();
    EnumThreadWindows(
        GetCurrentThreadId(),
        Some(collect),
        &mut found as *mut _ as LPARAM,
    );
    found.retain(|&hwnd| {
        let state = dialog_state(hwnd);
        !state.is_null() && matches!(&(*state).kind, DialogKind::Add(f) if f.asked.is_some())
    });
    found
}

fn ask_first(app: &App) {
    let mut settings = app.snapshot().settings;
    settings.ask_browser_downloads = true;
    app.update_settings_quiet(settings).unwrap();
}

/// Hands a download over as the browser does and lets the main window see it.
unsafe fn hand_over(window: &MainWindow) -> HWND {
    window
        .app
        .dispatch(Action::BrowserAdd {
            request: AddRequest {
                url: "http://127.0.0.1:9/a.zip".into(),
                kind: DownloadKind::File,
                request_id: Some("a".into()),
                ..Default::default()
            },
        })
        .unwrap();
    refresh(&mut *window.raw, false);
    let [question] = questions()[..] else {
        panic!("one window asks")
    };
    question
}

#[test]
fn minimizing_the_main_window_leaves_the_one_question_and_what_was_typed() {
    for tray in [false, true] {
        on_main_window(true, ask_first, |window| unsafe {
            (*window.raw).tray_added = tray;
            let question = hand_over(window);
            let DialogKind::Add(f) = &(*dialog_state(question)).kind else {
                unreachable!()
            };
            set_text(f.filename, "typed.zip");
            for state in [SW_MINIMIZE, SW_RESTORE] {
                ShowWindow(window.hwnd, state);
                for _ in 0..3 {
                    pump_messages();
                    refresh(&mut *window.raw, false);
                }
                assert_eq!(questions(), [question], "tray {tray}, state {state}");
                assert_ne!(
                    IsWindowVisible(question),
                    0,
                    "tray {tray}, state {state}: it can be answered"
                );
                assert_eq!(text(f.filename), "typed.zip", "tray {tray}, state {state}");
            }
            SendMessageW(question, WM_COMMAND, D_CANCEL as usize, 0);
            refresh(&mut *window.raw, false);
            assert!(questions().is_empty(), "tray {tray}: it is answered");
        });
    }
}

#[test]
fn the_question_follows_a_colour_mode_chosen_while_it_is_open() {
    for in_modern in [false, true] {
        on_main_window(in_modern, ask_first, |window| unsafe {
            let question = hand_over(window);
            for (mode, dark) in [
                (ColorMode::Dark, true),
                (ColorMode::Light, false),
                (ColorMode::Dark, true),
            ] {
                let mut settings = window.app.snapshot().settings;
                settings.set_color_mode(mode);
                window.app.update_settings_quiet(settings).unwrap();
                run_until("the question has the colours of the mode", || {
                    scheme_dark(question) == dark
                });
            }
        });
    }
}

#[test]
fn the_question_opens_in_the_middle_of_the_screen_while_the_main_window_is_minimized() {
    on_main_window(true, ask_first, |window| unsafe {
        ShowWindow(window.hwnd, SW_MINIMIZE);
        pump_messages();
        let question = hand_over(window);
        let mut area: RECT = zeroed();
        GetWindowRect(question, &mut area);
        let mut info: MONITORINFO = zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        let monitor = MonitorFromWindow(question, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, &mut info);
        let work = info.rcWork;
        let off = |low: i32, high: i32, from: i32, to: i32| (low + high - from - to).abs() / 2;
        assert!(
            off(area.left, area.right, work.left, work.right) <= 2
                && off(area.top, area.bottom, work.top, work.bottom) <= 2,
            "it is at {}, {} of {} x {}",
            area.left,
            area.top,
            work.right,
            work.bottom
        );
    });
}
