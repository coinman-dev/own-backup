# SSD refresh on NTFS, files written where they lie: every kind of file with
# clusters of 512 B, 4 KB and 64 KB, beside a shadow copy, other programs
# writing for 40 s, and the time against a move on the slow disk.
#   SLOW=20971520 ssd-refresh-lab.sh run scripts/lab/ssd-refresh-in-place.ps1 1200 <own_backup_refresh test exe as eta-probe.exe>
function Say { param([string]$Text)
    try { $p = New-Object System.IO.Ports.SerialPort 'COM1', 115200, 'None', 8, 'One'; $p.Open(); $p.WriteLine($Text); $p.Close() } catch { } }
function Hash($dir) { (Get-ChildItem -LiteralPath $dir -Recurse -File | Sort-Object FullName | Get-FileHash | ForEach-Object { $_.Hash }) -join '' }
Copy-Item "$PSScriptRoot\eta-probe.exe" 'C:\Lab\' -Force
$env:RUST_BACKTRACE = '1'
Say (cmd /c 'set OB_SSD_RACE_SECS=40&& C:\Lab\eta-probe.exe in_place_win --nocapture 2>&1' | Select-Object -Last 60 | Out-String)
# The disk that is not slow; its sectors are of 512 bytes.
Get-Disk | Where-Object { $_.FriendlyName -match 'PLAIN' } | Initialize-Disk -PartitionStyle GPT -PassThru | New-Partition -UseMaximumSize -DriveLetter X | Out-Null
foreach ($unit in 512, 4096, 65536) {
    Say "=== CLUSTER $unit"
    try { Format-Volume -DriveLetter X -FileSystem NTFS -AllocationUnitSize $unit -Force -Confirm:$false -ErrorAction Stop | Out-Null }
    catch { Say "NO VOLUME $_ $(Get-Disk | Out-String)"; continue }
    Say "UNIT $((Get-Volume X).AllocationUnitSize)"
    New-Item -ItemType Directory 'X:\t' | Out-Null
    New-Item -ItemType Directory 'X:\old' | Out-Null
    $b = New-Object byte[] 30000000; (New-Object Random 3).NextBytes($b); [IO.File]::WriteAllBytes('X:\old\a.bin', $b)
    $made = (Get-WmiObject -List Win32_ShadowCopy).Create('X:\', 'ClientAccessible')
    $shadow = Get-WmiObject Win32_ShadowCopy | Where-Object { $_.ID -eq $made.ShadowID }
    cmd /c "mklink /d C:\Lab\shadow $($shadow.DeviceObject)\" | Out-Null
    $s1 = Hash 'C:\Lab\shadow\old'
    $env:OB_SSD_MOVE_DIR = 'X:\t'
    Say (cmd /c 'C:\Lab\eta-probe.exe files_are_moved --ignored --nocapture 2>&1' | Where-Object { $_ -notmatch '^  \S* ?\d' } | Select-Object -Last 40 | ForEach-Object { if ($_.Length -gt 700) { $_.Substring(0, 700) } else { $_ } } | Out-String)
    $s2 = Hash 'C:\Lab\shadow\old'
    Say "SHADOW made $($made.ReturnValue) same $($s1 -ne '' -and $s1 -eq $s2) and the files $($s1 -eq (Hash 'X:\old'))"
    cmd /c 'rmdir C:\Lab\shadow' | Out-Null
    $h = Hash 'X:\t\data'
    $c = cmd /c 'chkdsk X: /f /x 2>&1'; $rc = $LASTEXITCODE
    Say "CHKDSK $unit rc $rc same after it $($h -eq (Hash 'X:\t\data'))"
    if ($rc -ne 0) { Say (($c | Select-Object -Last 40) -join "`n") }
}
$raw = Get-Disk | Where-Object { $_.FriendlyName -match 'SLOW' }
if ($raw) {
    $raw | Initialize-Disk -PartitionStyle GPT -PassThru | New-Partition -UseMaximumSize -DriveLetter V | Format-Volume -FileSystem NTFS -Confirm:$false | Out-Null
    New-Item -ItemType Directory 'V:\t' | Out-Null
    $r = New-Object Random 5
    1..6 | ForEach-Object { $b = New-Object byte[] 40000000; $r.NextBytes($b); [IO.File]::WriteAllBytes("V:\t\large$_.bin", $b) }
    1..60 | ForEach-Object { $b = New-Object byte[] (20000 * $_); $r.NextBytes($b); [IO.File]::WriteAllBytes("V:\t\small$_.bin", $b) }
    Write-VolumeCache V
    $h = Hash 'V:\t'
    $env:OB_SSD_MOVE_DIR = 'V:\t'
    Say (cmd /c 'C:\Lab\eta-probe.exe both_ways --ignored --nocapture 2>&1' | Select-Object -Last 20 | Out-String)
    Say "TIMED-SAME $($h -eq (Hash 'V:\t'))"
}
