# Trove
Dead-simple, fast, self-hosted file sync. Your files stay ordinary files, on the server and on every computer.

**Status:** the server works: browser app, API, agent (MCP) endpoint, folders of plain files that other programs can use too. The programs for Windows, macOS and Linux computers come next, so for now files go in and out through a browser, the API or the server's own shares. The [build order](docs/platforms.md#5-build-order) shows what is planned.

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

## Work on it

```
cargo test                                # everything but the browser
node crates/server/tests/browser.cjs      # the browser app; needs Playwright
```

The specification is in [docs/](docs/README.md). Where it and the code disagree, one of them is a bug.
