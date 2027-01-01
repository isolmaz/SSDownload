//! Themed replacement for MessageBoxW (the alert window and its layout/paint).

use super::*;

/// A link under the body of an alert: `label` is what the user reads, activating it
/// passes `target` to `open`; when that fails the alert shows `failure`.
pub(super) struct AlertLink {
    pub(super) label: String,
    pub(super) target: String,
    pub(super) open: fn(&str) -> bool,
    pub(super) failure: String,
}
/// One button of a themed alert, carrying the id MessageBoxW would return.
pub(super) struct AlertButton {
    pub(super) id: i32,
    pub(super) label: &'static str,
    pub(super) handle: HWND,
}
/// State of the themed alert that replaces MessageBoxW for the app's own
/// `message()` helper. The window is created with the size its content needs,
/// so nothing is clipped and no band of empty surface is left over.
/// MessageBoxW keeps its body text in a static with this id; scripts, the
/// automation harness and screen readers all reach the text through it.
pub(super) const ALERT_BODY_ID: i32 = 0xFFFF;
const ALERT_LINK_ID: i32 = 0xFFFE;
pub(super) struct AlertUi {
    pub(super) hwnd: HWND,
    pub(super) font: HFONT,
    pub(super) body: String,
    pub(super) icon: HICON,
    pub(super) icon_handle: HWND,
    pub(super) body_handle: HWND,
    pub(super) buttons: Vec<AlertButton>,
    pub(super) default: i32,
    /// The control that had the keyboard when the alert was last the active window.
    pub(super) kept_focus: std::cell::Cell<HWND>,
    pub(super) escape: i32,
    pub(super) result: i32,
    pub(super) dpi: u32,
    pub(super) margin: i32,
    pub(super) gap: i32,
    pub(super) row: i32,
    /// The height under the body and the link: the button row and its
    /// margins, or Modern's command bar and the margin above it.
    pub(super) bar: i32,
    /// Laid out and painted in the Modern look.
    pub(super) modern: bool,
    /// Modern's card colour and a brush of it for the controls on the card,
    /// made again when the colour changes. The DC brush cannot serve: the
    /// icon control paints through a buffer of its own, where that brush is
    /// white.
    pub(super) card_brush: (u32, HBRUSH),
    pub(super) icon_column: i32,
    pub(super) text_width: i32,
    pub(super) body_height: i32,
    pub(super) dark: bool,
    /// The body is taller than the screen allows: it lives in a read-only
    /// multiline edit with a scroll bar instead of a static.
    pub(super) scroll: bool,
    pub(super) link: Option<AlertLink>,
    pub(super) link_handle: HWND,
    /// Height of the link row; 0 when the alert has no link.
    pub(super) link_height: i32,
}
/// The buttons a flag set asks for, in the order MessageBoxW shows them, plus
/// the default button and the id Escape returns.
pub(super) unsafe fn alert_plan(flags: MESSAGEBOX_STYLE) -> (Vec<(i32, &'static str)>, i32, i32) {
    let buttons: Vec<(i32, &'static str)> = match flags & MB_TYPEMASK {
        MB_OKCANCEL => vec![
            (IDOK, crate::i18n::ui("Tamam", "OK")),
            (IDCANCEL, crate::i18n::ui("İptal", "Cancel")),
        ],
        MB_ABORTRETRYIGNORE => vec![
            (IDABORT, crate::i18n::ui("Durdur", "Abort")),
            (IDRETRY, crate::i18n::ui("Yeniden dene", "Retry")),
            (IDIGNORE, crate::i18n::ui("Yoksay", "Ignore")),
        ],
        MB_YESNOCANCEL => vec![
            (IDYES, crate::i18n::ui("Evet", "Yes")),
            (IDNO, crate::i18n::ui("Hayır", "No")),
            (IDCANCEL, crate::i18n::ui("İptal", "Cancel")),
        ],
        MB_YESNO => vec![
            (IDYES, crate::i18n::ui("Evet", "Yes")),
            (IDNO, crate::i18n::ui("Hayır", "No")),
        ],
        MB_RETRYCANCEL => vec![
            (IDRETRY, crate::i18n::ui("Yeniden dene", "Retry")),
            (IDCANCEL, crate::i18n::ui("İptal", "Cancel")),
        ],
        MB_CANCELTRYCONTINUE => vec![
            (IDCANCEL, crate::i18n::ui("İptal", "Cancel")),
            (IDTRYAGAIN, crate::i18n::ui("Yeniden dene", "Retry")),
            (IDCONTINUE, crate::i18n::ui("Devam et", "Continue")),
        ],
        _ => vec![(IDOK, crate::i18n::ui("Tamam", "OK"))],
    };
    let index = (((flags & MB_DEFMASK) >> 8) as usize).min(buttons.len() - 1);
    let default = buttons[index].0;
    let escape = alert_escape(&buttons, default);
    (buttons, default, escape)
}
/// What Escape and the close button answer: the cancel button when there is one;
/// otherwise "No" of a yes/no question, so a stray Escape never confirms what
/// the question offers; otherwise the default button.
pub(super) fn alert_escape(buttons: &[(i32, &str)], default: i32) -> i32 {
    [IDCANCEL, IDNO]
        .into_iter()
        .find(|wanted| buttons.iter().any(|(id, _)| id == wanted))
        .unwrap_or(default)
}
pub(super) unsafe fn alert_icon(flags: MESSAGEBOX_STYLE) -> HICON {
    let resource = match flags & MB_ICONMASK {
        MB_ICONERROR => IDI_ERROR,
        MB_ICONQUESTION => IDI_QUESTION,
        MB_ICONWARNING => IDI_WARNING,
        MB_ICONINFORMATION => IDI_INFORMATION,
        _ => return null_mut(),
    };
    LoadIconW(null_mut(), resource)
}
/// Height the body needs when wrapped to `width`, measured with the real font.
pub(super) unsafe fn wrapped_height(font: HFONT, body: &str, width: i32) -> i32 {
    let dc = GetDC(null_mut());
    if dc.is_null() {
        return 0;
    }
    let previous = SelectObject(dc, font as HGDIOBJ);
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: 0,
    };
    let mut text = wide(body);
    DrawTextW(
        dc,
        text.as_mut_ptr(),
        -1,
        &mut rect,
        DT_CALCRECT | DT_WORDBREAK | DT_EDITCONTROL | DT_NOPREFIX,
    );
    SelectObject(dc, previous);
    ReleaseDC(null_mut(), dc);
    rect.bottom
}
/// The tallest body an alert may have: 70% of the work area, less the space the
/// frame, the margins and the button row take.
pub(super) fn alert_body_cap(work_height: i32, chrome: i32) -> i32 {
    (work_height * 7 / 10 - chrome).max(1)
}
/// Work-area height of the monitor the alert will appear on (the owner's, else
/// the main window's, else the primary one).
pub(super) unsafe fn alert_work_height(owner: HWND) -> i32 {
    let anchor = if !owner.is_null() && IsWindow(owner) != 0 {
        owner
    } else {
        FindWindowW(wide(CLASS_MAIN).as_ptr(), null())
    };
    let monitor = if anchor.is_null() {
        MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
    } else {
        MonitorFromWindow(anchor, MONITOR_DEFAULTTOPRIMARY)
    };
    let mut info: MONITORINFO = zeroed();
    info.cbSize = size_of::<MONITORINFO>() as u32;
    if !monitor.is_null() && GetMonitorInfoW(monitor, &mut info) != 0 {
        info.rcWork.bottom - info.rcWork.top
    } else {
        768
    }
}
/// The window whose scheme an alert takes: its owner, or the application's main
/// window when it has none, so the alert still follows the setting.
unsafe fn alert_scheme_window(owner: HWND) -> HWND {
    if !owner.is_null() && IsWindow(owner) != 0 {
        owner
    } else {
        FindWindowW(wide(CLASS_MAIN).as_ptr(), null())
    }
}
/// The scheme of the window an alert belongs to.
pub(super) unsafe fn alert_is_dark(owner: HWND) -> bool {
    let window = alert_scheme_window(owner);
    !window.is_null() && scheme_dark(window)
}
/// The width of an alert button whose label is `extent` wide.
fn alert_button_width(extent: i32, dpi: u32, modern: bool) -> i32 {
    if modern {
        (extent + scale(32, dpi)).max(scale(96, dpi))
    } else {
        (extent + scale(28, dpi)).max(scale(80, dpi))
    }
}
/// The width of a button in `font`, the font the alert draws its buttons with at
/// `dpi`; the font exists before the window does, so the box can be sized for
/// its buttons.
pub(super) unsafe fn alert_measure_button(font: HFONT, dpi: u32, modern: bool, label: &str) -> i32 {
    let mut text = wide(label);
    let dc = GetDC(null_mut());
    if dc.is_null() {
        return alert_button_width(0, dpi, modern);
    }
    let previous = SelectObject(dc, font as HGDIOBJ);
    let mut size: SIZE = zeroed();
    GetTextExtentPoint32W(dc, text.as_mut_ptr(), text.len() as i32, &mut size);
    SelectObject(dc, previous);
    ReleaseDC(null_mut(), dc);
    alert_button_width(size.cx, dpi, modern)
}
/// The sizes an alert is laid out with at one DPI.
struct AlertMetrics {
    margin: i32,
    gap: i32,
    row: i32,
    /// The height under the body and the link: the button row and its margins, or
    /// Modern's command bar and the margin above it.
    bar: i32,
    icon_column: i32,
    text_width: i32,
    body_height: i32,
    scroll: bool,
    link_height: i32,
    client_width: i32,
    client_height: i32,
}

