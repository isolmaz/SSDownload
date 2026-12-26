//! The links of a page the browser handed over: a list with check boxes that a text and a file
//! type narrow down, the folder and the queue of the downloads, and the button that adds them.

use super::*;
use crate::model::PageLinks;
use std::cell::{Cell, RefCell};

pub(super) const K_FILTER: i32 = 2730;
pub(super) const K_TYPE: i32 = 2731;
pub(super) const K_LIST: i32 = 2732;
pub(super) const K_ALL: i32 = 2733;
pub(super) const K_QUEUE: i32 = 2734;
pub(super) const K_ADD: i32 = 2735;
/// The state image a list view draws for a checked row.
const CHECKED: u32 = 2 << 12;

struct PageEntry {
    url: String,
    /// The text the page gives the link, or the file name in its address.
    name: String,
    /// The extension of the file its address names, in lower case; empty without one.
    file_type: String,
    /// Kept while the filters hide the link.
    chosen: Cell<bool>,
}

pub(super) struct PageLinksFields {
    page_url: String,
    truncated: bool,
    links: Vec<PageEntry>,
    /// What the file type box lists after "All".
    types: Vec<String>,
    /// The link each row of the list shows.
    rows: RefCell<Vec<usize>>,
    queue_ids: Vec<String>,
    /// The chosen links are being added.
    adding: bool,
    pub(super) filter: HWND,
    pub(super) file_type: HWND,
    pub(super) count: HWND,
    pub(super) list: HWND,
    pub(super) all: HWND,
    pub(super) queue: HWND,
    pub(super) dir: HWND,
    /// The folder the window opened with. Left as it is, it is no choice of the user.
    offered_dir: String,
    add: HWND,
}

impl PageLinksFields {
    pub(super) fn new(page: PageLinks) -> Box<Self> {
        let links: Vec<PageEntry> = page
            .links
            .into_iter()
            .map(|link| {
                let file = url::Url::parse(&link.url)
                    .ok()
                    .and_then(|url| crate::transfer::url_file_name(&url))
                    .unwrap_or_default();
                PageEntry {
                    file_type: crate::output::real_extension(Path::new(&file))
                        .map(str::to_lowercase)
                        .unwrap_or_default(),
                    name: if link.label.trim().is_empty() {
                        file
                    } else {
                        link.label
                    },
                    url: link.url,
                    chosen: Cell::new(false),
                }
            })
            .collect();
        let types: std::collections::BTreeSet<&str> = links
            .iter()
            .map(|link| link.file_type.as_str())
            .filter(|file_type| !file_type.is_empty())
            .collect();
        Box::new(PageLinksFields {
            page_url: page.page_url,
            truncated: page.truncated,
            types: types.into_iter().map(str::to_owned).collect(),
            links,
            rows: RefCell::new(Vec::new()),
            queue_ids: Vec::new(),
            adding: false,
            filter: null_mut(),
            file_type: null_mut(),
            count: null_mut(),
            list: null_mut(),
            all: null_mut(),
            queue: null_mut(),
            dir: null_mut(),
            offered_dir: String::new(),
            add: null_mut(),
        })
    }
}

/// Opens the links of a page in a window of their own, on the monitor of the browser.
pub(super) unsafe fn show_page_links(
    owner: HWND,
    app: App,
    page: PageLinks,
    origin: Option<[i32; 4]>,
) {
    let (width, height) = form_window(FORM_WIDTH, FORM_HEIGHT);
    show_modeless(
        owner,
        app,
        DialogRequest {
            title: crate::i18n::ui("Sayfadaki bağlantılar", "Links on the page"),
            width,
            height,
            kind: DialogKind::PageLinks(PageLinksFields::new(page)),
            origin,
            launch: None,
            modeless: true,
        },
    );
}

