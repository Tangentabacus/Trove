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
2. Trove asks for the address of your server, for example `192.168.1.20:8443`, and opens it in your browser. Sign in there with your key and press **Connect this computer**.
3. Back in Trove, tick the folders you want on this computer. You can add Desktop, Documents and Pictures too.

Trove then runs in the background and starts by itself when you sign in. The icon next to the clock shows how it is doing.

**To update**, click **Update** when Trove tells you that there is a new version. Tick **Always automatically update Trove**, and it does this by itself from then on. **Settings** in the window has the same switch, and a few others. **To remove it**, use Windows' list of installed apps. Your files stay either way. Files that are online only leave the computer when you remove Trove, and stay on the server.

The app and the server do not need to have the same version. Update them in any order, whenever it suits you.

## 3. Away from home

Your computers can keep syncing from any other network, without changes to your router. Trove uses [Tailscale](https://tailscale.com) for this, which is free for personal use, and brings everything it needs.

1. On the server's page, open **Settings**, press **Turn on** under **Away from home**, and sign in to Tailscale.
2. In Trove on each computer, press **Set up** when it offers this, and sign in with the same account.

Trove switches between home and away by itself. Your files stay encrypted between your computer and your server, and nothing is opened to the internet. [How it works](docs/away.md)

## Keys and computers

- **A key is a person.** You sign in with it, and it decides which folders you may open.
- **A computer has its own pass**, which it gets when you connect it. If you lose a laptop, cut off that laptop under **Keys and computers**. Your key and your other computers go on as before.
- **Lost your key?** Choose **I lost my key** where you sign in. The person who runs the server gives you a new one, after you have read them the code on your screen.
- **Running the server?** Make an **emergency key** and lock it away. If every admin key is gone, `docker exec trove /trove-server new-admin-key` makes a new one.

## Good to know

- **Sync what you already have.** Add a share or directory to the container, for example with `-v /path/to/media:/media`, or in an empty **Share** field on Unraid. Then press **Add folders** and tick it. You can add several at once. Nothing in it is copied or moved.
- **Keep a second copy.** Under **Backup**, Trove copies everything to another disk, a network share or cloud storage (S3) every night, as ordinary files, and checks that it can be read. For cloud storage, you can have it encrypted with a password of your own. For a disk or share, add `-v /path/of/the/disk:/backup` to the first command. After a disaster, install Trove anywhere and choose **Bring a server back** on its first page.
- Trove is new. Keep another backup of anything you cannot lose.
- One file that cannot sync never holds up the others. Trove lists it and says why.
- Several people use one Windows computer? Tick **For everyone who uses this computer** when you add a folder. They all use one copy of it, and only you have to set it up. Windows asks for an administrator once.
- On Windows, every file shows up at once and downloads when you open it. Right-click a file or folder and choose **Always keep on this device** to have it without a connection, or **Free up space** to keep it on the server only.
- When the disk gets full, Trove frees the files you have not used for longest. They stay on the server.
- Some things are [not there yet](docs/client.md#10-what-is-there-so-far).

## Work on it

```
docker build -t trove .                   # the server image
cargo test                                # everything but the browser and access from afar, see docs/away.md
node crates/server/tests/browser.cjs      # the browser app; needs Playwright
deploy\windows\build.ps1                  # on Windows: the app and its installer; needs Go and Inno Setup 6
```

The specification is in [docs/](docs/README.md). Where it and the code disagree, one of them is a bug.
