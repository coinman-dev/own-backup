//! How long a speed check still takes, and how fast the disk is read.
//!
//! The library's own estimate is one average over the bytes it has gone
//! through, and it was wrong both ways on the owner's disks (2026-12-25).
//! On C: most files are NTFS-compressed; the library cannot measure those and
//! passes them in no time, yet counted their size as read: «7–10 seconds» for
//! three minutes. On E: thousands of small files came first, at a tenth of
//! the speed of the large ones behind them: «17 minutes» with four to go.
//!
//! So the kinds of work are timed apart, each by what it really costs:
//! files only opened (not measured), small files (a price per file and one per
//! byte), large files (per byte, and separately while nothing else is read —
//! the pace they go at once the small ones are done). What is left of each is
//! multiplied by its price, with the lanes working side by side as in the
//! library. A price holds for the files ahead only because the library reads
//! them in a mixed order: folder after folder, files that took 60 ms each to
//! open came in one row, and foretold ten minutes for the one that was left.
//!
//! Most of that unevenness was our own doing: the reads had the lowest
//! priority, and Windows makes such reads wait whenever anything else uses
//! the disk. At normal priority (`scan::options`) the same C: took 29 seconds
//! instead of three minutes. The estimate still has to stand it: any busy
//! disk looks the same.
//!
//! Step 3 is counted in before it starts, from the files already on
//! its list. The number shown then follows the estimate smoothly.

use std::collections::HashMap;
use std::hash::Hash;
use std::time::Duration;

use ssd_refresh::control::{DiskEvent, ProgressUpdate, ReadPlan, Stage};

/// How far back measured prices reach, in seconds; in a long check, half of
/// it. On a disk that others use the pace comes in waves (on C: 1500 files a
/// second for ten seconds, then 400 for thirty, whatever the files), and a
/// short memory took each wave for the rest of the check.
const MEMORY: f64 = 120.0;
/// Until step 2 has run this long, nothing is said. Short: at normal priority
/// a whole check of a fast disk takes half a minute.
const WARM_UP: f64 = 4.0;
/// Step 3 reads its list one file at a time: a millisecond a file and 1 GB/s
/// (measured: 0.45 ms a file on E:, 0.7 to 2.6 ms on C:, all included).
const RECHECK_FILE: f64 = 0.001;
const RECHECK_BYTE: f64 = 1e-9;
/// After this many seconds of a round its own pace counts as much as that.
const RECHECK_TRUST: f64 = 10.0;
/// The library starts round 2 this long after round 1 at the earliest.
const RECHECK_GAP: f64 = 30.0;
/// Pieces of large files are this long or longer (`scan::SAMPLE`).
const LARGE_PIECE: u64 = 4 << 20;
/// The shown number closes most of a difference in this many seconds; sooner
/// at the start, where the estimate itself is still finding its place.
const SMOOTH: f64 = 10.0;

/// How fast data comes: the average of about the last second, which is how
/// often the window is told (owner, 27.12). Data is counted when a whole piece
/// is there — a move of 16 MiB on an old disk takes a second — so the average
/// goes from piece to piece, not from tick to tick.
#[derive(Clone, Copy, Debug, Default)]
struct Pace {
    bytes: f64,
    /// When the last piece came.
    last: f64,
    /// Time and bytes the next average starts from.
    from: (f64, f64),
    told: f64,
    mbps: f64,
}

impl Pace {
    /// A little less than a second: the library reports each quarter of one.
    const EVERY: f64 = 0.9;
    /// Nothing came for so long: it stands still.
    const QUIET: f64 = 5.0;

    fn add(&mut self, now: f64, bytes: f64) {
        self.bytes += bytes;
        self.last = now;
    }

    fn mbps(&mut self, now: f64) -> f64 {
        if now - self.told < Self::EVERY {
            return self.mbps;
        }
        self.told = now;
        if self.bytes > self.from.1 {
            // A single piece right after the last average is not a speed.
            let to = if self.last - self.from.0 < Self::EVERY / 2.0 { now } else { self.last };
            self.mbps = (self.bytes - self.from.1) / 1e6 / (to - self.from.0).max(0.001);
            self.from = (to, self.bytes);
        } else if now - self.from.0 > Self::QUIET {
            self.mbps = 0.0;
        }
        self.mbps
    }
}

/// The files being read or moved now, by the thread that does it. The window
/// names the one that takes longest: small ones are gone before they are read.
#[derive(Default)]
pub(crate) struct Current(HashMap<std::thread::ThreadId, (f64, String, u64)>);

impl Current {
    pub(crate) fn event(&mut self, now: f64, event: &DiskEvent<'_>) {
        let thread = std::thread::current().id();
        match event {
            DiskEvent::File { path, bytes } => {
                self.0.insert(thread, (now, path.to_string_lossy().into_owned(), *bytes));
            }
            DiskEvent::FileDone { .. } => {
                self.0.remove(&thread);
            }
            _ => {}
        }
    }

    /// Its path and size; an empty path: none.
    pub(crate) fn file(&self) -> (String, u64) {
        let longest = self.0.values().min_by(|a, b| a.0.total_cmp(&b.0));
        longest.map(|(_, path, bytes)| (path.clone(), *bytes)).unwrap_or_default()
    }
}

/// Price per unit from recent samples.
#[derive(Clone, Copy, Debug, Default)]
struct Rate {
    secs: f64,
    units: f64,
    at: f64,
}

impl Rate {
    fn add(&mut self, now: f64, memory: f64, secs: f64, units: f64) {
        let keep = (-(now - self.at).max(0.0) / memory).exp();
        self.secs = self.secs * keep + secs;
        self.units = self.units * keep + units;
        self.at = now;
    }

    fn price(&self) -> Option<f64> {
        (self.units > 0.0).then(|| self.secs / self.units)
    }
}

/// Price per file and per byte from recent files: a least-squares line.
#[derive(Clone, Copy, Debug, Default)]
struct Line {
    n: f64,
    x: f64,
    y: f64,
    xx: f64,
    xy: f64,
    at: f64,
}

