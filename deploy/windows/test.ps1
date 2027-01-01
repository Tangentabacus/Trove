# Tries the installer on this computer, against a real server that runs in WSL, and takes pictures.
#   test.ps1 -Setup Trove-Setup-1.2.3.exe -Server trove-server-1.2.3-linux-x86_64 -Updates dir
#     -Away trove-away-1.2.3-linux-x86_64 -Testnet testnet -Managed Trove-Managed-1.2.3.msi [-Pictures dir]
# The last one stands in for Tailscale's service (away/testnet), built for Linux.
# The updates are laid out as on GitHub, with version 99.0.0 as the latest, and their public key is in the file "key".
# Only for throwaway machines: it installs Trove, syncs folders of this user, and removes Trove again.
param([Parameter(Mandatory)] $Setup, [Parameter(Mandatory)] $Server, [Parameter(Mandatory)] $Updates, [Parameter(Mandatory)] $Away, [Parameter(Mandatory)] $Testnet, [Parameter(Mandatory)] $Managed, $Pictures = 'pictures')
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
New-Item -ItemType Directory -Force $Pictures | Out-Null
$Pictures = (Resolve-Path $Pictures).Path
Add-Type -AssemblyName System.Windows.Forms, System.Drawing, UIAutomationClient, UIAutomationTypes
$app = "$env:LOCALAPPDATA\Programs\Trove"
$engine = "$app\trove-engine.exe"
$at = 'https://localhost:18443'

