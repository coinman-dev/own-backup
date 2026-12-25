//! `SsdRefresh` — the window's «Обновление SSD» (PLAN §6в): the volumes on
//! offer, the speed check with its volume map, its stop, the last result of
//! each volume.
//!
//! Started, and its results read, by an administrator only: it reads every
//! file of the volume, everyone's, and its report lists their paths. The check
//! that runs is shown to every window. The reports are kept in a
//! folder of the service's data folder that only SYSTEM and the
//! Administrators may open, not in the data folder itself, which every user
//! may read. One check at a time, and nothing else meanwhile: the check
//! takes the whole machine's slot (`busy::Doing::new`), as a restore does —
//! another program's reads and writes would spoil the timing. Scheduled
//! copies wait for it.
//!
//! Windows only for now; Linux (ext4) is stage 5 of the plan.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use own_backup_common::disk::{DiskInfo, DiskKind};
use own_backup_common::types::FileSystem;
use own_backup_refresh::map::{DiskMap, MapChanges, MapSnapshot};
use own_backup_refresh::scan::{Progress, ScanSummary, Settings};
use own_backup_refresh::suitability::{self, Unsuitable};
use serde::{Deserialize, Serialize};

/// What the window asks.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// The volumes, offered or not, each with its last check.
    Volumes,
    /// The last check of a volume, with its slowest files.
    Last { volume: String },
    /// Check the read speed of the volume (`"C:"`); returns when it ends.
    Scan { volume: String },
    /// Stop the check that runs.
    Cancel,
    /// The check that runs, with the whole map: for a window that opens in
    /// the middle of one.
    State,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiskRow {
    /// `\\.\PhysicalDriveN`'s N.
    pub number: Option<u32>,
    pub model: String,
    /// "NVMe SSD", "SATA HDD" — for showing.
    pub media_type: String,
}

/// One volume of the table.
#[derive(Debug, Clone, Serialize)]
pub struct VolumeRow {
    /// `C:`.
    pub volume: String,
    pub label: String,
    pub file_system: FileSystem,
    pub size_bytes: u64,
    pub used_bytes: u64,
    pub is_system: bool,
    pub disks: Vec<DiskRow>,
    /// Why it is not offered; `None`: it is.
    pub unsuitable: Option<Unsuitable>,
    pub last: Option<LastBrief>,
}

/// A check as the table shows it.
#[derive(Debug, Clone, Serialize)]
pub struct LastBrief {
    pub finished_at: String,
    pub status: String,
    pub total_files: usize,
    pub slow_files: usize,
    pub slow_file_bytes: u64,
}

/// The last check of a volume, kept in the private folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastScan {
    pub volume: String,
    /// The file system's serial number, to know it is still the volume under
    /// that letter.
    pub volume_id: u64,
    pub started_at: String,
    pub finished_at: String,
    pub duration_secs: f64,
    /// The library's report, a file name in the private folder: where a
    /// refresh starts from.
    pub report: String,
    pub summary: ScanSummary,
}

impl LastScan {
    pub fn brief(&self) -> LastBrief {
        LastBrief {
            finished_at: self.finished_at.clone(),
            status: self.summary.status.clone(),
            total_files: self.summary.total_files,
            slow_files: self.summary.slow_files,
            slow_file_bytes: self.summary.slow_file_bytes,
        }
    }
}

/// The check that runs, for [`Request::State`].
#[derive(Debug, Clone, Serialize)]
pub struct RunningDto {
    pub volume: String,
    pub started_at: String,
    pub progress: Progress,
    pub map: MapSnapshot,
}

#[derive(Debug, Clone, Serialize)]
pub struct StateReply {
    /// The window asking is an administrator's: only one may start a check
    /// (it reads everyone's files). Another window is told so and offered to
    /// start again as one, decided by this field rather than by an error text.
    pub admin: bool,
    pub running: Option<RunningDto>,
}

/// What goes out as `ssd_refresh` events while a check runs.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum EventDto {
    /// The check started: the whole map before anything is read.
    Started {
        volume: String,
        started_at: String,
        map: MapSnapshot,
    },
    /// About four times a second.
    Progress {
        volume: String,
        progress: Progress,
        map: MapChanges,
    },
    /// The check ended, however it ended (`error` when it failed).
    Finished {
        volume: String,
        last: Option<LastBrief>,
        error: String,
    },
}

