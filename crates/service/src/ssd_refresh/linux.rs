//! The Linux side of `SsdRefresh`: the table is made from what is mounted.
//!
//! A volume is named by its mount point (`/`, `/home`), as on Windows by its
//! letter. A file system mounted at several places (bind mounts, btrfs
//! subvolumes) is one row. The disks under it are found through sysfs, down
//! through an opened LUKS container, LVM and RAID.

use std::collections::BTreeMap;
use std::path::Path;

use own_backup_common::disk::{DiskInfo, DiskKind, PartitionInfo};
use own_backup_common::linux_block::{self, MountEntry, SYS_CLASS_BLOCK};
use own_backup_common::types::FileSystem;
use own_backup_inventory::linux_kind::{self, LinuxDisk};
use own_backup_refresh::btrfs;
use own_backup_refresh::suitability::{self, Unsuitable};

use super::{DiskRow, VolumeRow};

/// `/home`, from what the window sends: an absolute path without anything to
/// resolve in it.
pub fn volume_name(volume: &str) -> Option<String> {
    let rest = volume.strip_prefix('/')?;
    let plain = rest.is_empty() || rest.split('/').all(|part| !matches!(part, "" | "." | ".."));
    (plain && !volume.contains('\0')).then(|| volume.to_string())
}

/// The mount point as one file name, as systemd names its mount units: `/`
/// becomes `-`, `/mnt/my-data` becomes `mnt-my\x2ddata`. Two mount points
/// never get the same name.
pub fn file_stem(volume: &str) -> String {
    let path = volume.trim_matches('/');
    if path.is_empty() {
        return "-".into();
    }
    let mut out = String::new();
    for (i, b) in path.bytes().enumerate() {
        match b {
            b'/' => out.push('-'),
            b'.' if i == 0 => out.push_str("\\x2e"),
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b':' | b'.' => out.push(b as char),
            b => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out
}

/// What the table asks of the machine.
struct Machine<'a> {
    /// The kernel's name of the device that is mounted (`nvme0n1p2`, `dm-0`).
    device: &'a dyn Fn(&MountEntry) -> Option<String>,
    /// Nothing else is mounted over it.
    on_top: &'a dyn Fn(&MountEntry) -> bool,
    /// Bytes of the device, and those in use.
    space: &'a dyn Fn(&str, &str) -> (u64, u64),
    disks: &'a dyn Fn(&str) -> Vec<Option<LinuxDisk>>,
    /// The btrfs mounted there is one that can be worked with.
    btrfs: &'a dyn Fn(&str) -> bool,
}

/// The volumes of this machine. `disks`: its inventory, for the labels.
pub fn volume_rows(disks: &[DiskInfo]) -> Vec<VolumeRow> {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let sys = Path::new(SYS_CLASS_BLOCK);
    let machine = Machine {
        device: &|m| mounted_device(m),
        on_top: &|m| {
            use std::os::unix::fs::MetadataExt;
            if m.fstype == "btrfs" {
                // One on several drives has no device here and is refused.
                let device = btrfs::device_name(Path::new(&m.mount_point));
                return device.is_none() || device == mounted_device(m);
            }
            std::fs::metadata(&m.mount_point)
                .is_ok_and(|s| linux_block::split_dev(s.dev()) == (m.major, m.minor))
        },
        space: &|name, at| {
            let sectors = std::fs::read_to_string(sys.join(name).join("size")).ok();
            let size = sectors.and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0) * 512;
            (size, used_bytes(at).unwrap_or(0))
        },
        disks: &|name| {
            let thin = linux_block::stack_below(sys, name).iter().any(|n| thin_pool(sys, n));
            let disks = linux_block::base_disks(sys, name);
            let disks = disks.iter().map(|d| {
                let mut disk = linux_kind::disk(sys, d)?;
                disk.kind.virtual_disk |= thin;
                Some(disk)
            });
            disks.collect()
        },
        btrfs: &|at| match btrfs::unsuitable(Path::new(at)) {
            Some(why) => {
                tracing::info!(volume = at, why, "SSD refresh: this btrfs is not offered");
                false
            }
            None => true,
        },
    };
    rows_of(&linux_block::parse_mountinfo(&mounts), disks, &machine)
}

