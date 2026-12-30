# Library guide

Two crates do the work:

- **`relay-engine`** downloads one thing and tells you how it's going. You keep track of the rest.
- **`relay-manager`** keeps a list of downloads for you: it queues them, saves them between runs and
  tries failed ones again. The Relay app is built on it.

```toml
[dependencies]
relay-engine = { git = "https://github.com/Dchole/relaydownload-engine" }
relay-manager = { git = "https://github.com/Dchole/relaydownload-engine" }
tokio = { version = "1", features = ["full"] }
tokio-util = "0.7"
```

The full reference is in the code's documentation. From a copy of this repository, open it with:

```bash
cargo doc --no-deps --open
```

## The engine

### A file

There are three steps: build a client, `plan` the download, then `download` it.
[`download.rs`](../crates/engine/examples/download.rs) is a whole program that does it with progress,
and with Ctrl+C to pause:

```bash
cargo run --release -p relay-engine --example download -- https://example.com/file.zip
```

- **`plan`** asks the server about the file, checks the mirrors, and gives a `Target` and a safe
  name. Several `urls` in the `Request` are mirrors of one file.
- **`download`** returns `Outcome::Completed`, or `Outcome::Paused` after you cancel its token. Call
  it again with the same path to go on.
- **`Progress`** comes through a `tokio::sync::watch` channel: bytes, connections, each source, and
  `retrying` when it's waiting for the network.

`Options` has the settings. The ones you may want to change:

| Field | Default | What it does |
|---|---|---|
| `connections` | 16 | connections each server gets first, opened 4, then 8, then 16 |
| `auto_connections` | `true` | find the best number while downloading |
| `max_per_source`, `max_connections` | 16, 32 | the most to one server, and in all |
| `limit` | none | an `Arc<SpeedLimit>`; downloads that share one share its speed |
| `patience` | 5 minutes | how long to wait for the network before failing |
| `servers` | none | an `Arc<ServerLimits>`: remembers how many connections servers take, and shares them between downloads |
| `events` | none | where to send news, such as a dropped mirror or a refused connection |

With `servers`, call `ServerLimits::make_room` before `plan`, and drop what it returns right before
`download`: the question about the file needs a connection too. `ServerLimits::open` keeps the limits
in a file, `ServerLimits::in_memory` only while the program runs.

### Proxies, logins and browsers

`build_client_with` takes `ClientOptions`: a `proxy` (`http://`, `https://`, `socks5://`, or
`direct`), and a `BrowserContext` with a browser's cookies, referrer and user agent. For a site that
asks for a login, use `with_credentials` on the link.

### Everything else

| To | Use |
|---|---|
| look at a link without downloading it | `peek` |
| download a torrent | `download_torrent` |
| list a torrent's files first | `torrent_info` |
| read a video stream's qualities | `media_info` |
| read a video on a site's page, with yt-dlp | `media::site_info` |
| download a video | `download_media` |
| read a file while it downloads | `Early`, in `Options::early` |
| find the files on a web page | `inspect` |
| find the files on a whole site | `grab` |

### Errors

`Error::in_words` puts an error in plain words, naming the server. Two questions help decide what
to do next:

- `is_transient()`: trying again later can work.
- `is_link_dead()`: the link has stopped leading to the file, so a new one is needed.

## The download list

```rust
use relay_manager::{AddRequest, Manager};
use tokio::runtime::Handle;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manager = Manager::open("data".as_ref(), "downloads".into(), Handle::current())?;
    let id = manager.add(AddRequest {
        sources: vec!["https://example.com/file.zip".into()],
        ..AddRequest::default()
    })?;

    let mut changes = manager.subscribe();
    while let Some(job) = manager.job(id) {
        println!("{:?}: {} bytes", job.status, job.downloaded);
        if !job.status.is_running() && job.status != relay_manager::Status::Queued {
            break;
        }
        changes.changed().await?;
    }
    Ok(())
}
```

[`queue.rs`](../crates/manager/examples/queue.rs) is a whole program that downloads a list of links.

The list and its settings are saved in the data folder. Downloads that were running when the
program closed go on the next time it opens. The methods return at once, so you can call them from
a window's thread; the work runs on the Tokio runtime you give. `find_file` and `file_is_at` are the
exceptions: they read the disk, which can take a few seconds.

| To | Use |
|---|---|
| add a file, a torrent or a video | `add` |
| see the downloads | `jobs`, `job`, `subscribe` |
| control them | `pause`, `resume`, `remove`, `start_now` |
| change the settings | `settings`, `set_settings` |
| use named queues | `add_queue`, `move_to_queue`, `start_queue`, `stop_queue` |
| give an expired download a new link | `use_new_link` |
| play a video or sound that is still downloading | `play` |
| find a finished file that was moved or renamed | `find_file`, `file_is_at` |
| move finished files | `move_file` |
| find the files on a page or a site | `inspect`, `grab` |
| keep passwords out of the settings file | `open_with_vault` |
| fetch yt-dlp and Deno | `get_video_helpers` |
| add numbered links, such as `img[001-120].jpg` | `expand_batch` |

`Settings` has the number of downloads at once, the speed limit, the hours downloads may run, the
proxy, logins and torrent settings. By default files are sorted into folders by type, such as
`Compressed`: `sort_by_type` turns that off.

## Features

| Feature | Default | What it adds |
|---|---|---|
| `aws-lc` | yes | HTTPS with post-quantum key exchange |
| `torrent` | yes | torrents; needs `aws-lc` |
| `ring` | no | HTTPS for computers where `aws-lc` won't build |

To use `ring`, turn the default features off.
