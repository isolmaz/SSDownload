//! The second page of the setup wizard, over installs that ask a loopback server in the place of
//! GitHub.

use super::super::*;
use super::dialogs::face_of;
use super::main_window::{announced, on_main_window, run_until, when_shown};
use super::{
    command, default_id, on_private_desktop, press, settings_kind, tick, tools_install_failed,
    tools_install_running, wizard_kind, HiddenDialog,
};
use crate::tools::tests::{install_active, unlock_active, Github, SilentGithub};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SetActiveWindow, VK_ESCAPE, VK_RETURN};

/// Runs `body` in English in each theme, on a hidden first page over a new profile that `seed`
/// has filled and whose installs ask the `SilentGithub`.
fn on_first_page(seed: impl Fn(&App) + Sync, body: impl Fn(&HiddenDialog, SilentGithub) + Sync) {
    for in_modern in [false, true] {
        on_private_desktop(|| {
            set_modern(in_modern);
            crate::i18n::with_language("en", || {
                let github = SilentGithub::new();
                let dialog = HiddenDialog::seeded(wizard_kind(true), 576, 412, |app| {
                    github.serve(app.paths());
                    app.update_settings_quiet(Settings::first_run()).unwrap();
                    seed(app);
                });
                body(&dialog, github);
                unlock_active(dialog.app().paths());
            });
        });
    }
}

fn page(dialog: &HiddenDialog) -> Option<&WizardToolsFields> {
    if !dialog.is_open() {
        return None;
    }
    match dialog.kind() {
        DialogKind::WizardTools(f) => Some(f),
        _ => None,
    }
}

/// What the page shows: its title, the step, the button that leaves it, whether it offers another
/// try and whether it has a progress bar.
#[derive(Debug, PartialEq)]
struct Shown {
    title: String,
    step: String,
    leave: String,
    retry: bool,
    bar: bool,
}

fn shown(dialog: &HiddenDialog) -> Shown {
    let f = page(dialog).expect("the second page is up");
    unsafe {
        let on = |control| GetWindowLongW(control, GWL_STYLE) as u32 & WS_VISIBLE != 0;
        Shown {
            title: text(f.title),
            step: text(f.step),
            leave: text(GetDlgItem(dialog.hwnd, D_CANCEL)),
            retry: on(GetDlgItem(dialog.hwnd, ID_WIZARD_RETRY)),
            bar: on(f.bar),
        }
    }
}

fn wait_for_title(dialog: &HiddenDialog, title: &str) {
    run_until(title, || shown(dialog).title == title);
}

const RUNNING: &str = "Installing video and audio support";
const READY: &str = "Video and audio support is ready.";
const FAILED: &str = "Video and audio support could not be installed";

fn install_by_the_app(app: &App) {
    app.dispatch(Action::InstallTools {
        request_id: None,
        force_update: false,
        automatic: true,
    })
    .unwrap();
}

#[test]
fn start_leads_to_the_second_page_only_while_media_tools_are_missing() {
    on_first_page(
        |_| {},
        |dialog, _github| {
            command(dialog, ID_WIZARD_START);
            let snapshot = dialog.app().snapshot();
            assert_eq!(snapshot.settings.onboarding_version, ONBOARDING_VERSION);
            assert!(snapshot.installing_tools, "the page started the install");
            assert_eq!(shown(dialog).title, RUNNING);
        },
    );
    on_first_page(
        |app| install_active(app.paths(), "set", chrono::Utc::now().timestamp()),
        |dialog, _github| {
            command(dialog, ID_WIZARD_START);
            assert!(!dialog.is_open(), "the tools are there");
            assert!(dialog.app().snapshot().tools_id.is_none());
        },
    );
    on_first_page(
        |app| {
            let mut settings = app.snapshot().settings;
            settings.debug_mode = true;
            app.update_settings_quiet(settings).unwrap();
        },
        |dialog, _github| {
            command(dialog, ID_WIZARD_START);
            assert!(!dialog.is_open(), "developer mode has no second page");
            assert!(dialog.app().snapshot().tools_id.is_none());
        },
    );
}

