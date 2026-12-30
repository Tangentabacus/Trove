param($Setup, $OldSetup, $Server, $OldServer, $Pictures = 'pictures')
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
New-Item -ItemType Directory -Force $Pictures | Out-Null
$Pictures = (Resolve-Path $Pictures).Path
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$app = "$env:LOCALAPPDATA\Programs\Trove"
$engine = "$app\trove-engine.exe"
$at = 'https://localhost:18443'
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
        if ((Get-ItemProperty $k -ErrorAction SilentlyContinue).'System.IsPinnedToNameSpaceTree') { (Get-Item $k).GetValue('') }
    } | Where-Object { $_ -like 'Trove*' }
}
function There($path) { wsl -u root -- cat "/root/trove/files/$path" 2>$null | Out-String }


function Serve($which) {
    $linux = (wsl -u root -- wslpath -a ((Resolve-Path $which).Path -replace '\\', '/')).Trim()
    wsl -u root -- sh -c "mkdir -p /root/trove; pkill -x trove-server; sleep 2; cp '$linux' /root/trove-server && chmod +x /root/trove-server"
    Start-Process wsl -WindowStyle Hidden -ArgumentList '-u root -- env TROVE_DATA=/root/trove TROVE_SETUP_CODE=windows-test TROVE_LISTEN=0.0.0.0:18443 /root/trove-server'
    for ($n = 0; $n -lt 60; $n++) { $v = curl.exe -ksf "$at/api/v1/health"; if ($LASTEXITCODE -eq 0) { break }; Start-Sleep 1 }
    Write-Host $v
}
Say 'The old server and the old app'
Serve $OldServer
$made = Api POST setup @{ code = 'windows-test'; label = 'Sam'; address = 'localhost'; folder = @{ name = 'Files' } }
$key = $made.secret
wsl -u root -- sh -c "mkdir -p /root/trove/files/Files/Letters && head -c 60000000 /dev/urandom > /root/trove/files/Files/film.mov && echo from the server > '/root/trove/files/Files/Letters/letter.txt'"
Run $OldSetup '/VERYSILENT /SUPPRESSMSGBOXES'
Until 'the old app runs' 60 { Status }
Trove pair (Api POST handoff @{ kind = 'sync' }).link | Out-Null
Start-Sleep 3
$files = "$env:USERPROFILE\Trove\Files"
Trove add (Status).available[0].folder_id $files | Out-Null
$docs = [Environment]::GetFolderPath('MyDocuments')
Set-Content "$docs\cv.txt" 'my cv' -NoNewline
Until 'files are here' 60 { (Test-Path "$files\film.mov") -and (Test-Path "$files\Letters\letter.txt") }
Set-Content "$files\note.txt" 'from the laptop' -NoNewline
Until 'and there' 60 { (There 'Files/note.txt') -match 'from the laptop' }
Until 'in step' 60 { (Status).folders[0].state -eq 'ok' }
Write-Host "Version $((Status).version)"
function List { (Get-ChildItem $files -Recurse -File | ForEach-Object { "$($_.FullName) $($_.Length) $($_.LastWriteTimeUtc.Ticks) $((Get-FileHash $_.FullName).Hash)" }) -join "`n" }
$before = List

Say 'The new server on the same data'
Serve $Server
Until 'the old app is back by itself' 90 { (Status).connection.state -eq 'online' }

Say 'The new app over the old one'
Run $Setup '/VERYSILENT /SUPPRESSMSGBOXES'
Until 'it is connected without signing in' 60 { $s = Status; $s.version -eq '0.3.0' -and $s.connection.state -eq 'online' }
Until 'it is in step' 90 { (Trove health | ConvertFrom-Json).state -eq 'ok' }
Start-Sleep 5
if ((List) -ne $before) { throw "Files changed: $before`n`n$(List)" }
Get-ChildItem $files -Recurse -File | ForEach-Object { if (Online $_.FullName) { throw "$($_.FullName) is online only" } }
if (-not (Sidebar)) { throw 'It is no on-demand folder' }
Until 'files have their marks' 60 { Shown "$files\film.mov" }
wsl -u root -- sh -c "echo new > /root/trove/files/Files/new.txt"
Until 'new files arrive' 60 { Test-Path "$files\new.txt" }
Set-Content "$files\note.txt" 'edited later' -NoNewline
Until 'edits leave' 60 { (There 'Files/note.txt') -match 'edited later' }
Start-Process "$app\Trove.exe"
Start-Sleep 8
Picture 'updated'
Explorer $files 'explorer'
Trove health | Write-Host
Get-Content "$env:LOCALAPPDATA\Trove\engine.log" | Select-Object -Last 40 | Write-Host
Say 'All good'
exit 0
