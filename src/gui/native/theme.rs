//! Dark/light theming: painters for frames, lists, headers, menu strip, tabs, cards and progress bars.

use super::*;
use std::hash::{DefaultHasher, Hash, Hasher};

/// The theme the app paints with, read once from the settings at startup: a
/// change in Settings applies after a restart.
#[cfg(not(test))]
static MODERN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(not(test))]
pub(super) fn set_modern(on: bool) {
    MODERN.store(on, Ordering::Relaxed);
}
/// True for the Modern theme, false for Classic.
#[cfg(not(test))]
pub(super) fn modern() -> bool {
    MODERN.load(Ordering::Relaxed)
}
// Tests run on parallel threads, each building its own windows: a test that
// sets Modern sets it for its own thread only.
#[cfg(test)]
thread_local! {
    static MODERN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[cfg(test)]
pub(super) fn set_modern(on: bool) {
    MODERN.with(|modern| modern.set(on));
}
#[cfg(test)]
pub(super) fn modern() -> bool {
    MODERN.with(std::cell::Cell::get)
}

/// The window property `apply_scheme` stamps on the window that owns a
/// surface; painters read it instead of the settings snapshot, which arrives
/// after the first frame.
pub(super) fn dark_prop() -> *const u16 {
    static NAME: std::sync::LazyLock<Vec<u16>> =
        std::sync::LazyLock::new(|| wide("SSDownload.Dark"));
    NAME.as_ptr()
}
/// True when the applied scheme is dark for this window's root. Painting must
/// never depend on the snapshot: the first frame is painted before it lands.
pub(super) unsafe fn scheme_dark(hwnd: HWND) -> bool {
    let root = GetAncestor(hwnd, GA_ROOT);
    let root = if root.is_null() { hwnd } else { root };
    !GetPropW(root, dark_prop()).is_null()
}
/// Cached brush for one palette colour; the palette is closed, so the match is
/// the lookup and no brush is ever created twice.
pub(super) unsafe fn palette_brush(colour: u32) -> HBRUSH {
    static BACKGROUND: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| unsafe { CreateSolidBrush(DARK_BACKGROUND) as usize });
    static SURFACE: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| unsafe { CreateSolidBrush(DARK_SURFACE) as usize });
    static BORDER: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| unsafe { CreateSolidBrush(DARK_BORDER) as usize });
    static SELECTION: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| unsafe { CreateSolidBrush(DARK_SELECTION) as usize });
    /// The multi-selection fill, dimmed: only the focused row keeps the accent.
    static DIM_SELECTION: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| unsafe { CreateSolidBrush(DARK_SELECTION_DIM) as usize });
    static MUTED: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| unsafe { CreateSolidBrush(DARK_MUTED) as usize });
    static TEXT: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| unsafe { CreateSolidBrush(DARK_TEXT) as usize });
    static ACCENT: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| unsafe { CreateSolidBrush(DARK_ACCENT) as usize });
    static FIELD_BORDER: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| unsafe { CreateSolidBrush(DARK_FIELD_BORDER) as usize });
    match colour {
        DARK_SURFACE => *SURFACE as HBRUSH,
        DARK_BORDER => *BORDER as HBRUSH,
        DARK_SELECTION => *SELECTION as HBRUSH,
        DARK_SELECTION_DIM => *DIM_SELECTION as HBRUSH,
        DARK_BACKGROUND => *BACKGROUND as HBRUSH,
        DARK_MUTED => *MUTED as HBRUSH,
        DARK_TEXT => *TEXT as HBRUSH,
        DARK_ACCENT => *ACCENT as HBRUSH,
        DARK_FIELD_BORDER => *FIELD_BORDER as HBRUSH,
        _ => *BACKGROUND as HBRUSH,
    }
}
/// The dark surface brush shared by the window paint hook and the tab strip.
pub(super) unsafe fn dark_surface_brush() -> HBRUSH {
    palette_brush(DARK_BACKGROUND)
}
pub(super) unsafe fn dark_text_brush() -> HBRUSH {
    palette_brush(DARK_TEXT)
}
/// The window rectangle of a control, and how wide the edge around it is; `None` without an edge.
/// The edge is measured at the top: scroll bars take the room at the bottom and at one side.
unsafe fn control_edge(hwnd: HWND) -> Option<(RECT, i32)> {
    let mut window: RECT = zeroed();
    if GetWindowRect(hwnd, &mut window) == 0 {
        return None;
    }
    let mut origin = POINT { x: 0, y: 0 };
    ClientToScreen(hwnd, &mut origin);
    let edge = origin.y - window.top;
    (edge > 0).then_some((window, edge))
}
/// Answers a control's `WM_NCPAINT` for the region `update` (1 for all of it): the control paints
/// its scroll bars, and the edge around them takes the scheme's border colour.
unsafe fn paint_frame(hwnd: HWND, update: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some((window, edge)) = control_edge(hwnd) else {
        return call_previous(hwnd, WM_NCPAINT, update, lparam);
    };
    // The control does not get to the edge, so its light one never shows.
    let inside = inflate(window, -edge, -edge);
    let region = CreateRectRgnIndirect(&inside);
    if update > 1 {
        CombineRgn(region, region, update as HRGN, RGN_AND);
    }
    call_previous(hwnd, WM_NCPAINT, region as WPARAM, lparam);
    DeleteObject(region as HGDIOBJ);
    let dc = GetWindowDC(hwnd);
    if dc.is_null() {
        return 0;
    }
    let brush = palette_brush(DARK_FIELD_BORDER);
    let mut line = RECT {
        left: 0,
        top: 0,
        right: window.right - window.left,
        bottom: window.bottom - window.top,
    };
    for _ in 0..edge {
        FrameRect(dc, &line, brush);
        line = inflate(line, -1, -1);
    }
    ReleaseDC(hwnd, dc);
    0
}
/// Brushes and text colours the owner-drawn tab strip paints with. The strip
/// reuses the dialog surface so the page never shows a second background.
pub(super) struct TabPalette {
    pub(super) background: HBRUSH,
    pub(super) text: HBRUSH,
    pub(super) text_color: u32,
    pub(super) muted_color: u32,
}
pub(super) unsafe fn tab_palette(dark: bool) -> TabPalette {
    if dark {
        TabPalette {
            background: dark_surface_brush(),
            text: dark_text_brush(),
            text_color: 0xeeeeee,
            muted_color: 0x9a9a9a,
        }
    } else {
        TabPalette {
            background: GetSysColorBrush(COLOR_WINDOW),
            text: GetSysColorBrush(COLOR_WINDOWTEXT),
            text_color: GetSysColor(COLOR_WINDOWTEXT),
            muted_color: GetSysColor(COLOR_GRAYTEXT),
        }
    }
}
/// True when the dialog paints its surface dark.
pub(super) unsafe fn dialog_is_dark(dlg: &DialogUi) -> bool {
    settings_dark(&dlg.app.snapshot().settings)
}
/// Live brushes and colours for the wizard cards, indexed dark * 2 + selected.
pub(super) struct CardFace {
    pub(super) fill: usize,
    pub(super) pen: usize,
    pub(super) glyph: u32,
    pub(super) title: u32,
    pub(super) description: u32,
}
pub(super) static CARD_FACES: std::sync::LazyLock<[CardFace; 4]> = std::sync::LazyLock::new(|| {
    let make = |fill: u32, border: u32, glyph: u32, title: u32, description: u32| unsafe {
        CardFace {
            fill: CreateSolidBrush(fill) as usize,
            pen: CreatePen(PS_SOLID, 1, border) as usize,
            glyph,
            title,
            description,
        }
    };
    [
        // COLORREFs are BGR: the accent reads as RGB(15,108,189) in the light
        // cards and RGB(76,194,255) in the dark ones.
        make(0xffffff, 0x8a8a8a, 0xbd6c0f, 0x1b1b1b, 0x5a5a5a),
        make(0xf7f2f2, 0xbd6c0f, 0xbd6c0f, 0x101010, 0x444444),
        make(0x2b2b2b, 0x757575, 0xffc24c, 0xf0f0f0, 0xa8a8a8),
        make(0x332a1f, 0xffc24c, 0xffc24c, 0xffffff, 0xc8c8c8),
    ]
});
/// A wizard card's face in the system colours of high contrast. The caller deletes its brush and
/// its pen.
unsafe fn contrast_card_face(selected: bool) -> CardFace {
    let (fill, text) = if selected {
        (COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT)
    } else {
        (COLOR_WINDOW, COLOR_WINDOWTEXT)
    };
    let text = GetSysColor(text);
    CardFace {
        fill: CreateSolidBrush(GetSysColor(fill)) as usize,
        pen: CreatePen(PS_SOLID, 1, GetSysColor(COLOR_WINDOWTEXT)) as usize,
        glyph: text,
        title: text,
        description: text,
    }
}
/// Zero-terminated property names the cards keep their state under.
pub(super) fn card_prop(name: &str) -> *const u16 {
    static CARD_DARK: std::sync::LazyLock<Vec<u16>> =
        std::sync::LazyLock::new(|| wide("SSDownload.Dark"));
    static PREVIOUS: std::sync::LazyLock<Vec<u16>> =
        std::sync::LazyLock::new(|| wide("SSDownload.CardProc"));
    static TITLE_DPI: std::sync::LazyLock<Vec<u16>> =
        std::sync::LazyLock::new(|| wide("SSDownload.CardTitleFontDpi"));
    static DESCRIPTION_DPI: std::sync::LazyLock<Vec<u16>> =
        std::sync::LazyLock::new(|| wide("SSDownload.CardTextFontDpi"));
    static TITLE: std::sync::LazyLock<Vec<u16>> =
        std::sync::LazyLock::new(|| wide("SSDownload.CardTitleFont"));
    static DESCRIPTION: std::sync::LazyLock<Vec<u16>> =
        std::sync::LazyLock::new(|| wide("SSDownload.CardTextFont"));
    match name {
        "dark" => CARD_DARK.as_ptr(),
        "previous" => PREVIOUS.as_ptr(),
        "title-font" => TITLE.as_ptr(),
        "title-dpi" => TITLE_DPI.as_ptr(),
        "text-dpi" => DESCRIPTION_DPI.as_ptr(),
        _ => DESCRIPTION.as_ptr(),
    }
}
/// Creates a font from the first face the system really provides. The Classic
/// theme draws its cards with the application font.
pub(super) unsafe fn make_face_font(dpi: u32, points: i32, weight: i32, faces: &[&str]) -> HFONT {
    if !modern() {
        return make_font(dpi, points, weight);
    }
    face_font(
        -((points * dpi as i32) / 72),
        weight,
        CLEARTYPE_QUALITY,
        faces,
    )
    .unwrap_or_else(|| make_font(dpi, points, weight))
}
/// A font of `height` (CreateFontW units) in the first of `faces` that GDI
/// really provides; `None` when every face would be substituted.
pub(super) unsafe fn face_font(
    height: i32,
    weight: i32,
    quality: FONT_QUALITY,
    faces: &[&str],
) -> Option<HFONT> {
    for face in faces {
        let font = CreateFontW(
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
            quality as u32,
            (DEFAULT_PITCH | FF_DONTCARE) as u32,
            wide(face).as_ptr(),
        );
        if font.is_null() {
            continue;
        }
        let dc = GetDC(null_mut());
        let previous = SelectObject(dc, font as HGDIOBJ);
        let mut name = [0u16; 64];
        GetTextFaceW(dc, name.len() as i32, name.as_mut_ptr());
        // The count GetTextFaceW returns includes the terminating NUL.
        let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        SelectObject(dc, previous);
        ReleaseDC(null_mut(), dc);
        if String::from_utf16_lossy(&name[..len]).eq_ignore_ascii_case(face) {
            return Some(font);
        }
        DeleteObject(font as HGDIOBJ);
    }
    None
}
#[cfg(test)]
thread_local! {
    /// The scale the cards of a test's thread measure their text at, in place of
    /// their monitor's: a test machine has the monitors it has.
    pub(super) static CARD_DPI: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// The scale a card measures its text at: its monitor's.
unsafe fn card_dpi(card: HWND) -> u32 {
    #[cfg(test)]
    if let Some(dpi) = CARD_DPI.with(std::cell::Cell::get) {
        return dpi;
    }
    GetDpiForWindow(card).max(96)
}
/// A card font, created once per control and DPI and owned by that control.
pub(super) unsafe fn card_font(
    hwnd: HWND,
    prop: &str,
    points: i32,
    weight: i32,
    faces: &[&str],
) -> HFONT {
    let dpi = card_dpi(hwnd);
    // Each font records the DPI it was made for: the title and the description
    // are drawn one after the other, so a shared record would mark the second
    // one fresh as soon as the first was rebuilt.
    let dpi_prop = card_prop(if prop == "title-font" {
        "title-dpi"
    } else {
        "text-dpi"
    });
    let stored = GetPropW(hwnd, card_prop(prop)) as isize;
    if stored != 0 {
        if GetPropW(hwnd, dpi_prop) as usize == dpi as usize {
            return stored as HFONT;
        }
        // The window moved to another monitor: the cached font is stale.
        DeleteObject(stored as HGDIOBJ);
        RemovePropW(hwnd, card_prop(prop));
    }
    let font = make_face_font(dpi, points, weight, faces);
    SetPropW(hwnd, card_prop(prop), font as HANDLE);
    SetPropW(hwnd, dpi_prop, dpi as usize as HANDLE);
    font
}
/// Vector icon for a card: a play triangle, a folder, a music note, or a
/// window with square or rounded corners for the two themes. Icon
/// fonts are not used because a font that is missing or substituted renders the
/// private-use codepoint as a tofu box, which no size check can tell apart from
/// a real glyph.
pub(super) unsafe fn draw_card_glyph(dc: HDC, id: i32, origin: POINT, size: i32, colour: u32) {
    // A 16-unit grid. Straight edges land on whole pixels so they stay sharp;
    // only curves and slopes are smoothed.
    let unit = size as f32 / 16.0;
    let at = |value: f32| (value * unit).round();
    let edges =
        |left: f32, top: f32, right: f32, bottom: f32| [at(left), at(top), at(right), at(bottom)];
    let stroke = unit.round().max(1.0);
    let shapes = match id {
        // Folder: the tab, then the body.
        ID_WIZARD_FILE => vec![
            Shape::Rect(edges(1.0, 2.0, 7.0, 5.0), unit),
            Shape::Rect(edges(1.0, 4.0, 15.0, 14.0), unit),
        ],
        // Note: head, stem and flag.
        ID_WIZARD_AUDIO => vec![
            Shape::Ellipse([2.0 * unit, 9.0 * unit, 8.5 * unit, 14.0 * unit]),
            Shape::Rect(edges(7.0, 2.0, 8.5, 12.0), 0.0),
            Shape::Rect(edges(8.5, 2.0, 13.0, 4.0), 0.0),
        ],
        // A window outline: a filled title bar and square corners for Classic,
        // a title line and rounded corners for Modern.
        ID_WIZARD_CLASSIC => vec![
            Shape::Frame(edges(1.0, 2.0, 15.0, 14.0), 0.0, stroke),
            Shape::Rect(edges(1.0, 2.0, 15.0, 5.0), 0.0),
        ],
        ID_WIZARD_MODERN => {
            let frame = edges(1.0, 2.0, 15.0, 14.0);
            vec![
                Shape::Frame(frame, 3.0 * unit, stroke),
                Shape::Rect([frame[0], at(5.0), frame[2], at(5.0) + stroke], 0.0),
            ]
        }
        _ => vec![Shape::Triangle([
            (4.0 * unit, 2.5 * unit),
            (13.5 * unit, 8.0 * unit),
            (4.0 * unit, 13.5 * unit),
        ])],
    };
    paint_shapes(dc, origin.x, origin.y, size, &shapes, colour);
}
/// Splits a card's own caption into its title and its explanation, so the
/// window text automation reads stays the full sentence.
pub(super) fn card_text_parts(text: &str) -> (String, String) {
    match text.split_once(" - ") {
        Some((title, description)) => (title.to_string(), description.to_string()),
        None => (text.to_string(), String::new()),
    }
}
/// The points, weight and faces of a card's title or explanation font:
/// Modern's type ramp, or Classic's Segoe UI.
pub(super) fn card_font_spec(title: bool, modern: bool) -> (i32, i32, &'static [&'static str]) {
    let language = crate::i18n::language();
    match (title, modern) {
        (true, true) => (10, 600, ramp_faces(language, false)),
        (false, true) => (9, FW_NORMAL as i32, ramp_faces(language, true)),
        (true, false) => (9, 600, &["Segoe UI Semibold", "Segoe UI"]),
        (false, false) => (8, FW_NORMAL as i32, &["Segoe UI"]),
    }
}
pub(super) unsafe fn card_title_font(hwnd: HWND) -> HFONT {
    let (points, weight, faces) = card_font_spec(true, modern());
    card_font(hwnd, "title-font", points, weight, faces)
}
pub(super) unsafe fn card_text_font(hwnd: HWND) -> HFONT {
    let (points, weight, faces) = card_font_spec(false, modern());
    card_font(hwnd, "text-font", points, weight, faces)
}
/// Where a card `width` pixels wide puts its title and, below it, an
/// explanation `lines` lines tall: beside the glyph, from the top of the
/// face, so the titles of a row line up whatever their explanations' length.
/// Modern's face sits FOCUS_MARGIN inside the card and its title stops before
/// the mark at the end of its line; Classic's face sits inside a one-pixel
/// frame.
pub(super) fn card_text_areas(width: i32, dpi: u32, modern: bool, lines: i32) -> (RECT, RECT) {
    let s = |value: i32| scale(value, dpi);
    let (face, pad, mark) = if modern {
        (s(FOCUS_MARGIN), s(12), s(16) + s(8))
    } else {
        (1, s(10), 0)
    };
    let left = face + pad + s(20) + pad;
    let right = width - face - pad;
    let top = if modern { face } else { 0 } + s(CARD_PAD);
    let title = RECT {
        left,
        top,
        right: right - mark,
        bottom: top + s(CARD_TITLE),
    };
    let text = RECT {
        left,
        top: title.bottom,
        right,
        bottom: title.bottom + lines * s(CARD_LINE),
    };
    (title, text)
}
/// How many lines `card`'s explanation wraps to on a card `width` pixels
/// wide.
pub(super) unsafe fn card_text_lines(card: HWND, width: i32) -> i32 {
    let dpi = card_dpi(card);
    let (_, area) = card_text_areas(width, dpi, modern(), 1);
    let (_, text) = card_text_parts(&super::text(card));
    let mut text: Vec<u16> = text.encode_utf16().collect();
    let dc = GetDC(card);
    let previous = SelectObject(dc, card_text_font(card) as HGDIOBJ);
    let mut needed = RECT {
        right: area.right - area.left,
        ..zeroed()
    };
    draw_text(dc, &mut text, &mut needed, CARD_TEXT_FORMAT | DT_CALCRECT);
    SelectObject(dc, previous);
    ReleaseDC(card, dc);
    let line = scale(CARD_LINE, dpi);
    ((needed.bottom + line - 1) / line).max(1)
}
/// A card's title stays on one line and its explanation wraps; neither is
/// shortened.
pub(super) const CARD_TITLE_FORMAT: u32 = DT_LEFT | DT_TOP | DT_SINGLELINE | DT_NOPREFIX;
pub(super) const CARD_TEXT_FORMAT: u32 = DT_LEFT | DT_TOP | DT_WORDBREAK | DT_NOPREFIX;
pub(super) unsafe fn draw_card(hwnd: HWND, dc: HDC) {
    if modern() {
        paint_choice_card(hwnd, dc);
        return;
    }
    let mut rect: RECT = zeroed();
    GetClientRect(hwnd, &mut rect);
    let dpi = GetDpiForWindow(hwnd).max(96);
    let dark = !GetPropW(GetAncestor(hwnd, GA_ROOT), card_prop("dark")).is_null();
    let selected = SendMessageW(hwnd, BM_GETCHECK, 0, 0) as u32 == BST_CHECKED;
    let contrast = high_contrast().then(|| contrast_card_face(selected));
    let face = match &contrast {
        Some(face) => face,
        None => &CARD_FACES[(usize::from(dark) * 2 + usize::from(selected)).min(3)],
    };
    let padded = RECT {
        left: rect.left + 1,
        top: rect.top + 1,
        right: rect.right - 1,
        bottom: rect.bottom - 1,
    };
    let fill = SelectObject(dc, face.fill as HGDIOBJ);
    let pen = SelectObject(dc, face.pen as HGDIOBJ);
    RoundRect(
        dc,
        padded.left,
        padded.top,
        padded.right,
        padded.bottom,
        scale(10, dpi),
        scale(10, dpi),
    );
    SelectObject(dc, pen);
    SelectObject(dc, fill);
    if let Some(face) = &contrast {
        DeleteObject(face.pen as HGDIOBJ);
        DeleteObject(face.fill as HGDIOBJ);
    }
    SetBkMode(dc, TRANSPARENT as i32);
    // The glyph at the start of the title's line, then the title over the
    // explanation.
    let (title, description) = card_text_parts(&super::text(hwnd));
    let lines = card_text_lines(hwnd, rect.right);
    let (mut title_area, mut description_area) = card_text_areas(rect.right, dpi, false, lines);
    let glyph_size = scale(20, dpi);
    draw_card_glyph(
        dc,
        GetDlgCtrlID(hwnd),
        POINT {
            x: padded.left + scale(10, dpi),
            y: title_area.top + (scale(CARD_TITLE, dpi) - glyph_size) / 2,
        },
        glyph_size,
        face.glyph,
    );
    let previous = SelectObject(dc, card_title_font(hwnd) as HGDIOBJ);
    SetTextColor(dc, face.title);
    let mut title: Vec<u16> = title.encode_utf16().collect();
    draw_text(dc, &mut title, &mut title_area, CARD_TITLE_FORMAT);
    SelectObject(dc, card_text_font(hwnd) as HGDIOBJ);
    SetTextColor(dc, face.description);
    let mut description: Vec<u16> = description.encode_utf16().collect();
    draw_text(
        dc,
        &mut description,
        &mut description_area,
        CARD_TEXT_FORMAT,
    );
    SelectObject(dc, previous);
    if GetFocus() == hwnd {
        let mut focus = padded;
        focus.left += scale(3, dpi);
        focus.top += scale(3, dpi);
        focus.right -= scale(3, dpi);
        focus.bottom -= scale(3, dpi);
        DrawFocusRect(dc, &focus);
    }
}
/// Cards are real check boxes, so BM_GETCHECK, BM_CLICK and Space keep working;
/// only their painting is taken over.
pub(super) unsafe extern "system" fn card_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            draw_card(hwnd, dc);
            EndPaint(hwnd, &ps);
            return 0;
        }
        WM_PRINTCLIENT => {
            draw_card(hwnd, wparam as HDC);
            return 0;
        }
        WM_ERASEBKGND => return 1,
        WM_NCDESTROY => {
            for prop in ["title-font", "text-font"] {
                let font = RemovePropW(hwnd, card_prop(prop)) as isize;
                if font != 0 {
                    DeleteObject(font as HGDIOBJ);
                }
            }
            RemovePropW(hwnd, card_prop("title-dpi"));
            RemovePropW(hwnd, card_prop("text-dpi"));
            // The button class frees its own state on this message, so it still
            // has to reach the original proc.
            let previous = RemovePropW(hwnd, card_prop("previous")) as isize;
            if previous == 0 {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
                std::mem::transmute(previous);
            return CallWindowProcW(Some(proc), hwnd, msg, wparam, lparam);
        }
        _ => {}
    }
    let previous = GetPropW(hwnd, card_prop("previous")) as isize;
    if previous == 0 {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
        std::mem::transmute(previous);
    CallWindowProcW(Some(proc), hwnd, msg, wparam, lparam)
}
/// Turns a caption row into a selectable icon card while keeping the check box
/// messages automation depends on.
pub(super) unsafe fn dialog_card(parent: HWND, font: HFONT, label: &str, id: i32) -> HWND {
    let h = control(
        parent,
        "BUTTON",
        label,
        WS_CHILD
            | WS_VISIBLE
            | WS_TABSTOP
            | BS_AUTOCHECKBOX as u32
            | BS_PUSHLIKE as u32
            | BS_MULTILINE as u32,
        0,
        id,
    );
    apply_font(h, font);
    let previous = SetWindowLongPtrW(h, GWLP_WNDPROC, card_proc as *const () as isize);
    SetPropW(h, card_prop("previous"), previous as HANDLE);
    h
}
pub(super) unsafe fn tab_title(tabs: HWND, index: i32) -> [u16; 64] {
    let mut buffer = [0u16; 64];
    let mut item: TCITEMW = zeroed();
    item.mask = TCIF_TEXT;
    item.pszText = buffer.as_mut_ptr();
    item.cchTextMax = buffer.len() as i32;
    SendMessageW(
        tabs,
        TCM_GETITEMW,
        index as usize,
        &mut item as *mut _ as isize,
    );
    buffer
}
pub(super) unsafe fn measure_tab_item(dlg: &DialogUi, item: *mut MEASUREITEMSTRUCT) -> bool {
    // Modern's tabs follow their labels (`size_selector_tabs`).
    if (*item).CtlID != S_TABS as u32 || modern() {
        return false;
    }
    (*item).itemWidth = scale(120, dlg.dpi) as u32;
    (*item).itemHeight = scale(30, dlg.dpi) as u32;
    true
}
/// The previous proc of a subclassed control, kept in a window property so the
/// chain survives everything the control does afterwards.
pub(super) fn subclass_prop() -> *const u16 {
    static NAME: std::sync::LazyLock<Vec<u16>> =
        std::sync::LazyLock::new(|| wide("SSDownload.PreviousProc"));
    NAME.as_ptr()
}
/// Hooks one control's window proc. Returns false when the control is gone.
/// Idempotent: re-applying the scheme must not stack a second hook.
pub(super) unsafe fn subclass(
    hwnd: HWND,
    proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
) -> bool {
    if hwnd.is_null() || IsWindow(hwnd) == 0 {
        return false;
    }
    if !GetPropW(hwnd, subclass_prop()).is_null() {
        return true;
    }
    let previous = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, proc as *const () as isize);
    if previous == 0 {
        return false;
    }
    SetPropW(hwnd, subclass_prop(), previous as HANDLE);
    true
}
/// Draws a control's client-edge frame in the scheme's border colour. The theme
/// keeps those frames light in dark mode and there is no message to recolour
/// them, so the non-client area is painted here instead.
pub(super) unsafe extern "system" fn frame_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCPAINT && scheme_dark(hwnd) {
        return paint_frame(hwnd, wparam, lparam);
    }
    call_previous(hwnd, msg, wparam, lparam)
}
pub(super) unsafe fn call_previous(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let previous = GetPropW(hwnd, subclass_prop()) as isize;
    if previous == 0 {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
        std::mem::transmute(previous);
    CallWindowProcW(Some(proc), hwnd, msg, wparam, lparam)
}
/// Offscreen GDI memory DC for flicker-free painting of `rect` onto `target`.
/// Restores the prior bitmap and deletes owned GDI handles on drop, falling
/// back to painting directly onto `target` when GDI allocation fails.
pub(super) struct PaintBuffer {
    target: HDC,
    memory: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    rect: RECT,
}

impl PaintBuffer {
    pub(super) unsafe fn new(target: HDC, rect: RECT) -> Self {
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if target.is_null() || width <= 0 || height <= 0 {
            return Self {
                target,
                memory: null_mut(),
                bitmap: null_mut(),
                previous: null_mut(),
                rect,
            };
        }
        let memory = CreateCompatibleDC(target);
        if memory.is_null() {
            return Self {
                target,
                memory: null_mut(),
                bitmap: null_mut(),
                previous: null_mut(),
                rect,
            };
        }
        let bitmap = CreateCompatibleBitmap(target, width, height);
        if bitmap.is_null() {
            DeleteDC(memory);
            return Self {
                target,
                memory: null_mut(),
                bitmap: null_mut(),
                previous: null_mut(),
                rect,
            };
        }
        let previous = SelectObject(memory, bitmap as HGDIOBJ);
        let layout = GetLayout(target);
        if layout != GDI_ERROR as u32 && layout != 0 {
            SetLayout(memory, layout);
        }
        if rect.left != 0 || rect.top != 0 {
            SetWindowOrgEx(memory, rect.left, rect.top, null_mut());
        }
        Self {
            target,
            memory,
            bitmap,
            previous,
            rect,
        }
    }

    pub(super) fn dc(&self) -> HDC {
        if self.memory.is_null() {
            self.target
        } else {
            self.memory
        }
    }
}

impl Drop for PaintBuffer {
    fn drop(&mut self) {
        if self.memory.is_null() {
            return;
        }
        unsafe {
            let width = self.rect.right - self.rect.left;
            let height = self.rect.bottom - self.rect.top;
            BitBlt(
                self.target,
                self.rect.left,
                self.rect.top,
                width,
                height,
                self.memory,
                self.rect.left,
                self.rect.top,
                SRCCOPY,
            );
            SelectObject(self.memory, self.previous);
            DeleteObject(self.bitmap as HGDIOBJ);
            DeleteDC(self.memory);
        }
    }
}

/// Calls `call_previous` while suppressing direct native painting to the screen
/// DC when a visible custom-painted control owns its face.
pub(super) unsafe fn call_previous_quiet(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if IsWindowVisible(hwnd) == 0 {
        return call_previous(hwnd, msg, wparam, lparam);
    }
    call_previous(hwnd, WM_SETREDRAW, 0, 0);
    let result = call_previous(hwnd, msg, wparam, lparam);
    call_previous(hwnd, WM_SETREDRAW, 1, 0);
    result
}

/// Paints the header cells: comctl32 keeps the themed header light even with
/// the dark subtheme applied, and it answers the list's custom draw itself, so
/// the whole client area is painted here.
pub(super) unsafe fn paint_header_classic(hwnd: HWND, dc: HDC) {
    let mut client: RECT = zeroed();
    if GetClientRect(hwnd, &mut client) == 0 {
        return;
    }
    let buffer = PaintBuffer::new(dc, client);
    let dc = buffer.dc();
    let dpi = GetDpiForWindow(hwnd).max(96);
    FillRect(dc, &client, palette_brush(DARK_BACKGROUND));
    let font = SendMessageW(hwnd, WM_GETFONT, 0, 0);
    let previous = if font == 0 {
        null_mut()
    } else {
        SelectObject(dc, font as HGDIOBJ)
    };
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, DARK_TEXT);
    for index in 0..SendMessageW(hwnd, HDM_GETITEMCOUNT, 0, 0) as i32 {
        let mut rect: RECT = zeroed();
        if SendMessageW(
            hwnd,
            HDM_GETITEMRECT,
            index as usize,
            &mut rect as *mut _ as isize,
        ) == 0
        {
            continue;
        }
        let mut title = [0u16; 128];
        let mut item: HDITEMW = zeroed();
        item.mask = HDI_TEXT;
        item.pszText = title.as_mut_ptr();
        item.cchTextMax = title.len() as i32;
        SendMessageW(
            hwnd,
            HDM_GETITEMW,
            index as usize,
            &mut item as *mut _ as isize,
        );
        let mut text = rect;
        text.left += scale(8, dpi);
        text.right -= scale(4, dpi);
        DrawTextW(
            dc,
            title.as_mut_ptr(),
            -1,
            &mut text,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        let divider = RECT {
            left: rect.right - 1,
            top: rect.top + scale(3, dpi),
            right: rect.right,
            bottom: rect.bottom - scale(3, dpi),
        };
        FillRect(dc, &divider, palette_brush(DARK_BORDER));
    }
    if !previous.is_null() {
        SelectObject(dc, previous);
    }
    // The header's bottom edge is what separates it from the rows.
    let edge = RECT {
        left: client.left,
        top: client.bottom - 1,
        right: client.right,
        bottom: client.bottom,
    };
    FillRect(dc, &edge, palette_brush(DARK_BORDER));
}
pub(super) unsafe extern "system" fn header_proc_classic(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if scheme_dark(hwnd) {
        match msg {
            WM_PAINT => {
                let mut paint: PAINTSTRUCT = zeroed();
                let dc = BeginPaint(hwnd, &mut paint);
                paint_header_classic(hwnd, dc);
                EndPaint(hwnd, &paint);
                return 0;
            }
            WM_PRINTCLIENT => {
                paint_header_classic(hwnd, wparam as HDC);
                return 0;
            }
            WM_PRINT if lparam as u32 & PRF_CLIENT as u32 != 0 => {
                paint_header_classic(hwnd, wparam as HDC);
                return 0;
            }
            WM_ERASEBKGND => return 1,
            WM_MOUSEMOVE if GetCapture() != hwnd => return 0,
            WM_MOUSELEAVE => return 0,
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_CAPTURECHANGED => {
                let result = call_previous_quiet(hwnd, msg, wparam, lparam);
                InvalidateRect(hwnd, null(), 0);
                return result;
            }
            _ => {}
        }
    }
    call_previous(hwnd, msg, wparam, lparam)
}
/// Paints the header cells flat on the card: comctl32 keeps the themed header
/// light even with the dark subtheme applied, and it answers the list's custom
/// draw itself, so the whole client area is painted here.
pub(super) unsafe fn paint_header(hwnd: HWND, dc: HDC) {
    if !modern() {
        return paint_header_classic(hwnd, dc);
    }
    let mut client: RECT = zeroed();
    if GetClientRect(hwnd, &mut client) == 0 {
        return;
    }
    let buffer = PaintBuffer::new(dc, client);
    let dc = buffer.dc();
    let dpi = GetDpiForWindow(hwnd).max(96);
    let palette = main_palette(hwnd);
    fill_colour(dc, &client, palette.card);
    // SubtleFillColorSecondary and Tertiary on the card: hovered and pressed.
    let dark = scheme_dark(hwnd);
    let hot = header_state(hwnd, header_hot_prop());
    let pressed = header_state(hwnd, header_pressed_prop());
    let font = SendMessageW(hwnd, WM_GETFONT, 0, 0);
    let previous = if font == 0 {
        null_mut()
    } else {
        SelectObject(dc, font as HGDIOBJ)
    };
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, palette.secondary);
    // The sort direction is a 12 epx chevron at the sorted column's right end.
    let chevrons = icon_font_px(dpi, 12);
    let chevron_w = scale(20, dpi);
    for index in 0..SendMessageW(hwnd, HDM_GETITEMCOUNT, 0, 0) as i32 {
        let mut rect: RECT = zeroed();
        if SendMessageW(
            hwnd,
            HDM_GETITEMRECT,
            index as usize,
            &mut rect as *mut _ as isize,
        ) == 0
        {
            continue;
        }
        let mut title = [0u16; 128];
        let mut item: HDITEMW = zeroed();
        item.mask = HDI_TEXT | HDI_FORMAT;
        item.pszText = title.as_mut_ptr();
        item.cchTextMax = title.len() as i32;
        SendMessageW(
            hwnd,
            HDM_GETITEMW,
            index as usize,
            &mut item as *mut _ as isize,
        );
        let state = if pressed == Some(index) {
            Some(if dark { 0x0affffff } else { 0x06000000 })
        } else if hot == Some(index) && pressed.is_none() {
            Some(if dark { 0x0fffffff } else { 0x09000000 })
        } else {
            None
        };
        if let Some(fill) = state {
            fill_colour(dc, &rect, over(fill, palette.card));
        }
        let mut text = rect;
        // The first column's title starts over the names, past their glyph slot.
        text.left += scale(if index == 0 { 8 + 16 + 8 } else { 8 }, dpi);
        text.right -= scale(4, dpi);
        let chevron = if item.fmt & HDF_SORTUP != 0 {
            Some(0xe70eu16)
        } else if item.fmt & HDF_SORTDOWN != 0 {
            Some(0xe70d)
        } else {
            None
        };
        if let (Some(code), false) = (chevron, chevrons.is_null()) {
            let mut mark = RECT {
                left: text.right - chevron_w,
                ..text
            };
            text.right = mark.left;
            let font = SelectObject(dc, chevrons as HGDIOBJ);
            DrawTextW(
                dc,
                &code,
                1,
                &mut mark,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            SelectObject(dc, font);
        }
        DrawTextW(
            dc,
            title.as_mut_ptr(),
            -1,
            &mut text,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        let divider = RECT {
            left: rect.right - 1,
            top: rect.top + scale(8, dpi),
            right: rect.right,
            bottom: rect.bottom - scale(8, dpi),
        };
        fill_colour(dc, &divider, palette.stroke);
    }
    if !previous.is_null() {
        SelectObject(dc, previous);
    }
    if !chevrons.is_null() {
        DeleteObject(chevrons as HGDIOBJ);
    }
    // The header's bottom edge is what separates it from the rows.
    let edge = RECT {
        left: client.left,
        top: client.bottom - 1,
        right: client.right,
        bottom: client.bottom,
    };
    fill_colour(dc, &edge, palette.stroke);
}
fn header_hot_prop() -> *const u16 {
    static NAME: std::sync::LazyLock<Vec<u16>> =
        std::sync::LazyLock::new(|| wide("SSDownload.HeaderHot"));
    NAME.as_ptr()
}
fn header_pressed_prop() -> *const u16 {
    static NAME: std::sync::LazyLock<Vec<u16>> =
        std::sync::LazyLock::new(|| wide("SSDownload.HeaderPressed"));
    NAME.as_ptr()
}
/// The header item a state property names; it stores the index plus one.
unsafe fn header_state(hwnd: HWND, prop: *const u16) -> Option<i32> {
    let value = GetPropW(hwnd, prop) as isize;
    (value > 0).then(|| value as i32 - 1)
}
unsafe fn set_header_state(hwnd: HWND, prop: *const u16, index: Option<i32>) {
    if header_state(hwnd, prop) == index {
        return;
    }
    if let Some(index) = index {
        SetPropW(hwnd, prop, (index as isize + 1) as HANDLE);
    } else {
        RemovePropW(hwnd, prop);
    }
    InvalidateRect(hwnd, null(), 0);
}
/// The item under a client point of the header, not counting its dividers.
unsafe fn header_item_at(hwnd: HWND, lparam: LPARAM) -> Option<i32> {
    let mut hit: HDHITTESTINFO = zeroed();
    hit.pt = POINT {
        x: loword(lparam as usize) as i16 as i32,
        y: hiword(lparam as usize) as i16 as i32,
    };
    let index = SendMessageW(hwnd, HDM_HITTEST, 0, &mut hit as *mut _ as isize) as i32;
    (index >= 0 && hit.flags & HHT_ONHEADER != 0).then_some(index)
}
pub(super) unsafe extern "system" fn header_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if !modern() {
        return header_proc_classic(hwnd, msg, wparam, lparam);
    }
    let custom_face = !high_contrast();
    match msg {
        WM_MOUSEMOVE => {
            // While not captured, comctl32 only uses WM_MOUSEMOVE to paint its
            // native hot-track chrome; skip it when custom paint owns the face.
            let result = if custom_face && GetCapture() != hwnd {
                0
            } else if custom_face {
                let result = call_previous_quiet(hwnd, msg, wparam, lparam);
                InvalidateRect(hwnd, null(), 0);
                result
            } else {
                call_previous(hwnd, msg, wparam, lparam)
            };
            if header_state(hwnd, header_hot_prop()).is_none() {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut track);
            }
            set_header_state(hwnd, header_hot_prop(), header_item_at(hwnd, lparam));
            return result;
        }
        WM_MOUSELEAVE => {
            let result = if custom_face {
                0
            } else {
                call_previous(hwnd, msg, wparam, lparam)
            };
            set_header_state(hwnd, header_hot_prop(), None);
            return result;
        }
        WM_LBUTTONDOWN => {
            let result = if custom_face {
                let result = call_previous_quiet(hwnd, msg, wparam, lparam);
                InvalidateRect(hwnd, null(), 0);
                result
            } else {
                call_previous(hwnd, msg, wparam, lparam)
            };
            set_header_state(hwnd, header_pressed_prop(), header_item_at(hwnd, lparam));
            return result;
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => {
            let result = if custom_face {
                let result = call_previous_quiet(hwnd, msg, wparam, lparam);
                InvalidateRect(hwnd, null(), 0);
                result
            } else {
                call_previous(hwnd, msg, wparam, lparam)
            };
            set_header_state(hwnd, header_pressed_prop(), None);
            return result;
        }
        WM_NCDESTROY => {
            RemovePropW(hwnd, header_hot_prop());
            RemovePropW(hwnd, header_pressed_prop());
        }
        _ => {}
    }
    if msg == HDM_LAYOUT {
        // A 32 epx header, the height of a Fluent list header.
        let result = call_previous(hwnd, msg, wparam, lparam);
        let layout = &*(lparam as *const HDLAYOUT);
        if !layout.prc.is_null() && !layout.pwpos.is_null() {
            let wanted = scale(32, GetDpiForWindow(hwnd).max(96));
            (*layout.prc).top += wanted - (*layout.pwpos).cy;
            (*layout.pwpos).cy = wanted;
        }
        return result;
    }
    if custom_face {
        match msg {
            WM_PAINT => {
                let mut paint: PAINTSTRUCT = zeroed();
                let dc = BeginPaint(hwnd, &mut paint);
                paint_header(hwnd, dc);
                EndPaint(hwnd, &paint);
                return 0;
            }
            WM_PRINTCLIENT => {
                paint_header(hwnd, wparam as HDC);
                return 0;
            }
            WM_PRINT if lparam as u32 & PRF_CLIENT as u32 != 0 => {
                paint_header(hwnd, wparam as HDC);
                return 0;
            }
            WM_ERASEBKGND => return 1,
            _ => {}
        }
    }
    call_previous(hwnd, msg, wparam, lparam)
}
/// One dotted hint around the focused row. DrawFocusRect inverts to white on a
/// dark surface, which the palette forbids, so the dots are drawn by hand.
pub(super) unsafe fn draw_dotted(dc: HDC, rect: &RECT, colour: u32) {
    let brush = palette_brush(colour);
    let mut x = rect.left;
    while x < rect.right {
        let top = RECT {
            left: x,
            top: rect.top,
            right: x + 1,
            bottom: rect.top + 1,
        };
        let bottom = RECT {
            left: x,
            top: rect.bottom - 1,
            right: x + 1,
            bottom: rect.bottom,
        };
        FillRect(dc, &top, brush);
        FillRect(dc, &bottom, brush);
        x += 2;
    }
    let mut y = rect.top;
    while y < rect.bottom {
        let top = RECT {
            left: rect.left,
            top: y,
            right: rect.left + 1,
            bottom: y + 1,
        };
        let bottom = RECT {
            left: rect.right - 1,
            top: y,
            right: rect.right,
            bottom: y + 1,
        };
        FillRect(dc, &top, brush);
        FillRect(dc, &bottom, brush);
        y += 2;
    }
}
/// One cell of one dark row: background, selection, text, our own grid lines
/// and the focus hint. The list keeps its themed cells light even under the
/// dark subtheme, so the list answers its own custom draw here.
pub(super) unsafe fn paint_list_cell(ui: &MainUi, draw: &NMLVCUSTOMDRAW) {
    let list = draw.nmcd.hdr.hwndFrom;
    let dc = draw.nmcd.hdc;
    let mut rect = draw.nmcd.rc;
    if draw.iSubItem == 0 {
        // The first cell comes without the margin at the row's start, which the list has filled in
        // the system's colours.
        let mut row = RECT {
            left: LVIR_BOUNDS as i32,
            ..zeroed()
        };
        SendMessageW(
            list,
            LVM_GETITEMRECT,
            draw.nmcd.dwItemSpec,
            &mut row as *mut _ as LPARAM,
        );
        rect.left = row.left;
    }
    // A list that always shows its selection reports `CDIS_SELECTED` for every row.
    let selected = SendMessageW(
        list,
        LVM_GETITEMSTATE,
        draw.nmcd.dwItemSpec,
        LVIS_SELECTED as LPARAM,
    ) != 0;
    let focused = draw.nmcd.uItemState & CDIS_FOCUS != 0;
    FillRect(
        dc,
        &rect,
        palette_brush(if selected && focused {
            DARK_SELECTION
        } else if selected {
            DARK_SELECTION_DIM
        } else {
            DARK_BACKGROUND
        }),
    );
    let mut text = [0u16; 512];
    let mut item: LVITEMW = zeroed();
    item.iSubItem = draw.iSubItem;
    item.pszText = text.as_mut_ptr();
    item.cchTextMax = text.len() as i32;
    SendMessageW(
        list,
        LVM_GETITEMTEXTW,
        draw.nmcd.dwItemSpec,
        &mut item as *mut _ as isize,
    );
    let length = text
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(text.len()) as i32;
    let font = SendMessageW(list, WM_GETFONT, 0, 0);
    let previous = if font == 0 {
        null_mut()
    } else {
        SelectObject(dc, font as HGDIOBJ)
    };
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(
        dc,
        if selected {
            DARK_TEXT
        } else if draw.iSubItem == 5 {
            // The location column is reference text, not a reading column.
            DARK_MUTED
        } else {
            DARK_TEXT
        },
    );
    let mut area = rect;
    area.left = draw.nmcd.rc.left + scale(6, ui.dpi);
    area.right -= scale(3, ui.dpi);
    DrawTextW(
        dc,
        text.as_mut_ptr(),
        length,
        &mut area,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    if draw.iSubItem == 2 {
        paint_row_progress(ui, dc, draw.nmcd.dwItemSpec, rect);
    }
    if !previous.is_null() {
        SelectObject(dc, previous);
    }
    // Our own grid lines: the themed ones stay light whatever the subtheme.
    let vertical = RECT {
        left: rect.right - 1,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    };
    let horizontal = RECT {
        left: rect.left,
        top: rect.bottom - 1,
        right: rect.right,
        bottom: rect.bottom,
    };
    let line = palette_brush(DARK_BORDER);
    FillRect(dc, &vertical, line);
    FillRect(dc, &horizontal, line);
    if selected && focused {
        let hint = RECT {
            left: rect.left + 1,
            top: rect.top + 1,
            right: rect.right - 1,
            bottom: rect.bottom - 1,
        };
        draw_dotted(dc, &hint, DARK_MUTED);
    }
    // The fills are close to the background, so a bright mark at the row start tells the
    // selected rows apart.
    if selected && draw.iSubItem == 0 {
        let mark = RECT {
            right: rect.left + scale(3, ui.dpi),
            bottom: rect.bottom - 1,
            ..rect
        };
        fill_solid(dc, &mark, DARK_LINK);
    }
}
/// The list's dark body. Cells are painted per subitem, and the empty area
/// below the last row is painted here too: dark mode drops LVS_EX_GRIDLINES,
/// so the default pass draws no lines there to leave alone.
/// Fill of a row's progress cell: completed green, failed red, waiting grey, running blue.
/// White text stays readable on every one of them, in both schemes.
pub(super) fn progress_colour(state: JobState) -> u32 {
    match state {
        JobState::Completed => 0x107c10,
        JobState::Failed | JobState::Cancelled => 0x2b3ac9,
        JobState::Paused | JobState::AwaitingSource | JobState::Scheduled | JobState::Queued => {
            0x6e6e6e
        }
        _ => 0xc8731a,
    }
}

/// The pixel spans `[left, right)` of a bar `width` pixels wide that the byte
/// ranges `[start, end)` of a `total`-byte file cover. A range narrower than a
/// pixel still takes one, so a connection that has just begun shows.
pub(super) fn segment_spans(parts: &[(u64, u64)], total: u64, width: i32) -> Vec<(i32, i32)> {
    if total == 0 || width <= 0 {
        return Vec::new();
    }
    let at = |byte: u64| (byte.min(total) as u128 * width as u128 / total as u128) as i32;
    let mut spans: Vec<(i32, i32)> = Vec::new();
    for &(start, end) in parts {
        if end <= start {
            continue;
        }
        let left = at(start).min(width - 1);
        let right = at(end).max(left + 1);
        match spans.last_mut() {
            Some(last) if left <= last.1 => last.1 = last.1.max(right),
            _ => spans.push((left, right)),
        }
    }
    spans
}

/// Paints the job view's segment bar into `rect` of `dc`: a framed track the
/// width of the file, with the parts that have arrived filled in the colour
/// the main list gives the job's state.
pub(super) unsafe fn paint_segment_bar(dlg: &DialogUi, view: &SegmentView, dc: HDC, rect: RECT) {
    let state = view.state.unwrap_or(JobState::Queued);
    let (back, track, frame, fill) = if high_contrast() {
        (
            GetSysColor(COLOR_WINDOW),
            GetSysColor(COLOR_WINDOW),
            GetSysColor(COLOR_WINDOWTEXT),
            GetSysColor(COLOR_HIGHLIGHT),
        )
    } else if modern() {
        let palette = card_palette(dlg.hwnd);
        (
            palette.card,
            palette.control,
            palette.control_stroke,
            state_fill(&palette, state),
        )
    } else if dialog_is_dark(dlg) {
        (
            DARK_BACKGROUND,
            DARK_BACKGROUND,
            DARK_FIELD_BORDER,
            progress_colour(state),
        )
    } else {
        (
            GetSysColor(COLOR_WINDOW),
            0xe6e6e6,
            GetSysColor(COLOR_BTNSHADOW),
            progress_colour(state),
        )
    };
    fill_colour(dc, &rect, back);
    if modern() && !high_contrast() {
        round_rect(dc, &rect, scale(2, dlg.dpi), track, Some(frame));
    } else {
        fill_colour(dc, &rect, frame);
        fill_colour(dc, &inflate(rect, -1, -1), track);
    }
    let inner = inflate(rect, -1, -1);
    for (left, right) in segment_spans(&view.parts, view.total, inner.right - inner.left) {
        let part = RECT {
            left: inner.left + left,
            right: inner.left + right,
            ..inner
        };
        fill_colour(dc, &part, fill);
    }
}

/// How long the block of a processing job's bar takes from one end to the other.
const SWEEP_ONE_WAY_MS: u64 = 1200;
/// How often a processing bar is repainted while it sweeps.
pub(super) const SWEEP_FRAME_MS: u32 = 40;

/// The clock every processing bar sweeps by, so all of them move together.
pub(super) fn sweep_clock() -> u64 {
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() }
}

/// The timer by which a progress bar that paints its own marquee asks for its next frame.
pub(super) const BAR_SWEEP_TIMER: usize = 0x5357;

/// Schedules the next frame of a bar painted by its `WM_PAINT`. comctl32 re-arms the timer
/// of its marquee from its own paint only, so a bar that paints in its place has to do it
/// itself. The chain ends on its own: a bar that no longer sweeps, or is not painted
/// because it is minimised or hidden, schedules nothing.
pub(super) unsafe fn schedule_sweep(bar: HWND) {
    if GetWindowLongW(bar, GWL_STYLE) as u32 & PBS_MARQUEE != 0 {
        SetTimer(bar, BAR_SWEEP_TIMER, SWEEP_FRAME_MS, None);
    }
}

/// The sweep timer of `bar` has run out: the bar is painted again.
pub(super) unsafe fn sweep_due(bar: HWND) {
    KillTimer(bar, BAR_SWEEP_TIMER);
    InvalidateRect(bar, null(), 0);
}

/// The start and end, from the bar's left edge, of the block a bar `width` wide shows while
/// its job is processing: the work left has no size, so instead of a full bar that looks
/// finished, a block a third of the bar wide travels to one end and back.
pub(super) fn processing_sweep(clock: u64, width: i32) -> (i32, i32) {
    let width = width.max(0);
    let block = (width / 3).max(1).min(width);
    let travel = (width - block) as u64;
    let phase = clock % (2 * SWEEP_ONE_WAY_MS);
    let along = if phase < SWEEP_ONE_WAY_MS {
        phase
    } else {
        2 * SWEEP_ONE_WAY_MS - phase
    };
    let start = (travel * along / SWEEP_ONE_WAY_MS) as i32;
    (start, start + block)
}

/// Share of the progress cell to fill: finished and failed jobs fill all of it.
pub(super) fn progress_fraction(
    state: JobState,
    downloaded: u64,
    total: Option<u64>,
) -> Option<f64> {
    match (state, total) {
        (JobState::Completed | JobState::Failed | JobState::Cancelled, _) => Some(1.0),
        (_, Some(total)) if total > 0 => Some((downloaded as f64 / total as f64).min(1.0)),
        _ => None,
    }
}

/// Fills the progress cell of `row` from the left by the job's progress and redraws the cell
/// text in white over the filled part; the rest keeps the text the row already painted.
pub(super) unsafe fn paint_row_progress(ui: &MainUi, dc: HDC, row: usize, cell: RECT) {
    let Some(job) = ui
        .visible_ids
        .get(row)
        .and_then(|id| ui.snapshot.jobs.iter().find(|job| &job.id == id))
    else {
        return;
    };
    // The last column and row of pixels are the grid lines.
    let inner = RECT {
        right: cell.right - 1,
        bottom: cell.bottom - 1,
        ..cell
    };
    let width = inner.right - inner.left;
    let filled = if job.state == JobState::Processing {
        let (start, end) = processing_sweep(sweep_clock(), width);
        RECT {
            left: inner.left + start,
            right: inner.left + end,
            ..inner
        }
    } else {
        let Some(fraction) = progress_fraction(job.state, job.downloaded, job.total) else {
            return;
        };
        RECT {
            right: inner.left + (width as f64 * fraction).round() as i32,
            ..inner
        }
    };
    if filled.right <= filled.left {
        return;
    }
    let (fill, ink) = if !high_contrast() {
        (progress_colour(job.state), 0xffffff)
    } else if SendMessageW(ui.list, LVM_GETITEMSTATE, row, LVIS_SELECTED as LPARAM) == 0 {
        (
            GetSysColor(COLOR_HIGHLIGHT),
            GetSysColor(COLOR_HIGHLIGHTTEXT),
        )
    } else {
        // The row has the highlight colour already.
        (
            GetSysColor(COLOR_HIGHLIGHTTEXT),
            GetSysColor(COLOR_HIGHLIGHT),
        )
    };
    fill_solid(dc, &filled, fill);

    let mut text = [0u16; 512];
    let mut item: LVITEMW = zeroed();
    item.iSubItem = 2;
    item.pszText = text.as_mut_ptr();
    item.cchTextMax = text.len() as i32;
    SendMessageW(ui.list, LVM_GETITEMTEXTW, row, &mut item as *mut _ as isize);
    let length = text
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(text.len()) as i32;
    let saved = SaveDC(dc);
    IntersectClipRect(dc, filled.left, filled.top, filled.right, filled.bottom);
    let font = SendMessageW(ui.list, WM_GETFONT, 0, 0);
    if font != 0 {
        SelectObject(dc, font as HGDIOBJ);
    }
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, ink);
    let mut area = cell;
    area.left += scale(6, ui.dpi);
    area.right -= scale(3, ui.dpi);
    DrawTextW(
        dc,
        text.as_mut_ptr(),
        length,
        &mut area,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    RestoreDC(dc, saved);
}

/// Fills `rect` with any colour. `palette_brush` only knows the dark palette and
/// falls back to the background for everything else.
unsafe fn fill_solid(dc: HDC, rect: &RECT, colour: u32) {
    let brush = CreateSolidBrush(colour);
    if brush.is_null() {
        return;
    }
    FillRect(dc, rect, brush);
    DeleteObject(brush as HGDIOBJ);
}

/// Light scheme: the default row painting, plus the progress bar drawn after it.
pub(super) unsafe fn light_list_custom_draw(ui: &MainUi, lparam: LPARAM) -> LRESULT {
    let draw = &*(lparam as *const NMLVCUSTOMDRAW);
    let stage = draw.nmcd.dwDrawStage;
    if stage == CDDS_PREPAINT {
        return CDRF_NOTIFYITEMDRAW as LRESULT;
    }
    if stage == CDDS_ITEMPREPAINT {
        return CDRF_NOTIFYSUBITEMDRAW as LRESULT;
    }
    if stage == CDDS_ITEMPREPAINT | CDDS_SUBITEM {
        return if draw.iSubItem == 2 {
            CDRF_NOTIFYPOSTPAINT as LRESULT
        } else {
            CDRF_DODEFAULT as LRESULT
        };
    }
    if stage == CDDS_ITEMPOSTPAINT | CDDS_SUBITEM && draw.iSubItem == 2 {
        paint_row_progress(ui, draw.nmcd.hdc, draw.nmcd.dwItemSpec, draw.nmcd.rc);
    }
    CDRF_DODEFAULT as LRESULT
}

pub(super) unsafe fn list_custom_draw(ui: &MainUi, lparam: LPARAM) -> LRESULT {
    let draw = &*(lparam as *const NMLVCUSTOMDRAW);
    let stage = draw.nmcd.dwDrawStage;
    if stage == CDDS_PREPAINT {
        return CDRF_NOTIFYITEMDRAW as LRESULT;
    }
    if stage == CDDS_ITEMPREPAINT {
        return CDRF_NOTIFYSUBITEMDRAW as LRESULT;
    }
    if stage == CDDS_ITEMPREPAINT | CDDS_SUBITEM {
        paint_list_cell(ui, draw);
        return CDRF_SKIPDEFAULT as LRESULT;
    }
    if stage == CDDS_POSTPAINT {
        paint_list_tail(ui, draw.nmcd.hdc);
        return CDRF_DODEFAULT as LRESULT;
    }
    CDRF_DODEFAULT as LRESULT
}
/// Repaints the empty area under the last row: background plus the same grid
/// lines and column separators the filled rows carry. The first line sits one
/// row height below the area's top, so on an empty list - where the area starts
/// at the header - it is the bottom of the first row slot: the header and
/// first-data-row boundary itself is the header's own bottom edge, drawn in
/// `paint_header`.
pub(super) unsafe fn paint_list_tail(ui: &MainUi, dc: HDC) {
    let list = ui.list;
    let mut client: RECT = zeroed();
    if GetClientRect(list, &mut client) == 0 {
        return;
    }
    let count = SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) as i32;
    let mut row_height = scale(22, ui.dpi);
    if count > 0 {
        let mut first = RECT {
            left: LVIR_BOUNDS as i32,
            ..zeroed()
        };
        if SendMessageW(list, LVM_GETITEMRECT, 0, &mut first as *mut _ as isize) != 0
            && first.bottom > first.top
        {
            row_height = first.bottom - first.top;
        }
    }
    let mut tail_top = client.top;
    if count > 0 {
        let mut last = RECT {
            left: LVIR_BOUNDS as i32,
            ..zeroed()
        };
        if SendMessageW(
            list,
            LVM_GETITEMRECT,
            (count - 1) as usize,
            &mut last as *mut _ as isize,
        ) != 0
        {
            tail_top = last.bottom;
        }
    } else {
        let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        let mut header_rect: RECT = zeroed();
        if !header.is_null() && GetClientRect(header, &mut header_rect) != 0 {
            tail_top = header_rect.bottom;
        }
    }
    if tail_top >= client.bottom {
        return;
    }
    let tail = RECT {
        left: client.left,
        top: tail_top,
        right: client.right,
        bottom: client.bottom,
    };
    FillRect(dc, &tail, palette_brush(DARK_BACKGROUND));
    let line = palette_brush(DARK_BORDER);
    let mut y = tail_top + row_height - 1;
    while y < client.bottom {
        let row_line = RECT {
            left: client.left,
            top: y,
            right: client.right,
            bottom: y + 1,
        };
        FillRect(dc, &row_line, line);
        y += row_height;
    }
    let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
    let columns = if header.is_null() {
        0
    } else {
        SendMessageW(header, HDM_GETITEMCOUNT, 0, 0) as i32
    };
    let mut edge = client.left;
    for index in 0..columns {
        edge += SendMessageW(list, LVM_GETCOLUMNWIDTH, index as usize, 0) as i32;
        if edge >= client.right {
            break;
        }
        let column_line = RECT {
            left: edge - 1,
            top: tail_top,
            right: edge,
            bottom: client.bottom,
        };
        FillRect(dc, &column_line, line);
    }
}
/// The x coordinate a screen position has in `hwnd`'s window context. A mirrored
/// window's context counts x from its right edge.
pub(super) unsafe fn window_x(hwnd: HWND, window: &RECT, screen_x: i32) -> i32 {
    if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYOUTRTL != 0 {
        window.right - screen_x
    } else {
        screen_x - window.left
    }
}