impl Line {
    fn add(&mut self, now: f64, memory: f64, bytes: f64, secs: f64) {
        let keep = (-(now - self.at).max(0.0) / memory).exp();
        for v in [&mut self.n, &mut self.x, &mut self.y, &mut self.xx, &mut self.xy] {
            *v *= keep;
        }
        // Megabytes: squares of byte counts lose the small terms.
        let x = bytes / 1e6;
        self.n += 1.0;
        self.x += x;
        self.y += secs;
        self.xx += x * x;
        self.xy += x * secs;
        self.at = now;
    }

    /// Seconds for `files` more files of `bytes` in all.
    fn cost(&self, files: f64, bytes: f64) -> Option<f64> {
        if self.n <= 0.0 {
            return None;
        }
        let spread = self.xx - self.x * self.x / self.n;
        let mut per_mb = if spread > 1e-9 {
            ((self.xy - self.x * self.y / self.n) / spread).max(0.0)
        } else {
            0.0
        };
        let mut per_file = (self.y - per_mb * self.x) / self.n;
        if per_file < 0.0 {
            per_file = 0.0;
            per_mb = self.y / self.x;
        }
        Some(files * per_file + bytes / 1e6 * per_mb)
    }
}

/// A file a thread is busy with.
#[derive(Clone, Copy, Debug)]
struct Busy {
    bytes: Option<u64>,
    large: bool,
    arrived: u64,
    since: f64,
    /// Large files: when their last piece arrived.
    mark: f64,
}

/// What the window shows, beside the library's counts of files.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Shown {
    /// Of the files that are read: bytes behind and in all, in this stage.
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub mbps: f64,
    /// To the end of the whole check, all steps.
    pub eta_secs: Option<u64>,
    /// Of the whole check; never goes back.
    pub percent: Option<f64>,
    /// Files NTFS compresses, when they are not measured, and their size: the
    /// volume could not be read (`ScanOptions::compressed`).
    pub compressed_files: u64,
    pub compressed_bytes: u64,
}

/// Fed with the library's events (`now` is seconds on any steady clock; `T`
/// tells its threads apart).
pub struct Estimator<T> {
    after_wait: f64,
    stage: Stage,
    plan: ReadPlan,
    /// Files and bytes of `plan` not done yet.
    left: ReadPlan,
    busy: HashMap<T, Busy>,
    /// Files only opened: compressed ones, and small ones that turned out to
    /// need no read (another name of a file read already, a file in use).
    opened: Rate,
    small: Line,
    /// Large files, per byte: beside other reads, and alone on the disk.
    shared: Rate,
    alone: Rate,
    /// Small files of this stage read so far, and passed without a read.
    read_files: u64,
    unread_files: u64,
    /// Of the unread, other names of files read already (hard links).
    other_names: u64,
    /// Small and large files of this stage that are done: what the plan
    /// counted for them, and what came of it from the disk. The plan knows
    /// neither how much NTFS packed a compressed file, nor which files are
    /// other names of one, nor how many parts a large file is read in.
    planned: [u64; 2],
    came: [u64; 2],
    /// What came from the disk in step 2, for the result.
    arrived_step2: u64,
    /// The files packed by NTFS that step 2 leaves out: their number and bytes.
    compressed: (u64, u64),
    check_started: Option<f64>,
    stage_started: f64,
    /// The large doubtful pieces of step 2: their bytes, and the seconds they
    /// took. Step 3 reads them again, and on a slow disk just as slowly: on H:
    /// two and a half minutes of sixteen.
    doubtful: (f64, f64),
    /// What reading the slow files of this round of step 3 once more takes.
    again: f64,
    pace: Pace,
    shown: Option<(f64, f64)>,
    percent: f64,
}

impl<T: Eq + Hash> Estimator<T> {
    pub fn new(after_wait: Duration) -> Self {
        Estimator {
            after_wait: after_wait.as_secs_f64(),
            stage: Stage::Find,
            plan: ReadPlan::default(),
            left: ReadPlan::default(),
            busy: HashMap::new(),
            opened: Rate::default(),
            small: Line::default(),
            shared: Rate::default(),
            alone: Rate::default(),
            read_files: 0,
            unread_files: 0,
            other_names: 0,
            planned: [0; 2],
            came: [0; 2],
            arrived_step2: 0,
            compressed: (0, 0),
            check_started: None,
            stage_started: 0.0,
            doubtful: (0.0, 0.0),
            again: 0.0,
            pace: Pace::default(),
            shown: None,
            percent: 0.0,
        }
    }

    /// Bytes read from the disk in step 2: every measured file once.
    pub fn read_bytes(&self) -> u64 {
        self.arrived_step2
    }

    /// Files that are not measured because NTFS compresses them, their size.
    pub fn compressed(&self) -> (u64, u64) {
        self.compressed
    }

    pub fn event(&mut self, thread: T, now: f64, event: &DiskEvent<'_>) {
        let memory = ((now - self.stage_started) / 2.0).max(MEMORY);
        match *event {
            DiskEvent::Planned { stage, plan } => {
                self.stage = stage;
                self.plan = plan;
                self.left = plan;
                if stage == Stage::Read {
                    self.compressed = (plan.compressed_files, plan.compressed_bytes);
                }
                self.busy.clear();
                // Another way of reading: one at a time, a higher priority.
                self.opened = Rate::default();
                self.small = Line::default();
                self.shared = Rate::default();
                self.alone = Rate::default();
                self.read_files = 0;
                self.unread_files = 0;
                self.other_names = 0;
                self.planned = [0; 2];
                self.came = [0; 2];
                self.stage_started = now;
                self.check_started.get_or_insert(now);
            }
            DiskEvent::FileStarted { bytes, large } => {
                self.busy.insert(
                    thread,
                    Busy {
                        bytes,
                        large,
                        arrived: 0,
                        since: now,
                        mark: now,
                    },
                );
            }
            DiskEvent::Arrived { bytes } => {
                self.pace.add(now, bytes as f64);
                if self.stage == Stage::Read {
                    self.arrived_step2 += bytes;
                }
                let alone = self.busy.len() == 1;
                let Some(b) = self.busy.get_mut(&thread) else { return };
                b.arrived += bytes;
                if b.large {
                    let secs = now - b.mark;
                    b.mark = now;
                    let rate = if alone { &mut self.alone } else { &mut self.shared };
                    rate.add(now, memory, secs, bytes as f64);
                }
            }
            DiskEvent::Read { stage: Stage::Read, extents, cut: false, .. } => {
                for e in extents.iter().filter(|e| e.slow && e.bytes >= LARGE_PIECE) {
                    self.doubtful.0 += e.bytes as f64;
                    self.doubtful.1 += e.secs;
                }
            }
            DiskEvent::FileDone { again } => {
                let Some(b) = self.busy.remove(&thread) else { return };
                let secs = now - b.since;
                let Some(bytes) = b.bytes else {
                    self.left.unmeasured_files = self.left.unmeasured_files.saturating_sub(1);
                    self.opened.add(now, memory, secs, 1.0);
                    return;
                };
                self.planned[usize::from(b.large)] += bytes;
                self.came[usize::from(b.large)] += b.arrived;
                if b.large {
                    self.left.large_files = self.left.large_files.saturating_sub(1);
                    self.left.large_bytes = self.left.large_bytes.saturating_sub(bytes);
                } else {
                    self.left.small_files = self.left.small_files.saturating_sub(1);
                    self.left.small_bytes = self.left.small_bytes.saturating_sub(bytes);
                    if b.arrived > 0 {
                        self.read_files += 1;
                        self.small.add(now, memory, bytes as f64, secs);
                    } else {
                        self.unread_files += 1;
                        self.other_names += u64::from(again);
                        self.opened.add(now, memory, secs, 1.0);
                    }
                }
            }
            _ => {}
        }
    }

