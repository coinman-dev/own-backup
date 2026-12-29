use super::*;
use std::collections::BTreeMap;
use std::io::{Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

const M: u64 = 1 << 20;

fn lies(extents: &[(u64, u64, Option<u64>)]) -> Layout {
    let extents = extents.iter().map(|&(logical, len, physical)| ssd_refresh::common::Extent { logical, len, physical }).collect();
    Layout { extents, known: true, ..Default::default() }
}

#[test]
fn whole_sectors_are_written_and_the_end_of_the_file_is_not() {
    let l = lies(&[(0, 9 * M, Some(100 * M)), (9 * M, M, None), (10 * M, 2 * M, Some(50 * M))]);
    let cut = |size, from, sector| -> Vec<_> { pieces(&l, size, from, sector).iter().map(|p| (p.logical, p.place, p.len)).collect() };
    let first = [(0, 100 * M, 4 * M), (4 * M, 104 * M, 4 * M), (8 * M, 108 * M, M)];
    assert_eq!(cut(10 * M + 700, 0, 512), [&first[..], &[(10 * M, 50 * M, 512)]].concat());
    assert_eq!(cut(10 * M + 700, 0, 4096), first);
    assert_eq!(cut(10 * M + 700, 4 * M, 512), [first[1], first[2], (10 * M, 50 * M, 512)]);
    assert_eq!(cut(511, 0, 512), []);
    assert_eq!(cut(10 * M, 10 * M, 512), []);
}

#[test]
fn a_file_mapped_for_writing_is_kept_from_us() {
    assert!(guarded());
}

struct Noise(u64);
impl Noise {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 24
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n.div_ceil(4)).flat_map(|_| (self.next() as u32).to_le_bytes()).take(n).collect()
    }
}

/// Bytes of a cluster and of a sector where `path` is.
fn sizes(path: &Path) -> (u64, u64) {
    let root = PathBuf::from(path.components().next().unwrap().as_os_str());
    let sector = sector(&root).unwrap();
    let root: Vec<u16> = root.as_os_str().encode_wide().chain([b'\\' as u16, 0]).collect();
    let mut sectors = 0;
    // SAFETY: a path that ends in a zero, and a number to fill.
    unsafe { GetDiskFreeSpaceW(PCWSTR(root.as_ptr()), Some(&mut sectors), None, None, None) }.unwrap();
    (sector * u64::from(sectors), sector)
}

/// What must not change: bytes, times, attributes, places.
type Look = (Vec<u8>, [u64; 2], u32, Vec<(u64, u64)>);

fn look(path: &Path) -> Look {
    let m = std::fs::metadata(path).unwrap();
    let f = sys::open_meta(path).unwrap();
    let meta = sys::meta(&f).unwrap();
    let places = sys::layout(&f, &meta, sizes(path).0).unwrap();
    let places = places.on_disk().map(|e| (e.logical, e.physical.unwrap())).collect();
    (std::fs::read(path).unwrap(), [m.last_write_time(), m.creation_time()], m.file_attributes(), places)
}

fn changed_at(path: &Path) -> i128 {
    sys::meta(&sys::open_meta(path).unwrap()).unwrap().ctime
}

/// All of `files`, as the refresh does it. Returns the end, and those left to
/// the move.
fn refresh(files: &[&Path], log: &Path, resume: bool, stop: &(dyn Fn() -> bool + Sync)) -> (io::Result<RunStatus>, Vec<PathBuf>) {
    let mut from = if resume { reached(log).unwrap() } else { Default::default() };
    let slow = files.iter().map(|p| {
        let size = sys::meta(&sys::open_meta(p).unwrap()).unwrap().size;
        let (at, key) = from.remove(&name(p)).map_or((0, None), |(at, key)| (at, Some(key)));
        Slow { path: p.to_path_buf(), size, mbps: 10.0, from: at, key }
    });
    let slow: Vec<Slow> = slow.collect();
    let now = Instant::now();
    let mut job = Job {
        block: sizes(files[0]).0,
        sector: sizes(files[0]).1,
        buf: AlignedBuf::new(BATCH as usize),
        check: AlignedBuf::new(PIECE as usize),
        options: ReadOptions::default(),
        stop,
        map: None,
        meter: Meter { start: now, total: 1.0, done: 0.0, p: Default::default(), told: now, speed: (now, 0), tell: Arc::new(|_| {}) },
        log: Log::open(log, resume).unwrap(),
    };
    match all(&mut job, slow) {
        Ok((status, left)) => (Ok(status), left.into_iter().map(|f| f.path).collect()),
        Err(e) => (Err(e), Vec::new()),
    }
}

