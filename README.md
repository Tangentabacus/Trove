# Trove
Dead-simple, fast, self-hosted file sync. Your files stay ordinary files, on the server and on every computer.

**Status:** the server works: browser app, API, agent (MCP) endpoint, folders of plain files that other programs can use too. The app for Windows syncs folders in the background. macOS and Linux computers come next, so for now they reach files through a browser, the API or the server's own shares. The [build order](docs/platforms.md#5-build-order) shows what is planned.

## Try the server

With Docker, from a copy of this repository:

```
docker build -t trove .
docker run -d --name trove -p 8443:8443 -v /path/for/trove:/data trove
docker logs trove
```

The log shows an address and a setup code. Open the address, accept the certificate warning once, and follow the setup.

- **Unraid:** [deploy/unraid.xml](deploy/unraid.xml), once the image is published.
- **Linux without Docker, including old 32-bit PCs:** `deploy/build.sh x86_64` (or `aarch64`, `i686`) makes one static program in `dist/`, and [deploy/trove.service](deploy/trove.service) runs it.

## Sync a Windows computer

Needs Windows 10 (1809) or later, and no administrator.

1. Download `Trove-Setup-….exe` from the [releases](https://github.com/Tangentabacus/Trove/releases) and run it. It is not signed yet, so Windows may say that it protected your PC: choose **More info**, then **Run anyway**.
2. In the browser, on your server, choose **Computers**, then **Connect a computer**, and copy the link.
3. Paste the link into Trove and tick the folders to sync. Desktop, Documents and Pictures can be added too.

It then runs in the background and starts by itself at sign-in. The icon next to the clock shows how it goes. [What is not there yet](docs/client.md#10-what-is-there-so-far).

## Work on it

```
cargo test                                # everything but the browser
node crates/server/tests/browser.cjs      # the browser app; needs Playwright
deploy\windows\build.ps1                  # on Windows: the app and its installer, which needs Inno Setup 6
```

The specification is in [docs/](docs/README.md). Where it and the code disagree, one of them is a bug.