    /// Bytes of the files being read now that are behind.
    fn in_flight(&self) -> u64 {
        self.busy
            .values()
            .map(|b| b.arrived)
            .sum()
    }

    /// Bytes of the large (or small) files of this stage still to come from
    /// the disk, by what came of the plan so far.
    fn bytes_left(&self, large: bool) -> f64 {
        let planned = if large { self.left.large_bytes } else { self.left.small_bytes } as f64;
        let (of, came) = (self.planned[usize::from(large)], self.came[usize::from(large)]);
        let share = if of > 0 { came as f64 / of as f64 } else { 1.0 };
        let behind: u64 = self.busy.values().filter(|b| b.large == large).map(|b| b.arrived).sum();
        (planned * share - behind as f64).max(0.0)
    }

    /// Seconds one lane needs for the small files left.
    fn small_left(&self) -> Option<f64> {
        let files = self.left.small_files as f64;
        let bytes = self.left.small_bytes as f64;
        if files == 0.0 {
            return Some(0.0);
        }
        // Which of them need no read is not known ahead, only their share so
        // far. A second name counts as one once the first was read: in a
        // mixed order that is rare at the start and usual at the end, so
        // their number grows as the square of the way.
        let seen = (self.read_files + self.unread_files) as f64;
        let way = seen / (seen + files);
        let share = if seen > 0.0 {
            let names = self.other_names as f64;
            let unread = (self.unread_files as f64 - names) / way + names / (way * way);
            (1.0 - (unread - self.unread_files as f64) / files).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let opening = self.opened.price().unwrap_or(0.0) * files;
        let reading = self.small.cost(files, bytes);
        match reading {
            Some(reading) => Some(reading * share + opening * (1.0 - share)),
            None => (opening > 0.0).then_some(opening),
        }
    }

    /// Seconds left of a round of step 3 that runs `running` seconds. The
    /// pace comes in waves and a round is short, so what is usual counts
    /// first; a disk that is slow indeed shows it soon enough.
    fn round_left(&self, running: f64) -> f64 {
        let byte = match self.doubtful {
            (bytes, secs) if bytes > 0.0 => (secs / bytes).max(RECHECK_BYTE),
            _ => RECHECK_BYTE,
        };
        let usual = |p: &ReadPlan| {
            let files = (p.small_files + p.large_files) as f64 * RECHECK_FILE;
            files + p.small_bytes as f64 * RECHECK_BYTE + p.large_bytes as f64 * byte
        };
        let behind: f64 = self
            .busy
            .values()
            .map(|b| b.arrived as f64 * if b.large { byte } else { RECHECK_BYTE })
            .sum();
        let left = (usual(&self.left) - behind).max(0.0);
        let done = usual(&self.plan) - left;
        if running <= 0.0 || done <= 0.0 {
            return left;
        }
        left * (running / done).powf(running / (running + RECHECK_TRUST))
    }

    /// Seconds left of step 2, from its measured prices.
    fn stage_left(&self) -> Option<f64> {
        let large_bytes = self.bytes_left(true);
        let mut small = self.small_left()?;
        if self.left.unmeasured_files > 0 {
            let price = self.opened.price().or_else(|| self.small.cost(1.0, 0.0))?;
            small += self.left.unmeasured_files as f64 * price;
        }
        if large_bytes == 0.0 {
            return Some(small / self.plan.lanes.max(1) as f64);
        }
        let alone = self
            .alone
            .price()
            .or(self.shared.price())
            .or_else(|| self.small.cost(0.0, 1.0))?;
        if self.plan.lanes <= 1 {
            return Some(small + large_bytes * alone);
        }
        // One lane reads the large files, the rest the small ones. Whichever
        // ends first, what remains goes on at its own pace.
        let shared = self.shared.price().unwrap_or(alone).max(alone);
        let small_lanes = (self.plan.lanes - 1) as f64;
        let small_ends = small / small_lanes;
        let large_ends = large_bytes * shared;
        Some(if large_ends <= small_ends {
            large_ends + (small - large_ends * small_lanes) / self.plan.lanes as f64
        } else {
            small_ends + (large_bytes - small_ends / shared) * alone
        })
    }

    /// Step 3 seen from step 2: the files on its list so far, as many again
    /// for each part of the files still to be read.
    fn recheck_ahead(&self, listed: u64) -> f64 {
        let planned = (self.plan.small_files + self.plan.large_files) as f64;
        let left = (self.left.small_files + self.left.large_files) as f64;
        let done = planned - left;
        if listed == 0 || done <= 0.0 {
            return 0.0;
        }
        let files = listed as f64 * planned / done;
        let size = self.plan.small_bytes as f64 / self.plan.small_files.max(1) as f64;
        files * (RECHECK_FILE + size * RECHECK_BYTE) + self.doubtful.1 * planned / done
    }

    /// The numbers for one of the library's reports.
    pub fn shown(&mut self, now: f64, u: &ProgressUpdate) -> Shown {
        let speed = self.pace.mbps(now);
        let running = now - self.stage_started;
        let raw = match u.stage {
            Stage::Read if self.stage == Stage::Read && running >= WARM_UP => {
                let ahead = self.recheck_ahead(u.check);
                self.stage_left().map(|s| s + ahead)
            }
            Stage::Recheck if self.stage == Stage::Recheck => {
                let s = self.round_left(running);
                // Files still slow are read in one more round, after a wait.
                let planned = self.plan.small_files + self.plan.large_files;
                self.again = u.slow as f64 / u.files_done.max(1) as f64 * planned as f64 * RECHECK_FILE;
                let wait = match (u.round, u.slow) {
                    (1, 1..) if self.after_wait > 0.0 => (RECHECK_GAP - running - s).max(0.0),
                    (2, 1..) => self.after_wait,
                    _ => 0.0,
                };
                // Round 3 is the last; without a wait there is but one
                // (`ScanOptions::once`).
                if u.slow == 0 || u.round >= 3 || self.after_wait == 0.0 {
                    self.again = 0.0;
                }
                Some(s + wait + self.again)
            }
            Stage::Settle => Some(u.eta_secs.unwrap_or(0) as f64 + self.again),
            _ => None,
        };
        let shown = raw.map(|raw| {
            let value = match self.shown {
                Some((value, at)) => {
                    let dt = (now - at).max(0.0);
                    let expected = (value - dt).max(0.0);
                    expected + (raw - expected) * (1.0 - (-dt / SMOOTH.min(running / 4.0).max(0.5)).exp())
                }
                None => raw,
            };
            self.shown = Some((value, now));
            value
        });
        if let (Some(value), Some(start)) = (shown, self.check_started) {
            let spent = now - start;
            self.percent = self.percent.max(100.0 * spent / (spent + value).max(0.001)).min(99.9);
        }
        let done = self.came[0] + self.came[1] + self.in_flight();
        let reading = self.check_started.is_some() && matches!(u.stage, Stage::Read | Stage::Recheck);
        let left = (self.bytes_left(false) + self.bytes_left(true)) as u64;
        Shown {
            bytes_done: if reading { done } else { 0 },
            total_bytes: if reading { done + left } else { 0 },
            mbps: if reading { speed } else { 0.0 },
            eta_secs: shown.map(|s| s.round().max(1.0) as u64),
            percent: shown.map(|_| self.percent),
            compressed_files: self.compressed.0,
            compressed_bytes: self.compressed.1,
        }
    }
}

/// Bytes of finished files after which their own pace counts as much as what
/// the check foretold.
const REFRESH_TRUST: f64 = 2e9;

/// The progress of a refresh: one file at a time, each read, moved and read
/// again. How far a file is comes from the bytes of each of the three, and
/// what they cost; how long the rest takes, from the files done so far.
pub struct RefreshEstimator {
    /// Seconds per byte that the check foretold.
    foretold: f64,
    /// Files done: seconds, bytes and their number, and a line through them.
    /// The library counts a file a little later, once its log is on the
    /// disk, and the number shown would go back for that moment.
    done: (f64, f64),
    files: u64,
    line: Line,
    /// Seconds and bytes of each part: reading, moving, checking.
    parts: [(f64, f64); 3],
    file: Option<RefreshFile>,
    pace: Pace,
    shown: Option<(f64, f64)>,
    percent: f64,
}

struct RefreshFile {
    size: f64,
    since: f64,
    mark: f64,
    part: usize,
    bytes: [f64; 3],
}

impl RefreshEstimator {
    /// `bytes` to move, which takes `secs` by the check.
    pub fn new(bytes: u64, secs: f64) -> Self {
        RefreshEstimator {
            foretold: secs / bytes.max(1) as f64,
            done: (0.0, 0.0),
            files: 0,
            line: Line::default(),
            parts: [(0.0, 0.0); 3],
            file: None,
            pace: Pace::default(),
            shown: None,
            percent: 0.0,
        }
    }

