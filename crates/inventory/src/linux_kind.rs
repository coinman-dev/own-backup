//! What a Linux disk is — solid state or not, inside the machine or attached
//! from outside, one drive or a virtual one — for deciding what may be done
//! with it: the counterpart of `win_disks::disk_kind`.
//!
//! sysfs says all of it: `queue/rotational`, and the disk's place in the tree
//! of devices, which names every bus between it and the processor. `lsblk`'s
//! `ROTA` alone would do for the first only. The sysfs folder of block devices
//! is a parameter, so that all of it runs against a made-up tree in tests.

use std::path::Path;

use own_backup_common::disk::DiskKind;

/// A disk's kind, and the same in words for showing: "NVMe SSD", "SATA HDD".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxDisk {
    pub kind: DiskKind,
    pub media_type: String,
    pub model: String,
}

fn read(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

/// The disk `name` (`nvme0n1`, `sda`; not a partition). `None`: there is no
/// such disk.
pub fn disk(sys_class_block: &Path, name: &str) -> Option<LinuxDisk> {
    let real = std::fs::canonicalize(sys_class_block.join(name)).ok()?;
    let place = real.to_string_lossy().into_owned();
    let nvme = name.starts_with("nvme");
    let bus = if nvme {
        "NVMe"
    } else if place.contains("/usb") {
        "USB"
    } else if place.contains("/mmc_host/") {
        "SD"
    } else if place.contains("/ata") {
        "SATA"
    } else {
        ""
    };
    let solid_state = match read(&real.join("queue/rotational")).as_deref() {
        Some("0") => Some(true),
        Some("1") => Some(false),
        _ => None,
    };
    // USB, FireWire, a card; media that can be taken out; a drive behind a
    // port the firmware calls external (Thunderbolt).
    let external = ["/usb", "/fw", "/mmc_host/"].iter().any(|bus| place.contains(bus))
        || read(&real.join("removable")).as_deref() == Some("1")
        || real
            .ancestors()
            .skip(1)
            .take_while(|p| p.file_name().is_some_and(|n| n != "devices"))
            .any(|p| read(&p.join("removable")).as_deref() == Some("removable"));
    let kind = DiskKind {
        solid_state,
        external,
        virtual_disk: if nvme { !nvme_on_pci(&real) } else { is_virtual(&place) },
    };
    let head = match solid_state {
        // A virtual disk says anything (virtio: that it spins).
        _ if kind.virtual_disk => "",
        Some(true) => "SSD",
        Some(false) => "HDD",
        None => "",
    };
    Some(LinuxDisk {
        kind,
        media_type: [bus, head].iter().filter(|w| !w.is_empty()).copied().collect::<Vec<_>>().join(" "),
        model: read(&real.join("device/model")).unwrap_or_default(),
    })
}

/// A loop device, an exported image (nbd), memory (zram), device-mapper that
/// nothing is under; a disk a hypervisor gives (virtio, Xen, Hyper-V); an
/// iSCSI target. What they are made of is not known.
fn is_virtual(place: &str) -> bool {
    let under = |bus: &str| place.split('/').any(|part| part.starts_with(bus));
    place.contains("/devices/virtual/")
        || under("virtio")
        || under("vbd-")
        || under("VMBUS")
        || under("vmbus")
        || (under("session") && under("target"))
}

/// An NVMe drive in this machine, not one of a network (`tcp`, `rdma`, `fc`,
/// `loop`). A drive that could have several paths is shown under
/// `/devices/virtual/nvme-subsystem`: its controllers are asked then.
fn nvme_on_pci(disk: &Path) -> bool {
    let local = |controller: &Path| read(&controller.join("transport")).as_deref() == Some("pcie");
    let Some(parent) = disk.parent() else { return false };
    if parent.join("transport").exists() {
        return local(parent);
    }
    let Ok(entries) = std::fs::read_dir(parent) else { return false };
    let controllers: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("transport").exists())
        .collect();
    !controllers.is_empty() && controllers.iter().all(|c| local(c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    struct Tree(tempfile::TempDir);

    impl Tree {
        /// A disk at `place` under `/sys/devices` with these files.
        fn disk(&self, place: &str, files: &[(&str, &str)]) -> String {
            let at = self.0.path().join("devices").join(place);
            std::fs::create_dir_all(&at).unwrap();
            for (name, text) in files {
                let file = at.join(name);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, format!("{text}\n")).unwrap();
            }
            let name = at.file_name().unwrap().to_str().unwrap().to_string();
            std::fs::create_dir_all(self.sys()).unwrap();
            symlink(&at, self.sys().join(&name)).unwrap();
            name
        }
        fn sys(&self) -> PathBuf {
            self.0.path().join("class/block")
        }
    }

    const FLASH: (&str, &str) = ("queue/rotational", "0");
    const SPINS: (&str, &str) = ("queue/rotational", "1");
    const PCI: &str = "pci0000:00/0000:00:1d.0/0000:08:00.0";

    #[test]
    fn a_disk_is_what_its_place_says() {
        let tree = Tree(tempfile::tempdir().unwrap());
        let is = |place: &str, files: &[(&str, &str)]| {
            let name = tree.disk(place, files);
            let d = disk(&tree.sys(), &name).unwrap();
            (d.media_type, d.kind.solid_state, d.kind.external, d.kind.virtual_disk)
        };
        let ata = "pci0000:00/0000:00:17.0/ata2/host1/target1:0:0/1:0:0:0/block";
        let nvme = [FLASH, ("removable", "0"), ("../transport", "pcie"), ("device/model", "Some  Drive ")];
        assert_eq!(is(&format!("{PCI}/nvme/nvme0/nvme0n1"), &nvme), ("NVMe SSD".into(), Some(true), false, false));
        assert_eq!(disk(&tree.sys(), "nvme0n1").unwrap().model, "Some Drive");
        assert_eq!(is(&format!("{ata}/sda"), &[FLASH]), ("SATA SSD".into(), Some(true), false, false));
        assert_eq!(is(&format!("{ata}/sdb"), &[SPINS]), ("SATA HDD".into(), Some(false), false, false));
        assert_eq!(is(&format!("{ata}/sdc"), &[]), ("SATA".into(), None, false, false));
        let usb = "pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0/block/sdd";
        assert_eq!(is(usb, &[FLASH]), ("USB SSD".into(), Some(true), true, false));
        assert!(is("pci0000:00/0000:00:1a.0/mmc_host/mmc0/mmc0:1/block/mmcblk0", &[FLASH]).2);
        // A drive in a Thunderbolt box: the port says it can be taken away.
        let bolt = "pci0000:00/0000:00:07.0/0000:2b:00.0/nvme/nvme3/nvme3n1";
        let files = [FLASH, ("../transport", "pcie"), ("../../../removable", "removable")];
        assert_eq!(is(bolt, &files), ("NVMe SSD".into(), Some(true), true, false));
        // The bus itself says "fixed" of the drives inside.
        let inside = "pci0000:00/0000:00:08.0/0000:2c:00.0/nvme/nvme4/nvme4n1";
        let files = [FLASH, ("../transport", "pcie"), ("../../../removable", "fixed")];
        assert!(!is(inside, &files).2);
    }

    #[test]
    fn what_is_not_one_drive_is_virtual() {
        let tree = Tree(tempfile::tempdir().unwrap());
        let is = |place: &str, files: &[(&str, &str)]| {
            let name = tree.disk(place, files);
            disk(&tree.sys(), &name).unwrap().kind.virtual_disk
        };
        for place in [
            "virtual/block/loop0",
            "virtual/block/nbd3",
            "pci0000:00/0000:00:01.0/virtio0/block/vda",
            "pci0000:00/0000:00:02.0/virtio1/host2/target2:0:0/2:0:0:1/block/sdx",
            "vbd-51712/block/xvda",
            "platform/host9/session1/target9:0:0/9:0:0:1/block/sdy",
        ] {
            assert!(is(place, &[FLASH]), "{place}");
        }
        assert!(is("virtual/nvme-fabrics/ctl/nvme5/nvme5n1", &[FLASH, ("../transport", "tcp")]));
        // One drive with a multipath head: its controllers are links.
        let head = |n: u32, transport: &str| {
            let place = format!("virtual/nvme-subsystem/nvme-subsys{n}/nvme{n}n1");
            let name = tree.disk(&place, &[FLASH, (&format!("../nvme{n}/transport"), transport)]);
            disk(&tree.sys(), &name).unwrap().kind
        };
        assert!(!head(6, "pcie").virtual_disk);
        assert!(head(7, "rdma").virtual_disk);
        assert_eq!(disk(&tree.sys(), "sdq"), None);
    }

    /// The disks of this machine: prints what each is.
    #[test]
    #[ignore = "native: reads this machine's sysfs"]
    fn native_disks() {
        let sys = Path::new(own_backup_common::linux_block::SYS_CLASS_BLOCK);
        for e in std::fs::read_dir(sys).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !own_backup_common::linux_block::is_partition(sys, &name) {
                println!("{name}: {:?} on {:?}", disk(sys, &name), own_backup_common::linux_block::base_disks(sys, &name));
            }
        }
    }
}
