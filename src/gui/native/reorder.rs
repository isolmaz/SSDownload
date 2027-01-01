//! Rows of the download list dragged to another place in the queue: the line that marks where they
//! go, the scrolling at the edges of the list, and the move itself.

use super::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetCapture;

/// Scrolls the list and paints the mark again while rows are dragged.
pub(super) const TIMER_DRAG: usize = 4;
const DRAG_TICK_MS: u32 = 100;
/// How far the mark reaches to each side of its gap, in 96-dpi pixels.
const MARK: i32 = 1;

pub(super) struct RowDrag {
    /// The dragged downloads in queue order.
    ids: Vec<String>,
    /// The pointer in the client area of the list.
    at: POINT,
    /// Where the mark was painted last, from the top of the list's client area.
    mark: Option<i32>,
}

pub(super) unsafe fn begin_row_drag(ui: &mut MainUi) {
    let ids = selected_ids(ui);
    if ids.is_empty() {
        return;
    }
    let mut at: POINT = zeroed();
    GetCursorPos(&mut at);
    ScreenToClient(ui.list, &mut at);
    ui.dragging = Some(RowDrag {
        ids,
        at,
        mark: None,
    });
    SetCapture(ui.hwnd);
    SetCursor(LoadCursorW(null_mut(), IDC_SIZENS));
    SetTimer(ui.hwnd, TIMER_DRAG, DRAG_TICK_MS, None);
}

/// Follows the pointer; `position` is that of a mouse message of the main window.
pub(super) unsafe fn move_row_drag(ui: &mut MainUi, position: LPARAM) {
    let at = list_point(ui, position);
    if let Some(drag) = ui.dragging.as_mut() {
        drag.at = at;
    }
    show_mark(ui);
}

/// Scrolls by a row while the pointer is at the upper or lower edge of the list or past it.
pub(super) unsafe fn tick_row_drag(ui: &mut MainUi) {
    let Some(y) = ui.dragging.as_ref().map(|drag| drag.at.y) else {
        return;
    };
    if let Some((_, row)) = top_row(ui) {
        let height = row.bottom - row.top;
        let mut client: RECT = zeroed();
        GetClientRect(ui.list, &mut client);
        let step = if y < row.top + height / 2 {
            -height
        } else if y >= client.bottom - height / 2 {
            height
        } else {
            0
        };
        if step != 0 {
            erase_mark(ui);
            SendMessageW(ui.list, LVM_SCROLL, 0, step as LPARAM);
        }
    }
    show_mark(ui);
}

/// Moves the dragged rows to the gap under the pointer and ends the drag.
pub(super) unsafe fn drop_rows(ui: &mut MainUi, position: LPARAM) {
    let at = list_point(ui, position);
    let action = ui.dragging.as_ref().and_then(|drag| {
        let slot = slot_at(ui, at)?;
        let queue: Vec<&str> = ui.snapshot.jobs.iter().map(|job| job.id.as_str()).collect();
        drop_action(&ui.visible_ids, &queue, &drag.ids, slot)
    });
    cancel_row_drag(ui);
    if let Some(action) = action {
        dispatch(ui, action);
    }
}

/// Ends the drag and leaves the rows where they are.
pub(super) unsafe fn cancel_row_drag(ui: &mut MainUi) {
    erase_mark(ui);
    if ui.dragging.take().is_some() {
        KillTimer(ui.hwnd, TIMER_DRAG);
        if GetCapture() == ui.hwnd {
            ReleaseCapture();
        }
    }
}

/// Paints the mark in the gap the dragged rows would go to.
unsafe fn show_mark(ui: &mut MainUi) {
    let Some(at) = ui.dragging.as_ref().map(|drag| drag.at) else {
        return;
    };
    let mark = slot_at(ui, at).and_then(|slot| {
        let (first, row) = top_row(ui)?;
        let below_top = (slot as i32 - first as i32) * (row.bottom - row.top);
        // The mark of the first gap stays off the header, which the list does not repaint.
        Some(row.top + below_top.max(scale(MARK, ui.dpi)))
    });
    if ui.dragging.as_ref().is_some_and(|drag| drag.mark != mark) {
        erase_mark(ui);
    }
    if let Some(y) = mark {
        let dc = GetDC(ui.list);
        FillRect(dc, &mark_area(ui, y), GetSysColorBrush(COLOR_HIGHLIGHT));
        ReleaseDC(ui.list, dc);
    }
    if let Some(drag) = ui.dragging.as_mut() {
        drag.mark = mark;
    }
}

