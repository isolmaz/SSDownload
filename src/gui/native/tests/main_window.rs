//! The main window as the app creates it, on a private desktop and over a profile in a temporary
//! folder.

use super::super::*;
use super::{on_private_desktop, pump_messages, register_test_classes, sample_job};
use super::{with_common_controls_6, HiddenDialog};
use crate::test_http::{Config, Server};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use windows_sys::core::GUID;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, SetActiveWindow};

mod browser_ask;
mod colour_mode;
mod details;
mod page_links;
mod painting;
mod updates;

/// The class of the popup menus the system shows.
const CLASS_MENU: &str = "#32768";

/// A shown and active main window. Its refresh timer is off: a test calls `refresh` when the
/// window should read the app.
pub(super) struct MainWindow {
    pub(super) app: App,
    pub(super) raw: *mut MainUi,
    pub(super) hwnd: HWND,
    root: PathBuf,
}

impl MainWindow {
    /// Opens the window over a new profile that `seed` has filled.
    unsafe fn open(in_modern: bool, seed: impl FnOnce(&App)) -> Self {
        register_test_classes();
        OleInitialize(null());
        let root = std::env::temp_dir().join(format!("ssdownload-main-{}", uuid::Uuid::new_v4()));
        let app = App::open(crate::paths::AppPaths::new(root.clone()).unwrap()).unwrap();
        let mut settings = app.snapshot().settings;
        settings.theme = if in_modern { "modern" } else { "classic" }.into();
        settings.onboarding_version = ONBOARDING_VERSION;
        settings.tour_seen = true;
        settings.completion_sound = false;
        settings.completion_card = false;
        // The key would be taken from the programs of the user while the test runs.
        settings.global_hotkey = false;
        app.update_settings_quiet(settings).unwrap();
        seed(&app);
        let (raw, hwnd) = Self::create(&app);
        Self {
            app,
            raw,
            hwnd,
            root,
        }
    }

    unsafe fn create(app: &App) -> (*mut MainUi, HWND) {
        let snapshot = app.snapshot();
        set_modern(snapshot.settings.modern_theme());
        let (raw, hwnd) = create_main_window(app.clone(), &snapshot, true).unwrap();
        KillTimer(hwnd, TIMER_REFRESH);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        (raw, hwnd)
    }

    unsafe fn close(&self) {
        if IsWindow(self.hwnd) != 0 {
            DestroyWindow(self.hwnd);
        }
        drop(Box::from_raw(self.raw));
    }

    /// Closes the window and opens it again on the same profile, as the next start does.
    unsafe fn reopen(&mut self) {
        save_placement(&*self.raw);
        self.close();
        (self.raw, self.hwnd) = Self::create(&self.app);
    }

    pub(super) unsafe fn list(&self) -> HWND {
        (*self.raw).list
    }

    unsafe fn status_text(&self) -> String {
        text((*self.raw).status)
    }

    /// Lists `jobs` in place of the downloads of the app.
    pub(super) unsafe fn show_jobs(&self, jobs: Vec<Job>) {
        (*self.raw).snapshot.jobs = std::sync::Arc::new(jobs);
        update_rows(&mut *self.raw, true);
        pump_messages();
    }

    unsafe fn selected_count(&self) -> usize {
        SendMessageW(self.list(), LVM_GETSELECTEDCOUNT, 0, 0) as usize
    }

    pub(super) unsafe fn select_all(&self) {
        main_command(&mut *self.raw, ID_SELECT_ALL, 1);
        pump_messages();
    }

    /// The downloads in the order the queue has them.
    fn queue(&self) -> Vec<String> {
        let snapshot = self.app.snapshot();
        snapshot.jobs.iter().map(|job| job.id.clone()).collect()
    }

    /// Selects the row of the download `id` and no other.
    pub(super) unsafe fn select_only(&self, id: &str) {
        let row = (*self.raw).visible_ids.iter().position(|row| row == id);
        let mut item: LVITEMW = zeroed();
        item.stateMask = LVIS_SELECTED;
        for (row, state) in [
            (usize::MAX, 0),
            (row.expect("the row is listed"), LVIS_SELECTED),
        ] {
            item.state = state;
            SendMessageW(
                self.list(),
                LVM_SETITEMSTATE,
                row,
                &item as *const _ as isize,
            );
        }
        pump_messages();
    }

    /// Where a row is in the client area of the list.
    pub(super) unsafe fn row_area(&self, row: usize) -> RECT {
        let mut area = RECT {
            left: LVIR_BOUNDS as i32,
            ..zeroed()
        };
        SendMessageW(
            self.list(),
            LVM_GETITEMRECT,
            row,
            &mut area as *mut _ as LPARAM,
        );
        area
    }

    /// Drags the selected rows to `y` in the client area of the list and lets go of them, after
    /// Escape when `escape` is set.
    unsafe fn drag_selection_to(&self, y: i32, escape: bool) {
        begin_row_drag(&mut *self.raw);
        let mut at = POINT { x: 20, y };
        MapWindowPoints(self.list(), self.hwnd, &mut at, 1);
        let position = ((at.y << 16) | (at.x & 0xffff)) as LPARAM;
        SendMessageW(self.hwnd, WM_MOUSEMOVE, 0, position);
        if escape {
            SendMessageW(self.hwnd, WM_COMMAND, IDCANCEL as usize, 0);
        }
        SendMessageW(self.hwnd, WM_LBUTTONUP, 0, position);
    }

    /// Adds a file download, which waits for a later start unless `now` is set.
    fn add(&self, url: String, now: bool) -> String {
        let request = AddRequest {
            url,
            kind: DownloadKind::File,
            start_at: (!now).then(|| chrono::Utc::now().timestamp() + 3_600),
            ..Default::default()
        };
        self.app
            .dispatch_result(Action::Add { request })
            .unwrap()
            .job_ids
            .remove(0)
    }

    fn state_of(&self, id: &str) -> Option<JobState> {
        let snapshot = self.app.snapshot();
        let job = snapshot.jobs.iter().find(|job| job.id == id);
        job.map(|job| job.state)
    }

    /// Downloads a small file from `server` and waits until it is done.
    pub(super) fn finish_a_download(&self, server: &Server) -> String {
        let id = self.add(server.url("/done.bin"), true);
        run_until("the download is done", || {
            self.state_of(&id) == Some(JobState::Completed)
        });
        id
    }
}

