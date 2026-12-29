//! The refresh of the slow files of a check.
//!
//! On NTFS on Windows most of them are written anew where they lie
//! ([`crate::in_place_win`]). The others, and all on ext4, are moved by
//! `ssd_refresh::refresh::run`: for each file the library reads it whole and hashes it, asks the file
//! system to move its data to free places (NTFS: `FSCTL_MOVE_FILE`, what the
//! Windows defragmenter uses; ext4: `EXT4_IOC_MOVE_EXT`, what e4defrag uses),
//! and reads it again: the same hash, or the run stops. On btrfs the files
//! are moved in another way ([`crate::btrfs`]), and on the file systems of
//! Windows on Linux they are written anew where they lie
//! ([`crate::in_place`]).
//! It leaves alone what another program may be writing. Nothing but the place
//! of the data changes: no content, no times, no names.
//!
//! A run can take a day on a slow disk, so it may be stopped at any moment
//! and continued later from its log ([`run`] with `resume`): files that are
//! done are not read again, and one that was cut short is compared with the
//! hash of before the stop.
//!
//! [`run`] must be called on a thread of its own: see [`prepare`].

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use ssd_refresh::common::{Kind, Priority};
use ssd_refresh::control::{Control, DiskEvent, ProgressUpdate, Stage};
use ssd_refresh::outcome::RunStatus;
use ssd_refresh::reader::{ReadOptions, Sample};
use ssd_refresh::refresh::RefreshOptions;
use ssd_refresh::report::{read_refresh, read_scan};

use crate::estimate::{Current, RefreshEstimator};
use crate::map::{Cell, DiskMap};
use crate::scan::{Progress, SAMPLE};

/// The slow files of a report: what a refresh would move.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Work {
    pub files: usize,
    pub bytes: u64,
    /// How fast they were read, all together (MB/s); 0: not known.
    pub mbps: f64,
    /// Seconds a refresh takes, roughly: each is read at that speed twice,
    /// by us for the hash and by the system for the move, and once at the speed
    /// of new data.
    pub secs: f64,
    /// What is written: the files; on btrfs all that lies in one chunk with
    /// them.
    pub write_bytes: u64,
    /// The files are written anew where they lie (Windows; on Linux NTFS,
    /// exFAT, FAT): for an incremental copy nothing changes.
    pub in_place: bool,
    /// Of them moved all the same (Windows: compressed and encrypted ones).
    pub moved_files: usize,
    pub moved_bytes: u64,
}

/// New data on a SATA SSD, for the first estimate.
pub(crate) const NEW_DATA_MBPS: f64 = 400.0;

impl Work {
    fn of(files: impl Iterator<Item = (u64, f64)>) -> Work {
        let mut w = Work::default();
        let mut read = 0.0;
        for (bytes, mbps) in files {
            w.files += 1;
            w.bytes += bytes;
            read += bytes as f64 / 1e6 / mbps.max(0.1);
        }
        if read > 0.0 {
            w.mbps = w.bytes as f64 / 1e6 / read;
        }
        w.secs = 2.0 * read + w.bytes as f64 / 1e6 / NEW_DATA_MBPS;
        w.write_bytes = w.bytes;
        w
    }
}

/// What a refresh from `report` would move. `log`: of an unfinished run, whose
/// done files are left out.
pub fn work(report: &Path, log: Option<&Path>) -> io::Result<Work> {
    let done: std::collections::HashSet<String> = match log {
        Some(log) if log.exists() => read_refresh(log)?
            .into_iter()
            .filter(|r| !unfinished(&r["status"]))
            .map(|mut r| r.remove("path").unwrap_or_default())
            .collect(),
        _ => Default::default(),
    };
    let files = read_scan(report)?;
    Ok(Work::of(files.iter().filter_map(|r| {
        let kind = Kind::parse(&r.kind)?;
        let moves = kind.movable() || kind == Kind::Compressed;
        (r.status == "OK" && r.slow && moves && !done.contains(&r.path)).then_some((r.size, r.mbps))
    })))
}

