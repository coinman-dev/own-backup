//! Whether refreshed files stay fast (PLAN §6в, stage 4).
//!
//! Right after it is written, data reads fast on almost any drive; what a
//! refresh was worth shows days and weeks later. So every check of a volume
//! looks at the files that were refreshed before: their speed then, right
//! after the refresh, and now. The library's log of a refresh goes with the
//! next check, so what it says of the moved files is kept here, in one file
//! for the volume, over any number of refreshes.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use ssd_refresh::report::{read_refresh, read_scan};

use crate::scan::SlowFile;

/// A refreshed file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Moved {
    size: u64,
    /// When it was last written to, as the library's log has it; empty: not
    /// known.
    #[serde(default)]
    written: String,
    before: f64,
    after: f64,
    /// Slow in its new place too.
    #[serde(default)]
    slow: bool,
    /// Seconds since 1970.
    at: u64,
}

/// The refreshed files of a volume.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct History {
    volume_id: u64,
    files: BTreeMap<String, Moved>,
}

/// What a check found about the files refreshed before it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Since {
    /// Files this check measured, still as they were refreshed, and their size.
    pub files: usize,
    pub bytes: u64,
    /// The first and the last of them was refreshed then (seconds since 1970).
    pub from: u64,
    pub to: u64,
    /// Their speed (MB/s) before the refresh, right after it, and now.
    pub before_mbps: f64,
    pub after_mbps: f64,
    pub now_mbps: f64,
    /// Fast right after the refresh, and slow again.
    pub slow_again: usize,
    pub slow_again_bytes: u64,
    /// Slow right after the refresh: slow now as well, and fast now.
    pub still_slow: usize,
    pub fast_since: usize,
}

/// The time of the last write in a key of the library (`size:written:…`).
fn written(key: &str) -> &str {
    key.split(':').nth(1).unwrap_or_default()
}

/// The speeds of small files, read many at a time in a check and alone in a
/// refresh, are not compared while there are larger ones.
const LARGE: u64 = 4 << 20;

impl History {
    /// What is kept in `file` of the volume with this id; of another volume,
    /// or not readable: nothing.
    pub fn load(file: &Path, volume_id: u64) -> History {
        std::fs::read(file)
            .ok()
            .and_then(|b| serde_json::from_slice::<History>(&b).ok())
            .filter(|h| h.volume_id == volume_id)
            .unwrap_or(History {
                volume_id,
                files: BTreeMap::new(),
            })
    }