/// The bar's own geometry: the strip box in window coordinates, the window
/// rect that turns item rects into the same space, and the strip's bottom
/// edge, which is also the underline's clamp.
pub(super) struct MenuStrip {
    pub(super) window: RECT,
    pub(super) bar: RECT,
    pub(super) bottom: i32,
}

/// Measures the menu bar. The first item's rect supplies the strip's top edge
/// and the client area its bottom, so the strip follows whatever height the
/// shell gave the bar. `None` while the bar cannot be measured.
pub(super) unsafe fn menu_strip(ui: &MainUi) -> Option<MenuStrip> {
    let menu = GetMenu(ui.hwnd);
    if menu.is_null() || GetMenuItemCount(menu) <= 0 {
        return None;
    }
    let mut first: RECT = zeroed();
    if GetMenuItemRect(ui.hwnd, menu, 0, &mut first) == 0 {
        return None;
    }
    let mut window: RECT = zeroed();
    let mut client: RECT = zeroed();
    if GetWindowRect(ui.hwnd, &mut window) == 0 || GetClientRect(ui.hwnd, &mut client) == 0 {
        return None;
    }
    let mut origin = POINT {
        x: client.left,
        y: client.top,
    };
    ClientToScreen(ui.hwnd, &mut origin);
    let top = first.top - window.top;
    let bottom = origin.y - window.top;
    if bottom <= top {
        return None;
    }
    Some(MenuStrip {
        window,
        bar: RECT {
            left: 0,
            top,
            right: window.right - window.left,
            bottom,
        },
        bottom,
    })
}

