//! What a window paints while its colours change or while it opens. Each paint is looked at when it
//! is done and not only at the end, because the screen can show every one of them. And what a
//! window still shows of its old size after it got another one, and whose frame it has.

use super::super::command;
use super::super::dialogs::{every_dialog, foreign_share, job, picture, refresh_with, unfold};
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

/// Each theme in each of its colour modes, as (Modern, dark).
const LOOKS: [(bool, bool); 4] = [(false, false), (false, true), (true, false), (true, true)];

fn mode_of(dark: bool) -> ColorMode {
    if dark {
        ColorMode::Dark
    } else {
        ColorMode::Light
    }
}

/// Runs `body` in English on a shown dialog of `kind` that only `body` changes.
fn on_shown_dialog<T: Send>(
    kind: impl FnOnce() -> DialogKind + Send,
    (in_modern, dark): (bool, bool),
    height: i32,
    body: impl FnOnce(&HiddenDialog) -> T + Send,
) -> T {
    let shown = || unsafe {
        OleInitialize(null());
        set_modern(in_modern);
        let dialog = HiddenDialog::seeded(kind(), 760, height, |app| {
            set_mode(app, mode_of(dark));
        });
        show_painted(dialog.hwnd);
        KillTimer(dialog.hwnd, TIMER_DIALOG);
        // A caret would blink between two pictures.
        SetFocus(null_mut());
        settle(dialog.hwnd);
        let answer = body(&dialog);
        drop(dialog);
        OleUninitialize();
        answer
    };
    on_private_desktop(|| with_common_controls_6(|| crate::i18n::with_language("en", shown)))
}

