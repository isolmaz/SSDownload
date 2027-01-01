//! The links of a page, from the browser's hand-over to the downloads.

use super::super::dialogs::type_over;
use super::*;
use crate::model::{PageLink, PageLinks};
use windows_sys::Win32::UI::HiDpi::OpenThemeDataForDpi;

const PAGE: &str = "https://site.example/list";

/// The windows of `window` that list the links of a page.
pub(super) unsafe fn link_windows(window: &MainWindow) -> Vec<HWND> {
    owned_dialogs(window.hwnd)
        .into_iter()
        .filter(|&hwnd| {
            let state = dialog_state(hwnd);
            !state.is_null() && matches!((*state).kind, DialogKind::PageLinks(_))
        })
        .collect()
}

/// Hands `links` (address and text) over as the browser does and returns the window they open in.
unsafe fn hand_over(window: &mut MainWindow, links: &[(&str, &str)]) -> HWND {
    let request = PageLinks {
        page_url: PAGE.into(),
        links: links
            .iter()
            .map(|&(url, label)| PageLink {
                url: url.into(),
                label: label.into(),
            })
            .collect(),
        truncated: false,
    };
    window.app.dispatch(Action::PageLinks { request }).unwrap();
    refresh(&mut *window.raw, false);
    refresh(&mut *window.raw, false);
    let opened = link_windows(window);
    assert_eq!(opened.len(), 1, "one hand-over opens one window");
    opened[0]
}

/// The name and the check mark of every row the window lists.
unsafe fn rows(dialog: HWND) -> Vec<(String, bool)> {
    let list = GetDlgItem(dialog, K_LIST);
    let count = SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) as usize;
    (0..count)
        .map(|row| {
            let mut name = [0u16; 256];
            let mut item: LVITEMW = zeroed();
            item.pszText = name.as_mut_ptr();
            item.cchTextMax = name.len() as i32;
            let length =
                SendMessageW(list, LVM_GETITEMTEXTW, row, &mut item as *mut _ as isize) as usize;
            let state = SendMessageW(list, LVM_GETITEMSTATE, row, LVIS_STATEIMAGEMASK as isize);
            (
                String::from_utf16_lossy(&name[..length]),
                state as u32 & LVIS_STATEIMAGEMASK == 2 << 12,
            )
        })
        .collect()
}

unsafe fn names(dialog: HWND) -> Vec<String> {
    rows(dialog).into_iter().map(|(name, _)| name).collect()
}

/// Changes the check mark of a row, as a click on it does.
unsafe fn mark(dialog: HWND, row: usize, chosen: bool) {
    let mut item: LVITEMW = zeroed();
    item.state = if chosen { 2 << 12 } else { 1 << 12 };
    item.stateMask = LVIS_STATEIMAGEMASK;
    SendMessageW(
        GetDlgItem(dialog, K_LIST),
        LVM_SETITEMSTATE,
        row,
        &item as *const _ as isize,
    );
}

unsafe fn press(dialog: HWND, id: i32) {
    SendMessageW(dialog, WM_COMMAND, id as usize, 0);
}

unsafe fn mark_all(dialog: HWND, chosen: bool) {
    set_check(GetDlgItem(dialog, K_ALL), chosen);
    press(dialog, K_ALL);
}

unsafe fn enter(dialog: HWND, id: i32, value: &str) {
    set_text(GetDlgItem(dialog, id), value);
}

unsafe fn pick(dialog: HWND, id: i32, index: i32) {
    combo_select(GetDlgItem(dialog, id), index);
    let command = ((CBN_SELCHANGE as usize) << 16) | id as usize;
    SendMessageW(dialog, WM_COMMAND, command, 0);
}

unsafe fn can_add(dialog: HWND) -> bool {
    IsWindowEnabled(GetDlgItem(dialog, K_ADD)) != 0
}