#[test]
fn the_page_shows_the_install_the_app_has_begun_and_its_failure() {
    on_first_page(install_by_the_app, |dialog, github| {
        let begun = dialog.app().snapshot().tools_id;
        assert!(begun.is_some());
        command(dialog, ID_WIZARD_START);
        let running = shown(dialog);
        assert_eq!(running.title, RUNNING);
        assert_eq!(running.leave, "Continue in the background");
        assert!(running.bar && !running.retry);
        assert_eq!(dialog.app().snapshot().tools_id, begun);

        let github = Github::answer(github);
        wait_for_title(dialog, FAILED);
        let failed = shown(dialog);
        let snapshot = dialog.app().snapshot();
        assert_eq!(Some(&failed.step), snapshot.tools_error.as_ref());
        assert!(!failed.step.is_empty());
        assert_eq!(failed.leave, "Continue without them");
        assert!(failed.retry && !failed.bar);
        assert_eq!(snapshot.tools_id, begun);
        assert_eq!(github.installs(), 1);
    });
}

#[test]
fn an_install_that_failed_before_start_shows_its_reason_and_is_not_repeated() {
    on_first_page(install_by_the_app, |dialog, github| {
        let begun = dialog.app().snapshot().tools_id;
        let github = Github::answer(github);
        run_until("the install has failed", || {
            !dialog.app().snapshot().installing_tools
        });
        command(dialog, ID_WIZARD_START);
        assert_eq!(shown(dialog).title, FAILED);
        assert_eq!(dialog.app().snapshot().tools_id, begun);
        assert_eq!(github.installs(), 1);
    });
}

#[test]
fn try_again_starts_one_install_and_only_one() {
    on_first_page(
        |_| {},
        |dialog, github| unsafe {
            command(dialog, ID_WIZARD_START);
            let _github = Github::answer(github);
            wait_for_title(dialog, FAILED);
            let first = dialog.app().snapshot().tools_id;
            let github = SilentGithub::new();
            github.serve(dialog.app().paths());
            let retry = GetDlgItem(dialog.hwnd, ID_WIZARD_RETRY);
            ShowWindow(dialog.hwnd, SW_SHOW);
            SetActiveWindow(dialog.hwnd);
            SetFocus(retry);
            command(dialog, ID_WIZARD_RETRY);
            let second = dialog.app().snapshot().tools_id;
            assert_ne!(first, second);
            let leave = GetDlgItem(dialog.hwnd, D_CANCEL);
            assert_eq!(GetFocus(), leave, "the hidden button gave the focus on");
            // A second press that was on its way.
            command(dialog, ID_WIZARD_RETRY);
            assert_eq!(dialog.app().snapshot().tools_id, second);
            assert_eq!(
                shown(dialog),
                Shown {
                    step: shown(dialog).step,
                    title: RUNNING.into(),
                    leave: "Continue in the background".into(),
                    retry: false,
                    bar: true,
                }
            );
            let github = Github::answer(github);
            wait_for_title(dialog, FAILED);
            assert_eq!(github.installs(), 1);
        },
    );
}

#[test]
fn neither_the_page_nor_try_again_takes_a_yt_dlp_that_is_new() {
    on_first_page(
        |_| {},
        |dialog, github| {
            command(dialog, ID_WIZARD_START);
            let github = Github::answer_with_a_new_release(github);
            wait_for_title(dialog, FAILED);
            command(dialog, ID_WIZARD_RETRY);
            wait_for_title(dialog, FAILED);
            assert_eq!(github.installs(), 2);
            assert_eq!(github.downloads(), [0, 0, 0]);
        },
    );
}

#[test]
fn the_window_has_room_for_the_page_and_the_title_keeps_its_face_at_another_scale() {
    on_first_page(
        |_| {},
        |dialog, _github| unsafe {
            command(dialog, ID_WIZARD_START);
            let mut frame: RECT = zeroed();
            GetWindowRect(dialog.hwnd, &mut frame);
            let dlg = &mut *dialog.raw;
            let height = wizard_tools_window_height(modern());
            assert_eq!(frame.bottom - frame.top, scale(height, dlg.dpi));
            for state in [tools_install_running, tools_install_failed] {
                state(dialog);
                assert_eq!(dlg.scroll_range.get(), 0);
            }
            dialog_dpi(dlg);
            let DialogKind::WizardTools(f) = &dlg.kind else {
                unreachable!()
            };
            let font = SendMessageW(f.title, WM_GETFONT, 0, 0) as HFONT;
            assert_eq!(font, f.title_font);
            assert!(face_of(font).1 >= 600);
        },
    );
}