fn statuses(log: &Path) -> BTreeMap<String, String> {
    let file = |p: &str| Path::new(p).file_name().unwrap().to_string_lossy().into_owned();
    read_refresh(log).unwrap().into_iter().map(|r| (file(&r["path"]), r["status"].clone())).collect()
}

#[test]
fn a_file_stays_what_and_where_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let mut noise = Noise(7);
    let mut files = Vec::new();
    for (i, size) in [1000, 4096, 5000, 65_536, 65_537, 300_000, 9 << 20, (70 << 20) + 777].into_iter().enumerate() {
        let path = dir.path().join(format!("file {i}.bin"));
        std::fs::write(&path, noise.bytes(size)).unwrap();
        // Each second one was in a copy already, and says so.
        let attributes = [0x80, 0x20, 0x2, 0x22][i % 4];
        let p = wide(&path);
        // SAFETY: a path that ends in a zero.
        unsafe { windows::Win32::Storage::FileSystem::SetFileAttributesW(PCWSTR(p.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(attributes)) }.unwrap();
        files.push(path);
    }
    // A second stream.
    let stream = PathBuf::from(format!("{}:note", files[5].display()));
    std::fs::write(&stream, b"of the file").unwrap();
    // Rights of its own, and a second name.
    let rights = |more: &[&str]| {
        let out = std::process::Command::new("icacls.exe").arg(&files[5]).args(more).creation_flags(0x0800_0000).output().unwrap();
        assert!(out.status.success());
        out.stdout
    };
    rights(&["/grant", "*S-1-1-0:(RA,RC)"]);
    let rights_before = rights(&[]);
    let second = dir.path().join("second name.bin");
    std::fs::hard_link(&files[5], &second).unwrap();
    // A hole, which must not take room after this.
    let holes = dir.path().join("sparse.bin");
    File::create(&holes).unwrap();
    assert!(std::process::Command::new("fsutil.exe").args(["sparse", "setflag"]).arg(&holes).creation_flags(0x0800_0000).status().unwrap().success());
    let mut f = File::options().write(true).open(&holes).unwrap();
    f.write_all(&noise.bytes(3 << 20)).unwrap();
    f.seek(SeekFrom::Start(50 << 20)).unwrap();
    f.write_all(&noise.bytes(3 << 20)).unwrap();
    drop(f);
    files.push(holes);
    std::thread::sleep(Duration::from_millis(50));
    let before: Vec<Look> = files.iter().map(|p| look(p)).collect();
    let changed: Vec<i128> = files.iter().map(|p| changed_at(p)).collect();
    let log = dir.path().join("log.csv");
    let all: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    let (end, left) = refresh(&all, &log, false, &|| false);
    assert_eq!((end.unwrap(), left), (RunStatus::Completed, vec![]), "{:?}", statuses(&log));
    for ((path, before), changed) in files.iter().zip(before).zip(changed) {
        let now = look(path);
        assert!(now.0 == before.0, "other data in {}", path.display());
        assert_eq!((now.1, now.2, now.3), (before.1, before.2, before.3), "{}", path.display());
        assert_eq!(changed_at(path), changed, "{}", path.display());
    }
    assert_eq!(std::fs::read(stream).unwrap(), b"of the file");
    let id = |p: &Path| sys::meta(&sys::open_meta(p).unwrap()).unwrap().id;
    assert_eq!(id(&second), id(&files[5]));
    assert!(std::fs::read(&second).unwrap() == std::fs::read(&files[5]).unwrap());
    let out = std::process::Command::new("icacls.exe").arg(&files[5]).creation_flags(0x0800_0000).output().unwrap();
    assert_eq!(out.stdout, rights_before);
    assert!(statuses(&log).values().all(|s| s == "OK"));
    let rows = read_refresh(&log).unwrap();
    let bytes = |name: &str| rows.iter().find(|r| r["path"].ends_with(name)).unwrap()["moved_bytes"].parse::<u64>().unwrap();
    assert_eq!(bytes("sparse.bin"), 6 << 20, "the hole is left alone");
    assert!(bytes("file 7.bin") >= 70 << 20);
}

fn shared(path: &Path, write: bool) -> File {
    File::options().read(true).write(write).open(path).unwrap()
}

