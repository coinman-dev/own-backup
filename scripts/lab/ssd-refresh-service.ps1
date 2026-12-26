function Say { param([string]$Text)
    try { $p = New-Object System.IO.Ports.SerialPort 'COM1', 115200, 'None', 8, 'One'; $p.Open(); $p.WriteLine($Text); $p.Close() } catch { } }
if (-not (Test-Path 'C:\Lab\ready')) {
Copy-Item "$PSScriptRoot\*.exe" 'C:\Lab\' -Force
Get-Disk | Where-Object { $_.Number -ne 0 -and $_.PartitionStyle -eq 'RAW' } | Sort-Object Number | ForEach-Object {
    $l = if ($_.Number -eq 1) { 'V' } else { 'W' }
    $_ | Initialize-Disk -PartitionStyle GPT -PassThru | New-Partition -UseMaximumSize -DriveLetter $l | Format-Volume -FileSystem NTFS -NewFileSystemLabel $l -Confirm:$false | Out-Null }
Say ((Get-PhysicalDisk | ForEach-Object { "$($_.DeviceId) $($_.FriendlyName) $($_.MediaType) $($_.BusType) $($_.Size)" }) -join "`n")
$r = New-Object Random 5
New-Item -ItemType Directory 'V:\data\packed' -Force | Out-Null
function Put($name, $mb) { $b = New-Object byte[] ([int]($mb * 1MB)); $r.NextBytes($b); [IO.File]::WriteAllBytes("V:\data\$name", $b) }
1..10 | ForEach-Object { Put "large$_.bin" (30 + $_) }
1..40 | ForEach-Object { Put "small$_.bin" (0.05 * $_) }
cmd /c 'compact /c V:\data\packed >nul'
1..3 | ForEach-Object { $t = (("line $_ of a text " * 40 + [Guid]::NewGuid()) * 20000); [IO.File]::WriteAllText("V:\data\packed\text$_.txt", $t) }
Put 'read-only.bin' 12; (Get-Item 'V:\data\read-only.bin').IsReadOnly = $true
Write-VolumeCache V
New-Item -ItemType Directory 'C:\Program Files\OwnBackup' -Force | Out-Null
Copy-Item 'C:\Lab\own-backup-service.exe' 'C:\Program Files\OwnBackup\' -Force
& 'C:\Program Files\OwnBackup\own-backup-service.exe' /install 2>&1 | Out-Null
& 'C:\Program Files\OwnBackup\own-backup-service.exe' /start 2>&1 | Out-Null
Start-Sleep 5
Say "SERVICE $((Get-Service OwnBackup* | ForEach-Object { "$($_.Name) $($_.Status)" }) -join ', ')"
$k = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
Set-ItemProperty $k AutoAdminLogon '1'; Set-ItemProperty $k DefaultUserName 'lab'; Set-ItemProperty $k DefaultPassword 'ObkLab!2026'; Set-ItemProperty $k DefaultDomainName $env:COMPUTERNAME
Remove-ItemProperty $k AutoLogonCount -ErrorAction SilentlyContinue
Set-Content C:\Lab\user.cmd "set RUST_BACKTRACE=1`r`nC:\Lab\ssd_refresh_lab.exe > C:\Lab\out.txt 2>&1`r`necho done > C:\Lab\done" -Encoding ASCII
$a = New-ScheduledTaskAction -Execute 'cmd.exe' -Argument '/c C:\Lab\user.cmd'
Register-ScheduledTask -TaskName 'LabUser' -Action $a -Trigger (New-ScheduledTaskTrigger -AtLogOn) -User 'lab' -RunLevel Highest -Settings (New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero)) | Out-Null
Set-Content C:\Lab\ready x
Restart-Computer -Force; Start-Sleep 900
}
for ($i = 0; $i -lt 700 -and -not (Test-Path C:\Lab\done); $i++) { Start-Sleep 2 }
Say (Get-Content C:\Lab\out.txt | Out-String)
Say ((cmd /c 'chkdsk V: 2>&1' | Select-Object -Last 3) -join "`n"); Say "CHKDSK-RC $LASTEXITCODE"
$log = Get-ChildItem 'C:\ProgramData\OwnBackup','C:\Program Files\OwnBackup' -Recurse -Filter 'own-backup-service-*.log' -ErrorAction SilentlyContinue | Select-Object -First 1
if ($log) { Say ((Get-Content $log.FullName | Where-Object { $_ -match 'WARN|ERROR|SsdRefresh|privilege' } | Select-Object -Last 25) -join "`n") }
