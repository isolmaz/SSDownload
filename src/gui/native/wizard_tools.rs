//! The second page of the setup wizard: the install of the media tools, which runs in the
//! background whether the page is open or not.

use super::*;

/// The space under the title, in epx.
const TITLE_GAP: i32 = 4;

/// How the install stands.
#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Running,
    Ready,
    Failed,
}

pub(super) struct WizardToolsFields {
    /// Why the install the page asked for did not start.
    pub(super) refused: Option<String>,
    /// What the page shows; `None` until its first refresh.
    stage: Option<Stage>,
    pub(super) title: HWND,
    note: HWND,
    pub(super) bar: HWND,
    /// The step of a running install, or why it failed.
    pub(super) step: HWND,
    retry: HWND,
    /// Leaves the page, as Escape does; the install goes on.
    leave: HWND,
    /// The title's semibold face; the window owns it.
    pub(super) title_font: HFONT,
}

impl WizardToolsFields {
    pub(super) fn new(refused: Option<String>) -> Self {
        Self {
            refused,
            stage: None,
            title: null_mut(),
            note: null_mut(),
            bar: null_mut(),
            step: null_mut(),
            retry: null_mut(),
            leave: null_mut(),
            title_font: null_mut(),
        }
    }
}

impl Drop for WizardToolsFields {
    fn drop(&mut self) {
        if !self.title_font.is_null() {
            unsafe { DeleteObject(self.title_font as HGDIOBJ) };
        }
    }
}

/// Ends the first page once its choices are saved: the window turns into the second page while
/// media tools are missing and closes otherwise. In developer mode the tools change only on
/// request, so there is no second page.
pub(super) unsafe fn leave_first_page(dlg: &mut DialogUi) {
    let snapshot = dlg.app.snapshot();
    let installed = crate::tools::status(dlg.app.paths())
        .iter()
        .all(|tool| tool.installed);
    if installed || snapshot.settings.debug_mode {
        DestroyWindow(dlg.hwnd);
        return;
    }
    // The page shows an install that runs or has failed already.
    let refused = if snapshot.installing_tools || snapshot.tools_error.is_some() {
        None
    } else {
        start_install(&dlg.app)
    };
    dlg.kind = DialogKind::WizardTools(WizardToolsFields::new(refused));
    dlg.design.1 = wizard_tools_window_height(modern());
    rebuild_dialog_controls(dlg);
    resize_dialog(dlg.hwnd, dlg.dpi, dlg.design.1);
}

/// The height of the page's window in epx. It has room for a sentence of two lines and a step of
/// three, so the window keeps its size while the steps change.
pub(super) const fn wizard_tools_window_height(modern: bool) -> i32 {
    let top = if modern { ADD_TOP } else { DIALOG_MARGIN };
    let text = (1 + 2 + 3) * ADD_LABEL;
    let gaps = TITLE_GAP + ADD_GROUP_GAP + JOB_BAR + ADD_LABEL_GAP;
    top + text + gaps + wizard_bottom(modern) + SETTINGS_FRAME + 3
}

/// Starts the install the application makes by itself, and tells why when it cannot start.
fn start_install(app: &App) -> Option<String> {
    let install = Action::InstallTools {
        request_id: None,
        force_update: false,
        automatic: true,
    };
    app.dispatch(install).err().map(|error| {
        crate::i18n::ui_format!(
            "Kurulum başlatılamadı: {e:#}",
            "The installation could not be started: {e:#}",
            e = error
        )
    })
}

/// Runs the install again after a failure.
pub(super) unsafe fn retry_install(dlg: &mut DialogUi) {
    let refused = start_install(&dlg.app);
    if let DialogKind::WizardTools(f) = &mut dlg.kind {
        f.refused = refused;
    }
    dialog_timer(dlg);
}

