//! The update of the app: its card, the commands that lead to it and the exits that install it.

use super::*;
use crate::update::{StagedUpdate, UpdateManifest, UpdateProgress, UpdateView};
use windows_sys::Win32::UI::Accessibility::ROLE_SYSTEM_ALERT;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;

const VERSION: &str = "9999.0.0";

fn download(app: &App, downloaded: u64) {
    app.updates().work(UpdateProgress {
        version: VERSION.into(),
        message: "Downloading the update".into(),
        downloaded,
        total: Some(100 << 20),
    });
}

/// A verified Setup waits. No test runs it, so there is no file.
fn wait(app: &App, setup: PathBuf) {
    app.updates().end_work(Some(StagedUpdate {
        manifest: UpdateManifest {
            version: VERSION.into(),
            url: String::new(),
            sha256: "0".repeat(64),
        },
        setup,
    }));
}

fn waits(app: &App) -> bool {
    app.updates().view() == Some(UpdateView::Ready(VERSION.into()))
}

/// The one card on the screen.
unsafe fn card() -> HWND {
    let cards = thread_windows(CLASS_CARD);
    assert_eq!(cards.len(), 1, "one card");
    UpdateWindow(cards[0]);
    cards[0]
}

unsafe fn buttons(card: HWND) -> Vec<String> {
    let mut found = Vec::new();
    let mut button = GetWindow(card, GW_CHILD);
    while !button.is_null() {
        found.push(text(button));
        button = GetWindow(button, GW_HWNDNEXT);
    }
    found
}

unsafe fn key(window: &MainWindow, key: u16) {
    let mut message: MSG = zeroed();
    message.hwnd = GetFocus();
    message.message = WM_KEYDOWN;
    message.wParam = key as usize;
    assert!(dialog_message(window.hwnd, &message), "the key is taken");
}

unsafe fn menu_label(menu: HMENU, id: i32) -> String {
    let mut label = [0u16; 128];
    let length = GetMenuStringW(menu, id as u32, label.as_mut_ptr(), 128, MF_BYCOMMAND);
    String::from_utf16_lossy(&label[..length as usize])
}

/// Lets the card read the update, as its timer does.
unsafe fn tick(card: HWND) {
    SendMessageW(card, WM_TIMER, 7, 0);
}

#[test]
fn an_update_downloads_beside_the_window_and_then_waits_for_the_user() {
    in_each_theme(|window| unsafe {
        let ui = window.raw;
        download(&window.app, 25 << 20);
        let other = other_window();
        SetActiveWindow(other);
        refresh(&mut *ui, false);
        let shown = card();
        assert_eq!(GetActiveWindow(), other, "the keyboard stays where it is");
        assert_ne!(IsWindowEnabled(window.hwnd), 0, "the app stays usable");
        assert_eq!(text(shown), format!("SSDownload update {VERSION}"));
        assert_eq!(buttons(shown), ["Close"]);
        let line = window.status_text();
        assert!(
            line.contains("Downloading the update") && line.contains("25%"),
            "{line}"
        );

        // Closed, it stays closed while the download goes on.
        SendMessageW(shown, WM_CLOSE, 0, 0);
        download(&window.app, 50 << 20);
        refresh(&mut *ui, false);
        assert!(thread_windows(CLASS_CARD).is_empty());
        assert!(window.status_text().contains("50%"));
        // The command that offered the update brings it back.
        main_command(&mut *ui, ID_INSTALL_UPDATE, 0);
        assert_eq!(text(GetFocus()), "Close");
        SendMessageW(card(), WM_CLOSE, 0, 0);

        wait(&window.app, PathBuf::new());
        SetActiveWindow(other);
        refresh(&mut *ui, false);
        let shown = card();
        assert_eq!(GetActiveWindow(), other, "the keyboard stays where it is");
        let style = GetWindowLongPtrW(shown, GWL_EXSTYLE) as u32;
        assert_ne!(style & WS_EX_TOPMOST, 0, "it is above the other windows");
        assert_eq!(
            style & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE),
            0,
            "Alt+Tab and the taskbar reach it"
        );
        let (name, role) = announced(shown);
        assert_eq!(name, format!("SSDownload {VERSION} is ready to install"));
        assert_eq!(role, ROLE_SYSTEM_ALERT);
        let description = accessible_description(shown);
        assert!(description.contains("when you exit"), "{description}");
        assert_eq!(buttons(shown), ["Restart now", "Later"]);
        assert!(!window.app.quit_requested(), "nothing quits");
        assert!(!window.status_text().contains("Downloading the update"));

        // Alt+Tab puts the keyboard on the button that changes nothing.
        SetActiveWindow(shown);
        assert_eq!(text(GetFocus()), "Later");
        key(window, VK_RETURN);
        assert_eq!(IsWindow(shown), 0);
        refresh(&mut *ui, false);
        assert!(thread_windows(CLASS_CARD).is_empty(), "it is told once");
        assert!(waits(&window.app), "Later keeps the update");
        DestroyWindow(other);
    });
}

#[test]
fn an_update_that_waits_is_announced_and_its_commands_open_the_choice_again() {
    in_each_theme(|window| unsafe {
        let ui = window.raw;
        wait(&window.app, PathBuf::new());
        refresh(&mut *ui, false);
        SendMessageW(card(), WM_CLOSE, 0, 0);
        let restart = format!("Restart to update ({VERSION})");
        let title = text(window.hwnd);
        assert!(title.ends_with(&restart), "{title}");
        let label = menu_label(GetMenu(window.hwnd), ID_INSTALL_UPDATE);
        assert_eq!(label.replace('&', ""), format!("{restart}..."));
        let tray = tray_menu(
            &(*ui).snapshot.settings,
            crate::update::announced(&window.app),
            false,
            false,
        );
        assert_eq!(menu_label(tray, ID_INSTALL_UPDATE), format!("{restart}..."));
        DestroyMenu(tray);

        for command in [ID_INSTALL_UPDATE, ID_UPDATE_CHECK] {
            main_command(&mut *ui, command, 0);
            let shown = card();
            assert_eq!(GetActiveWindow(), shown, "the user asked for it");
            assert_eq!(text(GetFocus()), "Restart now");
            key(window, VK_ESCAPE);
            assert_eq!(IsWindow(shown), 0, "Escape means later");
            assert!(waits(&window.app));
        }
        assert!(!window.app.quit_requested());
    });
}