/// True while the main window paints its menu bar itself. Modern: always,
/// except in high contrast, where the system's bar keeps the system colours.
/// Classic: in the dark scheme only.
pub(super) unsafe fn menu_strip_painted(hwnd: HWND) -> bool {
    if modern() {
        !high_contrast()
    } else {
        scheme_dark(hwnd)
    }
}

/// Fills the bar itself: Modern with the base layer, so title bar, menu bar
/// and window read as one surface; Classic with the dark background and the
/// edge that separates it from the client area. Shared by the strip repaint
/// and the theme's own bar drawing, so both land on the same pixels.
pub(super) unsafe fn fill_menu_bar(dc: HDC, strip: &MenuStrip, hwnd: HWND) {
    if modern() {
        fill_colour(dc, &strip.bar, main_palette(hwnd).base);
        return;
    }
    FillRect(dc, &strip.bar, palette_brush(DARK_BACKGROUND));
    let edge = RECT {
        left: strip.bar.left,
        top: strip.bar.bottom - 1,
        right: strip.bar.right,
        bottom: strip.bar.bottom,
    };
    FillRect(dc, &edge, palette_brush(DARK_BORDER));
}

/// The font the bar's captions are drawn with. It is as large as the system's
/// menu font, which the shell measures the item boxes with.
pub(super) unsafe fn menu_font(ui: &MainUi) -> HFONT {
    let font = if modern() { ui.menu_font } else { ui.font };
    if font.is_null() {
        SendMessageW(ui.hwnd, WM_GETFONT, 0, 0) as HFONT
    } else {
        font
    }
}

