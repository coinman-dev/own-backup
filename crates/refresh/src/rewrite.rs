//! What the two refreshes that write files anew where they lie have in common
//! ([`crate::in_place`] on Linux, [`crate::in_place_win`] on Windows): the
//! pieces of a file, how fast they were, how far the run is, and the order of
//! the files.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ssd_refresh::outcome::RunStatus;
use ssd_refresh::reader::ReadOptions;
use ssd_refresh::report::read_refresh;
use ssd_refresh::sys::AlignedBuf;

use crate::map::{as_layout, DiskMap};
use crate::refresh::NEW_DATA_MBPS;
use crate::run_log::{name, Log, Row};
use crate::scan::Progress;

/// Read, and written, at once: as in the check, and what another program may
/// have to wait for.
pub(crate) const PIECE: u64 = 4 << 20;
/// Written before it is read again and compared.
pub(crate) const BATCH: u64 = 64 << 20;
/// How far a large file is goes to the log this often, for a run that is
/// killed.
pub(crate) const NOTE: Duration = Duration::from_secs(60);

/// A part of a file in one place.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    pub logical: u64,
    /// On the volume: whole pages, `whole` bytes, of which the first `len` are
    /// of the file; what is left of its last cluster goes with them.
    pub place: u64,
    pub whole: usize,
    pub len: u64,
    /// The first of an extent: what the file system said is checked with it.
    pub first: bool,
}

/// How many of `pieces` are written before they are compared.
pub(crate) fn batch(pieces: &[Piece]) -> usize {
    let mut bytes = 0;
    let fits = pieces.iter().take_while(|p| {
        bytes += p.whole as u64;
        bytes <= BATCH
    });
    fits.count().max(1)
}

/// How fast a file was read, and whether a part of it was slow: judged as in
/// the check, by 4 MiB and more.
#[derive(Default)]
pub(crate) struct Speed {
    pub bytes: u64,
    pub secs: f64,
    pub part: (u64, f64),
    pub slow: bool,
}

impl Speed {
    pub(crate) fn add(&mut self, bytes: u64, secs: f64, o: &ReadOptions) {
        self.bytes += bytes;
        self.secs += secs;
        // Each request may take a moment longer.
        self.part = (self.part.0 + bytes, self.part.1 + secs - o.allowance_ms / 1000.0);
        if self.part.0 >= PIECE {
            self.close(o);
        }
    }
    pub(crate) fn close(&mut self, o: &ReadOptions) {
        let (bytes, secs) = std::mem::take(&mut self.part);
        self.slow |= secs > bytes as f64 / 1e6 / o.threshold_mbps;
    }
    pub(crate) fn mbps(&self) -> f64 {
        if self.secs > 0.0 { self.bytes as f64 / 1e6 / self.secs } else { 0.0 }
    }
}

/// A slow file of the check.
pub(crate) struct Slow {
    pub path: PathBuf,
    pub size: u64,
    pub mbps: f64,
    /// What lies before this was written already, when the file was in the
    /// state `key` ([`Meta::key`]).
    pub from: u64,
    pub key: Option<String>,
}

/// What became of a file.
#[derive(Debug)]
pub(crate) enum Outcome {
    Done,
    /// The person stopped it; [`Slow::from`] tells how far it is.
    Stopped,
    /// Another program writes to it, or wants to.
    Busy,
    /// It is moved to a new place instead, by the library.
    #[cfg(windows)]
    Elsewhere,
    Left(&'static str, String),
    Damaged(&'static str, String),
    /// The drive does not take what is written; nothing was lost.
    Refused(io::Error),
}

/// Seconds that a file takes: read slowly once, written, read again.
pub(crate) fn foretold(bytes: u64, mbps: f64) -> f64 {
    bytes as f64 / 1e6 * (1.0 / mbps.max(0.1) + 2.0 / NEW_DATA_MBPS)
}

/// How far the run is, for the window.
pub(crate) struct Meter {
    pub start: Instant,
    /// Foretold seconds: of all, and of what is done.
    pub total: f64,
    pub done: f64,
    pub p: Progress,
    pub told: Instant,
    pub speed: (Instant, u64),
    pub tell: Arc<dyn Fn(Progress) + Send + Sync>,
}

impl Meter {
    pub(crate) fn add(&mut self, bytes: u64, mbps: f64) {
        self.p.bytes_done += bytes;
        self.done += foretold(bytes, mbps);
        self.speed.1 += bytes;
        let secs = self.speed.0.elapsed().as_secs_f64();
        if secs > 0.9 {
            self.p.mbps = self.speed.1 as f64 / 1e6 / secs;
            self.speed = (Instant::now(), 0);
        }
    }
    /// The library reads it slowly twice, and moves it.
    #[cfg(windows)]
    pub(crate) fn hand_over(&mut self, f: &Slow) {
        self.total += foretold_moved(f.size, f.mbps) - foretold(f.size - f.from, f.mbps);
    }
    /// So much of a file will not be done.
    pub(crate) fn leave(&mut self, bytes: u64, mbps: f64) {
        self.p.total_bytes = self.p.total_bytes.saturating_sub(bytes);
        self.total -= foretold(bytes, mbps);
    }
    pub(crate) fn tell(&mut self, now: bool) {
        if !now && self.told.elapsed() < Duration::from_millis(250) {
            return;
        }
        self.told = Instant::now();
        let elapsed = self.start.elapsed().as_secs_f64();
        // How much longer than foretold it takes.
        let pace = if elapsed > 10.0 && self.done > 0.0 { elapsed / self.done } else { 1.0 };
        self.p.percent = Some((100.0 * self.done / self.total.max(0.001)).clamp(self.p.percent.unwrap_or(0.0), 100.0));
        self.p.eta_secs = (elapsed > 3.0).then_some(((self.total - self.done).max(0.0) * pace).round() as u64);
        (self.tell)(self.p.clone());
    }
}

/// The first `len` bytes of `buf` from `at` on.
pub(crate) fn part(buf: &mut AlignedBuf, at: usize, len: usize) -> &mut [u8] {
    assert!(at + len <= buf.len());
    // SAFETY: inside the buffer, which is borrowed for as long.
    unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().add(at), len) }
}

