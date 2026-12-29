//! Pause and stop.
//!
//! - Type `p` and press Enter: pause / resume.
//! - Type `q` and press Enter, or press Ctrl+C: stop after the current file.
//!   Press Ctrl+C again to quit at once (safe: every move is atomic in the file system).
//! - Create the file `<output>.pause`: pause until it is deleted (handy for scripts).

use crate::common::Layout;
use crate::reader::ExtentTiming;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub type Confirmer = Arc<dyn Fn(&str) -> io::Result<String> + Send + Sync>;

pub type Logger = Arc<dyn Fn(&str) + Send + Sync>;

/// The part of the work that a progress update describes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage {
    #[default]
    /// Scan, step 1: find the files. The total is not known yet.
    Find,
    /// Scan, step 2: read each file one time.
    Read,
    /// Scan, step 3: the scan waits between two rounds of checks.
    Settle,
    /// Scan, step 3: the scan checks the files on the check list again.
    Recheck,
    /// Refresh: the tool moves the slow files.
    Refresh,
    /// Verify: the tool reads the files again and compares the speed.
    Verify,
}

impl Stage {
    /// A fixed name that a user interface can use as a key.
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Find => "find",
            Stage::Read => "read",
            Stage::Settle => "settle",
            Stage::Recheck => "recheck",
            Stage::Refresh => "refresh",
            Stage::Verify => "verify",
        }
    }
}

/// Raw numbers for a progress display. The receiver decides how to show them.
#[derive(Clone, Debug, Default)]
pub struct ProgressUpdate {
    pub stage: Stage,
    pub files_done: u64,
    /// 0 when the total is not known.
    pub total_files: u64,
    pub bytes_done: u64,
    /// 0 when the total is not known.
    pub total_bytes: u64,
    pub mbps: f64,
    pub eta_secs: Option<u64>,
    pub paused: bool,
    pub round: u8,
    pub dry_run: bool,
    pub finished: bool,
    pub check: u64,
    pub slow: u64,
    pub errors: u64,
    pub moved: u64,
    pub changed: u64,
    pub skipped: u64,
    pub failed: u64,
}

pub type ProgressReporter = Arc<dyn Fn(ProgressUpdate) + Send + Sync>;