/// Paints the menu bar strip in the scheme's colours, with the hot item
/// highlighted, into the window's own context. The system draws the strip light
/// and repaints a hot item on its own during menu tracking, so this runs on
/// every frame paint and is invoked again whenever the selection changes.
pub(super) unsafe fn paint_menu_strip(ui: &MainUi) {
    let dc = GetWindowDC(ui.hwnd);
    if dc.is_null() {
        return;
    }
    paint_menu_strip_into(ui, dc);
    ReleaseDC(ui.hwnd, dc);
}

/// Paints the strip into a caller-supplied context, in the same window
/// coordinates `menu_strip` measures. The theme's own bar requests hand over the
/// context they present; painting those anywhere else leaves the presented one
/// light, which is what a fast hover across the bar shows.
pub(super) unsafe fn paint_menu_strip_into(ui: &MainUi, dc: HDC) {
    if dc.is_null() {
        return;
    }
    let menu = GetMenu(ui.hwnd);
    if menu.is_null() {
        return;
    }
    let count = GetMenuItemCount(menu);
    if count <= 0 {
        return;
    }
    let Some(strip) = menu_strip(ui) else {
        return;
    };
    // The strip is composed off screen and copied in one step, so the screen
    // never shows the bar filled but without its captions.
    let memory = CreateCompatibleDC(dc);
    let bitmap = CreateCompatibleBitmap(dc, strip.bar.right, strip.bar.bottom);
    if memory.is_null() || bitmap.is_null() {
        if !bitmap.is_null() {
            DeleteObject(bitmap as HGDIOBJ);
        }
        if !memory.is_null() {
            DeleteDC(memory);
        }
        return;
    }
    let previous = SelectObject(memory, bitmap as HGDIOBJ);
    fill_menu_bar(memory, &strip, ui.hwnd);
    draw_strip_items(ui, memory, menu, count, &strip);
    BitBlt(
        dc,
        strip.bar.left,
        strip.bar.top,
        strip.bar.right - strip.bar.left,
        strip.bar.bottom - strip.bar.top,
        memory,
        strip.bar.left,
        strip.bar.top,
        SRCCOPY,
    );
    SelectObject(memory, previous);
    DeleteObject(bitmap as HGDIOBJ);
    DeleteDC(memory);
}

