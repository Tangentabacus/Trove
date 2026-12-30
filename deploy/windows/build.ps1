# Builds the Windows programs and their installer into dist\. Needs Rust, Go and Inno Setup 6.
$ErrorActionPreference = 'Stop'
Set-Location "$PSScriptRoot\..\.."
cargo build --release --locked -p trove-app -p trove-client
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$env:CGO_ENABLED = '0'
go build -C away -trimpath -ldflags '-s -w' -o ..\target\release\trove-away.exe .
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"').Matches[0].Groups[1].Value
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item target\release\trove-engine.exe "dist\trove-engine-$version.exe"
& "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" /Qp "/DVersion=$version" deploy\windows\trove.iss
exit $LASTEXITCODE
