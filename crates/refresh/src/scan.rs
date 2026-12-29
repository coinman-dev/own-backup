//! The speed check: `ssd_refresh::scan::run` over a volume, read-only.
//!
//! The settings are those of ssd-refresh's own window (8 files read at a
//! time, 100 MB/s, the default extra time, no hashes), but for three: the
//! reads have normal priority, large files are judged by pieces ([`SAMPLE`]),
//! and only doubtful pieces are read a second time (`ScanOptions::once`).
//! The library's messages are English prose and go to the service log; the
//! window is built from the numbers ([`Progress`], [`ScanSummary`]) and says
//! them in its own words.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use ssd_refresh::control::{Control, DiskEvent, ProgressUpdate, Stage};
use ssd_refresh::common::Priority;
use ssd_refresh::outcome::{RunStatus, ScanOutcome};
use ssd_refresh::reader::{ReadOptions, Sample};
use ssd_refresh::scan::ScanOptions;
use ssd_refresh::{SmartStatus, VolumeInfo};

use crate::estimate::{Current, Estimator, Shown};
use crate::map::DiskMap;

/// The large files start this much before the small ones, so that the speed
/// of the disk alone, at which most of them will be read, is known from the
/// start ([`crate::estimate`]).
const LARGE_LEAD: Duration = Duration::from_millis(1500);

/// Of a large file, 4 MiB of each 32 MiB of a continuous part are read, and
/// its end. Data gets slow with age, and what was written together is of one
/// age, over far more than 32 MiB; so the pieces find it, in an eighth of the
/// time. They even find more than reading everything does: the library times
/// each continuous part as one, and 200 slow MB in 10 GB vanish in the
/// average. 4 MiB is the least it judges alone.
///
/// Three slow pieces and a second of slow reading decide: the file is slow
/// and will be rewritten whole, reading on would tell nothing more. On the
/// owner's old SATA SSD (H:, 2026-12-26: 793 of 977 files slow, 19 MB/s)
/// step 2 took 1 h 35 min and the repeats of the library three times that.
pub(crate) const SAMPLE: Sample = Sample {
    piece: 4 << 20,
    every: 32 << 20,
    enough: Some((3, Duration::from_secs(1))),
};

/// Every piece, none left out ([`Settings::whole`]). Timed and decided as in
/// [`SAMPLE`]: a slow place does not vanish in the average of a large file,
/// and a file that is slow for certain is not read a second time.
const WHOLE: Sample = Sample {
    every: SAMPLE.piece,
    ..SAMPLE
};

/// How the check reads.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Slower than this is slow (MB = 10^6 bytes).
    pub threshold_mbps: f64,
    /// Files read at the same time in step 2.
    pub parallel: usize,
    /// Large files are read to their end, not in pieces: on a volume of large
    /// files eight times as much; where they are slow, more.
    pub whole: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            threshold_mbps: ReadOptions::default().threshold_mbps,
            parallel: 8,
            whole: false,
        }
    }
}

/// Where a check is now, for the window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    /// `find`, `read`, `recheck`; `refresh`.
    pub stage: String,
    /// The round of step 3: 1, 2, or 3 after the wait; 0 in other stages.
    pub round: u8,
    pub files_done: u64,
    /// 0 while the files are still being found.
    pub total_files: u64,
    /// Of the files whose speed can be measured: read so far, and in all.
    pub bytes_done: u64,
    pub total_bytes: u64,
    /// What comes from the disk now.
    pub mbps: f64,
    /// To the end of the whole check, not of this stage; `None`: not known
    /// yet.
    pub eta_secs: Option<u64>,
    /// Of the whole check, for the bar.
    pub percent: Option<f64>,
    /// A check that reads large files to their end ([`Settings::whole`]).
    #[serde(default)]
    pub whole: bool,
    /// `check`: files with doubtful places so far; `slow`: slow ones, in this step.
    pub check: u64,
    pub slow: u64,
    pub errors: u64,
    /// Files compressed by NTFS, when they are not measured; else 0.
    pub compressed_files: u64,
    pub compressed_bytes: u64,
    /// A refresh (`stage`: `refresh`): what is done with the file now —
    /// `read`, `move`, `check` — and the files moved, left where they were,
    /// and failed so far.
    #[serde(default)]
    pub step: String,
    #[serde(default)]
    pub moved: u64,
    #[serde(default)]
    pub kept: u64,
    #[serde(default)]
    pub failed: u64,
    /// The file being read or moved now, and its size; empty: none, or many
    /// at once (btrfs moves chunks of the volume).
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub file_size: u64,
}

