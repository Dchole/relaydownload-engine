# How it works

What the engine does between a link and a finished file. For using it, see the
[README](../README.md).

- [Before the download](#before-the-download)
- [Connections](#connections)
- [Mirrors](#mirrors)
- [Checksums](#checksums)
- [Playing while downloading](#playing-while-downloading)
- [Pausing and resuming](#pausing-and-resuming)
- [When the network fails](#when-the-network-fails)
- [When a link expires](#when-a-link-expires)
- [Security](#security)

## Before the download

The engine asks for the first byte of the file. The answer gives the file's size and name, and
shows whether the server can send parts of it. A name is made safe for Windows, macOS and Linux
before it's used.

If the server can't send parts, the file comes over one connection, and a paused download starts
over.

## Connections

The file is split into parts, one for each connection. Each connection writes straight into its
place in the `.part` file. When one finishes, it takes over some of the part that would finish last,
divided by how fast the two are. The other connection keeps going until the server accepts the new
request, so nothing is lost if it's refused. From a connection that is stuck or crawls it takes
everything, so the end isn't held up by one slow connection.

The first connections ask for all the missing data after their place, and stop where another one
started. If the server refuses the others, they carry on without a new request. Files under 1 MiB
are asked for part by part, because stopping early wastes some data.

Connections use HTTP/1.1, also where a server offers HTTP/2. HTTP/2 would carry all parts over a
single connection, and then a limit on that connection's speed would slow down the whole file.

Each server starts with 4 connections, then gets 8 and 16 as soon as it has accepted the ones
before. The number is then tuned while downloading:

- It doubles while that makes the download at least 15% faster.
- It drops when fewer connections are just as fast, but not below 4.
- It's tried upwards again every 10 seconds.
- It goes above 16, up to 32, only where the speed grew almost in proportion until there. Such a
  server limits the speed of each connection, so more of them help. Elsewhere they wouldn't, and
  many at once can get an address blocked.

Some servers limit connections or requests:

- **HTTP 503** ("busy"): the server gets no more connections than it has accepted at once.
- **HTTP 429** ("too many requests"): the same at first, and new requests are spaced out, from a
  quarter of a second to 16 seconds apart: some servers count requests, and block an address that
  keeps asking. Meanwhile the connections it accepted run on into the parts that are left. Three
  seconds later one more connection is tried. If it's accepted, more follow. If it's refused, that
  number is the server's limit, and Relay doesn't ask again. A server that takes only one or two
  gets a few more tries, further and further apart.
- **New connections aren't answered:** after three in a row, no more are opened for a while.
- **The server goes silent altogether:** one connection keeps trying. When the server answers again,
  the number starts from 4, and stays at 8 or less. If the silence began right after more
  connections were opened, that is remembered as the server's limit.

Relay remembers the limits it finds, so that later downloads don't run into them:

- The next download from that server starts with that many connections and isn't refused.
- If the server limits requests too, each connection makes just one: running parts aren't divided.
- Downloads from one server at the same time share its connections. When all are taken, the next
  download waits for one.
- A limit is trusted for a day, and for a week once it was found again. After that Relay finds out
  anew.
- The list has only the server's name, its limit and when it was found. It's the file `servers.json`
  in the data folder, never leaves the computer, and can be deleted at any time.

The first download from a server can still be refused. A fixed number of connections (`-c 8`) is
used as given.

A connection that receives nothing for 5 seconds while others do is replaced (10 seconds when
nothing arrives at all). That time doubles with each try, up to the timeout you set.

By default a server gets at most 32 connections, and so does a download over all its servers.

## Mirrors

Sources of one file come from:

- the links you give,
- a Metalink file (versions 3 and 4),
- the server itself, which can list mirrors, a Metalink and the file's hash in its answer
  (`Link`, `Digest` and `Repr-Digest` headers).

Each is checked before it's used. The first one that can send parts of the file is the reference.
The others must have the same size, and the same bytes at the start, middle and end.

During the download, a source is dropped when it fails three times in a row while others still
work, or when three damaged pieces came from it. Its connections move to the others.

## Checksums

- **A hash of the whole file** is checked at the end.
- **Hashes of its pieces**, from a Metalink, are checked as each piece arrives. A damaged piece is
  fetched again on its own, from another source if there is one.
- **Torrents** have a hash for every piece.

## Playing while downloading

A video or sound can be played before it's complete. The player opens an address on this computer,
and Relay sends what has arrived and holds back the rest until it's there.

What the player waits for is fetched before anything else: the connection working furthest from
that place moves there, and more follow while the player still waits. This opens no extra
connections, so the download as a whole takes as long as before. Skipping ahead works the same way.
In a torrent, the pieces the player needs are asked for first.

Three kinds of files can only be played from the beginning: those from a server that can't send
parts, HLS and DASH streams, and videos from sites. Where the sound of such a video is a track of
its own, only the picture plays.

The address has a random part that nobody can guess, and only programs on this computer can reach
it.

## Pausing and resuming

Two files are kept beside the download until it's finished:

| File | What's in it |
|---|---|
| `name.part` | the data so far |
| `name.dmstate` | which parts are done |

On resuming, the file's size and version tag are compared with the server's. If they have changed,
the download starts over.

## When the disk is too small

A download starts only if the rest of the file fits on the disk, together with what other running
downloads of the same program still have to write there. Otherwise it fails at once, and says how
much is needed and how much is free. For video streams the size isn't known beforehand.

## When the network fails

A connection that drops, times out or meets a busy server (HTTP 5xx, 408 or 429) tries again
after 0.2, 2, 4 and 8 seconds, then every 10 seconds. One connection never fails the download: if
the others still work, its part goes back to them.

When nothing arrives at all, the download waits up to 5 minutes for the network
(`Options::patience`), then fails. Errors that waiting can't fix, such as a missing file or a full
disk, fail it at once.

The download list (`relay-manager`) then tries again by itself, after 1, 5 and 15 minutes.

## When the list is damaged

The list and the settings (`relay-manager`) are written to a new file that then replaces the old
one. A second copy of each is made at most once a minute. If a power cut or a failing disk damages
the first, the copy takes its place, and `Manager::damaged` tells. The damaged file is kept, with
`.bad` after its name.

## When a link expires

Many links work only for a while. A link has expired when the server refuses it (HTTP 401, 403,
404 or 410), or when it leads to another file or to a web page.

The download list looks for a new link on the page the download came from. If the new link leads
to the same file, the download goes on where it stopped. If there's none, it keeps its progress
and waits for you to give it one (`Manager::use_new_link`).

## Security

- **HTTPS** uses [rustls](https://github.com/rustls/rustls), with post-quantum key exchange
  (X25519MLKEM768) for servers that offer it. The `ring` build doesn't have that.
- **Passwords and cookies** are left out of messages and logs. Each cookie is sent only to the
  site it belongs to, also after a redirect.
- **Names from outside** can't lead out of the download folder. A torrent with a file name that
  tries to is refused.