/// The font an alert draws its text and buttons with at `dpi`.
unsafe fn alert_font(dpi: u32, modern: bool) -> HFONT {
    if modern {
        ramp_font(dpi, BODY_PX, false)
    } else {
        make_font(dpi, 9, FW_NORMAL as i32)
    }
}

/// Measures an alert at `dpi` with `font`: the body wrapped to the text column,
/// the link under it and the row of `buttons`. Modern's buttons sit on a command
/// bar under the message. The body scrolls when it is taller than 70% of
/// `work_height`, unless `scroll` says which kind of body the alert already has.
#[allow(clippy::too_many_arguments)]
unsafe fn alert_metrics(
    font: HFONT,
    dpi: u32,
    modern: bool,
    body: &str,
    has_icon: bool,
    link: Option<&str>,
    buttons: &[&str],
    work_height: i32,
    scroll: Option<bool>,
) -> AlertMetrics {
    let (margin, row) = if modern {
        (scale(ADD_PAD, dpi), scale(ADD_FIELD, dpi))
    } else {
        (scale(12, dpi), scale(24, dpi))
    };
    let gap = scale(8, dpi);
    let bar = if modern {
        margin + scale(ADD_FOOTER, dpi)
    } else {
        gap + row + margin
    };
    let icon_size = scale(32, dpi);
    let icon_column = if has_icon { icon_size + gap } else { 0 };
    let buttons_width = buttons
        .iter()
        .map(|label| alert_measure_button(font, dpi, modern, label))
        .sum::<i32>()
        + gap * (buttons.len() as i32 - 1);
    let mut text_width = scale(340, dpi);
    if modern {
        // The message is as wide as the command bar needs for the buttons, so that
        // the longest labels fit between its paddings.
        text_width = text_width.max(buttons_width - icon_column);
    }
    let wrapped = wrapped_height(font, body, text_width).max(if has_icon { icon_size } else { 0 });
    let link_height = link.map_or(0, |label| wrapped_height(font, label, text_width));
    let link_block = if link_height > 0 {
        gap + link_height
    } else {
        0
    };
    // Caption, borders, the link and the button row come out of the space the body may take.
    let cap =
        alert_body_cap(work_height, margin + bar + scale(48, dpi) + link_block).max(icon_size);
    let scroll = scroll.unwrap_or(wrapped > cap);
    let body_height = wrapped.min(cap);
    let text_width = if scroll {
        text_width + GetSystemMetrics(SM_CXVSCROLL) + scale(8, dpi)
    } else {
        text_width
    };
    AlertMetrics {
        margin,
        gap,
        row,
        bar,
        icon_column,
        text_width,
        body_height,
        scroll,
        link_height,
        client_width: (text_width + icon_column).max(buttons_width) + 2 * margin,
        client_height: margin + body_height + link_block + bar,
    }
}

