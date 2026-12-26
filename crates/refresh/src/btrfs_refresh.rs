//! The refresh on btrfs: chunk by chunk, not file by file.
//!
//! The slow files of the check lie in some of the volume's chunks. Each of
//! these is moved as a whole ([`crate::btrfs::move_chunk`]), the one with the
//! most slow data first: also what else lies in it, and what only a snapshot
//! has. A file all of whose chunks were moved is read again, by the same
//! pieces as in the check, through the checksums of btrfs — those from when it
//! was written, which say more than one taken from the slow data now. Only
//! files without checksums are hashed before and after.
//!
//! The log is that of the library (`REFRESH_HEADER`), so the summary, the list
//! of files left and the map after a restart are made as on other volumes.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ssd_refresh::common::{Extent, Kind, Layout, Meta};
use ssd_refresh::control::Control;
use ssd_refresh::csv::CsvWriter;
use ssd_refresh::outcome::RunStatus;
use ssd_refresh::reader::{read_file, ReadOptions, ReadResult, Sample};
use ssd_refresh::report::{read_refresh, read_scan, REFRESH_HEADER};
use ssd_refresh::sys;

use crate::btrfs::{self, Moved};
use crate::map::DiskMap;
use crate::refresh::{summary, unfinished, RefreshSummary, Work, NEW_DATA_MBPS};
use crate::scan::{Progress, SAMPLE};

/// The first row of the log: the chunks there were when the refresh began. A
/// later one holds what was moved. No file has this path.
const BEGAN: &str = "//btrfs";

/// A slow file of the check.
struct Slow {
    path: PathBuf,
    size: u64,
    mbps: f64,
    /// Its metadata when the refresh came to it.
    meta: Meta,
    /// The chunks it still waits for.
    chunks: BTreeSet<u64>,
    /// Without checksums: a hash of its data before the move.
    hash: Option<Option<[u8; 32]>>,
    extents: usize,
}

/// A chunk to move.
#[derive(Default)]
struct Todo {
    files: Vec<usize>,
    slow: u64,
    /// Seconds to read the slow data.
    slow_secs: f64,
    used: u64,
}

impl Todo {
    /// Read once, slow data at its speed; written; the slow files read again.
    fn secs(&self) -> f64 {
        let fast = self.used.saturating_sub(self.slow) + self.used + self.slow;
        self.slow_secs + fast as f64 / 1e6 / NEW_DATA_MBPS
    }
}

struct Plan {
    files: Vec<Slow>,
    chunks: BTreeMap<u64, Todo>,
    /// Files with nothing to move, and why (a status of the log).
    left: Vec<(PathBuf, u64, &'static str, String)>,
}

/// The files of `report` that wait: slow, of a kind that has places, and not
/// done in `log`.
fn waiting(report: &Path, log: &Path, force: bool) -> io::Result<Vec<(PathBuf, u64, f64)>> {
    let done: HashSet<String> = match log.exists() {
        true => read_refresh(log)?
            .into_iter()
            .filter(|r| !unfinished(&r["status"]))
            .map(|mut r| r.remove("path").unwrap_or_default())
            .collect(),
        false => HashSet::new(),
    };
    Ok(read_scan(report)?
        .into_iter()
        .filter(|r| {
            let kind = Kind::parse(&r.kind);
            let moves = kind.is_some_and(|k| k.movable() || k == Kind::Compressed);
            r.status == "OK" && moves && (r.slow || force) && !done.contains(&r.path)
        })
        .map(|r| (r.path.into(), r.size, r.mbps))
        .collect())
}

/// The first address after the chunks there were when this refresh began.
fn began(log: &Path) -> io::Result<Option<u64>> {
    if !log.exists() {
        return Ok(None);
    }
    Ok(read_refresh(log)?.iter().find(|r| r["path"] == BEGAN).and_then(|r| r["detail"].parse().ok()))
}

fn plan(volume: &File, files: Vec<(PathBuf, u64, f64)>, before: u64, within: Duration) -> io::Result<(Plan, bool)> {
    let start = Instant::now();
    let chunks = btrfs::chunks(volume)?;
    let mut p = Plan { files: Vec::new(), chunks: BTreeMap::new(), left: Vec::new() };
    for (path, size, mbps) in files {
        if start.elapsed() > within {
            return Ok((p, false));
        }
        let found = sys::open_meta(&path).and_then(|f| Ok((sys::meta(&f)?, btrfs::pieces(&f)?, btrfs::without_checksums(&f))));
        let (meta, pieces, unsure) = match found {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                p.left.push((path, size, "SKIP_MISSING", e.to_string()));
                continue;
            }
            Err(e) => {
                p.left.push((path, size, "SKIP_CHECK", e.to_string()));
                continue;
            }
        };
        if meta.size != size {
            p.left.push((path, size, "SKIP_CHANGED", "The file has another size now.".into()));
            continue;
        }
        let i = p.files.len();
        let mut of = BTreeSet::new();
        let mut seen = 0;
        for piece in &pieces.list {
            let Some(chunk) = btrfs::chunk_of(&chunks, piece.extent) else { continue };
            if chunk.at >= before || !chunk.data() || piece.extent == seen {
                continue;
            }
            seen = piece.extent;
            let todo = p.chunks.entry(chunk.at).or_default();
            // Of a large extent often only a part is of this file.
            let bytes = piece.extent_len.min(piece.len.max(4096));
            todo.slow += bytes;
            todo.slow_secs += bytes as f64 / 1e6 / mbps.max(0.1);
            if of.insert(chunk.at) {
                todo.files.push(i);
            }
        }
        p.files.push(Slow {
            path,
            size,
            mbps,
            meta,
            chunks: of,
            hash: unsure.then_some(None),
            extents: pieces.list.len(),
        });
    }
    for (at, todo) in &mut p.chunks {
        todo.used = btrfs::used_of(volume, *at)?;
        todo.slow = todo.slow.min(todo.used);
    }
    Ok((p, true))
}

