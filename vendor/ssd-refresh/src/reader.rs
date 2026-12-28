//! Reads a whole file with several requests in flight and SHA-256 computed in order.
//! Only uncached reads measure the read time of each extent.

use crate::common::{Layout, Priority};
use crate::control::{Control, DiskEvent};
use crate::sys::IoQueue;
use crate::sys::ReadHandle;
use sha2::{Digest, Sha256};
use std::io;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub struct ReadOptions {
    /// Size of each read request in bytes (a multiple of 4096)
    pub chunk: usize,
    /// Read requests in flight per file
    pub qd: usize,
    /// An extent (or a group of small extents, see GROUP_BYTES) slower than this is slow
    /// (MB = 10^6 bytes)
    pub threshold_mbps: f64,
    /// Extra time allowed per extent, so the fixed latency of small reads does not count as slowness
    pub allowance_ms: f64,
    /// Priority of bulk reads (scan step 2) and of moves
    pub io_priority: Priority,
    /// Priority of re-checks and of the before/after reads of refresh. VeryLow is throttled by the
    /// system and gives misleading timings.
    pub measure_priority: Priority,
    /// Own Backup: judge a file by pieces spread over its whole length. `None` = read all of it
    /// and time each extent as one piece, as upstream. A read with a hash reads all of the file
    /// also then, but it times pieces of `Sample::piece` bytes, so that both judge alike.
    pub sample: Option<Sample>,
    /// Own Backup: read only the pieces at these offsets in the file, of those that would be
    /// read; in rising order. For a second read of the slow ones
    /// (`ReadResult::keep_faster_pieces`).
    pub only: Option<Vec<u64>>,
    /// Own Backup: a stop request ends the read with `ErrorKind::Interrupted`. A large slow file
    /// takes an hour.
    pub interrupt: bool,
}

/// Own Backup: which pieces of a file are read. Each continuous part of the file on the disk
/// gets a piece at its start, one at each `every` bytes and one at its end.
///
/// Why: data that was written together is slow together, over far more than `every` bytes, so
/// the pieces find it in a fraction of the time. They also find more: an extent timed as one
/// piece hides 200 slow MB among 10 fast GB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    /// Bytes of one piece, a multiple of 4096 and GROUP_BYTES or more, so that each piece is
    /// judged alone.
    pub piece: u64,
    /// The distance between the starts of two pieces, a multiple of 4096.
    pub every: u64,
    /// Read no more of a file once this many of its pieces are slow, and they took this long
    /// together: it is slow, and a refresh rewrites all of it. The time keeps a short moment
    /// when other programs use the disk from deciding. With `every` = `piece` the file is read to
    /// its end all the same; it is only decided (`ReadResult::cut`).
    pub enough: Option<(u32, Duration)>,
}

impl Sample {
    /// The bytes read of a file of `size` bytes in one part. A file in more parts needs more.
    pub fn bytes(&self, size: u64) -> u64 {
        self.pieces(size).map(|(start, end)| end - start).sum()
    }

    /// The pieces of a part of `len` bytes: start and end of each, from the start of the part.
    /// Each has `piece` bytes or more, but less than two times that; a smaller part is one piece.
    fn pieces(&self, len: u64) -> impl Iterator<Item = (u64, u64)> {
        let (piece, every) = (self.piece, self.every.max(self.piece));
        // The piece at the end of the part starts on a sector. If it meets the one before it,
        // both are one piece.
        let last = len.saturating_sub(piece) / ALIGN * ALIGN;
        let before = last / every;
        let apart = last >= before * every + piece;
        let count = if len == 0 { 0 } else { before + 1 + u64::from(apart) };
        (0..count).map(move |i| match i + 1 == count {
            true if apart => (last, len),
            true => (i * every, len),
            false => (i * every, i * every + piece),
        })
    }
}

