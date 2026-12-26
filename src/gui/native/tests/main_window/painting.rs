//! What a window paints while its colours change or while it opens. Each paint is looked at when it
//! is done and not only at the end, because the screen can show every one of them. And what a
//! window still shows of its old size after it got another one, and whose frame it has.

use super::super::dialogs::{every_dialog, foreign_share, picture, unfold};
use super::*;
use crate::model::{PageLink, PageLinks};
use std::collections::BTreeSet;

/// What one `WM_PAINT` left of a window.
struct Paint {
    window: HWND,
    class: String,
    surface: Vec<u32>,
    /// Whether the screen left the window out at that time.
    unseen: bool,
}

thread_local! {
    static PAINTS: RefCell<Vec<Paint>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "system" fn note_paint(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let sent = &*(lparam as *const CWPRETSTRUCT);
        if sent.message == WM_PAINT {
            let paint = Paint {
                window: sent.hwnd,
                class: window_class(sent.hwnd),
                surface: surface(sent.hwnd),
                unseen: cloaked(GetAncestor(sent.hwnd, GA_ROOT)),
            };
            PAINTS.with_borrow_mut(|paints| paints.push(paint));
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

/// Every paint of this thread's windows until `act` returns.
unsafe fn paints_during(act: impl FnOnce()) -> Vec<Paint> {
    let hook = SetWindowsHookExW(
        WH_CALLWNDPROCRET,
        Some(note_paint),
        null_mut(),
        GetCurrentThreadId(),
    );
    assert!(!hook.is_null(), "the paints can be watched");
    PAINTS.take();
    act();
    UnhookWindowsHookEx(hook);
    PAINTS.take()
}

unsafe fn cloaked(window: HWND) -> bool {
    let mut state = 0u32;
    DwmGetWindowAttribute(
        window,
        DWMWA_CLOAKED as u32,
        (&mut state as *mut u32).cast(),
        size_of::<u32>() as u32,
    );
    state != 0
}

/// What `window` shows where no other control lies on it; the rest is 0.
unsafe fn surface(window: HWND) -> Vec<u32> {
    let mut client: RECT = zeroed();
    GetClientRect(window, &mut client);
    if client.right <= 0 || client.bottom <= 0 {
        return Vec::new();
    }
    let mut pixels = picture(window);
    let mut own: RECT = zeroed();
    GetWindowRect(window, &mut own);
    let mut cover = |other: HWND, around_counts: bool| {
        let mut area: RECT = zeroed();
        GetWindowRect(other, &mut area);
        let around = area.left <= own.left
            && area.top <= own.top
            && area.right >= own.right
            && area.bottom >= own.bottom;
        if other == window || IsWindowVisible(other) == 0 || (around && !around_counts) {
            return;
        }
        MapWindowPoints(null_mut(), window, (&mut area as *mut RECT).cast(), 2);
        let left = area.left.clamp(0, client.right) as usize;
        let right = area.right.clamp(0, client.right) as usize;
        for y in area.top.max(0)..area.bottom.min(client.bottom) {
            let row = (y * client.right) as usize;
            pixels[row + left..row + right].fill(0);
        }
    };
    let mut child = GetWindow(window, GW_CHILD);
    while !child.is_null() {
        cover(child, true);
        child = GetWindow(child, GW_HWNDNEXT);
    }
    if window != GetAncestor(window, GA_ROOT) {
        let mut sibling = GetWindow(window, GW_HWNDFIRST);
        while !sibling.is_null() {
            // A group box lies around its controls, not on them.
            cover(sibling, false);
            sibling = GetWindow(sibling, GW_HWNDNEXT);
        }
    }
    pixels
}

/// The classes of the visible windows, `window` and the controls in it, that still wait to be
/// painted.
unsafe fn unpainted(window: HWND) -> Vec<String> {
    unsafe extern "system" fn collect(hwnd: HWND, found: LPARAM) -> BOOL {
        if IsWindowVisible(hwnd) != 0 && GetUpdateRect(hwnd, null_mut(), 0) != 0 {
            (*(found as *mut Vec<String>)).push(window_class(hwnd));
        }
        1
    }
    let mut found: Vec<String> = Vec::new();
    let to = &mut found as *mut _ as LPARAM;
    collect(window, to);
    EnumChildWindows(window, Some(collect), to);
    found
}

/// What the screen could show wrong of the shown `window` while `change` gives it the colours of
/// a scheme: a part in the colours it had before, or one that is not drawn to the end.
unsafe fn wrong_frames(
    window: HWND,
    dark: bool,
    change: impl FnOnce(),
) -> (Vec<Paint>, Vec<String>) {
    pump_messages();
    let mut paints = paints_during(change);
    paints.retain(|paint| GetAncestor(paint.window, GA_ROOT) == window);
    let shown = picture(window);
    pump_messages();
    let mut wrong = Vec::new();
    for paint in &paints {
        let finished = surface(paint.window);
        let open = paint
            .surface
            .iter()
            .zip(&finished)
            .filter(|(then, now)| then != now)
            .count();
        // A caret can blink meanwhile.
        if paint.surface.len() != finished.len() || open * 20 > finished.len() {
            wrong.push(format!(
                "{} is painted with {open} of {} pixels still to change",
                paint.class,
                finished.len()
            ));
        }
    }
    let foreign = foreign_share(&shown, dark);
    if foreign >= 15.0 {
        wrong.push(format!(
            "{foreign:.0} % of the window has the colours of the other scheme"
        ));
    }
    (paints, wrong)
}

/// Tells `window` that Windows is dark or light now.
unsafe fn windows_turns(window: HWND, dark: bool) {
    set_apps_use_light_theme(Some(!dark as u32));
    let area = wide("ImmersiveColorSet");
    SendMessageW(window, WM_SETTINGCHANGE, 0, area.as_ptr() as LPARAM);
}

/// Everything that is wrong while the shown `window` follows Windows to dark and back to light:
/// each change has to paint every part once and at once, and a message that changes nothing, of
/// which Windows sends several, has to paint nothing.
unsafe fn faults_of_following(window: HWND) -> Vec<String> {
    let mut faults = Vec::new();
    for dark in [true, false] {
        let turn = if dark { "to dark" } else { "to light" };
        let mut left = Vec::new();
        let (paints, wrong) = wrong_frames(window, dark, || {
            windows_turns(window, dark);
            left = unpainted(window);
        });
        faults.extend(wrong.into_iter().map(|fault| format!("{turn}: {fault}")));
        if !paints.iter().any(|paint| paint.window == window) {
            faults.push(format!("{turn}: the window is not painted at once"));
        }
        if !left.is_empty() {
            faults.push(format!("{turn}: {left:?} are left to paint"));
        }
        let mut painted = BTreeSet::new();
        for paint in &paints {
            if !painted.insert(paint.window as usize) {
                faults.push(format!("{turn}: {} is painted twice", paint.class));
            }
        }
        let again = paints_during(|| windows_turns(window, dark));
        let again: Vec<String> = again
            .into_iter()
            .map(|paint| paint.class)
            .chain(unpainted(window))
            .collect();
        if !again.is_empty() {
            faults.push(format!("{turn}, told again: {again:?} are painted"));
        }
    }
    faults
}

fn set_mode(app: &App, mode: ColorMode) {
    let mut settings = app.snapshot().settings;
    settings.set_color_mode(mode);
    app.update_settings_quiet(settings).unwrap();
}

fn follow_windows(app: &App) {
    set_mode(app, ColorMode::System);
}

/// Opens the window that lists the links of a page, long enough to fill its list.
unsafe fn open_links(window: &MainWindow) -> HWND {
    let page = PageLinks {
        page_url: "https://site.example/list".into(),
        links: (0..60)
            .map(|index| PageLink {
                url: format!("https://files.example/{index}.zip"),
                label: format!("File {index}"),
            })
            .collect(),
        truncated: false,
    };
    show_page_links(window.hwnd, window.app.clone(), page, None);
    let [links] = page_links::link_windows(window)[..] else {
        panic!("one window opens")
    };
    links
}

unsafe fn list_downloads(window: &MainWindow) {
    window.show_jobs(
        (0..30)
            .map(|index| sample_job(&format!("file-{index}.zip"), JobState::Queued))
            .collect(),
    );
}

#[test]
fn the_main_window_changes_its_colours_in_one_paint() {
    for in_modern in [false, true] {
        on_main_window(in_modern, follow_windows, |window| unsafe {
            list_downloads(window);
            let faults = faults_of_following(window.hwnd);
            assert!(faults.is_empty(), "modern {in_modern}: {faults:#?}");
        });
    }
}

#[test]
fn high_contrast_repaints_an_open_window_although_it_stays_light() {
    for in_modern in [false, true] {
        on_main_window(in_modern, follow_windows, |window| unsafe {
            list_downloads(window);
            let links = open_links(window);
            for hwnd in [window.hwnd, links] {
                for contrast in [true, false] {
                    HIGH_CONTRAST.set(contrast);
                    let paints = paints_during(|| windows_turns(hwnd, false));
                    assert!(
                        paints.iter().any(|paint| paint.window == hwnd),
                        "modern {in_modern}, high contrast {contrast}"
                    );
                    let again = paints_during(|| windows_turns(hwnd, false));
                    assert!(
                        again.is_empty(),
                        "modern {in_modern}, high contrast {contrast}, told again"
                    );
                }
            }
        });
    }
}

#[test]
fn the_window_of_a_page_s_links_changes_its_colours_in_one_paint() {
    for in_modern in [false, true] {
        on_main_window(in_modern, follow_windows, |window| unsafe {
            let faults = faults_of_following(open_links(window));
            assert!(faults.is_empty(), "modern {in_modern}: {faults:#?}");
        });
    }
}

#[test]
fn an_alert_changes_its_colours_in_one_paint() {
    for in_modern in [false, true] {
        on_main_window(in_modern, follow_windows, |window| unsafe {
            let faults = Rc::new(RefCell::new(None));
            let found = faults.clone();
            when_shown(CLASS_ALERT, move |alert| {
                *found.borrow_mut() = Some(faults_of_following(alert));
                SendMessageW(alert, WM_COMMAND, IDOK as usize, 0);
            });
            run_alert(window.hwnd, "A message", "Title", MB_OK);
            let faults = faults.take().expect("the alert is shown");
            assert!(faults.is_empty(), "modern {in_modern}: {faults:#?}");
        });
    }
}

#[test]
fn settings_opens_unseen_and_changes_its_colours_in_one_paint() {
    for in_modern in [false, true] {
        let body = || unsafe {
            set_modern(in_modern);
            let kind = |app: &App| {
                let settings = app.snapshot().settings;
                DialogKind::Settings(Box::new(settings_fields(settings)))
            };
            let height = settings_logical_height(in_modern, false) + SETTINGS_FRAME;
            let dialog = HiddenDialog::seeded_by(kind, settings_width(), height, |app| {
                let mut settings = app.snapshot().settings;
                settings.ui_mode = UiMode::Advanced.as_str().into();
                app.update_settings_quiet(settings).unwrap();
                follow_windows(app);
            });
            let window = dialog.hwnd;
            let opening = paints_during(|| show_painted(window));
            assert!(
                opening.iter().any(|paint| paint.window == window),
                "modern {in_modern}: the window is painted before it is seen"
            );
            let seen: Vec<&str> = opening
                .iter()
                .filter(|paint| !paint.unseen)
                .map(|paint| paint.class.as_str())
                .collect();
            assert!(
                seen.is_empty(),
                "modern {in_modern}: seen while it is painted: {seen:?}"
            );
            assert!(!cloaked(window), "modern {in_modern}: it is seen then");
            let left = unpainted(window);
            assert!(left.is_empty(), "modern {in_modern}: left out: {left:?}");

            let faults = faults_of_following(window);
            assert!(faults.is_empty(), "modern {in_modern}: {faults:#?}");
        };
        on_private_desktop(|| with_common_controls_6(body));
    }
}

#[test]
fn a_colour_mode_chosen_in_settings_shows_no_wrong_frame() {
    for in_modern in [false, true] {
        on_main_window(
            in_modern,
            |app| {
                set_mode(app, ColorMode::Light);
                // `refresh` lists what the app has, so these are downloads of its own.
                for index in 0..30 {
                    let request = AddRequest {
                        url: format!("https://files.example/{index}.zip"),
                        kind: DownloadKind::File,
                        start_at: Some(chrono::Utc::now().timestamp() + 36_000),
                        ..Default::default()
                    };
                    app.dispatch(Action::Add { request }).unwrap();
                }
            },
            |window| unsafe {
                refresh(&mut *window.raw, false);
                let links = open_links(window);
                for mode in [ColorMode::Dark, ColorMode::Light] {
                    let dark = mode == ColorMode::Dark;
                    set_mode(&window.app, mode);
                    let (_, wrong) = wrong_frames(links, dark, || {
                        dialog_timer(&mut *dialog_state(links));
                    });
                    assert!(
                        wrong.is_empty(),
                        "modern {in_modern}, dark {dark}, links: {wrong:#?}"
                    );
                }
                DestroyWindow(links);
                for mode in [ColorMode::Dark, ColorMode::Light] {
                    let dark = mode == ColorMode::Dark;
                    set_mode(&window.app, mode);
                    let raw = window.raw;
                    let (_, wrong) = wrong_frames(window.hwnd, dark, || refresh(&mut *raw, false));
                    assert!(
                        wrong.is_empty(),
                        "modern {in_modern}, dark {dark}, main window: {wrong:#?}"
                    );
                }
            },
        );
    }
}

#[test]
fn every_dialog_changes_its_colours_in_one_paint() {
    let mut faults = Vec::new();
    for (title, kind) in every_dialog() {
        for in_modern in [false, true] {
            // The second height is too low for the page, so a scroll bar comes with the light
            // colours and goes with the dark ones.
            for height in [620, 260] {
                let found = on_private_desktop(|| {
                    with_common_controls_6(|| unsafe {
                        OleInitialize(null());
                        set_modern(in_modern);
                        let dialog = HiddenDialog::seeded(kind(), 760, height, follow_windows);
                        unfold(&dialog);
                        show_painted(dialog.hwnd);
                        // The event log lists what every test of this process writes meanwhile.
                        KillTimer(dialog.hwnd, TIMER_DIALOG);
                        let found = faults_of_following(dialog.hwnd);
                        drop(dialog);
                        OleUninitialize();
                        found
                    })
                });
                let what = format!("{title}, modern {in_modern}, height {height}");
                faults.extend(found.into_iter().map(|fault| format!("{what}: {fault}")));
            }
        }
    }
    assert!(faults.is_empty(), "{faults:#?}");
}

const REPAINT: u32 = RDW_ERASE | RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW;

/// How many pixels of what `look` sees of `window` are another colour once all of it is painted
/// again. The window has painted what it was asked to before.
unsafe fn stale_pixels(window: HWND, look: unsafe fn(HWND) -> Vec<u32>) -> usize {
    pump_messages();
    let shown = look(window);
    RedrawWindow(window, null(), null_mut(), REPAINT);
    let fresh = look(window);
    assert_eq!(shown.len(), fresh.len());
    shown.iter().zip(&fresh).filter(|(a, b)| a != b).count()
}

unsafe fn resize(window: HWND, width: i32, height: i32) {
    let keep = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
    SetWindowPos(window, null_mut(), 0, 0, width, height, keep);
}

#[test]
fn an_alert_on_a_monitor_of_another_scale_shows_nothing_of_its_old_size() {
    for in_modern in [false, true] {
        on_main_window(
            in_modern,
            |app| set_mode(app, ColorMode::Light),
            |window| unsafe {
                let stale = Rc::new(RefCell::new(None));
                let found = stale.clone();
                when_shown(CLASS_ALERT, move |alert| {
                    let ui = GetWindowLongPtrW(alert, GWLP_USERDATA) as *const AlertUi;
                    let dpi = (*ui).dpi as usize;
                    let moved = [dpi * 2, dpi].map(|to| {
                        pump_messages();
                        let mut place: RECT = zeroed();
                        GetWindowRect(alert, &mut place);
                        let place = &place as *const RECT as isize;
                        SendMessageW(alert, WM_DPICHANGED, (to << 16) | to, place);
                        stale_pixels(alert, surface)
                    });
                    *found.borrow_mut() = Some(moved);
                    SendMessageW(alert, WM_COMMAND, IDOK as usize, 0);
                });
                run_alert(window.hwnd, "A message", "Title", MB_OK);
                let stale = stale.take().expect("the alert is shown");
                assert_eq!(
                    stale,
                    [0, 0],
                    "modern {in_modern}: to twice the scale and back"
                );
            },
        );
    }
}

#[test]
fn a_dialog_shows_nothing_of_its_old_size() {
    let mut faults = Vec::new();
    let mut thumbs = 0;
    for (title, kind) in every_dialog() {
        for (in_modern, dark) in [(false, false), (false, true), (true, true)] {
            let (found, thumb) = on_private_desktop(|| {
                with_common_controls_6(|| unsafe {
                    OleInitialize(null());
                    set_modern(in_modern);
                    let mode = if dark {
                        ColorMode::Dark
                    } else {
                        ColorMode::Light
                    };
                    let dialog = HiddenDialog::seeded(kind(), 760, 260, |app| set_mode(app, mode));
                    show_painted(dialog.hwnd);
                    KillTimer(dialog.hwnd, TIMER_DIALOG);
                    pump_messages();
                    let mut frame: RECT = zeroed();
                    GetWindowRect(dialog.hwnd, &mut frame);
                    let (width, low) = (frame.right - frame.left, frame.bottom - frame.top);
                    let scrolls = || (*dialog.raw).scroll_range.get() > 0;
                    let thumb = !in_modern
                        && dark
                        && scrolls()
                        && surface(dialog.hwnd).contains(&DARK_MUTED);

                    let mut found = Vec::new();
                    let mut check = |what: &str| {
                        let stale = stale_pixels(dialog.hwnd, surface);
                        if stale > 0 {
                            found.push(format!("{what}: {stale} pixels"));
                        }
                    };
                    resize(dialog.hwnd, width, 1000);
                    check("higher");
                    resize(dialog.hwnd, width + 90, low);
                    check("lower and wider");
                    resize(dialog.hwnd, width, low);
                    check("narrower");
                    // A monitor with more room, at the same scale.
                    let room = RECT {
                        bottom: frame.top + 1000,
                        ..frame
                    };
                    let dpi = (*dialog.raw).dpi as usize;
                    let room = &room as *const RECT as isize;
                    SendMessageW(dialog.hwnd, WM_DPICHANGED, (dpi << 16) | dpi, room);
                    check("on another monitor");
                    drop(dialog);
                    OleUninitialize();
                    (found, thumb)
                })
            });
            thumbs += usize::from(thumb);
            let what = format!("{title}, modern {in_modern}, dark {dark}");
            faults.extend(found.into_iter().map(|fault| format!("{what}, {fault}")));
        }
    }
    assert!(
        thumbs > 0,
        "a dialog of dark Classic shows its scroll thumb"
    );
    assert!(faults.is_empty(), "{faults:#?}");
}

#[test]
fn the_main_window_shows_nothing_of_its_old_size() {
    for in_modern in [false, true] {
        for mode in [ColorMode::Light, ColorMode::Dark] {
            on_main_window(
                in_modern,
                |app| set_mode(app, mode),
                |window| unsafe {
                    list_downloads(window);
                    let mut frame: RECT = zeroed();
                    GetWindowRect(window.hwnd, &mut frame);
                    let (width, height) = (frame.right - frame.left, frame.bottom - frame.top);
                    // Windows can resize the window while the split is dragged, for example with
                    // the Windows key and an arrow, and the mouse does not have to move after it.
                    for splitting in [None, Some(0)] {
                        (*window.raw).splitting = splitting.filter(|_| in_modern);
                        for (width, height) in [(width + 60, height + 90), (width, height)] {
                            resize(window.hwnd, width, height);
                            let stale = stale_pixels(window.hwnd, picture);
                            assert_eq!(
                                stale, 0,
                                "modern {in_modern}, {mode:?}, split {splitting:?}, {height} high"
                            );
                        }
                    }
                    (*window.raw).splitting = None;
                },
            );
        }
    }
}

/// Who draws the frame of `window`: whether it is the desktop composition, and whether the window
/// has a region, which Windows sets for the frame it draws without composition.
unsafe fn frame_of(window: HWND) -> (bool, bool) {
    let mut composed: BOOL = 0;
    DwmGetWindowAttribute(
        window,
        DWMWA_NCRENDERING_ENABLED as u32,
        (&mut composed as *mut BOOL).cast(),
        size_of::<BOOL>() as u32,
    );
    let region = CreateRectRgn(0, 0, 0, 0);
    let kind = GetWindowRgn(window, region);
    DeleteObject(region as HGDIOBJ);
    (composed != 0, kind != RGN_ERROR)
}

/// What is wrong with the frame of the shown `window`. A window of the same style that Windows draws
/// alone tells what is right: without composition, as a machine without a screen can be, every
/// window has the other frame.
unsafe fn frame_fault(window: HWND) -> Option<String> {
    let class = wide("SsdPlainFrame");
    let mut registration: WNDCLASSEXW = zeroed();
    registration.cbSize = size_of::<WNDCLASSEXW>() as u32;
    registration.lpfnWndProc = Some(DefWindowProcW);
    registration.lpszClassName = class.as_ptr();
    RegisterClassExW(&registration);
    let plain = CreateWindowExW(
        GetWindowLongPtrW(window, GWL_EXSTYLE) as u32,
        class.as_ptr(),
        null(),
        GetWindowLongPtrW(window, GWL_STYLE) as u32 & !WS_VISIBLE,
        0,
        0,
        400,
        300,
        null_mut(),
        null_mut(),
        null_mut(),
        null(),
    );
    assert!(!plain.is_null(), "the plain window opens");
    ShowWindow(plain, SW_SHOWNOACTIVATE);
    pump_messages();
    let (frame, right) = (frame_of(window), frame_of(plain));
    DestroyWindow(plain);
    (frame != right).then(|| format!("composed and with a region: {frame:?}, not {right:?}"))
}

/// What is wrong with the menu bar right after Windows has asked for the frame, before a message
/// that is posted then can mend it. Nothing while Windows draws the bar.
unsafe fn menu_bar_fault(window: &MainWindow) -> Option<String> {
    let hwnd = window.hwnd;
    if !menu_strip_painted(hwnd) {
        return None;
    }
    let frame = RDW_FRAME | RDW_INVALIDATE | RDW_UPDATENOW;
    RedrawWindow(hwnd, null(), null_mut(), frame);
    let bar = menu_strip(&*window.raw)
        .expect("the menu bar is measured")
        .bar;
    let (ground, edge) = if modern() {
        let base = main_palette(hwnd).base;
        (base, base)
    } else {
        (DARK_BACKGROUND, DARK_BORDER)
    };
    let dc = GetWindowDC(hwnd);
    // The window can be wider than a small screen, and only what lies on the screen can be read.
    let mut seen: RECT = zeroed();
    GetClipBox(dc, &mut seen);
    let side = GetSystemMetrics(SM_CXSIZEFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER);
    let (left, right) = (bar.left + side, bar.right - side);
    let columns = (left.max(seen.left)..right.min(seen.right)).step_by(8);
    assert!(
        columns.len() * 8 > bar.right as usize / 2,
        "most of the menu bar is on the screen"
    );
    let share = |y, colour| {
        let same = columns.clone().filter(|&x| GetPixel(dc, x, y) == colour);
        same.count() * 100 / columns.len()
    };
    // The names of the menus take some of the middle row.
    let shares = (
        share((bar.top + bar.bottom) / 2, ground),
        share(bar.bottom - 1, edge),
    );
    ReleaseDC(hwnd, dc);
    (shares.0 < 60 || shares.1 < 100)
        .then(|| format!("the menu bar has {shares:?} % of its ground and of its edge"))
}

#[test]
fn the_main_window_keeps_the_frame_that_windows_draws() {
    let mut faults = Vec::new();
    for in_modern in [false, true] {
        for mode in [ColorMode::Light, ColorMode::Dark] {
            let seed = |app: &App| set_mode(app, mode);
            let found = on_main_window(in_modern, seed, |window| unsafe {
                let (hwnd, raw) = (window.hwnd, window.raw);
                let mut faults = Vec::new();
                let mut check = |what: &str| {
                    let found = [frame_fault(hwnd), menu_bar_fault(window)];
                    let found = found.into_iter().flatten();
                    faults.extend(found.map(|fault| format!("{what}: {fault}")));
                };
                check("at the start");
                let mut place: RECT = zeroed();
                GetWindowRect(hwnd, &mut place);
                let (width, height) = (place.right - place.left, place.bottom - place.top);
                resize(hwnd, width + 60, height + 40);
                check("resized");
                for (show, what) in [(SW_MAXIMIZE, "maximized"), (SW_RESTORE, "restored")] {
                    ShowWindow(hwnd, show);
                    check(what);
                }
                let other = other_window();
                for (active, what) in [(other, "deactivated"), (hwnd, "activated")] {
                    SetActiveWindow(active);
                    check(what);
                }
                DestroyWindow(other);
                let turned = match mode {
                    ColorMode::Dark => ColorMode::Light,
                    _ => ColorMode::Dark,
                };
                for mode in [turned, mode] {
                    set_mode(&window.app, mode);
                    refresh(&mut *raw, false);
                    check(&format!("turned {mode:?}"));
                }
                let dpi = (*raw).dpi as usize;
                for to in [dpi * 2, dpi] {
                    let place = &place as *const RECT as isize;
                    SendMessageW(hwnd, WM_DPICHANGED, (to << 16) | to, place);
                    check("on another monitor");
                }
                ShowWindow(hwnd, SW_HIDE);
                show_main(&*raw);
                check("back from the tray");
                let under = Rc::new(RefCell::new(Vec::new()));
                let found = under.clone();
                let looked = when_shown(CLASS_ALERT, move |alert| {
                    *found.borrow_mut() = vec![frame_fault(alert), frame_fault(hwnd)];
                    SendMessageW(alert, WM_COMMAND, IDOK as usize, 0);
                });
                run_alert(hwnd, "A message", "Title", MB_OK);
                assert!(looked.get(), "the alert is shown");
                check("after an alert");
                let under = under.take().into_iter().flatten();
                faults.extend(under.map(|fault| format!("with an alert open: {fault}")));
                faults
            });
            let what = format!("modern {in_modern}, {mode:?}");
            faults.extend(found.into_iter().map(|fault| format!("{what}, {fault}")));
        }
    }
    assert!(faults.is_empty(), "{faults:#?}");
}