impl Progress {
    /// The library's counts of files with our own counts of bytes and time.
    fn new(u: &ProgressUpdate, shown: &Shown) -> Self {
        Progress {
            stage: u.stage.as_str().into(),
            round: u.round,
            files_done: u.files_done,
            total_files: u.total_files,
            // While files are found, the bytes are those found so far.
            bytes_done: if u.stage == Stage::Find { u.bytes_done } else { shown.bytes_done },
            total_bytes: shown.total_bytes,
            mbps: shown.mbps,
            eta_secs: shown.eta_secs,
            percent: shown.percent,
            check: u.check,
            slow: u.slow,
            errors: u.errors,
            compressed_files: shown.compressed_files,
            compressed_bytes: shown.compressed_bytes,
            ..Default::default()
        }
    }
}

/// A slow file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SlowFile {
    pub path: String,
    pub size: u64,
    /// The file's speed, and that of its slowest piece (MB/s).
    pub mbps: f64,
    pub min_mbps: Option<f64>,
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

/// The slow files that a check wrote to `report`, slowest first. All of them:
/// the library's own list ends at 500.
pub fn slow_files(report: &Path) -> io::Result<Vec<SlowFile>> {
    let mut files: Vec<SlowFile> = ssd_refresh::report::read_scan(report)?
        .into_iter()
        .filter(|r| r.status == "OK" && r.slow)
        .map(|r| SlowFile {
            path: r.path,
            size: r.size,
            mbps: r.mbps,
            min_mbps: r.min_mbps,
        })
        .collect();
    files.sort_by(|a, b| a.mbps.total_cmp(&b.mbps));
    Ok(files)
}

/// What a check found.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ScanSummary {
    /// `completed` or `stopped` (by the stop button or the service stopping).
    pub status: String,
    pub total_files: usize,
    /// Files whose speed was measured.
    pub measured_files: usize,
    /// Too small, empty, links, more names of one file.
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
    /// Bytes read from the disk in step 2; of large files, only the pieces,
    /// unless it was `whole`.
    pub read_bytes: u64,
    /// Large files were read to their end ([`Settings::whole`]).
    #[serde(default)]
    pub whole: bool,
    /// Of the skipped files, those compressed by NTFS, and their size: 0
    /// when they were measured on the volume, as the service does. Not in
    /// the records of the first test build.
    #[serde(default)]
    pub compressed_files: u64,
    #[serde(default)]
    pub compressed_bytes: u64,
    pub threshold_mbps: f64,
    pub health: Health,
}

impl ScanSummary {
    fn from_outcome(
        o: &ScanOutcome,
        read_bytes: u64,
        (compressed_files, compressed_bytes): (u64, u64),
        settings: &Settings,
        health: Health,
    ) -> Self {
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
            whole: settings.whole,
            compressed_files,
            compressed_bytes,
            threshold_mbps: settings.threshold_mbps,
            health,
        }
    }
}

/// The file system's serial number of the volume at `root`: what tells
/// whether a letter, or a mount point, still names the volume checked before.
pub fn volume_serial(root: &Path) -> Option<u64> {
    #[cfg(target_os = "linux")]
    return crate::linux::serial(root).ok();
    #[cfg(not(target_os = "linux"))]
    ssd_refresh::sys::volume(root).ok().map(|v| v.id)
}

/// What the drive of `vol` says about its health. Asked before a check, and
/// again before a refresh.
fn health_of(vol: &VolumeInfo) -> Health {
    #[cfg(target_os = "linux")]
    return crate::linux::health(&vol.root);
    #[cfg(not(target_os = "linux"))]
    Health::of(&vol.health.status, vol.health.model.as_deref())
}

/// What a refresh asks of the volume first.
pub struct VolumeFacts {
    pub is_system: bool,
    pub free_bytes: u64,
    pub health: Health,
}

