#!/usr/bin/env bash
# Linux acceptance of «Обновление SSD» (PLAN 6в, stage 5). Run as root inside
# a stand guest with the package installed and its service running:
#
#   linux-vm.py up --disks 3 --size 4 --bus nvme,sata-ssd,sata-hdd
#   sudo scripts/lab/linux-ssd-refresh-scenario.sh LAB [ext4|btrfs|ntfs|exfat]
#
# LAB is `cargo build --release -p own-backup-service --example ssd_refresh_lab`.
# The three disks are wiped. On the NVMe disk lies a logical volume with ext4;
# under it a device-mapper `delay` makes the places of its files, and only
# those, answer reads after 0.1 s: old data that reads slowly. A file that is
# moved is fast (on btrfs often not: a chunk that was emptied is used again,
# and the delay stays with the place). NTFS and exFAT are written anew where they
# lie: over the slow disk lies a device-mapper `snapshot`, which gives what was
# written since from another place, fast, as an SSD does. The btrfs has the
# subvolumes @ and @home and a snapshot. LAB then drives the service: copies, check, refresh, stop,
# the service stopped and killed in the middle, restore of both copies.
# Each check prints `CHECK <id> PASS|FAIL <text>`; the exit code is the number
# of FAILs. Evidence: /var/tmp/obk-ssd-evidence.
set -uo pipefail
LAB=$(readlink -f "${1:?the ssd_refresh_lab program}")
FS=${2:-ext4}
IN_PLACE=
case $FS in
ext4) DELAY=100 ;;
btrfs) DELAY=80; export OB_LAB_SUBVOL=@ ;;
ntfs | exfat) DELAY=100 IN_PLACE=1 ;;
*) echo "ext4, btrfs, ntfs or exfat" >&2; exit 2 ;;
esac
[[ $(id -u) -eq 0 ]] || { echo "run as root" >&2; exit 2; }
systemctl is-active -q own-backup || { echo "the service is not running" >&2; exit 2; }
disk() { lsblk -dnpo NAME,SERIAL | awk -v s="ob-data-$1" '$2==s {print $1}'; }
NVME=$(disk 1) SSD=$(disk 2) HDD=$(disk 3)
install -m 755 "$LAB" /usr/local/bin/ob-ssd-lab && LAB=/usr/local/bin/ob-ssd-lab # `nobody` runs it too
for d in "$NVME" "$SSD" "$HDD"; do [[ -b $d ]] || { echo "a disk is missing" >&2; exit 2; }; done
EV=/var/tmp/obk-ssd-evidence S=/mnt/ob-slow
FAILS=0
rm -rf "$EV" && mkdir -p "$EV" "$S" /mnt/ob-other /mnt/ob-img /mnt/ob-hdd
check() { # id verdict text...
    local id=$1 verdict=$2
    shift 2
    [[ $verdict == FAIL ]] && FAILS=$((FAILS + 1))
    printf 'CHECK %-24s %-4s %s\n' "$id" "$verdict" "$*" | tee -a "$EV/summary.txt"
}
verdict() { if [[ $1 -eq 0 ]]; then echo PASS; else echo FAIL; fi; }
ask() { "$LAB" "$1" 2>&1; }
# btrfs has addresses of its own; its chunks tell where on the device they are.
on_device() {
    [[ $FS == btrfs ]] || { cat; return; }
    python3 -c '
import re, sys
chunks, at = [], 0
for line in open(sys.argv[1]):
    if m := re.search(r"CHUNK_ITEM (\d+)\)", line): at = int(m[1])
    elif m := re.search(r"length (\d+) owner", line): size = int(m[1])
    elif m := re.search(r"stripe 0 devid 1 offset (\d+)", line): chunks.append((at, size, int(m[1])))
for line in sys.stdin:
    a, b = map(int, line.split())
    start, _, place = next(c for c in chunks if c[0] <= a * 512 < c[0] + c[1])
    print(a + (place - start) // 512, b + (place - start) // 512)' "$EV/chunks"
}

# LVM must see the physical volume through the delay only.
printf 'devices { global_filter = [ "a|^/dev/mapper/obpv$|", "r|.*|" ] }\n' >/etc/lvm/lvmlocal.conf
for m in "$S" /mnt/ob-other /mnt/ob-img /mnt/ob-hdd; do mountpoint -q "$m" && umount -R "$m"; done
dmsetup ls | awk '/^obslow-/ {print $1}' | xargs -r dmsetup remove --force >/dev/null 2>&1
dmsetup remove --retry obpv >/dev/null 2>&1
dmsetup remove --retry obold >/dev/null 2>&1
wipefs -a -q "$NVME"* "$SSD"* "$HDD"* 2>/dev/null
(
    set -e
    modprobe dm-delay
    if [[ $IN_PLACE ]]; then
        parted -s "$NVME" mklabel gpt mkpart ob-pv 1MiB 2400MiB mkpart ob-new 2400MiB 100%
    else
        parted -s "$NVME" mklabel gpt mkpart ob-pv 1MiB 100%
    fi
    parted -s "$SSD" mklabel gpt mkpart ob-other ext4 1MiB 1537MiB mkpart ob-img ext4 1537MiB 100%
    parted -s "$HDD" mklabel gpt mkpart ob-hdd ext4 1MiB 100%
    udevadm settle
    P=$(lsblk -lnpo NAME "$NVME" | sed -n 2p)
    N=$(blockdev --getsz "$P")
    dmsetup create obpv --table "0 $N linear $P 0"
    pvcreate -ff -y /dev/mapper/obpv
    vgcreate obslow /dev/mapper/obpv
    lvcreate -y -Wy -Zy -L 1536M -n slow obslow
    if [[ $FS == btrfs ]]; then
        mkfs.btrfs -q -f /dev/obslow/slow
        mount /dev/obslow/slow "$S"
        btrfs -q subvolume create "$S/@"; btrfs -q subvolume create "$S/@home"
        umount "$S"
        mount -o subvol=@ /dev/obslow/slow "$S"
        mkdir "$S/home" && mount -o subvol=@home /dev/obslow/slow "$S/home"
        echo person >"$S/home/person"
    elif [[ $FS == ntfs ]]; then
        mkfs.ntfs -q -Q -F -L Films /dev/obslow/slow
        mount -t ntfs3 /dev/obslow/slow "$S"
    elif [[ $FS == exfat ]]; then
        mkfs.exfat -L Films /dev/obslow/slow
        mount -t exfat /dev/obslow/slow "$S"
    else
        mkfs.ext4 -q -F /dev/obslow/slow
        mount /dev/obslow/slow "$S"
    fi
    mkfs.ext4 -q -F /dev/disk/by-partlabel/ob-other
    mkfs.ext4 -q -F /dev/disk/by-partlabel/ob-img
    mkfs.ext4 -q -F /dev/disk/by-partlabel/ob-hdd
    mount /dev/disk/by-partlabel/ob-img /mnt/ob-img
    mount /dev/disk/by-partlabel/ob-hdd /mnt/ob-hdd
    mkdir "$S/data"
    if [[ $FS == btrfs ]]; then
        # Large and small ones in each chunk: it is done with some of both.
        for i in $(seq 1 20); do
            head -c 32M /dev/urandom >"$S/data/large$i.bin"
            for k in $(seq 1 8); do head -c $((20000 + i * k * 1500)) /dev/urandom >"$S/data/small$i-$k.bin"; done
            sync
        done
    else
        for i in $(seq 1 6); do head -c 32M /dev/urandom >"$S/data/large$i.bin"; done
        for i in $(seq 1 150); do head -c $((20000 + i * 1500)) /dev/urandom >"$S/data/small$i.bin"; done
    fi
    sync
    if [[ $FS == btrfs ]]; then
        btrfs -q subvolume snapshot -r "$S" "$S/snap"
        btrfs inspect-internal dump-tree -t chunk /dev/obslow/slow >"$EV/chunks"
    fi
    # The places of the files, in sectors of the physical volume.
    off=$(dmsetup table obslow-slow | awk '{print $5}')
    filefrag -b512 -e "$S"/data/* | sed -n 's/^ *[0-9]*: *[0-9]*\.\. *[0-9]*: *\([0-9]*\)\.\. *\([0-9]*\):.*/\1 \2/p' |
        on_device |
        sort -n | awk -v off="$off" -v d="$DELAY" -v n="$N" -v p="$P" '
            function out(a, b, slow) { if (b > a) print a, b - a, (slow ? "delay " p " " a " " d " " p " " a " 0" : "linear " p " " a) }
            BEGIN { from = to = 0 }
            { a = $1 + off; b = $2 + off + 1
              if (a == to) { to = b; next }
              out(from, to, 1); out(to, a, 0); from = a; to = b }
            END { out(from, to, 1); out(to, n, 0) }' >"$EV/table"
    if [[ $IN_PLACE ]]; then
        dmsetup create obold "$EV/table"
        dmsetup reload obpv --table "0 $N snapshot /dev/mapper/obold /dev/disk/by-partlabel/ob-new N 128"
    else
        dmsetup reload obpv "$EV/table"
    fi
    dmsetup resume obpv
) >"$EV/setup.out" 2>&1
check setup "$(verdict $?)" "$(grep -c delay "$EV/table") slow places of $(wc -l <"$EV/table")"

ask '{"op":"volumes"}' >"$EV/volumes.json"
python3 - "$EV/volumes.json" <<'PY'
import json, sys
rows = {r["volume"]: r for r in json.load(open(sys.argv[1]))}
print({v: (r["file_system"], [d["media_type"] for d in r["disks"]], r["unsuitable"]) for v, r in rows.items()})
assert rows["/mnt/ob-slow"]["unsuitable"] is None and rows["/mnt/ob-img"]["unsuitable"] is None
assert rows["/"]["unsuitable"] == "virtual" and "/mnt/ob-hdd" not in rows and "/boot/efi" not in rows
PY
check table "$(verdict $?)" "internal SSDs offered, the virtual disk not, the HDD not listed"
runuser -u nobody -- "$LAB" '{"op":"volumes"}' >"$EV/nobody.out" 2>&1
grep -q LAB-FAILED "$EV/nobody.out"
check not-everyone "$(verdict $?)" "$(tail -1 "$EV/nobody.out" | cut -c1-120)"
ask '{"op":"scan","volume":"/mnt/ob-hdd"}' >"$EV/hdd.out"
grep -q LAB-FAILED "$EV/hdd.out"
check hdd-refused "$(verdict $?)" "$(cut -c1-160 "$EV/hdd.out" | tail -1)"

lvcreate -y -s -L 400M -n snap obslow/slow >/dev/null 2>&1
"$LAB" >"$EV/lab.out" 2>&1 &
lab=$!
# The snapshot is there for the first warnings only.
for _ in $(seq 1 2000); do grep -q '^PREFLIGHT ' "$EV/lab.out" && break; kill -0 $lab 2>/dev/null || break; sleep 0.2; done
lvremove -f obslow/snap >"$EV/lvremove.out" 2>&1
wait $lab
grep -q '^LAB-OK' "$EV/lab.out"
check service "$(verdict $?)" "$(grep -E '^(DONE|LAB-|thread)' "$EV/lab.out" | cut -c1-400 | tr '\n' ' ')"
grep '^PREFLIGHT ' "$EV/lab.out" | grep -q '"shadow_copies":1'
check lvm-snapshot "$(verdict $?)" "an LVM snapshot is counted before a refresh"
if [[ $IN_PLACE ]]; then
    python3 - "$EV/lab.out" <<'PY'
import json, re, sys
text = open(sys.argv[1]).read()
facts = json.loads(re.search(r"^PREFLIGHT (.*)$", text, re.M)[1])
assert facts["in_place"] and not facts["jobs"][0]["grows"] and facts["write_bytes"] == facts["bytes"]
copies = [int(n) for n in re.findall(r"^COPY(?:-AFTER-STOP)? success .*?(\d+) MiB", text, re.M)]
print(copies)
# The first is the full one; then nothing changed, whatever was written anew.
assert copies[0] > 200 and copies[1] < 20 and copies[-1] < 20
PY
    check in-place "$(verdict $?)" "incremental copies after the refresh do not grow"
fi
python3 - "$EV/lab.out" "$FS" <<'PY'
import json, sys
s = json.loads(next(l for l in open(sys.argv[1]) if l.startswith("DONE "))[5:])
print(s["before_mbps"], s["after_mbps"], s["still_slow"])
btrfs = sys.argv[2] == "btrfs"
assert s["after_mbps"] > (1.2 if btrfs else 3) * s["before_mbps"]
assert btrfs or s["still_slow"] * 4 < s["moved_files"]
PY
check faster "$(verdict $?)" "the moved files read fast"
if [[ $FS == btrfs ]]; then
    diff -rq "$S/data" "$S/snap/data" && [[ $(cat "$S/home/person") == person ]]
    check snapshot "$(verdict $?)" "the snapshot has the same files, and the other subvolume its own"
    # Once for the files and their snapshot: 800 MiB, not 1600.
    used=$(btrfs filesystem df -b "$S" | sed -n 's/^Data.*used=//p')
    [[ $used -lt 1000000000 ]]
    check shared "$(verdict $?)" "$((used >> 20)) MiB of data in use"
    btrfs scrub start -B "$S" >"$EV/scrub.out" 2>&1
    grep -q 'no errors found' "$EV/scrub.out"
    check scrub "$(verdict $?)" "$(tail -1 "$EV/scrub.out")"
    umount -R "$S" && btrfs check /dev/obslow/slow >"$EV/fsck.out" 2>&1
    check fsck "$(verdict $?)" "$(grep 'error' "$EV/fsck.out")"
elif [[ $IN_PLACE ]]; then
    umount "$S"
    if [[ $FS == ntfs ]]; then ntfsfix -n /dev/obslow/slow; else fsck.exfat -n /dev/obslow/slow; fi >"$EV/fsck.out" 2>&1
    check fsck "$(verdict $?)" "$(tail -1 "$EV/fsck.out")"
else
    umount "$S" && e2fsck -fn /dev/obslow/slow >"$EV/fsck.out" 2>&1
    check fsck "$(verdict $?)" "$(tail -1 "$EV/fsck.out")"
    mount /dev/obslow/slow "$S"
fi
stat -c '%a %U' /var/lib/own-backup/ssd-refresh | grep -q '^700 root$'
check private "$(verdict $?)" "the reports are root's alone"
echo "FAILS=$FAILS (evidence: $EV)"
exit "$FAILS"
