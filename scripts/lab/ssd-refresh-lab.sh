#!/usr/bin/env bash
# «Обновление SSD» on a disposable Windows (PLAN 6в). `base` installs it once
# (10 minutes, ~/lab/ssd/base.qcow2, 10 GB); the runs use throwaway copies.
#   ssd-refresh-lab.sh base
#   ssd-refresh-lab.sh run scripts/lab/ssd-refresh-move.ps1 500 <own_backup_refresh test exe as eta-probe.exe>
#   SLOW=20971520 ssd-refresh-lab.sh run scripts/lab/ssd-refresh-service.ps1 1500 \
#       <release own-backup-service.exe> <release examples/ssd_refresh_lab.exe>
# SLOW: a second SSD that reads at so many bytes a second, and an empty third.
set -u
export LAB_DIR="${LAB_DIR:-$HOME/lab/ssd}" WINDOWS_ISO="${WINDOWS_ISO:-$HOME/lab/win10-ltsc.iso}"
R="$(cd "$(dirname "$0")/../.." && pwd)"; mkdir -p tmp
base() {
mkdir -p $LAB_DIR; cd $R; S=$LAB_DIR/answer; rm -rf $S; mkdir -p $S/lab
cp scripts/lab/autounattend.xml $S/; cp scripts/lab/ssd-refresh-base.ps1 $S/lab/lab-stage1.ps1
xorriso -as mkisofs -quiet -J -R -V OBKLAB -o $LAB_DIR/answer.iso $S
qemu-img create -f qcow2 $LAB_DIR/win-lab.qcow2 40G >/dev/null
bash scripts/wsl-windows-lab.sh install; bash scripts/wsl-windows-lab.sh wait 1800
tr -d '\r' < $LAB_DIR/serial-install.log | tail -3
grep -q BASE-DONE $LAB_DIR/serial-install.log && mv $LAB_DIR/win-lab.qcow2 $LAB_DIR/base.qcow2 && chmod 444 $LAB_DIR/base.qcow2 && ls -lh $LAB_DIR
}
run() {
cd $R; RUN=$1; T=$2; shift 2
S=$LAB_DIR/answer; rm -rf $S; mkdir -p $S/lab; cp "$RUN" $S/lab/run.ps1; [ $# -gt 0 ] && cp "$@" $S/lab/
xorriso -as mkisofs -quiet -J -R -V OBKLAB -o $LAB_DIR/answer.iso $S 2>/dev/null
rm -f $LAB_DIR/win-lab.qcow2; qemu-img create -q -f qcow2 -b $LAB_DIR/base.qcow2 -F qcow2 $LAB_DIR/win-lab.qcow2
LAB=scripts/wsl-windows-lab.sh
if [ -n "${SLOW:-}" ]; then
  for d in slow plain; do rm -f $LAB_DIR/$d.qcow2; qemu-img create -q -f qcow2 $LAB_DIR/$d.qcow2 3G; done
  LAB=tmp/lab-slow.sh; python3 - "$SLOW" <<'P'
import sys
s=open('scripts/wsl-windows-lab.sh').read(); a='        boot coldstart \\\n'; assert s.count(a)==1
s=s.replace(a,a+'''            -device ich9-ahci,id=ahci \\
            -drive "file=$LAB/slow.qcow2,format=qcow2,if=none,id=slow,throttling.bps-read=%s" \\
            -device ide-hd,drive=slow,bus=ahci.0,rotation_rate=1,model=SLOWSSD \\
            -drive "file=$LAB/plain.qcow2,format=qcow2,if=none,id=plain" \\
            -device ide-hd,drive=plain,bus=ahci.1,rotation_rate=1,model=PLAINSSD \\
'''%sys.argv[1])
open('tmp/lab-slow.sh','w').write(s)
P
fi
bash $LAB coldstart; bash scripts/wsl-windows-lab.sh wait $T
tr -d '\r' < $LAB_DIR/serial-coldstart.log
}
"$@"
