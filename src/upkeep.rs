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
    /// The media components are to be looked at once `components_wait` ends; `true` while that is
    /// for the start of the application.
    components: Option<bool>,
    /// A use found the installed set damaged, and it has not been looked at since.
    damaged: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Due {
    update_check: bool,
    components: Option<bool>,
}

/// Whether the media components are left alone for now: something installs or uses them, or a guard
/// holds the downloads. A profile that never had them gets them during a hold too, and so does one
/// whose set a use found `damaged`: some jobs run through a hold and need it.
fn components_wait(snapshot: &AppSnapshot, damaged: bool) -> bool {
    snapshot.installing_tools
        || snapshot.inspecting
        || snapshot
            .jobs
            .iter()
            .any(|job| job.state.is_active() && job.request.kind != DownloadKind::File)
        || (!damaged
            && snapshot.hold.is_active()
            && snapshot.tools.iter().any(|tool| !tool.version.is_empty()))
}

impl Upkeep {
    /// Starts what is due. The main window calls this on every refresh.
    pub(crate) fn tick(&mut self, app: &App, snapshot: &AppSnapshot) {
        let now = chrono::Local::now().timestamp();
        let damaged = crate::tools::take_damage_report();
        let due = self.due(now, damaged, snapshot);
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
            // Media work began after the snapshot was taken. It reports a damaged set again.
            self.components = Some(at_start);
        }
    }

    /// What is due at `now`. `damaged` asks for the components out of turn.
    fn due(&mut self, now: i64, damaged: bool, snapshot: &AppSnapshot) -> Due {
        let at_start = self.last_round.is_none();
        let round = self
            .last_round
            .is_none_or(|last| !(0..ROUND_EVERY).contains(&(now - last)));
        if round {
            self.last_round = Some(now);
        }
        self.damaged |= damaged;
        if round || damaged {
            self.components = Some(at_start || self.components == Some(true));
        }
        // The setup wizard starts the install this look would start, and shows how it ends. A
        // second one does not follow it at once, unless a use has found the set damaged since.
        if self.components == Some(true) && !self.damaged && snapshot.tools_id.is_some() {
            self.components = None;
        }
        let components = if components_wait(snapshot, self.damaged) {
            None
        } else {
            self.damaged = false;
            self.components.take()
        };
        Due {
            update_check: round,
            components,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: i64 = 1_800_000_000;

    /// The guards that hold the downloads, whether an analysis runs, and the version of the
    /// installed yt-dlp.
    fn snapshot(metered: bool, battery_saver: bool, busy: bool, version: &str) -> AppSnapshot {
        serde_json::from_value(serde_json::json!({
            "jobs": [],
            "settings": crate::model::Settings::default(),
            "hold": { "metered": metered, "battery_saver": battery_saver },
            "media": null,
            "inspecting": busy,
            "tools": [{ "name": "yt-dlp", "installed": false, "version": version, "path": "" }],
            "installing_tools": false,
            "tool_progress": null,
            "messages": [],
            "show_window_seq": 0,
            "quit_requested": false,
        }))
        .unwrap()
    }

    #[test]
    fn an_install_the_setup_wizard_started_takes_the_place_of_the_one_at_the_start() {
        let missing = snapshot(false, false, false, "");
        let started = AppSnapshot {
            tools_id: Some("wizard".into()),
            ..missing.clone()
        };
        let running = AppSnapshot {
            installing_tools: true,
            ..started.clone()
        };
        assert_eq!(
            Upkeep::default().due(START, false, &missing).components,
            Some(true)
        );
        for first in [&started, &running] {
            let mut upkeep = Upkeep::default();
            let mut look = |after, damaged, snapshot| upkeep.due(START + after, damaged, snapshot);
            let start = look(0, false, first);
            assert!(start.update_check);
            assert_eq!(start.components, None);
            assert_eq!(look(1, false, &started).components, None, "it has failed");
            let later = look(ROUND_EVERY, false, &started);
            assert_eq!(later.components, Some(false), "the hourly attempt stays");
        }
        let damaged = Upkeep::default().due(START, true, &started);
        assert_eq!(damaged.components, Some(true));
    }

    #[test]
    fn a_round_comes_every_hour_and_at_once_after_a_sleep_or_a_clock_set_back() {
        let mut upkeep = Upkeep::default();
        let free = snapshot(false, false, false, "2026.01.01");
        let mut round = |now| upkeep.due(now, false, &free).update_check;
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
        let mut components = |after, damaged, busy| {
            let snapshot = snapshot(false, false, busy, "2026.01.01");
            upkeep.due(START + after, damaged, &snapshot).components
        };
        assert_eq!(components(0, false, true), None);
        assert_eq!(components(60, false, false), Some(true), "the work ended");
        assert_eq!(components(61, false, false), None);
        assert_eq!(components(62, true, true), None);
        assert_eq!(components(63, false, false), Some(false));
        assert_eq!(components(ROUND_EVERY, false, false), Some(false));
    }

    #[test]
    fn the_components_are_renewed_once_after_a_hold_and_first_installed_during_one() {
        let snapshot =
            |metered, battery_saver, version| snapshot(metered, battery_saver, false, version);
        let mut upkeep = Upkeep::default();
        let mut components =
            |after, snapshot: &AppSnapshot| upkeep.due(START + after, false, snapshot).components;
        assert_eq!(components(0, &snapshot(true, false, "2026.01.01")), None);
        assert_eq!(components(60, &snapshot(false, true, "2026.01.01")), None);
        let round = ROUND_EVERY;
        assert_eq!(
            components(round, &snapshot(true, false, "2026.01.01")),
            None
        );
        let free = snapshot(false, false, "2026.01.01");
        assert_eq!(components(round + 1, &free), Some(true));
        assert_eq!(components(round + 2, &free), None);

        let never_installed = snapshot(true, false, "");
        assert_eq!(components(2 * round, &never_installed), Some(false));
    }

    #[test]
    fn a_set_that_a_use_finds_damaged_is_repaired_during_a_hold_and_not_renewed() {
        let held = |busy| snapshot(true, false, busy, "2026.01.01");
        let mut upkeep = Upkeep::default();
        let mut components =
            |after, damaged, busy| upkeep.due(START + after, damaged, &held(busy)).components;
        assert_eq!(components(0, false, false), None);
        assert_eq!(components(60, true, true), None, "still in use");
        assert_eq!(components(61, false, false), Some(true));
        assert_eq!(components(62, false, false), None);
        assert_eq!(components(ROUND_EVERY, false, false), None);
    }
}
