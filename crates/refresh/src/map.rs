//! The volume map of the window (PLAN §6в, the owner's sample: PerfectDisk's
//! disk map): a grid of equal parts of the volume, each coloured by what the
//! check found there.
//!
//! The grid is fine ([`CELLS`]); the window joins cells into as many as fit.
//! Each cell counts bytes per state, and shows the most important state it
//! has any bytes in ([`Cell`], in rising order). What is in use comes from
//! the volume bitmap (on Linux from the file system's own list of its places)
//! before anything is read; the rest from the places the
//! library reports for every timed piece of a file ([`DiskEvent`]). Of a
//! large file only pieces are read; each colours all it stands for.
//!
//! A file can be read more than once: step 2 reads every file, step 3 reads
//! the files on the check list again, round by round, and a slow read is
//! repeated at once. So the pieces a file put on the map are kept while it
//! may be read again — the files with a slow piece, a small share — and a new
//! read of the file takes the old ones off before it puts its own. Round 3
//! (after the wait) does not change which files are slow, and does not change
//! the map either.
//!
//! The files being read now are not a state of a cell but a list beside the
//! grid ([`MapSnapshot::current`]), which the window makes blink. So are the
//! places being written ([`MapSnapshot::writing`]): a piece is written in less
//! than the second between two looks of the window, so all that was written
//! since the last one is listed.

use std::collections::{BTreeSet, HashMap};
use std::thread::ThreadId;

use serde::Serialize;
#[cfg(any(windows, target_os = "linux"))]
use ssd_refresh::common::Extent;
use ssd_refresh::common::Layout;
use ssd_refresh::control::{DiskEvent, Stage};
use ssd_refresh::reader::places;

/// Cells of the grid for a large volume. 16 384 cells of a 1 TB volume are
/// about 61 MiB each.
pub const CELLS: usize = 16_384;

/// At most this many cells are listed as being read now.
const CURRENT_CAP: usize = 512;

/// What a cell shows, least important first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Cell {
    Free = 0,
    /// In use, not read yet.
    Used = 1,
    /// Reached, but not measured: compressed by NTFS, and the volume could
    /// not be read past the file system.
    Skipped = 2,
    /// Read, at normal speed.
    Ok = 3,
    /// Read slowly, but too little to be sure: on the check list, these
    /// pieces are read again in step 3.
    Check = 4,
    /// Slow: of a file to refresh.
    Slow = 5,
    /// Moved by a refresh: the new place of a file.
    Moved = 6,
    /// Slow, and could not be moved.
    StillSlow = 7,
}

const STATES: usize = 8;

impl Cell {
    fn from_index(i: usize) -> Cell {
        match i {
            1 => Cell::Used,
            2 => Cell::Skipped,
            3 => Cell::Ok,
            4 => Cell::Check,
            5 => Cell::Slow,
            6 => Cell::Moved,
            7 => Cell::StillSlow,
            _ => Cell::Free,
        }
    }
}

/// Bytes of the volume in each state, for the legend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Totals {
    /// In use and not reached yet; after a check: what it did not read.
    pub used: u64,
    pub skipped: u64,
    pub ok: u64,
    pub check: u64,
    pub slow: u64,
    pub moved: u64,
    pub still_slow: u64,
}

/// The whole map, for a window that opens it (also in the middle of a run).
#[derive(Clone, Debug, Serialize)]
pub struct MapSnapshot {
    /// One digit per cell, the [`Cell`] number: `"0012…"`.
    pub cells: String,
    pub cell_bytes: u64,
    pub volume_bytes: u64,
    /// Cells being read now, in order.
    pub current: Vec<u32>,
    /// Cells being written now, or since the last changes were taken.
    pub writing: Vec<u32>,
    pub totals: Totals,
    /// The number of the last [`MapChanges`] this map already shows: a window
    /// that asked for it in the middle of a run drops changes up to it.
    pub seq: u64,
}

/// What changed since the last [`DiskMap::take_changes`].
#[derive(Clone, Debug, Default, Serialize)]
pub struct MapChanges {
    /// `[cell, state]` of each cell that shows something else now.
    pub changes: Vec<[u32; 2]>,
    /// Cells being read now — always the whole list.
    pub current: Vec<u32>,
    /// Cells being written now, or since the last changes.
    pub writing: Vec<u32>,
    pub totals: Totals,
    /// 1, 2, 3… in the order they were taken.
    pub seq: u64,
}

/// One piece a file put on the map.
#[derive(Clone, Copy, Debug)]
struct Piece {
    start: u64,
    len: u64,
    state: Cell,
}

pub struct DiskMap {
    volume_bytes: u64,
    cell_bytes: u64,
    bytes: Vec<[u64; STATES]>,
    /// What the window was last told each cell shows.
    sent: Vec<u8>,
    dirty: Vec<u32>,
    is_dirty: Vec<bool>,
    /// The pieces of the files that may be read again, by their first place.
    files: HashMap<u64, Vec<Piece>>,
    /// The new places of the file a thread moved last, until its speed there
    /// is known.
    moved: HashMap<ThreadId, Vec<Piece>>,
    /// Cells each reading thread is in now.
    current: HashMap<ThreadId, Vec<u32>>,
    /// Cells each moving thread writes to now.
    writing: HashMap<ThreadId, Vec<u32>>,
    /// Cells written since changes were last taken.
    written: BTreeSet<u32>,
    /// How many times changes were taken.
    seq: u64,
}