    /// Keep it in `file`; whole or not at all.
    pub fn save(&self, file: &Path) -> io::Result<()> {
        let new = file.with_extension("moved.tmp");
        std::fs::write(&new, serde_json::to_vec(self).map_err(io::Error::other)?)?;
        std::fs::rename(&new, file)
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The files that the refresh with this `log` moved.
    pub fn add(&mut self, log: &Path) -> io::Result<()> {
        for mut r in read_refresh(log)? {
            if !matches!(r["status"].as_str(), "OK" | "CHANGED") {
                continue;
            }
            let number = |k: &str| r[k].parse::<f64>().unwrap_or(0.0);
            let whole = |k: &str| r.get(k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            let moved = Moved {
                size: whole("size"),
                written: r.get("meta_key").map(|k| written(k)).unwrap_or_default().into(),
                before: number("before_mbps"),
                after: number("after_mbps"),
                slow: r["after_slow"] == "1",
                at: whole("time"),
            };
            if let Some(path) = r.remove("path") {
                self.files.insert(path, moved);
            }
        }
        Ok(())
    }

    /// The files counted in [`Since::slow_again`] by the check that wrote
    /// `report`, slowest first. Of the history as [`Self::compare`] left it.
    pub fn slow_again(&self, report: &Path) -> io::Result<Vec<SlowFile>> {
        let mut files = crate::scan::slow_files(report)?;
        files.retain(|f| f.mbps > 0.0 && self.files.get(&f.path).is_some_and(|m| !m.slow));
        Ok(files)
    }

    /// Compare with the check that wrote `report`. Files that are gone or were
    /// written to since are not the refreshed data any more, and are
    /// forgotten; those the check did not measure wait for the next one.
    /// `None`: nothing to compare.
    pub fn compare(&mut self, report: &Path) -> io::Result<Option<Since>> {
        self.compare_with(report, |path| {
            let meta = ssd_refresh::sys::meta(&ssd_refresh::sys::open_meta(Path::new(path))?)?;
            Ok(meta.key())
        })
    }

    fn compare_with(
        &mut self,
        report: &Path,
        key: impl Fn(&str) -> io::Result<String>,
    ) -> io::Result<Option<Since>> {
        if self.files.is_empty() {
            return Ok(None);
        }
        self.files.retain(|path, f| match key(path) {
            Ok(k) => {
                k.split(':').next() == Some(f.size.to_string().as_str())
                    && (f.written.is_empty() || f.written == written(&k))
            }
            Err(e) => e.kind() != io::ErrorKind::NotFound,
        });
        let mut s = Since::default();
        // Bytes, and the seconds they take at each of the three speeds; of
        // all files, and of the large ones.
        let mut all = [(0.0, [0.0; 3]); 2];
        for r in read_scan(report)?.iter().filter(|r| r.status == "OK" && r.mbps > 0.0) {
            let Some(f) = self.files.get(&r.path) else { continue };
            s.files += 1;
            s.bytes += f.size;
            s.from = if s.from == 0 { f.at } else { s.from.min(f.at) };
            s.to = s.to.max(f.at);
            match (f.slow, r.slow) {
                (false, true) => {
                    s.slow_again += 1;
                    s.slow_again_bytes += f.size;
                }
                (true, true) => s.still_slow += 1,
                (true, false) => s.fast_since += 1,
                (false, false) => {}
            }
            let mb = f.size as f64 / 1e6;
            for (i, (sum, secs)) in all.iter_mut().enumerate() {
                if i == 0 || f.size >= LARGE {
                    *sum += mb;
                    for (secs, mbps) in secs.iter_mut().zip([f.before, f.after, r.mbps]) {
                        *secs += mb / mbps.max(0.1);
                    }
                }
            }
        }
        if s.files == 0 {
            return Ok(None);
        }
        let (mb, secs) = if all[1].0 > 0.0 { all[1] } else { all[0] };
        [s.before_mbps, s.after_mbps, s.now_mbps] = secs.map(|t| if t > 0.0 { mb / t } else { 0.0 });
        Ok(Some(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssd_refresh::csv::CsvWriter;
    use ssd_refresh::report::{REFRESH_HEADER, SCAN_HEADER};

    fn table(path: &Path, header: &[&str], rows: &[Vec<(&str, String)>]) {
        let mut w = CsvWriter::create(path, header, false).unwrap();
        for r in rows {
            let of = |h: &str| r.iter().find(|c| c.0 == h).map_or(String::new(), |c| c.1.clone());
            let empty = |h: &str| match h {
                "kind" | "path" | "status" | "error" | "detail" | "meta_key" | "sha_before" | "sha_after" => "",
                "writers" => "0",
                _ => "0",
            };
            w.row(header.iter().map(|h| match of(h) {
                v if v.is_empty() => empty(h).to_string(),
                v => v,
            }))
            .unwrap();
        }
    }

    fn moved<'a>(path: &str, mb: u64, status: &str, after: f64, slow: bool, at: u64) -> Vec<(&'a str, String)> {
        let size = mb * 1_000_000;
        vec![
            ("path", path.into()),
            ("size", size.to_string()),
            ("status", status.into()),
            ("before_mbps", "20.0".into()),
            ("after_mbps", after.to_string()),
            ("after_slow", u8::from(slow).to_string()),
            ("time", at.to_string()),
            ("meta_key", format!("{size}:77:88:9")),
        ]
    }

    fn read<'a>(path: &str, mb: u64, mbps: f64) -> Vec<(&'a str, String)> {
        vec![
            ("path", path.into()),
            ("size", (mb * 1_000_000).to_string()),
            ("kind", "normal".into()),
            ("status", "OK".into()),
            ("mbps", mbps.to_string()),
            ("slow", u8::from(mbps < 100.0).to_string()),
        ]
    }

    #[test]
    fn a_check_tells_whether_the_refreshed_files_stay_fast() {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n);
        table(&at("1.csv"), &REFRESH_HEADER, &[
            moved("a", 100, "OK", 300.0, false, 1000),
            moved("b", 100, "OK", 300.0, false, 1100),
            moved("late", 100, "OK", 60.0, true, 1200),
            moved("written", 100, "OK", 300.0, false, 1000),
            moved("gone", 100, "OK", 300.0, false, 1000),
            moved("kept", 100, "SKIP_BUSY", 0.0, false, 1000),
        ]);
        // A second refresh of the volume, after another check.
        table(&at("2.csv"), &REFRESH_HEADER, &[moved("c", 100, "OK", 300.0, false, 5000), moved("tiny", 1, "OK", 5.0, false, 5000)]);
        let key = |path: &str| match path {
            "gone" => Err(io::ErrorKind::NotFound.into()),
            "written" => Ok("100000000:78:88:9".to_string()),
            "tiny" => Ok("1000000:77:0:0".to_string()),
            // The place and the change number of a moved file are others.
            _ => Ok("100000000:77:99:10".to_string()),
        };
        let file = at("H.moved");
        let mut h = History::load(&file, 7);
        assert!(h.is_empty() && h.compare_with(&at("none"), key).unwrap().is_none());
        h.add(&at("1.csv")).unwrap();
        h.save(&file).unwrap();
        assert_eq!(History::load(&file, 7), h);
        let mut h = History::load(&file, 7);
        h.add(&at("2.csv")).unwrap();
        assert!(History::load(&file, 8).is_empty(), "another volume under the letter");

        table(&at("scan.csv"), &SCAN_HEADER, &[
            read("a", 100, 300.0),
            read("b", 100, 50.0),
            read("late", 100, 300.0),
            read("written", 100, 300.0),
            read("tiny", 1, 500.0),
            read("new", 100, 10.0),
        ]);
        let s = h.compare_with(&at("scan.csv"), key).unwrap().unwrap();
        assert_eq!((s.files, s.bytes, s.from, s.to), (4, 301_000_000, 1000, 5000));
        assert_eq!((s.slow_again, s.slow_again_bytes), (1, 100_000_000));
        // And which they are: not the one written to since, nor one never refreshed.
        let again = h.slow_again(&at("scan.csv")).unwrap();
        assert_eq!(again.iter().map(|f| (f.path.as_str(), f.size)).collect::<Vec<_>>(), [("b", 100_000_000)]);
        assert_eq!((s.still_slow, s.fast_since), (0, 1));
        assert!((s.before_mbps - 20.0).abs() < 0.01);
        assert!((s.after_mbps - 300.0 / (100.0 / 300.0 * 2.0 + 100.0 / 60.0)).abs() < 0.01, "{s:?}");
        assert!((s.now_mbps - 300.0 / (100.0 / 300.0 * 2.0 + 2.0)).abs() < 0.01, "{s:?}");
        // What was not read this time is compared the next time.
        assert!(h.files.contains_key("c") && !h.files.contains_key("gone") && !h.files.contains_key("written"));
    }
}