/// The same with what only the volume at `root` can tell: on btrfs a file is
/// moved with all that lies around it.
pub fn work_on(root: &Path, report: &Path, log: Option<&Path>) -> io::Result<Work> {
    let work = work(report, log)?;
    #[cfg(target_os = "linux")]
    if crate::in_place::is_here(root) {
        return Ok(crate::in_place::work(work));
    } else if work.files > 0 && crate::btrfs::device(root).is_some() {
        return crate::btrfs_refresh::work(root, report, log, work);
    }
    #[cfg(windows)]
    if crate::in_place_win::is_here(root) {
        return crate::in_place_win::work(report, log, work);
    }
    let _ = root;
    Ok(work)
}

/// A file that a stop left for the next run.
pub(crate) fn unfinished(status: &str) -> bool {
    matches!(status, "PARTIAL" | "SKIP_STOPPED")
}

/// Why a file stayed where it was, for the window to say in its own words.
fn reason(status: &str) -> &'static str {
    match status {
        // Another program has it open for writing, or that cannot be told.
        "SKIP_BUSY" | "SKIP_WRITERS_UNKNOWN" => "busy",
        // Even the service may not write to it: files of Windows itself, on
        // Linux those that `chattr +i` or `+a` protects.
        "SKIP_FLUSH" => "protected",
        "SKIP_CHANGED" | "SKIP_IDENTITY" | "SKIP_MISSING" => "changed",
        // Read fast this time.
        "SKIP_FAST" => "fast",
        "SKIP_KIND" => "kind",
        "SKIP_SPACE" => "space",
        _ => "failed",
    }
}

/// A file that stayed where it was.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KeptFile {
    pub path: String,
    pub size: u64,
    /// `busy`, `protected`, `changed`, `kind`, `space`, `failed`.
    pub reason: String,
    /// The library's words, English.
    pub detail: String,
}

/// What a refresh did, over all its parts when it was stopped and continued.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RefreshSummary {
    /// `completed`, `stopped`, or `mismatch`: the data of a file is not what
    /// it was before the move, and nothing more was moved.
    pub status: String,
    /// Files that were to be moved, and of them handled.
    pub total_files: usize,
    pub done_files: usize,
    pub total_bytes: u64,
    pub moved_files: usize,
    pub moved_bytes: u64,
    /// The moved files: their speed before and right after (MB/s), and how
    /// many still have a slow place.
    pub before_mbps: f64,
    pub after_mbps: f64,
    pub still_slow: usize,
    /// Files that stayed where they were, by [`KeptFile::reason`]; `fast` are
    /// those that were not slow any more. Which they are: [`kept_files`].
    pub kept: BTreeMap<String, usize>,
    /// The files whose data could not be confirmed after the move.
    pub damaged: Vec<String>,
}

/// The files that the refresh with this `log` left where they were, though
/// they were slow, in the order it came to them.
pub fn kept_files(log: &Path) -> io::Result<Vec<KeptFile>> {
    let kept = |status: &str| {
        !unfinished(status)
            && !matches!(status, "OK" | "CHANGED" | "MISMATCH" | "VERIFY_FAILED" | "SKIP_FAST")
    };
    Ok(read_refresh(log)?
        .into_iter()
        .filter(|r| kept(&r["status"]))
        .map(|r| KeptFile {
            path: r["path"].clone(),
            size: r["size"].parse().unwrap_or(0),
            reason: reason(&r["status"]).into(),
            detail: r["detail"].clone(),
        })
        .collect())
}

/// What a refresh had done when it ended without a word: the service was
/// killed, or the power went. From its log; it can go on.
pub fn cut_short(report: &Path, log: &Path) -> io::Result<RefreshSummary> {
    summary(report, log, RunStatus::Stopped)
}

pub(crate) fn summary(report: &Path, log: &Path, status: RunStatus) -> io::Result<RefreshSummary> {
    let work = work(report, None)?;
    let rows = if log.exists() { read_refresh(log)? } else { Vec::new() };
    let mut s = RefreshSummary {
        total_files: work.files,
        total_bytes: work.bytes,
        ..Default::default()
    };
    let (mut before, mut after) = (0.0, 0.0);
    for r in &rows {
        let number = |k: &str| r[k].parse::<f64>().unwrap_or(0.0);
        let status = r["status"].as_str();
        if unfinished(status) {
            continue;
        }
        s.done_files += 1;
        match status {
            "OK" | "CHANGED" => {
                let size = r["size"].parse::<u64>().unwrap_or(0);
                s.moved_files += 1;
                s.moved_bytes += size;
                before += size as f64 / 1e6 / number("before_mbps").max(0.1);
                after += size as f64 / 1e6 / number("after_mbps").max(0.1);
                s.still_slow += usize::from(r["after_slow"] == "1");
            }
            "MISMATCH" | "VERIFY_FAILED" => s.damaged.push(r["path"].clone()),
            _ => *s.kept.entry(reason(status).into()).or_default() += 1,
        }
    }
    if before > 0.0 && after > 0.0 {
        s.before_mbps = s.moved_bytes as f64 / 1e6 / before;
        s.after_mbps = s.moved_bytes as f64 / 1e6 / after;
    }
    s.status = if !s.damaged.is_empty() {
        "mismatch"
    } else if status == RunStatus::Stopped || s.done_files < s.total_files {
        "stopped"
    } else {
        "completed"
    }
    .into();
    Ok(s)
}