fn rows_of(mounts: &[MountEntry], disks: &[DiskInfo], machine: &Machine<'_>) -> Vec<VolumeRow> {
    let mut volumes: BTreeMap<String, Vec<&MountEntry>> = BTreeMap::new();
    for m in mounts {
        // Packages of snap and discs: written once, nothing to move.
        if matches!(m.fstype.as_str(), "squashfs" | "erofs" | "iso9660" | "udf") {
            continue;
        }
        if let Some(name) = (machine.device)(m) {
            volumes.entry(name).or_default().push(m);
        }
    }
    let partitions: Vec<&PartitionInfo> = disks.iter().flat_map(|d| &d.partitions).collect();
    let mut rows: Vec<VolumeRow> = volumes
        .into_iter()
        .filter_map(|(name, mut at)| {
            let offered = matches!(at[0].fstype.as_str(), "ext4" | "btrfs" | "ntfs3" | "exfat" | "vfat");
            // Of the places it is mounted at: the whole file system before a
            // folder of it, the shortest path before the others.
            let whole = |m: &MountEntry| m.fs_root == "/" || m.fstype == "btrfs";
            at.sort_by_key(|m| (!whole(m), m.mount_point.len(), m.mount_point.clone()));
            let mut also: Vec<String> = match at[0].fstype.as_str() {
                "btrfs" => at.iter().map(|m| m.mount_point.clone()).collect(),
                _ => Vec::new(),
            };
            // A place that something else is mounted over leads to that. Of a
            // volume that is not offered anyway nothing depends on it.
            let m = at.into_iter().find(|m| !offered || (machine.on_top)(m))?;
            also.retain(|p| *p != m.mount_point);
            also.dedup();
            let info = partitions.iter().find(|p| p.kernel_device == format!("/dev/{name}"));
            if is_esp(m, info.copied()) {
                return None;
            }
            let (size_bytes, used_bytes) = (machine.space)(&name, &m.mount_point);
            let known = own_backup_inventory::linux::file_system(&m.fstype);
            let file_system = match (known, info) {
                // ntfs-3g mounts as `fuseblk`.
                (FileSystem::Unknown, Some(p)) => p.filesystem,
                (known, _) => known,
            };
            let under = (machine.disks)(&name);
            let kinds: Vec<Option<DiskKind>> = under.iter().map(|d| d.as_ref().map(|d| d.kind)).collect();
            Some(VolumeRow {
                volume: m.mount_point.clone(),
                also,
                label: info.map(|p| p.volume_label.clone()).unwrap_or_default(),
                file_system,
                // The three share one name in the inventory, and only the
                // last can move a file's data.
                fs_name: match m.fstype.as_str() {
                    old @ ("ext2" | "ext3") => old.into(),
                    _ => String::new(),
                },
                size_bytes,
                used_bytes,
                is_system: m.mount_point == "/",
                disks: under
                    .into_iter()
                    .flatten()
                    .map(|d| DiskRow { number: None, model: d.model, media_type: d.media_type })
                    .collect(),
                unsuitable: suitability::judge(
                    offered && suitability::file_system_supported(file_system),
                    &kinds,
                )
                .err()
                .map(|why| match (why, file_system) {
                    // ntfs-3g, or the kernel's driver before and after ntfs3.
                    (Unsuitable::FileSystem, FileSystem::Ntfs) => Unsuitable::NtfsDriver,
                    (why, _) => why,
                })
                .or_else(|| {
                    let refused = m.fstype == "btrfs" && !(machine.btrfs)(&m.mount_point);
                    refused.then_some(Unsuitable::BtrfsLayout)
                }),
                last: None,
            })
        })
        .collect();
    rows.sort_by(|a, b| a.volume.cmp(&b.volume));
    rows
}

/// The EFI system partition: Windows gives it no letter, and nobody looks for
/// it here either.
fn is_esp(m: &MountEntry, info: Option<&PartitionInfo>) -> bool {
    m.fstype == "vfat"
        && (matches!(m.mount_point.as_str(), "/boot/efi" | "/efi")
            || info.is_some_and(|p| p.gpt_type_guid.eq_ignore_ascii_case(linux_block::ESP_TYPE_GUID)))
}

fn mounted_device(m: &MountEntry) -> Option<String> {
    if m.major != 0 {
        let link = std::fs::read_link(format!("/sys/dev/block/{}:{}", m.major, m.minor)).ok()?;
        return Some(link.file_name()?.to_string_lossy().into_owned());
    }
    // btrfs has a device number of its own.
    m.source.starts_with("/dev/").then(|| linux_block::kernel_name(Path::new(&m.source)))?
}