/// A check runs already.
#[derive(Debug)]
pub struct Busy;

#[derive(Clone)]
struct Running {
    volume: String,
    started_at: String,
    stop: Arc<AtomicBool>,
    progress: Arc<Mutex<Progress>>,
    map: Arc<Mutex<DiskMap>>,
}

pub struct Refresher {
    dir: PathBuf,
    running: Mutex<Option<Running>>,
}

/// `C:`, from what the window sends ("c", "C:", "C:\").
pub fn volume_name(volume: &str) -> Option<String> {
    let letter = volume.chars().next()?.to_ascii_uppercase();
    let rest: String = volume.chars().skip(1).collect();
    (letter.is_ascii_alphabetic() && matches!(rest.as_str(), "" | ":" | ":\\" | ":/"))
        .then(|| format!("{letter}:"))
}

fn disk_number(device_id: &str) -> Option<u32> {
    let lower = device_id.to_ascii_lowercase();
    let at = lower.rfind("physicaldrive")? + "physicaldrive".len();
    device_id[at..].parse().ok()
}

/// The table: every volume with a drive letter, each with its disks and
/// whether it is offered. `kind_of` asks a disk what it is.
pub fn volume_rows(
    disks: &[DiskInfo],
    kind_of: &dyn Fn(&DiskInfo) -> Option<DiskKind>,
) -> Vec<VolumeRow> {
    let mut rows: BTreeMap<char, (VolumeRow, Vec<Option<DiskKind>>)> = BTreeMap::new();
    for disk in disks {
        let kind = kind_of(disk);
        for p in &disk.partitions {
            let Some(letter) = p.volume_letter.map(|c| c.to_ascii_uppercase()) else {
                continue;
            };
            let row = rows.entry(letter).or_insert_with(|| {
                (
                    VolumeRow {
                        volume: format!("{letter}:"),
                        label: p.volume_label.clone(),
                        file_system: p.filesystem,
                        size_bytes: 0,
                        used_bytes: p.used_bytes,
                        is_system: false,
                        disks: Vec::new(),
                        unsuitable: None,
                        last: None,
                    },
                    Vec::new(),
                )
            });
            // A volume spanning disks has a partition on each.
            row.0.size_bytes += p.size_bytes;
            row.0.is_system |= p.is_system;
            let number = disk_number(&disk.device_id);
            if !row
                .0
                .disks
                .iter()
                .any(|d| d.number == number && d.model == disk.model)
            {
                row.0.disks.push(DiskRow {
                    number,
                    model: disk.model.clone(),
                    media_type: disk.media_type.clone(),
                });
                row.1.push(kind);
            }
        }
    }
    rows.into_values()
        .map(|(mut row, kinds)| {
            row.unsuitable = suitability::judge(
                suitability::file_system_supported(row.file_system),
                &kinds,
            )
            .err();
            row
        })
        .collect()
}

impl Refresher {
    pub fn new(dir: PathBuf) -> Self {
        Refresher {
            dir,
            running: Mutex::new(None),
        }
    }

    fn record_path(&self, volume: &str) -> PathBuf {
        self.dir
            .join(format!("{}.json", volume.trim_end_matches(':')))
    }

    /// The last check of `volume`, if it is still that volume under the
    /// letter (`volume_id`: `None` when it cannot be told).
    pub fn last(&self, volume: &str, volume_id: Option<u64>) -> Option<LastScan> {
        let text = std::fs::read_to_string(self.record_path(volume)).ok()?;
        let last: LastScan = serde_json::from_str(&text).ok()?;
        (volume_id.is_none_or(|id| id == last.volume_id)).then_some(last)
    }

    /// The table with each offered volume's last check.
    pub fn volumes(&self, rows: Vec<VolumeRow>) -> Vec<VolumeRow> {
        rows.into_iter()
            .map(|mut row| {
                if row.unsuitable.is_none() && self.record_path(&row.volume).exists() {
                    let id = volume_id(&row.volume);
                    row.last = self.last(&row.volume, id).map(|l| l.brief());
                }
                row
            })
            .collect()
    }