#[test]
fn the_filters_narrow_the_list_and_keep_what_is_checked() {
    in_each_theme(|window| unsafe {
        let dialog = hand_over(
            window,
            &[
                ("https://files.example/part-1.zip", "First part"),
                ("https://files.example/My%20Notes.PDF", ""),
                ("ftp://files.example/disc.iso", "Disc image"),
                ("https://files.example/get?id=7", "Second part"),
            ],
        );
        let all = ["First part", "My Notes.PDF", "Disc image", "Second part"];
        assert_eq!(names(dialog), all);
        assert!(rows(dialog).iter().all(|(_, chosen)| !chosen));
        assert!(!can_add(dialog), "nothing is chosen yet");

        enter(dialog, K_FILTER, " PART ");
        assert_eq!(names(dialog), ["First part", "Second part"]);
        mark(dialog, 1, true);
        assert!(can_add(dialog));
        enter(dialog, K_FILTER, "files.example/get");
        assert_eq!(names(dialog), ["Second part"], "the address counts too");
        enter(dialog, K_FILTER, "");

        // "All", then the types of the links in alphabetical order.
        pick(dialog, K_TYPE, 2);
        assert_eq!(names(dialog), ["My Notes.PDF"]);
        mark_all(dialog, true);
        pick(dialog, K_TYPE, 0);
        let chosen = |dialog| -> Vec<bool> { rows(dialog).into_iter().map(|row| row.1).collect() };
        assert_eq!(names(dialog), all);
        assert_eq!(chosen(dialog), [false, true, false, true]);
        let every = GetDlgItem(dialog, K_ALL);
        assert!(!check(every));
        let DialogKind::PageLinks(f) = &(*dialog_state(dialog)).kind else {
            unreachable!()
        };
        assert_eq!(text(f.count), "Links selected: 2 of 4");

        mark_all(dialog, true);
        assert_eq!(chosen(dialog), [true; 4]);
        mark(dialog, 0, false);
        assert!(!check(every), "one row is left out");
        mark_all(dialog, false);
        assert_eq!(chosen(dialog), [false; 4]);
        assert!(!can_add(dialog));
        assert!(window.app.snapshot().jobs.is_empty());
    });
}

#[test]
fn only_the_chosen_links_are_downloaded_to_the_chosen_folder_and_queue() {
    let server = small_files();
    let seed = |app: &App| {
        app.dispatch(Action::CreateQueue {
            name: "Night".into(),
        })
        .unwrap();
    };
    on_main_window(true, seed, |window| unsafe {
        let addresses = ["/a.zip", "/b.zip", "/c.zip"].map(|path| server.url(path));
        let links = addresses.each_ref().map(|url| (url.as_str(), ""));
        let dialog = hand_over(window, &links);
        let folder = window.root.join("chosen");
        mark(dialog, 0, true);
        mark(dialog, 2, true);
        enter(dialog, D_DIR, &folder.to_string_lossy());
        pick(dialog, K_QUEUE, 1);
        assert!(
            window.app.snapshot().jobs.is_empty(),
            "nothing starts early"
        );

        press(dialog, K_ADD);
        run_until("the window closes", || IsWindow(dialog) == 0);
        let snapshot = window.app.snapshot();
        let night = &snapshot.settings.queues[1];
        assert_eq!(night.name, "Night");
        let mut added = Vec::new();
        for job in snapshot.jobs.iter() {
            assert_eq!(job.request.page_url.as_deref(), Some(PAGE));
            assert_eq!(job.request.kind, DownloadKind::File);
            assert_eq!(job.request.queue_id.as_ref(), Some(&night.id));
            assert!(job.request.session_cookies.is_empty());
            added.push(job.request.url.clone());
        }
        added.sort();
        assert_eq!(added, [addresses[0].as_str(), addresses[2].as_str()]);
        run_until("both files are there", || {
            ["a.zip", "c.zip"].iter().all(|name| {
                std::fs::metadata(folder.join(name)).is_ok_and(|file| file.len() == 4096)
            })
        });
        assert!(!folder.join("b.zip").exists());
    });
}

#[test]
fn the_folder_rules_place_the_links_until_the_user_chooses_a_folder() {
    let server = small_files();
    on_main_window(
        true,
        |_: &App| {},
        |window| unsafe {
            let (ruled, chosen) = (window.root.join("ruled"), window.root.join("chosen"));
            let mut settings = window.app.snapshot().settings;
            settings.folder_rules = vec![FolderRule {
                id: "archives".into(),
                extensions: vec!["zip".into()],
                destination: ruled.clone(),
                enabled: true,
                ..Default::default()
            }];
            window.app.update_settings_quiet(settings).unwrap();
            let offered = window.app.snapshot().settings.download_dir;
            for (path, typed, folder) in [
                ("/a.zip", None, &ruled),
                ("/b.zip", Some(&chosen), &chosen),
                ("/c.zip", Some(&offered), &offered),
            ] {
                let address = server.url(path);
                let dialog = hand_over(window, &[(address.as_str(), "")]);
                mark(dialog, 0, true);
                if let Some(typed) = typed {
                    type_over(GetDlgItem(dialog, D_DIR), &typed.to_string_lossy());
                }
                press(dialog, K_ADD);
                run_until("the window closes", || IsWindow(dialog) == 0);
                let snapshot = window.app.snapshot();
                let job = snapshot
                    .jobs
                    .iter()
                    .find(|job| job.request.url == address)
                    .unwrap();
                assert_eq!(job.path.parent(), Some(folder.as_path()), "{path}");
            }
        },
    );
}