pub(super) unsafe fn create_wizard_tools(
    hwnd: HWND,
    font: HFONT,
    dpi: u32,
    f: &mut WizardToolsFields,
) {
    f.title = dialog_label(hwnd, font, "", 0);
    let (points, weight, faces) = card_font_spec(true, modern());
    f.title_font = make_face_font(dpi, points, weight, faces);
    apply_font(f.title, f.title_font);
    f.note = dialog_label(
        hwnd,
        font,
        crate::i18n::ui(
            "Video ve ses indirmeleri medya bileşenlerini kullanır; düz dosya indirmeleri onlarsız da çalışır.",
            "Video and audio downloads use the media components; plain file downloads work without them.",
        ),
        0,
    );
    f.bar = control(hwnd, "msctls_progress32", "", WS_CHILD | WS_VISIBLE, 0, 0);
    SendMessageW(f.bar, PBM_SETRANGE32, 0, 100);
    if modern() {
        subclass(f.bar, modern_progress_proc);
    }
    f.step = dialog_label(hwnd, font, "", 0);
    for label in [f.title, f.step] {
        set_alert_role(label);
    }
    f.retry = dialog_button(
        hwnd,
        font,
        crate::i18n::ui("Yeniden dene", "Try again"),
        ID_WIZARD_RETRY,
        false,
    );
    show_control(f.retry, false);
    f.leave = dialog_button(hwnd, font, "", D_CANCEL, true);
    SetFocus(f.leave);
    SetTimer(hwnd, TIMER_DIALOG, 300, None);
}

/// Shows how the install stands in `snapshot`.
pub(super) unsafe fn refresh_wizard_tools(
    dlg: &DialogUi,
    f: &mut WizardToolsFields,
    snapshot: &AppSnapshot,
) {
    let stage = if snapshot.installing_tools {
        f.refused = None;
        Stage::Running
    } else if f.refused.is_none() && snapshot.tools.iter().all(|tool| tool.installed) {
        Stage::Ready
    } else {
        Stage::Failed
    };
    let progress = snapshot
        .tool_progress
        .as_ref()
        .filter(|_| stage == Stage::Running);
    let percent = progress.and_then(tool_percent);
    let (title, leave, step) = match stage {
        Stage::Running => (
            crate::i18n::ui(
                "Video ve ses desteği kuruluyor",
                "Installing video and audio support",
            ),
            crate::i18n::ui("Arka planda sürdür", "Continue in the background"),
            progress.map(step_text).unwrap_or_default(),
        ),
        Stage::Ready => (
            crate::i18n::ui(
                "Video ve ses desteği hazır.",
                "Video and audio support is ready.",
            ),
            crate::i18n::ui("Bitir", "Finish"),
            String::new(),
        ),
        Stage::Failed => (
            crate::i18n::ui(
                "Video ve ses desteği kurulamadı",
                "Video and audio support could not be installed",
            ),
            crate::i18n::ui("Onlarsız devam et", "Continue without them"),
            f.refused
                .clone()
                .or_else(|| snapshot.tools_error.clone())
                .unwrap_or_default(),
        ),
    };
    let own = profile_text(&dlg.app.paths().base_dir, &snapshot.settings);
    let step = without_component_names(&step, &own);
    if text(f.step) != step {
        set_text(f.step, &step);
    }
    match stage {
        Stage::Running => show_bar(
            f.bar,
            percent.map(|percent| percent as usize),
            Some(JobState::Downloading),
        ),
        Stage::Ready => show_bar(f.bar, Some(100), Some(JobState::Completed)),
        Stage::Failed => {}
    }
    let new_stage = f.stage != Some(stage);
    if new_stage {
        f.stage = Some(stage);
        set_text(f.title, title);
        set_text(f.leave, leave);
        show_control(f.retry, stage == Stage::Failed);
        show_control(f.bar, stage != Stage::Failed);
    }
    if new_stage || text_height_at(f.step, dlg.dpi, page_width(dlg)) != height_of(dlg, f.step) {
        layout_dialog(dlg);
    }
    if new_stage {
        // The focus stays on the button, so a screen reader has to be told what changed.
        NotifyWinEvent(
            EVENT_SYSTEM_ALERT,
            f.title,
            OBJID_CLIENT,
            CHILDID_SELF as i32,
        );
        if stage == Stage::Failed {
            NotifyWinEvent(
                EVENT_SYSTEM_ALERT,
                f.step,
                OBJID_CLIENT,
                CHILDID_SELF as i32,
            );
        }
    }
}