# Start-Process -Wait would also wait for the Trove that an installer starts.
function Run($exe, $arguments) { $r = Start-Process $exe -ArgumentList $arguments -PassThru; if (-not $r.WaitForExit(120000)) { throw "$exe does not end" } }
function Say($what) { Write-Host "== $(Get-Date -Format HH:mm:ss) $what" -ForegroundColor Cyan }
function Picture($name) {
    $b = [Windows.Forms.Screen]::PrimaryScreen.Bounds
    $i = New-Object Drawing.Bitmap $b.Width, $b.Height
    [Drawing.Graphics]::FromImage($i).CopyFromScreen($b.Location, [Drawing.Point]::Empty, $b.Size)
    $i.Save("$Pictures\$name.png")
}
# A file has no name for a moment while Trove replaces it, so a condition that reads one must bear that it is missing.
function Until($what, $seconds, [scriptblock] $true_) {
    $end = (Get-Date).AddSeconds($seconds)
    while (-not (& $true_)) {
        if ((Get-Date) -gt $end) { Picture 'failed'; Status | ConvertTo-Json -Depth 9 | Write-Host; Get-Content "$env:LOCALAPPDATA\Trove\update.log", "$env:LOCALAPPDATA\Trove\update.json" -ErrorAction SilentlyContinue | Write-Host; Get-Process Trove* | Format-Table Name, Id, StartTime | Out-String | Write-Host; if ('Win' -as [type]) { [Win]::Seen() | Write-Host }; if ('Windows.Automation.AutomationElement' -as [type]) { try { Words | Write-Host } catch { Write-Host "$_" } }; throw "Waited $seconds seconds until $what" }
        Start-Sleep -Milliseconds 300
    }
    Say $what
}
# A program without a console only gives its output to a pipe or a file.
function Trove {
    $out = & $engine @args 2>&1 | Out-String
    if ($LASTEXITCODE) { throw "trove-engine $($args[0]): $out" }
    $out
}
function Status { try { Trove status | ConvertFrom-Json } catch { $null } }
function Api($method, $path, $body) {
    $a = @('-ksS', '--fail-with-body', '-X', $method, "$at/api/v1/$path", '-H', 'content-type: application/json')
    if ($script:key) { $a += '-H', "authorization: Bearer $script:key" }
    if ($body) { [IO.File]::WriteAllText("$env:TEMP\body.json", ($body | ConvertTo-Json -Depth 9 -Compress)); $a += '-d', "@$env:TEMP\body.json" }
    curl.exe @a | ConvertFrom-Json
}
# Whether a file is online only, by an attribute that Windows itself sets.
function Online($path) { ([int](Get-Item -LiteralPath $path -Force).Attributes -band 0x400000) -ne 0 }
# What Explorer shows in its Status column.
function Shown($path) {
    $d = (New-Object -ComObject Shell.Application).Namespace((Split-Path $path))
    $d.ParseName((Split-Path $path -Leaf)).ExtendedProperty('System.FilePlaceholderStatus')
}
function Explorer($path, $name) {
    Start-Process explorer.exe "`"$path`""
    Start-Sleep 5
    [Windows.Forms.SendKeys]::SendWait('% x') # as large as the screen, so that every column is there
    Start-Sleep 2
    Picture $name
    (New-Object -ComObject Shell.Application).Windows() | ForEach-Object { $_.Quit() }
}
# Trove's places in Explorer's sidebar, which other programs show too when they open or save a file.
function Sidebar {
    Get-ChildItem 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace' -ErrorAction SilentlyContinue | ForEach-Object {
        $k = "HKCU:\Software\Classes\CLSID\$($_.PSChildName)"
        # Read in one go, because Trove may be putting it up anew at this moment.
        $p = Get-ItemProperty $k -ErrorAction SilentlyContinue
        if ($p.'System.IsPinnedToNameSpaceTree') { $p.'(default)' }
    } | Where-Object { $_ -like 'Trove*' }
}
# Ends all of Trove. The icon goes first, because it would start the background program again.
function Stop-Trove {
    Get-Process Trove -ErrorAction SilentlyContinue | Stop-Process -Force
    if (Get-Process trove-engine -ErrorAction SilentlyContinue) { Trove quit | Out-Null }
    Until 'the background program ended' 30 { -not (Get-Process trove-engine -ErrorAction SilentlyContinue) }
}
function Start-Trove { Start-Process "$app\Trove.exe" -ArgumentList '--background' }
function Restart-With([scriptblock] $change) {
    Stop-Trove
    if ($change) {
        $c = Get-Content "$env:LOCALAPPDATA\Trove\config.json" -Raw | ConvertFrom-Json
        & $change $c
        [IO.File]::WriteAllText("$env:LOCALAPPDATA\Trove\config.json", ($c | ConvertTo-Json -Depth 9))
    }
    Start-Trove
    Until 'it is in step again' 90 { $s = Status; $s -and $s.connection.state -eq 'online' -and -not ($s.folders | Where-Object state -ne 'ok') }
}
# Renames an on-demand folder while Trove is off. Windows may refuse that.
function Move-Root($from, $name) {
    try { Rename-Item $from $name; Say "Windows renames an on-demand folder: $name"; $true }
    catch { Write-Host "Windows refuses to rename an on-demand folder: $_"; $false }
}
function There($path) { wsl -u root -- cat "/root/trove/files/$path" 2>$null | Out-String }

Say 'Starting a server'
wsl -u root -- mkdir -p /root/trove
foreach ($program in @($Server, 'trove-server'), @($Away, 'trove-away'), @($Testnet, 'testnet')) {
    $linux = (wsl -u root -- wslpath -a ((Resolve-Path $program[0]).Path -replace '\\', '/')).Trim()
    wsl -u root -- sh -c "cp '$linux' /root/$($program[1]) && chmod +x /root/$($program[1])"
}
$tailscale = 'http://127.0.0.1:18460'
$relay = Start-Process wsl -PassThru -WindowStyle Hidden -ArgumentList '-u root -- /root/testnet 127.0.0.1:18460'
$serve = Start-Process wsl -PassThru -WindowStyle Hidden -ArgumentList '-u root -- env TROVE_DATA=/root/trove TROVE_SETUP_CODE=windows-test TROVE_LISTEN=0.0.0.0:18443 TROVE_AWAY_CONTROL=http://127.0.0.1:18460 /root/trove-server'
for ($n = 0; $n -lt 60; $n++) { curl.exe -ksf "$at/api/v1/health" -o NUL; if ($LASTEXITCODE -eq 0) { break }; Start-Sleep 1 }
$made = Api POST setup @{ code = 'windows-test'; label = 'Sam'; address = 'localhost'; folder = @{ name = 'Files' } }
$key = $made.secret
if (-not $key) { throw "The server did not set itself up: $($made | ConvertTo-Json -Depth 5)" }
wsl -u root -- sh -c "mkdir -p /root/trove/files/Files/Letters && echo from the server > '/root/trove/files/Files/Letters/Grüße.txt'"

Get-Process wslsettings, msrdc -ErrorAction SilentlyContinue | Stop-Process -Force

Say 'Installing with the wizard'
$p = Start-Process $Setup -PassThru
Add-Type @'
using System; using System.Text; using System.Runtime.InteropServices;
public static class Win {
    delegate bool Each(IntPtr w, IntPtr p);
    [DllImport("user32")] static extern bool EnumWindows(Each f, IntPtr p);
    [DllImport("user32")] static extern bool EnumChildWindows(IntPtr w, Each f, IntPtr p);
    [DllImport("user32", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr w, StringBuilder s, int n);
    [DllImport("user32")] static extern bool IsWindowVisible(IntPtr w);
    [DllImport("user32")] static extern bool IsWindowEnabled(IntPtr w);
    [DllImport("user32")] static extern bool PostMessage(IntPtr w, uint m, IntPtr a, IntPtr b);
    static string Text(IntPtr w) { var s = new StringBuilder(300); GetWindowText(w, s, 300); return s.ToString(); }
    [DllImport("shell32")] static extern int SHQueryUserNotificationState(out int s);
    // What is on the screen, to find out why something was not.
    public static string Seen() {
        int state; SHQueryUserNotificationState(out state);
        var s = new StringBuilder("Notification state " + state + "\n");
        EnumWindows((w, _) => {
            if (!IsWindowVisible(w) || Text(w) == "") return true;
            s.AppendLine("window: " + Text(w));
            if (Text(w).StartsWith("Trove")) EnumChildWindows(w, (b, __) => { s.AppendLine("  part: " + Text(b)); return true; }, IntPtr.Zero);
            return true;
        }, IntPtr.Zero);
        return s.ToString();
    }
    // Clicks a button of a window, if both are there and it can be clicked.
    public static bool Press(string window, string button) {
        var done = false;
        EnumWindows((w, _) => {
            if (IsWindowVisible(w) && Text(w).StartsWith(window))
                EnumChildWindows(w, (b, __) => {
                    if (!done && Text(b).Replace("&", "") == button && IsWindowVisible(b) && IsWindowEnabled(b)) done = PostMessage(b, 0xF5, IntPtr.Zero, IntPtr.Zero);
                    return !done;
                }, IntPtr.Zero);
            return !done;
        }, IntPtr.Zero);
        return done;
    }
}
'@
Start-Sleep 3
for ($n = 1; $n -lt 60 -and -not $p.HasExited; $n++) {
    Start-Sleep 1
    Picture "1-wizard-$n"
    if ([Win]::Press('Setup - Trove', 'Finish')) { break }
    [Win]::Press('Setup - Trove', 'Next') -or [Win]::Press('Setup - Trove', 'Install') | Out-Null
}
Until 'the wizard is done' 60 { $p.HasExited }
if ($p.ExitCode) { throw "The wizard ended with $($p.ExitCode)" }
Until 'the background program runs' 30 { Status }
Start-Sleep 6
Picture '5-welcome'
$c = [Drawing.Icon]::ExtractAssociatedIcon("$app\Trove.exe").ToBitmap().GetPixel(16, 4)
if ($c.Name -ne 'ff0f766e') { throw "The program has the wrong icon: $c" }
schtasks /Query /TN "Trove\$env:USERNAME" /V /FO LIST | Select-String 'Status|Task To Run|Schedule Type|Power'

Say 'Connecting and syncing'
$link = (Api POST handoff @{ kind = 'sync' }).link
Trove pair $link | Out-Null
Start-Sleep 3
Picture '6-connected'
# Whether this computer has a security chip that works, as Windows sees it. With one, Trove has to use it.
$chip = Get-Tpm
Write-Host "The security chip: $($chip | Select-Object TpmPresent, TpmReady, TpmEnabled, ManufacturerIdTxt | ConvertTo-Json -Compress)"
$chip = $chip.TpmPresent -and $chip.TpmReady
$me = (Api GET devices).items | Where-Object { $_.kind -eq 'sync' }
if ($chip -ne [bool]$me.chip_since) { throw "Security chip: $chip, but the server says '$($me.chip_since)'" }
if ($chip) {
    $token = (Get-Content "$env:LOCALAPPDATA\Trove\config.json" -Raw | ConvertFrom-Json).server.token
    $code = curl.exe -ks -o NUL -w '%{http_code}' "$at/api/v1/self" -H "authorization: Bearer $token"
    if ($code -ne 401) { throw "The token opens the server without the chip: $code" }
}
$folder = (Status).available[0].folder_id
$files = "$env:USERPROFILE\Trove\Files"
Trove add $folder $files | Out-Null
Until 'a file from the server is here' 60 { Test-Path "$files\Letters\Grüße.txt" }
if (-not (Online "$files\Letters\Grüße.txt")) { throw 'A new file was downloaded although nobody opened it' }
Write-Host "Explorer says about a file that is online only: $(Shown "$files\Letters\Grüße.txt")"
if ((Get-Content "$files\Letters\Grüße.txt" -Raw) -notmatch 'from the server') { throw 'Opening a file did not bring its content' }
if (Online "$files\Letters\Grüße.txt") { throw 'It is still online only after it was opened' }
$docs = [Environment]::GetFolderPath('MyDocuments')
Set-Content "$docs\cv.txt" 'my cv' -NoNewline
Trove create 'Documents (Sam)' $docs | Out-Null
Until 'Documents is on the server' 60 { (There 'Documents (Sam)/cv.txt') -match 'my cv' }
Set-Content "$files\report.txt" 'draft' -NoNewline
Until 'a new file is on the server' 60 { (There 'Files/report.txt') -match 'draft' }
Rename-Item "$files\report.txt" 'Report.txt'
Rename-Item "$files\Letters" 'Post'
Until 'a renamed folder is renamed there' 60 { (There 'Files/Post/Grüße.txt') -match 'from the server' }
Until 'so is a file that only changed case' 60 { (There 'Files/Report.txt') -match 'draft' }

Say 'A folder that is added on the server comes by itself'
$photos = (Api POST folders @{ name = 'Photos' }).folder_id
wsl -u root -- sh -c "head -c 20000000 /dev/urandom > /root/trove/files/Photos/a.raw"
$new = "$env:USERPROFILE\Trove\Photos"
Until 'it is here, with its files' 60 { Test-Path "$new\a.raw" }
if (-not (Online "$new\a.raw")) { throw 'Its files were downloaded although nobody opened them' }
if ((Get-FileHash "$new\a.raw").Hash -ne (wsl -u root -- sha256sum /root/trove/files/Photos/a.raw).Split(' ')[0]) { throw 'Its file cannot be opened' }
Trove remove $photos | Out-Null
Start-Sleep 3
if ((Status).folders | Where-Object folder_id -eq $photos) { throw 'It came back although it was stopped' }
Start-Sleep 2
Picture '6-not-here'

Say 'A file that is in use, a large one and many small ones'
Set-Content "$files\locked.txt" 'locked' -NoNewline
$lock = [IO.File]::Open("$files\locked.txt", 'Open', 'ReadWrite', 'None')
$big = New-Object byte[] 200MB
(New-Object Random 7).NextBytes($big)
[IO.File]::WriteAllBytes("$files\film.mov", $big)
New-Item -ItemType Directory "$files\many" | Out-Null
1..1000 | ForEach-Object { [IO.File]::WriteAllText("$files\many\$_.txt", "file $_") }
Until 'all small files arrived although one is locked' 120 { (wsl -u root -- sh -c 'ls /root/trove/files/Files/many | wc -l').Trim() -eq '1000' }
Start-Sleep 1
Picture '7-syncing'
$hash = (Get-FileHash "$files\film.mov").Hash
Until 'the large file arrived whole' 180 { (wsl -u root -- sh -c 'sha256sum /root/trove/files/Files/film.mov 2>/dev/null').Split(' ')[0] -eq $hash }
# One byte changes on the server. Only its block comes down, and the rest is taken from the file that is here.
function Sent { (wsl -u root -- sh -c 'cat /sys/class/net/*/statistics/tx_bytes' | Measure-Object -Sum).Sum }
Start-Sleep 5
$was = (Get-Item "$files\film.mov").LastWriteTimeUtc
$sent = Sent
if ($sent -lt 200MB) { throw 'The bytes that the server sent cannot be counted' }
wsl -u root -- sh -c 'printf x | dd of=/root/trove/files/Files/film.mov bs=1 seek=100000000 conv=notrunc 2>/dev/null'
$new = (wsl -u root -- sh -c 'sha256sum /root/trove/files/Files/film.mov').Split(' ')[0]
Until 'a change to the large file arrived' 180 { $f = Get-Item "$files\film.mov" -ErrorAction SilentlyContinue; $f -and $f.LastWriteTimeUtc -ne $was }
if ((Get-FileHash "$files\film.mov").Hash -ne $new) { throw 'It is not the file that the server has' }
$sent = (Sent) - $sent
Write-Host "The server sent $([math]::Round($sent / 1MB, 1)) MB of 200 MB"
if ($sent -gt 60MB) { throw 'The whole file was downloaded again' }
$hash = $new
# The server gets a newer version of a file that is open here. It has to wait, and nothing else does.
Set-Content "$files\open.txt" 'old' -NoNewline
Until 'the file is there' 60 { (There 'Files/open.txt') -match 'old' }
$open = [IO.File]::Open("$files\open.txt", 'Open', 'Read', 'Read')
wsl -u root -- sh -c "echo newer > /root/trove/files/Files/open.txt"
Until 'the open file is reported' 60 { (Status).folders.issues | Where-Object path -eq 'open.txt' }
wsl -u root -- sh -c "echo meanwhile > /root/trove/files/Files/other.txt"
Until 'other files still arrive' 60 { Test-Path "$files\other.txt" }
Set-Content "$files\mine.txt" 'from here' -NoNewline
Until 'and still leave' 60 { (There 'Files/mine.txt') -match 'from here' }
$open.Close()
Until 'the newer version followed once the file was closed' 150 { (Get-Content "$files\open.txt" -Raw -ErrorAction SilentlyContinue) -match 'newer' }
$lock.Close()
Until 'the locked file followed once it was free' 120 { (There 'Files/locked.txt') -match 'locked' }

Say 'Changes on the server'
# Who looks at the window sees a problem there, and gets no notification.
Get-Process Trove | ForEach-Object CloseMainWindow | Out-Null
Until 'the window is closed' 20 { -not (Get-Process Trove | Where-Object MainWindowTitle) }
wsl -u root -- sh -c "cd /root/trove/files/Files && echo changed there > Report.txt && rm -r many && echo x > 'aux.txt'"
Until 'a change arrived' 90 { (Get-Content "$files\Report.txt" -Raw -ErrorAction SilentlyContinue) -match 'changed there' }
Until 'a deletion arrived' 90 { -not (Test-Path "$files\many") }
Until 'everything is up to date' 120 { $s = Status; $s -and -not ($s.folders | Where-Object state -ne 'ok') }
$odd = (Status).folders.issues
Write-Host ($odd | ConvertTo-Json -Depth 5)
if (-not ($odd | Where-Object path -like '*aux.txt')) { throw 'A name that Windows cannot store was not reported' }
if (@($odd).Count -ne 1) { throw 'Something else was reported too' }
Start-Sleep 4
Picture '8-in-step'

Say 'Problems, and the buttons that settle them'
function Health { try { Trove health | ConvertFrom-Json } catch { $null } }
function Press($what) { Trove ask ($what | ConvertTo-Json -Depth 5 -Compress) | Out-Null }
# How many notifications of Trove there are. Only the older PowerShell can ask Windows for that.
function Notes {
    [int](powershell.exe -NoProfile -Command "[void][Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]; @([Windows.UI.Notifications.ToastNotificationManager]::History.GetHistory('Trove.App')).Count")
}
$h = Health
if ($h.state -ne 'attention' -or $h.problem_count -ne 1) { throw "The name is not shown as a problem: $($h | ConvertTo-Json -Depth 9)" }
Until 'there is a notification about it' 20 { (Notes) -eq 1 }
Press $h.problems[0].actions[0].ask
Until 'the file arrived under its new name' 60 { Test-Path "$files\aux_.txt" }
Until 'nothing is wrong any more' 60 { (Health).state -eq 'ok' }
Until 'the notification is gone' 20 { (Notes) -eq 0 }
Picture '8-all-good'
Set-Content "$files\plan.txt" 'first' -NoNewline
Until 'a plan is on the server' 60 { (There 'Files/plan.txt') -match 'first' }
Until 'it is in step' 60 { (Health).state -eq 'ok' }
Trove pause | Out-Null
wsl -u root -- sh -c "echo from the server > /root/trove/files/Files/plan.txt"
Start-Sleep 2
Set-Content "$files\plan.txt" 'from the laptop' -NoNewline
Trove resume | Out-Null
Until 'the conflict is shown' 60 { (Health).problems.versions }
Until 'and Windows says so' 20 { (Notes) -eq 1 }
Start-Sleep 2
Picture '8-notification'
Start-Process 'trove:show'
Until 'its button opens the window' 20 { Get-Process Trove | Where-Object MainWindowTitle }
Start-Sleep 4
Picture '8-conflict'
Press ((Health).problems[0].versions | Where-Object path -like '*conflict copy*').keep
Until 'the conflict is settled' 60 { (Health).state -eq 'ok' }
Until 'on the server too' 60 { (wsl -u root -- sh -c 'ls /root/trove/files/Files | grep -c plan').Trim() -eq '1' }
# The page's buttons are not windows of their own, so this presses one as a screen reader does.
# What Trove's window says, to find out why something is not there.
function Words {
    $ui = [Windows.Automation.AutomationElement]
    foreach ($w in $ui::RootElement.FindAll('Children', [Windows.Automation.PropertyCondition]::new($ui::NameProperty, 'Trove'))) {
        $w.FindAll('Descendants', [Windows.Automation.Condition]::TrueCondition) | ForEach-Object { $_.Current.Name } | Where-Object { $_ } | Select-Object -Unique | ForEach-Object { "  says: $_" }
    }
}
function Choose($name) {
    $ui = [Windows.Automation.AutomationElement]
    foreach ($w in $ui::RootElement.FindAll('Children', [Windows.Automation.PropertyCondition]::new($ui::NameProperty, 'Trove'))) {
        $b = $w.FindFirst('Descendants', [Windows.Automation.PropertyCondition]::new($ui::NameProperty, $name))
        $press = $null
        if ($b -and $b.TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern, [ref] $press)) {
            # The page may draw itself anew just then. The button is looked for again.
            try { $press.Invoke(); return $true } catch { Write-Host "$name could not be pressed: $_" }
        }
    }
    $false
}
Until 'the settings are open' 30 { Choose 'Settings' }
Start-Sleep 2
Picture '8-settings'
try { Rename-Item $files 'Elsewhere'; throw 'Renamed' } catch { if ("$_" -eq 'Renamed') { throw 'Windows lets go of a folder that Trove looks after' } }
Stop-Trove
if (-not (Move-Root $files 'Elsewhere')) { Trove detach | Out-Null; Rename-Item $files 'Elsewhere' }
Start-Trove
Until 'the missing folder is noticed' 60 { (Health).problems.actions.view -contains 'locate' }
$id = (Status).folders | Where-Object path -eq $files | ForEach-Object folder_id
Press @{ do = 'locate'; folder_id = $id; path = "$env:USERPROFILE\Trove\Elsewhere" }
$files = "$env:USERPROFILE\Trove\Elsewhere"
Until 'it goes on where it is now' 60 { (Health).state -eq 'ok' }

Say 'On-demand files'
Write-Host "In the sidebar: $((Sidebar) -join ', ')"
if (-not (Sidebar)) { throw 'Trove is not in the sidebar' }
wsl -u root -- sh -c "head -c 30000000 /dev/urandom > '/root/trove/files/Files/online only.bin'"
Until 'a large file is listed' 60 { Test-Path "$files\online only.bin" }
if (-not (Online "$files\online only.bin")) { throw 'It was downloaded' }
$raw = 'Trip', 'Trip/Day', 'Trip/Day/Late' | ForEach-Object { "$_/1.raw", "$_/2.raw", "$_/3.raw" }
$make = ($raw | ForEach-Object { "head -c 5000000 /dev/urandom > /root/new/$_" }) -join ' && '
wsl -u root -- sh -c "mkdir -p /root/new/Trip/Day/Late && $make && mv /root/new/Trip /root/trove/files/Files/"
Until 'a new folder with folders in it is listed' 60 { @(Get-ChildItem "$files\Trip" -Recurse -File -ErrorAction SilentlyContinue).Count -eq 9 }
Get-ChildItem "$files\Trip" -Recurse -File | ForEach-Object { if (-not (Online $_.FullName)) { throw "$($_.FullName) was downloaded" } }
# What somebody asks for works also when nothing is to be freed by itself.
Press @{ do = 'set'; name = 'storage_sense'; on = $false }
attrib +U -P "$files\film.mov"
Until 'Free up space frees a file' 60 { Online "$files\film.mov" }
attrib +P -U "$files\film.mov"
Until 'Always keep on this device brings it back' 90 { -not (Online "$files\film.mov") }
Press @{ do = 'set'; name = 'storage_sense'; on = $true }
if ((Get-FileHash "$files\film.mov").Hash -ne $hash) { throw 'It is not the same file any more' }
foreach ($f in 'film.mov', 'online only.bin', 'Report.txt') { Write-Host "Explorer says about ${f}: $(Shown "$files\$f")" }
Explorer $files 'on-demand'
# Windows Server never adds the Status column when a folder is shown for the first time.
if ((Get-Content "$files\.trove\columns" -ErrorAction SilentlyContinue) -notcontains "$files|$(Split-Path $files -Leaf)") { throw 'Trove did not add the Status column' }
if ((wsl -u root -- sh -c 'sha256sum /root/trove/files/Files/film.mov').Split(' ')[0] -ne $hash) { throw 'The server has something else now' }

Say 'A check-up, and freeing space on request'
function Checked { (Status).folders | Where-Object folder_id -eq $id | ForEach-Object { $_.check.last } }
Set-Content "$files\kept.bin" ('k' * 100000) -NoNewline
Until 'a file to keep is on the server' 60 { (Health).state -eq 'ok' -and (There 'Files/kept.bin').Length -ge 100000 }
attrib +P -U "$files\kept.bin"
$given = Online "$files\online only.bin"
Trove check | Out-Null
Until 'every file was checked' 120 { (Checked).ended -and -not ((Status).folders | Where-Object { $_.check.running }) }
Write-Host (Checked | ConvertTo-Json -Compress)
if ((Checked).damaged -or (Checked).fixed -or -not (Checked).files -or -not (Checked).online) { throw 'The check-up went wrong' }
if ($given -ne (Online "$files\online only.bin")) { throw 'The check-up downloaded a file' }
# What was used in the last 10 minutes stays, so these are made older. Only one of them may be freed.
attrib -P -U "$files\film.mov"
foreach ($f in 'film.mov', 'kept.bin') { $i = Get-Item "$files\$f"; $i.CreationTime = $i.LastWriteTime = $i.LastAccessTime = (Get-Date).AddDays(-20) }
function Unused($days) { ((Trove ask '{"do":"space"}' | ConvertFrom-Json).unused | Where-Object days -eq $days).files }
# Trove reads them again because of the new times, which counts as use.
Until 'a file that was not used for a week can be freed' 90 { (Get-Item "$files\film.mov").LastAccessTime = (Get-Date).AddDays(-20); (Unused 7) -eq 1 }
if (Unused 30) { throw 'It offers a file that was used in that time' }
Start-Process 'trove:show'
Start-Sleep 4
Picture '9-checked'
Until 'the window offers to free space' 30 { Choose 'Free up space…' }
Start-Sleep 3
Picture '9-free-up'
# A press is lost if the page draws itself anew just then. Behind an open question the button can't be found.
Until 'the question is closed' 30 { if (Choose 'Cancel') { $true } else { Choose 'Free up space…' | Out-Null; $false } }
Trove space | Write-Host
Trove free 30 | Write-Host
if (Online "$files\film.mov") { throw 'It freed a file that was used in that time' }
Until 'a file that was not used for a week is freed' 60 { Trove free 7 | Write-Host; Online "$files\film.mov" }
if (Online "$files\kept.bin") { throw 'It freed a file that is always kept' }
if ((Get-FileHash "$files\film.mov").Hash -ne $hash) { throw 'It came back differently' }
Until 'all is well after that' 60 { (Health).state -eq 'ok' }

Say 'The right-click menu'
# What the menu offers for a file, as Windows puts it together, without the marks for the keyboard.
function Menu($path) { (New-Object -ComObject Shell.Application).Namespace((Split-Path $path)).ParseName((Split-Path $path -Leaf)).Verbs() | Where-Object Name }
function Pick($path, $entry) {
    $v = Menu $path | Where-Object { $_.Name.Replace('&', '') -eq $entry }
    if (-not $v) { throw "The menu of $path has no '$entry', only: $((Menu $path).Name -join ', ')" }
    @($v)[0].DoIt()
}
$plan = "$files\Post\Plan 100%.txt"
[IO.File]::WriteAllText($plan, 'the first plan')
Until 'a plan is on the server' 60 { (There 'Files/Post/Plan 100%.txt') -match 'the first plan' }
Start-Sleep 2
[IO.File]::WriteAllText($plan, 'a worse plan')
Until 'and so is a worse one' 60 { (There 'Files/Post/Plan 100%.txt') -match 'a worse plan' }
Until 'the entry is there' 30 { (Menu $plan).Name -contains 'Older versions' }
Write-Host "The menu has: $((Menu $plan).Name -join ', ')"
$outside = "$env:USERPROFILE\Outside\outside.txt"
New-Item -ItemType Directory (Split-Path $outside) | Out-Null
Set-Content $outside 'x'
if ((Menu $outside).Name -contains 'Older versions') { throw 'It is there for files that are not in Trove' }
Pick $plan 'Free up space'
Until 'Free up space in the menu frees a file' 60 { Online $plan }
Pick $plan 'Always keep on this device'
Until 'Always keep on this device in the menu brings it back' 60 { -not (Online $plan) }
Until 'all is well' 60 { (Health).state -eq 'ok' }
Pick $plan 'Older versions'
# Pressed again if nothing comes of it, because the page may not listen yet when its button is there.
$tries = 0
Until 'an older version is there to look at' 30 {
    $there = Get-ChildItem "$env:LOCALAPPDATA\Trove\versions" -Recurse -Filter 'Plan 100% (version 1).txt' -ErrorAction SilentlyContinue
    if (-not $there -and $script:tries++ % 10 -eq 0) { Choose 'Open' | Out-Null }
    $there
}
Write-Host "It took $tries looks"
Start-Sleep 3
Picture '8-older-version-open'
Get-Process notepad -ErrorAction SilentlyContinue | Stop-Process -Force
Until 'it can be restored' 30 { Choose 'Restore' }
Until 'the older version is here' 60 { (Get-Content $plan -Raw -ErrorAction SilentlyContinue) -eq 'the first plan' }
if ((There 'Files/Post/Plan 100%.txt') -notmatch 'the first plan') { throw 'The server has another one' }
Start-Sleep 2
Picture '8-older-versions'
# Windows Server 2025 has the two menus of Windows 11. The tests run as an administrator, so nobody is asked.
Until 'it is asked to go into the first menu' 30 { Choose 'Put it there' }
Until 'it is in the first menu' 60 { (Status) -and (Get-AppxPackage Trove.Menu) }
Until 'and only once' 20 { -not (Test-Path -LiteralPath 'HKCU:\Software\Classes\*\shell\Trove.Versions') }
Get-Process Trove | ForEach-Object CloseMainWindow | Out-Null
Add-Type -Namespace Keys -Name Board -MemberDefinition '[DllImport("user32")] public static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extra);'
function First-Menu($path, $picture) {
    Start-Process explorer.exe "`"$(Split-Path $path)`""
    Start-Sleep 5
    $ui = [Windows.Automation.AutomationElement]
    $is = [Windows.Automation.PropertyCondition]::new($ui::ControlTypeProperty, [Windows.Automation.ControlType]::ListItem)
    # Explorer may leave out the ending.
    $names = (Split-Path $path -Leaf), (Split-Path $path -LeafBase)
    $item = $ui::RootElement.FindAll('Descendants', $is) | Where-Object { $_.Current.Name -in $names } | Select-Object -First 1
    if (-not $item) { Picture $picture; throw "Explorer does not show $path" }
    $item.GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Select()
    $item.SetFocus()
    # The key beside the right Ctrl opens the first menu.
    0, 2 | ForEach-Object { [Keys.Board]::keybd_event(0x5D, 0, $_, [UIntPtr]::Zero) }
    Start-Sleep 4
    Picture $picture
}
# An entry of a menu that is open.
function Entry($name) {
    $ui = [Windows.Automation.AutomationElement]
    $is = [Windows.Automation.AndCondition]::new([Windows.Automation.PropertyCondition]::new($ui::NameProperty, $name), [Windows.Automation.PropertyCondition]::new($ui::ControlTypeProperty, [Windows.Automation.ControlType]::MenuItem))
    $ui::RootElement.FindFirst('Descendants', $is)
}
function Close-Explorer { (New-Object -ComObject Shell.Application).Windows() | ForEach-Object { $_.Quit() } }
First-Menu $plan '8-first-menu'
$e = Entry 'Older versions'
if (-not $e) { throw 'The first menu does not have it' }
if (-not (Entry 'Free up space')) { throw 'The first menu does not have Free up space' }
$e.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
Until 'the first menu opens the older versions' 30 { Choose 'Refresh' }
Start-Sleep 2
Picture '8-from-first-menu'
Close-Explorer
First-Menu $outside '8-first-menu-outside'
if (-not (Entry 'Properties')) { throw 'This test tests nothing' }
if (Entry 'Older versions') { throw 'The first menu has it for files that are not in Trove' }
[Windows.Forms.SendKeys]::SendWait('{ESC}')
Close-Explorer
Remove-Item (Split-Path $outside) -Recurse