/// The window style an alert is created with.
const ALERT_STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;

pub(super) unsafe fn alert_layout(ui: &AlertUi) {
    let mut client: RECT = zeroed();
    if GetClientRect(ui.hwnd, &mut client) == 0 {
        return;
    }
    let icon_size = scale(32, ui.dpi);
    if !ui.icon_handle.is_null() {
        let top = ui.margin + (ui.body_height - icon_size) / 2;
        MoveWindow(
            ui.icon_handle,
            ui.margin,
            top.max(ui.margin),
            icon_size,
            icon_size,
            1,
        );
    }
    let link_block = if ui.link_height > 0 {
        ui.gap + ui.link_height
    } else {
        0
    };
    let body_height = (client.bottom - ui.margin - ui.bar - link_block).max(1);
    if !ui.body_handle.is_null() {
        MoveWindow(
            ui.body_handle,
            ui.margin + ui.icon_column,
            ui.margin,
            ui.text_width,
            body_height,
            1,
        );
    }
    if !ui.link_handle.is_null() {
        MoveWindow(
            ui.link_handle,
            ui.margin + ui.icon_column,
            ui.margin + body_height + ui.gap,
            ui.text_width,
            ui.link_height,
            1,
        );
    }
    // Buttons sit bottom-right, in MessageBoxW's order, one gap apart. A
    // Modern button's window reaches its focus ring past the face.
    let ring = if ui.modern {
        scale(FOCUS_MARGIN, ui.dpi)
    } else {
        0
    };
    let top = client.bottom - ui.margin - ui.row;
    let mut x = client.right - ui.margin;
    for button in ui.buttons.iter().rev() {
        let width = alert_measure_button(ui.font, ui.dpi, ui.modern, button.label);
        x -= width;
        MoveWindow(
            button.handle,
            x - ring,
            top - ring,
            width + 2 * ring,
            ui.row + 2 * ring,
            1,
        );
        x -= ui.gap;
    }
}
pub(super) unsafe fn alert_create(ui: &mut AlertUi) {
    // The static holds and draws the body, the way MessageBoxW's does; the
    // window paint only fills the surface.
    ui.body_handle = if ui.scroll {
        // An edit shows a line break only as CR LF.
        let text = ui.body.replace("\r\n", "\n").replace('\n', "\r\n");
        control(
            ui.hwnd,
            "EDIT",
            &text,
            WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | WS_VSCROLL
                | ES_MULTILINE as u32
                | ES_READONLY as u32
                | ES_AUTOVSCROLL as u32,
            // Modern's text lies flat on the card, like the report of Media tools.
            if ui.modern { 0 } else { WS_EX_CLIENTEDGE },
            ALERT_BODY_ID,
        )
    } else {
        control(
            ui.hwnd,
            "STATIC",
            &ui.body,
            // SS_LEFT: left aligned and word wrapped; the body carries file and queue names, so
            // an '&' in them is text, not a mnemonic.
            WS_CHILD | WS_VISIBLE | SS_NOPREFIX,
            0,
            ALERT_BODY_ID,
        )
    };
    apply_font(ui.body_handle, ui.font);
    if !ui.icon.is_null() {
        ui.icon_handle = control(
            ui.hwnd,
            "STATIC",
            "",
            WS_CHILD | WS_VISIBLE | 0x03, // SS_ICON; windows-sys does not export it
            0,
            0,
        );
        SendMessageW(ui.icon_handle, STM_SETICON, ui.icon as usize, 0);
    }
    if let Some(link) = &ui.link {
        // Created before the buttons, so Tab reaches it first, in reading order.
        ui.link_handle = control(
            ui.hwnd,
            "SysLink",
            &format!("<a>{}</a>", link.label),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            0,
            ALERT_LINK_ID,
        );
        apply_font(ui.link_handle, ui.font);
        if ui.dark || ui.modern {
            // The link then takes the colour the window answers WM_CTLCOLORSTATIC with:
            // its own blue is too dark for the dark surface, and Modern's link is in the
            // accent colour.
            let mut item: LITEM = zeroed();
            item.mask = LIF_ITEMINDEX | LIF_STATE;
            item.state = LIS_DEFAULTCOLORS;
            item.stateMask = LIS_DEFAULTCOLORS;
            SendMessageW(ui.link_handle, LM_SETITEM, 0, &item as *const _ as LPARAM);
        }
    }
    for index in 0..ui.buttons.len() {
        let (id, label) = (ui.buttons[index].id, ui.buttons[index].label);
        ui.buttons[index].handle = dialog_button(ui.hwnd, ui.font, label, id, id == ui.default);
    }
    alert_layout(ui);
}
pub(super) unsafe fn paint_alert(ui: &AlertUi, dc: HDC, client: &RECT) {
    if ui.modern {
        // The message on the card, the buttons on the command bar under it.
        let palette = main_palette(ui.hwnd);
        let bar = client.bottom - scale(ADD_FOOTER, ui.dpi);
        fill_colour(
            dc,
            &RECT {
                bottom: bar,
                ..*client
            },
            palette.card,
        );
        fill_colour(
            dc,
            &RECT {
                top: bar,
                ..*client
            },
            palette.base,
        );
        fill_colour(
            dc,
            &RECT {
                top: bar,
                bottom: bar + 1,
                ..*client
            },
            palette.stroke,
        );
        return;
    }
    FillRect(
        dc,
        client,
        if ui.dark {
            palette_brush(DARK_BACKGROUND)
        } else {
            GetSysColorBrush(COLOR_WINDOW)
        },
    );
    let font = SendMessageW(ui.hwnd, WM_GETFONT, 0, 0);
    let previous = if font == 0 {
        null_mut()
    } else {
        SelectObject(dc, font as HGDIOBJ)
    };
    if !previous.is_null() {
        SelectObject(dc, previous);
    }
}