pub(super) unsafe fn create_page_links(dlg: &DialogUi, f: &mut PageLinksFields) {
    let settings = dlg.app.snapshot().settings;
    let search = crate::i18n::ui("Ara:", "Search:");
    let file_type = crate::i18n::ui("Dosya türü:", "File type:");
    let queue = crate::i18n::ui("Kuyruk:", "Queue:");
    let folder = crate::i18n::ui("Hedef klasör:", "Target folder:");
    let label = |text: &str| dialog_label(dlg.hwnd, dlg.font, text, 0);
    label(search);
    f.filter = dialog_edit(dlg.hwnd, dlg.font, K_FILTER, false, false);
    label(file_type);
    f.file_type = dialog_combo(dlg.hwnd, dlg.font, K_TYPE);
    combo_add(f.file_type, crate::i18n::ui("Tümü", "All"));
    for file_type in &f.types {
        combo_add(f.file_type, file_type);
    }
    combo_select(f.file_type, 0);
    f.count = label("");
    f.list = control(
        dlg.hwnd,
        "SysListView32",
        crate::i18n::ui("Sayfadaki bağlantılar", "Links on the page"),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | LVS_REPORT | LVS_SHOWSELALWAYS | LVS_NOCOLUMNHEADER,
        // Modern's dialog paints the frame.
        if modern() { 0 } else { WS_EX_CLIENTEDGE },
        K_LIST,
    );
    apply_font(f.list, dlg.font);
    subclass(f.list, link_list_proc);
    SendMessageW(
        f.list,
        LVM_SETEXTENDEDLISTVIEWSTYLE,
        0,
        (LVS_EX_CHECKBOXES | LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_LABELTIP) as isize,
    );
    for index in 0..2 {
        let mut column: LVCOLUMNW = zeroed();
        column.mask = LVCF_WIDTH | LVCF_SUBITEM;
        column.cx = 100;
        column.iSubItem = index;
        SendMessageW(
            f.list,
            LVM_INSERTCOLUMNW,
            index as usize,
            &column as *const _ as isize,
        );
    }
    f.all = dialog_check(
        dlg.hwnd,
        dlg.font,
        crate::i18n::ui("Listelenenlerin tümünü seç", "Select all listed links"),
        K_ALL,
    );
    label(queue);
    f.queue = dialog_combo(dlg.hwnd, dlg.font, K_QUEUE);
    for queue in &settings.queues {
        combo_add(f.queue, queue.display_name());
        f.queue_ids.push(queue.id.clone());
    }
    let default_queue = f
        .queue_ids
        .iter()
        .position(|id| id == crate::model::DEFAULT_QUEUE_ID);
    combo_select(f.queue, default_queue.unwrap_or(0) as i32);
    label(folder);
    f.dir = dialog_edit(dlg.hwnd, dlg.font, D_DIR, false, false);
    f.offered_dir = settings.download_dir.to_string_lossy().trim().to_owned();
    set_text(f.dir, &f.offered_dir);
    let button = |text: &str, id: i32| dialog_button(dlg.hwnd, dlg.font, text, id, false);
    button(crate::i18n::ui("Gözat...", "Browse..."), D_BROWSE);
    // No button is the default: Enter after a search text must not start downloads.
    f.add = button(
        crate::i18n::ui("Seçilenleri indir", "Download selected"),
        K_ADD,
    );
    button(crate::i18n::ui("İptal", "Cancel"), D_CANCEL);
    if modern() {
        subclass(f.file_type, combo_proc);
        subclass(f.queue, combo_proc);
        // Modern's Tab order parts the fields from the labels that name them for screen readers.
        set_accessible_names(&[
            (f.filter, field_label(search)),
            (f.file_type, field_label(file_type)),
            (f.queue, field_label(queue)),
            (f.dir, field_label(folder)),
        ]);
    }
    list_links(f);
    SetTimer(dlg.hwnd, TIMER_DIALOG, 300, None);
}

/// Fills the list with the links that match the search text and the file type.
unsafe fn list_links(f: &PageLinksFields) {
    let wanted = text(f.filter).trim().to_lowercase();
    let file_type = usize::try_from(combo_index(f.file_type) - 1)
        .ok()
        .and_then(|index| f.types.get(index));
    let rows: Vec<usize> = f
        .links
        .iter()
        .enumerate()
        .filter(|(_, link)| {
            file_type.is_none_or(|file_type| link.file_type == *file_type)
                && (link.name.to_lowercase().contains(&wanted)
                    || link.url.to_lowercase().contains(&wanted))
        })
        .map(|(index, _)| index)
        .collect();
    // While the rows change, a report about one of them names no link.
    f.rows.borrow_mut().clear();
    SendMessageW(f.list, WM_SETREDRAW, 0, 0);
    SendMessageW(f.list, LVM_DELETEALLITEMS, 0, 0);
    for (row, &index) in rows.iter().enumerate() {
        let link = &f.links[index];
        let mut name = wide(&link.name);
        let mut item: LVITEMW = zeroed();
        item.mask = LVIF_TEXT;
        item.iItem = row as i32;
        item.pszText = name.as_mut_ptr();
        SendMessageW(f.list, LVM_INSERTITEMW, 0, &item as *const _ as isize);
        set_list_cell(f.list, row as i32, 1, &link.url);
        if link.chosen.get() {
            mark_rows(f.list, row, true);
        }
    }
    *f.rows.borrow_mut() = rows;
    SendMessageW(f.list, WM_SETREDRAW, 1, 0);
    InvalidateRect(f.list, null(), 1);
    size_link_columns(f.list);
    show_choice(f);
}