#[test]
fn a_file_that_a_program_has_is_left_to_the_move() {
    let dir = tempfile::tempdir().unwrap();
    let path = |n: &str| dir.path().join(n);
    let names = ["free.bin", "read.bin", "written.bin", "mapped.bin", "only.bin", "running.exe", "protected.bin"];
    for n in names {
        std::fs::write(path(n), Noise(3).bytes(100_000)).unwrap();
    }
    std::fs::copy(r"C:\Windows\System32\PING.EXE", path("running.exe")).unwrap();
    let mut running = std::process::Command::new(path("running.exe")).args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).creation_flags(0x0800_0000).spawn().unwrap();
    let mut rights = std::fs::metadata(path("protected.bin")).unwrap().permissions();
    rights.set_readonly(true);
    std::fs::set_permissions(path("protected.bin"), rights.clone()).unwrap();
    let _read = shared(&path("read.bin"), false);
    let _written = shared(&path("written.bin"), true);
    let _only = File::options().read(true).share_mode(1).open(path("only.bin")).unwrap();
    let view = View::new(&path("mapped.bin"));
    let files: Vec<PathBuf> = names.iter().map(|n| path(n)).collect();
    let files: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    let log = path("log.csv");
    let (end, mut left) = refresh(&files, &log, false, &|| false);
    running.kill().unwrap();
    running.wait().unwrap();
    drop(view);
    #[allow(clippy::permissions_set_readonly_false)]
    rights.set_readonly(false);
    std::fs::set_permissions(path("protected.bin"), rights).unwrap();
    assert_eq!(end.unwrap(), RunStatus::Completed);
    left.sort();
    let mut expected: Vec<PathBuf> = names[2..].iter().map(|n| path(n)).collect();
    expected.sort();
    assert_eq!(left, expected);
    // Those have no row: the library takes them for not done.
    assert_eq!(statuses(&log).into_keys().collect::<Vec<_>>(), ["free.bin", "read.bin"]);
}

/// A file mapped for writing, with no handle to it.
struct View(windows::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS);

impl View {
    fn new(path: &Path) -> View {
        View::of(shared(path, true))
    }
    fn of(file: File) -> View {
        // SAFETY: the file is open; the view is given back in `drop`.
        unsafe {
            let section = CreateFileMappingW(handle(&file), None, PAGE_READWRITE, 0, 0, PCWSTR::null()).unwrap();
            let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 0);
            CloseHandle(section).unwrap();
            assert!(!view.Value.is_null());
            View(view)
        }
    }
    fn number(&self, at: usize) -> *mut u32 {
        // SAFETY: the tests ask for places inside the file only.
        unsafe { self.0.Value.cast::<u8>().add(at).cast() }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: the view of `of`.
        unsafe { UnmapViewOfFile(self.0) }.unwrap();
    }
}

/// Programs write to the file all the time, one through a handle and one
/// through its memory after it closed the handle. Nothing they write is lost.
#[test]
fn nothing_that_others_write_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.bin");
    std::fs::write(&path, vec![0; 6 << 20]).unwrap();
    let over = AtomicBool::new(false);
    let refused = AtomicU32::new(0);
    let secs = std::env::var("OB_SSD_RACE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(4);
    let try_open = || match File::options().read(true).write(true).open(&path) {
        Ok(f) => Some(f),
        Err(e) => {
            assert!(in_use(&e), "{e}");
            refused.fetch_add(1, Ordering::Relaxed);
            None
        }
    };
    let done = std::thread::scope(|s| {
        let through_memory = s.spawn(|| {
            let mut n = 0u32;
            while !over.load(Ordering::Relaxed) {
                let Some(file) = try_open() else { continue };
                let view = View::of(file);
                for at in [0, 5000 * 1000] {
                    // SAFETY: inside the file.
                    unsafe {
                        assert_eq!(view.number(at).read_volatile(), n, "lost, through memory");
                        view.number(at).write_volatile(n + 1);
                    }
                }
                if n.is_multiple_of(3) {
                    std::thread::yield_now();
                }
                n += 1;
                drop(view);
                std::thread::sleep(Duration::from_millis(u64::from(n % 40)));
            }
            n
        });
        let through_a_handle = s.spawn(|| {
            use std::os::windows::fs::FileExt;
            let mut n = 0u32;
            while !over.load(Ordering::Relaxed) {
                let Some(file) = try_open() else { continue };
                for at in [4096, 4_300_000] {
                    let mut seen = [0; 4];
                    file.seek_read(&mut seen, at).unwrap();
                    assert_eq!(u32::from_le_bytes(seen), n, "lost, through a handle");
                    file.seek_write(&(n + 1).to_le_bytes(), at).unwrap();
                }
                n += 1;
                drop(file);
                std::thread::sleep(Duration::from_millis(u64::from(n % 40)));
            }
            n
        });
        let start = Instant::now();
        let mut anew = 0;
        while start.elapsed() < Duration::from_secs(secs) && !through_memory.is_finished() && !through_a_handle.is_finished() {
            let log = dir.path().join("log.csv");
            let _ = std::fs::remove_file(&log);
            let (end, _) = refresh(&[&path], &log, false, &|| false);
            assert_eq!(end.unwrap(), RunStatus::Completed);
            anew += usize::from(!statuses(&log).is_empty());
        }
        over.store(true, Ordering::Relaxed);
        (through_memory.join().unwrap(), through_a_handle.join().unwrap(), anew)
    });
    println!("writes through memory {}, through a handle {}; refreshes, whole or in part {}; refused to others {refused:?}", done.0, done.1, done.2);
    assert!(done.0 > 20 && done.1 > 20 && done.2 > 3);
}

