//! The open windows of the app while another colour mode is saved.

use super::super::dark_caption::stored;
use super::super::dialogs::{foreign_share, picture};
use super::super::{add_kind, logins_kind};
use super::page_links::link_windows;
use super::*;
use crate::model::{PageLink, PageLinks};
use windows_sys::Win32::System::StationsAndDesktops::{GetThreadDesktop, SetThreadDesktop};

const TURNS: [(ColorMode, bool); 3] = [
    (ColorMode::Dark, true),
    (ColorMode::Light, false),
    (ColorMode::Dark, true),
];

fn save_mode(app: &App, mode: ColorMode) {
    let mut settings = app.snapshot().settings;
    settings.set_color_mode(mode);
    app.update_settings_quiet(settings).unwrap();
}

fn start_light(app: &App) {
    save_mode(app, ColorMode::Light);
}

/// Opens a dialog that stays open without a loop of its own, and stops its timer: what it does
/// afterwards it does because another window told it.
unsafe fn open_dialog(owner: HWND, app: &App, title: &str, kind: DialogKind) -> HWND {
    let request = DialogRequest {
        title,
        width: 700,
        height: 560,
        kind,
        origin: None,
        launch: None,
        modeless: true,
    };
    let dialog = show_modeless(owner, app.clone(), request);
    KillTimer(dialog, TIMER_DIALOG);
    dialog
}

unsafe fn open_links(window: &MainWindow) -> HWND {
    let page = PageLinks {
        page_url: "https://site.example/list".into(),
        links: vec![PageLink {
            url: "https://files.example/a.zip".into(),
            label: "File".into(),
        }],
        truncated: false,
    };
    show_page_links(window.hwnd, window.app.clone(), page, None);
    let links = link_windows(window)[0];
    KillTimer(links, TIMER_DIALOG);
    links
}

unsafe fn list_back(list: HWND) -> u32 {
    SendMessageW(list, LVM_GETBKCOLOR, 0, 0) as u32
}

/// What is not in the colours of the `dark` scheme, or of the light one, in `windows`.
unsafe fn wrong_colours(windows: &[(&str, HWND)], dark: bool) -> Vec<String> {
    let mut wrong = Vec::new();
    for &(name, window) in windows {
        if window_class(window) != CLASS_CARD {
            if scheme_dark(window) != dark {
                wrong.push(format!("{name}: the scheme"));
            }
            if stored(window) != Some(dark as i32) {
                wrong.push(format!("{name}: the title bar"));
            }
        }
        let foreign = foreign_share(&picture(window), dark);
        if foreign >= 15.0 {
            wrong.push(format!("{name}: {foreign:.0} % of the picture"));
        }
    }
    wrong
}

#[test]
fn every_open_window_follows_a_saved_colour_mode_at_once() {
    for in_modern in [false, true] {
        for hidden in [false, true] {
            on_main_window(in_modern, start_light, |window| unsafe {
                let app = window.app.clone();
                let (main, raw) = (window.hwnd, window.raw);
                let links = open_links(window);
                let add = open_dialog(main, &app, "New download", add_kind());
                let logins = open_dialog(add, &app, "Logins", logins_kind());
                let panel = open_card(main, app.clone(), CardKind::Panel);
                KillTimer(panel, TIMER_CARD);
                if hidden {
                    ShowWindow(main, SW_HIDE);
                }

                let faults = Rc::new(RefCell::new(None));
                let found = faults.clone();
                when_shown(CLASS_ALERT, move |alert| {
                    let mut wrong = Vec::new();
                    let mut windows = vec![
                        ("page links", links),
                        ("New download", add),
                        ("logins", logins),
                        ("panel", panel),
                        ("alert", alert),
                    ];
                    if !hidden {
                        windows.push(("main window", main));
                    }
                    for (mode, dark) in TURNS {
                        save_mode(&app, mode);
                        refresh(&mut *raw, false);
                        pump_messages();
                        let mut now = wrong_colours(&windows, dark);
                        if scheme_dark(main) != dark {
                            now.push("main window: the scheme".into());
                        }
                        for (name, owner, list) in [
                            ("page links", links, GetDlgItem(links, K_LIST)),
                            ("main window", main, (*raw).list),
                        ] {
                            let back = match (modern(), dark) {
                                (true, _) => main_palette(owner).card,
                                (false, true) => DARK_BACKGROUND,
                                (false, false) => GetSysColor(COLOR_WINDOW),
                            };
                            if list_back(list) != back {
                                now.push(format!("{name}: the list"));
                            }
                        }
                        wrong.extend(now.into_iter().map(|what| format!("{mode:?}, {what}")));
                    }
                    *found.borrow_mut() = Some(wrong);
                    SendMessageW(alert, WM_COMMAND, IDOK as usize, 0);
                });
                run_alert(logins, "A message", "Title", MB_OK);
                let faults = faults.take().expect("the alert is shown");
                assert!(
                    faults.is_empty(),
                    "modern {in_modern}, main window hidden {hidden}: {faults:#?}"
                );
            });
        }
    }
}

