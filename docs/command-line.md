# Command line guide

`relay` downloads files, videos and torrents. To install it, see the [README](../README.md#install).

- [Files](#files)
- [Web pages](#web-pages)
- [Whole sites](#whole-sites)
- [Videos](#videos)
- [Torrents](#torrents)
- [The Relay app from the terminal](#the-relay-app-from-the-terminal)
- [In scripts](#in-scripts)
- [All the options](#all-the-options)

## Files

```bash
# one file, with a name of your own
relay -o my.iso https://example.com/file.iso

# several files, one after another, into a folder
relay -d ~/Downloads https://example.com/one.zip https://example.com/two.zip

# every link in a text file
relay -i links.txt
```

A links file has one link on each line. Empty lines and lines that start with `#` are skipped.

Press **Ctrl+C** to pause. The same command goes on from there. The unfinished file is kept as
`name.part`, with `name.dmstate` beside it.

**Running a list again** downloads only what's missing. A file you already have, with the same
name and size, is skipped. A different file with the same name is kept, and the new one is saved
as `name (2)`. Only a name given with `-o` replaces a file.

**With several links**, one that fails doesn't stop the others. A web page is saved as it is, and a
torrent isn't shared afterwards unless you give `--seed-ratio`.

### Mirrors and checksums

```bash
# one file from two servers at once
relay https://a.example/file.iso --mirror https://b.example/file.iso

# a Metalink, which lists a file's mirrors and hashes
relay file.iso.meta4

# check the file against its hash
relay --checksum sha-256=9f86d081884c7d65... https://example.com/file.iso
```

Mirrors that the server lists are found and used too. [How it works](how-it-works.md#mirrors) says
how they're checked.

## Web pages

Give a page's link, and `relay` lists the files on it. Tick the ones you want with Space, then press
Enter.

```text
$ relay https://example.com/downloads
Relay 1.2 downloads  5 files found
? Download which?
  [x] video       2.4 MiB  intro.mp4
  [ ] document  293.0 KiB  manual.pdf
> [x] archive     5.7 MiB  relay-1.2-x86_64.zip
  [ ] image     195.3 KiB  screenshot-1.png
  [ ] page                 the page itself, as an .html file
```

To choose without the question:

```bash
# list the files, with numbers
relay --list-page https://example.com/downloads

# download these numbers, or these kinds, or all of them
relay --pick 2,3 -d manuals https://example.com/downloads
relay --pick video,image https://example.com/downloads
relay --pick all https://example.com/downloads
```

The kinds are `video`, `audio`, `stream`, `document`, `archive`, `program`, `image` and `other`.

When a video or picture comes in several sizes, the best is taken. `--quality 720p` takes the best
video up to that height, and `--ask` lets you choose.

Only what's in the page's HTML is found. Files that the page's scripts load later aren't, except a
video that yt-dlp can find. `--no-page` saves the page itself without looking.

## Whole sites

`--follow N` also looks on the pages that a page links to, `N` links deep.

```bash
# the course's files: tick them in a list
relay --follow 1 https://example.com/course/

# every document and subtitle file over 1 MB on the whole site
relay --follow 2 --whole-site --pick document,other --ext srt --min-size 1M \
  -d course https://example.com/course/
```

It stays in the page's folder of the site unless you add `--whole-site`, reads at most 500 pages,
and pauses between requests. It obeys the site's `robots.txt`, and never follows links that sign
out or delete something. Ctrl+C stops the search, and you can still choose from what it found.

It collects files. It doesn't save a copy of the site to read offline.

## Videos

Give a link to a stream (`.m3u8` or `.mpd`), or to a video's page on a site such as YouTube. Pages
need [yt-dlp](https://github.com/yt-dlp/yt-dlp), and YouTube also needs [Deno](https://deno.com),
both on your path.

```bash
# the best quality
relay https://example.com/talk/master.m3u8

# up to 720p, with English sound
relay --quality 720p --audio-lang en https://example.com/talk/master.m3u8

# choose the quality and sound in a menu
relay --ask "https://www.youtube.com/watch?v=..."

# list them, then take exactly the ones you want
relay --list-formats https://example.com/talk/manifest.mpd
relay --format 3+a1 https://example.com/talk/manifest.mpd
```

YouTube links are recognised. On other sites, add a video option such as `--quality best` to have
yt-dlp look for the video.

- **Sound and video** that come apart are joined into one MP4. [ffmpeg](https://ffmpeg.org) is
  needed for some formats. Without it they're kept as two files.
- **Live streams** are recorded until they end or you press Ctrl+C.
- **Protected videos** (DRM) can't be downloaded.

## Torrents

Give a magnet link, a `.torrent` file or its link, or an info hash.

```bash
relay "magnet:?xt=urn:btih:..."

# into a folder
relay ubuntu.torrent -d ~/Downloads

# list the files, then download some of them
relay some.torrent --list-files
relay some.torrent --files 1,3-5
```

**Where it comes from:** other people (peers), found through trackers, the DHT and each other, and
web servers the torrent names (web seeds). The Internet Archive's torrents, for example, often have
no peers and come from its web servers. Those use any proxy you set.

**Sharing:** after the download, a torrent is shared until as much is uploaded as was downloaded.
`--no-seed` stops when it's done, `--seed-ratio 2` shares twice its size, and `--seed` shares until
you press Ctrl+C.

**Privacy:** other peers see your IP address. `--interface NAME` keeps a torrent on one network
connection, such as a VPN's, on Linux and macOS: if the VPN goes down, the torrent stops. Torrents
use a proxy for peers only when it's SOCKS5. With any other, they connect to peers directly.

Ctrl+C pauses. The same command checks what's on disk and goes on.

## The Relay app from the terminal

These work on the download list of the [Relay app](../README.md#the-relay-app). `add` and `resume`
start the app if it isn't running.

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

| Command | What it does |
|---|---|
| `relay add LINK...` | adds downloads; takes `-d`, `-o`, `-i`, `--mirror`, `--quality`, `--queue NAME` and `--paused`, or `--ask` to choose in the app's window |
| `relay list` | shows the downloads, with the last 10 finished ones; `--all` shows every one, `--json` is for scripts |
| `relay pause NUMBER...` | pauses these, or all with `--all` |
| `relay resume NUMBER...` | resumes these, or all with `--all` |

## In scripts

- Progress and errors go to standard error, and the result to standard output. `-q` leaves only
  errors.
- Nothing is asked when there's no terminal. A page is saved as it is, unless you give `--pick`.
- In a log, progress is a plain line at every 10%.
- Colours are off outside a terminal. `NO_COLOR` or `--color never` turns them off everywhere.

| Exit code | Meaning |
|---|---|
| 0 | done |
| 1 | something failed |
| 2 | the command was wrong |
| 130 | paused with Ctrl+C, or cancelled |

## All the options

`relay --help` shows this list too.

### Every download

| Option | What it does |
|---|---|
| `-i`, `--input-file FILE` | read links from a file; `-` is standard input |
| `-d`, `--dir FOLDER` | the folder to save into, made if it isn't there |
| `-o`, `--output NAME` | the name to save as |
| `--mirror LINK` | another copy of the same file (repeatable) |
| `--limit RATE` | speed limit in bytes per second, such as `2M` or `500K` |
| `-u`, `--user NAME:PASSWORD` | login for a site that asks for one |
| `--proxy URL` | `http://host:port`, `https://host:port` or `socks5://host:port`; `direct` uses none |
| `--checksum ALGO=HEX` | check the file against its `sha-256`, `sha-1` or `md5` hash |
| `-q`, `--quiet` | print errors only |

### Videos

| Option | What it does |
|---|---|
| `--quality Q` | `best`, `worst`, or up to a height, such as `720p` |
| `-a`, `--ask` | choose the quality and sound in a menu |
| `--list-formats` | list the qualities and sound tracks |
| `--format ID` | exactly this one from the list; `VIDEO+AUDIO` for both |
| `--audio-lang LANG` | sound in this language, such as `en` |
| `--ffmpeg PATH`, `--ytdlp PATH` | where these programs are, if not on your path |

### Web pages

| Option | What it does |
|---|---|
| `--list-page` | list the files on a page |
| `--pick WHICH` | download these: numbers, kinds or `all` |
| `--no-page` | save the page itself, without looking for files |
| `--follow N` | also look on the pages it links to, `N` links deep |
| `--whole-site` | with `--follow`: go anywhere on the site |
| `--ext EXT,...` | with `--follow`: files with these endings too |
| `--min-size SIZE` | with `--follow`: leave out smaller files |
| `--max-pages N` | with `--follow`: read at most this many pages (500) |
| `--ignore-robots` | with `--follow`: read pages that `robots.txt` closes to programs |

### Torrents

| Option | What it does |
|---|---|
| `--list-files` | list the torrent's files |
| `--files 1,3-5` | download only these |
| `--no-seed`, `--seed-ratio R`, `--seed` | don't share, share this many times its size, or share until Ctrl+C |
| `--up-limit RATE` | upload speed limit |
| `--port N` | port for incoming connections (any free one) |
| `--interface NAME` | use only this network interface |
| `--peer IP:PORT` | connect to this peer (repeatable) |
| `--max-peers N` | the most peers at once (200) |
| `--no-dht`, `--no-upnp` | don't look for peers in the DHT; don't ask the router to open the port |

### Fine tuning

| Option | What it does |
|---|---|
| `-c`, `--connections N` | connections to each server, or `auto` (the default) to find the best number |
| `--max-per-server N` | with `auto`: the most to one server (32); over 16 only where each one adds speed |
| `--max-connections N` | the most in all (32) |
| `-t`, `--timeout SECONDS` | the longest wait for data before a connection is tried again (30) |
| `-m`, `--metalink FILE` | read mirrors and hashes from this Metalink, whatever its name |
| `--no-discover` | don't use mirrors the server lists |
| `-v`, `--verbose` | show what the connections do: opened, refused, failed, and how their number is found |
| `--color WHEN` | `auto`, `always` or `never` |
