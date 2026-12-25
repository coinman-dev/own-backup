//! The speed check: `ssd_refresh::scan::run` over a volume, read-only.
//!
//! The settings are those of ssd-refresh's own window (8 files read at a
//! time, 100 MB/s, the default extra time, round 3 after 60 s, no hashes).
//! The library's messages are English prose and go to the service log; the
//! window is built from the numbers ([`Progress`], [`ScanSummary`]) and says
//! them in its own words.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use ssd_refresh::control::{Control, ProgressUpdate, Stage};
use ssd_refresh::outcome::{RunStatus, ScanOutcome};
use ssd_refresh::reader::ReadOptions;
use ssd_refresh::scan::ScanOptions;
use ssd_refresh::SmartStatus;

use crate::map::DiskMap;

/// How the check reads.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Slower than this is slow (MB = 10^6 bytes).
    pub threshold_mbps: f64,
    /// Files read at the same time in step 2.
    pub parallel: usize,
    /// The wait before round 3 of step 3; zero: no round 3.
    pub after_wait: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            threshold_mbps: ReadOptions::default().threshold_mbps,
            parallel: 8,
            after_wait: ssd_refresh::scan::DEFAULT_AFTER_WAIT,
        }
    }
}

/// Where a check is now, for the window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    /// `find`, `read`, `settle` (the wait between two rounds), `recheck`.
    pub stage: String,
    /// The round of step 3: 1, 2, or 3 after the wait; 0 in other stages.
    pub round: u8,
    pub files_done: u64,
    /// 0 while the files are still being found.
    pub total_files: u64,
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub mbps: f64,
    pub eta_secs: Option<u64>,
    /// Step 2: files on the check list so far. Step 3: slow so far.
    pub check: u64,
    pub slow: u64,
    pub errors: u64,
}

impl From<&ProgressUpdate> for Progress {
    fn from(u: &ProgressUpdate) -> Self {
        Progress {
            stage: u.stage.as_str().into(),
            round: u.round,
            files_done: u.files_done,
            total_files: u.total_files,
            bytes_done: u.bytes_done,
            total_bytes: u.total_bytes,
            mbps: u.mbps,
            eta_secs: u.eta_secs,
            check: u.check,
            slow: u.slow,
            errors: u.errors,
        }
    }
}

/// One of the slowest files.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SlowFile {
    pub path: String,
    pub size: u64,
    /// The file's speed, and that of its slowest piece (MB/s).
    pub mbps: f64,
    pub min_mbps: Option<f64>,
    pub slow_bytes: u64,
    /// Round 3: `Some(false)` — fast again after the wait.
    pub after_wait_slow: Option<bool>,
}

/// What the drive says about its health.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    /// `healthy`, `failing`, `unknown`.
    pub status: String,
    /// The drive's or the system's words, English.
    pub detail: String,
    pub model: String,
}

impl Health {
    pub fn of(status: &SmartStatus, model: Option<&str>) -> Health {
        let (status, detail) = match status {
            SmartStatus::Healthy => ("healthy", String::new()),
            SmartStatus::Failing(why) => ("failing", why.clone()),
            SmartStatus::Unknown(why) => ("unknown", why.clone()),
        };
        Health {
            status: status.into(),
            detail,
            model: model.unwrap_or_default().into(),
        }
    }
}

/// What a check found.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ScanSummary {
    /// `completed` or `stopped` (by the stop button or the service stopping).
    pub status: String,
    pub total_files: usize,
    /// Files whose speed was measured.
    pub measured_files: usize,
    /// Too small, empty, compressed, links, more names of one file.
    pub skipped_files: usize,
    /// Could not be read; of them in use by another program, and deleted
    /// meanwhile.
    pub error_files: usize,
    pub in_use_files: usize,
    pub gone_files: usize,
    /// Slow in every read: the files a refresh would rewrite, their size,
    /// and the bytes of theirs that read slowly.
    pub slow_files: usize,
    pub slow_file_bytes: u64,
    pub slow_bytes: u64,
    /// Of the slow files, read once more after the wait: fast again, slow.
    pub fast_after_wait: usize,
    pub still_slow_after_wait: usize,
    /// Bytes read in step 2.
    pub read_bytes: u64,
    /// The slowest files (up to 500), slowest first.
    pub slowest: Vec<SlowFile>,
    pub threshold_mbps: f64,
    pub health: Health,
}