unsafe fn erase_mark(ui: &mut MainUi) {
    if let Some(y) = ui.dragging.as_mut().and_then(|drag| drag.mark.take()) {
        InvalidateRect(ui.list, &mark_area(ui, y), 0);
        UpdateWindow(ui.list);
    }
}

unsafe fn mark_area(ui: &MainUi, y: i32) -> RECT {
    let mut area: RECT = zeroed();
    GetClientRect(ui.list, &mut area);
    let half = scale(MARK, ui.dpi);
    area.top = y - half;
    area.bottom = y + half;
    area
}

/// The point of a mouse message of the main window, in the client area of the list.
unsafe fn list_point(ui: &MainUi, position: LPARAM) -> POINT {
    let mut at = POINT {
        x: loword(position as usize) as i16 as i32,
        y: hiword(position as usize) as i16 as i32,
    };
    MapWindowPoints(ui.hwnd, ui.list, &mut at, 1);
    at
}

/// The index and the place of the first row on screen.
unsafe fn top_row(ui: &MainUi) -> Option<(usize, RECT)> {
    let index = SendMessageW(ui.list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
    let mut row = RECT {
        left: LVIR_BOUNDS as i32,
        ..zeroed()
    };
    let found = SendMessageW(
        ui.list,
        LVM_GETITEMRECT,
        index,
        &mut row as *mut _ as LPARAM,
    ) != 0;
    (found && row.bottom > row.top).then_some((index, row))
}

/// The gap between two rows that `at` is nearest to, `None` outside the list.
unsafe fn slot_at(ui: &MainUi, at: POINT) -> Option<usize> {
    let mut client: RECT = zeroed();
    GetClientRect(ui.list, &mut client);
    let (first, row) = top_row(ui)?;
    (PtInRect(&client, at) != 0).then(|| {
        let height = row.bottom - row.top;
        drop_slot(at.y - row.top, height, first, ui.visible_ids.len())
    })
}

/// The gap nearest to a point `y` below the top of row `first`, for `count` rows of `height`: gap 0
/// is above the first row of the list and gap `count` below its last one.
fn drop_slot(y: i32, height: i32, first: usize, count: usize) -> usize {
    let gap = first as i32 + (y + height / 2).div_euclid(height);
    gap.clamp(first as i32, count as i32) as usize
}

/// What puts the `dragged` downloads into the gap `slot` of the `visible` rows, `None` when they
/// are there already. `queue` is every download in order, also those a filter hides.
fn drop_action(
    visible: &[String],
    queue: &[&str],
    dragged: &[String],
    slot: usize,
) -> Option<Action> {
    let moving: HashSet<&str> = dragged.iter().map(String::as_str).collect();
    let (above, below) = visible.split_at(slot);
    let stays = |id: &&String| !moving.contains(id.as_str());
    let rest: Vec<&str> = queue
        .iter()
        .copied()
        .filter(|id| !moving.contains(id))
        .collect();
    let place = |id: &str| rest.iter().position(|other| *other == id);
    // Before the row under the gap; with none, right after the row above it, which can have
    // hidden downloads behind it.
    let at = match below.iter().find(stays) {
        Some(id) => place(id)?,
        None => place(above.iter().rev().find(stays)?)? + 1,
    };
    let (before, after) = rest.split_at(at);
    let moved = before
        .iter()
        .copied()
        .chain(dragged.iter().map(String::as_str))
        .chain(after.iter().copied());
    if moved.eq(queue.iter().copied()) {
        return None;
    }
    let ids = dragged.to_vec();
    Some(match after.first() {
        Some(target) => Action::MoveBefore {
            ids,
            target: target.to_string(),
        },
        None => Action::Reorder { ids, top: false },
    })
}