    /// The check that runs. `admin`: the window asking is an administrator's.
    pub fn state(&self, admin: bool) -> StateReply {
        let running = self.running.lock().unwrap().clone();
        StateReply {
            admin,
            running: running.map(|r| RunningDto {
                volume: r.volume,
                started_at: r.started_at,
                progress: r.progress.lock().unwrap().clone(),
                map: r.map.lock().unwrap().snapshot(),
            }),
        }
    }

    pub fn cancel(&self) {
        if let Some(r) = self.running.lock().unwrap().as_ref() {
            r.stop.store(true, Ordering::SeqCst);
        }
    }

    /// Check `volume` (`C:`), with the machine's slot already held. Blocks
    /// until the check ends. `cancelled`: the slot's own cancel (the stop
    /// button of the engine, the service stopping). `emit` sends an event.
    pub fn scan(
        &self,
        volume: &str,
        cancelled: &(dyn Fn() -> bool + Sync),
        emit: &(dyn Fn(&EventDto) + Sync),
    ) -> Result<io::Result<LastScan>, Busy> {
        let root = PathBuf::from(format!("{volume}\\"));
        let started = chrono::Utc::now();
        let map = match own_backup_refresh::scan::volume_map(&root) {
            Ok(m) => m,
            Err(e) => return Ok(Err(e)),
        };
        let running = Running {
            volume: volume.into(),
            started_at: started.to_rfc3339(),
            stop: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(Mutex::new(Progress::default())),
            map: Arc::new(Mutex::new(map)),
        };
        {
            let mut slot = self.running.lock().unwrap();
            if slot.is_some() {
                return Err(Busy);
            }
            *slot = Some(running.clone());
        }
        struct Clear<'a>(&'a Mutex<Option<Running>>);
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                *self.0.lock().unwrap() = None;
            }
        }
        let _clear = Clear(&self.running);
        let first = {
            let mut map = running.map.lock().unwrap();
            let first = map.snapshot();
            map.snapshot_sent();
            first
        };
        emit(&EventDto::Started {
            volume: volume.into(),
            started_at: running.started_at.clone(),
            map: first,
        });
        Ok(self.scan_with(&root, volume, started, &running, cancelled, emit))
    }

    fn scan_with(
        &self,
        root: &Path,
        volume: &str,
        started: chrono::DateTime<chrono::Utc>,
        running: &Running,
        cancelled: &(dyn Fn() -> bool + Sync),
        emit: &(dyn Fn(&EventDto) + Sync),
    ) -> io::Result<LastScan> {
        ensure_private_dir(&self.dir)?;
        let name = format!(
            "{}-{}.csv",
            volume.trim_end_matches(':'),
            started.format("%Y%m%d-%H%M%S")
        );
        let report = self.dir.join(&name);
        let on_progress = {
            let (progress, map) = (running.progress.clone(), running.map.clone());
            let volume = volume.to_string();
            // `emit` lives only for this call: events leave through a channel
            // drained below, on this thread.
            let (tx, rx) = std::sync::mpsc::channel::<EventDto>();
            let tx = Mutex::new(tx);
            (
                Arc::new(move |p: Progress| {
                    *progress.lock().unwrap() = p.clone();
                    let changes = map.lock().unwrap().take_changes();
                    let _ = tx.lock().unwrap().send(EventDto::Progress {
                        volume: volume.clone(),
                        progress: p,
                        map: changes,
                    });
                }) as Arc<dyn Fn(Progress) + Send + Sync>,
                rx,
            )
        };
        let (on_progress, rx) = on_progress;
        let stop = running.stop.clone();
        let stopped = move || stop.load(Ordering::SeqCst) || cancelled();
        let map = running.map.clone();
        let result = std::thread::scope(|s| {
            let worker = s.spawn(|| {
                own_backup_refresh::scan::run(
                    root,
                    &report,
                    &Settings::default(),
                    &stopped,
                    Some(map),
                    on_progress,
                )
            });
            // Until the worker drops its sender with the reporter.
            for event in rx {
                emit(&event);
            }
            worker.join().unwrap_or_else(|_| Err(io::Error::other("the check panicked")))
        });
        let finished = chrono::Utc::now();
        let summary = match result {
            Ok(s) => s,
            Err(e) => {
                let _ = std::fs::remove_file(&report);
                return Err(e);
            }
        };
        let last = LastScan {
            volume: volume.into(),
            volume_id: volume_id(volume).unwrap_or_default(),
            started_at: started.to_rfc3339(),
            finished_at: finished.to_rfc3339(),
            duration_secs: (finished - started).num_milliseconds() as f64 / 1000.0,
            report: name,
            summary,
        };
        // The previous report of this volume goes: a report lists every file
        // and can take hundreds of megabytes.
        let previous = self.last(volume, None);
        write_atomic(
            &self.record_path(volume),
            serde_json::to_string_pretty(&last)
                .map_err(io::Error::other)?
                .as_bytes(),
        )?;
        if let Some(prev) = previous.filter(|p| p.report != last.report) {
            let _ = std::fs::remove_file(self.dir.join(prev.report));
        }
        Ok(last)
    }
}