/// What the check with this `report` and the refresh with this `log` found
/// out about each file: path, size, and what the map shows for it. The slow
/// and the moved ones first, then the large ones. A file whose move was cut
/// short and whose rest then read fast is taken for moved as a whole: the log
/// does not say which part stayed.
fn found(report: &Path, log: Option<&Path>) -> io::Result<Vec<(String, u64, Cell)>> {
    let mut moved: std::collections::HashMap<String, Cell> = match log {
        Some(log) if log.exists() => read_refresh(log)?
            .into_iter()
            .filter_map(|mut r| {
                let state = match r["status"].as_str() {
                    "OK" | "CHANGED" if r["after_slow"] == "1" => Cell::StillSlow,
                    "OK" | "CHANGED" => Cell::Moved,
                    "SKIP_FAST" => Cell::Ok,
                    _ => return None,
                };
                Some((r.remove("path")?, state))
            })
            .collect(),
        _ => Default::default(),
    };
    let mut files: Vec<(String, u64, Cell)> = read_scan(report)?
        .into_iter()
        .filter(|r| r.status == "OK")
        .map(|r| {
            let checked = if r.slow { Cell::Slow } else { Cell::Ok };
            let state = moved.remove(&r.path).unwrap_or(checked);
            (r.path, r.size, state)
        })
        .collect();
    files.sort_by_key(|(_, size, state)| (*state == Cell::Ok, std::cmp::Reverse(*size)));
    Ok(files)
}

/// The map of the volume at `root` as an earlier check and the refresh made
/// from it left it, for a service that was restarted since: from the bitmap,
/// their files, and where each file lies now. A system volume has hundreds of
/// thousands of files; what is not looked up `within` that time stays as not
/// read, and that is the small ones.
pub fn recall(root: &Path, report: &Path, log: Option<&Path>, within: Duration) -> io::Result<DiskMap> {
    use ssd_refresh::sys;
    #[cfg(target_os = "linux")]
    crate::btrfs::install();
    let mut map = crate::scan::volume_map(root)?;
    let block = sys::volume(root)?.block;
    let start = Instant::now();
    let files = found(report, log)?;
    #[cfg(any(windows, target_os = "linux"))]
    let half = log.map(crate::rewrite::reached).transpose()?.unwrap_or_default();
    #[cfg(not(any(windows, target_os = "linux")))]
    let half: std::collections::HashMap<String, (u64, String)> = Default::default();
    let mut drawn = 0usize;
    for (path, size, state) in &files {
        if start.elapsed() > within {
            break;
        }
        let half = half.get(path).filter(|_| *state == Cell::Slow);
        drawn += usize::from(draw(&mut map, Path::new(path), *size, *state, half, block));
    }
    tracing::info!(files = files.len(), drawn, secs = start.elapsed().as_secs_f64(), "the map is drawn from the last check");
    Ok(map)
}

/// One file of [`recall`]. `half`: a stop left it written anew where it lies
/// up to there, in this state (`rewrite::reached`). That part is not gone
/// over again, so nothing would show it as refreshed later.
pub(crate) fn draw(map: &mut DiskMap, path: &Path, size: u64, state: Cell, half: Option<&(u64, String)>, block: u64) -> bool {
    use ssd_refresh::sys;
    // Gone, or not the file that was read.
    let Ok(file) = sys::open_meta(path) else { return false };
    let Ok(meta) = sys::meta(&file) else { return false };
    if meta.size != size {
        return false;
    }
    let Ok(layout) = sys::layout(&file, &meta, block) else { return false };
    #[cfg(windows)]
    let now = crate::in_place_win::state(&meta);
    #[cfg(not(windows))]
    let now = meta.key();
    match half.filter(|(_, then)| *then == now) {
        Some((at, _)) => map.known_in_part(&layout, *at),
        None => map.known(&layout, state),
    }
    true
}

