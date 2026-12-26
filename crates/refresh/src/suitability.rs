//! Which volumes are offered (owner, 25.12): those on internal solid-state
//! disks only, with a file system that moves files for us — NTFS on Windows
//! (`FSCTL_MOVE_FILE`), ext4 (`EXT4_IOC_MOVE_EXT`) and btrfs (balance; owner,
//! 26.12) on Linux; there also NTFS, exFAT and FAT32 (owner, 26.12), whose
//! files are written anew where they lie. A disk that
//! spins gains nothing, one attached from outside may sit behind a slow
//! bridge (USB 2.0 makes every file "slow"), and of a virtual disk nobody
//! knows what it is made of. Volumes on spinning disks are not listed at all
//! (owner, 26.12); the rest are greyed out, with the reason.

use own_backup_common::disk::DiskKind;
use own_backup_common::types::FileSystem;
use serde::{Deserialize, Serialize};

/// Why a volume is not offered. The window says it in its language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unsuitable {
    /// Its disks could not be asked what they are.
    NoDisk,
    /// On a virtual disk, an iSCSI target (a mounted backup image among
    /// them) or Storage Spaces.
    Virtual,
    /// On a disk attached from outside: USB, FireWire, a memory card.
    External,
    /// On a spinning disk.
    Hdd,
    /// The disk did not say whether it is solid state.
    UnknownType,
    /// The file system cannot move a file's data for us.
    FileSystem,
    /// A btrfs on several drives, or with chunks laid out in a way that is
    /// not known here.
    BtrfsLayout,
    /// Linux: an NTFS mounted by `ntfs-3g`, a program, and not by the driver
    /// `ntfs3` of the kernel, which tells where a file lies.
    NtfsDriver,
}

/// The file systems this platform's refresh works with.
pub fn file_system_supported(fs: FileSystem) -> bool {
    if cfg!(windows) {
        fs == FileSystem::Ntfs
    } else {
        matches!(fs, FileSystem::Ext4 | FileSystem::Btrfs | FileSystem::Ntfs | FileSystem::ExFat | FileSystem::Fat32)
    }
}

/// Whether a volume may be checked and refreshed. `disks`: what each disk
/// under it is (`None`: it did not answer). The reason given is the first
/// that applies, the disk's before the file system's: "USB" says more about
/// a FAT32 stick than "not NTFS".
pub fn judge(file_system_ok: bool, disks: &[Option<DiskKind>]) -> Result<(), Unsuitable> {
    if disks.is_empty() || disks.iter().any(Option::is_none) {
        return Err(Unsuitable::NoDisk);
    }
    let kinds: Vec<DiskKind> = disks.iter().flatten().copied().collect();
    if kinds.iter().any(|k| k.virtual_disk) {
        return Err(Unsuitable::Virtual);
    }
    // Before "external": a spinning disk is not listed, whatever its cable.
    if kinds.iter().any(|k| k.solid_state == Some(false)) {
        return Err(Unsuitable::Hdd);
    }
    if kinds.iter().any(|k| k.external) {
        return Err(Unsuitable::External);
    }
    if kinds.iter().any(|k| k.solid_state.is_none()) {
        return Err(Unsuitable::UnknownType);
    }
    if !file_system_ok {
        return Err(Unsuitable::FileSystem);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SSD: DiskKind = DiskKind {
        solid_state: Some(true),
        external: false,
        virtual_disk: false,
    };

    #[test]
    fn an_internal_ssd_with_the_right_file_system_is_offered() {
        assert_eq!(judge(true, &[Some(SSD)]), Ok(()));
        // A volume spanning two internal SSDs.
        assert_eq!(judge(true, &[Some(SSD), Some(SSD)]), Ok(()));
    }

    #[test]
    fn every_other_volume_says_why_not() {
        let hdd = DiskKind {
            solid_state: Some(false),
            ..SSD
        };
        let usb = DiskKind {
            external: true,
            ..SSD
        };
        let image = DiskKind {
            virtual_disk: true,
            ..SSD
        };
        let unknown = DiskKind {
            solid_state: None,
            ..SSD
        };
        assert_eq!(judge(true, &[]), Err(Unsuitable::NoDisk));
        assert_eq!(judge(true, &[Some(SSD), None]), Err(Unsuitable::NoDisk));
        assert_eq!(judge(true, &[Some(hdd)]), Err(Unsuitable::Hdd));
        assert_eq!(judge(true, &[Some(SSD), Some(hdd)]), Err(Unsuitable::Hdd));
        assert_eq!(judge(false, &[Some(usb)]), Err(Unsuitable::External));
        let usb_hdd = DiskKind {
            external: true,
            ..hdd
        };
        assert_eq!(judge(true, &[Some(usb_hdd)]), Err(Unsuitable::Hdd));
        assert_eq!(judge(true, &[Some(image)]), Err(Unsuitable::Virtual));
        assert_eq!(judge(true, &[Some(unknown)]), Err(Unsuitable::UnknownType));
        assert_eq!(judge(false, &[Some(SSD)]), Err(Unsuitable::FileSystem));
    }

    #[test]
    fn reasons_reach_the_window_as_words_it_knows() {
        let text = serde_json::to_string(&Unsuitable::UnknownType).unwrap();
        assert_eq!(text, "\"unknown_type\"");
    }

    #[test]
    fn the_platform_decides_the_file_system() {
        assert!(file_system_supported(FileSystem::Ntfs));
        assert_eq!(file_system_supported(FileSystem::Ext4), !cfg!(windows));
        assert_eq!(file_system_supported(FileSystem::ExFat), !cfg!(windows));
        assert!(!file_system_supported(FileSystem::ReFs));
    }
}