/// How far the files are that a stop cut short, and the state each had.
pub(crate) fn reached(log: &Path) -> io::Result<HashMap<String, (u64, String)>> {
    if !log.exists() {
        return Ok(HashMap::new());
    }
    let rows = read_refresh(log)?.into_iter().filter(|r| r["status"] == "PARTIAL");
    Ok(rows
        .filter_map(|mut r| {
            let at = r["detail"].strip_prefix("at ")?.parse().ok()?;
            Some((r.remove("path")?, (at, r.remove("meta_key")?)))
        })
        .collect())
}


/// The same of a file that is moved: read slowly for its hash and again by the
/// system, and then checked.
#[cfg(windows)]
pub(crate) fn foretold_moved(bytes: u64, mbps: f64) -> f64 {
    bytes as f64 / 1e6 * (2.0 / mbps.max(0.1) + 1.0 / NEW_DATA_MBPS)
}

/// The pieces were written and are the same: what the map shows for them.
/// `slow`: the places that read slowly after it too.
pub(crate) fn show_written(map: &Mutex<DiskMap>, pieces: &[Piece], slow: &[(u64, u64)]) {
    let places: Vec<(u64, u64)> = pieces.iter().map(|p| (p.place, p.len)).collect();
    let mut map = map.lock().unwrap();
    map.places_changed(&places, &[]);
    map.places_changed(&[], &places);
    map.still_slow(&as_layout(slow));
}

/// One of the two.
pub(crate) trait Rewrite {
    /// Write the file `f` anew where it lies.
    fn rewrite(&mut self, f: &mut Slow) -> io::Result<Outcome>;
    fn stopped(&self) -> bool;
    fn meter(&mut self) -> &mut Meter;
    fn log(&mut self) -> &mut Log;
}

/// All of them, each with its row in the log; and those that are to be moved
/// instead, which have none yet.
pub(crate) fn all(job: &mut dyn Rewrite, mut files: Vec<Slow>) -> io::Result<(RunStatus, Vec<Slow>)> {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut left = Vec::new();
    // Often a program needs a file for a moment only: it is asked again
    // after the others.
    for last in [false, true] {
        let mut again = Vec::new();
        for mut f in files {
            if job.stopped() {
                return Ok((RunStatus::Stopped, left));
            }
            (job.meter().p.file, job.meter().p.file_size) = (name(&f.path), f.size);
            job.meter().tell(false);
            let outcome = job.rewrite(&mut f)?;
            let (status, why) = match &outcome {
                Outcome::Done => {
                    job.meter().p.files_done += 1;
                    job.meter().p.moved += 1;
                    continue;
                }
                Outcome::Stopped => return Ok((RunStatus::Stopped, left)),
                Outcome::Busy if !last => {
                    again.push(f);
                    continue;
                }
                #[cfg(windows)]
                Outcome::Busy | Outcome::Elsewhere => {
                    job.meter().hand_over(&f);
                    left.push(f);
                    continue;
                }
                #[cfg(not(windows))]
                Outcome::Busy => ("SKIP_BUSY", "Another program has it open for writing.".into()),
                Outcome::Left(status, why) | Outcome::Damaged(status, why) => (*status, why.clone()),
                Outcome::Refused(e) => ("MOVE_FAILED", e.to_string()),
            };
            job.log().write(Row { path: &name(&f.path), size: f.size, status, before_mbps: f.mbps, detail: &why, ..Default::default() })?;
            job.meter().p.files_done += 1;
            match outcome {
                Outcome::Damaged(..) => {
                    job.meter().p.failed += 1;
                    return Ok((RunStatus::DataMismatch, left));
                }
                Outcome::Refused(e) => return Err(e),
                _ if status == "MOVE_FAILED" => job.meter().p.failed += 1,
                _ => job.meter().p.kept += 1,
            }
            job.meter().leave(f.size - f.from, f.mbps);
        }
        files = again;
    }
    Ok((RunStatus::Completed, left))
}