/// The step an install is at: the component, what happens to it and how far that is.
fn step_text(progress: &ToolProgress) -> String {
    let body = notice_body(&progress.message, tool_percent(progress));
    if progress.name.is_empty() {
        body
    } else {
        format!("{}: {body}", progress.name)
    }
}

/// The left edge of the page's rows, in pixels.
fn page_left(dpi: u32) -> i32 {
    scale(if modern() { ADD_PAD } else { DIALOG_MARGIN }, dpi)
}

unsafe fn page_width(dlg: &DialogUi) -> i32 {
    let mut client: RECT = zeroed();
    GetClientRect(dlg.hwnd, &mut client);
    client.right - 2 * page_left(dlg.dpi)
}

unsafe fn height_of(dlg: &DialogUi, control: HWND) -> i32 {
    let rect = child_rect(dlg.hwnd, control);
    rect.bottom - rect.top
}

/// The rows of the page from its top: the title, what the tools are for, the bar and the step. The
/// reason of a failure takes the place of the bar. Each is a control, its top and its height; the
/// end of the last one follows.
unsafe fn page_rows(dlg: &DialogUi, f: &WizardToolsFields) -> ([(HWND, i32, i32); 4], i32) {
    let s = |value: i32| scale(value, dlg.dpi);
    let width = page_width(dlg);
    let height = |label: HWND| text_height_at(label, dlg.dpi, width);
    let title = (
        f.title,
        s(if modern() { ADD_TOP } else { DIALOG_MARGIN }),
        height(f.title),
    );
    let note = (f.note, title.1 + title.2 + s(TITLE_GAP), height(f.note));
    let bar = (f.bar, note.1 + note.2 + s(ADD_GROUP_GAP), s(JOB_BAR));
    let step_top = if f.stage == Some(Stage::Failed) {
        bar.1
    } else {
        bar.1 + bar.2 + s(ADD_LABEL_GAP)
    };
    let step = (f.step, step_top, height(f.step));
    ([title, note, bar, step], step.1 + step.2)
}

/// The page's content height in epx, with the band its buttons take at the bottom.
pub(super) unsafe fn wizard_tools_height(dlg: &DialogUi, f: &WizardToolsFields) -> i32 {
    let (_, end) = page_rows(dlg, f);
    (end * 96 + dlg.dpi as i32 - 1) / dlg.dpi as i32 + wizard_bottom(modern())
}

/// Lays the page out in a content area `h` pixels tall.
pub(super) unsafe fn layout_wizard_tools(dlg: &DialogUi, h: i32, f: &WizardToolsFields) {
    let s = |value: i32| scale(value, dlg.dpi);
    let (left, width) = (page_left(dlg.dpi), page_width(dlg));
    for (control, top, height) in page_rows(dlg, f).0 {
        MoveWindow(control, left, top, width, height, 1);
    }
    if modern() {
        move_id(
            dlg.hwnd,
            D_ERROR,
            left,
            h - s(ADD_FOOTER) - s(ADD_LABEL),
            width,
            s(ADD_LABEL),
        );
        command_bar(dlg, h, &[(ID_WIZARD_RETRY, 96), (D_CANCEL, 120)]);
        return;
    }
    let row = s(DIALOG_ROW);
    let mut right = left + width;
    for (id, least) in [(D_CANCEL, 110), (ID_WIZARD_RETRY, 92)] {
        let button = add_button_width(dlg, id, least);
        right -= button;
        move_id(dlg.hwnd, id, right, h - s(DIALOG_MARGIN) - row, button, row);
        right -= s(DIALOG_GAP);
    }
}
