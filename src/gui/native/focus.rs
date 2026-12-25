//! The control that has the keyboard in a window of the app. When a window becomes active,
//! Windows gives the focus to the window itself, where keys reach no control.

use super::*;
use std::cell::Cell;

/// Notes which control of `window` has the focus while the window stops being the active one.
pub(super) unsafe fn keep_focus(window: HWND, kept: &Cell<HWND>) {
    let focus = GetFocus();
    if IsChild(window, focus) != 0 {
        kept.set(focus);
    }
}

/// Hands the focus `window` got on to the control that had it last, or to `first` when that one
/// cannot take it.
pub(super) unsafe fn pass_focus(window: HWND, kept: &Cell<HWND>, first: HWND) {
    let last = kept.get();
    let usable =
        IsChild(window, last) != 0 && IsWindowVisible(last) != 0 && IsWindowEnabled(last) != 0;
    let target = if usable { last } else { first };
    if !target.is_null() {
        SetFocus(target);
    }
}

/// The control a dialog opens on: the first one in Tab order that is no button and no check box,
/// so that a key typed too early changes nothing. New download with links in it opens on the
/// button that downloads them. Null when a dialog has nothing else.
pub(super) unsafe fn opening_control(dlg: &DialogUi) -> HWND {
    if matches!(&dlg.kind, DialogKind::Add(f) if !f.initial.is_empty()) {
        return GetDlgItem(dlg.hwnd, D_ADD_OK);
    }
    let mut control = GetWindow(dlg.hwnd, GW_CHILD);
    while !control.is_null() {
        let style = GetWindowLongPtrW(control, GWL_STYLE) as u32;
        if style & (WS_TABSTOP | WS_VISIBLE | WS_DISABLED) == WS_TABSTOP | WS_VISIBLE
            && !window_class(control).eq_ignore_ascii_case("Button")
        {
            return control;
        }
        control = GetWindow(control, GW_HWNDNEXT);
    }
    null_mut()
}

/// Enables or disables `control`. One that has the focus hands it on first: Windows takes the
/// focus from a disabled control and gives it to none, and no key reaches the window then.
pub(super) unsafe fn enable_control(control: HWND, enabled: bool) {
    if !enabled {
        hand_on_focus(control);
    }
    EnableWindow(control, enabled as BOOL);
}

/// Shows or hides `control`. One that has the focus hands it on before it hides.
pub(super) unsafe fn show_control(control: HWND, shown: bool) {
    if !shown {
        hand_on_focus(control);
    }
    ShowWindow(control, if shown { SW_SHOW } else { SW_HIDE });
}

/// Moves the focus from `control`, or from a part of it, to the next control in Tab order that
/// can take it.
unsafe fn hand_on_focus(control: HWND) {
    let focus = GetFocus();
    if focus.is_null() || (focus != control && IsChild(control, focus) == 0) {
        return;
    }
    let next = GetNextDlgTabItem(GetParent(control), control, 0);
    if !next.is_null() && next != control {
        SetFocus(next);
    }
}