Say 'A subfolder that is left out'
$trip = ((Trove ask (@{ do = 'subfolders'; folder_id = $id } | ConvertTo-Json -Compress) | ConvertFrom-Json).subfolders | Where-Object name -eq 'Trip').id
if (-not $trip) { throw 'The subfolder is not offered' }
Press @{ do = 'choose_subfolders'; folder_id = $id; leave_out = @($trip) }
Until 'it leaves this computer' 60 { -not (Test-Path "$files\Trip") }
Until 'all is well without it' 60 { (Health).state -eq 'ok' }
if ([int](wsl -u root -- sh -c 'find /root/trove/files/Files/Trip -type f | wc -l') -ne 9) { throw 'Leaving a subfolder out deleted something on the server' }
Press @{ do = 'choose_subfolders'; folder_id = $id; sync = @($trip) }
Until 'it is back' 60 { @(Get-ChildItem "$files\Trip" -Recurse -File -ErrorAction SilentlyContinue).Count -eq 9 }
Get-ChildItem "$files\Trip" -Recurse -File | ForEach-Object { if (-not (Online $_.FullName)) { throw "$($_.FullName) was downloaded" } }

Say 'What another program looks after is not suggested'
function Place($kind) { (Trove places | ConvertFrom-Json).personal | Where-Object kind -eq $kind }
$music = (Place 'Music').path
if (-not $music) { throw 'Music is not offered' }
if ((Place 'Music').looked_after) { throw 'Somebody looks after Music already, so this tests nothing' }
New-Item -ItemType Directory -Force "$music\Cloud" | Out-Null
Set-Content -LiteralPath "$music\Cloud\.sync_62bd2a8039cd.db" ''
$care = (Place 'Music').looked_after
if ($care.by -ne 'Nextcloud' -or $care.inside -ne "$music\Cloud") { throw "It does not see the other program: $($care | ConvertTo-Json -Compress)" }
if ((Place 'Music').problem) { throw 'A trace is enough to refuse the folder' }
Remove-Item "$music\Cloud" -Recurse -Force
if ((Place 'Music').looked_after) { throw 'It still sees a program that is gone' }