/// What a refresh from `report` moves, for the warnings: beside the slow files
/// all that lies in their chunks ([`Work::write_bytes`]).
pub(crate) fn work(root: &Path, report: &Path, log: Option<&Path>, mut work: Work) -> io::Result<Work> {
    let volume = btrfs::open(root)?;
    let log = log.unwrap_or(Path::new(""));
    let files = waiting(report, log, false)?;
    let before = began(log)?.unwrap_or(u64::MAX);
    let (p, all) = plan(&volume, files, before, Duration::from_secs(10))?;
    if all {
        work.write_bytes = p.chunks.values().map(|t| t.used).sum();
        work.secs = p.chunks.values().map(Todo::secs).sum();
        return Ok(work);
    }
    // Too many files to look each up: at most everything there is.
    let mut used = 0;
    for c in btrfs::chunks(&volume)?.iter().filter(|c| c.data() && c.at < before) {
        used += btrfs::used_of(&volume, c.at)?;
    }
    work.write_bytes = used;
    work.secs += used.saturating_sub(work.bytes) as f64 * 2.0 / 1e6 / NEW_DATA_MBPS;
    Ok(work)
}

/// What the window is told, and when it ends: by the seconds each chunk should
/// take, set right by those the finished ones took.
struct Clock {
    start: Instant,
    total: f64,
    /// Foretold seconds of what is done, and of the chunk that moves now.
    done: f64,
    now: f64,
    since: Instant,
    shown: f64,
    p: Progress,
}

impl Clock {
    fn progress(&mut self) -> Progress {
        let elapsed = self.start.elapsed().as_secs_f64();
        // How much longer than foretold it takes; a guess until one is done.
        let pace = match self.done > 0.0 {
            true => (elapsed - self.since.elapsed().as_secs_f64()).max(0.001) / self.done,
            false => 1.0,
        };
        let expected = (self.now * pace).max(0.001);
        // Never quite there before it is.
        let part = 1.0 - (-self.since.elapsed().as_secs_f64() / expected * 1.5).exp();
        let done = self.done + self.now * part * 0.97;
        let percent = 100.0 * done / self.total.max(0.001);
        self.shown = self.shown.max(percent.min(100.0));
        let eta = (self.total - done).max(0.0) * pace;
        Progress {
            percent: Some(self.shown),
            eta_secs: (self.done > 0.0 || elapsed > 5.0).then_some(eta.round() as u64),
            ..self.p.clone()
        }
    }
}

struct Log {
    rows: CsvWriter,
    file: File,
}