impl Drop for MainWindow {
    fn drop(&mut self) {
        unsafe {
            self.close();
            OleUninitialize();
        }
        self.app.shutdown();
        for _ in 0..10 {
            if std::fs::remove_dir_all(&self.root).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Runs `body` in English on a main window over a profile that `seed` has filled.
pub(super) fn on_main_window<T: Send>(
    in_modern: bool,
    seed: impl FnOnce(&App) + Send,
    body: impl FnOnce(&mut MainWindow) -> T + Send,
) -> T {
    on_private_desktop(|| {
        with_common_controls_6(|| {
            crate::i18n::with_language("en", || {
                body(&mut unsafe { MainWindow::open(in_modern, seed) })
            })
        })
    })
}

/// Runs `body` on a main window of each theme.
pub(super) fn in_each_theme(body: impl Fn(&mut MainWindow) + Sync) {
    for in_modern in [false, true] {
        on_main_window(in_modern, |_| {}, &body);
    }
}

/// Serves a small file under every address.
pub(super) fn small_files() -> Server {
    Server::start(Config {
        size: 4096,
        ..Config::default()
    })
}

/// Runs the messages of this thread until `done`, for at most 20 s.
pub(super) fn run_until(what: &str, mut done: impl FnMut() -> bool) {
    let limit = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < limit, "timed out waiting until {what}");
        pump_messages();
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The visible top-level windows of `class` on this thread.
pub(super) unsafe fn thread_windows(class: &str) -> Vec<HWND> {
    unsafe extern "system" fn collect(hwnd: HWND, found: LPARAM) -> BOOL {
        if IsWindowVisible(hwnd) != 0 {
            (*(found as *mut Vec<HWND>)).push(hwnd);
        }
        1
    }
    let mut found: Vec<HWND> = Vec::new();
    EnumThreadWindows(
        GetCurrentThreadId(),
        Some(collect),
        &mut found as *mut _ as LPARAM,
    );
    found.retain(|&hwnd| window_class(hwnd) == class);
    found
}

type Step = Box<dyn FnMut() -> bool>;

thread_local! {
    /// What `on_step` runs until it answers true.
    static STEP: RefCell<Option<Step>> = const { RefCell::new(None) };
}

unsafe extern "system" fn on_step(_: HWND, _: u32, id: usize, _: u32) {
    // Taken out while it runs, because it can run messages itself. It asserts nothing: a panic
    // cannot leave a window procedure.
    let done = match STEP.take() {
        Some(mut step) => {
            let done = step();
            if !done {
                STEP.set(Some(step));
            }
            done
        }
        None => true,
    };
    if done {
        KillTimer(null_mut(), id);
    }
}

/// Runs `act` on the first window of `class` that this thread shows, from inside the message loop
/// of that window. When none comes up within 10 s every open dialog and menu is closed, so that a
/// test fails instead of waiting for good. The answer says whether `act` has run.
pub(super) unsafe fn when_shown(
    class: &'static str,
    act: impl FnOnce(HWND) + 'static,
) -> Rc<Cell<bool>> {
    let ran = Rc::new(Cell::new(false));
    let (mut act, seen) = (Some(act), ran.clone());
    let limit = Instant::now() + Duration::from_secs(10);
    STEP.set(Some(Box::new(move || {
        if let Some(&window) = thread_windows(class).first() {
            seen.set(true);
            if let Some(act) = act.take() {
                act(window);
            }
            return true;
        }
        if Instant::now() < limit {
            return false;
        }
        EndMenu();
        for class in [CLASS_ALERT, CLASS_DIALOG] {
            for window in thread_windows(class) {
                DestroyWindow(window);
            }
        }
        true
    })));
    SetTimer(null_mut(), 0, 50, Some(on_step));
    ran
}

/// The links New download holds when `open` opens it, at once or once a list is read.
unsafe fn links_offered_by(open: impl FnOnce()) -> Option<String> {
    let links = Rc::new(RefCell::new(None));
    let read = links.clone();
    let opened = when_shown(CLASS_DIALOG, move |dialog| {
        if let DialogKind::Add(f) = &(*dialog_state(dialog)).kind {
            *read.borrow_mut() = Some(text(f.urls));
        }
        DestroyWindow(dialog);
    });
    open();
    run_until("New download opens", || opened.get());
    links.take()
}

/// The name and the role assistive technology reads from a window.
pub(super) unsafe fn announced(hwnd: HWND) -> (String, u32) {
    use windows_sys::Win32::System::Variant::VARIANT;
    type GetRole = unsafe extern "system" fn(*mut c_void, VARIANT, *mut VARIANT) -> i32;
    let role = with_accessible(hwnd, |object, this| {
        let get_role: GetRole = std::mem::transmute(accessible_method(object, 13));
        let mut role: VARIANT = zeroed();
        get_role(object, this, &mut role);
        role.Anonymous.Anonymous.Anonymous.lVal as u32
    });
    (accessible_text(hwnd, 10), role)
}

/// The description assistive technology reads from a window.
unsafe fn accessible_description(hwnd: HWND) -> String {
    accessible_text(hwnd, 12)
}

/// The text that the method `slot` of the accessible object of a window gives.
unsafe fn accessible_text(hwnd: HWND, slot: usize) -> String {
    use windows_sys::Win32::System::Variant::VARIANT;
    type GetText = unsafe extern "system" fn(*mut c_void, VARIANT, *mut *mut u16) -> i32;
    let mut text: *mut u16 = null_mut();
    with_accessible(hwnd, |object, this| {
        let get_text: GetText = std::mem::transmute(accessible_method(object, slot));
        get_text(object, this, &mut text);
    });
    let mut length = 0;
    while !text.is_null() && *text.add(length) != 0 {
        length += 1;
    }
    let value = if text.is_null() {
        String::new()
    } else {
        String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
    };
    SysFreeString(text);
    value
}

unsafe fn accessible_method(object: *mut c_void, slot: usize) -> usize {
    *(*(object as *const *const usize)).add(slot)
}

/// Runs `body` with the accessible object of a window and the variant that names the window itself.
unsafe fn with_accessible<T>(
    hwnd: HWND,
    body: impl FnOnce(*mut c_void, windows_sys::Win32::System::Variant::VARIANT) -> T,
) -> T {
    use windows_sys::Win32::System::Variant::VT_I4;
    use windows_sys::Win32::UI::Accessibility::AccessibleObjectFromWindow;
    const IID_IACCESSIBLE: GUID = GUID::from_u128(0x618736e0_3c3d_11cf_810c_00aa00389b71);
    type Release = unsafe extern "system" fn(*mut c_void) -> u32;

    let mut object: *mut c_void = null_mut();
    assert!(
        AccessibleObjectFromWindow(hwnd, OBJID_CLIENT as u32, &IID_IACCESSIBLE, &mut object) >= 0,
        "the window has an accessible object"
    );
    let mut this = zeroed();
    let own: &mut windows_sys::Win32::System::Variant::VARIANT = &mut this;
    own.Anonymous.Anonymous.vt = VT_I4;
    let result = body(object, this);
    let release: Release = std::mem::transmute(accessible_method(object, 2));
    release(object);
    result
}

/// Another window, which a test makes the active one.
pub(super) unsafe fn other_window() -> HWND {
    control(null_mut(), "STATIC", "other", WS_POPUP | WS_VISIBLE, 0, 0)
}

#[test]
fn the_control_with_the_keyboard_gets_it_back_when_the_window_is_active_again() {
    in_each_theme(|window| unsafe {
        let ui = &*window.raw;
        assert_eq!(GetFocus(), ui.list, "the window opens on its list");
        let other = other_window();
        for control in [ui.search, ui.list, ui.details] {
            SetFocus(control);
            SetActiveWindow(other);
            assert_ne!(GetFocus(), control, "another window has the keyboard");
            SetActiveWindow(window.hwnd);
            assert_eq!(GetFocus(), control, "the control has it again");
        }
        DestroyWindow(other);
    });
}

#[test]
fn a_dialog_opens_on_its_first_field_and_keeps_its_place_across_a_window_switch() {
    for in_modern in [false, true] {
        on_private_desktop(|| unsafe {
            set_modern(in_modern);
            let dialog = HiddenDialog::seeded(super::add_kind(), 620, 340, |_| {});
            let DialogKind::Add(f) = dialog.kind() else {
                unreachable!()
            };
            let (links, name) = (f.urls, f.filename);
            let other = other_window();
            SetActiveWindow(other);
            ShowWindow(dialog.hwnd, SW_SHOW);
            SetActiveWindow(dialog.hwnd);
            assert_eq!(GetFocus(), links, "typing goes to the links at once");
            SetFocus(name);
            SetActiveWindow(other);
            SetActiveWindow(dialog.hwnd);
            assert_eq!(GetFocus(), name, "the field that was being filled in");
            DestroyWindow(other);
        });
    }
}

#[test]
fn new_download_with_a_link_in_it_opens_on_the_button_that_downloads_it() {
    in_each_theme(|window| unsafe {
        let focused = Rc::new(Cell::new(0));
        let read = focused.clone();
        when_shown(CLASS_DIALOG, move |dialog| {
            read.set(GetDlgCtrlID(GetFocus()));
            DestroyWindow(dialog);
        });
        let link = "https://files.example/a.zip".to_string();
        show_add_dialog(window.hwnd, window.app.clone(), link, false);
        assert_eq!(focused.get(), D_ADD_OK);
    });
}

#[test]
fn links_keep_their_brackets_and_quotes() {
    let whole = [
        "https://en.wikipedia.org/wiki/Rust_(programming_language)",
        "https://cdn.example.com/Movie%20(2020)%20[1080p].mkv",
        "https://archive.example/d/Movie%20(1995).mp4",
        "https://files.example/setup(1).exe",
        "https://files.example/rock'n'roll.mp3",
        "https://example.com/file[001-010].zip",
        "https://cdn[1-3].example.com/a.zip",
        "https://[::1]:8080/a.zip",
        "ftp://ftp.example.com/a.iso",
        "HTTPS://EXAMPLE.COM/A.ZIP",
        "https://en.wikipedia.org/wiki/Yahoo!",
    ];
    for link in whole {
        assert_eq!(extract_urls(link), [link], "copied on its own");
        let sentence = format!("see {link} for more");
        let expected = link.trim_end_matches('!');
        assert_eq!(extract_urls(&sentence), [expected], "inside a sentence");
    }
    // A list keeps every line and names each address once.
    let list = format!("{}\r\n{}\r\n", whole.join("\r\n"), whole[0]);
    assert_eq!(extract_urls(&list), whole);
}

#[test]
fn the_text_around_a_link_is_left_out() {
    for (text, links) in [
        (
            "(see https://a.example/x_(1).zip).",
            vec!["https://a.example/x_(1).zip"],
        ),
        (
            "https://a.example/x.zip, https://b.example/y.zip; done",
            vec!["https://a.example/x.zip", "https://b.example/y.zip"],
        ),
        (
            "Is it https://a.example/x.zip?",
            vec!["https://a.example/x.zip"],
        ),
        (
            "[one](https://a.example/1)[two](https://a.example/2)",
            vec!["https://a.example/1", "https://a.example/2"],
        ),
        (
            "['https://a.example/1','https://a.example/2']",
            vec!["https://a.example/1", "https://a.example/2"],
        ),
        (
            "<a href=\"https://a.example/x.zip\">x</a>",
            vec!["https://a.example/x.zip"],
        ),
        ("mail user@a.example or call", vec![]),
        ("file:///C:/a.zip xhttp://a.example/", vec![]),
    ] {
        assert_eq!(extract_urls(text), links, "{text}");
    }
}

#[test]
fn a_batch_pattern_reaches_new_download_as_it_was_dropped() {
    in_each_theme(|window| unsafe {
        let pattern = "https://example.com/file[001-010].zip";
        let dropped = Box::into_raw(Box::new(pattern.to_string()));
        let links = links_offered_by(|| {
            SendMessageW(window.hwnd, WM_DROP_TEXT, 0, dropped as isize);
        });
        assert_eq!(links.as_deref(), Some(pattern));
        assert_eq!(
            add_urls(pattern).unwrap().len(),
            10,
            "New download makes one download of each address"
        );
    });
}

#[test]
fn dropped_lists_and_shortcuts_are_read_in_the_encodings_windows_writes() {
    on_main_window(
        false,
        |_| {},
        |window| unsafe {
            let list = "https://files.example/setup(1).exe\r\nftp://ftp.example/a.iso";
            let utf16 = |mark: [u8; 2], bytes: fn(u16) -> [u8; 2]| {
                let mut file = mark.to_vec();
                file.extend(list.encode_utf16().flat_map(bytes));
                file
            };
            let utf8 = [b"\xef\xbb\xbf".as_slice(), list.as_bytes()].concat();
            let ansi = [
                b"[InternetShortcut]\r\nURL=https://files.example/a[1].zip\r\n".as_slice(),
                b"IconFile=C:\\Users\\\xd6mer\\a.ico\r\n",
            ]
            .concat();
            for (name, bytes, links) in [
                ("utf8.txt", utf8, list),
                ("utf16le.txt", utf16([0xff, 0xfe], u16::to_le_bytes), list),
                ("utf16be.txt", utf16([0xfe, 0xff], u16::to_be_bytes), list),
                ("ansi.url", ansi, "https://files.example/a[1].zip"),
            ] {
                let path = window.root.join(name);
                std::fs::write(&path, bytes).unwrap();
                let offered =
                    links_offered_by(|| handle_dropped_paths(&*window.raw, vec![path.clone()]));
                assert_eq!(offered.as_deref(), Some(links), "{name}");
            }
        },
    );
}

#[test]
fn a_dropped_list_on_a_slow_disk_does_not_hold_the_window_up() {
    use std::io::Write;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_OUTBOUND;
    use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW};

    in_each_theme(|window| unsafe {
        let link = "https://files.example/a.zip";
        // A pipe stands for the disk: whoever reads it waits until something is written.
        let path = format!(r"\\.\pipe\ssdownload-list-{}.txt", uuid::Uuid::new_v4());
        let pipe = CreateNamedPipeW(
            wide(&path).as_ptr(),
            PIPE_ACCESS_OUTBOUND,
            0,
            1,
            4096,
            4096,
            0,
            null(),
        );
        let mut disk = std::fs::File::from_raw_handle(pipe as RawHandle);
        let (went_on, window_goes_on) = std::sync::mpsc::channel();
        let pipe = pipe as isize;
        let disk = std::thread::spawn(move || {
            ConnectNamedPipe(pipe as HANDLE, null_mut());
            let free = window_goes_on.recv_timeout(Duration::from_secs(5)).is_ok();
            disk.write_all(link.as_bytes()).unwrap();
            disk.sync_all().unwrap();
            free
        });
        let links = links_offered_by(|| {
            handle_dropped_paths(&*window.raw, vec![PathBuf::from(path)]);
            let _ = went_on.send(());
        });
        assert!(disk.join().unwrap(), "the window waited for the disk");
        assert_eq!(links.as_deref(), Some(link));
    });
}

#[test]
fn a_list_that_is_read_while_a_dialog_is_open_is_offered_after_it() {
    in_each_theme(|window| unsafe {
        let link = "https://files.example/a.zip";
        let path = window.root.join("list.txt");
        std::fs::write(&path, link).unwrap();
        handle_dropped_paths(&*window.raw, vec![path]);
        // As a modal dialog does it.
        EnableWindow(window.hwnd, 0);
        run_until("the list is read", || !(*window.raw).lists_read.is_empty());
        assert!(thread_windows(CLASS_DIALOG).is_empty());
        let links = links_offered_by(|| {
            EnableWindow(window.hwnd, 1);
        });
        assert_eq!(links.as_deref(), Some(link));
        assert!((*window.raw).lists_read.is_empty());
    });
}

#[test]
fn a_list_whose_worker_panics_ends_in_a_message() {
    in_each_theme(|window| unsafe {
        let told = Rc::new(RefCell::new(Vec::new()));
        let read = told.clone();
        let shown = when_shown(CLASS_ALERT, move |alert| {
            *read.borrow_mut() = [alert, GetDlgItem(alert, ALERT_BODY_ID)]
                .map(|part| text(part))
                .to_vec();
            DestroyWindow(alert);
        });
        offer_links(window.hwnd, "Import list", || {
            panic!("the worker of a test")
        });
        run_until("the message is shown", || shown.get());
        // The worker writes in the language of the app, not in the one of this thread.
        let failed = std::thread::spawn(|| {
            crate::i18n::ui(
                "Dosya beklenmeyen bir hata nedeniyle okunamadı.",
                "The file could not be read because of an unexpected error.",
            )
        });
        assert_eq!(told.take(), ["Import list", failed.join().unwrap()]);
    });
}

#[test]
fn a_list_that_is_read_during_the_exit_opens_nothing() {
    in_each_theme(|window| unsafe {
        let opened = when_shown(CLASS_DIALOG, |dialog| {
            DestroyWindow(dialog);
        });
        let list = ListRead {
            title: "Import list",
            links: Ok("https://files.example/a.zip".into()),
        };
        // The exit waits for the downloads to be saved, and a list can be read meanwhile.
        post_list(window.hwnd, list);
        begin_exit(&mut *window.raw);
        pump_messages();
        assert!(!opened.get(), "New download opened over a window that goes");
        STEP.take();
    });
}

thread_local! {
    static TEXTS: Cell<usize> = const { Cell::new(0) };
    static COUNTED_PROC: Cell<isize> = const { Cell::new(0) };
}

/// Counts the texts written to a window.
unsafe extern "system" fn count_texts(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_SETTEXT {
        TEXTS.set(TEXTS.get() + 1);
    }
    let previous: WNDPROC = std::mem::transmute(COUNTED_PROC.get());
    CallWindowProcW(previous, hwnd, msg, wparam, lparam)
}

#[test]
fn a_selection_of_many_rows_refreshes_the_window_once() {
    in_each_theme(|window| unsafe {
        const ROWS: usize = 300;
        let jobs = || -> Vec<Job> {
            (0..ROWS)
                .map(|n| sample_job(&format!("{n}.bin"), JobState::Completed))
                .collect()
        };
        window.show_jobs(jobs());
        let status = (*window.raw).status;
        COUNTED_PROC.set(SetWindowLongPtrW(
            status,
            GWLP_WNDPROC,
            count_texts as *const () as isize,
        ));
        window.select_all();
        assert_eq!(window.selected_count(), ROWS);
        assert!(
            window.status_text().contains("300 selected"),
            "{}",
            window.status_text()
        );
        assert!(TEXTS.get() <= 2, "{} texts for one Ctrl+A", TEXTS.get());

        // Rows that are listed again keep the selection, for the price of one refresh too.
        TEXTS.set(0);
        set_text(status, "");
        window.show_jobs(jobs());
        assert_eq!(window.selected_count(), ROWS, "every row is still selected");
        assert!(TEXTS.get() <= 3, "{} texts for one new list", TEXTS.get());
    });
}

#[test]
fn a_command_on_many_rows_is_one_step_for_the_engine() {
    in_each_theme(|window| unsafe {
        const ROWS: u64 = 12;
        let ids: Vec<String> = (0..ROWS)
            .map(|n| window.add(format!("https://files.example/{n}.bin"), false))
            .collect();
        refresh(&mut *window.raw, true);
        window.select_all();
        for (answer, state) in [
            (None, Some(JobState::Paused)),
            (None, Some(JobState::Scheduled)),
            (Some(IDNO), None),
        ] {
            let before = window.app.snapshot().revision;
            match answer {
                Some(answer) => {
                    when_shown(CLASS_ALERT, move |alert| {
                        SendMessageW(alert, WM_COMMAND, answer as usize, 0);
                    });
                    remove_selected(&*window.raw);
                }
                None => pause_resume_selected(&*window.raw),
            }
            run_until("the command has reached every row", || {
                ids.iter().all(|id| window.state_of(id) == state)
            });
            let steps = window.app.snapshot().revision - before;
            assert!(steps < ROWS, "{steps} steps for {ROWS} rows");
            refresh(&mut *window.raw, true);
            pump_messages();
        }
    });
}

#[test]
fn start_now_counts_and_starts_only_the_rows_it_can() {
    let server = small_files();
    in_each_theme(|window| unsafe {
        let done = window.finish_a_download(&server);
        let waiting = window.add(server.url("/waiting.bin"), false);
        refresh(&mut *window.raw, true);
        window.select_all();

        let snapshot = window.app.snapshot();
        let jobs: Vec<&Job> = snapshot.jobs.iter().collect();
        assert_eq!(jobs.len(), 2);
        let menu = CreatePopupMenu();
        let glyphs = if modern() {
            modern_job_menu(&*window.raw, menu, &jobs).1
        } else {
            classic_job_menu(&*window.raw, menu, &jobs);
            Vec::new()
        };
        let mut label = [0u16; 128];
        GetMenuStringW(
            menu,
            ID_START_NOW as u32,
            label.as_mut_ptr(),
            128,
            MF_BYCOMMAND,
        );
        DestroyMenu(menu);
        for bitmap in glyphs {
            DeleteObject(bitmap as HGDIOBJ);
        }
        assert_eq!(
            String::from_utf16_lossy(&label).trim_end_matches('\0'),
            "Start now (1)"
        );

        let refused = when_shown(CLASS_ALERT, |alert| {
            DestroyWindow(alert);
        });
        main_command(&mut *window.raw, ID_START_NOW, 0);
        run_until("the waiting download is done", || {
            window.state_of(&waiting) == Some(JobState::Completed)
        });
        assert_eq!(window.state_of(&done), Some(JobState::Completed));
        assert!(!refused.get(), "nothing is refused");
        STEP.take();
    });
}

#[test]
fn rename_opens_only_for_a_finished_download() {
    let server = small_files();
    in_each_theme(|window| unsafe {
        let finished = window.finish_a_download(&server);
        let waiting = window.add(server.url("/waiting.bin"), false);
        refresh(&mut *window.raw, true);
        for (id, opens) in [(finished, true), (waiting, false)] {
            window.select_only(&id);
            let shown = when_shown(CLASS_DIALOG, |dialog| {
                DestroyWindow(dialog);
            });
            main_command(&mut *window.raw, ID_RENAME, 1);
            STEP.take();
            assert_eq!(shown.get(), opens);
        }
    });
}

#[test]
fn dragged_rows_go_to_the_gap_they_are_dropped_in() {
    in_each_theme(|window| unsafe {
        for n in 0..3 {
            window.add(format!("https://files.example/{n}.bin"), false);
        }
        refresh(&mut *window.raw, true);
        let height = {
            let row = window.row_area(0);
            row.bottom - row.top
        };
        let below_all = window.row_area(2).bottom + height;
        let start = window.queue();
        let [a, b, c] = [0, 1, 2].map(|n| start[n].clone());
        for (dragged, y, escape, expected) in [
            // The lower half of the next row is the gap behind it.
            (
                &a,
                window.row_area(1).bottom - 2,
                false,
                [b.clone(), a.clone(), c.clone()],
            ),
            (&b, below_all, false, [a.clone(), c.clone(), b.clone()]),
            (
                &b,
                window.row_area(0).top + 2,
                false,
                [b.clone(), a.clone(), c.clone()],
            ),
            (&b, below_all, true, [b.clone(), a.clone(), c.clone()]),
        ] {
            window.select_only(dragged);
            window.drag_selection_to(y, escape);
            refresh(&mut *window.raw, true);
            assert_eq!(window.queue(), expected, "dropped at {y}, Escape: {escape}");
        }
    });
}

#[test]
fn several_rows_can_be_moved_to_a_queue_from_their_menu() {
    in_each_theme(|window| unsafe {
        let ui = &mut *window.raw;
        ui.ui_mode = UiMode::Advanced;
        ui.snapshot.settings.queues.push(QueuePolicy {
            id: "second".into(),
            name: "Second".into(),
            ..QueuePolicy::default()
        });
        let jobs = [
            sample_job("a.bin", JobState::Paused),
            sample_job("b.bin", JobState::Completed),
        ];
        let jobs: Vec<&Job> = jobs.iter().collect();
        let menu = CreatePopupMenu();
        let glyphs = if modern() {
            modern_job_menu(ui, menu, &jobs).1
        } else {
            classic_job_menu(ui, menu, &jobs);
            Vec::new()
        };
        let offered = GetMenuState(menu, ID_QUEUE_BASE as u32 + 1, MF_BYCOMMAND) != u32::MAX;
        DestroyMenu(menu);
        for bitmap in glyphs {
            DeleteObject(bitmap as HGDIOBJ);
        }
        assert!(offered, "the menu lists the second queue");
    });
}

#[test]
fn a_window_behind_a_modal_dialog_takes_no_drop() {
    in_each_theme(|window| unsafe {
        let mut target = DropTarget {
            vtable: &DROP_TARGET_VTABLE,
            refs: AtomicU32::new(1),
            hwnd: window.hwnd,
        };
        for (enabled, answer) in [(1, DROPEFFECT_COPY), (0, DROPEFFECT_NONE)] {
            EnableWindow(window.hwnd, enabled);
            let (mut entered, mut moved) = (u32::MAX, u32::MAX);
            drop_drag_enter(&mut target, null_mut(), 0, 0, &mut entered);
            drop_drag_over(&mut target, 0, 0, &mut moved);
            assert_eq!((entered, moved), (answer, answer), "enabled={enabled}");
        }
        EnableWindow(window.hwnd, 1);
    });
}

#[test]
fn a_dialog_over_another_one_leaves_the_window_as_it_found_it() {
    in_each_theme(|window| unsafe {
        for enabled in [1, 0] {
            EnableWindow(window.hwnd, enabled);
            when_shown(CLASS_DIALOG, |dialog| {
                DestroyWindow(dialog);
            });
            show_speed_limit(window.hwnd, window.app.clone(), Vec::new(), 0);
            assert_eq!(IsWindowEnabled(window.hwnd), enabled, "after a dialog");
            when_shown(CLASS_ALERT, |alert| {
                DestroyWindow(alert);
            });
            message(window.hwnd, "Text", "Title", MB_OK);
            assert_eq!(IsWindowEnabled(window.hwnd), enabled, "after a message");
        }
    });
}

#[test]
fn a_status_message_is_not_replaced_by_the_counters_at_once() {
    in_each_theme(|window| unsafe {
        let id = window.add("https://files.example/a.bin".into(), false);
        window.app.message("Saved to a new folder.".into(), false);
        refresh(&mut *window.raw, true);
        assert_eq!(window.status_text(), "Saved to a new folder.");
        // One download fewer waits, which the counters would show.
        window
            .app
            .dispatch_result(Action::PauseJobs { ids: vec![id] })
            .unwrap();
        refresh(&mut *window.raw, false);
        assert_eq!(window.status_text(), "Saved to a new folder.");
    });
}

#[test]
fn the_end_of_a_queue_that_notifies_is_shown_once() {
    let server = small_files();
    in_each_theme(|window| unsafe {
        let mut queue = window.app.snapshot().settings.queues[0].clone();
        queue.completion = CompletionAction::Notify;
        window
            .app
            .dispatch(Action::UpdateQueuePolicy { queue })
            .unwrap();
        window.finish_a_download(&server);
        run_until("the queue is done", || {
            !window.app.snapshot().completion_events.is_empty()
        });
        let told = window.app.snapshot().completion_events[0].message.clone();
        refresh(&mut *window.raw, false);
        assert_eq!(window.status_text(), told);
        set_text((*window.raw).status, "Something else");
        refresh(&mut *window.raw, false);
        assert_eq!(window.status_text(), "Something else", "it is told once");
    });
}

#[test]
fn shut_down_when_done_of_the_tray_leaves_the_action_of_a_queue_alone() {
    in_each_theme(|window| unsafe {
        let mut queue = window.app.snapshot().settings.queues[0].clone();
        queue.completion = CompletionAction::Notify;
        window
            .app
            .dispatch(Action::UpdateQueuePolicy { queue })
            .unwrap();
        for on in [true, false] {
            main_command(&mut *window.raw, ID_TRAY_SHUTDOWN, 0);
            let snapshot = window.app.snapshot();
            assert_eq!(snapshot.shutdown_when_done, on);
            assert_eq!(
                snapshot.settings.queues[0].completion,
                CompletionAction::Notify
            );
        }
    });
}

#[test]
fn the_tray_ends_a_shutdown_the_default_queue_would_repeat() {
    on_main_window(
        false,
        |_| {},
        |window| unsafe {
            let mut queue = window.app.snapshot().settings.queues[0].clone();
            queue.completion = CompletionAction::ShutdownComputer {
                countdown_seconds: 60,
            };
            window
                .app
                .dispatch(Action::UpdateQueuePolicy { queue })
                .unwrap();
            main_command(&mut *window.raw, ID_TRAY_SHUTDOWN, 0);
            let snapshot = window.app.snapshot();
            assert!(!snapshot.shutdown_when_done);
            assert_eq!(
                snapshot.settings.queues[0].completion,
                CompletionAction::None
            );
        },
    );
}

#[test]
fn a_shutdown_countdown_shows_over_everything_and_can_be_cancelled_from_the_keyboard() {
    use windows_sys::Win32::UI::Accessibility::ROLE_SYSTEM_ALERT;

    let server = small_files();
    for (in_modern, level) in [(false, UiMode::Simple), (true, UiMode::Advanced)] {
        let seed = |app: &App| {
            let mut settings = app.snapshot().settings;
            settings.ui_mode = level.as_str().into();
            app.update_settings_quiet(settings).unwrap();
        };
        on_main_window(in_modern, seed, |window| unsafe {
            main_command(&mut *window.raw, ID_TRAY_SHUTDOWN, 0);
            window.finish_a_download(&server);
            run_until("the countdown runs", || {
                window.app.snapshot().completion_countdown.is_some()
            });
            // The window waits in the tray and the user works in another program.
            ShowWindow(window.hwnd, SW_HIDE);
            let other = other_window();
            SetActiveWindow(other);
            refresh(&mut *window.raw, false);
            refresh(&mut *window.raw, false);
            let cards = thread_windows(CLASS_CARD);
            assert_eq!(cards.len(), 1, "the countdown has one window");
            let card = cards[0];
            assert_eq!(GetActiveWindow(), other, "the keyboard stays where it is");
            let style = GetWindowLongPtrW(card, GWL_EXSTYLE) as u32;
            assert_ne!(style & WS_EX_TOPMOST, 0, "it is above the other windows");
            assert_eq!(
                style & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE),
                0,
                "Alt+Tab and the taskbar reach it"
            );
            UpdateWindow(card);
            let left = window.app.snapshot().completion_countdown.unwrap();
            assert!(left.remaining_seconds > 30, "{left:?}");
            let (name, role) = announced(card);
            assert!(
                name.contains("shuts down the computer in") && name.contains(':'),
                "a screen reader reads {name:?}"
            );
            assert_eq!(role, ROLE_SYSTEM_ALERT);

            // Once the user goes there, the keyboard is on Cancel.
            SetActiveWindow(card);
            assert_eq!(text(GetFocus()), "Cancel");
            let mut key: MSG = zeroed();
            key.hwnd = GetFocus();
            key.message = WM_KEYDOWN;
            key.wParam = VK_RETURN as usize;
            assert!(dialog_message(window.hwnd, &key), "Enter is taken");
            let snapshot = window.app.snapshot();
            assert!(snapshot.completion_countdown.is_none(), "it was cancelled");
            assert!(!snapshot.shutdown_when_done);
            assert_eq!(IsWindow(card), 0, "nothing counts any more");
            DestroyWindow(other);
        });
    }
}

#[test]
fn closing_the_countdown_cancels_it() {
    let server = small_files();
    on_main_window(
        false,
        |_| {},
        |window| unsafe {
            main_command(&mut *window.raw, ID_TRAY_SHUTDOWN, 0);
            window.finish_a_download(&server);
            run_until("the countdown runs", || {
                window.app.snapshot().completion_countdown.is_some()
            });
            refresh(&mut *window.raw, false);
            for card in thread_windows(CLASS_CARD) {
                SendMessageW(card, WM_CLOSE, 0, 0);
            }
            assert!(window.app.snapshot().completion_countdown.is_none());
            assert!(thread_windows(CLASS_CARD).is_empty());
        },
    );
}

#[test]
fn the_controls_without_a_label_have_a_name_in_both_themes() {
    in_each_theme(|window| unsafe {
        let ui = &*window.raw;
        for (control, name) in [
            (ui.search, "Search downloads"),
            (ui.filter, "Filter"),
            (ui.list, "Downloads"),
            (ui.details, "Job details"),
        ] {
            assert_eq!(announced(control).0, name, "modern={}", modern());
        }
    });
}

#[test]
fn a_tray_menu_opens_at_the_place_the_shell_names() {
    in_each_theme(|window| unsafe {
        let place = Rc::new(Cell::new(None));
        let read = place.clone();
        when_shown(CLASS_MENU, move |menu| {
            let mut rect: RECT = zeroed();
            GetWindowRect(menu, &mut rect);
            read.set(Some((rect.left, rect.top)));
            EndMenu();
        });
        let (x, y) = (140, 90);
        SendMessageW(
            window.hwnd,
            WM_TRAY,
            ((y << 16) | x) as usize,
            ((TRAY_ID << 16) | WM_CONTEXTMENU) as isize,
        );
        let (left, top) = place.get().expect("the menu opened");
        assert!(
            (left - x).abs() <= 8 && (top - y).abs() <= 8,
            "the menu is at {left}, {top}"
        );
    });
}

#[test]
fn a_percentage_is_written_the_way_the_language_writes_it() {
    for (language, body) in [("tr", "İndiriliyor · %45"), ("en", "İndiriliyor · 45%")] {
        let text = crate::i18n::with_language(language, || notice_body("İndiriliyor", Some(45)));
        assert_eq!(text, body, "{language}");
    }
}

/// A stand-in for the shell's taskbar list that counts the states it is given.
#[repr(C)]
struct FakeTaskbar {
    vtable: *const [usize; 12],
    states: Cell<u32>,
}

unsafe extern "system" fn fake_release(_: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn fake_state(this: *mut c_void, _: HWND, _: u32) -> i32 {
    let states = &(*(this as *const FakeTaskbar)).states;
    states.set(states.get() + 1);
    0
}

#[test]
fn a_new_taskbar_button_gets_the_state_it_should_show() {
    in_each_theme(|window| unsafe {
        let mut vtable = [0usize; 12];
        vtable[2] = fake_release as *const () as usize;
        vtable[10] = fake_state as *const () as usize;
        let mut fake = FakeTaskbar {
            vtable: &vtable,
            states: Cell::new(0),
        };
        // The state the button had before the window was hidden.
        (*window.raw).taskbar = Some(Taskbar {
            list: (&mut fake as *mut FakeTaskbar).cast(),
            state: TBPF_NOPROGRESS,
            permille: 0,
        });
        let created = RegisterWindowMessageW(wide("TaskbarButtonCreated").as_ptr());
        SendMessageW(window.hwnd, created, 0, 0);
        (*window.raw).taskbar = None;
        assert_eq!(fake.states.get(), 1);
    });
}

#[test]
fn the_width_of_a_column_is_kept_for_the_next_start() {
    in_each_theme(|window| unsafe {
        let width = |window: &MainWindow, column: usize| {
            SendMessageW(window.list(), LVM_GETCOLUMNWIDTH, column, 0) as i32
        };
        let unchanged = width(window, COL_STATE);
        SendMessageW(window.list(), LVM_SETCOLUMNWIDTH, COL_NAME, 333);
        window.reopen();
        assert_eq!(width(window, COL_NAME), 333);
        assert_eq!(width(window, COL_STATE), unchanged);
    });
}

/// A window that grows to one and a half times its size the first time it is shown, as one does
/// that comes to a monitor with a higher DPI.
unsafe extern "system" fn growing_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    thread_local! {
        static GROWN: Cell<bool> = const { Cell::new(false) };
    }
    if msg == WM_WINDOWPOSCHANGED && IsWindowVisible(hwnd) != 0 && !GROWN.replace(true) {
        let mut rect: RECT = zeroed();
        GetWindowRect(hwnd, &mut rect);
        SetWindowPos(
            hwnd,
            null_mut(),
            0,
            0,
            (rect.right - rect.left) * 3 / 2,
            (rect.bottom - rect.top) * 3 / 2,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[test]
fn a_window_saved_on_a_monitor_with_another_dpi_opens_at_the_size_it_had() {
    on_private_desktop(|| unsafe {
        let class = wide("SsdGrowingProbe");
        let registration = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(growing_proc),
            hInstance: GetModuleHandleW(null()),
            lpszClassName: class.as_ptr(),
            ..zeroed()
        };
        RegisterClassExW(&registration);
        let window = CreateWindowExW(
            0,
            class.as_ptr(),
            null(),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            300,
            200,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        let saved = [40, 30, 640, 430, 0];
        show_window(window, &Cell::new(Some(saved)));
        assert_eq!(placement_to_save(window, true), Some(saved));
        DestroyWindow(window);
    });
}

#[test]
fn a_clipboard_that_another_program_has_open_is_tried_again() {
    let mut attempts = 0;
    let opened = works_shortly(|| {
        attempts += 1;
        attempts == 3
    });
    assert!(opened);
    assert_eq!(attempts, 3);
    assert!(!works_shortly(|| false), "it gives up in the end");
}

#[test]
fn settings_say_when_another_program_has_ctrl_shift_d() {
    on_private_desktop(|| {
        crate::i18n::with_language("en", || unsafe {
            for refused in [false, true] {
                HOTKEY_REFUSED.set(refused);
                let kind = super::settings_kind(UiMode::Advanced);
                let dialog = HiddenDialog::seeded(kind, 560, 500, |_| {});
                let DialogKind::Settings(f) = dialog.kind() else {
                    unreachable!()
                };
                let label = text(f.hotkey);
                assert!(label.contains("Ctrl+Shift+D"), "{label}");
                assert_eq!(label.contains("another program"), refused, "{label}");
            }
        });
    });
}

#[test]
fn a_new_profile_leaves_ctrl_shift_d_to_the_browser_and_a_stored_one_keeps_its_choice() {
    assert!(!Settings::first_run().global_hotkey);
    for (stored, on) in [
        ("{}", true),
        (r#"{"global_hotkey":true}"#, true),
        (r#"{"global_hotkey":false}"#, false),
    ] {
        let settings: Settings = serde_json::from_str(stored).unwrap();
        assert_eq!(settings.global_hotkey, on, "{stored}");
    }
}

thread_local! {
    /// Where the two colours of `present_proc`'s window meet.
    static EDGE: Cell<i32> = const { Cell::new(0) };
}

/// A window in two colours that meet at `EDGE`; its child is in a third.
unsafe extern "system" fn present_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND | WM_PRINTCLIENT => {
            let (edge, colours) = if GetParent(hwnd).is_null() {
                (EDGE.get(), [0x0000ff, 0xff0000])
            } else {
                (0, [0, 0x00ff00])
            };
            let mut left: RECT = zeroed();
            GetClientRect(hwnd, &mut left);
            let mut right = left;
            left.right = edge;
            right.left = edge;
            for (area, colour) in [left, right].iter().zip(colours) {
                let brush = CreateSolidBrush(colour);
                FillRect(wparam as HDC, area, brush);
                DeleteObject(brush as HGDIOBJ);
            }
            1
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// The colours of one row of a window's client area, from left to right on the screen.
pub(super) unsafe fn row_colours(hwnd: HWND, y: i32) -> Vec<u32> {
    let mut client: RECT = zeroed();
    GetClientRect(hwnd, &mut client);
    let dc = GetDCEx(hwnd, null_mut(), DCX_CACHE);
    SetLayout(dc, 0);
    let row = (0..client.right).map(|x| GetPixel(dc, x, y)).collect();
    ReleaseDC(hwnd, dc);
    row
}

#[test]
fn a_dragged_split_reaches_the_screen_in_mirrored_windows_too() {
    on_private_desktop(|| unsafe {
        let class = wide("SsdPresentProbe");
        let registration = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(present_proc),
            hInstance: GetModuleHandleW(null()),
            lpszClassName: class.as_ptr(),
            ..zeroed()
        };
        RegisterClassExW(&registration);
        let create = |ex_style: u32, style: u32, parent: HWND, [x, y, width, height]: [i32; 4]| {
            CreateWindowExW(
                ex_style,
                class.as_ptr(),
                null(),
                style,
                x,
                y,
                width,
                height,
                parent,
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            )
        };
        let paint = RDW_ERASE | RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW;
        for ex_style in [0, WS_EX_LAYOUTRTL] {
            EDGE.set(150);
            let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
            let window = create(ex_style, style, null_mut(), [60, 60, 600, 300]);
            let child = create(0, WS_CHILD | WS_VISIBLE, window, [20, 50, 60, 30]);
            ShowWindow(window, SW_SHOW);
            RedrawWindow(window, null(), null_mut(), paint);

            EDGE.set(450);
            MoveWindow(child, 100, 50, 60, 30, 0);
            present_client(window);
            let shown = [10, 60].map(|y| row_colours(window, y));
            RedrawWindow(window, null(), null_mut(), paint);
            let expected = [10, 60].map(|y| row_colours(window, y));
            assert!(
                shown == expected,
                "ex_style={ex_style:#x}: the window shows its new layout"
            );
            DestroyWindow(window);
        }
    });
}

/// The errors the app has reported to its user.
fn reported_errors(app: &App) -> Vec<String> {
    let messages = app.snapshot().messages;
    messages
        .iter()
        .filter(|message| message.error)
        .map(|message| message.text.clone())
        .collect()
}

#[test]
fn every_download_a_command_fails_for_is_reported_once() {
    on_main_window(
        true,
        |_| {},
        |window| unsafe {
            let commands = &(*window.raw).commands;
            commands.send(
                ["gone", "gone too"]
                    .map(|id| Action::Reorder {
                        ids: vec![id.into()],
                        top: true,
                    })
                    .to_vec(),
            );
            // The batches run in order, so the queue is there once the one before it is through.
            commands.send(vec![Action::CreateQueue {
                name: "After".into(),
            }]);
            run_until("the batch is through", || {
                let queues = window.app.snapshot().settings.queues;
                queues.iter().any(|queue| queue.name == "After")
            });
            let errors = reported_errors(&window.app);
            assert_eq!(errors.len(), 2, "{errors:?}");
        },
    );
}

#[test]
fn downloading_again_to_a_folder_that_is_gone_does_not_hold_the_window() {
    on_main_window(
        true,
        |_| {},
        |window| unsafe {
            // A file where the folder was.
            let folder = window.root.join("gone");
            std::fs::write(&folder, b"").unwrap();
            let mut job = sample_job("again", JobState::Completed);
            job.request.url = "https://files.example/again.zip".into();
            job.path = folder.join("again.zip");
            window.show_jobs(vec![job]);
            window.select_only("again");
            let held = when_shown(CLASS_ALERT, |alert| {
                DestroyWindow(alert);
            });
            main_command(&mut *window.raw, ID_REDOWNLOAD, 0);
            run_until("the failure is reported", || {
                !reported_errors(&window.app).is_empty()
            });
            assert!(!held.get(), "a message box stands before the window");
            assert_eq!(reported_errors(&window.app).len(), 1);
        },
    );
}

#[test]
fn the_media_support_entry_can_be_used_while_the_support_is_installed() {
    on_main_window(
        true,
        |_| {},
        |window| unsafe {
            let ui = &*window.raw;
            let mut snapshot = window.app.snapshot();
            for tool in &mut snapshot.tools {
                tool.installed = true;
            }
            let usable = |snapshot: &AppSnapshot| {
                update_tools_menu(ui, snapshot);
                let state = GetMenuState(GetMenu(ui.hwnd), ID_INSTALL_TOOLS as u32, MF_BYCOMMAND);
                state & MF_GRAYED == 0
            };
            assert!(usable(&snapshot), "it brings the newest components");
            snapshot.installing_tools = true;
            assert!(!usable(&snapshot), "an installation is running");
        },
    );
}