Say 'A folder of this computer that stands for a subfolder on the server'
$downloads = ((Trove places | ConvertFrom-Json).personal | Where-Object kind -eq 'Downloads').path
if (-not $downloads) { throw 'Downloads is not offered' }
New-Item -ItemType Directory -Force $downloads | Out-Null
Set-Content -LiteralPath "$downloads\mine.txt" 'from Downloads'
Trove add $id $downloads 'Trip' | Out-Null
$part = ((Status).folders | Where-Object path -eq $downloads).folder_id
if (-not $part) { throw 'It is not in the list' }
function Trips { @(Get-ChildItem $downloads -Recurse -File -ErrorAction SilentlyContinue | Where-Object { $_.FullName -notlike '*\.trove\*' -and $_.Name -notin 'mine.txt', 'desktop.ini' }) }
Until 'its files are in Downloads' 60 { (Trips).Count -eq 9 }
Trips | ForEach-Object { if (-not (Online $_.FullName)) { throw "$($_.FullName) was downloaded" } }
Until 'what was there is on the server' 60 { (There 'Files/Trip/mine.txt') -match 'from Downloads' }
Until 'the files are not there twice' 60 { -not (Test-Path "$files\Trip") }
Until 'all is well with both' 60 { (Health).state -eq 'ok' }
if ([int](wsl -u root -- sh -c 'find /root/trove/files/Files/Trip -type f | wc -l') -ne 10) { throw 'The server does not have what it should' }
$one = (Trips)[0]
Get-Content -LiteralPath $one.FullName -Raw | Out-Null
if (Online $one.FullName) { throw 'Opening a file there did not download it' }
Write-Host "In the sidebar: $((Sidebar) -join ', ')"
if (-not ((Sidebar) -match 'Trip')) { throw 'It is not in the sidebar' }
Press @{ do = 'remove_folder'; folder_id = $part }
if (-not (Test-Path -LiteralPath "$downloads\mine.txt")) { throw 'Stopping it deleted a file here' }
Remove-Item -LiteralPath "$downloads\mine.txt"
if ([int](wsl -u root -- sh -c 'find /root/trove/files/Files/Trip -type f | wc -l') -ne 10) { throw 'Stopping it deleted something on the server' }
wsl -u root -- rm /root/trove/files/Files/Trip/mine.txt
Press @{ do = 'choose_subfolders'; folder_id = $id; sync = @($trip) }
Until 'the subfolder is back in its folder' 60 { @(Get-ChildItem "$files\Trip" -Recurse -File -ErrorAction SilentlyContinue).Count -eq 9 }