impl DiskMap {
    /// A map of a volume of `volume_bytes`, all free. A small volume gets
    /// fewer cells, none smaller than 4 KiB.
    pub fn new(volume_bytes: u64) -> DiskMap {
        let cells = (volume_bytes.max(1).div_ceil(4096) as usize).clamp(1, CELLS);
        DiskMap::with_cells(volume_bytes, cells)
    }

    /// A map of about `cells` equal cells.
    pub fn with_cells(volume_bytes: u64, cells: usize) -> DiskMap {
        let volume_bytes = volume_bytes.max(1);
        let cell_bytes = volume_bytes.div_ceil(cells.max(1) as u64);
        let cells = volume_bytes.div_ceil(cell_bytes) as usize;
        DiskMap {
            volume_bytes,
            cell_bytes,
            bytes: vec![[0; STATES]; cells],
            sent: vec![Cell::Free as u8; cells],
            dirty: Vec::new(),
            is_dirty: vec![false; cells],
            files: HashMap::new(),
            moved: HashMap::new(),
            current: HashMap::new(),
            writing: HashMap::new(),
            written: BTreeSet::new(),
            seq: 0,
        }
    }

    pub fn cells(&self) -> usize {
        self.bytes.len()
    }

    pub fn cell_bytes(&self) -> u64 {
        self.cell_bytes
    }

    /// What is in use, from the volume bitmap: bit `i` (least significant
    /// first) is cluster `i`, which starts at byte `i * cluster_bytes`.
    pub fn mark_used(&mut self, bits: &[u8], clusters: u64, cluster_bytes: u64) {
        let clusters = clusters.min(bits.len() as u64 * 8);
        if cluster_bytes == 0 {
            return;
        }
        for cell in 0..self.cells() {
            let from = cell as u64 * self.cell_bytes;
            let to = (from + self.cell_bytes).min(self.volume_bytes);
            // Clusters that start inside this cell.
            let first = from.div_ceil(cluster_bytes);
            let last = to.div_ceil(cluster_bytes).min(clusters);
            if first >= last {
                continue;
            }
            let used = count_ones(bits, first, last) * cluster_bytes;
            if used > 0 {
                self.bytes[cell][Cell::Used as usize] += used;
                self.touch(cell);
            }
        }
    }

    /// The same from a list: each place's start and length in bytes.
    pub fn mark_used_places(&mut self, places: &[(u64, u64)]) {
        let used = |&(start, len)| Piece { start, len, state: Cell::Used };
        let pieces: Vec<Piece> = places.iter().map(used).collect();
        self.apply(&pieces, true);
    }

    /// One event of the library, from the thread that sent it. `round` is
    /// the round of step 3 then (`Control::round`).
    pub fn event(&mut self, thread: ThreadId, round: u8, event: &DiskEvent<'_>) {
        match *event {
            DiskEvent::ReadStarted { layout, .. } => {
                let cells = self.cells_of(on_disk(layout));
                self.current.insert(thread, cells);
            }
            DiskEvent::Read { stage, extents, layout, cut } => {
                self.current.remove(&thread);
                let pieces: Vec<(u64, u64, bool)> = places(layout, extents, cut)
                    .iter()
                    .map(|p| (p.physical, p.bytes, p.slow))
                    .collect();
                let Some(&(key, _, _)) = pieces.first() else {
                    return;
                };
                match stage {
                    Stage::Read => {
                        // A file cut off is slow, that is decided; it is not
                        // read again.
                        let slow = !cut && pieces.iter().any(|p| p.2);
                        let slow_state = if cut { Cell::Slow } else { Cell::Check };
                        let pieces: Vec<Piece> = pieces
                            .iter()
                            .map(|&(start, len, is_slow)| Piece {
                                start,
                                len,
                                state: if is_slow { slow_state } else { Cell::Ok },
                            })
                            .collect();
                        self.apply(&pieces, true);
                        if slow {
                            self.files.insert(key, pieces);
                        }
                    }
                    Stage::Recheck if round != 3 => {
                        if let Some(old) = self.files.remove(&key) {
                            self.apply(&old, false);
                        }
                        let pieces: Vec<Piece> = pieces
                            .iter()
                            .map(|&(start, len, is_slow)| Piece {
                                start,
                                len,
                                state: if is_slow { Cell::Slow } else { Cell::Ok },
                            })
                            .collect();
                        self.apply(&pieces, true);
                        self.files.insert(key, pieces);
                    }
                    // The read after a move: the new place is slow as well.
                    Stage::Refresh => {
                        let slow = pieces.iter().any(|p| p.2);
                        if let Some(mut moved) = self.moved.remove(&thread).filter(|_| slow) {
                            self.apply(&moved, false);
                            moved.iter_mut().for_each(|p| p.state = Cell::StillSlow);
                            self.apply(&moved, true);
                        }
                    }
                    // Round 3 and the stages of a refresh and a later
                    // verification: not drawn by the speed check.
                    _ => {}
                }
            }
            DiskEvent::Skipped { layout } => {
                let pieces: Vec<Piece> = layout
                    .on_disk()
                    .filter_map(|e| {
                        e.physical.map(|start| Piece {
                            start,
                            len: e.len,
                            state: Cell::Skipped,
                        })
                    })
                    .collect();
                self.apply(&pieces, true);
            }
            DiskEvent::Moving { from, to } => {
                let (read, written) = (self.cells_of([from]), self.cells_of(to.iter().copied()));
                self.current.insert(thread, read);
                self.writing.insert(thread, written);
            }
            DiskEvent::MovedPart { .. } => {
                self.current.remove(&thread);
                self.written.extend(self.writing.remove(&thread).into_iter().flatten());
            }
            // Also after a move that failed or was cut short.
            DiskEvent::FileDone { .. } => {
                self.current.remove(&thread);
                self.writing.remove(&thread);
            }
            DiskEvent::Moved { before, after } => {
                let moved = self.relocate(before, after);
                self.moved.insert(thread, moved);
            }
            // The events for the estimate of the time left.
            _ => {}
        }
    }