impl ScanSummary {
    fn from_outcome(o: &ScanOutcome, read_bytes: u64, threshold: f64, health: Health) -> Self {
        ScanSummary {
            status: match o.status {
                RunStatus::Stopped => "stopped",
                _ => "completed",
            }
            .into(),
            total_files: o.total_files,
            measured_files: o.measured_files,
            skipped_files: o.skipped_files,
            error_files: o.error_files,
            in_use_files: o.in_use_files,
            gone_files: o.gone_files,
            slow_files: o.slow_total,
            slow_file_bytes: o.slow_file_bytes,
            slow_bytes: o.slow_bytes,
            fast_after_wait: o.fast_after_wait,
            still_slow_after_wait: o.still_slow_after_wait,
            read_bytes,
            slowest: o
                .slow_files
                .iter()
                .map(|f| SlowFile {
                    path: f.path.clone(),
                    size: f.size,
                    mbps: f.mbps,
                    min_mbps: f.min_mbps.filter(|m| m.is_finite()),
                    slow_bytes: f.slow_bytes,
                    after_wait_slow: f.after_wait_slow,
                })
                .collect(),
            threshold_mbps: threshold,
            health,
        }
    }
}

/// The file system's serial number of the volume at `root`: what tells
/// whether a letter still names the volume checked before.
pub fn volume_serial(root: &Path) -> Option<u64> {
    ssd_refresh::sys::volume(root).ok().map(|v| v.id)
}

/// The map of the volume at `root` before anything is read: what is in use
/// (Windows: the volume bitmap, which needs administrator rights; without it
/// every cell starts free and fills as it is read).
pub fn volume_map(root: &Path) -> io::Result<DiskMap> {
    let vol = ssd_refresh::sys::volume(root)?;
    #[cfg(windows)]
    {
        match ssd_refresh::sys::volume_usage(&vol) {
            Ok(b) => {
                let mut map = DiskMap::new(b.clusters * b.cluster_bytes);
                map.mark_used(&b.bits, b.clusters, b.cluster_bytes);
                return Ok(map);
            }
            Err(e) => tracing::warn!(error = %e, root = %root.display(), "volume bitmap not read"),
        }
    }
    Ok(DiskMap::new(vol.total_bytes))
}