#[test]
fn a_folder_that_cannot_be_used_leaves_the_window_and_its_choice() {
    in_each_theme(|window| unsafe {
        let dialog = hand_over(window, &[("https://files.example/a.zip", "")]);
        mark(dialog, 0, true);
        enter(dialog, D_DIR, "not\\absolute");
        press(dialog, K_ADD);
        assert!(!can_add(dialog), "the first try is still running");
        run_until("the first try is over", || can_add(dialog));
        assert!(!text(GetDlgItem(dialog, D_ERROR)).is_empty());
        assert_eq!(rows(dialog), [("a.zip".to_string(), true)]);
        assert!(window.app.snapshot().jobs.is_empty());
    });
}

#[test]
fn adding_many_links_says_how_far_it_is_and_cancel_stops_it() {
    in_each_theme(|window| unsafe {
        let addresses: Vec<String> = (0..300)
            .map(|index| format!("http://127.0.0.1:9/{index}.bin"))
            .collect();
        let links: Vec<(&str, &str)> = addresses.iter().map(|url| (url.as_str(), "")).collect();
        let dialog = hand_over(window, &links);
        SetActiveWindow(dialog);
        mark_all(dialog, true);
        press(dialog, K_ADD);
        dialog_timer(&mut *dialog_state(dialog));
        let line = text(GetDlgItem(dialog, D_ERROR));
        assert!(
            line.starts_with("Adding ") && line.contains("300"),
            "{line:?}"
        );
        assert_eq!(
            GetDlgCtrlID(GetFocus()),
            D_CANCEL,
            "the keyboard is on Cancel"
        );
        press(dialog, D_CANCEL);
        assert_eq!(IsWindow(dialog), 0, "Cancel closes the window at once");
        let added = || window.app.snapshot().jobs.len();
        let mut count = added();
        loop {
            std::thread::sleep(Duration::from_millis(400));
            if added() == count {
                break;
            }
            count = added();
        }
        assert!(
            count < addresses.len(),
            "the rest was not added, but {count}"
        );
    });
}

#[test]
fn the_list_follows_the_colour_mode() {
    in_each_theme(|window| unsafe {
        let app = window.app.clone();
        let use_mode = |mode: ColorMode| {
            let mut settings = app.snapshot().settings;
            settings.set_color_mode(mode);
            app.update_settings_quiet(settings).unwrap();
        };
        use_mode(ColorMode::Dark);
        let dialog = hand_over(window, &[("https://files.example/a.zip", "")]);
        let back = || {
            let list = GetDlgItem(dialog, K_LIST);
            SendMessageW(list, LVM_GETBKCOLOR, 0, 0) as u32
        };
        let dark = if modern() {
            main_palette(dialog).card
        } else {
            DARK_BACKGROUND
        };
        assert_eq!(back(), dark);
        use_mode(ColorMode::Light);
        dialog_timer(&mut *dialog_state(dialog));
        let light = if modern() {
            main_palette(dialog).card
        } else {
            GetSysColor(COLOR_WINDOW)
        };
        assert_eq!(back(), light);
        assert_ne!(light, dark);
    });
}

