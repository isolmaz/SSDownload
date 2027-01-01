//! Where the details box stands while its text changes under a reader.

use super::super::dialogs::picture;
use super::*;

const ERROR_PAGE: usize = 2;

/// The first line in view.
unsafe fn first_line(edit: HWND) -> i32 {
    SendMessageW(edit, EM_GETFIRSTVISIBLELINE, 0, 0) as i32
}

unsafe fn line_count(edit: HWND) -> i32 {
    SendMessageW(edit, EM_GETLINECOUNT, 0, 0) as i32
}

/// Where the scroll bar stands.
unsafe fn bar_position(edit: HWND) -> i32 {
    let mut bar: SCROLLINFO = zeroed();
    bar.cbSize = size_of::<SCROLLINFO>() as u32;
    bar.fMask = SIF_POS;
    GetScrollInfo(edit, SB_VERT, &mut bar);
    bar.nPos
}

/// Where the character at `offset` is in the box.
unsafe fn place_of(edit: HWND, offset: usize) -> (i32, i32) {
    let at = SendMessageW(edit, EM_POSFROMCHAR, offset, 0) as usize;
    (loword(at) as i16 as i32, hiword(at) as i16 as i32)
}

/// Whether the box is scrolled to the end of its text and not past it.
unsafe fn stands_at_the_end(edit: HWND) -> bool {
    let top_of = |line: i32| {
        let start = SendMessageW(edit, EM_LINEINDEX, line as usize, 0);
        place_of(edit, start as usize).1
    };
    let last = line_count(edit) - 1;
    let (top, height) = (top_of(last), top_of(last) - top_of(last - 1));
    let mut area: RECT = zeroed();
    SendMessageW(edit, EM_GETRECT, 0, &mut area as *mut _ as isize);
    top + height <= area.bottom && top + 2 * height > area.bottom
}

/// The ends of the selection and the selected text.
unsafe fn selection(edit: HWND) -> (usize, usize, String) {
    let (mut start, mut end) = (0u32, 0u32);
    SendMessageW(
        edit,
        EM_GETSEL,
        &mut start as *mut _ as usize,
        &mut end as *mut _ as isize,
    );
    let (start, end) = (start as usize, end as usize);
    let shown: Vec<u16> = text(edit).encode_utf16().collect();
    (start, end, String::from_utf16_lossy(&shown[start..end]))
}

/// Selects `part` of the text, with the caret at its start.
unsafe fn select_backwards(edit: HWND, part: &str) {
    let shown = text(edit);
    let start = shown.find(part).expect("the part is shown");
    let start = shown[..start].encode_utf16().count();
    let end = start + part.encode_utf16().count();
    SendMessageW(edit, EM_SETSEL, end, start as isize);
}

fn folder(names: usize) -> PathBuf {
    "a folder with a name of some length\\".repeat(names).into()
}

/// A running download whose details are longer than the box.
fn long_job(id: &str) -> Job {
    let mut job = sample_job(id, JobState::Downloading);
    job.request.url = format!("https://files.example/{id}.zip");
    job.path = folder(60);
    job
}

/// What the window does with the `jobs` it reads from the app.
unsafe fn read_jobs(window: &MainWindow, jobs: &[Job]) {
    (*window.raw).snapshot.jobs = std::sync::Arc::new(jobs.to_vec());
    update_details(&*window.raw);
}

/// Clicks the tab of a page.
unsafe fn open_page(window: &MainWindow, page: usize) {
    let ui = &*window.raw;
    let pages = job_tab_pages(ui.ui_mode);
    let index = pages.iter().position(|&shown| shown == page).unwrap();
    SendMessageW(ui.tabs, TCM_SETCURSEL, index, 0);
    let changed = NMHDR {
        hwndFrom: ui.tabs,
        idFrom: ID_JOB_TABS as usize,
        code: TCN_SELCHANGE,
    };
    SendMessageW(
        window.hwnd,
        WM_NOTIFY,
        ID_JOB_TABS as usize,
        &changed as *const _ as isize,
    );
}