impl Log {
    #[allow(clippy::too_many_arguments)]
    fn row(&mut self, path: &str, size: u64, status: &str, before: f64, after: Option<&ReadResult>, f: Option<&Slow>, detail: &str) -> io::Result<()> {
        let hex = |h: Option<[u8; 32]>| h.map(|h| h.iter().map(|b| format!("{b:02x}")).collect::<String>()).unwrap_or_default();
        let moved = if after.is_some() { size } else { 0 };
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let slow = after.is_some_and(|r| r.is_slow());
        let flag = |v: bool| u8::from(v).to_string();
        let extents = f.map_or(0, |f| f.extents).to_string();
        self.rows.row([
            path.to_string(),
            size.to_string(),
            status.to_string(),
            format!("{before:.1}"),
            format!("{:.1}", after.map_or(0.0, |r| r.mbps())),
            "1".into(),
            flag(slow),
            moved.to_string(),
            f.map_or(0, |f| f.chunks.len()).to_string(),
            "0".into(),
            extents.clone(),
            extents,
            "0".into(),
            flag(status == "CHANGED"),
            hex(f.and_then(|f| f.hash.flatten())),
            hex(after.and_then(|r| r.sha256)),
            detail.to_string(),
            at.to_string(),
            f.map(|f| f.meta.key()).unwrap_or_default(),
            "1".into(),
            flag(slow),
        ])?;
        // A run that is cut short goes on from here.
        self.file.sync_data()
    }
}

/// What reading a file after its move came to.
enum Check {
    Fine(ReadResult, bool),
    /// Not what it was, or not readable.
    Damaged(&'static str, String),
    Gone,
}

struct Reader {
    q: sys::IoQueue,
    ctl: Arc<Control>,
    options: ReadOptions,
    volume: Option<sys::ReadHandle>,
    block: u64,
}

impl Reader {
    /// Read `f`, and hash it when asked.
    fn read(&mut self, path: &Path, hash: bool) -> io::Result<(Meta, ReadResult)> {
        let file = sys::open_meta(path)?;
        let meta = sys::meta(&file)?;
        let layout = sys::layout(&file, &meta, self.block)?;
        let packed = self.volume.as_ref().filter(|_| layout.compressed);
        let read = match packed {
            Some(volume) => {
                let (places, size) = layout.of_volume();
                read_file(&mut self.q, volume, size, &places, true, false, &self.options, &self.ctl)?
            }
            None => {
                let data = sys::open_direct(path)?;
                read_file(&mut self.q, &data, meta.size, &layout, true, hash, &self.options, &self.ctl)?
            }
        };
        if packed.is_some() {
            // Its places were timed; its data comes through btrfs, which
            // compares the checksums.
            self.whole(&file)?;
        }
        Ok((meta, read))
    }

    fn whole(&self, mut file: &File) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: advice about an open file: from the disk, not from the cache.
        unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        let mut buf = vec![0u8; 1 << 20];
        while file.read(&mut buf)? > 0 {
            if self.ctl.stopped() {
                return Err(io::ErrorKind::Interrupted.into());
            }
        }
        Ok(())
    }