#[test]
fn a_finished_install_is_told_and_the_button_finishes() {
    on_first_page(
        |_| {},
        |dialog, github| {
            command(dialog, ID_WIZARD_START);
            let _github = Github::answer(github);
            wait_for_title(dialog, FAILED);
            // Another process, such as the installer, has put the tools in place meanwhile.
            let now = chrono::Utc::now().timestamp();
            install_active(dialog.app().paths(), "set", now);
            command(dialog, ID_WIZARD_RETRY);
            wait_for_title(dialog, READY);
            assert_eq!(
                shown(dialog),
                Shown {
                    title: READY.into(),
                    step: String::new(),
                    leave: "Finish".into(),
                    retry: false,
                    bar: true,
                }
            );
            assert_eq!(default_id(dialog), D_CANCEL as u32);
            assert!(press(dialog, VK_RETURN));
            assert!(!dialog.is_open());
        },
    );
}

#[test]
fn an_install_that_cannot_start_tells_why_until_one_runs() {
    use crate::model::ToolInfo;
    on_first_page(
        |_| {},
        |dialog, _github| unsafe {
            command(dialog, ID_WIZARD_START);
            let DialogKind::WizardTools(f) = &mut (*dialog.raw).kind else {
                unreachable!()
            };
            f.refused = Some("Pause the downloads.".into());
            let mut snapshot = dialog.app().snapshot();
            snapshot.installing_tools = false;
            // The page trusts the refusal over a record of tools that turned out damaged.
            snapshot.tools = vec![ToolInfo {
                installed: true,
                ..snapshot.tools[0].clone()
            }];
            refresh_wizard_tools(&*dialog.raw, f, &snapshot);
            assert_eq!(shown(dialog).step, "Pause the downloads.");
            snapshot.installing_tools = true;
            refresh_wizard_tools(&*dialog.raw, f, &snapshot);
            snapshot.installing_tools = false;
            refresh_wizard_tools(&*dialog.raw, f, &snapshot);
            assert_eq!(shown(dialog).title, READY);
        },
    );
}

#[test]
fn a_running_install_shows_its_step_and_percent_in_the_words_of_the_app() {
    on_first_page(
        |_| {},
        |dialog, _github| unsafe {
            command(dialog, ID_WIZARD_START);
            let mut snapshot = dialog.app().snapshot();
            assert!(snapshot.installing_tools);
            let DialogKind::WizardTools(f) = &mut (*dialog.raw).kind else {
                unreachable!()
            };
            let mut show = |name: &str, total| {
                snapshot.tool_progress = Some(ToolProgress {
                    name: name.into(),
                    message: "Downloading".into(),
                    downloaded: 45,
                    total,
                });
                refresh_wizard_tools(&*dialog.raw, f, &snapshot);
                let moving = GetWindowLongW(f.bar, GWL_STYLE) as u32 & PBS_MARQUEE != 0;
                let position = SendMessageW(f.bar, PBM_GETPOS, 0, 0);
                (text(f.step), moving, position)
            };
            let (step, moving, position) = show("FFmpeg", Some(100));
            assert_eq!(step, "converter: Downloading · 45%");
            assert!(!moving);
            assert_eq!(position, 45);
            let (step, moving, _) = show("Runtime", None);
            assert_eq!(step, "Runtime: Downloading");
            assert!(moving, "work without a size has no percent");
            let (name, _) = announced(f.bar);
            assert_eq!(name, "Media components");
        },
    );
}

#[test]
fn leaving_the_page_closes_the_wizard_and_the_install_goes_on() {
    let ways: [fn(&HiddenDialog); 3] = [
        |dialog| command(dialog, D_CANCEL),
        |dialog| assert!(press(dialog, VK_ESCAPE)),
        |dialog| unsafe {
            SendMessageW(dialog.hwnd, WM_CLOSE, 0, 0);
        },
    ];
    for leave in ways {
        on_first_page(
            |_| {},
            |dialog, github| {
                command(dialog, ID_WIZARD_START);
                assert_eq!(shown(dialog).title, RUNNING);
                leave(dialog);
                assert!(!dialog.is_open());
                let snapshot = dialog.app().snapshot();
                assert!(snapshot.installing_tools, "the install goes on");
                assert_eq!(snapshot.settings.onboarding_version, ONBOARDING_VERSION);
                let github = Github::answer(github);
                run_until("the install has ended by itself", || {
                    !dialog.app().snapshot().installing_tools
                });
                assert_eq!(github.installs(), 1);
            },
        );
    }
}