#[test]
fn a_reader_keeps_the_place_and_the_selection_while_the_download_runs() {
    in_each_theme(|window| unsafe {
        let in_modern = modern();
        let mut jobs = [long_job("one"), long_job("two")];
        window.show_jobs(jobs.to_vec());
        window.select_only("one");
        let edit = (*window.raw).details;
        SetFocus(edit);
        // A blinking caret would change the pictures.
        HideCaret(edit);
        let before = text(edit);
        // The address stands behind the lines that change.
        let address = "https://files.example/one.zip";
        select_backwards(edit, address);
        SendMessageW(edit, EM_LINESCROLL, 0, 3);
        pump_messages();
        assert_eq!(first_line(edit), 3, "modern {in_modern}: scrolled");
        let shown = picture(edit);

        jobs[0].speed = 123_456_789;
        jobs[0].downloaded = 5_000_000_000;
        read_jobs(window, &jobs);
        let at_once = picture(edit);
        assert_ne!(text(edit).len(), before.len(), "the lines above it grew");
        assert_eq!(first_line(edit), 3, "modern {in_modern}: the lines in view");
        assert_eq!(bar_position(edit), 3, "modern {in_modern}: the scroll bar");
        assert_eq!(selection(edit).2, address, "modern {in_modern}");
        // The screen goes from the old text to the new one without the top of it between.
        assert!(
            at_once == shown,
            "modern {in_modern}: the box is drawn while its text is replaced"
        );
        pump_messages();
        let painted = picture(edit);
        assert!(painted != shown, "modern {in_modern}: the new text shows");
        RedrawWindow(
            edit,
            null(),
            null_mut(),
            RDW_ERASE | RDW_INVALIDATE | RDW_UPDATENOW,
        );
        assert!(
            painted == picture(edit),
            "modern {in_modern}: all of it shows"
        );
    });
}

#[test]
fn details_that_get_shorter_show_their_end_and_no_empty_space() {
    in_each_theme(|window| unsafe {
        let in_modern = modern();
        let mut jobs = [long_job("one")];
        jobs[0].path = folder(600);
        window.show_jobs(jobs.to_vec());
        window.select_only("one");
        let edit = (*window.raw).details;
        let lines = line_count(edit);
        SendMessageW(edit, EM_LINESCROLL, 0, lines as isize - 12);
        let far = first_line(edit);

        jobs[0].path = folder(200);
        read_jobs(window, &jobs);
        assert!(line_count(edit) < far, "modern {in_modern}: much shorter");
        assert!(first_line(edit) > 0 && stands_at_the_end(edit));
        assert_eq!(bar_position(edit), first_line(edit), "modern {in_modern}");

        jobs[0].path = "short".into();
        (*window.raw).page_height = 400;
        layout_main(&*window.raw);
        read_jobs(window, &jobs);
        if in_modern {
            assert_eq!(first_line(edit), 0);
            let style = GetWindowLongPtrW(edit, GWL_STYLE) as u32;
            assert_eq!(style & WS_VSCROLL, 0, "a text that fits needs no bar");
        }
    });
}

#[test]
fn a_selection_in_lines_that_are_gone_does_not_move_to_other_text() {
    in_each_theme(|window| unsafe {
        let in_modern = modern();
        let edit = (*window.raw).details;
        // The text shown after the lines at the end of the details are gone, with what was
        // selected from `from` to the end of the address.
        let left_of = |from: &str| {
            let mut jobs = [long_job("one")];
            window.show_jobs(jobs.to_vec());
            window.select_only("one");
            read_jobs(window, &jobs);
            let before = text(edit);
            let start = before.find(from).unwrap();
            SendMessageW(edit, EM_SETSEL, start, before.trim_end().len() as isize);
            let last = SendMessageW(edit, EM_LINEFROMCHAR, before.len(), 0);

            jobs[0].path = "short".into();
            read_jobs(window, &jobs);
            assert!((line_count(edit) as isize) < last, "modern {in_modern}");
            (text(edit), selection(edit).2)
        };
        let (_, selected) = left_of("RL: https");
        assert_eq!(selected, "", "modern {in_modern}: all of it is gone");
        // The part that is left stays selected, to the end of the text.
        let (shown, selected) = left_of("Schedule");
        let start = shown.find("Schedule").unwrap();
        assert_eq!(
            selected,
            shown[start..],
            "modern {in_modern}: its end is gone"
        );
    });
}