    /// What an earlier run found out about the file that lies at `layout`.
    pub fn known(&mut self, layout: &Layout, state: Cell) {
        let pieces: Vec<Piece> = layout
            .on_disk()
            .filter_map(|e| {
                e.physical.map(|start| Piece {
                    start,
                    len: e.len,
                    state,
                })
            })
            .collect();
        self.apply(&pieces, true);
    }

    /// The same of a slow file that was written anew up to `at`.
    pub fn known_in_part(&mut self, layout: &Layout, at: u64) {
        let mut pieces = Vec::new();
        for (e, start) in layout.on_disk().filter_map(|e| Some((e, e.physical?))) {
            let new = at.saturating_sub(e.logical).min(e.len);
            pieces.push(Piece { start, len: new, state: Cell::Moved });
            pieces.push(Piece { start: start + new, len: e.len - new, state: Cell::Slow });
        }
        self.apply(&pieces, true);
    }

    /// A move of all that lay in one part of the volume: what was in use
    /// before it, and what is now, each place's start and length. Returns
    /// the new places.
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn places_changed(&mut self, before: &[(u64, u64)], after: &[(u64, u64)]) -> Vec<(u64, u64)> {
        let new = self.relocate(&as_layout(before), &as_layout(after));
        new.iter().map(|p| (p.start, p.len)).collect()
    }

    /// The place that is being written; `None`: it is written.
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn writing_to(&mut self, place: Option<(u64, u64)>) {
        self.written.extend(self.writing.drain().flat_map(|(_, cells)| cells));
        if let Some(place) = place {
            let cells = self.cells_of([place]);
            self.writing.insert(std::thread::current().id(), cells);
        }
    }

    /// These places were written just now.
    #[cfg(target_os = "linux")]
    pub(crate) fn wrote(&mut self, places: &[(u64, u64)]) {
        self.written.extend(self.cells_of(places.iter().copied()));
    }

    /// The part of the volume that is being moved; `None`: none now.
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn working_on(&mut self, place: Option<(u64, u64)>) {
        let cells = place.map(|p| self.cells_of([p]));
        self.current.clear();
        self.current.extend(cells.map(|c| (std::thread::current().id(), c)));
    }

    /// The file moved to `layout` is slow there as well.
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn still_slow(&mut self, layout: &Layout) {
        let mut pieces: Vec<Piece> = layout
            .on_disk()
            .filter_map(|e| Some(Piece { start: e.physical?, len: e.len, state: Cell::Moved }))
            .collect();
        self.apply(&pieces, false);
        pieces.iter_mut().for_each(|p| p.state = Cell::StillSlow);
        self.apply(&pieces, true);
    }

    /// The run ended: nothing is being read or written any more.
    pub fn finish(&mut self) {
        self.current.clear();
        self.writing.clear();
        self.written.clear();
    }

    pub fn snapshot(&self) -> MapSnapshot {
        MapSnapshot {
            cells: (0..self.cells())
                .map(|c| char::from(b'0' + self.state(c) as u8))
                .collect(),
            cell_bytes: self.cell_bytes,
            volume_bytes: self.volume_bytes,
            current: self.current_cells(),
            writing: self.writing_cells(),
            totals: self.totals(),
            seq: self.seq,
        }
    }

    /// The cells that show something else since the last call.
    pub fn take_changes(&mut self) -> MapChanges {
        let mut changes = Vec::new();
        let dirty = std::mem::take(&mut self.dirty);
        for cell in dirty {
            let c = cell as usize;
            self.is_dirty[c] = false;
            let now = self.state(c) as u8;
            if now != self.sent[c] {
                self.sent[c] = now;
                changes.push([cell, u32::from(now)]);
            }
        }
        changes.sort_unstable();
        self.seq += 1;
        let writing = self.writing_cells();
        self.written.clear();
        MapChanges {
            changes,
            current: self.current_cells(),
            writing,
            totals: self.totals(),
            seq: self.seq,
        }
    }