/// Reopens the wizard from Settings, presses Start, and tells the title of the second page that
/// came up, which is left again.
fn reopened_from_settings(installed: bool) -> Option<String> {
    on_private_desktop(|| unsafe {
        crate::i18n::with_language("en", || {
            let github = SilentGithub::new();
            let kind = settings_kind(UiMode::Simple);
            let dialog = HiddenDialog::seeded(kind, 760, 620, |app| {
                github.serve(app.paths());
                if installed {
                    install_active(app.paths(), "set", chrono::Utc::now().timestamp());
                }
            });
            let second = Rc::new(RefCell::new(None));
            let found = second.clone();
            let ran = when_shown(CLASS_DIALOG, move |wizard| {
                SendMessageW(wizard, WM_COMMAND, ID_WIZARD_START as usize, 0);
                let state = dialog_state(wizard);
                if !state.is_null() {
                    if let DialogKind::WizardTools(f) = &(*state).kind {
                        *found.borrow_mut() = Some(text(f.title));
                    }
                    SendMessageW(wizard, WM_COMMAND, D_CANCEL as usize, 0);
                }
            });
            command(&dialog, ID_SETTINGS_REOPEN_WIZARD);
            assert!(ran.get(), "the wizard came up");
            assert_eq!(dialog.app().snapshot().installing_tools, !installed);
            unlock_active(dialog.app().paths());
            second.take()
        })
    })
}

#[test]
fn a_wizard_reopened_from_settings_has_a_second_page_only_without_the_tools() {
    assert_eq!(reopened_from_settings(true), None);
    assert_eq!(reopened_from_settings(false).as_deref(), Some(RUNNING));
}

#[test]
fn the_wizard_of_a_start_in_the_tray_shows_the_install_that_start_began() {
    for in_modern in [false, true] {
        let github = SilentGithub::new();
        let seed = |app: &App| github.serve(app.paths());
        on_main_window(in_modern, seed, |window| unsafe {
            let ui = &mut *window.raw;
            let mut upkeep = crate::upkeep::Upkeep::default();
            upkeep.tick(&window.app, &ui.snapshot);
            let begun = window.app.snapshot().tools_id;
            assert!(begun.is_some(), "the start began an install");
            let title = Rc::new(Cell::new(String::new()));
            let found = title.clone();
            let ran = when_shown(CLASS_DIALOG, move |wizard| {
                SendMessageW(wizard, WM_COMMAND, ID_WIZARD_START as usize, 0);
                let state = dialog_state(wizard);
                if !state.is_null() {
                    if let DialogKind::WizardTools(f) = &(*state).kind {
                        found.set(text(f.title));
                    }
                    SendMessageW(wizard, WM_COMMAND, D_CANCEL as usize, 0);
                }
            });
            // The profile of these windows has finished the wizard.
            ui.wizard_pending = true;
            SendMessageW(window.hwnd, WM_SHOW_WIZARD, 0, 0);
            assert!(ran.get(), "the wizard came up");
            assert_eq!(title.take(), RUNNING);
            assert!(!ui.wizard_pending);
            assert_eq!(window.app.snapshot().tools_id, begun);
            refresh(ui, false);
            // The line first keeps "Settings saved." for a while.
            ui.message_until.set(None);
            refresh(ui, false);
            let status = text(ui.status);
            assert!(
                status.starts_with("Downloading required dependencies"),
                "{status}"
            );
        });
    }
}

#[test]
fn a_quit_request_closes_the_second_page() {
    on_first_page(
        |_| {},
        |dialog, _github| {
            command(dialog, ID_WIZARD_START);
            tick(dialog);
            assert!(dialog.is_open());
            dialog.app().dispatch(Action::Quit).unwrap();
            run_until("the page is closed", || !dialog.is_open());
        },
    );
}