/// Draws every item of the bar's menu into dc, the hot one highlighted.
unsafe fn draw_strip_items(ui: &MainUi, dc: HDC, menu: HMENU, count: i32, strip: &MenuStrip) {
    for index in 0..count {
        let mut rect: RECT = zeroed();
        if GetMenuItemRect(ui.hwnd, menu, index as u32, &mut rect) == 0 {
            continue;
        }
        let left = window_x(ui.hwnd, &strip.window, rect.left);
        let right = window_x(ui.hwnd, &strip.window, rect.right);
        let item = RECT {
            left: left.min(right),
            top: rect.top - strip.window.top,
            right: left.max(right),
            bottom: rect.bottom - strip.window.top,
        };
        draw_menu_item(
            dc,
            ui,
            menu,
            index as usize,
            item,
            ui.menu_hot == index,
            strip.bottom,
        );
    }
}

/// Splits a menu caption into its text and the character index of the letter its
/// `&` marks; `&&` is a literal ampersand. The index counts characters, not
/// bytes: "İ&ndirme" has the marker after a two-byte letter.
pub(super) fn split_mnemonic(label: &str) -> (String, Option<usize>) {
    let mut title = String::with_capacity(label.len());
    let mut mnemonic = None;
    let mut chars = label.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '&' {
            title.push(c);
        } else if chars.peek() == Some(&'&') {
            chars.next();
            title.push('&');
        } else if mnemonic.is_none() && chars.peek().is_some() {
            mnemonic = Some(title.chars().count());
        }
    }
    (title, mnemonic)
}

