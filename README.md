# downloadmanager

A download accelerator in the spirit of IDM and aria2: one file, many connections, from one
server or several mirrors at once, and BitTorrent (magnet links and `.torrent` files).
(Working name; the project will be renamed.)

![The desktop app: downloads in a details list, with the details pane open](docs/app-light.png)

The engine is written in **Rust** (`crates/`). A Python **prototype** (`prototype/`) came first
and is used to try ideas quickly; features are ported to Rust one at a time, each with tests.

## Status

| Feature | Python prototype | Rust engine |
|---|---|---|
| Parallel connections with HTTP `Range` | ✓ | ✓ |
| Dynamic segmentation (idle connections take half of the largest segment) | ✓ | ✓ |
| Preallocated file, each connection writes at its own offset | ✓ | ✓ |
| Pause / resume | ✓ | ✓ |
| Retries with backoff | ✓ | ✓ |
| Single-stream fallback when the server has no `Range` support | ✓ | ✓ |
| Connection reuse (keep-alive, HTTP/2) | — | ✓ |
| Staggered connection start (avoids overflowing small servers' accept queues) | — | ✓ |
| Metalink files (v3 and v4): URL, size, whole-file and piece hashes | ✓ | ✓ |
| Per-piece checksum verification and repair | ✓ | ✓ |
| Whole-file checksum (from a Metalink or `--checksum`) | ✓ | ✓ |
| Several mirrors at once, each with its own connections | ✓ | ✓ |
| Mirror discovery (`Link: rel=duplicate`, linked Metalink, `Digest` header) | ✓ | ✓ |
| Mirror checks before use (size, spot checks of the content) | ✓ | ✓ |
| Failover: dropping mirrors that keep failing or send damaged pieces | ✓ | ✓ |
| Automatic connection tuning per mirror, learned server limits (429/503) | ✓ | ✓ |
| BitTorrent: magnet links, `.torrent` files and URLs, info hashes | — | ✓ |
| BitTorrent: choosing files, seeding, speed limits, binding to a VPN interface | — | ✓ |
| Download queue: a limit on downloads at once, list kept between runs | — | ✓ |
| Desktop app (Windows, macOS, Linux), light and dark themes, system tray | — | ✓ |
| Runs in the background, starts at sign-in, local control API for other programs | — | ✓ |
| Notifications when downloads finish or fail, with Open, Show in folder and Try again (Windows, Linux) | — | ✓ |
| Browser extension (Chrome, Edge, Firefox): catches downloads, keeps your sign-in | — | ✓ |
| Windows installer (per user, no admin rights) | — | ✓ |

## The desktop app

```bash
cargo build --release -p dm-app -p dm-native-host
target/release/dm-app            # dm-app.exe on Windows
```

### Installing on Windows

`scripts/windows-installer.sh` builds `target/installer/DownloadManager-<version>-setup.exe`
with [NSIS](https://nsis.sourceforge.io) (`apt install nsis` on Linux, where it
cross-compiles with MinGW; on Windows, run it from Git Bash with
`TARGET=x86_64-pc-windows-msvc`). The GitHub workflow builds it too, as an artifact.

The installer works like VS Code's user installer: it installs for you only, into
`%LOCALAPPDATA%\Programs\DownloadManager`, with no administrator rights and no UAC prompt.
It adds the app to the Start menu and to **Settings › Apps**, and registers the browser
extension's helper. Options: a desktop shortcut, opening magnet links and `.torrent` files
with the app, and starting when you sign in (all off by default). Installing a new version
over an old one closes the running app first; its downloads resume when it starts again.
Uninstalling removes all it added, including the app's registration for notifications. It
keeps the files you downloaded, and keeps the download list and settings unless you tick the
box to remove them. `/S` installs or uninstalls silently, with the defaults.

The installer isn't signed yet, so Windows SmartScreen warns about it the first time
(**More info › Run anyway**).

It's designed to look and behave like a Windows 11 app: the Fluent design language, Fluent
System Icons, a navigation pane, a command bar, a File Explorer-style details list, content
dialogs and a settings page. On Windows it uses Segoe UI Variable and colors the title bar to
match the theme.

- **New download** (or Ctrl+N, or Ctrl+V with a link on the clipboard: the dialog picks links
  up from the clipboard) takes links, one per line. Several links to the same file are used
  together as mirrors. A magnet link or `.torrent` file shows **Choose files…** to pick what
  to download. **Add paused** adds without starting.
- Downloads wait in a **queue**; by default three run at once. The list, with progress, is kept
  between runs: downloads that were running when the app closed resume when it starts.
- The navigation pane filters by state (active, completed, unfinished) and by file type; it
  folds to icons in narrow windows. Search (Ctrl+F) matches names and links. Click a column
  header to sort; the choice is remembered. Columns that don't fit are hidden.
- The **details pane** (toggled with **Details**) shows where a download is saved, its links,
  each server's share and connections, a torrent's peers. Right-click for open, show in
  folder, copy link, retry, and remove (optionally deleting the files). Double-click opens a
  finished file. Delete removes, Enter opens or resumes, Escape closes a dialog. Finished and
  failed downloads are announced in a bar above the list.
- **Settings** apply as soon as they're changed: download folder, downloads at once,
  connections (tuned automatically or fixed),
  mirror discovery, torrent sharing ratio, speed limits, port, DHT, UPnP and network interface,
  theme (system, light, dark), whether closing the window keeps the app running in the
  background, and whether it starts when you sign in.
- Finished torrents keep **sharing** until they've uploaded as much as they downloaded (a
  ratio of 1.0), as torrent clients do; the ratio can be changed or sharing turned off in
  Settings, and **Pause** on a sharing torrent stops it.

