//! The number a Linux disk's copies are named by (`disk1`), for a job saved
//! before the window gave numbers ([`crate::DiskSourceSpec::file_number`]).
//!
//! The rule is the window's (`orderDisks` in `diskNames.ts`): the real disks,
//! 1, 2, 3… in the order of their kernel names, digits compared as numbers;
//! device-mapper volumes have none. Both read one inventory, so a job gets
//! the number its disk is shown with.

// Only the Linux runner numbers disks; elsewhere the tests do.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::cmp::Ordering;

use own_backup_common::disk::DiskInfo;

/// `sda` < `sdb`, `nvme2n1` < `nvme10n1`.
fn natural(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let run = |s: &[u8]| s.iter().take_while(|c| c.is_ascii_digit()).count();
                let (n, m) = (run(a), run(b));
                let num = |s: &[u8]| {
                    let zeros = s.iter().take_while(|c| **c == b'0').count();
                    (s.len() - zeros, s[zeros..].to_vec())
                };
                match num(&a[..n]).cmp(&num(&b[..m])) {
                    Ordering::Equal => (a, b) = (&a[n..], &b[m..]),
                    other => return other,
                }
            }
            (Some(x), Some(y)) if x == y => (a, b) = (&a[1..], &b[1..]),
            (Some(x), Some(y)) => return x.cmp(y),
        }
    }
}

/// The number of the disk whose by-id name is `device`; `None` when it is not
/// among `disks`.
pub(crate) fn number_of(disks: &[DiskInfo], device: &str) -> Option<u32> {
    let mapped = |d: &DiskInfo| matches!(&d.partitions[..], [p] if !p.mapper_kind.is_empty());
    let name = |d: &DiskInfo| d.device_id.rsplit('/').next().unwrap_or("").to_string();
    let mut real: Vec<&DiskInfo> = disks
        .iter()
        .filter(|d| d.device_id.starts_with('/') && !mapped(d))
        .collect();
    real.sort_by(|a, b| natural(&name(a), &name(b)));
    real.iter()
        .position(|d| !device.is_empty() && d.stable_device == device)
        .map(|i| i as u32 + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(dev: &str, stable: &str) -> DiskInfo {
        serde_json::from_value(serde_json::json!({
            "device_id": dev, "stable_device": stable, "model": "", "serial": "",
            "size_bytes": 1, "sector_size_logical": 512, "sector_size_physical": 512,
            "media_type": "", "partition_table": own_backup_common::types::PartitionTable::Gpt,
            "disk_guid": "", "partitions": []
        }))
        .unwrap()
    }

    /// The same numbers as `orderDisks` in the window, whatever order the
    /// inventory listed them in.
    #[test]
    fn real_disks_are_numbered_by_kernel_name() {
        let disks = [
            disk("/dev/sdb", "/id/b"),
            disk("/dev/nvme10n1", "/id/n10"),
            disk("/dev/sda", "/id/a"),
            disk("/dev/nvme2n1", "/id/n2"),
            disk("/dev/nvme0n1", ""),
        ];
        assert_eq!(number_of(&disks, "/id/n2"), Some(2));
        assert_eq!(number_of(&disks, "/id/n10"), Some(3));
        assert_eq!(number_of(&disks, "/id/a"), Some(4));
        assert_eq!(number_of(&disks, "/id/b"), Some(5));
        assert_eq!(number_of(&disks, "/id/gone"), None);
        assert_eq!(number_of(&disks, ""), None, "a disk with no by-id name");
    }

    #[test]
    fn an_opened_container_takes_no_number() {
        let mut luks = disk("/dev/dm-0", "");
        luks.partitions = vec![serde_json::from_value(serde_json::json!({
            "index": 1, "offset_bytes": 0, "size_bytes": 1, "gpt_type_guid": "",
            "gpt_partition_guid": "", "filesystem": own_backup_common::types::FileSystem::Ext4,
            "volume_letter": null, "volume_label": "", "fs_uuid": "",
            "is_system": false, "is_boot": false, "mapper_kind": "crypt"
        }))
        .unwrap()];
        let disks = [luks, disk("/dev/sda", "/id/a")];
        assert_eq!(number_of(&disks, "/id/a"), Some(1));
    }
}