/// Draws one bar item's box: the highlight a hot item gets and the caption with
/// its keyboard hint. The item rect is the bar's own box for that caption,
/// padding included, so the caption is drawn inside all of it and centred like
/// the system does: insetting it clipped the last letter of every title.
pub(super) unsafe fn draw_menu_item(
    dc: HDC,
    ui: &MainUi,
    menu: HMENU,
    index: usize,
    item: RECT,
    hot: bool,
    strip_bottom: i32,
) {
    let mut label = [0u16; 128];
    let length = GetMenuStringW(
        menu,
        index as u32,
        label.as_mut_ptr(),
        label.len() as i32,
        MF_BYPOSITION,
    );
    if length <= 0 {
        return;
    }
    // Classic draws the dark scheme's colours and a square highlight.
    let (text_colour, disabled_colour) = if modern() {
        let palette = main_palette(ui.hwnd);
        (palette.text, palette.disabled)
    } else {
        (DARK_TEXT, DARK_MUTED)
    };
    if hot && modern() {
        let highlight = RECT {
            top: item.top + scale(2, ui.dpi),
            bottom: item.bottom - scale(2, ui.dpi),
            ..item
        };
        round_rect(
            dc,
            &highlight,
            scale(CORNER, ui.dpi),
            main_palette(ui.hwnd).hover,
            None,
        );
    } else if hot {
        FillRect(dc, &item, palette_brush(DARK_SURFACE));
    }
    SetBkMode(dc, TRANSPARENT as i32);
    let font = menu_font(ui);
    let previous = if font.is_null() {
        null_mut()
    } else {
        SelectObject(dc, font as HGDIOBJ)
    };
    let (title, mnemonic) = split_mnemonic(&String::from_utf16_lossy(&label[..length as usize]));
    let state = GetMenuState(menu, index as u32, MF_BYPOSITION);
    let enabled = state & (MF_DISABLED | MF_GRAYED) == 0;
    SetTextColor(
        dc,
        if enabled {
            text_colour
        } else {
            disabled_colour
        },
    );
    let mut text = item;
    let mut wide_title = wide(&title);
    let mut title_size: SIZE = zeroed();
    GetTextExtentPoint32W(
        dc,
        wide_title.as_mut_ptr(),
        title.chars().count() as i32,
        &mut title_size,
    );
    let text_left = item.left + ((item.right - item.left) - title_size.cx).max(0) / 2;
    DrawTextW(
        dc,
        wide_title.as_mut_ptr(),
        -1,
        &mut text,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    // The keyboard hint: one hairline at the glyph baseline under exactly the
    // mnemonic letter, the way Windows draws it, and only while the bar is in
    // keyboard mode.
    if ui.menu_hint {
        if let Some(at) = mnemonic {
            if at < title.chars().count() {
                let prefix: String = title.chars().take(at).collect();
                let letter: String = title.chars().skip(at).take(1).collect();
                let mut measure = wide(&prefix);
                let mut size: SIZE = zeroed();
                GetTextExtentPoint32W(
                    dc,
                    measure.as_mut_ptr(),
                    prefix.chars().count() as i32,
                    &mut size,
                );
                let mut letter_wide = wide(&letter);
                let mut letter_size: SIZE = zeroed();
                GetTextExtentPoint32W(
                    dc,
                    letter_wide.as_mut_ptr(),
                    letter.chars().count() as i32,
                    &mut letter_size,
                );
                let mut metrics: TEXTMETRICW = zeroed();
                GetTextMetricsW(dc, &mut metrics);
                let text_top = text.top + (text.bottom - text.top - metrics.tmHeight).max(0) / 2;
                let thickness = scale(1, ui.dpi).max(1);
                let top = (text_top + metrics.tmAscent).min(strip_bottom - 1 - thickness);
                let underline = RECT {
                    left: text_left + size.cx,
                    top,
                    right: text_left + size.cx + letter_size.cx.max(scale(4, ui.dpi)),
                    bottom: top + thickness,
                };
                fill_colour(dc, &underline, text_colour);
            }
        }
    }
    if !previous.is_null() {
        SelectObject(dc, previous);
    }
}

/// The theme's bar-drawing request: the menu and the device context to draw in.
/// The flag word after it is not read. The per-item request puts a
/// `DRAWITEMSTRUCT` (which carries the same context) at its head.
#[repr(C)]
pub(super) struct UahMenu {
    pub(super) menu: HMENU,
    pub(super) dc: HDC,
    pub(super) _flags: u32,
}

/// Bar item under a screen point, -1 for the gaps between items and for a
/// disabled caption. The shell skips its own highlight on those, so the strip
/// does too.
pub(super) unsafe fn menu_item_at(hwnd: HWND, menu: HMENU, point: POINT) -> i32 {
    for index in 0..GetMenuItemCount(menu) {
        let mut rect: RECT = zeroed();
        if GetMenuItemRect(hwnd, menu, index as u32, &mut rect) == 0 {
            break;
        }
        if point.x < rect.left
            || point.x >= rect.right
            || point.y < rect.top
            || point.y >= rect.bottom
        {
            continue;
        }
        let state = GetMenuState(menu, index as u32, MF_BYPOSITION);
        return if state & (MF_DISABLED | MF_GRAYED) == 0 {
            index
        } else {
            -1
        };
    }
    -1
}

/// Asks for the non-client leave notification that clears the hover highlight
/// once the cursor leaves the bar. The request is one-shot, so every move over
/// the bar renews it.
pub(super) unsafe fn track_nc_leave(hwnd: HWND) {
    let mut track = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE | TME_NONCLIENT,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    TrackMouseEvent(&mut track);
}

/// The status bar keeps the system face colour, offers no text-colour message
/// and drops the dark subtheme for the text, so dark mode paints its parts.
pub(super) unsafe fn paint_status_classic(hwnd: HWND, dc: HDC) {
    let mut client: RECT = zeroed();
    if GetClientRect(hwnd, &mut client) == 0 {
        return;
    }
    let buffer = PaintBuffer::new(dc, client);
    let dc = buffer.dc();
    let dpi = GetDpiForWindow(hwnd).max(96);
    FillRect(dc, &client, palette_brush(DARK_SURFACE));
    let edge = RECT {
        left: client.left,
        top: client.top,
        right: client.right,
        bottom: client.top + 1,
    };
    FillRect(dc, &edge, palette_brush(DARK_BORDER));
    let font = SendMessageW(hwnd, WM_GETFONT, 0, 0);
    let previous = if font == 0 {
        null_mut()
    } else {
        SelectObject(dc, font as HGDIOBJ)
    };
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, DARK_TEXT);
    let parts = SendMessageW(hwnd, SB_GETPARTS, 0, 0).max(1);
    for index in 0..parts {
        let mut rect: RECT = zeroed();
        if SendMessageW(
            hwnd,
            SB_GETRECT,
            index as usize,
            &mut rect as *mut _ as isize,
        ) == 0
        {
            continue;
        }
        let length = SendMessageW(hwnd, SB_GETTEXTLENGTHW, index as usize, 0) & 0xFFFF;
        if length > 0 {
            let mut text = vec![0u16; length as usize + 1];
            SendMessageW(
                hwnd,
                SB_GETTEXTW,
                index as usize,
                text.as_mut_ptr() as isize,
            );
            let mut area = rect;
            area.left += scale(6, dpi);
            area.right -= scale(4, dpi);
            DrawTextW(
                dc,
                text.as_mut_ptr(),
                length as i32,
                &mut area,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }
        if index + 1 < parts {
            let divider = RECT {
                left: rect.right - 1,
                top: rect.top + scale(2, dpi),
                right: rect.right,
                bottom: rect.bottom - scale(2, dpi),
            };
            FillRect(dc, &divider, palette_brush(DARK_BORDER));
        }
    }
    if !previous.is_null() {
        SelectObject(dc, previous);
    }
    // The grip the control would have drawn in its own colours.
    if GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & SBARS_SIZEGRIP != 0 {
        let brush = palette_brush(DARK_MUTED);
        for row in 0..3 {
            for column in 0..3 - row {
                let dot = RECT {
                    left: client.right - scale(6, dpi) - column * scale(4, dpi),
                    top: client.bottom - scale(6, dpi) - row * scale(4, dpi),
                    right: client.right - scale(4, dpi) - column * scale(4, dpi),
                    bottom: client.bottom - scale(4, dpi) - row * scale(4, dpi),
                };
                FillRect(dc, &dot, brush);
            }
        }
    }
}
/// The Modern status line: secondary text on the base layer, lined up with
/// the cards.
pub(super) unsafe fn paint_status(hwnd: HWND, dc: HDC) {
    if !modern() {
        return paint_status_classic(hwnd, dc);
    }
    let mut client: RECT = zeroed();
    if GetClientRect(hwnd, &mut client) == 0 {
        return;
    }
    let buffer = PaintBuffer::new(dc, client);
    let dc = buffer.dc();
    let dpi = GetDpiForWindow(hwnd).max(96);
    let palette = main_palette(hwnd);
    fill_colour(dc, &client, palette.base);
    let font = SendMessageW(hwnd, WM_GETFONT, 0, 0);
    let previous = if font == 0 {
        null_mut()
    } else {
        SelectObject(dc, font as HGDIOBJ)
    };
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, palette.secondary);
    let parts = SendMessageW(hwnd, SB_GETPARTS, 0, 0).max(1);
    for index in 0..parts {
        let mut rect: RECT = zeroed();
        if SendMessageW(
            hwnd,
            SB_GETRECT,
            index as usize,
            &mut rect as *mut _ as isize,
        ) == 0
        {
            continue;
        }
        let length = SendMessageW(hwnd, SB_GETTEXTLENGTHW, index as usize, 0) & 0xFFFF;
        if length > 0 {
            let mut text = vec![0u16; length as usize + 1];
            SendMessageW(
                hwnd,
                SB_GETTEXTW,
                index as usize,
                text.as_mut_ptr() as isize,
            );
            // The text lines up with the cards' left edge.
            let mut area = rect;
            area.left = area.left.max(client.left + scale(16, dpi));
            area.right -= scale(16, dpi);
            DrawTextW(
                dc,
                text.as_mut_ptr(),
                length as i32,
                &mut area,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }
        if index + 1 < parts {
            let divider = RECT {
                left: rect.right - 1,
                top: rect.top + scale(2, dpi),
                right: rect.right,
                bottom: rect.bottom - scale(2, dpi),
            };
            fill_colour(dc, &divider, palette.stroke);
        }
    }
    if !previous.is_null() {
        SelectObject(dc, previous);
    }
}
pub(super) unsafe extern "system" fn status_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Classic paints the bar only in the dark scheme, Modern in both.
    let painted = if modern() {
        !high_contrast()
    } else {
        scheme_dark(hwnd)
    };
    if painted {
        match msg {
            WM_PAINT => {
                let mut paint: PAINTSTRUCT = zeroed();
                let dc = BeginPaint(hwnd, &mut paint);
                paint_status(hwnd, dc);
                EndPaint(hwnd, &paint);
                return 0;
            }
            WM_PRINTCLIENT => {
                paint_status(hwnd, wparam as HDC);
                return 0;
            }
            WM_PRINT if lparam as u32 & PRF_CLIENT as u32 != 0 => {
                paint_status(hwnd, wparam as HDC);
                return 0;
            }
            WM_ERASEBKGND => return 1,
            _ => {}
        }
    }
    call_previous(hwnd, msg, wparam, lparam)
}
pub(super) unsafe fn paint_theme(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Option<LRESULT> {
    if GetPropW(hwnd, dark_prop()).is_null() {
        return None;
    }
    let brush = dark_surface_brush();
    match msg {
        WM_ERASEBKGND => {
            let mut rect: RECT = zeroed();
            GetClientRect(hwnd, &mut rect);
            FillRect(wparam as HDC, &rect, brush);
            Some(1)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORBTN => {
            let error = GetDlgCtrlID(lparam as HWND) == D_ERROR;
            SetTextColor(wparam as HDC, if error { 0xaaaaff } else { DARK_TEXT });
            SetBkColor(wparam as HDC, DARK_BACKGROUND);
            Some(brush as LRESULT)
        }
        WM_NOTIFY => paint_button_label(lparam),
        _ => None,
    }
}
/// A disabled push button in the dark scheme. The theme dims its label so little that the
/// button reads as enabled, so uxtheme draws the disabled face and the label is drawn here
/// in the scheme's muted colour on one line. An enabled button, and one that shows an icon
/// or a bitmap or wraps its text, is left to the window.
unsafe fn paint_disabled_push_button(draw: &NMCUSTOMDRAW, button: HWND) -> Option<LRESULT> {
    let own = (BS_ICON | BS_BITMAP | BS_MULTILINE) as u32;
    if IsWindowEnabled(button) != 0 || GetWindowLongPtrW(button, GWL_STYLE) as u32 & own != 0 {
        return None;
    }
    let theme = OpenThemeData(button, wide("Button").as_ptr());
    if theme == 0 {
        return None;
    }
    let dc = draw.hdc;
    let saved = SaveDC(dc);
    DrawThemeBackground(theme, dc, BP_PUSHBUTTON, PBS_DISABLED, &draw.rc, null());
    CloseThemeData(theme);
    let font = SendMessageW(button, WM_GETFONT, 0, 0);
    if font != 0 {
        SelectObject(dc, font as HGDIOBJ);
    }
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, DARK_MUTED);
    let mut text = vec![0u16; GetWindowTextLengthW(button).max(0) as usize + 1];
    let length = GetWindowTextW(button, text.as_mut_ptr(), text.len() as i32).max(0);
    let mut flags = DT_CENTER | DT_VCENTER | DT_SINGLELINE;
    if SendMessageW(button, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEACCEL != 0 {
        flags |= DT_HIDEPREFIX;
    }
    let mut area = draw.rc;
    DrawTextW(dc, text.as_mut_ptr(), length, &mut area, flags);
    RestoreDC(dc, saved);
    Some(CDRF_SKIPDEFAULT as LRESULT)
}
/// A check box in the dark scheme. The themed button draws its label in the
/// theme's own text colour, which ignores WM_CTLCOLORBTN and is dark on some
/// Windows 11 builds, so uxtheme draws the box and the label is drawn here in
/// the scheme's colours. This answers the NM_CUSTOMDRAW of a check box and of a
/// disabled push button; any other notification and any other kind of button is
/// left to the window.
unsafe fn paint_button_label(lparam: LPARAM) -> Option<LRESULT> {
    if (*(lparam as *const NMHDR)).code != NM_CUSTOMDRAW {
        return None;
    }
    let draw = &*(lparam as *const NMCUSTOMDRAW);
    let button = draw.hdr.hwndFrom;
    if draw.dwDrawStage != CDDS_PREPAINT || !window_class(button).eq_ignore_ascii_case("Button") {
        return None;
    }
    let style = GetWindowLongPtrW(button, GWL_STYLE) as u32;
    let kind = (style & BS_TYPEMASK as u32) as i32;
    if kind == BS_PUSHBUTTON || kind == BS_DEFPUSHBUTTON {
        // Modern paints its own buttons, disabled ones included.
        return if modern() {
            None
        } else {
            paint_disabled_push_button(draw, button)
        };
    }
    // A push-like check box looks like a button; the wizard's cards paint themselves.
    if !(kind == BS_CHECKBOX || kind == BS_AUTOCHECKBOX) || style & BS_PUSHLIKE as u32 != 0 {
        return None;
    }
    // The box is drawn at the left edge and a text label follows it at the
    // left and centred vertically. A label on the other side, aligned or
    // anchored another way, an icon or a bitmap, and right-to-left reading are
    // left to the theme. BS_CENTER is BS_RIGHT with BS_LEFT, so it is covered.
    let placed = (BS_LEFTTEXT | BS_RIGHT | BS_TOP | BS_BOTTOM | BS_ICON | BS_BITMAP) as u32;
    let read = WS_EX_RIGHT | WS_EX_RTLREADING;
    if style & placed != 0 || GetWindowLongPtrW(button, GWL_EXSTYLE) as u32 & read != 0 {
        return None;
    }
    let theme = OpenThemeData(button, wide("Button").as_ptr());
    if theme == 0 {
        return None;
    }
    let enabled = IsWindowEnabled(button) != 0;
    let held = SendMessageW(button, BM_GETSTATE, 0, 0) as u32;
    let mark = if SendMessageW(button, BM_GETCHECK, 0, 0) as u32 == BST_CHECKED {
        CBS_CHECKEDNORMAL
    } else {
        CBS_UNCHECKEDNORMAL
    };
    // Normal, hot, pressed and disabled follow each other in each group of
    // states.
    let state = mark
        + if !enabled {
            CBS_UNCHECKEDDISABLED - CBS_UNCHECKEDNORMAL
        } else if held & BST_PUSHED != 0 {
            CBS_UNCHECKEDPRESSED - CBS_UNCHECKEDNORMAL
        } else if draw.uItemState & CDIS_HOT != 0 {
            CBS_UNCHECKEDHOT - CBS_UNCHECKEDNORMAL
        } else {
            0
        };
    let dc = draw.hdc;
    let mut glyph: SIZE = zeroed();
    if GetThemePartSize(theme, dc, BP_CHECKBOX, state, null(), TS_DRAW, &mut glyph) < 0 {
        CloseThemeData(theme);
        return None;
    }
    let area = draw.rc;
    let dpi = GetDpiForWindow(button).max(96);
    let saved = SaveDC(dc);
    FillRect(dc, &area, dark_surface_brush());
    let top = area.top + (area.bottom - area.top - glyph.cy) / 2;
    let box_rect = RECT {
        left: area.left,
        top,
        right: area.left + glyph.cx,
        bottom: top + glyph.cy,
    };
    DrawThemeBackground(theme, dc, BP_CHECKBOX, state, &box_rect, null());
    CloseThemeData(theme);

    let font = SendMessageW(button, WM_GETFONT, 0, 0);
    if font != 0 {
        SelectObject(dc, font as HGDIOBJ);
    }
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, if enabled { DARK_TEXT } else { DARK_MUTED });
    let mut text = vec![0u16; GetWindowTextLengthW(button).max(0) as usize + 1];
    let length = GetWindowTextW(button, text.as_mut_ptr(), text.len() as i32).max(0);
    let cues = SendMessageW(button, WM_QUERYUISTATE, 0, 0) as u32;
    let mut flags = DT_LEFT;
    flags |= if style & BS_MULTILINE as u32 != 0 {
        DT_WORDBREAK
    } else {
        DT_SINGLELINE
    };
    if cues & UISF_HIDEACCEL != 0 {
        flags |= DT_HIDEPREFIX;
    }
    // The label is centred on the box's row, one line or a wrapped block.
    let mut label = RECT {
        left: area.left + glyph.cx + scale(3, dpi),
        ..area
    };
    let mut measured = label;
    DrawTextW(
        dc,
        text.as_mut_ptr(),
        length,
        &mut measured,
        flags | DT_CALCRECT,
    );
    let height = measured.bottom - measured.top;
    label.top += (area.bottom - area.top - height) / 2;
    label.bottom = label.top + height;
    DrawTextW(dc, text.as_mut_ptr(), length, &mut label, flags);
    if held & BST_FOCUS != 0 && cues & UISF_HIDEFOCUS == 0 {
        let focus = RECT {
            left: label.left - 1,
            top: label.top - 1,
            right: label.left + (measured.right - measured.left) + 1,
            bottom: label.bottom + 1,
        };
        DrawFocusRect(dc, &focus);
    }
    RestoreDC(dc, saved);
    Some(CDRF_SKIPDEFAULT as LRESULT)
}
#[cfg(test)]
thread_local! {
    /// Paints the windows of a test the way high contrast asks for.
    pub(super) static HIGH_CONTRAST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
pub(super) unsafe fn high_contrast() -> bool {
    #[cfg(test)]
    if HIGH_CONTRAST.get() {
        return true;
    }
    let mut value: HIGHCONTRASTW = zeroed();
    value.cbSize = size_of::<HIGHCONTRASTW>() as u32;
    SystemParametersInfoW(
        SPI_GETHIGHCONTRAST,
        value.cbSize,
        (&mut value as *mut HIGHCONTRASTW).cast(),
        0,
    ) != 0
        && value.dwFlags & HCF_HIGHCONTRASTON != 0
}
/// Whether the windows are dark in `mode`. High contrast keeps the system colours whatever the
/// mode. `System` follows the app mode of Windows, read through `apps_use_light_theme` only
/// then: its `AppsUseLightTheme` value 0 is dark, any other value and a missing one light.
fn resolve_dark(
    mode: ColorMode,
    high_contrast: bool,
    apps_use_light_theme: impl FnOnce() -> Option<u32>,
) -> bool {
    !high_contrast
        && match mode {
            ColorMode::Light => false,
            ColorMode::Dark => true,
            ColorMode::System => apps_use_light_theme() == Some(0),
        }
}
/// The current user's `AppsUseLightTheme`, which Windows' light or dark app mode sets.
#[cfg(not(test))]
fn read_apps_use_light_theme() -> Option<u32> {
    winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .and_then(|key| key.get_value("AppsUseLightTheme"))
        .ok()
}
/// `AppsUseLightTheme` as last read, `u64::MAX` for a missing value. Cards repaint many times a
/// second and read the scheme on every frame, so the registry is read once and again only by
/// `refresh_apps_use_light_theme`.
#[cfg(not(test))]
static APPS_USE_LIGHT_THEME: std::sync::LazyLock<std::sync::atomic::AtomicU64> =
    std::sync::LazyLock::new(|| {
        std::sync::atomic::AtomicU64::new(read_apps_use_light_theme().map_or(u64::MAX, u64::from))
    });
#[cfg(not(test))]
fn apps_use_light_theme() -> Option<u32> {
    u32::try_from(APPS_USE_LIGHT_THEME.load(Ordering::Relaxed)).ok()
}
/// Reads again what the colours follow in Windows. The main window and every dialog call it on
/// WM_SETTINGCHANGE before they apply their scheme, since Windows sends that message to the
/// windows in no set order.
pub(super) unsafe fn read_windows_colours() {
    refresh_apps_use_light_theme();
    if modern() {
        read_accent_shades();
    }
}
/// Reads Windows' app mode again.
#[cfg(not(test))]
pub(super) fn refresh_apps_use_light_theme() {
    APPS_USE_LIGHT_THEME.store(
        read_apps_use_light_theme().map_or(u64::MAX, u64::from),
        Ordering::Relaxed,
    );
}
// Tests never read the app mode of the machine they run on: the windows of a test thread see
// Windows light until the test sets the value for its own thread, and see the value it set once
// a window has read it again on WM_SETTINGCHANGE.
#[cfg(test)]
thread_local! {
    static WINDOWS_APPS_USE_LIGHT_THEME: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(Some(1)) };
    static APPS_USE_LIGHT_THEME: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(Some(1)) };
}
#[cfg(test)]
pub(super) fn set_apps_use_light_theme(value: Option<u32>) {
    WINDOWS_APPS_USE_LIGHT_THEME.with(|cell| cell.set(value));
}
#[cfg(test)]
fn apps_use_light_theme() -> Option<u32> {
    APPS_USE_LIGHT_THEME.with(std::cell::Cell::get)
}
#[cfg(test)]
pub(super) fn refresh_apps_use_light_theme() {
    APPS_USE_LIGHT_THEME
        .with(|cell| cell.set(WINDOWS_APPS_USE_LIGHT_THEME.with(std::cell::Cell::get)));
}
/// Whether `settings` makes the windows dark right now. Every window reads its scheme here, and
/// applies it again on WM_SETTINGCHANGE, which Windows sends when its app mode changes and the
/// main window sends to the others when another mode is saved.
pub(super) unsafe fn settings_dark(settings: &Settings) -> bool {
    resolve_dark(settings.color_mode(), high_contrast(), apps_use_light_theme)
}
/// uxtheme's dark-mode entry points, resolved by ordinal the way the shell
/// exposes them. Windows 11 ships all three; when a build lacks one the lookup
/// returns None and the app keeps painting what it can itself.
pub(super) type SetPreferredAppMode = unsafe extern "system" fn(i32) -> i32;
pub(super) type FlushMenuThemes = unsafe extern "system" fn();
pub(super) type AllowDarkModeForWindow = unsafe extern "system" fn(HWND, BOOL) -> BOOL;
pub(super) unsafe fn uxtheme_export(ordinal: usize) -> usize {
    let module = GetModuleHandleW(wide("uxtheme.dll").as_ptr());
    if module.is_null() {
        return 0;
    }
    match GetProcAddress(module, ordinal as *const u8) {
        Some(address) => address as usize,
        None => 0,
    }
}
pub(super) unsafe fn set_preferred_app_mode() -> Option<SetPreferredAppMode> {
    static ADDRESS: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| unsafe { uxtheme_export(135) });
    (*ADDRESS != 0).then(|| std::mem::transmute::<usize, SetPreferredAppMode>(*ADDRESS))
}
pub(super) unsafe fn flush_menu_themes() -> Option<FlushMenuThemes> {
    static ADDRESS: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| unsafe { uxtheme_export(136) });
    (*ADDRESS != 0).then(|| std::mem::transmute::<usize, FlushMenuThemes>(*ADDRESS))
}
pub(super) unsafe fn allow_dark_mode_for_window() -> Option<AllowDarkModeForWindow> {
    static ADDRESS: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| unsafe { uxtheme_export(133) });
    (*ADDRESS != 0).then(|| std::mem::transmute::<usize, AllowDarkModeForWindow>(*ADDRESS))
}
/// The build number of Windows. `RtlGetVersion` states the real one, where GetVersionEx
/// answers what the manifest asks for; 0 when it cannot be read.
pub(super) fn windows_build() -> u32 {
    static BUILD: std::sync::LazyLock<u32> = std::sync::LazyLock::new(|| unsafe {
        type RtlGetVersion = unsafe extern "system" fn(
            *mut windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW,
        ) -> i32;
        let module = GetModuleHandleW(wide("ntdll.dll").as_ptr());
        if module.is_null() {
            return 0;
        }
        let Some(address) = GetProcAddress(module, c"RtlGetVersion".as_ptr().cast()) else {
            return 0;
        };
        let get = std::mem::transmute::<usize, RtlGetVersion>(address as usize);
        let mut info: windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW = zeroed();
        info.dwOSVersionInfoSize = size_of_val(&info) as u32;
        if get(&mut info) == 0 {
            info.dwBuildNumber
        } else {
            0
        }
    });
    *BUILD
}
/// Windows 10 1809 is the one build whose uxtheme ordinal 135 is AllowDarkModeForApp, which
/// takes a bool; every later build has SetPreferredAppMode there, which takes the mode.
const BOOL_APP_MODE_BUILD: u32 = 17763;
/// What ordinal 135 is called with on `build` for an app that wants dark (`enabled`) or light
/// menus: the mode ForceDark or ForceLight, or on 1809 the bool that allows dark menus or not.
/// The mode numbers would both read as true there, and the menus would follow the desktop.
fn app_mode_argument(build: u32, enabled: bool) -> i32 {
    if build == BOOL_APP_MODE_BUILD {
        enabled as i32
    } else if enabled {
        2
    } else {
        3
    }
}
/// Opts the process into the shell colour scheme so comctl32 draws menus,
/// combo boxes and list headers dark too. The app's own setting decides, not the
/// desktop's: ForceDark keeps popup menus dark on a light desktop and ForceLight
/// keeps a light dialog light on a dark one. Windows 10 1809 has no such modes: it can
/// allow dark menus, which then follow a dark desktop, or disallow them.
pub(super) unsafe fn dark_app_mode(enabled: bool) {
    if let Some(set_mode) = set_preferred_app_mode() {
        set_mode(app_mode_argument(windows_build(), enabled));
    }
    if let Some(flush) = flush_menu_themes() {
        flush();
    }
}
/// Passes the dark title bar setting to `set`, which stores one attribute and
/// answers its HRESULT. Builds that do not know the documented attribute reject
/// it and take the setting under the older number, so that one is tried only
/// after a failure.
fn set_dark_caption_with(
    dark: bool,
    mut set: impl FnMut(u32, *const c_void) -> windows_sys::core::HRESULT,
) -> windows_sys::core::HRESULT {
    const DOCUMENTED: u32 = DWMWA_USE_IMMERSIVE_DARK_MODE as u32;
    const OLDER: u32 = 19;
    let value: BOOL = dark as BOOL;
    let value = &value as *const BOOL as *const c_void;
    let result = set(DOCUMENTED, value);
    if result >= 0 {
        return result;
    }
    set(OLDER, value)
}
/// Draws the title bar of `hwnd` in the dark or the light colours.
pub(super) unsafe fn set_dark_caption(hwnd: HWND, dark: bool) -> windows_sys::core::HRESULT {
    set_dark_caption_with(dark, |attribute, value| {
        DwmSetWindowAttribute(hwnd, attribute, value, size_of::<BOOL>() as u32)
    })
}
/// Whether the frame of `hwnd` is drawn as the active one. That is the
/// frame's own state: GetActiveWindow still names a window whose frame is drawn
/// inactive while another thread or process has the foreground.
unsafe fn frame_is_active(hwnd: HWND) -> bool {
    let mut info: WINDOWINFO = zeroed();
    info.cbSize = size_of::<WINDOWINFO>() as u32;
    GetWindowInfo(hwnd, &mut info) != 0 && info.dwWindowStatus & WS_ACTIVECAPTION != 0
}
/// Some builds repaint the title bar after a colour change only when the
/// activation state changes. Telling the window that it was deactivated and
/// activated again (or the other way round) makes the default window
/// procedure draw the title bar anew while the real activation and the focus
/// stay where they are. `active` is the state the frame had before the colour
/// change, which is the one it ends in. A window that is not shown has no
/// title bar to draw.
unsafe fn redraw_caption(hwnd: HWND, active: bool) {
    if IsWindowVisible(hwnd) == 0 {
        return;
    }
    SendMessageW(hwnd, WM_NCACTIVATE, !active as WPARAM, 0);
    SendMessageW(hwnd, WM_NCACTIVATE, active as WPARAM, 0);
}
/// Everything the colours of a window follow, as one value that is never null: the scheme, high
/// contrast, the accent and the system colours.
unsafe fn scheme_stamp(dark: bool) -> HANDLE {
    let mut hasher = DefaultHasher::new();
    (dark, high_contrast()).hash(&mut hasher);
    if modern() {
        let AccentShades { dark1, light2 } = accent_shades();
        (dark1, light2).hash(&mut hasher);
    }
    for index in COLOR_SCROLLBAR..=COLOR_MENUBAR {
        GetSysColor(index).hash(&mut hasher);
    }
    (hasher.finish() as usize | 1) as HANDLE
}
/// The window property that holds the `scheme_stamp` a window was coloured for.
fn stamp_prop() -> *const u16 {
    static NAME: std::sync::LazyLock<Vec<u16>> =
        std::sync::LazyLock::new(|| wide("SSDownload.Scheme"));
    NAME.as_ptr()
}
/// Has the next `apply_scheme` colour `hwnd` in any case: controls made since the last one have
/// no colours yet.
pub(super) unsafe fn clear_scheme_stamp(hwnd: HWND) {
    RemovePropW(hwnd, stamp_prop());
}
/// Gives `hwnd` the dark or the light colours, and what `own` sets for this kind of window only.
/// A window that has these colours already is left alone. A shown one keeps its picture until all
/// of them are set and is then painted once.
pub(super) unsafe fn apply_scheme(hwnd: HWND, dark: bool, own: impl FnOnce()) {
    let stamp = scheme_stamp(dark);
    if GetPropW(hwnd, stamp_prop()) == stamp {
        return;
    }
    SetPropW(hwnd, stamp_prop(), stamp);
    // SetWindowTheme can draw the frame active again, so the state to keep is
    // read before it.
    let framed = frame_is_active(hwnd);
    // Ending the pause shows a window, so one that is hidden gets none.
    let shown = IsWindowVisible(hwnd) != 0;
    if shown {
        SendMessageW(hwnd, WM_SETREDRAW, 0, 0);
    }
    let dark = dark && !high_contrast();
    set_dark_mode(hwnd, dark);
    own();
    // The title bar changes with the next picture of the screen, so it comes last.
    set_dark_caption(hwnd, dark);
    if shown {
        paint_again(hwnd);
        redraw_caption(hwnd, framed);
    }
}
unsafe fn set_dark_mode(hwnd: HWND, enabled: bool) {
    dark_app_mode(enabled);
    if let Some(allow) = allow_dark_mode_for_window() {
        allow(hwnd, enabled as BOOL);
    }
    SetPropW(
        hwnd,
        dark_prop(),
        if enabled {
            1usize as HANDLE
        } else {
            null_mut()
        },
    );
    let theme = wide("DarkMode_Explorer");
    SetWindowTheme(hwnd, if enabled { theme.as_ptr() } else { null() }, null());
    EnumChildWindows(hwnd, Some(theme_child), enabled as LPARAM);
    // A tooltip is no child of the window it belongs to.
    for tip in owned_windows(hwnd) {
        if window_class(tip) == "tooltips_class32" {
            theme_tooltip(tip, enabled);
        }
    }
    // Modern paints the job list itself (`refresh_main_surfaces`).
    let list = GetDlgItem(hwnd, ID_JOB_LIST);
    if !list.is_null() && !modern() {
        let bg = if enabled {
            0x202020
        } else {
            GetSysColor(COLOR_WINDOW)
        };
        let fg = if enabled {
            0xeeeeee
        } else {
            GetSysColor(COLOR_WINDOWTEXT)
        };
        SendMessageW(list, LVM_SETBKCOLOR, 0, bg as isize);
        SendMessageW(list, LVM_SETTEXTBKCOLOR, 0, bg as isize);
        SendMessageW(list, LVM_SETTEXTCOLOR, 0, fg as isize);
        // The themed grid lines stay light whatever the subtheme, and there is
        // no message to recolour them: the dark table drops them, light keeps
        // them.
        let styles = SendMessageW(list, LVM_GETEXTENDEDLISTVIEWSTYLE, 0, 0) as u32;
        let wanted = if enabled {
            styles & !LVS_EX_GRIDLINES
        } else {
            styles | LVS_EX_GRIDLINES
        };
        if wanted != styles {
            SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, wanted as isize);
        }
    }
}
unsafe fn theme_tooltip(tip: HWND, dark: bool) {
    let theme = wide("DarkMode_Explorer");
    SetWindowTheme(tip, if dark { theme.as_ptr() } else { null() }, null());
}
/// Applies the colour scheme to every descendant, including the list header
/// which is nested inside the list view rather than owned by the window.
pub(super) unsafe extern "system" fn theme_child(child: HWND, lparam: LPARAM) -> BOOL {
    let enabled = lparam != 0;
    let theme = wide("DarkMode_Explorer");
    let combo_theme = wide("DarkMode_CFD");
    // Combo boxes only follow the colour scheme under their own subtheme.
    let child_theme = if window_class(child).eq_ignore_ascii_case("ComboBox") {
        &combo_theme
    } else {
        &theme
    };
    SetWindowTheme(
        child,
        if enabled {
            child_theme.as_ptr()
        } else {
            null()
        },
        null(),
    );
    // The tooltip of a list has no owner.
    if window_class(child).eq_ignore_ascii_case("SysListView32") {
        let tip = SendMessageW(child, LVM_GETTOOLTIPS, 0, 0) as HWND;
        if !tip.is_null() {
            theme_tooltip(tip, enabled);
        }
    }
    // A client edge is a light frame in dark mode with no message to recolour
    // it, so those children paint their own frame.
    if enabled && (GetWindowLongPtrW(child, GWL_EXSTYLE) as u32 & WS_EX_CLIENTEDGE) != 0 {
        subclass(child, frame_proc);
    }
    // A progress bar has no dark subtheme either.
    if enabled && window_class(child).eq_ignore_ascii_case("msctls_progress32") {
        subclass(child, progress_proc);
    }
    SendMessageW(child, WM_THEMECHANGED, 0, 0);
    1
}