/// The offer of an update has no owner and runs its messages on a thread of its own.
#[test]
fn an_alert_on_another_thread_follows_a_saved_colour_mode() {
    for in_modern in [false, true] {
        on_main_window(in_modern, start_light, |window| unsafe {
            let desktop = GetThreadDesktop(GetCurrentThreadId()) as usize;
            let mut wrong = Vec::new();
            std::thread::scope(|scope| {
                let offer = scope.spawn(move || {
                    assert_ne!(SetThreadDesktop(desktop as _), 0, "the thread moves over");
                    set_modern(in_modern);
                    run_alert(null_mut(), "A message", "Title", MB_OK)
                });
                let class = wide(CLASS_ALERT);
                let limit = Instant::now() + Duration::from_secs(10);
                let mut alert: HWND = null_mut();
                while alert.is_null() && Instant::now() < limit && !offer.is_finished() {
                    pump_messages();
                    std::thread::sleep(Duration::from_millis(20));
                    let found = FindWindowW(class.as_ptr(), null());
                    if !found.is_null() && IsWindowVisible(found) != 0 {
                        alert = found;
                    }
                }
                if alert.is_null() {
                    wrong.push("no alert is shown".to_string());
                }
                for (mode, dark) in TURNS {
                    save_mode(&window.app, mode);
                    refresh(&mut *window.raw, false);
                    let start = Instant::now();
                    pump_messages();
                    if start.elapsed() >= Duration::from_millis(900) {
                        wrong.push(format!("{mode:?}: the main window waits for the alert"));
                    }
                    for (name, hwnd) in [("alert", alert), ("main window", window.hwnd)] {
                        if scheme_dark(hwnd) != dark || stored(hwnd) != Some(dark as i32) {
                            wrong.push(format!("{mode:?}: {name}"));
                        }
                    }
                }
                PostMessageW(alert, WM_CLOSE, 0, 0);
                while !offer.is_finished() {
                    pump_messages();
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
            assert!(wrong.is_empty(), "modern {in_modern}: {wrong:#?}");
        });
    }
}

#[test]
fn a_card_follows_windows_at_once() {
    for in_modern in [false, true] {
        let follow_windows = |app: &App| save_mode(app, ColorMode::System);
        on_main_window(in_modern, follow_windows, |window| unsafe {
            let panel = open_card(window.hwnd, window.app.clone(), CardKind::Panel);
            KillTimer(panel, TIMER_CARD);
            pump_messages();
            for dark in [true, false] {
                set_apps_use_light_theme(Some(!dark as u32));
                let area = wide("ImmersiveColorSet");
                SendMessageW(panel, WM_SETTINGCHANGE, 0, area.as_ptr() as LPARAM);
                let foreign = foreign_share(&picture(panel), dark);
                assert!(
                    foreign < 15.0,
                    "modern {in_modern}, dark {dark}: {foreign:.0} % of the card"
                );
            }
        });
    }
}

/// The text colour `tip` draws with.
unsafe fn tip_text(tip: HWND) -> u32 {
    const TTP_STANDARD: i32 = 1;
    let theme = OpenThemeData(tip, wide("Tooltip").as_ptr());
    assert_ne!(theme, 0, "the tooltip has a theme");
    let mut colour = 0;
    let result = GetThemeColor(theme, TTP_STANDARD, 0, TMT_TEXTCOLOR as i32, &mut colour);
    CloseThemeData(theme);
    assert!(result >= 0, "{result:#x}");
    colour
}

#[test]
fn tooltips_have_the_colours_of_their_window() {
    for in_modern in [false, true] {
        on_main_window(in_modern, start_light, |window| unsafe {
            let add = open_dialog(window.hwnd, &window.app, "New download", add_kind());
            let links = open_links(window);
            let list_tip = |list: HWND| SendMessageW(list, LVM_GETTOOLTIPS, 0, 0) as HWND;
            let mut tips = vec![
                ("the main list", list_tip(window.list())),
                ("the page links", list_tip(GetDlgItem(links, K_LIST))),
            ];
            if in_modern {
                tips.push(("the command row", (*window.raw).tooltip));
            }
            let mut error = owned_windows(add);
            error.retain(|&tip| window_class(tip) == "tooltips_class32");
            tips.push(("the error line", error[0]));
            for (mode, dark) in TURNS {
                save_mode(&window.app, mode);
                refresh(&mut *window.raw, false);
                pump_messages();
                for &(name, tip) in &tips {
                    let text = tip_text(tip);
                    assert_eq!(
                        text & 0xff > 0x80,
                        dark,
                        "modern {in_modern}, {mode:?}, {name}: text {text:#x}"
                    );
                }
            }
        });
    }
}