/// The size of an alert whose client area is `width` by `height`, with the frame Windows gives it
/// at `dpi`.
pub(super) unsafe fn alert_window_size(
    width: i32,
    height: i32,
    ex_style: u32,
    dpi: u32,
) -> (i32, i32) {
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    AdjustWindowRectExForDpi(&mut frame, ALERT_STYLE, 0, ex_style, dpi);
    (frame.right - frame.left, frame.bottom - frame.top)
}

/// The alert moved to a monitor at `dpi`: the fonts and sizes of the new scale
/// first, then the window is given the size they need.
unsafe fn alert_dpi_changed(ui: &mut AlertUi, dpi: u32, suggested: &RECT) {
    let font = alert_font(dpi, ui.modern);
    let labels: Vec<&str> = ui.buttons.iter().map(|button| button.label).collect();
    let metrics = alert_metrics(
        font,
        dpi,
        ui.modern,
        &ui.body,
        !ui.icon.is_null(),
        ui.link.as_ref().map(|link| link.label.as_str()),
        &labels,
        alert_work_height(ui.hwnd),
        Some(ui.scroll),
    );
    let mut child = GetWindow(ui.hwnd, GW_CHILD);
    while !child.is_null() {
        apply_font(child, font);
        child = GetWindow(child, GW_HWNDNEXT);
    }
    DeleteObject(ui.font as HGDIOBJ);
    ui.font = font;
    ui.dpi = dpi;
    ui.margin = metrics.margin;
    ui.gap = metrics.gap;
    ui.row = metrics.row;
    ui.bar = metrics.bar;
    ui.icon_column = metrics.icon_column;
    ui.text_width = metrics.text_width;
    ui.body_height = metrics.body_height;
    ui.link_height = metrics.link_height;
    let (width, height) = alert_window_size(
        metrics.client_width,
        metrics.client_height,
        GetWindowLongPtrW(ui.hwnd, GWL_EXSTYLE) as u32,
        dpi,
    );
    SetWindowPos(
        ui.hwnd,
        null_mut(),
        suggested.left,
        suggested.top,
        width,
        height,
        SWP_NOZORDER | SWP_NOACTIVATE,
    );
    repaint_moved(ui.hwnd, || alert_layout(ui));
    // The command bar is painted at the bottom of the client area, so its place follows the height.
    InvalidateRect(ui.hwnd, null(), 1);
}