    /// Mark the snapshot just given as what the window has.
    pub fn snapshot_sent(&mut self) {
        for c in 0..self.cells() {
            self.sent[c] = self.state(c) as u8;
        }
        for cell in std::mem::take(&mut self.dirty) {
            self.is_dirty[cell as usize] = false;
        }
    }

    fn state(&self, cell: usize) -> Cell {
        let b = &self.bytes[cell];
        if let Some(i) = (Cell::Ok as usize..STATES).rev().find(|&i| b[i] > 0) {
            return Cell::from_index(i);
        }
        let (used, skipped) = (b[Cell::Used as usize], b[Cell::Skipped as usize]);
        // A few compressed files in a cell do not make it look reached.
        if skipped > 0 && skipped >= used.saturating_sub(skipped) {
            Cell::Skipped
        } else if used > 0 {
            Cell::Used
        } else {
            Cell::Free
        }
    }

    fn totals(&self) -> Totals {
        let mut sum = [0u64; STATES];
        for b in &self.bytes {
            for (s, v) in sum.iter_mut().zip(b) {
                *s += v;
            }
            // The bitmap counts a cell's bytes once, before anything is
            // read; what was read since is no longer waiting for it.
            let read: u64 = b[Cell::Skipped as usize..].iter().sum();
            sum[Cell::Used as usize] -= read.min(b[Cell::Used as usize]);
        }
        Totals {
            used: sum[Cell::Used as usize],
            skipped: sum[Cell::Skipped as usize],
            ok: sum[Cell::Ok as usize],
            check: sum[Cell::Check as usize],
            slow: sum[Cell::Slow as usize],
            moved: sum[Cell::Moved as usize],
            still_slow: sum[Cell::StillSlow as usize],
        }
    }

    fn current_cells(&self) -> Vec<u32> {
        let mut all: Vec<u32> = self.current.values().flatten().copied().collect();
        all.sort_unstable();
        all.dedup();
        all.truncate(CURRENT_CAP);
        all
    }

    fn writing_cells(&self) -> Vec<u32> {
        let now = self.writing.values().flatten();
        let all: BTreeSet<u32> = now.chain(&self.written).copied().collect();
        all.into_iter().take(CURRENT_CAP).collect()
    }

    /// The cells of these places: each a start and a length.
    fn cells_of(&self, places: impl IntoIterator<Item = (u64, u64)>) -> Vec<u32> {
        let mut cells = Vec::new();
        for (start, len) in places {
            if len == 0 || start >= self.volume_bytes {
                continue;
            }
            let end = (start + len).min(self.volume_bytes);
            let (first, last) = (start / self.cell_bytes, (end - 1) / self.cell_bytes);
            cells.extend((first..=last).map(|c| c as u32));
            if cells.len() >= CURRENT_CAP {
                break;
            }
        }
        cells
    }

    /// The data of a file left the places it no longer has, and is in new
    /// ones. After a move cut short part of it is where it was.
    fn relocate(&mut self, before: &Layout, after: &Layout) -> Vec<Piece> {
        for (start, len) in without(before, after) {
            let end = start.saturating_add(len).min(self.volume_bytes);
            let mut at = start.min(end);
            while at < end {
                let cell = (at / self.cell_bytes) as usize;
                let cell_end = ((cell as u64 + 1) * self.cell_bytes).min(end);
                let bytes = &mut self.bytes[cell];
                let mut left = cell_end - at;
                // What of the cell nothing is known about: after a restart of
                // the service, all but what was moved since.
                let known: u64 = bytes[Cell::Skipped as usize..].iter().sum();
                let mut unknown = bytes[Cell::Used as usize].saturating_sub(known);
                let used = &mut bytes[Cell::Used as usize];
                *used = used.saturating_sub(left);
                // Which file a byte of the cell was of is not kept: a slow
                // file is what leaves, and what was moved here stays.
                let rest = [Cell::StillSlow, Cell::Ok, Cell::Skipped, Cell::Moved];
                for state in [Cell::Slow, Cell::Check, Cell::Used].into_iter().chain(rest) {
                    let has = match state {
                        Cell::Used => &mut unknown,
                        state => &mut bytes[state as usize],
                    };
                    let taken = left.min(*has);
                    *has -= taken;
                    left -= taken;
                }
                self.touch(cell);
                at = cell_end;
            }
        }
        let piece = |state| move |(start, len)| Piece { start, len, state };
        let new = without(after, before);
        let used: Vec<Piece> = new.iter().copied().map(piece(Cell::Used)).collect();
        let moved: Vec<Piece> = new.into_iter().map(piece(Cell::Moved)).collect();
        self.apply(&used, true);
        self.apply(&moved, true);
        moved
    }