impl Default for ReadOptions {
    fn default() -> Self {
        ReadOptions {
            chunk: 1 << 20,
            qd: 4,
            threshold_mbps: 100.0,
            allowance_ms: 2.0,
            io_priority: Priority::VeryLow,
            measure_priority: Priority::Normal,
            sample: None,
            only: None,
            interrupt: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ExtentTiming {
    pub offset: u64,
    pub bytes: u64,
    pub physical: Option<u64>,
    pub secs: f64,
    pub slow: bool,
    /// The time when the timing of this extent began, in Unix milliseconds (system clock)
    pub begin_unix_ms: f64,
}

impl ExtentTiming {
    /// The read time above the limit (bytes at the threshold speed + allowance). Above 0 = slow.
    pub fn excess_secs(&self, opt: &ReadOptions) -> f64 {
        self.secs - limit_secs(self.bytes, opt)
    }
    pub fn mbps(&self) -> f64 {
        if self.secs > 0.0 {
            self.bytes as f64 / 1e6 / self.secs
        } else {
            f64::INFINITY
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ReadResult {
    pub cached: bool,
    pub source: Option<ReadSource>,
    pub disk_bytes: u64,
    /// File bytes read, including holes but excluding alignment padding.
    /// Own Backup: with `ReadOptions::sample`, also those that it left out.
    pub file_bytes: u64,
    pub disk_secs: f64,
    pub short_read: bool,
    pub sha256: Option<[u8; 32]>,
    pub extents: Vec<ExtentTiming>,
    /// Own Backup: enough of it was slow (`Sample::enough`). The rest was not read, unless the
    /// sample leaves nothing out.
    pub cut: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadSource {
    pub id: (u64, u64),
    pub size: u64,
    pub layout: Layout,
}

impl ReadResult {
    pub fn mbps(&self) -> f64 {
        if self.disk_secs > 0.0 {
            self.disk_bytes as f64 / 1e6 / self.disk_secs
        } else {
            0.0
        }
    }
    pub fn is_slow(&self) -> bool {
        self.extents.iter().any(|e| e.slow)
    }
    pub fn slow_bytes(&self) -> u64 {
        // Own Backup: of a sampled file, all that its slow pieces stand for.
        if let Some(source) = self.source.as_ref().filter(|s| s.layout.known) {
            let spans = places(&source.layout, &self.extents, self.cut);
            return spans.iter().filter(|p| p.slow).map(|p| p.bytes).sum();
        }
        self.extents
            .iter()
            .filter(|e| e.slow)
            .map(|e| e.bytes)
            .sum()
    }
    pub fn min_extent_mbps(&self) -> Option<f64> {
        self.extents.iter().map(|e| e.mbps()).reduce(f64::min)
    }
    /// The extent with the most read time above the limit. This extent decides if the file is slow.
    pub fn worst_extent(&self, opt: &ReadOptions) -> Option<&ExtentTiming> {
        self.extents
            .iter()
            .max_by(|a, b| a.excess_secs(opt).total_cmp(&b.excess_secs(opt)))
    }

    /// Keep one whole read: fewer slow extents, then less total excess time.
    pub fn keep_faster(&mut self, other: &ReadResult, opt: &ReadOptions) {
        let same_source =
            self.source.is_some()
                && self.source == other.source
                && self.extents.len() == other.extents.len()
                && self.extents.iter().zip(&other.extents).all(|(a, b)| {
                    (a.offset, a.bytes, a.physical) == (b.offset, b.bytes, b.physical)
                });
        if !same_source {
            *self = other.clone();
            return;
        }
        let score = |r: &ReadResult| {
            group_excess(&r.extents, opt)
                .into_iter()
                .filter(|(_, excess)| *excess > 0.0)
                .fold((0usize, 0.0f64), |(n, sum), (g, excess)| {
                    (n + g.len(), sum + excess)
                })
        };
        let (a, b) = (score(self), score(other));
        let hash = self.sha256;
        let short_read = self.short_read || other.short_read;
        let file_bytes = self.file_bytes.min(other.file_bytes);
        if b.0 < a.0 || (b.0 == a.0 && b.1 < a.1) {
            *self = other.clone();
        }
        self.sha256 = hash;
        self.short_read = short_read;
        self.file_bytes = file_bytes;
        mark_slow(&mut self.extents, opt);
    }

    /// Own Backup: takes over what a second read of some pieces of the same file found: of each
    /// piece the faster time, and the verdict anew.
    pub fn keep_faster_pieces(&mut self, other: &ReadResult, opt: &ReadOptions) {
        let mut again = other.extents.iter().peekable();
        for e in &mut self.extents {
            while again.next_if(|a| a.offset < e.offset).is_some() {}
            if let Some(a) = again.next_if(|a| a.offset == e.offset && a.bytes == e.bytes) {
                if a.secs < e.secs {
                    self.disk_secs += a.secs - e.secs;
                    *e = a.clone();
                }
            }
        }
        mark_slow(&mut self.extents, opt);
    }

    pub fn complete_read(&self, size: u64) -> io::Result<()> {
        // Own Backup: data read from the volume has its own size, not that of the file.
        let size = match &self.source {
            Some(s) if s.layout.on_volume => s.size,
            _ => size,
        };
        if self.short_read || self.file_bytes != size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "The file read did not finish. No measurement is available.",
            ));
        }
        Ok(())
    }
}

/// If `first` is slow, read the file again at once and keep the better whole read.
/// Returns true if the first read was slow.
///
/// Why: when a program opens a file, an antivirus program can scan the file first. After a long
/// scan, the first read of the file can be some ms slower. A second read at once, with the same
/// handle, can avoid this delay. The result must describe one whole read.
pub fn keep_faster_if_slow(
    first: &mut ReadResult,
    opt: &ReadOptions,
    read_again: impl FnOnce() -> io::Result<ReadResult>,
) -> io::Result<bool> {
    if !first.is_slow() {
        return Ok(false);
    }
    let second = read_again()?;
    first.keep_faster(&second, opt);
    Ok(true)
}

/// `read_file`, then `keep_faster_if_slow` with a second read of the same handle.
/// The second read does not calculate the SHA-256. Matching sources keep the first SHA-256.
/// Returns the result and true if the first read was slow.
#[allow(clippy::too_many_arguments)]
pub fn read_file_confirmed(
    q: &mut IoQueue,
    f: &ReadHandle,
    size: u64,
    layout: &Layout,
    measure: bool,
    hash: bool,
    opt: &ReadOptions,
    ctl: &Control,
) -> io::Result<(ReadResult, bool)> {
    let mut res = read_file(q, f, size, layout, measure, hash, opt, ctl)?;
    let first_slow = keep_faster_if_slow(&mut res, opt, || {
        read_file(q, f, size, layout, measure, false, opt, ctl)
    })?;
    Ok((res, first_slow))
}

fn limit_secs(bytes: u64, opt: &ReadOptions) -> f64 {
    bytes as f64 / (opt.threshold_mbps * 1e6) + opt.allowance_ms / 1000.0
}

/// The tool measures extents smaller than this together, in groups of this size or more.
///
/// Why: one read request can wait some ms more than usual (timer, scheduler, antivirus).
/// A small extent needs only one request, so that one delay can make it slow. A file with
/// many small extents gives many chances for such a delay. Slow old data is slow in all of
/// its requests, so a group of these extents is still slow.
const GROUP_BYTES: u64 = 4 << 20;

/// Splits the extents (in file order) into the groups that decide slowness.
/// An extent of GROUP_BYTES or more is alone. Adjacent smaller extents go into one group
/// until the group has GROUP_BYTES or more. A small group at the end joins the small group
/// before it.
fn slow_groups(extents: &[ExtentTiming]) -> Vec<std::ops::Range<usize>> {
    let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
    // Index in `groups` of the last group of small extents, if it is the last group.
    let mut last_small: Option<usize> = None;
    let mut start: Option<usize> = None;
    let mut bytes = 0u64;
    for (i, e) in extents.iter().enumerate() {
        if e.bytes >= GROUP_BYTES {
            if let Some(s) = start.take() {
                groups.push(s..i);
            }
            groups.push(i..i + 1);
            last_small = None;
            bytes = 0;
            continue;
        }
        let s = *start.get_or_insert(i);
        bytes += e.bytes;
        if bytes >= GROUP_BYTES {
            groups.push(s..i + 1);
            last_small = Some(groups.len() - 1);
            start = None;
            bytes = 0;
        }
    }
    if let Some(s) = start {
        match last_small {
            Some(g) if g == groups.len() - 1 => groups[g].end = extents.len(),
            _ => groups.push(s..extents.len()),
        }
    }
    groups
}

/// Each group and its read time above its limit. Above 0 = slow. The limit of a group is the
/// sum of the limits of its extents.
fn group_excess(extents: &[ExtentTiming], opt: &ReadOptions) -> Vec<(std::ops::Range<usize>, f64)> {
    slow_groups(extents)
        .into_iter()
        .map(|g| {
            let excess = extents[g.clone()].iter().map(|e| e.excess_secs(opt)).sum();
            (g, excess)
        })
        .collect()
}

/// Sets `slow` on each extent: true if the group of the extent is slow.
fn mark_slow(extents: &mut [ExtentTiming], opt: &ReadOptions) {
    for (g, excess) in group_excess(extents, opt) {
        for e in &mut extents[g] {
            e.slow = excess > 0.0;
        }
    }
}

const ALIGN: u64 = 4096;

fn align_up(v: u64) -> u64 {
    v.div_ceil(ALIGN) * ALIGN
}

#[derive(Clone, Copy)]
struct Seg {
    offset: u64,
    len: u64,
    /// Index into ReadResult.extents; None = not timed (hole, unwritten)
    extent: Option<usize>,
}

/// Reads the whole file. With layout.known = false the whole file is timed as one piece.
#[allow(clippy::too_many_arguments)]
pub fn read_file(
    q: &mut IoQueue,
    f: &ReadHandle,
    size: u64,
    layout: &Layout,
    measure: bool,
    hash: bool,
    opt: &ReadOptions,
    ctl: &Control,
) -> io::Result<ReadResult> {
    // Cached reads can check data, but cannot measure disk speed.
    let measure = measure && !f.cached;
    // Own Backup: `f` is then the volume, which has no size and no ID of a file. A hash is one
    // of the data on the disk, without the gaps between its places.
    let (id, now) = if layout.on_volume {
        if !measure {
            return Err(io::Error::from(io::ErrorKind::Unsupported));
        }
        ((0, 0), size)
    } else {
        let meta = crate::sys::meta(f)?;
        (meta.id, meta.size)
    };
    let mut res = ReadResult {
        cached: f.cached,
        source: Some(ReadSource {
            id,
            size: now,
            layout: layout.clone(),
        }),
        short_read: now != size,
        ..Default::default()
    };
    let end = align_up(size);
    // Own Backup: a hash needs all of the file, and an unmeasured read is for its data.
    let sample = opt.sample.filter(|_| measure && !hash && layout.known);
    let runs = layout.on_volume.then(|| layout.runs());
    let parts = runs.as_ref().unwrap_or(layout);
    let mut segs = match sample {
        Some(sample) => sample_segments(parts, end, sample, &mut res),
        None => build_segments(parts, end, measure, &mut res),
    };
    if let (true, true, Some(sample)) = (hash, measure, opt.sample) {
        segs = split_segments(&segs, sample.piece, &mut res);
    }
    if let Some(only) = &opt.only {
        let wanted = |offset: u64| only.binary_search(&offset).is_ok();
        segs.retain(|s| s.extent.is_some() && wanted(s.offset));
        res.extents.retain(|e| wanted(e.offset));
        segs.iter_mut().enumerate().for_each(|(i, s)| s.extent = Some(i));
    }
    if sample.is_some() || opt.only.is_some() {
        let inside = |s: &Seg| (s.offset + s.len).min(size) - s.offset.min(size);
        res.file_bytes = size - segs.iter().map(inside).sum::<u64>();
    }
    // Own Backup: the disk map shows where a measured read goes.
    let observed = measure && ctl.wants_disk_events();
    if observed {
        ctl.disk_event(&DiskEvent::ReadStarted {
            stage: ctl.stage(),
            layout,
        });
    }

    let chunk = opt.chunk as u64;
    let mut chunks = Vec::new();
    for s in &segs {
        let mut o = 0;
        while o < s.len {
            chunks.push(Seg {
                offset: s.offset + o,
                len: chunk.min(s.len - o),
                extent: s.extent,
            });
            o += chunk;
        }
    }

    // One pair of clocks: the monotonic clock times the extents, the system clock converts the
    // start of each extent to Unix milliseconds.
    let t0 = Instant::now();
    let t0_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
    let n_ext = res.extents.len();
    let mut first_issue: Vec<Option<Instant>> = vec![None; n_ext];
    let mut last_done: Vec<Option<Instant>> = vec![None; n_ext];
    let mut paused: Vec<Duration> = vec![Duration::ZERO; n_ext];
    let mut hasher = hash.then(Sha256::new);

    let qd = q.slots().min(chunks.len().max(1));
    // completed[slot] = finished, but not yet hashed (hashing goes in file order)
    let mut completed: Vec<Option<(usize, Instant)>> = vec![None; qd];
    let mut next = 0usize;
    let mut done = 0usize;
    let mut inflight = 0usize;
    let mut err: Option<io::Error> = None;
    // Own Backup: see `Sample::enough`.
    let enough = sample.and_then(|s| s.enough);
    let to_the_end = sample.is_some_and(|s| s.every <= s.piece);
    let (mut slow_pieces, mut slow_time) = (0, Duration::ZERO);

    while done < chunks.len() {
        // keep the queue full
        while err.is_none() && next < chunks.len() && next - done < qd {
            if !can_issue(&chunks, next, done) {
                break;
            }
            if opt.interrupt && ctl.stopped() {
                err = Some(io::Error::from(io::ErrorKind::Interrupted));
                break;
            }
            if ctl.is_paused() {
                if inflight > 0 {
                    break; // let requests already sent finish before pausing
                }
                let waited = ctl.wait_while_paused();
                if let Some(e) = chunks[next].extent {
                    if first_issue[e].is_some() {
                        paused[e] += waited;
                    }
                }
            }
            let c = chunks[next];
            let slot = next % qd;
            let now = Instant::now();
            if let Some(e) = c.extent {
                first_issue[e].get_or_insert(now);
            }
            // Own Backup: on the volume, the place of the data itself.
            let from = match c.extent.map(|e| &res.extents[e]) {
                Some(x) if layout.on_volume => x.physical.unwrap_or(0) + (c.offset - x.offset),
                _ => c.offset,
            };
            match q.submit(f, slot, from, align_up(c.len) as usize) {
                Ok(()) => {
                    inflight += 1;
                    next += 1;
                }
                Err(e) => err = Some(e),
            }
        }
        if inflight == 0 {
            break; // failed, and nothing is in flight any more
        }
        // wait for any request to finish
        let (slot, r, ts) = q.wait_any();
        inflight -= 1;
        let n = match r {
            Ok(n) => n,
            Err(e) => {
                // Read failed (for example a bad sector): send nothing more, but the requests in flight still
                // use their buffers, so collect them all before returning.
                err.get_or_insert(e);
                0
            }
        };
        completed[slot] = Some((n, ts));
        // hash finished chunks in file order
        while done < next {
            let slot = done % qd;
            let Some((n, ts)) = completed[slot].take() else {
                break;
            };
            let c = chunks[done];
            if let Some(e) = c.extent {
                last_done[e] = Some(last_done[e].map_or(ts, |t| t.max(ts)));
                res.disk_bytes += (n as u64).min(c.len);
                if observed {
                    ctl.disk_event(&DiskEvent::Arrived {
                        bytes: (n as u64).min(c.len),
                    });
                }
            }
            if c.offset < size {
                let want = c.len.min(size - c.offset);
                res.file_bytes += (n as u64).min(want);
                if (n as u64) < want {
                    res.short_read = true;
                }
                if let Some(h) = hasher.as_mut() {
                    let data = &q.buf(slot)[..(n as u64).min(want) as usize];
                    if layout.on_volume {
                        hash_places(h, data, c.offset, layout);
                    } else {
                        h.update(data);
                    }
                }
            }
            done += 1;
        }
        if err.is_some() && inflight == 0 {
            break;
        }
        // An extent ends before the next one starts, so here one is complete.
        if let (Some((pieces, time)), true) = (enough, !res.cut && done == next && next < chunks.len()) {
            let e = chunks[done - 1].extent;
            if let Some(e) = e.filter(|_| e != chunks[next].extent) {
                let (Some(begin), Some(end)) = (first_issue[e], last_done[e]) else {
                    continue;
                };
                let took = extent_duration(begin, end, paused[e]);
                let bytes = res.extents[e].bytes;
                if bytes >= GROUP_BYTES && took.as_secs_f64() > limit_secs(bytes, opt) {
                    slow_pieces += 1;
                    slow_time += took;
                }
                if slow_pieces >= pieces && slow_time >= time {
                    res.cut = true;
                    if to_the_end {
                        continue;
                    }
                    res.extents.truncate(e + 1);
                    if !res.short_read {
                        res.file_bytes = size;
                    }
                    break;
                }
            }
        }
    }
    if let Some(e) = err {
        return Err(e);
    }

    // Extents do not overlap in the queue. Each time uses only its own requests.
    for (i, e) in res.extents.iter_mut().enumerate() {
        let (Some(fi), Some(ld)) = (first_issue[i], last_done[i]) else {
            continue;
        };
        let begin = fi;
        e.begin_unix_ms = t0_unix_ms + begin.saturating_duration_since(t0).as_secs_f64() * 1000.0;
        e.secs = extent_duration(begin, ld, paused[i]).as_secs_f64();
        res.disk_secs += e.secs;
    }
    if measure {
        mark_slow(&mut res.extents, opt);
        // Own Backup: each timed piece with its place on the volume and its verdict.
        // A second read of some pieces is told by who puts it together with the first.
        if ctl.wants_disk_events() && opt.only.is_none() {
            ctl.disk_event(&DiskEvent::Read {
                stage: ctl.stage(),
                extents: &res.extents,
                layout,
                cut: res.cut,
            });
        }
    }
    res.sha256 = hasher.map(|h| h.finalize().into());
    Ok(res)
}

fn can_issue(chunks: &[Seg], next: usize, done: usize) -> bool {
    // Finish the current extent before the next extent starts.
    // Keep parallel requests inside one extent to give each extent its own time.
    next == done || chunks[next].extent == chunks[done].extent
}

fn extent_duration(begin: Instant, end: Instant, paused: Duration) -> Duration {
    end.saturating_duration_since(begin)
        .saturating_sub(paused)
        .max(Duration::from_nanos(1))
}

fn build_segments(layout: &Layout, end: u64, measure: bool, res: &mut ReadResult) -> Vec<Seg> {
    let mut segs = Vec::new();
    if !layout.known {
        let extent = measure.then(|| {
            res.extents.push(ExtentTiming {
                offset: 0,
                bytes: end,
                ..Default::default()
            });
            0
        });
        if end > 0 {
            segs.push(Seg {
                offset: 0,
                len: end,
                extent,
            });
        }
        return segs;
    }
    let mut pos = 0;
    for x in &layout.extents {
        let a = x.logical;
        let b = (x.logical + x.len).min(end);
        if b <= a || a >= end || a < pos {
            continue;
        }
        if a > pos {
            segs.push(Seg {
                offset: pos,
                len: a - pos,
                extent: None,
            }); // hole
        }
        let extent = (x.physical.is_some() && measure).then(|| {
            res.extents.push(ExtentTiming {
                offset: a,
                bytes: b - a,
                physical: x.physical,
                ..Default::default()
            });
            res.extents.len() - 1
        });
        segs.push(Seg {
            offset: a,
            len: b - a,
            extent,
        });
        pos = b;
    }
    if pos < end {
        segs.push(Seg {
            offset: pos,
            len: end - pos,
            extent: None,
        });
    }
    segs
}

/// Own Backup: a place on the disk and the verdict on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub physical: u64,
    pub bytes: u64,
    pub slow: bool,
}

/// Own Backup: what the timed `pieces` of a file stand for on the disk: themselves, and of the
/// data between two pieces that was not read, the nearer half each. `cut`: the last piece also
/// for all behind it.
pub fn places(layout: &Layout, pieces: &[ExtentTiming], cut: bool) -> Vec<Place> {
    let end = |p: &ExtentTiming| p.offset + p.bytes;
    let mut places = Vec::new();
    let mut from = pieces.first().map_or(0, |p| p.offset);
    let mut at = 0;
    for (i, piece) in pieces.iter().enumerate() {
        let last = if cut { u64::MAX } else { end(piece) };
        let to = pieces.get(i + 1).map_or(last, |next| {
            let gap = next.offset.saturating_sub(end(piece));
            end(piece) + gap / 2 / ALIGN * ALIGN
        });
        while let Some(x) = layout.extents.get(at) {
            let (a, b) = (from.max(x.logical), to.min(x.logical + x.len));
            if let (Some(physical), true) = (x.physical, a < b) {
                places.push(Place {
                    physical: physical + (a - x.logical),
                    bytes: b - a,
                    slow: piece.slow,
                });
            }
            if x.logical + x.len > to {
                break; // the next piece stands for the rest of this extent
            }
            at += 1;
        }
        from = to;
    }
    places
}

/// Own Backup: the pieces that `sample` reads. Extents smaller than a piece that follow each
/// other in the file count as one part. Holes are not read.
fn sample_segments(layout: &Layout, end: u64, sample: Sample, res: &mut ReadResult) -> Vec<Seg> {
    // Each part: its extents as (offset in the file, length, place on the disk).
    let mut parts: Vec<Vec<(u64, u64, u64)>> = Vec::new();
    let mut open = false;
    let mut pos = 0;
    for x in &layout.extents {
        let (a, b) = (x.logical, (x.logical + x.len).min(end));
        if b <= a || a < pos {
            continue;
        }
        pos = b;
        let Some(physical) = x.physical else { continue };
        let small = b - a < sample.piece;
        if small && open {
            parts.last_mut().unwrap().push((a, b - a, physical));
        } else {
            parts.push(vec![(a, b - a, physical)]);
        }
        open = small;
    }
    let mut segs = Vec::new();
    for part in parts {
        let len = part.iter().map(|x| x.1).sum();
        // Both lists rise: each piece goes on where the one before it ended.
        let (mut at, mut from) = (0, 0u64);
        for (start, stop) in sample.pieces(len) {
            while at < part.len() && from < stop {
                let (offset, len, physical) = part[at];
                let (a, b) = (start.max(from), stop.min(from + len));
                if a < b {
                    segs.push(Seg {
                        offset: offset + (a - from),
                        len: b - a,
                        extent: Some(res.extents.len()),
                    });
                    res.extents.push(ExtentTiming {
                        offset: offset + (a - from),
                        bytes: b - a,
                        physical: Some(physical + (a - from)),
                        ..Default::default()
                    });
                }
                if from + len > stop {
                    break; // the next piece may begin in this extent
                }
                from += len;
                at += 1;
            }
        }
    }
    segs
}

/// Own Backup: all of `segs`, each timed one in pieces of `piece` bytes, timed alone.
fn split_segments(segs: &[Seg], piece: u64, res: &mut ReadResult) -> Vec<Seg> {
    let pieces = Sample {
        piece,
        every: piece,
        enough: None,
    };
    let whole = std::mem::take(&mut res.extents);
    let mut out = Vec::new();
    for s in segs {
        let Some(e) = s.extent else {
            out.push(*s);
            continue;
        };
        for (start, end) in pieces.pieces(s.len) {
            out.push(Seg {
                offset: s.offset + start,
                len: end - start,
                extent: Some(res.extents.len()),
            });
            res.extents.push(ExtentTiming {
                offset: s.offset + start,
                bytes: end - start,
                physical: whole[e].physical.map(|p| p + start),
                ..Default::default()
            });
        }
    }
    out
}

/// Own Backup: hashes of `data`, which starts at `from` in the row of `Layout::of_volume`, what
/// belongs to the file, and not the gaps.
fn hash_places(h: &mut Sha256, data: &[u8], from: u64, layout: &Layout) {
    let to = from + data.len() as u64;
    let first = layout.extents.partition_point(|x| x.logical + x.len <= from);
    for x in layout.extents[first..].iter().take_while(|x| x.logical < to) {
        let (a, b) = (x.logical.max(from), (x.logical + x.len).min(to));
        h.update(&data[(a - from) as usize..(b - from) as usize]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;
    const SAMPLE: Sample = Sample {
        piece: 4 * MIB,
        every: 32 * MIB,
        enough: None,
    };

    /// A layout of extents of these lengths, each 1 GiB further on the disk; `false` = a hole.
    fn extents(lengths: &[(u64, bool)]) -> Layout {
        let mut logical = 0;
        Layout {
            known: true,
            extents: lengths
                .iter()
                .enumerate()
                .map(|(i, &(len, data))| {
                    let x = crate::common::Extent {
                        logical,
                        len,
                        physical: data.then_some((i as u64 + 1) << 30),
                    };
                    logical += len;
                    x
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_sample_has_the_start_the_end_and_a_piece_at_each_distance() {
        let mib = |len: u64| -> Vec<(u64, u64)> {
            let pieces = SAMPLE.pieces(len * MIB);
            pieces.map(|(a, b)| (a / MIB, b / MIB)).collect()
        };
        assert_eq!(mib(4), [(0, 4)]);
        assert_eq!(mib(6), [(0, 6)]);
        assert_eq!(mib(8), [(0, 4), (4, 8)]);
        assert_eq!(mib(20), [(0, 4), (16, 20)]);
        assert_eq!(mib(35), [(0, 4), (31, 35)]);
        assert_eq!(mib(36), [(0, 4), (32, 36)]);
        assert_eq!(mib(39), [(0, 4), (32, 39)]);
        assert_eq!(mib(100), [(0, 4), (32, 36), (64, 68), (96, 100)]);
        assert_eq!(mib(110), [(0, 4), (32, 36), (64, 68), (96, 100), (106, 110)]);
        assert_eq!(SAMPLE.pieces(100).collect::<Vec<_>>(), [(0, 100)]);
        assert_eq!(SAMPLE.pieces(0).count(), 0);
        assert_eq!(SAMPLE.bytes(1 << 30), 33 * 4 * MIB);
        assert_eq!(SAMPLE.bytes(5000), 5000);
        // An end that is not on a sector boundary: the last piece starts on one.
        let last = SAMPLE.pieces(20 * MIB + 100).last().unwrap();
        assert_eq!(last, (16 * MIB, 20 * MIB + 100));
    }

    #[test]
    fn sampled_pieces_are_whole_places_on_the_disk() {
        let mut res = ReadResult::default();
        // A large extent, a hole, three small ones in a row, a large one.
        let layout = extents(&[
            (40 * MIB, true),
            (10 * MIB, false),
            (3 * MIB, true),
            (2 * MIB, true),
            (3 * MIB, true),
            (5 * MIB, true),
        ]);
        let segs = sample_segments(&layout, 63 * MIB, SAMPLE, &mut res);
        let got: Vec<(u64, u64, u64)> = res
            .extents
            .iter()
            .map(|e| {
                let place = e.physical.unwrap();
                (e.offset / MIB, e.bytes / MIB, (place >> 30) * 1000 + (place % (1 << 30)) / MIB)
            })
            .collect();
        assert_eq!(
            got,
            [
                (0, 4, 1000),
                (32, 4, 1032),
                (36, 4, 1036),
                // The row of small ones: its first and its last 4 MiB.
                (50, 3, 3000),
                (53, 1, 4000),
                (54, 1, 4001),
                (55, 3, 5000),
                (58, 5, 6000),
            ]
        );
        assert_eq!(segs.len(), res.extents.len());
        assert!(segs.windows(2).all(|w| w[0].offset + w[0].len <= w[1].offset));

        // The pieces stand for all of the file on the disk, each for what is near it.
        res.extents[1].slow = true;
        let got: Vec<(u64, u64, bool)> = places(&layout, &res.extents, false)
            .iter()
            .map(|p| {
                let at = (p.physical >> 30) * 1000 + (p.physical % (1 << 30)) / MIB;
                (at, p.bytes / MIB, p.slow)
            })
            .collect();
        assert_eq!(
            got,
            [
                (1000, 18, false),
                (1018, 18, true),
                (1036, 4, false),
                (3000, 3, false),
                (4000, 1, false),
                (4001, 1, false),
                (5000, 3, false),
                (6000, 5, false),
            ]
        );
        res.source = Some(ReadSource {
            id: (0, 0),
            size: 63 * MIB,
            layout,
        });
        assert_eq!(res.slow_bytes(), 18 * MIB);
    }

    #[test]
    fn a_file_slow_enough_is_read_no_further() {
        let path = std::env::temp_dir().join(format!("ssd-reader-cut-{}.dat", std::process::id()));
        let size = 100 * MIB;
        std::fs::File::create(&path).unwrap().set_len(size).unwrap();
        let mut file = crate::sys::open_direct(&path).unwrap();
        file.cached = false;
        // No disk is this fast: every piece is slow.
        let opt = |enough| ReadOptions {
            threshold_mbps: 1e9,
            allowance_ms: 0.0,
            sample: Some(Sample { enough, ..SAMPLE }),
            ..Default::default()
        };
        let mut queue = IoQueue::new(4, 1 << 20);
        let layout = extents(&[(size, true)]);
        let ctl = Control::new(None);
        let read = |queue: &mut IoQueue, opt: &ReadOptions| {
            read_file(queue, &file, size, &layout, true, false, opt, &ctl).unwrap()
        };
        let res = read(&mut queue, &opt(Some((2, Duration::ZERO))));
        assert_eq!((res.cut, res.extents.len(), res.disk_bytes), (true, 2, 8 * MIB));
        res.complete_read(size).unwrap();
        assert!(res.is_slow());
        assert_eq!(res.slow_bytes(), size, "the rest of the file counts too");
        // Slow, but not for long: all pieces are read.
        let res = read(&mut queue, &opt(Some((2, Duration::from_secs(3600)))));
        assert_eq!((res.cut, res.extents.len()), (false, 4));
        // Nothing is left out: decided as early, but read to the end.
        let mut whole = opt(Some((2, Duration::ZERO)));
        whole.sample = whole.sample.map(|s| Sample { every: s.piece, ..s });
        let all = read(&mut queue, &whole);
        assert_eq!((all.cut, all.extents.len(), all.disk_bytes), (true, 25, size));
        all.complete_read(size).unwrap();
        assert_eq!(all.slow_bytes(), size);
        // Only some of its pieces, in rising order.
        whole.only = Some(vec![8 * MIB, 40 * MIB]);
        let two = read(&mut queue, &whole);
        assert_eq!((two.extents.len(), two.disk_bytes), (2, 8 * MIB));

        // With a hash all is read, and the pieces are timed alone.
        let hashed = {
            let opt = opt(Some((2, Duration::ZERO)));
            read_file(&mut queue, &file, size, &layout, true, true, &opt, &ctl).unwrap()
        };
        assert_eq!((hashed.cut, hashed.extents.len()), (false, 25));
        assert_eq!((hashed.disk_bytes, hashed.file_bytes), (size, size));
        let zeroes: [u8; 32] = Sha256::digest(vec![0u8; size as usize]).into();
        assert_eq!(hashed.sha256, Some(zeroes));
        let stop = Control::new(None);
        stop.request_stop();
        let stopping = ReadOptions {
            interrupt: true,
            ..opt(None)
        };
        let e = read_file(&mut queue, &file, size, &layout, true, true, &stopping, &stop);
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::Interrupted);

        // The second read of two of them, and what is kept of both.
        let mut first = res;
        let two = ReadOptions {
            only: Some(vec![32 * MIB, 96 * MIB]),
            ..opt(None)
        };
        let again = read(&mut queue, &two);
        again.complete_read(size).unwrap();
        let offsets: Vec<u64> = again.extents.iter().map(|e| e.offset / MIB).collect();
        assert_eq!((offsets, again.disk_bytes), (vec![32, 96], 8 * MIB));
        for (e, secs) in first.extents.iter_mut().zip([0.01, 9.0, 0.01, 9.0]) {
            e.secs = secs;
        }
        let mut again = again;
        again.extents[0].secs = 0.01;
        again.extents[1].secs = 10.0;
        first.keep_faster_pieces(&again, &ReadOptions::default());
        let slow: Vec<bool> = first.extents.iter().map(|e| e.slow).collect();
        assert_eq!(slow, [false, false, false, true]);
        assert_eq!(first.extents[3].secs, 9.0);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_compressed_file_is_read_at_its_places_on_the_volume() {
        // Units of 64 KiB: the second right after the first, the third after a gap, the fourth
        // elsewhere.
        const KIB: u64 = 1024;
        let unit = |i: u64, data: u64, physical: u64| {
            [
                crate::common::Extent {
                    logical: i * 64 * KIB,
                    len: data,
                    physical: Some(physical),
                },
                crate::common::Extent {
                    logical: i * 64 * KIB + data,
                    len: 64 * KIB - data,
                    physical: None,
                },
            ]
        };
        let file = Layout {
            known: true,
            compressed: true,
            extents: [
                unit(0, 32 * KIB, 100 * KIB),
                unit(1, 12 * KIB, 132 * KIB),
                unit(2, 4 * KIB, 160 * KIB),
                unit(3, 8 * KIB, 40 * KIB),
            ]
            .concat(),
            ..Default::default()
        };
        let (layout, size) = file.of_volume();
        assert_eq!(size, 72 * KIB);
        let row = |l: &Layout| -> Vec<(u64, u64, u64)> {
            let kib = |x: &crate::common::Extent| {
                (x.logical / KIB, x.len / KIB, x.physical.unwrap() / KIB)
            };
            l.extents.iter().map(kib).collect()
        };
        assert_eq!(
            row(&layout),
            [(0, 32, 100), (32, 12, 132), (60, 4, 160), (64, 8, 40)]
        );
        assert_eq!(row(&layout.runs()), [(0, 64, 100), (64, 8, 40)]);
        assert_eq!(Layout::default().of_volume().1, 0);

        // A file stands for the volume: shorter than the places, so a read elsewhere is seen.
        let path = std::env::temp_dir().join(format!("ssd-reader-vol-{}.dat", std::process::id()));
        let disk: Vec<u8> = (0..164 * KIB).map(|i| (i / 4096) as u8).collect();
        std::fs::write(&path, &disk).unwrap();
        let mut volume = crate::sys::open_direct(&path).unwrap();
        volume.cached = false;
        let opt = ReadOptions {
            chunk: 4096,
            qd: 2,
            ..Default::default()
        };
        let mut queue = IoQueue::new(opt.qd, opt.chunk);
        let ctl = Control::new(None);
        let mut read = |layout: &Layout, measure: bool, hash: bool| {
            read_file(&mut queue, &volume, size, layout, measure, hash, &opt, &ctl)
        };
        let res = read(&layout, true, false).unwrap();
        assert_eq!((res.disk_bytes, res.extents.len()), (size, 2));
        // The caller knows the size of the file, not of its data.
        res.complete_read(256 * KIB).unwrap();
        // The gap is read, but it is no place of the file.
        let on_map: u64 = places(&layout, &res.extents, false).iter().map(|p| p.bytes).sum();
        assert_eq!(on_map, 56 * KIB);
        let mut past = layout.clone();
        past.extents[3].physical = Some(160 * KIB);
        assert!(read(&past, true, false).unwrap().complete_read(256 * KIB).is_err());
        // The hash is of the data in the order of the file, wherever it lies.
        let hashed = read(&layout, true, true).unwrap();
        let mut h = Sha256::new();
        for (from, len) in [(100, 32), (132, 12), (160, 4), (40, 8)] {
            h.update(&disk[(from * KIB) as usize..((from + len) * KIB) as usize]);
        }
        assert_eq!(hashed.sha256, Some(h.finalize().into()));
        assert!(read(&layout, false, false).is_err(), "only a measured read");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_sampled_read_is_complete_and_a_hash_reads_all() {
        use std::io::Write;
        let path =
            std::env::temp_dir().join(format!("ssd-reader-sample-{}.dat", std::process::id()));
        let size = 300_000u64;
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&vec![7; size as usize])
            .unwrap();
        let opt = ReadOptions {
            chunk: 4096,
            qd: 2,
            sample: Some(Sample {
                piece: 8192,
                every: 65536,
                enough: None,
            }),
            ..Default::default()
        };
        let mut file = crate::sys::open_direct(&path).unwrap();
        file.cached = false;
        let mut queue = IoQueue::new(opt.qd, opt.chunk);
        let layout = extents(&[(align_up(size), true)]);
        let ctl = Control::new(None);
        let mut read = |hash: bool, size: u64| {
            read_file(&mut queue, &file, size, &layout, true, hash, &opt, &ctl).unwrap()
        };
        let res = read(false, size);
        // 0, 64, 128, 192, 256 KiB and the end, which the file fills in part.
        assert_eq!(res.extents.len(), 6);
        assert_eq!(res.disk_bytes, 5 * 8192 + size - 294_912);
        res.complete_read(size).unwrap();
        // The file changed its size under the scan: not complete.
        assert!(read(false, size + 5000).complete_read(size + 5000).is_err());
        let whole = read(true, size);
        assert_eq!((whole.extents.len(), whole.disk_bytes), (37, size));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cached_reads_hash_data_without_disk_measurements() {
        use std::io::Write;
        let path =
            std::env::temp_dir().join(format!("ssd-reader-cached-{}.dat", std::process::id()));
        let bytes = vec![7; 8192];
        let mut writer = std::fs::File::create(&path).unwrap();
        writer.write_all(&bytes).unwrap();
        drop(writer);
        // Use the platform's normal queue handle, then inject a failed cache bypass.
        let mut file = crate::sys::open_direct(&path).unwrap();
        file.cached = true;
        let opt = ReadOptions {
            chunk: 4096,
            qd: 2,
            ..Default::default()
        };
        let mut queue = IoQueue::new(opt.qd, opt.chunk);
        let (res, repeated) = read_file_confirmed(
            &mut queue,
            &file,
            bytes.len() as u64,
            &Layout {
                known: false,
                ..Default::default()
            },
            true,
            true,
            &opt,
            &Control::new(None),
        )
        .unwrap();
        assert!(res.cached);
        assert!(!res.is_slow());
        assert!(!repeated);
        assert_eq!(res.disk_bytes, 0);
        assert_eq!(res.disk_secs, 0.0);
        assert_eq!(res.mbps(), 0.0);
        assert_eq!(res.min_extent_mbps(), None);
        assert!(res.extents.is_empty());
        assert_eq!(res.file_bytes, bytes.len() as u64);
        assert_eq!(res.sha256, Some(Sha256::digest(&bytes).into()));
        drop(file);
        drop(queue);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn measured_reads_tell_the_disk_observer_where_they_read() {
        use crate::common::Extent;
        use crate::control::DiskEvent;
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        let path = std::env::temp_dir().join(format!(
            "ssd-reader-observer-{}.dat",
            std::process::id()
        ));
        let bytes = vec![3u8; 12288];
        let mut writer = std::fs::File::create(&path).unwrap();
        writer.write_all(&bytes).unwrap();
        writer.sync_all().unwrap();
        drop(writer);
        let layout = Layout {
            known: true,
            extents: vec![
                Extent {
                    logical: 0,
                    len: 8192,
                    physical: Some(1 << 20),
                },
                Extent {
                    logical: 8192,
                    len: 4096,
                    physical: Some(5 << 20),
                },
            ],
            ..Default::default()
        };
        let opt = ReadOptions {
            chunk: 4096,
            qd: 2,
            ..Default::default()
        };
        type Places = Vec<(Option<u64>, u64)>;
        for cached in [false, true] {
            let ctl = Control::new(None);
            let seen: Arc<Mutex<Vec<(String, Places)>>> = Arc::default();
            let sink = seen.clone();
            ctl.set_disk_observer(Arc::new(move |e| {
                let entry = match e {
                    DiskEvent::ReadStarted { stage, layout } => (
                        format!("start {}", stage.as_str()),
                        layout.extents.iter().map(|x| (x.physical, x.len)).collect(),
                    ),
                    DiskEvent::Read { stage, extents, .. } => (
                        format!("read {}", stage.as_str()),
                        extents.iter().map(|x| (x.physical, x.bytes)).collect(),
                    ),
                    DiskEvent::Arrived { bytes } => ("arrived".into(), vec![(None, *bytes)]),
                    _ => ("other".into(), vec![]),
                };
                sink.lock().unwrap().push(entry);
            }));
            ctl.set_stage(crate::control::Stage::Read);
            let mut file = crate::sys::open_direct(&path).unwrap();
            file.cached |= cached;
            let mut queue = IoQueue::new(opt.qd, opt.chunk);
            let res = read_file(
                &mut queue,
                &file,
                bytes.len() as u64,
                &layout,
                true,
                false,
                &opt,
                &ctl,
            )
            .unwrap();
            let seen = seen.lock().unwrap().clone();
            if file.cached {
                // An unmeasured read says nothing about places on the disk.
                assert!(seen.is_empty(), "{seen:?}");
                continue;
            }
            let places = vec![(Some(1 << 20), 8192), (Some(5 << 20), 4096)];
            // Every byte is reported once as it arrives, in pieces of any size.
            let arrived = seen.iter().filter(|e| e.0 == "arrived");
            assert_eq!(arrived.map(|e| e.1[0].1).sum::<u64>(), 12288);
            let seen: Vec<_> = seen.into_iter().filter(|e| e.0 != "arrived").collect();
            assert_eq!(
                seen,
                vec![
                    ("start read".to_string(), places.clone()),
                    ("read read".to_string(), places)
                ]
            );
            assert_eq!(res.extents.len(), 2);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn file_byte_count_includes_holes_without_alignment_padding() {
        use crate::common::Extent;
        use std::io::Write;
        for physical in [None, Some(0)] {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "ssd-reader-count-{}-{stamp}.dat",
                std::process::id()
            ));
            let bytes = vec![0u8; 8193];
            let mut writer = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&path)
                .unwrap();
            writer.write_all(&bytes).unwrap();
            writer.sync_all().unwrap();
            drop(writer);
            let file = crate::sys::open_direct(&path).unwrap();
            let options = ReadOptions {
                chunk: 4096,
                qd: 2,
                ..Default::default()
            };
            let mut queue = IoQueue::new(options.qd, options.chunk);
            let layout = Layout {
                known: true,
                extents: vec![Extent {
                    logical: 0,
                    len: 12288,
                    physical,
                }],
                ..Default::default()
            };
            let result = read_file(
                &mut queue,
                &file,
                bytes.len() as u64,
                &layout,
                true,
                true,
                &options,
                &Control::new(None),
            )
            .unwrap();
            assert_eq!(result.file_bytes, 8193);
            assert_eq!(result.sha256, Some(Sha256::digest(&bytes).into()));
            assert!(!result.short_read);
            if physical.is_none() {
                assert_eq!(result.disk_bytes, 0);
            }
            drop(file);
            drop(queue);
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn a_second_short_read_cannot_hide_behind_faster_timings() {
        let mut first = ReadResult {
            source: result(&[]).source,
            file_bytes: 8193,
            ..Default::default()
        };
        let second = ReadResult {
            source: first.source.clone(),
            file_bytes: 4096,
            short_read: true,
            ..Default::default()
        };
        first.keep_faster(&second, &ReadOptions::default());
        assert!(first.short_read);
        assert_eq!(first.file_bytes, 4096);
    }

    fn ext(bytes: u64, secs: f64) -> ExtentTiming {
        ExtentTiming {
            bytes,
            secs,
            ..Default::default()
        }
    }

    #[test]
    fn worst_extent_is_the_one_most_above_the_limit() {
        let opt = ReadOptions::default(); // 100 MB/s, 2 ms
        let res = ReadResult {
            extents: vec![
                // 4 KB in 2.5 ms: 1.6 MB/s (lowest MB/s), but only 0.46 ms above the limit
                ext(4096, 0.0025),
                // 10 MB in 110 ms: 91 MB/s, 8 ms above the limit (100 ms + 2 ms)
                ext(10_000_000, 0.110),
                // 1 MB in 5 ms: fast
                ext(1_000_000, 0.005),
            ],
            ..Default::default()
        };
        let w = res.worst_extent(&opt).unwrap();
        assert_eq!(w.bytes, 10_000_000);
        assert!((w.excess_secs(&opt) - 0.008).abs() < 1e-9);
        assert!(res.extents[0].excess_secs(&opt) > 0.0);
        assert!(res.extents[2].excess_secs(&opt) < 0.0);
        assert!(ReadResult::default().worst_extent(&opt).is_none());
    }

    /// Extents of 5 MB: more than GROUP_BYTES, thus the tool measures each extent alone.
    const BIG: u64 = 5_000_000;
    /// 5 MB at 100 MB/s takes 40 ms more than 1 MB. With this extra time, each value in
    /// `secs` has the excess time of a 1 MB extent (limit 12 ms).
    const PAD: f64 = 0.040;

    fn result(secs: &[f64]) -> ReadResult {
        let opt = ReadOptions::default();
        let extents: Vec<ExtentTiming> = secs
            .iter()
            .map(|&s| {
                let e = ext(BIG, s + PAD);
                ExtentTiming {
                    slow: e.excess_secs(&opt) > 0.0,
                    ..e
                }
            })
            .collect();
        ReadResult {
            source: Some(ReadSource {
                id: (1, 2),
                size: BIG * secs.len() as u64,
                layout: Layout::default(),
            }),
            disk_bytes: BIG * secs.len() as u64,
            disk_secs: extents.iter().map(|e| e.secs).sum(),
            extents,
            ..Default::default()
        }
    }

    #[test]
    fn a_file_slow_only_in_the_first_read_is_not_slow() {
        let opt = ReadOptions::default(); // excess as for 1 MB: limit 12 ms
                                          // The first extent has 8 ms more in the first read only, as after an antivirus scan.
        let mut first = result(&[0.018, 0.005]);
        assert!(first.is_slow());
        let was_slow =
            keep_faster_if_slow(&mut first, &opt, || Ok(result(&[0.006, 0.005]))).unwrap();
        assert!(was_slow);
        assert!(!first.is_slow());
        assert!((first.disk_secs - (0.011 + 2.0 * PAD)).abs() < 1e-9);
    }

    #[test]
    fn a_file_slow_in_both_reads_stays_slow() {
        let opt = ReadOptions::default();
        let mut first = result(&[0.018, 0.005]);
        let was_slow =
            keep_faster_if_slow(&mut first, &opt, || Ok(result(&[0.020, 0.004]))).unwrap();
        assert!(was_slow);
        assert!(first.is_slow());
        assert!(first.extents[0].slow && !first.extents[1].slow);
    }

    #[test]
    fn a_fast_file_is_read_one_time_only() {
        let opt = ReadOptions::default();
        let mut first = result(&[0.005]);
        let was_slow = keep_faster_if_slow(&mut first, &opt, || -> io::Result<ReadResult> {
            panic!("no second read for a fast file")
        })
        .unwrap();
        assert!(!was_slow);
        assert!(!first.is_slow());
    }

    #[test]
    fn alternating_slow_extents_keep_one_real_read() {
        let mut first = result(&[0.020, 0.004]);
        first.sha256 = Some([7; 32]);
        first.extents[0].begin_unix_ms = 100.0;
        let second = result(&[0.003, 0.019]);
        first.keep_faster(&second, &ReadOptions::default());
        assert!(first.is_slow());
        assert_eq!(first.extents[0].secs, second.extents[0].secs);
        assert_eq!(first.extents[1].secs, second.extents[1].secs);
        assert_eq!(first.disk_secs, second.disk_secs);
        assert_eq!(first.extents[0].begin_unix_ms, 0.0);
        assert_eq!(first.sha256, Some([7; 32]));
    }

    #[test]
    fn fewer_slow_extents_win_before_excess_time() {
        let mut first = result(&[0.013, 0.013]);
        let second = result(&[0.100, 0.005]);
        first.keep_faster(&second, &ReadOptions::default());
        assert_eq!(first.extents.iter().filter(|e| e.slow).count(), 1);
        assert_eq!(first.disk_secs, second.disk_secs);
    }

    #[test]
    fn comparison_uses_current_limits_for_both_reads() {
        let mut first = result(&[0.015, 0.030]);
        // Scan step 2 gives each extent more extra time than step 3.
        first.extents[0].slow = false;
        let second = result(&[0.014, 0.020]);
        first.keep_faster(&second, &ReadOptions::default());
        assert_eq!(first.disk_secs, second.disk_secs);
        assert!(first.extents.iter().all(|e| e.slow));
    }

    #[test]
    fn extent_boundaries_must_match_before_comparison() {
        for field in 0..3 {
            let mut first = result(&[0.005, 0.005]);
            let mut second = result(&[0.020, 0.020]);
            match field {
                0 => second.extents[0].offset += 4096,
                1 => second.extents[0].bytes += 4096,
                _ => second.extents[0].physical = Some(4096),
            }
            first.keep_faster(&second, &ReadOptions::default());
            assert_eq!(first.disk_secs, second.disk_secs);
            assert!(first.is_slow());
        }
    }

    #[test]
    fn changed_source_discards_old_measurement_and_hash() {
        use crate::common::Extent;
        let base = ReadSource {
            id: (1, 2),
            size: 2_000_000,
            layout: Layout {
                known: true,
                extents: vec![Extent {
                    logical: 0,
                    len: 2_000_000,
                    physical: Some(4096),
                }],
                ..Default::default()
            },
        };
        for field in 0..7 {
            let mut first = result(&[0.005, 0.005]);
            first.source = Some(base.clone());
            first.sha256 = Some([7; 32]);
            let mut second = result(&[0.020, 0.020]);
            let mut source = base.clone();
            match field {
                0 => source.id.0 += 1,
                1 => source.id.1 += 1,
                2 => source.size += 1,
                3 => source.layout.extents[0].logical += 4096,
                4 => source.layout.extents[0].len += 4096,
                5 => source.layout.extents[0].physical = Some(8192),
                _ => source.layout.known = false,
            }
            second.source = Some(source);
            first.keep_faster(&second, &ReadOptions::default());
            assert_eq!(first.source, second.source);
            assert_eq!(first.disk_secs, second.disk_secs);
            assert_eq!(first.sha256, None);
        }
    }

    const KIB128: u64 = 128 * 1024;

    fn measured(extents: Vec<ExtentTiming>, opt: &ReadOptions) -> ReadResult {
        let mut res = ReadResult {
            disk_bytes: extents.iter().map(|e| e.bytes).sum(),
            disk_secs: extents.iter().map(|e| e.secs).sum(),
            extents,
            ..Default::default()
        };
        mark_slow(&mut res.extents, opt);
        res
    }

    #[test]
    fn small_extents_form_groups_of_4_mib_or_more() {
        let small = |n: usize| vec![ext(KIB128, 0.001); n];
        // 32 x 128 KiB = 4 MiB: one group.
        assert_eq!(slow_groups(&small(32)), vec![0..32]);
        // 40 small extents: the 8 at the end join the group before them.
        assert_eq!(slow_groups(&small(40)), vec![0..40]);
        // A large extent is alone and ends the small group before it.
        let mut v = small(3);
        v.push(ext(GROUP_BYTES, 0.01));
        v.extend(small(33));
        assert_eq!(slow_groups(&v), vec![0..3, 3..4, 4..37]);
        assert!(slow_groups(&[]).is_empty());
    }

    #[test]
    fn a_short_delay_in_one_small_extent_does_not_make_a_new_file_slow() {
        // Scenario E of test/run-ext4-sim.sh (2026-11-02): threshold 70.233 MB/s, 1 ms
        // dm-delay, default allowance. 133 extents of 128 KiB read in about 1.5 ms. Two of them
        // read at 31.6 MB/s (4.15 ms). One extent of 7.7 MB read at full speed.
        let opt = ReadOptions {
            threshold_mbps: 70.233,
            ..ReadOptions::default()
        };
        let mut v = vec![ext(KIB128, 0.0015); 5];
        v.push(ext(1888 * 4096, 0.030));
        v.extend(vec![ext(KIB128, 0.0015); 128]);
        v[40].secs = 0.00415;
        v[90].secs = 0.00415;
        // The old rule judged each extent alone. These two extents are above their limits.
        assert!(v[40].excess_secs(&opt) > 0.0 && v[90].excess_secs(&opt) > 0.0);
        let mut first = measured(v, &opt);
        assert!(!first.is_slow());
        assert_eq!(first.slow_bytes(), 0);
        let was_slow = keep_faster_if_slow(&mut first, &opt, || -> io::Result<ReadResult> {
            panic!("no second read for a fast file")
        })
        .unwrap();
        assert!(!was_slow);
    }

    #[test]
    fn old_slow_data_in_small_extents_stays_slow() {
        // 64 x 128 KiB at 20 MB/s: 6.6 ms per extent, limit 3.3 ms (100 MB/s + 2 ms).
        let opt = ReadOptions::default();
        let res = measured(vec![ext(KIB128, KIB128 as f64 / 20e6); 64], &opt);
        assert!(res.is_slow());
        assert_eq!(res.slow_bytes(), 64 * KIB128);
    }

    #[test]
    fn a_large_slow_extent_is_judged_alone() {
        // 8 MiB at 50 MB/s between fast small extents. The small extents stay fast.
        let opt = ReadOptions::default();
        let mut v = vec![ext(KIB128, 0.0005); 32];
        v.push(ext(2 * GROUP_BYTES, 2.0 * GROUP_BYTES as f64 / 50e6));
        v.extend(vec![ext(KIB128, 0.0005); 32]);
        let res = measured(v, &opt);
        assert_eq!(res.slow_bytes(), 2 * GROUP_BYTES);
        assert!(res.extents[32].slow && !res.extents[0].slow && !res.extents[33].slow);
    }

    #[test]
    fn queue_waits_at_extent_boundaries_but_fills_within_an_extent() {
        let chunks = [Some(0), Some(0), Some(1), Some(1), None, Some(2)].map(|extent| Seg {
            offset: 0,
            len: 4096,
            extent,
        });
        assert!(can_issue(&chunks, 1, 0));
        assert!(!can_issue(&chunks, 2, 0));
        assert!(!can_issue(&chunks, 2, 1));
        assert!(can_issue(&chunks, 2, 2));
        assert!(can_issue(&chunks, 3, 2));
        assert!(!can_issue(&chunks, 4, 3));
        assert!(!can_issue(&chunks, 5, 4));
    }

    #[test]
    fn extent_times_stay_positive_and_do_not_overlap() {
        let start = Instant::now();
        let end_a = start + Duration::from_millis(20);
        let begin_b = end_a + Duration::from_millis(1);
        let end_b = begin_b + Duration::from_millis(2);
        assert_eq!(
            extent_duration(start, end_a, Duration::ZERO),
            Duration::from_millis(20)
        );
        assert_eq!(
            extent_duration(begin_b, end_b, Duration::ZERO),
            Duration::from_millis(2)
        );
        assert!(begin_b >= end_a);
        assert!(extent_duration(start, start, Duration::ZERO) > Duration::ZERO);
        assert!(extent_duration(start, end_a, Duration::from_millis(30)) > Duration::ZERO);
    }

    #[test]
    fn out_of_order_completions_cannot_cross_extent_boundaries() {
        let chunks = [Some(0), Some(0), Some(1), Some(1)].map(|extent| Seg {
            offset: 0,
            len: 4096,
            extent,
        });
        let latency = [20u64, 2, 1, 3];
        let mut completed = [false; 4];
        let mut pending = Vec::new();
        let mut starts = [None; 2];
        let mut ends = [0u64; 2];
        let (mut next, mut done, mut now) = (0, 0, 0);
        while done < chunks.len() {
            while next < chunks.len() && next - done < 4 && can_issue(&chunks, next, done) {
                let extent = chunks[next].extent.unwrap();
                starts[extent].get_or_insert(now);
                pending.push((now + latency[next], next));
                next += 1;
            }
            pending.sort_unstable();
            let (time, index) = pending.remove(0);
            now = time;
            ends[chunks[index].extent.unwrap()] = time;
            completed[index] = true;
            while done < chunks.len() && completed[done] {
                done += 1;
            }
        }
        assert!(starts[1].unwrap() >= ends[0]);
        assert_eq!(ends[0] - starts[0].unwrap(), 20);
        assert_eq!(ends[1] - starts[1].unwrap(), 3);
    }
}
