function Say { param([string]$Text)
    try { $p = New-Object System.IO.Ports.SerialPort 'COM1', 115200, 'None', 8, 'One'; $p.Open(); $p.WriteLine($Text); $p.Close() } catch { } }
Copy-Item "$PSScriptRoot\eta-probe.exe" 'C:\Lab\' -Force
Say "WHO $([Security.Principal.WindowsIdentity]::GetCurrent().Name)"
@"
create vdisk file=C:\Lab\v.vhdx maximum=4000 type=expandable
select vdisk file=C:\Lab\v.vhdx
attach vdisk
create partition primary
format fs=ntfs quick label=V
assign letter=V
"@ | Set-Content C:\Lab\dp.txt -Encoding ASCII
diskpart /s C:\Lab\dp.txt | Out-Null
New-Item -ItemType Directory 'V:\t' | Out-Null
$env:OB_SSD_MOVE_DIR = 'V:\t'
$env:RUST_BACKTRACE = '1'
Say (cmd /c 'C:\Lab\eta-probe.exe files_are_moved --ignored --nocapture 2>&1' | Select-Object -Last 70 | Out-String)
$h = Get-ChildItem V:\t\data -Recurse -File | Get-FileHash | ForEach-Object { $_.Hash } | Out-String
Say "CHKDSK"
Say ((cmd /c 'chkdsk V: /f /x 2>&1' | Select-Object -Last 14) -join "`n")
$h2 = Get-ChildItem V:\t\data -Recurse -File | Get-FileHash | ForEach-Object { $_.Hash } | Out-String
Say "SAME-AFTER-CHKDSK $($h -eq $h2)"
Say ((Get-Content V:\t\move.csv | Where-Object { $_ -match 'SKIP|FAILED|ERROR|MISM|packed\\half|sparse|odd|PARTIAL' }) -join "`n")
