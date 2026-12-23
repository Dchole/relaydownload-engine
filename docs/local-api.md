# The app's local API

While it runs, the Relay desktop app listens for other programs on the same computer. The
[browser extension's helper and the `relay` command](command-line.md#the-relay-app-from-the-terminal)
use this API, and so can your program. The protocol and a client are in
[`relay-ipc`](../crates/ipc).

## Connecting

| System | Where |
|---|---|
| Windows | the named pipe `\\.\pipe\Relay-<user>-<id>` |
| macOS, Linux | the socket `relay.sock` in the app's data folder |

Only the same user can open it. `Endpoint::for_data_dir` in `relay-ipc` gives the address.

Each request is one line of JSON, and so is each answer. A connection can send several.

```text
→ {"cmd":"ping"}
← {"ok":true,"version":"0.1.0","pid":4111}
→ {"cmd":"add","sources":["https://example.com/a.iso"],"dir":"/home/me/ISOs"}
← {"ok":true,"id":12}
→ {"cmd":"pause","id":999}
← {"ok":false,"error":"no download 999"}
```

To try it, send one request with the example program:

```bash
cargo run -p relay-ipc --example relayctl -- '{"cmd":"list"}'
```

## Requests

| `cmd` | With | What it does |
|---|---|---|
| `ping` | | answers with the app's `version` and `pid` |
| `show` | | brings the window to the front |
| `add` | `sources`, and [more](#adding-a-download) | adds a download, and answers with its `id` |
| `formats` | `sources` | [what a video offers](#choosing-a-videos-quality) |
| `grab` | `sources` | opens the site grabber, starting from this page |
| `list` | | the downloads, newest first, in [`jobs`](#downloads-in-the-list) |
| `pause`, `resume` | `id` | pauses or resumes a download |
| `remove` | `id`, `delete_files` | removes a download, and its files if `delete_files` is `true` |
| `queues` | | the queues, the main one first |
| `move` | `id`, `queue` | puts a download in a queue |
| `start_queue` | `queue` | queues its paused and failed downloads again |
| `stop_queue` | `queue` | pauses all its downloads |
| `quit` | | quits the app |

A `queue` is given by its name. The main one is `Main queue`.

## Adding a download

Only `sources` is needed. Several sources are mirrors of one file, unless `separate` is `true`.

| Field | Meaning |
|---|---|
| `dir` | the folder to save into |
| `name` | the name to save as |
| `paused` | `true` adds it without starting it |
| `queue` | the queue to put it in |
| `separate` | `true` makes each source a download of its own; the answer has `ids` |
| `ask` | `true` opens the app's Add window instead |
| `referrer`, `user_agent` | what the browser would send |
| `image` | a picture's address, shown with the download |
| `cookies` | a list of `{name, value, domain, host_only, path, secure}` |

For a video, set `stream` to `true` for an HLS or DASH stream, or `site` to `true` for a page that
yt-dlp reads. Then choose with:

| Field | Meaning |
|---|---|
| `quality` | `best`, `worst`, or up to a height, such as `720p` |
| `language` | the sound's language, such as `en-US` |
| `sound_only` | `true` for just the sound |
| `video`, `audio` | exactly these, by the ids `formats` gave |

## Choosing a video's quality

`formats` answers with the video's `title`, `site`, `duration` and `image`, with `from_site` (whether
yt-dlp read it), and with `options`. Each option has a `label`, and the `video` and `audio` ids to
give to `add`. It can take a while, because the site is asked.

## Downloads in the list

| Field | Meaning |
|---|---|
| `id` | its number |
| `name`, `path` | the file's name, and where it is |
| `status` | `queued`, `starting`, `downloading`, `seeding`, `paused`, `completed` or `failed` |
| `size`, `downloaded` | in bytes; `size` is left out until it's known |
| `speed` | in bytes per second |
| `error` | what went wrong last |
| `queue` | its queue, when it isn't the main one |

A queue in `queues` has a `name`, `max_active` (downloads at once), `speed_limit` and `hours` when
it has its own, and how many of its downloads are `running` and `waiting`.