/// The width and the pixels of the check box `image` draws in `boxes`.
unsafe fn box_picture(boxes: HIMAGELIST, image: i32) -> (usize, Vec<u32>) {
    let (mut width, mut height) = (0, 0);
    assert_ne!(ImageList_GetIconSize(boxes, &mut width, &mut height), 0);
    let screen = GetDC(null_mut());
    let memory = CreateCompatibleDC(screen);
    let bitmap = CreateCompatibleBitmap(screen, width, height);
    let previous = SelectObject(memory, bitmap as HGDIOBJ);
    ImageList_Draw(boxes, image, memory, 0, 0, ILD_NORMAL);
    let pixels = (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .map(|(x, y)| GetPixel(memory, x, y))
        .collect();
    SelectObject(memory, previous);
    DeleteObject(bitmap as HGDIOBJ);
    DeleteDC(memory);
    ReleaseDC(null_mut(), screen);
    (width as usize, pixels)
}

/// How bright the inside of the empty box of `boxes` is, from 0 to 255. The checked one has to
/// look different.
unsafe fn empty_box_brightness(boxes: HIMAGELIST) -> u32 {
    let inside = |image| {
        let (width, pixels) = box_picture(boxes, image);
        pixels[width * (width / 6) + width / 2]
    };
    let empty = inside(0);
    assert_ne!(empty, inside(1), "the checked box looks like the empty one");
    ((empty & 255) + (empty >> 8 & 255) + (empty >> 16 & 255)) / 3
}

#[test]
fn the_list_keeps_its_check_boxes_while_windows_has_no_memory_for_new_ones() {
    in_each_theme(|window| unsafe {
        let dialog = hand_over(window, &[("https://files.example/a.zip", "")]);
        let list = GetDlgItem(dialog, K_LIST);
        let boxes = || SendMessageW(list, LVM_GETIMAGELIST, LVSIL_STATE as usize, 0) as HIMAGELIST;
        let before = boxes();
        empty_box_brightness(before);
        NO_BITMAPS.set(true);
        SendMessageW(list, WM_DPICHANGED_AFTERPARENT, 0, 0);
        assert_eq!(boxes(), before);
        empty_box_brightness(before);
        SendMessageW(list, WM_THEMECHANGED, 0, 0);
        empty_box_brightness(boxes());
        NO_BITMAPS.set(false);
    });
}

#[test]
fn the_check_boxes_of_the_list_follow_the_colour_mode_and_the_scale() {
    in_each_theme(|window| unsafe {
        let app = window.app.clone();
        let use_mode = |mode: ColorMode| {
            let mut settings = app.snapshot().settings;
            settings.set_color_mode(mode);
            app.update_settings_quiet(settings).unwrap();
        };
        use_mode(ColorMode::Dark);
        let dialog = hand_over(window, &[("https://files.example/a.zip", "")]);
        let list = GetDlgItem(dialog, K_LIST);
        let brightness = || {
            let boxes = SendMessageW(list, LVM_GETIMAGELIST, LVSIL_STATE as usize, 0);
            empty_box_brightness(boxes as HIMAGELIST)
        };
        let opened = brightness();
        assert!(opened < 96, "opened dark: {opened}");
        for (mode, dark) in [(ColorMode::Light, false), (ColorMode::Dark, true)] {
            use_mode(mode);
            dialog_timer(&mut *dialog_state(dialog));
            let now = brightness();
            assert_eq!(now < 96, dark, "changed to dark {dark}: {now}");
            assert_eq!(now > 160, !dark, "changed to dark {dark}: {now}");
        }

        // What the list gets on a monitor of another scale, and the images it draws there.
        let previous = SendMessageW(list, LVM_SETIMAGELIST, LVSIL_STATE as usize, 0);
        ImageList_Destroy(previous as HIMAGELIST);
        SendMessageW(list, WM_DPICHANGED_AFTERPARENT, 0, 0);
        let moved = brightness();
        assert!(moved < 96, "on another monitor: {moved}");
        let button = wide("Button");
        let sizes = [96, 192].map(|dpi| {
            let theme = OpenThemeDataForDpi(list, button.as_ptr(), dpi);
            let boxes = check_box_images(theme, false);
            let mirrored = check_box_images(theme, true);
            CloseThemeData(theme);
            let inside = empty_box_brightness(boxes);
            assert!(inside < 96, "at {dpi} dpi: {inside}");
            let (width, mut pixels) = box_picture(boxes, 1);
            pixels.chunks_exact_mut(width).for_each(<[u32]>::reverse);
            assert!(
                pixels == box_picture(mirrored, 1).1,
                "the mirrored box at {dpi} dpi"
            );
            ImageList_Destroy(boxes);
            ImageList_Destroy(mirrored);
            width
        });
        assert_eq!(sizes[1], 2 * sizes[0], "twice the size at 200 %");
    });
}