/// Turns on the rights the library asks for, for the whole process. The
/// caller then takes `SeRestorePrivilege` away from the thread that calls
/// [`run`]: with it, files that nobody may write are opened for writing past
/// their rights, and the library, tested without it, would move files it is
/// meant to leave alone.
pub fn prepare() {
    ssd_refresh::sys::enable_privileges();
}

fn options(root: &Path, report: &Path, log: &Path, resume: bool, force: bool) -> RefreshOptions {
    RefreshOptions {
        from: PathBuf::from(report),
        out: PathBuf::from(log),
        select_all: force,
        force,
        // The window has asked; the library wants the volume named.
        confirm: ssd_refresh::sys::volume(root).ok().map(|v| ssd_refresh::sys::volume_label(&v)),
        allow_system_volume: true,
        resume,
        dry_run: false,
        stop_after: 0,
        max_chunk_mb: 16,
        control_fraction: 0.0,
        read: ReadOptions {
            io_priority: Priority::Normal,
            // Judged by the same pieces as in the check, but all of them.
            sample: Some(Sample {
                enough: None,
                ..SAMPLE
            }),
            interrupt: true,
            ..ReadOptions::default()
        },
        once: true,
        compressed: true,
    }
}

/// Move the slow files of `report` (a check of the volume at `root`) to new
/// places, writing the library's log to `log`: a new file, or with `resume`
/// that of the run to continue. `force`: all files of the report, slow or
/// not — for tests. The rest as in [`crate::scan::run`].
#[allow(clippy::too_many_arguments)]
pub fn run(
    root: &Path,
    report: &Path,
    log: &Path,
    resume: bool,
    force: bool,
    stop: &(dyn Fn() -> bool + Sync),
    map: Option<Arc<Mutex<DiskMap>>>,
    on_progress: Arc<dyn Fn(Progress) + Send + Sync>,
) -> io::Result<RefreshSummary> {
    #[cfg(target_os = "linux")]
    {
        crate::btrfs::install();
        if crate::btrfs::open(root).is_ok_and(|f| crate::btrfs::is_btrfs(&f)) {
            return crate::btrfs_refresh::run(root, report, log, resume, force, stop, map, on_progress);
        }
        if crate::in_place::is_here(root) {
            return crate::in_place::run(root, report, log, resume, force, stop, map, on_progress);
        }
    }
    #[cfg(windows)]
    if crate::in_place_win::is_here(root) {
        return crate::in_place_win::run(root, report, log, resume, force, stop, map, on_progress);
    }
    moved(root, report, log, resume, force, stop, map, on_progress)
}