fn used_bytes(at: &str) -> Option<u64> {
    let path = std::ffi::CString::new(at).ok()?;
    // SAFETY: plain data, filled by the call.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: the path ends with NUL.
    if unsafe { libc::statvfs(path.as_ptr(), &mut s) } != 0 {
        return None;
    }
    Some((s.f_blocks as u64).saturating_sub(s.f_bfree as u64) * s.f_frsize as u64)
}

/// A pool that thin LVM volumes take their blocks from. A move would take new
/// ones while the old ones stay taken: the pool can run full, and where the
/// data lies on the drive is not told.
fn thin_pool(sys: &Path, name: &str) -> bool {
    std::fs::read_to_string(sys.join(name).join("dm/uuid")).is_ok_and(|u| {
        let u = u.trim();
        u.starts_with("LVM-") && (u.ends_with("-tpool") || u.ends_with("-pool"))
    })
}

/// The device mounted at `volume`.
pub fn device_of(volume: &str) -> Option<String> {
    own_backup_refresh::linux::device_name(Path::new(volume))
}

/// Whether a job's `source` copies the device `name`: the device itself, what
/// it lies on (the partition with the LUKS container) or what lies on it. Two
/// volumes of one LVM group are not each other's.
pub fn copies_device(name: &str, source: &str) -> bool {
    let sys = Path::new(SYS_CLASS_BLOCK);
    let Some(source) = linux_block::kernel_name(Path::new(source)) else {
        return false;
    };
    let under = |a: &str, b: &str| {
        let whole = linux_block::parent_disk(sys, a);
        linux_block::stack_below(sys, a).iter().any(|n| n == b) || whole.as_deref() == Some(b)
    };
    under(name, &source) || under(&source, name)
}

/// LVM snapshots of the device `name`. Each keeps what a refresh moves in
/// its own space, and is lost when that runs full. LVM puts a layer under the
/// volume then, which the volume and all its snapshots lie on.
pub fn lvm_snapshots(name: &str) -> usize {
    snapshots_in(Path::new(SYS_CLASS_BLOCK), name)
}

fn snapshots_in(sys: &Path, name: &str) -> usize {
    let names = |of: &str, dir: &str| -> Vec<String> {
        let entries = std::fs::read_dir(sys.join(of).join(dir)).into_iter().flatten().flatten();
        entries.map(|e| e.file_name().to_string_lossy().into_owned()).collect()
    };
    let is_real = |n: &String| {
        std::fs::read_to_string(sys.join(n).join("dm/uuid")).is_ok_and(|u| u.trim().ends_with("-real"))
    };
    let layers = names(name, "slaves").into_iter().filter(is_real);
    layers.map(|layer| names(&layer, "holders").iter().filter(|n| *n != name).count()).sum()
}

