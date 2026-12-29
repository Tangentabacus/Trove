# Trove
Dead-simple, self-hosted file sync. Your files stay ordinary files, on your server and on every computer.

Trove has two parts: a server, which is a Docker image, and an app for Windows. You can also reach your files from any browser. Apps for macOS and Linux are planned.

## 1. Install the server

You need Docker and a folder with enough room for your files. Put that folder in place of `/path/for/trove`:

```
docker run -d --name trove --restart unless-stopped -p 8443:8443 -v /path/for/trove:/data ghcr.io/tangentabacus/trove:latest
docker logs trove
```

1. The log shows a **setup code**.
2. Open `https://` followed by the address of the machine that runs Docker and `:8443`, for example `https://192.168.1.20:8443`. The browser warns about the certificate the first time, because the server made it itself. Accept it.
3. Enter the setup code and follow the steps. At the end you get a **key**. Save it somewhere safe, because it is shown only once.

Your files are in `files` inside the folder you chose.

**To update**, download the new image, remove the container and run the first command again. Your files and settings stay in the folder.

```
docker pull ghcr.io/tangentabacus/trove:latest
docker rm -f trove
```

## 2. Install the Windows app

You need Windows 10 (version 1809 or later) or Windows 11. You do not need to be an administrator.

1. Download `Trove-Setup` from the [latest release](https://github.com/Tangentabacus/Trove/releases/latest) and run it. It is not signed yet, so Windows may say that it protected your PC. Choose **More info**, then **Run anyway**.
2. Open your server in a browser, choose **Computers**, then **Connect a computer**, and copy the link.
3. Paste the link into Trove and tick the folders you want on this computer. You can add Desktop, Documents and Pictures too.

Trove then runs in the background and starts by itself when you sign in. The icon next to the clock shows how it is doing.

**To update**, click **Update** when Trove tells you that there is a new version. Tick **Always automatically update Trove**, and it does this by itself from then on. **To remove it**, use Windows' list of installed apps. Your files stay either way.

## Good to know

- Trove is new. Keep a backup of anything you cannot lose.
- One file that cannot sync never holds up the others. Trove lists it and says why.
- Every file in a synced folder takes up space on the computer. Downloading files only when you open them is planned, and so is [more](docs/client.md#10-what-is-there-so-far).

## Work on it

```
docker build -t trove .                   # the server image
cargo test                                # everything but the browser
node crates/server/tests/browser.cjs      # the browser app; needs Playwright
deploy\windows\build.ps1                  # on Windows: the app and its installer; needs Inno Setup 6
```

The specification is in [docs/](docs/README.md). Where it and the code disagree, one of them is a bug.
