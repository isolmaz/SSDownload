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
    update::{UpdateProgress, UpdateView},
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
        Accessibility::{NotifyWinEvent, HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        Controls::*,
        HiDpi::{
            AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi,
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        },
        Input::KeyboardAndMouse::{
            EnableWindow, GetCapture, GetFocus, GetKeyState, IsWindowEnabled, RegisterHotKey,
            ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, UnregisterHotKey, MOD_CONTROL,
            MOD_NOREPEAT, MOD_SHIFT, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, VK_DELETE, VK_DOWN,
            VK_END, VK_F2, VK_F5, VK_HOME, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_TAB, VK_UP,
        },
        Shell::*,
        WindowsAndMessaging::*,
    },
};

mod accessible;
mod adding;
mod alert;
mod card;
mod commands;
mod dialog_commands;
mod dialog_controls;
mod dialog_layout;
mod dialog_links;
mod dialog_refresh;
mod fluent;
mod focus;
mod links;
mod reorder;
mod theme;
mod wizard_tools;
use accessible::*;
use adding::*;
use alert::*;
use card::*;
use commands::*;
use dialog_commands::*;
use dialog_controls::*;
use dialog_layout::*;
use dialog_links::*;
use dialog_refresh::*;
use fluent::*;
use focus::*;
use links::*;
use reorder::*;
use theme::*;
use wizard_tools::*;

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
/// The links of dropped files or of an imported list (lparam = `Box<ListRead>`).
const WM_LIST_READ: u32 = WM_APP + 45;
const WM_SHOW_WIZARD: u32 = WM_APP + 33;
/// The main window has taken another saved colour mode and has the other windows follow. Posted: an
/// open alert has the main window apply its scheme again, which it cannot do inside `refresh`.
const WM_COLOR_MODE_SAVED: u32 = WM_APP + 46;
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
/// What a drop on the target would do: nothing while a modal dialog keeps its window disabled,
/// because OLE delivers to disabled windows too.
unsafe fn drop_effect(target: *const DropTarget) -> u32 {
    if IsWindowEnabled((*target).hwnd) != 0 {
        DROPEFFECT_COPY
    } else {
        DROPEFFECT_NONE
    }
}
unsafe extern "system" fn drop_drag_enter(
    this: *mut DropTarget,
    _data: *mut c_void,
    _keys: u32,
    _point: i64,
    effect: *mut u32,
) -> i32 {
    if !effect.is_null() {
        *effect = drop_effect(this);
    }
    S_OK_
}
unsafe extern "system" fn drop_drag_over(
    this: *mut DropTarget,
    _keys: u32,
    _point: i64,
    effect: *mut u32,
) -> i32 {
    if !effect.is_null() {
        *effect = drop_effect(this);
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
pub const ID_CHANGE_FOLDER: i32 = 1119;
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
/// Posted once for any number of rows whose selection changed.
const WM_SELECTION: u32 = WM_APP + 43;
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
/// Ctrl+C.
const ID_COPY_KEY: i32 = 1407;
const ID_SHOW_TOUR: i32 = 1420;

pub const ID_WIZARD_VIDEO: i32 = 2401;
pub const ID_WIZARD_FILE: i32 = 2402;
pub const ID_WIZARD_AUDIO: i32 = 2403;
pub const ID_WIZARD_START: i32 = 2404;
pub const ID_WIZARD_SIMPLE: i32 = 2405;
pub const ID_WIZARD_ADVANCED: i32 = 2406;
pub const ID_WIZARD_CLASSIC: i32 = 2407;
pub const ID_WIZARD_MODERN: i32 = 2408;
pub const ID_WIZARD_RETRY: i32 = 2409;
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
const R_EXTENSIONS: i32 = 2535;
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
    /// The control that had the keyboard when the window was last the active one.
    kept_focus: std::cell::Cell<HWND>,
    visible_ids: Vec<String>,
    row_cache: HashMap<String, Vec<String>>,
    /// The Job log tab's page with the job and the file stamps it was read
    /// for: a refresh that finds the same stamps keeps the page.
    job_log: std::cell::RefCell<Option<JobLogPage>>,
    /// What the details box shows: the page of the tabs and the downloads it is about.
    details_page: std::cell::RefCell<(usize, Vec<String>)>,
    taskbar_created: u32,
    /// What the shell sends once the window has a new taskbar button.
    taskbar_button_created: u32,
    /// Whether a `WM_SELECTION` is on its way.
    selection_posted: std::cell::Cell<bool>,
    commands: Commands,
    /// Lists whose links wait for the modal dialog over the window to close.
    lists_read: Vec<ListRead>,
    snapshot: AppSnapshot,
    filter_value: Filter,
    last_show_seq: u64,
    /// Last browser handoff the picker was opened for; a changed `seq` opens it.
    last_launch_seq: u64,
    seen_messages: u64,
    /// The last completion event that was shown.
    seen_events: u64,
    /// Until when the status line keeps the message it shows.
    message_until: std::cell::Cell<Option<Instant>>,
    known_completed: HashSet<String>,
    clipboard_sequence_text: String,
    wizard_pending: bool,
    /// Surface depth and developer mode the menu bar currently reflects, so a
    /// settings change rebuilds it exactly once.
    ui_mode: UiMode,
    debug_mode: bool,
    /// Bottom-right progress of the dependency install, which the application starts on
    /// its own: what it has already told the user, so a repaint never repeats it.
    dependency_notice: ProgressNotice,
    /// Whether an update is on its way, which its window and the status line show.
    update_busy: bool,
    /// Whether the user has been told that the update waits for a restart.
    update_ready: bool,
    /// Menu bar item the keyboard or the mouse has hot, -1 when none.
    menu_hot: i32,
    /// True while a popup the bar owns is tracking: the item that opened it
    /// keeps its highlight even after the cursor moved into the popup.
    menu_open: bool,
    /// The update the Yardım menu and the title currently announce, and whether it waits for a
    /// restart; a check that finishes after the window exists changes it.
    update_version: Option<(String, bool)>,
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
    /// Rows being dragged to a new place in the queue order.
    dragging: Option<RowDrag>,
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
    /// The checks the refresh timer repeats. Only `run` sets it: a window made for a test asks no
    /// server.
    upkeep: Option<crate::upkeep::Upkeep>,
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
        let (raw, hwnd) = create_main_window(app, &snapshot, management_capable)?;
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
        crate::update::report_install_failure((*raw).app.paths());
        (*raw).upkeep = Some(crate::upkeep::Upkeep::default());
        // Policies older versions wrote block the extension; a developer run
        // is never interrupted by the prompt this may need.
        if !(*raw).app.snapshot().settings.debug_mode {
            crate::gui::clean_legacy_extension_policies((*raw).app.clone());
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
                fVirt: FVIRTKEY | FCONTROL,
                key: b'C' as u16,
                cmd: ID_COPY_KEY as u16,
            },
            ACCEL {
                fVirt: FVIRTKEY,
                key: VK_F2,
                cmd: ID_RENAME as u16,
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
            if main_message && loword(msg.wParam) == VK_MENU {
                match msg.message {
                    WM_SYSKEYDOWN => show_menu_hint(&mut *raw, true),
                    WM_SYSKEYUP => show_menu_hint(&mut *raw, false),
                    _ => {}
                }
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
        close_cards();
        drop(Box::from_raw(raw));
        drop(ole);
        Ok(())
    }
}

/// Creates the main window, hidden, over `app` as `snapshot` shows it. The caller owns the state
/// box, which has to outlive the window.
unsafe fn create_main_window(
    app: App,
    snapshot: &AppSnapshot,
    management_capable: bool,
) -> Result<(*mut MainUi, HWND)> {
    let update_version = crate::update::announced(&app);
    let state = Box::new(MainUi {
        commands: Commands::start(app.clone()),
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
        kept_focus: std::cell::Cell::new(null_mut()),
        visible_ids: Vec::new(),
        row_cache: HashMap::new(),
        job_log: std::cell::RefCell::new(None),
        details_page: std::cell::RefCell::new((0, Vec::new())),
        taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
        taskbar_button_created: RegisterWindowMessageW(wide("TaskbarButtonCreated").as_ptr()),
        selection_posted: std::cell::Cell::new(false),
        lists_read: Vec::new(),
        snapshot: snapshot.clone(),
        filter_value: Filter::All,
        last_show_seq: snapshot.show_window_seq,
        // The handoff sequence is process-wide monotonic, so the first tick
        // opens whatever handoff is live instead of skipping one that
        // arrived before this window existed.
        last_launch_seq: 0,
        seen_messages: snapshot.messages.last().map_or(0, |m| m.id),
        seen_events: snapshot.completion_events.last().map_or(0, |e| e.id),
        message_until: std::cell::Cell::new(None),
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
        update_busy: false,
        update_ready: false,
        menu_hot: -1,
        menu_open: false,
        update_version,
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
        dragging: None,
        filter_counts: Vec::new(),
        upkeep: None,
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
    Ok((raw, hwnd))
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
        style: CS_DBLCLKS,
        lpfnWndProc: Some(main_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: icon,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: null_mut(),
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
        style: 0,
        lpfnWndProc: Some(dialog_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: icon,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: null_mut(),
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
        style: 0,
        lpfnWndProc: Some(alert_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: icon,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: null_mut(),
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
    if msg == WM_COLOR_MODE_SAVED {
        recolour_other_windows();
        return 0;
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
    if msg == ui.taskbar_button_created && msg != 0 {
        if let Some(taskbar) = ui.taskbar.as_mut() {
            taskbar.new_button();
        }
        update_taskbar_progress(ui);
        return 0;
    }
    match msg {
        WM_ACTIVATE => {
            if loword(wparam) as u32 == WA_INACTIVE {
                keep_focus(hwnd, &ui.kept_focus);
                show_menu_hint(ui, false);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETFOCUS => {
            pass_focus(hwnd, &ui.kept_focus, ui.list);
            0
        }
        WM_SELECTION => {
            ui.selection_posted.set(false);
            update_details(ui);
            0
        }
        WM_ERASEBKGND => {
            let mut rect: RECT = zeroed();
            GetClientRect(hwnd, &mut rect);
            FillRect(wparam as HDC, &rect, GetSysColorBrush(COLOR_WINDOW));
            1
        }
        WM_NCPAINT => {
            // The default draws a light line under the menu bar, so the strip is
            // painted after it. The update region goes on as it came: with one
            // of our own the window loses the frame that Windows composes and
            // gets the basic one.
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
                paint_menu_strip(ui);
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
            if ui.splitting.is_some() {
                // During a split drag the layout moves the controls without painting them.
                let all = RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN;
                RedrawWindow(hwnd, null(), null_mut(), all);
            } else if modern() {
                InvalidateRect(hwnd, null(), 1);
            }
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
            read_windows_colours();
            let dark = settings_dark(&ui.snapshot.settings);
            apply_main_scheme(ui, dark);
            0
        }
        WM_DISPLAYCHANGE => {
            keep_window_on_screen(hwnd);
            update_main_dpi(ui);
            0
        }
        WM_TIMER if wparam == TIMER_REFRESH => {
            refresh(ui, false);
            if let Some(upkeep) = ui.upkeep.as_mut().filter(|_| !ui.exiting) {
                upkeep.tick(&ui.app, &ui.snapshot);
            }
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
        WM_TIMER if wparam == TIMER_DRAG => {
            tick_row_drag(ui);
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
            move_row_drag(ui, lparam);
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
            drop_rows(ui, lparam);
            0
        }
        WM_CAPTURECHANGED => {
            cancel_row_drag(ui);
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
                begin_row_drag(ui);
                return 0;
            }
            if modern() && hdr.hwndFrom == ui.list && hdr.code == LVN_GETINFOTIPW {
                cell_tip(ui, &mut *(lparam as *mut NMLVGETINFOTIPW));
                return 0;
            }
            if hdr.hwndFrom == ui.list {
                if hdr.code == LVN_ITEMCHANGED {
                    // One arrives for every row, thousands for Ctrl+A on a long list, and for
                    // every text written to a cell.
                    let change = &*(lparam as *const NMLISTVIEW);
                    if (change.uNewState ^ change.uOldState) & LVIS_SELECTED != 0
                        && !ui.selection_posted.get()
                    {
                        ui.selection_posted
                            .set(PostMessageW(hwnd, WM_SELECTION, 0, 0) != 0);
                    }
                } else if hdr.code == NM_CLICK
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
        WM_DROPFILES => {
            handle_drop(ui, wparam as HDROP);
            0
        }
        WM_DROP_FILES => {
            let paths = Box::from_raw(lparam as *mut Vec<PathBuf>);
            handle_dropped_paths(ui, *paths);
            0
        }
        WM_LIST_READ => {
            let list = *Box::from_raw(lparam as *mut ListRead);
            if ui.exiting {
                // The window goes before anyone could answer the dialog.
                return 0;
            }
            if IsWindowEnabled(hwnd) == 0 {
                // It waits for the modal dialog that has opened meanwhile.
                ui.lists_read.push(list);
                return 0;
            }
            match list.links {
                Ok(links) => show_add_dialog(hwnd, ui.app.clone(), links, false),
                Err((text, icon)) => {
                    message(hwnd, &text, list.title, MB_OK | icon);
                }
            }
            0
        }
        WM_ENABLE => {
            if wparam != 0 {
                for list in ui.lists_read.drain(..) {
                    post_list(hwnd, list);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DROP_TEXT => {
            let value = Box::from_raw(lparam as *mut String);
            if IsWindowEnabled(hwnd) == 0 {
                // A modal dialog opened between the drop and this message.
                return 0;
            }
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
            // NOTIFYICON_VERSION_4 packs the icon ID in HIWORD(lParam) and the place the user
            // picked in wParam.
            let anchor = POINT {
                x: loword(wparam) as i16 as i32,
                y: hiword(wparam) as i16 as i32,
            };
            handle_tray(ui, loword(lparam as usize) as u32, anchor);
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
            ShutdownBlockReasonCreate(
                hwnd,
                wide(crate::i18n::ui(
                    "İndirmeler kaydediliyor.",
                    "Saving the downloads.",
                ))
                .as_ptr(),
            );
            ui.app.updates().withdraw();
            begin_exit(ui);
            ShutdownBlockReasonDestroy(hwnd);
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
            KillTimer(hwnd, TIMER_DRAG);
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

#[link(name = "user32")]
extern "system" {
    /// Shows `reason` on the screen Windows covers the desktop with while it waits for `hwnd`.
    fn ShutdownBlockReasonCreate(hwnd: HWND, reason: *const u16) -> BOOL;
    fn ShutdownBlockReasonDestroy(hwnd: HWND) -> BOOL;
}

/// Underlines the access keys of the menu bar, or stops to. Windows reserves the underline for
/// the time Alt is held.
unsafe fn show_menu_hint(ui: &mut MainUi, hint: bool) {
    if ui.menu_hint != hint {
        ui.menu_hint = hint;
        DrawMenuBar(ui.hwnd);
        // The menu code paints the activated bar itself, after the key that activated it. The
        // strip is repainted one message later, from inside the menu loop, so the dark surface
        // wins.
        PostMessageW(ui.hwnd, WM_PAINT_MENU, 0, 0);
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

/// The width of every column in 96-dpi pixels until the user sizes it.
fn default_column_widths() -> [i32; 6] {
    if modern() {
        MAIN_COLUMNS.map(|(_, _, width)| width)
    } else {
        CLASSIC_COLUMN_WIDTHS
    }
}

/// The width of every column in pixels: the saved one, or the default for a column the user did
/// not size.
fn stored_column_widths(settings: &Settings, dpi: u32) -> [i32; 6] {
    let mut widths = default_column_widths();
    for (width, &saved) in widths.iter_mut().zip(&settings.column_widths) {
        if (1..=MAX_COLUMN_WIDTH).contains(&saved) {
            *width = saved;
        }
    }
    widths.map(|width| scale(width, dpi))
}
/// The widest a saved column can be; a list wider than any screen comes from a damaged file.
const MAX_COLUMN_WIDTH: i32 = 4096;

/// The widths as the settings keep them: in 96-dpi pixels, 0 for a column with its default width.
unsafe fn column_widths_to_save(ui: &MainUi) -> Vec<i32> {
    let dpi = ui.dpi.max(96);
    let widths: Vec<i32> = shown_column_widths(ui)
        .iter()
        .zip(default_column_widths())
        .map(|(&width, default)| {
            if width == scale(default, dpi) {
                0
            } else {
                (width * 96 + dpi as i32 / 2) / dpi as i32
            }
        })
        .collect();
    if widths.iter().any(|&width| width != 0) {
        widths
    } else {
        Vec::new()
    }
}

/// The width of every column as the list shows it. A hidden column keeps the width it had, and
/// so does Modern's last one, which only fills the list.
unsafe fn shown_column_widths(ui: &MainUi) -> [i32; 6] {
    let count = SendMessageW(list_header(ui), HDM_GETITEMCOUNT, 0, 0).max(0) as usize;
    let sized = ui.columns.len().saturating_sub(usize::from(modern()));
    let mut widths = ui.column_widths;
    for (view, &column) in ui.columns.iter().enumerate().take(count.min(sized)) {
        let width = SendMessageW(ui.list, LVM_GETCOLUMNWIDTH, view, 0) as i32;
        if width > 0 {
            widths[column] = width;
        }
    }
    widths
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
    ui.column_widths = shown_column_widths(ui);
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
/// show a repaint half done. A mirrored window paints on screen all the same: its list prints
/// the frame and the scroll bar at the wrong side.
unsafe fn present_client(hwnd: HWND) {
    if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYOUTRTL != 0 || IsIconic(hwnd) != 0 {
        RedrawWindow(
            hwnd,
            null(),
            null_mut(),
            RDW_ERASE | RDW_FRAME | RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
        return;
    }
    let mut window: RECT = zeroed();
    GetWindowRect(hwnd, &mut window);
    let mut client: RECT = zeroed();
    GetClientRect(hwnd, &mut client);
    let width = window.right - window.left;
    let height = window.bottom - window.top;
    if width <= 0 || height <= 0 || client.right <= 0 || client.bottom <= 0 {
        RedrawWindow(
            hwnd,
            null(),
            null_mut(),
            RDW_ERASE | RDW_FRAME | RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
        return;
    }
    let mut origin = POINT { x: 0, y: 0 };
    ClientToScreen(hwnd, &mut origin);
    // Without DCX_CLIPCHILDREN the blit covers the controls as well.
    let target = GetDCEx(hwnd, null_mut(), DCX_CACHE);
    if target.is_null() {
        RedrawWindow(
            hwnd,
            null(),
            null_mut(),
            RDW_ERASE | RDW_FRAME | RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
        return;
    }
    let memory = CreateCompatibleDC(target);
    let bitmap = if memory.is_null() {
        null_mut()
    } else {
        CreateCompatibleBitmap(target, width, height)
    };
    if memory.is_null() || bitmap.is_null() {
        if !bitmap.is_null() {
            DeleteObject(bitmap);
        }
        if !memory.is_null() {
            DeleteDC(memory);
        }
        ReleaseDC(hwnd, target);
        RedrawWindow(
            hwnd,
            null(),
            null_mut(),
            RDW_ERASE | RDW_FRAME | RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
        return;
    }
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
    ui.column_widths = stored_column_widths(&ui.snapshot.settings, ui.dpi);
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
    let dark = settings_dark(&ui.snapshot.settings);
    apply_main_scheme(ui, dark);
    layout_main(ui);
    name_main_controls(ui);
    refresh(ui, true);
}

unsafe fn apply_main_scheme(ui: &mut MainUi, dark: bool) {
    apply_scheme(ui.hwnd, dark, || {
        if modern() {
            refresh_main_surfaces(ui);
        }
    });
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
            cx: ui.column_widths[index],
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
    SetMenu(
        ui.hwnd,
        create_main_menu(ui.ui_mode, ui.debug_mode, ui.update_version.as_ref()),
    );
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
    let menu = create_main_menu(ui.ui_mode, ui.debug_mode, ui.update_version.as_ref());
    SetMenu(ui.hwnd, menu);
    apply_main_metrics(ui);
}

/// Names the controls without a label of their own for screen readers.
unsafe fn name_main_controls(ui: &MainUi) {
    set_accessible_names(&[
        (ui.details, crate::i18n::ui("İş ayrıntıları", "Job details")),
        (
            ui.search,
            crate::i18n::ui("İndirmelerde ara", "Search downloads"),
        ),
        (ui.filter, crate::i18n::ui("Filtre", "Filter")),
        (ui.list, crate::i18n::ui("İndirme işleri", "Downloads")),
    ]);
}

/// Menu bar in the order standard Windows applications use. Mnemonics are
/// unique inside each menu; dialog openers keep the trailing ellipsis.
unsafe fn create_main_menu(mode: UiMode, debug: bool, update: Option<&(String, bool)>) -> HMENU {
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
    append(
        jobs,
        ID_CHANGE_FOLDER,
        crate::i18n::ui("Klasörü d&eğiştir...", "Cha&nge folder..."),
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
        crate::i18n::ui(
            "Medya &desteğini kur veya güncelle...",
            "&Install or update media support...",
        ),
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
    if let Some((version, waits)) = update {
        let label = if *waits {
            crate::i18n::ui_format!(
                "Yeniden başlatıp k&ur ({version})...",
                "&Restart to update ({version})...",
                version = version
            )
        } else {
            crate::i18n::ui_format!(
                "Güncellemeyi k&ur ({version})...",
                "&Install update ({version})...",
                version = version
            )
        };
        append(help, ID_INSTALL_UPDATE, &label);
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
    let update_version = crate::update::announced(&ui.app);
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
    let menu = create_main_menu(mode, debug, ui.update_version.as_ref());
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
        name_main_controls(ui);
        // The languages use different faces.
        if modern() {
            apply_main_metrics(ui);
            update_details(ui);
        } else {
            refresh_classic_fonts(ui);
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

/// The entry that installs, repairs or updates the media support can be used
/// while no install is running. Called on every tick so the state follows the
/// snapshot.
unsafe fn update_tools_menu(ui: &MainUi, snapshot: &AppSnapshot) {
    let usable = !snapshot.installing_tools;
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
    ui.column_widths = shown_column_widths(ui);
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
    refresh_classic_fonts(ui);
    layout_main(ui);
    DrawMenuBar(ui.hwnd);
}

/// Gives Classic's controls and its menu bar the fonts for the DPI and the language.
unsafe fn refresh_classic_fonts(ui: &mut MainUi) {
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
}

unsafe fn layout_main(ui: &MainUi) {
    if modern() {
        layout_modern(ui);
    } else {
        layout_classic(ui);
    }
}

/// Moves a batch of child controls atomically via `DeferWindowPos`, falling
/// back to individual `MoveWindow` calls if deferred positioning fails.
unsafe fn apply_moves(moves: &[(HWND, i32, i32, i32, i32, bool)]) {
    if moves.is_empty() {
        return;
    }
    let mut hdwp = BeginDeferWindowPos(moves.len() as i32);
    for &(hwnd, x, y, w, h, repaint) in moves {
        if hdwp.is_null() {
            break;
        }
        let flags = SWP_NOZORDER | SWP_NOACTIVATE | if repaint { 0 } else { SWP_NOREDRAW };
        hdwp = DeferWindowPos(hdwp, hwnd, null_mut(), x, y, w, h, flags);
    }
    if !hdwp.is_null() && EndDeferWindowPos(hdwp) != 0 {
        return;
    }
    for &(hwnd, x, y, w, h, repaint) in moves {
        MoveWindow(hwnd, x, y, w, h, repaint as BOOL);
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
    let mut moves = Vec::with_capacity(10);
    let mut x = m;
    for (i, &button) in ui.toolbar.iter().take(5).enumerate() {
        // A longer translation widens its button instead of being cut off.
        let width = widths[i].max(text_width(button) + scale(24, ui.dpi));
        moves.push((button, x, top, width, bh, true));
        x += width + gap;
    }
    x = m;
    let search_top = top + bh + gap;
    let filter_w = scale(125, ui.dpi);
    let label = ui.toolbar[5];
    // "Search:" is wider than "Ara:", so the label follows its own text.
    let label_w = (text_width(label) + scale(2, ui.dpi)).max(scale(30, ui.dpi));
    let search_w = (w - x - filter_w - m * 2 - label_w - scale(6, ui.dpi)).max(scale(120, ui.dpi));
    moves.push((
        label,
        x,
        search_top + scale(8, ui.dpi),
        label_w,
        scale(20, ui.dpi),
        true,
    ));
    x += label_w + scale(4, ui.dpi);
    moves.push((
        ui.search,
        x,
        search_top + scale(2, ui.dpi),
        search_w,
        scale(27, ui.dpi),
        true,
    ));
    moves.push((
        ui.filter,
        x + search_w + gap,
        search_top + scale(2, ui.dpi),
        filter_w,
        scale(240, ui.dpi),
        true,
    ));
    let status_h = scale(24, ui.dpi);
    let details_h = (h / 4).clamp(scale(130, ui.dpi), scale(210, ui.dpi));
    let list_top = search_top + bh + scale(10, ui.dpi);
    let details_y = h - status_h - details_h - m;
    moves.push((
        ui.list,
        m,
        list_top,
        w - 2 * m,
        (details_y - list_top - gap).max(scale(100, ui.dpi)),
        true,
    ));
    moves.push((ui.details, m, details_y, w - 2 * m, details_h, true));
    apply_moves(&moves);
    SendMessageW(ui.status, WM_SIZE, 0, 0);
    // The batch can move the details box over the status bar, which then takes those pixels along.
    InvalidateRect(ui.status, null(), 1);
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
    let filter_rect = inflate(
        RECT {
            left: filter_x,
            top,
            right: filter_x + filter_w,
            bottom: top + row,
        },
        ring,
        ring,
    );
    let filter_height = filter_rect.bottom - filter_rect.top;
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
    let (sx, sy, sw, sh) = search_rect(ui.search, frame, ui.dpi);
    if ui.labels_hidden.replace(!labels) == labels {
        for button in MAIN_BUTTONS {
            InvalidateRect(GetDlgItem(ui.hwnd, button.0), null(), 0);
        }
    }
    SendMessageW(ui.tooltip, TTM_ACTIVATE, !labels as usize, 0);

    let geometry = split_geometry(ui);
    let (pad_x, pad_y) = (s(PAGE_PAD_X), s(PAGE_PAD_Y));
    let page_h = s(ui.page_height).clamp(geometry.min_page, geometry.max_page);
    let page_top = geometry.page_bottom - page_h;
    let tabs_top = page_top - s(4) - geometry.tabs;
    let list_bottom = tabs_top - geometry.gap;
    let inset = s(LIST_INSET);
    // A split drag repaints the whole window after each layout, so its moves
    // leave the screen alone until then.
    let repaint = ui.splitting.is_none();
    // The first tab's label starts where the page text starts.
    let text_x = m + pad_x + loword(SendMessageW(ui.details, EM_GETMARGINS, 0, 0) as usize) as i32;
    let mut first: RECT = zeroed();
    SendMessageW(ui.tabs, TCM_GETITEMRECT, 0, &mut first as *mut _ as isize);
    let tabs_x = text_x - first.left - s(TAB_PAD);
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

    let mut moves = Vec::with_capacity(10);
    moves.push((
        ui.filter,
        filter_rect.left,
        filter_rect.top,
        filter_rect.right - filter_rect.left,
        filter_height + s(200),
        true,
    ));
    moves.push((ui.search, sx, sy, sw, sh, true));
    let mut x = m;
    for ((id, _, _), width) in MAIN_BUTTONS.iter().zip(button_widths(ui, labels)) {
        moves.push((
            GetDlgItem(ui.hwnd, *id),
            x - ring,
            top - ring,
            width + 2 * ring,
            row + 2 * ring,
            true,
        ));
        x += width + gap;
    }
    moves.push((
        ui.list,
        m + inset,
        geometry.list_top + inset,
        w - 2 * m - 2 * inset,
        list_bottom - geometry.list_top - 2 * inset,
        repaint,
    ));
    moves.push((
        ui.tabs,
        tabs_x,
        tabs_top,
        w - m - tabs_x,
        geometry.tabs,
        repaint,
    ));
    moves.push((
        ui.details,
        m + pad_x,
        page_top + pad_y,
        w - 2 * m - 2 * pad_x,
        lines * line,
        repaint,
    ));
    let mut list: RECT = zeroed();
    GetClientRect(ui.list, &mut list);
    let width = list.right;
    apply_moves(&moves);
    fit_combo_height(ui.filter, filter_height);
    fit_last_column(ui);
    GetClientRect(ui.list, &mut list);
    if list.right != width {
        // The plate of a selected row is rounded at the edge of the list.
        InvalidateRect(ui.list, null(), 0);
    }
    SendMessageW(ui.status, WM_SIZE, 0, 0);
    // As in Classic, the batch can move the details over the status line.
    InvalidateRect(ui.status, null(), 1);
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
                force_update: true,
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
        ID_MINI_PANEL => {
            open_card(ui.hwnd, ui.app.clone(), CardKind::Panel);
        }
        ID_COPY_URL => {
            let urls: Vec<&str> = selected_jobs(ui)
                .iter()
                .map(|job| job.request.url.as_str())
                .collect();
            if urls.is_empty() {
                return;
            }
            let joined = urls.join("\r\n");
            let copied = set_clipboard_text(&joined);
            if copied {
                // The clipboard listener must not announce our own copy as a
                // newly found link.
                ui.clipboard_sequence_text = joined;
            }
            show_message(
                ui,
                if copied {
                    crate::i18n::ui(
                        "Adres panoya kopyalandı.",
                        "Address copied to the clipboard.",
                    )
                } else {
                    crate::i18n::ui(
                        "Adres panoya kopyalanamadı.",
                        "The address could not be copied to the clipboard.",
                    )
                },
            );
        }
        ID_COPY_KEY => {
            let focus = GetFocus();
            if focus == ui.search || focus == ui.details {
                SendMessageW(focus, WM_COPY, 0, 0);
            } else {
                main_command(ui, ID_COPY_URL, 0);
            }
        }
        ID_REDOWNLOAD => {
            let batch = selected_jobs(ui)
                .iter()
                .map(|job| {
                    let mut request = job.request.idempotency_view();
                    request.request_id = None;
                    request.directory = job.path.parent().map(Path::to_path_buf);
                    Action::Add { request }
                })
                .collect();
            ui.commands.send(batch);
        }
        ID_RENAME => {
            if let [job] = selected_jobs(ui)[..] {
                if renamable(job) {
                    show_rename(ui.hwnd, ui.app.clone(), job.id.clone(), job.name.clone());
                }
            }
        }
        ID_CHANGE_FOLDER => change_folder(ui),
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
            let batch = selected_jobs(ui)
                .into_iter()
                .filter(|job| startable(job))
                .map(|job| Action::StartNow { id: job.id.clone() })
                .collect();
            ui.commands.send(batch);
        }
        ID_FINISH_RECORDING => {
            let ids: Vec<String> = selected_jobs(ui)
                .iter()
                .filter(|job| recording_finishable(job))
                .map(|job| job.id.clone())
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
            let stored = queue_that_shuts_down(&snapshot.settings).cloned();
            let enabled = !snapshot.shutdown_when_done && stored.is_none();
            if let Some(mut queue) = stored {
                queue.completion = CompletionAction::None;
                dispatch(ui, Action::UpdateQueuePolicy { queue });
            }
            dispatch(ui, Action::SetShutdownWhenDone { enabled });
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
            // The program that had the key can be gone, and Settings says whether it works.
            HOTKEY_REFUSED.set(false);
            sync_hotkey(ui);
            show_settings_dialog(ui.hwnd, ui.app.clone(), snapshot.settings);
        }
        ID_QUEUE_MANAGER if ui.management_capable => {
            show_queue_manager(ui.hwnd, ui.app.clone(), selected_ids(ui))
        }
        ID_EVENT_LOG => show_event_log(ui.hwnd, ui.app.clone()),
        ID_JOB_LOG => show_selected_job_log(ui),
        ID_UPDATE_CHECK | ID_INSTALL_UPDATE => check_for_updates(&ui.app),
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
        // The dialog manager turns Escape into IDCANCEL. It ends a drag of rows; in Modern's
        // search box it clears the text.
        IDCANCEL if ui.dragging.is_some() => cancel_row_drag(ui),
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
            let mut keys = crate::i18n::ui(
                "Ctrl+N  Yeni indirme\nCtrl+Shift+N  Video indir\nCtrl+V  Panodaki URL'leri ekle\nCtrl+C  Adresi kopyala\nCtrl+F  Arama\nCtrl+A  Tümünü seç\nDelete  Seçilenleri kaldır\nF2  Yeniden adlandır\nF5  Yenile\nEnter  Dosyayı aç\nBoşluk  Duraklat / sürdür\nAlt+Home / Alt+End  En üste / en alta taşı",
                "Ctrl+N  New download\nCtrl+Shift+N  Download video\nCtrl+V  Add URLs from the clipboard\nCtrl+C  Copy address\nCtrl+F  Search\nCtrl+A  Select all\nDelete  Remove selected\nF2  Rename\nF5  Refresh\nEnter  Open file\nSpace  Pause / resume\nAlt+Home / Alt+End  Move to top / bottom",
            )
            .to_string();
            if ui.hotkey_registered {
                keys.push('\n');
                keys.push_str(hotkey_label());
            }
            message(
                ui.hwnd,
                &keys,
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
    let update = crate::update::announced(&ui.app)
        .filter(|(candidate, _)| crate::update::is_newer(version, candidate))
        .map(|(candidate, waits)| {
            if waits {
                crate::i18n::ui_format!(
                    " · Güncelleme için yeniden başlatın ({candidate})",
                    " · Restart to update ({candidate})",
                    candidate = candidate
                )
            } else {
                crate::i18n::ui_format!(
                    " · Güncelleme var ({candidate})",
                    " · Update available ({candidate})",
                    candidate = candidate
                )
            }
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
            Some(value) => format!(
                "SSDownload · {summary} · {}",
                percent_text((value * 100.0) as u32)
            ),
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

thread_local! {
    /// Whether another program had Ctrl+Shift+D when it was last asked for.
    static HOTKEY_REFUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What the setting for Ctrl+Shift+D says, which includes that the key does not work now.
fn hotkey_label() -> &'static str {
    if HOTKEY_REFUSED.get() {
        crate::i18n::ui(
            "Ctrl+Shift+D ile panodaki bağlantıyı ekle (tuşu şu anda başka bir program kullanıyor)",
            "Add the clipboard's link with Ctrl+Shift+D (another program uses the key now)",
        )
    } else {
        crate::i18n::ui(
            "Ctrl+Shift+D ile panodaki bağlantıyı her yerden ekle",
            "Add the clipboard's link from anywhere with Ctrl+Shift+D",
        )
    }
}

/// Ctrl+Shift+D follows `Settings.global_hotkey`. A refusal is not retried every tick: the key
/// stays with its owner until the setting or Settings is opened again.
unsafe fn sync_hotkey(ui: &mut MainUi) {
    let wanted = ui.snapshot.settings.global_hotkey;
    if !wanted {
        HOTKEY_REFUSED.set(false);
    }
    if wanted == ui.hotkey_registered || HOTKEY_REFUSED.get() {
        return;
    }
    if wanted {
        ui.hotkey_registered = RegisterHotKey(
            ui.hwnd,
            HOTKEY_ADD,
            MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
            b'D' as u32,
        ) != 0;
        HOTKEY_REFUSED.set(!ui.hotkey_registered);
        if !ui.hotkey_registered {
            ui.app.message(
                crate::i18n::ui(
                    "Ctrl+Shift+D tuşunu başka bir program kullanıyor; panodaki bağlantıyı eklemez.",
                    "Another program uses Ctrl+Shift+D, so it does not add the clipboard's link.",
                )
                .into(),
                false,
            );
        }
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
        let placement = placement_for(saved);
        if SetWindowPlacement(hwnd, &placement) != 0 {
            // A move to a monitor with another DPI has scaled the window; there, the second call
            // gives it the saved size.
            SetWindowPlacement(hwnd, &placement);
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

/// Stores where the window is and how wide its columns are.
unsafe fn save_placement(ui: &MainUi) {
    let Some(value) = placement_to_save(ui.hwnd, ui.shown.get()) else {
        return;
    };
    let widths = column_widths_to_save(ui);
    let mut settings = ui.app.snapshot().settings;
    if settings.window_placement != Some(value) || settings.column_widths != widths {
        settings.window_placement = Some(value);
        settings.column_widths = widths;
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
            "Yeni indirme için Ctrl+N'ye bas ya da bir bağlantıyı pencereye sürükle. Tarayıcıda videonun üstündeki SSDownload düğmesi kaliteyi seçtirir.",
            "Press Ctrl+N for a new download or drop a link on the window. In the browser, the SSDownload button over a video lets you pick the quality.",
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

/// The third-party notices in the folder of the program, else the page of them.
fn licenses_link(folder: Option<&Path>) -> String {
    folder
        .map(|folder| folder.join("THIRD-PARTY-NOTICES.txt"))
        .filter(|file| file.is_file())
        .map_or_else(licenses_url, |file| file.display().to_string())
}

/// The page or file an About button opens, `None` for the buttons that open none.
fn about_link(button: i32) -> Option<String> {
    match button {
        ABOUT_NOTES => Some("https://ssdownload.isolmaz.com/changelog.html".to_string()),
        ABOUT_LICENSES => {
            let program = std::env::current_exe().ok();
            Some(licenses_link(program.as_deref().and_then(Path::parent)))
        }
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

/// Moves the selected downloads that neither run nor are complete to a folder the user picks.
unsafe fn change_folder(ui: &MainUi) {
    let mut jobs = selected_jobs(ui);
    jobs.retain(|job| movable(job));
    let Some(first) = jobs.first() else {
        return;
    };
    let current = first
        .path
        .parent()
        .map(|folder| folder.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ids = jobs.iter().map(|job| job.id.clone()).collect();
    let app = ui.app.clone();
    if let Some(folder) = browse_folder(ui.hwnd, &current) {
        // A copy to another drive takes long. The app posts a message when a download stays.
        let spawned = std::thread::Builder::new()
            .name("change-folder".into())
            .spawn(move || {
                let _ = app.dispatch(Action::ChangeFolder { ids, folder });
            });
        if let Err(error) = spawned {
            let failed = crate::i18n::ui(
                "Çalışma dosyaları yeni klasöre taşınamadı",
                "The work files could not be moved to the new folder",
            );
            ui.app.message(format!("{failed}: {error}"), true);
        }
    }
}

/// The common open/save file dialog for plain-text URL lists.
unsafe fn text_file_dialog(owner: HWND, save: bool, default_name: &str) -> Option<PathBuf> {
    let filter = crate::i18n::ui(
        "Metin dosyaları (*.txt)|*.txt|Tüm dosyalar (*.*)|*.*|",
        "Text files (*.txt)|*.txt|All files (*.*)|*.*|",
    );
    file_dialog(owner, save, default_name, filter, "txt")
}

/// The open dialog for a program.
unsafe fn program_file_dialog(owner: HWND) -> Option<PathBuf> {
    let filter = crate::i18n::ui("Programlar (*.exe)|*.exe|", "Programs (*.exe)|*.exe|");
    file_dialog(owner, false, "", filter, "exe")
}

/// The common open/save file dialog. `filter` has a `|` after each of its parts.
unsafe fn file_dialog(
    owner: HWND,
    save: bool,
    default_name: &str,
    filter: &str,
    extension: &str,
) -> Option<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, GetSaveFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut buffer = vec![0u16; 32768];
    for (index, unit) in default_name.encode_utf16().take(260).enumerate() {
        buffer[index] = unit;
    }
    let filter: Vec<u16> = filter
        .encode_utf16()
        .map(|unit| if unit == u16::from(b'|') { 0 } else { unit })
        .chain(Some(0))
        .collect();
    let extension = wide(extension);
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
    let title = crate::i18n::ui("Listeyi içe aktar", "Import list");
    offer_links(ui.hwnd, title, move || {
        let text = read_list_file(&path).map_err(|error| (format!("{error:#}"), MB_ICONERROR))?;
        let lines = text
            .lines()
            .map(str::trim)
            .filter(|line| {
                let lower = line.to_ascii_lowercase();
                lower.starts_with("http://")
                    || lower.starts_with("https://")
                    || lower.starts_with("ftp://")
            })
            .collect::<Vec<_>>();
        if lines.is_empty() {
            let none = crate::i18n::ui(
                "Dosyada HTTP, HTTPS veya FTP adresi bulunamadı.",
                "The file contains no HTTP, HTTPS or FTP address.",
            );
            return Err((none.to_owned(), MB_ICONINFORMATION));
        }
        Ok(lines.join("\r\n"))
    });
}

/// Links for New download, one per line, or what to say instead and the icon beside it.
type OfferedLinks = std::result::Result<String, (String, MESSAGEBOX_STYLE)>;

struct ListRead {
    /// The title of the message, if one is shown.
    title: &'static str,
    links: OfferedLinks,
}

/// Opens New download with the links `read` finds. It runs on a worker: a sleeping disk or a slow
/// share holds up the reading of a file for a long time.
unsafe fn offer_links(
    hwnd: HWND,
    title: &'static str,
    read: impl FnOnce() -> OfferedLinks + Send + 'static,
) {
    let window = hwnd as isize;
    let spawned = std::thread::Builder::new()
        .name("read-list".into())
        .spawn(move || {
            let links = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read))
                .unwrap_or_else(|panic| {
                    crate::logging::record(crate::logging::Event::panic(
                        "gui.list_panic",
                        panic.as_ref(),
                    ));
                    let failed = crate::i18n::ui(
                        "Dosya beklenmeyen bir hata nedeniyle okunamadı.",
                        "The file could not be read because of an unexpected error.",
                    );
                    Err((failed.to_owned(), MB_ICONERROR))
                });
            unsafe { post_list(window as HWND, ListRead { title, links }) };
        });
    if let Err(error) = spawned {
        message(hwnd, &error.to_string(), title, MB_OK | MB_ICONERROR);
    }
}

unsafe fn post_list(hwnd: HWND, list: ListRead) {
    let list = Box::into_raw(Box::new(list));
    if PostMessageW(hwnd, WM_LIST_READ, 0, list as LPARAM) == 0 {
        drop(Box::from_raw(list));
    }
}

/// Writes the addresses of the selected downloads (all of them when nothing is
/// selected) to a UTF-8 text file, one per line.
unsafe fn export_url_list(ui: &MainUi) {
    let mut jobs = selected_jobs(ui);
    if jobs.is_empty() {
        jobs = ui.snapshot.jobs.iter().collect();
    }
    // Own copies: the list can change while the dialog is open.
    let urls: Vec<String> = jobs.iter().map(|job| job.request.url.clone()).collect();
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
    show_message(ui, &addresses_exported_text(urls.len(), &path));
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

    /// Forgets what the button shows: a new one starts without progress.
    fn new_button(&mut self) {
        self.state = u32::MAX;
        self.permille = u64::MAX;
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

/// A whole percentage as the language writes it.
fn percent_text(percent: u32) -> String {
    crate::i18n::ui_format!("%{0}", "{0}%", percent)
}

/// One balloon body: the phase text and, when the work can measure itself, the
/// whole percent.
fn notice_body(message: &str, percent: Option<u32>) -> String {
    match (percent, message.is_empty()) {
        (Some(percent), false) => format!("{message} · {}", percent_text(percent)),
        (Some(percent), true) => percent_text(percent),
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

/// What the user owns in text about `job`: its address, name and path, the site of its page, the
/// folder that holds it and the folder of the profile. The filter of the program names leaves
/// these as they are.
fn job_own_text(job: &Job, profile: &Path) -> OwnText {
    let mut own = OwnText::profile(profile);
    let page = job.request.page_url.as_deref();
    own.strings.extend(page.and_then(crate::media::menu_host));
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
/// tick as the window: the dependency install it starts for the user, which speaks
/// at the bottom right (tray balloon), and an update, which has a window there. Both
/// replace the status line for as long as they last.
unsafe fn refresh_notices(ui: &mut MainUi) {
    let now = Instant::now();
    let progress = ui.snapshot.tool_progress.as_ref();
    let message = progress
        .map(|progress| progress.message.as_str())
        .unwrap_or("");
    let percent = progress.and_then(tool_percent);
    // An automatic refresh of a working set runs silently: it reports no progress.
    if ui.snapshot.installing_tools && progress.is_some() {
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
        if !message_held(ui) {
            set_text(ui.status, &line);
        }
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
            // balloon and the status line name its entry in Araçlar. The line
            // stays until the next state change instead of falling back to the
            // counters, so the way back is not lost.
            ui.message_until.set(None);
            notify(
                ui,
                NOTICE_TITLE,
                crate::i18n::ui(
                    "Video ve ses desteği kurulamadı veya güncellenemedi. Araçlar > Medya desteğini kur veya güncelle ile yeniden deneyin.",
                    "Video and audio support could not be installed or updated. Try again via Tools > Install or update media support.",
                ),
                true,
            );
            set_text(
                ui.status,
                crate::i18n::ui(
                    "Video ve ses desteği kurulamadı veya güncellenemedi · Araçlar > Medya desteğini kur veya güncelle",
                    "Video and audio support could not be installed or updated · Tools > Install or update media support",
                ),
            );
        }
    }

    // An update carries the status line while it lasts, and its window opens with it. An error
    // comes in its own dialog.
    let view = ui.app.updates().view();
    if let Some(UpdateView::Download(update) | UpdateView::Restart(update)) = &view {
        let body = notice_body(&update.message, update.percent());
        if !message_held(ui) {
            set_text(
                ui.status,
                &format!("{}: {body}", update_title(&update.version)),
            );
        }
        if !ui.update_busy {
            ui.update_busy = true;
            show_update(&ui.app);
        }
    } else if ui.update_busy {
        ui.update_busy = false;
        update_status(ui);
    }
    match view {
        // Like the other cards that nobody asked for, it waits while Windows or the user wants no
        // notices.
        Some(UpdateView::Ready(version)) => {
            let quiet = ui.quiet_until.is_some_and(|until| until > now);
            if ui.update_ready || quiet || notices_held() {
                return;
            }
            ui.update_ready = true;
            show_update(&ui.app);
            // The window of the app is not on the screen: the notification stays in the
            // notification centre for a user who is away.
            if IsWindowVisible(ui.hwnd) == 0 || IsIconic(ui.hwnd) != 0 {
                notify(
                    ui,
                    &update_ready_title(&version),
                    update_ready_text(),
                    false,
                );
            }
        }
        _ => ui.update_ready = false,
    }
}

/// The title of an update that is on its way.
fn update_title(version: &str) -> String {
    format!(
        "{} {version}",
        crate::i18n::ui("SSDownload güncellemesi", "SSDownload update")
    )
}

/// The title of an update that waits for a restart, and what the restart does.
fn update_ready_title(version: &str) -> String {
    crate::i18n::ui_format!(
        "SSDownload {version} kurulmaya hazır",
        "SSDownload {version} is ready to install",
        version = version
    )
}
fn update_ready_text() -> &'static str {
    crate::i18n::ui(
        "Güncelleme, SSDownload yeniden başlatılınca kurulur.",
        "The update is installed when SSDownload restarts.",
    )
}

/// The update commands of the menus and the settings: an update that is on its way or waits for
/// a restart shows its window, and otherwise a check starts.
unsafe fn check_for_updates(app: &App) {
    let card = show_update(app);
    if card.is_null() {
        crate::update::check_now(app.clone());
    } else {
        activate_card(card);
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
    let page_links = if ui.exiting {
        None
    } else {
        ui.app.take_page_links()
    };
    if launch.is_some() || page_links.is_some() {
        // A browser handoff opens only its own window. The main window keeps its state;
        // a minimized owner would hide the window it owns, so it goes to the tray
        // instead of coming forward.
        // Without a tray icon a hidden window could not be brought back, so it
        // stays on the taskbar and the other window gets its own taskbar button instead.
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
        // As for the picker: a minimized owner would hide the window it owns.
        if ui.tray_added && IsIconic(ui.hwnd) != 0 && ui.app.browser_ask().is_some() {
            ShowWindow(ui.hwnd, SW_HIDE);
        }
        open_browser_ask(ui.hwnd, &ui.app);
    }
    if let Some((page, origin)) = page_links {
        show_page_links(ui.hwnd, ui.app.clone(), page, origin);
    }
    let seen_messages = ui.seen_messages;
    for item in snapshot.messages.iter().filter(|m| m.id > seen_messages) {
        ui.seen_messages = ui.seen_messages.max(item.id);
        let message = shown_message(item, &ui.app.paths().base_dir, &snapshot.settings);
        show_message(ui, &message);
        if item.error {
            notify(
                ui,
                crate::i18n::ui("SSDownload hatası", "SSDownload error"),
                &message,
                true,
            );
        }
    }
    let seen_events = ui.seen_events;
    for event in &snapshot.completion_events {
        if event.id > seen_events {
            ui.seen_events = ui.seen_events.max(event.id);
            show_message(ui, &event.message);
            notify(ui, NOTICE_TITLE, &event.message, false);
        }
    }
    if snapshot.completion_countdown.is_some() && !ui.exiting {
        show_countdown(ui.hwnd, &ui.app);
    }
    if snapshot.settings.color_mode() != ui.snapshot.settings.color_mode() {
        apply_main_scheme(ui, settings_dark(&snapshot.settings));
        PostMessageW(ui.hwnd, WM_COLOR_MODE_SAVED, 0, 0);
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
    let message_over = ui.message_until.get().is_some() && !message_held(ui);
    if message_over {
        ui.message_until.set(None);
    }
    if snapshot.revision == ui.snapshot.revision && !force_rows {
        ui.snapshot = snapshot;
        if message_over {
            update_status(ui);
        }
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
        } else if snapshot.settings.completion_card && !quiet && !notices_held() {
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

/// How long a message stays in the status line before the counters come back.
const MESSAGE_HOLD: Duration = Duration::from_secs(6);

/// Shows `text` in the status line for as long as a message is held.
unsafe fn show_message(ui: &MainUi, text: &str) {
    set_text(ui.status, text);
    ui.message_until.set(Some(Instant::now() + MESSAGE_HOLD));
}

/// Whether the status line still has to keep the message it shows.
fn message_held(ui: &MainUi) -> bool {
    ui.message_until
        .get()
        .is_some_and(|until| until > Instant::now())
}

/// Status line: queue counters plus the current multi-selection. A pending engine
/// warning replaces it, and a message that is held stays.
unsafe fn update_status(ui: &MainUi) {
    if message_held(ui) {
        return;
    }
    let status = if let Some(warning) = &ui.snapshot.warning {
        without_component_names(
            warning,
            &profile_text(&ui.app.paths().base_dir, &ui.snapshot.settings),
        )
    } else {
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
        let selection = SendMessageW(ui.list, LVM_GETSELECTEDCOUNT, 0, 0);
        format!(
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
        )
    };
    set_text(ui.status, &status);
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

/// The selected jobs, in queue order like `selected_ids`. They go with the next refresh, which a
/// dialog or a message box runs too.
unsafe fn selected_jobs(ui: &MainUi) -> Vec<&Job> {
    selected_in(ui, &ui.snapshot)
}

/// The jobs of `snapshot` that are selected in the list.
unsafe fn selected_in<'a>(ui: &MainUi, snapshot: &'a AppSnapshot) -> Vec<&'a Job> {
    let rows = selected_rows(ui);
    let selected: HashSet<&str> = rows.iter().map(String::as_str).collect();
    snapshot
        .jobs
        .iter()
        .filter(|job| selected.contains(job.id.as_str()))
        .collect()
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
    let mut changed_rows: Vec<i32> = Vec::new();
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
        let mut row_changed = false;
        for (view, &column) in ui.columns.iter().enumerate() {
            let value = &cells[column];
            if old.and_then(|values| values.get(column)) != Some(value) {
                set_list_cell(ui.list, index as i32, view as i32, value);
                row_changed = true;
            }
        }
        if row_changed && !rebuild {
            changed_rows.push(index as i32);
        }
        ui.row_cache.insert(job.id.clone(), cells);
    }
    if rebuild {
        let places: HashMap<&str, usize> = ui
            .visible_ids
            .iter()
            .enumerate()
            .map(|(place, id)| (id.as_str(), place))
            .collect();
        for (order, id) in prior.iter().enumerate() {
            if let Some(&pos) = places.get(id.as_str()) {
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
            .and_then(|id| places.get(id.as_str()).copied())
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
        SendMessageW(ui.list, WM_SETREDRAW, 1, 0);
        if modern() {
            // A changed row count can bring or take away the vertical scroll bar.
            fit_last_column(ui);
        }
        InvalidateRect(ui.list, null(), 0);
    } else if !changed_rows.is_empty() {
        let mut range_start = changed_rows[0];
        let mut range_end = range_start;
        for &row in &changed_rows[1..] {
            if row == range_end + 1 {
                range_end = row;
            } else {
                SendMessageW(
                    ui.list,
                    LVM_REDRAWITEMS,
                    range_start as usize,
                    range_end as isize,
                );
                range_start = row;
                range_end = row;
            }
        }
        SendMessageW(
            ui.list,
            LVM_REDRAWITEMS,
            range_start as usize,
            range_end as isize,
        );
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
/// Whether `job` can hold a live recording that is not finished: what it recorded can be kept now,
/// whether it runs or not.
fn recording_finishable(job: &Job) -> bool {
    job.live
        && job.remove_requested.is_none()
        && !matches!(
            job.state,
            JobState::Processing | JobState::Completed | JobState::Cancelled
        )
}
/// Whether Start now changes anything for `job`: a running one has started, and the others have
/// nothing to start or wait for a new address or a browser.
fn startable(job: &Job) -> bool {
    job.remove_requested.is_none()
        && !job.browser_transfer_authorized
        && matches!(
            job.state,
            JobState::Queued | JobState::Scheduled | JobState::Paused | JobState::Failed
        )
}
fn renamable(job: &Job) -> bool {
    job.state == JobState::Completed && job.remove_requested.is_none()
}
/// Whether the folder of `job` can change: it neither runs nor is complete, and no browser keeps
/// parts of it.
fn movable(job: &Job) -> bool {
    job.remove_requested.is_none()
        && !job.browser_transfer_authorized
        && !job.state.is_active()
        && job.state != JobState::Completed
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
    let hint = crate::media::session_advice(
        error,
        job.request.page_url.as_deref(),
        &job.request.session_cookies,
    )
    .unwrap_or_else(|| short_error(job, error).to_string());
    match crate::error_codes::from_text(error) {
        Some(code) => format!("{} - {hint}", crate::error_codes::labelled_message(code)),
        None => hint,
    }
}

/// The whole text of a job's failure, with what the user can do about a refusal before the
/// technical part.
fn failure_text(job: &Job, error: &str) -> String {
    crate::media::with_session_advice(
        error,
        job.request.page_url.as_deref(),
        &job.request.session_cookies,
    )
    .unwrap_or_else(|| error.to_owned())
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
    let jobs = selected_jobs(ui);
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
            jobs.iter().any(|job| recording_finishable(job)),
        ),
        (ID_CHANGE_FOLDER, jobs.iter().any(|job| movable(job))),
    ] {
        // Job log, source refresh and change folder only exist in the menu.
        let control = GetDlgItem(ui.hwnd, id);
        if !control.is_null() {
            // A disabled button would keep the keyboard and answer to no key.
            if !enabled && GetFocus() == control {
                SetFocus(ui.list);
            }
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
            0,
            &jobs,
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
                Some(error) => without_component_names(
                    &failure_text(job, error),
                    &job_own_text(job, &ui.app.paths().base_dir),
                )
                .replace("\r\n", "\n")
                .replace('\n', "\r\n"),
                None => crate::i18n::ui(
                    "Bu indirme için bir hata kaydedilmedi.",
                    "No error was recorded for this download.",
                )
                .to_string(),
            },
            _ => String::new(),
        };
        set_details(ui, tab, &jobs, &page);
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
            tab,
            &jobs,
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
    set_details(ui, tab, &jobs, &body);
    update_status(ui);
}

/// Writes the text of a page of the tabs about `jobs`. Another page or other downloads start at
/// the top, the job log at its newest lines. A new text about the same keeps the lines in view and
/// the selection; the job log follows new lines only while its last line is in view. Modern shows
/// the page's scroll bar only while the text overflows; Classic keeps it.
unsafe fn set_details(ui: &MainUi, tab: usize, jobs: &[&Job], value: &str) {
    let same = {
        let page = ui.details_page.borrow();
        page.0 == tab && page.1.iter().eq(jobs.iter().map(|job| &job.id))
    };
    if same && text(ui.details) == value {
        return;
    }
    if !same {
        let ids = jobs.iter().map(|job| job.id.clone()).collect();
        ui.details_page.replace((tab, ids));
    }
    let send = |message, wparam: usize, lparam| SendMessageW(ui.details, message, wparam, lparam);
    let first = send(EM_GETFIRSTVISIBLELINE, 0, 0);
    let newest = tab == JOB_LOG_PAGE && (!same || first >= last_details_top(ui.details));
    let (mut start, mut end) = (0u32, 0u32);
    send(
        EM_GETSEL,
        &mut start as *mut _ as usize,
        &mut end as *mut _ as isize,
    );
    // The lines above the selection can get longer or shorter.
    let selection = [start, end].map(|offset| {
        let line = send(EM_LINEFROMCHAR, offset as usize, 0) as usize;
        (line, offset as isize - send(EM_LINEINDEX, line, 0))
    });

    // Nothing is drawn before the text stands at its place.
    send(WM_SETREDRAW, 0, 0);
    SetWindowTextW(ui.details, wide(value).as_ptr());
    if modern() {
        sync_details_scrollbar(ui);
    }
    if same {
        // A line that is gone answers -1 in 32 bits. As the start of a selection that means none,
        // as its end the end of the text.
        let [start, end] =
            selection.map(|(line, column)| match send(EM_LINEINDEX, line, 0) as i32 {
                -1 => -1,
                start => start as isize + column.min(send(EM_LINELENGTH, start as usize, 0)),
            });
        send(EM_SETSEL, start as usize, end);
    }
    let last = last_details_top(ui.details);
    let top = match (newest, same) {
        (true, _) => last,
        (_, true) => first.min(last),
        _ => 0,
    };
    send(EM_LINESCROLL, 0, top - send(EM_GETFIRSTVISIBLELINE, 0, 0));
    send(WM_SETREDRAW, 1, 0);
    RedrawWindow(
        ui.details,
        null(),
        null_mut(),
        RDW_INVALIDATE | RDW_ERASE | RDW_FRAME,
    );
}

/// The first line in view when the details box is scrolled to its end.
unsafe fn last_details_top(edit: HWND) -> isize {
    let mut area: RECT = zeroed();
    SendMessageW(edit, EM_GETRECT, 0, &mut area as *mut _ as isize);
    let font = SendMessageW(edit, WM_GETFONT, 0, 0) as HFONT;
    let in_view = (area.bottom - area.top) / line_height(edit, font).max(1);
    (SendMessageW(edit, EM_GETLINECOUNT, 0, 0) - in_view as isize).max(0)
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
    let (mut pause, mut resume) = (Vec::new(), Vec::new());
    for (id, resumes) in pause_resume_plan(&selected_in(ui, &snapshot)) {
        if resumes {
            resume.push(id);
        } else {
            pause.push(id);
        }
    }
    let mut batch = Vec::new();
    if !pause.is_empty() {
        batch.push(Action::PauseJobs { ids: pause });
    }
    if !resume.is_empty() {
        batch.push(Action::ResumeJobs { ids: resume });
    }
    ui.commands.send(batch);
}
/// What the user is asked before `targets` are removed from the queue, and the title of the
/// question. The work files of an unfinished job go with it whatever the answer is.
fn removal_question(targets: &[&Job]) -> (String, &'static str) {
    let (mut body, title) = if let [job] = targets {
        let name = job.name.as_str();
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
    if targets.iter().any(|job| job.state != JobState::Completed) {
        body.push_str("\n\n");
        body.push_str(crate::i18n::ui(
            "Bitmemiş indirmeler ve kayıtlar her iki durumda da silinir. Bir kaydı saklamak için önce onu bitirin.",
            "Unfinished downloads and recordings are deleted in either case. To keep a recording, finish it first.",
        ));
    }
    (body, title)
}
unsafe fn remove_selected(ui: &MainUi) {
    let snapshot = ui.app.snapshot();
    let mut targets = selected_in(ui, &snapshot);
    targets.retain(|job| job.remove_requested.is_none());
    if targets.is_empty() {
        return;
    }
    let (body, title) = removal_question(&targets);
    let answer = message(
        ui.hwnd,
        &body,
        title,
        MB_YESNOCANCEL | MB_ICONWARNING | MB_DEFBUTTON3,
    );
    if answer != IDYES && answer != IDNO {
        return;
    }
    ui.commands.send(vec![Action::RemoveJobs {
        ids: targets.iter().map(|job| job.id.clone()).collect(),
        delete_file: answer == IDYES,
    }]);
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

/// The user exits the app, which installs an update that waits for a restart. No other way out of
/// the app does.
unsafe fn exit_app(ui: &mut MainUi) {
    if !ui.exiting {
        ui.app.updates().user_exits(IsWindowVisible(ui.hwnd) == 0);
    }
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
    if GetWindow(hwnd, GW_OWNER) == search.owner {
        search.found.push(hwnd);
    }
    1
}

/// Every window owned by `owner`, topmost first, also one that Windows hid when the owner was
/// minimized.
unsafe fn owned_windows(owner: HWND) -> Vec<HWND> {
    let mut search = PopupSearch {
        owner,
        found: Vec::new(),
    };
    EnumWindows(Some(popup_search), &mut search as *mut _ as LPARAM);
    search.found
}

/// Has every dialog, alert and card of the app apply its scheme again, as when Windows changes its
/// colours. An update alert runs on a thread of its own, so the wait for each window is bounded.
unsafe fn recolour_other_windows() {
    unsafe extern "system" fn collect(hwnd: HWND, found: LPARAM) -> BOOL {
        let mut process = 0;
        GetWindowThreadProcessId(hwnd, &mut process);
        if process == GetCurrentProcessId()
            && [CLASS_DIALOG, CLASS_ALERT, CLASS_CARD].contains(&window_class(hwnd).as_str())
        {
            (*(found as *mut Vec<HWND>)).push(hwnd);
        }
        1
    }
    let mut found: Vec<HWND> = Vec::new();
    EnumWindows(Some(collect), &mut found as *mut _ as LPARAM);
    for hwnd in found {
        SendMessageTimeoutW(
            hwnd,
            WM_SETTINGCHANGE,
            0,
            0,
            SMTO_ABORTIFHUNG,
            1000,
            null_mut(),
        );
    }
}

/// Every visible dialog owned by `owner`, topmost first (EnumWindows walks the
/// z-order). The app's dialogs are top-level windows owned by the main window,
/// and the owner chain is the reliable handle on them: GetLastActivePopup answers
/// with the owner itself once the owner is enabled again (a nested dialog
/// re-enables it), which hid a dialog that was still open.
unsafe fn owned_dialogs(owner: HWND) -> Vec<HWND> {
    let mut found = owned_windows(owner);
    found.retain(|&hwnd| IsWindowVisible(hwnd) != 0);
    found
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
    } else {
        message(
            ui.hwnd,
            &refresh_pages_text(opened),
            refresh_title,
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

/// What the user is told once the pages of `opened` downloads are open in the browser.
fn refresh_pages_text(opened: usize) -> String {
    if opened == 1 {
        crate::i18n::ui(
            "İlgili sayfa açıldı. Tarayıcıdaki SSDownload düğmesi bu bekleyen işe güvenli biçimde bağlanacaktır.",
            "The related page was opened. The SSDownload button in the browser will safely link it to this pending job.",
        )
        .to_owned()
    } else {
        crate::i18n::ui_format!(
            "{count} kaynak yenileme sayfası açıldı. Tarayıcıdaki SSDownload düğmesi bekleyen işlere güvenli biçimde bağlanacaktır.",
            "{count} source refresh pages were opened. The SSDownload button in the browser will safely link them to the pending jobs.",
            count = opened
        )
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
/// FolderOpen, LightningBolt, Stop, Refresh, Copy, Download, Rename,
/// MoveToFolder, Up, Down, Document, Error, Delete. Pause and resume take
/// Pause or Play.
const JOB_MENU_GLYPHS: [(i32, u16); 14] = [
    (ID_OPEN_FILE, 0xe8e5),
    (ID_OPEN_FOLDER, 0xe838),
    (ID_START_NOW, 0xe945),
    (ID_FINISH_RECORDING, 0xe71a),
    (ID_SOURCE_REFRESH, 0xe895),
    (ID_REDOWNLOAD, 0xe896),
    (ID_COPY_URL, 0xe8c8),
    (ID_RENAME, 0xe8ac),
    (ID_CHANGE_FOLDER, 0xe8de),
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
    let jobs = selected_in(ui, &snapshot);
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

/// Adds the queues `jobs` can move to, the one they are all in with a check.
unsafe fn append_queue_menu(ui: &MainUi, menu: HMENU, jobs: &[&Job]) {
    if ui.ui_mode.is_simple() || ui.snapshot.settings.queues.len() < 2 {
        return;
    }
    let queues = CreatePopupMenu();
    for (index, queue) in ui.snapshot.settings.queues.iter().enumerate().take(64) {
        let current = jobs
            .iter()
            .all(|job| job.request.queue_id.as_deref() == Some(queue.id.as_str()));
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
        if recording_finishable(job) {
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
            &format!(
                "{}\tCtrl+C",
                crate::i18n::ui("Adresi kopyala", "Copy address")
            ),
        );
        append(
            menu,
            ID_REDOWNLOAD,
            crate::i18n::ui(
                "Aynı klasöre yeniden indir",
                "Download again to the same folder",
            ),
        );
        if renamable(job) {
            append(
                menu,
                ID_RENAME,
                &format!(
                    "{}\tF2",
                    crate::i18n::ui("Yeniden adlandır...", "Rename...")
                ),
            );
        }
        if movable(job) {
            append(
                menu,
                ID_CHANGE_FOLDER,
                crate::i18n::ui("Klasörü değiştir...", "Change folder..."),
            );
        }
        if !job.state.is_terminal() && job.remove_requested.is_none() {
            AppendMenuW(
                menu,
                MF_STRING | if job.open_when_done { MF_CHECKED } else { 0 },
                ID_OPEN_WHEN_DONE as usize,
                wide(crate::i18n::ui("Tamamlanınca aç", "Open when done")).as_ptr(),
            );
            if startable(job) {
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
        append_queue_menu(ui, menu, jobs);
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
        error = job.error.as_deref().map(|error| failure_text(job, error));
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
                "{} ({count})\tCtrl+C",
                crate::i18n::ui("Adresleri kopyala", "Copy addresses")
            ),
        );
        let moving = jobs.iter().filter(|job| movable(job)).count();
        if moving > 0 {
            append(
                menu,
                ID_CHANGE_FOLDER,
                &format!(
                    "{} ({moving})",
                    crate::i18n::ui("Klasörü değiştir...", "Change folder...")
                ),
            );
        }
        let starting = jobs.iter().filter(|job| startable(job)).count();
        if starting > 0 {
            append(
                menu,
                ID_START_NOW,
                &format!(
                    "{} ({starting})",
                    crate::i18n::ui("Hemen başlat", "Start now")
                ),
            );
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
        append_queue_menu(ui, menu, jobs);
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
        // A failed job has Retry.
        if startable(job) && !job.state.is_terminal() {
            append(
                menu,
                ID_START_NOW,
                crate::i18n::ui("Hemen başlat", "Start now"),
            );
        }
        if recording_finishable(job) {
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
            &format!(
                "{}\tCtrl+C",
                crate::i18n::ui("Adresi kopyala", "Copy address")
            ),
        );
        append(
            menu,
            ID_REDOWNLOAD,
            crate::i18n::ui(
                "Aynı klasöre yeniden indir",
                "Download again to the same folder",
            ),
        );
        if renamable(job) {
            append(
                menu,
                ID_RENAME,
                &format!(
                    "{}\tF2",
                    crate::i18n::ui("Yeniden adlandır...", "Rename...")
                ),
            );
        }
        if movable(job) {
            append(
                menu,
                ID_CHANGE_FOLDER,
                crate::i18n::ui("Klasörü değiştir...", "Change folder..."),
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
        append_queue_menu(ui, menu, jobs);
        separate(menu);
        if !ui.ui_mode.is_simple() {
            append(
                menu,
                ID_JOB_LOG,
                crate::i18n::ui("İş günlüğünü göster...", "Show job log..."),
            );
        }
        error = job.error.as_deref().map(|error| failure_text(job, error));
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
        let starting = jobs.iter().filter(|job| startable(job)).count();
        if starting > 0 {
            append(
                menu,
                ID_START_NOW,
                &format!(
                    "{} ({starting})",
                    crate::i18n::ui("Hemen başlat", "Start now")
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
        separate(menu);
        append(
            menu,
            ID_COPY_URL,
            &format!(
                "{} ({count})\tCtrl+C",
                crate::i18n::ui("Adresleri kopyala", "Copy addresses")
            ),
        );
        let moving = jobs.iter().filter(|job| movable(job)).count();
        if moving > 0 {
            append(
                menu,
                ID_CHANGE_FOLDER,
                &format!(
                    "{} ({moving})",
                    crate::i18n::ui("Klasörü değiştir...", "Change folder...")
                ),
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
        append_queue_menu(ui, menu, jobs);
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
/// `update` is the version to announce and whether it waits for a restart, `shutdown` whether the
/// computer shuts down once every download is done, `quiet` whether
/// notifications are muted for the hour.
unsafe fn tray_menu(
    settings: &Settings,
    update: Option<(String, bool)>,
    shutdown: bool,
    quiet: bool,
) -> HMENU {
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
    match update {
        Some((version, true)) => append(
            menu,
            ID_INSTALL_UPDATE,
            &crate::i18n::ui_format!(
                "Yeniden başlatıp kur ({version})...",
                "Restart to update ({version})...",
                version = version
            ),
        ),
        Some((version, false)) => append(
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

/// The default queue when shutting down is its own action, which it repeats whenever it is done.
/// The tray counts that as on and can end it, because Basic has no other place for it.
fn queue_that_shuts_down(settings: &Settings) -> Option<&QueuePolicy> {
    settings.queues.iter().find(|queue| {
        queue.id == crate::model::DEFAULT_QUEUE_ID
            && matches!(queue.completion, CompletionAction::ShutdownComputer { .. })
    })
}

/// Answers the tray icon. `anchor` is the pointer for a click, and the icon for a key.
unsafe fn handle_tray(ui: &mut MainUi, event: u32, anchor: POINT) {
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
            let snapshot = ui.app.snapshot();
            let shutdown =
                snapshot.shutdown_when_done || queue_that_shuts_down(&snapshot.settings).is_some();
            let menu = tray_menu(
                &ui.snapshot.settings,
                crate::update::announced(&ui.app),
                shutdown,
                quiet,
            );
            // The menu opens on the monitor of the taskbar, which is not the window's.
            let glyphs = tray_menu_glyphs(menu, ui.hwnd, dpi_at(anchor));
            SetForegroundWindow(ui.hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                anchor.x,
                anchor.y,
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

/// Opens the clipboard, which another program can have open for a moment.
unsafe fn open_clipboard() -> bool {
    works_shortly(|| OpenClipboard(null_mut()) != 0)
}
/// Whether one of five attempts, 20 ms apart, works.
fn works_shortly(mut attempt: impl FnMut() -> bool) -> bool {
    for _ in 0..4 {
        if attempt() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    attempt()
}
unsafe fn clipboard_text() -> String {
    if IsClipboardFormatAvailable(CF_UNICODETEXT_) == 0 || !open_clipboard() {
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
    if IsWindowEnabled(ui.hwnd) == 0 {
        // A modal dialog opened between the drop and this message.
        return;
    }
    let title = crate::i18n::ui("Sürükle ve bırak", "Drag and drop");
    offer_links(ui.hwnd, title, move || {
        let mut collected = Vec::new();
        for path in paths {
            if path.extension().and_then(|v| v.to_str()).is_some_and(|e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "url" | "txt" | "m3u" | "m3u8"
                )
            }) {
                let text = read_list_file(&path).map_err(|error| {
                    let text = format!("{}\n{error:#}", path.display());
                    (text, MB_ICONERROR)
                })?;
                collected.extend(extract_urls(&text));
            } else if let Some(s) = path.to_str() {
                collected.extend(extract_urls(s));
            }
        }
        if collected.is_empty() {
            let none = crate::i18n::ui(
                "Bırakılan öğelerde HTTP/HTTPS bağlantısı bulunamadı.",
                "No HTTP/HTTPS link was found in the dropped items.",
            );
            return Err((none.to_owned(), MB_ICONINFORMATION));
        }
        Ok(collected.join("\r\n"))
    });
}
/// Chrome colours of the dark scheme. Every dark surface, frame and separator
/// in the application comes from this list so the scheme stays one palette.
const DARK_BACKGROUND: u32 = 0x202020;
const DARK_SURFACE: u32 = 0x333333;
const DARK_BORDER: u32 = 0x4d4d4d;
/// The edge of a field or a list, which has to stand out from the background around it; the
/// lines inside a surface take the quieter `DARK_BORDER`.
const DARK_FIELD_BORDER: u32 = 0x757575;
const DARK_TEXT: u32 = 0xeeeeee;
const DARK_MUTED: u32 = 0xa0a0a0;
const DARK_SELECTION: u32 = 0x6f4f2f; // COLORREF: renders RGB(47,79,111)
/// The same fill, dimmed, for the rest of a multi selection (COLORREF is BGR:
/// this renders RGB(31,42,51)).
const DARK_SELECTION_DIM: u32 = 0x332a1f;
const DARK_ACCENT: u32 = 0xd0904a; // COLORREF: renders RGB(74,144,208)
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
const S_ASK: i32 = 2180;
const S_FILE_PROGRAM: i32 = 2181;
const S_FILE_PROGRAM_BROWSE: i32 = 2182;
const S_FILE_ARGUMENTS: i32 = 2183;
const S_TAKEOVER_TYPES: i32 = 2144;
const S_TAKEOVER_DEFAULT: i32 = 2145;
const S_TAKEOVER_SITES: i32 = 2146;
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
    /// The browser hand-over this window asks about: its address and its type are fixed.
    asked: Option<Box<AddRequest>>,
    /// The folder the window opened with. Left as it is, it is no choice of the user.
    offered_dir: String,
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
    ask: HWND,
    takeover_types: HWND,
    takeover_types_label: HWND,
    takeover_sites: HWND,
    takeover_sites_label: HWND,
    completion_card: HWND,
    metered: HWND,
    battery_saver: HWND,
    hotkey: HWND,
    double_click: HWND,
    history: HWND,
    file_program_label: HWND,
    file_program: HWND,
    file_arguments_label: HWND,
    file_arguments: HWND,
}
struct ToolsFields {
    status: HWND,
    progress: HWND,
    install: HWND,
    update: HWND,
    last_render: String,
    /// Whether the error line says that a tool operation runs.
    installing: bool,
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
    /// The downloads selected in the main list, which "Move selected job" moves.
    job_ids: Vec<String>,
}
struct RuleFields {
    list: HWND,
    ids: Vec<String>,
    host: HWND,
    extensions: HWND,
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
    /// Whether the output list shows MKV in place of the MP4 it was set to, because MP4 cannot
    /// hold the selected streams.
    mkv_for_mp4: bool,
    format: HWND,
    audio: HWND,
    audio_tracks: HWND,
    subtitles: HWND,
    external_url: HWND,
    external_language: HWND,
    external_label: HWND,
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
    /// Whether the embedded subtitle the picker selects by itself gave way to an external one the
    /// user added.
    subtitle_gave_way: bool,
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
    /// Whether an item was still on its way at the last refresh, so that the notice that all are
    /// done is given once and not for a window opened on finished downloads.
    waiting: bool,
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
            waiting: false,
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
    /// What `job_timeline_stamp` gave for the lines shown.
    stamp: Option<Vec<Option<(u64, std::time::SystemTime)>>>,
}
enum DialogKind {
    Wizard(WizardFields),
    /// What the wizard becomes after Start while media tools are missing.
    WizardTools(WizardToolsFields),
    Add(AddFields),
    Settings(Box<SettingsFields>),
    Tools(ToolsFields),
    Queues(QueueFields),
    Rules(RuleFields),
    Crawler(CrawlerFields),
    PageLinks(Box<PageLinksFields>),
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
    /// The control that had the keyboard when the dialog was last the active window.
    kept_focus: std::cell::Cell<HWND>,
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
    /// The downloads the dialog is adding now; it takes no other command until they are done.
    adding: Option<Adding>,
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
        kept_focus: std::cell::Cell::new(null_mut()),
        layout_pass: std::cell::Cell::new(0),
        tab: std::cell::Cell::new(0),
        superseded: std::cell::Cell::new(false),
        modeless,
        owned: false,
        callbacks: 0,
        destroyed: false,
        launch: launch_seq,
        raise_seq,
        adding: None,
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

/// Shows a new window with its picture complete. The screen would otherwise get the bare surface
/// first and then the controls one by one, as each of them paints.
unsafe fn show_painted(hwnd: HWND) {
    let cloak = |on: BOOL| {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CLOAK as u32,
            (&on as *const BOOL).cast(),
            size_of::<BOOL>() as u32,
        )
    };
    cloak(1);
    ShowWindow(hwnd, SW_SHOW);
    RedrawWindow(hwnd, null(), null_mut(), RDW_UPDATENOW | RDW_ALLCHILDREN);
    cloak(0);
}

/// Opens a window that stays modeless: the owner is never disabled, the window
/// drives itself from its own timer, and it lives exactly until it is
/// destroyed. Used by the media picker, whose window has to outlive a long
/// download without holding the application.
unsafe fn show_modeless(owner: HWND, app: App, request: DialogRequest<'_>) -> HWND {
    match create_dialog(owner, app, request) {
        Some((_raw, hwnd)) => {
            show_painted(hwnd);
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
    // Another dialog can have the owner disabled already, and then keeps it.
    let owner_enabled = EnableWindow(owner, 0) == 0;
    show_painted(hwnd);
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
    if owner_enabled {
        EnableWindow(owner, 1);
        if IsWindow(owner) != 0 && !another_window_in_front(owner) {
            SetForegroundWindow(owner);
        }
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

pub fn main_window_hidden() -> bool {
    unsafe {
        let window = own_main_window();
        !window.is_null() && IsWindowVisible(window) == 0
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
    let monitor = MonitorFromWindow(
        if anchor.is_null() { hwnd } else { anchor },
        MONITOR_DEFAULTTONEAREST,
    );
    // The rectangle of a minimized window lies outside every monitor.
    let mut or: RECT = zeroed();
    let anchored =
        !anchor.is_null() && IsIconic(anchor) == 0 && GetWindowRect(anchor, &mut or) != 0;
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
        add_fields(initial, analyze_first, None),
    );
}
fn add_fields(initial: String, analyze_first: bool, asked: Option<Box<AddRequest>>) -> DialogKind {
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
        asked,
        offered_dir: String::new(),
    })
}

/// Opens New download for the oldest browser hand-over that waits for the user, one window after
/// the other.
unsafe fn open_browser_ask(owner: HWND, app: &App) {
    let Some((request, origin)) = app.browser_ask() else {
        return;
    };
    let asking = owned_windows(owner).into_iter().find(|&hwnd| {
        let state = dialog_state(hwnd);
        !state.is_null() && matches!(&(*state).kind, DialogKind::Add(f) if f.asked.is_some())
    });
    if let Some(asking) = asking {
        // Minimizing the owner hides the window with it. It comes back on its own and with a
        // taskbar button, as one that opens then.
        if IsWindowVisible(asking) == 0 {
            let style = GetWindowLongPtrW(asking, GWL_EXSTYLE);
            SetWindowLongPtrW(asking, GWL_EXSTYLE, style | WS_EX_APPWINDOW as isize);
            ShowWindow(asking, SW_SHOWNA);
        }
        return;
    }
    let request_id = request.request_id.clone();
    let window = show_modeless(
        owner,
        app.clone(),
        DialogRequest {
            title: crate::i18n::ui("Yeni indirme", "New download"),
            width: 620,
            height: add_window_height(false),
            kind: add_fields(request.url.clone(), false, Some(Box::new(request))),
            origin,
            launch: None,
            modeless: true,
        },
    );
    if window.is_null() {
        app.end_browser_ask(request_id.as_deref());
    }
}
/// Logical content height of the settings dialog for one surface depth: the
/// rows that depth shows plus the shared button and error rows above the
/// bottom edge. In Classic a simple dialog is the shorter one, because the
/// rows it hides are not replaced by anything; Modern's simple page gives two
/// toggles a row each and is as tall as the advanced one.
fn settings_logical_height(modern: bool, simple: bool) -> i32 {
    match (modern, simple) {
        (true, _) => 632,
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
        ask: null_mut(),
        takeover_types: null_mut(),
        takeover_types_label: null_mut(),
        takeover_sites: null_mut(),
        takeover_sites_label: null_mut(),
        completion_card: null_mut(),
        metered: null_mut(),
        battery_saver: null_mut(),
        hotkey: null_mut(),
        double_click: null_mut(),
        history: null_mut(),
        file_program_label: null_mut(),
        file_program: null_mut(),
        file_arguments_label: null_mut(),
        file_arguments: null_mut(),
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
    let open = owned_windows(owner).into_iter().find(|&hwnd| {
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
unsafe fn show_queue_manager(owner: HWND, app: App, job_ids: Vec<String>) {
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
            job_ids,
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
            stamp: None,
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
            extensions: null_mut(),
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
            installing: false,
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
                mkv_for_mp4: false,
                format: null_mut(),
                audio: null_mut(),
                audio_tracks: null_mut(),
                subtitles: null_mut(),
                external_url: null_mut(),
                external_language: null_mut(),
                external_label: null_mut(),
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
                subtitle_gave_way: false,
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
        WM_ACTIVATE => {
            if loword(wparam) as u32 == WA_INACTIVE {
                keep_focus(hwnd, &dlg.kept_focus);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETFOCUS => {
            pass_focus(hwnd, &dlg.kept_focus, opening_control(dlg));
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
        WM_ERASEBKGND => {
            let mut rect: RECT = zeroed();
            GetClientRect(hwnd, &mut rect);
            FillRect(wparam as HDC, &rect, GetSysColorBrush(COLOR_WINDOW));
            1
        }
        WM_SIZE => {
            layout_dialog(dlg);
            // Modern's surfaces and the dark scroll thumb stand at places that depend on the size.
            if modern() || dialog_is_dark(dlg) {
                InvalidateRect(hwnd, null(), 1);
            }
            // At once: Windows erases the surface as soon as this returns, and a control that moved
            // would be missing until its turn to paint comes.
            RedrawWindow(hwnd, null(), null_mut(), RDW_UPDATENOW | RDW_ALLCHILDREN);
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
            if header.code == LVN_ITEMCHANGED {
                if let DialogKind::PageLinks(f) = &dlg.kind {
                    link_row_changed(f, &*(lparam as *const NMLISTVIEW));
                }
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
        WM_PRINTCLIENT => {
            paint_scroll_thumb(dlg, wparam as HDC);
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
            read_windows_colours();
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
                if lparam as HWND == dlg.error && !high_contrast() {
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
        WM_ADDED => {
            downloads_added(dlg);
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
            let adding = dlg.adding.take().and_then(Adding::stop);
            if let DialogKind::Add(AddFields {
                asked: Some(asked), ..
            }) = &dlg.kind
            {
                let request_id = asked.request_id.as_deref();
                match adding {
                    Some(adding) => dlg.app.end_browser_ask_after(request_id, adding),
                    None => dlg.app.end_browser_ask(request_id),
                }
            }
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
    paint_again(dlg.hwnd);
}

/// Brings out a `field` that is not on the open page of Settings or that lies in the folded options
/// of New download or of the media picker. The layout alone knows the page of a field, so the pages
/// are laid out in turn until it is placed.
unsafe fn uncover_field(dlg: &DialogUi, field: HWND) {
    let placed = || GetWindowLongPtrW(field, GWL_STYLE) as u32 & WS_VISIBLE != 0;
    if placed() {
        return;
    }
    match &dlg.kind {
        DialogKind::Settings(_) => {}
        // A picker that still prepares shows none of its fields.
        DialogKind::Media(f) if !f.held.is_empty() => return,
        DialogKind::Add(_) | DialogKind::Media(_) => {
            // As a press on the button does it.
            SendMessageW(dlg.hwnd, WM_COMMAND, D_ADVANCED as usize, 0);
            return;
        }
        _ => return,
    }
    let shown = IsWindowVisible(dlg.hwnd) != 0;
    if shown {
        SendMessageW(dlg.hwnd, WM_SETREDRAW, 0, 0);
    }
    let tabs = GetDlgItem(dlg.hwnd, S_TABS);
    for page in 0..SendMessageW(tabs, TCM_GETITEMCOUNT, 0, 0) as usize {
        dlg.tab.set(page);
        layout_dialog(dlg);
        if placed() {
            break;
        }
    }
    SendMessageW(tabs, TCM_SETCURSEL, dlg.tab.get(), 0);
    if shown {
        paint_again(dlg.hwnd);
    }
}

/// Ends a `WM_SETREDRAW` pause of a shown window with its new picture, painted at once.
unsafe fn paint_again(hwnd: HWND) {
    SendMessageW(hwnd, WM_SETREDRAW, 1, 0);
    RedrawWindow(
        hwnd,
        null(),
        null_mut(),
        RDW_ERASE | RDW_FRAME | RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
    );
}

/// Where the shown controls of a window stand, and what else a layout changes in its picture.
struct Placement {
    client: (i32, i32),
    /// The position, the page and the end of its scroll bar.
    bar: (i32, u32, i32),
    /// Each control with its place and the part of it that its window region leaves.
    controls: Vec<(HWND, [i32; 4], [i32; 4])>,
}

unsafe fn placement(window: HWND) -> Placement {
    let sides = |rect: RECT| [rect.left, rect.top, rect.right, rect.bottom];
    let mut client: RECT = zeroed();
    GetClientRect(window, &mut client);
    let mut bar: SCROLLINFO = zeroed();
    bar.cbSize = size_of::<SCROLLINFO>() as u32;
    bar.fMask = SIF_ALL;
    GetScrollInfo(window, SB_VERT, &mut bar);
    let mut controls = Vec::new();
    let mut child = GetWindow(window, GW_CHILD);
    while !child.is_null() {
        if GetWindowLongPtrW(child, GWL_STYLE) as u32 & WS_VISIBLE != 0 {
            let mut region: RECT = zeroed();
            GetWindowRgnBox(child, &mut region);
            controls.push((child, sides(child_rect(window, child)), sides(region)));
        }
        child = GetWindow(child, GW_HWNDNEXT);
    }
    Placement {
        client: (client.right, client.bottom),
        bar: (bar.nPos, bar.nPage, bar.nMax),
        controls,
    }
}

unsafe extern "system" fn note_unpainted(hwnd: HWND, found: LPARAM) -> BOOL {
    if GetUpdateRect(hwnd, null_mut(), 0) != 0 {
        (*(found as *mut Vec<HWND>)).push(hwnd);
    }
    1
}

/// Runs `place`, which moves, shows and hides controls of `window`, and has what that changed
/// painted again, once. A control that moves on the screen takes the pixels of its old place along
/// and counts as painted, but while the controls move one after another an earlier one can stand
/// there already. So the window keeps its picture until all of them are in place.
unsafe fn repaint_moved(window: HWND, place: impl FnOnce()) {
    // Ending the pause shows a window, so one that is hidden gets none.
    if IsWindowVisible(window) == 0 {
        place();
        return;
    }
    let before = placement(window);
    // The pause drops what still waits to be painted.
    let mut unpainted: Vec<HWND> = Vec::new();
    let found = &mut unpainted as *mut _ as LPARAM;
    note_unpainted(window, found);
    EnumChildWindows(window, Some(note_unpainted), found);
    SendMessageW(window, WM_SETREDRAW, 0, 0);
    place();
    SendMessageW(window, WM_SETREDRAW, 1, 0);
    let after = placement(window);
    let paint = |hwnd: HWND, controls: u32| {
        let what = RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | controls;
        RedrawWindow(hwnd, null(), null_mut(), what);
    };
    if after.client != before.client {
        paint(window, RDW_ALLCHILDREN);
        return;
    }
    if after.bar != before.bar || after.controls != before.controls {
        paint(window, RDW_NOCHILDREN);
    }
    for hwnd in unpainted {
        paint(hwnd, RDW_NOCHILDREN);
    }
    for control in &after.controls {
        if !before.controls.contains(control) {
            paint(control.0, RDW_ALLCHILDREN);
        }
    }
}

unsafe fn apply_dialog_scheme(dlg: &DialogUi, dark: bool) {
    apply_scheme(dlg.hwnd, dark, || {
        colour_link_list(dlg);
        // The scroll bar shows only in the light scheme and takes room from the page.
        layout_dialog(dlg);
    });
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

/// The label screen readers name a field by: the text just before it. Null for a control that has
/// none, and for a button, which has its own text.
unsafe fn label_of(control: HWND) -> HWND {
    let before = GetWindow(control, GW_HWNDPREV);
    let labels = !before.is_null()
        && window_class(before).eq_ignore_ascii_case("Static")
        && GetDlgCtrlID(before) != D_ERROR
        && !window_class(control).eq_ignore_ascii_case("Button");
    if labels {
        before
    } else {
        null_mut()
    }
}

/// Puts `controls` in the Tab order right after `first`, before everything when it is null, in the
/// order given. A field takes its label along, or it would lose its name.
unsafe fn tab_order(first: HWND, controls: &[HWND]) {
    // Asked before anything moves: a field without a label could come to stand after one.
    let labels: Vec<HWND> = controls.iter().map(|&control| label_of(control)).collect();
    let mut previous = first;
    for window in labels.iter().zip(controls).flat_map(|(&l, &c)| [l, c]) {
        if window.is_null() {
            continue;
        }
        SetWindowPos(
            window,
            previous,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        previous = window;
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
    set_alert_role(dlg.error);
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
    name_unlabelled_fields(dlg);
    if modern() {
        prepare_modern_form(dlg);
        fit_first_label(dlg);
        fit_media_picker(dlg);
    } else if matches!(dlg.kind, DialogKind::Wizard(_)) {
        fit_first_label(dlg);
    }
    apply_dialog_scheme(dlg, settings_dark(&dlg.app.snapshot().settings));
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
    clear_scheme_stamp(dlg.hwnd);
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
        set_text(
            f.countdown,
            &crate::i18n::ui_format!(
                "{quota}Bitiş eylemi {remaining} saniye içinde çalışacak; iptal edebilirsiniz.",
                "{quota}The completion action will run in {remaining} seconds; you can cancel it.",
                quota = quota,
                remaining = countdown.remaining_seconds
            ),
        );
        enable_control(GetDlgItem(hwnd, Q_CANCEL_COMPLETION), true);
    } else {
        set_text(
            f.countdown,
            &crate::i18n::ui_format!(
                "{quota}Etkin bitiş geri sayımı yok.",
                "{quota}No completion countdown is active.",
                quota = quota
            ),
        );
        enable_control(GetDlgItem(hwnd, Q_CANCEL_COMPLETION), false);
    }
}
unsafe fn refresh_rule_list(f: &mut RuleFields, rules: &[FolderRule]) {
    f.ids = rules.iter().map(|r| r.id.clone()).collect();
    SendMessageW(f.list, LB_RESETCONTENT, 0, 0);
    for rule in rules {
        let value = wide(&format!(
            "{} → {}",
            rule_title(rule),
            rule.destination.display()
        ));
        SendMessageW(f.list, LB_ADDSTRING, 0, value.as_ptr() as isize);
    }
}
/// What a folder rule takes: its host, its file types, or else its download types.
fn rule_title(rule: &FolderRule) -> String {
    let title = [rule.host.clone(), rule.extensions.join(", ")]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    if !title.is_empty() {
        return title;
    }
    [
        (DownloadKind::File, crate::i18n::ui("Dosya", "File")),
        (DownloadKind::Video, crate::i18n::ui("Video", "Video")),
        (DownloadKind::Audio, crate::i18n::ui("Ses", "Audio")),
    ]
    .into_iter()
    .filter(|(kind, _)| rule.kinds.contains(kind))
    .map(|(_, label)| label)
    .collect::<Vec<_>>()
    .join(", ")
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
    follow_log(f.list, &mut f.rendered, crate::logging::recent(200));
}
/// Fills the list from the download's own timeline file, which is read again only once it has
/// changed.
unsafe fn refresh_job_log(f: &mut JobLogFields) {
    let stamp = crate::logging::job_timeline_stamp(&f.job);
    if f.stamp.as_ref() == Some(&stamp) {
        return;
    }
    f.stamp = Some(stamp);
    let mut lines = crate::logging::job_timeline(&f.job, 400);
    if lines.is_empty() {
        lines.push(
            crate::i18n::ui(
                "Bu indirme için henüz kayıt yok.",
                "No entries for this download yet.",
            )
            .to_string(),
        );
    }
    follow_log(f.list, &mut f.rendered, lines);
}

/// Shows `lines` in a log's list, whose rows are `rendered`. The list follows new lines only while
/// its last row is in view; a reader further up keeps the rows in view and the selected one, also
/// when the oldest lines drop out.
unsafe fn follow_log(list: HWND, rendered: &mut Vec<String>, lines: Vec<String>) {
    if lines == *rendered {
        return;
    }
    let dropped = lines
        .first()
        .and_then(|first| rendered.iter().position(|line| line == first))
        .unwrap_or(0) as isize;
    let selected = SendMessageW(list, LB_GETCURSEL, 0, 0) - dropped;
    let top = if last_row_in_view(list) {
        lines.len() as isize - 1
    } else {
        SendMessageW(list, LB_GETTOPINDEX, 0, 0) - dropped
    };
    *rendered = lines;
    fill_list(list, rendered.iter().map(String::as_str), selected, top);
}

/// Whether the end of a list box is on screen, as it is in an empty one.
unsafe fn last_row_in_view(list: HWND) -> bool {
    let rows = SendMessageW(list, LB_GETCOUNT, 0, 0);
    if rows <= 0 {
        return true;
    }
    let mut last: RECT = zeroed();
    let mut client: RECT = zeroed();
    SendMessageW(
        list,
        LB_GETITEMRECT,
        rows as usize - 1,
        &mut last as *mut RECT as LPARAM,
    );
    GetClientRect(list, &mut client);
    last.bottom <= client.bottom
}

/// Replaces the rows of a list box in one repaint. `selected` is the row to select, negative for
/// none, and `top` the first row in view.
unsafe fn fill_list<'a>(
    list: HWND,
    rows: impl Iterator<Item = &'a str>,
    selected: isize,
    top: isize,
) {
    SendMessageW(list, WM_SETREDRAW, 0, 0);
    SendMessageW(list, LB_RESETCONTENT, 0, 0);
    for row in rows {
        SendMessageW(list, LB_ADDSTRING, 0, wide(row).as_ptr() as isize);
    }
    if selected >= 0 {
        SendMessageW(list, LB_SETCURSEL, selected as usize, 0);
    }
    // Selecting a row scrolls it into view, so the first row is set last.
    SendMessageW(list, LB_SETTOPINDEX, top.max(0) as usize, 0);
    SendMessageW(list, WM_SETREDRAW, 1, 0);
    InvalidateRect(list, null(), 1);
}

/// Puts text on the clipboard as CF_UNICODETEXT, so a log can be pasted into a report.
unsafe fn set_clipboard_text(value: &str) -> bool {
    if !open_clipboard() {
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
    show_control(control, visible);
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
    refresh_title_font(dlg);
    let tabs = GetDlgItem(dlg.hwnd, S_TABS);
    if modern() && !tabs.is_null() {
        size_selector_tabs(tabs, dlg.dpi);
    }
}

/// Gives the title of a download window, of a picker that prepares and of the wizard's second page
/// its semibold face for the dialog's DPI.
unsafe fn refresh_title_font(dlg: &mut DialogUi) {
    let (title, font) = match &mut dlg.kind {
        DialogKind::Progress(f) => (f.summary, &mut f.title_font),
        DialogKind::Media(f) => (f.prep_title, &mut f.title_font),
        DialogKind::WizardTools(f) => (f.title, &mut f.title_font),
        _ => return,
    };
    let (points, weight, faces) = card_font_spec(true, modern());
    let previous = std::mem::replace(font, make_face_font(dlg.dpi, points, weight, faces));
    apply_font(title, *font);
    if !previous.is_null() {
        DeleteObject(previous as HGDIOBJ);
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
        DialogKind::Settings(f) => own.strings.extend([typed(f.dir), typed(f.file_program)]),
        DialogKind::Rules(f) => own.strings.push(typed(f.dir)),
        DialogKind::Synchronization(f) => own.strings.extend([typed(f.url), typed(f.dir)]),
        DialogKind::Crawler(f) => own.strings.push(typed(f.url)),
        DialogKind::PageLinks(f) => own.strings.push(typed(f.dir)),
        DialogKind::Media(f) => {
            own.strings.extend([f.base.url.clone(), typed(f.name)]);
            let page = f.base.page_url.as_deref();
            own.strings.extend(page.and_then(crate::media::menu_host));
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
    let value = without_component_names(value, &own);
    if text(error) != value {
        set_text(error, &value);
        // The line never has the focus, so a screen reader has to be told of it.
        NotifyWinEvent(EVENT_SYSTEM_ALERT, error, OBJID_CLIENT, CHILDID_SELF as i32);
    }
    if !focus.is_null() {
        if !state.is_null() {
            uncover_field(&*state, focus);
        }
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
    if f.asked.is_none() && add_links_open_picker(&text(f.urls), add_kind(f)) {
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
/// The addresses in one line of New download's links box, with a batch range
/// (`img[001-120].jpg`) expanded into its addresses.
fn line_urls(line: &str) -> std::result::Result<Vec<String>, String> {
    let line = line.trim();
    match crate::validation::expand_batch_pattern(line) {
        Ok(Some(mut expanded)) => {
            expanded.retain(|url| crate::validation::validate_url(url, false).is_ok());
            Ok(expanded)
        }
        Ok(None) if crate::validation::validate_url(line, false).is_ok() => {
            Ok(vec![line.to_string()])
        }
        Ok(None) => Ok(extract_urls(line)),
        Err(error) => Err(error.to_string()),
    }
}
/// The lines of New download's links box that say something but hold no address.
fn lines_without_link(raw: &str) -> Vec<&str> {
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && line_urls(line).is_ok_and(|urls| urls.is_empty()))
        .collect()
}
/// The addresses in New download's links box, each once, in the order they
/// appear.
fn add_urls(raw: &str) -> std::result::Result<Vec<String>, String> {
    let mut urls = Vec::new();
    for line in raw.lines().filter(|line| !line.trim().is_empty()) {
        urls.extend(line_urls(line)?);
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
/// The folder the user put into the field `dir`. `None` while it is the one the window offered and
/// nobody touched it: the folder rules decide then.
unsafe fn chosen_folder(dir: HWND, offered: &str) -> Option<PathBuf> {
    let touched = SendMessageW(dir, EM_GETMODIFY, 0, 0) != 0;
    let folder = text(dir).trim().to_owned();
    (!folder.is_empty() && (touched || folder != offered)).then(|| PathBuf::from(folder))
}
/// Puts the folder the user picked into the field `dir`, where it counts as typed.
unsafe fn put_folder(dir: HWND, folder: &Path) {
    set_text(dir, &folder.to_string_lossy());
    SendMessageW(dir, EM_SETMODIFY, 1, 0);
}
unsafe fn collect_add(
    f: &AddFields,
    single_required: bool,
) -> std::result::Result<Vec<AddRequest>, (String, HWND)> {
    let urls = match &f.asked {
        Some(asked) => vec![asked.url.clone()],
        None => add_urls(&text(f.urls)).map_err(|error| (error, f.urls))?,
    };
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
    let directory = chosen_folder(f.dir, &f.offered_dir);
    let base = f.asked.as_deref().cloned().unwrap_or_default();
    Ok(urls
        .into_iter()
        .map(|url| AddRequest {
            url,
            kind,
            filename: (!filename.is_empty()).then(|| filename.clone()),
            directory: directory.clone(),
            connections: conn,
            checksum: (!checksum.is_empty()).then(|| checksum.clone()),
            start_at,
            ..base.clone()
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
mod tests;