pub(super) unsafe extern "system" fn alert_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = &*(lparam as *const CREATESTRUCTW);
        let raw = create.lpCreateParams as *mut AlertUi;
        (*raw).hwnd = hwnd;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize);
    }
    let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AlertUi;
    if raw.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let ui = &mut *raw;
    match msg {
        WM_CREATE => {
            alert_create(ui);
            0
        }
        WM_ACTIVATE => {
            if loword(wparam) as u32 == WA_INACTIVE {
                keep_focus(hwnd, &ui.kept_focus);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETFOCUS => {
            pass_focus(hwnd, &ui.kept_focus, GetDlgItem(hwnd, ui.default));
            0
        }
        WM_DPICHANGED => {
            alert_dpi_changed(ui, loword(wparam) as u32, &*(lparam as *const RECT));
            0
        }
        WM_SETTINGCHANGE => {
            // Windows sends this to every window in no set order: the window the alert
            // takes its scheme from applies the new one first. That window can belong to
            // another thread (the update offer runs on its own), so the call is bounded.
            let window = alert_scheme_window(GetWindow(hwnd, GW_OWNER));
            if !window.is_null() {
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    SendMessageTimeoutW, SMTO_ABORTIFHUNG,
                };
                SendMessageTimeoutW(
                    window,
                    WM_SETTINGCHANGE,
                    wparam,
                    lparam,
                    SMTO_ABORTIFHUNG,
                    1000,
                    null_mut(),
                );
            }
            ui.dark = !window.is_null() && scheme_dark(window);
            apply_scheme(hwnd, ui.dark, || {
                if !ui.link_handle.is_null() && !ui.modern {
                    let mut item: LITEM = zeroed();
                    item.mask = LIF_ITEMINDEX | LIF_STATE;
                    item.state = if ui.dark { LIS_DEFAULTCOLORS } else { 0 };
                    item.stateMask = LIS_DEFAULTCOLORS;
                    SendMessageW(ui.link_handle, LM_SETITEM, 0, &item as *const _ as LPARAM);
                }
            });
            0
        }
        WM_ERASEBKGND | WM_PAINT | WM_PRINTCLIENT => {
            let mut rect: RECT = zeroed();
            GetClientRect(hwnd, &mut rect);
            if msg == WM_PAINT {
                let mut paint: PAINTSTRUCT = zeroed();
                let dc = BeginPaint(hwnd, &mut paint);
                paint_alert(ui, dc, &rect);
                EndPaint(hwnd, &paint);
                0
            } else {
                paint_alert(ui, wparam as HDC, &rect);
                LRESULT::from(msg == WM_ERASEBKGND)
            }
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLOREDIT if ui.modern => {
            let palette = main_palette(hwnd);
            let dc = wparam as HDC;
            SetTextColor(
                dc,
                alert_text_colour(&palette, lparam as HWND == ui.link_handle),
            );
            SetBkColor(dc, palette.card);
            if ui.card_brush.1.is_null() || ui.card_brush.0 != palette.card {
                if !ui.card_brush.1.is_null() {
                    DeleteObject(ui.card_brush.1 as HGDIOBJ);
                }
                ui.card_brush = (palette.card, CreateSolidBrush(palette.card));
            }
            ui.card_brush.1 as LRESULT
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLOREDIT => {
            SetTextColor(
                wparam as HDC,
                if !ui.dark {
                    GetSysColor(COLOR_WINDOWTEXT)
                } else if lparam as HWND == ui.link_handle {
                    DARK_LINK
                } else {
                    DARK_TEXT
                },
            );
            SetBkMode(wparam as HDC, TRANSPARENT as i32);
            if ui.dark {
                palette_brush(DARK_BACKGROUND) as LRESULT
            } else {
                GetSysColorBrush(COLOR_WINDOW) as LRESULT
            }
        }
        // The dialog manager asks which button Enter presses, and again to restore the
        // default when focus leaves the buttons. Answering from `ui.default` keeps that
        // answer fixed; the button style moves with focus and would answer in a circle.
        DM_GETDEFID => ((DC_HASDEFID << 16) | ui.default as u32) as LRESULT,
        WM_NOTIFY if ui.modern && (*(lparam as *const NMHDR)).code == NM_CUSTOMDRAW => {
            paint_alert_button(ui, &*(lparam as *const NMCUSTOMDRAW))
        }
        WM_NOTIFY => {
            let header = &*(lparam as *const NMHDR);
            if header.idFrom == ALERT_LINK_ID as usize
                && (header.code == NM_CLICK || header.code == NM_RETURN)
            {
                if let Some(link) = &ui.link {
                    if (link.open)(&link.target) {
                        // The page opens in front of the offer instead of behind a topmost box.
                        SetWindowPos(
                            hwnd,
                            HWND_NOTOPMOST,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    } else {
                        message(
                            hwnd,
                            link.failure.trim_start(),
                            crate::i18n::ui("SSDownload güncellemesi", "SSDownload update"),
                            MB_OK | MB_ICONWARNING,
                        );
                    }
                }
            }
            0
        }
        WM_COMMAND => {
            let id = loword(wparam) as i32;
            if ui.buttons.iter().any(|button| button.id == id) {
                ui.result = id;
                DestroyWindow(hwnd);
            } else if id == IDCANCEL {
                // IsDialogMessageW reports Escape this way when the alert has
                // no cancel button of its own.
                ui.result = ui.escape;
                DestroyWindow(hwnd);
            }
            0
        }
        WM_CLOSE => {
            ui.result = ui.escape;
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            // The window is freed by run_alert, which still needs the result.
            0
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
/// The text colour of a control on a Modern alert's card: the link colour for its
/// link, else the text colour.
fn alert_text_colour(palette: &MainPalette, link: bool) -> u32 {
    if link {
        unsafe { link_colour(palette) }
    } else {
        palette.text
    }
}
/// Paints a button of a Modern alert as a WinUI button, the default one in
/// the accent colour; any other custom draw is left to the control.
unsafe fn paint_alert_button(ui: &AlertUi, draw: &NMCUSTOMDRAW) -> LRESULT {
    let Some(button) = ui
        .buttons
        .iter()
        .find(|button| button.handle == draw.hdr.hwndFrom)
    else {
        return CDRF_DODEFAULT as LRESULT;
    };
    if draw.dwDrawStage != CDDS_PREPAINT {
        return CDRF_DODEFAULT as LRESULT;
    }
    let state = draw.uItemState;
    let disabled = state & CDIS_DISABLED != 0;
    let look = ButtonState {
        primary: button.id == ui.default,
        disabled,
        pressed: !disabled && state & CDIS_SELECTED != 0,
        hot: !disabled && state & CDIS_HOT != 0,
        focused: state & CDIS_FOCUS != 0
            && SendMessageW(button.handle, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEFOCUS == 0,
        underline: state & CDIS_SHOWKEYBOARDCUES != 0,
    };
    let label: Vec<u16> = text(button.handle).encode_utf16().collect();
    paint_button(
        draw.hdc,
        draw.rc,
        ui.dpi,
        &main_palette(ui.hwnd),
        ui.font,
        &label,
        None,
        look,
    );
    CDRF_SKIPDEFAULT as LRESULT
}
#[cfg(test)]
thread_local! {
    /// The DPI the alerts of this thread are made for, instead of their owner's:
    /// a test machine has one monitor at one scale.
    pub(super) static ALERT_DPI: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}
/// Themed, content-sized replacement for MessageBoxW. Returns None when the
/// window cannot be created, so the caller can fall back to the system box.
pub(super) unsafe fn run_alert(
    owner: HWND,
    body: &str,
    title: &str,
    flags: MESSAGEBOX_STYLE,
) -> Option<i32> {
    run_alert_buttons(owner, body, title, flags, None)
}
/// The themed alert with its own button captions: `buttons` lists `(result id, label)`
/// in display order; the button `flags` name with `MB_DEFBUTTON1..4` (the first one without
/// it) is the default and `IDCANCEL`, when listed, answers Escape.
pub(super) unsafe fn run_alert_buttons(
    owner: HWND,
    body: &str,
    title: &str,
    flags: MESSAGEBOX_STYLE,
    buttons: Option<&[(i32, &'static str)]>,
) -> Option<i32> {
    run_alert_linked(owner, body, title, flags, buttons, None)
}
/// `run_alert_buttons` with a link between the body and the buttons.
pub(super) unsafe fn run_alert_linked(
    owner: HWND,
    body: &str,
    title: &str,
    flags: MESSAGEBOX_STYLE,
    buttons: Option<&[(i32, &'static str)]>,
    link: Option<AlertLink>,
) -> Option<i32> {
    let (plan, default, escape) = match buttons {
        Some(custom) if !custom.is_empty() => {
            let default = custom[(((flags & MB_DEFMASK) >> 8) as usize).min(custom.len() - 1)].0;
            let escape = alert_escape(custom, default);
            (custom.to_vec(), default, escape)
        }
        _ => alert_plan(flags),
    };
    let icon = alert_icon(flags);
    let dark = alert_is_dark(owner);
    let dpi = if owner.is_null() {
        GetDpiForSystem()
    } else {
        GetDpiForWindow(owner)
    }
    .max(96);
    // A test lays the alert out for another scale; its frame stays the one of its monitor.
    let frame_dpi = dpi;
    #[cfg(test)]
    let dpi = ALERT_DPI.with(std::cell::Cell::get).unwrap_or(dpi);
    let modern = modern();
    let font = alert_font(dpi, modern);
    let labels: Vec<&str> = plan.iter().map(|(_, label)| *label).collect();
    let AlertMetrics {
        margin,
        gap,
        row,
        bar,
        icon_column,
        text_width,
        body_height,
        scroll,
        link_height,
        client_width,
        client_height,
    } = alert_metrics(
        font,
        dpi,
        modern,
        body,
        !icon.is_null(),
        link.as_ref().map(|link| link.label.as_str()),
        &labels,
        alert_work_height(owner),
        None,
    );
    let style = ALERT_STYLE;
    let ex_style = owned_layout(WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT);
    let (width, height) = alert_window_size(client_width, client_height, ex_style, frame_dpi);
    let buttons: Vec<AlertButton> = plan
        .iter()
        .map(|(id, label)| AlertButton {
            id: *id,
            label,
            handle: null_mut(),
        })
        .collect();
    let raw = Box::into_raw(Box::new(AlertUi {
        hwnd: null_mut(),
        font,
        body: body.to_string(),
        icon,
        icon_handle: null_mut(),
        body_handle: null_mut(),
        buttons,
        default,
        kept_focus: std::cell::Cell::new(null_mut()),
        escape,
        result: escape,
        dpi,
        margin,
        gap,
        row,
        bar,
        modern,
        card_brush: (0, null_mut()),
        icon_column,
        text_width,
        body_height,
        dark,
        scroll,
        link,
        link_handle: null_mut(),
        link_height,
    }));
    let hwnd = CreateWindowExW(
        ex_style,
        wide(CLASS_ALERT).as_ptr(),
        wide(title).as_ptr(),
        style,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        width,
        height,
        owner,
        null_mut(),
        GetModuleHandleW(null()),
        raw.cast(),
    );
    if hwnd.is_null() {
        // The box owns no window now, so the font it holds has no other owner to
        // delete it; the normal path deletes it after the loop.
        if !font.is_null() {
            DeleteObject(font as HGDIOBJ);
        }
        drop(Box::from_raw(raw));
        return None;
    }
    apply_scheme(hwnd, dark, || {});
    center_window(hwnd, owner);
    if flags & MB_TOPMOST != 0 {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
    // A dialog that has the owner disabled already keeps it.
    let owner_enabled = !owner.is_null() && EnableWindow(owner, 0) == 0;
    show_painted(hwnd);
    if flags & MB_SETFOREGROUND != 0 || owner.is_null() {
        SetForegroundWindow(hwnd);
    }
    let mut msg: MSG = zeroed();
    let mut repost_quit = false;
    while IsWindow(hwnd) != 0 {
        let got = GetMessageW(&mut msg, null_mut(), 0, 0);
        if got <= 0 {
            repost_quit = got == 0;
            break;
        }
        if !dialog_message(hwnd, &msg) {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    if IsWindow(hwnd) != 0 {
        // Invariant: a surviving HWND must be destroyed before its user data is freed
        // (WM_QUIT or pump failure leaves one here; the normal path destroys it itself).
        DestroyWindow(hwnd);
    }
    if owner_enabled {
        EnableWindow(owner, 1);
        SetForegroundWindow(owner);
    }
    if repost_quit {
        PostQuitMessage(0);
    }
    let result = (*raw).result;
    let font = (*raw).font;
    if !font.is_null() {
        DeleteObject(font as HGDIOBJ);
    }
    if !(*raw).card_brush.1.is_null() {
        DeleteObject((*raw).card_brush.1 as HGDIOBJ);
    }
    drop(Box::from_raw(raw));
    Some(result)
}
/// The app's own alerts, themed like every other dialog. The call sites keep
/// their MessageBox semantics and their i32 return contract; a box that cannot
/// be created falls back to the system implementation.
pub(super) unsafe fn message(owner: HWND, body: &str, title: &str, flags: MESSAGEBOX_STYLE) -> i32 {
    match run_alert(owner, body, title, flags) {
        Some(value) => value,
        None => MessageBoxW(owner, wide(body).as_ptr(), wide(title).as_ptr(), flags),
    }
}

#[cfg(test)]
mod tests {
    use super::{alert_body_cap, alert_escape, alert_text_colour};
    use crate::gui::native::fluent::{fluent_palette, AccentShades};
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDCANCEL, IDNO, IDOK, IDYES};

    #[test]
    fn a_modern_alert_s_link_is_in_the_accent_only_where_that_reads_on_its_card() {
        let accent = |colour| AccentShades {
            dark1: colour,
            light2: colour,
        };
        // A pale yellow accent on the light card, a deep navy on the dark one.
        let light = fluent_palette(false, accent(0x80f0ff));
        assert_eq!(alert_text_colour(&light, true), light.text);
        let dark = fluent_palette(true, accent(0x401010));
        assert_eq!(alert_text_colour(&dark, true), dark.text);
        // The accents that read are kept, and the rest of the text is never the accent.
        let light = fluent_palette(false, accent(0x401010));
        assert_eq!(alert_text_colour(&light, true), light.accent);
        assert_eq!(alert_text_colour(&light, false), light.text);
        let dark = fluent_palette(true, accent(0x80f0ff));
        assert_eq!(alert_text_colour(&dark, true), dark.accent);
        assert_eq!(alert_text_colour(&dark, false), dark.text);
    }

    #[test]
    fn body_cap_is_seventy_percent_of_the_work_area_minus_the_chrome() {
        assert_eq!(alert_body_cap(1000, 100), 600);
        // A tiny work area still leaves a usable (positive) height.
        assert_eq!(alert_body_cap(100, 500), 1);
    }

    #[test]
    fn escape_answers_cancel_when_the_alert_has_one() {
        let buttons = [(IDYES, "Yes"), (IDNO, "No"), (IDCANCEL, "Cancel")];
        assert_eq!(alert_escape(&buttons, IDYES), IDCANCEL);
    }

    #[test]
    fn escape_never_confirms_a_yes_no_question() {
        let buttons = [(IDYES, "Yes"), (IDNO, "No")];
        // Yes is the default button, yet a stray Escape or the close button must
        // not answer it.
        assert_eq!(alert_escape(&buttons, IDYES), IDNO);
    }

    #[test]
    fn escape_falls_back_to_the_default_button_otherwise() {
        assert_eq!(alert_escape(&[(IDOK, "OK")], IDOK), IDOK);
        let custom = [(IDOK, "OK"), (100, "Copy"), (101, "Notes")];
        assert_eq!(alert_escape(&custom, IDOK), IDOK);
    }
}