    pub fn event(&mut self, now: f64, event: &DiskEvent<'_>) {
        match *event {
            DiskEvent::FileStarted { bytes, .. } => {
                self.file = Some(RefreshFile {
                    size: bytes.unwrap_or(0) as f64,
                    since: now,
                    mark: now,
                    part: 0,
                    bytes: [0.0; 3],
                });
            }
            DiskEvent::Arrived { bytes } | DiskEvent::MovedPart { bytes } => {
                let Some(f) = &mut self.file else { return };
                f.part = match event {
                    DiskEvent::MovedPart { .. } => 1,
                    _ if f.part > 0 => 2,
                    _ => 0,
                };
                let part = &mut self.parts[f.part];
                part.0 += now - f.mark;
                part.1 += bytes as f64;
                f.mark = now;
                f.bytes[f.part] += bytes as f64;
                self.pace.add(now, bytes as f64);
            }
            DiskEvent::FileDone { .. } => {
                let Some(f) = self.file.take() else { return };
                self.done.0 += now - f.since;
                self.done.1 += f.size;
                self.files += 1;
                self.line.add(now, 3600.0, f.size, now - f.since);
            }
            _ => {}
        }
    }

    /// The share of the file in work that is behind, by time.
    fn share(&self) -> f64 {
        let Some(f) = self.file.as_ref().filter(|f| f.size > 0.0) else { return 0.0 };
        // A packed file has fewer bytes on the disk than its size: what the
        // read brought is all there is for the other two.
        let whole = if f.part > 0 { f.bytes[0].max(1.0) } else { f.size };
        // Not known yet: moved at the slow pace of the read, and checked, now
        // that it is new, ten times as fast.
        let known = |i: usize| (self.parts[i].1 > 0.0).then(|| self.parts[i].0 / self.parts[i].1);
        let read = known(0).unwrap_or(1.0);
        let cost = |i: usize| known(i).unwrap_or([read, read, read / 10.0][i]);
        let all: f64 = (0..3).map(cost).sum();
        let behind: f64 = (0..3).map(|i| cost(i) * (f.bytes[i] / whole).min(1.0)).sum();
        if all > 0.0 { behind / all } else { 0.0 }
    }