    /// Add (`add`) or take off the bytes of `pieces`.
    fn apply(&mut self, pieces: &[Piece], add: bool) {
        for p in pieces {
            let start = p.start.min(self.volume_bytes);
            let end = p.start.saturating_add(p.len).min(self.volume_bytes);
            let mut at = start;
            while at < end {
                let cell = (at / self.cell_bytes) as usize;
                let cell_end = ((cell as u64 + 1) * self.cell_bytes).min(end);
                let n = cell_end - at;
                let slot = &mut self.bytes[cell][p.state as usize];
                *slot = if add {
                    slot.saturating_add(n)
                } else {
                    slot.saturating_sub(n)
                };
                self.touch(cell);
                at = cell_end;
            }
        }
    }

    fn touch(&mut self, cell: usize) {
        if !self.is_dirty[cell] {
            self.is_dirty[cell] = true;
            self.dirty.push(cell as u32);
        }
    }
}

/// The places of a list as those of one file.
#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn as_layout(places: &[(u64, u64)]) -> Layout {
    let extents = places.iter().map(|&(p, len)| Extent { logical: 0, len, physical: Some(p) }).collect();
    Layout { extents, known: true, ..Default::default() }
}

/// The places of a file on the disk: start and length.
fn on_disk(layout: &Layout) -> impl Iterator<Item = (u64, u64)> + '_ {
    layout.on_disk().filter_map(|e| Some((e.physical?, e.len)))
}

/// The places on the disk of `a` that are not places of `b`: start and length.
fn without(a: &Layout, b: &Layout) -> Vec<(u64, u64)> {
    let places = |l: &Layout| {
        let mut p: Vec<(u64, u64)> = l
            .on_disk()
            .filter_map(|e| e.physical.map(|p| (p, p + e.len)))
            .collect();
        p.sort_unstable();
        p
    };
    let (a, b) = (places(a), places(b));
    let mut out = Vec::new();
    let mut from = 0;
    for (mut start, end) in a {
        while from < b.len() && b[from].1 <= start {
            from += 1;
        }
        for &(s, e) in b[from..].iter().take_while(|x| x.0 < end) {
            if s > start {
                out.push((start, s - start));
            }
            start = start.max(e);
        }
        if start < end {
            out.push((start, end - start));
        }
    }
    out
}

