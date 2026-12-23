# Relay engine

A fast download engine in Rust, and `relay`, a command line built on it.

It downloads files over many connections at once, from one server or several mirrors, along with
videos and torrents. It picks up where it stopped after a pause, a crash or a lost connection.

```text
$ relay https://a.example/ubuntu.iso --mirror https://b.example/ubuntu.iso
Downloading ubuntu.iso (8.0 MiB) from 2 mirrors
  ✓ https://a.example/ubuntu.iso
  ✓ https://b.example/ubuntu.iso
ubuntu.iso  █████████████░░░░░░░░░░░░    53%  4.3 / 8.0 MiB    5.7 MiB/s  1s left       2 mirrors
✓ Done: ubuntu.iso, 8.0 MiB in 1.2s (6.8 MiB/s)
       4.0 MiB  a.example  up to 16 connections
       4.0 MiB  b.example  up to 16 connections
```

## What it does

- **Files:** splits a file over up to 16 connections to a server and finds the number that works
  best while it downloads.
- **Mirrors:** takes parts of one file from several servers at once, and drops a server that
  fails or sends damaged data.
- **Pause and resume:** goes on after Ctrl+C, a restart or a network outage, if the server allows
  it.
- **Checksums:** checks files against SHA-256, SHA-1 or MD5, and fetches only the damaged pieces
  again when a Metalink gives their hashes.
- **Torrents:** magnet links and `.torrent` files, from other people and from web servers (web
  seeds), with a choice of files, sharing and limits.
