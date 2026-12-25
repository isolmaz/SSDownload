use crate::{
    app::App,
    logging::Level,
    model::{
        Action, AddRequest, AppSnapshot, AudioSelection, ColorMode, CompletionAction, DownloadKind,
        ExternalSubtitle, FolderRule, InspectRequest, Job, JobState, MediaFormat, MediaInfo,
        MediaLaunch, QueuePolicy, Settings, SiteCrawlRequest, SiteCrawlResult, SubtitleSelection,
        SubtitleTrack, SyncPolicy, ToolProgress, UiMode, UsageModes, UserMessage,
        ONBOARDING_VERSION,
    },
    tools::{without_component_names, OwnText},
};
use anyhow::{bail, Result};
use chrono::{Local, NaiveDateTime, TimeZone};
use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    mem::{size_of, zeroed},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::*, Gdi::*},
    System::{
        Com::{CoTaskMemFree, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL},
        DataExchange::{
            AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
            IsClipboardFormatAvailable, OpenClipboard, RemoveClipboardFormatListener,
            SetClipboardData,
        },
        LibraryLoader::{GetModuleHandleW, GetProcAddress},
        // GlobalFree comes from Foundation (windows-sys 0.59).
        Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE},
        Ole::{
            OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
            DROPEFFECT_COPY, DROPEFFECT_NONE,
        },
        SystemServices::{SS_NOPREFIX, SS_OWNERDRAW},
        Threading::{AttachThreadInput, GetCurrentProcessId},
    },
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        Controls::*,
        HiDpi::{
            AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi,
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        },
        Input::KeyboardAndMouse::{
            EnableWindow, GetFocus, GetKeyState, IsWindowEnabled, RegisterHotKey, ReleaseCapture,
            SetCapture, SetFocus, TrackMouseEvent, UnregisterHotKey, MOD_CONTROL, MOD_NOREPEAT,
            MOD_SHIFT, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, VK_DELETE, VK_DOWN, VK_END,
            VK_F5, VK_HOME, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_TAB, VK_UP,
        },
        Shell::*,
        WindowsAndMessaging::*,
    },
};

mod alert;
mod card;
mod dialog_commands;
mod dialog_controls;
mod dialog_layout;
mod dialog_refresh;
mod fluent;
mod theme;
use alert::*;
use card::*;
use dialog_commands::*;
use dialog_controls::*;
use dialog_layout::*;
use dialog_refresh::*;
use fluent::*;
use theme::*;

const CLASS_MAIN: &str = crate::bridge::MAIN_WINDOW_CLASS;
const CLASS_DIALOG: &str = "SSDownload.NativeDialog";
/// The themed replacement for MessageBoxW.
const CLASS_ALERT: &str = "SSDownload.AlertBox";
const APP_TITLE: &str = "SSDownload - İndirme Yöneticisi";
const TIMER_REFRESH: usize = 1;
const TIMER_DIALOG: usize = 2;
/// Repaints the bars of processing jobs while any job is processing.
const TIMER_SWEEP: usize = 3;
const WM_TRAY: u32 = WM_APP + 31;
const TRAY_ID: u32 = 1;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const CF_UNICODETEXT_: u32 = 13;
const WM_DROP_TEXT: u32 = WM_APP + 32;
const CF_HDROP_: u32 = 15;
/// File paths from an OLE drop (lparam = `Box<Vec<PathBuf>>`), delivered the way
/// `WM_DROPFILES` would be: a registered OLE drop target replaces that message.
const WM_DROP_FILES: u32 = WM_APP + 41;
const WM_SHOW_WIZARD: u32 = WM_APP + 33;
/// A second launch whose handoff ran out (the pipe stayed silent) asks for the raise the
/// desktop performs for `Action::ShowWindow`; the value is shared through `bridge`.
const WM_RAISE_WINDOW: u32 = crate::bridge::WM_RAISE_WINDOW;
/// Ends the session once every modal dialog of the main window is gone.
const WM_EXIT_AFTER_DIALOGS: u32 = WM_APP + 35;
/// Polite WM_CLOSE rounds before the exit closes the rest synchronously.
const EXIT_CLOSE_ROUNDS: usize = 8;
/// Deferred menu bar repaint: the menu code draws its own highlight first.
const WM_PAINT_MENU: u32 = WM_APP + 34;
/// The shell asks a themed window to draw its own menu bar and items with these
/// undocumented messages; DefWindowProc answers them with the light theme's
/// brushes, which is what a fast cursor over the dark bar used to uncover.
const WM_UAHDRAWMENU: u32 = 0x0091;
const WM_UAHDRAWMENUITEM: u32 = 0x0092;
const S_OK_: i32 = 0;
const E_NOINTERFACE_: i32 = 0x80004002u32 as i32;

#[repr(C)]
struct DropTarget {
    vtable: *const DropTargetVTable,
    refs: AtomicU32,
    hwnd: HWND,
}
#[repr(C)]
struct DropTargetVTable {
    query_interface: unsafe extern "system" fn(
        *mut DropTarget,
        *const windows_sys::core::GUID,
        *mut *mut c_void,
    ) -> i32,
    add_ref: unsafe extern "system" fn(*mut DropTarget) -> u32,
    release: unsafe extern "system" fn(*mut DropTarget) -> u32,
    drag_enter: unsafe extern "system" fn(*mut DropTarget, *mut c_void, u32, i64, *mut u32) -> i32,
    drag_over: unsafe extern "system" fn(*mut DropTarget, u32, i64, *mut u32) -> i32,
    drag_leave: unsafe extern "system" fn(*mut DropTarget) -> i32,
    drop: unsafe extern "system" fn(*mut DropTarget, *mut c_void, u32, i64, *mut u32) -> i32,
}
#[repr(C)]
struct DataObject {
    vtable: *const DataObjectVTable,
}
#[repr(C)]
struct DataObjectVTable {
    query_interface: usize,
    add_ref: usize,
    release: usize,
    get_data: unsafe extern "system" fn(*mut DataObject, *const FORMATETC, *mut STGMEDIUM) -> i32,
}
const IID_IUNKNOWN: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const IID_IDROP_TARGET: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0x00000122_0000_0000_c000_000000000046);
fn guid_equal(a: &windows_sys::core::GUID, b: &windows_sys::core::GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}
static DROP_TARGET_VTABLE: DropTargetVTable = DropTargetVTable {
    query_interface: drop_query_interface,
    add_ref: drop_add_ref,
    release: drop_release,
    drag_enter: drop_drag_enter,
    drag_over: drop_drag_over,
    drag_leave: drop_drag_leave,
    drop: drop_data,
};
unsafe extern "system" fn drop_query_interface(
    this: *mut DropTarget,
    iid: *const windows_sys::core::GUID,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_NOINTERFACE_;
    }
    *out = null_mut();
    if !iid.is_null() && (guid_equal(&*iid, &IID_IUNKNOWN) || guid_equal(&*iid, &IID_IDROP_TARGET))
    {
        *out = this.cast();
        drop_add_ref(this);
        S_OK_
    } else {
        E_NOINTERFACE_
    }
}
unsafe extern "system" fn drop_add_ref(this: *mut DropTarget) -> u32 {
    (*this).refs.fetch_add(1, Ordering::Relaxed) + 1
}
unsafe extern "system" fn drop_release(this: *mut DropTarget) -> u32 {
    let left = (*this).refs.fetch_sub(1, Ordering::Release) - 1;
    if left == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        drop(Box::from_raw(this));
    }
    left
}
unsafe extern "system" fn drop_drag_enter(
    _this: *mut DropTarget,
    _data: *mut c_void,
    _keys: u32,
    _point: i64,
    effect: *mut u32,
) -> i32 {
    if !effect.is_null() {
        *effect = DROPEFFECT_COPY;
    }
    S_OK_
}
unsafe extern "system" fn drop_drag_over(
    _this: *mut DropTarget,
    _keys: u32,
    _point: i64,
    effect: *mut u32,
) -> i32 {
    if !effect.is_null() {
        *effect = DROPEFFECT_COPY;
    }
    S_OK_
}
unsafe extern "system" fn drop_drag_leave(_this: *mut DropTarget) -> i32 {
    S_OK_
}
unsafe extern "system" fn drop_data(
    this: *mut DropTarget,
    data: *mut c_void,
    _keys: u32,
    _point: i64,
    effect: *mut u32,
) -> i32 {
    // Dragged text or a link carries CF_UNICODETEXT; Explorer files carry only
    // CF_HDROP, which this target has to read itself once it owns the window.
    let posted = if let Some(value) = ole_unicode_text(data) {
        let boxed = Box::into_raw(Box::new(value));
        let sent = PostMessageW((*this).hwnd, WM_DROP_TEXT, 0, boxed as isize) != 0;
        if !sent {
            drop(Box::from_raw(boxed));
        }
        sent
    } else if let Some(paths) = ole_dropped_files(data) {
        let boxed = Box::into_raw(Box::new(paths));
        let sent = PostMessageW((*this).hwnd, WM_DROP_FILES, 0, boxed as isize) != 0;
        if !sent {
            drop(Box::from_raw(boxed));
        }
        sent
    } else {
        false
    };
    if !effect.is_null() {
        *effect = if posted {
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };
    }
    S_OK_
}
/// The file paths of an OLE drop that carries a CF_HDROP list.
unsafe fn ole_dropped_files(data: *mut c_void) -> Option<Vec<PathBuf>> {
    if data.is_null() {
        return None;
    }
    let object = data as *mut DataObject;
    let format = FORMATETC {
        cfFormat: CF_HDROP_ as u16,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT,
        lindex: -1,
        tymed: TYMED_HGLOBAL as u32,
    };
    let mut medium: STGMEDIUM = zeroed();
    if ((*(*object).vtable).get_data)(object, &format, &mut medium) < 0 {
        return None;
    }
    let paths = dropped_paths(medium.u.hGlobal as HDROP);
    ReleaseStgMedium(&mut medium);
    (!paths.is_empty()).then_some(paths)
}
unsafe fn ole_unicode_text(data: *mut c_void) -> Option<String> {
    if data.is_null() {
        return None;
    }
    let object = data as *mut DataObject;
    let format = FORMATETC {
        cfFormat: CF_UNICODETEXT_ as u16,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT,
        lindex: -1,
        tymed: TYMED_HGLOBAL as u32,
    };
    let mut medium: STGMEDIUM = zeroed();
    if ((*(*object).vtable).get_data)(object, &format, &mut medium) < 0 {
        return None;
    }
    let handle = medium.u.hGlobal;
    let ptr = GlobalLock(handle) as *const u16;
    if ptr.is_null() {
        ReleaseStgMedium(&mut medium);
        return None;
    }
    let capacity = (GlobalSize(handle) / 2).min(1_048_576);
    let mut len = 0usize;
    while len < capacity && *ptr.add(len) != 0 {
        len += 1;
    }
    let value = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
    GlobalUnlock(handle);
    ReleaseStgMedium(&mut medium);
    Some(value)
}

// Public, stable control identifiers used by UI automation and menu routing.
pub const ID_ADD: i32 = 1001;
pub const ID_ANALYZE: i32 = 1002;
pub const ID_PAUSE_RESUME: i32 = 1003;
pub const ID_REMOVE: i32 = 1004;
pub const ID_OPEN_FOLDER: i32 = 1005;
pub const ID_BATCH: i32 = 1006;
pub const ID_IMPORT_LIST: i32 = 1007;
pub const ID_EXPORT_LIST: i32 = 1008;
pub const ID_SPEED_LIMIT: i32 = 1105;
pub const ID_SITE_LOGINS: i32 = 1209;
pub const ID_RETRY_FAILED: i32 = 1106;
pub const ID_COPY_URL: i32 = 1110;
pub const ID_REDOWNLOAD: i32 = 1111;
pub const ID_RENAME: i32 = 1112;
pub const ID_MOVE_TOP: i32 = 1113;
pub const ID_MOVE_BOTTOM: i32 = 1114;
pub const ID_START_NOW: i32 = 1115;
pub const ID_OPEN_WHEN_DONE: i32 = 1116;
pub const ID_MINI_PANEL: i32 = 1117;
pub const ID_FINISH_RECORDING: i32 = 1118;
pub const ID_INSTALL_UPDATE: i32 = 1217;
const ID_TRAY_ADD: i32 = 1304;
const ID_TRAY_CLIPBOARD: i32 = 1305;
const ID_TRAY_SPEED_UNLIMITED: i32 = 1307;
const ID_TRAY_SPEED_1M: i32 = 1308;
const ID_TRAY_SPEED_512K: i32 = 1309;
const ID_TRAY_SPEED_CUSTOM: i32 = 1310;
const ID_TRAY_SHUTDOWN: i32 = 1311;
const ID_TRAY_FOLDER: i32 = 1312;
const ID_TRAY_QUIET: i32 = 1313;
/// "Kuyruğa taşı" submenu: one id per queue, in settings order.
const ID_QUEUE_BASE: i32 = 1500;
const WM_SHOW_TOUR: u32 = WM_APP + 37;
const HOTKEY_ADD: i32 = 1;
const NIN_BALLOONUSERCLICK_: u32 = 0x0405;
pub const ID_SEARCH: i32 = 1010;
pub const ID_FILTER: i32 = 1011;
pub const ID_JOB_LIST: i32 = 1020;
pub const ID_DETAILS: i32 = 1021;
pub const ID_STATUS: i32 = 1022;
pub const ID_JOB_TABS: i32 = 1023;
/// The column menus' items: one id per column, from here.
const ID_COLUMN_BASE: i32 = 1030;
/// The View menu's sort items: one id per column, then the direction and the
/// queue order.
const ID_SORT_BASE: i32 = 1040;
const ID_SORT_ASCENDING: i32 = 1046;
const ID_SORT_DESCENDING: i32 = 1047;
const ID_SORT_QUEUE: i32 = 1048;
const ID_PAGE_LARGER: i32 = 1049;
const ID_PAGE_SMALLER: i32 = 1050;
const WM_FIT_COLUMNS: u32 = WM_APP + 42;
pub const ID_PAUSE_ALL: i32 = 1101;
pub const ID_RESUME_ALL: i32 = 1102;
pub const ID_CLEAR_COMPLETED: i32 = 1103;
pub const ID_OPEN_FILE: i32 = 1104;
pub const ID_SETTINGS: i32 = 1201;
pub const ID_TOOLS: i32 = 1202;
pub const ID_BROWSER_SETUP: i32 = 1203;
pub const ID_EXIT: i32 = 1299;
pub const ID_DIAGNOSTICS: i32 = 1204;
pub const ID_QUEUE_MANAGER: i32 = 1205;
pub const ID_FOLDER_RULES: i32 = 1206;
pub const ID_SITE_CRAWLER: i32 = 1207;
pub const ID_SYNC_MANAGER: i32 = 1208;
pub const ID_SOURCE_REFRESH: i32 = 1210;
pub const ID_EVENT_LOG: i32 = 1211;
pub const ID_JOB_LOG: i32 = 1212;
const ID_JOB_ERROR: i32 = 1213;
/// Help menu entry that starts an update check without opening Settings.
const ID_UPDATE_CHECK: i32 = 1214;
/// The user-facing retry for the automatically downloaded media components. It
/// stays in both surfaces: the automatic attempt runs without asking, so a
/// failed one needs a way back that does not depend on the developer screen.
const ID_INSTALL_TOOLS: i32 = 1216;
/// Ctrl+A over the download list. Text controls keep their own select-all.
const ID_SELECT_ALL: i32 = 1406;
const ID_SHOW_TOUR: i32 = 1420;

pub const ID_WIZARD_VIDEO: i32 = 2401;
pub const ID_WIZARD_FILE: i32 = 2402;
pub const ID_WIZARD_AUDIO: i32 = 2403;
pub const ID_WIZARD_START: i32 = 2404;
pub const ID_WIZARD_SIMPLE: i32 = 2405;
pub const ID_WIZARD_ADVANCED: i32 = 2406;
pub const ID_WIZARD_CLASSIC: i32 = 2407;
pub const ID_WIZARD_MODERN: i32 = 2408;
pub const ID_SETTINGS_MODE_VIDEO: i32 = 2411;
pub const ID_SETTINGS_MODE_FILE: i32 = 2412;
pub const ID_SETTINGS_MODE_AUDIO: i32 = 2413;
pub const ID_SETTINGS_REOPEN_WIZARD: i32 = 2414;
pub const ID_SETTINGS_BROWSER_TRANSFER: i32 = 2415;
pub const ID_SETTINGS_CHECK_UPDATES: i32 = 2416;
pub const ID_SETTINGS_INSTALL_EXTENSION: i32 = 2417;
pub const ID_MEDIA_AUDIO_TRACKS: i32 = 2422;
pub const ID_MEDIA_SUBTITLE_TRACKS: i32 = 2423;
pub const ID_MEDIA_EXTERNAL_URL: i32 = 2424;
pub const ID_MEDIA_EXTERNAL_LANGUAGE: i32 = 2425;
pub const ID_MEDIA_EXTERNAL_LABEL: i32 = 2426;
pub const ID_MEDIA_EXTERNAL_KIND: i32 = 2427;
pub const ID_MEDIA_EXTERNAL_DEFAULT: i32 = 2428;
pub const ID_MEDIA_EXTERNAL_ADD: i32 = 2429;
pub const ID_MEDIA_EXTERNAL_LIST: i32 = 2430;
pub const ID_MEDIA_EXTERNAL_REMOVE: i32 = 2431;
pub const ID_MEDIA_FULL_VERIFICATION: i32 = 2432;

const Q_LIST: i32 = 2501;
const Q_NAME: i32 = 2502;
const Q_CONCURRENCY: i32 = 2503;
const Q_COMPLETION: i32 = 2504;
const Q_CREATE: i32 = 2505;
const Q_RENAME: i32 = 2506;
const Q_DELETE: i32 = 2507;
const Q_UPDATE: i32 = 2508;
const Q_MOVE_JOB: i32 = 2509;
const Q_COUNTDOWN: i32 = 2510;
const Q_CANCEL_COMPLETION: i32 = 2511;
const Q_ENABLED: i32 = 2512;
const Q_WINDOWS: i32 = 2513;
const Q_QUOTA: i32 = 2514;
const Q_PROGRAM: i32 = 2515;
const Q_ARGUMENTS: i32 = 2516;
const Q_DELAY: i32 = 2517;
const R_LIST: i32 = 2520;
const R_HOST: i32 = 2521;
const R_DIR: i32 = 2522;
const R_SUBDOMAINS: i32 = 2523;
const R_FILE: i32 = 2524;
const R_VIDEO: i32 = 2525;
const R_AUDIO: i32 = 2526;
const R_PRIORITY: i32 = 2527;
const R_SAVE: i32 = 2528;
const R_REMOVE: i32 = 2529;
const R_NEW: i32 = 2530;
const C_URL: i32 = 2540;
const C_DEPTH: i32 = 2541;
const C_PAGES: i32 = 2542;
const C_CANDIDATES: i32 = 2543;
const C_SCAN: i32 = 2544;
const C_LIST: i32 = 2545;
const C_ADD: i32 = 2546;
const Y_LIST: i32 = 2560;
const Y_URL: i32 = 2561;
const Y_DIR: i32 = 2562;
const Y_INTERVAL: i32 = 2563;
const Y_OVERWRITE: i32 = 2564;
const Y_ENABLED: i32 = 2565;
const Y_SAVE: i32 = 2566;
const Y_REMOVE: i32 = 2567;
const Y_RUN: i32 = 2568;
const Y_NEW: i32 = 2569;
const E_LIST: i32 = 2601;
const E_OPEN: i32 = 2602;
const E_PACKAGE: i32 = 2603;
const E_CLOSE: i32 = 2699;
const J_LIST: i32 = 2610;
const J_COPY: i32 = 2611;
const J_OPEN: i32 = 2612;
const J_CLOSE: i32 = 2698;

const ID_TRAY_SHOW: i32 = 1301;
const ID_TRAY_PAUSE: i32 = 1302;
const ID_TRAY_RESUME: i32 = 1303;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Active,
    Completed,
    Errors,
    Video,
    Audio,
    Documents,
    Archives,
    Programs,
}

/// The category filter a job belongs to, by kind first and then by file type.
fn job_category(job: &Job) -> Option<Filter> {
    match job.request.kind {
        DownloadKind::Video => return Some(Filter::Video),
        DownloadKind::Audio => return Some(Filter::Audio),
        _ => {}
    }
    let extension = Path::new(&job.name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    Some(match extension.as_str() {
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "wmv" | "flv" | "m4v" | "ts" => Filter::Video,
        "mp3" | "m4a" | "aac" | "flac" | "ogg" | "opus" | "wav" | "wma" => Filter::Audio,
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "rtf" | "odt"
        | "ods" | "epub" | "csv" | "md" => Filter::Documents,
        "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "iso" | "cab" => {
            Filter::Archives
        }
        "exe" | "msi" | "msix" | "appx" | "apk" | "dmg" | "deb" | "rpm" | "pkg" => Filter::Programs,
        _ => return None,
    })
}

struct MainUi {
    app: App,
    hwnd: HWND,
    /// Body text: commands, rows, tabs and the filter box.
    font: HFONT,
    details_font: HFONT,
    /// Caption text: the status line and the column headers.
    caption_font: HFONT,
    /// The menu bar's font, sized like the system menu font the bar is measured with.
    menu_font: HFONT,
    /// The command icons' font; null when no icon font is installed.
    icon_font: HFONT,
    icon: HICON,
    list: HWND,
    /// The tab page: the text of the selected tab.
    details: HWND,
    search: HWND,
    /// The search box's frame, which the window paints around the edit.
    search_frame: std::cell::Cell<RECT>,
    /// The tab page's card, which the window paints around the page text.
    page_card: std::cell::Cell<RECT>,
    /// True while the pointer is over the split, which then shows its grip.
    split_hot: bool,
    filter: HWND,
    status: HWND,
    /// Classic: the command buttons and the search label, in layout order.
    toolbar: Vec<HWND>,
    /// The tabs over the page: details, log and error of the selected download.
    tabs: HWND,
    /// Names the command buttons while only their icons show.
    tooltip: HWND,
    /// True while the window is too narrow for the command labels.
    labels_hidden: std::cell::Cell<bool>,
    /// Whether the window has been shown since it was created. The placement of a window that
    /// started hidden is where it was created, not where the saved one put it.
    shown: std::cell::Cell<bool>,
    /// The saved placement the first show of the window applies, so a window that started hidden
    /// opens where and as the user left it.
    first_show: std::cell::Cell<Option<[i32; 5]>>,
    visible_ids: Vec<String>,
    row_cache: HashMap<String, Vec<String>>,
    /// The Job log tab's page with the job and the file stamps it was read
    /// for: a refresh that finds the same stamps keeps the page.
    job_log: std::cell::RefCell<Option<JobLogPage>>,
    taskbar_created: u32,
    snapshot: AppSnapshot,
    filter_value: Filter,
    last_show_seq: u64,
    /// Last browser handoff the picker was opened for; a changed `seq` opens it.
    last_launch_seq: u64,
    seen_messages: u64,
    known_completed: HashSet<String>,
    clipboard_sequence_text: String,
    wizard_pending: bool,
    /// Surface depth and developer mode the menu bar currently reflects, so a
    /// settings change rebuilds it exactly once.
    ui_mode: UiMode,
    debug_mode: bool,
    /// Bottom-right progress of the background work the application reports on
    /// its own (the dependency install and a running update): what each has
    /// already told the user, so a repaint never repeats it.
    dependency_notice: ProgressNotice,
    update_notice: ProgressNotice,
    /// Menu bar item the keyboard or the mouse has hot, -1 when none.
    menu_hot: i32,
    /// True while a popup the bar owns is tracking: the item that opened it
    /// keeps its highlight even after the cursor moved into the popup.
    menu_open: bool,
    /// The update version the Yardım menu and the title currently announce; a
    /// check that finishes after the window exists changes it.
    update_version: Option<String>,
    /// Keyboard hint mode: Windows only underlines menu mnemonics while the
    /// user is working the bar from the keyboard (Alt held, or a menu open
    /// after Alt), so the strip tracks the same state.
    menu_hint: bool,
    management_capable: bool,
    exiting: bool,
    tray_added: bool,
    /// Next attempt to add the tray icon after a failed one, and the wait it
    /// followed; the shell may not be ready yet at logon.
    tray_retry: Option<(Instant, Duration)>,
    drop_target: *mut DropTarget,
    dpi: u32,
    taskbar: Option<Taskbar>,
    /// Last title text set on the window, so it is rewritten only on change.
    title_text: String,
    /// Tray tooltip and progress key last shown, for the same reason.
    tray_key: String,
    /// Tray icon drawn with the progress bar, owned here.
    tray_icon: HICON,
    /// Notifications stay silent until this instant ("1 saat bildirim gösterme").
    quiet_until: Option<Instant>,
    /// The download a completion balloon refers to.
    last_completed: Option<String>,
    /// True while the balloon last shown is a completion balloon, the only kind
    /// whose click opens `last_completed`'s folder.
    balloon_is_completion: std::cell::Cell<bool>,
    hotkey_registered: bool,
    /// Registration was refused (another program owns the key) this session.
    hotkey_failed: bool,
    /// Rows being dragged to a new place in the queue order.
    dragging: Option<Vec<String>>,
    /// The list's columns in display order, as indexes into `MAIN_COLUMNS`.
    /// Name is always first.
    columns: Vec<usize>,
    /// Every column's width in pixels, hidden ones included.
    column_widths: [i32; 6],
    /// The view's sort: column index into `MAIN_COLUMNS` and ascending.
    sort: Option<(usize, bool)>,
    /// The tab page's height in 96-dpi pixels; the layout keeps it in range.
    page_height: i32,
    /// While the split between list and tabs is dragged: the pointer's offset
    /// from the split's top edge.
    splitting: Option<i32>,
    /// Filter entry counts last written into the filter box.
    filter_counts: Vec<usize>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Native update offer, matching the application's message style: one line naming the
/// offered and the running version, the question, and a link to the release page for the
/// details. The first button downloads, verifies and installs (a portable copy opens the
/// release page instead), the second skips this version, the third postpones the offer.
pub fn offer_update(
    manifest: &crate::update::UpdateManifest,
) -> Option<crate::update::UpdateDecision> {
    offer_update_with(
        manifest,
        env!("CARGO_PKG_VERSION"),
        crate::update::is_installed_copy(),
        crate::update::RELEASES_PAGE,
        crate::update::open_in_browser,
    )
}

fn offer_update_with(
    manifest: &crate::update::UpdateManifest,
    current: &str,
    installed: bool,
    release_page: &str,
    open: fn(&str) -> bool,
) -> Option<crate::update::UpdateDecision> {
    let body = format!(
        "{}\n\n{}",
        crate::i18n::ui_format!(
            "SSDownload {new} hazır. Kullandığınız sürüm: {current}.",
            "SSDownload {new} is available. You have {current}.",
            new = manifest.version,
            current = current,
        ),
        crate::i18n::ui("Şimdi güncellensin mi?", "Update now?"),
    );
    let link = AlertLink {
        label: crate::i18n::ui_format!(
            "{0} sürümündeki yenilikler",
            "What's new in {0}",
            manifest.version
        ),
        target: release_page.to_string(),
        open,
        failure: crate::update::page_not_opened_notice(release_page),
    };
    let title = format!(
        "SSDownload {} {}",
        manifest.version,
        crate::i18n::ui("güncellemesi", "update"),
    );
    let answer = unsafe {
        run_alert_linked(
            std::ptr::null_mut(),
            &body,
            &title,
            MB_ICONQUESTION | MB_SETFOREGROUND | MB_TOPMOST,
            Some(&update_offer_buttons(installed)),
            Some(link),
        )
    };
    match answer {
        Some(IDYES) => Some(crate::update::UpdateDecision::Install),
        Some(UPDATE_SKIP) => Some(crate::update::UpdateDecision::Skip),
        _ => Some(crate::update::UpdateDecision::Later),
    }
}

const UPDATE_SKIP: i32 = 100;

/// The buttons of the update offer. Escape and the close button answer "Later" (no
/// Cancel button is listed, so the alert falls back to No): dismissing the offer
/// never skips the version.
fn update_offer_buttons(installed: bool) -> [(i32, &'static str); 3] {
    [
        (
            IDYES,
            if installed {
                crate::i18n::ui("Kur", "Install")
            } else {
                crate::i18n::ui("Sayfayı aç", "Open page")
            },
        ),
        (
            UPDATE_SKIP,
            crate::i18n::ui("Bu sürümü atla", "Skip this version"),
        ),
        (IDNO, crate::i18n::ui("Daha sonra", "Later")),
    ]
}

/// First-run wizard auto-popup opt-out for automated desktop runs.
/// `SSDOWNLOAD_SKIP_WIZARD=1` suppresses only the automatic opening: pressing
/// Başla still records completion, and Settings can reopen the wizard any time.
fn wizard_auto_open_suppressed() -> bool {
    std::env::var_os("SSDOWNLOAD_SKIP_WIZARD").is_some_and(|value| value == "1")
}

/// Whether a start opens the first-run wizard before its main window: a
/// profile that has not finished it, outside developer mode, on a start that
/// shows the window. A start in the tray opens it when the window first shows.
fn wizard_opens_first(settings: &Settings, start_hidden: bool, suppressed: bool) -> bool {
    settings.onboarding_version < ONBOARDING_VERSION
        && !settings.debug_mode
        && !start_hidden
        && !suppressed
}

/// The settings the wizard's Start saves over `stored`: the surface depth, the
/// usage purposes (all of them for the simple depth), the theme and the
/// finished onboarding.
fn wizard_settings(stored: &Settings, simple: bool, modes: UsageModes, modern: bool) -> Settings {
    let mut settings = stored.clone();
    settings.usage_modes = if simple {
        UsageModes {
            video: true,
            file: true,
            audio: true,
        }
    } else {
        modes
    };
    settings.ui_mode = if simple {
        UiMode::Simple
    } else {
        UiMode::Advanced
    }
    .as_str()
    .into();
    settings.theme = if modern { "modern" } else { "classic" }.into();
    settings.onboarding_version = ONBOARDING_VERSION;
    settings
}

/// Plain informational update message (already up to date, feed errors).
pub fn report_update_text(text: &str) {
    unsafe {
        message(
            std::ptr::null_mut(),
            text,
            crate::i18n::ui("SSDownload güncellemesi", "SSDownload update"),
            MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND | MB_TOPMOST,
        );
    }
}

/// Plain update error message.
pub fn report_update_error(text: &str) {
    unsafe {
        message(
            std::ptr::null_mut(),
            text,
            crate::i18n::ui("SSDownload güncelleme hatası", "SSDownload update error"),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST,
        );
    }
}

/// Yes/No confirmation for a step that needs a UAC prompt.
fn confirm_elevated(body: &str, title: &str) -> bool {
    let answer = unsafe {
        message(
            std::ptr::null_mut(),
            body,
            title,
            MB_YESNO | MB_ICONQUESTION | MB_SETFOREGROUND | MB_TOPMOST,
        )
    };
    answer == IDYES
}

/// Removes the force-install policies that versions up to 1.6.1 wrote: while
/// such an entry exists Chrome blocks the extension ID, the Web Store copy
/// included. When the policy hive needs administrator rights the user is asked
/// once (`extension_offer_seen`).
pub fn clean_legacy_extension_policies(app: crate::app::App) {
    let spawned = std::thread::Builder::new()
        .name("extension-legacy-cleanup".into())
        .spawn(move || {
            if !crate::extension::legacy_policies_present() {
                return;
            }
            let outcome = crate::extension::remove_legacy_policies();
            crate::logging::record(
                crate::logging::Event::info("gui.extension_legacy_cleanup")
                    .detail(outcome.log_text()),
            );
            if outcome != crate::extension::LegacyCleanup::NeedsElevation {
                return;
            }
            let mut next = app.snapshot().settings;
            if next.extension_offer_seen {
                return;
            }
            next.extension_offer_seen = true;
            if let Err(error) = app.update_settings_quiet(next) {
                crate::logging::record(
                    crate::logging::Event::warn("gui.extension_offer_save")
                        .detail(format!("{error:#}")),
                );
            }
            // Give the startup update check room to speak first.
            std::thread::sleep(std::time::Duration::from_millis(2500));
            if confirm_elevated(
                crate::i18n::ui(
                    "Eski bir SSDownload sürümünün yazdığı Chrome/Edge politika kaydı, tarayıcı eklentisini engelliyor.\n\nKayıt yönetici onayıyla kaldırılsın mı?",
                    "A Chrome/Edge policy entry written by an older SSDownload version blocks the browser extension.\n\nRemove it with administrator approval?",
                ),
                crate::i18n::ui(
                    "SSDownload tarayıcı eklentisi",
                    "SSDownload browser extension",
                ),
            ) {
                if let Err(error) = crate::extension::run_elevated("--remove-extension-policies") {
                    report_update_error(&format!("{error:#}"));
                }
            }
        });
    if let Err(error) = spawned {
        crate::logging::record(
            crate::logging::Event::warn("gui.extension_legacy_cleanup_spawn")
                .detail(format!("{error}")),
        );
    }
}

/// Surfaces the updater result as a tray toast (success) or error dialog.
pub fn report_update_outcome(outcome: &crate::update::UpdateOutcome) {
    unsafe {
        let title = if outcome.success {
            crate::i18n::ui("SSDownload güncellemesi", "SSDownload update")
        } else {
            crate::i18n::ui("SSDownload güncelleme hatası", "SSDownload update error")
        };
        let flags = if outcome.success {
            MB_OK | MB_ICONINFORMATION
        } else {
            MB_OK | MB_ICONERROR
        };
        message(
            std::ptr::null_mut(),
            &outcome.dialog_text(),
            title,
            flags | MB_SETFOREGROUND | MB_TOPMOST,
        );
    }
}
fn loword(v: usize) -> u16 {
    (v & 0xffff) as u16
}
fn hiword(v: usize) -> u16 {
    ((v >> 16) & 0xffff) as u16
}
fn scale(v: i32, dpi: u32) -> i32 {
    ((v as i64 * dpi as i64 + 48) / 96) as i32
}
fn mode_allows_new_job(modes: UsageModes, kind: DownloadKind) -> bool {
    modes.allows(kind)
}
fn mode_error(kind: DownloadKind) -> &'static str {
    match kind {
        DownloadKind::Auto => crate::i18n::ui(
            "Seçili kullanım amaçları otomatik indirmeye izin vermiyor.",
            "The selected usage modes do not allow automatic downloads.",
        ),
        DownloadKind::File => crate::i18n::ui(
            "Dosya indirmeleri Ayarlar'da kapalı.",
            "File downloads are disabled in Settings.",
        ),
        DownloadKind::Video => crate::i18n::ui(
            "Video indirmeleri Ayarlar'da kapalı.",
            "Video downloads are disabled in Settings.",
        ),
        DownloadKind::Audio => crate::i18n::ui(
            "Ses indirmeleri Ayarlar'da kapalı.",
            "Audio downloads are disabled in Settings.",
        ),
    }
}
unsafe fn keep_window_on_screen(hwnd: HWND) {
    // A maximized frame extends past the work area by its border on purpose;
    // clamping it would shrink the window while it still claims to be maximized.
    if IsZoomed(hwnd) != 0 {
        return;
    }
    let mut rect: RECT = zeroed();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return;
    }
    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    if monitor.is_null() {
        return;
    }
    let mut info: MONITORINFO = zeroed();
    info.cbSize = size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        return;
    }
    let work = info.rcWork;
    let work_width = (work.right - work.left).max(1);
    let work_height = (work.bottom - work.top).max(1);
    let width = (rect.right - rect.left).clamp(1, work_width);
    let height = (rect.bottom - rect.top).clamp(1, work_height);
    let visible = 64;
    let left = rect.left.clamp(
        work.left - width + visible.min(width),
        work.right - visible.min(width),
    );
    let top = rect.top.clamp(
        work.top - height + visible.min(height),
        work.bottom - visible.min(height),
    );
    if left != rect.left
        || top != rect.top
        || width != rect.right - rect.left
        || height != rect.bottom - rect.top
    {
        SetWindowPos(
            hwnd,
            null_mut(),
            left,
            top,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}
fn hwnd_id(id: i32) -> HMENU {
    id as usize as HMENU
}
struct OleGuard(bool);
impl Drop for OleGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                OleUninitialize();
            }
        }
    }
}

unsafe fn set_text(hwnd: HWND, value: &str) {
    if text(hwnd) != value {
        SetWindowTextW(hwnd, wide(value).as_ptr());
    }
}
unsafe fn text(hwnd: HWND) -> String {
    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let got = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    String::from_utf16_lossy(&buf[..got.max(0) as usize])
}
/// Width of a control's current text in the control's own font.
unsafe fn text_width(hwnd: HWND) -> i32 {
    let value: Vec<u16> = text(hwnd).encode_utf16().collect();
    if value.is_empty() {
        return 0;
    }
    let dc = GetDC(hwnd);
    if dc.is_null() {
        return 0;
    }
    let font = SendMessageW(hwnd, WM_GETFONT, 0, 0);
    let previous = if font == 0 {
        null_mut()
    } else {
        SelectObject(dc, font as HGDIOBJ)
    };
    let mut size: SIZE = zeroed();
    GetTextExtentPoint32W(dc, value.as_ptr(), value.len() as i32, &mut size);
    if !previous.is_null() {
        SelectObject(dc, previous);
    }
    ReleaseDC(hwnd, dc);
    size.cx
}
unsafe fn check(hwnd: HWND) -> bool {
    SendMessageW(hwnd, BM_GETCHECK, 0, 0) as u32 == BST_CHECKED
}
unsafe fn set_check(hwnd: HWND, value: bool) {
    SendMessageW(
        hwnd,
        BM_SETCHECK,
        if value { BST_CHECKED } else { BST_UNCHECKED } as usize,
        0,
    );
}
unsafe fn combo_index(hwnd: HWND) -> i32 {
    SendMessageW(hwnd, CB_GETCURSEL, 0, 0) as i32
}
unsafe fn combo_select(hwnd: HWND, index: i32) {
    SendMessageW(hwnd, CB_SETCURSEL, index as usize, 0);
}
unsafe fn combo_add(hwnd: HWND, value: &str) {
    let w = wide(value);
    SendMessageW(hwnd, CB_ADDSTRING, 0, w.as_ptr() as isize);
}
/// A multi-line edit asks the dialog manager for every key, Tab included, so a
/// Tab typed in it never moves the focus on and keyboard focus cannot leave a
/// read-only box at all. Tab goes back to the dialog manager; Enter, the arrows
/// and the other keys stay with the box.
unsafe extern "system" fn multiline_edit_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let code = frame_proc(hwnd, msg, wparam, lparam);
    if msg == WM_GETDLGCODE
        && wparam == VK_TAB as usize
        && lparam != 0
        && (*(lparam as *const MSG)).message == WM_KEYDOWN
    {
        return code & !(DLGC_WANTALLKEYS as LRESULT);
    }
    code
}
unsafe fn control(parent: HWND, class: &str, label: &str, style: u32, ex: u32, id: i32) -> HWND {
    let hwnd = CreateWindowExW(
        ex,
        wide(class).as_ptr(),
        wide(label).as_ptr(),
        style,
        0,
        0,
        10,
        10,
        parent,
        hwnd_id(id),
        GetModuleHandleW(null()),
        null(),
    );
    if class.eq_ignore_ascii_case("EDIT") && style & ES_MULTILINE as u32 != 0 {
        subclass(hwnd, multiline_edit_proc);
    }
    hwnd
}
unsafe fn apply_font(hwnd: HWND, font: HFONT) {
    SendMessageW(hwnd, WM_SETFONT, font as usize, 1);
}
unsafe fn make_font(dpi: u32, points: i32, weight: i32) -> HFONT {
    let height = -((points * dpi as i32) / 72);
    // Segoe UI carries no Han glyphs, so Simplified Chinese control text takes the YaHei
    // faces `control_faces` lists. Every other language, Indonesian and Romanian included,
    // asks that helper for Segoe UI; a machine without any of the listed faces falls back to
    // the CreateFontW path below.
    if let Some(font) = face_font(
        height,
        weight,
        CLEARTYPE_QUALITY,
        control_faces(crate::i18n::language()),
    ) {
        return font;
    }
    CreateFontW(
        height,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        (DEFAULT_PITCH | FF_DONTCARE) as u32,
        wide("Segoe UI").as_ptr(),
    )
}
unsafe fn dispatch(ui: &MainUi, action: Action) {
    if let Err(error) = ui.app.dispatch(action) {
        message(
            ui.hwnd,
            &operation_failed_text(&error, &ui.app.paths().base_dir, &ui.snapshot.settings),
            "SSDownload",
            MB_OK | MB_ICONERROR,
        );
    }
}

/// The text of the message box for an action that failed: the error carries what the failed
/// action reported, which can name a program behind a component.
fn operation_failed_text(error: &anyhow::Error, profile: &Path, settings: &Settings) -> String {
    without_component_names(
        &format!(
            "{}:\n{error:#}",
            crate::i18n::ui(
                "İşlem tamamlanamadı",
                "The operation could not be completed",
            )
        ),
        &profile_text(profile, settings),
    )
}

/// The state of a job, and its phase when that says more than the state. A phase that
/// only repeats the state ("Downloading" or the plain "Downloading media") is left out;
/// one that goes on from the plain phase ("Downloading media; the server is limiting
/// requests") already names the state, so it stands alone.
fn state_label(job: &Job) -> String {
    let label = job.state.label();
    let phase = job.phase.trim();
    if !job.state.is_active() || phase.is_empty() || phase == label {
        return label.to_string();
    }
    match job.state.plain_phase() {
        Some(plain) if phase == plain => label.to_string(),
        Some(plain) if phase.starts_with(plain) => phase.to_string(),
        _ => format!("{label} - {phase}"),
    }
}
fn format_bytes(value: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut n = value as f64;
    let mut i = 0;
    while n >= 1024.0 && i + 1 < UNITS.len() {
        n /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} {}", value, UNITS[i])
    } else {
        format!("{} {}", crate::i18n::decimal(n), UNITS[i])
    }
}
fn format_progress(job: &Job) -> String {
    match job.total {
        Some(total) if total > 0 => format!(
            "{:.1}% ({}/{})",
            job.downloaded as f64 * 100.0 / total as f64,
            format_bytes(job.downloaded),
            format_bytes(total)
        ),
        _ => format_bytes(job.downloaded),
    }
}
fn format_speed(speed: u64) -> String {
    if speed == 0 {
        "-".into()
    } else {
        format!("{}{}", format_bytes(speed), crate::i18n::ui("/sn", "/s"))
    }
}
fn format_eta(eta: Option<u64>) -> String {
    match eta {
        Some(s) => format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60),
        None => "-".into(),
    }
}
/// A job address as the duplicate check compares it: parsed and re-serialized, so
/// spelling differences the URL parser normalizes do not hide a duplicate.
fn normalized_job_url(value: &str) -> String {
    url::Url::parse(value.trim())
        .map(|url| url.to_string())
        .unwrap_or_else(|_| value.trim().to_string())
}
fn extract_urls(value: &str) -> Vec<String> {
    let mut result = Vec::new();
    for raw in value.split(|c: char| {
        c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '(' | ')' | '[' | ']')
    }) {
        let candidate = raw.trim_matches(|c: char| matches!(c, ',' | ';' | '.'));
        // An Internet Shortcut (.url) keeps its address on a `URL=...` line.
        let candidate = match candidate.find("=http") {
            Some(at) if !candidate.starts_with("http") => &candidate[at + 1..],
            _ => candidate,
        };
        if (candidate.starts_with("http://") || candidate.starts_with("https://"))
            && url::Url::parse(candidate).is_ok()
            && !result.iter().any(|u| u == candidate)
        {
            result.push(candidate.to_string());
        }
    }
    result
}

/// `ex_style` plus the mirroring of this session's windows. The process default layout
/// mirrors only windows without an owner, so dialogs and alerts copy it from here.
unsafe fn owned_layout(ex_style: u32) -> u32 {
    let mut layout = 0;
    GetProcessDefaultLayout(&mut layout);
    if layout & LAYOUT_RTL != 0 {
        ex_style | WS_EX_LAYOUTRTL
    } else {
        ex_style
    }
}

/// Opens the first-run wizard when this start asks for it (see
/// `wizard_opens_first`) and sets the theme the main window is built in, read
/// after the wizard so that the theme it picks applies at once. A change made
/// once the main window exists applies after a restart. `None` when a quit
/// request ended the wizard: the app then exits without a main window.
unsafe fn before_main_window(
    app: &App,
    start_hidden: bool,
    suppressed: bool,
) -> Option<AppSnapshot> {
    let mut snapshot = app.snapshot();
    if wizard_opens_first(&snapshot.settings, start_hidden, suppressed) {
        set_modern(snapshot.settings.modern_theme());
        show_usage_wizard(null_mut(), app.clone(), snapshot.settings.clone());
        snapshot = app.snapshot();
        if snapshot.quit_requested {
            return None;
        }
    }
    set_modern(snapshot.settings.modern_theme());
    Some(snapshot)
}

pub fn run(app: App, start_hidden: bool) -> Result<()> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // A right-to-left language mirrors every window the process creates from here on.
        // Windows that already exist keep their direction, so switching to or from such a
        // language changes the layout on the next start.
        if crate::i18n::right_to_left() {
            SetProcessDefaultLayout(LAYOUT_RTL);
        }
        let ole = OleGuard(OleInitialize(null()) >= 0);
        let common = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES
                | ICC_BAR_CLASSES
                | ICC_PROGRESS_CLASS
                | ICC_LINK_CLASS
                | ICC_STANDARD_CLASSES
                | ICC_TAB_CLASSES,
        };
        if InitCommonControlsEx(&common) == 0 {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Windows ortak denetimleri başlatılamadı",
                    "Windows common controls could not be initialized",
                )
            );
        }
        register_classes()?;
        let management_capable = app
            .dispatch_result(Action::Capabilities)
            .ok()
            .and_then(|result| result.capabilities)
            .is_some_and(|value| value.protocol >= 2 && value.capability_version >= 1);
        // uxtheme only honours the shell colour scheme when the process asked
        // for it before the first window exists, so the menu bar and the
        // themed controls match the stored setting from the very first frame.
        dark_app_mode(settings_dark(&app.snapshot().settings));
        let Some(snapshot) = before_main_window(&app, start_hidden, wizard_auto_open_suppressed())
        else {
            return Ok(());
        };
        let state = Box::new(MainUi {
            app,
            hwnd: null_mut(),
            font: null_mut(),
            details_font: null_mut(),
            caption_font: null_mut(),
            menu_font: null_mut(),
            icon_font: null_mut(),
            icon: null_mut(),
            list: null_mut(),
            details: null_mut(),
            search: null_mut(),
            search_frame: std::cell::Cell::new(RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            }),
            page_card: std::cell::Cell::new(RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            }),
            split_hot: false,
            filter: null_mut(),
            status: null_mut(),
            toolbar: Vec::new(),
            tabs: null_mut(),
            tooltip: null_mut(),
            labels_hidden: std::cell::Cell::new(false),
            shown: std::cell::Cell::new(false),
            first_show: std::cell::Cell::new(None),
            visible_ids: Vec::new(),
            row_cache: HashMap::new(),
            job_log: std::cell::RefCell::new(None),
            taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            snapshot: snapshot.clone(),
            filter_value: Filter::All,
            last_show_seq: snapshot.show_window_seq,
            // The handoff sequence is process-wide monotonic, so the first tick
            // opens whatever handoff is live instead of skipping one that
            // arrived before this window existed.
            last_launch_seq: 0,
            seen_messages: snapshot.messages.last().map_or(0, |m| m.id),
            known_completed: snapshot
                .jobs
                .iter()
                .filter(|j| j.state == JobState::Completed)
                .map(|j| j.id.clone())
                .collect(),
            clipboard_sequence_text: String::new(),
            wizard_pending: snapshot.settings.onboarding_version < ONBOARDING_VERSION
                && !snapshot.settings.debug_mode,
            ui_mode: UiMode::parse(&snapshot.settings.ui_mode),
            debug_mode: snapshot.settings.debug_mode,
            dependency_notice: ProgressNotice::default(),
            update_notice: ProgressNotice::default(),
            menu_hot: -1,
            menu_open: false,
            update_version: crate::update::available_version(),
            menu_hint: false,
            management_capable,
            exiting: false,
            tray_added: false,
            tray_retry: None,
            drop_target: null_mut(),
            dpi: 96,
            taskbar: None,
            title_text: String::new(),
            tray_key: String::new(),
            tray_icon: null_mut(),
            quiet_until: None,
            last_completed: None,
            balloon_is_completion: std::cell::Cell::new(false),
            hotkey_registered: false,
            hotkey_failed: false,
            dragging: None,
            filter_counts: Vec::new(),
            // Classic shows every column in the queue order.
            columns: if modern() {
                visible_columns(&snapshot.settings.hidden_columns)
            } else {
                visible_columns(&[])
            },
            column_widths: [0; 6],
            sort: snapshot
                .settings
                .list_sort
                .as_ref()
                .filter(|_| modern())
                .and_then(|(key, ascending)| {
                    COLUMN_KEYS
                        .iter()
                        .position(|candidate| candidate == key)
                        .map(|column| (column, *ascending))
                }),
            page_height: snapshot
                .settings
                .details_height
                .unwrap_or(DEFAULT_PAGE_HEIGHT),
            splitting: None,
        });
        let raw = Box::into_raw(state);
        let hwnd = CreateWindowExW(
            0,
            wide(CLASS_MAIN).as_ptr(),
            wide(crate::i18n::ui(APP_TITLE, "SSDownload - Download Manager")).as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            scale(1180, GetDpiForSystem().max(96)),
            scale(760, GetDpiForSystem().max(96)),
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            raw.cast(),
        );
        if hwnd.is_null() {
            drop(Box::from_raw(raw));
            bail!(
                "{} (Win32 {})",
                crate::i18n::ui(
                    "Ana pencere oluşturulamadı",
                    "The main window could not be created",
                ),
                GetLastError()
            );
        }
        (*raw)
            .first_show
            .set(saved_placement(&(*raw).snapshot.settings));
        if !start_hidden {
            show_window(hwnd, &(*raw).first_show);
            SetForegroundWindow(hwnd);
        } else {
            ShowWindow(hwnd, SW_HIDE);
        }
        if !start_hidden
            && !(*raw).wizard_pending
            && !(*raw).snapshot.settings.tour_seen
            && !(*raw).snapshot.settings.debug_mode
        {
            PostMessageW(hwnd, WM_SHOW_TOUR, 0, 0);
        }
        UpdateWindow(hwnd);
        // Non-blocking scheduled update check (daily-gated, background thread).
        crate::update::startup_check((*raw).app.clone());
        // Policies older versions wrote block the extension; a developer run
        // is never interrupted by the prompt this may need.
        if !(*raw).app.snapshot().settings.debug_mode {
            crate::gui::clean_legacy_extension_policies((*raw).app.clone());
        }
        // Missing media dependencies are fetched by the application itself: the
        // user never has to open a menu for them. The short delay lets the
        // window paint first, and the thread owns nothing of the UI - the
        // install reports itself through the snapshot.
        if !(*raw).app.snapshot().settings.debug_mode {
            let app = (*raw).app.clone();
            let spawned = std::thread::Builder::new()
                .name("tools-autostart".into())
                .spawn(move || {
                    std::thread::sleep(Duration::from_millis(800));
                    let snapshot = app.snapshot();
                    if snapshot.settings.debug_mode || snapshot.installing_tools {
                        return;
                    }
                    let installed = snapshot.tools.iter().all(|tool| tool.installed);
                    // An installed toolchain older than a week is refreshed in the
                    // background, so site support keeps up with the extractor. The
                    // engine refuses the swap while media jobs run; the next start
                    // tries again.
                    let stale = installed
                        && crate::tools::toolchain_age_days(app.paths())
                            .is_some_and(|days| days >= TOOLCHAIN_REFRESH_DAYS);
                    if installed && !stale {
                        return;
                    }
                    let _ = app.dispatch(Action::InstallTools {
                        request_id: None,
                        force_update: stale,
                        automatic: true,
                    });
                });
            if let Err(error) = spawned {
                crate::logging::record(
                    crate::logging::Event::warn("gui.tools_autostart_spawn").detail(format!(
                        "The tools auto-install thread could not be started: {error}"
                    )),
                );
            }
        }
        let accelerators = [
            ACCEL {
                fVirt: FVIRTKEY | FCONTROL,
                key: b'N' as u16,
                cmd: ID_ADD as u16,
            },
            ACCEL {
                fVirt: FVIRTKEY | FCONTROL | FSHIFT,
                key: b'N' as u16,
                cmd: ID_ANALYZE as u16,
            },
            ACCEL {
                fVirt: FVIRTKEY | FCONTROL,
                key: b'V' as u16,
                cmd: 1403,
            },
            ACCEL {
                fVirt: FVIRTKEY | FCONTROL,
                key: b'F' as u16,
                cmd: 1404,
            },
            ACCEL {
                fVirt: FVIRTKEY | FCONTROL,
                key: b'A' as u16,
                cmd: ID_SELECT_ALL as u16,
            },
            ACCEL {
                fVirt: FVIRTKEY,
                key: VK_F5,
                cmd: 1405,
            },
            ACCEL {
                fVirt: FVIRTKEY | FALT,
                key: VK_HOME,
                cmd: ID_MOVE_TOP as u16,
            },
            ACCEL {
                fVirt: FVIRTKEY | FALT,
                key: VK_END,
                cmd: ID_MOVE_BOTTOM as u16,
            },
        ];
        let accel = CreateAcceleratorTableW(accelerators.as_ptr(), accelerators.len() as i32);
        let mut msg: MSG = zeroed();
        loop {
            let got = GetMessageW(&mut msg, null_mut(), 0, 0);
            if got == 0 {
                break;
            }
            if got == -1 {
                if !accel.is_null() {
                    DestroyAcceleratorTable(accel);
                }
                let error = GetLastError();
                // The window is still alive on this path: its teardown runs
                // from the destroy and the box may only be dropped once no
                // frame can touch it.
                if IsWindow(hwnd) != 0 {
                    DestroyWindow(hwnd);
                }
                drop(Box::from_raw(raw));
                drop(ole);
                bail!(
                    "{} (Win32 {error})",
                    crate::i18n::ui(
                        "Windows ileti döngüsü başarısız oldu",
                        "The Windows message loop failed",
                    )
                );
            }
            // TranslateAccelerator ignores which window a key was typed into, so a
            // modeless dialog's Ctrl+A / Ctrl+V would run the main window's list
            // commands instead of editing its own fields.
            let main_message = msg.hwnd.is_null() || GetAncestor(msg.hwnd, GA_ROOT) == hwnd;
            if main_message && msg.message == WM_SYSCHAR && pause_access_key(hwnd, msg.wParam) {
                continue;
            }
            if !(main_message && !accel.is_null() && TranslateAcceleratorW(hwnd, accel, &msg) != 0)
                && !dialog_message(hwnd, &msg)
            {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if !accel.is_null() {
            DestroyAcceleratorTable(accel);
        }
        // The main window's box is owned here, not by the window: a quit
        // posted from inside a modal dialog ends the pump while the frame is
        // still alive, and the teardown that destroys it runs from the frame.
        // The destroy comes first, so no handler and no nested frame can see a
        // freed box, and this is the only place that drops it.
        if IsWindow(hwnd) != 0 {
            DestroyWindow(hwnd);
        }
        drop(Box::from_raw(raw));
        drop(ole);
        Ok(())
    }
}

unsafe fn register_classes() -> Result<()> {
    let instance = GetModuleHandleW(null());
    let icon = {
        let own = LoadIconW(instance, 101usize as *const u16);
        if own.is_null() {
            LoadIconW(null_mut(), IDI_APPLICATION)
        } else {
            own
        }
    };
    let main_class_name = wide(CLASS_MAIN);
    let main_class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
        lpfnWndProc: Some(main_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: icon,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: (COLOR_WINDOW + 1) as HBRUSH,
        lpszMenuName: null(),
        lpszClassName: main_class_name.as_ptr(),
        hIconSm: icon,
    };
    if RegisterClassExW(&main_class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        bail!(
            "{} (Win32 {})",
            crate::i18n::ui(
                "Ana pencere sınıfı kaydedilemedi",
                "The main window class could not be registered",
            ),
            GetLastError()
        );
    }
    let dialog_class_name = wide(CLASS_DIALOG);
    let dialog_class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(dialog_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: icon,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: (COLOR_WINDOW + 1) as HBRUSH,
        lpszMenuName: null(),
        lpszClassName: dialog_class_name.as_ptr(),
        hIconSm: icon,
    };
    if RegisterClassExW(&dialog_class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        bail!(
            "{} (Win32 {})",
            crate::i18n::ui(
                "İletişim penceresi sınıfı kaydedilemedi",
                "The dialog window class could not be registered",
            ),
            GetLastError()
        );
    }
    let alert_class_name = wide(CLASS_ALERT);
    let alert_class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(alert_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: icon,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: (COLOR_WINDOW + 1) as HBRUSH,
        lpszMenuName: null(),
        lpszClassName: alert_class_name.as_ptr(),
        hIconSm: icon,
    };
    if RegisterClassExW(&alert_class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        bail!(
            "{} (Win32 {})",
            crate::i18n::ui(
                "Uyarı penceresi sınıfı kaydedilemedi",
                "The alert window class could not be registered",
            ),
            GetLastError()
        );
    }
    if !register_card_class(instance, icon) {
        bail!(
            "{} (Win32 {})",
            crate::i18n::ui(
                "Kart penceresi sınıfı kaydedilemedi",
                "The card window class could not be registered",
            ),
            GetLastError()
        );
    }
    Ok(())
}

unsafe extern "system" fn main_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = &*(lparam as *const CREATESTRUCTW);
        let raw = create.lpCreateParams as *mut MainUi;
        (*raw).hwnd = hwnd;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize);
    }
    let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut MainUi;
    if raw.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let ui = &mut *raw;
    // Modern paints the main window's own layers in both schemes; the shared
    // dark painter below covers Classic and the dialogs' surfaces.
    match msg {
        _ if !modern() => {}
        WM_ERASEBKGND => {
            paint_main_surfaces(ui, wparam as HDC);
            return 1;
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
            if let Some(brush) = main_control_colour(ui, wparam as HDC, lparam as HWND) {
                return brush;
            }
        }
        _ => {}
    }
    if let Some(value) = paint_theme(hwnd, msg, wparam, lparam) {
        return value;
    }
    if msg == ui.taskbar_created && msg != 0 {
        ui.taskbar = None;
        ui.tray_added = false;
        add_tray(ui);
        // The new icon starts plain; the next tick rewrites its tooltip and progress.
        ui.tray_key.clear();
        return 0;
    }
    match msg {
        WM_NCPAINT => {
            // The default paints the frame and the system's menu bar strip; the
            // strip is repainted here so the whole bar sits on the base layer.
            let value = DefWindowProcW(hwnd, msg, wparam, lparam);
            if menu_strip_painted(hwnd) {
                paint_menu_strip(ui);
            }
            value
        }
        WM_NCACTIVATE => {
            // Activation and deactivation repaint the frame in the light theme,
            // menu bar included, and they do it outside WM_NCPAINT. The strip is
            // painted again on top so a focus change cannot leave the bar light.
            let value = DefWindowProcW(hwnd, msg, wparam, lparam);
            if menu_strip_painted(hwnd) {
                paint_menu_strip(ui);
                PostMessageW(hwnd, WM_PAINT_MENU, 0, 0);
            }
            value
        }
        WM_MENUSELECT => {
            // The bar itself reports its item index here; a popup's own items
            // report their own menu. Repainting is deferred one message so the
            // menu code's own highlight lands first and is painted over.
            let menu = lparam as HMENU;
            let closing = wparam == usize::MAX;
            if !closing && !menu.is_null() && menu == GetMenu(ui.hwnd) {
                ui.menu_hot = loword(wparam) as i32;
            } else if closing || !ui.menu_open {
                // Once the bar item opened its popup, the highlight stays on
                // that item until the popup stops tracking, exactly like the
                // shell keeps it.
                ui.menu_hot = -1;
            }
            if menu_strip_painted(hwnd) {
                PostMessageW(hwnd, WM_PAINT_MENU, 0, 0);
            }
            0
        }
        WM_SYSKEYDOWN | WM_SYSKEYUP if wparam & 0xffff == VK_MENU as usize => {
            // Windows reserves the underline for keyboard mode: it appears
            // when Alt goes down and is gone once Alt is released.
            let hint = msg == WM_SYSKEYDOWN;
            if ui.menu_hint != hint {
                ui.menu_hint = hint;
                DrawMenuBar(hwnd);
                // The menu code paints the activated bar itself, and it paints
                // after this message. The strip is repainted one message later,
                // from inside the menu loop, so the dark surface wins.
                PostMessageW(hwnd, WM_PAINT_MENU, 0, 0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_INITMENUPOPUP if modern() => {
            update_view_menu(ui);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_FIT_COLUMNS => {
            fit_last_column(ui);
            0
        }
        WM_ENTERMENULOOP => {
            ui.menu_open = true;
            PostMessageW(hwnd, WM_PAINT_MENU, 0, 0);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_KILLFOCUS if ui.menu_hint => {
            ui.menu_hint = false;
            DrawMenuBar(hwnd);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_EXITMENULOOP => {
            ui.menu_open = false;
            ui.menu_hot = -1;
            if menu_strip_painted(hwnd) {
                PostMessageW(hwnd, WM_PAINT_MENU, 0, 0);
            }
            0
        }
        WM_UAHDRAWMENU if menu_strip_painted(hwnd) => {
            // The theme asks for the bar's own drawing and hands over the
            // context it presents. That context is the only one the shell
            // blits, so the strip is drawn into it rather than into a window
            // context of our own, whose paint the shell's would cover.
            let ask = &*(lparam as *const UahMenu);
            paint_menu_strip_into(ui, ask.dc);
            1
        }
        WM_UAHDRAWMENUITEM if menu_strip_painted(hwnd) => {
            // The same request for one item, with a DRAWITEMSTRUCT at the head
            // of the request; its hDC is the context to draw in.
            let ask = &*(lparam as *const DRAWITEMSTRUCT);
            paint_menu_strip_into(ui, ask.hDC);
            1
        }
        WM_NCMOUSEMOVE => {
            // The shell highlights the bar's hot item in the light theme even
            // while the window is dark; it paints that box while this message
            // is handled, so the strip keeps the hot item itself and lands on
            // top of it in the same message instead of flashing light.
            let value = DefWindowProcW(hwnd, msg, wparam, lparam);
            if menu_strip_painted(hwnd) {
                track_nc_leave(hwnd);
                let over_bar = loword(wparam) as u32 == HTMENU;
                let menu = GetMenu(hwnd);
                let hot = if over_bar && !menu.is_null() {
                    menu_item_at(
                        hwnd,
                        menu,
                        POINT {
                            x: loword(lparam as usize) as i16 as i32,
                            y: hiword(lparam as usize) as i16 as i32,
                        },
                    )
                } else {
                    -1
                };
                // Over an item the shell has just painted its own light box, so
                // the strip lands on top of it even when the item did not
                // change. In Modern the empty part of the bar gets no box, so
                // there, as everywhere else, only a changed highlight needs a
                // repaint; Classic repaints anywhere over the bar.
                let repaint = if modern() {
                    over_bar && hot >= 0
                } else {
                    over_bar
                };
                if repaint || hot != ui.menu_hot {
                    ui.menu_hot = hot;
                    paint_menu_strip(ui);
                }
            }
            value
        }
        WM_NCMOUSELEAVE => {
            // The shell repaints the item it highlighted with the light bar's
            // own colours once the cursor is gone, so the strip is repainted
            // one message later, after that paint has landed. While a popup
            // tracks, the cursor only left for the popup and the item keeps the
            // highlight the open menu gives it.
            let value = DefWindowProcW(hwnd, msg, wparam, lparam);
            if menu_strip_painted(hwnd) {
                if !ui.menu_open {
                    ui.menu_hot = -1;
                }
                PostMessageW(hwnd, WM_PAINT_MENU, 0, 0);
            }
            value
        }
        WM_PAINT_MENU => {
            if menu_strip_painted(hwnd) {
                RedrawWindow(
                    hwnd,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    RDW_FRAME | RDW_INVALIDATE | RDW_UPDATENOW,
                );
            }
            0
        }
        WM_CREATE => {
            create_main_controls(ui);
            0
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lparam as *mut MINMAXINFO);
            // This arrives before WM_CREATE, so the DPI has to come from the
            // window, not from state that is filled in later.
            let dpi = GetDpiForWindow(hwnd).max(96);
            // Modern's split lets the window be lower.
            let (x, y) = clamp_min_track(hwnd, dpi, 760, if modern() { 440 } else { 560 });
            info.ptMinTrackSize.x = x;
            info.ptMinTrackSize.y = y;
            0
        }
        WM_SIZE => {
            layout_main(ui);
            0
        }
        WM_DPICHANGED => {
            let suggested = &*(lparam as *const RECT);
            SetWindowPos(
                hwnd,
                null_mut(),
                suggested.left,
                suggested.top,
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            update_main_dpi(ui);
            0
        }
        WM_SETTINGCHANGE => {
            refresh_apps_use_light_theme();
            apply_dark_mode(hwnd, settings_dark(&ui.snapshot.settings));
            if modern() {
                refresh_main_surfaces(ui);
            }
            0
        }
        WM_DISPLAYCHANGE => {
            keep_window_on_screen(hwnd);
            update_main_dpi(ui);
            0
        }
        WM_TIMER if wparam == TIMER_REFRESH => {
            refresh(ui, false);
            if ui
                .snapshot
                .jobs
                .iter()
                .any(|job| job.state == JobState::Processing)
            {
                SetTimer(hwnd, TIMER_SWEEP, SWEEP_FRAME_MS, None);
            } else {
                KillTimer(hwnd, TIMER_SWEEP);
            }
            0
        }
        WM_TIMER if wparam == TIMER_SWEEP => {
            sweep_processing_rows(ui);
            0
        }
        WM_COMMAND => {
            main_command(ui, loword(wparam) as i32, hiword(wparam));
            0
        }
        WM_DRAWITEM if modern() => {
            let item = &*(lparam as *const DRAWITEMSTRUCT);
            if item.CtlType == ODT_BUTTON {
                draw_main_button(ui, item);
                return 1;
            }
            if item.CtlType == ODT_COMBOBOX && item.CtlID == ID_FILTER as u32 {
                draw_filter_item(ui, item);
                return 1;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MEASUREITEM if modern() => {
            // Arrives while the filter box is created, before the window's DPI
            // is recorded. The closed box's height is set by the layout.
            let item = &mut *(lparam as *mut MEASUREITEMSTRUCT);
            if item.CtlType == ODT_COMBOBOX && item.CtlID == ID_FILTER as u32 {
                item.itemHeight = scale(FILTER_ITEM, GetDpiForWindow(hwnd).max(96)) as u32;
                return 1;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SHOW_WIZARD => {
            if ui.wizard_pending && IsWindowVisible(hwnd) != 0 {
                let popup = GetLastActivePopup(hwnd);
                if popup.is_null() || popup == hwnd || IsWindowVisible(popup) == 0 {
                    show_usage_wizard(hwnd, ui.app.clone(), ui.snapshot.settings.clone());
                    let snapshot = ui.app.snapshot();
                    ui.wizard_pending = snapshot.settings.onboarding_version < ONBOARDING_VERSION;
                    ui.snapshot = snapshot;
                    if !ui.wizard_pending {
                        PostMessageW(hwnd, WM_SHOW_TOUR, 0, 0);
                    }
                }
            }
            0
        }
        WM_RAISE_WINDOW => {
            show_main(ui);
            0
        }
        WM_HOTKEY if wparam as i32 == HOTKEY_ADD => {
            if IsWindowEnabled(hwnd) == 0 {
                // A modal dialog already holds the window: bring it forward
                // instead of stacking a second one on top of it.
                show_main(ui);
            } else {
                let urls = clipboard_urls();
                SetForegroundWindow(hwnd);
                show_add_dialog(hwnd, ui.app.clone(), urls.join("\r\n"), false);
            }
            0
        }
        WM_SHOW_TOUR => {
            show_tour(ui, false);
            0
        }
        WM_SETCURSOR
            if modern() && wparam as HWND == hwnd && loword(lparam as usize) as u32 == HTCLIENT =>
        {
            let mut point: POINT = zeroed();
            GetCursorPos(&mut point);
            ScreenToClient(hwnd, &mut point);
            if PtInRect(&split_band(ui), point) != 0 {
                SetCursor(LoadCursorW(null_mut(), IDC_SIZENS));
                return 1;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN if modern() => {
            let point = POINT {
                x: loword(lparam as usize) as i16 as i32,
                y: hiword(lparam as usize) as i16 as i32,
            };
            let band = split_band(ui);
            if PtInRect(&band, point) != 0 {
                ui.splitting = Some(point.y - band.top);
                SetCapture(hwnd);
                SetCursor(LoadCursorW(null_mut(), IDC_SIZENS));
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE if ui.splitting.is_some() => {
            let y = hiword(lparam as usize) as i16 as i32;
            let band_top = y - ui.splitting.unwrap_or(0);
            let geometry = split_geometry(ui);
            let page = geometry.page_bottom - (band_top + geometry.above_page);
            let page = page.clamp(geometry.min_page, geometry.max_page);
            ui.page_height = page * 96 / ui.dpi.max(96) as i32;
            // The cards and every control move with the split, and a fast drag
            // keeps input queued ahead of any paint. A control moved on screen
            // takes its old pixels along and counts them as painted, so moves
            // would pile up stale copies: the layout moves them without
            // drawing, and the whole window reaches the screen at its new
            // layout before the next move is read.
            layout_main(ui);
            present_client(hwnd);
            SetCursor(LoadCursorW(null_mut(), IDC_SIZENS));
            0
        }
        WM_LBUTTONUP if ui.splitting.is_some() => {
            ui.splitting = None;
            ReleaseCapture();
            save_list_view(ui);
            0
        }
        WM_MOUSEMOVE if ui.dragging.is_some() => {
            SetCursor(LoadCursorW(null_mut(), IDC_SIZENS));
            0
        }
        WM_MOUSEMOVE if modern() => {
            let point = POINT {
                x: loword(lparam as usize) as i16 as i32,
                y: hiword(lparam as usize) as i16 as i32,
            };
            let band = split_band(ui);
            let hot = PtInRect(&band, point) != 0;
            if hot != ui.split_hot {
                ui.split_hot = hot;
                if hot {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&mut track);
                }
                InvalidateRect(hwnd, &band, 1);
            }
            0
        }
        WM_MOUSELEAVE if ui.split_hot => {
            ui.split_hot = false;
            InvalidateRect(hwnd, &split_band(ui), 1);
            0
        }
        WM_LBUTTONUP if ui.dragging.is_some() => {
            let ids = ui.dragging.take().unwrap_or_default();
            ReleaseCapture();
            let mut point: POINT = zeroed();
            GetCursorPos(&mut point);
            ScreenToClient(ui.list, &mut point);
            let mut hit: LVHITTESTINFO = zeroed();
            hit.pt = point;
            let index = SendMessageW(ui.list, LVM_HITTEST, 0, &mut hit as *mut _ as LPARAM);
            if index >= 0 {
                if let Some(target) = ui.visible_ids.get(index as usize).cloned() {
                    if !ids.contains(&target) {
                        dispatch(ui, Action::MoveBefore { ids, target });
                    }
                }
            }
            0
        }
        WM_CAPTURECHANGED => {
            ui.dragging = None;
            if ui.splitting.take().is_some() {
                save_list_view(ui);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_EXIT_AFTER_DIALOGS => {
            // One dialog per round, each through its own WM_CLOSE, and the
            // window only goes once they are gone - or once the rounds run out
            // and the rest are forced. By then every opener frame has returned,
            // so nothing writes into the window after it is freed.
            let round = wparam;
            if round > EXIT_CLOSE_ROUNDS {
                DestroyWindow(ui.hwnd);
            } else if close_top_dialog(ui.hwnd) {
                if round == EXIT_CLOSE_ROUNDS {
                    force_owned_dialogs(ui.hwnd);
                }
                PostMessageW(ui.hwnd, WM_EXIT_AFTER_DIALOGS, round + 1, 0);
            } else {
                PostMessageW(ui.hwnd, WM_EXIT_AFTER_DIALOGS, EXIT_CLOSE_ROUNDS + 1, 0);
            }
            0
        }
        WM_NOTIFY => {
            let hdr = &*(lparam as *const NMHDR);
            if hdr.hwndFrom == ui.list && hdr.code == NM_CUSTOMDRAW {
                if modern() {
                    return modern_list_custom_draw(ui, lparam);
                }
                if scheme_dark(ui.hwnd) {
                    return list_custom_draw(ui, lparam);
                }
                return light_list_custom_draw(ui, lparam);
            }
            if hdr.hwndFrom == ui.tooltip && hdr.code == TTN_GETDISPINFOW {
                button_tooltip(lparam);
                return 0;
            }
            if hdr.hwndFrom == ui.tabs && hdr.code == TCN_SELCHANGE {
                update_details(ui);
                return 0;
            }
            if modern() && hdr.hwndFrom == ui.list && hdr.code == LVN_COLUMNCLICK {
                let view = (*(lparam as *const NMLISTVIEW)).iSubItem;
                if let Some(&column) = ui.columns.get(view as usize) {
                    set_sort(ui, next_sort(ui.sort, column));
                }
                return 0;
            }
            // The last column fills the list once the user has sized a column.
            if modern()
                && hdr.hwndFrom == list_header(ui)
                && (hdr.code == HDN_ENDTRACKW || hdr.code == HDN_DIVIDERDBLCLICKW)
            {
                PostMessageW(hwnd, WM_FIT_COLUMNS, 0, 0);
                return 0;
            }
            // A sorted view is not the queue order, so dropping rows there
            // could not say where in the queue they belong.
            if hdr.hwndFrom == ui.list && hdr.code == LVN_BEGINDRAG && ui.sort.is_none() {
                let ids = selected_ids(ui);
                if !ids.is_empty() {
                    ui.dragging = Some(ids);
                    SetCapture(hwnd);
                    SetCursor(LoadCursorW(null_mut(), IDC_SIZENS));
                }
                return 0;
            }
            if modern() && hdr.hwndFrom == ui.list && hdr.code == LVN_GETINFOTIPW {
                cell_tip(ui, &mut *(lparam as *mut NMLVGETINFOTIPW));
                return 0;
            }
            if hdr.hwndFrom == ui.list {
                if hdr.code == LVN_ITEMCHANGED
                    || hdr.code == NM_CLICK
                    || hdr.code == LVN_ITEMACTIVATE
                    || hdr.code == NM_DBLCLK
                {
                    update_details(ui);
                    if hdr.code == LVN_ITEMACTIVATE {
                        // Enter activates the item too; it always opens the file, and the
                        // setting only picks what a double-click does.
                        let by_enter = GetKeyState(VK_RETURN as i32) < 0;
                        if ui.snapshot.settings.double_click == "folder" && !by_enter {
                            open_selected_folder(ui);
                        } else {
                            open_selected_file(ui);
                        }
                    }
                } else if hdr.code == LVN_KEYDOWN {
                    let key = &*(lparam as *const NMLVKEYDOWN);
                    match key.wVKey {
                        VK_DELETE => remove_selected(ui),

                        0x20 => pause_resume_selected(ui),
                        _ => {}
                    }
                }
            }
            0
        }
        WM_CTLCOLORSTATIC => {
            // Without this the shell paints labels in the button face colour,
            // which shows up as a grey box on the window surface.
            SetTextColor(wparam as HDC, GetSysColor(COLOR_WINDOWTEXT));
            SetBkMode(wparam as HDC, TRANSPARENT as i32);
            GetSysColorBrush(COLOR_WINDOW) as LRESULT
        }
        WM_KEYDOWN => {
            if wparam as u16 == VK_DELETE {
                remove_selected(ui);
                return 0;
            }
            if wparam as u16 == VK_F5 {
                refresh(ui, true);
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DROPFILES => {
            handle_drop(ui, wparam as HDROP);
            0
        }
        WM_DROP_FILES => {
            let paths = Box::from_raw(lparam as *mut Vec<PathBuf>);
            handle_dropped_paths(ui, *paths);
            0
        }
        WM_DROP_TEXT => {
            let value = Box::from_raw(lparam as *mut String);
            let urls = extract_urls(&value);
            if !urls.is_empty() {
                show_add_dialog(ui.hwnd, ui.app.clone(), urls.join("\r\n"), false);
            } else {
                message(
                    ui.hwnd,
                    crate::i18n::ui(
                        "Bırakılan metinde HTTP/HTTPS bağlantısı bulunamadı.",
                        "No HTTP/HTTPS link was found in the dropped text.",
                    ),
                    crate::i18n::ui("Sürükle ve bırak", "Drag and drop"),
                    MB_OK | MB_ICONINFORMATION,
                );
            }
            0
        }
        WM_CLIPBOARDUPDATE => {
            handle_clipboard_change(ui);
            0
        }
        WM_TRAY => {
            // NOTIFYICON_VERSION_4 packs the icon ID in HIWORD(lParam).
            handle_tray(ui, loword(lparam as usize) as u32);
            0
        }
        WM_CONTEXTMENU if !modern() && wparam as HWND == ui.list => {
            show_job_menu(ui, lparam);
            0
        }
        WM_CONTEXTMENU
            if modern() && (wparam as HWND == ui.list || wparam as HWND == list_header(ui)) =>
        {
            let point = POINT {
                x: loword(lparam as usize) as i16 as i32,
                y: hiword(lparam as usize) as i16 as i32,
            };
            let mut header: RECT = zeroed();
            GetWindowRect(list_header(ui), &mut header);
            if lparam != -1 && PtInRect(&header, point) != 0 {
                show_column_menu(ui, point);
            } else {
                show_job_menu(ui, lparam);
            }
            0
        }
        WM_WINDOWPOSCHANGED => {
            track_shown(&ui.shown, lparam);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION if wparam != 0 => {
            // The session is going down, so nothing waits for polite rounds: the
            // dialogs close through their own path right here, and the window
            // follows from the next message, which keeps every opener frame in
            // front of the destroy. This message does not block - Windows may
            // end the process as soon as it returns.
            begin_exit(ui);
            force_owned_dialogs(hwnd);
            PostMessageW(hwnd, WM_EXIT_AFTER_DIALOGS, EXIT_CLOSE_ROUNDS + 1, 0);
            0
        }
        WM_CLOSE => {
            if !ui.exiting && ui.snapshot.settings.close_to_tray && !ui.tray_added {
                // Without a notification area icon a hidden window could never be
                // reached again, so it stays on the taskbar instead.
                ShowWindow(hwnd, SW_MINIMIZE);
            } else if !ui.exiting && ui.snapshot.settings.close_to_tray {
                ShowWindow(hwnd, SW_HIDE);
                notify(
                    ui,
                    "SSDownload",
                    crate::i18n::ui(
                        "İndirmeler arka planda sürüyor. Açmak için bildirim alanı simgesine tıklayın.",
                        "Downloads keep running in the background. Click the notification area icon to open the window.",
                    ),
                    false,
                );
            } else {
                exit_app(ui);
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        WM_NCDESTROY => {
            KillTimer(hwnd, TIMER_REFRESH);
            KillTimer(hwnd, TIMER_SWEEP);
            RemoveClipboardFormatListener(hwnd);
            DragAcceptFiles(hwnd, 0);
            if !ui.drop_target.is_null() {
                RevokeDragDrop(hwnd);
                drop_release(ui.drop_target);
                ui.drop_target = null_mut();
            }
            remove_tray(ui);
            if !ui.tray_icon.is_null() {
                DestroyIcon(ui.tray_icon);
                ui.tray_icon = null_mut();
            }
            for font in [
                ui.font,
                ui.details_font,
                ui.caption_font,
                ui.menu_font,
                ui.icon_font,
            ] {
                if !font.is_null() {
                    DeleteObject(font);
                }
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// The Modern command buttons. Their access keys differ from each other and
/// from the menu bar's in every language; the pause button's label follows the
/// selection (`pause_button_label`).
const MAIN_BUTTONS: [(i32, &str, &str); 5] = [
    (ID_ADD, "Y&eni indirme", "&New download"),
    (ID_SETTINGS, "&Ayarlar", "&Settings"),
    (ID_PAUSE_RESUME, "Durakla&t", "&Pause"),
    (ID_REMOVE, "&Kaldır", "Re&move"),
    (ID_OPEN_FOLDER, "K&lasör", "F&older"),
];
/// The Classic command buttons: plain labels, the pause button naming both verbs.
const CLASSIC_BUTTONS: [(i32, &str, &str); 5] = [
    (ID_ADD, "Yeni indirme", "New download"),
    (ID_SETTINGS, "Ayarlar", "Settings"),
    (ID_PAUSE_RESUME, "Duraklat / Sürdür", "Pause / Resume"),
    (ID_REMOVE, "Kaldır", "Remove"),
    (ID_OPEN_FOLDER, "Klasör", "Folder"),
];
/// What the pause command does to a selection: every job it can act on is
/// resumed when it is paused, failed or cancelled and paused otherwise, so a
/// mixed selection toggles each job.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PauseVerb {
    Pause,
    Resume,
    Both,
}
const PAUSE_VERBS: [PauseVerb; 3] = [PauseVerb::Pause, PauseVerb::Resume, PauseVerb::Both];
/// The verb a selection's pause command applies; Pause when it acts on none.
fn pause_verb(jobs: &[&Job]) -> PauseVerb {
    let acting: Vec<&&Job> = jobs.iter().filter(|job| can_pause_or_resume(job)).collect();
    let resuming = acting.iter().filter(|job| resumable(job.state)).count();
    if acting.is_empty() || resuming == 0 {
        PauseVerb::Pause
    } else if resuming == acting.len() {
        PauseVerb::Resume
    } else {
        PauseVerb::Both
    }
}
/// The Modern pause button's label for what it will do to the selection.
fn pause_button_label(verb: PauseVerb) -> &'static str {
    match verb {
        PauseVerb::Pause => crate::i18n::ui("Durakla&t", "&Pause"),
        PauseVerb::Resume => crate::i18n::ui("&Sürdür", "&Resume"),
        PauseVerb::Both => crate::i18n::ui("Durakla&t / Sürdür", "&Pause / Resume"),
    }
}
/// Modern's pause button changes its label, and with it its access key, with
/// the selection; it answers to the key of every label it can show, so a key
/// that worked a moment ago still works. True when `key` clicked it.
unsafe fn pause_access_key(main: HWND, key: WPARAM) -> bool {
    let button = GetDlgItem(main, ID_PAUSE_RESUME);
    if !modern() || button.is_null() || IsWindowVisible(button) == 0 || IsWindowEnabled(button) == 0
    {
        return false;
    }
    let Some(typed) = char::from_u32(key as u32) else {
        return false;
    };
    let labels = PAUSE_VERBS.map(pause_button_label);
    if pause_key_clicks(&text(button), &labels, typed) {
        SendMessageW(button, BM_CLICK, 0, 0);
        return true;
    }
    false
}
/// Whether `typed` is the access key of one of `labels` other than the
/// `shown` one, which is the dialog manager's to handle.
fn pause_key_clicks(shown: &str, labels: &[&str], typed: char) -> bool {
    let typed = typed.to_lowercase().to_string();
    let access = |label: &str| {
        let (title, at) = split_mnemonic(label);
        at.and_then(|at| title.chars().nth(at))
            .map(|c| c.to_lowercase().to_string())
    };
    access(shown).as_ref() != Some(&typed)
        && labels
            .iter()
            .any(|label| access(label).as_ref() == Some(&typed))
}

/// The pages under the list, in order: details, the job's own log, its error.
const JOB_TABS: [(&str, &str); 3] = [
    ("Ayrıntılar", "Details"),
    ("İş günlüğü", "Job log"),
    ("Hata ayrıntısı", "Error details"),
];
const JOB_LOG_PAGE: usize = 1;

/// One job's Job log page and the stamps of the files it was read from.
struct JobLogPage {
    job: String,
    stamp: Vec<Option<(u64, std::time::SystemTime)>>,
    text: String,
}

/// The pages a level has tabs for. The job log follows the job log command:
/// a level that refuses the command has no tab for it either.
fn job_tab_pages(mode: UiMode) -> Vec<usize> {
    (0..JOB_TABS.len())
        .filter(|&page| page != JOB_LOG_PAGE || main_command_visible(mode, false, ID_JOB_LOG))
        .collect()
}

/// Fills the tab strip with the pages of the current level, keeping the page
/// that was shown under `previous` when the level still has it.
unsafe fn fill_job_tabs(ui: &MainUi, previous: UiMode) {
    let selected = SendMessageW(ui.tabs, TCM_GETCURSEL, 0, 0).max(0) as usize;
    let shown = job_tab_pages(previous).get(selected).copied().unwrap_or(0);
    SendMessageW(ui.tabs, TCM_DELETEALLITEMS, 0, 0);
    let pages = job_tab_pages(ui.ui_mode);
    let mut index = 0;
    for (page, (tr, en)) in JOB_TABS.iter().enumerate() {
        if pages.contains(&page) {
            tab_item(ui.tabs, index, crate::i18n::ui(tr, en));
            index += 1;
        }
    }
    let index = pages.iter().position(|&page| page == shown).unwrap_or(0);
    SendMessageW(ui.tabs, TCM_SETCURSEL, index, 0);
    InvalidateRect(ui.tabs, null(), 0);
}
const MAIN_FILTERS: [(&str, &str); 9] = [
    ("Tümü", "All"),
    ("Etkin", "Active"),
    ("Tamamlanan", "Completed"),
    ("Hatalar", "Errors"),
    ("Video", "Video"),
    ("Ses", "Audio"),
    ("Belgeler", "Documents"),
    ("Arşivler", "Archives"),
    ("Programlar", "Programs"),
];
const FILTER_VALUES: [Filter; 9] = [
    Filter::All,
    Filter::Active,
    Filter::Completed,
    Filter::Errors,
    Filter::Video,
    Filter::Audio,
    Filter::Documents,
    Filter::Archives,
    Filter::Programs,
];
/// The list's columns with their Modern widths in epx.
const MAIN_COLUMNS: [(&str, &str, i32); 6] = [
    ("Ad", "Name", 260),
    ("Durum", "State", 145),
    ("İlerleme", "Progress", 200),
    ("Hız", "Speed", 100),
    ("Kalan", "Remaining", 85),
    ("Konum", "Location", 280),
];
/// The Classic widths of `MAIN_COLUMNS`.
const CLASSIC_COLUMN_WIDTHS: [i32; 6] = [260, 145, 170, 100, 85, 300];
/// The names the settings store columns by, in `MAIN_COLUMNS` order.
const COLUMN_KEYS: [&str; 6] = [
    "name",
    "state",
    "progress",
    "speed",
    "remaining",
    "location",
];
pub(super) const COL_NAME: usize = 0;
const COL_STATE: usize = 1;
pub(super) const COL_PROGRESS: usize = 2;
pub(super) const COL_LOCATION: usize = 5;
/// The tab page's height before the user moves the split, in epx.
const DEFAULT_PAGE_HEIGHT: i32 = 148;

/// Name and State always show: the state is the only text that says a job
/// failed or waits.
fn column_fixed(column: usize) -> bool {
    column == COL_NAME || column == COL_STATE
}

/// Whether the Modern menus of the columns start the group of the ones that can be
/// switched at `column`: they stay apart from the ones that are always shown.
fn column_group_starts(column: usize) -> bool {
    column > 0 && column_fixed(column - 1) && !column_fixed(column)
}

/// The columns shown for a stored list of hidden ones.
fn visible_columns(hidden: &[String]) -> Vec<usize> {
    (0..MAIN_COLUMNS.len())
        .filter(|&column| {
            column_fixed(column) || !hidden.iter().any(|key| key == COLUMN_KEYS[column])
        })
        .collect()
}

/// The sort a click on `column`'s header gives: ascending, then descending,
/// then the queue order again. Another column starts ascending.
fn next_sort(current: Option<(usize, bool)>, column: usize) -> Option<(usize, bool)> {
    match current {
        Some((sorted, true)) if sorted == column => Some((column, false)),
        Some((sorted, false)) if sorted == column => None,
        _ => Some((column, true)),
    }
}

/// The order a sorted list shows: the rows it already shows while the same
/// jobs are listed, so rows hold still while their values change, and the
/// fresh sort when jobs come or go or `resort` asks for it (a header click,
/// another filter or search, F5).
fn hold_order(previous: &[String], fresh: Vec<String>, resort: bool) -> Vec<String> {
    let shown: HashSet<&str> = previous.iter().map(String::as_str).collect();
    let same = previous.len() == fresh.len() && fresh.iter().all(|id| shown.contains(id.as_str()));
    if same && !resort {
        previous.to_vec()
    } else {
        fresh
    }
}

/// Orders two jobs by a column's value, not its text: names and locations
/// without case, the state in its lifecycle order, progress by the share
/// done and then the bytes, speed in bytes per second, and the time left
/// with unknown times last.
fn compare_jobs(a: &Job, b: &Job, column: usize) -> std::cmp::Ordering {
    match column {
        COL_NAME => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        COL_STATE => (a.state as u8).cmp(&(b.state as u8)),
        COL_PROGRESS => {
            // The bytes downloaded of the total, not the bar's fill: a failed
            // job's bar is full whatever it got.
            let share = |job: &Job| match job.total {
                Some(total) if total > 0 => job.downloaded as f64 / total as f64,
                _ if job.state == JobState::Completed => 1.0,
                _ => 0.0,
            };
            share(a)
                .total_cmp(&share(b))
                .then(a.downloaded.cmp(&b.downloaded))
        }
        3 => a.speed.cmp(&b.speed),
        4 => a.eta.unwrap_or(u64::MAX).cmp(&b.eta.unwrap_or(u64::MAX)),
        _ => a
            .path
            .to_string_lossy()
            .to_lowercase()
            .cmp(&b.path.to_string_lossy().to_lowercase()),
    }
}

/// One column's title in the current language.
fn column_label(column: usize) -> &'static str {
    for (index, (tr, en, _)) in MAIN_COLUMNS.iter().enumerate() {
        if index == column {
            return crate::i18n::ui(tr, en);
        }
    }
    ""
}

unsafe fn list_header(ui: &MainUi) -> HWND {
    SendMessageW(ui.list, LVM_GETHEADER, 0, 0) as HWND
}

/// Records the width of every shown column, so a column keeps it while hidden.
/// The last column only fills the list, so it keeps the width it had before.
unsafe fn remember_column_widths(ui: &mut MainUi) {
    let count = SendMessageW(list_header(ui), HDM_GETITEMCOUNT, 0, 0).max(0) as usize;
    let last = ui.columns.len().saturating_sub(1);
    for (view, &column) in ui.columns.iter().enumerate().take(count.min(last)) {
        let width = SendMessageW(ui.list, LVM_GETCOLUMNWIDTH, view, 0) as i32;
        if width > 0 {
            ui.column_widths[column] = width;
        }
    }
}

/// Gives the last column the width the other columns leave in the list, so
/// no empty band follows it and the list scrolls sideways only when the
/// other columns alone are wider than the list.
unsafe fn fit_last_column(ui: &MainUi) {
    let Some(last) = ui.columns.len().checked_sub(1) else {
        return;
    };
    let mut client: RECT = zeroed();
    GetClientRect(ui.list, &mut client);
    let others: i32 = (0..last)
        .map(|view| SendMessageW(ui.list, LVM_GETCOLUMNWIDTH, view, 0) as i32)
        .sum();
    let width = (client.right - others).max(scale(LAST_COLUMN_MIN, ui.dpi));
    if SendMessageW(ui.list, LVM_GETCOLUMNWIDTH, last, 0) as i32 != width {
        SendMessageW(ui.list, LVM_SETCOLUMNWIDTH, last, width as isize);
    }
}
/// The least the last column keeps when the others take the whole list.
const LAST_COLUMN_MIN: i32 = 64;

/// Puts `columns` into the list in order, each with its remembered width and
/// its title. Name stays the list's first column; the others are removed and
/// inserted again, which also empties their cells, so every row is written
/// again on the next update.
unsafe fn set_main_columns(ui: &mut MainUi, columns: Vec<usize>) {
    remember_column_widths(ui);
    let count = SendMessageW(list_header(ui), HDM_GETITEMCOUNT, 0, 0).max(0);
    for _ in 1..count {
        SendMessageW(ui.list, LVM_DELETECOLUMN, 1, 0);
    }
    ui.columns = columns;
    for (view, &column) in ui.columns.iter().enumerate() {
        let mut label = wide(column_label(column));
        let item = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
            fmt: LVCFMT_LEFT,
            cx: ui.column_widths[column],
            pszText: label.as_mut_ptr(),
            cchTextMax: label.len() as i32,
            ..zeroed()
        };
        let message = if view == 0 && count > 0 {
            LVM_SETCOLUMNW
        } else {
            LVM_INSERTCOLUMNW
        };
        SendMessageW(ui.list, message, view, &item as *const _ as isize);
    }
    ui.row_cache.clear();
    show_sort_arrow(ui);
    fit_last_column(ui);
}

/// Marks the sorted column's header with the sort direction.
unsafe fn show_sort_arrow(ui: &MainUi) {
    let header = list_header(ui);
    for (view, &column) in ui.columns.iter().enumerate() {
        let mut item: HDITEMW = zeroed();
        item.mask = HDI_FORMAT;
        SendMessageW(header, HDM_GETITEMW, view, &mut item as *mut _ as isize);
        item.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
        match ui.sort {
            Some((sorted, true)) if sorted == column => item.fmt |= HDF_SORTUP,
            Some((sorted, false)) if sorted == column => item.fmt |= HDF_SORTDOWN,
            _ => {}
        }
        SendMessageW(header, HDM_SETITEMW, view, &item as *const _ as isize);
    }
}

/// Stores the hidden columns, the sort and the tab page height with the
/// window placement.
unsafe fn save_list_view(ui: &MainUi) {
    let mut settings = ui.app.snapshot().settings;
    let hidden: Vec<String> = (0..MAIN_COLUMNS.len())
        .filter(|column| !ui.columns.contains(column))
        .map(|column| COLUMN_KEYS[column].to_string())
        .collect();
    let sort = ui
        .sort
        .map(|(column, ascending)| (COLUMN_KEYS[column].to_string(), ascending));
    let height = Some(ui.page_height);
    if settings.hidden_columns != hidden
        || settings.list_sort != sort
        || settings.details_height != height
    {
        settings.hidden_columns = hidden;
        settings.list_sort = sort;
        settings.details_height = height;
        let _ = ui.app.update_settings_quiet(settings);
    }
}

/// A check for every column, Name and State always on: the header's menu and
/// the View menu's Columns submenu.
unsafe fn column_menu(columns: &[usize]) -> HMENU {
    let menu = CreatePopupMenu();
    for (index, (tr, en, _)) in MAIN_COLUMNS.iter().enumerate() {
        if modern() && column_group_starts(index) {
            separate(menu);
        }
        let shown = columns.contains(&index);
        AppendMenuW(
            menu,
            MF_STRING
                | if shown { MF_CHECKED } else { 0 }
                | if column_fixed(index) { MF_GRAYED } else { 0 },
            ID_COLUMN_BASE as usize + index,
            wide(crate::i18n::ui(tr, en)).as_ptr(),
        );
    }
    menu
}

unsafe fn show_column_menu(ui: &mut MainUi, point: POINT) {
    let menu = column_menu(&ui.columns);
    let command = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
        point.x,
        point.y,
        0,
        ui.hwnd,
        null(),
    ) as i32;
    DestroyMenu(menu);
    if command >= ID_COLUMN_BASE {
        toggle_column(ui, (command - ID_COLUMN_BASE) as usize);
    }
}

/// Shows or hides one column; Name and State stay.
unsafe fn toggle_column(ui: &mut MainUi, column: usize) {
    if column_fixed(column) || column >= MAIN_COLUMNS.len() {
        return;
    }
    let mut columns = ui.columns.clone();
    if let Some(position) = columns.iter().position(|&shown| shown == column) {
        columns.remove(position);
        // A hidden column cannot show which way the rows run.
        if ui.sort.is_some_and(|(sorted, _)| sorted == column) {
            ui.sort = None;
        }
    } else {
        columns.push(column);
        columns.sort_unstable();
    }
    set_main_columns(ui, columns);
    save_list_view(ui);
    update_rows(ui, true);
}

unsafe fn set_sort(ui: &mut MainUi, sort: Option<(usize, bool)>) {
    ui.sort = sort;
    show_sort_arrow(ui);
    save_list_view(ui);
    ui.row_cache.clear();
    update_rows(ui, true);
    update_details(ui);
}

/// The View menu's sort commands: a shown column keeps the direction, a
/// direction keeps the column (Name while the rows are in queue order).
unsafe fn sort_command(ui: &mut MainUi, id: i32) {
    let column = ui.sort.map_or(COL_NAME, |(column, _)| column);
    let ascending = ui.sort.is_none_or(|(_, ascending)| ascending);
    let sort = match id {
        ID_SORT_QUEUE => None,
        ID_SORT_ASCENDING => Some((column, true)),
        ID_SORT_DESCENDING => Some((column, false)),
        _ => {
            let chosen = (id - ID_SORT_BASE) as usize;
            if !ui.columns.contains(&chosen) {
                return;
            }
            Some((chosen, ascending))
        }
    };
    set_sort(ui, sort);
}

/// One step of the View menu's larger and smaller details pane.
const PAGE_STEP: i32 = 40;

/// The tab page height one step up or down, inside what the window allows.
unsafe fn resize_page(ui: &mut MainUi, larger: bool) {
    let geometry = split_geometry(ui);
    let step = if larger { PAGE_STEP } else { -PAGE_STEP };
    let page = (scale(ui.page_height + step, ui.dpi)).clamp(geometry.min_page, geometry.max_page);
    ui.page_height = page * 96 / ui.dpi.max(96) as i32;
    layout_main(ui);
    InvalidateRect(ui.hwnd, null(), 1);
    save_list_view(ui);
}

/// Checks and enables the View menu's items for the current columns, sort
/// and split.
unsafe fn update_view_menu(ui: &MainUi) {
    let menu = GetMenu(ui.hwnd);
    if menu.is_null() {
        return;
    }
    let set = |id: i32, checked: bool, enabled: bool| {
        CheckMenuItem(
            menu,
            id as u32,
            MF_BYCOMMAND | if checked { MF_CHECKED } else { MF_UNCHECKED },
        );
        EnableMenuItem(
            menu,
            id as u32,
            MF_BYCOMMAND | if enabled { MF_ENABLED } else { MF_GRAYED },
        );
    };
    for column in 0..MAIN_COLUMNS.len() {
        let shown = ui.columns.contains(&column);
        set(ID_COLUMN_BASE + column as i32, shown, !column_fixed(column));
        set(
            ID_SORT_BASE + column as i32,
            ui.sort.is_some_and(|(sorted, _)| sorted == column),
            shown,
        );
    }
    set(
        ID_SORT_ASCENDING,
        ui.sort.is_some_and(|(_, ascending)| ascending),
        true,
    );
    set(
        ID_SORT_DESCENDING,
        ui.sort.is_some_and(|(_, ascending)| !ascending),
        true,
    );
    set(ID_SORT_QUEUE, ui.sort.is_none(), true);
    let geometry = split_geometry(ui);
    let page = scale(ui.page_height, ui.dpi).clamp(geometry.min_page, geometry.max_page);
    set(ID_PAGE_LARGER, false, page < geometry.max_page);
    set(ID_PAGE_SMALLER, false, page > geometry.min_page);
}

/// The vertical space around the split: where the tab page ends, how much it
/// may take, and what lies between the split and the page.
struct SplitGeometry {
    list_top: i32,
    page_bottom: i32,
    min_page: i32,
    max_page: i32,
    /// From the split's top edge to the page: the gap and the tab strip.
    above_page: i32,
    gap: i32,
    tabs: i32,
}

unsafe fn split_geometry(ui: &MainUi) -> SplitGeometry {
    let mut rect: RECT = zeroed();
    GetClientRect(ui.hwnd, &mut rect);
    let s = |value: i32| scale(value, ui.dpi);
    let mut status: RECT = zeroed();
    GetWindowRect(ui.status, &mut status);
    let list_top = s(ROW_TOP) + s(ROW_HEIGHT) + s(ROW_BELOW);
    let page_bottom = rect.bottom - (status.bottom - status.top) - s(8);
    let (gap, tabs) = (s(SPLIT_GAP), s(TABS_HEIGHT));
    let above_page = gap + tabs + s(4);
    let min_page = s(MIN_PAGE_HEIGHT);
    let max_page = (page_bottom - above_page - s(MIN_LIST_HEIGHT) - list_top).max(min_page);
    SplitGeometry {
        list_top,
        page_bottom,
        min_page,
        max_page,
        above_page,
        gap,
        tabs,
    }
}

/// Prints the window and its controls into one bitmap and puts its client
/// area on screen in a single blit, then drops the paints that are still
/// pending. Painting the parent and then each control on screen lets a frame
/// show a repaint half done.
unsafe fn present_client(hwnd: HWND) {
    let mut window: RECT = zeroed();
    GetWindowRect(hwnd, &mut window);
    let mut client: RECT = zeroed();
    GetClientRect(hwnd, &mut client);
    let mut origin = POINT { x: 0, y: 0 };
    ClientToScreen(hwnd, &mut origin);
    // Without DCX_CLIPCHILDREN the blit covers the controls as well.
    let target = GetDCEx(hwnd, null_mut(), DCX_CACHE);
    let memory = CreateCompatibleDC(target);
    let bitmap = CreateCompatibleBitmap(
        target,
        window.right - window.left,
        window.bottom - window.top,
    );
    let previous = SelectObject(memory, bitmap);
    SendMessageW(
        hwnd,
        WM_PRINT,
        memory as WPARAM,
        (PRF_NONCLIENT | PRF_CLIENT | PRF_CHILDREN | PRF_ERASEBKGND) as LPARAM,
    );
    BitBlt(
        target,
        0,
        0,
        client.right,
        client.bottom,
        memory,
        origin.x - window.left,
        origin.y - window.top,
        SRCCOPY,
    );
    SelectObject(memory, previous);
    DeleteObject(bitmap);
    DeleteDC(memory);
    ReleaseDC(hwnd, target);
    RedrawWindow(hwnd, null(), null_mut(), RDW_VALIDATE | RDW_ALLCHILDREN);
}

/// The band between the list card and the tab strip that drags the split.
unsafe fn split_band(ui: &MainUi) -> RECT {
    let geometry = split_geometry(ui);
    let page = scale(ui.page_height, ui.dpi).clamp(geometry.min_page, geometry.max_page);
    let top = geometry.page_bottom - page - geometry.above_page;
    let mut client: RECT = zeroed();
    GetClientRect(ui.hwnd, &mut client);
    RECT {
        left: 0,
        top,
        right: client.right,
        bottom: top + geometry.gap,
    }
}

unsafe fn create_main_controls(ui: &mut MainUi) {
    ui.dpi = GetDpiForWindow(ui.hwnd).max(96);
    ui.icon = {
        let own = LoadIconW(GetModuleHandleW(null()), 101usize as *const u16);
        if own.is_null() {
            LoadIconW(null_mut(), IDI_APPLICATION)
        } else {
            own
        }
    };
    SendMessageW(ui.hwnd, WM_SETICON, ICON_BIG as usize, ui.icon as isize);
    SendMessageW(ui.hwnd, WM_SETICON, ICON_SMALL as usize, ui.icon as isize);
    if modern() {
        create_modern_controls(ui);
    } else {
        create_classic_controls(ui);
    }
    update_profile_controls(ui);

    DragAcceptFiles(ui.hwnd, 1);
    let target = Box::into_raw(Box::new(DropTarget {
        vtable: &DROP_TARGET_VTABLE,
        refs: AtomicU32::new(1),
        hwnd: ui.hwnd,
    }));
    if RegisterDragDrop(ui.hwnd, target.cast()) >= 0 {
        ui.drop_target = target;
    } else {
        drop_release(target);
    }
    AddClipboardFormatListener(ui.hwnd);
    add_tray(ui);
    SetTimer(ui.hwnd, TIMER_REFRESH, 350, None);
    apply_dark_mode(ui.hwnd, settings_dark(&ui.snapshot.settings));
    if modern() {
        refresh_main_surfaces(ui);
    }
    layout_main(ui);
    if modern() {
        name_main_controls(ui);
    }
    refresh(ui, true);
}

/// The Classic main window: system buttons, a labelled search box, the
/// filter, the grid list, the details box and the status bar with its grip.
unsafe fn create_classic_controls(ui: &mut MainUi) {
    ui.font = make_font(ui.dpi, 9, FW_NORMAL as i32);
    ui.details_font = make_font(ui.dpi, 9, FW_NORMAL as i32);
    let button_style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32;
    for (id, tr, en) in CLASSIC_BUTTONS {
        let h = control(
            ui.hwnd,
            "BUTTON",
            crate::i18n::ui(tr, en),
            button_style,
            0,
            id,
        );
        apply_font(h, ui.font);
        ui.toolbar.push(h);
    }
    let search_label = control(
        ui.hwnd,
        "STATIC",
        crate::i18n::ui("Ara:", "Search:"),
        WS_CHILD | WS_VISIBLE,
        0,
        0,
    );
    apply_font(search_label, ui.font);
    ui.toolbar.push(search_label);
    ui.search = control(
        ui.hwnd,
        "EDIT",
        "",
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32,
        WS_EX_CLIENTEDGE,
        ID_SEARCH,
    );
    apply_font(ui.search, ui.font);
    ui.filter = control(
        ui.hwnd,
        "COMBOBOX",
        "",
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | CBS_DROPDOWNLIST as u32 | WS_VSCROLL,
        0,
        ID_FILTER,
    );
    apply_font(ui.filter, ui.font);
    for (tr, en) in MAIN_FILTERS {
        combo_add(ui.filter, crate::i18n::ui(tr, en));
    }
    combo_select(ui.filter, 0);

    ui.list = control(
        ui.hwnd,
        "SysListView32",
        crate::i18n::ui("İndirme işleri", "Downloads"),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | LVS_REPORT | LVS_SHOWSELALWAYS,
        WS_EX_CLIENTEDGE,
        ID_JOB_LIST,
    );
    apply_font(ui.list, ui.font);
    SendMessageW(
        ui.list,
        LVM_SETEXTENDEDLISTVIEWSTYLE,
        0,
        (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_GRIDLINES | LVS_EX_LABELTIP) as isize,
    );
    for (index, (tr, en, _)) in MAIN_COLUMNS.iter().enumerate() {
        let mut name_w = wide(crate::i18n::ui(tr, en));
        let column = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_WIDTH | LVCF_SUBITEM,
            fmt: LVCFMT_LEFT,
            cx: scale(CLASSIC_COLUMN_WIDTHS[index], ui.dpi),
            pszText: name_w.as_mut_ptr(),
            cchTextMax: name_w.len() as i32,
            iSubItem: index as i32,
            iImage: 0,
            iOrder: index as i32,
            cxMin: 0,
            cxDefault: 0,
            cxIdeal: 0,
        };
        SendMessageW(
            ui.list,
            LVM_INSERTCOLUMNW,
            index,
            &column as *const _ as isize,
        );
    }
    ui.details = control(
        ui.hwnd,
        "EDIT",
        crate::i18n::ui("Bir iş seçin.", "Select a job."),
        WS_CHILD
            | WS_VISIBLE
            | WS_TABSTOP
            | WS_BORDER
            | ES_MULTILINE as u32
            | ES_READONLY as u32
            | ES_AUTOVSCROLL as u32
            | WS_VSCROLL,
        WS_EX_CLIENTEDGE,
        ID_DETAILS,
    );
    apply_font(ui.details, ui.details_font);
    // The list header paints itself in dark mode; the hook is installed here so
    // the first frame already matches the scheme.
    subclass(
        SendMessageW(ui.list, LVM_GETHEADER, 0, 0) as HWND,
        header_proc,
    );
    ui.status = CreateStatusWindowW(
        (WS_CHILD | WS_VISIBLE | SBARS_SIZEGRIP) as i32,
        wide(crate::i18n::ui("Hazır", "Ready")).as_ptr(),
        ui.hwnd,
        ID_STATUS as u32,
    );
    apply_font(ui.status, ui.font);
    subclass(ui.status, status_proc);
    // A menu bar measures its items with the menu font, so the bar has to carry
    // the same font the strip paints with; otherwise every caption outgrows its
    // item rect and the last letter is clipped.
    let menu = create_main_menu(ui.ui_mode, ui.debug_mode);
    SendMessageW(menu as HWND, WM_SETFONT, ui.font as usize, 1);
    SetMenu(ui.hwnd, menu);
}

/// The Modern main window: owner-drawn command buttons with icons, the search
/// box and filter in the command row, the list and tab page cards, the tabs
/// and the status line.
unsafe fn create_modern_controls(ui: &mut MainUi) {
    // Creation order is the Tab order: buttons, search, filter, list, tabs, page.
    for (id, tr, en) in MAIN_BUTTONS {
        let button = control(
            ui.hwnd,
            "BUTTON",
            crate::i18n::ui(tr, en),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_OWNERDRAW as u32,
            0,
            id,
        );
        subclass(button, button_proc);
    }
    create_button_tooltip(ui);
    ui.search = control(
        ui.hwnd,
        "EDIT",
        "",
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL as u32,
        0,
        ID_SEARCH,
    );
    let cue = wide(crate::i18n::ui("Ara", "Search"));
    SendMessageW(ui.search, EM_SETCUEBANNER, 0, cue.as_ptr() as LPARAM);
    subclass(ui.search, cue_proc);
    // The open list's entries carry glyphs, so the window draws them.
    ui.filter = control(
        ui.hwnd,
        "COMBOBOX",
        "",
        WS_CHILD
            | WS_VISIBLE
            | WS_TABSTOP
            | CBS_DROPDOWNLIST as u32
            | CBS_OWNERDRAWFIXED as u32
            | CBS_HASSTRINGS as u32
            | WS_VSCROLL,
        0,
        ID_FILTER,
    );
    for (tr, en) in MAIN_FILTERS {
        combo_add(ui.filter, crate::i18n::ui(tr, en));
    }
    combo_select(ui.filter, 0);
    subclass(ui.filter, combo_proc);

    ui.list = control(
        ui.hwnd,
        "SysListView32",
        crate::i18n::ui("İndirme işleri", "Downloads"),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | LVS_REPORT | LVS_SHOWSELALWAYS,
        0,
        ID_JOB_LIST,
    );
    SendMessageW(
        ui.list,
        LVM_SETEXTENDEDLISTVIEWSTYLE,
        0,
        // The info tip names a cell's text where Modern's painting cuts it
        // short (`cell_tip`).
        (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_LABELTIP | LVS_EX_INFOTIP) as isize,
    );
    for (index, (_, _, width)) in MAIN_COLUMNS.iter().enumerate() {
        ui.column_widths[index] = scale(*width, ui.dpi);
    }
    let columns = ui.columns.clone();
    set_main_columns(ui, columns);
    ui.tabs = control(
        ui.hwnd,
        "SysTabControl32",
        "",
        // The strip paints itself with the Settings dialog's painter.
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | TCS_OWNERDRAWFIXED,
        0,
        ID_JOB_TABS,
    );
    fill_job_tabs(ui, ui.ui_mode);
    subclass(ui.tabs, tabs_proc);
    ui.details = control(
        ui.hwnd,
        "EDIT",
        crate::i18n::ui("Bir iş seçin.", "Select a job."),
        WS_CHILD
            | WS_VISIBLE
            | WS_TABSTOP
            | ES_MULTILINE as u32
            | ES_READONLY as u32
            | ES_AUTOVSCROLL as u32
            | WS_VSCROLL,
        0,
        ID_DETAILS,
    );
    // The list header paints itself; the hook is installed here so the first
    // frame already matches the scheme.
    subclass(
        SendMessageW(ui.list, LVM_GETHEADER, 0, 0) as HWND,
        header_proc,
    );
    // No size grip: the window resizes from its edges.
    ui.status = CreateStatusWindowW(
        (WS_CHILD | WS_VISIBLE) as i32,
        wide(crate::i18n::ui("Hazır", "Ready")).as_ptr(),
        ui.hwnd,
        ID_STATUS as u32,
    );
    subclass(ui.status, status_proc);
    // A menu bar measures its items with the menu font, so the bar has to carry
    // the same font the strip paints with; otherwise every caption outgrows its
    // item rect and the last letter is clipped. `apply_main_metrics` sets it.
    let menu = create_main_menu(ui.ui_mode, ui.debug_mode);
    SetMenu(ui.hwnd, menu);
    apply_main_metrics(ui);
}

/// Gives the controls without a label of their own a name for screen readers
/// (the page text, the search box and the filter box), through
/// IAccPropServices::SetHwndPropStr. The names stay with the windows.
unsafe fn name_main_controls(ui: &MainUi) {
    use windows_sys::core::GUID;
    use windows_sys::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    const CLSID_ACC_PROP_SERVICES: GUID = GUID::from_u128(0xb5f8350b_0548_48b1_a6ee_88bd00b4a5e7);
    const IID_IACC_PROP_SERVICES: GUID = GUID::from_u128(0x6e26e776_04f0_495d_80e4_3330352e3169);
    const PROPID_ACC_NAME: GUID = GUID::from_u128(0x608d3df8_8128_4aa7_a428_f55e49267291);
    const OBJID_CLIENT: i32 = -4;
    type SetHwndPropStr =
        unsafe extern "system" fn(*mut c_void, HWND, u32, u32, GUID, *const u16) -> i32;
    let mut services: *mut c_void = null_mut();
    if CoCreateInstance(
        &CLSID_ACC_PROP_SERVICES,
        null_mut(),
        CLSCTX_INPROC_SERVER,
        &IID_IACC_PROP_SERVICES,
        &mut services,
    ) < 0
        || services.is_null()
    {
        return;
    }
    let vtable = *(services as *const *const usize);
    let set: SetHwndPropStr = std::mem::transmute(*vtable.add(7));
    let release: unsafe extern "system" fn(*mut c_void) -> u32 =
        std::mem::transmute(*vtable.add(2));
    for (control, name) in [
        (ui.details, crate::i18n::ui("İş ayrıntıları", "Job details")),
        (
            ui.search,
            crate::i18n::ui("İndirmelerde ara", "Search downloads"),
        ),
        (ui.filter, crate::i18n::ui("Filtre", "Filter")),
    ] {
        let name = wide(name);
        set(
            services,
            control,
            OBJID_CLIENT as u32,
            0,
            PROPID_ACC_NAME,
            name.as_ptr(),
        );
    }
    release(services);
}

/// Menu bar in the order standard Windows applications use. Mnemonics are
/// unique inside each menu; dialog openers keep the trailing ellipsis.
unsafe fn create_main_menu(mode: UiMode, debug: bool) -> HMENU {
    let bar = CreateMenu();
    let file = CreatePopupMenu();
    append(
        file,
        ID_ADD,
        crate::i18n::ui("&Yeni indirme...\tCtrl+N", "&New download...\tCtrl+N"),
    );
    append(
        file,
        ID_ANALYZE,
        crate::i18n::ui(
            "&Video indir...\tCtrl+Shift+N",
            "&Video download...\tCtrl+Shift+N",
        ),
    );
    append(
        file,
        ID_BATCH,
        crate::i18n::ui("&Toplu indirme...", "&Batch download..."),
    );
    AppendMenuW(file, MF_SEPARATOR, 0, null());
    append(
        file,
        ID_IMPORT_LIST,
        crate::i18n::ui("Listeyi &içe aktar...", "&Import list..."),
    );
    append(
        file,
        ID_EXPORT_LIST,
        crate::i18n::ui("Listeyi &dışa aktar...", "Ex&port list..."),
    );
    AppendMenuW(file, MF_SEPARATOR, 0, null());
    append(file, ID_EXIT, crate::i18n::ui("Çı&kış", "E&xit"));
    AppendMenuW(
        bar,
        MF_POPUP,
        file as usize,
        wide(crate::i18n::ui("&Dosya", "&File")).as_ptr(),
    );
    let jobs = CreatePopupMenu();
    append(
        jobs,
        ID_PAUSE_RESUME,
        crate::i18n::ui(
            "Seçilenleri &duraklat / sürdür\tBoşluk",
            "&Pause / resume selected\tSpace",
        ),
    );
    append(
        jobs,
        ID_REMOVE,
        crate::i18n::ui("Seçilenleri ka&ldır\tDelete", "R&emove selected\tDelete"),
    );
    append(
        jobs,
        ID_PAUSE_ALL,
        crate::i18n::ui("Tümünü du&raklat", "Pa&use all"),
    );
    append(
        jobs,
        ID_RESUME_ALL,
        crate::i18n::ui("Tümünü &sürdür", "Re&sume all"),
    );
    append(
        jobs,
        ID_CLEAR_COMPLETED,
        crate::i18n::ui("&Tamamlananları temizle", "&Clear completed"),
    );
    append(
        jobs,
        ID_RETRY_FAILED,
        crate::i18n::ui("&Başarısızları yeniden dene", "Retry &failed"),
    );
    append(
        jobs,
        ID_MINI_PANEL,
        crate::i18n::ui("&Mini panel", "&Mini panel"),
    );
    AppendMenuW(jobs, MF_SEPARATOR, 0, null());
    append(
        jobs,
        ID_OPEN_FILE,
        crate::i18n::ui("Dosyayı a&ç\tEnter", "&Open file\tEnter"),
    );
    append(
        jobs,
        ID_OPEN_FOLDER,
        crate::i18n::ui("&Klasörü aç", "Open fol&der"),
    );
    append(
        jobs,
        ID_SOURCE_REFRESH,
        crate::i18n::ui("Kaynak adresini &yenile...", "&Refresh source address..."),
    );
    append(
        jobs,
        ID_FINISH_RECORDING,
        crate::i18n::ui(
            "&Canlı kaydı bitir ve kaydet",
            "Finish live recordin&g and keep it",
        ),
    );
    append(
        jobs,
        ID_SPEED_LIMIT,
        crate::i18n::ui("&Hız sınırı...", "Speed &limit..."),
    );
    AppendMenuW(jobs, MF_SEPARATOR, 0, null());
    append(
        jobs,
        ID_SELECT_ALL,
        crate::i18n::ui("Tümün&ü seç\tCtrl+A", "Select &all\tCtrl+A"),
    );
    AppendMenuW(
        bar,
        MF_POPUP,
        jobs as usize,
        wide(crate::i18n::ui("İ&ndirme", "&Downloads")).as_ptr(),
    );
    if modern() {
        // Checks and enabled states are set when the menu opens.
        let view = CreatePopupMenu();
        let columns = CreatePopupMenu();
        let sort = CreatePopupMenu();
        for (index, (tr, en, _)) in MAIN_COLUMNS.iter().enumerate() {
            let label = crate::i18n::ui(tr, en);
            if column_group_starts(index) {
                AppendMenuW(columns, MF_SEPARATOR, 0, null());
            }
            append(columns, ID_COLUMN_BASE + index as i32, label);
            append(sort, ID_SORT_BASE + index as i32, label);
        }
        AppendMenuW(sort, MF_SEPARATOR, 0, null());
        append(
            sort,
            ID_SORT_ASCENDING,
            crate::i18n::ui("&Artan", "&Ascending"),
        );
        append(
            sort,
            ID_SORT_DESCENDING,
            crate::i18n::ui("A&zalan", "&Descending"),
        );
        AppendMenuW(sort, MF_SEPARATOR, 0, null());
        append(
            sort,
            ID_SORT_QUEUE,
            crate::i18n::ui("&Kuyruk sırası", "&Queue order"),
        );
        AppendMenuW(
            view,
            MF_POPUP,
            columns as usize,
            wide(crate::i18n::ui("&Sütunlar", "&Columns")).as_ptr(),
        );
        AppendMenuW(
            view,
            MF_POPUP,
            sort as usize,
            wide(crate::i18n::ui("Sı&rala", "&Sort by")).as_ptr(),
        );
        AppendMenuW(view, MF_SEPARATOR, 0, null());
        append(
            view,
            ID_PAGE_LARGER,
            crate::i18n::ui("Ayrıntı bölmesini &büyüt", "&Larger details pane"),
        );
        append(
            view,
            ID_PAGE_SMALLER,
            crate::i18n::ui("Ayrıntı bölmesini &küçült", "S&maller details pane"),
        );
        AppendMenuW(
            bar,
            MF_POPUP,
            view as usize,
            wide(crate::i18n::ui("&Görünüm", "&View")).as_ptr(),
        );
    }
    let tools = CreatePopupMenu();
    if !mode.is_simple() {
        append(
            tools,
            ID_QUEUE_MANAGER,
            crate::i18n::ui("&Kuyruk yöneticisi...", "&Queue manager..."),
        );
        append(
            tools,
            ID_FOLDER_RULES,
            crate::i18n::ui("Klasör k&uralları...", "Folder &rules..."),
        );
        append(
            tools,
            ID_SITE_CRAWLER,
            crate::i18n::ui("Site &gezgini...", "Site e&xplorer..."),
        );
        append(
            tools,
            ID_SYNC_MANAGER,
            crate::i18n::ui("&Eşitleme yöneticisi...", "Syn&c manager..."),
        );
        append(
            tools,
            ID_SITE_LOGINS,
            crate::i18n::ui("Site gi&rişleri...", "Site lo&gins..."),
        );
        AppendMenuW(tools, MF_SEPARATOR, 0, null());
        append(
            tools,
            ID_EVENT_LOG,
            crate::i18n::ui("&Olay günlüğü...", "&Event log..."),
        );
        append(
            tools,
            ID_JOB_LOG,
            crate::i18n::ui("İş günl&üğü...", "Job &log..."),
        );
    }
    // The media-tools surface is a repair surface and only exists in developer mode.
    if debug {
        append(
            tools,
            ID_TOOLS,
            crate::i18n::ui("&Medya araçları...", "&Media tools..."),
        );
    }
    append(
        tools,
        ID_INSTALL_TOOLS,
        crate::i18n::ui("Medya &desteğini kur...", "&Install media support..."),
    );
    append(
        tools,
        ID_BROWSER_SETUP,
        crate::i18n::ui("&Tarayıcı kurulumu...", "&Browser setup..."),
    );
    AppendMenuW(tools, MF_SEPARATOR, 0, null());
    append(
        tools,
        ID_SETTINGS,
        crate::i18n::ui("&Ayarlar...", "&Settings..."),
    );
    if debug || !mode.is_simple() {
        append(
            tools,
            ID_DIAGNOSTICS,
            crate::i18n::ui("Ta&nılama...", "&Diagnostics..."),
        );
    }
    AppendMenuW(
        bar,
        MF_POPUP,
        tools as usize,
        wide(crate::i18n::ui("A&raçlar", "&Tools")).as_ptr(),
    );
    let help = CreatePopupMenu();
    append(
        help,
        ID_UPDATE_CHECK,
        crate::i18n::ui("&Güncellemeleri denetle...", "&Check for updates..."),
    );
    if let Some(version) = crate::update::available_version() {
        append(
            help,
            ID_INSTALL_UPDATE,
            &crate::i18n::ui_format!(
                "Güncellemeyi k&ur ({version})...",
                "&Install update ({version})...",
                version = version
            ),
        );
    }
    AppendMenuW(help, MF_SEPARATOR, 0, null());
    append(
        help,
        1401,
        crate::i18n::ui("&Klavye kısayolları", "&Keyboard shortcuts"),
    );
    append(
        help,
        ID_SHOW_TOUR,
        crate::i18n::ui("&Tanıtımı göster", "Show the &tour"),
    );
    append(
        help,
        1402,
        crate::i18n::ui("SSDownload &hakkında", "&About SSDownload"),
    );
    AppendMenuW(
        bar,
        MF_POPUP,
        help as usize,
        wide(crate::i18n::ui("&Yardım", "&Help")).as_ptr(),
    );
    bar
}
unsafe fn append(menu: HMENU, id: i32, label: &str) {
    AppendMenuW(menu, MF_STRING, id as usize, wide(label).as_ptr());
}

/// Rebuilds the menu bar when the surface depth or developer mode changed. The
/// bar is the only structure the mode hides, so it is replaced as a whole
/// instead of mutated item by item, and the previous handle is destroyed.
unsafe fn apply_menu_mode(ui: &mut MainUi, snapshot: &AppSnapshot) {
    let mode = UiMode::parse(&snapshot.settings.ui_mode);
    let debug = snapshot.settings.debug_mode;
    let language_changed = snapshot.settings.ui_language != ui.snapshot.settings.ui_language;
    // Developer mode owns the first-run flow: a run that asked for it never
    // has a wizard pending, whichever profile it opens.
    ui.wizard_pending = snapshot.settings.onboarding_version < ONBOARDING_VERSION && !debug;
    // An update check finishes on its own thread, long after the menu was built:
    // the Yardım entry and the title badge follow it here.
    let update_version = crate::update::available_version();
    let update_changed = update_version != ui.update_version && !ui.menu_open;
    if mode == ui.ui_mode && debug == ui.debug_mode && !language_changed && !update_changed {
        return;
    }
    let previous_mode = ui.ui_mode;
    ui.ui_mode = mode;
    ui.debug_mode = debug;
    ui.update_version = update_version;
    if modern() && (mode != previous_mode || language_changed) {
        fill_job_tabs(ui, previous_mode);
        ui.job_log.borrow_mut().take();
    }
    let menu = create_main_menu(mode, debug);
    SendMessageW(menu as HWND, WM_SETFONT, menu_font(ui) as usize, 1);
    let previous = GetMenu(ui.hwnd);
    SetMenu(ui.hwnd, menu);
    if !previous.is_null() {
        DestroyMenu(previous);
    }
    if language_changed {
        set_text(
            ui.hwnd,
            crate::i18n::ui(APP_TITLE, "SSDownload - Download Manager"),
        );
        let buttons = if modern() {
            MAIN_BUTTONS
        } else {
            CLASSIC_BUTTONS
        };
        for (id, tr, en) in buttons {
            set_text(GetDlgItem(ui.hwnd, id), crate::i18n::ui(tr, en));
        }
        if let Some(label) = ui.toolbar.get(5) {
            set_text(*label, crate::i18n::ui("Ara:", "Search:"));
        }
        let filter = combo_index(ui.filter);
        SendMessageW(ui.filter, CB_RESETCONTENT, 0, 0);
        for (tr, en) in MAIN_FILTERS {
            combo_add(ui.filter, crate::i18n::ui(tr, en));
        }
        combo_select(ui.filter, filter);
        // The entries above carry no counts; forgetting the recorded ones makes
        // the label update write them back.
        ui.filter_counts.clear();
        update_filter_labels(ui);
        if modern() {
            let columns = ui.columns.clone();
            set_main_columns(ui, columns);
        } else {
            for (index, (tr, en, _)) in MAIN_COLUMNS.iter().enumerate() {
                let mut label = wide(crate::i18n::ui(tr, en));
                let column = LVCOLUMNW {
                    mask: LVCF_TEXT,
                    pszText: label.as_mut_ptr(),
                    ..zeroed()
                };
                SendMessageW(ui.list, LVM_SETCOLUMNW, index, &column as *const _ as isize);
            }
        }
        set_text(ui.list, crate::i18n::ui("İndirme işleri", "Downloads"));
        if (owned_layout(0) != 0) != crate::i18n::right_to_left() {
            ui.app.message(
                crate::i18n::ui(
                    "Pencerelerin yönü SSDownload yeniden başlatıldığında değişir.",
                    "The window layout changes direction the next time SSDownload starts.",
                )
                .into(),
                false,
            );
        }
        ui.row_cache.clear();
        if modern() {
            name_main_controls(ui);
            // Arabic and the other languages use different faces.
            apply_main_metrics(ui);
            update_details(ui);
        }
        layout_main(ui);
        DrawMenuBar(ui.hwnd);
        InvalidateRect(ui.hwnd, null(), 1);
    }
    update_profile_controls(ui);
    if update_changed {
        update_title_and_tray(ui);
    }
}

/// Keeps the user-facing retry usable exactly while it can do something: a
/// component is missing or the last attempt reported a failure, and no install
/// is running. Called on every tick so the state follows the snapshot.
unsafe fn update_tools_menu(ui: &MainUi, snapshot: &AppSnapshot) {
    let usable = !snapshot.installing_tools
        && (snapshot.tools_error.is_some() || snapshot.tools.iter().any(|tool| !tool.installed));
    EnableMenuItem(
        GetMenu(ui.hwnd),
        ID_INSTALL_TOOLS as u32,
        MF_BYCOMMAND | if usable { MF_ENABLED } else { MF_GRAYED },
    );
}

unsafe fn update_profile_controls(ui: &MainUi) {
    let modes = ui.snapshot.settings.usage_modes;
    let menu = GetMenu(ui.hwnd);
    let media_enabled = modes.allows_inspection();
    let label = if modes.video {
        crate::i18n::ui(
            "&Video indir...\tCtrl+Shift+N",
            "&Video download...\tCtrl+Shift+N",
        )
    } else {
        crate::i18n::ui(
            "&Ses indir...\tCtrl+Shift+N",
            "&Audio download...\tCtrl+Shift+N",
        )
    };
    ModifyMenuW(
        menu,
        ID_ANALYZE as u32,
        MF_BYCOMMAND | MF_STRING,
        ID_ANALYZE as usize,
        wide(label).as_ptr(),
    );
    EnableMenuItem(
        menu,
        ID_ANALYZE as u32,
        MF_BYCOMMAND | if media_enabled { MF_ENABLED } else { MF_GRAYED },
    );
    EnableMenuItem(
        menu,
        ID_TOOLS as u32,
        MF_BYCOMMAND | if media_enabled { MF_ENABLED } else { MF_GRAYED },
    );
    for (id, enabled) in [
        (ID_QUEUE_MANAGER, ui.management_capable),
        (ID_FOLDER_RULES, ui.management_capable && modes.file),
        (ID_SITE_CRAWLER, ui.management_capable && modes.file),
        (ID_SYNC_MANAGER, ui.management_capable && modes.file),
    ] {
        EnableMenuItem(
            menu,
            id as u32,
            MF_BYCOMMAND | if enabled { MF_ENABLED } else { MF_GRAYED },
        );
    }
    DrawMenuBar(ui.hwnd);
}

/// A window minimum is bound by the space the monitor actually offers: at high
/// scaling a 700x470 design does not fit a 1080p work area, and a minimum the
/// window could not shrink below would push the title bar and the buttons out
/// of reach. A small margin keeps the frame grabbable.
unsafe fn clamp_min_track(hwnd: HWND, dpi: u32, design_w: i32, design_h: i32) -> (i32, i32) {
    let (mut area_w, mut area_h) = (i32::MAX, i32::MAX);
    if let Some(work) = work_area(hwnd) {
        area_w = work.right - work.left;
        area_h = work.bottom - work.top;
    }
    let margin = scale(16, dpi);
    (
        scale(design_w, dpi).min((area_w - margin).max(scale(200, dpi))),
        scale(design_h, dpi).min((area_h - margin).max(scale(150, dpi))),
    )
}

unsafe fn update_main_dpi(ui: &mut MainUi) {
    if !modern() {
        return update_classic_dpi(ui);
    }
    let old_dpi = ui.dpi;
    ui.dpi = GetDpiForWindow(ui.hwnd).max(96);
    remember_column_widths(ui);
    for width in ui.column_widths.iter_mut() {
        *width = *width * ui.dpi as i32 / old_dpi.max(96) as i32;
    }
    for (view, &column) in ui.columns.iter().enumerate() {
        SendMessageW(
            ui.list,
            LVM_SETCOLUMNWIDTH,
            view,
            ui.column_widths[column] as isize,
        );
    }
    apply_main_metrics(ui);
    layout_main(ui);
    DrawMenuBar(ui.hwnd);
}

unsafe fn update_classic_dpi(ui: &mut MainUi) {
    let old_dpi = ui.dpi;
    ui.dpi = GetDpiForWindow(ui.hwnd).max(96);
    for col in 0..6 {
        let width = SendMessageW(ui.list, LVM_GETCOLUMNWIDTH, col, 0);
        SendMessageW(
            ui.list,
            LVM_SETCOLUMNWIDTH,
            col,
            width * ui.dpi as isize / old_dpi.max(96) as isize,
        );
    }
    let new_font = make_font(ui.dpi, 9, FW_NORMAL as i32);
    let new_details = make_font(ui.dpi, 9, FW_NORMAL as i32);
    for &h in &ui.toolbar {
        apply_font(h, new_font);
    }
    for h in [ui.search, ui.filter, ui.list, ui.status] {
        apply_font(h, new_font);
    }
    apply_font(ui.details, new_details);
    DeleteObject(ui.font);
    DeleteObject(ui.details_font);
    ui.font = new_font;
    ui.details_font = new_details;
    // The bar measures its items with the menu font, so the items have to be
    // re-measured with the new font before the strip paints with it.
    let menu = GetMenu(ui.hwnd);
    if !menu.is_null() {
        SendMessageW(menu as HWND, WM_SETFONT, ui.font as usize, 1);
    }
    layout_main(ui);
    DrawMenuBar(ui.hwnd);
}

unsafe fn layout_main(ui: &MainUi) {
    if modern() {
        layout_modern(ui);
    } else {
        layout_classic(ui);
    }
}

/// Classic: the button row, the search row with its label and the filter,
/// the list and the details box, with 10 px margins.
unsafe fn layout_classic(ui: &MainUi) {
    let mut rect: RECT = zeroed();
    GetClientRect(ui.hwnd, &mut rect);
    let w = rect.right.max(scale(640, ui.dpi));
    let h = rect.bottom;
    let m = scale(10, ui.dpi);
    let top = scale(10, ui.dpi);
    let bh = scale(32, ui.dpi);
    let gap = scale(6, ui.dpi);
    let widths = [
        scale(112, ui.dpi),
        scale(80, ui.dpi),
        scale(142, ui.dpi),
        scale(76, ui.dpi),
        scale(78, ui.dpi),
    ];
    let mut x = m;
    for (i, &button) in ui.toolbar.iter().take(5).enumerate() {
        // A longer translation widens its button instead of being cut off.
        let width = widths[i].max(text_width(button) + scale(24, ui.dpi));
        MoveWindow(button, x, top, width, bh, 1);
        x += width + gap;
    }
    x = m;
    let search_top = top + bh + gap;
    let filter_w = scale(125, ui.dpi);
    let label = ui.toolbar[5];
    // "Search:" is wider than "Ara:", so the label follows its own text.
    let label_w = (text_width(label) + scale(2, ui.dpi)).max(scale(30, ui.dpi));
    let search_w = (w - x - filter_w - m * 2 - label_w - scale(6, ui.dpi)).max(scale(120, ui.dpi));
    MoveWindow(
        label,
        x,
        search_top + scale(8, ui.dpi),
        label_w,
        scale(20, ui.dpi),
        1,
    );
    x += label_w + scale(4, ui.dpi);
    MoveWindow(
        ui.search,
        x,
        search_top + scale(2, ui.dpi),
        search_w,
        scale(27, ui.dpi),
        1,
    );
    MoveWindow(
        ui.filter,
        x + search_w + gap,
        search_top + scale(2, ui.dpi),
        filter_w,
        scale(240, ui.dpi),
        1,
    );
    let status_h = scale(24, ui.dpi);
    let details_h = (h / 4).clamp(scale(130, ui.dpi), scale(210, ui.dpi));
    let list_top = search_top + bh + scale(10, ui.dpi);
    let details_y = h - status_h - details_h - m;
    MoveWindow(
        ui.list,
        m,
        list_top,
        w - 2 * m,
        (details_y - list_top - gap).max(scale(100, ui.dpi)),
        1,
    );
    MoveWindow(ui.details, m, details_y, w - 2 * m, details_h, 1);
    SendMessageW(ui.status, WM_SIZE, 0, 0);
}

/// The command row on top (buttons left, search and filter right), the list card, the
/// split, the tabs, the tab page card and the status line, on a 4 epx grid:
/// 16 epx window margins and space around the command row, 8 epx between
/// controls and at the split.
unsafe fn layout_modern(ui: &MainUi) {
    let mut rect: RECT = zeroed();
    GetClientRect(ui.hwnd, &mut rect);
    let s = |value: i32| scale(value, ui.dpi);
    let w = rect.right.max(s(640));
    let m = s(16);
    let gap = s(8);
    let top = s(ROW_TOP);
    let row = s(ROW_HEIGHT);

    let filter_w = s(160);
    let filter_x = w - m - filter_w;
    // Like a button, the box reaches FOCUS_MARGIN past its face for the ring.
    let ring = s(FOCUS_MARGIN);
    place_combo(
        ui.filter,
        inflate(
            RECT {
                left: filter_x,
                top,
                right: filter_x + filter_w,
                bottom: top + row,
            },
            ring,
            ring,
        ),
        ui.dpi,
    );
    // The search box gives way first: it shrinks to SEARCH_MIN before the
    // buttons lose their labels, and the tooltip then carries the command names.
    let room = filter_x - gap - m;
    let row_width = |labels: bool| button_widths(ui, labels).iter().sum::<i32>() + gap * 4;
    let labels = row_width(true) + gap + s(SEARCH_MIN) <= room;
    let search_w = (room - row_width(labels) - gap).clamp(s(SEARCH_MIN), s(SEARCH_MAX));
    let frame = RECT {
        left: filter_x - gap - search_w,
        top,
        right: filter_x - gap,
        bottom: top + row,
    };
    ui.search_frame.set(frame);
    place_search(ui.search, frame, ui.dpi);
    if ui.labels_hidden.replace(!labels) == labels {
        for button in MAIN_BUTTONS {
            InvalidateRect(GetDlgItem(ui.hwnd, button.0), null(), 0);
        }
    }
    SendMessageW(ui.tooltip, TTM_ACTIVATE, !labels as usize, 0);
    let mut x = m;
    for ((id, _, _), width) in MAIN_BUTTONS.iter().zip(button_widths(ui, labels)) {
        MoveWindow(
            GetDlgItem(ui.hwnd, *id),
            x - ring,
            top - ring,
            width + 2 * ring,
            row + 2 * ring,
            1,
        );
        x += width + gap;
    }

    let geometry = split_geometry(ui);
    let (pad_x, pad_y) = (s(PAGE_PAD_X), s(PAGE_PAD_Y));
    let page_h = s(ui.page_height).clamp(geometry.min_page, geometry.max_page);
    let page_top = geometry.page_bottom - page_h;
    let tabs_top = page_top - s(4) - geometry.tabs;
    let list_bottom = tabs_top - geometry.gap;
    let inset = s(LIST_INSET);
    // A split drag repaints the whole window after each layout, so its moves
    // leave the screen alone until then.
    let repaint = ui.splitting.is_none() as i32;
    MoveWindow(
        ui.list,
        m + inset,
        geometry.list_top + inset,
        w - 2 * m - 2 * inset,
        list_bottom - geometry.list_top - 2 * inset,
        repaint,
    );
    fit_last_column(ui);
    // The first tab's label starts where the page text starts.
    let text_x = m + pad_x + loword(SendMessageW(ui.details, EM_GETMARGINS, 0, 0) as usize) as i32;
    let mut first: RECT = zeroed();
    SendMessageW(ui.tabs, TCM_GETITEMRECT, 0, &mut first as *mut _ as isize);
    let tabs_x = text_x - first.left - s(TAB_PAD);
    MoveWindow(
        ui.tabs,
        tabs_x,
        tabs_top,
        w - m - tabs_x,
        geometry.tabs,
        repaint,
    );
    // The page shows whole lines; what is left over below them stays card.
    let card = RECT {
        left: m,
        top: page_top,
        right: w - m,
        bottom: page_top + page_h,
    };
    ui.page_card.set(card);
    let line = line_height(ui.details, ui.details_font).max(1);
    let lines = ((page_h - 2 * pad_y) / line).max(1);
    MoveWindow(
        ui.details,
        m + pad_x,
        page_top + pad_y,
        w - 2 * m - 2 * pad_x,
        lines * line,
        repaint,
    );
    SendMessageW(ui.status, WM_SIZE, 0, 0);
    sync_details_scrollbar(ui);
}

/// Whether the current surface offers a main-window command. Mirrors
/// `create_main_menu` so a hidden item is also refused when something other
/// than the bar reaches it.
fn main_command_visible(mode: UiMode, debug: bool, id: i32) -> bool {
    match id {
        ID_TOOLS => debug,
        ID_DIAGNOSTICS => debug || !mode.is_simple(),
        ID_QUEUE_MANAGER | ID_FOLDER_RULES | ID_SITE_CRAWLER | ID_SYNC_MANAGER | ID_EVENT_LOG
        | ID_JOB_LOG | ID_SITE_LOGINS => !mode.is_simple(),
        _ => true,
    }
}

unsafe fn main_command(ui: &mut MainUi, id: i32, notify_code: u16) {
    // A surface the current mode does not show is refused here as well: an
    // accelerator or a stale message must not open a window the menu hides.
    if !main_command_visible(ui.ui_mode, ui.debug_mode, id) {
        return;
    }
    match id {
        ID_ADD => show_add_dialog(
            ui.hwnd,
            ui.app.clone(),
            clipboard_urls().join("\r\n"),
            false,
        ),
        ID_ANALYZE if ui.snapshot.settings.usage_modes.allows_inspection() => {
            show_add_dialog(ui.hwnd, ui.app.clone(), clipboard_urls().join("\r\n"), true)
        }
        ID_TOOLS if ui.snapshot.settings.usage_modes.allows_inspection() => {
            show_tools_dialog(ui.hwnd, ui.app.clone())
        }
        ID_INSTALL_TOOLS => {
            if let Err(error) = ui.app.dispatch_result(Action::InstallTools {
                request_id: None,
                force_update: false,
                automatic: false,
            }) {
                ui.app.message(
                    format!(
                        "{}: {error:#}",
                        crate::i18n::ui(
                            "Medya desteği kurulumu başlatılamadı",
                            "Media support installation could not be started",
                        )
                    ),
                    true,
                );
            }
        }
        ID_PAUSE_RESUME => pause_resume_selected(ui),
        ID_REMOVE => remove_selected(ui),
        ID_SELECT_ALL => select_all_jobs(ui),
        id if (ID_COLUMN_BASE..ID_COLUMN_BASE + MAIN_COLUMNS.len() as i32).contains(&id) => {
            toggle_column(ui, (id - ID_COLUMN_BASE) as usize)
        }
        id if (ID_SORT_BASE..=ID_SORT_QUEUE).contains(&id) => sort_command(ui, id),
        ID_PAGE_LARGER | ID_PAGE_SMALLER => resize_page(ui, id == ID_PAGE_LARGER),
        ID_OPEN_FOLDER => open_selected_folder(ui),
        ID_OPEN_FILE => open_selected_file(ui),
        ID_SOURCE_REFRESH => begin_source_refresh(ui),
        ID_PAUSE_ALL => dispatch(ui, Action::PauseAll),
        ID_RESUME_ALL => dispatch(ui, Action::ResumeAll),
        ID_CLEAR_COMPLETED => dispatch(ui, Action::ClearCompleted),
        ID_BATCH => show_add_dialog(
            ui.hwnd,
            ui.app.clone(),
            crate::i18n::ui(
                "https://example.com/dosya[001-010].zip",
                "https://example.com/file[001-010].zip",
            )
            .into(),
            false,
        ),
        ID_IMPORT_LIST => import_url_list(ui),
        ID_EXPORT_LIST => export_url_list(ui),
        ID_SPEED_LIMIT => {
            let ids = selected_ids(ui);
            if ids.is_empty() {
                message(
                    ui.hwnd,
                    crate::i18n::ui(
                        "Önce listeden bir veya daha fazla indirme seçin.",
                        "Select one or more downloads in the list first.",
                    ),
                    crate::i18n::ui("Hız sınırı", "Speed limit"),
                    MB_OK | MB_ICONINFORMATION,
                );
            } else {
                let initial = ui
                    .snapshot
                    .jobs
                    .iter()
                    .find(|job| job.id == ids[0])
                    .and_then(|job| job.request.speed_limit_kib)
                    .unwrap_or(0);
                show_speed_limit(ui.hwnd, ui.app.clone(), ids, initial);
            }
        }
        ID_SITE_LOGINS if ui.management_capable => show_site_logins(ui.hwnd, ui.app.clone()),
        ID_RETRY_FAILED => dispatch(ui, Action::RetryFailed),
        ID_MINI_PANEL => open_card(ui.hwnd, ui.app.clone(), CardKind::Panel),
        ID_INSTALL_UPDATE => crate::update::check_now(ui.app.clone()),
        ID_COPY_URL => {
            let urls = selected_ids(ui)
                .iter()
                .filter_map(|id| ui.snapshot.jobs.iter().find(|job| &job.id == id))
                .map(|job| job.request.url.clone())
                .collect::<Vec<_>>();
            let joined = urls.join("\r\n");
            if !urls.is_empty() && set_clipboard_text(&joined) {
                // The clipboard listener must not announce our own copy as a
                // newly found link.
                ui.clipboard_sequence_text = joined;
                set_text(
                    ui.status,
                    crate::i18n::ui(
                        "Adres panoya kopyalandı.",
                        "Address copied to the clipboard.",
                    ),
                );
            }
        }
        ID_REDOWNLOAD => {
            for id in selected_ids(ui) {
                if let Some(job) = ui.snapshot.jobs.iter().find(|job| job.id == id) {
                    let mut request = job.request.idempotency_view();
                    request.request_id = None;
                    request.directory = job.path.parent().map(Path::to_path_buf);
                    dispatch(ui, Action::Add { request });
                }
            }
        }
        ID_RENAME => {
            if let Some(job) = selected_id(ui)
                .and_then(|id| ui.snapshot.jobs.iter().find(|job| job.id == id).cloned())
            {
                show_rename(ui.hwnd, ui.app.clone(), job.id.clone(), job.name.clone());
            }
        }
        ID_MOVE_TOP | ID_MOVE_BOTTOM => {
            let ids = selected_ids(ui);
            if !ids.is_empty() {
                dispatch(
                    ui,
                    Action::Reorder {
                        ids,
                        top: id == ID_MOVE_TOP,
                    },
                );
            }
        }
        ID_START_NOW => {
            for id in selected_ids(ui) {
                dispatch(ui, Action::StartNow { id });
            }
        }
        ID_FINISH_RECORDING => {
            let ids: Vec<String> = selected_ids(ui)
                .into_iter()
                .filter(|id| {
                    ui.snapshot
                        .jobs
                        .iter()
                        .any(|job| &job.id == id && recording_live(job))
                })
                .collect();
            for id in ids {
                dispatch(ui, Action::FinishRecording { id });
            }
        }
        ID_OPEN_WHEN_DONE => {
            if let Some(job) = selected_id(ui)
                .and_then(|id| ui.snapshot.jobs.iter().find(|job| job.id == id).cloned())
            {
                dispatch(
                    ui,
                    Action::SetOpenWhenDone {
                        id: job.id.clone(),
                        value: !job.open_when_done,
                    },
                );
            }
        }
        id if (ID_QUEUE_BASE..ID_QUEUE_BASE + 64).contains(&id) => {
            let index = (id - ID_QUEUE_BASE) as usize;
            if let Some(queue) = ui.snapshot.settings.queues.get(index) {
                let ids = selected_ids(ui);
                if !ids.is_empty() {
                    dispatch(
                        ui,
                        Action::MoveToQueue {
                            ids,
                            queue_id: queue.id.clone(),
                        },
                    );
                }
            }
        }
        ID_TRAY_ADD => {
            show_main(ui);
            show_add_dialog(ui.hwnd, ui.app.clone(), String::new(), false);
        }
        ID_TRAY_CLIPBOARD => show_add_dialog(
            ui.hwnd,
            ui.app.clone(),
            clipboard_urls().join("\r\n"),
            false,
        ),
        ID_TRAY_SPEED_UNLIMITED | ID_TRAY_SPEED_1M | ID_TRAY_SPEED_512K => {
            let mut settings = ui.app.snapshot().settings;
            settings.speed_limit_kib = match id {
                ID_TRAY_SPEED_1M => 1024,
                ID_TRAY_SPEED_512K => 512,
                _ => 0,
            };
            if let Err(error) = ui.app.update_settings_quiet(settings) {
                ui.app.message(
                    format!(
                        "{}: {error:#}",
                        crate::i18n::ui(
                            "Hız sınırı kaydedilemedi",
                            "The speed limit could not be saved",
                        )
                    ),
                    true,
                );
            }
        }
        ID_TRAY_SPEED_CUSTOM => {
            let current = ui.app.snapshot().settings.speed_limit_kib;
            show_speed_limit(ui.hwnd, ui.app.clone(), Vec::new(), current);
        }
        ID_TRAY_SHUTDOWN => {
            let snapshot = ui.app.snapshot();
            if let Some(mut queue) = snapshot
                .settings
                .queues
                .iter()
                .find(|queue| queue.id == crate::model::DEFAULT_QUEUE_ID)
                .cloned()
            {
                queue.completion =
                    if matches!(queue.completion, CompletionAction::ShutdownComputer { .. }) {
                        CompletionAction::None
                    } else {
                        CompletionAction::ShutdownComputer {
                            countdown_seconds: 60,
                        }
                    };
                dispatch(ui, Action::UpdateQueuePolicy { queue });
            }
        }
        ID_TRAY_FOLDER => {
            let folder = ui.snapshot.settings.download_dir.clone();
            open_folder(&folder);
        }
        ID_TRAY_QUIET => {
            ui.quiet_until = if ui.quiet_until.is_some_and(|until| until > Instant::now()) {
                None
            } else {
                Some(Instant::now() + Duration::from_secs(3600))
            };
        }
        ID_SETTINGS => {
            // Settings save synchronously commits through the actor, while the painted main
            // snapshot is normally refreshed on a timer. Opening the next modal must read the
            // committed snapshot now rather than resurrecting that stale timer snapshot.
            let snapshot = ui.app.snapshot();
            ui.snapshot = snapshot.clone();
            show_settings_dialog(ui.hwnd, ui.app.clone(), snapshot.settings);
        }
        ID_QUEUE_MANAGER if ui.management_capable => {
            show_queue_manager(ui.hwnd, ui.app.clone(), selected_id(ui))
        }
        ID_EVENT_LOG => show_event_log(ui.hwnd, ui.app.clone()),
        ID_JOB_LOG => show_selected_job_log(ui),
        ID_UPDATE_CHECK => crate::update::check_now(ui.app.clone()),
        ID_FOLDER_RULES if ui.management_capable && ui.snapshot.settings.usage_modes.file => {
            show_rule_editor(ui.hwnd, ui.app.clone())
        }
        ID_SITE_CRAWLER if ui.management_capable && ui.snapshot.settings.usage_modes.file => {
            show_crawler(ui.hwnd, ui.app.clone())
        }
        ID_SYNC_MANAGER if ui.management_capable && ui.snapshot.settings.usage_modes.file => {
            show_sync_manager(ui.hwnd, ui.app.clone())
        }
        ID_BROWSER_SETUP => dispatch(ui, Action::BrowserSetup),
        ID_DIAGNOSTICS => dispatch(ui, Action::ExportDiagnostics),
        ID_EXIT => exit_app(ui),
        ID_SEARCH if notify_code as u32 == EN_CHANGE => refresh(ui, true),
        ID_SEARCH
            if modern()
                && (notify_code as u32 == EN_SETFOCUS || notify_code as u32 == EN_KILLFOCUS) =>
        {
            // The frame's bottom line shows the focus.
            InvalidateRect(ui.hwnd, &ui.search_frame.get(), 1);
        }
        // Modern: Escape in the search box clears it; the dialog manager turns
        // the key into IDCANCEL.
        IDCANCEL if modern() && GetFocus() == ui.search => {
            set_text(ui.search, "");
            refresh(ui, true);
        }
        ID_FILTER if notify_code as u32 == CBN_SELCHANGE => {
            ui.filter_value = FILTER_VALUES
                .get(combo_index(ui.filter).max(0) as usize)
                .copied()
                .unwrap_or(Filter::All);
            refresh(ui, true);
        }
        1401 => {
            message(
                ui.hwnd,
                crate::i18n::ui(
                    "Ctrl+N  Yeni indirme\nCtrl+Shift+N  Video indir\nCtrl+V  Panodaki URL'leri ekle\nCtrl+F  Arama\nCtrl+A  Tümünü seç\nDelete  Seçilenleri kaldır\nF5  Yenile\nEnter  Dosyayı aç\nBoşluk  Duraklat / sürdür\nAlt+Home / Alt+End  En üste / en alta taşı\nCtrl+Shift+D  Panodaki bağlantıyı her yerden ekle",
                    "Ctrl+N  New download\nCtrl+Shift+N  Download video\nCtrl+V  Add URLs from the clipboard\nCtrl+F  Search\nCtrl+A  Select all\nDelete  Remove selected\nF5  Refresh\nEnter  Open file\nSpace  Pause / resume\nAlt+Home / Alt+End  Move to top / bottom\nCtrl+Shift+D  Add the clipboard link from anywhere",
                ),
                crate::i18n::ui("Klavye kısayolları", "Keyboard shortcuts"),
                MB_OK | MB_ICONINFORMATION,
            );
        }
        1402 => show_about(ui),
        ID_SHOW_TOUR => show_tour(ui, true),
        1403 if GetFocus() == ui.search => {
            SendMessageW(ui.search, WM_PASTE, 0, 0);
        }
        1403 => {
            let urls = clipboard_urls();
            if urls.is_empty() {
                message(
                    ui.hwnd,
                    crate::i18n::ui(
                        "Panoda geçerli bir HTTP/HTTPS bağlantısı yok.",
                        "The clipboard does not contain a valid HTTP/HTTPS link.",
                    ),
                    crate::i18n::ui("Panodan ekle", "Add from clipboard"),
                    MB_OK | MB_ICONINFORMATION,
                );
            } else {
                show_add_dialog(ui.hwnd, ui.app.clone(), urls.join("\r\n"), false);
            }
        }
        1404 => {
            SetFocus(ui.search);
            SendMessageW(ui.search, EM_SETSEL, 0, -1);
        }
        1405 => refresh(ui, true),
        ID_TRAY_SHOW => show_main(ui),
        ID_TRAY_PAUSE => dispatch(ui, Action::PauseAll),
        ID_TRAY_RESUME => dispatch(ui, Action::ResumeAll),
        _ => {}
    }
}

/// Age after which the media toolchain is refreshed at startup.
const TOOLCHAIN_REFRESH_DAYS: i64 = 7;

/// Repaints the progress cells of the processing rows on screen: their bars move while
/// nothing about the job changes.
unsafe fn sweep_processing_rows(ui: &MainUi) {
    let top = SendMessageW(ui.list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
    let page = SendMessageW(ui.list, LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize + 1;
    for row in top..(top + page).min(ui.visible_ids.len()) {
        let id = &ui.visible_ids[row];
        if !ui
            .snapshot
            .jobs
            .iter()
            .any(|job| &job.id == id && job.state == JobState::Processing)
        {
            continue;
        }
        let mut cell = RECT {
            left: LVIR_BOUNDS as i32,
            top: 2,
            right: 0,
            bottom: 0,
        };
        if SendMessageW(
            ui.list,
            LVM_GETSUBITEMRECT,
            row,
            &mut cell as *mut _ as isize,
        ) != 0
        {
            InvalidateRect(ui.list, &cell, 0);
        }
    }
}

/// "SSDownload 1.5.1 - 2 indiriliyor · 5,2 MB/sn" in the title and the tray tooltip,
/// plus a progress bar on the tray icon; each is rewritten only when it changes.
unsafe fn update_title_and_tray(ui: &mut MainUi) {
    let running = ui
        .snapshot
        .jobs
        .iter()
        .filter(|job| {
            matches!(
                job.state,
                JobState::Downloading | JobState::Processing | JobState::Connecting
            )
        })
        .collect::<Vec<_>>();
    let speed: u64 = running.iter().map(|job| job.speed).sum();
    let version = env!("CARGO_PKG_VERSION");
    let update = crate::update::available_version()
        .filter(|candidate| crate::update::is_newer(version, candidate))
        .map(|candidate| {
            crate::i18n::ui_format!(
                " · Güncelleme var ({candidate})",
                " · Update available ({candidate})",
                candidate = candidate
            )
        })
        .unwrap_or_default();
    let summary = if running.is_empty() {
        crate::i18n::ui("İndirme Yöneticisi", "Download Manager").to_string()
    } else {
        crate::i18n::ui_format!(
            "{0} indiriliyor · {1}",
            "{0} downloading · {1}",
            running.len(),
            format_speed(speed)
        )
    };
    let title = format!("SSDownload {version} - {summary}{update}");
    if title != ui.title_text {
        SetWindowTextW(ui.hwnd, wide(&title).as_ptr());
        ui.title_text = title;
    }
    if !ui.tray_added {
        return;
    }
    // A job that is processing has its whole size already: with only such jobs, a percentage
    // would read as finished.
    let known = !running.iter().all(|job| job.state == JobState::Processing)
        && running
            .iter()
            .all(|job| job.total.is_some_and(|total| total > 0));
    let fraction = if running.is_empty() || !known {
        None
    } else {
        let total: u64 = running.iter().map(|job| job.total.unwrap_or(0)).sum();
        let done: u64 = running
            .iter()
            .map(|job| job.downloaded.min(job.total.unwrap_or(0)))
            .sum();
        Some(done as f64 / total.max(1) as f64)
    };
    let tip = if running.is_empty() {
        "SSDownload".to_string()
    } else {
        match fraction {
            Some(value) => format!("SSDownload · {summary} · %{}", (value * 100.0) as u32),
            None => format!("SSDownload · {summary}"),
        }
    };
    let bucket = fraction.map(|value| (value * 20.0) as i32).unwrap_or(-1);
    let key = format!("{tip}|{bucket}|{}", running.is_empty());
    if key == ui.tray_key {
        return;
    }
    ui.tray_key = key;
    let icon = if running.is_empty() {
        ui.icon
    } else {
        icon_with_progress(ui.icon, fraction.unwrap_or(0.0), fraction.is_none())
    };
    let mut data: NOTIFYICONDATAW = zeroed();
    data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = ui.hwnd;
    data.uID = TRAY_ID;
    data.uFlags = NIF_TIP | NIF_ICON | NIF_SHOWTIP;
    data.hIcon = icon;
    copy_wide(&mut data.szTip, &tip);
    Shell_NotifyIconW(NIM_MODIFY, &data);
    if !ui.tray_icon.is_null() {
        DestroyIcon(ui.tray_icon);
    }
    ui.tray_icon = if icon == ui.icon { null_mut() } else { icon };
}

/// The application icon at tray size with a progress bar along its bottom edge.
unsafe fn icon_with_progress(base: HICON, fraction: f64, indeterminate: bool) -> HICON {
    let size = GetSystemMetrics(SM_CXSMICON).max(16);
    let scaled = CopyImage(base as HANDLE, IMAGE_ICON, size, size, 0) as HICON;
    let source = if scaled.is_null() { base } else { scaled };
    let mut info: ICONINFO = zeroed();
    if GetIconInfo(source, &mut info) == 0 {
        if !scaled.is_null() {
            DestroyIcon(scaled);
        }
        return base;
    }
    let dc = GetDC(null_mut());
    let mut header: BITMAPINFO = zeroed();
    header.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    header.bmiHeader.biWidth = size;
    header.bmiHeader.biHeight = -size;
    header.bmiHeader.biPlanes = 1;
    header.bmiHeader.biBitCount = 32;
    header.bmiHeader.biCompression = BI_RGB;
    let mut pixels = vec![0u32; (size * size) as usize];
    let read = GetDIBits(
        dc,
        info.hbmColor,
        0,
        size as u32,
        pixels.as_mut_ptr().cast(),
        &mut header,
        DIB_RGB_COLORS,
    );
    if read == 0 {
        ReleaseDC(null_mut(), dc);
        DeleteObject(info.hbmColor as HGDIOBJ);
        DeleteObject(info.hbmMask as HGDIOBJ);
        if !scaled.is_null() {
            DestroyIcon(scaled);
        }
        return base;
    }
    // An icon without alpha takes full opacity where it has colour.
    if pixels.iter().all(|pixel| pixel >> 24 == 0) {
        for pixel in &mut pixels {
            if *pixel & 0x00ff_ffff != 0 {
                *pixel |= 0xff00_0000;
            }
        }
    }
    let bar = (size / 5).max(3);
    let filled = if indeterminate {
        size
    } else {
        ((size as f64) * fraction.clamp(0.0, 1.0)).round() as i32
    };
    for y in size - bar..size {
        for x in 0..size {
            let colour = if x < filled { 0xff00_71e3 } else { 0xff3a_3a3c };
            pixels[(y * size + x) as usize] = colour;
        }
    }
    let colour_bitmap = CreateDIBSection(dc, &header, DIB_RGB_COLORS, null_mut(), null_mut(), 0);
    ReleaseDC(null_mut(), dc);
    let result = if colour_bitmap.is_null() {
        base
    } else {
        let memory = CreateCompatibleDC(null_mut());
        SetDIBits(
            memory,
            colour_bitmap,
            0,
            size as u32,
            pixels.as_ptr().cast(),
            &header,
            DIB_RGB_COLORS,
        );
        DeleteDC(memory);
        let mask_bits = vec![0u8; ((size + 15) / 16 * 2 * size) as usize];
        let mask = CreateBitmap(size, size, 1, 1, mask_bits.as_ptr().cast());
        let icon_info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: colour_bitmap,
        };
        let icon = CreateIconIndirect(&icon_info);
        DeleteObject(mask as HGDIOBJ);
        DeleteObject(colour_bitmap as HGDIOBJ);
        if icon.is_null() {
            base
        } else {
            icon
        }
    };
    DeleteObject(info.hbmColor as HGDIOBJ);
    DeleteObject(info.hbmMask as HGDIOBJ);
    if !scaled.is_null() {
        DestroyIcon(scaled);
    }
    result
}

/// Ctrl+Shift+D follows `Settings.global_hotkey`; a key another program owns is skipped.
unsafe fn sync_hotkey(ui: &mut MainUi) {
    let wanted = ui.snapshot.settings.global_hotkey;
    if wanted == ui.hotkey_registered || (wanted && ui.hotkey_failed) {
        return;
    }
    if wanted {
        ui.hotkey_registered = RegisterHotKey(
            ui.hwnd,
            HOTKEY_ADD,
            MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
            b'D' as u32,
        ) != 0;
        // A refusal is not retried every tick: the key stays with its owner.
        ui.hotkey_failed = !ui.hotkey_registered;
    } else {
        UnregisterHotKey(ui.hwnd, HOTKEY_ADD);
        ui.hotkey_registered = false;
    }
}

/// Filter entries carry their counts ("Video (3)"); rewritten only when a count changes.
unsafe fn update_filter_labels(ui: &mut MainUi) {
    let counts = FILTER_VALUES
        .iter()
        .map(|filter| {
            ui.snapshot
                .jobs
                .iter()
                .filter(|job| matches_filter(job, *filter))
                .count()
        })
        .collect::<Vec<_>>();
    // Rebuilding the entries would close a dropdown the user has open; the next
    // tick tries again because the counts are not recorded yet.
    if counts == ui.filter_counts || SendMessageW(ui.filter, CB_GETDROPPEDSTATE, 0, 0) != 0 {
        return;
    }
    ui.filter_counts = counts.clone();
    let selected = combo_index(ui.filter);
    SendMessageW(ui.filter, CB_RESETCONTENT, 0, 0);
    for ((tr, en), count) in MAIN_FILTERS.iter().zip(counts) {
        combo_add(ui.filter, &format!("{} ({count})", crate::i18n::ui(tr, en)));
    }
    combo_select(ui.filter, selected.max(0));
}

/// The saved main window placement when it is still on a monitor.
unsafe fn saved_placement(settings: &Settings) -> Option<[i32; 5]> {
    let saved @ [left, top, right, bottom, _] = settings.window_placement?;
    let rect = RECT {
        left,
        top,
        right,
        bottom,
    };
    (right - left >= 400
        && bottom - top >= 300
        && !MonitorFromRect(&rect, MONITOR_DEFAULTTONULL).is_null())
    .then_some(saved)
}

/// A saved placement as `SetWindowPlacement` takes it. The rectangle is the one
/// `GetWindowPlacement` reported when it was saved, in workspace coordinates (relative to the
/// work area, so a taskbar on the left or the top does not shift it), which the system converts.
fn placement_for(saved: [i32; 5]) -> WINDOWPLACEMENT {
    let [left, top, right, bottom, maximized] = saved;
    WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        flags: 0,
        showCmd: if maximized != 0 {
            SW_SHOWMAXIMIZED
        } else {
            SW_SHOWNORMAL
        } as u32,
        ptMinPosition: POINT { x: -1, y: -1 },
        ptMaxPosition: POINT { x: -1, y: -1 },
        rcNormalPosition: RECT {
            left,
            top,
            right,
            bottom,
        },
    }
}

/// Shows the window. The first show applies the saved placement, maximized or not, and later
/// shows keep the window as it is.
unsafe fn show_window(hwnd: HWND, first_show: &std::cell::Cell<Option<[i32; 5]>>) {
    if let Some(saved) = first_show.take() {
        if SetWindowPlacement(hwnd, &placement_for(saved)) != 0 {
            return;
        }
    }
    ShowWindow(hwnd, SW_SHOW);
}

/// Notes that the window has been shown. Every show of a hidden window carries `SWP_SHOWWINDOW`
/// in `WM_WINDOWPOSCHANGED`, whichever show command is used.
unsafe fn track_shown(shown: &std::cell::Cell<bool>, lparam: LPARAM) {
    if (*(lparam as *const WINDOWPOS)).flags & SWP_SHOWWINDOW != 0 {
        shown.set(true);
    }
}

/// The placement of `hwnd` as it is saved, `None` while `shown` is false: a window that was never
/// shown reports where it was created, which is not where the user last had it.
unsafe fn placement_to_save(hwnd: HWND, shown: bool) -> Option<[i32; 5]> {
    if !shown {
        return None;
    }
    let mut placement: WINDOWPLACEMENT = zeroed();
    placement.length = size_of::<WINDOWPLACEMENT>() as u32;
    if GetWindowPlacement(hwnd, &mut placement) == 0 {
        return None;
    }
    let rect = placement.rcNormalPosition;
    Some([
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        // A minimized window remembers that it comes back maximized.
        i32::from(
            placement.showCmd == SW_SHOWMAXIMIZED as u32
                || placement.flags & WPF_RESTORETOMAXIMIZED != 0,
        ),
    ])
}

unsafe fn save_placement(ui: &MainUi) {
    let Some(value) = placement_to_save(ui.hwnd, ui.shown.get()) else {
        return;
    };
    let mut settings = ui.app.snapshot().settings;
    if settings.window_placement != Some(value) {
        settings.window_placement = Some(value);
        let _ = ui.app.update_settings_quiet(settings);
    }
}

/// Three short screens after the first start: the list, adding downloads, the tray.
/// The first-run tour; `replay` (Yardım menu) shows it even after it was seen.
unsafe fn show_tour(ui: &mut MainUi, replay: bool) {
    let snapshot = ui.app.snapshot();
    if snapshot.settings.tour_seen && !replay {
        return;
    }
    let steps = [
        crate::i18n::ui(
            "Burası indirme listesi. Satıra çift tıklayınca dosya açılır; sağ tık menüsünde duraklatma, öne alma, adres kopyalama ve daha fazlası var. Satırları sürükleyerek sırayı değiştirebilirsin.",
            "This is the download list. Double-click a row to open the file; the right-click menu has pause, move up, copy address and more. Drag rows to change their order.",
        ),
        crate::i18n::ui(
            "Yeni indirme için Ctrl+N'ye bas ya da bir bağlantıyı pencereye sürükle. Uygulama arka plandayken bile Ctrl+Shift+D panodaki bağlantıyı ekler. Tarayıcıda videonun üstündeki SSDownload düğmesi kaliteyi seçtirir.",
            "Press Ctrl+N for a new download or drop a link on the window. Even in the background, Ctrl+Shift+D adds the clipboard's link. In the browser, the SSDownload button over a video lets you pick the quality.",
        ),
        crate::i18n::ui(
            "Sağ alttaki simgeye sağ tıkla: hız sınırı, bitince kapatma, sessiz mod ve mini panel oradadır. Ayarların Ağ ve Davranış sekmeleri proxy, uyku engeli ve bildirimleri yönetir.",
            "Right-click the icon at the bottom right: speed limit, shut down when done, quiet mode and the mini panel live there. The Network and Behaviour settings tabs manage proxy, sleep prevention and notifications.",
        ),
    ];
    for (index, body) in steps.iter().enumerate() {
        let last = index + 1 == steps.len();
        let buttons: Vec<(i32, &'static str)> = if last {
            vec![(IDOK, crate::i18n::ui("Başla", "Start"))]
        } else {
            vec![
                (IDOK, crate::i18n::ui("İleri", "Next")),
                (IDCANCEL, crate::i18n::ui("Atla", "Skip")),
            ]
        };
        let title = crate::i18n::ui_format!(
            "SSDownload turu ({0}/{1})",
            "SSDownload tour ({0}/{1})",
            index + 1,
            steps.len()
        );
        let answer = run_alert_buttons(ui.hwnd, body, &title, MB_ICONINFORMATION, Some(&buttons))
            .unwrap_or(IDCANCEL);
        if answer != IDOK {
            break;
        }
    }
    if !snapshot.settings.tour_seen {
        let mut settings = ui.app.snapshot().settings;
        settings.tour_seen = true;
        let _ = ui.app.update_settings_quiet(settings);
    }
}

const ABOUT_COPY: i32 = 100;
const ABOUT_NOTES: i32 = 101;
const ABOUT_LICENSES: i32 = 102;
/// OK, the plain close, is the fourth button and stays the default.
const ABOUT_FLAGS: MESSAGEBOX_STYLE = MB_ICONINFORMATION | MB_DEFBUTTON4;

/// The About box's buttons, left to right. Every one of them closes the box
/// (Copy, Release notes and Licenses act once it is closed), so OK, which only
/// closes it, is rightmost.
fn about_buttons() -> [(i32, &'static str); 4] {
    [
        (ABOUT_COPY, crate::i18n::ui("Kopyala", "Copy")),
        (
            ABOUT_NOTES,
            crate::i18n::ui("Sürüm notları", "Release notes"),
        ),
        (ABOUT_LICENSES, crate::i18n::ui("Lisanslar", "Licenses")),
        (IDOK, crate::i18n::ui("Tamam", "OK")),
    ]
}

/// The third-party notices of this version in the repository.
fn licenses_url() -> String {
    format!(
        "https://github.com/isolmaz/SSDownload/blob/v{}/THIRD-PARTY-NOTICES.txt",
        env!("CARGO_PKG_VERSION")
    )
}

/// The page an About button opens, `None` for the buttons that open none.
fn about_link(button: i32) -> Option<String> {
    match button {
        ABOUT_NOTES => Some("https://ssdownload.isolmaz.com/changelog.html".to_string()),
        ABOUT_LICENSES => Some(licenses_url()),
        _ => None,
    }
}

/// What the About box says: SSDownload's version and description only.
fn about_text() -> String {
    format!(
        "SSDownload {}\n{}\n\n{}",
        env!("CARGO_PKG_VERSION"),
        crate::i18n::ui(
            "Windows için dosya ve medya indirme yöneticisi.",
            "File and media download manager for Windows.",
        ),
        crate::i18n::ui(
            "DRM korumalı içerikler desteklenmez.",
            "DRM-protected content is not supported.",
        ),
    )
}

/// About: version, description, copy, release notes and licenses.
unsafe fn show_about(ui: &MainUi) {
    let body = about_text();
    match run_alert_buttons(
        ui.hwnd,
        &body,
        crate::i18n::ui("SSDownload hakkında", "About SSDownload"),
        ABOUT_FLAGS,
        Some(&about_buttons()),
    ) {
        Some(ABOUT_COPY) => {
            set_clipboard_text(&body);
        }
        Some(choice) => {
            if let Some(url) = about_link(choice) {
                ShellExecuteW(
                    ui.hwnd,
                    wide("open").as_ptr(),
                    wide(&url).as_ptr(),
                    null(),
                    null(),
                    SW_SHOWNORMAL,
                );
            }
        }
        None => {}
    }
}

/// Largest URL list read by "Listeyi içe aktar".
const MAX_IMPORT_BYTES: u64 = 8 * 1024 * 1024;

/// The common open/save file dialog for plain-text URL lists.
unsafe fn text_file_dialog(owner: HWND, save: bool, default_name: &str) -> Option<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, GetSaveFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut buffer = vec![0u16; 32768];
    for (index, unit) in default_name.encode_utf16().take(260).enumerate() {
        buffer[index] = unit;
    }
    let filter: Vec<u16> = crate::i18n::ui(
        "Metin dosyaları (*.txt)|*.txt|Tüm dosyalar (*.*)|*.*|",
        "Text files (*.txt)|*.txt|All files (*.*)|*.*|",
    )
    .encode_utf16()
    .map(|unit| if unit == u16::from(b'|') { 0 } else { unit })
    .chain(Some(0))
    .collect();
    let extension = wide("txt");
    let mut dialog: OPENFILENAMEW = zeroed();
    dialog.lStructSize = size_of::<OPENFILENAMEW>() as u32;
    dialog.hwndOwner = owner;
    dialog.lpstrFilter = filter.as_ptr();
    dialog.lpstrFile = buffer.as_mut_ptr();
    dialog.nMaxFile = buffer.len() as u32;
    dialog.lpstrDefExt = extension.as_ptr();
    dialog.Flags = OFN_EXPLORER
        | OFN_NOCHANGEDIR
        | OFN_PATHMUSTEXIST
        | if save {
            OFN_OVERWRITEPROMPT
        } else {
            OFN_FILEMUSTEXIST
        };
    let accepted = if save {
        GetSaveFileNameW(&mut dialog)
    } else {
        GetOpenFileNameW(&mut dialog)
    };
    if accepted == 0 {
        return None;
    }
    let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(0);
    Some(PathBuf::from(String::from_utf16_lossy(&buffer[..length])))
}

/// Reads a text file of addresses (one per line; batch ranges allowed) and opens the
/// new-download dialog with them, so duplicates and options are confirmed as usual.
unsafe fn import_url_list(ui: &MainUi) {
    let Some(path) = text_file_dialog(ui.hwnd, false, "") else {
        return;
    };
    let read = std::fs::metadata(&path)
        .map_err(anyhow::Error::from)
        .and_then(|meta| {
            if meta.len() > MAX_IMPORT_BYTES {
                bail!(
                    "{}",
                    crate::i18n::ui(
                        "Liste dosyası 8 MiB sınırını aşıyor.",
                        "The list file exceeds the 8 MiB limit.",
                    )
                );
            }
            Ok(std::fs::read(&path)?)
        });
    let bytes = match read {
        Ok(bytes) => bytes,
        Err(error) => {
            message(
                ui.hwnd,
                &format!("{error:#}"),
                crate::i18n::ui("Listeyi içe aktar", "Import list"),
                MB_OK | MB_ICONERROR,
            );
            return;
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let lines = text
        .lines()
        .map(|line| line.trim().trim_start_matches('\u{feff}'))
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            lower.starts_with("http://")
                || lower.starts_with("https://")
                || lower.starts_with("ftp://")
        })
        .collect::<Vec<_>>();
    if lines.is_empty() {
        message(
            ui.hwnd,
            crate::i18n::ui(
                "Dosyada HTTP, HTTPS veya FTP adresi bulunamadı.",
                "The file contains no HTTP, HTTPS or FTP address.",
            ),
            crate::i18n::ui("Listeyi içe aktar", "Import list"),
            MB_OK | MB_ICONINFORMATION,
        );
        return;
    }
    show_add_dialog(ui.hwnd, ui.app.clone(), lines.join("\r\n"), false);
}

/// Writes the addresses of the selected downloads (all of them when nothing is
/// selected) to a UTF-8 text file, one per line.
unsafe fn export_url_list(ui: &MainUi) {
    let selected = selected_ids(ui);
    let urls = ui
        .snapshot
        .jobs
        .iter()
        .filter(|job| selected.is_empty() || selected.contains(&job.id))
        .map(|job| job.request.url.clone())
        .collect::<Vec<_>>();
    if urls.is_empty() {
        message(
            ui.hwnd,
            crate::i18n::ui(
                "Dışa aktarılacak indirme yok.",
                "There are no downloads to export.",
            ),
            crate::i18n::ui("Listeyi dışa aktar", "Export list"),
            MB_OK | MB_ICONINFORMATION,
        );
        return;
    }
    let Some(path) = text_file_dialog(
        ui.hwnd,
        true,
        crate::i18n::ui("ssdownload-liste.txt", "ssdownload-list.txt"),
    ) else {
        return;
    };
    let mut body = urls.join("\r\n");
    body.push_str("\r\n");
    if let Err(error) = std::fs::write(&path, body) {
        message(
            ui.hwnd,
            &format!("{error:#}"),
            crate::i18n::ui("Listeyi dışa aktar", "Export list"),
            MB_OK | MB_ICONERROR,
        );
        return;
    }
    set_text(ui.status, &addresses_exported_text(urls.len(), &path));
}

/// What the status line says after the list of `count` addresses was written to `path`.
fn addresses_exported_text(count: usize, path: &Path) -> String {
    if count == 1 {
        crate::i18n::ui_format!(
            "1 adres dışa aktarıldı: {0}",
            "1 address exported: {0}",
            path.display()
        )
    } else {
        crate::i18n::ui_format!(
            "{0} adres dışa aktarıldı: {1}",
            "{0} addresses exported: {1}",
            count,
            path.display()
        )
    }
}

/// The taskbar button's progress (ITaskbarList3 through its raw vtable).
struct Taskbar {
    list: *mut c_void,
    state: u32,
    permille: u64,
}
const TBPF_NOPROGRESS: u32 = 0;
const TBPF_INDETERMINATE: u32 = 1;
const TBPF_NORMAL: u32 = 2;

impl Taskbar {
    unsafe fn create() -> Option<Self> {
        use windows_sys::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
        const CLSID_TASKBAR_LIST: windows_sys::core::GUID =
            windows_sys::core::GUID::from_u128(0x56fdf344_fd6d_11d0_958a_006097c9a090);
        const IID_TASKBAR_LIST3: windows_sys::core::GUID =
            windows_sys::core::GUID::from_u128(0xea1afb91_9e28_4b86_90e9_9e9f8a5eefaf);
        let mut list: *mut c_void = null_mut();
        if CoCreateInstance(
            &CLSID_TASKBAR_LIST,
            null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_TASKBAR_LIST3,
            &mut list,
        ) != 0
            || list.is_null()
        {
            return None;
        }
        let taskbar = Self {
            list,
            state: u32::MAX,
            permille: u64::MAX,
        };
        let init: unsafe extern "system" fn(*mut c_void) -> i32 =
            std::mem::transmute(taskbar.method(3));
        if init(list) != 0 {
            return None;
        }
        Some(taskbar)
    }

    unsafe fn method(&self, index: usize) -> *const c_void {
        let vtable = *(self.list as *const *const *const c_void);
        *vtable.add(index)
    }

    unsafe fn show(&mut self, hwnd: HWND, state: u32, permille: u64) {
        if state == self.state && permille == self.permille {
            return;
        }
        let set_state: unsafe extern "system" fn(*mut c_void, HWND, u32) -> i32 =
            std::mem::transmute(self.method(10));
        set_state(self.list, hwnd, state);
        if state == TBPF_NORMAL {
            let set_value: unsafe extern "system" fn(*mut c_void, HWND, u64, u64) -> i32 =
                std::mem::transmute(self.method(9));
            set_value(self.list, hwnd, permille, 1000);
        }
        self.state = state;
        self.permille = permille;
    }
}
impl Drop for Taskbar {
    fn drop(&mut self) {
        unsafe {
            let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(self.method(2));
            release(self.list);
        }
    }
}

/// Aggregate progress of the running downloads on the taskbar button: normal with
/// the byte ratio when every running job knows its size, indeterminate otherwise,
/// and nothing while no download runs.
unsafe fn update_taskbar_progress(ui: &mut MainUi) {
    if ui.taskbar.is_none() {
        ui.taskbar = Taskbar::create();
    }
    let hwnd = ui.hwnd;
    let running = ui
        .snapshot
        .jobs
        .iter()
        .filter(|job| matches!(job.state, JobState::Downloading | JobState::Processing))
        .collect::<Vec<_>>();
    let (state, permille) = if running.is_empty() {
        (TBPF_NOPROGRESS, 0)
    } else if !running.iter().all(|job| job.state == JobState::Processing)
        && running
            .iter()
            .all(|job| job.total.is_some_and(|total| total > 0))
    {
        let total = running
            .iter()
            .map(|job| job.total.unwrap_or(0))
            .sum::<u64>();
        let done = running
            .iter()
            .map(|job| job.downloaded.min(job.total.unwrap_or(0)))
            .sum::<u64>();
        (
            TBPF_NORMAL,
            (done as u128 * 1000 / total.max(1) as u128) as u64,
        )
    } else {
        (TBPF_INDETERMINATE, 0)
    };
    if let Some(taskbar) = ui.taskbar.as_mut() {
        taskbar.show(hwnd, state, permille);
    }
}

/// How often one background notice may speak: the balloon follows the work, it
/// does not narrate every tick of it.
const NOTICE_INTERVAL: Duration = Duration::from_secs(3);
/// Bottom-right title of the dependency install and of an update.
const NOTICE_TITLE: &str = "SSDownload";
const UPDATE_NOTICE_TITLE: &str = "SSDownload güncellemesi";

/// What one bottom-right progress notice has already told the user. The
/// refresh tick runs several times a second, so the work behind it is compared
/// against this instead of being announced again on every repaint.
#[derive(Default)]
struct ProgressNotice {
    /// True while the work runs: the opening and the closing balloon both hang
    /// on this edge, and the closing one has to know it follows the opening.
    active: bool,
    /// Phase text of the last balloon.
    message: String,
    /// Whole percent of the last balloon, when the work reported a length.
    percent: Option<u32>,
    /// When the last balloon was sent.
    sent: Option<Instant>,
}

impl ProgressNotice {
    /// Whether a step is worth a balloon: the phase changed or the whole
    /// percent moved by five, and never closer than the notice interval.
    fn due(&self, message: &str, percent: Option<u32>, now: Instant) -> bool {
        let moved = message != self.message
            || match (percent, self.percent) {
                (Some(current), Some(last)) => current.abs_diff(last) >= 5,
                (None, None) => false,
                _ => true,
            };
        moved
            && self
                .sent
                .is_none_or(|sent| now.duration_since(sent) >= NOTICE_INTERVAL)
    }
    fn shown(&mut self, message: &str, percent: Option<u32>, now: Instant) {
        self.message.clear();
        self.message.push_str(message);
        self.percent = percent;
        self.sent = Some(now);
    }
    fn idle(&mut self) {
        self.active = false;
        self.message.clear();
        self.percent = None;
        self.sent = None;
    }
}

/// One balloon body: the phase text and, when the work can measure itself, the
/// whole percent.
fn notice_body(message: &str, percent: Option<u32>) -> String {
    match (percent, message.is_empty()) {
        (Some(percent), false) => format!("{message} · %{percent}"),
        (Some(percent), true) => format!("%{percent}"),
        (None, _) => message.to_string(),
    }
}

/// What the user owns in a text the application shows: the folder of the profile, the download
/// folder and the folders of the folder rules. The filter of the program names leaves these as
/// they are.
fn profile_text(profile: &Path, settings: &Settings) -> OwnText {
    let mut own = OwnText::profile(profile);
    own.strings
        .push(settings.download_dir.display().to_string());
    own.strings.extend(
        settings
            .folder_rules
            .iter()
            .map(|rule| rule.destination.display().to_string()),
    );
    own
}

/// What the user owns in text about `job`: its address, name and path, the folder that holds it
/// and the folder of the profile. The filter of the program names leaves these as they are.
fn job_own_text(job: &Job, profile: &Path) -> OwnText {
    let mut own = OwnText::profile(profile);
    own.strings.extend([
        job.request.url.clone(),
        job.name.clone(),
        job.path.display().to_string(),
    ]);
    own.strings
        .extend(job.path.parent().map(|dir| dir.display().to_string()));
    own
}

/// The text of a message as the status line and a balloon show it: an error carries what a failed
/// action reported, which can name a program behind a component, and any other message is the
/// application's own text, which holds the folders, names and titles of the user as they are.
fn shown_message(message: &UserMessage, profile: &Path, settings: &Settings) -> String {
    if message.error {
        without_component_names(&message.text, &profile_text(profile, settings))
    } else {
        message.text.clone()
    }
}

/// Whole percent of a tool download, `None` until its size is known.
fn tool_percent(progress: &ToolProgress) -> Option<u32> {
    let total = progress.total.filter(|total| *total > 0)?;
    Some((progress.downloaded.saturating_mul(100) / total).min(100) as u32)
}

/// The work the application reports on its own, polled from the same refresh
/// tick as the window: the dependency install it starts for the user, and a
/// running update. Both speak at the bottom right (tray balloon) and stop
/// without the user opening anything, and a running update also replaces the
/// status line for as long as it lasts.
unsafe fn refresh_notices(ui: &mut MainUi) {
    let now = Instant::now();
    let progress = ui.snapshot.tool_progress.as_ref();
    let message = progress
        .map(|progress| progress.message.as_str())
        .unwrap_or("");
    let percent = progress.and_then(tool_percent);
    // A background refresh of an installed toolchain runs silently.
    let refreshing = ui.snapshot.tools.iter().all(|tool| tool.installed);
    if ui.snapshot.installing_tools && !refreshing {
        let shown_message = if message.is_empty() {
            String::new()
        } else {
            let own = profile_text(&ui.app.paths().base_dir, &ui.snapshot.settings);
            without_component_names(message, &own)
        };
        let pending = crate::i18n::ui(
            "Gerekli bağımlılıklar indiriliyor",
            "Downloading required dependencies",
        );
        if !ui.dependency_notice.active {
            ui.dependency_notice.active = true;
            ui.dependency_notice.shown(message, percent, now);
            notify(ui, NOTICE_TITLE, pending, false);
        } else if ui.dependency_notice.due(message, percent, now) {
            ui.dependency_notice.shown(message, percent, now);
            let body = notice_body(&shown_message, percent);
            notify(ui, NOTICE_TITLE, &body, false);
        }
        // The same state the balloon carries stays on the status line for as
        // long as the install lasts, so it can be read without waiting for a
        // balloon to appear.
        let body = notice_body(&shown_message, percent);
        let line = if body.is_empty() {
            pending.to_string()
        } else {
            format!("{pending} · {body}")
        };
        set_text(ui.status, &line);
    } else if ui.dependency_notice.active {
        ui.dependency_notice.idle();
        // The install is over, so the next balloon is its outcome: the media
        // support is there, or it is not and the reason is in the log. The
        // status line goes back to the queue counters either way.
        let installed = ui.snapshot.tools_error.is_none()
            && ui.snapshot.tools.iter().all(|tool| tool.installed);
        if installed {
            notify(
                ui,
                NOTICE_TITLE,
                crate::i18n::ui(
                    "Video ve ses desteği hazır.",
                    "Video and audio support is ready.",
                ),
                false,
            );
            update_status(ui);
        } else {
            // The retry has to be findable without the developer screen: the
            // balloon and the status line name it, and the same entry is enabled
            // in Araçlar while the components are missing or the last attempt
            // failed. The line stays until the next state change instead of
            // falling back to the counters, so the way back is not lost.
            notify(
                ui,
                NOTICE_TITLE,
                crate::i18n::ui(
                    "Video ve ses desteği indirilemedi. Araçlar > Medya desteğini kur ile yeniden deneyin.",
                    "Video and audio support could not be downloaded. Try again via Tools > Install media support.",
                ),
                true,
            );
            set_text(
                ui.status,
                crate::i18n::ui(
                    "Video ve ses desteği indirilemedi · Araçlar > Medya desteğini kur",
                    "Video and audio support could not be downloaded · Tools > Install media support",
                ),
            );
        }
    }

    // An update carries the status line while it lasts; the outcome dialog that
    // follows it is unchanged.
    match crate::update::progress() {
        Some(update) => {
            let percent = update.percent();
            let body = notice_body(&update.message, percent);
            let notice_title = crate::i18n::ui(UPDATE_NOTICE_TITLE, "SSDownload update");
            let line = if update.version.is_empty() {
                format!("{notice_title}: {body}")
            } else {
                format!("{notice_title} {}: {body}", update.version)
            };
            set_text(ui.status, &line);
            if !ui.update_notice.active {
                ui.update_notice.active = true;
                ui.update_notice.shown(&update.message, percent, now);
                notify(ui, notice_title, &body, false);
            } else if ui.update_notice.due(&update.message, percent, now) {
                ui.update_notice.shown(&update.message, percent, now);
                notify(ui, notice_title, &body, false);
            }
        }
        None => {
            if ui.update_notice.active {
                ui.update_notice.idle();
                update_status(ui);
            }
        }
    }
}

unsafe fn refresh(ui: &mut MainUi, force_rows: bool) {
    let snapshot = ui.app.snapshot();
    if snapshot.quit_requested {
        // `ssdownload-cli --quit`, and the engine's own quit action, land here.
        begin_exit(ui);
        request_exit(ui);
        return;
    }
    // A browser handoff brings its own picker: the extension no longer opens a
    // page of its own, so the window that hosts the picker is shown on the
    // originating monitor before the launch is taken. The launch sequence is
    // process-wide monotonic, so a handoff that arrived while another picker was
    // open is not skipped once this window can take it. A repeated click on the
    // same launch keeps its sequence number: the picker or the queued download's
    // own window raises itself for it instead of opening a second one.
    let launch = match snapshot.media_launch.as_ref() {
        Some(launch) if launch.seq != ui.last_launch_seq && !ui.exiting => {
            ui.last_launch_seq = launch.seq;
            Some(launch.clone())
        }
        _ => None,
    };
    if launch.is_some() {
        // A browser handoff opens only its picker. The main window keeps its state;
        // a minimized owner would hide the picker it owns, so it goes to the tray
        // instead of coming forward.
        // Without a tray icon a hidden window could not be brought back, so it
        // stays on the taskbar and the picker gets its own taskbar button instead.
        if IsIconic(ui.hwnd) != 0 && ui.tray_added {
            ShowWindow(ui.hwnd, SW_HIDE);
        }
        ui.last_show_seq = snapshot.show_window_seq;
    } else if snapshot.show_window_seq != ui.last_show_seq {
        ui.last_show_seq = snapshot.show_window_seq;
        show_main(ui);
    }
    if !ui.exiting {
        open_handed_over_job_views(ui.hwnd, &ui.app);
    }
    let seen_messages = ui.seen_messages;
    for item in snapshot.messages.iter().filter(|m| m.id > seen_messages) {
        ui.seen_messages = ui.seen_messages.max(item.id);
        let message = shown_message(item, &ui.app.paths().base_dir, &snapshot.settings);
        set_text(ui.status, &message);
        if item.error {
            notify(
                ui,
                crate::i18n::ui("SSDownload hatası", "SSDownload error"),
                &message,
                true,
            );
        }
    }
    if snapshot.settings.color_mode() != ui.snapshot.settings.color_mode() {
        apply_dark_mode(ui.hwnd, settings_dark(&snapshot.settings));
        if modern() {
            refresh_main_surfaces(ui);
        }
    }
    if link_on_watching_turned_on(
        &ui.snapshot.settings,
        &snapshot.settings,
        || clipboard_text(),
        &mut ui.clipboard_sequence_text,
    ) {
        announce_clipboard_link(ui);
    }
    apply_menu_mode(ui, &snapshot);
    update_tools_menu(ui, &snapshot);
    retry_tray(ui);
    if snapshot.revision == ui.snapshot.revision && !force_rows {
        ui.snapshot = snapshot;
        refresh_notices(ui);
        if let Some(launch) = &launch {
            open_media_launch(ui, launch);
        }
        return;
    }
    let newly_completed: Vec<&Job> = snapshot
        .jobs
        .iter()
        .filter(|j| j.state == JobState::Completed && !ui.known_completed.contains(&j.id))
        .collect();
    let quiet = ui.quiet_until.is_some_and(|until| until > Instant::now());
    if snapshot.settings.completion_sound && !newly_completed.is_empty() && !quiet {
        windows_sys::Win32::System::Diagnostics::Debug::MessageBeep(MB_ICONINFORMATION);
    }
    if let Some(job) = newly_completed.last() {
        ui.last_completed = Some(job.id.clone());
    }
    for job in &newly_completed {
        if job.open_when_done {
            let _ = ui.app.dispatch(Action::OpenFile { id: job.id.clone() });
        } else if snapshot.settings.completion_card && !quiet {
            open_card(ui.hwnd, ui.app.clone(), CardKind::Done(job.id.clone()));
        }
    }
    if snapshot.settings.notify_completion {
        for job in newly_completed {
            if notify(
                ui,
                crate::i18n::ui("İndirme tamamlandı", "Download complete"),
                &job.name,
                false,
            ) {
                ui.last_completed = Some(job.id.clone());
                ui.balloon_is_completion.set(true);
            }
        }
    }
    ui.known_completed = snapshot
        .jobs
        .iter()
        .filter(|j| j.state == JobState::Completed)
        .map(|j| j.id.clone())
        .collect();
    let changed = snapshot.revision != ui.snapshot.revision;
    let modes_changed = snapshot.settings.usage_modes != ui.snapshot.settings.usage_modes;
    ui.snapshot = snapshot;
    if modes_changed {
        update_profile_controls(ui);
    }
    if changed || force_rows {
        update_rows(ui, force_rows);
        update_details(ui);
    }
    update_taskbar_progress(ui);
    update_title_and_tray(ui);
    sync_hotkey(ui);
    update_filter_labels(ui);
    refresh_notices(ui);
    if let Some(launch) = &launch {
        open_media_launch(ui, launch);
    }
}

/// Status line: queue counters plus the current multi-selection. A pending engine
/// warning replaces it, matching the message stream that preceded this refactor.
unsafe fn update_status(ui: &MainUi) {
    let active = ui
        .snapshot
        .jobs
        .iter()
        .filter(|j| j.state.is_active())
        .count();
    let queued = ui
        .snapshot
        .jobs
        .iter()
        .filter(|j| matches!(j.state, JobState::Queued | JobState::Scheduled))
        .count();
    let failed = ui
        .snapshot
        .jobs
        .iter()
        .filter(|j| j.state == JobState::Failed)
        .count();
    let speed: u64 = ui.snapshot.jobs.iter().map(|j| j.speed).sum();
    let selection = selected_ids(ui).len();
    set_text(
        ui.status,
        &format!(
            "{} {} · {} {} · {} {} · {} {} · {}{}{}",
            ui.snapshot.jobs.len(),
            if ui.snapshot.jobs.len() == 1 {
                crate::i18n::ui("iş", "job")
            } else {
                crate::i18n::ui("iş", "jobs")
            },
            active,
            crate::i18n::ui("etkin", "active"),
            queued,
            crate::i18n::ui("bekliyor", "queued"),
            failed,
            if failed == 1 {
                crate::i18n::ui("hata", "error")
            } else {
                crate::i18n::ui("hata", "errors")
            },
            format_speed(speed),
            if selection > 1 {
                format!(" · {selection} {}", crate::i18n::ui("seçili", "selected"))
            } else {
                String::new()
            },
            ui.snapshot
                .hold
                .notice()
                .map(|notice| format!(" · {notice}"))
                .unwrap_or_default()
        ),
    );
    if let Some(warning) = &ui.snapshot.warning {
        set_text(
            ui.status,
            &without_component_names(
                warning,
                &profile_text(&ui.app.paths().base_dir, &ui.snapshot.settings),
            ),
        );
    }
}

/// Every selected row, in queue order whatever order the list shows. The list
/// is multi-select, so batch actions and the status line work from this set,
/// and a sorted view never changes what a command does.
unsafe fn selected_ids(ui: &MainUi) -> Vec<String> {
    in_queue_order(&ui.snapshot.jobs, selected_rows(ui))
}

/// `ids` in the order of `jobs`, the queue.
fn in_queue_order(jobs: &[Job], mut ids: Vec<String>) -> Vec<String> {
    let place: HashMap<&str, usize> = jobs
        .iter()
        .enumerate()
        .map(|(index, job)| (job.id.as_str(), index))
        .collect();
    ids.sort_by_key(|id| place.get(id.as_str()).copied().unwrap_or(usize::MAX));
    ids
}

/// Every selected row, in list order.
unsafe fn selected_rows(ui: &MainUi) -> Vec<String> {
    let mut ids = Vec::new();
    let mut index =
        SendMessageW(ui.list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize) as i32;
    while index >= 0 {
        if let Some(id) = ui.visible_ids.get(index as usize) {
            ids.push(id.clone());
        }
        index = SendMessageW(
            ui.list,
            LVM_GETNEXTITEM,
            index as usize,
            LVNI_SELECTED as isize,
        ) as i32;
    }
    ids
}

/// The first selected row; the details pane and single-job dialogs describe it.
unsafe fn selected_id(ui: &MainUi) -> Option<String> {
    selected_ids(ui).into_iter().next()
}
fn matches_filter(job: &Job, filter: Filter) -> bool {
    match filter {
        Filter::All => true,
        Filter::Active => matches!(
            job.state,
            JobState::Queued
                | JobState::Scheduled
                | JobState::Connecting
                | JobState::Downloading
                | JobState::Processing
                | JobState::Paused
        ),
        Filter::Completed => job.state == JobState::Completed,
        Filter::Errors => matches!(job.state, JobState::Failed | JobState::Cancelled),
        category => job_category(job) == Some(category),
    }
}
unsafe fn update_rows(ui: &mut MainUi, force: bool) {
    let query = search_key(text(ui.search).trim());
    let mut jobs: Vec<&Job> = ui
        .snapshot
        .jobs
        .iter()
        .filter(|j| {
            matches_filter(j, ui.filter_value)
                && (query.is_empty()
                    || search_key(&j.name).contains(&query)
                    || search_key(&j.request.url).contains(&query)
                    || search_key(&j.path.to_string_lossy()).contains(&query))
        })
        .collect();
    // A stable sort: rows that compare equal keep their queue order.
    if let Some((column, ascending)) = ui.sort {
        jobs.sort_by(|a, b| {
            let order = compare_jobs(a, b, column);
            if ascending {
                order
            } else {
                order.reverse()
            }
        });
        // Rows keep their places while only their values change.
        let fresh: Vec<String> = jobs.iter().map(|j| j.id.clone()).collect();
        let held = hold_order(&ui.visible_ids, fresh, force);
        let place: HashMap<&str, usize> = held
            .iter()
            .enumerate()
            .map(|(index, id)| (id.as_str(), index))
            .collect();
        jobs.sort_by_key(|job| place.get(job.id.as_str()).copied().unwrap_or(usize::MAX));
    }
    let ids: Vec<String> = jobs.iter().map(|j| j.id.clone()).collect();
    // List order, not queue order: when the job of the first selected row has
    // left, Classic focuses no row.
    let prior = selected_rows(ui);
    // Modern keeps the focus on the job that had it; Classic gives it to the
    // first selected row.
    let focused = if modern() {
        let index = SendMessageW(ui.list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize);
        usize::try_from(index)
            .ok()
            .and_then(|index| ui.visible_ids.get(index).cloned())
    } else {
        None
    };
    let rebuild = force || ids != ui.visible_ids;
    let mut changed = rebuild;
    // Deleting every item scrolls the list back to the top; the row that was on
    // top is brought back once the rows are in again.
    let top_row = SendMessageW(ui.list, LVM_GETTOPINDEX, 0, 0).max(0);
    if rebuild {
        ui.row_cache.clear();
        SendMessageW(ui.list, WM_SETREDRAW, 0, 0);
        SendMessageW(ui.list, LVM_DELETEALLITEMS, 0, 0);
        for (index, job) in jobs.iter().enumerate() {
            let mut name = wide(&job.name);
            let item = LVITEMW {
                mask: LVIF_TEXT,
                iItem: index as i32,
                iSubItem: 0,
                state: 0,
                stateMask: 0,
                pszText: name.as_mut_ptr(),
                cchTextMax: name.len() as i32,
                iImage: 0,
                lParam: 0,
                iIndent: 0,
                iGroupId: 0,
                cColumns: 0,
                puColumns: null_mut(),
                piColFmt: null_mut(),
                iGroup: 0,
            };
            if SendMessageW(ui.list, LVM_INSERTITEMW, 0, &item as *const _ as isize) < 0 {
                SendMessageW(ui.list, LVM_DELETEALLITEMS, 0, 0);
                ui.visible_ids.clear();
                SendMessageW(ui.list, WM_SETREDRAW, 1, 0);
                InvalidateRect(ui.list, null(), 0);
                return;
            }
        }
        ui.visible_ids = ids;
    }
    for (index, job) in jobs.iter().enumerate() {
        let cells = vec![
            job.name.clone(),
            state_label(job),
            format_progress(job),
            format_speed(job.speed),
            format_eta(job.eta),
            job.path.to_string_lossy().into_owned(),
        ];
        let old = ui.row_cache.get(&job.id);
        for (view, &column) in ui.columns.iter().enumerate() {
            let value = &cells[column];
            if old.and_then(|values| values.get(column)) != Some(value) {
                set_list_cell(ui.list, index as i32, view as i32, value);
                changed = true;
            }
        }
        ui.row_cache.insert(job.id.clone(), cells);
    }
    if rebuild {
        for (order, id) in prior.iter().enumerate() {
            if let Some(pos) = ui.visible_ids.iter().position(|v| v == id) {
                let focus = match &focused {
                    Some(focused) => focused == id,
                    None => order == 0,
                };
                let item = LVITEMW {
                    mask: LVIF_STATE,
                    iItem: pos as i32,
                    iSubItem: 0,
                    state: LVIS_SELECTED | if focus { LVIS_FOCUSED } else { 0 },
                    stateMask: LVIS_SELECTED | LVIS_FOCUSED,
                    pszText: null_mut(),
                    cchTextMax: 0,
                    iImage: 0,
                    lParam: 0,
                    iIndent: 0,
                    iGroupId: 0,
                    cColumns: 0,
                    puColumns: null_mut(),
                    piColFmt: null_mut(),
                    iGroup: 0,
                };
                SendMessageW(ui.list, LVM_SETITEMSTATE, pos, &item as *const _ as isize);
            }
        }
        // A focused row that is not selected keeps the focus too.
        if let Some(pos) = focused
            .filter(|id| !prior.contains(id))
            .and_then(|id| ui.visible_ids.iter().position(|v| *v == id))
        {
            let mut item: LVITEMW = zeroed();
            item.state = LVIS_FOCUSED;
            item.stateMask = LVIS_FOCUSED;
            SendMessageW(ui.list, LVM_SETITEMSTATE, pos, &item as *const _ as isize);
        }
        // A new search or filter starts at the top; only a change made by the
        // engine keeps the user's place.
        if !force && top_row > 0 && !ui.visible_ids.is_empty() {
            let mut first = RECT {
                left: LVIR_BOUNDS as i32,
                ..zeroed()
            };
            if SendMessageW(ui.list, LVM_GETITEMRECT, 0, &mut first as *mut _ as isize) != 0
                && first.bottom > first.top
            {
                let rows = (top_row as i32).min(ui.visible_ids.len() as i32 - 1);
                SendMessageW(
                    ui.list,
                    LVM_SCROLL,
                    0,
                    ((first.bottom - first.top) * rows) as isize,
                );
            }
        }
    }
    SendMessageW(ui.list, WM_SETREDRAW, 1, 0);
    if rebuild && modern() {
        // A changed row count can bring or take away the vertical scroll bar.
        fit_last_column(ui);
    }
    if changed {
        InvalidateRect(ui.list, null(), 0);
    }
}
unsafe fn set_list_cell(list: HWND, row: i32, col: i32, value: &str) {
    let mut w = wide(value);
    let mut item: LVITEMW = zeroed();
    item.iSubItem = col;
    item.pszText = w.as_mut_ptr();
    SendMessageW(
        list,
        LVM_SETITEMTEXTW,
        row as usize,
        &item as *const _ as isize,
    );
}

fn search_key(value: &str) -> String {
    // Dotted and dotless i fold together: a file name written "IMG_01" or
    // "Image" must still match a query typed with the plain letter, and a
    // Turkish "ışık" must still match "IŞIK".
    value
        .replace(['İ', 'I'], "i")
        .to_lowercase()
        .replace('ı', "i")
}
fn source_refresh_available(job: &Job) -> bool {
    let has_page = job
        .request
        .source_identity
        .as_ref()
        .is_some_and(|identity| !identity.page_url.is_empty())
        || job
            .request
            .page_url
            .as_deref()
            .is_some_and(|url| !url.is_empty());
    job.remove_requested.is_none()
        && has_page
        && matches!(job.state, JobState::AwaitingSource | JobState::Failed)
}
/// A running download that records a live stream, which can be finished and kept now.
/// Audio jobs are left out: what a recording keeps is the stream's own container, not the
/// requested audio format.
fn recording_live(job: &Job) -> bool {
    job.live
        && job.request.kind != DownloadKind::Audio
        && job.remove_requested.is_none()
        && job.state == JobState::Downloading
}
fn can_pause_or_resume(job: &Job) -> bool {
    job.remove_requested.is_none()
        && job.state != JobState::Completed
        && !(job.browser_transfer_authorized
            && matches!(
                job.state,
                JobState::Paused | JobState::Failed | JobState::Cancelled
            ))
}
fn short_error(job: &Job, value: &str) -> &'static str {
    let lower = crate::media::failure_reading(value);
    if crate::error_codes::from_text(value) == Some(crate::error_codes::NET_004) {
        crate::i18n::ui(
            "Dosya yerine oturum açma veya web sayfası geldi; dosyayı tarayıcıda indirin veya uzantıda bu site için oturum çerezlerine izin verip bağlantıyı tarayıcıdan yeniden ekleyin.",
            "A sign-in or web page came instead of the file; download it in the browser, or allow session cookies for this site in the extension and add the link again from the browser.",
        )
    } else if source_refresh_available(job)
        && (job.state == JobState::AwaitingSource
            || lower.contains("kaynak")
            || lower.contains("expired")
            || lower.contains("403"))
    {
        crate::i18n::ui(
            "Kaynak adresi yenilenmeli; satır menüsünden yenilemeyi başlatın.",
            "The source address must be refreshed; start a refresh from the row menu.",
        )
    } else if lower.contains("permission") || lower.contains("izin") || lower.contains("consent") {
        crate::i18n::ui(
            "Site izni gerekiyor; tarayıcı uzantısında bu siteye izin verin.",
            "Site permission is required; allow this site in the browser extension.",
        )
    } else if lower.contains("unsupported") || lower.contains("desteklen") || lower.contains("drm")
    {
        crate::i18n::ui(
            "Bu kaynak veya biçim desteklenmiyor; başka bir seçim yapın.",
            "This source or format is not supported; make a different choice.",
        )
    } else if matches!(job.state, JobState::Failed | JobState::Cancelled) {
        crate::i18n::ui(
            "İş başarısız oldu; satır menüsünden yeniden deneyin veya Hata ayrıntısı'nı açın.",
            "The job failed; retry from the row menu or open the error details.",
        )
    } else {
        crate::i18n::ui("Hata ayrıntısını açın.", "Open the error details.")
    }
}

/// The Error line of the details pane: the failure's code and short message, then what to
/// do about it. The whole text stays in the error details.
fn error_summary(job: &Job, error: &str) -> String {
    let hint = short_error(job, error);
    match crate::error_codes::from_text(error) {
        Some(code) => format!("{} - {hint}", crate::error_codes::labelled_message(code)),
        None => hint.to_string(),
    }
}

fn display_url(value: &str) -> String {
    if let Ok(mut url) = url::Url::parse(value) {
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_query(None);
        url.set_fragment(None);
        url.to_string()
    } else {
        crate::i18n::ui("[adres gizlendi]", "[address hidden]").into()
    }
}
unsafe fn update_details(ui: &MainUi) {
    let ids = selected_ids(ui);
    let jobs: Vec<&Job> = ids
        .iter()
        .filter_map(|id| ui.snapshot.jobs.iter().find(|job| &job.id == id))
        .collect();
    for (id, enabled) in [
        (
            ID_PAUSE_RESUME,
            jobs.iter().any(|job| can_pause_or_resume(job)),
        ),
        (
            ID_REMOVE,
            jobs.iter().any(|job| job.remove_requested.is_none()),
        ),
        (
            ID_OPEN_FOLDER,
            jobs.iter().any(|job| job.remove_requested.is_none()),
        ),
        (
            ID_OPEN_FILE,
            jobs.iter()
                .any(|job| job.state == JobState::Completed && job.remove_requested.is_none()),
        ),
        (ID_JOB_LOG, !jobs.is_empty()),
        (
            ID_SOURCE_REFRESH,
            jobs.iter().any(|job| source_refresh_available(job)),
        ),
        (
            ID_FINISH_RECORDING,
            jobs.iter().any(|job| recording_live(job)),
        ),
    ] {
        // Job log and source refresh only exist in the menu.
        let control = GetDlgItem(ui.hwnd, id);
        if !control.is_null() {
            EnableWindow(control, enabled as BOOL);
        }
        EnableMenuItem(
            GetMenu(ui.hwnd),
            id as u32,
            MF_BYCOMMAND | if enabled { MF_ENABLED } else { MF_GRAYED },
        );
    }
    // Modern: the pause button names what it will do to the selection. Its
    // width fits every label, so the row does not move.
    if modern() {
        let button = GetDlgItem(ui.hwnd, ID_PAUSE_RESUME);
        let label = pause_button_label(pause_verb(&jobs));
        if text(button) != label {
            set_text(button, label);
            InvalidateRect(button, null(), 0);
        }
    }

    if jobs.is_empty() {
        set_details(
            ui,
            crate::i18n::ui(
                "Bir indirme işi seçin. URL eklemek için Ctrl+N tuşlarına basın veya bağlantıyı pencereye sürükleyin.",
                "Select a download job. Press Ctrl+N to add a URL or drag a link onto the window.",
            ),
        );
        update_status(ui);
        return;
    }
    // Classic has no tabs: its box always shows the details.
    let tab = if modern() {
        let selected = SendMessageW(ui.tabs, TCM_GETCURSEL, 0, 0).max(0) as usize;
        job_tab_pages(ui.ui_mode)
            .get(selected)
            .copied()
            .unwrap_or(0)
    } else {
        0
    };
    if tab > 0 {
        let page = match (tab, jobs.as_slice()) {
            (_, [_, _, ..]) => {
                crate::i18n::ui("Tek bir indirme seçin.", "Select a single download.").to_string()
            }
            (JOB_LOG_PAGE, [job]) => {
                let stamp = crate::logging::job_timeline_stamp(&job.id);
                let mut cache = ui.job_log.borrow_mut();
                match &*cache {
                    Some(page) if page.job == job.id && page.stamp == stamp => page.text.clone(),
                    _ => {
                        let lines = crate::logging::job_timeline(&job.id, 400);
                        let text = if lines.is_empty() {
                            crate::i18n::ui(
                                "Bu indirme için henüz kayıt yok.",
                                "No entries for this download yet.",
                            )
                            .to_string()
                        } else {
                            lines.join("\r\n")
                        };
                        *cache = Some(JobLogPage {
                            job: job.id.clone(),
                            stamp,
                            text: text.clone(),
                        });
                        text
                    }
                }
            }
            (_, [job]) => match &job.error {
                Some(error) => {
                    without_component_names(error, &job_own_text(job, &ui.app.paths().base_dir))
                        .replace("\r\n", "\n")
                        .replace('\n', "\r\n")
                }
                None => crate::i18n::ui(
                    "Bu indirme için bir hata kaydedilmedi.",
                    "No error was recorded for this download.",
                )
                .to_string(),
            },
            _ => String::new(),
        };
        let changed = text(ui.details) != page;
        set_details(ui, &page);
        // A changed log shows its newest lines.
        if changed && tab == JOB_LOG_PAGE {
            SendMessageW(ui.details, EM_LINESCROLL, 0, isize::MAX >> 1);
        }
        update_status(ui);
        return;
    }
    if jobs.len() > 1 {
        let mut counts: Vec<(String, usize)> = Vec::new();
        for job in &jobs {
            let label = state_label(job);
            match counts.iter_mut().find(|(name, _)| *name == label) {
                Some((_, count)) => *count += 1,
                None => counts.push((label, 1)),
            }
        }
        let breakdown = counts
            .iter()
            .map(|(label, count)| format!("{label}: {count}"))
            .collect::<Vec<_>>()
            .join(" · ");
        let speed: u64 = jobs.iter().map(|job| job.speed).sum();
        set_details(
            ui,
            &format!(
                "{} {}\r\n{}: {}\r\n{}: {}\r\n\r\n{}",
                jobs.len(),
                crate::i18n::ui("iş seçili.", "jobs selected."),
                crate::i18n::ui("Durumlar", "States"),
                breakdown,
                crate::i18n::ui("Toplam hız", "Total speed"),
                format_speed(speed),
                crate::i18n::ui(
                    "Kaldır, Duraklat / Sürdür ve Aç eylemleri seçilen tüm işlere uygulanır.",
                    "Remove, Pause / Resume and Open actions apply to all selected jobs.",
                ),
            ),
        );
        update_status(ui);
        return;
    }
    let job = jobs[0];
    let kind = match job.request.kind {
        DownloadKind::Auto => crate::i18n::ui("Otomatik", "Automatic"),
        DownloadKind::File => crate::i18n::ui("Dosya", "File"),
        DownloadKind::Video => crate::i18n::ui("Video", "Video"),
        DownloadKind::Audio => crate::i18n::ui("Ses", "Audio"),
    };
    let scheduled = job
        .request
        .start_at
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|t| t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".into());
    let body = format!("{}: {}\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\n{}: {}{}",
        crate::i18n::ui("Ad", "Name"), job.name,
        crate::i18n::ui("Durum", "State"), state_label(job),
        crate::i18n::ui("Tür", "Type"), kind,
        crate::i18n::ui("İlerleme", "Progress"), format_progress(job),
        crate::i18n::ui("Hız", "Speed"), format_speed(job.speed),
        crate::i18n::ui("Kalan", "Remaining"), format_eta(job.eta),
        crate::i18n::ui("İlerlemesiz yeniden deneme", "Retries without progress"), job.attempts.saturating_sub(1),
        crate::i18n::ui("Zamanlama", "Schedule"), scheduled,
        crate::i18n::ui("Konum", "Location"), job.path.display(),
        crate::i18n::ui("URL", "URL"), display_url(&job.request.url),
        job.error.as_ref().map(|error| format!("\r\n{}: {}", crate::i18n::ui("Hata", "Error"), without_component_names(&error_summary(job, error), &job_own_text(job, &ui.app.paths().base_dir)))).unwrap_or_default());
    set_details(ui, &body);
    update_status(ui);
}

/// Writes the details text. Modern shows the page's scroll bar only while
/// the text overflows; Classic keeps it.
unsafe fn set_details(ui: &MainUi, value: &str) {
    set_text(ui.details, value);
    if modern() {
        sync_details_scrollbar(ui);
    }
}

/// Ctrl+A. Text controls keep their own select-all behavior, so the shortcut
/// never hijacks typing in the search box or the details pane.
unsafe fn select_all_jobs(ui: &mut MainUi) {
    let focus = GetFocus();
    if focus == ui.search || focus == ui.details {
        SendMessageW(focus, EM_SETSEL, 0, -1);
        return;
    }
    if ui.visible_ids.is_empty() {
        return;
    }
    let mut item: LVITEMW = zeroed();
    item.stateMask = LVIS_SELECTED;
    item.state = LVIS_SELECTED;
    SendMessageW(
        ui.list,
        LVM_SETITEMSTATE,
        usize::MAX,
        &item as *const _ as isize,
    );
    update_details(ui);
}

fn resumable(state: JobState) -> bool {
    matches!(
        state,
        JobState::Paused | JobState::Failed | JobState::Cancelled
    )
}

/// What the pause command does to each selected job, in selection order: the
/// id and true to resume it (paused, failed or cancelled), false to pause it.
/// A job it cannot act on is left out.
fn pause_resume_plan(jobs: &[&Job]) -> Vec<(String, bool)> {
    jobs.iter()
        .filter(|job| can_pause_or_resume(job))
        .map(|job| (job.id.clone(), resumable(job.state)))
        .collect()
}

unsafe fn pause_resume_selected(ui: &MainUi) {
    let snapshot = ui.app.snapshot();
    let ids = selected_ids(ui);
    let jobs: Vec<&Job> = ids
        .iter()
        .filter_map(|id| snapshot.jobs.iter().find(|job| &job.id == id))
        .collect();
    for (id, resume) in pause_resume_plan(&jobs) {
        dispatch(
            ui,
            if resume {
                Action::Resume { id }
            } else {
                Action::Pause { id }
            },
        );
    }
}
unsafe fn remove_selected(ui: &MainUi) {
    let snapshot = ui.app.snapshot();
    let targets: Vec<String> = selected_ids(ui)
        .into_iter()
        .filter(|id| {
            snapshot
                .jobs
                .iter()
                .find(|job| &job.id == id)
                .is_some_and(|job| job.remove_requested.is_none())
        })
        .collect();
    let Some(first) = targets.first() else {
        return;
    };
    let (body, title) = if targets.len() == 1 {
        let name = snapshot
            .jobs
            .iter()
            .find(|job| &job.id == first)
            .map(|job| job.name.as_str())
            .unwrap_or_default();
        (
            crate::i18n::ui_format!("\"{name}\" kuyruktan kaldırılsın mı?\n\nEvet: indirilen/parça dosyasını da sil\nHayır: dosyayı diskte bırak\nİptal: işlem yapma", "Remove \"{name}\" from the queue?\n\nYes: also delete the downloaded/partial file\nNo: keep the file on disk\nCancel: do nothing", name = name),
            crate::i18n::ui("İndirmeyi kaldır", "Remove download"),
        )
    } else {
        (
            crate::i18n::ui_format!("{0} indirme kuyruktan kaldırılsın mı?\n\nEvet: indirilen/parça dosyalarını da sil\nHayır: dosyaları diskte bırak\nİptal: işlem yapma", "Remove {0} downloads from the queue?\n\nYes: also delete the downloaded/partial files\nNo: keep the files on disk\nCancel: do nothing", targets.len()),
            crate::i18n::ui("İndirmeleri kaldır", "Remove downloads"),
        )
    };
    let answer = message(
        ui.hwnd,
        &body,
        title,
        MB_YESNOCANCEL | MB_ICONWARNING | MB_DEFBUTTON3,
    );
    if answer != IDYES && answer != IDNO {
        return;
    }
    let delete_file = answer == IDYES;
    for id in targets {
        dispatch(ui, Action::Remove { id, delete_file });
    }
}
unsafe fn open_selected_folder(ui: &MainUi) {
    let ids = selected_ids(ui);
    if ids.is_empty() {
        dispatch(ui, Action::OpenFolder { id: None });
        return;
    }
    let snapshot = ui.app.snapshot();
    for id in ids {
        if snapshot
            .jobs
            .iter()
            .find(|job| job.id == id)
            .is_some_and(|job| job.remove_requested.is_some())
        {
            continue;
        }
        dispatch(ui, Action::OpenFolder { id: Some(id) });
    }
}
unsafe fn open_selected_file(ui: &MainUi) {
    let snapshot = ui.app.snapshot();
    for id in selected_ids(ui) {
        if !snapshot
            .jobs
            .iter()
            .find(|job| job.id == id)
            .is_some_and(|job| job.state == JobState::Completed && job.remove_requested.is_none())
        {
            continue;
        }
        dispatch(ui, Action::OpenFile { id });
    }
}
/// Starts the exit: quit the engine and mark the window as going away. Every
/// route that ends the session goes through here.
unsafe fn begin_exit(ui: &mut MainUi) {
    if ui.exiting {
        return;
    }
    ui.exiting = true;
    save_placement(ui);
    let _ = ui.app.dispatch(Action::Quit);
    ui.app.shutdown();
}

/// Asks the dialogs to close and lets the window be destroyed from a fresh
/// message. The window is never destroyed here: the current handler can be a
/// frame of the window about to be freed, with a modal loop - and the handler
/// that opened that dialog - below it on the stack (the wizard writes its
/// snapshot back into MainUi right after its loop, the Add dialog re-enables the
/// window). Once the dialogs are gone those frames have returned.
unsafe fn request_exit(ui: &MainUi) {
    if close_top_dialog(ui.hwnd) {
        PostMessageW(ui.hwnd, WM_EXIT_AFTER_DIALOGS, 1, 0);
    } else {
        PostMessageW(ui.hwnd, WM_EXIT_AFTER_DIALOGS, EXIT_CLOSE_ROUNDS + 1, 0);
    }
}

unsafe fn exit_app(ui: &mut MainUi) {
    begin_exit(ui);
    request_exit(ui);
}
/// Finds one live dialog owned by `owner`, topmost first. The app's modal
/// dialogs are top-level windows owned by the main window, and the owner chain
/// is the reliable handle on them: GetLastActivePopup answers with the owner
/// itself once the owner is enabled again (a nested dialog re-enables it), which
/// hid a dialog that was still open, so the owner was destroyed under a live
/// dialog and the frame that opened it kept writing into the freed window.
struct PopupSearch {
    owner: HWND,
    found: Vec<HWND>,
}

unsafe extern "system" fn popup_search(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let search = &mut *(lparam as *mut PopupSearch);
    if IsWindowVisible(hwnd) != 0 && GetWindow(hwnd, GW_OWNER) == search.owner {
        search.found.push(hwnd);
    }
    1
}

/// Every visible dialog owned by `owner`, topmost first (EnumWindows walks the
/// z-order). The app's dialogs are top-level windows owned by the main window,
/// and the owner chain is the reliable handle on them: GetLastActivePopup answers
/// with the owner itself once the owner is enabled again (a nested dialog
/// re-enables it), which hid a dialog that was still open.
unsafe fn owned_dialogs(owner: HWND) -> Vec<HWND> {
    let mut search = PopupSearch {
        owner,
        found: Vec::new(),
    };
    EnumWindows(Some(popup_search), &mut search as *mut _ as LPARAM);
    search.found
}

/// Closes the main window's topmost dialog through WM_CLOSE, so its own teardown
/// runs; true when a dialog was asked to close.
unsafe fn close_top_dialog(owner: HWND) -> bool {
    let dialogs = owned_dialogs(owner);
    match dialogs.first() {
        Some(&top) => {
            PostMessageW(top, WM_CLOSE, 0, 0);
            true
        }
        None => false,
    }
}

/// Closes every remaining dialog, still through its own WM_CLOSE, and destroys
/// the ones that refuse it: a window that never answers must not hold the exit.
unsafe fn force_owned_dialogs(owner: HWND) {
    for dialog in owned_dialogs(owner) {
        SendMessageW(dialog, WM_CLOSE, 0, 0);
        if IsWindow(dialog) != 0 {
            DestroyWindow(dialog);
        }
    }
}
unsafe fn show_main(ui: &MainUi) {
    // SW_RESTORE would also un-maximize a window that was hidden maximized; only a
    // minimized window needs it.
    if IsIconic(ui.hwnd) != 0 {
        ShowWindow(ui.hwnd, SW_RESTORE);
    }
    keep_window_on_screen(ui.hwnd);
    show_window(ui.hwnd, &ui.first_show);
    let popup = GetLastActivePopup(ui.hwnd);
    let target = if !popup.is_null() && IsWindow(popup) != 0 && IsWindowVisible(popup) != 0 {
        popup
    } else {
        ui.hwnd
    };
    if IsIconic(target) != 0 {
        ShowWindow(target, SW_RESTORE);
    }
    keep_window_on_screen(target);
    activate_window(target);
    if ui.wizard_pending && target == ui.hwnd && !wizard_auto_open_suppressed() {
        PostMessageW(ui.hwnd, WM_SHOW_WIZARD, 0, 0);
    }
}

unsafe fn begin_source_refresh(ui: &MainUi) {
    let snapshot = ui.app.snapshot();
    let targets: Vec<String> = selected_ids(ui)
        .into_iter()
        .filter(|id| {
            snapshot
                .jobs
                .iter()
                .find(|job| &job.id == id)
                .is_some_and(source_refresh_available)
        })
        .collect();
    if targets.is_empty() {
        return;
    }
    let total = targets.len();
    let mut opened = 0usize;
    let mut failures: Vec<String> = Vec::new();
    for id in targets {
        let name = snapshot
            .jobs
            .iter()
            .find(|job| job.id == id)
            .map(|job| job.name.clone())
            .unwrap_or_default();
        match ui.app.dispatch_result(Action::BeginSourceRefresh { id }) {
            Ok(result) => {
                let Some(ticket) = result.source_refresh else {
                    failures.push(format!(
                        "{name}: {}",
                        crate::i18n::ui(
                            "kaynak yenileme bağlantısı alınamadı.",
                            "the source refresh link could not be obtained.",
                        )
                    ));
                    continue;
                };
                if !url::Url::parse(&ticket.page_url)
                    .is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
                {
                    failures.push(format!(
                        "{name}: {}",
                        crate::i18n::ui(
                            "işin kayıtlı sayfası güvenli bir HTTP/HTTPS adresi değil.",
                            "the job's saved page is not a safe HTTP/HTTPS address.",
                        )
                    ));
                    continue;
                }
                crate::logging::record(
                    crate::logging::Event::info("shell.open_page")
                        .host(crate::logging::host_of(&ticket.page_url).unwrap_or_default())
                        .detail(format!(
                            "opening the source refresh page path={}",
                            crate::logging::sanitize(&ticket.page_url)
                        )),
                );
                let opened_page = ShellExecuteW(
                    ui.hwnd,
                    wide("open").as_ptr(),
                    wide(&ticket.page_url).as_ptr(),
                    null(),
                    null(),
                    SW_SHOWNORMAL,
                );
                if opened_page as isize <= 32 {
                    failures.push(format!(
                        "{name}: {} {}",
                        crate::i18n::ui(
                            "ilgili sayfa açılamadı. Bu sayfayı açın:",
                            "the related page could not be opened. Open this page:",
                        ),
                        display_url(&ticket.page_url)
                    ));
                } else {
                    opened += 1;
                }
            }
            Err(error) => failures.push(format!(
                "{name}: {}: {error:#}",
                crate::i18n::ui(
                    "kaynak yenileme başlatılamadı",
                    "the source refresh could not be started",
                )
            )),
        }
    }
    let refresh_title = crate::i18n::ui("Kaynak adresini yenile", "Refresh source address");
    if !failures.is_empty() {
        message(
            ui.hwnd,
            &failures.join("\n"),
            refresh_title,
            MB_OK | MB_ICONERROR,
        );
    } else if total == 1 {
        message(
            ui.hwnd,
            crate::i18n::ui(
                "İlgili sayfa açıldı. Tarayıcıdaki SSDownload düğmesi bu bekleyen işe güvenli biçimde bağlanacaktır.",
                "The related page was opened. The SSDownload button in the browser will safely link it to this pending job.",
            ),
            refresh_title,
            MB_OK | MB_ICONINFORMATION,
        );
    } else if opened > 0 {
        message(
            ui.hwnd,
            &format!(
                "{} {}",
                opened,
                crate::i18n::ui(
                    "kaynak yenileme sayfası açıldı. Tarayıcıdaki SSDownload düğmesi bekleyen işlere güvenli biçimde bağlanacaktır.",
                    "source refresh pages were opened. The SSDownload button in the browser will safely link them to the pending jobs.",
                )
            ),
            refresh_title,
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

/// Menu entry behind "İş günlüğü...": the first row of the current
/// selection, matching the details pane.
unsafe fn show_selected_job_log(ui: &MainUi) {
    let Some(id) = selected_id(ui) else {
        return;
    };
    if let Some(job) = ui.snapshot.jobs.iter().find(|job| job.id == id) {
        show_job_log(ui.hwnd, ui.app.clone(), &job.id, &job.name);
    }
}

/// Glyphs of the job menu's commands (Segoe Fluent Icons): OpenFile,
/// FolderOpen, LightningBolt, Stop, Refresh, Copy, Download, Rename, Up,
/// Down, Document, Error, Delete. Pause and resume take Pause or Play.
const JOB_MENU_GLYPHS: [(i32, u16); 13] = [
    (ID_OPEN_FILE, 0xe8e5),
    (ID_OPEN_FOLDER, 0xe838),
    (ID_START_NOW, 0xe945),
    (ID_FINISH_RECORDING, 0xe71a),
    (ID_SOURCE_REFRESH, 0xe895),
    (ID_REDOWNLOAD, 0xe896),
    (ID_COPY_URL, 0xe8c8),
    (ID_RENAME, 0xe8ac),
    (ID_MOVE_TOP, 0xe74a),
    (ID_MOVE_BOTTOM, 0xe74b),
    (ID_JOB_LOG, 0xe8a5),
    (ID_JOB_ERROR, 0xe783),
    (ID_REMOVE, 0xe74d),
];

/// Starts a new group in a menu: a separator after the last item, unless the
/// menu is empty or already ends with one.
unsafe fn separate(menu: HMENU) {
    let last = GetMenuItemCount(menu) - 1;
    if last >= 0 && GetMenuState(menu, last as u32, MF_BYPOSITION) & MF_SEPARATOR == 0 {
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
    }
}

unsafe fn show_job_menu(ui: &mut MainUi, position: LPARAM) {
    let mut point = POINT {
        x: loword(position as usize) as i16 as i32,
        y: hiword(position as usize) as i16 as i32,
    };
    if position != -1 {
        let mut hit: LVHITTESTINFO = zeroed();
        hit.pt = point;
        ScreenToClient(ui.list, &mut hit.pt);
        let index = SendMessageW(ui.list, LVM_HITTEST, 0, &mut hit as *mut _ as LPARAM);
        if index < 0 {
            return;
        }
        let mut item: LVITEMW = zeroed();
        item.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
        // A right-click inside the current multi-selection keeps it, so batch
        // actions stay reachable; any other row becomes the new selection.
        if SendMessageW(
            ui.list,
            LVM_GETITEMSTATE,
            index as usize,
            LVIS_SELECTED as isize,
        ) == 0
        {
            SendMessageW(
                ui.list,
                LVM_SETITEMSTATE,
                usize::MAX,
                &item as *const _ as LPARAM,
            );
        }
        item.state = LVIS_SELECTED | LVIS_FOCUSED;
        SendMessageW(
            ui.list,
            LVM_SETITEMSTATE,
            index as usize,
            &item as *const _ as LPARAM,
        );
    } else {
        let index = SendMessageW(
            ui.list,
            LVM_GETNEXTITEM,
            usize::MAX,
            LVNI_SELECTED as LPARAM,
        );
        if index < 0 {
            return;
        }
        let mut rect: RECT = zeroed();
        rect.left = LVIR_BOUNDS as i32;
        SendMessageW(
            ui.list,
            LVM_GETITEMRECT,
            index as usize,
            &mut rect as *mut _ as LPARAM,
        );
        point = POINT {
            x: rect.left,
            y: rect.bottom,
        };
        ClientToScreen(ui.list, &mut point);
    }
    // Actions follow current engine state, independently of the last painted row.
    let snapshot = ui.app.snapshot();
    let jobs: Vec<&Job> = selected_ids(ui)
        .iter()
        .filter_map(|id| snapshot.jobs.iter().find(|job| &job.id == id))
        .collect();
    let Some(first) = jobs.first().copied() else {
        return;
    };
    let menu = CreatePopupMenu();
    let (error, glyphs) = if modern() {
        modern_job_menu(ui, menu, &jobs)
    } else {
        (classic_job_menu(ui, menu, &jobs), Vec::new())
    };
    let command = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
        point.x,
        point.y,
        0,
        ui.hwnd,
        null(),
    ) as i32;
    DestroyMenu(menu);
    for bitmap in glyphs {
        DeleteObject(bitmap as HGDIOBJ);
    }
    PostMessageW(ui.hwnd, WM_NULL, 0, 0);
    if command == ID_JOB_ERROR {
        if let Some(error) = error {
            message(
                ui.hwnd,
                &without_component_names(&error, &job_own_text(first, &ui.app.paths().base_dir)),
                crate::i18n::ui("Hata ayrıntısı", "Error details"),
                MB_OK | MB_ICONERROR,
            );
        }
    } else if command == ID_JOB_LOG {
        show_job_log(ui.hwnd, ui.app.clone(), &first.id, &first.name);
    } else if command != 0 {
        main_command(ui, command, 0);
    }
}

/// The Classic row menu: the commands in their plain order. Returns the
/// job's error for Error details.
unsafe fn classic_job_menu(ui: &MainUi, menu: HMENU, jobs: &[&Job]) -> Option<String> {
    let (Some(first), count) = (jobs.first().copied(), jobs.len()) else {
        return None;
    };
    let mut error = None;
    if count == 1 {
        let job = first;
        if job.state == JobState::Completed && job.remove_requested.is_none() {
            append(menu, ID_OPEN_FILE, crate::i18n::ui("Aç", "Open"));
        }
        if job.remove_requested.is_none() {
            append(
                menu,
                ID_OPEN_FOLDER,
                crate::i18n::ui("Klasörde göster", "Show in folder"),
            );
        }
        if source_refresh_available(job) {
            append(
                menu,
                ID_SOURCE_REFRESH,
                crate::i18n::ui("Kaynak adresini yenile...", "Refresh source address..."),
            );
        }
        if can_pause_or_resume(job) {
            append(
                menu,
                ID_PAUSE_RESUME,
                match job.state {
                    JobState::Paused => crate::i18n::ui("Sürdür", "Resume"),
                    JobState::Failed | JobState::Cancelled => {
                        crate::i18n::ui("Yeniden dene", "Retry")
                    }
                    JobState::AwaitingSource => crate::i18n::ui(
                        "Yenilemeyi iptal et ve duraklat",
                        "Cancel refresh and pause",
                    ),
                    _ => crate::i18n::ui("Duraklat", "Pause"),
                },
            );
        }
        if recording_live(job) {
            append(
                menu,
                ID_FINISH_RECORDING,
                crate::i18n::ui(
                    "Canlı kaydı bitir ve kaydet",
                    "Finish live recording and keep it",
                ),
            );
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        append(
            menu,
            ID_COPY_URL,
            crate::i18n::ui("Adresi kopyala", "Copy address"),
        );
        append(
            menu,
            ID_REDOWNLOAD,
            crate::i18n::ui(
                "Aynı klasöre yeniden indir",
                "Download again to the same folder",
            ),
        );
        if job.state == JobState::Completed && job.remove_requested.is_none() {
            append(
                menu,
                ID_RENAME,
                crate::i18n::ui("Yeniden adlandır...", "Rename..."),
            );
        }
        if !job.state.is_terminal() && job.remove_requested.is_none() {
            AppendMenuW(
                menu,
                MF_STRING | if job.open_when_done { MF_CHECKED } else { 0 },
                ID_OPEN_WHEN_DONE as usize,
                wide(crate::i18n::ui("Tamamlanınca aç", "Open when done")).as_ptr(),
            );
            if matches!(
                job.state,
                JobState::Queued | JobState::Scheduled | JobState::Paused
            ) {
                append(
                    menu,
                    ID_START_NOW,
                    crate::i18n::ui("Hemen başlat", "Start now"),
                );
            }
        }
        append(
            menu,
            ID_MOVE_TOP,
            crate::i18n::ui("En üste taşı\tAlt+Home", "Move to top\tAlt+Home"),
        );
        append(
            menu,
            ID_MOVE_BOTTOM,
            crate::i18n::ui("En alta taşı\tAlt+End", "Move to bottom\tAlt+End"),
        );
        if !ui.ui_mode.is_simple() && ui.snapshot.settings.queues.len() > 1 {
            let queues = CreatePopupMenu();
            for (index, queue) in ui.snapshot.settings.queues.iter().enumerate().take(64) {
                let current = job.request.queue_id.as_deref() == Some(queue.id.as_str());
                AppendMenuW(
                    queues,
                    MF_STRING | if current { MF_CHECKED } else { 0 },
                    (ID_QUEUE_BASE + index as i32) as usize,
                    // A queue named "Work & home" must not turn into a mnemonic.
                    wide(&queue.display_name().replace('&', "&&")).as_ptr(),
                );
            }
            AppendMenuW(
                menu,
                MF_POPUP,
                queues as usize,
                wide(crate::i18n::ui("Kuyruğa taşı", "Move to queue")).as_ptr(),
            );
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        if job.remove_requested.is_none() {
            append(menu, ID_REMOVE, crate::i18n::ui("Kaldır...", "Remove..."));
        }
        if !ui.ui_mode.is_simple() {
            append(
                menu,
                ID_JOB_LOG,
                crate::i18n::ui("İş günlüğünü göster...", "Show job log..."),
            );
        }
        error = job.error.clone();
        if error.is_some() {
            append(
                menu,
                ID_JOB_ERROR,
                crate::i18n::ui("Hata ayrıntısı", "Error details"),
            );
        }
    } else {
        let openable = jobs
            .iter()
            .filter(|job| job.state == JobState::Completed && job.remove_requested.is_none())
            .count();
        if openable > 0 {
            append(
                menu,
                ID_OPEN_FILE,
                &format!("{} ({openable})", crate::i18n::ui("Aç", "Open")),
            );
        }
        let foldered = jobs
            .iter()
            .filter(|job| job.remove_requested.is_none())
            .count();
        if foldered > 0 {
            append(
                menu,
                ID_OPEN_FOLDER,
                &format!(
                    "{} ({foldered})",
                    crate::i18n::ui("Klasörde göster", "Show in folder")
                ),
            );
        }
        let renewable = jobs
            .iter()
            .filter(|job| source_refresh_available(job))
            .count();
        if renewable > 0 {
            append(
                menu,
                ID_SOURCE_REFRESH,
                &format!(
                    "{} ({renewable})",
                    crate::i18n::ui("Kaynak adresini yenile...", "Refresh source address...")
                ),
            );
        }
        let pausable: Vec<&&Job> = jobs.iter().filter(|job| can_pause_or_resume(job)).collect();
        if !pausable.is_empty() {
            let resumable = pausable
                .iter()
                .filter(|job| {
                    matches!(
                        job.state,
                        JobState::Paused | JobState::Failed | JobState::Cancelled
                    )
                })
                .count();
            let label = if resumable == pausable.len() {
                format!(
                    "{} ({})",
                    crate::i18n::ui("Sürdür", "Resume"),
                    pausable.len()
                )
            } else if resumable == 0 {
                format!(
                    "{} ({})",
                    crate::i18n::ui("Duraklat", "Pause"),
                    pausable.len()
                )
            } else {
                format!(
                    "{} ({})",
                    crate::i18n::ui("Duraklat / Sürdür", "Pause / Resume"),
                    pausable.len()
                )
            };
            append(menu, ID_PAUSE_RESUME, &label);
        }
        append(
            menu,
            ID_COPY_URL,
            &format!(
                "{} ({count})",
                crate::i18n::ui("Adresleri kopyala", "Copy addresses")
            ),
        );
        append(
            menu,
            ID_START_NOW,
            &format!("{} ({count})", crate::i18n::ui("Hemen başlat", "Start now")),
        );
        append(
            menu,
            ID_MOVE_TOP,
            crate::i18n::ui("En üste taşı\tAlt+Home", "Move to top\tAlt+Home"),
        );
        append(
            menu,
            ID_MOVE_BOTTOM,
            crate::i18n::ui("En alta taşı\tAlt+End", "Move to bottom\tAlt+End"),
        );
        if foldered > 0 {
            append(
                menu,
                ID_REMOVE,
                &format!("{} ({foldered})", crate::i18n::ui("Kaldır...", "Remove...")),
            );
        }
    }
    error
}

/// The Modern row menu: the commands grouped with separators, their
/// shortcuts and Segoe Fluent glyphs. Returns the job's error for Error
/// details and the glyph bitmaps, which the caller deletes once the menu closed.
unsafe fn modern_job_menu(
    ui: &MainUi,
    menu: HMENU,
    jobs: &[&Job],
) -> (Option<String>, Vec<HBITMAP>) {
    let (Some(first), count) = (jobs.first().copied(), jobs.len()) else {
        return (None, Vec::new());
    };
    let mut error = None;
    // Pause, play, or the refresh arrows of a retry.
    let mut pause_glyph = 0xe769u16;
    // Groups: open, run, address and copy, queue place, diagnosis, removal.
    if count == 1 {
        let job = first;
        if job.state == JobState::Completed && job.remove_requested.is_none() {
            append(
                menu,
                ID_OPEN_FILE,
                &format!("{}\tEnter", crate::i18n::ui("Aç", "Open")),
            );
        }
        if job.remove_requested.is_none() {
            append(
                menu,
                ID_OPEN_FOLDER,
                crate::i18n::ui("Klasörde göster", "Show in folder"),
            );
        }
        separate(menu);
        if can_pause_or_resume(job) {
            pause_glyph = match job.state {
                JobState::Paused => 0xe768,
                JobState::Failed | JobState::Cancelled => 0xe72c,
                _ => 0xe769,
            };
            let label = match job.state {
                JobState::Paused => crate::i18n::ui("Sürdür", "Resume"),
                JobState::Failed | JobState::Cancelled => crate::i18n::ui("Yeniden dene", "Retry"),
                JobState::AwaitingSource => crate::i18n::ui(
                    "Yenilemeyi iptal et ve duraklat",
                    "Cancel refresh and pause",
                ),
                _ => crate::i18n::ui("Duraklat", "Pause"),
            };
            append(menu, ID_PAUSE_RESUME, &format!("{label}\tSpace"));
        }
        if !job.state.is_terminal()
            && job.remove_requested.is_none()
            && matches!(
                job.state,
                JobState::Queued | JobState::Scheduled | JobState::Paused
            )
        {
            append(
                menu,
                ID_START_NOW,
                crate::i18n::ui("Hemen başlat", "Start now"),
            );
        }
        if recording_live(job) {
            append(
                menu,
                ID_FINISH_RECORDING,
                crate::i18n::ui(
                    "Canlı kaydı bitir ve kaydet",
                    "Finish live recording and keep it",
                ),
            );
        }
        if source_refresh_available(job) {
            append(
                menu,
                ID_SOURCE_REFRESH,
                crate::i18n::ui("Kaynak adresini yenile...", "Refresh source address..."),
            );
        }
        if !job.state.is_terminal() && job.remove_requested.is_none() {
            AppendMenuW(
                menu,
                MF_STRING | if job.open_when_done { MF_CHECKED } else { 0 },
                ID_OPEN_WHEN_DONE as usize,
                wide(crate::i18n::ui("Tamamlanınca aç", "Open when done")).as_ptr(),
            );
        }
        separate(menu);
        append(
            menu,
            ID_COPY_URL,
            crate::i18n::ui("Adresi kopyala", "Copy address"),
        );
        append(
            menu,
            ID_REDOWNLOAD,
            crate::i18n::ui(
                "Aynı klasöre yeniden indir",
                "Download again to the same folder",
            ),
        );
        if job.state == JobState::Completed && job.remove_requested.is_none() {
            append(
                menu,
                ID_RENAME,
                crate::i18n::ui("Yeniden adlandır...", "Rename..."),
            );
        }
        separate(menu);
        append(
            menu,
            ID_MOVE_TOP,
            crate::i18n::ui("En üste taşı\tAlt+Home", "Move to top\tAlt+Home"),
        );
        append(
            menu,
            ID_MOVE_BOTTOM,
            crate::i18n::ui("En alta taşı\tAlt+End", "Move to bottom\tAlt+End"),
        );
        if !ui.ui_mode.is_simple() && ui.snapshot.settings.queues.len() > 1 {
            let queues = CreatePopupMenu();
            for (index, queue) in ui.snapshot.settings.queues.iter().enumerate().take(64) {
                let current = job.request.queue_id.as_deref() == Some(queue.id.as_str());
                AppendMenuW(
                    queues,
                    MF_STRING | if current { MF_CHECKED } else { 0 },
                    (ID_QUEUE_BASE + index as i32) as usize,
                    // A queue named "Work & home" must not turn into a mnemonic.
                    wide(&queue.display_name().replace('&', "&&")).as_ptr(),
                );
            }
            AppendMenuW(
                menu,
                MF_POPUP,
                queues as usize,
                wide(crate::i18n::ui("Kuyruğa taşı", "Move to queue")).as_ptr(),
            );
        }
        separate(menu);
        if !ui.ui_mode.is_simple() {
            append(
                menu,
                ID_JOB_LOG,
                crate::i18n::ui("İş günlüğünü göster...", "Show job log..."),
            );
        }
        error = job.error.clone();
        if error.is_some() {
            append(
                menu,
                ID_JOB_ERROR,
                crate::i18n::ui("Hata ayrıntısı", "Error details"),
            );
        }
        separate(menu);
        if job.remove_requested.is_none() {
            append(
                menu,
                ID_REMOVE,
                &format!("{}\tDelete", crate::i18n::ui("Kaldır...", "Remove...")),
            );
        }
    } else {
        let openable = jobs
            .iter()
            .filter(|job| job.state == JobState::Completed && job.remove_requested.is_none())
            .count();
        if openable > 0 {
            append(
                menu,
                ID_OPEN_FILE,
                &format!("{} ({openable})\tEnter", crate::i18n::ui("Aç", "Open")),
            );
        }
        let foldered = jobs
            .iter()
            .filter(|job| job.remove_requested.is_none())
            .count();
        if foldered > 0 {
            append(
                menu,
                ID_OPEN_FOLDER,
                &format!(
                    "{} ({foldered})",
                    crate::i18n::ui("Klasörde göster", "Show in folder")
                ),
            );
        }
        separate(menu);
        // The command toggles each job it can act on, as the button does.
        let acting = pause_resume_plan(jobs).len();
        if acting > 0 {
            let label = match pause_verb(jobs) {
                PauseVerb::Resume => {
                    pause_glyph = 0xe768;
                    crate::i18n::ui("Sürdür", "Resume")
                }
                PauseVerb::Pause => crate::i18n::ui("Duraklat", "Pause"),
                PauseVerb::Both => crate::i18n::ui("Duraklat / Sürdür", "Pause / Resume"),
            };
            append(menu, ID_PAUSE_RESUME, &format!("{label} ({acting})\tSpace"));
        }
        append(
            menu,
            ID_START_NOW,
            &format!("{} ({count})", crate::i18n::ui("Hemen başlat", "Start now")),
        );
        let renewable = jobs
            .iter()
            .filter(|job| source_refresh_available(job))
            .count();
        if renewable > 0 {
            append(
                menu,
                ID_SOURCE_REFRESH,
                &format!(
                    "{} ({renewable})",
                    crate::i18n::ui("Kaynak adresini yenile...", "Refresh source address...")
                ),
            );
        }
        separate(menu);
        append(
            menu,
            ID_COPY_URL,
            &format!(
                "{} ({count})",
                crate::i18n::ui("Adresleri kopyala", "Copy addresses")
            ),
        );
        separate(menu);
        append(
            menu,
            ID_MOVE_TOP,
            crate::i18n::ui("En üste taşı\tAlt+Home", "Move to top\tAlt+Home"),
        );
        append(
            menu,
            ID_MOVE_BOTTOM,
            crate::i18n::ui("En alta taşı\tAlt+End", "Move to bottom\tAlt+End"),
        );
        separate(menu);
        if foldered > 0 {
            append(
                menu,
                ID_REMOVE,
                &format!(
                    "{} ({foldered})\tDelete",
                    crate::i18n::ui("Kaldır...", "Remove...")
                ),
            );
        }
    }
    let last = GetMenuItemCount(menu) - 1;
    if last >= 0 && GetMenuState(menu, last as u32, MF_BYPOSITION) & MF_SEPARATOR != 0 {
        DeleteMenu(menu, last as u32, MF_BYPOSITION);
    }
    let mut table = JOB_MENU_GLYPHS.to_vec();
    table.push((ID_PAUSE_RESUME, pause_glyph));
    let glyphs = set_menu_glyphs(menu, ui.hwnd, ui.dpi, &table);
    (error, glyphs)
}

unsafe fn add_tray(ui: &mut MainUi) {
    let mut data: NOTIFYICONDATAW = zeroed();
    data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = ui.hwnd;
    data.uID = TRAY_ID;
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = ui.icon;
    copy_wide(&mut data.szTip, "SSDownload");
    if Shell_NotifyIconW(NIM_ADD, &data) != 0 {
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        Shell_NotifyIconW(NIM_SETVERSION, &data);
        ui.tray_added = true;
    }
}
/// Tries to add the tray icon again after a failed attempt, from the refresh
/// tick: the wait doubles from 2 s up to a minute, so a missing shell is not
/// hammered. A window hidden with no icon could not be brought back.
unsafe fn retry_tray(ui: &mut MainUi) {
    if ui.tray_added {
        ui.tray_retry = None;
        return;
    }
    let now = Instant::now();
    if ui.tray_retry.is_some_and(|(at, _)| now < at) {
        return;
    }
    add_tray(ui);
    if ui.tray_added {
        ui.tray_retry = None;
        // The tooltip and the progress icon are rewritten on the next change.
        ui.tray_key.clear();
        return;
    }
    let wait = ui.tray_retry.map_or(Duration::from_secs(2), |(_, last)| {
        (last * 2).min(Duration::from_secs(60))
    });
    ui.tray_retry = Some((now + wait, wait));
}
unsafe fn remove_tray(ui: &mut MainUi) {
    if ui.tray_added {
        let mut data: NOTIFYICONDATAW = zeroed();
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = ui.hwnd;
        data.uID = TRAY_ID;
        Shell_NotifyIconW(NIM_DELETE, &data);
        ui.tray_added = false;
    }
}
fn copy_wide<const N: usize>(dest: &mut [u16; N], src: &str) {
    let value: Vec<u16> = src.encode_utf16().take(N - 1).collect();
    dest[..value.len()].copy_from_slice(&value);
    dest[value.len()] = 0;
}
unsafe fn notify(ui: &MainUi, title: &str, body: &str, error: bool) -> bool {
    if !ui.tray_added || (!error && ui.quiet_until.is_some_and(|until| until > Instant::now())) {
        return false;
    }
    ui.balloon_is_completion.set(false);
    let mut data: NOTIFYICONDATAW = zeroed();
    data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = ui.hwnd;
    data.uID = TRAY_ID;
    data.uFlags = NIF_INFO;
    copy_wide(&mut data.szInfoTitle, title);
    copy_wide(&mut data.szInfo, body);
    data.dwInfoFlags = if error { NIIF_ERROR } else { NIIF_INFO };
    Shell_NotifyIconW(NIM_MODIFY, &data);
    true
}
/// Glyphs of the tray menu's commands in the Modern theme (Segoe Fluent Icons):
/// OpenInNewWindow, BackToWindow, Add, Paste, Bulleted list, Pause, Play,
/// Settings, Sync, Download, FolderOpen and Cancel. The commands that carry a
/// check mark have none.
const TRAY_MENU_GLYPHS: [(i32, u16); 12] = [
    (ID_TRAY_SHOW, 0xe8a7),
    (ID_MINI_PANEL, 0xe73f),
    (ID_TRAY_ADD, 0xe710),
    (ID_TRAY_CLIPBOARD, 0xe77f),
    (ID_BATCH, 0xe8fd),
    (ID_TRAY_PAUSE, 0xe769),
    (ID_TRAY_RESUME, 0xe768),
    (ID_SETTINGS, 0xe713),
    (ID_UPDATE_CHECK, 0xe895),
    (ID_INSTALL_UPDATE, 0xe896),
    (ID_TRAY_FOLDER, 0xe838),
    (ID_EXIT, 0xe711),
];

/// The glyph bitmaps of the tray menu's items in the Modern theme; Classic's menu has none.
unsafe fn tray_menu_glyphs(menu: HMENU, hwnd: HWND, dpi: u32) -> Vec<HBITMAP> {
    if modern() {
        set_menu_glyphs(menu, hwnd, dpi, &TRAY_MENU_GLYPHS)
    } else {
        Vec::new()
    }
}

/// The tray's right-click menu: the everyday actions without opening the window.
/// `quiet` is whether notifications are muted for the hour.
unsafe fn tray_menu(settings: &Settings, quiet: bool) -> HMENU {
    let menu = CreatePopupMenu();
    append(
        menu,
        ID_TRAY_SHOW,
        crate::i18n::ui("SSDownload'u aç", "Open SSDownload"),
    );
    append(
        menu,
        ID_MINI_PANEL,
        crate::i18n::ui("Mini panel", "Mini panel"),
    );
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    append(
        menu,
        ID_TRAY_ADD,
        crate::i18n::ui("Yeni indirme...", "New download..."),
    );
    append(
        menu,
        ID_TRAY_CLIPBOARD,
        crate::i18n::ui("Panodan ekle", "Add from clipboard"),
    );
    append(
        menu,
        ID_BATCH,
        crate::i18n::ui("Toplu indirme...", "Batch download..."),
    );
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    append(
        menu,
        ID_TRAY_PAUSE,
        crate::i18n::ui("Tümünü duraklat", "Pause all"),
    );
    append(
        menu,
        ID_TRAY_RESUME,
        crate::i18n::ui("Tümünü sürdür", "Resume all"),
    );
    let speed = CreatePopupMenu();
    for (id, label, kib) in [
        (
            ID_TRAY_SPEED_UNLIMITED,
            crate::i18n::ui("Sınırsız", "Unlimited"),
            0u64,
        ),
        (ID_TRAY_SPEED_1M, crate::i18n::ui("1 MB/sn", "1 MB/s"), 1024),
        (
            ID_TRAY_SPEED_512K,
            crate::i18n::ui("512 KB/sn", "512 KB/s"),
            512,
        ),
    ] {
        let flags = MF_STRING
            | if settings.speed_limit_kib == kib {
                MF_CHECKED
            } else {
                0
            };
        AppendMenuW(speed, flags, id as usize, wide(label).as_ptr());
    }
    let custom = ![0u64, 512, 1024].contains(&settings.speed_limit_kib);
    AppendMenuW(
        speed,
        MF_STRING | if custom { MF_CHECKED } else { 0 },
        ID_TRAY_SPEED_CUSTOM as usize,
        wide(crate::i18n::ui("Özel...", "Custom...")).as_ptr(),
    );
    AppendMenuW(
        menu,
        MF_POPUP,
        speed as usize,
        wide(crate::i18n::ui("Hız sınırı", "Speed limit")).as_ptr(),
    );
    let shutdown = settings
        .queues
        .iter()
        .find(|queue| queue.id == crate::model::DEFAULT_QUEUE_ID)
        .is_some_and(|queue| matches!(queue.completion, CompletionAction::ShutdownComputer { .. }));
    AppendMenuW(
        menu,
        MF_STRING | if shutdown { MF_CHECKED } else { 0 },
        ID_TRAY_SHUTDOWN as usize,
        wide(crate::i18n::ui(
            "Bitince bilgisayarı kapat",
            "Shut down when done",
        ))
        .as_ptr(),
    );
    AppendMenuW(
        menu,
        MF_STRING | if quiet { MF_CHECKED } else { 0 },
        ID_TRAY_QUIET as usize,
        wide(crate::i18n::ui(
            "1 saat bildirim gösterme",
            "Mute notifications for 1 hour",
        ))
        .as_ptr(),
    );
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    append(
        menu,
        ID_SETTINGS,
        crate::i18n::ui("Ayarlar...", "Settings..."),
    );
    match crate::update::available_version() {
        Some(version) => append(
            menu,
            ID_INSTALL_UPDATE,
            &crate::i18n::ui_format!(
                "Güncellemeyi kur ({version})...",
                "Install update ({version})...",
                version = version
            ),
        ),
        None => append(
            menu,
            ID_UPDATE_CHECK,
            crate::i18n::ui("Güncellemeleri denetle...", "Check for updates..."),
        ),
    }
    append(
        menu,
        ID_TRAY_FOLDER,
        crate::i18n::ui("İndirme klasörünü aç", "Open download folder"),
    );
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    append(menu, ID_EXIT, crate::i18n::ui("Çıkış", "Exit"));
    menu
}

unsafe fn handle_tray(ui: &mut MainUi, event: u32) {
    match event {
        NIN_BALLOONUSERCLICK_ => {
            // The balloon of a completed download opens its folder; any other
            // balloon (error, progress notice, tray hint) just opens the window.
            match ui.last_completed.clone() {
                Some(id) if ui.balloon_is_completion.get() => {
                    let _ = ui.app.dispatch(Action::OpenFolder { id: Some(id) });
                }
                _ => show_main(ui),
            }
        }
        WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT | NIN_KEYSELECT => show_main(ui),
        WM_RBUTTONUP | WM_CONTEXTMENU => {
            let quiet = ui.quiet_until.is_some_and(|until| until > Instant::now());
            let menu = tray_menu(&ui.snapshot.settings, quiet);
            let mut p: POINT = zeroed();
            GetCursorPos(&mut p);
            // The menu opens on the monitor of the taskbar, which is not the window's.
            let glyphs = tray_menu_glyphs(menu, ui.hwnd, dpi_at(p));
            SetForegroundWindow(ui.hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                p.x,
                p.y,
                0,
                ui.hwnd,
                null(),
            ) as i32;
            DestroyMenu(menu);
            for bitmap in glyphs {
                DeleteObject(bitmap as HGDIOBJ);
            }
            PostMessageW(ui.hwnd, WM_NULL, 0, 0);
            if cmd != 0 {
                if IsWindowEnabled(ui.hwnd) == 0 && !tray_command_runs_under_modal(cmd) {
                    // The menu reaches the window even while a modal dialog has it
                    // disabled; a command that opens another dialog would stack it
                    // on the first one, so the open dialog is brought forward.
                    show_main(ui);
                } else {
                    main_command(ui, cmd, 0);
                }
            }
        }
        _ => {}
    }
}

/// Tray menu commands that open no dialog of their own and so stay safe while a
/// modal dialog holds the main window.
fn tray_command_runs_under_modal(id: i32) -> bool {
    matches!(
        id,
        ID_TRAY_SHOW
            | ID_TRAY_PAUSE
            | ID_TRAY_RESUME
            | ID_TRAY_SPEED_UNLIMITED
            | ID_TRAY_SPEED_1M
            | ID_TRAY_SPEED_512K
            | ID_TRAY_SHUTDOWN
            | ID_TRAY_FOLDER
            | ID_TRAY_QUIET
            | ID_MINI_PANEL
            | ID_UPDATE_CHECK
            | ID_INSTALL_UPDATE
            | ID_EXIT
    )
}

unsafe fn clipboard_text() -> String {
    if IsClipboardFormatAvailable(CF_UNICODETEXT_) == 0 || OpenClipboard(null_mut()) == 0 {
        return String::new();
    }
    let handle = GetClipboardData(CF_UNICODETEXT_);
    if handle.is_null() {
        CloseClipboard();
        return String::new();
    }
    let ptr = GlobalLock(handle) as *const u16;
    if ptr.is_null() {
        CloseClipboard();
        return String::new();
    }
    let capacity = (GlobalSize(handle) / 2).min(1_048_576);
    let mut len = 0usize;
    while len < capacity && *ptr.add(len) != 0 {
        len += 1;
    }
    let value = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
    GlobalUnlock(handle);
    CloseClipboard();
    value
}
unsafe fn clipboard_urls() -> Vec<String> {
    extract_urls(&clipboard_text())
}
unsafe fn handle_clipboard_change(ui: &mut MainUi) {
    if !ui.snapshot.settings.clipboard_watch {
        return;
    }
    if clipboard_link_to_announce(clipboard_text(), &mut ui.clipboard_sequence_text) {
        announce_clipboard_link(ui);
    }
}
/// Whether a refresh from the `shown` settings to the `next` ones has a link to announce: turning
/// clipboard watching on checks what the clipboard already holds, read with `read`.
fn link_on_watching_turned_on(
    shown: &Settings,
    next: &Settings,
    read: impl FnOnce() -> String,
    announced: &mut String,
) -> bool {
    next.clipboard_watch && !shown.clipboard_watch && clipboard_link_to_announce(read(), announced)
}
/// Whether `text` holds a link the window has neither announced nor copied itself (`announced`),
/// which `text` then becomes.
fn clipboard_link_to_announce(text: String, announced: &mut String) -> bool {
    if text.is_empty() || text == *announced {
        return false;
    }
    let found = !extract_urls(&text).is_empty();
    *announced = text;
    found
}
unsafe fn announce_clipboard_link(ui: &MainUi) {
    notify(
        ui,
        crate::i18n::ui("Bağlantı bulundu", "Link found"),
        crate::i18n::ui(
            "Yeni indirme için Ctrl+N tuşlarına basın.",
            "Press Ctrl+N for a new download.",
        ),
        false,
    );
}
/// The paths of one HDROP, without releasing it.
unsafe fn dropped_paths(drop: HDROP) -> Vec<PathBuf> {
    let count = DragQueryFileW(drop, u32::MAX, null_mut(), 0);
    (0..count)
        .map(|i| {
            let n = DragQueryFileW(drop, i, null_mut(), 0);
            let mut buf = vec![0u16; n as usize + 1];
            DragQueryFileW(drop, i, buf.as_mut_ptr(), buf.len() as u32);
            PathBuf::from(String::from_utf16_lossy(&buf[..n as usize]))
        })
        .collect()
}
unsafe fn handle_drop(ui: &MainUi, drop: HDROP) {
    let paths = dropped_paths(drop);
    DragFinish(drop);
    handle_dropped_paths(ui, paths);
}
unsafe fn handle_dropped_paths(ui: &MainUi, paths: Vec<PathBuf>) {
    use std::io::Read;
    const INPUT_LIMIT: usize = 1024 * 1024;
    let mut remaining = INPUT_LIMIT;
    let mut too_large = false;
    let mut collected = Vec::new();
    for path in paths {
        if path.extension().and_then(|v| v.to_str()).is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "url" | "txt" | "m3u" | "m3u8"
            )
        }) {
            let mut content = String::new();
            if std::fs::File::open(&path)
                .and_then(|file| file.take(remaining as u64 + 1).read_to_string(&mut content))
                .is_ok()
            {
                if content.len() > remaining {
                    too_large = true;
                    break;
                }
                remaining -= content.len();
                collected.extend(extract_urls(&content));
            }
        } else if let Some(s) = path.to_str() {
            collected.extend(extract_urls(s));
        }
    }
    if too_large {
        message(
            ui.hwnd,
            crate::i18n::ui(
                "Bırakılan metin dosyaları toplam 1 MiB sınırını aşıyor.",
                "The dropped text files exceed the combined 1 MiB limit.",
            ),
            crate::i18n::ui("Sürükle ve bırak", "Drag and drop"),
            MB_OK | MB_ICONINFORMATION,
        );
        return;
    }
    if !collected.is_empty() {
        show_add_dialog(ui.hwnd, ui.app.clone(), collected.join("\r\n"), false);
    } else {
        message(
            ui.hwnd,
            crate::i18n::ui(
                "Bırakılan öğelerde HTTP/HTTPS bağlantısı bulunamadı.",
                "No HTTP/HTTPS link was found in the dropped items.",
            ),
            crate::i18n::ui("Sürükle ve bırak", "Drag and drop"),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}
/// Chrome colours of the dark scheme. Every dark surface, frame and separator
/// in the application comes from this list so the scheme stays one palette.
const DARK_BACKGROUND: u32 = 0x202020;
const DARK_SURFACE: u32 = 0x333333;
const DARK_BORDER: u32 = 0x4d4d4d;
const DARK_TEXT: u32 = 0xeeeeee;
const DARK_MUTED: u32 = 0xa0a0a0;
const DARK_SELECTION: u32 = 0x6f4f2f; // COLORREF: renders RGB(47,79,111)
/// The same fill, dimmed, for the rest of a multi selection (COLORREF is BGR:
/// this renders RGB(31,42,51)).
const DARK_SELECTION_DIM: u32 = 0x332a1f;
const DARK_ACCENT: u32 = 0xa86e2f; // COLORREF: renders RGB(47,110,168)
/// Link text; lighter than the accent so it reads on the dark surface.
const DARK_LINK: u32 = 0xffcd60; // COLORREF: renders RGB(96,205,255)
/// Tab strip of the settings dialog.
const S_TABS: i32 = 2100;
const S_DIR: i32 = 2101;
const S_BROWSE: i32 = 2102;
const S_MAX_ACTIVE: i32 = 2103;
const S_CONNECTIONS: i32 = 2104;
const S_PER_HOST: i32 = 2105;
const S_SPEED: i32 = 2106;
const S_RETRY: i32 = 2107;
const S_MEDIA_FRAGMENTS: i32 = 2108;
const S_EMBED_TAGS: i32 = 2109;
const S_CLIPBOARD: i32 = 2110;
const S_TRAY: i32 = 2111;
const S_STARTUP: i32 = 2112;
const S_NOTIFY: i32 = 2113;
const S_SCHEDULE: i32 = 2114;
const S_START: i32 = 2115;
const S_END: i32 = 2116;
const S_COLOR_MODE: i32 = 2117;
const S_OK: i32 = 2118;
const S_UPDATE_CHECK: i32 = 2119;
const S_LOG_LEVEL: i32 = 2120;
const S_LOG_HOSTS: i32 = 2121;
/// Surface depth of the settings dialog itself and the browser-entry toggle,
/// both on the Genel page.
const S_UI_MODE: i32 = 2122;
const S_SITE_ENTRIES: i32 = 2123;
/// Interface language selector on the Genel page.
const S_UI_LANGUAGE: i32 = 2124;
const S_PROXY_MODE: i32 = 2125;
const S_PROXY_URL: i32 = 2126;
const S_PROXY_USER: i32 = 2127;
const S_PROXY_PASS: i32 = 2128;
const S_SPEED_SCHEDULE: i32 = 2129;
const S_SPEED_START: i32 = 2130;
const S_SPEED_END: i32 = 2131;
const S_SPEED_KIB: i32 = 2132;
const S_KEEP_AWAKE: i32 = 2133;
const S_SOUND: i32 = 2134;
const S_TAKEOVER: i32 = 2135;
const S_CARD: i32 = 2136;
const S_METERED: i32 = 2137;
const S_HOTKEY: i32 = 2138;
const S_DOUBLE_CLICK: i32 = 2139;
const S_HISTORY: i32 = 2140;
const S_BATTERY_SAVER: i32 = 2141;
const S_THEME: i32 = 2142;
/// The entries of the colour mode box on the Genel page, in the order it lists them.
const COLOR_MODES: [ColorMode; 3] = [ColorMode::Light, ColorMode::Dark, ColorMode::System];
const S_BAR: i32 = 2143;
const SP_EDIT: i32 = 2701;
const RN_EDIT: i32 = 2703;
const RN_OK: i32 = 2704;
const P_MINI: i32 = 2451;
const P_PIN: i32 = 2452;
const SP_OK: i32 = 2702;
const L_LIST: i32 = 2711;
const L_HOST: i32 = 2712;
const L_USER: i32 = 2713;
const L_PASS: i32 = 2714;
const L_ALLOW_HTTP: i32 = 2715;
const L_ADD: i32 = 2716;
const L_REMOVE: i32 = 2717;
const L_SAVE: i32 = 2718;
const T_STATUS: i32 = 2201;
const T_PROGRESS: i32 = 2202;
const T_INSTALL: i32 = 2203;
const T_UPDATE: i32 = 2204;
const T_BROWSER: i32 = 2205;
const M_SUMMARY: i32 = 2301;
const M_KIND: i32 = 2302;
const M_FORMAT: i32 = 2303;
const M_AUDIO: i32 = 2304;
const M_NAME: i32 = 2311;
const M_PLAYLIST: i32 = 2306;
const M_QUEUE: i32 = 2307;
const M_RENEW_JOB: i32 = 2308;
const M_RENEW_RESTART: i32 = 2309;
const M_RENEW: i32 = 2310;
/// "Hata bildir" on the picker: hidden until the analysis itself failed, so the
/// normal flow never shows a button that cannot do anything.
const M_REPORT: i32 = 2312;
const M_MP3: i32 = 2313;
const M_REMEMBER: i32 = 2314;
const M_PLAYLIST_ITEMS: i32 = 2315;
const M_THUMBNAIL: i32 = 2316;
const M_FROM_START: i32 = 2317;
const M_EMBED_TAGS: i32 = 2318;
/// A background thumbnail load hands its bitmap to the picker (lparam = HBITMAP).
pub(super) const WM_THUMBNAIL: u32 = WM_APP + 40;

/// The queued handoff's own window (`DialogKind::Progress`). These ids are the
/// stable contract automation drives: status text, its progress bar, the
/// pause/resume/retry button, cancel, the two output actions and close.
const P_STATUS: i32 = 2440;
const P_PROGRESS: i32 = 2441;
const P_ACTION: i32 = 2442;
const P_CANCEL: i32 = 2443;
const P_OPEN_FILE: i32 = 2444;
const P_OPEN_FOLDER: i32 = 2445;
const P_CLOSE: i32 = 2446;
/// Playlist rows, the summary line and the close hint: ids beyond the driven
/// contract, so a handoff that returned several jobs is worked one by one
/// instead of being watched through an arbitrary first one.
const P_SUMMARY: i32 = 2447;
const P_LIST: i32 = 2448;
const P_HINT: i32 = 2449;
/// "Hata bildir" on the job view: hidden while the watched job is fine.
const P_REPORT: i32 = 2450;
/// "Show details" / "Hide details": shows or hides the status text.
const P_DETAILS: i32 = 2453;
/// The bar that shows which parts of the file have arrived.
const P_SEGMENTS: i32 = 2454;
/// The source line under the file name.
const P_SOURCE: i32 = 2455;
/// The first of the values of `JOB_FACTS`, one id each in that order.
const P_FACTS: i32 = 2456;

struct AddFields {
    urls: HWND,
    dir: HWND,
    filename: HWND,
    kind: HWND,
    kind_values: Vec<DownloadKind>,
    connections: HWND,
    checksum: HWND,
    schedule: HWND,
    initial: String,
    analyze_first: bool,
    advanced: bool,
}
struct WizardFields {
    modes: UsageModes,
    simple: bool,
    modern: bool,
    /// Lines the introduction wraps to.
    intro_lines: i32,
    /// Explanation lines the card rows need beyond one per row.
    caption_lines: i32,
    video: HWND,
    file: HWND,
    audio: HWND,
    simple_card: HWND,
    advanced_card: HWND,
    classic_card: HWND,
    modern_card: HWND,
    /// The restart note beside the theme heading; only a wizard opened while
    /// the main window exists has one.
    note: HWND,
    start: HWND,
}
struct SettingsFields {
    value: Settings,
    opened: Settings,
    dir: HWND,
    max_active: HWND,
    connections: HWND,
    media_fragments: HWND,
    per_host: HWND,
    speed: HWND,
    retry: HWND,
    clipboard: HWND,
    tray: HWND,
    startup: HWND,
    notify: HWND,
    schedule: HWND,
    start: HWND,
    end: HWND,
    /// The colour mode box and its label; its entries are `COLOR_MODES` in order.
    color_mode: HWND,
    color_mode_label: HWND,
    /// The theme box, its label and the note that it applies after a restart.
    theme: HWND,
    theme_label: HWND,
    theme_note: HWND,
    mode_video: HWND,
    mode_file: HWND,
    mode_audio: HWND,
    browser_transfer: HWND,
    update_check: HWND,
    log_level: HWND,
    log_hosts: HWND,
    ui_mode: HWND,
    site_entries: HWND,
    ui_language: HWND,
    proxy_mode: HWND,
    proxy_url: HWND,
    proxy_user: HWND,
    proxy_pass: HWND,
    speed_schedule: HWND,
    speed_start: HWND,
    speed_end: HWND,
    speed_kib: HWND,
    embed_tags: HWND,
    keep_awake: HWND,
    sound: HWND,
    takeover: HWND,
    completion_card: HWND,
    metered: HWND,
    battery_saver: HWND,
    hotkey: HWND,
    double_click: HWND,
    history: HWND,
}
struct ToolsFields {
    status: HWND,
    progress: HWND,
    install: HWND,
    update: HWND,
    last_render: String,
}
struct QueueFields {
    list: HWND,
    ids: Vec<String>,
    name: HWND,
    concurrency: HWND,
    completion: HWND,
    countdown: HWND,
    enabled: HWND,
    windows: HWND,
    quota: HWND,
    program: HWND,
    arguments: HWND,
    delay: HWND,
    job_id: Option<String>,
}
struct RuleFields {
    list: HWND,
    ids: Vec<String>,
    host: HWND,
    dir: HWND,
    subdomains: HWND,
    file: HWND,
    video: HWND,
    audio: HWND,
    priority: HWND,
}
struct SpeedFields {
    ids: Vec<String>,
    initial: u64,
    edit: HWND,
    /// The lines Modern gives the label: one until it is measured.
    label_lines: i32,
}
struct RenameFields {
    id: String,
    initial: String,
    edit: HWND,
}
struct LoginFields {
    logins: Vec<crate::model::SiteLogin>,
    list: HWND,
    host: HWND,
    user: HWND,
    pass: HWND,
    allow_http: HWND,
}
struct CrawlerFields {
    url: HWND,
    depth: HWND,
    pages: HWND,
    candidates: HWND,
    list: HWND,
    result: Option<SiteCrawlResult>,
    /// The request id of the scan that runs and where its result arrives.
    pending: Option<(
        String,
        std::sync::mpsc::Receiver<std::result::Result<SiteCrawlResult, String>>,
    )>,
}
struct SyncFields {
    list: HWND,
    ids: Vec<String>,
    url: HWND,
    dir: HWND,
    interval: HWND,
    overwrite: HWND,
    enabled: HWND,
}
struct MediaFields {
    base: AddRequest,
    /// Session preference: the user explicitly chose to embed no subtitle track.
    subtitle_none: bool,
    /// Whether the browser handoff carried this site's session cookies: `None`
    /// for a handoff-less analysis, where no grant was asked for.
    session_consent: Option<bool>,
    summary: HWND,
    /// Editable file name the selection will be saved under.
    name: HWND,
    kind: HWND,
    kind_values: Vec<(DownloadKind, Option<String>)>,
    format: HWND,
    audio: HWND,
    audio_tracks: HWND,
    subtitles: HWND,
    external_url: HWND,
    external_language: HWND,
    external_label: HWND,
    external_kind: HWND,
    external_default: HWND,
    external_list: HWND,
    full_verification: HWND,
    embed_tags: HWND,
    playlist: HWND,
    /// Pending source-retry jobs this handoff can rebind, in combo order.
    renew_job: HWND,
    renew_restart: HWND,
    renew_ids: Vec<String>,
    video_formats: Vec<Option<MediaFormat>>,
    audio_values: Vec<AudioSelection>,
    /// The analysis the controls were filled from.
    info: MediaInfo,
    /// The selected streams' total size, below the quality list.
    size: HWND,
    subtitle_values: Vec<SubtitleTrack>,
    external_values: Vec<ExternalSubtitle>,
    loaded_title: String,
    /// Whether `populate_media` has filled these controls from this dialog's
    /// analysis; the queue button is offered only for the selection on screen.
    populated: bool,
    /// The engine's analysis generation this dialog was created for; a newer
    /// handoff or analysis invalidates the selection that is on screen.
    inspect_generation: u64,
    advanced: bool,
    /// Whether the report button is on screen: set from the snapshot, because
    /// only a failed analysis has anything to report.
    report_shown: bool,
    /// Failure of a report dispatch the user has not read past yet; it stays on
    /// the error line until the picker leaves the failed state instead of being
    /// overwritten by the inspection error on the next tick.
    report_error: Option<String>,
    /// Site the handoff came from, for the remembered choice.
    host: String,
    /// "Bir daha sorma" for this site: queue as soon as the analysis loads.
    auto_queue: bool,
    remember: HWND,
    /// "From the stream's beginning": offered for a live stream on a site that keeps it.
    from_start: HWND,
    from_start_offered: bool,
    playlist_items: HWND,
    thumbnail: HWND,
    thumbnail_requested: bool,
    /// What the picker shows until its analysis loads: a title, the line
    /// under it and a moving bar.
    prep_title: HWND,
    prep_detail: HWND,
    prep_bar: HWND,
    /// The preparing title's semibold face; the window owns it.
    title_font: HFONT,
    /// The form's controls the preparing state hides. Empty once the form
    /// shows, when the analysis loads or Advanced options opens.
    held: Vec<HWND>,
}

impl Drop for MediaFields {
    fn drop(&mut self) {
        if !self.title_font.is_null() {
            unsafe { DeleteObject(self.title_font as HGDIOBJ) };
        }
    }
}
/// The job view one queued handoff turns into. It watches the exact ids
/// `Action::Add` returned, in the engine's own order: an unrelated job that
/// lands meanwhile can never take their place, and a job that is gone is
/// reported as gone instead of being shown as running.
struct ProgressFields {
    ids: Vec<String>,
    /// Index into `ids` whose detail the status area and the controls show.
    /// Filled from the playlist rows, never from a list position of the main
    /// window.
    selected: usize,
    /// Jobs whose completion was already brought to the front: a re-render of
    /// the same completed state must not pull the window forward again.
    raised: HashSet<String>,
    /// Last rendered detail text, so the read-only status is rewritten only
    /// when the engine state it shows actually changed.
    rendered: String,
    /// Last rendered playlist rows, for the same reason.
    rendered_rows: String,
    /// Last label of the pause/resume/retry button.
    action_label: String,
    /// Whether the status text shows; it opens by itself once for a failure,
    /// which `failure_shown` records.
    details: bool,
    failure_shown: bool,
    /// What the segment bar shows now.
    segments: SegmentView,
    /// The file name's semibold face; the window owns it.
    title_font: HFONT,
    summary: HWND,
    source: HWND,
    facts: [HWND; JOB_FACTS.len()],
    segment_bar: HWND,
    details_button: HWND,
    list: HWND,
    status: HWND,
    progress: HWND,
    action: HWND,
    cancel: HWND,
    open_file: HWND,
    open_folder: HWND,
    close: HWND,
    hint: HWND,
    report: HWND,
}

impl ProgressFields {
    fn new(ids: Vec<String>) -> Box<Self> {
        Box::new(ProgressFields {
            ids,
            selected: 0,
            raised: HashSet::new(),
            rendered: String::new(),
            rendered_rows: String::new(),
            action_label: String::new(),
            details: false,
            failure_shown: false,
            segments: SegmentView::default(),
            title_font: null_mut(),
            summary: null_mut(),
            source: null_mut(),
            facts: [null_mut(); JOB_FACTS.len()],
            segment_bar: null_mut(),
            details_button: null_mut(),
            list: null_mut(),
            status: null_mut(),
            progress: null_mut(),
            action: null_mut(),
            cancel: null_mut(),
            open_file: null_mut(),
            open_folder: null_mut(),
            close: null_mut(),
            hint: null_mut(),
            report: null_mut(),
        })
    }
}

impl Drop for ProgressFields {
    fn drop(&mut self) {
        if !self.title_font.is_null() {
            unsafe { DeleteObject(self.title_font as HGDIOBJ) };
        }
    }
}

/// What the job view's segment bar draws: the parts of a `total`-byte file
/// that have arrived, in the colour of the job's state.
#[derive(Clone, Default, PartialEq)]
struct SegmentView {
    parts: Vec<(u64, u64)>,
    total: u64,
    state: Option<JobState>,
}
struct EventFields {
    list: HWND,
    rendered: Vec<String>,
}
/// One download's own timeline, as written to `logs/jobs/job-<id>.jsonl`.
struct JobLogFields {
    job: String,
    list: HWND,
    rendered: Vec<String>,
}
enum DialogKind {
    Wizard(WizardFields),
    Add(AddFields),
    Settings(Box<SettingsFields>),
    Tools(ToolsFields),
    Queues(QueueFields),
    Rules(RuleFields),
    Crawler(CrawlerFields),
    Synchronization(SyncFields),
    Events(EventFields),
    JobLog(JobLogFields),
    Media(Box<MediaFields>),
    Speed(SpeedFields),
    Rename(RenameFields),
    Logins(LoginFields),
    /// What a picker becomes once its selection was queued: the same window,
    /// the same box, driven by the job ids the engine returned.
    Progress(Box<ProgressFields>),
}
struct DialogUi {
    app: App,
    hwnd: HWND,
    font: HFONT,
    error: HWND,
    dpi: u32,
    scroll_y: std::cell::Cell<i32>,
    /// Content height behind the scrollable area, zero when everything fits.
    scroll_range: std::cell::Cell<i32>,
    /// How many times the dialog has been laid out, so that a layout can tell that another one
    /// ran inside it.
    layout_pass: std::cell::Cell<u32>,
    /// Selected settings tab; other dialogs leave it at zero.
    tab: std::cell::Cell<usize>,
    /// Set by the timer when a newer handoff replaced this picker, so the
    /// create failure it causes is reported as a cancellation, not an error.
    superseded: std::cell::Cell<bool>,
    /// Nothing disables the owner for this window and no modal loop drives it:
    /// the application keeps working while it is open, so the loop that pumps
    /// its messages has to hand the window's own keyboard handling to the
    /// dialog manager (`dialog_message`).
    modeless: bool,
    /// The window owns this state box and frees it on the last message that can
    /// still reach it. Only a modeless creator sets this, and only once the
    /// window was created: until then the creating frame owns the box, because
    /// a dialog destroyed during its own WM_CREATE never reaches the callback
    /// that would free it.
    owned: bool,
    callbacks: usize,
    destroyed: bool,
    /// Browser handoff this window belongs to. While it lives the handoff stays
    /// current, so a repeated click raises this window instead of starting a
    /// second analysis, and a second window for one request cannot be opened.
    launch: Option<u64>,
    /// Raise counter of that handoff this window has already honoured.
    raise_seq: u64,
    kind: DialogKind,
    /// The logical size the layout was designed for; the window may not be
    /// shrunk below it.
    design: (i32, i32),
    /// Logical width the window was widened by because a row of buttons did
    /// not fit; the window may not be shrunk below the design plus this.
    grown: std::cell::Cell<i32>,
}

// Nested alert/file-dialog loops can destroy a modeless owner while its outer
// command handler still runs. Keep its state until that last callback returns.
struct DialogCallback(*mut DialogUi);
impl Drop for DialogCallback {
    fn drop(&mut self) {
        unsafe {
            let state = &mut *self.0;
            state.callbacks -= 1;
            if state.callbacks == 0 && state.destroyed && state.owned {
                drop(Box::from_raw(self.0));
            }
        }
    }
}

/// Everything a dialog window is created with. The modal loop and the modeless
/// picker share it, so a window is framed, sized and placed the same way in
/// both.
struct DialogRequest<'a> {
    title: &'a str,
    width: i32,
    height: i32,
    kind: DialogKind,
    origin: Option<[i32; 4]>,
    /// `(launch sequence, raise counter)` for a window that belongs to a browser
    /// handoff; `None` for the dialogs the application opens for itself.
    launch: Option<(u64, u64)>,
    /// No modal loop: nothing disables the owner and the window frees its own
    /// box when it is destroyed.
    modeless: bool,
}

/// Moves a window, keeping its size, to the centre of `origin`'s monitor, then
/// creates the dialog state it will run on. The caller owns the returned box
/// until it hands the window the ownership flag.
///
/// `None` means no window exists: either the creation failed, or a newer handoff
/// replaced this dialog inside its own WM_CREATE - which the handoff already
/// accounted for, so nothing is reported and nothing is retried. The box is
/// freed on both paths, which is why an `owned` window cannot be freed twice by
/// the destroy that gets here.
unsafe fn create_dialog(
    owner: HWND,
    app: App,
    request: DialogRequest<'_>,
) -> Option<(*mut DialogUi, HWND)> {
    let DialogRequest {
        title,
        width,
        height,
        kind,
        origin,
        launch,
        modeless,
    } = request;
    // CreateWindowExW sends WM_CREATE from inside the call, before it returns
    // and before the failure it reports can be inspected. A later handoff can
    // replace this picker inside that message, so clear the thread error here
    // and let the create handler mark the replacement; the failure branch then
    // tells a cancelled picker apart from a real create error.
    SetLastError(0);
    let (launch_seq, raise_seq) = match launch {
        Some((seq, raised)) => (Some(seq), raised),
        None => (None, 0),
    };
    let raw = Box::into_raw(Box::new(DialogUi {
        app,
        hwnd: null_mut(),
        font: null_mut(),
        error: null_mut(),
        dpi: 96,
        scroll_y: std::cell::Cell::new(0),
        scroll_range: std::cell::Cell::new(0),
        layout_pass: std::cell::Cell::new(0),
        tab: std::cell::Cell::new(0),
        superseded: std::cell::Cell::new(false),
        modeless,
        owned: false,
        callbacks: 0,
        destroyed: false,
        launch: launch_seq,
        raise_seq,
        kind,
        design: (width, height),
        grown: std::cell::Cell::new(0),
    }));
    // A window whose owner is hidden (the main window in the tray) gets its own
    // taskbar button, so a browser handoff's picker stands on its own.
    let own_button = if owner.is_null() || IsWindowVisible(owner) == 0 || IsIconic(owner) != 0 {
        WS_EX_APPWINDOW
    } else {
        0
    };
    let hwnd = CreateWindowExW(
        owned_layout(WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT | own_button),
        wide(CLASS_DIALOG).as_ptr(),
        wide(title).as_ptr(),
        WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_CLIPCHILDREN | WS_VSCROLL,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        scale(width, GetDpiForWindow(owner).max(96)),
        scale(height, GetDpiForWindow(owner).max(96)),
        owner,
        null_mut(),
        GetModuleHandleW(null()),
        raw.cast(),
    );
    if hwnd.is_null() {
        // A picker that a newer handoff replaced destroys itself during
        // WM_CREATE, so CreateWindowExW reports a failure for a cancellation
        // the handoff already accounted for. The newer launch opens its own
        // picker on the next refresh tick: nothing to report, nothing to retry.
        if (*raw).superseded.get() {
            drop(Box::from_raw(raw));
            return None;
        }
        let error = GetLastError();
        drop(Box::from_raw(raw));
        message(
            owner,
            &crate::i18n::ui_format!(
                "İletişim penceresi açılamadı (Win32 {error}).",
                "The dialog window could not be opened (Win32 {error}).",
                error = error
            ),
            "SSDownload",
            MB_OK | MB_ICONERROR,
        );
        return None;
    }
    center_window(hwnd, owner);
    if let Some(origin) = origin {
        place_window_on(hwnd, Some(origin));
    }
    if (*raw).destroyed {
        drop(Box::from_raw(raw));
        return None;
    }
    (*raw).owned = modeless;
    Some((raw, hwnd))
}

/// Opens a window that stays modeless: the owner is never disabled, the window
/// drives itself from its own timer, and it lives exactly until it is
/// destroyed. Used by the media picker, whose window has to outlive a long
/// download without holding the application.
unsafe fn show_modeless(owner: HWND, app: App, request: DialogRequest<'_>) -> HWND {
    match create_dialog(owner, app, request) {
        Some((_raw, hwnd)) => {
            ShowWindow(hwnd, SW_SHOW);
            activate_window(hwnd);
            hwnd
        }
        None => null_mut(),
    }
}

/// Brings one of this process's own windows to the front, once.
///
/// `SetForegroundWindow` is refused to a process that does not own the
/// foreground and was not granted the right to take it. A browser handoff
/// transfers that right through the bridge for the picker; a download that
/// finishes while the user is working in another application has no such grant.
/// For that case the thread input of the window that owns the foreground is
/// attached for exactly the calls that need shared input state, and detached in
/// every path including the failure one. Nothing here is global or synthetic:
/// no keystrokes are injected, no foreground-lock setting is changed, the
/// window is never made topmost, and the attach never outlives this call.
unsafe fn activate_window(hwnd: HWND) -> bool {
    if hwnd.is_null() || IsWindow(hwnd) == 0 {
        return false;
    }
    if IsIconic(hwnd) != 0 {
        ShowWindow(hwnd, SW_RESTORE);
    }
    if IsWindowVisible(hwnd) == 0 {
        ShowWindow(hwnd, SW_SHOW);
    }
    // The front of its own process's z-order; the foreground raise below is the
    // one that matters, and this one still lands when that is refused.
    SetWindowPos(
        hwnd,
        HWND_TOP,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
    );
    if SetForegroundWindow(hwnd) != 0 && GetForegroundWindow() == hwnd {
        return true;
    }
    let foreground = GetForegroundWindow();
    if foreground.is_null() || foreground == hwnd {
        return GetForegroundWindow() == hwnd;
    }
    let mut process = 0u32;
    let foreground_thread = GetWindowThreadProcessId(foreground, &mut process);
    let current_thread = GetWindowThreadProcessId(hwnd, null_mut());
    if foreground_thread == 0 || current_thread == 0 || foreground_thread == current_thread {
        return GetForegroundWindow() == hwnd;
    }
    if AttachThreadInput(foreground_thread, current_thread, 1) == 0 {
        return GetForegroundWindow() == hwnd;
    }
    BringWindowToTop(hwnd);
    let raised = SetForegroundWindow(hwnd);
    // Detached in the same call that attached it, whatever the two calls above
    // reported: shared input state is never left behind for the next window.
    AttachThreadInput(foreground_thread, current_thread, 0);
    raised != 0 && GetForegroundWindow() == hwnd
}

/// The live dialog state behind a window, when that window is one of ours. The
/// class is checked first: the user data slot only ever holds a `DialogUi` for
/// `CLASS_DIALOG` windows, and `WM_NCDESTROY` clears it before the box is
/// freed, so a window that is going away answers with nothing.
unsafe fn dialog_state(hwnd: HWND) -> *mut DialogUi {
    if hwnd.is_null() || !window_class(hwnd).eq_ignore_ascii_case(CLASS_DIALOG) {
        return null_mut();
    }
    GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut DialogUi
}

/// Runs one message through the dialog manager when it belongs to a dialog of
/// ours: keyboard navigation, the default button and Escape all come from there.
/// A modal dialog pumps its own loop through this; a modeless dialog has no loop
/// of its own, so whichever loop is pumping at the time - the main one, or a
/// modal dialog's nested one - has to run the same call for it. Messages for
/// anything else, the main window included, are left to their own window. The cards
/// of the mini views take Tab, Enter, Space and Escape from it as well, once a click has
/// activated them.
unsafe fn dialog_message(dialog: HWND, msg: &MSG) -> bool {
    if msg.hwnd.is_null() {
        return navigate(dialog, msg);
    }
    let root = GetAncestor(msg.hwnd, GA_ROOT);
    if root == dialog || window_class(root).eq_ignore_ascii_case(CLASS_CARD) {
        return navigate(root, msg);
    }
    let state = dialog_state(root);
    if state.is_null() || !(*state).modeless {
        return false;
    }
    navigate(root, msg)
}

/// `IsDialogMessageW`, and a dialog that scrolls shows the control the message
/// gave the focus to.
unsafe fn navigate(dialog: HWND, msg: &MSG) -> bool {
    if page_takes_wheel(dialog, msg) {
        return true;
    }
    let before = GetFocus();
    let handled = IsDialogMessageW(dialog, msg) != 0;
    if handled && GetFocus() != before {
        let state = dialog_state(dialog);
        if !state.is_null() {
            reveal_focus(&*state);
        }
    }
    handled
}

/// A wheel turned over a closed drop-down list of a dialog scrolls the dialog's
/// page, as it does over every other control; the list box would otherwise
/// step its selection. An open list keeps the wheel for its own items.
unsafe fn page_takes_wheel(dialog: HWND, msg: &MSG) -> bool {
    if msg.message != WM_MOUSEWHEEL || msg.hwnd.is_null() || dialog_state(dialog).is_null() {
        return false;
    }
    let combo = if window_class(msg.hwnd).eq_ignore_ascii_case("ComboBox") {
        msg.hwnd
    } else {
        GetParent(msg.hwnd)
    };
    if combo.is_null()
        || GetParent(combo) != dialog
        || !window_class(combo).eq_ignore_ascii_case("ComboBox")
        || SendMessageW(combo, CB_GETDROPPEDSTATE, 0, 0) != 0
    {
        return false;
    }
    SendMessageW(dialog, WM_MOUSEWHEEL, msg.wParam, msg.lParam);
    true
}

/// True when a window of this process other than `owner` holds the foreground:
/// a dialog that opened another window - the picker that took over the queued
/// download - must not pull the foreground back to its owner when it closes.
unsafe fn another_window_in_front(owner: HWND) -> bool {
    let foreground = GetForegroundWindow();
    if foreground.is_null() || foreground == owner {
        return false;
    }
    let mut expected = 0u32;
    let mut current = 0u32;
    GetWindowThreadProcessId(owner, &mut expected);
    GetWindowThreadProcessId(foreground, &mut current);
    expected != 0 && current == expected
}

/// Opens a modal dialog. Dialogs that must be placed on a monitor other than
/// the owner's call `run_modal_at` with an explicit origin.
unsafe fn run_modal(owner: HWND, app: App, title: &str, width: i32, height: i32, kind: DialogKind) {
    run_modal_at(owner, app, title, width, height, kind, None)
}

unsafe fn run_modal_at(
    owner: HWND,
    app: App,
    title: &str,
    width: i32,
    height: i32,
    kind: DialogKind,
    origin: Option<[i32; 4]>,
) {
    let Some((raw, hwnd)) = create_dialog(
        owner,
        app,
        DialogRequest {
            title,
            width,
            height,
            kind,
            origin,
            launch: None,
            modeless: false,
        },
    ) else {
        return;
    };
    EnableWindow(owner, 0);
    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);
    let mut msg: MSG = zeroed();
    let mut repost_quit = false;
    let mut focus = null_mut();
    while IsWindow(hwnd) != 0 {
        let got = GetMessageW(&mut msg, null_mut(), 0, 0);
        if got <= 0 {
            repost_quit = got == 0;
            break;
        }
        if IsWindow(hwnd) == 0 {
            // GetMessage delivers sent messages while it waits, so the dialog can
            // be gone before this loop sees the message that woke it. The box is
            // still ours here, but there is nothing left to drive.
            break;
        }
        // The dialog manager hands the arrow keys to the focused control, so
        // the scroll keys are taken here, on the wheel's own clamp. Modern
        // leaves them to a control that uses them itself, such as a box or a
        // text field.
        let dialog = &*raw;
        if (msg.message == WM_KEYDOWN || msg.message == WM_SYSKEYDOWN)
            && dialog.scroll_range.get() > 0
            && !(modern() && wants_arrows(&msg))
        {
            let delta = scroll_delta_for_key(msg.wParam as u16, dialog.dpi);
            if delta != 0 {
                scroll_dialog(dialog, dialog.scroll_y.get().saturating_add(delta));
                continue;
            }
        }
        if !dialog_message(hwnd, &msg) {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // A control that takes the focus scrolls into view, whether Tab or a
        // click moved it there.
        let now = GetFocus();
        if now != focus && IsWindow(hwnd) != 0 {
            focus = now;
            scroll_into_view(&*raw, now);
        }
    }
    EnableWindow(owner, 1);
    if IsWindow(owner) != 0 && !another_window_in_front(owner) {
        SetForegroundWindow(owner);
    }
    if IsWindow(hwnd) != 0 {
        // A quit request ends the loop with the dialog alive. It is destroyed
        // with its user data still in place, so WM_NCDESTROY runs the timer and
        // font cleanup and clears the slot itself; the box lives until the drop
        // below, so those frames see live state.
        DestroyWindow(hwnd);
    }
    // Single owner: the box outlives every handler and every nested frame that
    // can still touch it, and dies here.
    drop(Box::from_raw(raw));
    if repost_quit {
        PostQuitMessage(0);
    }
}
/// Work area of the monitor that contains `origin` (a full monitor rect).
unsafe fn monitor_work_area(origin: [i32; 4]) -> Option<RECT> {
    let rect = RECT {
        left: origin[0],
        top: origin[1],
        right: origin[2],
        bottom: origin[3],
    };
    let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
    let mut info: MONITORINFO = zeroed();
    info.cbSize = size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        return None;
    }
    Some(info.rcWork)
}
/// Monitor rect of the window that owns the foreground, captured when a browser
/// handoff arrives: the picker opens where the browser is.
pub fn foreground_monitor() -> Option<[i32; 4]> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info: MONITORINFO = zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return None;
        }
        Some([
            info.rcMonitor.left,
            info.rcMonitor.top,
            info.rcMonitor.right,
            info.rcMonitor.bottom,
        ])
    }
}
/// Moves a window, keeping its size, to the centre of `origin`'s monitor. Used
/// before the first show so no frame ever lands on another monitor.
unsafe fn place_window_on(hwnd: HWND, origin: Option<[i32; 4]>) {
    let Some(origin) = origin else {
        return;
    };
    let Some(area) = monitor_work_area(origin) else {
        return;
    };
    let mut wr: RECT = zeroed();
    if GetWindowRect(hwnd, &mut wr) == 0 {
        return;
    }
    let width = wr.right - wr.left;
    let height = wr.bottom - wr.top;
    let x = ((area.left + area.right) / 2 - width / 2)
        .clamp(area.left, (area.right - width).max(area.left));
    let y = ((area.top + area.bottom) / 2 - height / 2)
        .clamp(area.top, (area.bottom - height).max(area.top));
    SetWindowPos(
        hwnd,
        null_mut(),
        x,
        y,
        0,
        0,
        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
    );
}
/// This process's main window, if it exists: an instance of another profile
/// has one of the same class.
unsafe fn own_main_window() -> HWND {
    let class = wide(CLASS_MAIN);
    let mut window = null_mut();
    loop {
        window = FindWindowExW(null_mut(), window, class.as_ptr(), null());
        if window.is_null() {
            return window;
        }
        let mut process = 0;
        GetWindowThreadProcessId(window, &mut process);
        if process == GetCurrentProcessId() {
            return window;
        }
    }
}

unsafe fn center_window(hwnd: HWND, owner: HWND) {
    let mut wr: RECT = zeroed();
    if GetWindowRect(hwnd, &mut wr) == 0 {
        return;
    }
    // An ownerless alert has no rectangle to centre on, and centring on an
    // empty one puts it in the desktop's top-left corner. The application's
    // main window is the surface the user is looking at, so it anchors those
    // alerts as well as their monitor. Before that window exists (the
    // first-run wizard) the dialog stays on the monitor it opened on.
    let anchor = if !owner.is_null() && IsWindow(owner) != 0 {
        owner
    } else {
        own_main_window()
    };
    let mut or: RECT = zeroed();
    let anchored = !anchor.is_null() && GetWindowRect(anchor, &mut or) != 0;
    let monitor = MonitorFromWindow(
        if anchored { anchor } else { hwnd },
        MONITOR_DEFAULTTONEAREST,
    );
    let mut info: MONITORINFO = zeroed();
    info.cbSize = size_of::<MONITORINFO>() as u32;
    GetMonitorInfoW(monitor, &mut info);
    let area = info.rcWork;
    let width = (wr.right - wr.left).min(area.right - area.left);
    let height = (wr.bottom - wr.top).min(area.bottom - area.top);
    let (centre_x, centre_y) = if anchored {
        ((or.left + or.right) / 2, (or.top + or.bottom) / 2)
    } else {
        ((area.left + area.right) / 2, (area.top + area.bottom) / 2)
    };
    let x = (centre_x - width / 2).clamp(area.left, (area.right - width).max(area.left));
    let y = (centre_y - height / 2).clamp(area.top, (area.bottom - height).max(area.top));
    SetWindowPos(
        hwnd,
        null_mut(),
        x,
        y,
        width,
        height,
        SWP_NOZORDER | SWP_NOACTIVATE,
    );
}

/// First-run wizard: the surface depth is chosen first and the usage purposes
/// are part of the advanced answer only, so a simple choice never confronts a
/// new user with the detailed set. The theme is chosen beside them. With no
/// `owner` it opens before the main window, on the monitor that window was
/// last on, if the profile has one.
unsafe fn show_usage_wizard(owner: HWND, app: App, settings: Settings) {
    let simple = UiMode::parse(&settings.ui_mode).is_simple();
    let (width, height) = (
        WIZARD_WIDTH,
        wizard_content_height(1, 0, modern()) + SETTINGS_FRAME + 3,
    );
    let origin = settings
        .window_placement
        .filter(|_| owner.is_null())
        .map(|[left, top, right, bottom, _]| [left, top, right, bottom]);
    run_modal_at(
        owner,
        app,
        crate::i18n::ui("SSDownload kurulumu", "SSDownload setup"),
        width,
        height,
        DialogKind::Wizard(WizardFields {
            modes: settings.usage_modes,
            simple,
            modern: settings.modern_theme(),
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
        origin,
    );
}

/// Shows the settings dialog at the depth the selected mode asks for: the
/// advanced page exists only in the advanced mode, and the window is sized to
/// the rows that mode keeps, so a simple dialog is smaller instead of merely
/// emptier. Nothing is re-created: the rows of the hidden page stay in the
/// window and are simply not shown.
unsafe fn apply_settings_mode(dlg: &DialogUi, f: &SettingsFields) {
    let simple = UiMode::parse(&f.value.ui_mode).is_simple();
    let tabs = GetDlgItem(dlg.hwnd, S_TABS);
    let items = SendMessageW(tabs, TCM_GETITEMCOUNT, 0, 0) as i32;
    if simple {
        for index in (1..items).rev() {
            SendMessageW(tabs, TCM_DELETEITEM, 0, index as isize);
        }
        dlg.tab.set(0);
        SendMessageW(tabs, TCM_SETCURSEL, 0, 0);
    } else {
        if items < 2 {
            tab_item(tabs, 1, crate::i18n::ui("Gelişmiş", "Advanced"));
        }
        if items < 3 {
            tab_item(tabs, 2, crate::i18n::ui("Ağ", "Network"));
        }
        if items < 4 {
            tab_item(tabs, 3, crate::i18n::ui("Davranış", "Behaviour"));
        }
    }
    resize_dialog(
        dlg.hwnd,
        dlg.dpi,
        settings_logical_height(modern(), simple) + SETTINGS_FRAME,
    );
    layout_dialog(dlg);
}

unsafe fn show_add_dialog(owner: HWND, app: App, initial: String, analyze_first: bool) {
    run_modal(
        owner,
        app,
        crate::i18n::ui("Yeni indirme", "New download"),
        620,
        add_window_height(false),
        DialogKind::Add(AddFields {
            urls: null_mut(),
            dir: null_mut(),
            filename: null_mut(),
            kind: null_mut(),
            kind_values: Vec::new(),
            connections: null_mut(),
            checksum: null_mut(),
            schedule: null_mut(),
            initial,
            analyze_first,
            advanced: false,
        }),
    );
}
/// Logical content height of the settings dialog for one surface depth: the
/// rows that depth shows plus the shared button and error rows above the
/// bottom edge. In Classic a simple dialog is the shorter one, because the
/// rows it hides are not replaced by anything; Modern's simple page gives two
/// toggles a row each and is as tall as the advanced one.
fn settings_logical_height(modern: bool, simple: bool) -> i32 {
    match (modern, simple) {
        (true, _) => 624,
        (false, true) => 398,
        (false, false) => 424,
    }
}
/// The settings dialog's width: Modern's 14 px text needs 7/6 of Classic's,
/// and the theme row's note a little more.
fn settings_width() -> i32 {
    if modern() {
        720
    } else {
        560
    }
}
/// The frame of this dialog, measured once: the 346 logical content height it
/// shipped with was a 385 window. A mode's window is its own height plus this,
/// so neither mode opens with rows it does not have.
const SETTINGS_FRAME: i32 = 39;
/// The media picker's and the job view's window height: Modern's content
/// within its frame, or Classic's window height.
fn media_window_height(modern_content: i32, classic: i32) -> i32 {
    if modern() {
        modern_content + SETTINGS_FRAME + 3
    } else {
        classic
    }
}
/// A list and form dialog's window: Modern's content size within its frame,
/// Classic's fixed size.
fn form_window(width: i32, height: i32) -> (i32, i32) {
    if modern() {
        (width, height + SETTINGS_FRAME + 3)
    } else {
        (700, 470)
    }
}
/// The add dialog's logical content height without and with the advanced rows.
fn add_content_height(advanced: bool) -> i32 {
    match (modern(), advanced) {
        (true, false) => ADD_HEIGHT,
        (true, true) => ADD_ADVANCED_HEIGHT,
        (false, false) => 292,
        (false, true) => 372,
    }
}
/// The add dialog's window height: the simple dialog's content height plus
/// the shared frame, with a few pixels so DPI rounding never shows a scroll
/// bar. Modern's advanced dialog is measured the same way; Classic's is 420.
fn add_window_height(advanced: bool) -> i32 {
    if advanced && !modern() {
        420
    } else {
        add_content_height(advanced) + SETTINGS_FRAME + 3
    }
}

/// A Settings window's fields for `value`, before its controls exist.
fn settings_fields(value: Settings) -> SettingsFields {
    SettingsFields {
        opened: value.clone(),
        value,
        dir: null_mut(),
        max_active: null_mut(),
        connections: null_mut(),
        media_fragments: null_mut(),
        per_host: null_mut(),
        speed: null_mut(),
        retry: null_mut(),
        clipboard: null_mut(),
        tray: null_mut(),
        startup: null_mut(),
        notify: null_mut(),
        schedule: null_mut(),
        start: null_mut(),
        end: null_mut(),
        color_mode: null_mut(),
        color_mode_label: null_mut(),
        theme: null_mut(),
        theme_label: null_mut(),
        theme_note: null_mut(),
        mode_video: null_mut(),
        mode_file: null_mut(),
        mode_audio: null_mut(),
        browser_transfer: null_mut(),
        update_check: null_mut(),
        log_level: null_mut(),
        log_hosts: null_mut(),
        ui_mode: null_mut(),
        site_entries: null_mut(),
        ui_language: null_mut(),
        proxy_mode: null_mut(),
        proxy_url: null_mut(),
        proxy_user: null_mut(),
        proxy_pass: null_mut(),
        speed_schedule: null_mut(),
        speed_start: null_mut(),
        speed_end: null_mut(),
        speed_kib: null_mut(),
        embed_tags: null_mut(),
        keep_awake: null_mut(),
        sound: null_mut(),
        takeover: null_mut(),
        completion_card: null_mut(),
        metered: null_mut(),
        battery_saver: null_mut(),
        hotkey: null_mut(),
        double_click: null_mut(),
        history: null_mut(),
    }
}
/// Logical content height of Classic's one-field dialogs: the label and the
/// field, a gap, the error line and the button row. Their windows add the
/// frame and a pixel, like every dialog here.
const SPEED_LOGICAL_HEIGHT: i32 = 145;
const RENAME_LOGICAL_HEIGHT: i32 = 133;

unsafe fn show_settings_dialog(owner: HWND, app: App, value: Settings) {
    let simple = UiMode::parse(&value.ui_mode).is_simple();
    run_modal(
        owner,
        app,
        crate::i18n::ui("SSDownload ayarları", "SSDownload settings"),
        settings_width(),
        settings_logical_height(modern(), simple) + SETTINGS_FRAME,
        DialogKind::Settings(Box::new(settings_fields(value))),
    );
}
unsafe fn show_speed_limit(owner: HWND, app: App, ids: Vec<String>, initial: u64) {
    run_modal(
        owner,
        app,
        crate::i18n::ui("İndirme hız sınırı", "Download speed limit"),
        if modern() { 480 } else { 420 },
        if modern() {
            one_field_height(1) + SETTINGS_FRAME + 3
        } else {
            SPEED_LOGICAL_HEIGHT + SETTINGS_FRAME + 1
        },
        DialogKind::Speed(SpeedFields {
            ids,
            initial,
            edit: null_mut(),
            label_lines: 1,
        }),
    );
}
unsafe fn show_rename(owner: HWND, app: App, id: String, name: String) {
    run_modal(
        owner,
        app,
        crate::i18n::ui("Yeniden adlandır", "Rename"),
        if modern() { 520 } else { 460 },
        if modern() {
            one_field_height(1) + SETTINGS_FRAME + 3
        } else {
            RENAME_LOGICAL_HEIGHT + SETTINGS_FRAME + 1
        },
        DialogKind::Rename(RenameFields {
            id,
            initial: name,
            edit: null_mut(),
        }),
    );
}

/// Opens a download's own window for already queued jobs (a card's "Büyüt").
/// Opens the download window of `ids`, or brings forward the one already open
/// for them: a job has one window.
pub(super) unsafe fn open_job_view(owner: HWND, app: App, ids: Vec<String>) {
    if ids.is_empty() {
        return;
    }
    let open = owned_dialogs(owner).into_iter().find(|&hwnd| {
        let state = dialog_state(hwnd);
        !state.is_null() && matches!(&(*state).kind, DialogKind::Progress(f) if f.ids == ids)
    });
    if let Some(hwnd) = open {
        activate_window(hwnd);
        return;
    }
    let title = job_view_title(&app.snapshot(), &ids);
    show_modeless(
        owner,
        app,
        DialogRequest {
            title: &title,
            width: if modern() { MEDIA_WIDTH } else { 640 },
            height: media_window_height(PROGRESS_HEIGHT, 420),
            kind: DialogKind::Progress(ProgressFields::new(ids)),
            origin: None,
            launch: None,
            modeless: true,
        },
    );
}

/// Opens the download window of each single download the browser handed over.
unsafe fn open_handed_over_job_views(owner: HWND, app: &App) {
    for id in app.take_job_views() {
        open_job_view(owner, app.clone(), vec![id]);
    }
}

unsafe fn show_site_logins(owner: HWND, app: App) {
    let logins = app.snapshot().settings.site_logins;
    let (width, height) = form_window(FORM_WIDTH, FORM_HEIGHT);
    run_modal(
        owner,
        app,
        crate::i18n::ui("Site girişleri", "Site logins"),
        width,
        height,
        DialogKind::Logins(LoginFields {
            logins,
            list: null_mut(),
            host: null_mut(),
            user: null_mut(),
            pass: null_mut(),
            allow_http: null_mut(),
        }),
    );
}
unsafe fn refresh_login_list(f: &LoginFields) {
    SendMessageW(f.list, LB_RESETCONTENT, 0, 0);
    for login in &f.logins {
        let line = format!(
            "{}  ·  {}{}",
            login.host,
            login.username,
            if login.allow_http { "  ·  HTTP" } else { "" }
        );
        SendMessageW(f.list, LB_ADDSTRING, 0, wide(&line).as_ptr() as LPARAM);
    }
}
unsafe fn show_queue_manager(owner: HWND, app: App, job_id: Option<String>) {
    let (width, height) = form_window(QUEUES_WIDTH, QUEUES_HEIGHT);
    run_modal(
        owner,
        app,
        crate::i18n::ui("Kuyruk yönetimi", "Queue manager"),
        width,
        height,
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
            job_id,
        }),
    );
}
unsafe fn show_event_log(owner: HWND, app: App) {
    let (width, height) = form_window(FORM_WIDTH, FORM_HEIGHT);
    run_modal(
        owner,
        app,
        crate::i18n::ui("Olay günlüğü", "Event log"),
        width,
        height,
        DialogKind::Events(EventFields {
            list: null_mut(),
            rendered: Vec::new(),
        }),
    );
}
unsafe fn show_job_log(owner: HWND, app: App, job: &str, name: &str) {
    let title = if name.is_empty() {
        crate::i18n::ui("İş günlüğü", "Job log").to_string()
    } else {
        crate::i18n::ui_format!("İş günlüğü - {name}", "Job log - {name}", name = name)
    };
    let (width, height) = form_window(FORM_WIDTH, FORM_HEIGHT);
    run_modal(
        owner,
        app,
        &title,
        width,
        height,
        DialogKind::JobLog(JobLogFields {
            job: job.to_owned(),
            list: null_mut(),
            rendered: Vec::new(),
        }),
    );
}
unsafe fn show_rule_editor(owner: HWND, app: App) {
    let (width, height) = form_window(FORM_WIDTH, FORM_HEIGHT);
    run_modal(
        owner,
        app,
        crate::i18n::ui("Klasör kuralları", "Folder rules"),
        width,
        height,
        DialogKind::Rules(RuleFields {
            list: null_mut(),
            ids: Vec::new(),
            host: null_mut(),
            dir: null_mut(),
            subdomains: null_mut(),
            file: null_mut(),
            video: null_mut(),
            audio: null_mut(),
            priority: null_mut(),
        }),
    );
}
unsafe fn show_crawler(owner: HWND, app: App) {
    let (width, height) = form_window(FORM_WIDTH, FORM_HEIGHT);
    run_modal(
        owner,
        app,
        crate::i18n::ui("Site bağlantılarını tara", "Scan site links"),
        width,
        height,
        DialogKind::Crawler(CrawlerFields {
            url: null_mut(),
            depth: null_mut(),
            pages: null_mut(),
            candidates: null_mut(),
            list: null_mut(),
            result: None,
            pending: None,
        }),
    );
}
unsafe fn show_sync_manager(owner: HWND, app: App) {
    let (width, height) = form_window(FORM_WIDTH, FORM_HEIGHT);
    run_modal(
        owner,
        app,
        crate::i18n::ui("Periyodik dosya eşitleme", "Periodic file sync"),
        width,
        height,
        DialogKind::Synchronization(SyncFields {
            list: null_mut(),
            ids: Vec::new(),
            url: null_mut(),
            dir: null_mut(),
            interval: null_mut(),
            overwrite: null_mut(),
            enabled: null_mut(),
        }),
    );
}

unsafe fn show_tools_dialog(owner: HWND, app: App) {
    let (width, height) = form_window(FORM_WIDTH, FORM_HEIGHT);
    run_modal(
        owner,
        app,
        crate::i18n::ui("Medya araçları", "Media tools"),
        width,
        height,
        DialogKind::Tools(ToolsFields {
            status: null_mut(),
            progress: null_mut(),
            install: null_mut(),
            update: null_mut(),
            last_render: String::new(),
        }),
    );
}
unsafe fn show_media_dialog(owner: HWND, app: App, base: AddRequest) {
    if !app.snapshot().settings.usage_modes.allows_inspection() {
        message(
            owner,
            crate::i18n::ui(
                "Video veya ses indirmesi Ayarlar'da etkin değil.",
                "Video or audio downloading is disabled in Settings.",
            ),
            crate::i18n::ui("Video indir", "Video download"),
            MB_OK | MB_ICONINFORMATION,
        );
        return;
    }
    let request = InspectRequest {
        request_id: None,
        url: base.url.clone(),
        headers: base.headers.clone(),
        session_cookies: base.session_cookies.clone(),
        referer: base.referer.clone(),
        page_url: base.page_url.clone(),
        top_page_url: base.top_page_url.clone(),
        playlist: base.playlist,
        live_from_start: false,
    };
    if let Err(e) = app.dispatch(Action::Inspect { request }) {
        message(
            owner,
            &crate::i18n::ui_format!(
                "Analiz başlatılamadı:\n{e:#}",
                "Analysis could not be started:\n{e:#}",
                e = e
            ),
            crate::i18n::ui("Video indir", "Video download"),
            MB_OK | MB_ICONERROR,
        );
        return;
    }
    show_media_picker(owner, app, base, None, None, None);
}
/// Opens the picker for one media analysis: `session_consent` records whether
/// the handoff carried this site's session cookies, `launch` carries the handoff
/// this window belongs to and the repeat counter it starts from, and `origin` is
/// the monitor it came from.
unsafe fn show_media_picker(
    owner: HWND,
    app: App,
    mut base: AddRequest,
    session_consent: Option<bool>,
    origin: Option<[i32; 4]>,
    launch: Option<(u64, u64)>,
) {
    let settings = app.snapshot().settings.clone();
    let host = media_host(&base);
    let remembered = settings
        .site_media_defaults
        .iter()
        .find(|entry| !host.is_empty() && entry.host.eq_ignore_ascii_case(&host))
        .cloned();
    if let Some(entry) = &remembered {
        if entry.audio_only {
            base.kind = DownloadKind::Audio;
        } else {
            if !entry.container.is_empty() {
                base.container = Some(entry.container.clone());
            }
            base.max_height = entry.height;
        }
    }
    if base.container.is_none() {
        base.container = Some(settings.last_video_container);
    }
    if base.max_height.is_none() {
        base.max_height = settings.last_video_height;
    }
    base.embed_tags = base.embed_tags.or(Some(settings.embed_tags));
    if base.request_id.is_none() {
        base.request_id = Some(uuid::Uuid::new_v4().to_string());
    }
    let inspect_generation = app.snapshot().inspect_generation;
    let subtitle_none = app.subtitle_none();
    let picker = show_modeless(
        owner,
        app,
        DialogRequest {
            title: crate::i18n::ui("Biçim ve çözünürlük seç", "Choose format and resolution"),
            width: if modern() { MEDIA_WIDTH } else { 640 },
            height: media_window_height(MEDIA_HEIGHT, 420),
            kind: DialogKind::Media(Box::new(MediaFields {
                base: base.clone(),
                subtitle_none,
                session_consent,
                summary: null_mut(),
                name: null_mut(),
                kind: null_mut(),
                kind_values: Vec::new(),
                format: null_mut(),
                audio: null_mut(),
                audio_tracks: null_mut(),
                subtitles: null_mut(),
                external_url: null_mut(),
                external_language: null_mut(),
                external_label: null_mut(),
                external_kind: null_mut(),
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
                external_values: base.external_subtitles.clone(),
                loaded_title: String::new(),
                populated: false,
                inspect_generation,
                advanced: false,
                report_shown: false,
                report_error: None,
                host: host.clone(),
                auto_queue: remembered.as_ref().is_some_and(|entry| entry.auto),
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
            })),
            origin,
            launch,
            modeless: true,
        },
    );
    // Back where the user last left it, when that point is on the same monitor.
    if let Some([x, y]) = settings.picker_position {
        let point = POINT { x, y };
        let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONULL);
        let same = origin
            .map(|[l, t, r, b]| x >= l && x < r && y >= t && y < b)
            .unwrap_or(true);
        if !picker.is_null() && !monitor.is_null() && same {
            SetWindowPos(
                picker,
                null_mut(),
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

/// Host of the page a media request came from (else of the media itself).
fn media_host(request: &AddRequest) -> String {
    request
        .page_url
        .as_deref()
        .or(request.referer.as_deref())
        .and_then(|value| url::Url::parse(value).ok())
        .or_else(|| url::Url::parse(&request.url).ok())
        .and_then(|url| {
            url.host_str()
                .map(|host| host.trim_start_matches("www.").to_ascii_lowercase())
        })
        .unwrap_or_default()
}
/// One browser handoff: opens the picker on the originating monitor, ahead of
/// the browser that handed it off. The window takes the handoff over from here -
/// it raises itself when the same click repeats and ends the launch when it is
/// destroyed - so the next click starts a fresh analysis while a queued download
/// keeps running in its own window. Nothing here waits for the window: a
/// download that lasts minutes must not hold the browser handoffs or the
/// application.
unsafe fn open_media_launch(ui: &mut MainUi, launch: &MediaLaunch) {
    let base = launch.request.clone();
    show_media_picker(
        ui.hwnd,
        ui.app.clone(),
        base,
        Some(launch.session_consent),
        launch.origin,
        Some((launch.seq, launch.raise_seq)),
    );
}

/// The button of the small form the focus is in, when a dialog holds one next to
/// its own OK: the external subtitle fields of the media picker add the
/// subtitle, they do not start the download.
unsafe fn form_default_id(dlg: &DialogUi) -> Option<i32> {
    if !matches!(dlg.kind, DialogKind::Media(_)) {
        return None;
    }
    let focus = GetFocus();
    if focus.is_null() || GetParent(focus) != dlg.hwnd {
        return None;
    }
    matches!(
        GetDlgCtrlID(focus),
        ID_MEDIA_EXTERNAL_URL
            | ID_MEDIA_EXTERNAL_LANGUAGE
            | ID_MEDIA_EXTERNAL_LABEL
            | ID_MEDIA_EXTERNAL_KIND
            | ID_MEDIA_EXTERNAL_DEFAULT
    )
    .then_some(ID_MEDIA_EXTERNAL_ADD)
}

/// The button Enter presses in a dialog: the push button that has the focus,
/// then the button of the form around the focus, otherwise the one that carries
/// `BS_DEFPUSHBUTTON`.
unsafe fn default_button_id(dialog: HWND, form_default: Option<i32>) -> Option<i32> {
    let button_type = |window: HWND| {
        window_class(window)
            .eq_ignore_ascii_case("Button")
            .then(|| GetWindowLongPtrW(window, GWL_STYLE) as u32 & BS_TYPEMASK as u32)
    };
    let focus = GetFocus();
    if !focus.is_null() && GetParent(focus) == dialog && IsWindowEnabled(focus) != 0 {
        if let Some(BS_PUSHBUTTON_TYPE | BS_DEFPUSHBUTTON_TYPE) = button_type(focus) {
            return Some(GetDlgCtrlID(focus));
        }
    }
    if form_default.is_some() {
        return form_default;
    }
    let mut child = GetWindow(dialog, GW_CHILD);
    while !child.is_null() {
        if button_type(child) == Some(BS_DEFPUSHBUTTON_TYPE) {
            return Some(GetDlgCtrlID(child));
        }
        child = GetWindow(child, GW_HWNDNEXT);
    }
    None
}
const BS_PUSHBUTTON_TYPE: u32 = BS_PUSHBUTTON as u32;
const BS_DEFPUSHBUTTON_TYPE: u32 = BS_DEFPUSHBUTTON as u32;

unsafe extern "system" fn dialog_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(lparam as *const CREATESTRUCTW);
        let raw = cs.lpCreateParams as *mut DialogUi;
        (*raw).hwnd = hwnd;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize);
    }
    let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut DialogUi;
    if raw.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    (*raw).callbacks += 1;
    let _callback = DialogCallback(raw);
    let dlg = &mut *raw;
    if msg == WM_DRAWITEM && wparam == P_SEGMENTS as usize {
        let draw = &*(lparam as *const DRAWITEMSTRUCT);
        if let DialogKind::Progress(f) = &dlg.kind {
            paint_segment_bar(dlg, &f.segments, draw.hDC, draw.rcItem);
        }
        return 1;
    }
    if modern() {
        if let Some(value) = modern_dialog_message(dlg, msg, wparam, lparam) {
            return value;
        }
    }
    if let Some(value) = paint_theme(hwnd, msg, wparam, lparam) {
        return value;
    }
    match msg {
        WM_CREATE => {
            create_dialog_controls(dlg);
            0
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lparam as *mut MINMAXINFO);
            // Asked before WM_CREATE and again after a DPI change, so the DPI
            // comes from the window itself. The layout anchors its right-hand
            // columns, so shrinking below the design size would hide fields.
            let dpi = GetDpiForWindow(hwnd).max(96);
            let (x, y) = dialog_min_track(dlg, dpi);
            info.ptMinTrackSize.x = x;
            info.ptMinTrackSize.y = y;
            0
        }
        WM_SIZE => {
            layout_dialog(dlg);
            0
        }
        WM_DPICHANGED => {
            // The resize lays the dialog out, which has to use the new DPI and
            // fonts: with the old ones its rows look too wide for the window
            // and the window is widened.
            dialog_dpi_changed(dlg, &*(lparam as *const RECT));
            0
        }
        WM_COMMAND => {
            dialog_command(dlg, loword(wparam) as i32, hiword(wparam));
            0
        }
        // The dialog manager asks which button Enter presses; without an answer
        // it sends IDOK, which no dialog has.
        DM_GETDEFID => match default_button_id(hwnd, form_default_id(dlg)) {
            Some(id) => ((DC_HASDEFID << 16) | id as u32) as LRESULT,
            None => 0,
        },
        WM_MEASUREITEM => measure_tab_item(dlg, lparam as *mut MEASUREITEMSTRUCT) as LRESULT,
        WM_NOTIFY => {
            let header = &*(lparam as *const NMHDR);
            if header.code == TCN_SELCHANGE && header.idFrom == S_TABS as usize {
                let tabs = GetDlgItem(hwnd, S_TABS);
                let selected = SendMessageW(tabs, TCM_GETCURSEL, 0, 0).max(0) as usize;
                dlg.tab.set(selected);
                show_dialog_page(dlg);
            }
            0
        }
        WM_VSCROLL => {
            let mut info: SCROLLINFO = zeroed();
            info.cbSize = size_of::<SCROLLINFO>() as u32;
            info.fMask = SIF_ALL;
            GetScrollInfo(hwnd, SB_VERT, &mut info);
            let y = match loword(wparam) as i32 {
                SB_LINEUP => info.nPos - scale(24, dlg.dpi),
                SB_LINEDOWN => info.nPos + scale(24, dlg.dpi),
                SB_PAGEUP => info.nPos - info.nPage as i32,
                SB_PAGEDOWN => info.nPos + info.nPage as i32,
                SB_THUMBTRACK | SB_THUMBPOSITION => info.nTrackPos,
                _ => info.nPos,
            };
            scroll_dialog(dlg, y);
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            // No system scroll bar in dark mode, so the keys scroll instead.
            let delta = scroll_delta_for_key(wparam as u16, dlg.dpi);
            if delta != 0 && dlg.scroll_range.get() > 0 {
                scroll_dialog(dlg, dlg.scroll_y.get().saturating_add(delta));
            }
            0
        }
        WM_PAINT => {
            let mut paint: PAINTSTRUCT = zeroed();
            let dc = BeginPaint(hwnd, &mut paint);
            paint_scroll_thumb(dlg, dc);
            EndPaint(hwnd, &paint);
            0
        }
        WM_MOUSEWHEEL => {
            scroll_dialog(
                dlg,
                dlg.scroll_y.get() - (hiword(wparam) as i16 as i32) * scale(48, dlg.dpi) / 120,
            );
            0
        }
        WM_SETTINGCHANGE => {
            // The scroll bar shows only in the light scheme, so a new scheme lays the page out
            // again.
            refresh_apps_use_light_theme();
            apply_dialog_scheme(dlg, settings_dark(&dlg.app.snapshot().settings));
            0
        }
        WM_DISPLAYCHANGE => {
            keep_window_on_screen(hwnd);
            dialog_dpi(dlg);
            0
        }
        WM_TIMER if wparam == TIMER_DIALOG => {
            dialog_timer(dlg);
            0
        }
        WM_CTLCOLORSTATIC => {
            SetTextColor(
                wparam as HDC,
                if lparam as HWND == dlg.error {
                    190 | (25 << 8) | (25 << 16)
                } else {
                    GetSysColor(COLOR_WINDOWTEXT)
                },
            );
            SetBkMode(wparam as HDC, TRANSPARENT as i32);
            GetSysColorBrush(COLOR_WINDOW) as LRESULT
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_THUMBNAIL => {
            let bitmap = lparam as HBITMAP;
            if let DialogKind::Media(f) = &mut dlg.kind {
                let previous = SendMessageW(
                    f.thumbnail,
                    STM_SETIMAGE,
                    IMAGE_BITMAP as usize,
                    bitmap as LPARAM,
                );
                if previous != 0 {
                    DeleteObject(previous as HGDIOBJ);
                }
                ShowWindow(f.thumbnail, SW_SHOW);
                layout_dialog(dlg);
            } else {
                DeleteObject(bitmap as HGDIOBJ);
            }
            0
        }
        WM_DESTROY => {
            if let DialogKind::Crawler(CrawlerFields {
                pending: Some((scan, _)),
                ..
            }) = &dlg.kind
            {
                dlg.app.stop_scan(scan);
            }
            if let DialogKind::Media(f) = &dlg.kind {
                // The picker opens where it was last left; its bitmap is released.
                release_thumbnail(f.thumbnail);
                let mut rect: RECT = zeroed();
                if IsIconic(hwnd) == 0 && GetWindowRect(hwnd, &mut rect) != 0 {
                    let mut settings = dlg.app.snapshot().settings;
                    let value = Some([rect.left, rect.top]);
                    if settings.picker_position != value {
                        settings.picker_position = value;
                        let _ = dlg.app.update_settings_quiet(settings);
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_NCDESTROY => {
            KillTimer(hwnd, TIMER_DIALOG);
            if !dlg.font.is_null() {
                DeleteObject(dlg.font);
                dlg.font = null_mut();
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            // This window was the current browser handoff: it ends with the
            // window, so a later click on the same page starts a new analysis
            // instead of being raised into a window that is gone. The native
            // sequence leaves a newer handoff alone, even if its browser id repeats.
            if let Some(launch) = dlg.launch.take() {
                dlg.app.clear_media_launch(launch);
            }
            dlg.destroyed = true;
            // Modal state belongs to run_modal_at. Modeless state is released
            // by the final callback, including any handler below a nested loop.
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn show_dialog_page(dlg: &DialogUi) {
    if IsWindowVisible(dlg.hwnd) == 0 {
        layout_dialog(dlg);
        return;
    }
    SendMessageW(dlg.hwnd, WM_SETREDRAW, 0, 0);
    layout_dialog(dlg);
    SendMessageW(dlg.hwnd, WM_SETREDRAW, 1, 0);
    RedrawWindow(
        dlg.hwnd,
        null(),
        null_mut(),
        RDW_ERASE | RDW_FRAME | RDW_INVALIDATE | RDW_ALLCHILDREN,
    );
}

unsafe fn apply_dialog_scheme(dlg: &DialogUi, dark: bool) {
    let changed = dark != scheme_dark(dlg.hwnd);
    apply_dark_mode(dlg.hwnd, dark);
    if changed {
        layout_dialog(dlg);
    }
}

/// Fluent's field labels carry no colon, so Modern drops a trailing one.
fn field_label(text: &str) -> &str {
    text.trim_end()
        .strip_suffix([':', '：'])
        .map_or(text, str::trim_end)
}

unsafe fn dialog_label(parent: HWND, font: HFONT, label: &str, id: i32) -> HWND {
    let id = if id == 0 {
        5000 + child_statics(parent, null_mut()).len() as i32
    } else {
        id
    };
    // Labels show file, queue and error names as well as captions, so an '&' in them is text,
    // not a mnemonic.
    let h = control(
        parent,
        "STATIC",
        label,
        WS_CHILD | WS_VISIBLE | SS_NOPREFIX,
        0,
        id,
    );
    apply_font(h, font);
    h
}
unsafe fn dialog_edit(parent: HWND, font: HFONT, id: i32, multiline: bool, number: bool) -> HWND {
    let mut s = WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32;
    if multiline {
        s |= ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32 | ES_WANTRETURN as u32 | WS_VSCROLL;
    }
    if number {
        s |= ES_NUMBER as u32;
    }
    let h = control(parent, "EDIT", "", s, WS_EX_CLIENTEDGE, id);
    apply_font(h, font);
    h
}
/// Append one tab to a tab control.
unsafe fn tab_item(tabs: HWND, index: i32, label: &str) {
    let mut text = wide(label);
    let mut item: TCITEMW = zeroed();
    item.mask = TCIF_TEXT;
    item.pszText = text.as_mut_ptr();
    SendMessageW(
        tabs,
        TCM_INSERTITEMW,
        index as usize,
        &item as *const _ as LPARAM,
    );
}
unsafe fn dialog_button(parent: HWND, font: HFONT, label: &str, id: i32, default: bool) -> HWND {
    let h = control(
        parent,
        "BUTTON",
        label,
        WS_CHILD
            | WS_VISIBLE
            | WS_TABSTOP
            | if default {
                BS_DEFPUSHBUTTON as u32
            } else {
                BS_PUSHBUTTON as u32
            },
        0,
        id,
    );
    apply_font(h, font);
    h
}
unsafe fn dialog_check(parent: HWND, font: HFONT, label: &str, id: i32) -> HWND {
    let h = control(
        parent,
        "BUTTON",
        label,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTOCHECKBOX as u32,
        0,
        id,
    );
    if modern() {
        hold_check_box(h);
    }
    apply_font(h, font);
    h
}
/// Checkbox whose label wraps onto a second line instead of clipping, for
/// settings whose explanation is longer than the dialog body.
unsafe fn dialog_check_wrapped(parent: HWND, font: HFONT, label: &str, id: i32) -> HWND {
    let h = control(
        parent,
        "BUTTON",
        label,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTOCHECKBOX as u32 | BS_MULTILINE as u32,
        0,
        id,
    );
    if modern() {
        hold_check_box(h);
    }
    apply_font(h, font);
    h
}
/// `style` adds list box styles. A list box sends its dialog no notifications
/// unless it has `LBS_NOTIFY`, so a list whose selection the dialog acts on
/// needs it.
unsafe fn dialog_list(parent: HWND, font: HFONT, id: i32, style: u32) -> HWND {
    let h = control(
        parent,
        "LISTBOX",
        "",
        WS_CHILD
            | WS_VISIBLE
            | WS_TABSTOP
            | WS_BORDER
            | WS_VSCROLL
            | LBS_NOINTEGRALHEIGHT as u32
            | style,
        WS_EX_CLIENTEDGE,
        id,
    );
    apply_font(h, font);
    h
}

/// Puts `controls` in the Tab order right after `first`, in the order given.
unsafe fn tab_order(first: HWND, controls: &[HWND]) {
    let mut previous = first;
    for &control in controls {
        SetWindowPos(
            control,
            previous,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        previous = control;
    }
}

/// A list and form dialog's list box with the list box styles `style`, as
/// `dialog_list` takes them: Modern paints its own.
unsafe fn form_list(parent: HWND, font: HFONT, id: i32, style: u32) -> HWND {
    if modern() {
        modern_list(parent, font, id, style)
    } else {
        dialog_list(parent, font, id, style)
    }
}

unsafe fn dialog_combo(parent: HWND, font: HFONT, id: i32) -> HWND {
    let h = control(
        parent,
        "COMBOBOX",
        "",
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | CBS_DROPDOWNLIST as u32 | WS_VSCROLL,
        0,
        id,
    );
    apply_font(h, font);
    h
}
/// The wizard can only finish on a complete answer: the mode is always chosen
/// (its two cards are exclusive), and in advanced mode at least one purpose
/// must be selected.
unsafe fn wizard_start_enabled(f: &WizardFields) -> bool {
    if check(f.simple_card) {
        return true;
    }
    check(f.video) || check(f.file) || check(f.audio)
}

unsafe fn create_error(dlg: &mut DialogUi) {
    dlg.error = dialog_label(dlg.hwnd, dlg.font, "", D_ERROR);
}

/// Modern's dialogs use the Windows 11 Body style; Classic's use the classic
/// dialog font.
unsafe fn dialog_font(dlg: &DialogUi) -> HFONT {
    if modern() {
        ramp_font(dlg.dpi, BODY_PX, false)
    } else {
        make_font(dlg.dpi, 9, FW_NORMAL as i32)
    }
}

/// A New download dialog button's face width: its label with 16 epx on each
/// side, at least `least` epx.
unsafe fn add_button_width(dlg: &DialogUi, id: i32, least: i32) -> i32 {
    let label: Vec<u16> = text(GetDlgItem(dlg.hwnd, id)).encode_utf16().collect();
    let dc = GetDC(dlg.hwnd);
    let previous = SelectObject(dc, dlg.font as HGDIOBJ);
    let mut size: SIZE = zeroed();
    GetTextExtentPoint32W(dc, label.as_ptr(), label.len() as i32, &mut size);
    SelectObject(dc, previous);
    ReleaseDC(dlg.hwnd, dc);
    (size.cx + scale(32, dlg.dpi)).max(scale(least, dlg.dpi))
}

unsafe fn create_dialog_controls(dlg: &mut DialogUi) {
    dlg.dpi = GetDpiForWindow(dlg.hwnd).max(96);
    dlg.font = dialog_font(dlg);
    create_error(dlg);
    create_kind_controls(dlg);
    if modern() {
        prepare_modern_form(dlg);
        fit_first_label(dlg);
        fit_media_picker(dlg);
    } else if matches!(dlg.kind, DialogKind::Wizard(_)) {
        fit_first_label(dlg);
    }
    apply_dark_mode(dlg.hwnd, settings_dark(&dlg.app.snapshot().settings));
    layout_dialog(dlg);
    if let DialogKind::Rename(f) = &dlg.kind {
        // Selected once the field has its width: an edit control scrolls the
        // caret into view, and in the 10 px field the controls are created with
        // that leaves the start of the name out of view.
        // Select the stem, not the extension, like Explorer does.
        let stem = f.initial.rfind('.').unwrap_or(f.initial.len());
        let stem = f.initial[..stem].encode_utf16().count();
        SendMessageW(f.edit, EM_SETSEL, 0, stem as isize);
    }
    dialog_timer(dlg);
    // The job view fits its window once the file name and the facts are in.
    fit_job_view(dlg);
}

/// Re-creates a window's controls for the kind it now is. A picker that has
/// submitted its selection has no selection left to hold: those controls are
/// destroyed with the state that owned them, and the job view is built in their
/// place, in the same window and on the same monitor.
unsafe fn rebuild_dialog_controls(dlg: &mut DialogUi) {
    let mut child = GetWindow(dlg.hwnd, GW_CHILD);
    while !child.is_null() {
        let next = GetWindow(child, GW_HWNDNEXT);
        DestroyWindow(child);
        child = next;
    }
    if !dlg.font.is_null() {
        DeleteObject(dlg.font);
        dlg.font = null_mut();
    }
    dlg.error = null_mut();
    dlg.scroll_y.set(0);
    dlg.scroll_range.set(0);
    create_dialog_controls(dlg);
}

/// A bitmap set on an `SS_BITMAP` static stays owned by the caller; the control
/// never deletes it.
unsafe fn release_thumbnail(thumbnail: HWND) {
    let image = SendMessageW(thumbnail, STM_GETIMAGE, IMAGE_BITMAP as usize, 0);
    if image != 0 {
        DeleteObject(image as HGDIOBJ);
    }
}

/// Turns a picker into the job view of the download it just queued: the window
/// keeps its place, its handoff and its size, and its title names what it is
/// now showing.
/// The download window's title: "Download - <file name>", "Download" while
/// the name is not known yet, and the item count for a playlist's window.
fn job_view_title(snapshot: &AppSnapshot, ids: &[String]) -> String {
    match ids {
        [id] => snapshot
            .jobs
            .iter()
            .find(|job| &job.id == id && !job.name.trim().is_empty())
            .map(|job| crate::i18n::ui_format!("İndirme - {0}", "Download - {0}", job.name))
            .unwrap_or_else(|| crate::i18n::ui("İndirme", "Download").to_string()),
        ids => crate::i18n::ui_format!("İndirme - {0} öğe", "Download - {0} items", ids.len()),
    }
}

unsafe fn begin_job_view(dlg: &mut DialogUi, job_ids: Vec<String>) {
    let title = job_view_title(&dlg.app.snapshot(), &job_ids);
    if let DialogKind::Media(f) = &dlg.kind {
        release_thumbnail(f.thumbnail);
    }
    dlg.kind = DialogKind::Progress(ProgressFields::new(job_ids));
    SetWindowTextW(dlg.hwnd, wide(&title).as_ptr());
    // The window keeps its top and fits its height to the job view.
    rebuild_dialog_controls(dlg);
}

unsafe fn refresh_queue_controls(
    hwnd: HWND,
    f: &mut QueueFields,
    snapshot: &AppSnapshot,
) -> anyhow::Result<()> {
    let prior = SendMessageW(f.list, LB_GETCURSEL, 0, 0) as i32;
    SendMessageW(f.list, LB_RESETCONTENT, 0, 0);
    f.ids = snapshot
        .settings
        .queues
        .iter()
        .map(|q| q.id.clone())
        .collect();
    for queue in &snapshot.settings.queues {
        let value = wide(&format!(
            "{}{}",
            queue.display_name(),
            if queue.enabled {
                ""
            } else {
                crate::i18n::ui(" (kapalı)", " (off)")
            }
        ));
        SendMessageW(f.list, LB_ADDSTRING, 0, value.as_ptr() as isize);
    }
    if !snapshot.settings.queues.is_empty() {
        let index = prior.clamp(0, snapshot.settings.queues.len() as i32 - 1);
        SendMessageW(f.list, LB_SETCURSEL, index as usize, 0);
        let queue = &snapshot.settings.queues[index as usize];
        populate_queue_fields(f, queue)?;
    }
    refresh_completion_countdown(hwnd, f, snapshot);
    Ok(())
}
unsafe fn populate_queue_fields(f: &QueueFields, queue: &QueuePolicy) -> anyhow::Result<()> {
    set_text(f.name, queue.display_name());
    set_text(f.concurrency, &queue.concurrency.to_string());
    set_check(f.enabled, queue.enabled);
    set_text(
        f.windows,
        &queue
            .windows
            .iter()
            .map(|window| {
                format!(
                    "{} {}-{}",
                    if window.weekdays.is_empty() {
                        "*".into()
                    } else {
                        window
                            .weekdays
                            .iter()
                            .map(u8::to_string)
                            .collect::<Vec<_>>()
                            .join(",")
                    },
                    window.start,
                    window.end
                )
            })
            .collect::<Vec<_>>()
            .join("\r\n"),
    );
    set_text(
        f.quota,
        &queue
            .quota
            .as_ref()
            .map(|q| q.limit_bytes)
            .unwrap_or(0)
            .to_string(),
    );
    let (choice, delay, program, args) = match &queue.completion {
        CompletionAction::None => (0, 30, String::new(), "[]".into()),
        CompletionAction::Notify => (1, 30, String::new(), "[]".into()),
        CompletionAction::ShutdownComputer { countdown_seconds } => {
            (2, *countdown_seconds, String::new(), "[]".into())
        }
        CompletionAction::RunProgram {
            program,
            arguments,
            countdown_seconds,
        } => (
            3,
            *countdown_seconds,
            program.to_string_lossy().into_owned(),
            serde_json::to_string(arguments)?,
        ),
    };
    combo_select(f.completion, choice);
    set_text(f.delay, &delay.to_string());
    set_text(f.program, &program);
    set_text(f.arguments, &args);
    // A multiline edit sends no EN_CHANGE for WM_SETTEXT.
    if modern() {
        sync_edit_scrollbar(f.windows);
        sync_edit_scrollbar(f.arguments);
    }
    Ok(())
}
unsafe fn refresh_completion_countdown(hwnd: HWND, f: &QueueFields, snapshot: &AppSnapshot) {
    let quota = selected_management_id(f.list, &f.ids)
        .and_then(|id| snapshot.settings.queues.iter().find(|q| q.id == id))
        .and_then(|q| q.quota.as_ref())
        .map(|q| {
            crate::i18n::ui_format!(
                "Kalan kota: {0} / {1}. ",
                "Remaining quota: {0} / {1}. ",
                format_bytes(q.limit_bytes.saturating_sub(q.consumed_bytes)),
                format_bytes(q.limit_bytes)
            )
        })
        .unwrap_or_default();
    if let Some(countdown) = &snapshot.completion_countdown {
        let remaining = (countdown.deadline - chrono::Utc::now().timestamp()).max(0);
        set_text(
            f.countdown,
            &crate::i18n::ui_format!(
                "{quota}Bitiş eylemi {remaining} saniye içinde çalışacak; iptal edebilirsiniz.",
                "{quota}The completion action will run in {remaining} seconds; you can cancel it.",
                quota = quota,
                remaining = remaining
            ),
        );
        EnableWindow(GetDlgItem(hwnd, Q_CANCEL_COMPLETION), 1);
    } else {
        set_text(
            f.countdown,
            &crate::i18n::ui_format!(
                "{quota}Etkin bitiş geri sayımı yok.",
                "{quota}No completion countdown is active.",
                quota = quota
            ),
        );
        EnableWindow(GetDlgItem(hwnd, Q_CANCEL_COMPLETION), 0);
    }
}
unsafe fn refresh_rule_list(f: &mut RuleFields, rules: &[FolderRule]) {
    f.ids = rules.iter().map(|r| r.id.clone()).collect();
    SendMessageW(f.list, LB_RESETCONTENT, 0, 0);
    for rule in rules {
        let value = wide(&format!("{} → {}", rule.host, rule.destination.display()));
        SendMessageW(f.list, LB_ADDSTRING, 0, value.as_ptr() as isize);
    }
}
unsafe fn refresh_sync_list(f: &mut SyncFields, policies: &[SyncPolicy]) {
    f.ids = policies.iter().map(|p| p.id.clone()).collect();
    SendMessageW(f.list, LB_RESETCONTENT, 0, 0);
    for policy in policies {
        let value = wide(&format!(
            "{} → {}{}",
            policy.url,
            policy.destination.display(),
            policy
                .last_error
                .as_ref()
                .map(|_| crate::i18n::ui(" · hata", " · error"))
                .unwrap_or("")
        ));
        SendMessageW(f.list, LB_ADDSTRING, 0, value.as_ptr() as isize);
    }
}
unsafe fn refresh_event_list(f: &mut EventFields) {
    let lines = crate::logging::recent(200);
    if lines == f.rendered {
        return;
    }
    f.rendered = lines;
    SendMessageW(f.list, LB_RESETCONTENT, 0, 0);
    for line in &f.rendered {
        let value = wide(line);
        SendMessageW(f.list, LB_ADDSTRING, 0, value.as_ptr() as isize);
    }
    if !f.rendered.is_empty() {
        SendMessageW(f.list, LB_SETTOPINDEX, f.rendered.len() - 1, 0);
    }
}
/// Fills the list from the download's own timeline file. Compared before redrawing, so an open
/// window keeps its scroll position while nothing new arrives.
unsafe fn refresh_job_log(f: &mut JobLogFields) {
    let lines = crate::logging::job_timeline(&f.job, 400);
    let rendered = if lines.is_empty() {
        vec![crate::i18n::ui(
            "Bu indirme için henüz kayıt yok.",
            "No entries for this download yet.",
        )
        .to_string()]
    } else {
        lines
    };
    if rendered == f.rendered {
        return;
    }
    f.rendered = rendered;
    SendMessageW(f.list, LB_RESETCONTENT, 0, 0);
    for line in &f.rendered {
        let value = wide(line);
        SendMessageW(f.list, LB_ADDSTRING, 0, value.as_ptr() as isize);
    }
    if !f.rendered.is_empty() {
        SendMessageW(f.list, LB_SETTOPINDEX, f.rendered.len() - 1, 0);
    }
}

/// Puts text on the clipboard as CF_UNICODETEXT, so a log can be pasted into a report.
unsafe fn set_clipboard_text(value: &str) -> bool {
    if OpenClipboard(null_mut()) == 0 {
        return false;
    }
    let mut ok = false;
    if EmptyClipboard() != 0 {
        let units = value.encode_utf16().count();
        let bytes = (units + 1) * 2;
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if !handle.is_null() {
            let ptr = GlobalLock(handle) as *mut u16;
            if !ptr.is_null() {
                for (index, unit) in value.encode_utf16().enumerate() {
                    *ptr.add(index) = unit;
                }
                *ptr.add(units) = 0;
                GlobalUnlock(handle);
                if SetClipboardData(CF_UNICODETEXT_, handle).is_null() {
                    GlobalFree(handle);
                } else {
                    ok = true;
                }
            } else {
                GlobalFree(handle);
            }
        }
    }
    CloseClipboard();
    ok
}

unsafe fn open_folder(path: &Path) -> bool {
    if std::fs::create_dir_all(path).is_err() {
        return false;
    }
    let Ok(target) = crate::winpath::shell_target(path) else {
        return false;
    };
    crate::logging::record(
        crate::logging::Event::info("shell.open_folder").detail(format!("path={target}")),
    );
    ShellExecuteW(
        null_mut(),
        wide("open").as_ptr(),
        wide(&target).as_ptr(),
        null(),
        null(),
        SW_SHOWNORMAL,
    ) as isize
        > 32
}

unsafe fn move_id(hwnd: HWND, id: i32, x: i32, y: i32, w: i32, h: i32) {
    let c = GetDlgItem(hwnd, id);
    if !c.is_null() {
        MoveWindow(c, x, y, w, h, 1);
    }
}
/// Position a control and toggle it with its tab.
unsafe fn place(control: HWND, visible: bool, x: i32, y: i32, w: i32, h: i32) {
    if control.is_null() {
        return;
    }
    ShowWindow(control, if visible { SW_SHOW } else { SW_HIDE });
    MoveWindow(control, x, y, w, h, 1);
}
/// Position a label static by its creation index and toggle it with its tab.
unsafe fn place_static(
    labels: &[HWND],
    index: usize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    visible: bool,
) {
    if let Some(&label) = labels.get(index) {
        place(label, visible, x, y, w, h);
    }
}
/// Whether the control a key goes to handles the arrow keys itself. The tab
/// strip asks for them too, but there the keys scroll the page, as in Classic.
unsafe fn wants_arrows(msg: &MSG) -> bool {
    !window_class(msg.hwnd).eq_ignore_ascii_case("SysTabControl32")
        && SendMessageW(
            msg.hwnd,
            WM_GETDLGCODE,
            msg.wParam,
            msg as *const MSG as isize,
        ) as u32
            & DLGC_WANTARROWS
            != 0
}
/// The scroll step a key asks for, zero when the key is not a scroll key.
fn scroll_delta_for_key(key: u16, dpi: u32) -> i32 {
    let step = scale(48, dpi);
    let page = scale(120, dpi);
    match key {
        VK_UP => -step,
        VK_DOWN => step,
        VK_PRIOR => -page,
        VK_NEXT => page,
        VK_HOME => i32::MIN / 2,
        VK_END => i32::MAX / 2,
        _ => 0,
    }
}

/// The dark scroll affordance: a slim thumb on the right edge, sized and
/// placed from the scroll range and offset the layout computed.
unsafe fn paint_scroll_thumb(dlg: &DialogUi, dc: HDC) {
    let range = dlg.scroll_range.get();
    if range <= 0 || !dialog_is_dark(dlg) {
        return;
    }
    let mut client: RECT = zeroed();
    if GetClientRect(dlg.hwnd, &mut client) == 0 {
        return;
    }
    let margin = scale(DIALOG_MARGIN, dlg.dpi);
    let row = scale(DIALOG_ROW, dlg.dpi);
    let width = scale(4, dlg.dpi).max(2);
    let track_top = client.top + margin;
    // A pinned command bar ends the page the thumb travels along.
    let page_bottom = match page_end(dlg) {
        Some(end) => end - margin,
        None => client.bottom - margin - row,
    };
    let track_bottom = page_bottom.max(track_top + width);
    let track = track_bottom - track_top;
    let content = (client.bottom - client.top) + range;
    let height = ((track as i64 * (client.bottom - client.top) as i64) / content.max(1) as i64)
        .max(width as i64) as i32;
    let travel = (track - height).max(0);
    let offset = dlg.scroll_y.get().clamp(0, range);
    let top = track_top + ((travel as i64 * offset as i64) / range.max(1) as i64) as i32;
    let thumb = RECT {
        left: client.right - width - scale(2, dlg.dpi),
        top,
        right: client.right - scale(2, dlg.dpi),
        bottom: top + height,
    };
    FillRect(dc, &thumb, palette_brush(DARK_MUTED));
}

unsafe fn child_statics(parent: HWND, error: HWND) -> Vec<HWND> {
    let mut out = Vec::<HWND>::new();
    let mut child = GetWindow(parent, GW_CHILD);
    while !child.is_null() {
        // The surface under Modern Settings' pinned bar is no label.
        if window_class(child).eq_ignore_ascii_case("Static")
            && child != error
            && GetDlgCtrlID(child) != S_BAR
        {
            out.push(child);
        }
        child = GetWindow(child, GW_HWNDNEXT);
    }
    out.sort_by_key(|hwnd| GetDlgCtrlID(*hwnd));
    out
}
/// Class name of a window, trimmed of the terminator.
unsafe fn window_class(hwnd: HWND) -> String {
    let mut name = [0u16; 64];
    let len = GetClassNameW(hwnd, name.as_mut_ptr(), name.len() as i32).max(0) as usize;
    String::from_utf16_lossy(&name[..len])
}
unsafe fn dialog_dpi(dlg: &mut DialogUi) {
    refresh_dialog_fonts(dlg);
    layout_dialog(dlg);
}

/// Takes the window's DPI and gives every control the font for it.
unsafe fn refresh_dialog_fonts(dlg: &mut DialogUi) {
    dlg.dpi = GetDpiForWindow(dlg.hwnd).max(96);
    let f = dialog_font(dlg);
    let mut child = GetWindow(dlg.hwnd, GW_CHILD);
    while !child.is_null() {
        apply_font(child, f);
        child = GetWindow(child, GW_HWNDNEXT);
    }
    DeleteObject(dlg.font);
    dlg.font = f;
    let tabs = GetDlgItem(dlg.hwnd, S_TABS);
    if modern() && !tabs.is_null() {
        size_selector_tabs(tabs, dlg.dpi);
    }
}

/// What the user owns in text shown in a dialog: what `profile_text` holds and what is typed or
/// analysed in the dialog (addresses, folders, file names). The filter of the program names leaves
/// these as they are.
unsafe fn dialog_own_text(dlg: &DialogUi) -> OwnText {
    let mut own = profile_text(&dlg.app.paths().base_dir, &dlg.app.snapshot().settings);
    let typed = |hwnd| text(hwnd).trim().to_owned();
    match &dlg.kind {
        DialogKind::Add(f) => {
            own.strings
                .extend(text(f.urls).lines().map(|line| line.trim().to_owned()));
            own.strings.extend([typed(f.dir), typed(f.filename)]);
        }
        DialogKind::Settings(f) => own.strings.push(typed(f.dir)),
        DialogKind::Rules(f) => own.strings.push(typed(f.dir)),
        DialogKind::Synchronization(f) => own.strings.extend([typed(f.url), typed(f.dir)]),
        DialogKind::Crawler(f) => own.strings.push(typed(f.url)),
        DialogKind::Media(f) => {
            own.strings.extend([f.base.url.clone(), typed(f.name)]);
            own.strings
                .extend(f.base.directory.iter().map(|dir| dir.display().to_string()));
        }
        _ => {}
    }
    own
}

unsafe fn set_dialog_error(hwnd: HWND, error: HWND, value: &str, focus: HWND) {
    let state = dialog_state(hwnd);
    let own = if state.is_null() {
        OwnText::default()
    } else {
        dialog_own_text(&*state)
    };
    set_text(error, &without_component_names(value, &own));
    if !focus.is_null() {
        SetFocus(focus);
        if !state.is_null() {
            reveal_focus(&*state);
        }
    }
    InvalidateRect(hwnd, null(), 1);
}
fn parse_u8_range(value: &str, min: u8, max: u8, label: &str) -> std::result::Result<u8, String> {
    let n = value.trim().parse::<u8>().map_err(|_| {
        crate::i18n::ui_format!(
            "{label} bir sayı olmalıdır.",
            "{label} must be a number.",
            label = label
        )
    })?;
    if n < min || n > max {
        Err(crate::i18n::ui_format!(
            "{label} {min}–{max} arasında olmalıdır.",
            "{label} must be between {min} and {max}.",
            label = label,
            max = max,
            min = min
        ))
    } else {
        Ok(n)
    }
}
fn valid_clock(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 5
        && b[2] == b':'
        && value[..2].parse::<u8>().is_ok_and(|h| h < 24)
        && value[3..].parse::<u8>().is_ok_and(|m| m < 60)
}
/// Whether New download's OK opens the format picker for these requests
/// instead of adding them: one address that is not a direct file.
fn add_opens_picker(requests: &[AddRequest]) -> bool {
    matches!(requests, [request] if !direct_file_request(request))
}
/// Modern's label for New download's OK: the verb of what OK does once the
/// other fields pass their checks. Only the links and the type decide it.
unsafe fn add_ok_label(f: &AddFields) -> &'static str {
    if add_links_open_picker(&text(f.urls), add_kind(f)) {
        crate::i18n::ui("Devam", "Continue")
    } else {
        crate::i18n::ui("İndir", "Download")
    }
}
fn add_links_open_picker(raw: &str, kind: DownloadKind) -> bool {
    add_urls(raw).is_ok_and(|urls| {
        let requests: Vec<AddRequest> = urls
            .into_iter()
            .map(|url| AddRequest {
                url,
                kind,
                ..Default::default()
            })
            .collect();
        add_opens_picker(&requests)
    })
}
unsafe fn add_kind(f: &AddFields) -> DownloadKind {
    f.kind_values
        .get(combo_index(f.kind).max(0) as usize)
        .copied()
        .unwrap_or(DownloadKind::Auto)
}
/// The addresses in New download's links box: batch ranges expanded, each
/// address once, in the order they appear.
fn add_urls(raw: &str) -> std::result::Result<Vec<String>, String> {
    let mut urls = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // A batch range (`img[001-120].jpg`) expands into its addresses first.
        match crate::validation::expand_batch_pattern(line) {
            Ok(Some(expanded)) => {
                for url in expanded {
                    if crate::validation::validate_url(&url, false).is_ok() {
                        urls.push(url);
                    }
                }
                continue;
            }
            Ok(None) => {}
            Err(error) => return Err(error.to_string()),
        }
        if crate::validation::validate_url(line, false).is_ok() {
            urls.push(line.to_string());
        } else {
            urls.extend(extract_urls(line));
        }
    }
    let mut seen = std::collections::HashSet::new();
    urls.retain(|url| seen.insert(url.clone()));
    if urls.is_empty() {
        return Err(crate::i18n::ui(
            "En az bir geçerli HTTP/HTTPS/FTP URL girin.",
            "Enter at least one valid HTTP/HTTPS/FTP URL.",
        )
        .to_string());
    }
    Ok(urls)
}
unsafe fn collect_add(
    f: &AddFields,
    single_required: bool,
) -> std::result::Result<Vec<AddRequest>, (String, HWND)> {
    let urls = add_urls(&text(f.urls)).map_err(|error| (error, f.urls))?;
    if single_required && urls.len() != 1 {
        return Err((
            crate::i18n::ui(
                "Video indir için tek bir URL girin.",
                "Enter a single URL to download a video.",
            )
            .to_string(),
            f.urls,
        ));
    }
    let filename = text(f.filename).trim().to_string();
    if urls.len() > 1 && !filename.is_empty() {
        return Err((
            crate::i18n::ui(
                "Birden çok URL için özel dosya adı kullanılamaz.",
                "A custom file name cannot be used for multiple URLs.",
            )
            .to_string(),
            f.filename,
        ));
    }
    if filename.chars().any(|c| matches!(c, '\\' | '/')) {
        return Err((
            crate::i18n::ui(
                "Dosya adı klasör ayırıcı içeremez.",
                "The file name cannot contain a folder separator.",
            )
            .to_string(),
            f.filename,
        ));
    }
    let conn = if text(f.connections).trim().is_empty() {
        None
    } else {
        Some(
            parse_u8_range(
                &text(f.connections),
                1,
                16,
                crate::i18n::ui("Bağlantı sayısı", "Connection count"),
            )
            .map_err(|e| (e, f.connections))?,
        )
    };
    let checksum = text(f.checksum).trim().to_ascii_lowercase();
    if !checksum.is_empty()
        && (checksum.len() != 64 || !checksum.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return Err((
            crate::i18n::ui(
                "SHA-256 değeri tam 64 onaltılık karakter olmalıdır.",
                "The SHA-256 value must be exactly 64 hexadecimal characters.",
            )
            .to_string(),
            f.checksum,
        ));
    }
    let schedule = text(f.schedule).trim().to_string();
    let start_at = if schedule.is_empty() {
        None
    } else {
        let n = NaiveDateTime::parse_from_str(&schedule, "%Y-%m-%d %H:%M").map_err(|_| {
            (
                crate::i18n::ui(
                    "Zamanlama biçimi YYYY-AA-GG SS:DD olmalıdır.",
                    "The schedule must be in YYYY-MM-DD HH:MM format.",
                )
                .to_string(),
                f.schedule,
            )
        })?;
        Some(
            Local
                .from_local_datetime(&n)
                .single()
                .ok_or_else(|| {
                    (
                        crate::i18n::ui("Bu yerel saat yaz saati geçişi nedeniyle belirsiz/geçersiz.", "This local time is ambiguous/invalid because of a daylight saving transition.").to_string(),
                        f.schedule,
                    )
                })?
                .timestamp(),
        )
    };
    let kind = add_kind(f);
    let dir = text(f.dir).trim().to_string();
    Ok(urls
        .into_iter()
        .map(|url| AddRequest {
            url,
            kind,
            filename: (!filename.is_empty()).then(|| filename.clone()),
            directory: (!dir.is_empty()).then(|| PathBuf::from(&dir)),
            connections: conn,
            checksum: (!checksum.is_empty()).then(|| checksum.clone()),
            start_at,
            ..Default::default()
        })
        .collect())
}

unsafe fn selected_management_id(list: HWND, ids: &[String]) -> Option<&str> {
    let index = SendMessageW(list, LB_GETCURSEL, 0, 0);
    if index < 0 {
        None
    } else {
        ids.get(index as usize).map(String::as_str)
    }
}
unsafe fn resize_dialog(hwnd: HWND, dpi: u32, height: i32) {
    let mut rect: RECT = zeroed();
    GetWindowRect(hwnd, &mut rect);
    let width = rect.right - rect.left;
    let tall = scale(height, dpi);
    // The dialog keeps the centre of its current monitor: a handoff picker
    // stays on the browser's monitor when its advanced rows open. It is pulled
    // back into that monitor's work area, unless it reaches onto another
    // monitor: a window that spans two monitors keeps its place.
    if let Some(area) = work_area(hwnd) {
        // In Modern a window taller than the work area stops at its height,
        // as a new dialog does (`center_window`), and its page scrolls instead.
        let tall = if modern() {
            tall.min(area.bottom - area.top)
        } else {
            tall
        };
        let mut x = rect.left;
        let mut y = (rect.top + rect.bottom) / 2 - tall / 2;
        if !reaches_another_monitor(hwnd, &rect) {
            x = x.clamp(area.left, (area.right - width).max(area.left));
            y = y.clamp(area.top, (area.bottom - tall).max(area.top));
        }
        SetWindowPos(
            hwnd,
            null_mut(),
            x,
            y,
            width,
            tall,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        return;
    }
    SetWindowPos(
        hwnd,
        null_mut(),
        0,
        0,
        width,
        tall,
        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
    );
    center_window(hwnd, GetWindow(hwnd, GW_OWNER));
}
// IFileDialog / IShellItem ABI, from Windows SDK shobjidl_core.h.
#[repr(C)]
struct ShellObject {
    vtable: *const *const c_void,
}
struct ShellPtr(*mut ShellObject);
impl Drop for ShellPtr {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                let release: unsafe extern "system" fn(*mut ShellObject) -> u32 =
                    std::mem::transmute(*(*self.0).vtable.add(2));
                release(self.0);
            }
        }
    }
}
unsafe fn browse_folder(owner: HWND, initial: &str) -> Option<PathBuf> {
    use windows_sys::{
        core::GUID,
        Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
    };
    let clsid = GUID::from_u128(0xdc1c5a9c_e88a_4dde_a5a1_60f82a20aef7);
    let iid = GUID::from_u128(0xd57c7288_d4ad_4768_be02_9d969532d960);
    let shell_iid = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
    let mut ptr = null_mut();
    if CoCreateInstance(&clsid, null_mut(), CLSCTX_INPROC_SERVER, &iid, &mut ptr) < 0 {
        return None;
    }
    let dialog = ShellPtr(ptr.cast());
    let object = dialog.0;
    let get_options: unsafe extern "system" fn(*mut ShellObject, *mut u32) -> i32 =
        std::mem::transmute(*(*object).vtable.add(10));
    let set_options: unsafe extern "system" fn(*mut ShellObject, u32) -> i32 =
        std::mem::transmute(*(*object).vtable.add(9));
    let show: unsafe extern "system" fn(*mut ShellObject, HWND) -> i32 =
        std::mem::transmute(*(*object).vtable.add(3));
    let set_folder: unsafe extern "system" fn(*mut ShellObject, *mut ShellObject) -> i32 =
        std::mem::transmute(*(*object).vtable.add(12));
    let get_result: unsafe extern "system" fn(*mut ShellObject, *mut *mut ShellObject) -> i32 =
        std::mem::transmute(*(*object).vtable.add(20));
    let mut options = 0;
    if get_options(object, &mut options) < 0
        || set_options(
            object,
            options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST,
        ) < 0
    {
        return None;
    }
    if !initial.is_empty() {
        let mut folder = null_mut();
        if SHCreateItemFromParsingName(wide(initial).as_ptr(), null_mut(), &shell_iid, &mut folder)
            >= 0
        {
            let folder = ShellPtr(folder.cast());
            set_folder(object, folder.0);
        }
    }
    if show(object, owner) < 0 {
        return None;
    }
    let mut item = null_mut();
    if get_result(object, &mut item) < 0 {
        return None;
    }
    let item = ShellPtr(item);
    let display: unsafe extern "system" fn(*mut ShellObject, i32, *mut *mut u16) -> i32 =
        std::mem::transmute(*(*item.0).vtable.add(5));
    let mut path = null_mut();
    if display(item.0, SIGDN_FILESYSPATH, &mut path) < 0 || path.is_null() {
        return None;
    }
    let mut len = 0;
    while *path.add(len) != 0 {
        len += 1;
    }
    let value = PathBuf::from(String::from_utf16_lossy(std::slice::from_raw_parts(
        path, len,
    )));
    CoTaskMemFree(path.cast());
    Some(value)
}

#[cfg(test)]
mod tests {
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
            let root =
                std::env::temp_dir().join(format!("ssdownload-first-{}", uuid::Uuid::new_v4()));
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
        }
        let (main_window, theme, seen, stuck) = first_start(pick_modern);
        assert!(seen && !stuck, "the wizard came up and closed on Start");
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
        let (main_window, _, seen, stuck) = first_start(quit);
        assert!(seen, "the wizard came up");
        assert!(!stuck, "the quit request closed it");
        assert_eq!(main_window, None, "no main window is built");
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
        for language in ["en", "tr", "de", "es", "fr", "pt", "ar", "id", "ro", "zh"] {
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
                            refresh_job_view(
                                hwnd,
                                error,
                                f,
                                &snapshot,
                                &(*raw).app.paths().base_dir,
                            );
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
                    let save_to = |path: &str| {
                        crate::i18n::ui_format!("Kayıt yeri: {0}", "Save to: {0}", path)
                    };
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
                        crate::i18n::ui_format!("Kayıt: {0}\r\n", "Saved: {0}\r\n", folder)
                            .trim_end(),
                        "modern {in_modern}: the saved file keeps the name the user gave it"
                    );
                    show(segmented_job(JobState::Completed));
                    assert_eq!(
                        details(),
                        crate::i18n::ui_format!("Kayıt: {0}\r\n", "Saved: {0}\r\n", "job")
                            .trim_end(),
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
                    let (raw, hwnd, root) = theme_test_dialog(
                        in_modern,
                        self::add_kind(),
                        620,
                        add_window_height(false),
                    );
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
        let app =
            crate::app::App::open(crate::paths::AppPaths::new(root.clone()).unwrap()).unwrap();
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
                missing(dialog, &[folder, name])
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
            GetMenuItemCount, GetMenuItemInfoW, MENUITEMINFOW, MFS_CHECKED, MFS_GRAYED,
            MFT_SEPARATOR, MIIM_BITMAP, MIIM_FTYPE, MIIM_ID, MIIM_STATE, MIIM_SUBMENU,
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
        use super::{
            tray_menu, tray_menu_glyphs, ID_TRAY_QUIET, ID_TRAY_SHUTDOWN, TRAY_MENU_GLYPHS,
        };
        use windows_sys::Win32::Graphics::Gdi::DeleteObject;
        use windows_sys::Win32::UI::WindowsAndMessaging::DestroyMenu;

        for language in ["tr", "en"] {
            crate::i18n::with_language(language, || {
                for in_modern in [false, true] {
                    for dpi in [96, 144] {
                        super::set_modern(in_modern);
                        let context = format!("{language} modern={in_modern} dpi={dpi}");
                        unsafe {
                            let menu = tray_menu(&crate::model::Settings::default(), false);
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
                                assert_eq!(
                                    item.bitmap,
                                    glyph(item),
                                    "{context}: command {}",
                                    item.id
                                );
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
                                assert_eq!(
                                    (info.bmWidth, info.bmHeight),
                                    (size, size),
                                    "{context}"
                                );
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
                    let main = create_main_menu(UiMode::Advanced, false);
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
                path: std::path::PathBuf::from(format!(
                    r"C:\data\tools\versions\1\{name}\{name}.exe"
                )),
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
    fn the_question_about_duplicate_addresses_is_worded_for_one_and_for_several_in_every_language()
    {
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
                        super::addresses_exported_text(count, list)
                            .contains(r"C:\Users\me\list.txt"),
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
                RegisterClassExW(&registration) != 0
                    || GetLastError() == ERROR_CLASS_ALREADY_EXISTS,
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
        let root =
            std::env::temp_dir().join(format!("ssdownload-gui-test-{}", uuid::Uuid::new_v4()));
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
            format: null_mut(),
            audio: null_mut(),
            audio_tracks: null_mut(),
            subtitles: null_mut(),
            external_url: null_mut(),
            external_language: null_mut(),
            external_label: null_mut(),
            external_kind: null_mut(),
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
                        job_id: None,
                    }),
                    width,
                    height,
                );
                let walk = tab_walk(hwnd);
                close_test_dialog(raw, hwnd, root);
                // The list; the name and its buttons; the policy row; the
                // completion row; the program row; Close.
                let rows = [
                    2501, 2502, Q_CREATE, Q_RENAME, Q_DELETE, 2503, 2514, 2517, 2512, 2504,
                    Q_UPDATE, Q_MOVE_JOB, 2515, 2516, 2513, D_CANCEL,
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
            for code in ["tr", "en", "ar", "de", "es", "fr", "pt", "id", "ro", "zh"] {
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
                    order.iter().all(Option::is_some)
                        && order.windows(2).all(|pair| pair[0] < pair[1]),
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
                            queued = queue_media(hwnd, dialog.error, dialog.app.clone(), f);
                        }
                        let jobs = dialog.app.snapshot().jobs;
                        let asked: Vec<_> =
                            jobs.iter().map(|job| job.request.embed_tags).collect();
                        close_test_dialog(raw, hwnd, root);
                        assert_eq!(opened, preset, "modern {in_modern}");
                        assert_eq!(queued.map(|ids| ids.len()), Some(1));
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
                                saved
                                    .push(collect_settings(f).map(|value| value.color_mode()).ok());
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
            GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
            SRCCOPY,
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
                apply_dark_mode(hwnd, dark);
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
                    apply_dark_mode(hwnd, dark);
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
            super::apply_dark_mode(root, false);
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
        use windows_sys::Win32::System::StationsAndDesktops::{
            EnumDesktopWindows, GetThreadDesktop,
        };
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

            let root =
                std::env::temp_dir().join(format!("ssdownload-dialog-{}", uuid::Uuid::new_v4()));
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
            format: null_mut(),
            audio: null_mut(),
            audio_tracks: null_mut(),
            subtitles: null_mut(),
            external_url: null_mut(),
            external_language: null_mut(),
            external_label: null_mut(),
            external_kind: null_mut(),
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
            child_rect, modern_progress_proc, ramp_font, scale, text, DialogKind, ADD_FOOTER,
            ADD_PAD, BODY_PX, D_CANCEL, FOCUS_MARGIN, FORM_HEIGHT, FORM_WIDTH, SETTINGS_FRAME,
            T_BROWSER, T_INSTALL, T_UPDATE,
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
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            IsWindowEnabled, VK_ESCAPE, VK_RETURN,
        };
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
                child_rect, refresh_media, text, DialogKind, D_ADVANCED, D_CANCEL, M_QUEUE,
                PBS_MARQUEE,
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
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetDlgItem, SendMessageW, WM_COMMAND,
            };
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
        assert!(!dialog.is_open(), "OK added the downloads");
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
            job_id: None,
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
            if window_class(child).eq_ignore_ascii_case("Edit") && style & ES_MULTILINE as u32 != 0
            {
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
            DestroyWindow, ES_MULTILINE, ES_READONLY, MSG, WM_KEYDOWN, WS_CHILD, WS_POPUP,
            WS_TABSTOP, WS_VISIBLE,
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
            dir: null_mut(),
            subdomains: null_mut(),
            file: null_mut(),
            video: null_mut(),
            audio: null_mut(),
            priority: null_mut(),
        })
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
            if !pinned.contains(&child) && GetWindowLongW(child, GWL_STYLE) as u32 & WS_VISIBLE != 0
            {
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
                job_id: None,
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
            assert_eq!(f.logins[0], before[0], "the first login is untouched");
            assert_eq!(f.logins[1].username, "carol");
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
                    let (mut rect, mut common): (RECT, RECT) =
                        (std::mem::zeroed(), std::mem::zeroed());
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
            ProgressFields, QueueFields, RuleFields, SyncFields, ToolsFields,
            RENAME_LOGICAL_HEIGHT, SETTINGS_FRAME, SPEED_LOGICAL_HEIGHT, WIZARD_WIDTH,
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
                format: null_mut(),
                audio: null_mut(),
                audio_tracks: null_mut(),
                subtitles: null_mut(),
                external_url: null_mut(),
                external_language: null_mut(),
                external_label: null_mut(),
                external_kind: null_mut(),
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
        let wizard_height =
            super::wizard_content_height(1, 0, super::modern()) + SETTINGS_FRAME + 3;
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
                        job_id: None,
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
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SendMessageW, WM_KEYDOWN, WM_MOUSEWHEEL,
        };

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
            assert_scroll_steps_move_the_controls_by_the_offset(
                dark,
                queues_kind,
                620,
                200,
                "Queues",
            );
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
                                SPIED_PROCS.with(|procs| {
                                    procs.borrow_mut().insert(child as isize, previous)
                                });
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
                        let moves =
                            SPIED_MOVES.with(|moves| std::mem::take(&mut *moves.borrow_mut()));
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
                let scroll_bar =
                    || GetWindowLongPtrW(dialog.hwnd, GWL_STYLE) as u32 & WS_VSCROLL != 0;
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
            GetDlgCtrlID, GetWindow, GetWindowLongPtrW, GetWindowRect, BS_DEFPUSHBUTTON,
            BS_TYPEMASK, GWL_STYLE, GW_CHILD, GW_HWNDNEXT, WS_TABSTOP, WS_VISIBLE,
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
            add_window_height, settings_logical_height, settings_width, DialogKind, C_SCAN,
            D_ADD_OK, D_CANCEL, E_CLOSE, ID_WIZARD_START, J_CLOSE, L_ADD, L_SAVE, M_MP3, M_QUEUE,
            RENAME_LOGICAL_HEIGHT, RN_OK, R_SAVE, SETTINGS_FRAME, SPEED_LOGICAL_HEIGHT, SP_OK,
            S_OK, Y_SAVE,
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
                    let acted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        act(alert, &buttons)
                    }));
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
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_TAB;

        let link = alert_children(alert)
            .into_iter()
            .find(|child| child.1 == "SysLink")
            .expect("the offer has a link")
            .0;
        post_key(alert, VK_TAB);
        wait_until("Tab reaches the link first", || {
            focused_window(alert) == link
        });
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
                CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
                GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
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
    fn the_link_is_drawn_in_the_dark_link_colour_on_the_dark_scheme_and_in_the_system_colour_otherwise(
    ) {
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
            main_palette, ramp_font, scale, ADD_FOOTER, ADD_PAD, ALERT_BODY_ID, BODY_PX,
            FOCUS_MARGIN,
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
                                let owner = super::control(
                                    std::ptr::null_mut(),
                                    "STATIC",
                                    "",
                                    WS_POPUP,
                                    0,
                                    0,
                                );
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
                                window.right - window.left - 2 * ring
                                    >= extent.cx + 2 * scale(8, dpi),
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
    fn a_modern_alert_shows_a_scrolling_message_flat_on_the_card_and_a_classic_one_in_a_sunken_edge(
    ) {
        use windows_sys::Win32::UI::{
            Input::KeyboardAndMouse::VK_ESCAPE,
            WindowsAndMessaging::{
                DestroyWindow, GetWindowLongPtrW, SetPropW, GWL_EXSTYLE, GWL_STYLE,
                MB_ICONQUESTION, WS_BORDER, WS_EX_CLIENTEDGE, WS_POPUP,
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
    fn the_packages_ship_no_license_files_and_the_installer_removes_old_copies() {
        let read = |path: &str| {
            std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path))
                .unwrap_or_else(|error| panic!("{path}: {error}"))
        };
        let package = read("scripts/package.ps1");
        let inventory = read("scripts/release-inventory.py");
        let installer = read("packaging/installer.nsi");
        for line in package.lines() {
            let lower = line.to_lowercase();
            assert!(
                !lower.contains("third-party") && !lower.contains("licenses"),
                "the portable ZIP gets no license files: {line}"
            );
        }
        assert!(
            !inventory.contains("copyfile") && !inventory.contains("copytree"),
            "the inventory copies no license texts into the package"
        );
        for line in installer.lines().map(str::trim) {
            let lower = line.to_lowercase();
            if lower.starts_with("file ") || lower.starts_with("setoutpath ") {
                assert!(
                    !lower.contains("third-party") && !lower.contains("licenses"),
                    "the installer installs no license files: {line}"
                );
            }
        }
        for removal in [
            r#"Delete "$INSTDIR\THIRD-PARTY-NOTICES.txt""#,
            r#"RMDir /r "$INSTDIR\licenses""#,
        ] {
            assert!(
                installer.lines().any(|line| line.trim() == removal),
                "an installer upgrade removes the copy an earlier version installed: {removal}"
            );
        }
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
            if found.is_null()
                || (found as usize != alert && unsafe { IsWindowVisible(found) } != 0)
            {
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
            WindowsAndMessaging::{
                IDNO, IDOK, IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_OK, MB_YESNO,
            },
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
        let plain =
            |flags| move || unsafe { run_alert(std::ptr::null_mut(), "Body", "Title", flags) };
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
                native::apply_dark_mode(hwnd, true);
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
                native::apply_dark_mode(hwnd, true);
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
                native::apply_dark_mode(dialog.hwnd, true);
                assert_eq!(
                    stored(dialog.hwnd),
                    Some(!native::high_contrast() as i32),
                    "dark"
                );
                native::apply_dark_mode(dialog.hwnd, false);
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
        fn an_open_alert_over_a_window_that_follows_windows_switches_when_windows_changes_its_app_mode(
        ) {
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

                let manifest = include_str!("../../../assets/app.manifest")
                    .replace("@VERSION_QUAD@", "0.0.0.0");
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
                std::slice::from_raw_parts_mut(bits as *mut u32, (width * height) as usize)
                    .fill(fill);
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
                    pixels: std::slice::from_raw_parts(
                        self.bits,
                        (self.width * self.height) as usize,
                    )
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
            native::apply_dark_mode(dialog.hwnd, dark);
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

        fn dialogs_with_check_boxes() -> [Case; 8] {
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
                let (seen, problems) = with_styled_dialog(
                    true,
                    make,
                    width,
                    height,
                    |dialog| unsafe {
                        let mut seen = 0;
                        let mut problems = Vec::new();
                        for tab in 0..tabs {
                            dialog.show_tab(tab);
                            for (index, button) in check_boxes(dialog.hwnd).into_iter().enumerate()
                            {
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
                    },
                );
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
        fn a_disabled_push_button_is_dimmed_clearly_in_the_dark_scheme_and_left_alone_in_the_light_one(
        ) {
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
                        let button =
                            add_button(dialog, "A label to read", BS_AUTOCHECKBOX, 0, true);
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
        fn a_mirrored_dark_check_box_keeps_the_box_on_the_right_and_the_label_in_the_scheme_colour()
        {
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
            add_kind, answer_alert, crawler_kind, events_kind, job_log_kind, logins_kind,
            media_kind, on_private_desktop, press_escape, progress_kind, queues_kind, rename_kind,
            rules_kind, settings_kind, speed_kind, sync_kind, tools_kind, with_common_controls_6,
            wizard_kind, HiddenDialog,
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
                    BS_TYPEMASK, GWLP_WNDPROC, GWL_EXSTYLE, GWL_STYLE, GW_CHILD, GW_HWNDNEXT,
                    SW_SHOW, WM_GETFONT, WS_EX_LAYOUTRTL, WS_VISIBLE,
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
                    let (title_area, description_area) =
                        native::card_text_areas(width, dpi, modern, 1);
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
                    if a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
                    {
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
            let tabs =
                windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItem(ui.hwnd, native::S_TABS);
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
                            for case in cases() {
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
                        for case in cases().into_iter().filter(can_be_short) {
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
        static MEASURING_PROC: std::sync::atomic::AtomicIsize =
            std::sync::atomic::AtomicIsize::new(0);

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
                        &"A summary far too long to give any room to the buttons beside it. "
                            .repeat(4),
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
        fn a_dialog_that_changes_height_is_pulled_back_into_its_work_area_unless_it_spans_two_monitors(
        ) {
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

                let (before, after) =
                    resized(modern, work, Some(right), |_, _| (1500, 300), taller);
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
                    for case in cases() {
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
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    DestroyWindow, SetPropW, WS_POPUP,
                };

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
                                        native::ALERT_DPI
                                            .with(|alert_dpi| alert_dpi.set(Some(dpi)));
                                        let owner = native::control(
                                            null_mut(),
                                            "STATIC",
                                            "",
                                            WS_POPUP,
                                            0,
                                            0,
                                        );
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

        fn a_job(
            name: &str,
            state: crate::model::JobState,
            error: Option<&str>,
        ) -> crate::model::Job {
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
                            let Some(dpi) = largest_scale_the_screen_holds(dialog.hwnd, &case)
                            else {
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
}