Say 'An on-demand folder that was renamed'
Stop-Trove
$moved = Move-Root $files 'Files'
Start-Trove
if ($moved) {
    Until 'the missing folder is noticed again' 60 { (Health).problems.actions.view -contains 'locate' }
    $files = "$env:USERPROFILE\Trove\Files"
    Press @{ do = 'locate'; folder_id = $id; path = $files }
    # Health says nothing about a folder that is only just being opened. Its files can be read once it is open.
    Until 'it goes on under its new name' 90 { (Health).state -eq 'ok' -and ((Status).folders | Where-Object folder_id -eq $id).state -eq 'ok' }
    if (-not (Online "$files\online only.bin")) { throw 'Renaming the folder downloaded the file, or lost it' }
    if (-not (Sidebar)) { throw 'The renamed folder is not in the sidebar' }
    $sum = (wsl -u root -- sh -c "sha256sum '/root/trove/files/Files/online only.bin'").Split(' ')[0]
    if ((Get-FileHash "$files\online only.bin").Hash -ne $sum) { throw 'It cannot be opened, or is another file now' }
    attrib +U -P "$files\online only.bin"
    Until 'and it can be freed again' 60 { Online "$files\online only.bin" }
}
Until 'all is well' 60 { (Health).state -eq 'ok' }

Say 'A folder that was synced before there were on-demand files'
function List($dir) { (Get-ChildItem $dir -Recurse -File | ForEach-Object { "$($_.FullName.Substring($dir.Length)) $($_.Length) $($_.LastWriteTimeUtc.Ticks)" }) -join "`n" }
$before = List $files
Restart-With { param($c) $c.folders | ForEach-Object { $_.on_demand = $false } }
Until 'files that were online only are here' 90 { (List $files) -eq $before }
if (Online "$files\online only.bin") { throw 'It is still online only' }
if (Sidebar) { throw 'An ordinary folder is in the sidebar' }
# This is how settings from before look.
Restart-With { param($c) $c.folders | ForEach-Object { $_.PSObject.Properties.Remove('on_demand') } }
if ((List $files) -ne $before) { throw 'Files changed when the folder became an on-demand folder' }
if ((Get-FileHash "$files\film.mov").Hash -ne $hash) { throw 'It is not the same file any more' }
if (-not (Sidebar)) { throw 'The folder is not in the sidebar' }
Until 'every file has its mark' 60 { (Shown "$files\film.mov") -and (Shown "$docs\cv.txt") }
Write-Host "Explorer says: $(Shown "$files\film.mov"), $(Shown "$docs\cv.txt")"
Set-Content "$files\Report.txt" 'edited afterwards' -NoNewline
Until 'changes still leave' 60 { (There 'Files/Report.txt') -match 'edited afterwards' }

Say 'Windows forgets about the folder, which deletes what is online only'
attrib +U -P "$files\online only.bin"
Until 'it is freed' 60 { Online "$files\online only.bin" }
Stop-Trove
Trove detach | Out-Null
if (Test-Path "$files\online only.bin") { throw 'This test tests nothing' }
Restart-With
Until 'the file is back, and nobody took it for deleted' 90 { Test-Path "$files\online only.bin" }
if ((wsl -u root -- sh -c "stat -c %s '/root/trove/files/Files/online only.bin'").Trim() -ne '30000000') { throw 'It is gone from the server' }