#[test]
fn another_download_or_another_tab_starts_at_the_top_of_its_details() {
    in_each_theme(|window| unsafe {
        let in_modern = modern();
        let mut jobs = [long_job("one"), long_job("two")];
        for job in &mut jobs {
            job.error = Some("The server gave no answer.\n".repeat(60));
        }
        window.show_jobs(jobs.to_vec());
        window.select_only("one");
        let edit = (*window.raw).details;
        let read_on = || {
            SendMessageW(edit, EM_SETSEL, 10, 20);
            SendMessageW(edit, EM_LINESCROLL, 0, 3);
            assert_eq!(first_line(edit), 3, "modern {in_modern}");
        };
        let at_the_top = |what: &str| {
            let (start, end, _) = selection(edit);
            assert_eq!(
                (first_line(edit), bar_position(edit), start, end),
                (0, 0, 0, 0),
                "modern {in_modern}: {what}"
            );
        };
        read_on();
        window.select_only("two");
        assert!(text(edit).contains("two.zip"));
        at_the_top("another download");
        if !in_modern {
            return;
        }
        read_on();
        open_page(window, ERROR_PAGE);
        at_the_top("another tab");
        // Both downloads failed the same way, so the text is the same one.
        read_on();
        let error = text(edit);
        window.select_only("one");
        assert_eq!(text(edit), error);
        at_the_top("the same text of another download");
    });
}

#[test]
fn the_error_tab_names_the_site_whose_session_a_refused_download_may_need() {
    on_main_window(
        true,
        |_| {},
        |window| unsafe {
            let mut job = sample_job("refused", JobState::Failed);
            job.request.page_url = Some("https://player.example:8443/embed/7".into());
            job.error = Some("SSD-MED-007 ERROR: HTTP Error 403: Forbidden".into());
            window.show_jobs(vec![job]);
            window.select_only("refused");
            open_page(window, ERROR_PAGE);
            let shown = text((*window.raw).details);
            assert!(shown.starts_with("SSD-MED-007 "), "{shown}");
            assert!(shown.contains(" player.example:8443"), "{shown}");
            assert!(
                shown.ends_with("ERROR: HTTP Error 403: Forbidden"),
                "{shown}"
            );
        },
    );
}

#[test]
fn the_job_log_tab_follows_its_end_only_for_a_reader_who_is_there() {
    on_main_window(
        true,
        |_| {},
        |window| unsafe {
            window.show_jobs(vec![long_job("logged")]);
            window.select_only("logged");
            let ui = &*window.raw;
            let edit = ui.details;
            let show = |lines: std::ops::Range<usize>| {
                let lines: Vec<String> = lines.map(|index| format!("line {index}")).collect();
                *ui.job_log.borrow_mut() = Some(JobLogPage {
                    job: "logged".into(),
                    stamp: crate::logging::job_timeline_stamp("logged"),
                    text: lines.join("\r\n"),
                });
                update_details(ui);
            };
            let top = || {
                let shown = text(edit);
                let line = shown.lines().nth(first_line(edit) as usize);
                line.unwrap_or_default().to_owned()
            };
            show(0..100);
            open_page(window, JOB_LOG_PAGE);
            assert!(stands_at_the_end(edit), "a log opens on its newest lines");
            show(0..103);
            assert!(text(edit).ends_with("line 102") && stands_at_the_end(edit));

            // A reader in the middle keeps the lines.
            SendMessageW(edit, EM_LINESCROLL, 0, 40 - first_line(edit) as isize);
            select_backwards(edit, "line 42");
            assert_eq!(top(), "line 40");
            show(0..110);
            assert_eq!(top(), "line 40");
            assert_eq!(selection(edit).2, "line 42");
        },
    );
}