The UI is built with [Slint](https://slint.dev) and drawn by its software renderer, which
repaints only what changed and needs no GPU driver. With a list of eight downloads it uses
about 32 MB of memory. Slint is used under its
[royalty-free license](https://github.com/slint-ui/slint/blob/master/LICENSES/LicenseRef-Slint-Royalty-free-2.0.md),
which asks for the "About Slint" credit shown in Settings. The icons are from
[Fluent UI System Icons](https://github.com/microsoft/fluentui-system-icons) (MIT).

The list and settings are saved in the system's data folder (`%APPDATA%\DownloadManager` on
Windows, `~/Library/Application Support/DownloadManager` on macOS,
`~/.local/share/DownloadManager` on Linux); `DM_DATA_DIR` chooses another one.

On Linux the app needs the X11/Wayland keyboard and font libraries; on Debian or Ubuntu:
`sudo apt install libxkbcommon-x11-0 libfontconfig1`.

![The same, in the dark theme](docs/app-dark.png)

![The settings page](docs/app-settings.png)

### Notifications

When a download finishes or fails while the window is closed or behind other windows, the
system says so: a toast on Windows, the desktop's notification on Linux (GNOME, KDE and the
others that follow the freedesktop.org specification). A finished download's notification has
**Open** and **Show in folder**, a failed one's has **Try again**, and clicking one opens the
app with that download selected. Downloads that end within a second of each other share one
notification ("3 downloads finished"). A torrent's comes when it's downloaded, as it starts
sharing. While the window is in front, the bar above the list says it instead. **Notify me
when downloads finish or fail** in Settings turns them off.

On Windows the app registers itself for toasts under `HKEY_CURRENT_USER\Software\Classes`
each time it starts: its name and icon, and a COM class that receives clicks. Toasts in the
notification center keep working after the app quits; a click starts it again, in the
background. On Linux, the app takes back its notifications when it quits, since their buttons
would no longer do anything. macOS will get notifications along with an app bundle: the
system only shows notifications from one.

### Running in the background

Only one copy of the app runs at a time. Opening it again brings the window back; opening it
with links (`dm-app URL…`) offers them in the add dialog of the copy that's running. If the
dialog is already open, the new links wait their turn and the dialog's title says how many are
waiting.

With **Keep running in the background when the window is closed** on, closing the window
leaves downloads going; the tray icon or opening the app again brings it back. This is on by
default on Windows and macOS. It's off on Linux, where not every desktop has a tray (GNOME
needs an extension) and nothing would show that the app is still running.

**Start when you sign in** starts it in the background (`--background`, no window). It's a
`Run` entry in the registry on Windows, a LaunchAgent on macOS, and an XDG autostart entry
(`~/.config/autostart/DownloadManager.desktop`) on Linux.

```bash
dm-app --background        # start without a window
dm-app https://example.com/file.iso
dm-app --quit              # quit the running app; downloads resume on the next start
```

#### The local API

While it runs, the app listens for other programs on this computer, such as the browser
extension. It's a named pipe on Windows (`\\.\pipe\DownloadManager-<user>-<id>`,
open only to the same user) and a Unix socket at `dm.sock` in the data folder on macOS and
Linux (readable only by its owner). Each request is one line of JSON, and so is each answer:

```text
→ {"cmd":"ping"}
← {"ok":true,"version":"0.1.0","pid":4111}
→ {"cmd":"add","sources":["https://example.com/a.iso"],"dir":"/home/me/ISOs","paused":false}
← {"ok":true,"id":12}
→ {"cmd":"pause","id":12}
← {"ok":true}
→ {"cmd":"pause","id":999}
← {"ok":false,"error":"no download 999"}
```

| Request | What it does |
|---|---|
| `{"cmd":"ping"}` | Answers with the app's version and process id |
| `{"cmd":"show"}` | Brings the window to the front |
| `{"cmd":"add","sources":[…]}` | Adds a download; several sources are mirrors of one file. Optional: `dir`, `paused`, `ask: true` to show the add dialog instead, and what a browser would send: `referrer`, `user_agent`, and `cookies` (each `{name, value, domain, host_only, path, secure}`) |
| `{"cmd":"list"}` | Lists downloads, newest first: `id`, `name`, `status`, `size`, `downloaded`, `speed`, `path`, `error` |
| `{"cmd":"pause","id":N}`, `{"cmd":"resume","id":N}` | Pauses or resumes a download |
| `{"cmd":"remove","id":N,"delete_files":false}` | Removes a download, and its files if asked |
| `{"cmd":"quit"}` | Quits the app |

The `dm-ipc` crate has the protocol and a client; its `dmctl` example sends one request:

```bash
cargo run -p dm-ipc --example dmctl -- '{"cmd":"list"}'
```

## The browser extension

`extension/` is an extension for Chrome, Edge, Brave, Vivaldi and other Chromium browsers,
and Firefox (128 or later). It sends downloads to the app:

- **Downloads are caught** as the browser starts them, and handed to the app with the
  site's cookies, the page they came from and the browser's user agent, so files behind a
  sign-in, or that check where you came from, download just as in the browser. By default
  the app's add dialog opens, to choose where to save; **Ask before downloading** off starts
  them right away.
- The browser keeps: files under 1 MB (when the site gives the size; adjustable), downloads
  from a form (POST), `blob:` and `data:` links, downloads from private windows, other
  extensions' downloads, and sites you turn off (from the toolbar button, for the site you're
  on, or in the settings).
- If the app can't take a download (it isn't installed, say), the browser carries on with it
  and the toolbar button shows a red **!**; its popup says what happened.
- **Download with Download Manager** is in the right-click menu of links, pictures, videos and
  audio.

