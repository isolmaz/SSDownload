//! The countdown before a completion action and "Shut down when done", the single shutdown after
//! every download in the list.

use super::*;

/// The notice "Shut down when done" gives before it shuts the computer down.
const SHUTDOWN_NOTICE_SECONDS: u32 = 60;

/// Two scheduler passes, 150 ms apart when nothing happens, are this far apart only when the
/// computer slept in between.
const SLEPT: Duration = Duration::from_secs(10);

/// The countdown before a shutdown or program action. It counts the time the app sees pass: a
/// changed clock does not move it, and a computer that wakes up gives the whole notice again.
pub(super) struct Countdown {
    /// Empty for "Shut down when done", which belongs to no queue.
    pub(super) queue_id: String,
    pub(super) action: CompletionAction,
    notice: Duration,
    remaining: Duration,
}

impl Countdown {
    pub(super) fn new(queue_id: &str, action: CompletionAction) -> Self {
        let seconds = match &action {
            CompletionAction::ShutdownComputer { countdown_seconds }
            | CompletionAction::RunProgram {
                countdown_seconds, ..
            } => *countdown_seconds,
            CompletionAction::None | CompletionAction::Notify => 0,
        };
        let notice = Duration::from_secs(seconds.into());
        Self {
            queue_id: queue_id.into(),
            action,
            notice,
            remaining: notice,
        }
    }

    /// The countdown of "Shut down when done".
    pub(super) fn when_done() -> Self {
        let action = CompletionAction::ShutdownComputer {
            countdown_seconds: SHUTDOWN_NOTICE_SECONDS,
        };
        Self::new("", action)
    }

    /// Counts the time since the last pass; `true` once the countdown has run out.
    pub(super) fn tick(&mut self, passed: Duration) -> bool {
        self.remaining = if passed >= SLEPT {
            self.notice
        } else {
            self.remaining.saturating_sub(passed)
        };
        self.remaining.is_zero()
    }

    /// The whole seconds still shown.
    pub(super) fn remaining_seconds(&self) -> u32 {
        self.remaining.as_millis().div_ceil(1000) as u32
    }

    pub(super) fn published(&self) -> CompletionCountdown {
        let remaining_seconds = self.remaining_seconds();
        CompletionCountdown {
            queue_id: self.queue_id.clone(),
            deadline: Utc::now().timestamp() + i64::from(remaining_seconds),
            remaining_seconds,
            action: self.action.clone(),
        }
    }
}

/// "Shut down when done". It is on for one shutdown and never stored.
#[derive(Default)]
pub(super) struct ShutdownWhenDone {
    pub(super) enabled: bool,
    /// A download had work left while the option was on. Switched on over a finished list, it
    /// waits for the next download instead of shutting down at once.
    pub(super) work_seen: bool,
}

/// Asks Windows for an orderly shutdown, which an app with unsaved work can hold up. The tests
/// run up to this point and leave the computer on.
pub(super) fn shut_down_computer() -> std::io::Result<()> {
    if cfg!(test) {
        return Ok(());
    }
    std::process::Command::new("shutdown.exe")
        .args(["/s", "/t", "0", "/d", "p:0:0"])
        .spawn()
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_countdown_runs_out_after_its_notice() {
        let action = CompletionAction::ShutdownComputer {
            countdown_seconds: 2,
        };
        let mut countdown = Countdown::new("queue", action);
        assert_eq!(countdown.remaining_seconds(), 2);
        assert!(!countdown.tick(Duration::from_millis(1500)));
        assert_eq!(countdown.remaining_seconds(), 1);
        assert!(countdown.tick(Duration::from_millis(500)));
        assert_eq!(countdown.remaining_seconds(), 0);
    }

    #[test]
    fn a_computer_that_slept_through_a_countdown_gives_the_whole_notice_again() {
        let mut countdown = Countdown::when_done();
        assert!(!countdown.tick(Duration::from_secs(5)));
        assert_eq!(countdown.remaining_seconds(), 55);
        assert!(!countdown.tick(Duration::from_secs(8 * 3600)));
        assert_eq!(countdown.remaining_seconds(), 60);
    }
}