pub(super) const D_URLS: i32 = 2001;
pub(super) const D_DIR: i32 = 2002;
pub(super) const D_BROWSE: i32 = 2003;
pub(super) const D_FILENAME: i32 = 2004;
pub(super) const D_KIND: i32 = 2005;
pub(super) const D_CONNECTIONS: i32 = 2006;
pub(super) const D_CHECKSUM: i32 = 2007;
pub(super) const D_SCHEDULE: i32 = 2008;
pub(super) const D_ADD_OK: i32 = 2009;
pub(super) const D_ADD_ANALYZE: i32 = 2010;
pub(super) const D_ADVANCED: i32 = 2011;
pub(super) const D_CANCEL: i32 = 2099;
pub(super) const D_ERROR: i32 = 2098;
/// Shared modal dialog metrics, in 96 dpi logical units before scale().
pub(super) const DIALOG_MARGIN: i32 = 12;
pub(super) const DIALOG_GAP: i32 = 8;
pub(super) const DIALOG_ROW: i32 = 24;
/// The room a push button keeps around its text, both sides together.
pub(super) const BUTTON_TEXT_PADDING: i32 = 20;
/// Paints the whole tab strip: background, titles and the selected underline.
/// The control's own paint draws a themed band under the items, which shows as
/// a dark line on the light dialog, so the strip is painted here in both
/// themes. Hit testing, selection and the TCM messages stay with comctl32.
pub(super) unsafe fn paint_tabs(hwnd: HWND, dc: HDC) {
    let mut client: RECT = zeroed();
    if GetClientRect(hwnd, &mut client) == 0 {
        return;
    }
    let buffer = PaintBuffer::new(dc, client);
    let dc = buffer.dc();
    let dpi = GetDpiForWindow(hwnd).max(96);
    if modern() {
        paint_selector_tabs(hwnd, dc, &client, dpi);
        return;
    }
    let dark = scheme_dark(hwnd);
    let palette = tab_palette(dark);
    FillRect(dc, &client, palette.background);
    let focus_shown = GetFocus() == hwnd
        && SendMessageW(hwnd, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEFOCUS == 0;
    let font = SendMessageW(hwnd, WM_GETFONT, 0, 0);
    let previous = if font == 0 {
        null_mut()
    } else {
        SelectObject(dc, font as HGDIOBJ)
    };
    SetBkMode(dc, TRANSPARENT as i32);
    let selected = SendMessageW(hwnd, TCM_GETCURSEL, 0, 0) as i32;
    for index in 0..SendMessageW(hwnd, TCM_GETITEMCOUNT, 0, 0) as i32 {
        let mut rect: RECT = zeroed();
        if SendMessageW(
            hwnd,
            TCM_GETITEMRECT,
            index as usize,
            &mut rect as *mut _ as isize,
        ) == 0
        {
            continue;
        }
        let mut title = tab_title(hwnd, index);
        SetTextColor(
            dc,
            if index == selected {
                palette.text_color
            } else {
                palette.muted_color
            },
        );
        let mut text = rect;
        text.top += scale(2, dpi);
        DrawTextW(
            dc,
            title.as_mut_ptr(),
            -1,
            &mut text,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        if index == selected {
            let bar = RECT {
                left: rect.left + scale(6, dpi),
                top: rect.bottom - scale(3, dpi),
                right: rect.right - scale(6, dpi),
                bottom: rect.bottom,
            };
            FillRect(dc, &bar, palette.text);
            if focus_shown {
                let ring = inflate(rect, -scale(2, dpi), -scale(2, dpi));
                if dark {
                    draw_dotted(dc, &ring, DARK_TEXT);
                } else {
                    DrawFocusRect(dc, &ring);
                }
            }
        }
    }
    if !previous.is_null() {
        SelectObject(dc, previous);
    }
}
/// Modern's tabs in the WinUI SelectorBar look: labels on the main window's
/// base layer or on a dialog's content card, the selected one in the primary
/// text colour over a short accent pill, and a focus ring around it while the
/// strip has the keyboard focus.
unsafe fn paint_selector_tabs(hwnd: HWND, dc: HDC, client: &RECT, dpi: u32) {
    let palette = main_palette(GetParent(hwnd));
    let surface = if GetDlgCtrlID(hwnd) == ID_JOB_TABS {
        palette.base
    } else {
        palette.card
    };
    fill_colour(dc, client, surface);
    let font = SendMessageW(hwnd, WM_GETFONT, 0, 0);
    let previous = if font == 0 {
        null_mut()
    } else {
        SelectObject(dc, font as HGDIOBJ)
    };
    SetBkMode(dc, TRANSPARENT as i32);
    let selected = SendMessageW(hwnd, TCM_GETCURSEL, 0, 0) as i32;
    let focus_shown = GetFocus() == hwnd
        && SendMessageW(hwnd, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEFOCUS == 0;
    let hot = GetPropW(hwnd, tab_hot_prop()) as isize as i32 - 1;
    for index in 0..SendMessageW(hwnd, TCM_GETITEMCOUNT, 0, 0) as i32 {
        let mut rect: RECT = zeroed();
        if SendMessageW(
            hwnd,
            TCM_GETITEMRECT,
            index as usize,
            &mut rect as *mut _ as isize,
        ) == 0
        {
            continue;
        }
        // A hovered tab that is not the selected one gets the subtle fill.
        let hovered = index == hot && index != selected;
        if hovered && !high_contrast() {
            round_rect(
                dc,
                &inflate(rect, -scale(2, dpi), -scale(2, dpi)),
                scale(CORNER, dpi),
                palette.hover,
                None,
            );
        }
        if index == selected && focus_shown {
            focus_plate(
                dc,
                &inflate(rect, -scale(2, dpi), -scale(2, dpi)),
                scale(CORNER, dpi),
                dpi,
                &palette,
                surface,
            );
        }
        let mut title = tab_title(hwnd, index);
        let length = title.iter().position(|&c| c == 0).unwrap_or(title.len());
        SetTextColor(
            dc,
            if index == selected || hovered {
                palette.text
            } else {
                palette.secondary
            },
        );
        // The label starts TAB_PAD in, so the layout can line the first one
        // up with the page text.
        let mut text = RECT {
            left: rect.left + scale(TAB_PAD, dpi),
            bottom: rect.bottom - scale(4, dpi),
            ..rect
        };
        let label_w = label_width(dc, &String::from_utf16_lossy(&title[..length]));
        DrawTextW(
            dc,
            title.as_mut_ptr(),
            length as i32,
            &mut text,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        if index == selected {
            let centre = rect.left + scale(TAB_PAD, dpi) + label_w / 2;
            let pill = RECT {
                left: centre - scale(8, dpi),
                top: rect.bottom - scale(7, dpi),
                right: centre + scale(8, dpi),
                bottom: rect.bottom - scale(4, dpi),
            };
            round_rect(dc, &pill, scale(1, dpi), palette.accent, None);
        }
    }
    if !previous.is_null() {
        SelectObject(dc, previous);
    }
}
pub(super) unsafe extern "system" fn tabs_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut paint: PAINTSTRUCT = zeroed();
            let dc = BeginPaint(hwnd, &mut paint);
            paint_tabs(hwnd, dc);
            EndPaint(hwnd, &paint);
            return 0;
        }
        WM_PRINTCLIENT => {
            paint_tabs(hwnd, wparam as HDC);
            return 0;
        }
        WM_PRINT if lparam as u32 & PRF_CLIENT as u32 != 0 => {
            paint_tabs(hwnd, wparam as HDC);
            return 0;
        }
        WM_ERASEBKGND => return 1,
        // The focus ring follows the keyboard focus.
        WM_SETFOCUS | WM_KILLFOCUS => {
            InvalidateRect(hwnd, null(), 0);
        }
        // Modern's tabs show the one under the pointer.
        WM_MOUSEMOVE if modern() => {
            let mut hit = TCHITTESTINFO {
                pt: POINT {
                    x: loword(lparam as usize) as i16 as i32,
                    y: hiword(lparam as usize) as i16 as i32,
                },
                flags: 0,
            };
            let index = SendMessageW(hwnd, TCM_HITTEST, 0, &mut hit as *mut _ as isize) as i32;
            if index + 1 != GetPropW(hwnd, tab_hot_prop()) as isize as i32 {
                SetPropW(hwnd, tab_hot_prop(), (index + 1) as isize as HANDLE);
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut track);
                InvalidateRect(hwnd, null(), 0);
            }
        }
        WM_MOUSELEAVE if modern() => {
            RemovePropW(hwnd, tab_hot_prop());
            InvalidateRect(hwnd, null(), 0);
        }
        WM_NCDESTROY => {
            RemovePropW(hwnd, tab_hot_prop());
        }
        _ => {}
    }
    call_previous(hwnd, msg, wparam, lparam)
}
/// The window property holding the hovered tab's index plus one.
fn tab_hot_prop() -> *const u16 {
    static NAME: std::sync::LazyLock<Vec<u16>> =
        std::sync::LazyLock::new(|| wide("SSDownload.TabHot"));
    NAME.as_ptr()
}
/// Progress bars keep the themed light fill in dark mode; the bar is painted
/// here with the palette's surface and accent, border included.
pub(super) unsafe fn paint_progress(hwnd: HWND, dc: HDC) {
    let mut client: RECT = zeroed();
    if GetClientRect(hwnd, &mut client) == 0 {
        return;
    }
    let buffer = PaintBuffer::new(dc, client);
    let dc = buffer.dc();
    FillRect(dc, &client, palette_brush(DARK_SURFACE));
    let mut range = PBRANGE {
        iLow: 0,
        iHigh: 100,
    };
    SendMessageW(hwnd, PBM_GETRANGE, 1, &mut range as *mut _ as isize);
    let position = SendMessageW(hwnd, PBM_GETPOS, 0, 0) as i32;
    let span = (range.iHigh - range.iLow).max(1);
    let width = (client.right - client.left - 2).max(0);
    // A marquee bar is repainted on each step of its sweep timer (`schedule_sweep`).
    let (start, end) = if GetWindowLongW(hwnd, GWL_STYLE) as u32 & PBS_MARQUEE != 0 {
        processing_sweep(sweep_clock(), width)
    } else {
        (
            0,
            ((position - range.iLow).clamp(0, span) as i64 * width as i64 / span as i64) as i32,
        )
    };
    if end > start {
        let bar = RECT {
            left: client.left + 1 + start,
            top: client.top + 1,
            right: client.left + 1 + end,
            bottom: client.bottom - 1,
        };
        FillRect(dc, &bar, palette_brush(DARK_ACCENT));
    }
    let line = palette_brush(DARK_BORDER);
    for frame in [
        RECT {
            left: client.left,
            top: client.top,
            right: client.right,
            bottom: client.top + 1,
        },
        RECT {
            left: client.left,
            top: client.bottom - 1,
            right: client.right,
            bottom: client.bottom,
        },
        RECT {
            left: client.left,
            top: client.top,
            right: client.left + 1,
            bottom: client.bottom,
        },
        RECT {
            left: client.right - 1,
            top: client.top,
            right: client.right,
            bottom: client.bottom,
        },
    ] {
        if frame.right > frame.left && frame.bottom > frame.top {
            FillRect(dc, &frame, line);
        }
    }
}
pub(super) unsafe extern "system" fn progress_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // A frame already scheduled must be consumed whatever the scheme is by now, or the
    // timer repeats for ever once the bar no longer paints itself.
    if msg == WM_TIMER && wparam == BAR_SWEEP_TIMER {
        sweep_due(hwnd);
        return 0;
    }
    if scheme_dark(hwnd) {
        match msg {
            WM_PAINT => {
                let mut paint: PAINTSTRUCT = zeroed();
                let dc = BeginPaint(hwnd, &mut paint);
                paint_progress(hwnd, dc);
                EndPaint(hwnd, &paint);
                schedule_sweep(hwnd);
                return 0;
            }
            WM_PRINTCLIENT => {
                paint_progress(hwnd, wparam as HDC);
                return 0;
            }
            WM_PRINT if lparam as u32 & PRF_CLIENT as u32 != 0 => {
                paint_progress(hwnd, wparam as HDC);
                return 0;
            }
            WM_ERASEBKGND => return 1,
            _ => {}
        }
    }
    call_previous(hwnd, msg, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::{
        app_mode_argument, processing_sweep, progress_colour, progress_fraction, resolve_dark,
        set_dark_caption_with, split_mnemonic, windows_build, SWEEP_ONE_WAY_MS,
    };
    use crate::model::{ColorMode, JobState};

    #[test]
    fn follow_windows_is_dark_only_while_windows_shows_apps_dark() {
        // AppsUseLightTheme: missing, dark, light, a value Windows does not write.
        for (value, dark) in [
            (None, false),
            (Some(0), true),
            (Some(1), false),
            (Some(2), false),
        ] {
            assert_eq!(
                resolve_dark(ColorMode::System, false, || value),
                dark,
                "AppsUseLightTheme {value:?}"
            );
        }
    }

    #[test]
    fn light_and_dark_ignore_the_app_mode_of_windows() {
        for value in [None, Some(0), Some(1)] {
            assert!(
                !resolve_dark(ColorMode::Light, false, || value),
                "{value:?}"
            );
            assert!(resolve_dark(ColorMode::Dark, false, || value), "{value:?}");
        }
        let unread = || -> Option<u32> { panic!("the app mode of Windows was read") };
        assert!(!resolve_dark(ColorMode::Light, false, unread));
        assert!(resolve_dark(ColorMode::Dark, false, unread));
    }

    #[test]
    fn high_contrast_keeps_every_mode_light() {
        for mode in [ColorMode::Light, ColorMode::Dark, ColorMode::System] {
            for value in [None, Some(0), Some(1)] {
                assert!(
                    !resolve_dark(mode, true, || value),
                    "{mode:?}, AppsUseLightTheme {value:?}"
                );
            }
        }
    }

    #[test]
    fn windows_10_1809_is_told_dark_or_light_as_a_bool_and_every_other_build_as_a_mode() {
        // ForceDark and ForceLight.
        for build in [17134, 18362, 19041, 19045, 22000, 26100, 26200] {
            assert_eq!(app_mode_argument(build, true), 2, "build {build}: dark");
            assert_eq!(app_mode_argument(build, false), 3, "build {build}: light");
        }
        // AllowDarkModeForApp(TRUE) and AllowDarkModeForApp(FALSE).
        assert_eq!(app_mode_argument(17763, true), 1);
        assert_eq!(app_mode_argument(17763, false), 0);
        // A build that could not be read gets the modes.
        assert_eq!(app_mode_argument(0, true), 2);
        assert_eq!(app_mode_argument(0, false), 3);
    }

    #[test]
    fn the_build_comes_from_windows_and_not_from_the_compatibility_answer() {
        // GetVersionEx tells a program without a manifest, such as this test, that it runs on
        // Windows 8 (build 9200).
        assert!(windows_build() >= 10240, "build {}", windows_build());
    }

    /// The attributes the title bar setting is stored under, in the order they
    /// are tried, with the value each call carries.
    fn caption_calls(dark: bool, answers: [i32; 2]) -> (Vec<(u32, i32)>, i32) {
        let mut calls = Vec::new();
        let result = set_dark_caption_with(dark, |attribute, value| {
            calls.push((attribute, unsafe { *(value as *const i32) }));
            answers[calls.len() - 1]
        });
        (calls, result)
    }

    #[test]
    fn the_older_title_bar_attribute_is_tried_only_after_the_documented_one_fails() {
        const REJECTED: i32 = 0x8007_0057_u32 as i32;
        for dark in [true, false] {
            let value = dark as i32;
            // The older attribute would fail too, and is not asked.
            assert_eq!(
                caption_calls(dark, [0, REJECTED]),
                (vec![(20, value)], 0),
                "dark {dark}: the documented attribute is accepted"
            );
            assert_eq!(
                caption_calls(dark, [REJECTED, 0]),
                (vec![(20, value), (19, value)], 0),
                "dark {dark}: the documented attribute is rejected, the older one is accepted"
            );
            assert_eq!(
                caption_calls(dark, [REJECTED, REJECTED]),
                (vec![(20, value), (19, value)], REJECTED),
                "dark {dark}: both are rejected and the failure is reported"
            );
        }
    }

    #[test]
    fn a_processing_bar_sweeps_to_the_far_end_and_back() {
        let at = |clock| processing_sweep(clock, 300);
        assert_eq!(at(0), (0, 100));
        assert_eq!(at(SWEEP_ONE_WAY_MS / 2), (100, 200));
        assert_eq!(at(SWEEP_ONE_WAY_MS), (200, 300));
        assert_eq!(at(SWEEP_ONE_WAY_MS * 3 / 2), (100, 200));
        assert_eq!(at(SWEEP_ONE_WAY_MS * 2), (0, 100));
        assert!(at(SWEEP_ONE_WAY_MS / 4).0 < at(SWEEP_ONE_WAY_MS / 2).0);
        assert!(at(SWEEP_ONE_WAY_MS * 5 / 4).0 > at(SWEEP_ONE_WAY_MS * 3 / 2).0);
        assert_eq!(processing_sweep(500, 0), (0, 0));
        assert_eq!(processing_sweep(500, 2), (0, 1));
    }

    /// WCAG relative luminance of a COLORREF (0x00BBGGRR).
    fn luminance(colour: u32) -> f64 {
        let channel = |shift: u32| {
            let value = ((colour >> shift) & 0xff) as f64 / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(0) + 0.7152 * channel(8) + 0.0722 * channel(16)
    }

    /// The progress cell text is redrawn in white over the fill, so every fill must keep
    /// normal-text contrast (4.5:1) with white.
    #[test]
    fn white_cell_text_is_readable_on_every_progress_fill() {
        for state in [
            JobState::Queued,
            JobState::Scheduled,
            JobState::Connecting,
            JobState::Downloading,
            JobState::Processing,
            JobState::Paused,
            JobState::AwaitingSource,
            JobState::Completed,
            JobState::Failed,
            JobState::Cancelled,
        ] {
            let contrast = 1.05 / (luminance(progress_colour(state)) + 0.05);
            assert!(contrast >= 4.5, "{state:?} fill contrast {contrast:.2}");
        }
    }

    #[test]
    fn finished_and_failed_jobs_fill_the_whole_cell() {
        for state in [JobState::Completed, JobState::Failed, JobState::Cancelled] {
            assert_eq!(progress_fraction(state, 10, Some(100)), Some(1.0));
            assert_eq!(progress_fraction(state, 0, None), Some(1.0));
        }
        assert_eq!(
            progress_fraction(JobState::Downloading, 25, Some(100)),
            Some(0.25)
        );
        assert_eq!(
            progress_fraction(JobState::Paused, 300, Some(100)),
            Some(1.0)
        );
        // A live recording has no total: nothing to fill until it ends.
        assert_eq!(progress_fraction(JobState::Downloading, 5_000, None), None);
        assert_eq!(progress_fraction(JobState::Queued, 0, Some(0)), None);
    }

    #[test]
    fn mnemonic_index_counts_characters_not_bytes() {
        // The marker follows a two-byte letter, so a byte offset would underline
        // the wrong letter of the Turkish "Downloads" caption.
        let (title, at) = split_mnemonic("İ&ndirme");
        assert_eq!(title, "İndirme");
        assert_eq!(title.chars().nth(at.unwrap()), Some('n'));
        let (title, at) = split_mnemonic("&Dosya");
        assert_eq!((title.as_str(), at), ("Dosya", Some(0)));
        let (title, at) = split_mnemonic("A&raçlar");
        assert_eq!(title.chars().nth(at.unwrap()), Some('r'));
    }

    #[test]
    fn mnemonic_marker_handles_literal_ampersands_and_missing_markers() {
        assert_eq!(split_mnemonic("Help"), ("Help".to_string(), None));
        assert_eq!(
            split_mnemonic("Tom && Jerry"),
            ("Tom & Jerry".to_string(), None)
        );
        assert_eq!(
            split_mnemonic("Save &&&As"),
            ("Save &As".to_string(), Some(6))
        );
        // A trailing marker has no letter to underline.
        assert_eq!(split_mnemonic("File&"), ("File".to_string(), None));
    }
}