    fn check(&mut self, f: &Slow) -> io::Result<Check> {
        match self.read(&f.path, f.hash.is_some()) {
            Ok((now, read)) => {
                let changed = now.changed_since(&f.meta);
                let differs = f.hash.flatten().is_some() && read.sha256 != f.hash.flatten();
                Ok(match differs && !changed {
                    true => Check::Damaged("MISMATCH", "The SHA-256 after the move is another one.".into()),
                    false => Check::Fine(read, changed),
                })
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Err(e),
            Err(e) if e.raw_os_error() == Some(libc::EIO) => Ok(Check::Damaged("VERIFY_FAILED", e.to_string())),
            // Deleted, or put in the place of another meanwhile.
            Err(_) => Ok(Check::Gone),
        }
    }
}

/// As [`crate::refresh::run`], on the btrfs volume at `root`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run(
    root: &Path,
    report: &Path,
    log: &Path,
    resume: bool,
    force: bool,
    stop: &(dyn Fn() -> bool + Sync),
    map: Option<Arc<Mutex<DiskMap>>>,
    on_progress: Arc<dyn Fn(Progress) + Send + Sync>,
) -> io::Result<RefreshSummary> {
    if let Some(why) = btrfs::unsuitable(root) {
        return Err(io::Error::new(io::ErrorKind::Unsupported, why));
    }
    let volume = btrfs::open(root)?;
    let vol = sys::volume(root)?;
    btrfs::sync(&volume);
    let files = waiting(report, log, force)?;
    let earlier = if resume { began(log)? } else { None };
    let mut out = Log { rows: CsvWriter::create(log, &REFRESH_HEADER, resume)?, file: File::open(log)? };
    let before = match earlier {
        Some(b) => b,
        None => {
            let end = btrfs::chunks(&volume)?.last().map_or(0, |c| c.end());
            out.row(BEGAN, 0, "PARTIAL", 0.0, None, None, &end.to_string())?;
            end
        }
    };
    let (mut plan, _) = plan(&volume, files, before, Duration::MAX)?;
    let total_bytes: u64 = plan.chunks.values().map(|t| t.used).sum();
    tracing::info!(
        files = plan.files.len(), chunks = plan.chunks.len(), mib = total_bytes >> 20,
        "btrfs: the slow files are moved with their chunks"
    );
    let name = |p: &Path| String::from_utf8_lossy(p.as_os_str().as_bytes()).into_owned();
    let mut clock = Clock {
        start: Instant::now(),
        total: plan.chunks.values().map(Todo::secs).sum(),
        done: 0.0,
        now: 0.0,
        since: Instant::now(),
        shown: 0.0,
        p: Progress {
            stage: "refresh".into(),
            step: "move".into(),
            total_files: (plan.files.len() + plan.left.len()) as u64,
            total_bytes,
            ..Default::default()
        },
    };
    for (path, size, status, why) in std::mem::take(&mut plan.left) {
        out.row(&name(&path), size, status, 0.0, None, None, &why)?;
        clock.p.kept += 1;
        clock.p.files_done += 1;
    }
    let clock = Mutex::new(clock);
    let ctl = Control::new(None);
    let options = ReadOptions {
        sample: Some(Sample { enough: None, ..SAMPLE }),
        interrupt: true,
        ..ReadOptions::default()
    };
    let mut reader = Reader {
        q: sys::IoQueue::new(options.qd, options.chunk),
        ctl: ctl.clone(),
        options,
        volume: sys::open_volume_direct(&vol).ok(),
        block: vol.block,
    };
    let mut places = match &map {
        Some(_) => btrfs::used_places(&volume, &btrfs::chunks(&volume)?)?,
        None => Vec::new(),
    };
    // The chunk that moves now, for the one who stops it. Its address plus 1.
    let moving = AtomicU64::new(0);
    let over = AtomicBool::new(false);
    let status = std::thread::scope(|s| -> io::Result<RunStatus> {
        struct Over<'a>(&'a AtomicBool);
        impl Drop for Over<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _over = Over(&over);
        s.spawn(|| {
            let mut told = Instant::now() - Duration::from_secs(1);
            while !over.load(Ordering::SeqCst) {
                if stop() {
                    ctl.request_stop();
                    // Asked again until it ends: one that is just starting
                    // does not hear it.
                    if moving.load(Ordering::SeqCst) != 0 {
                        let _ = btrfs::stop_move(&volume);
                    }
                }
                if told.elapsed() > Duration::from_millis(250) {
                    told = Instant::now();
                    let p = clock.lock().unwrap().progress();
                    on_progress(p);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        // Those that lie in no old chunk any more were moved before a stop.
        let ready: Vec<usize> = (0..plan.files.len()).filter(|i| plan.files[*i].chunks.is_empty()).collect();
        let mut check = |plan: &Plan, files: &[usize], out: &mut Log| -> io::Result<Option<RunStatus>> {
            for &i in files {
                let f = &plan.files[i];
                clock.lock().unwrap().p.step = "check".into();
                let found = match reader.check(f) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(Some(RunStatus::Stopped)),
                    r => r?,
                };
                let path = name(&f.path);
                match &found {
                    Check::Fine(read, changed) => {
                        let status = if *changed { "CHANGED" } else { "OK" };
                        out.row(&path, f.size, status, f.mbps, Some(read), Some(f), "")?;
                        if read.is_slow() {
                            if let (Some(map), Some(l)) = (&map, read.source.as_ref().map(|s| &s.layout)) {
                                map.lock().unwrap().still_slow(l);
                            }
                        }
                    }
                    Check::Damaged(status, why) => out.row(&path, f.size, status, f.mbps, None, Some(f), why)?,
                    Check::Gone => out.row(&path, f.size, "SKIP_CHANGED", f.mbps, None, Some(f), "")?,
                }
                let mut c = clock.lock().unwrap();
                c.p.files_done += 1;
                match found {
                    Check::Fine(..) => c.p.moved += 1,
                    Check::Gone => c.p.kept += 1,
                    Check::Damaged(..) => {
                        c.p.failed += 1;
                        return Ok(Some(RunStatus::DataMismatch));
                    }
                }
            }
            clock.lock().unwrap().p.step = "move".into();
            Ok(None)
        };
        if let Some(end) = check(&plan, &ready, &mut out)? {
            return Ok(end);
        }
        // The most slow data for the time first: a stop then leaves the least.
        let mut order: Vec<u64> = plan.chunks.keys().copied().collect();
        order.sort_by(|a, b| {
            let worth = |at: &u64| plan.chunks[at].slow_secs / plan.chunks[at].secs().max(1e-9);
            worth(b).total_cmp(&worth(a)).then(a.cmp(b))
        });
        for at in order {
            if ctl.stopped() || stop() {
                return Ok(RunStatus::Stopped);
            }
            let todo = plan.chunks.remove(&at).unwrap_or_default();
            // Files whose chunk stayed where it was are out already.
            let mut files: Vec<usize> = todo.files.iter().copied().filter(|i| plan.files[*i].chunks.contains(&at)).collect();
            if files.is_empty() && !todo.files.is_empty() {
                // They stay where they are because of another chunk of theirs.
                let mut c = clock.lock().unwrap();
                c.total -= todo.secs();
                c.p.total_bytes -= todo.used;
                continue;
            }
            {
                let mut c = clock.lock().unwrap();
                (c.now, c.since) = (todo.secs(), Instant::now());
            }
            for &i in &files {
                if plan.files[i].hash == Some(None) {
                    let path = plan.files[i].path.clone();
                    match reader_hash(&vol, &ctl, &path) {
                        Ok(h) => plan.files[i].hash = Some(h),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(RunStatus::Stopped),
                        // Read again after the move, which tells the same.
                        Err(e) => tracing::warn!(file = %path.display(), error = %e, "not hashed before the move"),
                    }
                }
            }
            let chunks = btrfs::chunks(&volume)?;
            if let (Some(map), Some(c)) = (&map, chunks.iter().find(|c| c.at == at)) {
                map.lock().unwrap().working_on(Some(btrfs::place_of(c)));
            }
            moving.store(at + 1, Ordering::SeqCst);
            let started = Instant::now();
            let moved = btrfs::move_chunk(&volume, at);
            moving.store(0, Ordering::SeqCst);
            tracing::info!(chunk = at, used = todo.used, slow = todo.slow, secs = started.elapsed().as_secs_f64(), result = ?moved, "btrfs: a chunk");
            if let Some(map) = &map {
                let now = btrfs::used_places(&volume, &btrfs::chunks(&volume)?)?;
                let mut map = map.lock().unwrap();
                map.working_on(None);
                map.places_changed(&places, &now);
                places = now;
            }
            let left = match moved {
                Ok(Moved::Yes | Moved::Gone) => None,
                Ok(Moved::Stopped) => return Ok(RunStatus::Stopped),
                Ok(Moved::Busy) => Some(("SKIP_BUSY", "A swap file in use lies in the same chunk.".to_string())),
                Err(e) if e.kind() == io::ErrorKind::ResourceBusy => return Err(e),
                Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => Some(("SKIP_SPACE", e.to_string())),
                Err(e) => Some(("MOVE_FAILED", e.to_string())),
            };
            {
                let mut c = clock.lock().unwrap();
                c.done += c.now;
                (c.now, c.since) = (0.0, Instant::now());
                c.p.bytes_done += todo.used;
                c.p.mbps = todo.used as f64 / 1e6 / started.elapsed().as_secs_f64().max(0.001);
            }
            if let Some((status, why)) = left {
                for i in files {
                    let f = &mut plan.files[i];
                    f.chunks.clear();
                    out.row(&name(&f.path), f.size, status, f.mbps, None, Some(f), &why)?;
                    let mut c = clock.lock().unwrap();
                    c.p.files_done += 1;
                    if status == "MOVE_FAILED" { c.p.failed += 1 } else { c.p.kept += 1 }
                }
                continue;
            }
            files.retain(|i| {
                let waits = &mut plan.files[*i].chunks;
                waits.remove(&at);
                waits.is_empty()
            });
            if let Some(end) = check(&plan, &files, &mut out)? {
                return Ok(end);
            }
        }
        Ok(RunStatus::Completed)
    })?;
    drop(out);
    if let Some(map) = &map {
        map.lock().unwrap().finish();
    }
    let last = clock.into_inner().unwrap().progress();
    on_progress(last);
    summary(report, log, status)
}

/// The SHA-256 of a file's data.
fn reader_hash(vol: &ssd_refresh::VolumeInfo, ctl: &Arc<Control>, path: &Path) -> io::Result<Option<[u8; 32]>> {
    let options = ReadOptions { interrupt: true, ..ReadOptions::default() };
    let file = sys::open_direct(path)?;
    let meta = sys::meta(&file)?;
    let layout = sys::layout(&file, &meta, vol.block)?;
    let mut q = sys::IoQueue::new(options.qd, options.chunk);
    Ok(read_file(&mut q, &file, meta.size, &layout, false, true, &options, ctl)?.sha256)
}

/// The places of a list as those of one file.
pub(crate) fn as_layout(places: &[(u64, u64)]) -> Layout {
    let extents = places.iter().map(|&(p, len)| Extent { logical: 0, len, physical: Some(p) }).collect();
    Layout { extents, known: true, ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refresh::{kept_files, recall, run};
    use crate::scan::{self, Settings};
    use std::io::{Seek, SeekFrom, Write};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn tool(args: &[&str]) -> String {
        let out = std::process::Command::new(args[0]).args(&args[1..]).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Each file under the folders: its bytes from the disk (as a sum) and its
    /// times.
    type Seen = BTreeMap<PathBuf, (u64, (i64, i64, i64, i64))>;
    fn look(folders: &[&Path]) -> Seen {
        use std::hash::Hasher;
        tool(&["sync"]);
        std::fs::write("/proc/sys/vm/drop_caches", "3").unwrap();
        let mut dirs: Vec<PathBuf> = folders.iter().map(|p| p.to_path_buf()).collect();
        let mut all = Seen::new();
        while let Some(d) = dirs.pop() {
            for path in std::fs::read_dir(d).unwrap().map(|e| e.unwrap().path()) {
                let m = std::fs::symlink_metadata(&path).unwrap();
                if m.is_dir() {
                    dirs.push(path);
                } else if m.is_file() {
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    h.write(&std::fs::read(&path).unwrap());
                    let times = (m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
                    all.insert(path, (h.finish(), times));
                }
            }
        }
        all
    }

    /// Real moves on the btrfs mounted at `OB_SSD_BTRFS`, as root: an empty
    /// volume of at least 3 GiB, whose subvolume `home` is mounted at
    /// `$OB_SSD_BTRFS/home`. Plain, small, packed and sparse files, one
    /// without checksums, a shared one, a program that runs, a protected file,
    /// a nested subvolume, a snapshot; a swap file in use. All is what it was,
    /// at another place, and takes no more room; stopped in the middle, it
    /// goes on.
    #[test]
    #[ignore = "native: moves files, needs root and an empty btrfs"]
    fn chunks_are_moved_and_everything_keeps_its_data() {
        let Ok(root) = std::env::var("OB_SSD_BTRFS") else { return };
        let root = PathBuf::from(root);
        let data = root.join("data");
        std::fs::create_dir(&data).unwrap();
        let mut random = File::open("/dev/urandom").unwrap();
        let mut noise = |n: usize| {
            let mut b = vec![0u8; n];
            random.read_exact(&mut b).unwrap();
            b
        };
        let put = |path: PathBuf, bytes: &[u8]| {
            let mut f = File::create(path).unwrap();
            f.write_all(bytes).unwrap();
            f.sync_all().unwrap();
        };
        let of = |name: &str| data.join(name).to_string_lossy().into_owned();
        (0..5).for_each(|i| put(data.join(format!("large{i}.bin")), &noise(150 << 20)));
        (0..200).for_each(|i| put(data.join(format!("small{i}.bin")), &noise(3000 + i * 700)));
        std::fs::create_dir(data.join("packed")).unwrap();
        tool(&["btrfs", "property", "set", &of("packed"), "compression", "zstd"]);
        let half: Vec<u8> = noise(30 << 20).iter().enumerate().map(|(i, b)| if i % 65536 < 20000 { *b } else { 0 }).collect();
        put(data.join("packed/half.bin"), &half);
        File::create(data.join("nocow.bin")).unwrap();
        tool(&["chattr", "+C", &of("nocow.bin")]);
        File::options().write(true).open(data.join("nocow.bin")).unwrap().write_all(&noise(20 << 20)).unwrap();
        {
            let mut f = File::create(data.join("sparse.bin")).unwrap();
            f.write_all(&noise(3 << 20)).unwrap();
            f.seek(SeekFrom::Start(50 << 20)).unwrap();
            f.write_all(&noise(3 << 20)).unwrap();
        }
        tool(&["cp", "--reflink=always", &of("large0.bin"), &of("shared.bin")]);
        put(data.join("immutable.bin"), &noise(2 << 20));
        tool(&["chattr", "+i", &of("immutable.bin")]);
        std::fs::copy(std::fs::canonicalize("/usr/bin/sleep").unwrap(), data.join("sleep")).unwrap();
        std::fs::set_permissions(data.join("sleep"), PermissionsExt::from_mode(0o755)).unwrap();
        let nested = root.join("nested");
        tool(&["btrfs", "subvolume", "create", nested.to_str().unwrap()]);
        put(nested.join("inside.bin"), &noise(5 << 20));
        put(root.join("home/person.bin"), &noise(5 << 20));
        let snap = root.join("snap");
        tool(&["btrfs", "subvolume", "snapshot", "-r", root.to_str().unwrap(), snap.to_str().unwrap()]);
        // Only the snapshot has the old one now.
        put(data.join("large4.bin"), &noise(10 << 20));
        let mut running = std::process::Command::new(data.join("sleep")).arg("600").spawn().unwrap();
        let before = look(&[&root]);
        assert!(before.contains_key(&snap.join("data/large4.bin")));

        let report = std::env::temp_dir().join(format!("ob-btrfs-{}.csv", std::process::id()));
        let log = report.with_extension("log.csv");
        let found = scan::run(&root, &report, &Settings::default(), &|| false, None, Arc::new(|_| {})).unwrap();
        println!("SCAN {found:?}");
        let rows = read_scan(&report).unwrap();
        let row = |p: &Path| rows.iter().find(|r| Path::new(&r.path) == p);
        assert_eq!((found.error_files, found.compressed_files), (0, 0));
        assert_eq!(row(&data.join("packed/half.bin")).unwrap().status, "OK", "a packed file is measured");
        assert!(row(&nested.join("inside.bin")).is_some() && row(&root.join("home/person.bin")).is_some());
        assert!(!rows.iter().any(|r| Path::new(&r.path).starts_with(&snap)), "a snapshot is not read again");

        let volume = btrfs::open(&root).unwrap();
        let place = |p: &Path| {
            let f = sys::open_meta(p).unwrap();
            let l = sys::layout(&f, &sys::meta(&f).unwrap(), 4096).unwrap();
            l.on_disk().filter_map(|e| e.physical).collect::<Vec<_>>()
        };
        let in_use = || -> u64 {
            btrfs::sync(&volume);
            btrfs::chunks(&volume).unwrap().iter().filter(|c| c.data()).map(|c| btrfs::used_of(&volume, c.at).unwrap()).sum()
        };
        // What the map shows is what the system counts.
        let places = btrfs::used_places(&volume, &btrfs::chunks(&volume).unwrap()).unwrap();
        println!("IN USE {} MiB of data, {} MiB of the drive", in_use() >> 20, places.iter().map(|p| p.1).sum::<u64>() >> 20);
        let waits = waiting(&report, Path::new(""), true).unwrap();
        let (p, _) = plan(&volume, waits, u64::MAX, Duration::MAX).unwrap();
        println!("PLAN {} files in {} chunks, {} MiB", p.files.len(), p.chunks.len(), p.chunks.values().map(|t| t.used).sum::<u64>() >> 20);
        let old: BTreeMap<PathBuf, Vec<u64>> = rows
            .iter()
            .filter(|r| r.status == "OK")
            .map(|r| (r.path.clone().into(), place(Path::new(&r.path))))
            .collect();
        let used = in_use();

        let map = Arc::new(Mutex::new(scan::volume_map(&root).unwrap()));
        let shown = map.lock().unwrap().snapshot().totals.used;
        // Stopped when a chunk is done.
        let done = Arc::new(AtomicU64::new(0));
        let seen = done.clone();
        let stop = move || done.load(Ordering::Relaxed) > 0;
        let on_progress = Arc::new(move |p: Progress| seen.store(p.bytes_done, Ordering::Relaxed));
        let first = run(&root, &report, &log, false, true, &stop, Some(map.clone()), on_progress).unwrap();
        println!("STOPPED {first:?}");
        assert_eq!(first.status, "stopped");
        assert_eq!(look(&[&root]), before, "after the stop");
        let start = Instant::now();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let told = lines.clone();
        let on_progress = Arc::new(move |p: Progress| told.lock().unwrap().push((p.step, p.percent.unwrap_or(0.0), p.bytes_done, p.total_bytes)));
        let s = run(&root, &report, &log, true, true, &|| false, Some(map.clone()), on_progress).unwrap();
        println!("DONE in {:.1} s {s:?}", start.elapsed().as_secs_f64());
        let kept: Vec<_> = kept_files(&log).unwrap().into_iter().map(|k| (k.path, k.reason, k.detail)).collect();
        println!("KEPT {kept:?}");
        let _ = (running.kill(), running.wait());
        assert_eq!(look(&[&root]), before, "after the refresh");
        let lines = lines.lock().unwrap();
        assert!(lines.windows(2).all(|w| w[0].1 <= w[1].1), "the bar goes forward: {lines:?}");
        assert_eq!(lines.last().map(|l| l.2 == l.3 && l.1 > 99.9), Some(true), "{:?}", lines.last());
        assert!(s.damaged.is_empty() && kept.is_empty(), "{kept:?}");
        assert_eq!(s.done_files, old.len());
        let stayed: Vec<_> = old.iter().filter(|(p, places)| place(p).iter().any(|x| places.contains(x))).map(|x| x.0).collect();
        println!("STAYED {stayed:?}");
        assert!(stayed.is_empty(), "{stayed:?}");
        assert_eq!(place(&data.join("large0.bin")), place(&data.join("shared.bin")), "still one place for both");
        assert_eq!(place(&data.join("large1.bin")), place(&snap.join("data/large1.bin")), "and for the snapshot");
        let now = in_use();
        println!("IN USE {} MiB, was {}", now >> 20, used >> 20);
        assert!(now <= used + (1 << 20), "no more room is taken");
        let t = map.lock().unwrap().snapshot().totals;
        println!("MAP used {shown} -> {t:?}");
        assert!(t.moved + t.still_slow > used * 8 / 10);
        assert!((t.used + t.moved + t.still_slow).abs_diff(shown) < 16 << 20, "nothing is lost or counted twice");
        println!("RECALLED {:?}", recall(&root, &report, Some(&log), Duration::from_secs(60)).unwrap().snapshot().totals);

        // A swap file in use: its chunk stays, and the files in it are told.
        tool(&["btrfs", "filesystem", "mkswapfile", "-s", "64m", &of("swap")]);
        tool(&["swapon", &of("swap")]);
        std::fs::remove_file(&report).unwrap();
        std::fs::remove_file(&log).unwrap();
        scan::run(&root, &report, &Settings::default(), &|| false, None, Arc::new(|_| {})).unwrap();
        let s = run(&root, &report, &log, false, true, &|| false, None, Arc::new(|_| {})).unwrap();
        println!("WITH SWAP {s:?}");
        tool(&["swapoff", &of("swap")]);
        assert!(s.kept.get("busy").is_some_and(|n| *n > 0) && s.kept.len() == 1 && s.damaged.is_empty());
        std::fs::remove_file(data.join("swap")).unwrap();
        assert_eq!(look(&[&root]), before, "after the refresh beside a swap file");
        std::fs::remove_file(&report).unwrap();
        std::fs::remove_file(&log).unwrap();
        println!("BTRFS-OK");
    }

    /// The btrfs at `OB_SSD_BTRFS_FULL`, empty, is filled to the last byte:
    /// what cannot be moved is told as such, and nothing is lost.
    #[test]
    #[ignore = "native: fills a btrfs, needs root"]
    fn a_full_volume_says_that_there_is_no_room() {
        let Ok(root) = std::env::var("OB_SSD_BTRFS_FULL") else { return };
        let root = PathBuf::from(root);
        let mut random = File::open("/dev/urandom").unwrap();
        let mut b = vec![0u8; 1 << 20];
        'fill: for i in 0.. {
            let mut f = File::create(root.join(format!("f{i}.bin"))).unwrap();
            for _ in 0..32 {
                random.read_exact(&mut b).unwrap();
                if f.write_all(&b).and_then(|_| f.sync_data()).is_err() {
                    break 'fill;
                }
            }
        }
        let before = look(&[&root]);
        let report = std::env::temp_dir().join(format!("ob-full-{}.csv", std::process::id()));
        let log = report.with_extension("log.csv");
        scan::run(&root, &report, &Settings::default(), &|| false, None, Arc::new(|_| {})).unwrap();
        let s = run(&root, &report, &log, false, true, &|| false, None, Arc::new(|_| {})).unwrap();
        println!("FULL {s:?} {:?}", kept_files(&log).unwrap().first());
        assert_eq!(look(&[&root]), before);
        assert!(s.kept.get("space").is_some_and(|n| *n > 0) && s.damaged.is_empty() && !s.kept.contains_key("failed"));
        std::fs::remove_file(&report).unwrap();
        std::fs::remove_file(&log).unwrap();
        println!("FULL-OK");
    }
}