    pub fn shown(&mut self, now: f64, u: &ProgressUpdate) -> crate::scan::Progress {
        let speed = self.pace.mbps(now);
        let share = self.share();
        let size = self.file.as_ref().map_or(0.0, |f| f.size);
        let left_bytes = (u.total_bytes as f64 - self.done.1 - size * share).max(0.0);
        let left_files = (u.total_files.saturating_sub(self.files) as f64 - share).max(0.0);
        let trust = self.done.1 / (self.done.1 + REFRESH_TRUST);
        let own = self.line.cost(left_files, left_bytes).unwrap_or(0.0);
        let raw = own * trust + self.foretold * left_bytes * (1.0 - trust);
        let value = match self.shown {
            Some((value, at)) => {
                let dt = (now - at).max(0.0);
                let expected = (value - dt).max(0.0);
                expected + (raw - expected) * (1.0 - (-dt / SMOOTH).exp())
            }
            None => raw,
        };
        self.shown = Some((value, now));
        self.percent = self.percent.max(100.0 * now / (now + value).max(0.001)).min(99.9);
        let step = match &self.file {
            Some(f) => ["read", "move", "check"][f.part],
            None => "",
        };
        crate::scan::Progress {
            stage: u.stage.as_str().into(),
            files_done: self.files,
            total_files: u.total_files,
            bytes_done: ((self.done.1 + size * share) as u64).min(u.total_bytes),
            total_bytes: u.total_bytes,
            mbps: speed,
            eta_secs: Some(value.round().max(1.0) as u64),
            percent: Some(self.percent),
            step: step.into(),
            moved: u.moved,
            kept: u.skipped,
            failed: u.failed,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_speed_is_the_average_of_the_last_second() {
        let mut p = Pace::default();
        // 1 MB each 10 ms, asked each quarter of a second.
        for i in 1..=100 {
            p.add(i as f64 / 100.0, 1e6);
        }
        assert!((p.mbps(1.0) - 100.0).abs() < 1.0);
        for i in 101..=200 {
            p.add(i as f64 / 100.0, 3e6);
            assert!((p.mbps(1.0 + 0.25) - 100.0).abs() < 1.0, "not before the second is over");
        }
        assert!((p.mbps(2.0) - 300.0).abs() < 3.0, "of this second alone");
        // Pieces of 16 MB that take 0.8 s each: 20 MB/s, whenever asked.
        let mut p = Pace::default();
        let mut next = 0.8;
        for tick in 1..120 {
            let now = tick as f64 / 4.0;
            while next <= now {
                p.add(next, 16e6);
                next += 0.8;
            }
            let mbps = p.mbps(now);
            assert!(tick < 4 || (mbps - 20.0).abs() < 0.1, "{mbps} at {now}");
        }
        assert!((p.mbps(33.0) - 20.0).abs() < 4.0);
        assert_eq!(p.mbps(40.0), 0.0, "it stands still");
        // One piece right after an average, then nothing.
        let mut p = Pace::default();
        p.add(1.0, 100e6);
        p.mbps(1.0);
        p.add(1.01, 4e6);
        assert!(p.mbps(2.0) < 5.0);
    }

    #[test]
    fn the_file_that_takes_longest_is_named() {
        let mut c = Current::default();
        assert_eq!(c.file(), (String::new(), 0));
        c.event(1.0, &DiskEvent::File { path: std::path::Path::new("large"), bytes: 9 });
        std::thread::scope(|s| {
            s.spawn(|| c.event(2.0, &DiskEvent::File { path: std::path::Path::new("small"), bytes: 1 }));
        });
        assert_eq!(c.file(), ("large".into(), 9));
        c.event(3.0, &DiskEvent::FileDone { again: false });
        assert_eq!(c.file(), ("small".into(), 1));
    }

    const MB: u64 = 1_000_000;

    /// One file of a made-up disk: bytes (`None`: compressed), and the
    /// seconds it takes beside other reads and alone.
    #[derive(Clone, Copy)]
    struct File {
        bytes: Option<u64>,
        large: bool,
        busy: f64,
        alone: f64,
        /// Names of one file have one number here; only the first is read.
        link: Option<usize>,
    }

    fn small(bytes: u64, busy: f64, alone: f64) -> File {
        File { bytes: Some(bytes), large: false, busy, alone, link: None }
    }

    fn compressed(secs: f64) -> File {
        File { bytes: None, large: false, busy: secs, alone: secs, link: None }
    }

    /// The order the library reads in (`ScanOptions::mixed_order`).
    fn mixed(mut files: Vec<File>) -> Vec<File> {
        let mut state = 7u64;
        for i in (1..files.len()).rev() {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            files.swap(i, ((state >> 33) % (i as u64 + 1)) as usize);
        }
        files
    }

    /// Runs step 2 over `files` as the library does: lane 0 takes the large
    /// ones and then helps, seven lanes the small ones, a second later. Gives
    /// the whole time and what was shown at each quarter of a second.
    fn step2(files: &[File], checked: f64) -> (f64, Vec<(f64, Shown)>) {
        let mut e = Estimator::new(Duration::from_secs(60));
        let (large, small): (Vec<File>, Vec<File>) = files.iter().partition(|f| f.large);
        let mut plan = ReadPlan {
            lanes: 8,
            ..Default::default()
        };
        for f in files {
            match f.bytes {
                Some(b) => plan.read(b, f.large),
                None => plan.unmeasured_files += 1,
            }
        }
        e.event(0, 0.0, &DiskEvent::Planned { stage: Stage::Read, plan });
        const STEP: f64 = 0.001;
        let (mut large, mut small) = (large.into_iter(), small.into_iter());
        // Of each lane: its file, the share of it done, bytes told.
        let mut lanes: Vec<Option<(File, f64, u64)>> = vec![None; 8];
        let mut names = std::collections::HashSet::new();
        let (mut now, mut done, mut log) = (0.0, 0u64, Vec::new());
        let mut tick = 0u64;
        loop {
            for (i, lane) in lanes.iter_mut().enumerate() {
                if lane.is_none() && (i == 0 || now >= 1.0) {
                    let next = if i == 0 { large.next().or_else(|| small.next()) } else { small.next() };
                    if let Some(mut f) = next {
                        e.event(i, now, &DiskEvent::FileStarted { bytes: f.bytes, large: f.large });
                        // Read already: known once it is open.
                        if f.link.is_some_and(|l| !names.insert(l)) {
                            f = File { bytes: None, busy: 0.0005, alone: 0.0005, ..f };
                        } else {
                            f.link = None;
                        }
                        *lane = Some((f, 0.0, 0));
                    }
                }
            }
            let working = lanes.iter().filter(|l| l.is_some()).count();
            if working == 0 {
                break;
            }
            now += STEP;
            for (i, lane) in lanes.iter_mut().enumerate() {
                let Some((f, share, told)) = lane else { continue };
                *share += STEP / if working > 1 { f.busy } else { f.alone };
                let came = (f.bytes.unwrap_or(0) as f64 * share.min(1.0)) as u64;
                if came - *told >= MB || *share >= 1.0 && came > *told {
                    e.event(i, now, &DiskEvent::Arrived { bytes: came - *told });
                    *told = came;
                }
                if *share >= 1.0 {
                    e.event(i, now, &DiskEvent::FileDone { again: f.link.is_some() });
                    done += 1;
                    *lane = None;
                }
            }
            tick += 1;
            if tick.is_multiple_of(250) {
                let u = ProgressUpdate {
                    stage: Stage::Read,
                    files_done: done,
                    total_files: files.len() as u64,
                    check: (done as f64 * checked) as u64,
                    ..Default::default()
                };
                log.push((now, e.shown(now, &u)));
            }
        }
        (now, log)
    }

    /// The worst miss from `from` seconds on, as a share of the time left
    /// (of ten seconds at least).
    fn worst(end: f64, log: &[(f64, Shown)], from: f64) -> f64 {
        log.iter()
            .filter(|(t, _)| *t >= from)
            .map(|(t, s)| {
                let left = end - t;
                (s.eta_secs.expect("an estimate by now") as f64 - left).abs() / left.max(10.0)
            })
            .fold(0.0, f64::max)
    }

    #[test]
    fn compressed_files_are_no_work_done() {
        // The owner's C:, one fifth of it: two thirds of the files are
        // compressed and only opened, the bytes are in few of them.
        let files: Vec<File> = (0..80_000)
            .map(|i| match i % 9 {
                0..=5 => compressed(0.002),
                _ => small(20_000 + i % 7 * 9000, 0.008, 0.002),
            })
            .collect();
        let (end, log) = step2(&files, 0.0);
        assert!(end > 35.0, "{end}");
        let miss = worst(end, &log, 9.0);
        assert!(miss < 0.2, "{miss}");
        // Only what is read counts as read.
        let total: u64 = files.iter().filter_map(|f| f.bytes).sum();
        assert_eq!(log.last().unwrap().1.total_bytes, total);
    }

    #[test]
    fn folders_that_open_slowly_do_not_scare() {
        // Measured on C:, a quarter of it: 60 ms to open a file in System32,
        // 2 ms in WinSxS, compressed files between. Folder after folder the
        // first tenth of the files promised ten times too much.
        let mut files = vec![small(40_000, 0.06, 0.06); 2500];
        files.extend(vec![compressed(0.001); 65_000]);
        files.extend(vec![small(40_000, 0.002, 0.002); 18_000]);
        let (end, log) = step2(&files, 0.0);
        assert!(worst(end, &log, 9.0) > 2.0, "folder after folder it cannot be told");
        let (end, log) = step2(&mixed(files), 0.0);
        let miss = worst(end, &log, 9.0);
        assert!(miss < 0.25, "{miss}");
    }

    #[test]
    fn large_files_behind_small_ones_are_counted_at_their_own_pace() {
        // The owner's E:, one fifth: slow small files, and large ones that
        // go five times faster once the small ones are done.
        let mut files: Vec<File> = (0..10_000)
            .map(|i| small(100_000 + i % 11 * 20_000, 0.019, 0.003))
            .collect();
        files.extend((0..400).map(|_| File { large: true, ..small(100 * MB, 0.5, 0.1) }));
        let (end, log) = step2(&files, 0.0);
        assert!(end > 50.0, "{end}");
        let miss = worst(end, &log, 9.0);
        assert!(miss < 0.25, "{miss}");
        // One average over the bytes, as the library has it, at a quarter.
        let (t, s) = log.iter().find(|(t, _)| *t >= end / 4.0).unwrap();
        let average = t * (s.total_bytes - s.bytes_done) as f64 / s.bytes_done as f64;
        assert!(average > 2.0 * (end - t), "{average} {}", end - t);
    }

    #[test]
    fn second_names_come_mostly_at_the_end() {
        // System32 and WinSxS on C:: every other file has two names.
        let mut files: Vec<File> = (0..36_000).map(|_| small(60_000, 0.01, 0.002)).collect();
        for i in 0..12_000 {
            files[i].link = Some(i);
            files.push(files[i]);
        }
        let (end, log) = step2(&mixed(files), 0.0);
        let miss = worst(end, &log, 9.0);
        assert!(miss < 0.2, "{miss}");
    }

    #[test]
    fn step_3_is_counted_before_it_starts() {
        let files = vec![small(100_000, 0.01, 0.002); 16_000];
        let (_, plain) = step2(&files, 0.0);
        let (end, listed) = step2(&files, 0.5);
        // Half of the files go on the list: eight thousand, 1.1 ms each.
        let at = plain.iter().position(|(t, _)| *t >= end / 2.0).unwrap();
        let more = listed[at].1.eta_secs.unwrap() - plain[at].1.eta_secs.unwrap();
        assert!((7..=11).contains(&more), "{more}");
    }

    #[test]
    fn the_bar_never_goes_back_and_the_number_does_not_jump() {
        let files: Vec<File> = (0..20_000)
            .map(|i| {
                // The second half is three times slower.
                let busy = if i < 10_000 { 0.004 } else { 0.012 };
                small(50_000, busy, busy)
            })
            .collect();
        let (_, log) = step2(&files, 0.0);
        let seen: Vec<Shown> = log.iter().map(|l| l.1).filter(|s| s.eta_secs.is_some()).collect();
        for w in seen.windows(2) {
            assert!(w[1].percent >= w[0].percent);
            assert!(w[1].eta_secs.unwrap().abs_diff(w[0].eta_secs.unwrap()) <= 3, "{w:?}");
        }
    }

    #[test]
    fn step_3_counts_its_rounds_and_waits() {
        let mut e = Estimator::new(Duration::from_secs(60));
        let mut plan = ReadPlan { lanes: 1, ..Default::default() };
        (0..10_000).for_each(|_| plan.read(100_000, false));
        e.event(0, 100.0, &DiskEvent::Planned { stage: Stage::Recheck, plan });
        let mut now = 100.0;
        for _ in 0..5000 {
            e.event(0, now, &DiskEvent::FileStarted { bytes: Some(100_000), large: false });
            now += 0.002;
            e.event(0, now, &DiskEvent::Arrived { bytes: 100_000 });
            e.event(0, now, &DiskEvent::FileDone { again: false });
        }
        let u = |round, slow| ProgressUpdate {
            stage: Stage::Recheck,
            round,
            files_done: 5000,
            total_files: 10_000,
            slow,
            ..Default::default()
        };
        // Ten seconds of twenty are behind, at twice the usual price, half
        // believed yet; none slow: that is all.
        let left = |e: &mut Estimator<i32>, u: &ProgressUpdate| {
            e.shown = None;
            e.shown(now, u).eta_secs
        };
        assert_eq!(left(&mut e, &u(1, 0)), Some(7));
        // A tenth slow: the pause up to 30 s and the thousand once more.
        assert_eq!(left(&mut e, &u(1, 500)), Some(21));
        // Round 2: a minute of waiting and one more read of the slow ones.
        assert_eq!(left(&mut e, &u(2, 500)), Some(68));
        // In that wait only its rest counts.
        let wait = ProgressUpdate { stage: Stage::Settle, eta_secs: Some(40), ..Default::default() };
        assert_eq!(left(&mut e, &wait), Some(41));
        // Round 3 is the last.
        assert_eq!(left(&mut e, &u(3, 500)), Some(7));
    }

    #[test]
    fn slow_pieces_are_read_a_second_time_as_slowly() {
        use ssd_refresh::common::Layout;
        use ssd_refresh::reader::ExtentTiming;
        let mut e = Estimator::new(Duration::ZERO);
        let mut plan = ReadPlan { lanes: 1, ..Default::default() };
        (0..10).for_each(|_| plan.read(100 * MB, true));
        e.event(0, 0.0, &DiskEvent::Planned { stage: Stage::Read, plan });
        let slow = ExtentTiming { bytes: 4 << 20, secs: 0.2, slow: true, ..Default::default() };
        let layout = Layout::default();
        for i in 0..5 {
            let at = f64::from(i);
            e.event(0, at, &DiskEvent::FileStarted { bytes: Some(100 * MB), large: true });
            e.event(0, at + 1.0, &DiskEvent::Arrived { bytes: 100 * MB });
            let read = |cut| DiskEvent::Read {
                stage: Stage::Read,
                extents: std::slice::from_ref(&slow),
                layout: &layout,
                cut,
            };
            e.event(0, at + 1.0, &read(false));
            e.event(0, at + 1.0, &read(true)); // decided: not read again
            e.event(0, at + 1.0, &DiskEvent::FileDone { again: false });
        }
        // A second so far, and as much for the other half of the files.
        let ahead = e.recheck_ahead(5);
        assert!((2.0..2.2).contains(&ahead), "{ahead}");
        let mut plan = ReadPlan { lanes: 1, ..Default::default() };
        (0..10).for_each(|_| plan.read(4 << 20, true));
        e.event(0, 10.0, &DiskEvent::Planned { stage: Stage::Recheck, plan });
        let left = e.round_left(0.0);
        assert!((2.0..2.1).contains(&left), "{left}");
    }

    #[test]
    fn a_refresh_is_foretold_from_the_check_and_then_from_its_own_pace() {
        // Ten files of 1 GB; the check foretold 100 s each, they take 50: 20
        // to read, 28 to move, 2 to check.
        let gb = 1000 * MB;
        let mut e = RefreshEstimator::new(10 * gb, 1000.0);
        let mut u = ProgressUpdate {
            stage: Stage::Refresh,
            total_files: 10,
            total_bytes: 10 * gb,
            ..Default::default()
        };
        let mut now = 0.0;
        let mut log = Vec::new();
        for i in 0..10u64 {
            e.event(now, &DiskEvent::FileStarted { bytes: Some(gb), large: true });
            for (part, secs) in [(0, 20.0), (1, 28.0), (2, 2.0)] {
                for _ in 0..20 {
                    now += secs / 20.0;
                    let bytes = gb / 20;
                    e.event(now, &if part == 1 { DiskEvent::MovedPart { bytes } } else { DiskEvent::Arrived { bytes } });
                    log.push((now, e.shown(now, &u)));
                }
            }
            e.event(now, &DiskEvent::FileDone { again: false });
            // Before the library has counted it.
            assert_eq!(e.shown(now, &u).bytes_done, (i + 1) * gb);
            u.files_done = i + 1;
            u.bytes_done += gb;
        }
        assert_eq!(now.round(), 500.0);
        let at = |t: f64| log.iter().find(|(at, _)| *at >= t).unwrap().1.clone();
        assert!((900..=1000).contains(&at(1.0).eta_secs.unwrap()));
        let half = at(250.0);
        assert!((250..=380).contains(&half.eta_secs.unwrap()), "{half:?}");
        let end = at(450.0);
        assert!((45..=75).contains(&end.eta_secs.unwrap()), "{end:?}");
        assert_eq!((at(10.0).step, at(30.0).step, at(49.0).step), ("read".into(), "move".into(), "check".into()));
        let bytes: Vec<u64> = log.iter().map(|l| l.1.bytes_done).collect();
        assert!(bytes.windows(2).all(|w| w[0] <= w[1] + gb / 20), "it does not jump back");
        assert_eq!(*bytes.last().unwrap(), 10 * gb);
    }

    #[test]
    fn packed_files_are_foretold_by_what_came_of_them() {
        // Ten files of 100 MB of which NTFS keeps 40 on the disk, a second
        // each: the plan knows only the hundred.
        let mut e = Estimator::new(Duration::ZERO);
        let mut plan = ReadPlan { lanes: 1, ..Default::default() };
        (0..10).for_each(|_| plan.read(100 * MB, true));
        e.event(0, 0.0, &DiskEvent::Planned { stage: Stage::Read, plan });
        for i in 0..5 {
            let at = f64::from(i);
            e.event(0, at, &DiskEvent::FileStarted { bytes: Some(100 * MB), large: true });
            e.event(0, at + 1.0, &DiskEvent::Arrived { bytes: 40 * MB });
            e.event(0, at + 1.0, &DiskEvent::FileDone { again: false });
        }
        // Half of the sixth is behind.
        e.event(0, 5.0, &DiskEvent::FileStarted { bytes: Some(100 * MB), large: true });
        e.event(0, 5.5, &DiskEvent::Arrived { bytes: 20 * MB });
        let left = e.stage_left().unwrap();
        assert!((left - 4.5).abs() < 0.01, "{left}");
        let s = e.shown(5.5, &ProgressUpdate { stage: Stage::Read, ..Default::default() });
        assert_eq!((s.bytes_done, s.total_bytes), (220 * MB, 400 * MB));
    }

    #[test]
    fn a_disk_that_is_slow_indeed_shows_it_in_step_3() {
        // A hundred files of 100 MB at 20 MB/s: 500 s.
        let mut e = Estimator::new(Duration::ZERO);
        let mut plan = ReadPlan { lanes: 1, ..Default::default() };
        (0..100).for_each(|_| plan.read(100 * MB, true));
        e.event(0, 0.0, &DiskEvent::Planned { stage: Stage::Recheck, plan });
        for i in 0..20 {
            e.event(0, i as f64 * 5.0, &DiskEvent::FileStarted { bytes: Some(100 * MB), large: true });
            e.event(0, i as f64 * 5.0 + 5.0, &DiskEvent::Arrived { bytes: 100 * MB });
            e.event(0, i as f64 * 5.0 + 5.0, &DiskEvent::FileDone { again: false });
        }
        let left = e.round_left(100.0);
        assert!((250.0..=400.0).contains(&left), "{left}");
    }

    #[test]
    fn nothing_is_said_while_files_are_found_and_at_the_very_start() {
        let mut e: Estimator<u8> = Estimator::new(Duration::ZERO);
        assert_eq!(e.shown(5.0, &ProgressUpdate::default()), Shown::default());
        let plan = ReadPlan { lanes: 8, small_files: 10, small_bytes: 1000, ..Default::default() };
        e.event(1, 6.0, &DiskEvent::Planned { stage: Stage::Read, plan });
        let u = ProgressUpdate { stage: Stage::Read, ..Default::default() };
        let s = e.shown(7.0, &u);
        assert_eq!((s.eta_secs, s.percent, s.total_bytes), (None, None, 1000));
    }

    /// What the window would have shown in a recorded check
    /// (`scan::tests::record_for_replay`), beside what was left indeed:
    /// `OB_SSD_ETA_TRACE` names recordings, separated by `|`.
    #[test]
    #[ignore = "needs recordings of real checks"]
    fn replay() {
        let traces = std::env::var("OB_SSD_ETA_TRACE").unwrap_or_default();
        let every: f64 = std::env::var("OB_SSD_ETA_EVERY").ok().and_then(|v| v.parse().ok()).unwrap_or(5.0);
        for trace in traces.split('|').filter(|t| !t.is_empty()) {
            let text = std::fs::read_to_string(trace).unwrap();
            let end: f64 = text.lines().last().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
            let mut e = Estimator::new(Duration::from_secs(60));
            let (mut next, mut from, mut misses) = (0.0, None, Vec::new());
            println!("== {trace}: {end:.0} s");
            for line in text.lines() {
                let f: Vec<&str> = line.split(' ').collect();
                let n = |i: usize| f[i].parse::<u64>().unwrap_or(0);
                let now: f64 = f[1].parse().unwrap();
                let stage = |s: &str| match s {
                    "find" => Stage::Find,
                    "read" => Stage::Read,
                    "settle" => Stage::Settle,
                    _ => Stage::Recheck,
                };
                match f[0] {
                    "P" => {
                        from.get_or_insert(now);
                        let plan = ReadPlan {
                            lanes: n(3) as usize,
                            small_files: n(4),
                            small_bytes: n(5),
                            large_files: n(6),
                            large_bytes: n(7),
                            unmeasured_files: n(8),
                            compressed_files: n(9),
                            compressed_bytes: n(10),
                        };
                        e.event(0, now, &DiskEvent::Planned { stage: stage(f[2]), plan });
                    }
                    "S" => {
                        let bytes = f[3].parse().ok();
                        e.event(n(2), now, &DiskEvent::FileStarted { bytes, large: f[4] == "true" });
                    }
                    "R" => {
                        let slow = ssd_refresh::reader::ExtentTiming {
                            bytes: n(3),
                            secs: f[4].parse().unwrap(),
                            slow: true,
                            ..Default::default()
                        };
                        e.event(n(2), now, &DiskEvent::Read {
                            stage: Stage::Read,
                            extents: &[slow],
                            layout: &Default::default(),
                            cut: false,
                        });
                    }
                    "A" => e.event(n(2), now, &DiskEvent::Arrived { bytes: n(3) }),
                    "D" => e.event(n(2), now, &DiskEvent::FileDone { again: f.get(3) == Some(&"true") }),
                    _ => {
                        let u = ProgressUpdate {
                            stage: stage(f[2]),
                            round: n(3) as u8,
                            files_done: n(4),
                            total_files: n(5),
                            check: n(6),
                            slow: n(7),
                            eta_secs: (f[2] == "settle").then(|| n(8)),
                            ..Default::default()
                        };
                        let s = e.shown(now, &u);
                        if let Some(eta) = s.eta_secs {
                            misses.push((eta as f64 - (end - now)) / (end - now).max(20.0));
                        }
                        if now >= next {
                            next = now + every;
                            println!(
                                "{:5.0} {:7} {} | left {:>4}, was {:4.0} | {:4.0} %, was {:4.0} % | {:5.0} MB/s",
                                now, f[2], n(3), s.eta_secs.map_or("-".into(), |v| v.to_string()), end - now,
                                s.percent.unwrap_or(0.0),
                                from.map_or(0.0, |from| 100.0 * (now - from) / (end - from)), s.mbps
                            );
                        }
                    }
                }
            }
            misses.sort_by(|a, b| a.abs().total_cmp(&b.abs()));
            let at = |q: f64| 100.0 * misses[((misses.len() - 1) as f64 * q) as usize];
            println!("miss: half {:.0} %, nine tenths {:.0} %, worst {:.0} %", at(0.5), at(0.9), at(1.0));
        }
    }
}