Say 'A disk that is nearly full'
$vhd = "$env:TEMP\small.vhdx"
[IO.File]::WriteAllLines("$env:TEMP\disk.txt", @("create vdisk file=`"$vhd`" maximum=3000 type=expandable", "select vdisk file=`"$vhd`"", 'attach vdisk', 'create partition primary', 'format fs=ntfs quick label=small', 'assign letter=S'))
diskpart /s "$env:TEMP\disk.txt" | Out-Null
Trove create 'Videos' 'S:\Videos' | Out-Null
$part = New-Object byte[] 100MB
$sums = @{}
1..6 | ForEach-Object {
    (New-Object Random $_).NextBytes($part)
    [IO.File]::WriteAllBytes("S:\Videos\$_.mov", $part)
    # When a file was changed counts as use too.
    if ($_ -lt 6) { (Get-Item "S:\Videos\$_.mov").LastWriteTime = (Get-Date).AddDays(-$_ - 10) }
    $sums["$_"] = (Get-FileHash "S:\Videos\$_.mov").Hash
}
Until 'the videos are on the server' 180 { (wsl -u root -- sh -c 'ls /root/trove/files/Videos | wc -l').Trim() -eq '6' }
Until 'everything is up to date' 60 { -not ((Status).folders | Where-Object state -ne 'ok') }
# The first ones were not used for days, and the last one was used just now.
1..5 | ForEach-Object { $f = Get-Item "S:\Videos\$_.mov"; $f.CreationTime = (Get-Date).AddDays(-$_ - 10); $f.LastAccessTime = (Get-Date).AddDays(-$_ - 1) }
Press @{ do = 'set'; name = 'storage_sense'; on = $false }
$left = (Get-PSDrive S).Free
fsutil file createnew S:\ballast.bin ($left - 150MB) | Out-Null
# Trove looks 20 seconds after it opened the folder.
Start-Sleep 40
1..6 | ForEach-Object { if (Online "S:\Videos\$_.mov") { throw "$_.mov was freed although that is turned off" } }
Press @{ do = 'set'; name = 'storage_sense'; on = $true }
Until 'space was freed' 150 { (Get-PSDrive S).Free -gt 400MB }
1..6 | ForEach-Object { Write-Host "$_.mov is $(if (Online "S:\Videos\$_.mov") { 'online only' } else { 'here' })" }
if (-not (Online 'S:\Videos\5.mov') -or (Online 'S:\Videos\6.mov')) { throw 'It freed the wrong files' }
if ((Get-FileHash 'S:\Videos\5.mov').Hash -ne $sums['5']) { throw 'A freed file came back differently' }
if ((wsl -u root -- sh -c 'ls /root/trove/files/Videos | wc -l').Trim() -ne '6') { throw 'Freed files were taken for deleted' }
Trove remove ((Status).folders | Where-Object name -eq 'Videos').folder_id | Out-Null
if ((wsl -u root -- sh -c 'ls /root/trove/files/Videos | wc -l').Trim() -ne '6') { throw 'Files went from the server when the folder was removed here' }
[IO.File]::WriteAllLines("$env:TEMP\disk.txt", @("select vdisk file=`"$vhd`"", 'detach vdisk'))
diskpart /s "$env:TEMP\disk.txt" | Out-Null

Say 'Away from home'
function Confirm-SignIn($url) { curl.exe -sSf --get --data-urlencode "url=$url" "$tailscale/confirm"; if ($LASTEXITCODE) { throw "Nobody asked to sign in at $url" } }
$env:TROVE_AWAY_CONTROL = $tailscale
# Only the super admin may turn this on, with one code from a phone to sign in and another for this.
function Code($secret, $ahead) {
    $bits = -join ($secret.ToCharArray() | ForEach-Object { [Convert]::ToString('ABCDEFGHIJKLMNOPQRSTUVWXYZ234567'.IndexOf($_), 2).PadLeft(5, '0') })
    [byte[]]$phone = for ($i = 0; $i + 8 -le $bits.Length; $i += 8) { [Convert]::ToByte($bits.Substring($i, 8), 2) }
    [byte[]]$step = [BitConverter]::GetBytes([long][math]::Floor([DateTimeOffset]::UtcNow.ToUnixTimeSeconds() / 30) + $ahead)
    [Array]::Reverse($step)
    $h = (New-Object Security.Cryptography.HMACSHA1 (, $phone)).ComputeHash($step)
    $o = $h[19] -band 15
    $n = (($h[$o] -band 127) * 16777216 + $h[$o + 1] * 65536 + $h[$o + 2] * 256 + $h[$o + 3]) % 1000000
    $n.ToString('000000')
}
$sam = $key
$key = $made.super_admin_key
$phone = (Api POST self/code @{}).secret
$key = (Api POST devices @{ kind = 'browser'; name = 'Super admin'; code = (Code $phone 0) }).token
if (-not $key) { throw 'The super admin could not sign in' }
Api POST self/code/confirm @{ code = (Code $phone 1) } | Out-Null
Api PATCH away @{ on = $true } | Out-Null
Until 'the server has to sign in' 30 { (Api GET away).sign_in_url }
Confirm-SignIn (Api GET away).sign_in_url
Until 'the server is connected' 30 { (Api GET away).state -eq 'on' }
$key = $sam
Restart-With $null
Until 'the computer hears of it' 30 { (Status).away.address }
Start-Process "$app\Trove.exe"
Start-Sleep 4
Picture '7-away-offered'
$signin = Trove ask '{"do":"away_sign_in"}' | ConvertFrom-Json
Confirm-SignIn $signin.url
Until 'it will work away from home' 60 { (Status).away.works -eq $true }
Picture '7-away-works'
# Nothing answers at the ordinary address, as on any other network.
Restart-With { param($c) $c.server.addresses = @('localhost:18449') }
if (-not (Status).away.used) { throw 'It did not take the way through Tailscale' }
Set-Content "$files\from afar.txt" 'from afar' -NoNewline
Until 'a file goes up from afar' 60 { (There 'Files/from afar.txt') -match 'from afar' }
wsl -u root -- sh -c "head -c 30000000 /dev/urandom > '/root/trove/files/Files/to afar.bin'"
Until 'a file comes down from afar' 90 { (Test-Path "$files\to afar.bin") -and (Get-Item "$files\to afar.bin").Length -eq 30000000 }
$there = (wsl -u root -- sha256sum '/root/trove/files/Files/to afar.bin').Split(' ')[0]
if ((Get-FileHash "$files\to afar.bin").Hash -ne $there) { throw 'It came down differently' }
Get-Process trove-away | Select-Object Name, @{ n = 'MB'; e = { [int]($_.WorkingSet64 / 1MB) } } | Format-Table | Out-String | Write-Host
Restart-With { param($c) $c.server.addresses = @('localhost:18443') }
if ((Get-Process trove-away).Count -gt 1) { throw 'An old trove-away still runs' }
Trove ask '{"do":"away","on":false}' | Out-Null
Until 'it is off' 20 { -not (Get-Process trove-away -ErrorAction SilentlyContinue) }

Say 'It comes back by itself'
taskkill /F /IM Trove.exe | Out-Null
taskkill /F /IM trove-engine.exe | Out-Null
Set-Content "$files\while away.txt" 'offline' -NoNewline
schtasks /Run /TN "Trove\$env:USERNAME" | Out-Null
Until 'what was made meanwhile is on the server' 60 { (There 'Files/while away.txt') -match 'offline' }

Say 'Installing over it, as an update does'
Run $Setup '/VERYSILENT /SUPPRESSMSGBOXES'
Until 'it runs again' 30 { (Status).connection.state -eq 'online' }
Set-Content "$files\after.txt" 'after the update' -NoNewline
Until 'it still syncs' 60 { (There 'Files/after.txt') -match 'after the update' }
$memory = Get-Process Trove, trove-engine | Select-Object Name, @{ n = 'MB'; e = { [int]($_.WorkingSet64 / 1MB) } }, @{ n = 'CPU seconds'; e = { [math]::Round($_.CPU, 1) } }
$memory | Format-Table | Out-String | Write-Host

Say 'One folder for everyone on this computer'
$team = 'C:\Trove\Team'
$teamId = (Api POST folders @{ name = 'Team' }).folder_id
wsl -u root -- sh -c "echo minutes of the meeting > /root/trove/files/Team/minutes.txt && echo to be freed > /root/trove/files/Team/free.txt"
$pc = Api POST keys @{ label = 'Reception'; access = @(@{ folder_id = $teamId; role = 'editor' }) }
function Everyone($what) { Trove everyone ($what | ConvertTo-Json -Depth 5 -Compress) | Out-Null }
function Shared { try { Trove everyone status | ConvertFrom-Json } catch { $null } }
$admin = $key; $key = $pc.secret; $once = (Api POST handoff @{ kind = 'sync' }).link; $key = $admin
Everyone @{ do = 'share'; folder_id = $teamId; path = $team; link = $once }
Until 'its files are listed' 60 { Test-Path "$team\minutes.txt" }
$service = Get-CimInstance Win32_Service -Filter "Name='TroveShared'"
Write-Host "The service runs as $($service.StartName) from $($service.PathName)"
$pw = ConvertTo-SecureString ('Pr0be!' + [Guid]::NewGuid().ToString('N')) -AsPlainText -Force
foreach ($u in 'anna', 'ben') { New-LocalUser $u -Password $pw | Out-Null; Add-LocalGroupMember Users $u -ErrorAction SilentlyContinue }
New-Item -ItemType Directory -Force C:\as | Out-Null
icacls C:\as /grant '*S-1-5-32-545:(OI)(CI)M' | Out-Null
# Runs something as another user of this computer, and returns what it says.
function As($user, $script) {
    $n = "C:\as\$([Guid]::NewGuid().ToString('N'))"
    [IO.File]::WriteAllText("$n.ps1", "`$home_ = [Environment]::GetFolderPath('UserProfile')`n& { $script } *>&1 | Out-String -Width 300 | Set-Content $n.txt -Encoding utf8")
    $p = Start-Process powershell.exe -Credential ([Management.Automation.PSCredential]::new("$env:COMPUTERNAME\$user", $pw)) -LoadUserProfile -PassThru -WorkingDirectory C:\as -ArgumentList "-NoProfile -ExecutionPolicy Bypass -File $n.ps1"
    if (-not $p.WaitForExit(90000)) { throw "What $user does takes too long: $script" }
    $said = "$(Get-Content "$n.txt" -Raw -ErrorAction SilentlyContinue)".Trim()
    Write-Host "${user}: $script`n    $said"
    $said
}
function Expect($what, $said, $match) { if ($said -notmatch $match) { throw "$what, but got: $said" }; Say $what }
if (-not (Online "$team\minutes.txt")) { throw 'It was downloaded although nobody opened it' }
Expect 'Anna opens a file that is online only' (As anna "Get-Content $team\minutes.txt") 'minutes of the meeting'
Expect 'Ben opens the same one' (As ben "Get-Content $team\minutes.txt") 'minutes of the meeting'
As anna "New-Item -ItemType Directory $team\Plans | Out-Null; Set-Content $team\Plans\plan.txt anna -NoNewline" | Out-Null
Until 'what Anna made is on the server' 60 { (There 'Team/Plans/plan.txt') -match 'anna' }
As ben "Add-Content $team\Plans\plan.txt ' and ben' -NoNewline" | Out-Null
Until 'and so is what Ben added' 60 { (There 'Team/Plans/plan.txt') -match 'anna and ben' }
As anna "New-Item -ItemType Directory `$home_\Mine | Out-Null; Set-Content `$home_\Mine\photo.txt 'a photo' -NoNewline; Move-Item `$home_\Mine $team\Mine; icacls $team\Mine\photo.txt" | Out-Null
Until 'what Anna moved out of a private folder is on the server' 60 { (There 'Team/Mine/photo.txt') -match 'a photo' }
Expect 'Ben can open and change it' (As ben "Add-Content $team\Mine\photo.txt ' of ben' -NoNewline; Get-Content $team\Mine\photo.txt") 'a photo of ben'
Until 'that arrives too' 60 { (There 'Team/Mine/photo.txt') -match 'a photo of ben' }
Expect 'Nobody else sees into what Trove keeps' (As ben "Get-ChildItem $team\.trove -Force; Get-Content '$env:ProgramFiles\Trove\data\config.json'; 'end'") '(?s)denied.*denied.*end'
Expect 'Nor takes the folder away' (As ben "Rename-Item $team Other; Test-Path $team") '(?s)(denied|in use).*True'
As ben "attrib +U -P $team\free.txt; attrib +P -U $team\minutes.txt" | Out-Null
Until 'Ben frees a file for everyone' 60 { Online "$team\free.txt" }
Expect 'and Explorer has its status icon for Ben' (As ben "`$d = (New-Object -ComObject Shell.Application).Namespace('$team'); `$d.ParseName('free.txt').ExtendedProperty('System.FilePlaceholderStatus'); 'end'") '(?s)8.*end'
# Footage that people copy here leaves again once the server has it. Files that were just used stay for 10
# minutes, so the clock goes forward for a moment.
As anna "`$b = [byte[]]::new(3000000); [Random]::new(5).NextBytes(`$b); [IO.File]::WriteAllBytes('$team\camera.mp4', `$b)" | Out-Null
As ben "`$b = [byte[]]::new(2000000); [Random]::new(6).NextBytes(`$b); [IO.File]::WriteAllBytes('$team\keep.mp4', `$b); attrib +P $team\keep.mp4" | Out-Null
$footage = (Get-FileHash "$team\camera.mp4").Hash
Until 'the footage is on the server' 60 { ((wsl -u root -- sh -c 'sha256sum /root/trove/files/Team/camera.mp4 /root/trove/files/Team/keep.mp4 2>/dev/null') -join ' ') -match $footage -and (Shared).folders[0].state -eq 'ok' }
$held = [IO.File]::Open("$team\recording.mp4", 'Create', 'Write', 'Read')
$held.Write([byte[]]::new(1000000), 0, 1000000); $held.Flush()
Everyone @{ do = 'free_after'; folder_id = $teamId; free_after = 1 }
Start-Sleep 70
if (Online "$team\camera.mp4") { throw 'It was freed a day too early' }
try {
    Set-Date -Date ((Get-Date).AddMinutes(12)) | Out-Null
    Everyone @{ do = 'free_after'; folder_id = $teamId; free_after = 0 }
    Until 'the footage leaves this computer by itself' 150 { Online "$team\camera.mp4" }
    if (Online "$team\keep.mp4") { throw 'A file that always stays was freed' }
    if ((Get-Item "$team\recording.mp4").Length -ne 1000000 -or (Online "$team\recording.mp4")) { throw 'A file that is still being written was freed' }
}
finally { Set-Date -Date ((Get-Date).AddMinutes(-12)) | Out-Null; $held.Close() }
Expect 'and comes back when Ben opens it' (As ben "[BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash([IO.File]::ReadAllBytes('$team\camera.mp4'))) -replace '-', ''") $footage
Until 'what was still being written arrives when it is done' 180 { (wsl -u root -- stat -c %s /root/trove/files/Team/recording.mp4) -eq 1000000 }
Everyone @{ do = 'free_after'; folder_id = $teamId; free_after = $null }
# A choice that Trove refuses leaves everything as it was, above all a folder that is in use already.
$before = (Get-Acl $team).Sddl
$other = (Api POST folders @{ name = 'Other' }).folder_id
$said = try { Everyone @{ do = 'share'; folder_id = $other; path = $team }; 'it was taken' } catch { "$_" }
Expect 'A place that is in use is refused' $said 'is there already'
# This one is refused only after the directory was prepared, because the key has no access to it.
New-Item -ItemType Directory C:\as\Refused | Out-Null
$refused = (Get-Acl C:\as\Refused).Sddl
$said = try { Everyone @{ do = 'share'; folder_id = $other; path = 'C:\as\Refused' }; 'it was taken' } catch { "$_" }
Expect 'So is a folder that the server does not offer' $said 'does not offer'
$now = (Get-Acl C:\as\Refused).Sddl
if ($now -ne $refused) { throw "A refused folder has other permissions: $refused is now $now" }
if ((Get-Acl $team).Sddl -ne $before) { throw 'The folder in use has other permissions' }
Expect 'and the permissions are as before' (As ben "Set-Content $team\still.txt still -NoNewline; Get-Content $team\still.txt") 'still'
# Somebody's link must not make the administrator change permissions where it leads.
New-Item -ItemType Directory C:\as\Target\Inside | Out-Null
New-Item -ItemType Junction C:\as\Way -Target C:\as\Target | Out-Null
$before = (Get-Acl C:\as\Target\Inside).Sddl
$said = try { Everyone @{ do = 'share'; folder_id = $teamId; path = 'C:\as\Way\Inside' }; 'it was taken' } catch { "$_" }
$said += try { Everyone @{ do = 'share'; folder_id = $teamId; path = 'C:\as\Way\New' }; 'it was taken' } catch { "$_" }
if ((Get-Acl C:\as\Target\Inside).Sddl -ne $before -or (Test-Path C:\as\Target\New)) { throw "A link led to a change elsewhere: $said" }
Expect 'A place behind a link is refused and stays as it was' $said '(?s)leads somewhere else.*not an ordinary folder'
if (@((Api GET devices).items | Where-Object { $_.shared -and -not $_.revoked_at }).Count -ne 1) { throw 'The server should see one shared computer' }
$file = "$env:ProgramFiles\Trove\control"
$look = "`$p, `$s = (Get-Content '$file' -Raw).Trim() -split ' '; `$t = [Net.Sockets.TcpClient]::new('127.0.0.1', `$p); `$r = [IO.StreamReader]::new(`$t.GetStream()); `$w = [IO.StreamWriter]::new(`$t.GetStream()); `$w.AutoFlush = `$true; [void]`$r.ReadLine(); `$w.WriteLine(`$s); `$w.WriteLine('{0}'); `$r.ReadLine()"
Expect 'Ben sees how it goes' (As ben ($look -f '{""do"":""health""}'.Replace('""', '"'))) '"ok"'
Expect 'but gets no way into the server' (As ben ($look -f '{""do"":""invite""}'.Replace('""', '"'))) 'forbidden'
Get-Process Trove | ForEach-Object CloseMainWindow | Out-Null
Start-Process 'trove:show'
Start-Sleep 5
Picture '8-everyone'
$old = (Get-CimInstance Win32_Service -Filter "Name='TroveShared'").ProcessId
Stop-Process -Id $old -Force
As anna "Set-Content $team\later.txt later -NoNewline" | Out-Null
Until 'the service comes back by itself' 60 { (There 'Team/later.txt') -match 'later' }
$access = "folders/$teamId/access/$($pc.key_id)"
Api PUT $access @{ role = 'viewer' } | Out-Null
Until 'whoever may only look there may only look here' 60 { (icacls "$team\later.txt") -join ' ' -match 'Users:(\(I\))?\(RX\)' }
Expect 'so Ben cannot change it' (As ben "Set-Content $team\later.txt changed; Get-Content $team\later.txt") '(?s)denied.*later'
Api PUT $access @{ role = 'editor' } | Out-Null
Until 'and now Ben can again' 60 { (icacls "$team\later.txt") -join ' ' -match 'Users:(\(I\))?\(M\)' }

Say 'An installer that cannot finish'
$held = [IO.File]::Open("$app\Trove.exe", 'Open', 'Read', 'Read')
$next = (Get-Item "$Updates\download\v99.0.0\Trove-Setup-99.0.0.exe").FullName
$both = Get-FileHash "$app\Trove.exe", $engine
$p = Start-Process $next -ArgumentList '/VERYSILENT /SUPPRESSMSGBOXES' -PassThru
if (-not $p.WaitForExit(120000)) { throw 'The installer does not give up' }
$held.Close()
if ($p.ExitCode -eq 0) { throw 'The installer should have failed' }
Until 'the old version runs again' 30 { (Status).connection.state -eq 'online' }
schtasks /Query /TN "Trove\$env:USERNAME" | Out-Null
if ($LASTEXITCODE) { throw 'The scheduled task is gone' }
if (Compare-Object $both (Get-FileHash "$app\Trove.exe", $engine) -Property Path, Hash) { throw 'It left something else than the old version' }

Say 'An installer while another program has both files open'
$held = "$app\Trove.exe", $engine | ForEach-Object { [IO.File]::Open($_, 'Open', 'Read', 'Read, Delete') }
Run $Setup '/VERYSILENT /SUPPRESSMSGBOXES'
$held | ForEach-Object { $_.Close() }
Until 'it runs all the same' 30 { (Status).connection.state -eq 'online' }

Say 'Updating by itself'
$log = "$env:LOCALAPPDATA\Trove\update.log"
$old = Trove version
# Ticks a box in the question. Its words are not a window of their own, so this asks as a screen reader does.
function Tick($name) {
    $ui = [Windows.Automation.AutomationElement]
    foreach ($w in $ui::RootElement.FindAll('Children', [Windows.Automation.PropertyCondition]::new($ui::NameProperty, 'Trove'))) {
        foreach ($b in $w.FindAll('Descendants', [Windows.Automation.Condition]::TrueCondition)) {
            $toggle = $null
            if (-not $b.TryGetCurrentPattern([Windows.Automation.TogglePattern]::Pattern, [ref] $toggle)) { continue }
            Write-Host "box: $($b.Current.Name), $($toggle.Current.ToggleState)"
            if ($b.Current.Name -ne $name) { continue }
            if ($toggle.Current.ToggleState -ne 'On') { $toggle.Toggle() }
            return $toggle.Current.ToggleState -eq 'On'
        }
    }
    $false
}
function Restart-App { Get-Process Trove -ErrorAction SilentlyContinue | Stop-Process -Force; Start-Sleep 1; Start-Process "$app\Trove.exe" -ArgumentList '--background' }
$web = Start-Process python -PassThru -WindowStyle Hidden -ArgumentList "-m http.server 18080 --bind 127.0.0.1 --directory `"$((Resolve-Path $Updates).Path)`""
$env:TROVE_UPDATES = "http://127.0.0.1:18080 $((Get-Content "$Updates\key" -Raw).Trim())"
# The service hears of the test's updates in the same way.
New-ItemProperty HKLM:\SYSTEM\CurrentControlSet\Services\TroveShared -Name Environment -PropertyType MultiString -Value "TROVE_UPDATES=$env:TROVE_UPDATES" -Force | Out-Null
Restart-Service TroveShared
Restart-App
Until 'the update is downloaded' 90 { (Test-Path $log) -and (Get-Content $log -Raw) -match '99\.0\.0 is ready to install' }
Start-Sleep 3
Picture '8-update'
if ((Trove version) -ne $old) { throw 'It updated without asking' }
Until 'the box is ticked' 20 { Tick 'Always automatically update Trove' }
Start-Sleep 1
Picture '8-update-always'
if (-not [Win]::Press('Trove', 'Update')) { throw 'There is no button to update' }
Start-Sleep 2
Picture '8-updating'
Until 'the new version is there after one click' 90 { try { (Trove version) -match '99\.0\.0' } catch { $false } }
Until 'and it runs' 30 { $s = Status; $s.version -eq '99.0.0' -and $s.connection.state -eq 'online' }
Until 'it knows that it was updated' 30 { (Get-Content $log -Raw) -match 'updated to 99\.0\.0' }
if (-not (Get-Content "$env:LOCALAPPDATA\Trove\update.json" | ConvertFrom-Json).always) { throw 'The choice was not kept' }
Run $Setup '/VERYSILENT /SUPPRESSMSGBOXES'
Until 'the old version is back' 30 { (Status).version -and (Status).version -ne '99.0.0' }
Until 'the next update needs no click' 180 { try { (Status).version -eq '99.0.0' } catch { $false } }
Set-Content "$files\updated.txt" 'after two updates' -NoNewline
Until 'it still syncs' 60 { (There 'Files/updated.txt') -match 'after two updates' }
Get-Content $log | Write-Host
Until 'the service for everyone updated itself' 180 { (Shared).version -eq '99.0.0' }
As anna "Set-Content $team\newer.txt newer -NoNewline" | Out-Null
Until 'and still syncs' 60 { (There 'Team/newer.txt') -match 'newer' }
Everyone @{ do = 'remove_folder'; folder_id = $teamId }
if (Get-Service TroveShared -ErrorAction SilentlyContinue) { throw 'The service stays although it has nothing to do' }
if (Test-Path "$env:ProgramFiles\Trove") { Get-ChildItem "$env:ProgramFiles\Trove" -Recurse | Out-String | Write-Host; throw 'The service left something behind' }
if (-not (Test-Path "$team\newer.txt") -or (There 'Team/newer.txt') -notmatch 'newer') { throw 'Files went with it' }

Say 'A computer that IT sets up'
# Runs the package as Intune does: silently, and as the system.
function Package($what) {
    $log = "$env:TEMP\package.log"
    Unregister-ScheduledTask package -Confirm:$false -ErrorAction SilentlyContinue
    Register-ScheduledTask package -User SYSTEM -RunLevel Highest -Action (New-ScheduledTaskAction -Execute msiexec.exe -Argument "$what /qn /l*v `"$log`"") | Out-Null
    Start-ScheduledTask package
    Start-Sleep 1
    $end = (Get-Date).AddSeconds(150)
    while ((Get-ScheduledTask package).State -eq 'Running') { if ((Get-Date) -gt $end) { throw 'The package does not end' }; Start-Sleep -Milliseconds 300 }
    $code = (Get-ScheduledTaskInfo package).LastTaskResult
    $said = Get-Content $log -Raw
    if ($said -match 'tre_') { throw 'The code is in the log' }
    if ($code) { ($said -split "`r?`n" | Select-String 'error|Deploy|Remove|return value 3' | Select-Object -Last 25) -join "`n" | Write-Host }
    $code
}
$problem = { (Get-ItemProperty HKLM:\SOFTWARE\Trove -ErrorAction SilentlyContinue).Problem }
wsl -u root -- sh -c "echo monday > /root/trove/files/Team/monday.txt"
$cams = (Api POST folders @{ name = 'Footage' }).folder_id
$fleet = Api POST keys @{ label = 'Evidence room'; access = @(@{ folder_id = $teamId; role = 'editor' }) }
$link = (Api POST "keys/$($fleet.key_id)/deploy-link" @{}).link
if ((Package "/i `"$Managed`"") -eq 0) { throw 'It installs without a link' }
$ended = $link
$link = (Api POST "keys/$($fleet.key_id)/deploy-link" @{}).link
if ((Package "/i `"$Managed`" LINK=`"$ended`"") -eq 0) { throw 'It installs with a link that has ended' }
Expect 'A link that has ended is refused, and the registry says why' (& $problem) 'does not accept'
if (Get-Service TroveShared -ErrorAction SilentlyContinue) { throw 'It left a service behind' }
# The computer is set up somewhere without the server.
$root = 'C:\Managed Trove'
$tail = '&root=C:/Managed%20Trove&free_after=30'
Stop-Process -Id $serve.Id -Force -ErrorAction SilentlyContinue
wsl -u root -- pkill trove-server
Until 'the server is off' 20 { curl.exe -ksf "$at/api/v1/health" -o NUL; $LASTEXITCODE -ne 0 }
$code = Package "/i `"$Managed`" LINK=`"$link$tail`""
if ($code) { throw "The package failed with $code`: $(& $problem)" }
$serve = Start-Process wsl -PassThru -WindowStyle Hidden -ArgumentList '-u root -- env TROVE_DATA=/root/trove TROVE_LISTEN=0.0.0.0:18443 TROVE_AWAY_CONTROL=http://127.0.0.1:18460 /root/trove-server'
Until 'the computer connects itself and has the folder' 150 { Test-Path "$root\Team\monday.txt" }
if ((Get-Content "$env:ProgramFiles\Trove\data\config.json" -Raw) -match 'tre_') { throw 'The code stays on the computer' }
# The service has a key of its own in the chip, with nobody signed in.
$its = (Api GET "devices?key_id=$($fleet.key_id)").items | Where-Object { $_.shared -and -not $_.revoked_at }
if ($chip -ne [bool]$its.chip_since) { throw "Security chip: $chip, but for the service the server says '$($its.chip_since)'" }
Expect 'Anna opens a file that nobody has opened' (As anna "Get-Content '$root\Team\monday.txt'") 'monday'
As ben "Set-Content '$root\Team\from ben.txt' ben -NoNewline" | Out-Null
Until 'what Ben puts there is on the server' 60 { (There 'Team/from ben.txt') -match 'ben' }
Expect 'Nobody puts anything beside the folders' (As ben "New-Item -ItemType Directory '$root\Mine'; Test-Path '$root\Mine'") '(?s)denied.*False'
Api PUT "folders/$cams/access/$($fleet.key_id)" @{ role = 'editor' } | Out-Null
Until 'a folder that the key gets later comes by itself' 60 { Test-Path "$root\Footage\.trove" }
As anna "Set-Content '$root\Footage\clip.mp4' clip -NoNewline" | Out-Null
Until 'and syncs' 60 { (There 'Footage/clip.mp4') -match 'clip' }
$days = { ((Shared).folders | ForEach-Object { "$($_.free_after)" }) -join ' ' }
Expect 'Both clear themselves after the days in the link' (& $days) '^30 30$'
Explorer "$root\Footage" '9-managed'
# This script is an administrator, and Trove refuses even that.
foreach ($do in @{ do = 'pause' }, @{ do = 'free_after'; folder_id = $cams; free_after = 0 }, @{ do = 'remove_folder'; folder_id = $cams }, @{ do = 'share'; folder_id = $teamId; path = 'C:\Elsewhere' },
    @{ do = 'address'; address = 'elsewhere:1' }, @{ do = 'disconnect' }, @{ do = 'uninstall' }) {
    $said = try { Everyone $do; 'it was done' } catch { "$_" }
    if ($said -notmatch 'IT team') { throw "$($do.do) on a computer that IT looks after: $said" }
}
Expect 'Nothing about it can be changed on the computer' ((Shared).connection.state) 'online'
Expect 'Ben cannot stop it either' (As ben "sc.exe stop TroveShared; sc.exe config TroveShared start= disabled; Remove-Item '$env:ProgramFiles\Trove\trove-engine.exe'; Set-ItemProperty HKLM:\SOFTWARE\Trove* Version 0; (Get-Service TroveShared).Status") '(?s) 5:.* 5:.*denied.*Running'
# Nor with the package itself, which Windows lets everybody repair.
Copy-Item $Managed "$env:PUBLIC\Trove-Managed.msi"
$other = "$link$($tail -replace '=30', '=5')"
foreach ($how in '/fa', '/i') {
    As ben "`$p = Start-Process msiexec.exe -PassThru -ArgumentList '$how', '$env:PUBLIC\Trove-Managed.msi', '/qn', 'REINSTALL=ALL', 'LINK=`"$other`"'; if (-not `$p.WaitForExit(60000)) { `$p.Kill() }; `$p.ExitCode" | Out-Null
}
Start-Sleep 3
Expect 'Ben cannot change it with the package' (& $days) '^30 30$'
Expect 'and it goes on' ((Shared).connection.state) 'online'
Remove-Item "$env:PUBLIC\Trove-Managed.msi"
$product = Get-ItemProperty HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\* | Where-Object { $_.DisplayName -eq 'Trove' -and $_.WindowsInstaller }
if ($product.NoRemove -ne 1) { throw 'The list of apps offers to remove the package' }
# What Explorer offers for a file. Windows does not say it here on every version, so this is only to be read.
$menu = { param($d, $f) ((New-Object -ComObject Shell.Application).Namespace($d).ParseName($f).Verbs() | ForEach-Object Name) -join ', ' }
Write-Host "The menu of a file here: $(& $menu "$root\Team" 'monday.txt')"
Start-Process "$app\Trove.exe"
Start-Sleep 5
Picture '9-managed-window'
$apps = Get-ItemProperty HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\* | Where-Object { $_.DisplayName -like 'Trove*' -and -not $_.SystemComponent }
if (@($apps).Count -ne 1) { throw "Windows lists Trove more than once: $($apps.DisplayName -join ', ')" }
$mine = { @((Api GET "devices?key_id=$($fleet.key_id)").items | Where-Object { $_.shared -and -not $_.revoked_at }).Count }
New-ItemProperty HKLM:\SYSTEM\CurrentControlSet\Services\TroveShared -Name Environment -PropertyType MultiString -Value "TROVE_UPDATES=$env:TROVE_UPDATES" -Force | Out-Null
Restart-Service TroveShared
Until 'the service updates itself' 180 { (Shared).version -eq '99.0.0' }
# Intune may install the package once more at any time.
$code = Package "/i `"$Managed`" LINK=`"$link$tail`" REINSTALL=ALL REINSTALLMODE=amus"
if ($code) { throw "Installing it again failed with $code`: $(& $problem)" }
if ((Shared).version -ne '99.0.0') { throw 'An older package replaced a newer program' }
$newer = (Get-Item "$Updates\download\v99.0.0\Trove-Managed-99.0.0.msi").FullName
$code = Package "/i `"$newer`" LINK=`"$link$($tail -replace '=30', '=7')`""
if ($code) { throw "A newer package failed with $code`: $(& $problem)" }
Until 'a newer package leaves the connection alone' 30 { (Shared).connection.state -eq 'online' }
Expect 'and changes the days' (& $days) '^7 7$'
if ((& $mine) -ne 1) { throw 'The server lists the computer more than once' }
As ben "Set-Content '$root\Team\later.txt' 'after the package' -NoNewline" | Out-Null
Until 'and it still syncs' 60 { (There 'Team/later.txt') -match 'after the package' }
$code = Package "/x `"$newer`""
if ($code) { throw "Removing it failed with $code" }
if ((Get-Service TroveShared -ErrorAction SilentlyContinue) -or (Test-Path "$env:ProgramFiles\Trove")) { throw 'It left something behind' }
if (-not (Test-Path "$root\Team\later.txt")) { throw 'Files went with it' }
if ((& $mine) -ne 0) { throw 'The server still lists the computer' }
Unregister-ScheduledTask package -Confirm:$false
Stop-Process -Id $web.Id -ErrorAction SilentlyContinue

Say 'A link opens the window'
Start-Process $once
Start-Sleep 5
Picture '9-link'

Say 'Removing it'
Run "$app\unins000.exe" '/VERYSILENT /SUPPRESSMSGBOXES'
Until 'the program is gone' 60 { -not (Test-Path $engine) }
if (Get-Process Trove, trove-engine, trove-away -ErrorAction SilentlyContinue) { throw 'It still runs' }
$task = Get-ScheduledTask -TaskPath '\Trove\' -ErrorAction SilentlyContinue
if ($task) { throw 'The scheduled task is still there' }
if (Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' -Name Trove -ErrorAction SilentlyContinue) { throw 'It would still start' }
if ((Get-FileHash "$files\film.mov").Hash -ne $hash) { throw 'Files are gone' }
if (Sidebar) { throw 'It is still in the sidebar' }
if ((Get-AppxPackage Trove.Menu) -or (Test-Path 'HKCU:\Software\Trove') -or (Test-Path -LiteralPath 'HKCU:\Software\Classes\*\shell\Trove.Versions')) { throw 'It is still in the right-click menu' }
if ((There 'Files/after.txt') -notmatch 'after the update') { throw 'Files went from the server' }
Stop-Process -Id $serve.Id, $relay.Id -ErrorAction SilentlyContinue
Say 'All good'
exit 0
