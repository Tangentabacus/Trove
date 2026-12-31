# Builds the Windows programs and their installer into dist\. Needs Rust, Go, the Windows SDK, Inno Setup 6 and WiX Toolset 3.
$ErrorActionPreference = 'Stop'
Set-Location "$PSScriptRoot\..\.."
cargo build --release --locked -p trove-app -p trove-client -p trove-menu
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$env:CGO_ENABLED = '0'
go build -C away -trimpath -ldflags '-s -w' -o ..\target\release\trove-away.exe .
if ($LASTEXITCODE) { exit $LASTEXITCODE }
# Rust does not allow the hyphen that the other programs have in their names.
Copy-Item target\release\trove_menu.dll target\release\trove-menu.dll
# What makes trove-menu.dll known to Windows 11. The tool is part of the Windows SDK.
$sdk = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\makeappx.exe" | Sort-Object { [version]$_.Directory.Parent.Name } | Select-Object -Last 1
if (-not $sdk) { throw 'makeappx.exe is missing. Install the Windows SDK' }
Remove-Item target\menu -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory target\menu | Out-Null
Copy-Item deploy\windows\menu.xml target\menu\AppxManifest.xml
Copy-Item deploy\icon.png target\menu\trove.png
& $sdk pack /o /nv /d target\menu /p target\release\trove-menu.msix
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"').Matches[0].Groups[1].Value
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item target\release\trove-engine.exe "dist\trove-engine-$version.exe"
& "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" /Qp "/DVersion=$version" deploy\windows\trove.iss
if ($LASTEXITCODE) { exit $LASTEXITCODE }
# The package for IT. Its own checks need a desktop session, which build machines may not have.
& "${env:WIX}bin\candle.exe" -nologo -arch x64 "-dVersion=$version" "-dPrograms=target\release" "-dIcon=crates\app\icons\trove.ico" -o target\release\managed.wixobj deploy\windows\managed.wxs
if ($LASTEXITCODE) { exit $LASTEXITCODE }
& "${env:WIX}bin\light.exe" -nologo -sval -spdb -o "dist\Trove-Managed-$version.msi" target\release\managed.wixobj
exit $LASTEXITCODE
