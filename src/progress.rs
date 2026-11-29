//! Phase progress reporting for `sync`, drawn on stderr.
//!
//! A sync run reports each phase: indeterminate phases (scanning,
//! linking, removing stale files) get a spinner, and the copy phase gets
//! a determinate bar because its totals are known before it starts — the
//! file count and byte count are both captured during the scan. The bar's
//! position is *bytes*, so percentage, transfer speed, and ETA are all
//! derived from the bytes actually moved; the file count rides along in
//! the bar's message.
//!
//! Reporting is opt-out: the caller enables it only when stderr is a
//! terminal and the run is neither verbose nor a dry run. A disabled
//! reporter uses a hidden draw target, so every method is a no-op and
//! callers share one code path.

use std::time::Duration;

use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};

/// Copy-bar template: byte-based percentage, the file count (message),
/// transferred/total bytes, speed, and ETA.
const COPY_TEMPLATE: &str = "copying  {bar:40}  {percent}%  {msg}  \
                             {binary_bytes}/{binary_total_bytes}  \
                             {binary_bytes_per_sec}  ETA {eta}";

/// Spinner redraw interval.
const TICK: Duration = Duration::from_millis(100);

/// Progress reporting for one `sync` run.
pub struct Progress {
    mp: MultiProgress,
    active: bool,
}

impl Progress {
    /// Create a reporter. When `enabled` is false, all methods are no-ops.
    pub fn new(enabled: bool) -> Self {
        let mp = MultiProgress::with_draw_target(if enabled {
            ProgressDrawTarget::stderr()
        } else {
            ProgressDrawTarget::hidden()
        });
        Self {
            mp,
            active: enabled,
        }
    }

    /// True when phases are actually drawn.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Clear the phase lines now, e.g. before the final summary is printed.
    /// Dropping the reporter does the same for paths that exit early.
    pub fn clear(&self) {
        let _ = self.mp.clear();
    }

    /// Start an indeterminate phase labeled `label` (a spinner).
    ///
    /// The finished phase stays visible above later phases as history.
    pub fn phase(&self, label: &str) -> Option<ProgressBar> {
        if !self.active {
            return None;
        }
        let bar = ProgressBar::new_spinner();
        bar.set_message(label.to_string());
        bar.enable_steady_tick(TICK);
        Some(self.mp.add(bar))
    }

    /// Start the copy phase: a determinate bar over `total_bytes`.
    ///
    /// `total_files` seeds the file-count message so the first frame is
    /// already complete. Returns `None` for an empty selection (no bytes
    /// to report), which the caller then treats like an indeterminate phase.
    pub fn copy_phase(&self, total_bytes: u64, total_files: usize) -> Option<ProgressBar> {
        if !self.active || total_bytes == 0 {
            return None;
        }
        let bar = ProgressBar::new(total_bytes);
        bar.set_style(ProgressStyle::with_template(COPY_TEMPLATE).expect("copy template is valid"));
        bar.set_message(format!("0/{total_files} files"));
        Some(self.mp.add(bar))
    }
}

impl Drop for Progress {
    /// Clear the drawn lines so the final summary prints on clean lines,
    /// even on early error returns while a phase is still in flight.
    fn drop(&mut self) {
        let _ = self.mp.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_progress_is_a_noop() {
        let progress = Progress::new(false);
        assert!(!progress.is_active());
        assert!(progress.phase("scanning").is_none());
        assert!(progress.copy_phase(1024, 10).is_none());
        progress.clear();
    }

    #[test]
    fn enabled_progress_reports_phases() {
        let progress = Progress::new(true);
        assert!(progress.is_active());
        assert!(progress.phase("scanning").is_some());
        assert!(progress.copy_phase(1024, 10).is_some());
        assert!(progress.phase("removing").is_some());
    }

    #[test]
    fn copy_phase_refuses_an_empty_selection() {
        let progress = Progress::new(true);
        assert!(progress.copy_phase(0, 0).is_none());
    }

    #[test]
    fn copy_phase_advances_and_finishes() {
        let progress = Progress::new(true);
        let bar = progress
            .copy_phase(100, 5)
            .expect("non-zero total draws a bar");
        bar.inc(10);
        bar.set_message("1/5 files".to_string());
        bar.inc(90);
        bar.finish_with_message("5/5 files");
        progress.clear();
    }
}