/// The same, all files by a move: the library's own way.
#[allow(clippy::too_many_arguments)]
pub(crate) fn moved(
    root: &Path,
    report: &Path,
    log: &Path,
    resume: bool,
    force: bool,
    stop: &(dyn Fn() -> bool + Sync),
    map: Option<Arc<Mutex<DiskMap>>>,
    on_progress: Arc<dyn Fn(Progress) + Send + Sync>,
) -> io::Result<RefreshSummary> {
    let ctl = Control::new(None);
    ctl.set_logger(Arc::new(|line: &str| {
        let line = line.trim_end();
        if !line.trim().is_empty() {
            tracing::info!(target: "ssd_refresh", "{line}");
        }
    }));
    let start = Instant::now();
    let todo = work(report, resume.then_some(log))?;
    let estimate = Arc::new(Mutex::new(RefreshEstimator::new(todo.bytes, todo.secs)));
    let current = Arc::new(Mutex::new(Current::default()));
    {
        let (estimate, current) = (estimate.clone(), current.clone());
        ctl.set_progress_reporter(Arc::new(move |u: ProgressUpdate| {
            if u.stage == Stage::Refresh {
                let shown = estimate.lock().unwrap().shown(start.elapsed().as_secs_f64(), &u);
                let (file, file_size) = current.lock().unwrap().file();
                on_progress(Progress { file, file_size, ..shown });
            }
        }));
    }
    {
        let map = map.clone();
        ctl.set_disk_observer(Arc::new(move |event: &DiskEvent<'_>| {
            let now = start.elapsed().as_secs_f64();
            estimate.lock().unwrap().event(now, event);
            current.lock().unwrap().event(now, event);
            if let Some(map) = &map {
                map.lock().unwrap().event(std::thread::current().id(), 0, event);
            }
        }));
    }
    let options = options(root, report, log, resume, force);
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
        let r = ssd_refresh::refresh::run(&options, ctl.clone());
        done.store(true, Ordering::Relaxed);
        r
    });
    if let Some(Ok(mut m)) = map.as_ref().map(|m| m.lock()) {
        m.finish();
    }
    match outcome?.status {
        status @ (RunStatus::Completed | RunStatus::Stopped | RunStatus::DataMismatch) => {
            summary(report, log, status)
        }
        other => Err(io::Error::other(format!("the refresh could not run: {other:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use super::moved as moved_all;

    fn write(path: &Path, header: &[&str], rows: &[&[(&str, &str)]]) {
        let mut text = header.join(",") + "\n";
        for row in rows {
            let cell = |h: &&str| row.iter().find(|(k, _)| k == h).map_or("0", |(_, v)| *v);
            text += &(header.iter().map(cell).collect::<Vec<_>>().join(",") + "\n");
        }
        std::fs::write(path, text).unwrap();
    }

    fn scan_row<'a>(path: &'a str, kind: &'a str, slow: &'a str, mbps: &'a str) -> Vec<(&'a str, &'a str)> {
        vec![
            ("path", path),
            ("size", "100000000"),
            ("kind", kind),
            ("status", "OK"),
            ("slow", slow),
            ("mbps", mbps),
            ("error", ""),
            ("sha256", ""),
        ]
    }

    #[test]
    fn the_work_is_the_slow_files_and_what_a_stopped_run_left() {
        let dir = tempfile::tempdir().unwrap();
        let (report, log) = (dir.path().join("r.csv"), dir.path().join("l.csv"));
        let rows = [
            scan_row("a", "normal", "1", "20"),
            scan_row("b", "compressed", "1", "20"),
            scan_row("c", "normal", "1", "50"),
            scan_row("fast", "normal", "0", "500"),
            scan_row("link", "shared", "1", "20"),
        ];
        let rows: Vec<&[(&str, &str)]> = rows.iter().map(Vec::as_slice).collect();
        write(&report, &ssd_refresh::report::SCAN_HEADER, &rows);
        let w = work(&report, None).unwrap();
        assert_eq!((w.files, w.bytes), (3, 300_000_000));
        // The list has also the one that cannot be moved; the slowest first.
        let slow = crate::scan::slow_files(&report).unwrap();
        assert_eq!(slow.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["a", "b", "link", "c"]);
        assert!((w.mbps - 25.0).abs() < 0.01, "{w:?}");
        assert!((w.secs - 24.75).abs() < 0.01, "{w:?}");

        let row = |path, status, before, after, after_slow| {
            vec![
                ("path", path),
                ("size", "100000000"),
                ("status", status),
                ("before_mbps", before),
                ("after_mbps", after),
                ("after_slow", after_slow),
                ("writers", "0"),
                ("detail", "words"),
            ]
        };
        let rows = [row("a", "OK", "20", "500", "0"), row("b", "PARTIAL", "20", "0", "0")];
        let rows: Vec<&[(&str, &str)]> = rows.iter().map(Vec::as_slice).collect();
        write(&log, &ssd_refresh::report::REFRESH_HEADER, &rows);
        assert_eq!(work(&report, Some(&log)).unwrap().files, 2);
        let s = summary(&report, &log, RunStatus::Stopped).unwrap();
        assert_eq!((s.status.as_str(), s.done_files, s.total_files), ("stopped", 1, 3));
        assert_eq!(cut_short(&report, &log).unwrap(), s);
        // The map of a restarted service: `a` moved, `b` cut short, `c` waits.
        let states = |log| -> BTreeMap<String, Cell> {
            found(&report, log).unwrap().into_iter().map(|(path, _, state)| (path, state)).collect()
        };
        let now = states(Some(&log));
        assert_eq!((now["a"], now["b"], now["c"]), (Cell::Moved, Cell::Slow, Cell::Slow));
        assert_eq!(states(None)["a"], Cell::Slow);
        assert_eq!(cut_short(&report, &dir.path().join("none.csv")).unwrap().total_files, 3);

        // Continued: `b` moved, `c` in use.
        let rows = [
            row("a", "OK", "20", "500", "0"),
            row("b", "PARTIAL", "20", "0", "0"),
            row("b", "OK", "20", "250", "1"),
            row("c", "SKIP_BUSY", "0", "0", "0"),
        ];
        let rows: Vec<&[(&str, &str)]> = rows.iter().map(Vec::as_slice).collect();
        write(&log, &ssd_refresh::report::REFRESH_HEADER, &rows);
        assert_eq!(work(&report, Some(&log)).unwrap(), Work::default());
        let s = summary(&report, &log, RunStatus::Completed).unwrap();
        assert_eq!((s.status.as_str(), s.done_files), ("completed", 3));
        assert_eq!((s.moved_files, s.moved_bytes, s.still_slow), (2, 200_000_000, 1));
        assert!((s.before_mbps - 20.0).abs() < 0.01 && (s.after_mbps - 333.33).abs() < 0.01);
        assert_eq!(s.kept, BTreeMap::from([("busy".to_string(), 1)]));
        let kept = kept_files(&log).unwrap();
        assert_eq!(kept.len(), 1, "neither the moved ones nor the row that a later one replaced");
        assert_eq!((kept[0].path.as_str(), kept[0].reason.as_str()), ("c", "busy"));

        // Data that is not what it was outweighs everything else.
        let rows = [row("a", "MISMATCH", "20", "500", "0")];
        let rows: Vec<&[(&str, &str)]> = rows.iter().map(Vec::as_slice).collect();
        write(&log, &ssd_refresh::report::REFRESH_HEADER, &rows);
        let s = summary(&report, &log, RunStatus::DataMismatch).unwrap();
        assert_eq!((s.status.as_str(), s.damaged), ("mismatch", vec!["a".to_string()]));
    }

    /// Real moves on the NTFS volume of `OB_SSD_MOVE_DIR`, an empty folder:
    /// plain, small, packed, sparse and fragmented files, one that is being
    /// written, one that is held open. Everything is moved that may be, and
    /// every byte is what it was; stopped in the middle, it goes on.
    #[cfg(windows)]
    #[test]
    #[ignore = "native: moves files, needs administrator rights and an empty folder"]
    fn files_are_moved_and_keep_their_data() {
        use ssd_refresh::sys;
        use std::io::Write;
        let Ok(dir) = std::env::var("OB_SSD_MOVE_DIR") else { return };
        let dir = PathBuf::from(dir);
        let data = dir.join("data");
        std::fs::create_dir(&data).unwrap();
        let mut state = 7u64;
        let mut noise = |n: usize| -> Vec<u8> {
            (0..n)
                .map(|_| {
                    state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                    (state >> 56) as u8
                })
                .collect()
        };
        let put = |name: &str, bytes: &[u8]| {
            let path = data.join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::File::options().write(true).open(&path).unwrap().sync_all().unwrap();
        };
        put("large.bin", &noise(100 << 20));
        (0..200).for_each(|i| put(&format!("small{i}.bin"), &noise(5000 + i * 700)));
        // Two files that grow in turn: neither lies in one piece.
        {
            let mut two = ["odd.bin", "even.bin"].map(|n| std::fs::File::create(data.join(n)).unwrap());
            for _ in 0..200 {
                for f in &mut two {
                    f.write_all(&noise(100_000)).unwrap();
                    f.sync_all().unwrap();
                }
            }
        }
        let run_tool = |args: &[&std::ffi::OsStr]| {
            let out = std::process::Command::new(args[0]).args(&args[1..]).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stdout));
        };
        let packed = data.join("packed");
        std::fs::create_dir(&packed).unwrap();
        // NTFS packs nothing on a volume with clusters of more than 4 KiB.
        let packs = sys::volume(&data).unwrap().block <= 4096;
        if packs {
            run_tool(&["compact.exe".as_ref(), "/c".as_ref(), packed.as_ref()]);
        }
        let half: Vec<u8> = noise(30 << 20).iter().enumerate().map(|(i, b)| if i % 65536 < 20000 { *b } else { 0 }).collect();
        put("packed/half.bin", &half);
        (0..50).for_each(|i| put(&format!("packed/small{i}.bin"), &half[i * 65536..][..40_000 + i * 3000]));
        // A hole in the middle.
        let holes = data.join("sparse.bin");
        std::fs::File::create(&holes).unwrap();
        run_tool(&["fsutil.exe".as_ref(), "sparse".as_ref(), "setflag".as_ref(), holes.as_ref()]);
        {
            use std::io::{Seek, SeekFrom};
            let mut f = std::fs::File::options().write(true).open(&holes).unwrap();
            f.write_all(&noise(3 << 20)).unwrap();
            f.seek(SeekFrom::Start(50 << 20)).unwrap();
            f.write_all(&noise(3 << 20)).unwrap();
            f.sync_all().unwrap();
        }
        put("read-only.bin", &noise(2 << 20));
        let mut rights = std::fs::metadata(data.join("read-only.bin")).unwrap().permissions();
        rights.set_readonly(true);
        std::fs::set_permissions(data.join("read-only.bin"), rights).unwrap();
        put("held.bin", &noise(2 << 20));

        let files = |dir: &Path| -> Vec<PathBuf> {
            let mut all = Vec::new();
            let mut dirs = vec![dir.to_path_buf()];
            while let Some(d) = dirs.pop() {
                for e in std::fs::read_dir(d).unwrap().map(|e| e.unwrap().path()) {
                    if e.is_dir() { dirs.push(e) } else { all.push(e) }
                }
            }
            all.sort();
            all
        };
        let vol = sys::volume(&data).unwrap();
        // Path: its bytes, times and places.
        let look = || -> BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime, Vec<u64>)> {
            files(&data)
                .into_iter()
                .map(|p| {
                    let f = sys::open_meta(&p).unwrap();
                    let m = sys::meta(&f).unwrap();
                    let places = sys::layout(&f, &m, vol.block).unwrap();
                    let places = places.on_disk().filter_map(|e| e.physical).collect();
                    let time = std::fs::metadata(&p).unwrap().modified().unwrap();
                    (p.clone(), (std::fs::read(&p).unwrap(), time, places))
                })
                .collect()
        };
        let before = look();

        let report = dir.join("scan.csv");
        let settings = crate::scan::Settings::default();
        let found = crate::scan::run(&data, &report, &settings, &|| false, None, Arc::new(|_| {})).unwrap();
        println!("SCAN files {} measured {} errors {}", found.total_files, found.measured_files, found.error_files);

        prepare();
        let log = dir.join("move.csv");
        let map = Arc::new(Mutex::new(crate::scan::volume_map(&data).unwrap()));
        let used = map.lock().unwrap().snapshot().totals.used;
        let held = std::fs::File::options().write(true).open(data.join("held.bin")).unwrap();
        // Begun by a version that moved every file, and stopped after a while:
        // the large file is among the first, so the stop comes in the middle
        // of one. Gone on with by this one, and stopped again.
        let moved = Arc::new(Mutex::new(0u64));
        let seen = moved.clone();
        let stop = {
            let moved = moved.clone();
            move || *moved.lock().unwrap() > 30 << 20
        };
        let on_progress = Arc::new(move |p: Progress| {
            *seen.lock().unwrap() = p.bytes_done;
            println!("  {} {} {}/{} eta {:?} {:?} %", p.step, p.moved, p.bytes_done >> 20, p.total_bytes >> 20, p.eta_secs, p.percent.map(|p| p.round()));
        });
        let first = moved_all(&data, &report, &log, false, true, &stop, Some(map.clone()), on_progress.clone()).unwrap();
        println!("STOPPED {first:?}");
        let half: Vec<String> = read_refresh(&log).unwrap().into_iter().map(|r| r["path"].clone()).collect();
        println!("BEGUN {half:?}");
        let middle = look();
        *moved.lock().unwrap() = 0;
        let second = run(&data, &report, &log, true, true, &stop, Some(map.clone()), on_progress).unwrap();
        println!("STOPPED {second:?}");
        assert!(second.status == "stopped" && second.done_files > first.done_files);
        assert_eq!(look().values().map(|f| &f.0).collect::<Vec<_>>(), before.values().map(|f| &f.0).collect::<Vec<_>>());
        let start = Instant::now();
        let s = run(&data, &report, &log, true, true, &|| false, Some(map.clone()), Arc::new(|_| {})).unwrap();
        println!("DONE in {:.1} s {s:?}", start.elapsed().as_secs_f64());
        drop(held);
        let after = look();
        assert!(before.keys().eq(after.keys()));
        let mut stayed = Vec::new();
        for (path, (bytes, time, _)) in &before {
            let now = &after[path];
            assert!(*bytes == now.0, "other data in {}", path.display());
            assert_eq!(*time, now.1, "{}", path.display());
            if middle[path].2 == now.2 && !now.2.is_empty() {
                stayed.push(path.strip_prefix(&data).unwrap().to_string_lossy().into_owned());
            } else if !half.contains(&path.to_string_lossy().into_owned()) && !now.2.is_empty() {
                assert!(packs && path.starts_with(&packed), "{} is written where it lies", path.display());
            }
        }
        println!("STAYED {} of {}: {stayed:?}", stayed.len(), before.len());
        assert!(!packs || stayed.iter().filter(|n| n.starts_with("packed")).count() <= 2);
        assert!(stayed.contains(&"odd.bin".into()));
        assert_eq!(s.kept.get("busy"), Some(&1), "the file held open");
        assert_eq!(s.kept.get("protected"), Some(&1), "the read-only file");
        assert!(s.damaged.is_empty() && !s.kept.contains_key("failed"), "{s:?}");
        let rows = read_refresh(&log).unwrap();
        let of = |name: &str| rows.iter().rfind(|r| r["path"].ends_with(name)).unwrap();
        for name in ["large.bin", "odd.bin", "half.bin", "sparse.bin"] {
            assert_eq!(of(name)["status"], "OK", "{name}: {}", of(name)["detail"]);
        }
        assert_eq!(of("half.bin")["sha_after"].starts_with("packed:"), packs);
        let t = map.lock().unwrap().snapshot().totals;
        println!("MAP used {used} -> {t:?}");
        // The rest of the large file read fast after the stop and stayed.
        assert!(t.moved > 80 << 20);
        assert!((t.used + t.moved + t.still_slow).abs_diff(used) < 4 << 20, "nothing is lost or counted twice");
        // The same map for a service restarted since, from the files alone.
        let again = recall(&data, &report, Some(&log), Duration::from_secs(60)).unwrap().snapshot().totals;
        println!("RECALLED {again:?}");
        let sum = |t: crate::map::Totals| t.moved + t.still_slow;
        // The rest of the large file, when it read fast after the stop, stayed
        // where it was; here it counts as moved.
        let extra = sum(again).checked_sub(sum(t)).unwrap();
        assert!(extra < 100 << 20, "{again:?}");
        assert!((again.used + again.ok + sum(again)).abs_diff(used) < 4 << 20);
    }

    /// How long the slow files of `OB_SSD_MOVE_DIR` take by a move, and
    /// written where they lie. The folder is on a disk that reads slowly.
    #[cfg(windows)]
    #[test]
    #[ignore = "native: moves files, needs administrator rights and a slow disk"]
    fn both_ways_are_timed() {
        let Ok(dir) = std::env::var("OB_SSD_MOVE_DIR") else { return };
        let dir = PathBuf::from(dir);
        let out = std::env::temp_dir();
        let report = out.join("timed.csv");
        let found = crate::scan::run(&dir, &report, &crate::scan::Settings::default(), &|| false, None, Arc::new(|_| {})).unwrap();
        println!("SLOW files {} MiB {}", found.slow_files, found.slow_file_bytes >> 20);
        prepare();
        type Way = fn(&Path, &Path, &Path, bool, bool, &(dyn Fn() -> bool + Sync), Option<Arc<Mutex<DiskMap>>>, Arc<dyn Fn(Progress) + Send + Sync>) -> io::Result<RefreshSummary>;
        for (name, way) in [("moved", moved_all as Way), ("in place", run as Way), ("moved", moved_all as Way), ("in place", run as Way)] {
            let log = out.join(format!("timed-{}.csv", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()));
            let start = Instant::now();
            let s = way(&dir, &report, &log, false, false, &|| false, None, Arc::new(|_| {})).unwrap();
            println!("TIMED {name}: {:.1} s, files {} of {}, {} MiB, kept {:?}", start.elapsed().as_secs_f64(), s.moved_files, s.total_files, s.moved_bytes >> 20, s.kept);
        }
    }
}