pub fn volume_facts(root: &Path) -> io::Result<VolumeFacts> {
    let v = ssd_refresh::sys::volume(root)?;
    Ok(VolumeFacts {
        is_system: v.is_system,
        free_bytes: v.free_bytes,
        health: health_of(&v),
    })
}

/// The map of the volume at `root` before anything is read: what is in use
/// (Windows: the volume bitmap, which needs administrator rights; Linux: the
/// list `FS_IOC_GETFSMAP` gives; without it every cell starts free and fills
/// as it is read).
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
    #[cfg(target_os = "linux")]
    match crate::linux::usage(&vol.root) {
        Ok(u) => {
            let mut map = DiskMap::new(u.total);
            map.mark_used_places(&u.used);
            return Ok(map);
        }
        Err(e) => tracing::warn!(error = %e, root = %root.display(), "the places in use were not read"),
    }
    Ok(DiskMap::new(vol.total_bytes))
}

fn options(root: &Path, report: &Path, settings: &Settings) -> ScanOptions {
    ScanOptions {
        root: PathBuf::from(root),
        out: PathBuf::from(report),
        hash: false,
        resume: false,
        parallel: settings.parallel.max(1),
        read: ReadOptions {
            threshold_mbps: settings.threshold_mbps,
            // At the lowest priority, the library's choice for step 2, Windows
            // holds each read back while anything else uses the disk: on a
            // system volume the check took six times as long.
            io_priority: Priority::Normal,
            sample: Some(if settings.whole { WHOLE } else { SAMPLE }),
            // A large file on a slow disk takes an hour.
            interrupt: true,
            ..ReadOptions::default()
        },
        after_wait: Duration::ZERO,
        once: true,
        large_lead: LARGE_LEAD,
        mixed_order: true,
        // The service may read the volume; a program without administrator
        // rights may not, and then they are skipped.
        compressed: true,
    }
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
    #[cfg(target_os = "linux")]
    crate::btrfs::install();
    let vol = ssd_refresh::sys::volume(root)?;
    let health = health_of(&vol);
    let ctl = Control::new(None);
    ctl.set_logger(Arc::new(|line: &str| {
        let line = line.trim_end();
        if !line.trim().is_empty() {
            tracing::info!(target: "ssd_refresh", "{line}");
        }
    }));
    let start = Instant::now();
    let estimate = Arc::new(Mutex::new(Estimator::new(Duration::ZERO)));
    let current = Arc::new(Mutex::new(Current::default()));
    {
        let (estimate, current, whole) = (estimate.clone(), current.clone(), settings.whole);
        ctl.set_progress_reporter(Arc::new(move |u: ProgressUpdate| {
            let shown = estimate.lock().unwrap().shown(start.elapsed().as_secs_f64(), &u);
            let (file, file_size) = current.lock().unwrap().file();
            on_progress(Progress { file, file_size, whole, ..Progress::new(&u, &shown) });
        }));
    }
    {
        let (map, estimate) = (map.clone(), estimate.clone());
        let weak = Arc::downgrade(&ctl);
        ctl.set_disk_observer(Arc::new(move |event: &DiskEvent<'_>| {
            let thread = std::thread::current().id();
            current.lock().unwrap().event(start.elapsed().as_secs_f64(), event);
            if matches!(event, DiskEvent::Read { .. }) {
                let mut e = estimate.lock().unwrap();
                e.event(thread, start.elapsed().as_secs_f64(), event);
            }
            match event {
                DiskEvent::ReadStarted { .. }
                | DiskEvent::Read { .. }
                | DiskEvent::Skipped { .. }
                | DiskEvent::Moved { .. } => {
                    let Some(map) = &map else { return };
                    let round = weak.upgrade().map_or(0, |c| c.round());
                    map.lock().unwrap().event(thread, round, event);
                }
                _ => {
                    let mut e = estimate.lock().unwrap();
                    e.event(thread, start.elapsed().as_secs_f64(), event);
                }
            }
        }));
    }
    let options = options(root, report, settings);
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
    let (read_bytes, compressed) = {
        let e = estimate.lock().unwrap();
        (e.read_bytes(), e.compressed())
    };
    // There a folder does not tell which of its files NTFS packed: the report
    // does, after the run.
    #[cfg(target_os = "linux")]
    let compressed = packed(report).unwrap_or(compressed);
    match outcome.status {
        RunStatus::Completed | RunStatus::Stopped => Ok(ScanSummary::from_outcome(
            &outcome,
            read_bytes,
            compressed,
            settings,
            health,
        )),
        other => Err(io::Error::other(format!("the check could not run: {other:?}"))),
    }
}