/// What a disk is (Windows: its bus and seek penalty); `None` elsewhere for
/// now, which offers nothing.
pub fn disk_kind(disk: &DiskInfo) -> Option<DiskKind> {
    #[cfg(windows)]
    {
        own_backup_inventory::win_disks::disk_kind(&disk.device_id)
    }
    #[cfg(not(windows))]
    {
        let _ = disk;
        None
    }
}

/// The file system's serial number of the volume, as the library reads it.
fn volume_id(volume: &str) -> Option<u64> {
    own_backup_refresh::scan::volume_serial(Path::new(&format!("{volume}\\")))
}

fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

/// The activity record of a check.
pub fn activity_record(
    volume: &str,
    started: chrono::DateTime<chrono::Utc>,
    result: &Result<LastScan, String>,
    cancelled: bool,
) -> own_backup_core::JobRun {
    let finished = chrono::Utc::now();
    let (status, error, summary) = match result {
        Ok(last) => (
            if last.summary.status == "stopped" || cancelled {
                "cancelled"
            } else {
                "success"
            },
            String::new(),
            Some(&last.summary),
        ),
        Err(e) => ("error", e.clone(), None),
    };
    own_backup_core::JobRun {
        operation: "ssd_refresh".into(),
        id: uuid::Uuid::new_v4().to_string(),
        job_name: volume.into(),
        started_at: started.to_rfc3339(),
        finished_at: finished.to_rfc3339(),
        duration_secs: (finished - started).num_milliseconds() as f64 / 1000.0,
        status: status.into(),
        error,
        ssd_refresh: Some(own_backup_core::SsdRefreshSummary {
            mode: "scan".into(),
            volume: volume.into(),
            files: summary.map_or(0, |s| s.total_files as u64),
            measured: summary.map_or(0, |s| s.measured_files as u64),
            errors: summary.map_or(0, |s| s.error_files as u64),
            slow_files: summary.map_or(0, |s| s.slow_files as u64),
            slow_file_bytes: summary.map_or(0, |s| s.slow_file_bytes),
            slow_bytes: summary.map_or(0, |s| s.slow_bytes),
            read_bytes: summary.map_or(0, |s| s.read_bytes),
        }),
        ..Default::default()
    }
}

