$ErrorActionPreference = 'Continue'
New-Item -ItemType Directory -Force C:\probe, C:\Trove\Team | Out-Null
Copy-Item target\debug\examples\probe.exe C:\probe\
icacls C:\probe /grant '*S-1-5-32-545:(OI)(CI)F' /grant '*S-1-5-80-0:(OI)(CI)F' | Out-Null
sc.exe create TroveProbe binPath= 'C:\probe\probe.exe service' obj= 'NT SERVICE\TroveProbe'
sc.exe sidtype TroveProbe unrestricted
icacls C:\Trove\Team /inheritance:r /grant 'NT SERVICE\TroveProbe:(OI)(CI)F' /grant '*S-1-5-18:(OI)(CI)F' /grant '*S-1-5-32-544:(OI)(CI)F' /grant '*S-1-5-32-545:(OI)(CI)M'
sc.exe start TroveProbe
Start-Sleep 12
Get-Content C:\probe\log.txt
function Roots($when) { Write-Host "--- registry $when"; reg query 'HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager' /s }
Roots 'after the service'
$pw = 'Pr0be!' + [Guid]::NewGuid().ToString('N')
$sec = ConvertTo-SecureString $pw -AsPlainText -Force
foreach ($u in 'anna', 'ben') { New-LocalUser $u -Password $sec | Out-Null; Add-LocalGroupMember Users $u -ErrorAction SilentlyContinue }
$shown = @'
function Shown($p) { $d = (New-Object -ComObject Shell.Application).Namespace((Split-Path $p)); $i = $d.ParseName((Split-Path $p -Leaf)); "$p status=$($i.ExtendedProperty('System.FilePlaceholderStatus')) sync=$($i.ExtendedProperty('System.StorageProviderState')) ui=$($i.ExtendedProperty('System.StorageProviderUIStatus'))" }
'@
function As($user, $script) {
    $n = [Guid]::NewGuid().ToString('N')
    [IO.File]::WriteAllText("C:\probe\$n.ps1", "$shown`n& { $script } *>&1 | Out-String -Width 300 | Set-Content C:\probe\$n.txt")
    $c = New-Object Management.Automation.PSCredential "$env:COMPUTERNAME\$user", $sec
    $p = Start-Process powershell.exe -Credential $c -LoadUserProfile -PassThru -WorkingDirectory C:\probe -ArgumentList "-NoProfile -ExecutionPolicy Bypass -File C:\probe\$n.ps1"
    if (-not $p.WaitForExit(100000)) { Write-Host 'HANGS' }
    Write-Host "--- as ${user}: $script"; Get-Content "C:\probe\$n.txt" -ErrorAction SilentlyContinue | Write-Host
}
As ben 'whoami; Get-Content C:\Trove\Team\f1.txt; Shown C:\Trove\Team\f1.txt; Shown C:\Trove\Team\f2.txt; Shown C:\Trove\Team\here.txt'
As anna 'Get-Content C:\Trove\Team\f1.txt; Get-Content C:\Trove\Team\f2.txt; Set-Content C:\Trove\Team\anna.txt mine; attrib +P -U C:\Trove\Team\f3.txt; attrib +U -P C:\Trove\Team\f1.txt; attrib C:\Trove\Team\*'
$sid = (Get-LocalUser ben).SID.Value
Write-Host '--- registry entry by hand'
$k = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager\Trove!$sid!fld_probe"
New-Item "$k\UserSyncRoots" -Force | Out-Null
Set-ItemProperty $k Flags 34 -Type DWord; Set-ItemProperty $k DisplayNameResource 'Trove - Team'; Set-ItemProperty $k IconResource '%SystemRoot%\system32\imageres.dll,-3' -Type ExpandString
Set-ItemProperty "$k\UserSyncRoots" $sid 'C:\Trove\Team'
As ben 'Shown C:\Trove\Team\f1.txt; Shown C:\Trove\Team\f4.txt; Shown C:\Trove\Team\here.txt'
As ben 'C:\probe\probe.exe register C:\Trove\Team; Shown C:\Trove\Team\f1.txt; Shown C:\Trove\Team\f4.txt; Shown C:\Trove\Team\here.txt'
Roots 'after ben registered'
As ben 'Get-Content C:\Trove\Team\f4.txt; attrib C:\Trove\Team\f4.txt'
As anna 'C:\probe\probe.exe register C:\Trove\Team; Shown C:\Trove\Team\f1.txt; Shown C:\Trove\Team\f5.txt; Shown C:\Trove\Team\here.txt; Get-Content C:\Trove\Team\f5.txt'
As ben 'Shown C:\Trove\Team\f1.txt; Shown C:\Trove\Team\f6.txt; Get-Content C:\Trove\Team\f6.txt'
Roots 'after anna registered'
As ben 'New-Item -ItemType Directory $HOME\private | Out-Null; Set-Content $HOME\private\secret.txt secret; Move-Item $HOME\private C:\Trove\Team\private; icacls C:\Trove\Team\private; icacls C:\Trove\Team\private\secret.txt'
sc.exe stop TroveProbe
Get-Process probe -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep 2
As ben 'Get-Content C:\Trove\Team\f7.txt; Shown C:\Trove\Team\f7.txt'
Write-Host '--- the log'; Get-Content C:\probe\log.txt -Tail 40
exit 0
