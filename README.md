# Relay

A download accelerator in the spirit of IDM and aria2: one file, many connections, from one
server or several mirrors at once, video streams (HLS and DASH), and BitTorrent (magnet links
and `.torrent` files).

This repository is the open part, under MIT or Apache-2.0: the download engine, the download
list and queue, the protocol of the app's local API, and `relay`, the command-line program.
**Relay**, the desktop app built on them (with its browser extension, notifications
and installer), is a separate paid product.

It's written in **Rust** (`crates/`).

## Features

- Parallel connections with HTTP `Range`
- Dynamic segmentation (idle connections take half of the largest segment)
- Preallocated file, each connection writes at its own offset
- Pause / resume
- Retries with backoff; waits out network outages (a dropped Wi-Fi, a restarting router)
- Single-stream fallback when the server has no `Range` support
- Connection reuse (keep-alive, HTTP/2)
- Staggered connection start (avoids overflowing small servers' accept queues)
- Metalink files (v3 and v4): URL, size, whole-file and piece hashes
- Per-piece checksum verification and repair
- Whole-file checksum (from a Metalink or `--checksum`)
- Several mirrors at once, each with its own connections
- Mirror discovery (`Link: rel=duplicate`, linked Metalink, `Digest` header)
- Mirror checks before use (size, spot checks of the content)
- Failover: dropping mirrors that keep failing or send damaged pieces
- Automatic connection tuning per mirror, learned server limits (429/503)
- BitTorrent: magnet links, `.torrent` files and URLs, info hashes
- BitTorrent: choosing files, seeding, speed limits, binding to a VPN interface
- BitTorrent details for programs built on the engine: each peer's client, connection, amounts and
  speeds; each file's progress; trackers, piece size, creator and comment; changing the chosen
  files while it runs
- Video streams: HLS (`.m3u8`) and DASH (`.mpd`), choice of quality and sound track,
  AES-128 encrypted HLS, separate video and sound joined into one MP4 without ffmpeg (fragmented
  MP4), ffmpeg used when it's there for the rest, live streams recorded until stopped, resume
- Videos on sites' pages (YouTube and the many other sites yt-dlp knows) through
  [yt-dlp](https://github.com/yt-dlp/yt-dlp), when it's installed: the same quality and sound
  choice, sound only, joining, pause and resume. The manager sends such pages to it on its own,
  and can fetch the official yt-dlp and [Deno](https://deno.com) (which YouTube needs) into its
  data folder, by itself when a video needs them if the program allows it
  (`Manager::fetch_video_helpers_when_needed`), and keep yt-dlp up to date
  (`Manager::get_video_helpers`)
- Web pages: telling a page from a file, and finding what a page offers to download (its
  `<video>` or `<audio>`, media in its sharing tags or player settings, and the documents,
  archives, programs and full-size pictures it links to), with sizes asked by `HEAD`
  (`relay_engine::inspect`)
- Site grabber: from a page, following its links a few deep to other pages of the site (or of
  one section of it), and collecting the files they offer by kind, file ending and smallest
  size, each with the page it was found on to send as the referrer. It keeps to the site's
  `robots.txt` (and its `Crawl-delay`), reads a few pages at a time with a pause between
  requests and at most so many pages, leaves alone links that would sign out or delete
  something, leaves out dead links, and can be stopped with what it found so far
  (`relay_engine::grab`, `Manager::grab` with the browser's cookies)
- Speed limit shared by all connections and downloads, changeable while they run
- Proxies (HTTP, HTTPS, SOCKS5) and site logins (HTTP Basic), kept out of every message and log;
  a program using the manager can keep their passwords in the system's password vault
  (`Manager::open_with_vault`) instead of the settings file, written in the background so a
  slow or locked vault never holds up the caller
- Download queue: a limit on downloads at once, list kept between runs
- Sorting downloads into folders by type (Video, Music, Documents, Archives, Programs), from the
  file's name once the server has given it, else its `Content-Type`; a torrent by its largest
  file (`Settings::sort_by_type`, `relay_manager::Category`)
- A look at a link before downloading it, from its headers alone (`peek`: the file's name,
  size, type, whether it can resume, whether it's a web page; `HEAD`, or the first byte for
  servers that refuse it), small files such as thumbnails (`fetch_small`), a page's cover
  picture (`Page::image`), and a torrent at a glance (`torrent_glance`, `magnet_glance`)
- Scheduler: downloads only in chosen hours and days, started by hand outside them
- Named queues (`Settings::queues`, `Manager::add_queue`, `move_to_queue`, `start_queue`,
  `stop_queue`): each with its own hours, number of downloads at once and speed limit (within
  the one for all downloads; torrents keep to that one); downloads go in the main queue unless
  given one, and a running download moved to another queue goes back in line under its rules
- Batch links: `https://example.com/img[001-120].jpg` stands for 120 downloads
- Local API for other programs to control the app (protocol and client)

## The local API

While it runs, the desktop app listens for other programs on this computer, such as its
browser extension. The protocol is open, in `crates/ipc`. It's a named pipe on Windows (`\\.\pipe\Relay-<user>-<id>`,
open only to the same user) and a Unix socket at `relay.sock` in the data folder on macOS and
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
| `{"cmd":"add","sources":[…]}` | Adds a download; several sources are mirrors of one file. Optional: `dir`, `paused`, `ask: true` to show the add dialog instead, `name`, and what a browser would send: `referrer`, `user_agent`, and `cookies` (each `{name, value, domain, host_only, path, secure}`). `queue`: the queue to put it in, by name (the main queue if not given; an unknown name is refused). `separate: true`: each source is a download of its own (answered with `ids`). `stream: true`: the source is a video stream, downloaded at `quality` (`best`, `worst`, `720p`…), or exactly `video` and `audio` by the ids `formats` gave (`audio` alone: just the sound; `site: true` when `formats` said `from_site`). A video already in the list can be added again with another quality or sound (the same one is refused). Without ids, a choice in words, as a menu that read the page itself makes: `quality`, `language` (the sound's, such as `pl` or `en-US`) and `sound_only: true` (just the sound, in `language`, else the original) |
| `{"cmd":"grab","sources":[url]}` | Opens the site grabber with this page to start from (the user chooses how far to go and what to take). Takes the browser's `user_agent` and `cookies` to read the pages |
| `{"cmd":"formats","sources":[url]}` | What a video offers, to choose before adding: `formats` with its `title`, `site`, `duration`, `image`, `from_site` (read by yt-dlp) and `options`, each `{label, video, audio}` (every quality, then each sound track alone). Takes the browser's `referrer`, `user_agent` and `cookies` as `add` does. Can take a while: the site is asked |
| `{"cmd":"list"}` | Lists downloads, newest first: `id`, `name`, `status`, `size`, `downloaded`, `speed`, `path`, `error`, and `queue` for one in a named queue |
| `{"cmd":"queues"}` | The queues, the main one first: `name`, `max_active`, `speed_limit` (bytes per second, when it has its own), `hours` (such as `23:00–07:00, Mon–Fri`, when it keeps to hours), and how many of its downloads are `running` and `waiting` |
| `{"cmd":"move","id":N,"queue":"Tonight"}` | Puts a download in a queue, by name (`Main queue` for the main one) |
| `{"cmd":"start_queue","queue":"Tonight"}`, `{"cmd":"stop_queue",…}` | Queues again a queue's paused and failed downloads (they start as its hours allow), or pauses all of its downloads |
| `{"cmd":"pause","id":N}`, `{"cmd":"resume","id":N}` | Pauses or resumes a download |
| `{"cmd":"remove","id":N,"delete_files":false}` | Removes a download, and its files if asked |
| `{"cmd":"quit"}` | Quits the app |

The `relay-ipc` crate has the protocol and a client; its `relayctl` example sends one request:

```bash
cargo run -p relay-ipc --example relayctl -- '{"cmd":"list"}'
```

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
cargo build --release -p relay-cli --no-default-features --features ring
```

That build has no BitTorrent support: the torrent library hashes pieces with aws-lc.

On Windows, if the build stops with `fatal error C1056: cannot update the time date stamp
field`, run it again. Usually antivirus software briefly locked a file the compiler had
just written; excluding the `target` folder from real-time scanning avoids it.

The `relay` program is then in `target/release/` (`relay.exe` on Windows):

```bash
# connections tuned automatically (the default)
target/release/relay https://example.com/file.iso

# several files, one after another, into a folder
target/release/relay -d ~/Downloads https://example.com/one.zip https://example.com/two.zip

# every link in a text file (one on each line; # starts a comment)
target/release/relay -i links.txt

# a name of your own
target/release/relay -o my.iso https://example.com/file.iso

# another copy of the same file: pieces come from both at once
target/release/relay https://a.example/file.iso --mirror https://b.example/file.iso

# a Metalink file or URL (recognised by .meta4 or .metalink; -m for other names)
target/release/relay file.iso.meta4

# check the whole file against a known hash
target/release/relay --checksum sha-256=9f86d081884c7d65... https://example.com/file.iso

# in the Relay app's list instead of the terminal
target/release/relay add https://example.com/file.iso
```

`relay` with nothing after it shows examples, `relay -h` the options used most, and
`relay --help` all of them.

What it looks like with two mirrors (the status line is redrawn in place):

```text
Downloading ubuntu.iso (28.6 MiB) from 2 mirrors
  ✓ https://a.example/ubuntu.iso
  ✓ https://b.example/ubuntu.iso
  Checksums: sha-256 of the whole file
ubuntu.iso  ━━━━━━━━━━━━━━━━╸━━━━━━━━━━━   58%  16.8 / 28.6 MiB   22.3 MiB/s  1m 12s left
✓ Done: ubuntu.iso, 28.6 MiB in 1.1s (27.0 MiB/s)
  ✓ Checksums match
      14.3 MiB  a.example  up to 16 connections
      14.3 MiB  b.example  up to 16 connections
```

The status line always fits the window: on a narrow one the connection and mirror counts go
first, then the name and the bar, and the percentage, speed and time left stay. The speed is
measured over the last five seconds. Progress and messages go to standard error and the result
to standard output. When standard error isn't a terminal (a log, CI), there is no status line,
just a plain line at every 10%. Colours are on only in a terminal that supports them; set
`NO_COLOR`, or pass `--color never`, to turn them off.

**Mirrors.** Sources come from the URLs given, from a Metalink, and from the server itself:
mirrors it lists in `Link: <…>; rel=duplicate` headers (RFC 6249), a Metalink it links with
`rel=describedby`, and the file's hash from a `Digest` or `Repr-Digest` header. Before any is
used, every source is probed; the first one that supports ranges (and has the Metalink's size,
if there is one) becomes the reference, and the others must have the same size and the same
bytes at the start, middle and end of the file. During the download, a source that fails three
times in a row while the others still deliver, or is blamed for three damaged pieces, is
dropped and its connections move to the others. A damaged piece is fetched again from a
different source.

**Network trouble.** A connection that drops, times out or gets a busy or failing server (5xx,
408, 429) tries again: after 0.2, 2, 4 and 8 seconds, then every 10 seconds. One that keeps
failing while others still receive data hands its part of the file back to them; it never
fails the download on its own. When nothing arrives from anywhere, the download waits for the
network, retrying, for up to 5 minutes (`Options::patience`) before it fails, and its progress
says so (`Progress::retrying`, shown as "waiting for the network…" by the CLI). Errors that
waiting can't fix, such as a missing file, refused access or a full disk, fail it at once. On
Windows, renaming the finished file is tried again for a few seconds while another program
(often a virus scanner) has it open. The download manager tries a download that failed because
of the network again by itself, after 1, 5 and 15 minutes (`Settings::auto_retries`, 3 by
default), and keeps the last error with the download until it completes.

**Expired links.** Many links work only for a while, signed with a token that runs out. A link
that stops leading to the file (HTTP 401, 403, 404 or 410, `Error::is_link_dead`), or that now
leads to another file (another size) or to a web page where a file was, doesn't start the
download over or save the page as the file: the download manager looks for a new link on the
page the download came from (the browser's referrer), with the same name and size, and goes on
with it. If there's none, the download fails with `Job::link_expired` set, and
`Manager::use_new_link` gives it a new link: checked to lead to the same file, it keeps the
download's progress (`keep_progress_for_new_link`), even where the server tags the file
differently. `Manager::download_for_new_link` matches a link handed over later, from the
browser, to such a download, by its file name, or to the one waiting for its link
(`Manager::wait_for_new_link`). A video stream at a new link (a new token in its query)
resumes too.

**Checksums.** With piece hashes (from a Metalink), every piece is checked as soon as it is on
disk and a damaged one is fetched again on its own, not the whole file. A whole-file hash is
checked at the end.

**Connections.** By default each source starts with 16 connections (the most per server,
`--max-per-server`) and the count is tuned while downloading: it doubles while that adds at
least 15% speed, is trimmed while fewer connections keep the same speed, and is probed upwards
every 10 seconds. Trials with fewer are skipped when the last doubling nearly doubled the speed,
when the server has said how many connections it takes, and in the last seconds of a download.
A connection the server cuts after delivering a good part of its share is picked up again at
once. When a connection runs out of work it takes over part of the one that would finish
last, split in proportion to their speeds, so mirrors of different speeds finish together.
A server that answers HTTP 429 ("too many requests") gets its new requests spaced out, from
a quarter of a second up to two seconds apart, closing the gap again as requests get through;
meanwhile running parts aren't split, since each split costs a request. A server that keeps
refusing with 429 or 503 gets no more connections than it has accepted at once. `-c N` turns
tuning off and uses N connections per source.

Press Ctrl+C to pause; run the same command again to resume. Progress is kept in
`<file>.part` and `<file>.dmstate` until the download completes.

A file that's here already isn't downloaded again (it has the same name and size, and the same
hash when that's known), so a list of links can be run again to finish it. Another file with
the same name is never written over: the new one is saved as `name (2)`. Only a name given with
`-o` replaces a file.

With several links, each is a file of its own. One that fails doesn't stop the rest, a web page
is saved as it is instead of being asked about, and a torrent stops when it's downloaded
(`--seed-ratio` shares it first).

| Flag | Meaning |
|---|---|
| `-i FILE` | read links from a file, one on each line; `-` is standard input |
| `-d FOLDER` | the folder to save into, made if it isn't there (default: the current one) |
| `-o NAME` | the file's name (default: the one from the Metalink or the server, made safe for every OS); a path works too |
| `--mirror LINK` | another copy of the same file (repeatable) |
| `--limit RATE` | speed limit over all connections, torrents included, e.g. `2M` or `500K` bytes per second |
| `-u NAME:PASSWORD` | login for a site that asks for one |
| `--proxy URL` | `http://host:port`, `https://…` or `socks5://…` (with `user:password@` if needed); `direct` ignores the system's proxy |
| `--checksum ALGO=HEX` | expected hash of the whole file: `sha-256`, `sha-1` or `md5` |
| `-q` | print errors only |
| `-c N\|auto` | connections per source, or `auto` to tune them (default `auto`; `-c 1` with one source = single stream) |
| `--max-per-server N` | most connections to one source when tuning (default 16) |
| `--max-connections N` | most connections in total (default 32) |
| `-t SECONDS` | retry a connection that sends nothing for this long (default 30) |
| `-m FILE\|URL` | a Metalink to read mirrors and checksums from, whatever its name |
| `--no-discover` | ignore mirrors and Metalinks the server advertises |
| `-v` | also show connection-tuning decisions |
| `--color WHEN` | `auto` (the default), `always` or `never` |

### The Relay app from the terminal

`add`, `list`, `pause` and `resume` work on the download list of the Relay app, over its
[local API](#the-local-api). `add` and `resume` start the app in the background if it isn't running.

```text
$ relay add https://example.com/file.iso --queue Tonight
✓ Added to Tonight: file.iso  number 12
$ relay list
  12  downloading  45%    2.1 GiB   38.2 MiB/s  file.iso  (Tonight)
  11  paused       12%  700.0 MiB               talk.mp4
$ relay pause 12
✓ Paused: file.iso
$ relay resume --all
```

| Command | Meaning |
|---|---|
| `relay add LINK…` | add downloads, each link a file of its own. Takes `-d`, `-o`, `-i` and `--mirror` as above, `--quality` for a video, `--queue NAME`, `--paused`, and `--ask` to open the app's Add window instead |
| `relay list` | the downloads that aren't finished and the last 10 that are; `--all` for every one, `--json` for scripts |
| `relay pause NUMBER…`, `relay resume NUMBER…` | by the numbers `list` shows, or `--all` |

### Web pages

Given a web page's link in a terminal, `relay` looks at it first and lists what's on it (its
videos, sound, documents, archives, programs and pictures) as a checklist: the page's own
video or file is ticked to start with, Space ticks others, and Enter downloads them one after
another, with the page as their referrer, as a browser sends it. The last line is the page
itself, saved as an `.html` file. Esc downloads nothing.

```text
Relay 1.2 downloads  5 files found
? Download which?
  [x] video       2.4 MiB  intro.mp4
  [ ] document  293.0 KiB  manual.pdf
> [x] archive     5.7 MiB  relay-1.2-x86_64.zip
  [ ] image     195.3 KiB  screenshot-1.png
  [ ] image     146.5 KiB  screenshot-2.png
  [ ] page                 the page itself, as an .html file
```

The question is only asked when someone can answer it. In a script, a pipe or with `-q`, a
page's link is downloaded as it is (named `index.html`, or after its address with `.html`), and
`--list-page` and `--pick` make the same choice without a prompt:

```bash
# what's on the page, numbered, with each file's address
target/release/relay --list-page https://example.com/downloads

# these, by number, kind or all
target/release/relay --pick 2,3 -d manuals https://example.com/downloads
target/release/relay --pick video,image https://example.com/downloads
```

A link that plainly names a file (`.zip`, `.mp4`, `.pdf`…) isn't looked at first, so a plain
download isn't held up; `--no-page` skips the look for any link.

What's found: the page's players (`<video>`, `<audio>` and their sources), the files it links
to, media addresses in its scripts and sharing tags, and the pictures it shows (`<img>`,
`<picture>`, lazily loaded ones too), leaving out icons, logos and small pictures. One thing in
several versions is one line, with its versions offered best first:

- a player's sources in several qualities (labelled by the player, or by `1080p` in their
  names), and links to one video in several qualities (`talk_1080p.mp4`, `talk_480p.mp4`);
- a picture's sizes (its `srcset`, a `<picture>`'s sources), and a small copy shown inside a
  link to the full-size one (a `<picture>` too). Two of one size in different formats say
  which is which (`800 px wide · WEBP`, `800 px wide · JPG`).

The best is downloaded unless `--ask` asks which (or, for a video, `--quality 720p` takes the best
up to that height). When the page has a player whose file its HTML doesn't give (one its
scripts fill in, or an embedded one) and yt-dlp is installed, yt-dlp is asked for the page's
video, which is offered first, with its qualities. Files a page's scripts load later aren't
seen otherwise; the browser extension, which sees the live page, finds those.

```text
$ relay --list-page https://example.com/keynote
Spring keynote  3 files found
   1  video     167.9 KiB  talk-1080.mp4  (the page's own)
                   1080p  167.9 KiB  https://example.com/v/talk-1080.mp4
                    720p  146.0 KiB  https://example.com/v/talk-720.mp4
                    360p  135.8 KiB  https://example.com/v/talk-360.mp4
   2  image      55.5 KiB  lake-1600.jpg
            1600 px wide   55.5 KiB  https://example.com/img/lake-1600.jpg
             800 px wide   14.2 KiB  https://example.com/img/lake-800.jpg
   3  image     117.7 KiB  bridge-full.jpg
               Full size  117.7 KiB  https://example.com/img/bridge-full.jpg
                As shown    9.1 KiB  https://example.com/img/bridge-small.jpg
```

### Video streams

A link to an HLS playlist (`.m3u8`) or a DASH manifest (`.mpd`) is downloaded as a video: every
part of the stream over several connections at once, then one file. Video and sound that come
separately are joined into one MP4 when they are fragmented MP4 (as most are today); for
anything else, such as HLS in transport-stream parts with separate sound, ffmpeg is used if it
is beside `relay` or on the `PATH`, and they are kept as two files if not. A single transport
stream is turned into an MP4 with ffmpeg when there is one, and kept as `.ts` otherwise.

The best quality is downloaded, with the default sound (or the one `--audio-lang` names).
`--ask` (`-a`) asks instead, in a menu, with the best already chosen so Enter takes it: the quality
(with its size, or an estimate), then the sound when there are several languages. It works for
videos on sites' pages too, and on a web page for each video ticked there. `--ask` needs a
terminal; scripts choose with `--quality` or `--format`.

```text
$ relay --ask https://example.com/talk/master.m3u8
? Quality
> 720p · 2.5 Mb/s         ~2.4 MiB
  360p · 800 kb/s       ~781.2 KiB
  Sound only
? Sound
> English (en)
  Français (fr)
```

```bash
# what it offers
target/release/relay --list-formats https://example.com/talk/master.m3u8

# the best quality up to 720 lines, with English sound if there is a choice
target/release/relay --quality 720p --audio-lang en https://example.com/talk/master.m3u8

# exactly these, by the ids --list-formats shows
target/release/relay --format 3+a1 https://example.com/talk/manifest.mpd
```

```text
Downloading talk (HLS video, 12m 41s)
  720p · 3.1 Mb/s, audio English (en)
talk  ━━━━━━━━━━━━━━━━━╸━━━━━━━━━━   64%  187.0 MiB of ~290 MiB   18.4 MiB/s  6s left   8m 07s / 12m 41s
✓ Done: talk.mp4, 291.2 MiB in 16.0s (18.2 MiB/s)
  Video and audio joined
```

HLS encrypted with AES-128 (keys fetched from the server, as a player does) works; streams
protected with DRM (Widevine, FairPlay, PlayReady, SAMPLE-AES) are refused, as they must be. A
live stream is recorded from where it is until it ends or Ctrl+C. Ctrl+C pauses any other
stream; the same command resumes it, from `<name>.video.part`, `<name>.audio.part` and
`<name>.media.dmstate`. `--limit`, `--proxy` and `-u` apply to streams too.

### Videos on sites' pages

A page such as a YouTube video, or any page given with `--list-formats`, `--quality`,
`--format` or `--audio-lang`, is handed to [yt-dlp](https://github.com/yt-dlp/yt-dlp), which
knows how a great many sites serve their videos. It has to be installed (on the `PATH`, beside
`relay`, or given with `--ytdlp PATH`); it isn't part of Relay. Its formats are offered as a
stream's are, one per height (H.264 where there is one, as it plays nearly everywhere) and one
sound track per language (the video's original language first, as its automatic sound;
YouTube's "default" can be a dub, chosen by where the request comes from); without ffmpeg only MP4 video with separate MP4 sound is offered, as
that is joined here (on YouTube that still reaches 4K, in AV1). A sound track alone
(`--format 140`) downloads just the sound, as an `.m4a` when it's AAC. YouTube also needs
[Deno](https://deno.com) on the `PATH`: yt-dlp runs YouTube's player code in it to get the
links, and without it YouTube refuses most downloads. Ctrl+C
pauses, and the same command resumes from yt-dlp's partial files
(`<name>.part-<format>.<ext>.part`).

```bash
target/release/relay --list-formats https://www.ted.com/talks/ken_robinson_do_schools_kill_creativity
target/release/relay --quality 480p https://www.youtube.com/watch?v=...
```

In the library, `media::site_info` lists a page's formats as a `MediaInfo` of kind
`StreamKind::Site` (with its title and thumbnail), `download_media` hands such a choice to
yt-dlp, and `media::get_ytdlp` and `media::get_deno` fetch the official builds for the
computer from their releases, checked against their SHA-256 sums (`SiteOptions::deno` hands
Deno to yt-dlp). In the manager, `media_info` sends a video site's page, or a page that isn't
a stream, to yt-dlp, and answers `NEEDS_YTDLP` when yt-dlp or Deno is missing;
`get_video_helpers` fetches them (one fetch at a time, shared by whoever asks), or the manager
does when they're needed once `fetch_video_helpers_when_needed(true)` is set. A page's
reading is kept for 10 minutes and shared by whoever asks meanwhile (a browser reading ahead,
then the add dialog), with at most two pages read at once. `get_ytdlp` fetches yt-dlp's
folder build (a zip of the program and its `_internal` folder, unpacked into
`yt-dlp-<sum>/` with `yt-dlp.current` naming it), which starts at once where the one-file
build unpacks itself on every run; the copy it replaces is kept until the next update, in
case it's still running. Called again, it fetches only the release's checksums unless there's
a newer build: that's how Relay's own yt-dlp is updated, weekly (after a read, not before
it), and again when a site fails. `video_helpers_current` tells a copy fetched by an earlier
version (the one-file build), which `get_video_helpers` replaces. yt-dlp is asked to write in UTF-8, so a title with “ or —
comes through on Windows too.

### BitTorrent

A magnet link, a `.torrent` file or URL, or a bare 40-character info hash is downloaded over
BitTorrent (through [librqbit](https://github.com/ikatson/rqbit)). `-d` is the folder to save
into; a torrent with several files gets a sub-folder named after it.

```bash
target/release/relay "magnet:?xt=urn:btih:…"
target/release/relay ubuntu.iso.torrent -d ~/Downloads

# list the files, then download only some of them
target/release/relay some.torrent --list-files
target/release/relay some.torrent --files 1,3-5

# after downloading, it keeps sharing until as much is uploaded as was downloaded
# (Ctrl+C stops it); or share until Ctrl+C, until twice the size, or not at all
target/release/relay some.torrent --seed
target/release/relay some.torrent --seed-ratio 2
target/release/relay some.torrent --no-seed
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
| `--limit RATE`, `--up-limit RATE` | download and upload speed limits, e.g. `2M`, `500K` (bytes per second) |
| `--port N` | port for incoming connections (default: any free port; forwarded with UPnP) |
| `--interface NAME` | only use this network interface, e.g. a VPN's |
| `--peer IP:PORT` | connect to this peer directly (repeatable) |
| `--max-peers N` | most peers at once |
| `--no-dht`, `--no-upnp` | don't use the DHT; don't ask the router to forward the port |

Not supported yet: web seeds (HTTP sources inside a torrent, BEP 19), which librqbit doesn't
implement.

To try it offline, seed a file or folder on localhost and download it from there
(`SEED_TRACKERS=url,url` writes tracker URLs into the torrent, without contacting them):

```bash
cargo run -p relay-engine --example seed -- some/folder /tmp/seed   # prints the peer address
target/release/relay /tmp/seed/seed.torrent --no-dht --no-upnp --peer 127.0.0.1:PORT
```

#### Whole sites

`--follow N` grabs a site: it reads the page and the pages it links to, N links deep, and
offers the files of them all in the same checklist (or to `--list-page` and `--pick`), each
downloaded with the page it was on as the referrer. It keeps to the page's folder of the site
(from `example.com/course/`, pages under `/course/`; `--whole-site` goes anywhere on the site),
to what the site's `robots.txt` asks (`--ignore-robots` doesn't), and to 500 pages
(`--max-pages`). It reads three pages at a time with a pause between requests (one at a time
when `robots.txt` gives a `Crawl-delay`), never follows sign-out or delete links, and leaves
out files whose server says they're gone. Ctrl+C while it reads stops it and, in the
checklist, offers what it found so far.

```bash
# the course's files, one link deep: tick them in the checklist
target/release/relay --follow 1 https://example.com/course/

# every PDF and subtitle file of 1 MiB or more on the site, two links deep, without asking
target/release/relay --follow 2 --whole-site --ext srt --min-size 1M --pick document,other \
  -d course https://example.com/course/
```

```text
$ relay --follow 1 --list-page https://example.com/course/
Rust course  4 files found on 3 pages
1 page left alone, as the site's robots.txt asks (--ignore-robots reads them).
   1  document  293.0 KiB  slides.pdf
                         https://example.com/course/slides.pdf
                         on Rust course (https://example.com/course/)
   2  video     878.9 KiB  one.mp4
                         https://example.com/course/lessons/one.mp4
                         on Lesson one (https://example.com/course/lessons/one.html)
   3  archive     1.9 MiB  one.zip
                         https://example.com/course/lessons/one.zip
                         on Lesson one (https://example.com/course/lessons/one.html)
   4  document  390.6 KiB  two.pdf
                         https://example.com/course/lessons/two.pdf
                         on Lesson two (https://example.com/course/lessons/two.html)
```

Only what pages' HTML holds is seen (no scripts are run), and the pages themselves aren't saved:
it collects files, it doesn't make an offline copy of the site.

### Tests

```bash
cargo test
```

The tests start their own small HTTP server, so they need no network access. They check that
many connections produce an identical file, that kept-alive connections carry several requests,
pause and resume, the single-stream fallback, retries when connections drop mid-transfer,
that a download waits out a network outage and carries on, that it fails once the network
stays down longer than its patience, that connections which keep failing leave their part to
the others,
and checksums: damaged pieces are fetched again, a piece that is always damaged ends the download,
a wrong whole-file hash fails it, and pieces left on disk by a paused download are checked on
resume. With several servers they check that pieces come from every mirror, that mirrors with
different content or size are rejected, that a failing mirror and one sending damaged pieces
are dropped, that mirrors, Metalinks and hashes the server advertises are found, that a
server's connection limit is learned, and that tuning adds connections while that helps.
The download manager's tests check the queue's limit on downloads at once, free file names
for downloads with the same name, pause and resume, that downloads running at exit resume on the
next start, removing a running download and its files, reporting failures and retrying those
caused by the network by themselves (keeping the error), that a download whose link expires
partway takes a new one (from the page it came from, or handed over) and goes on where it
stopped, that a new link to another file is refused, that a link which now leads to a sign-in
page isn't saved as the file, a
torrent job from a magnet link, a video stream job, that the schedule holds the queue (and
sends running downloads back to it when it ends) while a download started by hand runs, that
one speed limit covers all downloads and can be lifted while they run, that named queues keep
to their own hours, number at once and speed (within the overall limit), are stopped and
started as a whole, and give their downloads back to the main queue when removed, that a
running download moved into a queue outside its hours goes back in line, and that an unusable
proxy is refused.
The stream tests (in the engine's unit tests) parse HLS master and media playlists (byte
ranges, keys, initialization sections) and DASH manifests (templates with numbers and
timelines, segment lists, several periods) and join two fragmented MP4 tracks into one file.
The site grabber's tests read a small local site and check that it keeps to the section (or
the site), to `robots.txt` and to the depth, that sign-out and private pages are never
requested and files never downloaded, that endings, kinds and the smallest size pick the right
files, that a download link is named from its server's answer, that dead links are left out,
and that the page limit and stopping work.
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
`--windows` to also cross-compile for Windows). The GitHub Actions workflow, which runs the
same checks on Linux, Windows and macOS, is currently started by hand only.

## Repository layout

```
crates/engine/   the download engine (library), with its tests in crates/engine/tests/
crates/manager/  the download list and queue that front ends share
crates/ipc/      the local API: protocol, server and client (examples/relayctl.rs)
crates/cli/      the `relay` command-line program
vendor/          a patched dependency (librqbit's UDP tracker client, for machines without IPv6)
```

## Roadmap

1. FTP and SFTP links.

## Supporting the project

If the engine or `relay` is useful to you, you can support its development at
[buymeacoffee.com/dchole](https://buymeacoffee.com/dchole).

## License

The code in this repository is licensed under either of the [Apache License, Version
2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at your option. Contributions are
accepted under the same terms.