/// The reports' folder: SYSTEM and the Administrators alone, nothing
/// inherited from the data folder that every user may read. Made so when it
/// is created; one that exists was made by the service (users cannot create
/// anything in the data folder) and is left as it is.
fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
        use windows::Win32::Storage::FileSystem::CreateDirectoryW;
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let sddl: Vec<u16> = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
            .encode_utf16()
            .chain([0])
            .collect();
        let mut psd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is NUL-terminated; the descriptor is freed below.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut psd,
                None,
            )
        }
        .map_err(|e| io::Error::other(e.to_string()))?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: psd.0,
            bInheritHandle: false.into(),
        };
        let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `path` is NUL-terminated and `attributes` points at a live
        // descriptor for the duration of the call.
        let made = unsafe { CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&attributes as *const _)) };
        // SAFETY: the descriptor came from ConvertString…W, which documents
        // LocalFree as its deallocator; nothing refers to it any more.
        unsafe {
            let _ = windows::Win32::Foundation::LocalFree(windows::Win32::Foundation::HLOCAL(psd.0));
        }
        made.map_err(|e| io::Error::other(e.to_string()))
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use own_backup_common::disk::PartitionInfo;

    fn disk(number: u32, kind_model: &str, parts: &[(char, FileSystem, u64)]) -> DiskInfo {
        let mut d: DiskInfo = serde_json::from_value(serde_json::json!({
            "device_id": format!(r"\\.\PhysicalDrive{number}"),
            "model": kind_model,
            "serial": "",
            "size_bytes": 1u64 << 40,
            "sector_size_logical": 512,
            "sector_size_physical": 4096,
            "media_type": kind_model,
            "partition_table": "gpt",
            "disk_guid": "",
            "partitions": [],
        }))
        .unwrap();
        for (i, &(letter, fs, size)) in parts.iter().enumerate() {
            let mut p: PartitionInfo = serde_json::from_value(serde_json::json!({
                "index": i,
                "offset_bytes": 0,
                "size_bytes": size,
                "gpt_type_guid": "",
                "gpt_partition_guid": "",
                "filesystem": fs,
                "volume_letter": null,
                "volume_label": format!("L{letter}"),
                "fs_uuid": "",
                "is_system": letter == 'C',
                "is_boot": false,
            }))
            .unwrap();
            p.volume_letter = (letter != '-').then_some(letter);
            d.partitions.push(p);
        }
        d
    }

    fn kind(d: &DiskInfo) -> Option<DiskKind> {
        let ssd = d.model.contains("SSD");
        Some(DiskKind {
            solid_state: Some(ssd),
            external: d.model.contains("USB"),
            virtual_disk: d.model.contains("iSCSI"),
        })
    }

    #[test]
    fn requests_read_as_the_window_sends_them() {
        let r: Request = serde_json::from_str(r#"{"op":"scan","volume":"C:"}"#).unwrap();
        assert!(matches!(r, Request::Scan { volume } if volume == "C:"));
        let r: Request = serde_json::from_str(r#"{"op":"volumes"}"#).unwrap();
        assert!(matches!(r, Request::Volumes));
    }

    #[test]
    fn a_volume_is_named_by_its_letter_only() {
        assert_eq!(volume_name("c").as_deref(), Some("C:"));
        assert_eq!(volume_name("D:\\").as_deref(), Some("D:"));
        assert_eq!(volume_name("E:/").as_deref(), Some("E:"));
        assert_eq!(volume_name("C:\\Windows"), None);
        assert_eq!(volume_name("\\\\?\\Volume{x}"), None);
        assert_eq!(volume_name(""), None);
    }

    #[test]
    fn the_table_lists_lettered_volumes_with_their_disks_and_reasons() {
        let disks = vec![
            disk(5, "NVMe SSD", &[('-', FileSystem::Fat32, 100), ('C', FileSystem::Ntfs, 500), ('D', FileSystem::Ntfs, 400)]),
            disk(2, "SATA HDD", &[('F', FileSystem::Ntfs, 2000)]),
            disk(7, "USB SSD", &[('G', FileSystem::ExFat, 64)]),
            disk(3, "SATA SSD", &[('H', FileSystem::ExFat, 960)]),
            disk(9, "iSCSI SSD", &[('Z', FileSystem::Ntfs, 50)]),
        ];
        let rows = volume_rows(&disks, &kind);
        let names: Vec<&str> = rows.iter().map(|r| r.volume.as_str()).collect();
        assert_eq!(names, ["C:", "D:", "F:", "G:", "H:", "Z:"]);
        let why: Vec<Option<Unsuitable>> = rows.iter().map(|r| r.unsuitable).collect();
        let fs_ok = cfg!(windows);
        assert_eq!(why[0], (!fs_ok).then_some(Unsuitable::FileSystem));
        assert_eq!(why[2], Some(Unsuitable::Hdd));
        assert_eq!(why[3], Some(Unsuitable::External));
        assert_eq!(why[4], Some(Unsuitable::FileSystem));
        assert_eq!(why[5], Some(Unsuitable::Virtual));
        assert!(rows[0].is_system && !rows[1].is_system);
        assert_eq!(rows[0].disks[0].number, Some(5));
        assert_eq!(rows[0].label, "LC");
    }

    #[test]
    fn a_volume_on_two_disks_is_judged_by_both() {
        let disks = vec![
            disk(1, "SATA SSD", &[('S', FileSystem::Ntfs, 100)]),
            disk(2, "SATA HDD", &[('S', FileSystem::Ntfs, 100)]),
        ];
        let rows = volume_rows(&disks, &kind);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].size_bytes, 200);
        assert_eq!(rows[0].disks.len(), 2);
        assert_eq!(rows[0].unsuitable, Some(Unsuitable::Hdd));
        assert_eq!(volume_rows(&disks, &|_| None)[0].unsuitable, Some(Unsuitable::NoDisk));
    }

    #[test]
    fn the_last_check_is_read_back_only_for_the_same_volume() {
        let dir = tempfile::tempdir().unwrap();
        let r = Refresher::new(dir.path().to_path_buf());
        let last = LastScan {
            volume: "C:".into(),
            volume_id: 42,
            started_at: "a".into(),
            finished_at: "b".into(),
            duration_secs: 1.0,
            report: "C-1.csv".into(),
            summary: ScanSummary {
                status: "completed".into(),
                slow_files: 3,
                ..Default::default()
            },
        };
        write_atomic(&r.record_path("C:"), serde_json::to_string(&last).unwrap().as_bytes()).unwrap();
        assert_eq!(r.last("C:", Some(42)).unwrap().summary.slow_files, 3);
        assert!(r.last("C:", Some(7)).is_none(), "another volume under the letter");
        assert!(r.last("C:", None).is_some());
        assert!(r.last("D:", None).is_none());
    }

    #[test]
    fn the_activity_says_what_the_check_found() {
        let started = chrono::Utc::now();
        let ok = Ok(LastScan {
            volume: "C:".into(),
            volume_id: 1,
            started_at: String::new(),
            finished_at: String::new(),
            duration_secs: 0.0,
            report: String::new(),
            summary: ScanSummary {
                status: "completed".into(),
                total_files: 10,
                slow_files: 2,
                slow_bytes: 5,
                ..Default::default()
            },
        });
        let run = activity_record("C:", started, &ok, false);
        assert_eq!((run.operation.as_str(), run.status.as_str()), ("ssd_refresh", "success"));
        let s = run.ssd_refresh.unwrap();
        assert_eq!((s.mode.as_str(), s.files, s.slow_files, s.slow_bytes), ("scan", 10, 2, 5));
        assert_eq!(activity_record("C:", started, &ok, true).status, "cancelled");
        let failed = activity_record("C:", started, &Err("denied".into()), false);
        assert_eq!((failed.status.as_str(), failed.error.as_str()), ("error", "denied"));
    }

    #[test]
    fn the_private_folder_is_made_for_its_owner_alone() {
        let dir = tempfile::tempdir().unwrap();
        let reports = dir.path().join("a").join("ssd-refresh");
        ensure_private_dir(&reports).unwrap();
        assert!(reports.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&reports).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        ensure_private_dir(&reports).unwrap();
    }

    /// On a real Windows machine (PLAN §6в, native acceptance): what this
    /// machine's disks are, which volumes are offered, the map of one, and a
    /// check of a folder with its map. Prints; asserts only what must hold
    /// everywhere. `OB_SSD_PROBE_VOLUME` (default `C:`), `OB_SSD_PROBE_DIR` (a
    /// folder to check), `OB_SSD_PROBE_OUT` (a folder for the report and the
    /// private folder test).
    #[cfg(windows)]
    #[test]
    #[ignore = "native: reads this machine's disks and a folder"]
    fn native_probe() {
        use own_backup_inventory::DiskInventory;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let disks = rt
            .block_on(async {
                own_backup_inventory::WindowsInventory::new()
                    .unwrap()
                    .enumerate_disks()
                    .await
            })
            .unwrap();
        for d in &disks {
            println!(
                "DISK {} | {} | {} | kind {:?}",
                d.device_id,
                d.model,
                d.media_type,
                disk_kind(d)
            );
        }
        for r in volume_rows(&disks, &disk_kind) {
            println!(
                "VOLUME {} | {:?} | size {} | used {} | system {} | disks {:?} | unsuitable {:?}",
                r.volume,
                r.file_system,
                r.size_bytes,
                r.used_bytes,
                r.is_system,
                r.disks.iter().map(|d| (d.number, d.model.clone(), d.media_type.clone())).collect::<Vec<_>>(),
                r.unsuitable
            );
        }
        let volume = std::env::var("OB_SSD_PROBE_VOLUME").unwrap_or_else(|_| "C:".into());
        let root = PathBuf::from(format!("{volume}\\"));
        println!("SERIAL {volume} {:?}", own_backup_refresh::scan::volume_serial(&root));
        match own_backup_refresh::scan::volume_map(&root) {
            Ok(map) => {
                let s = map.snapshot();
                println!(
                    "MAP {volume} | cells {} | cell_bytes {} | volume_bytes {} | totals {:?}",
                    s.cells.len(),
                    s.cell_bytes,
                    s.volume_bytes,
                    s.totals
                );
            }
            Err(e) => println!("MAP {volume} error: {e}"),
        }
        let (Ok(dir), Ok(out)) = (std::env::var("OB_SSD_PROBE_DIR"), std::env::var("OB_SSD_PROBE_OUT"))
        else {
            return;
        };
        let out = PathBuf::from(out);
        let private = out.join(format!("private-{}", std::process::id()));
        ensure_private_dir(&private).unwrap();
        let wrote = std::fs::write(private.join("probe.txt"), b"x");
        println!("PRIVATE {} | write as this user: {:?}", private.display(), wrote.map_err(|e| e.kind()));
        let dir = PathBuf::from(dir);
        let letter = dir.to_string_lossy().chars().next().unwrap();
        let map = Arc::new(Mutex::new(
            own_backup_refresh::scan::volume_map(Path::new(&format!("{letter}:\\"))).unwrap(),
        ));
        let report = out.join(format!("probe-{}.csv", std::process::id()));
        let settings = Settings {
            after_wait: std::time::Duration::from_secs(2),
            ..Settings::default()
        };
        let changes = Arc::new(Mutex::new(0usize));
        let on_progress = {
            let (map, changes) = (map.clone(), changes.clone());
            Arc::new(move |p: Progress| {
                let c = map.lock().unwrap().take_changes();
                *changes.lock().unwrap() += c.changes.len();
                println!(
                    "PROGRESS {} r{} | files {}/{} | bytes {}/{} | {:.0} MB/s | check {} slow {} errors {} | current {:?}",
                    p.stage, p.round, p.files_done, p.total_files, p.bytes_done, p.total_bytes,
                    p.mbps, p.check, p.slow, p.errors, c.current
                );
            }) as Arc<dyn Fn(Progress) + Send + Sync>
        };
        let summary = own_backup_refresh::scan::run(
            &dir,
            &report,
            &settings,
            &|| false,
            Some(map.clone()),
            on_progress,
        )
        .unwrap();
        println!(
            "SUMMARY {} | files {} measured {} skipped {} errors {} in_use {} | slow {} ({} B, {} slow B) | read {} | fast_after_wait {} | health {:?}",
            summary.status, summary.total_files, summary.measured_files, summary.skipped_files,
            summary.error_files, summary.in_use_files, summary.slow_files, summary.slow_file_bytes,
            summary.slow_bytes, summary.read_bytes, summary.fast_after_wait, summary.health
        );
        for f in &summary.slowest {
            println!("SLOW {} | {} B | {:.1} MB/s | min {:?}", f.path, f.size, f.mbps, f.min_mbps);
        }
        let snap = map.lock().unwrap().snapshot();
        println!("MAP AFTER | totals {:?} | changes sent {}", snap.totals, changes.lock().unwrap());
        println!("REPORT {} | {} B", report.display(), std::fs::metadata(&report).map(|m| m.len()).unwrap_or(0));
        assert!(summary.total_files > 0);
        assert!(snap.totals.ok + snap.totals.check + snap.totals.slow > 0, "the map saw nothing read");
    }
}