/// Check the read speed of every file on the volume at `root`, writing the
/// library's report (one row per file, what a refresh starts from) to
/// `report`, which must not exist. Stops when `stop` says so (asked ten
/// times a second); `on_progress`
/// gets the library's progress about four times a second; `map`, when given,
/// is drawn as the files are read.
pub fn run(
    root: &Path,
    report: &Path,
    settings: &Settings,
    stop: &(dyn Fn() -> bool + Sync),
    map: Option<Arc<Mutex<DiskMap>>>,
    on_progress: Arc<dyn Fn(Progress) + Send + Sync>,
) -> io::Result<ScanSummary> {
    let vol = ssd_refresh::sys::volume(root)?;
    let health = Health::of(&vol.health.status, vol.health.model.as_deref());
    let ctl = Control::new(None);
    ctl.set_logger(Arc::new(|line: &str| {
        let line = line.trim_end();
        if !line.trim().is_empty() {
            tracing::info!(target: "ssd_refresh", "{line}");
        }
    }));
    let read_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    {
        let read_bytes = read_bytes.clone();
        ctl.set_progress_reporter(Arc::new(move |u: ProgressUpdate| {
            if u.stage == Stage::Read {
                read_bytes.store(u.bytes_done, Ordering::Relaxed);
            }
            on_progress(Progress::from(&u));
        }));
    }
    if let Some(map) = &map {
        let map = map.clone();
        let weak = Arc::downgrade(&ctl);
        ctl.set_disk_observer(Arc::new(move |event: &ssd_refresh::control::DiskEvent<'_>| {
            let round = weak.upgrade().map_or(0, |c| c.round());
            if let Ok(mut m) = map.lock() {
                m.event(std::thread::current().id(), round, event);
            }
        }));
    }
    let options = ScanOptions {
        root: PathBuf::from(root),
        out: PathBuf::from(report),
        hash: false,
        resume: false,
        parallel: settings.parallel.max(1),
        read: ReadOptions {
            threshold_mbps: settings.threshold_mbps,
            ..ReadOptions::default()
        },
        after_wait: settings.after_wait,
    };
    if stop() {
        ctl.request_stop();
    }
    let done = AtomicBool::new(false);
    let outcome = std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                if stop() {
                    ctl.request_stop();
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let r = ssd_refresh::scan::run(&options, ctl.clone());
        done.store(true, Ordering::Relaxed);
        r
    });
    if let Some(map) = &map {
        if let Ok(mut m) = map.lock() {
            m.finish();
        }
    }
    let outcome = outcome?;
    match outcome.status {
        RunStatus::Completed | RunStatus::Stopped => Ok(ScanSummary::from_outcome(
            &outcome,
            read_bytes.load(Ordering::Relaxed),
            settings.threshold_mbps,
            health,
        )),
        other => Err(io::Error::other(format!("the check could not run: {other:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn health_keeps_the_words_of_the_drive() {
        let h = Health::of(&SmartStatus::Failing("predict failure".into()), Some("X"));
        assert_eq!(
            h,
            Health {
                status: "failing".into(),
                detail: "predict failure".into(),
                model: "X".into()
            }
        );
        assert_eq!(Health::of(&SmartStatus::Healthy, None).status, "healthy");
    }

    #[test]
    fn progress_carries_the_stage_as_a_word() {
        let p = Progress::from(&ProgressUpdate {
            stage: Stage::Recheck,
            round: 2,
            files_done: 3,
            ..Default::default()
        });
        assert_eq!((p.stage.as_str(), p.round, p.files_done), ("recheck", 2, 3));
    }

    /// A real check of a small folder on this machine's disk: files are found,
    /// read and measured, the report is written, progress and the map are fed.
    #[test]
    fn a_check_of_a_folder_reads_its_files_and_draws_them() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        for i in 0..6u8 {
            std::fs::write(data.join(format!("f{i}.bin")), vec![i; 300_000 + usize::from(i) * 4096])
                .unwrap();
        }
        let report = dir.path().join("report.csv");
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let map = Arc::new(Mutex::new(DiskMap::new(1 << 40)));
        let settings = Settings {
            after_wait: Duration::ZERO,
            ..Settings::default()
        };
        let summary = run(
            &data,
            &report,
            &settings,
            &|| false,
            Some(map.clone()),
            Arc::new(move |_| {
                seen.fetch_add(1, Ordering::Relaxed);
            }),
        )
        .unwrap();
        assert_eq!(summary.status, "completed");
        assert_eq!(summary.total_files, 6);
        assert_eq!(summary.measured_files + summary.skipped_files + summary.error_files, 6);
        assert!(report.exists());
        assert!(calls.load(Ordering::Relaxed) > 0);
        assert!(map.lock().unwrap().snapshot().current.is_empty());
        // A second check into the same report is refused, not appended.
        assert!(run(
            &data,
            &report,
            &settings,
            &|| false,
            None,
            Arc::new(|_| {})
        )
        .is_err());
    }

    #[test]
    fn a_check_asked_to_stop_stops() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("a.bin"), vec![1u8; 100_000]).unwrap();
        let summary = run(
            &data,
            &dir.path().join("r.csv"),
            &Settings::default(),
            &|| true,
            None,
            Arc::new(|_| {}),
        )
        .unwrap();
        assert_eq!(summary.status, "stopped");
    }
}
