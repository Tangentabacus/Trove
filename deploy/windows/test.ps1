# Tries the installer on this computer, against a real server that runs in WSL, and takes pictures.
#   test.ps1 -Setup Trove-Setup-1.2.3.exe -Server trove-server-1.2.3-linux-x86_64 -Updates dir [-Pictures dir]
# The updates are laid out as on GitHub, with version 99.0.0 as the latest, and their public key is in the file "key".
# Only for throwaway machines: it installs Trove, syncs folders of this user, and removes Trove again.
param([Parameter(Mandatory)] $Setup, [Parameter(Mandatory)] $Server, [Parameter(Mandatory)] $Updates, $Pictures = 'pictures')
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
function Until($what, $seconds, [scriptblock] $true_) {
    $end = (Get-Date).AddSeconds($seconds)
    while (-not (& $true_)) {
        if ((Get-Date) -gt $end) { Picture 'failed'; Status | ConvertTo-Json -Depth 9 | Write-Host; if ('Win' -as [type]) { [Win]::Seen() | Write-Host }; throw "Waited $seconds seconds until $what" }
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

Say 'An installer that cannot finish'
$held = [IO.File]::Open("$app\Trove.exe", 'Open', 'Read', 'Read')
$p = Start-Process $Setup -ArgumentList '/VERYSILENT /SUPPRESSMSGBOXES' -PassThru
if (-not $p.WaitForExit(120000)) { throw 'The installer does not give up' }
$held.Close()
if ($p.ExitCode -eq 0) { throw 'The installer should have failed' }
Until 'the old version runs again' 30 { (Status).connection.state -eq 'online' }
schtasks /Query /TN "Trove\$env:USERNAME" | Out-Null
if ($LASTEXITCODE) { throw 'The scheduled task is gone' }

Say 'Updating by itself'
$log = "$env:LOCALAPPDATA\Trove\update.log"
$old = Trove version
# Ticks a box in the question. Its words are not a window of their own, so this asks as a screen reader does.
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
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
Stop-Process -Id $web.Id -ErrorAction SilentlyContinue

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
