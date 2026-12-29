# Base of the SSD stand: at every start SYSTEM runs lab\run.ps1 of the CD, then powers off.
$boot = @'
function SayBoot { param([string]$Text)
    try { $p = New-Object System.IO.Ports.SerialPort 'COM1', 115200, 'None', 8, 'One'; $p.Open(); $p.WriteLine($Text); $p.Close() } catch { } }
$run = $null
for ($i = 0; $i -lt 60 -and -not $run; $i++) {
    $run = Get-PSDrive -PSProvider FileSystem | ForEach-Object { Join-Path $_.Root 'lab\run.ps1' } |
        Where-Object { ($_ -notlike 'C:*') -and (Test-Path -LiteralPath $_) } | Select-Object -First 1
    if (-not $run) { Start-Sleep -Seconds 2 }
}
if ($run) { SayBoot "RUN $run"; try { & $run } catch { SayBoot "RUN-FAILED $_" }; SayBoot 'RUN-END'; Stop-Computer -Force }
'@
New-Item -ItemType Directory -Force -Path 'C:\Lab' | Out-Null
Set-Content -LiteralPath 'C:\Lab\boot.ps1' -Value $boot -Encoding ASCII
$a = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument '-NoProfile -ExecutionPolicy Bypass -File C:\Lab\boot.ps1'
$s = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries
Register-ScheduledTask -TaskName 'LabRun' -Action $a -Trigger (New-ScheduledTaskTrigger -AtStartup) -User 'SYSTEM' -RunLevel Highest -Settings $s | Out-Null
Set-MpPreference -DisableRealtimeMonitoring $true -ErrorAction SilentlyContinue
$p = New-Object System.IO.Ports.SerialPort 'COM1', 115200, 'None', 8, 'One'; $p.Open(); $p.WriteLine('BASE-DONE'); $p.Close()
Stop-Computer -Force