/// Who opens the file while it is written gets it, a moment later.
#[test]
fn nobody_is_refused_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large.bin");
    let bytes = Noise(5).bytes(40 << 20);
    std::fs::write(&path, &bytes).unwrap();
    type Ask = fn(&Path) -> io::Result<()>;
    let asks: [(&str, Ask); 4] = [
        ("read alone", |p| File::options().read(true).share_mode(1).open(p).map(|_| ())),
        ("write", |p| File::options().read(true).write(true).open(p).map(|_| ())),
        ("rename", |p| std::fs::rename(p, p.with_extension("new")).and_then(|()| std::fs::rename(p.with_extension("new"), p))),
        ("read", |p| File::open(p).map(|_| ())),
    ];
    for (what, ask) in asks {
        let log = dir.path().join(format!("{what}.csv"));
        let (over, asks) = (AtomicBool::new(false), AtomicU32::new(0));
        let (asked, longest) = std::thread::scope(|s| {
            let who = s.spawn(|| {
                let (mut n, mut longest) = (0, Duration::ZERO);
                while !over.load(Ordering::Relaxed) {
                    let start = Instant::now();
                    ask(&path).unwrap_or_else(|e| panic!("{what}: {e}"));
                    longest = longest.max(start.elapsed());
                    n += 1;
                    asks.store(n, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(15));
                }
                (n, longest)
            });
            // Five times at least, and until it was asked for in between: a
            // file that is in use is given up at once.
            let start = Instant::now();
            let mut times = 0;
            while times < 5 || (asks.load(Ordering::Relaxed) < 5 && !who.is_finished() && start.elapsed() < Duration::from_secs(30)) {
                times += 1;
                let _ = std::fs::remove_file(&log);
                // It may be renamed at this moment.
                while std::fs::metadata(&path).is_err() {}
                let slow = Slow { path: path.clone(), size: bytes.len() as u64, mbps: 10.0, from: 0, key: None };
                let _ = refresh_one(slow, &log);
            }
            over.store(true, Ordering::Relaxed);
            who.join().unwrap()
        });
        println!("{what}: asked {asked} times, waited at most {} ms", longest.as_millis());
        assert!(asked > 1 && longest < Duration::from_secs(5));
        assert!(std::fs::read(&path).unwrap() == bytes);
    }
}

fn refresh_one(slow: Slow, log: &Path) -> io::Result<Outcome> {
    let now = Instant::now();
    let mut slow = slow;
    let mut job = Job {
        block: sizes(&slow.path).0,
        sector: sizes(&slow.path).1,
        buf: AlignedBuf::new(BATCH as usize),
        check: AlignedBuf::new(PIECE as usize),
        options: ReadOptions::default(),
        stop: &|| false,
        map: None,
        meter: Meter { start: now, total: 1.0, done: 0.0, p: Default::default(), told: now, speed: (now, 0), tell: Arc::new(|_| {}) },
        log: Log::open(log, false)?,
    };
    job.rewrite(&mut slow)
}

