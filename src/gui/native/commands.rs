//! Commands on any number of downloads. They run one after another on a thread of their own, so a
//! window whose rows are written or deleted by the thousand goes on answering.

use super::*;
use std::sync::mpsc::{channel, Sender};

pub(super) struct Commands {
    app: App,
    /// `None` when the thread could not be started. The thread ends after the last command once
    /// the window drops this.
    batches: Option<Sender<Vec<Action>>>,
}

impl Commands {
    pub(super) fn start(app: App) -> Self {
        let (batches, waiting) = channel::<Vec<Action>>();
        let worker = app.clone();
        let started = std::thread::Builder::new()
            .name("gui-commands".into())
            .spawn(move || {
                for batch in waiting {
                    run(&worker, batch);
                }
            });
        Self {
            app,
            batches: started.is_ok().then_some(batches),
        }
    }

    /// Runs `batch` after the batches that came before it.
    pub(super) fn send(&self, batch: Vec<Action>) {
        if batch.is_empty() {
            return;
        }
        match &self.batches {
            Some(batches) => {
                let _ = batches.send(batch);
            }
            None => run(&self.app, batch),
        }
    }
}

/// Runs every action of `batch`. The app reports each one that fails.
fn run(app: &App, batch: Vec<Action>) {
    for action in batch {
        let _ = app.dispatch(action);
    }
}
