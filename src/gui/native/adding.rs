//! Adding downloads for a dialog on a worker. The engine creates the target folder before it takes
//! a download, and a sleeping disk or an unreachable share holds that up for a long time.

use super::*;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize},
    mpsc::{sync_channel, Receiver},
    Arc,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;

/// Tells a dialog that the downloads it adds are in the queue, or that one was refused.
pub(super) const WM_ADDED: u32 = WM_APP + 44;

/// How far a worker is, and whether the dialog still wants it.
#[derive(Default)]
pub(super) struct Progress {
    done: AtomicUsize,
    stop: AtomicBool,
}

impl Progress {
    /// Notes that `done` downloads are through and tells whether to go on with the next one.
    pub(super) fn reached(&self, done: usize) -> bool {
        self.done.store(done, Ordering::Relaxed);
        !self.stop.load(Ordering::Relaxed)
    }
}

/// The downloads a dialog is adding. Dropping it stops the worker after the one it is at.
pub(super) struct Adding {
    /// What `start` runs; empty after `run`.
    actions: Vec<Action>,
    total: usize,
    progress: Arc<Progress>,
    outcome: Receiver<Result<Vec<String>>>,
    worker: Option<std::thread::JoinHandle<()>>,
    /// The controls the wait disabled, and the one that had the focus.
    held: Vec<HWND>,
    focus: HWND,
}

impl Adding {
    /// Runs `actions` in order up to the first that fails, then posts `WM_ADDED` to `dialog`.
    pub(super) fn start(dialog: HWND, app: App, actions: Vec<Action>) -> std::io::Result<Self> {
        let work = actions.clone();
        let mut adding = Self::run(dialog, actions.len(), move |progress| {
            let batch = work.len() > 1;
            let mut ids = Vec::new();
            let mut refused = None;
            for (done, action) in work.into_iter().enumerate() {
                if !progress.reached(done) {
                    break;
                }
                match app.dispatch_result(action) {
                    Ok(result) => ids.extend(result.job_ids),
                    Err(error) => {
                        refused = Some(error);
                        break;
                    }
                }
            }
            // Every addition posted its own "1 added" line and the last one would stay on the
            // status bar; one line states the batch.
            if batch && !ids.is_empty() {
                app.message(crate::app::downloads_added_text(ids.len()), false);
            }
            refused.map_or(Ok(ids), Err)
        })?;
        adding.actions = actions;
        Ok(adding)
    }

    /// Runs `add`, which adds up to `total` downloads and asks its `Progress` before each, then
    /// posts `WM_ADDED` to `dialog`.
    pub(super) fn run(
        dialog: HWND,
        total: usize,
        add: impl FnOnce(&Progress) -> Result<Vec<String>> + Send + 'static,
    ) -> std::io::Result<Self> {
        let progress = Arc::new(Progress::default());
        let (sender, outcome) = sync_channel(1);
        let dialog = dialog as isize;
        let reached = progress.clone();
        let worker = std::thread::Builder::new()
            .name("add-downloads".into())
            .spawn(move || {
                let added =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| add(&reached)))
                        .unwrap_or_else(|panic| {
                            crate::logging::record(crate::logging::Event::panic(
                                "gui.add_panic",
                                panic.as_ref(),
                            ));
                            Err(anyhow::anyhow!(crate::i18n::ui(
                                "İndirme işçisi beklenmedik şekilde durdu",
                                "The download worker stopped unexpectedly"
                            )))
                        });
                if sender.send(added).is_ok() {
                    unsafe { PostMessageW(dialog as HWND, WM_ADDED, 0, 0) };
                }
            })?;
        Ok(Self {
            actions: Vec::new(),
            total,
            progress,
            outcome,
            worker: Some(worker),
            held: Vec::new(),
            focus: null_mut(),
        })
    }

    /// The ids of the new downloads, or why one was refused; `None` while the worker is at it.
    pub(super) fn outcome(&self) -> Option<Result<Vec<String>>> {
        self.outcome.try_recv().ok()
    }

    /// Stops the worker after the download it is at and hands over the thread it runs on.
    pub(super) fn stop(mut self) -> Option<std::thread::JoinHandle<()>> {
        self.worker.take()
    }

    /// The additions that are not done, the refused one first.
    pub(super) fn left(&self) -> &[Action] {
        &self.actions[self.progress.done.load(Ordering::Relaxed)..]
    }

    pub(super) fn actions(&self) -> &[Action] {
        &self.actions
    }

    /// Shows a wait that is long enough to notice: how far it is, in a form that holds still.
    /// Cancel stays, and closing the dialog ends the wait.
    pub(super) unsafe fn show(&mut self, dialog: HWND, error: HWND) {
        if self.held.is_empty() {
            self.focus = GetFocus();
            let cancel = GetDlgItem(dialog, D_CANCEL);
            let mut child = GetWindow(dialog, GW_CHILD);
            while !child.is_null() {
                let style = GetWindowLongPtrW(child, GWL_STYLE) as u32;
                if child != cancel && style & (WS_TABSTOP | WS_DISABLED) == WS_TABSTOP {
                    self.held.push(child);
                }
                child = GetWindow(child, GW_HWNDNEXT);
            }
            for &control in &self.held {
                enable_control(control, false);
            }
        }
        let total = self.total;
        let line = if total == 1 {
            crate::i18n::ui("Ekleniyor...", "Adding...").to_string()
        } else {
            crate::i18n::ui_format!(
                "Ekleniyor: {0} / {1}",
                "Adding {0} of {1}...",
                (self.progress.done.load(Ordering::Relaxed) + 1).min(total),
                total
            )
        };
        if text(error) != line {
            set_text(error, &line);
        }
    }

    /// Gives the form back as it was before the wait.
    pub(super) unsafe fn release(&self, dlg: &DialogUi) {
        for &control in &self.held {
            enable_control(control, true);
        }
        if self.focus.is_null() {
            return;
        }
        if GetActiveWindow() == dlg.hwnd {
            SetFocus(self.focus);
        } else {
            dlg.kept_focus.set(self.focus);
        }
    }
}

impl Drop for Adding {
    fn drop(&mut self) {
        self.progress.stop.store(true, Ordering::Relaxed);
    }
}