/// Waits until nothing in the shown `window` changes by itself, as a button does that fades into
/// another state.
unsafe fn settle(window: HWND) {
    let start = Instant::now();
    let (mut last, mut since) = (Vec::new(), start);
    while since.elapsed() < Duration::from_millis(250) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "it comes to rest"
        );
        let stale = stale_pixels(window, picture);
        let now = picture(window);
        if stale > 0 || now != last {
            (last, since) = (now, Instant::now());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn one_download() -> DialogKind {
    DialogKind::Progress(ProgressFields::new(vec!["a".into()]))
}

const SHORT_NAME: &str = "film.mp4";
const LONG_NAME: &str = "A film with a name that goes on and on, so that the title of its window \
                         takes a second line and every row below it moves down.mp4";

/// The left, top, right and bottom of `window` on the screen.
unsafe fn edges(window: HWND) -> [i32; 4] {
    let mut frame: RECT = zeroed();
    GetWindowRect(window, &mut frame);
    [frame.left, frame.top, frame.right, frame.bottom]
}

/// Shows the download window's job with this name and state.
unsafe fn rename_job(dialog: &HiddenDialog, name: &str, state: JobState) {
    let job = Job {
        name: name.into(),
        ..job("a", state, 0)
    };
    refresh_with(dialog, vec![job]);
}

#[test]
fn the_rows_of_a_download_window_are_whole_when_its_name_takes_another_line() {
    let mut faults = Vec::new();
    for look in LOOKS {
        let found = on_shown_dialog(one_download, look, 420, |dialog| unsafe {
            let window = dialog.hwnd;
            let DialogKind::Progress(f) = dialog.kind() else {
                unreachable!()
            };
            let first_row = f.facts[0];
            let top = || child_rect(window, first_row).top;
            rename_job(dialog, SHORT_NAME, JobState::Downloading);
            settle(window);
            let mut found = Vec::new();
            let mut check = |what: &str| {
                let stale = stale_pixels(window, picture);
                if stale > 0 {
                    found.push(format!("{what}: {stale} pixels"));
                }
            };

            let one_line = top();
            rename_job(dialog, LONG_NAME, JobState::Paused);
            assert!(top() > one_line, "{look:?}: the rows move down");
            check("two lines");
            let mut frame: RECT = zeroed();
            GetWindowRect(window, &mut frame);
            let (width, height) = (frame.right - frame.left, frame.bottom - frame.top);
            resize(window, width + 300, height);
            check("wider");
            resize(window, width, height);
            check("narrower");
            resize(window, width, height + 100);
            check("higher");
            rename_job(dialog, SHORT_NAME, JobState::Downloading);
            assert_eq!(top(), one_line, "{look:?}: the rows move back up");
            check("one line again");
            found
        });
        faults.extend(found.into_iter().map(|fault| format!("{look:?}, {fault}")));
    }
    assert!(faults.is_empty(), "(modern, dark), {faults:#?}");
}

#[test]
fn a_name_that_takes_another_line_paints_what_it_moves_once_and_nothing_else() {
    for look in LOOKS {
        on_shown_dialog(one_download, look, 420, |dialog| unsafe {
            let window = dialog.hwnd;
            rename_job(dialog, SHORT_NAME, JobState::Downloading);
            settle(window);
            let painted_once = |what: &str, act: &dyn Fn()| {
                let paints = paints_during(|| {
                    act();
                    let rest = RDW_UPDATENOW | RDW_ALLCHILDREN;
                    RedrawWindow(window, null(), null_mut(), rest);
                });
                let mut painted = BTreeSet::new();
                for paint in &paints {
                    assert!(
                        painted.insert(paint.window as usize),
                        "{look:?}, {what}: control {} is painted twice",
                        GetDlgCtrlID(paint.window)
                    );
                }
                painted
            };
            let before = placement(window);
            let painted = painted_once("two lines", &|| {
                rename_job(dialog, LONG_NAME, JobState::Downloading);
            });
            let after = placement(window);
            let mut kept = 0;
            for control in &after.controls {
                let moved = !before.controls.contains(control);
                kept += usize::from(!moved);
                assert_eq!(
                    painted.contains(&(control.0 as usize)),
                    moved,
                    "{look:?}: whether control {} is painted",
                    GetDlgCtrlID(control.0)
                );
            }
            assert!(kept < after.controls.len(), "{look:?}: the rows move down");
            assert!(kept > 0, "{look:?}: what stands beside the name stays");
            let mut frame: RECT = zeroed();
            GetWindowRect(window, &mut frame);
            let (width, height) = (frame.right - frame.left, frame.bottom - frame.top);
            for (what, width, height) in [
                ("wider", width + 120, height),
                ("higher", width + 120, height + 90),
            ] {
                painted_once(what, &|| {
                    resize(window, width, height);
                    let left = unpainted(window);
                    assert!(left.is_empty(), "{look:?}, {what}: {left:?} are left");
                });
            }
        });
    }
}

#[test]
fn a_download_window_fits_a_name_it_learns_later_and_is_left_alone_while_nothing_wraps_anew() {
    for look in LOOKS {
        on_shown_dialog(one_download, look, 420, |dialog| unsafe {
            let window = dialog.hwnd;
            let dlg = &*dialog.raw;
            let DialogKind::Progress(f) = dialog.kind() else {
                unreachable!()
            };
            let title = f.summary;
            let frame = || edges(window);
            // What the name needs and what its title has.
            let heights = || {
                let place = child_rect(window, title);
                (text_height(title), place.bottom - place.top)
            };
            rename_job(dialog, SHORT_NAME, JobState::Downloading);
            settle(window);
            let (line, title_line) = heights();
            let small = frame();
            for (name, lines) in [(LONG_NAME, 2), (SHORT_NAME, 1)] {
                rename_job(dialog, name, JobState::Downloading);
                assert_eq!(
                    heights(),
                    (lines * line, lines * title_line),
                    "{look:?}, {lines}: the title shows every line of the name"
                );
                let fitted = frame();
                assert_eq!(
                    fitted[..3],
                    small[..3],
                    "{look:?}, {lines}: only the bottom of the window moves"
                );
                assert_eq!(
                    fitted[3] > small[3],
                    lines > 1,
                    "{look:?}, {lines}: the window has the height for it"
                );
                assert_eq!(dlg.scroll_range.get(), 0, "{look:?}, {lines}");
                let stale = stale_pixels(window, picture);
                assert_eq!(stale, 0, "{look:?}, {lines}: wrong pixels");

                let layouts = dlg.layout_pass.get();
                let paints = paints_during(|| rename_job(dialog, name, JobState::Downloading));
                let left = unpainted(window);
                assert!(
                    paints.is_empty() && left.is_empty(),
                    "{look:?}, {lines}: the same again leaves {left:?} to paint"
                );
                let further = Job {
                    name: name.into(),
                    ..job("a", JobState::Downloading, 500)
                };
                refresh_with(dialog, vec![further]);
                assert_eq!(
                    dlg.layout_pass.get(),
                    layouts,
                    "{look:?}, {lines}: progress alone lays nothing out"
                );
                assert_eq!(frame(), fitted, "{look:?}, {lines}");
            }
        });
    }
}

/// How many pixels the user makes the download window taller. With its details open it still has
/// room for them on a screen whose work area is 720 pixels high.
const TALLER: i32 = 40;

/// The height of the work area of the monitor `window` stands on, which a fitted window stays in.
unsafe fn room_on_screen(window: HWND) -> i32 {
    let area = work_area(window).expect("the window stands on a monitor");
    area.bottom - area.top
}

#[test]
fn a_download_window_keeps_the_height_the_user_gave_it_while_the_download_goes_on() {
    for look in LOOKS {
        on_shown_dialog(one_download, look, 420, |dialog| unsafe {
            let window = dialog.hwnd;
            let height = || {
                let [_, top, _, bottom] = edges(window);
                bottom - top
            };
            let least = || scale((*dialog.raw).design.1, (*dialog.raw).dpi);
            let room = room_on_screen(window);
            rename_job(dialog, SHORT_NAME, JobState::Downloading);
            let small = least();
            assert_eq!(height(), small.min(room), "{look:?}: it opens fitted");
            let [left, _, right, _] = edges(window);
            resize(window, right - left, small + TALLER);

            let mut taller = TALLER;
            let mut check = |what: &str| {
                let tall = (least() + taller).min(room);
                assert_eq!(height(), tall, "{look:?}: {what}");
                // The window does not get back what the screen had no room for.
                taller = (tall - least()).max(0);
            };
            rename_job(dialog, LONG_NAME, JobState::Downloading);
            assert!(least() > small, "{look:?}: the name takes another line");
            check("two lines");
            rename_job(dialog, SHORT_NAME, JobState::Downloading);
            assert_eq!(least(), small, "{look:?}: the name takes one line");
            check("one line again");
            rename_job(dialog, SHORT_NAME, JobState::Failed);
            assert!(least() > small, "{look:?}: a failure opens the details");
            check("the failure");
            command(dialog, P_DETAILS);
            let folded = least().min(room);
            assert_eq!(height(), folded, "{look:?}: the user folds the details");

            // From the top of the screen to its bottom there is no room for another line.
            let top = work_area(window).map_or(0, |area| area.top);
            let keep = SWP_NOZORDER | SWP_NOACTIVATE;
            SetWindowPos(window, null_mut(), left, top, right - left, room, keep);
            rename_job(dialog, LONG_NAME, JobState::Failed);
            assert_eq!(
                edges(window),
                [left, top, right, top + room],
                "{look:?}: as tall as the screen"
            );
        });
    }
}

#[test]
fn a_minimised_or_maximised_download_window_keeps_its_size_while_the_download_goes_on() {
    type State = unsafe extern "system" fn(HWND) -> BOOL;
    let states: [(SHOW_WINDOW_CMD, State); 2] =
        [(SW_SHOWMAXIMIZED, IsZoomed), (SW_SHOWMINIMIZED, IsIconic)];
    // Wraps at the width of a maximised window too.
    let endless = [LONG_NAME; 8].join(" ");
    for look in LOOKS {
        for (show, is_so) in states {
            on_shown_dialog(one_download, look, 420, |dialog| unsafe {
                let window = dialog.hwnd;
                let height = || {
                    let [_, top, _, bottom] = edges(window);
                    bottom - top
                };
                let least = || scale((*dialog.raw).design.1, (*dialog.raw).dpi);
                let room = room_on_screen(window);
                rename_job(dialog, SHORT_NAME, JobState::Downloading);
                let [left, _, right, _] = edges(window);
                let normal = least() + TALLER;
                resize(window, right - left, normal);
                assert_eq!(height(), normal, "{look:?}, {show}: made taller");

                ShowWindow(window, show);
                assert_ne!(is_so(window), 0, "{look:?}, {show}: it can be so");
                let before = edges(window);
                // The failure opens the details.
                for (name, state) in [
                    (endless.as_str(), JobState::Downloading),
                    (SHORT_NAME, JobState::Failed),
                ] {
                    rename_job(dialog, name, state);
                    assert_ne!(is_so(window), 0, "{look:?}, {show}: it stays so");
                    assert_eq!(edges(window), before, "{look:?}, {show}, {state:?}");
                }
                ShowWindow(window, SW_RESTORE);
                assert_eq!(height(), normal, "{look:?}, {show}: restored");
                rename_job(dialog, LONG_NAME, JobState::Failed);
                assert_eq!(
                    height(),
                    (least() + TALLER).min(room),
                    "{look:?}, {show}: fitted again with the next line, with the height the user gave it"
                );
            });
        }
    }
}

/// How many pixels each way of laying the shown dialog `window` out again leaves wrong.
unsafe fn wrong_after_a_layout(window: HWND) -> Vec<String> {
    let dlg = &*dialog_state(window);
    let mut found = Vec::new();
    let mut check = |what: &str| {
        let stale = stale_pixels(window, picture);
        if stale > 0 {
            found.push(format!("{what}: {stale} pixels"));
        }
    };
    let mut frame: RECT = zeroed();
    GetWindowRect(window, &mut frame);
    let (width, low) = (frame.right - frame.left, frame.bottom - frame.top);
    resize(window, width, low + 320);
    check("higher");
    resize(window, width + 90, low + 320);
    check("wider");
    resize(window, width, low + 320);
    check("narrower");
    resize(window, width, low);
    check("lower");
    scroll_dialog(dlg, 40);
    check("scrolled");
    layout_dialog(dlg);
    check("laid out while scrolled");
    scroll_dialog(dlg, 0);
    check("scrolled back");
    if matches!(dlg.kind, DialogKind::Add(_) | DialogKind::Media(_)) {
        for what in ["unfolded", "folded"] {
            SendMessageW(window, WM_COMMAND, D_ADVANCED as usize, 0);
            check(what);
        }
    }
    found
}

#[test]
fn a_dialog_that_is_laid_out_again_while_it_is_shown_shows_every_control_whole() {
    let mut faults = Vec::new();
    for look in LOOKS {
        for (title, kind) in every_dialog() {
            // Too low for most pages, so that they scroll.
            let found = on_shown_dialog(kind, look, 300, |dialog| unsafe {
                wrong_after_a_layout(dialog.hwnd)
            });
            let what = format!("{title}, {look:?}");
            faults.extend(found.into_iter().map(|fault| format!("{what}, {fault}")));
        }
        let (in_modern, dark) = look;
        let found = on_main_window(
            in_modern,
            |app| set_mode(app, mode_of(dark)),
            |window| unsafe {
                let links = open_links(window);
                KillTimer(links, TIMER_DIALOG);
                SetFocus(null_mut());
                settle(links);
                wrong_after_a_layout(links)
            },
        );
        faults.extend(
            found
                .into_iter()
                .map(|fault| format!("Links of a page, {look:?}, {fault}")),
        );
    }
    assert!(faults.is_empty(), "(modern, dark), {faults:#?}");
}

#[test]
fn the_controls_of_an_alert_on_a_monitor_of_another_scale_are_whole() {
    for (in_modern, dark) in LOOKS {
        on_main_window(
            in_modern,
            |app| set_mode(app, mode_of(dark)),
            |window| unsafe {
                let stale = Rc::new(RefCell::new(None));
                let found = stale.clone();
                when_shown(CLASS_ALERT, move |alert| {
                    let ui = GetWindowLongPtrW(alert, GWLP_USERDATA) as *const AlertUi;
                    let dpi = (*ui).dpi as usize;
                    settle(alert);
                    let moved = [dpi * 2, dpi].map(|to| {
                        let mut place: RECT = zeroed();
                        GetWindowRect(alert, &mut place);
                        let place = &place as *const RECT as isize;
                        SendMessageW(alert, WM_DPICHANGED, (to << 16) | to, place);
                        stale_pixels(alert, picture)
                    });
                    *found.borrow_mut() = Some(moved);
                    SendMessageW(alert, WM_COMMAND, IDCANCEL as usize, 0);
                });
                let style = MB_YESNOCANCEL | MB_ICONWARNING;
                run_alert(window.hwnd, "A message", "Title", style);
                let stale = stale.take().expect("the alert is shown");
                assert_eq!(
                    stale,
                    [0, 0],
                    "modern {in_modern}, dark {dark}: to twice the scale and back"
                );
            },
        );
    }
}

#[test]
fn the_selected_rows_of_the_job_list_end_at_its_edge_after_a_resize() {
    for in_modern in [false, true] {
        for mode in [ColorMode::Light, ColorMode::Dark] {
            on_main_window(
                in_modern,
                |app| set_mode(app, mode),
                |window| unsafe {
                    list_downloads(window);
                    window.select_all();
                    resize(window.hwnd, 900, 700);
                    settle(window.hwnd);
                    for (width, height) in [(800, 600), (1200, 900), (900, 900)] {
                        resize(window.hwnd, width, height);
                        let stale = stale_pixels(window.hwnd, picture);
                        assert_eq!(
                            stale, 0,
                            "modern {in_modern}, {mode:?}, {width} wide and {height} high"
                        );
                    }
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