/// Checks or clears one row, or every row for `usize::MAX`.
unsafe fn mark_rows(list: HWND, row: usize, chosen: bool) {
    let mut item: LVITEMW = zeroed();
    item.state = if chosen { CHECKED } else { CHECKED >> 1 };
    item.stateMask = LVIS_STATEIMAGEMASK;
    SendMessageW(list, LVM_SETITEMSTATE, row, &item as *const _ as isize);
}

/// Shares the list's width between the name and the address of the links.
pub(super) unsafe fn size_link_columns(list: HWND) {
    let mut client: RECT = zeroed();
    GetClientRect(list, &mut client);
    let name = client.right * 2 / 5;
    SendMessageW(list, LVM_SETCOLUMNWIDTH, 0, name as isize);
    SendMessageW(list, LVM_SETCOLUMNWIDTH, 1, (client.right - name) as isize);
}

/// Shows how many links are chosen, whether every listed one is, and whether there are any to add.
unsafe fn show_choice(f: &PageLinksFields) {
    let chosen = f.links.iter().filter(|link| link.chosen.get()).count();
    let mut line = crate::i18n::ui_format!(
        "Seçili bağlantı: {0} / {1}",
        "Links selected: {0} of {1}",
        chosen,
        f.links.len()
    );
    if f.truncated {
        line.push_str(". ");
        line.push_str(crate::i18n::ui(
            "Sayfada listeye sığmayan başka bağlantılar da var.",
            "The page has more links than the list holds.",
        ));
    }
    set_text(f.count, &line);
    let rows = f.rows.borrow();
    set_check(
        f.all,
        !rows.is_empty() && rows.iter().all(|&index| f.links[index].chosen.get()),
    );
    enable_control(f.add, chosen > 0 && !f.adding);
}

/// Takes over a check mark that the mouse, the space bar or a screen reader changed.
pub(super) unsafe fn link_row_changed(f: &PageLinksFields, change: &NMLISTVIEW) {
    if (change.uNewState ^ change.uOldState) & LVIS_STATEIMAGEMASK == 0 {
        return;
    }
    let link = f.rows.borrow().get(change.iItem as usize).copied();
    if let Some(link) = link {
        let chosen = change.uNewState & LVIS_STATEIMAGEMASK == CHECKED;
        if f.links[link].chosen.replace(chosen) != chosen {
            show_choice(f);
        }
    }
}

pub(super) unsafe fn page_links_command(
    dlg: &mut DialogUi,
    f: &mut PageLinksFields,
    id: i32,
    code: u16,
) {
    match id {
        K_FILTER if code as u32 == EN_CHANGE => list_links(f),
        K_TYPE if code as u32 == CBN_SELCHANGE => list_links(f),
        K_ALL => {
            let chosen = check(f.all);
            for &index in f.rows.borrow().iter() {
                f.links[index].chosen.set(chosen);
            }
            mark_rows(f.list, usize::MAX, chosen);
            show_choice(f);
        }
        D_BROWSE => {
            if let Some(folder) = browse_folder(dlg.hwnd, &text(f.dir)) {
                put_folder(f.dir, &folder);
            }
        }
        K_ADD => {
            let urls: Vec<String> = f
                .links
                .iter()
                .filter(|link| link.chosen.get())
                .map(|link| link.url.clone())
                .collect();
            if urls.is_empty() {
                return;
            }
            let directory = chosen_folder(f.dir, &f.offered_dir);
            let queue = usize::try_from(combo_index(f.queue))
                .ok()
                .and_then(|index| f.queue_ids.get(index).cloned());
            let (app, page_url) = (dlg.app.clone(), f.page_url.clone());
            set_text(dlg.error, "");
            let adding = Adding::run(dlg.hwnd, urls.len(), move |progress| {
                app.add_page_links(&page_url, urls, queue, directory, |before| {
                    progress.reached(before)
                })
            });
            wait_for_additions(dlg, adding);
            f.adding = dlg.adding.is_some();
            show_choice(f);
        }
        _ => {}
    }
}

