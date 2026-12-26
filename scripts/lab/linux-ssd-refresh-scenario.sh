#!/usr/bin/env bash
# Linux acceptance of «Обновление SSD» (PLAN 6в, stage 5). Run as root inside
# a stand guest with the package installed and its service running:
#
#   linux-vm.py up --disks 3 --size 4 --bus nvme,sata-ssd,sata-hdd
#   sudo scripts/lab/linux-ssd-refresh-scenario.sh LAB
#
# LAB is `cargo build --release -p own-backup-service --example ssd_refresh_lab`.
# The three disks are wiped. On the NVMe disk lies a logical volume with ext4;
# under it a device-mapper `delay` makes the places of its files, and only
# those, answer reads after 0.1 s: old data that reads slowly. A file that is
# moved is fast. LAB then drives the service: copies, check, refresh, stop,
# the service stopped and killed in the middle, restore of both copies.
# Each check prints `CHECK <id> PASS|FAIL <text>`; the exit code is the number
# of FAILs. Evidence: /var/tmp/obk-ssd-evidence.
set -uo pipefail
LAB=$(readlink -f "${1:?the ssd_refresh_lab program}")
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

# LVM must see the physical volume through the delay only.
printf 'devices { global_filter = [ "r|^/dev/nvme.*|" ] }\n' >/etc/lvm/lvmlocal.conf
for m in "$S" /mnt/ob-other /mnt/ob-img /mnt/ob-hdd; do mountpoint -q "$m" && umount "$m"; done
dmsetup ls | awk '/^obslow-/ {print $1}' | xargs -r dmsetup remove --force >/dev/null 2>&1
dmsetup remove obpv >/dev/null 2>&1
wipefs -a -q "$NVME"* "$SSD"* "$HDD"* 2>/dev/null
(
    set -e
    modprobe dm-delay
    parted -s "$NVME" mklabel gpt mkpart ob-pv 1MiB 100%
    parted -s "$SSD" mklabel gpt mkpart ob-other ext4 1MiB 1537MiB mkpart ob-img ext4 1537MiB 100%
    parted -s "$HDD" mklabel gpt mkpart ob-hdd ext4 1MiB 100%
    udevadm settle
    P=$(lsblk -lnpo NAME "$NVME" | sed -n 2p)
    N=$(blockdev --getsz "$P")
    dmsetup create obpv --table "0 $N linear $P 0"
    pvcreate -ff -y /dev/mapper/obpv
    vgcreate obslow /dev/mapper/obpv
    lvcreate -y -Wy -Zy -L 1536M -n slow obslow
    mkfs.ext4 -q -F /dev/obslow/slow
    mkfs.ext4 -q -F /dev/disk/by-partlabel/ob-other
    mkfs.ext4 -q -F /dev/disk/by-partlabel/ob-img
    mkfs.ext4 -q -F /dev/disk/by-partlabel/ob-hdd
    mount /dev/obslow/slow "$S"
    mount /dev/disk/by-partlabel/ob-img /mnt/ob-img
    mount /dev/disk/by-partlabel/ob-hdd /mnt/ob-hdd
    mkdir "$S/data"
    for i in $(seq 1 6); do head -c 32M /dev/urandom >"$S/data/large$i.bin"; done
    for i in $(seq 1 150); do head -c $((20000 + i * 1500)) /dev/urandom >"$S/data/small$i.bin"; done
    sync
    # The places of the files, in sectors of the physical volume.
    off=$(dmsetup table obslow-slow | awk '{print $5}')
    filefrag -b512 -e "$S"/data/* | sed -n 's/^ *[0-9]*: *[0-9]*\.\. *[0-9]*: *\([0-9]*\)\.\. *\([0-9]*\):.*/\1 \2/p' |
        sort -n | awk -v off="$off" -v n="$N" -v p="$P" '
            function out(a, b, slow) { if (b > a) print a, b - a, (slow ? "delay " p " " a " 100 " p " " a " 0" : "linear " p " " a) }
            BEGIN { from = to = 0 }
            { a = $1 + off; b = $2 + off + 1
              if (a == to) { to = b; next }
              out(from, to, 1); out(to, a, 0); from = a; to = b }
            END { out(from, to, 1); out(to, n, 0) }' >"$EV/table"
    dmsetup reload obpv "$EV/table"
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
for _ in $(seq 1 600); do grep -q '^PREFLIGHT ' "$EV/lab.out" && break; kill -0 $lab 2>/dev/null || break; sleep 0.2; done
lvremove -f obslow/snap >"$EV/lvremove.out" 2>&1
wait $lab
grep -q '^LAB-OK' "$EV/lab.out"
check service "$(verdict $?)" "$(grep -E '^(DONE|LAB-|thread)' "$EV/lab.out" | cut -c1-400 | tr '\n' ' ')"
grep '^PREFLIGHT ' "$EV/lab.out" | grep -q '"shadow_copies":1'
check lvm-snapshot "$(verdict $?)" "an LVM snapshot is counted before a refresh"
python3 - "$EV/lab.out" <<'PY'
import json, sys
s = json.loads(next(l for l in open(sys.argv[1]) if l.startswith("DONE "))[5:])
print(s["before_mbps"], s["after_mbps"], s["still_slow"])
assert s["after_mbps"] > 3 * s["before_mbps"] and s["still_slow"] * 4 < s["moved_files"]
PY
check faster "$(verdict $?)" "the moved files read fast"
umount "$S" && e2fsck -fn /dev/obslow/slow >"$EV/fsck.out" 2>&1
check fsck "$(verdict $?)" "$(tail -1 "$EV/fsck.out")"
mount /dev/obslow/slow "$S"
stat -c '%a %U' /var/lib/own-backup/ssd-refresh | grep -q '^700 root$'
check private "$(verdict $?)" "the reports are root's alone"
echo "FAILS=$FAILS (evidence: $EV)"
exit "$FAILS"
