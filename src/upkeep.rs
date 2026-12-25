//! The checks the application repeats while it runs: for a newer version of itself once a day, and
//! for newer media components once a week. Each keeps its own gate, so a round in which nothing is
//! due makes no request.

use crate::{
    app::App,
    model::{Action, AppSnapshot, DownloadKind},
};

/// Seconds between two rounds on the clock of Windows, so the time a computer sleeps counts.
const ROUND_EVERY: i64 = 60 * 60;

#[derive(Debug, Default)]
pub(crate) struct Upkeep {
    /// When the last round began (Unix seconds).
    last_round: Option<i64>,
    /// The media components are to be looked at once no media work uses them; `true` while that
    /// is for the start of the application.
    components: Option<bool>,
}

#[derive(Debug, PartialEq, Eq)]
struct Due {
    update_check: bool,
    components: Option<bool>,
}

impl Upkeep {
    /// Starts what is due. The main window calls this on every refresh.
    pub(crate) fn tick(&mut self, app: &App, snapshot: &AppSnapshot) {
        let busy = snapshot.installing_tools
            || snapshot.inspecting
            || snapshot
                .jobs
                .iter()
                .any(|job| job.state.is_active() && job.request.kind != DownloadKind::File);
        let now = chrono::Local::now().timestamp();
        let due = self.due(now, crate::tools::take_damage_report(), busy);
        if due.update_check {
            crate::update::automatic_check(app.clone());
        }
        let Some(at_start) = due.components else {
            return;
        };
        // In developer mode the components change only on request.
        if snapshot.settings.debug_mode {
            return;
        }
        let Some(force_update) = crate::tools::due_install(app.paths(), now, at_start) else {
            return;
        };
        let started = app.dispatch(Action::InstallTools {
            request_id: None,
            force_update,
            automatic: true,
        });
        if started.is_err() {
            // Media work began after the snapshot was taken.
            self.components = Some(at_start);
        }
    }

    /// What is due at `now`. `damaged` asks for the components out of turn, `busy` holds them back.
    fn due(&mut self, now: i64, damaged: bool, busy: bool) -> Due {
        let at_start = self.last_round.is_none();
        let round = self
            .last_round
            .is_none_or(|last| !(0..ROUND_EVERY).contains(&(now - last)));
        if round {
            self.last_round = Some(now);
        }
        if round || damaged {
            self.components = Some(at_start || self.components == Some(true));
        }
        Due {
            update_check: round,
            components: if busy { None } else { self.components.take() },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: i64 = 1_800_000_000;

    #[test]
    fn a_round_comes_every_hour_and_at_once_after_a_sleep_or_a_clock_set_back() {
        let mut upkeep = Upkeep::default();
        let mut round = |now| upkeep.due(now, false, false).update_check;
        assert!(round(START));
        assert!(!round(START + 1));
        assert!(!round(START + ROUND_EVERY - 1));
        assert!(round(START + ROUND_EVERY));
        assert!(round(START + 14 * 24 * ROUND_EVERY), "two weeks asleep");
        assert!(round(START), "the clock was set back");
        assert!(!round(START + 1));
    }

    #[test]
    fn the_components_wait_for_media_work_and_a_damaged_set_does_not_wait_for_a_round() {
        let mut upkeep = Upkeep::default();
        let mut components =
            |after, damaged, busy| upkeep.due(START + after, damaged, busy).components;
        assert_eq!(components(0, false, true), None);
        assert_eq!(components(60, false, false), Some(true), "the work ended");
        assert_eq!(components(61, false, false), None);
        assert_eq!(components(62, true, true), None);
        assert_eq!(components(63, false, false), Some(false));
        assert_eq!(components(ROUND_EVERY, false, false), Some(false));
    }
}