/// Runs on its battery now: no supply is connected. A battery of a mouse is
/// not the computer's.
pub fn on_battery(power_supply: &Path) -> bool {
    let read = |p: &Path, f: &str| {
        std::fs::read_to_string(p.join(f)).map(|s| s.trim().to_string()).unwrap_or_default()
    };
    let supplies: Vec<_> = std::fs::read_dir(power_supply)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| read(p, "scope") != "Device")
        .collect();
    let batteries: Vec<_> = supplies.iter().filter(|p| read(p, "type") == "Battery").collect();
    let connected = supplies.iter().any(|p| read(p, "type") != "Battery" && read(p, "online") == "1");
    !connected && batteries.iter().any(|p| read(p, "status") == "Discharging")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_volume_is_named_by_its_mount_point() {
        for good in ["/", "/home", "/run/media/user/My Disk"] {
            assert_eq!(volume_name(good).as_deref(), Some(good));
        }
        for bad in ["", "home", "C:", "/home/", "//", "/a//b", "/a/../b", "/./a", "/a\0b"] {
            assert_eq!(volume_name(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn each_mount_point_has_a_file_name_of_its_own() {
        let names = ["/", "/root", "/mnt/a", "/mnt-a", "/mnt/.x", "/.x", "/диск", "/a\\x2db", "/a-b"].map(file_stem);
        assert_eq!(names[..5], ["-", "root", "mnt-a", "mnt\\x2da", "mnt-.x"]);
        let mut unique = names.to_vec();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), names.len());
        assert!(names.iter().all(|n| !n.contains('/') && n != "." && n != ".."));
    }

    const MOUNTS: &str = "\
26 1 259:3 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p3 rw
27 26 259:1 / /boot/efi rw - vfat /dev/nvme0n1p1 rw
28 26 259:3 /var/lib/data /srv rw - ext4 /dev/nvme0n1p3 rw
30 26 0:24 /@home /home rw - btrfs /dev/mapper/home rw
31 26 0:24 /@ /mnt/all rw - btrfs /dev/mapper/home rw
32 26 8:1 / /mnt/usb rw - ext4 /dev/sda1 rw
33 26 8:17 / /mnt/old rw - ext3 /dev/sdb1 rw
34 26 8:18 / /mnt/over rw - ext4 /dev/sdb2 rw
35 34 8:19 / /mnt/over rw - ext4 /dev/sdb3 rw
36 26 8:18 / /mnt/seen rw - ext4 /dev/sdb2 rw
37 26 8:20 / /mnt/win rw - fuseblk /dev/sdb4 rw
40 26 7:1 / /snap/core rw - squashfs /dev/loop1 ro
41 26 0:55 / /tmp rw - tmpfs tmpfs rw
42 26 8:33 / /mnt/disk rw - ext4 /dev/sdc1 rw
43 26 0:61 / /mnt/two rw - btrfs /dev/mapper/two rw
44 26 252:5 / /mnt/films rw - ntfs3 /dev/dm-5 rw
45 26 8:21 / /mnt/share rw - exfat /dev/sdb5 rw
46 26 8:22 / /mnt/xfs rw - xfs /dev/sdb6 rw
";

    #[test]
    fn the_table_is_made_of_what_is_mounted() {
        let device = |m: &MountEntry| match (m.major, m.source.strip_prefix("/dev/")) {
            (0, Some("mapper/home")) => Some("dm-0".to_string()),
            (0, Some("mapper/two")) => Some("dm-1".to_string()),
            (0, _) => None,
            (_, name) => name.map(String::from),
        };
        let on_top = |m: &MountEntry| !(m.mount_point == "/mnt/over" && m.minor == 18);
        let disk = |solid, external| LinuxDisk {
            kind: DiskKind { solid_state: Some(solid), external, virtual_disk: false },
            media_type: "SSD".into(),
            model: "Drive".into(),
        };
        let disks = |name: &str| match name {
            "sda1" => vec![Some(disk(true, true))],
            "sdc1" => vec![Some(disk(false, false))],
            "sdb3" => vec![Some(disk(true, false)), None],
            _ => vec![Some(disk(true, false))],
        };
        let machine = Machine { device: &device, on_top: &on_top, space: &|_, _| (100, 40), disks: &disks, btrfs: &|at| at != "/mnt/two" };
        let inventory: DiskInfo = serde_json::from_value(serde_json::json!({
            "device_id": "/dev/sdb", "model": "", "serial": "", "size_bytes": 1, "sector_size_logical": 512,
            "sector_size_physical": 512, "media_type": "", "partition_table": "gpt", "disk_guid": "",
            "partitions": [{
                "index": 4, "offset_bytes": 0, "size_bytes": 1, "gpt_type_guid": "", "gpt_partition_guid": "",
                "filesystem": "ntfs", "volume_letter": null, "volume_label": "Work", "fs_uuid": "",
                "is_system": false, "is_boot": false, "kernel_device": "/dev/sdb4",
            }],
        }))
        .unwrap();
        let rows = rows_of(&linux_block::parse_mountinfo(MOUNTS), &[inventory], &machine);
        let of = |v: &str| rows.iter().find(|r| r.volume == v).unwrap_or_else(|| panic!("{v}"));
        let names: Vec<&str> = rows.iter().map(|r| r.volume.as_str()).collect();
        assert_eq!(names, ["/", "/home", "/mnt/disk", "/mnt/films", "/mnt/old", "/mnt/over", "/mnt/seen", "/mnt/share", "/mnt/two", "/mnt/usb", "/mnt/win", "/mnt/xfs"]);
        assert_eq!(of("/").unsuitable, None);
        assert!(of("/").is_system && !of("/mnt/seen").is_system);
        assert_eq!((of("/").size_bytes, of("/").used_bytes), (100, 40));
        assert_eq!((of("/home").file_system, of("/home").unsuitable), (FileSystem::Btrfs, None));
        assert_eq!((&of("/home").also[..], &of("/").also[..]), (&["/mnt/all".to_string()][..], &[][..]));
        assert_eq!(of("/mnt/two").unsuitable, Some(Unsuitable::BtrfsLayout));
        assert_eq!((of("/mnt/old").fs_name.as_str(), of("/mnt/old").unsuitable), ("ext3", Some(Unsuitable::FileSystem)));
        assert_eq!(of("/mnt/seen").unsuitable, None, "the place that is not covered");
        assert_eq!(of("/mnt/over").unsuitable, Some(Unsuitable::NoDisk));
        assert_eq!(of("/mnt/usb").unsuitable, Some(Unsuitable::External));
        assert_eq!(of("/mnt/disk").unsuitable, Some(Unsuitable::Hdd));
        assert_eq!((of("/mnt/win").file_system, of("/mnt/win").label.as_str()), (FileSystem::Ntfs, "Work"));
        assert_eq!(of("/mnt/win").unsuitable, Some(Unsuitable::NtfsDriver));
        assert_eq!((of("/mnt/films").file_system, of("/mnt/films").unsuitable), (FileSystem::Ntfs, None));
        assert_eq!((of("/mnt/share").file_system, of("/mnt/share").unsuitable), (FileSystem::ExFat, None));
        assert_eq!(of("/mnt/xfs").unsuitable, Some(Unsuitable::FileSystem));
    }

    #[test]
    fn the_snapshots_of_a_volume_are_those_on_its_layer() {
        let dir = tempfile::tempdir().unwrap();
        let sys = dir.path();
        let link = |of: &str, kind: &str, to: &str| {
            let at = sys.join(of).join(kind);
            std::fs::create_dir_all(&at).unwrap();
            std::fs::write(at.join(to), "").unwrap();
        };
        // dm-0: the volume; dm-1: its layer; dm-2, dm-4: snapshots.
        link("dm-0", "slaves", "dm-1");
        for over in ["dm-0", "dm-2", "dm-4"] {
            link("dm-1", "holders", over);
        }
        std::fs::create_dir_all(sys.join("dm-1/dm")).unwrap();
        std::fs::write(sys.join("dm-1/dm/uuid"), "LVM-abc-real\n").unwrap();
        link("dm-7", "slaves", "sda2");
        assert_eq!((snapshots_in(sys, "dm-0"), snapshots_in(sys, "dm-7"), snapshots_in(sys, "sda2")), (2, 0, 0));
    }

    #[test]
    fn a_computer_on_its_battery_is_told_from_one_that_is_connected() {
        let dir = tempfile::tempdir().unwrap();
        let set = |name: &str, files: &[(&str, &str)]| {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
            files.iter().for_each(|(f, text)| std::fs::write(dir.path().join(name).join(f), text).unwrap());
        };
        assert!(!on_battery(dir.path()), "a desktop");
        assert!(!on_battery(&dir.path().join("none")));
        set("mouse", &[("type", "Battery\n"), ("scope", "Device\n"), ("status", "Discharging\n")]);
        assert!(!on_battery(dir.path()), "the battery of a mouse");
        set("BAT0", &[("type", "Battery\n"), ("status", "Discharging\n")]);
        set("AC", &[("type", "Mains\n"), ("online", "0\n")]);
        assert!(on_battery(dir.path()));
        set("AC", &[("online", "1\n")]);
        assert!(!on_battery(dir.path()));
    }

    /// The table of this machine: prints it.
    #[tokio::test]
    #[ignore = "native: reads this machine's mounts and sysfs"]
    async fn native_table() {
        use own_backup_inventory::DiskInventory;
        let disks = own_backup_inventory::LinuxInventory::new().enumerate_disks().await.unwrap();
        for r in volume_rows(&disks) {
            println!(
                "{} | {} | {:?}{} | {} of {} | {:?} | {:?} | on {:?}, copied by itself {} | snapshots {}",
                r.volume, r.label, r.file_system, r.fs_name, r.used_bytes, r.size_bytes,
                r.disks.iter().map(|d| format!("{} {}", d.model, d.media_type)).collect::<Vec<_>>(),
                r.unsuitable, device_of(&r.volume),
                device_of(&r.volume).is_some_and(|d| copies_device(&d, &format!("/dev/{d}"))),
                device_of(&r.volume).map_or(0, |d| lvm_snapshots(&d)),
            );
        }
        println!("battery {}", on_battery(Path::new("/sys/class/power_supply")));
    }
}