/// Set bits in `[from, to)` of a bitmap, least significant bit first.
fn count_ones(bits: &[u8], from: u64, to: u64) -> u64 {
    let mut n = 0u64;
    let mut i = from;
    while i < to && !i.is_multiple_of(8) {
        n += u64::from((bits[(i / 8) as usize] >> (i % 8)) & 1);
        i += 1;
    }
    while i + 64 <= to {
        let at = (i / 8) as usize;
        n += u64::from(u64::from_le_bytes(bits[at..at + 8].try_into().unwrap()).count_ones());
        i += 64;
    }
    while i + 8 <= to {
        n += u64::from(bits[(i / 8) as usize].count_ones());
        i += 8;
    }
    while i < to {
        n += u64::from((bits[(i / 8) as usize] >> (i % 8)) & 1);
        i += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssd_refresh::common::Extent;
    use ssd_refresh::reader::ExtentTiming;

    const MIB: u64 = 1 << 20;

    fn timing(physical: u64, bytes: u64, slow: bool) -> ExtentTiming {
        ExtentTiming {
            physical: Some(physical),
            bytes,
            slow,
            ..Default::default()
        }
    }

    fn layout(places: &[(u64, u64)]) -> Layout {
        Layout {
            known: true,
            extents: places
                .iter()
                .scan(0, |logical, &(physical, len)| {
                    let e = Extent {
                        logical: *logical,
                        len,
                        physical: Some(physical),
                    };
                    *logical += len;
                    Some(e)
                })
                .collect(),
            ..Default::default()
        }
    }

    fn read(map: &mut DiskMap, stage: Stage, round: u8, extents: &[ExtentTiming]) {
        let mut layout = Layout {
            known: true,
            ..Default::default()
        };
        let mut logical = 0;
        let extents: Vec<ExtentTiming> = extents
            .iter()
            .map(|e| {
                layout.extents.push(Extent {
                    logical,
                    len: e.bytes,
                    physical: e.physical,
                });
                logical += e.bytes;
                ExtentTiming {
                    offset: logical - e.bytes,
                    ..e.clone()
                }
            })
            .collect();
        let event = DiskEvent::Read {
            stage,
            extents: &extents,
            layout: &layout,
            cut: false,
        };
        map.event(std::thread::current().id(), round, &event);
    }

    #[test]
    fn a_volume_gets_the_fine_grid_and_a_small_one_fewer_cells() {
        let map = DiskMap::new(1 << 40);
        assert_eq!(map.cells(), CELLS);
        assert_eq!(map.cell_bytes(), (1u64 << 40) / CELLS as u64);
        let small = DiskMap::new(40_000);
        assert_eq!(small.cells(), 10);
        assert!(small.cell_bytes() >= 4000);
        assert_eq!(DiskMap::new(0).cells(), 1);
    }

    #[test]
    fn the_bitmap_marks_the_cells_in_use() {
        // 64 cells of 1 MiB, 4 KiB clusters: 256 clusters a cell.
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        let clusters = 64 * 256;
        let mut bits = vec![0u8; clusters / 8];
        // Cell 0 full, one cluster in cell 5, cell 63 half.
        for b in &mut bits[..32] {
            *b = 0xFF;
        }
        bits[5 * 32 + 3] = 0b0001_0000;
        for b in &mut bits[63 * 32 + 16..] {
            *b = 0xFF;
        }
        map.mark_used(&bits, clusters as u64, 4096);
        let snap = map.snapshot();
        assert_eq!(snap.cells.len(), 64);
        assert_eq!(&snap.cells[..6], "100001");
        assert_eq!(&snap.cells[62..], "01");
        assert_eq!(snap.totals.used, MIB + 4096 + MIB / 2);
    }

    #[test]
    fn counting_bits_is_the_same_at_every_alignment() {
        let bits: Vec<u8> = (0..64u32).map(|i| (i.wrapping_mul(37) ^ 0x5A) as u8).collect();
        let naive = |from: u64, to: u64| {
            (from..to)
                .filter(|&i| (bits[(i / 8) as usize] >> (i % 8)) & 1 == 1)
                .count() as u64
        };
        for from in [0, 1, 7, 8, 9, 63, 64, 65, 100] {
            for to in [from, from + 1, from + 63, from + 64, from + 129, 512] {
                if to <= 512 && from <= to {
                    assert_eq!(count_ones(&bits, from, to), naive(from, to), "{from}..{to}");
                }
            }
        }
    }

    #[test]
    fn reads_colour_the_map_and_only_files_with_a_slow_piece_are_kept() {
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        read(&mut map, Stage::Read, 0, &[timing(0, MIB, false)]);
        read(&mut map, Stage::Read, 0, &[timing(2 * MIB, MIB, false), timing(4 * MIB, MIB, true)]);
        let snap = map.snapshot();
        assert_eq!(&snap.cells[..6], "303040");
        assert_eq!(map.files.len(), 1, "the fast file is not kept");
        assert_eq!(snap.totals.check, MIB);
        assert_eq!(snap.totals.ok, 2 * MIB);
    }

    #[test]
    fn a_recheck_replaces_what_the_file_put_on_the_map_before() {
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        let file = [timing(2 * MIB, MIB, false), timing(4 * MIB, MIB, true)];
        read(&mut map, Stage::Read, 0, &file);
        // Round 1: slow again, then read again at once and fast.
        read(&mut map, Stage::Recheck, 1, &[timing(2 * MIB, MIB, true), timing(4 * MIB, MIB, true)]);
        assert_eq!(&map.snapshot().cells[..6], "005050");
        read(&mut map, Stage::Recheck, 1, &file.clone().map(|mut t| {
            t.slow = false;
            t
        }));
        let snap = map.snapshot();
        assert_eq!(&snap.cells[..6], "003030");
        assert_eq!(snap.totals, Totals { ok: 2 * MIB, ..Default::default() });
        // Round 2 slow in both reads: slow.
        read(&mut map, Stage::Recheck, 2, &[timing(2 * MIB, MIB, false), timing(4 * MIB, MIB, true)]);
        assert_eq!(&map.snapshot().cells[..6], "003050");
        // Round 3, after the wait: fast, but the scan's verdict stands.
        read(&mut map, Stage::Recheck, 3, &file.clone().map(|mut t| {
            t.slow = false;
            t
        }));
        let snap = map.snapshot();
        assert_eq!(&snap.cells[..6], "003050");
        assert_eq!(snap.totals.slow, MIB);
        assert_eq!(snap.totals.ok, MIB);
    }

    #[test]
    fn a_file_written_in_part_is_refreshed_up_to_there() {
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        let mut l = layout(&[(40 * MIB, 10 * MIB), (8 * MIB, 10 * MIB)]);
        l.extents[1].logical = 10 * MIB;
        map.known_in_part(&l, 14 * MIB);
        let t = map.snapshot().totals;
        assert_eq!((t.moved, t.slow), (14 * MIB, 6 * MIB));
        assert_eq!(&map.snapshot().cells[7..19], "066665555550");
        assert_eq!(&map.snapshot().cells[39..51], "066666666660");
    }

    #[test]
    fn a_piece_of_a_large_file_colours_all_it_stands_for() {
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        let l = layout(&[(8 * MIB, 40 * MIB)]);
        let mut extents = [timing(8 * MIB, 4 * MIB, false), timing(44 * MIB, 4 * MIB, true)];
        extents[1].offset = 36 * MIB;
        let event = DiskEvent::Read {
            stage: Stage::Read,
            extents: &extents,
            layout: &l,
            cut: false,
        };
        map.event(std::thread::current().id(), 0, &event);
        let t = map.snapshot().totals;
        assert_eq!((t.ok, t.check), (20 * MIB, 20 * MIB));
        assert_eq!(&map.snapshot().cells[7..10], "033");
        assert_eq!(&map.snapshot().cells[27..29], "34");

        // Cut off after its second piece: slow to its end.
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        extents[1].offset = 16 * MIB;
        let event = DiskEvent::Read {
            stage: Stage::Read,
            extents: &extents,
            layout: &l,
            cut: true,
        };
        map.event(std::thread::current().id(), 0, &event);
        let t = map.snapshot().totals;
        assert_eq!((t.ok, t.check, t.slow), (10 * MIB, 0, 30 * MIB));
    }

    #[test]
    fn a_moved_file_leaves_its_place_and_colours_the_new_one() {
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        map.mark_used(&[0xFF], 8, MIB);
        let me = std::thread::current().id();
        read(&mut map, Stage::Read, 0, &[timing(0, MIB, false)]);
        let slow = ExtentTiming { offset: 0, ..timing(2 * MIB, 4 * MIB, true) };
        let before = layout(&[(2 * MIB, 4 * MIB)]);
        let (extents, cut) = ([slow], true);
        map.event(me, 0, &DiskEvent::Read { stage: Stage::Read, extents: &extents, layout: &before, cut });
        assert_eq!(&map.snapshot().cells[..8], "31555511");
        // A stop left its first MiB behind.
        let after = layout(&[(2 * MIB, MIB), (20 * MIB, 3 * MIB)]);
        map.event(me, 0, &DiskEvent::Moved { before: &before, after: &after });
        let snap = map.snapshot();
        assert_eq!(&snap.cells[..8], "31500011");
        assert_eq!(&snap.cells[19..24], "06660");
        let t = snap.totals;
        assert_eq!((t.ok, t.slow, t.moved, t.used), (MIB, MIB, 3 * MIB, 3 * MIB));
        // Slow in its new place as well.
        read(&mut map, Stage::Refresh, 0, &[timing(20 * MIB, 3 * MIB, true)]);
        assert_eq!(&map.snapshot().cells[19..24], "07770");
        // Without a check before it, a file beside the moved one leaves too:
        // the moved one keeps its colour.
        let mut map = DiskMap::with_cells(64 * MIB, 4);
        map.mark_used(&[0xFF, 0xFF], 16, MIB);
        for (from, to) in [(0, 20), (1, 21)] {
            let (before, after) = (layout(&[(from * MIB, MIB)]), layout(&[(to * MIB, MIB)]));
            map.event(me, 0, &DiskEvent::Moved { before: &before, after: &after });
        }
        let (before, after) = (layout(&[(20 * MIB, MIB)]), layout(&[(22 * MIB, MIB)]));
        map.event(me, 0, &DiskEvent::Moved { before: &before, after: &after });
        let t = map.snapshot().totals;
        assert_eq!((t.moved, t.used), (2 * MIB, 14 * MIB));
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        read(&mut map, Stage::Read, 0, &[timing(0, MIB, false)]);
        // The read before a move says nothing.
        read(&mut map, Stage::Refresh, 0, &[timing(0, MIB, true)]);
        assert_eq!(&map.snapshot().cells[..1], "3");
    }

    #[test]
    fn places_of_one_layout_that_another_does_not_have() {
        let l = |p: &[(u64, u64)]| layout(p);
        assert_eq!(without(&l(&[(0, 10)]), &l(&[])), [(0, 10)]);
        assert_eq!(without(&l(&[(0, 10)]), &l(&[(0, 10)])), []);
        assert_eq!(without(&l(&[(20, 10), (0, 10)]), &l(&[(5, 2), (25, 100)])), [(0, 5), (7, 3), (20, 5)]);
        assert_eq!(without(&l(&[(0, 4), (4, 4)]), &l(&[(2, 4)])), [(0, 2), (6, 2)]);
    }

    #[test]
    fn a_piece_across_cells_is_split_between_them() {
        let mut map = DiskMap::with_cells(8 * MIB, 8);
        read(&mut map, Stage::Read, 0, &[timing(MIB / 2, 2 * MIB, true)]);
        assert_eq!(map.snapshot().cells, "44400000");
        let cell = map.cell_bytes();
        let per_cell: Vec<u64> = map.bytes.iter().map(|b| b[Cell::Check as usize]).collect();
        assert_eq!(per_cell.iter().sum::<u64>(), 2 * MIB);
        assert!(per_cell.iter().all(|&b| b <= cell));
    }

    #[test]
    fn places_past_the_end_and_unknown_places_are_left_out() {
        let mut map = DiskMap::with_cells(4 * MIB, 4);
        read(&mut map, Stage::Read, 0, &[timing(3 * MIB, 4 * MIB, false), timing(9 * MIB, MIB, true)]);
        let none = ExtentTiming {
            physical: None,
            bytes: MIB,
            ..Default::default()
        };
        read(&mut map, Stage::Read, 0, &[none]);
        assert_eq!(map.snapshot().totals.ok, MIB);
        assert_eq!(map.snapshot().totals.check, 0);
    }

    #[test]
    fn the_files_being_read_are_listed_until_their_read_ends() {
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        let me = std::thread::current().id();
        let other = std::thread::spawn(|| std::thread::current().id()).join().unwrap();
        let l = layout(&[(3 * MIB, MIB), (10 * MIB, 2 * MIB)]);
        map.event(me, 0, &DiskEvent::ReadStarted { stage: Stage::Read, layout: &l });
        let l2 = layout(&[(5 * MIB, MIB)]);
        map.event(other, 0, &DiskEvent::ReadStarted { stage: Stage::Read, layout: &l2 });
        assert_eq!(map.snapshot().current, vec![3, 5, 10, 11]);
        read(&mut map, Stage::Read, 0, &[timing(3 * MIB, MIB, false)]);
        assert_eq!(map.take_changes().current, vec![5]);
        map.finish();
        assert!(map.snapshot().current.is_empty());
    }

    #[test]
    fn the_places_written_since_the_last_look_are_listed() {
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        let me = std::thread::current().id();
        let moving = |map: &mut DiskMap, from, to| {
            map.event(me, 0, &DiskEvent::Moving { from: (from * MIB, MIB), to: &[(to * MIB, MIB)] });
        };
        moving(&mut map, 3, 20);
        assert_eq!((map.snapshot().current, map.snapshot().writing), (vec![3], vec![20]));
        map.event(me, 0, &DiskEvent::MovedPart { bytes: MIB });
        moving(&mut map, 4, 21);
        // The first was written between two looks: it is told once.
        let c = map.take_changes();
        assert_eq!((c.current, c.writing), (vec![4], vec![20, 21]));
        assert_eq!(map.take_changes().writing, vec![21]);
        // This one was refused.
        map.event(me, 0, &DiskEvent::FileDone { again: false });
        let c = map.take_changes();
        assert!(c.current.is_empty() && c.writing.is_empty());
        moving(&mut map, 5, 22);
        map.finish();
        assert!(map.snapshot().writing.is_empty());
    }

    #[test]
    fn changes_name_each_cell_once_and_only_when_it_shows_something_else() {
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        read(&mut map, Stage::Read, 0, &[timing(0, MIB, false)]);
        read(&mut map, Stage::Read, 0, &[timing(MIB, MIB / 2, true)]);
        let first = map.take_changes();
        assert_eq!(first.changes, vec![[0, 3], [1, 4]]);
        assert!(map.take_changes().changes.is_empty());
        // More bytes of the same state: nothing to tell.
        read(&mut map, Stage::Read, 0, &[timing(MIB / 2, MIB / 4, false)]);
        assert!(map.take_changes().changes.is_empty());
        // A snapshot given to a window that opens now is what it has.
        read(&mut map, Stage::Read, 0, &[timing(7 * MIB, MIB, false)]);
        let _ = map.snapshot();
        map.snapshot_sent();
        assert!(map.take_changes().changes.is_empty());
    }

    #[test]
    fn what_was_read_is_no_longer_counted_as_not_read_yet() {
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        // The first 4 MiB are in use.
        map.mark_used(&[0b1111], 4, MIB);
        read(&mut map, Stage::Read, 0, &[timing(0, MIB, false)]);
        read(&mut map, Stage::Read, 0, &[timing(MIB, MIB / 2, true)]);
        let t = map.snapshot().totals;
        assert_eq!((t.used, t.ok, t.check), (2 * MIB + MIB / 2, MIB, MIB / 2));
        // Read again, it is still the same bytes.
        read(&mut map, Stage::Recheck, 1, &[timing(MIB, MIB / 2, true)]);
        assert_eq!(map.snapshot().totals.used, 2 * MIB + MIB / 2);
        // Written after the bitmap was taken: nothing goes below zero.
        read(&mut map, Stage::Read, 0, &[timing(10 * MIB, MIB, false)]);
        assert_eq!(map.snapshot().totals.used, 2 * MIB + MIB / 2);
    }

    #[test]
    fn compressed_files_are_shown_apart_where_nothing_was_read() {
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        // The first 4 MiB are in use.
        map.mark_used(&[0b1111], 4, MIB);
        let me = std::thread::current().id();
        let l = layout(&[(0, MIB), (MIB, MIB / 4), (2 * MIB, MIB)]);
        map.event(me, 0, &DiskEvent::Skipped { layout: &l });
        read(&mut map, Stage::Read, 0, &[timing(2 * MIB, MIB / 8, false)]);
        let snap = map.snapshot();
        // All compressed; a quarter of it; beside a read file; not reached.
        assert_eq!(&snap.cells[..5], "21310");
        assert_eq!(snap.totals.skipped, 2 * MIB + MIB / 4);
        assert_eq!(snap.totals.used, MIB - MIB / 4 + MIB);
    }

    #[test]
    fn a_snapshot_names_the_last_changes_it_already_shows() {
        let mut map = DiskMap::with_cells(64 * MIB, 64);
        assert_eq!(map.snapshot().seq, 0);
        read(&mut map, Stage::Read, 0, &[timing(0, MIB, false)]);
        assert_eq!(map.take_changes().seq, 1);
        read(&mut map, Stage::Read, 0, &[timing(MIB, MIB, false)]);
        // Taken now, the snapshot shows cell 1 already; the changes that
        // follow are newer than it.
        let snap = map.snapshot();
        assert_eq!((snap.seq, &snap.cells[..2]), (1, "33"));
        let next = map.take_changes();
        assert_eq!((next.seq, next.changes), (2, vec![[1, 3]]));
    }
}