- **Videos:** HLS and DASH streams, and sites such as YouTube through
  [yt-dlp](https://github.com/yt-dlp/yt-dlp), with a choice of quality and sound.
- **Web pages:** finds the files on a page, or on a whole section of a site.
- **Queues:** a saved download list with schedules, speed limits and named queues.

## Install

Relay runs on Windows, macOS and Linux. On each you need [Rust](https://rustup.rs) and a C compiler:

| System | Getting a C compiler |
|---|---|
| Windows | say yes when the Rust installer offers to install Visual Studio's build tools |
| macOS | `xcode-select --install` |
| Debian, Ubuntu | `sudo apt install build-essential` |
| Fedora | `sudo dnf install gcc` |
| Arch | `sudo pacman -S base-devel` |

Then:

```bash
cargo install --locked --git https://github.com/Dchole/relaydownload-engine relay-cli
```

This puts `relay` on your path. The first build takes a few minutes.

Two programs are optional, and used when they're on your path:

| Program | For |
|---|---|
| [yt-dlp](https://github.com/yt-dlp/yt-dlp) (YouTube also needs [Deno](https://deno.com)) | videos on sites' pages |
| [ffmpeg](https://ffmpeg.org) | joining sound and video in the formats Relay can't join itself |

## Use it from the terminal

```bash
# a file
relay https://example.com/file.zip

# several files, into a folder
relay -d ~/Downloads https://example.com/one.zip https://example.com/two.zip

# every link in a text file
relay -i links.txt

# a file that two servers have
relay https://a.example/file.iso --mirror https://b.example/file.iso

# a video, up to 720p
relay --quality 720p "https://www.youtube.com/watch?v=..."

# a torrent, without sharing it afterwards
relay --no-seed "magnet:?xt=urn:btih:..."
```

Press **Ctrl+C** to pause, and run the same command again to go on.

The options used most:

| Option | What it does |
|---|---|
| `-d FOLDER` | the folder to save into |
| `-o NAME` | the name to save as |
| `-i FILE` | read links from a file, one on each line |
| `--limit 2M` | limit the speed, in bytes per second |
| `--checksum sha-256=...` | check the file against its hash |
| `--quality 720p` | a video's quality |
| `--ask` | choose a video's quality in a menu |
| `-u NAME:PASSWORD` | log in to a site that asks for it |
| `--proxy URL` | use an HTTP or SOCKS5 proxy |

`relay --help` lists them all, and the [command line guide](docs/command-line.md) explains them,
with web pages, videos and torrents.

## Use it in your program

### Rust

Add the engine to your `Cargo.toml`:

```toml
[dependencies]
relay-engine = { git = "https://github.com/Dchole/relaydownload-engine" }
tokio = { version = "1", features = ["full"] }
tokio-util = "0.7"
```

Then download a file:

```rust
use relay_engine::{build_client, download, plan, Options, Outcome, Progress, Request};
use std::{path::Path, time::Duration};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> relay_engine::Result<()> {
    let timeout = Duration::from_secs(30);
    let client = build_client(timeout)?;

    // Ask the server about the file: its name, size, mirrors and checksums.
    let request = Request {
        urls: vec!["https://example.com/file.zip".into()],
        metalink: None,
        checksum: None,
        discover: true,
        timeout,
    };
    let plan = plan(&client, &request).await?;

    let pause = CancellationToken::new(); // pause.cancel() pauses the download
    let (progress, _updates) = watch::channel(Progress::default());
    let out = Path::new(&plan.name);

    match download(&client, &plan.target, out, &Options::default(), pause, progress).await? {
        Outcome::Completed(done) => println!("Saved {}", done.path.display()),
        Outcome::Paused { .. } => println!("Paused. Run it again to go on."),
    }
    Ok(())
}
```

For a list of downloads with a queue, use `relay-manager`. The [library guide](docs/library.md)
covers both, with torrents, videos and web pages.

### Other languages

The engine is a Rust library, and there are no packages for other languages yet. From those, run the
[`relay` command](#install): it exits with 0 once the file is saved, and `-q` prints errors only.

<details>
<summary><b>Node.js</b></summary>

```js
import { execFile } from "node:child_process";
import { promisify } from "node:util";

const run = promisify(execFile);

try {
  await run("relay", ["-q", "-d", "downloads", "https://example.com/file.zip"]);
  console.log("Saved");
} catch (e) {
  console.error(e.stderr || e.message);
}
```

</details>

<details>
<summary><b>Python</b></summary>

```python
import subprocess

result = subprocess.run(
    ["relay", "-q", "-d", "downloads", "https://example.com/file.zip"],
    stderr=subprocess.PIPE,
    text=True,
)
print("Saved" if result.returncode == 0 else result.stderr)
```

</details>

<details>
<summary><b>Go</b></summary>

```go
package main

import (
	"fmt"
	"os/exec"
)

func main() {
	cmd := exec.Command("relay", "-q", "-d", "downloads", "https://example.com/file.zip")
	if out, err := cmd.CombinedOutput(); err != nil {
		fmt.Println(err, string(out))
		return
	}
	fmt.Println("Saved")
}
```

</details>

<details>
<summary><b>Java</b></summary>

```java
public class Download {
    public static void main(String[] args) throws Exception {
        Process relay = new ProcessBuilder(
                "relay", "-q", "-d", "downloads", "https://example.com/file.zip")
                .inheritIO()
                .start();
        System.out.println(relay.waitFor() == 0 ? "Saved" : "Failed");
    }
}
```

</details>

<details>
<summary><b>PHP</b></summary>

```php
<?php
$url = "https://example.com/file.zip";
exec("relay -q -d downloads " . escapeshellarg($url) . " 2>&1", $output, $code);
echo $code === 0 ? "Saved\n" : implode("\n", $output) . "\n";
```

</details>

<details>
<summary><b>Ruby</b></summary>

```ruby
require "open3"

output, status = Open3.capture2e(
  "relay", "-q", "-d", "downloads", "https://example.com/file.zip"
)
puts status.success? ? "Saved" : output
```

</details>

To add downloads to the Relay desktop app's list and follow them from there, use its
[local API](docs/local-api.md).

## The crates

| Crate | What it is |
|---|---|
| [`relay-engine`](crates/engine) | downloads one thing: a file, a video or a torrent |
| [`relay-manager`](crates/manager) | the download list: queues, schedules, retries and settings |
| [`relay-ipc`](crates/ipc) | talks to the running Relay app |
| [`relay-cli`](crates/cli) | the `relay` command |

## Good to know

- **Platforms:** it's tested on Linux and built for Windows from there. The code supports macOS,
  but it hasn't been fully tested on one yet.
- **Unfinished downloads** are kept beside the file as `.part` and `.dmstate`. Leave both there to
  resume.
- **Existing files** are kept. A different file with the same name is saved as `name (2)`. Only a
  name you give with `-o` replaces a file.
- **Torrents** show your IP address to other peers, and only a SOCKS5 proxy covers them. They keep
  sharing after the download until as much is uploaded as was downloaded, unless you add
  `--no-seed`.
- **Not supported:** FTP, and videos protected with DRM.
- **If the build fails on `aws-lc`**, the library used for HTTPS, build with `ring` instead. That
  build has no torrents:

  ```bash
  cargo install --locked --git https://github.com/Dchole/relaydownload-engine relay-cli --no-default-features --features ring
  ```

## More

- [Command line guide](docs/command-line.md): every option, with examples
- [Library guide](docs/library.md): the engine and the download list in your own program
- [How it works](docs/how-it-works.md): connections, mirrors, retries and resuming
- [The app's local API](docs/local-api.md): control the Relay app from another program

## Contributing

```bash
git clone https://github.com/Dchole/relaydownload-engine
cd relaydownload-engine
./scripts/check.sh
```

`check.sh` runs the formatter, the linter, the tests and a release build. The tests need no
internet connection.

## The Relay app

Relay is also a desktop app built on this engine, with a browser extension. The app is a separate,
paid product; everything in this repository is free and open source.

If the engine is useful to you, you can [support its development](https://buymeacoffee.com/dchole).

## License

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), whichever you prefer. Contributions are
accepted under the same terms.