/// The files that were left out because NTFS packed them: their number and
/// size. Not those that Windows packed in its own way (`compact /exe`): they
/// are not refreshed on Windows either.
#[cfg(target_os = "linux")]
fn packed(report: &Path) -> io::Result<(u64, u64)> {
    use ssd_refresh::common::Kind;
    let rows = ssd_refresh::report::read_scan(report)?;
    let left = |r: &&ssd_refresh::report::ScanRecord| r.status == "SKIP" && Kind::parse(&r.kind) == Some(Kind::Compressed);
    Ok(rows.iter().filter(left).fold((0, 0), |(n, size), r| (n + 1, size + r.size)))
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
    fn progress_has_the_librarys_files_and_our_own_bytes_and_time() {
        let u = ProgressUpdate {
            stage: Stage::Recheck,
            round: 2,
            files_done: 3,
            bytes_done: 1000,
            eta_secs: Some(1),
            ..Default::default()
        };
        let shown = Shown {
            bytes_done: 10,
            eta_secs: Some(40),
            ..Default::default()
        };
        let p = Progress::new(&u, &shown);
        assert_eq!((p.stage.as_str(), p.round, p.files_done), ("recheck", 2, 3));
        assert_eq!((p.bytes_done, p.eta_secs), (10, Some(40)));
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
        let settings = Settings::default();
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
        if summary.measured_files == 6 {
            // Every byte of the files came from the disk, in whole sectors.
            let size: u64 = (0..6).map(|i| 300_000 + i * 4096).sum();
            assert!((size..size + 6 * 4096).contains(&summary.read_bytes), "{}", summary.read_bytes);
        }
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

    /// A large file in both modes: in pieces, and to its end.
    #[test]
    fn a_whole_check_reads_large_files_to_their_end() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        const SIZE: u64 = 100 << 20;
        let bytes: Vec<u8> = (0..SIZE).map(|i| (i >> 9) as u8 ^ i as u8).collect();
        let mut large = std::fs::File::create(data.join("large.bin")).unwrap();
        std::io::Write::write_all(&mut large, &bytes).unwrap();
        // Without this ext4 has no place for it yet.
        large.sync_all().unwrap();
        drop(large);
        let check = |whole: bool| {
            let settings = Settings { whole, ..Default::default() };
            let last = Arc::new(Mutex::new(Progress::default()));
            let sink = last.clone();
            let report = dir.path().join(format!("{whole}.csv"));
            let told = Arc::new(move |p| *sink.lock().unwrap() = p);
            let s = run(&data, &report, &settings, &|| false, None, told).unwrap();
            assert_eq!((s.status.as_str(), s.whole), ("completed", whole));
            let last = last.lock().unwrap().clone();
            assert_eq!(last.whole, whole);
            s
        };
        let (pieces, whole) = (check(false), check(true));
        // Where the places are not known (tmpfs), it is one piece in both modes.
        let placed = {
            use ssd_refresh::sys;
            let f = sys::open_meta(&data.join("large.bin")).unwrap();
            let block = sys::volume(&data).unwrap().block;
            sys::layout(&f, &sys::meta(&f).unwrap(), block).unwrap().known
        };
        println!("placed {placed}: {} and {}", pieces.read_bytes, whole.read_bytes);
        if whole.measured_files == 1 {
            assert_eq!(whole.read_bytes, SIZE);
        }
        if whole.measured_files == 1 && placed {
            assert!(pieces.read_bytes < SIZE, "{}", pieces.read_bytes);
        }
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

    /// Compressed files, made in `OB_SSD_RAW_DIR` on NTFS and left there:
    /// what comes from the volume is their data, and each is measured. Without
    /// administrator rights the volume is closed, and they are skipped and
    /// counted as before.
    #[cfg(windows)]
    #[test]
    #[ignore = "native: writes 60 MB to a folder of this machine"]
    fn compressed_files_are_measured_on_the_volume() {
        use ssd_refresh::sys;
        let Ok(dir) = std::env::var("OB_SSD_RAW_DIR") else { return };
        let dir = PathBuf::from(dir).join(format!("packed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Everything written there from now on is compressed.
        let made = std::process::Command::new("compact.exe").arg("/c").arg(&dir).output().unwrap();
        assert!(made.status.success());
        let mut state = 1u64;
        let noise: Vec<u8> = (0..10 << 20)
            .map(|_| {
                state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                (state >> 56) as u8
            })
            .collect();
        // Half noise, half zeroes in each 64 KiB: packed to about a half.
        let half: Vec<u8> = noise
            .iter()
            .cycle()
            .take(40 << 20)
            .enumerate()
            .map(|(i, b)| if i % 65536 < 32768 { *b } else { 0 })
            .collect();
        let write = |name: &str, data: &[u8]| {
            let mut f = std::fs::File::create(dir.join(name)).unwrap();
            std::io::Write::write_all(&mut f, data).unwrap();
            f.sync_all().unwrap();
        };
        write("noise.bin", &noise);
        write("half.bin", &half);
        (0..100).for_each(|i| write(&format!("small{i}.bin"), &half[i * 65536..][..65536 + i * 100]));

        let vol = sys::volume(&dir).unwrap();
        let on_disk = |name: &str| {
            let f = sys::open_meta(&dir.join(name)).unwrap();
            let m = sys::meta(&f).unwrap();
            assert!(m.compressed, "{name}");
            sys::layout(&f, &m, vol.block).unwrap().of_volume()
        };
        let packed: u64 = std::fs::read_dir(&dir)
            .unwrap()
            .flat_map(|e| on_disk(e.unwrap().file_name().to_str().unwrap()).0.extents)
            .map(|x| x.len)
            .sum();
        let (places, size) = on_disk("half.bin");
        let data: u64 = places.extents.iter().map(|x| x.len).sum();
        println!(
            "half.bin: {} MiB on the disk in {} places, read as {} MiB in {}",
            data >> 20, places.extents.len(), size >> 20, places.runs().extents.len()
        );
        assert!(data < 30 << 20, "it is packed");

        let volume = sys::open_volume_direct(&vol);
        if let Ok(volume) = &volume {
            // Noise cannot be packed: its units lie on the disk as they are.
            let (places, size) = on_disk("noise.bin");
            assert!(size >= noise.len() as u64);
            let mut q = sys::IoQueue::new(1, 1 << 20);
            let mut done = 0;
            for x in &places.extents {
                let mut at = 0;
                while at < x.len {
                    let n = (x.len - at).min(1 << 20) as usize;
                    q.submit(volume, 0, x.physical.unwrap() + at, n).unwrap();
                    let (_, read, _) = q.wait_any();
                    assert_eq!(read.unwrap(), n);
                    let from = done;
                    assert!(q.buf(0)[..n] == noise[from..from + n], "other data at {from}");
                    at += n as u64;
                    done += n;
                }
            }
            assert_eq!(done, noise.len());
            println!("noise.bin: the volume has its data in {} places", places.extents.len());
        }
        let map = Arc::new(Mutex::new(DiskMap::new(vol.total_bytes)));
        let settings = Settings::default();
        let report = dir.with_extension("csv");
        let s = run(&dir, &report, &settings, &|| false, Some(map.clone()), Arc::new(|_| {})).unwrap();
        let t = map.lock().unwrap().snapshot().totals;
        println!("administrator {} | {s:?} | map {t:?} | packed {packed}", volume.is_ok());
        assert_eq!((s.total_files, s.error_files), (102, 0));
        if volume.is_ok() {
            assert_eq!((s.measured_files, s.compressed_files), (102, 0));
            // Every place is on the map; of the large files only pieces are read.
            assert_eq!(t.ok + t.check + t.slow, packed);
            assert!((packed / 4..size + (20 << 20)).contains(&s.read_bytes));
        } else {
            assert_eq!((s.measured_files, s.compressed_files), (0, 102));
            assert_eq!(t.skipped, packed);
        }
    }

    /// Records a real check of `OB_SSD_ETA_DIR` for `estimate::tests::replay`:
    /// when each file was taken up, its data came and it was done, to
    /// `OB_SSD_ETA_OUT` (sizes and times, no names). Tuning the estimate on
    /// recordings spares the disk, and the same run can be compared.
    #[test]
    #[ignore = "native: reads a folder or a volume of this machine"]
    fn record_for_replay() {
        use std::collections::HashMap;
        use std::fmt::Write;
        let (Ok(dir), Ok(out)) = (std::env::var("OB_SSD_ETA_DIR"), std::env::var("OB_SSD_ETA_OUT"))
        else {
            return;
        };
        let report = PathBuf::from(format!("{out}.csv"));
        let trace: Arc<Mutex<(String, HashMap<std::thread::ThreadId, usize>)>> = Arc::default();
        let start = Instant::now();
        let ctl = Control::new(None);
        let sink = trace.clone();
        ctl.set_progress_reporter(Arc::new(move |u: ProgressUpdate| {
            let mut t = sink.lock().unwrap();
            let (now, stage, eta) = (start.elapsed().as_secs_f64(), u.stage.as_str(), u.eta_secs.unwrap_or(0));
            writeln!(t.0, "U {now:.6} {stage} {} {} {} {} {} {eta}", u.round, u.files_done, u.total_files, u.check, u.slow)
                .unwrap();
        }));
        let sink = trace.clone();
        ctl.set_disk_observer(Arc::new(move |event: &DiskEvent<'_>| {
            let now = start.elapsed().as_secs_f64();
            let mut t = sink.lock().unwrap();
            let (text, lanes) = &mut *t;
            let next = lanes.len();
            let lane = *lanes.entry(std::thread::current().id()).or_insert(next);
            match *event {
                DiskEvent::Planned { stage, plan: p } => writeln!(
                    text,
                    "P {now:.6} {} {} {} {} {} {} {} {} {}",
                    stage.as_str(), p.lanes, p.small_files, p.small_bytes, p.large_files, p.large_bytes,
                    p.unmeasured_files, p.compressed_files, p.compressed_bytes
                ),
                DiskEvent::FileStarted { bytes, large } => {
                    writeln!(text, "S {now:.6} {lane} {} {large}", bytes.map_or(-1, |b| b as i64))
                }
                // The doubtful large pieces of step 2.
                DiskEvent::Read { stage: Stage::Read, extents, cut: false, .. } => extents
                    .iter()
                    .filter(|e| e.slow && e.bytes >= SAMPLE.piece)
                    .try_for_each(|e| writeln!(text, "R {now:.6} {lane} {} {:.6}", e.bytes, e.secs)),
                DiskEvent::Arrived { bytes } => writeln!(text, "A {now:.6} {lane} {bytes}"),
                DiskEvent::FileDone { again } => writeln!(text, "D {now:.6} {lane} {again}"),
                _ => Ok(()),
            }
            .unwrap();
        }));
        let mut options = options(Path::new(&dir), &report, &Settings::default());
        match std::env::var("OB_SSD_ETA_PRIORITY").as_deref() {
            Ok("very-low") => options.read.io_priority = Priority::VeryLow,
            Ok("low") => options.read.io_priority = Priority::Low,
            Ok("normal") => options.read.io_priority = Priority::Normal,
            _ => {}
        }
        if std::env::var_os("OB_SSD_ETA_WHOLE").is_some() {
            options.read.sample = None;
        }
        let outcome = ssd_refresh::scan::run(&options, ctl).unwrap();
        println!(
            "files {} measured {} skipped {} errors {} | slow {} fast after the wait {}",
            outcome.total_files, outcome.measured_files, outcome.skipped_files, outcome.error_files,
            outcome.slow_total, outcome.fast_after_wait
        );
        println!("END {:.1} s", start.elapsed().as_secs_f64());
        std::fs::write(&out, &trace.lock().unwrap().0).unwrap();
        let _ = std::fs::remove_file(report);
    }
}