#[test]
fn an_update_that_becomes_ready_reaches_a_user_whose_app_is_in_the_tray_once_notices_are_wanted() {
    in_each_theme(|window| unsafe {
        let ui = window.raw;
        ShowWindow(window.hwnd, SW_HIDE);
        wait(&window.app, PathBuf::new());
        NOTIFICATION_STATE.set(QUNS_RUNNING_D3D_FULL_SCREEN);
        refresh(&mut *ui, false);
        assert!(thread_windows(CLASS_CARD).is_empty(), "a game runs");
        NOTIFICATION_STATE.set(QUNS_ACCEPTS_NOTIFICATIONS);
        (*ui).quiet_until = Some(Instant::now() + Duration::from_secs(60));
        refresh(&mut *ui, false);
        assert!(
            thread_windows(CLASS_CARD).is_empty(),
            "the user wants quiet"
        );
        (*ui).quiet_until = None;
        refresh(&mut *ui, false);
        assert_eq!(buttons(card()), ["Restart now", "Later"]);
        assert_eq!(IsWindowVisible(window.hwnd), 0, "the app stays in the tray");
        SendMessageW(card(), WM_CLOSE, 0, 0);
    });
}

#[test]
fn a_card_of_an_update_follows_it_and_leaves_with_it() {
    in_each_theme(|window| unsafe {
        download(&window.app, 0);
        refresh(&mut *window.raw, false);
        let shown = card();
        let height = |hwnd| {
            let mut area: RECT = zeroed();
            GetWindowRect(hwnd, &mut area);
            area.bottom - area.top
        };
        let before = height(shown);
        SetActiveWindow(shown);
        assert_eq!(text(GetFocus()), "Close");
        wait(&window.app, PathBuf::new());
        tick(shown);
        UpdateWindow(shown);
        assert_eq!(buttons(shown), ["Restart now", "Later"]);
        assert_ne!(height(shown), before, "it takes the size of its texts");
        assert_eq!(
            text(GetFocus()),
            "Later",
            "a key meant for Close does not restart the app"
        );
        // The Setup or the download failed: a dialog tells it.
        window.app.updates().end_work(None);
        tick(shown);
        assert_eq!(IsWindow(shown), 0);
    });
}

#[test]
fn restart_now_checks_the_setup_first_and_keeps_the_app_open_meanwhile() {
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::CreateNamedPipeW;
    in_each_theme(|window| unsafe {
        // A file whose reading does not end, so no helper is ever started. The pipe stays open
        // until the process of the tests is gone.
        let name = format!(r"\\.\pipe\ssdownload-test-{}", uuid::Uuid::new_v4());
        let pipe = CreateNamedPipeW(
            wide(&name).as_ptr(),
            PIPE_ACCESS_DUPLEX,
            0,
            1,
            64,
            64,
            0,
            null(),
        );
        assert_ne!(pipe, INVALID_HANDLE_VALUE);
        wait(&window.app, name.into());
        refresh(&mut *window.raw, false);
        let shown = card();
        SendMessageW(GetWindow(shown, GW_CHILD), BM_CLICK, 0, 0);
        assert!(
            matches!(window.app.updates().view(), Some(UpdateView::Restart(_))),
            "the check runs"
        );
        UpdateWindow(shown);
        assert_eq!(buttons(shown), ["Close"], "it is pressed once");
        refresh(&mut *window.raw, false);
        assert!(window.status_text().contains("Verifying the update"));
        assert!(!window.app.quit_requested());
        window.app.updates().withdraw();
        SendMessageW(shown, WM_CLOSE, 0, 0);
    });
}

#[test]
fn only_an_exit_of_the_user_installs_the_update_that_waits() {
    type Exit = unsafe fn(&mut MainWindow);
    let exits: [(&str, Exit, bool); 5] = [
        (
            "the Exit command",
            |window| unsafe { main_command(&mut *window.raw, ID_EXIT, 0) },
            true,
        ),
        (
            "closing the window that exits",
            |window| unsafe {
                (*window.raw).snapshot.settings.close_to_tray = false;
                SendMessageW(window.hwnd, WM_CLOSE, 0, 0);
            },
            true,
        ),
        (
            "closing the window to the tray",
            |window| unsafe {
                (*window.raw).snapshot.settings.close_to_tray = true;
                SendMessageW(window.hwnd, WM_CLOSE, 0, 0);
            },
            false,
        ),
        (
            "another program",
            |window| unsafe {
                window.app.dispatch(Action::Quit).unwrap();
                refresh(&mut *window.raw, false);
                assert!((*window.raw).exiting);
            },
            false,
        ),
        (
            "the end of the session, also after the user's exit",
            |window| unsafe {
                main_command(&mut *window.raw, ID_EXIT, 0);
                SendMessageW(window.hwnd, WM_ENDSESSION, 1, 0);
            },
            false,
        ),
    ];
    for (name, exit, installs) in exits {
        in_each_theme(|window| unsafe {
            wait(&window.app, PathBuf::new());
            exit(window);
            assert_eq!(window.app.updates().installs_on_exit(), installs, "{name}");
        });
    }
}