/// Own Backup: where on the volume the tool reads and moves data, for a disk map. Places are
/// `Extent::physical` / `ExtentTiming::physical`: bytes from the start of the volume. `stage` is
/// the stage of the progress display that runs at that moment.
#[derive(Clone, Copy, Debug)]
pub enum DiskEvent<'a> {
    /// A measured read of one file starts. `layout` holds the places it reads.
    ReadStarted { stage: Stage, layout: &'a Layout },
    /// A measured read of one file finished: each timed piece with its place and verdict.
    Read {
        stage: Stage,
        extents: &'a [ExtentTiming],
        layout: &'a Layout,
        /// Enough of it was slow, it is decided (`Sample::enough`); what `extents` lacks was not
        /// read.
        cut: bool,
    },
    /// Refresh moved data of one file, fully or in part: its places before and after the move.
    Moved {
        before: &'a Layout,
        after: &'a Layout,
    },
    /// Refresh is about to move data of the file of this thread: from where, and the places it is
    /// written to, each a start on the volume and a length in bytes.
    Moving {
        from: (u64, u64),
        to: &'a [(u64, u64)],
    },
    /// Refresh moved this much more of the file of this thread.
    MovedPart { bytes: u64 },
    /// What scan step 2, or one round of step 3, is going to do. Sent before its first file.
    Planned { stage: Stage, plan: ReadPlan },
    /// The file this thread takes up next, for the window to name it. Sent before `FileStarted`.
    File { path: &'a Path, bytes: u64 },
    /// This thread takes up a file. `bytes` is what the plan counted for it; `None`: the plan
    /// counted it as a file that is not measured.
    FileStarted { bytes: Option<u64>, large: bool },
    /// More data of the file of this thread arrived from the disk.
    Arrived { bytes: u64 },
    /// The file cannot be measured (compressed and so on): the places it takes.
    Skipped { layout: &'a Layout },
    /// This thread is done with its file, whether it was read or not. `again`: it is another
    /// name (a hard link) of a file that was read already.
    FileDone { again: bool },
}

/// Own Backup: the work of a stage that reads files, for an estimate of the time left. Large
/// files are read one at a time, the others at the same time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadPlan {
    /// The files that are read at the same time.
    pub lanes: usize,
    pub small_files: u64,
    pub small_bytes: u64,
    pub large_files: u64,
    pub large_bytes: u64,
    /// Files known not to be measured. They are only opened.
    pub unmeasured_files: u64,
    /// Of these, the compressed ones, and their size.
    pub compressed_files: u64,
    pub compressed_bytes: u64,
}

impl ReadPlan {
    /// Counts one file of `bytes` that is going to be read.
    pub fn read(&mut self, bytes: u64, large: bool) {
        if large {
            self.large_files += 1;
            self.large_bytes += bytes;
        } else {
            self.small_files += 1;
            self.small_bytes += bytes;
        }
    }
}

/// Own Backup: receives [`DiskEvent`]s. Called on the thread that reads or moves (scan reads
/// with several threads at once); it must return promptly and must not panic.
pub type DiskObserver = Arc<dyn Fn(&DiskEvent<'_>) + Send + Sync>;

fn stage_code(stage: Stage) -> u8 {
    match stage {
        Stage::Find => 0,
        Stage::Read => 1,
        Stage::Settle => 2,
        Stage::Recheck => 3,
        Stage::Refresh => 4,
        Stage::Verify => 5,
    }
}

fn stage_of_code(code: u8) -> Stage {
    match code {
        1 => Stage::Read,
        2 => Stage::Settle,
        3 => Stage::Recheck,
        4 => Stage::Refresh,
        5 => Stage::Verify,
        _ => Stage::Find,
    }
}

pub struct Control {
    key_paused: AtomicBool,
    stop: AtomicBool,
    pause_file: Option<PathBuf>,
    file_paused: AtomicBool,
    last_check_ms: AtomicU64,
    start: Instant,
    log: Mutex<Option<Logger>>,
    reporter: Mutex<Option<ProgressReporter>>,
    confirmer: Mutex<Option<Confirmer>>,
    cli: AtomicBool,
    disk: Mutex<Option<DiskObserver>>,
    stage: AtomicU8,
    round: AtomicU8,
}

impl Control {
    pub fn new(pause_file: Option<PathBuf>) -> Arc<Control> {
        Arc::new(Control {
            key_paused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            pause_file,
            file_paused: AtomicBool::new(false),
            last_check_ms: AtomicU64::new(0),
            start: Instant::now(),
            log: Mutex::new(None),
            reporter: Mutex::new(None),
            confirmer: Mutex::new(None),
            cli: AtomicBool::new(false),
            disk: Mutex::new(None),
            stage: AtomicU8::new(stage_code(Stage::Find)),
            round: AtomicU8::new(0),
        })
    }

    /// Own Backup: where [`DiskEvent`]s go. Without an observer the tool does not make them.
    pub fn set_disk_observer(&self, observer: DiskObserver) {
        *self.disk.lock().unwrap() = Some(observer);
    }

    /// Own Backup: true when an observer wants [`DiskEvent`]s.
    pub fn wants_disk_events(&self) -> bool {
        self.disk.lock().unwrap().is_some()
    }

    /// Own Backup: gives the event to the observer, without holding the registration lock.
    pub fn disk_event(&self, event: &DiskEvent<'_>) {
        let receiver = self.disk.lock().unwrap().clone();
        if let Some(receiver) = receiver {
            receiver(event);
        }
    }

    /// Own Backup: the stage that runs now. Each progress display sets it when it starts.
    pub fn stage(&self) -> Stage {
        stage_of_code(self.stage.load(Ordering::Relaxed))
    }

    pub(crate) fn set_stage(&self, stage: Stage) {
        self.stage.store(stage_code(stage), Ordering::Relaxed);
    }

    /// Own Backup: the round of scan step 3 that runs now (1, 2, or 3 after the wait), as
    /// `ProgressUpdate::round` gives it; 0 in the other stages. Set with the stage, before the
    /// reads of that round start.
    pub fn round(&self) -> u8 {
        self.round.load(Ordering::Relaxed)
    }

    pub(crate) fn set_round(&self, round: u8) {
        self.round.store(round, Ordering::Relaxed);
    }

    /// The command line calls this. Then `cli_note` shows its text.
    pub fn set_cli(&self) {
        self.cli.store(true, Ordering::Relaxed);
    }

    /// A note about keys and options. Only the command line shows it. The GUI has other controls.
    pub fn cli_note(&self, indent: usize, text: &str) {
        if self.cli.load(Ordering::Relaxed) {
            self.paragraph(indent, text);
        }
    }

    /// Where messages go (the progress display sets this so they appear above its line).
    pub fn set_logger(&self, f: Logger) {
        *self.log.lock().unwrap() = Some(f);
    }

    pub fn set_progress_reporter(&self, r: ProgressReporter) {
        *self.reporter.lock().unwrap() = Some(r);
    }

    pub fn report_progress(&self, update: ProgressUpdate) {
        let receiver = self.reporter.lock().unwrap().clone();
        if let Some(receiver) = receiver {
            receiver(update);
        }
    }

    pub fn message(&self, message: &str) {
        let receiver = self.log.lock().unwrap().clone();
        if let Some(receiver) = receiver {
            receiver(message);
        }
    }

    pub fn paragraph(&self, indent: usize, text: &str) {
        self.message(&format!("{}{text}", " ".repeat(indent)));
    }

    pub fn set_confirmer(&self, confirmer: Confirmer) {
        *self.confirmer.lock().unwrap() = Some(confirmer);
    }

    pub fn confirm(&self, label: &str) -> io::Result<String> {
        let receiver = self.confirmer.lock().unwrap().clone();
        match receiver {
            Some(receiver) => receiver(label),
            None => Ok(String::new()),
        }
    }

    pub fn is_paused(&self) -> bool {
        if let Some(p) = &self.pause_file {
            let now = self.start.elapsed().as_millis() as u64;
            if now.saturating_sub(self.last_check_ms.load(Ordering::Relaxed)) > 500 {
                self.file_paused.store(p.exists(), Ordering::Relaxed);
                self.last_check_ms.store(now, Ordering::Relaxed);
            }
        }
        self.key_paused.load(Ordering::Relaxed) || self.file_paused.load(Ordering::Relaxed)
    }

    pub fn toggle_pause(&self) -> bool {
        let now = !self.key_paused.load(Ordering::Relaxed);
        self.key_paused.store(now, Ordering::Relaxed);
        now
    }

    pub fn set_paused(&self, paused: bool) {
        self.key_paused.store(paused, Ordering::Relaxed);
    }

    /// Blocks while paused; returns how long it waited (returns at once when stopping).
    pub fn wait_while_paused(&self) -> Duration {
        let t = Instant::now();
        while self.is_paused() && !self.stopped() {
            std::thread::sleep(Duration::from_millis(200));
        }
        t.elapsed()
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(ctl: &Control) -> Arc<Mutex<Vec<String>>> {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        ctl.set_logger(Arc::new(move |m| sink.lock().unwrap().push(m.to_string())));
        lines
    }

    #[test]
    fn disk_events_reach_only_a_registered_observer_and_carry_the_stage() {
        let ctl = Control::new(None);
        assert!(!ctl.wants_disk_events());
        assert_eq!(ctl.stage(), Stage::Find);
        let layout = Layout::default();
        // Without an observer the event goes nowhere and nothing fails.
        ctl.disk_event(&DiskEvent::ReadStarted {
            stage: ctl.stage(),
            layout: &layout,
        });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        ctl.set_disk_observer(Arc::new(move |e| {
            let what = match e {
                DiskEvent::ReadStarted { stage, .. } => format!("start {}", stage.as_str()),
                DiskEvent::Read { stage, extents, .. } => {
                    format!("read {} {}", stage.as_str(), extents.len())
                }
                DiskEvent::Moved { .. } => "moved".to_string(),
                _ => "work".to_string(),
            };
            sink.lock().unwrap().push(what);
        }));
        assert!(ctl.wants_disk_events());
        for stage in [
            Stage::Find,
            Stage::Read,
            Stage::Settle,
            Stage::Recheck,
            Stage::Refresh,
            Stage::Verify,
        ] {
            ctl.set_stage(stage);
            assert_eq!(ctl.stage(), stage);
        }
        ctl.set_stage(Stage::Recheck);
        ctl.disk_event(&DiskEvent::Read {
            stage: ctl.stage(),
            extents: &[ExtentTiming::default()],
            layout: &layout,
            cut: false,
        });
        ctl.disk_event(&DiskEvent::Moved {
            before: &layout,
            after: &layout,
        });
        assert_eq!(*seen.lock().unwrap(), vec!["read recheck 1", "moved"]);
    }

    #[test]
    fn cli_notes_show_only_on_the_command_line() {
        let gui = Control::new(None);
        let gui_lines = collect(&gui);
        gui.message("fact");
        gui.cli_note(2, "Keys: q + Enter = stop.");
        assert_eq!(*gui_lines.lock().unwrap(), vec!["fact"]);

        let cli = Control::new(None);
        let cli_lines = collect(&cli);
        cli.set_cli();
        cli.cli_note(2, "Keys: q + Enter = stop.");
        assert_eq!(
            *cli_lines.lock().unwrap(),
            vec!["  Keys: q + Enter = stop."]
        );
    }
}