/// Lets the user try again after a link was refused.
pub(super) unsafe fn offer_links_again(f: &mut PageLinksFields) {
    f.adding = false;
    show_choice(f);
}

/// The window procedure of the list. A list view draws its check boxes in the light theme whatever
/// its own is, anew with each theme message and never for another scale, so the ones of its own
/// theme and scale take their place.
unsafe extern "system" fn link_list_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // A control takes one procedure of the app, so this one does Classic's frame too.
    let result = if modern() {
        call_previous(hwnd, msg, wparam, lparam)
    } else {
        frame_proc(hwnd, msg, wparam, lparam)
    };
    if matches!(msg, WM_THEMECHANGED | WM_DPICHANGED_AFTERPARENT) {
        let theme = OpenThemeData(hwnd, wide("Button").as_ptr());
        if theme != 0 {
            let mirrored = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYOUTRTL != 0;
            let boxes = check_box_images(theme, mirrored);
            CloseThemeData(theme);
            if boxes != 0 {
                // The list frees the images it holds, but not the ones it hands back.
                let previous = SendMessageW(hwnd, LVM_SETIMAGELIST, LVSIL_STATE as usize, boxes);
                ImageList_Destroy(previous);
            }
        }
    }
    result
}

#[cfg(test)]
thread_local! {
    /// Whether Windows refuses this thread a bitmap in a test, as it does without memory for one.
    pub(super) static NO_BITMAPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The empty and the checked box of `theme` as an image list, each `mirrored` for a list that
/// mirrors what it draws: a check mark keeps its direction there. 0 when they cannot be made.
pub(super) unsafe fn check_box_images(theme: HTHEME, mirrored: bool) -> HIMAGELIST {
    let memory = CreateCompatibleDC(null_mut());
    let mut size: SIZE = zeroed();
    GetThemePartSize(
        theme,
        memory,
        BP_CHECKBOX,
        CBS_UNCHECKEDNORMAL,
        null(),
        TS_DRAW,
        &mut size,
    );
    let mut info: BITMAPINFO = zeroed();
    info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    info.bmiHeader.biWidth = 2 * size.cx;
    info.bmiHeader.biHeight = -size.cy;
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    #[cfg(test)]
    if NO_BITMAPS.get() {
        info.bmiHeader.biWidth = 0;
    }
    let mut bits: *mut c_void = null_mut();
    let bitmap = CreateDIBSection(memory, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    if bitmap.is_null() {
        DeleteDC(memory);
        return 0;
    }
    let previous = SelectObject(memory, bitmap as HGDIOBJ);
    for (left, state) in [(0, CBS_UNCHECKEDNORMAL), (size.cx, CBS_CHECKEDNORMAL)] {
        let area = RECT {
            left,
            top: 0,
            right: left + size.cx,
            bottom: size.cy,
        };
        DrawThemeBackground(theme, memory, BP_CHECKBOX, state, &area, null());
    }
    SelectObject(memory, previous);
    DeleteDC(memory);
    if mirrored && !bits.is_null() {
        GdiFlush();
        let pixels = (2 * size.cx * size.cy) as usize;
        std::slice::from_raw_parts_mut(bits as *mut u32, pixels)
            .chunks_exact_mut(size.cx as usize)
            .for_each(<[u32]>::reverse);
    }
    let images = ImageList_Create(size.cx, size.cy, ILC_COLOR32, 2, 0);
    let first = ImageList_Add(images, bitmap, null_mut());
    DeleteObject(bitmap as HGDIOBJ);
    if first < 0 {
        ImageList_Destroy(images);
        return 0;
    }
    images
}

/// Gives the list the colours of its dialog, which a list view does not ask for as a list box does.
pub(super) unsafe fn colour_link_list(dlg: &DialogUi) {
    let DialogKind::PageLinks(f) = &dlg.kind else {
        return;
    };
    let (back, fore) = if modern() && !high_contrast() {
        let palette = main_palette(dlg.hwnd);
        (palette.card, palette.text)
    } else if scheme_dark(dlg.hwnd) {
        (DARK_BACKGROUND, DARK_TEXT)
    } else {
        (GetSysColor(COLOR_WINDOW), GetSysColor(COLOR_WINDOWTEXT))
    };
    SendMessageW(f.list, LVM_SETBKCOLOR, 0, back as isize);
    SendMessageW(f.list, LVM_SETTEXTBKCOLOR, 0, back as isize);
    SendMessageW(f.list, LVM_SETTEXTCOLOR, 0, fore as isize);
}