![The extension's popup](docs/extension-popup.png)

**Installing it, until it's in the browsers' stores:** in Chrome or Edge, open
`chrome://extensions` (or `edge://extensions`), turn on **Developer mode**, choose **Load
unpacked** and pick the `extension` folder. In Firefox, open `about:debugging`, **This
Firefox**, **Load Temporary Add-on…** and pick `extension/manifest.json` (Firefox forgets it on
restart until the extension is signed by Mozilla).

**How it reaches the app.** Browsers let an extension talk to a desktop program only through
a *native messaging host*: a program the browser starts, which reads and writes messages on
its standard input and output. `dm-native-host` is that program. It's built next to `dm-app`
(`cargo build --release -p dm-app -p dm-native-host`), and it passes the extension's messages
to the local API, starting the app in the background if it isn't running. It accepts only
`ping`, `show` and `add` from the browser.

Browsers find the host through a manifest file, which the app writes each time it starts:
in each Chromium browser's and Firefox's folder on Linux and macOS (for the browsers that are
installed), and on Windows in the data folder, named in the registry under
`HKEY_CURRENT_USER\Software\Google\Chrome`, `…\Microsoft\Edge`, `…\Chromium` and
`…\Mozilla` (`NativeMessagingHosts\app.downloadmanager`). `dm-native-host --install` does the
same by hand; `--uninstall` removes it all.

**Privacy.** Cookies go only to the app on this computer, and the app sends each one only to
the sites its domain allows, as the browser does: never to a mirror or a redirect on another
site. They're kept in the download list until the download is complete, then dropped; the list
can be read only by you. Downloads from private windows are never caught.

## Building and using the Rust engine

Needs Rust from [rustup.rs](https://rustup.rs). On Windows the installer also sets up the
Microsoft C++ build tools, which the TLS library needs.

```bash
cargo build --release
```

HTTPS uses rustls with the **aws-lc** crypto library, which supports post-quantum key
exchange (X25519MLKEM768) and uses it with servers that offer it. aws-lc is compiled from C
during the first build, which takes a minute or two. On 64-bit Windows it ships ready-made
assembly code, so NASM is not needed.

If aws-lc will not build on your machine, use the **ring** library instead (no post-quantum
key exchange):

```bash
cargo build --release -p dm --no-default-features --features ring
```

That build has no BitTorrent support: the torrent library hashes pieces with aws-lc.

On Windows, if the build stops with `fatal error C1056: cannot update the time date stamp
field`, run it again. Usually antivirus software briefly locked a file the compiler had
just written; excluding the `target` folder from real-time scanning avoids it.

The `dm` program is then in `target/release/` (`dm.exe` on Windows):

```bash
# connections tuned automatically (the default)
target/release/dm https://example.com/file.iso

# exactly 16 connections, chosen output name
target/release/dm -c 16 -o file.iso https://example.com/file.iso

# several mirrors of the same file: pieces come from all of them at once
target/release/dm https://a.example/file.iso https://b.example/file.iso

# a Metalink file or URL (recognised by .meta4 or .metalink; -m for other names)
target/release/dm file.iso.meta4

# check the whole file against a known hash
target/release/dm --checksum sha-256=9f86d081884c7d65... https://example.com/file.iso
```

**Mirrors.** Sources come from the URLs given, from a Metalink, and from the server itself:
mirrors it lists in `Link: <…>; rel=duplicate` headers (RFC 6249), a Metalink it links with
`rel=describedby`, and the file's hash from a `Digest` or `Repr-Digest` header. Before any is
used, every source is probed; the first one that supports ranges (and has the Metalink's size,
if there is one) becomes the reference, and the others must have the same size and the same
bytes at the start, middle and end of the file. During the download, a source that fails three
times in a row, or is blamed for three damaged pieces, is dropped and its connections move to
the others. A damaged piece is fetched again from a different source.

**Checksums.** With piece hashes (from a Metalink), every piece is checked as soon as it is on
disk and a damaged one is fetched again on its own, not the whole file. A whole-file hash is
checked at the end.

**Connections.** By default each source starts with 4 connections and the count is tuned
while downloading: it doubles while that adds at least 15% speed, is trimmed while fewer
connections keep the same speed, and is probed upwards every 10 seconds. A server that refuses
connections with HTTP 429 or 503 gets no more than it has accepted at once. `-c N` turns tuning
off and uses N connections per source.

Press Ctrl+C to pause; run the same command again to resume. Progress is kept in
`<file>.part` and `<file>.dmstate` until the download completes.

| Flag | Meaning |
|---|---|
| `-c N\|auto` | connections per source, or `auto` to tune them (default `auto`; `-c 1` with one source = single stream) |
| `--max-per-server N` | most connections to one source when tuning (default 16) |
| `--max-connections N` | most connections in total (default 32) |
| `-o PATH` | output file (default: the name from the Metalink or the server, made safe for every OS) |
| `-m FILE\|URL` | a Metalink to read mirrors and checksums from |
| `--checksum ALGO=HEX` | expected hash of the whole file: `sha-256`, `sha-1` or `md5` |
| `--no-discover` | ignore mirrors and Metalinks the server advertises |
| `-t SECONDS` | retry a connection that sends nothing for this long (default 30) |
| `-q` | no progress output |
| `-v` | also show connection-tuning decisions |

### BitTorrent

A magnet link, a `.torrent` file or URL, or a bare 40-character info hash is downloaded over
BitTorrent (through [librqbit](https://github.com/ikatson/rqbit)). `-o` is then the folder to
save into; a torrent with several files gets a sub-folder named after it.

```bash
target/release/dm "magnet:?xt=urn:btih:…"
target/release/dm ubuntu.iso.torrent -o ~/Downloads

# list the files, then download only some of them
target/release/dm some.torrent --list-files
target/release/dm some.torrent --files 1,3-5

# after downloading, it keeps sharing until as much is uploaded as was downloaded
# (Ctrl+C stops it); or share until Ctrl+C, until twice the size, or not at all
target/release/dm some.torrent --seed
target/release/dm some.torrent --seed-ratio 2
target/release/dm some.torrent --no-seed
```

Peers come from the torrent's trackers, the DHT, local peer discovery and `--peer`. Every piece
is checked against its hash as it arrives. File names are checked before anything is written:
a torrent with a name that could escape the folder, or that Windows can't store (`CON`, `a:b`,
a trailing dot…), is refused. Ctrl+C pauses; running the same command again checks the pieces
already on disk and continues. Files you didn't choose are removed at the end, unless they were
there before (they briefly hold the edges of pieces shared with files you chose).

Peers see your IP address, as with any torrent client. To keep torrent traffic on a VPN, bind it
to the VPN's interface with `--interface` (Linux and macOS); if the VPN goes down, the download
stops instead of continuing over your normal connection.

| Flag | Meaning |
|---|---|
| `--list-files` | list the files and exit |
| `--files 1,3-5` | download only these files (numbers from `--list-files`) |
| `--seed` | keep uploading after the download until Ctrl+C, whatever the ratio |
| `--seed-ratio R` | keep uploading until R times the size is uploaded (default 1; 0 stops at once) |
| `--no-seed` | stop when the download is done |
| `--down-limit RATE`, `--up-limit RATE` | speed limits, e.g. `2M`, `500K` (bytes per second) |
| `--port N` | port for incoming connections (default: any free port; forwarded with UPnP) |
| `--interface NAME` | only use this network interface, e.g. a VPN's |
| `--peer IP:PORT` | connect to this peer directly (repeatable) |
| `--max-peers N` | most peers at once |
| `--no-dht`, `--no-upnp` | don't use the DHT; don't ask the router to forward the port |

Not supported yet: web seeds (HTTP sources inside a torrent, BEP 19), which librqbit doesn't
implement.

To try it offline, seed a file or folder on localhost and download it from there:

```bash
cargo run -p dm-engine --example seed -- some/folder /tmp/seed   # prints the peer address
target/release/dm /tmp/seed/seed.torrent --no-dht --no-upnp --peer 127.0.0.1:PORT
```

### Tests

```bash
cargo test
```

The tests start their own small HTTP server, so they need no network access. They check that
many connections produce an identical file, that kept-alive connections carry several requests,
pause and resume, the single-stream fallback, retries when connections drop mid-transfer,
and checksums: damaged pieces are fetched again, a piece that is always damaged ends the download,
a wrong whole-file hash fails it, and pieces left on disk by a paused download are checked on
resume. With several servers they check that pieces come from every mirror, that mirrors with
different content or size are rejected, that a failing mirror and one sending damaged pieces
are dropped, that mirrors, Metalinks and hashes the server advertises are found, that a
server's connection limit is learned, and that tuning adds connections while that helps.
The download manager's tests check the queue's limit on downloads at once, free file names
for downloads with the same name, pause and resume, that downloads running at exit resume on the
next start, removing a running download and its files, reporting and retrying failures, and a
torrent job from a magnet link.
The local API's tests send requests from many clients at once, check that bad and oversized
requests get an error, and on macOS and Linux that the socket is private and that one left
behind by a crash is replaced.
The browser tests check that cookies, the referrer and the user agent are sent with every
request to a server that refuses without them, that a cookie isn't sent to another site
after a redirect, and that the download list drops cookies once a download is complete.
The BitTorrent tests seed files from a local librqbit session and check downloads from a
`.torrent` file and from a magnet link, choosing files, pause and resume, and refusing a torrent
whose file names Windows can't store.
`scripts/check.sh` runs everything CI checks (formatting, Clippy, tests, release build; add
`--windows` to also cross-compile for Windows, and build the installer if NSIS is there). The GitHub Actions workflow, which runs the
same checks on Linux, Windows and macOS, is currently started by hand only.

### Compared with the prototype

114 MiB from a local server that limits each connection to 2 MB/s (`prototype/testserver.py`),
best of three runs, release build:

| | Time, 16 connections | CPU time |
|---|---|---|
| Python prototype | 4.0 s | 0.48 s |
| Rust `dm` | 4.2 s | 0.32 s |

At these speeds both are limited by the server, so times are close; Rust uses about a third less
CPU. The bigger differences are expected at high speeds and with many downloads at once, which
will be measured properly once there is a test server fast enough to show them.

## Repository layout

```
crates/engine/   the download engine (library), with its tests in crates/engine/tests/
crates/manager/  the download list and queue that front ends share
crates/ipc/      the local API: protocol, server and client (examples/dmctl.rs)
crates/native-host/  dm-native-host, which connects the browser extension to the app
crates/app/      the desktop app (Slint): ui/ holds the .slint files and icons
crates/cli/      the `dm` command-line program
installer/windows/  the Windows installer (NSIS script); crates/app/windows/ has the icon,
                 manifest and version details built into the .exe files
extension/       the browser extension (Chrome, Edge, Firefox; Manifest V3)
docs/            screenshots
vendor/          a patched dependency (librqbit's UDP tracker client, for machines without IPv6)
prototype/       Python prototype, its test server and Metalink tool (see prototype/README.md)
```

## Roadmap

1. A signed installer, the extension in the Chrome, Edge and Firefox stores, and an app
   bundle for macOS (with notifications).
2. Video from web pages (HLS/DASH streams and site extractors), scheduling, and a speed limit
   for web downloads.