#[test]
fn a_stop_in_a_file_is_gone_on_from() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large.bin");
    let log = dir.path().join("log.csv");
    std::fs::write(&path, Noise(9).bytes(50 << 20)).unwrap();
    let before = look(&path);
    let asked = AtomicU64::new(0);
    let (end, left) = refresh(&[&path], &log, false, &|| asked.fetch_add(1, Ordering::Relaxed) >= 6);
    assert_eq!((end.unwrap(), left), (RunStatus::Stopped, vec![]), "{:?} {asked:?}", read_refresh(&log));
    // Asked once before the file, then before each piece.
    let done = reached(&log).unwrap()[&name(&path)].0;
    assert!(done > 0 && done <= 20 * M);
    assert_eq!(look(&path), before);
    // The map of a service that was restarted then.
    let drawn = || {
        let mut map = DiskMap::new(1 << 40);
        let half = reached(&log).unwrap().remove(&name(&path));
        assert!(crate::refresh::draw(&mut map, &path, 50 * M, crate::map::Cell::Slow, half.as_ref(), sizes(&path).0));
        let t = map.snapshot().totals;
        (t.moved, t.slow)
    };
    assert_eq!(drawn(), (done, 50 * M - done));
    let (end, _) = refresh(&[&path], &log, true, &|| false);
    assert_eq!(end.unwrap(), RunStatus::Completed);
    let rows = read_refresh(&log).unwrap();
    assert_eq!((rows.last().unwrap()["status"].as_str(), rows.last().unwrap()["moved_bytes"].as_str()), ("OK", (50 * M - done).to_string().as_str()));
    assert_eq!(look(&path), before);
    // Written to since the stop: from the start.
    std::fs::remove_file(&log).unwrap();
    asked.store(0, Ordering::Relaxed);
    let _ = refresh(&[&path], &log, false, &|| asked.fetch_add(1, Ordering::Relaxed) >= 6);
    std::fs::write(&path, Noise(10).bytes(50 << 20)).unwrap();
    assert_eq!(drawn(), (0, 50 * M));
    let _ = refresh(&[&path], &log, true, &|| false);
    assert_eq!(read_refresh(&log).unwrap().last().unwrap()["moved_bytes"], (50 * M).to_string());
}

#[test]
fn a_file_whose_move_was_cut_short_is_left_to_the_library() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log.csv");
    assert!(half_moved(&path).unwrap().is_empty());
    let mut log = Log::open(&path, false).unwrap();
    log.write(Row { path: r"X:\moved", status: "PARTIAL", sha_before: Some([1; 32]), ..Default::default() }).unwrap();
    log.write(Row { path: r"X:\here", status: "PARTIAL", detail: "at 4096", ..Default::default() }).unwrap();
    assert_eq!(half_moved(&path).unwrap(), HashSet::from([r"X:\moved".to_string()]));
    assert_eq!(reached(&path).unwrap().into_keys().collect::<Vec<_>>(), [r"X:\here"]);
}

#[test]
fn a_drive_that_spoils_data_is_noticed() {
    let dir = tempfile::tempdir().unwrap();
    let paths = [dir.path().join("a.bin"), dir.path().join("b.bin")];
    let files: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let fill = || paths.iter().for_each(|p| std::fs::write(p, Noise(1).bytes(10 << 20)).unwrap());
    fill();
    let good = std::fs::read(&paths[0]).unwrap();
    let log = |n: &str| dir.path().join(format!("{n}.csv"));

    // Once: written again.
    FAULT.set(Fault::Spoil(1));
    let (end, _) = refresh(&files, &log("once"), false, &|| false);
    assert_eq!(end.unwrap(), RunStatus::Completed);
    assert!(paths.iter().all(|p| std::fs::read(p).unwrap() == good));

    // Every time: it is said, and nothing more is touched.
    FAULT.set(Fault::Spoil(u32::MAX));
    let (end, _) = refresh(&files, &log("always"), false, &|| false);
    FAULT.set(Fault::None);
    assert_eq!(end.unwrap(), RunStatus::DataMismatch);
    assert_eq!(statuses(&log("always")), BTreeMap::from([("a.bin".into(), "MISMATCH".into())]));
    assert!(std::fs::read(&paths[1]).unwrap() == good);

    // Refused: the data is there, and the work ends.
    fill();
    FAULT.set(Fault::Refuse);
    let (end, _) = refresh(&files, &log("refused"), false, &|| false);
    FAULT.set(Fault::None);
    assert_eq!(end.unwrap_err().raw_os_error(), Some(1117));
    assert_eq!(statuses(&log("refused")), BTreeMap::from([("a.bin".into(), "MOVE_FAILED".into())]));
    assert!(paths.iter().all(|p| std::fs::read(p).unwrap() == good));
}

#[test]
fn the_move_goes_on_where_the_first_part_ended() {
    let first = Progress { files_done: 8, total_files: 10, bytes_done: 800, total_bytes: 1000, percent: Some(60.0), moved: 7, kept: 1, ..Default::default() };
    let p = added(&first, Progress { files_done: 1, total_files: 2, bytes_done: 100, total_bytes: 200, percent: Some(50.0), moved: 1, step: "move".into(), ..Default::default() });
    assert_eq!((p.files_done, p.total_files, p.bytes_done, p.total_bytes, p.percent), (9, 10, 900, 1000, Some(80.0)));
    assert_eq!((p.moved, p.kept, p.step.as_str()), (8, 1, "move"));
}
