# Tries the installer on this computer, against a real server that runs in WSL, and takes pictures.
#   test.ps1 -Setup Trove-Setup-1.2.3.exe -Server trove-server-1.2.3-linux-x86_64 [-Pictures dir]
# Only for throwaway machines: it installs Trove, syncs folders of this user, and removes Trove again.
param([Parameter(Mandatory)] $Setup, [Parameter(Mandatory)] $Server, $Pictures = 'pictures')
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
New-Item -ItemType Directory -Force $Pictures | Out-Null
$Pictures = (Resolve-Path $Pictures).Path
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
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
# Temporary: puts a picture in the log.
function Small($name) {
    $i = [Drawing.Image]::FromFile("$Pictures\$name.png")
    $m = New-Object IO.MemoryStream
    $i.Save($m, [Drawing.Imaging.ImageFormat]::Jpeg)
    $i.Dispose()
    $b = [Convert]::ToBase64String($m.ToArray())
    for ($n = 0; $n -lt $b.Length; $n += 4000) { Write-Host "PIC $name $($b.Substring($n, [math]::Min(4000, $b.Length - $n)))" }
}
function Until($what, $seconds, [scriptblock] $true_) {
    $end = (Get-Date).AddSeconds($seconds)
    while (-not (& $true_)) {
        if ((Get-Date) -gt $end) { Picture 'failed'; Status | ConvertTo-Json -Depth 9 | Write-Host; throw "Waited $seconds seconds until $what" }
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
function There($path) { wsl -u root -- cat "/root/trove/files/$path" 2>$null | Out-String }

Say 'Starting a server'
$linux = (wsl -u root -- wslpath -a ((Resolve-Path $Server).Path -replace '\\', '/')).Trim()
wsl -u root -- sh -c "mkdir -p /root/trove && cp '$linux' /root/trove-server && chmod +x /root/trove-server"
$serve = Start-Process wsl -PassThru -WindowStyle Hidden -ArgumentList '-u root -- env TROVE_DATA=/root/trove TROVE_SETUP_CODE=windows-test TROVE_LISTEN=0.0.0.0:18443 /root/trove-server'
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
$folder = (Status).available[0].folder_id
$files = "$env:USERPROFILE\Trove\Files"
Trove add $folder $files | Out-Null
Until 'a file from the server is here' 60 { Test-Path "$files\Letters\Grüße.txt" }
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
Until 'the newer version followed once the file was closed' 150 { (Get-Content "$files\open.txt" -Raw) -match 'newer' }
$lock.Close()
Until 'the locked file followed once it was free' 120 { (There 'Files/locked.txt') -match 'locked' }

Say 'Changes on the server'
# Who looks at the window sees a problem there, and gets no notification.
Get-Process Trove | ForEach-Object CloseMainWindow | Out-Null
Until 'the window is closed' 20 { -not (Get-Process Trove | Where-Object MainWindowTitle) }
wsl -u root -- sh -c "cd /root/trove/files/Files && echo changed there > Report.txt && rm -r many && echo x > 'aux.txt'"
Until 'a change arrived' 90 { (Get-Content "$files\Report.txt" -Raw) -match 'changed there' }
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
Small '8-all-good'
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
Small '8-notification'; Small '8-conflict'
Press ((Health).problems[0].versions | Where-Object path -like '*conflict copy*').keep
Until 'the conflict is settled' 60 { (Health).state -eq 'ok' }
Until 'on the server too' 60 { (wsl -u root -- sh -c 'ls /root/trove/files/Files | grep -c plan').Trim() -eq '1' }
Rename-Item $files 'Elsewhere'
Trove sync | Out-Null
Until 'the missing folder is noticed' 60 { (Health).problems.actions.view -contains 'locate' }
$id = (Status).folders | Where-Object path -eq $files | ForEach-Object folder_id
Press @{ do = 'locate'; folder_id = $id; path = "$env:USERPROFILE\Trove\Elsewhere" }
$files = "$env:USERPROFILE\Trove\Elsewhere"
Until 'it goes on where it is now' 60 { (Health).state -eq 'ok' }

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

Say 'A link opens the window'
Start-Process $link
Start-Sleep 5
Picture '9-link'

Say 'Removing it'
Run "$app\unins000.exe" '/VERYSILENT /SUPPRESSMSGBOXES'
Until 'the program is gone' 60 { -not (Test-Path $engine) }
if (Get-Process Trove, trove-engine -ErrorAction SilentlyContinue) { throw 'It still runs' }
$task = Get-ScheduledTask -TaskPath '\Trove\' -ErrorAction SilentlyContinue
if ($task) { throw 'The scheduled task is still there' }
if (Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' -Name Trove -ErrorAction SilentlyContinue) { throw 'It would still start' }
if (-not (Test-Path "$files\film.mov")) { throw 'Files are gone' }
Stop-Process -Id $serve.Id -ErrorAction SilentlyContinue
Say 'All good'
exit 0
