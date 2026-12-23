//! `relay add`, `list`, `pause` and `resume`: the Relay app's download list
//! from the terminal, over the app's local API (relay-ipc).

use crate::ui::{self, paint, BAD, BOLD, DIM, GOOD};
use crate::{links, page};
use relay_ipc::{AddLinks, Client, Endpoint, JobInfo, Request, Response};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Finished downloads `relay list` shows, newest first, without --all.
const FINISHED_SHOWN: usize = 10;

#[derive(clap::Subcommand, Clone)]
pub enum Command {
    /// Add downloads to the Relay app's list (starting the app if needed)
    Add(Add),
    /// Show the Relay app's downloads
    List(List),
    /// Pause downloads in the Relay app
    #[command(override_usage = "relay pause NUMBER...\n       relay pause --all")]
    Pause(Which),
    /// Resume downloads in the Relay app
    #[command(override_usage = "relay resume NUMBER...\n       relay resume --all")]
    Resume(Which),
}

#[derive(clap::Args, Clone)]
pub struct Add {
    /// Links to download, each a file of its own
    #[arg(value_name = "LINK", required_unless_present = "input_file")]
    links: Vec<String>,
    /// Read links from a file, one on each line (-: standard input)
    #[arg(short, long, value_name = "FILE")]
    input_file: Option<PathBuf>,
    /// Another copy of the same file, to download from both (repeatable)
    #[arg(long, value_name = "LINK")]
    mirror: Vec<String>,
    /// Folder to save into (default: the one the app would choose)
    #[arg(short, long, value_name = "FOLDER", value_parser = links::folder)]
    dir: Option<PathBuf>,
    /// File name to save as
    #[arg(short, long, value_name = "NAME")]
    output: Option<String>,
    /// Queue to put them in, by name
    #[arg(long, value_name = "NAME")]
    queue: Option<String>,
    /// A video's quality: best, worst, or up to a height, e.g. 720p
    #[arg(long, value_name = "Q")]
    quality: Option<String>,
    /// Add without starting them
    #[arg(long)]
    paused: bool,
    /// Open the app's Add window with the links, to choose there
    #[arg(short, long, conflicts_with_all = ["quality", "paused"])]
    ask: bool,
}

#[derive(clap::Args, Clone)]
pub struct List {
    /// Also show every finished download, not just the latest
    #[arg(short, long)]
    all: bool,
    /// Print them all as JSON, for scripts
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args, Clone)]
pub struct Which {
    /// Their numbers, as relay list shows them
    #[arg(
        value_name = "NUMBER",
        required_unless_present = "all",
        conflicts_with = "all"
    )]
    ids: Vec<u64>,
    /// All of them
    #[arg(short, long)]
    all: bool,
}

pub async fn run(command: Command) -> anyhow::Result<ExitCode> {
    match command {
        Command::Add(a) => add(a).await,
        Command::List(l) => list(l).await,
        Command::Pause(w) => change(w, true).await,
        Command::Resume(w) => change(w, false).await,
    }
}

/// The running app, or `None` when it isn't running.
async fn running() -> anyhow::Result<Option<Client>> {
    Ok(Client::connect(&endpoint()?).await.ok())
}

fn endpoint() -> anyhow::Result<Endpoint> {
    let dir =
        relay_ipc::data_dir().ok_or_else(|| anyhow::anyhow!("this user has no data folder"))?;
    Ok(Endpoint::for_data_dir(&dir))
}

/// The app, started if it isn't running.
async fn started(otherwise: &str) -> anyhow::Result<Client> {
    if let Some(client) = running().await? {
        return Ok(client);
    }
    if relay_ipc::find_app().is_none() {
        anyhow::bail!("the Relay app isn't on this computer.{otherwise}");
    }
    ui::note(paint(DIM, "Starting Relay…"));
    relay_ipc::start_app(&endpoint()?, true)
        .await
        .map_err(anyhow::Error::msg)
}

async fn send(client: &mut Client, request: &Request) -> anyhow::Result<Response> {
    let answer = client
        .send(request)
        .await
        .map_err(|e| anyhow::anyhow!("Relay didn't answer: {e}"))?;
    if answer.ok {
        Ok(answer)
    } else {
        let why = answer.error.unwrap_or_else(|| "it didn't say why".into());
        Err(anyhow::Error::msg(why))
    }
}

async fn jobs(client: &mut Client) -> anyhow::Result<Vec<JobInfo>> {
    let answer = send(client, &Request::List).await?;
    Ok(answer.jobs.unwrap_or_default())
}

async fn add(args: Add) -> anyhow::Result<ExitCode> {
    let mut given = args.links;
    if let Some(file) = &args.input_file {
        given.extend(links::read_list(file)?);
    }
    let link = |l: &String| {
        links::check(l)
            .map(|l| from_anywhere(&l))
            .map_err(anyhow::Error::msg)
    };
    let given: Vec<String> = given.iter().map(link).collect::<Result<_, _>>()?;
    let mirrors: Vec<String> = args.mirror.iter().map(link).collect::<Result<_, _>>()?;
    if given.len() > 1 {
        if args.output.is_some() {
            anyhow::bail!("-o names one file, and there are several links: use -d for the folder");
        }
        if !mirrors.is_empty() {
            anyhow::bail!("--mirror is another copy of one file, and there are several links");
        }
    }
    if let Some(name) = &args.output {
        if name.contains(['/', '\\']) {
            anyhow::bail!("-o is the file's name; give the folder with -d");
        }
    }
    if let Some(q) = &args.quality {
        q.parse::<relay_engine::Quality>()
            .map_err(anyhow::Error::msg)?;
    }
    let dir = args.dir.as_deref().map(std::path::absolute).transpose()?;

    // One request for each link, as each is a download of its own; the Add
    // window takes them all at once.
    let base = AddLinks {
        dir,
        paused: args.paused,
        queue: args.queue,
        ask: args.ask,
        name: args.output,
        quality: args.quality,
        ..AddLinks::default()
    };
    let several = given.len() > 1;
    let groups: Vec<Vec<String>> = if args.ask {
        vec![given.into_iter().chain(mirrors).collect()]
    } else {
        given
            .into_iter()
            .map(|l| [vec![l], mirrors.clone()].concat())
            .collect()
    };
    let requests = groups
        .into_iter()
        .map(|sources| {
            let mut add = AddLinks {
                separate: args.ask && several,
                ..base.clone()
            };
            if add.quality.is_some() {
                let link = &sources[0];
                add.stream = relay_engine::is_stream_url(link)
                    || relay_engine::unsupported_site(link).is_some();
                if !add.stream && !page::may_be_page(link) {
                    anyhow::bail!("--quality is for videos, and {link} is a file");
                }
                // A page: yt-dlp finds its video.
                add.site = !add.stream;
            }
            add.sources = sources;
            Ok(add)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let mut client =
        started(" To download here in the terminal instead, leave out \"add\": relay LINK").await?;
    if args.ask {
        if let Some(pid) = send(&mut client, &Request::Ping).await?.pid {
            relay_ipc::allow_foreground(pid);
        }
    }
    let mut added = Vec::new();
    let mut failed = false;
    for add in requests {
        let label = links::label(&add.sources[0]);
        match send(&mut client, &Request::Add(add)).await {
            Ok(answer) => added.extend(answer.id),
            Err(e) if !several => return Err(e),
            Err(e) => {
                failed = true;
                anstream::eprintln!("{} {label}: {e}", paint(BAD, "error:"));
            }
        }
    }
    if args.ask {
        ui::note("Choose in Relay's window.");
        return Ok(ExitCode::SUCCESS);
    }
    let jobs = jobs(&mut client).await?;
    for id in added {
        let job = jobs.iter().find(|j| j.id == id);
        let name = job.map_or("the download", |j| j.name.as_str());
        let queue = job
            .and_then(|j| j.queue.as_ref())
            .map(|q| format!(" to {q}"))
            .unwrap_or_default();
        anstream::println!(
            "{} Added{queue}: {}  {}",
            ui::ok_mark(),
            paint(BOLD, name),
            paint(DIM, format!("number {id}"))
        );
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// A local file's full path, as the app runs in another folder.
fn from_anywhere(link: &str) -> String {
    let path = Path::new(link);
    if !link.contains("://") && path.is_file() {
        if let Ok(full) = std::path::absolute(path) {
            return full.to_string_lossy().into_owned();
        }
    }
    link.to_owned()
}

async fn list(args: List) -> anyhow::Result<ExitCode> {
    let Some(mut client) = running().await? else {
        if args.json {
            anyhow::bail!("Relay isn't running");
        }
        ui::note("Relay isn't running, so nothing is downloading. relay add LINK starts it.");
        return Ok(ExitCode::FAILURE);
    };
    let jobs = jobs(&mut client).await?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&jobs)?);
        return Ok(ExitCode::SUCCESS);
    }
    if jobs.is_empty() {
        ui::note("No downloads yet. Add one with relay add LINK");
        return Ok(ExitCode::SUCCESS);
    }
    let width = if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        ui::width()
    } else {
        usize::MAX
    };
    let mut finished = 0;
    for j in &jobs {
        if j.status == "completed" {
            finished += 1;
            if finished > FINISHED_SHOWN && !args.all {
                continue;
            }
        }
        for line in lines(j, width) {
            anstream::println!("{line}");
        }
    }
    if finished > FINISHED_SHOWN && !args.all {
        let more = finished - FINISHED_SHOWN;
        ui::note(paint(
            DIM,
            format!("{more} more finished (relay list --all)"),
        ));
    }
    Ok(ExitCode::SUCCESS)
}

/// A download's line, and one below it for what's wrong.
fn lines(j: &JobInfo, width: usize) -> Vec<String> {
    let look = ui::Look::stdout();
    let status = format!("{:<11}", j.status);
    let status = match j.status.as_str() {
        "completed" | "seeding" => paint(GOOD, status),
        "failed" => paint(BAD, status),
        _ => status,
    };
    let (part, size) = match j.size {
        Some(total) if total > 0 && j.status != "completed" => {
            let pct = (j.downloaded as f64 / total as f64 * 100.0).floor();
            (format!("{pct:.0}%"), ui::size(total))
        }
        Some(total) => (String::new(), ui::size(total)),
        None => (String::new(), String::new()),
    };
    let speed = if j.speed > 0.0 {
        ui::speed(j.speed)
    } else {
        String::new()
    };
    let before = format!("{}  {status} {part:>4} {size:>10} {speed:>12}  ", {
        paint(BOLD, format!("{:>4}", j.id))
    });
    let room = width.saturating_sub(ui::visible_width(&before)).max(12);
    let queue = j.queue.as_ref().map(|q| format!("  ({q})"));
    let name = ui::shorten(&(j.name.clone() + &queue.unwrap_or_default()), room, look);
    let mut lines = vec![format!("{before}{name}")];
    if let Some(e) = j.error.as_ref().filter(|_| j.status != "completed") {
        let e = ui::shorten(e, width.saturating_sub(6).max(12), look);
        lines.push(format!("      {}", paint(DIM, e)));
    }
    lines
}

/// `relay pause` and `relay resume`.
async fn change(which: Which, pause: bool) -> anyhow::Result<ExitCode> {
    let mut client = if pause {
        match running().await? {
            Some(client) => client,
            None => {
                ui::note("Relay isn't running, so nothing is downloading.");
                return Ok(ExitCode::FAILURE);
            }
        }
    } else {
        started("").await?
    };
    let jobs = jobs(&mut client).await?;
    let ids = if which.all {
        let ids = jobs.iter().filter(|j| can_change(j, pause)).map(|j| j.id);
        let ids: Vec<u64> = ids.collect();
        if ids.is_empty() {
            ui::note(if pause {
                "Nothing is downloading."
            } else {
                "Nothing is paused."
            });
            return Ok(ExitCode::SUCCESS);
        }
        ids
    } else {
        which.ids
    };
    let mut code = ExitCode::SUCCESS;
    for id in ids {
        let Some(job) = jobs.iter().find(|j| j.id == id) else {
            anstream::eprintln!(
                "{} there's no download number {id} (relay list shows them)",
                paint(BAD, "error:")
            );
            code = ExitCode::FAILURE;
            continue;
        };
        let name = paint(BOLD, &job.name);
        if !can_change(job, pause) {
            anstream::println!("  {name} is {} already", state(&job.status));
            continue;
        }
        let request = if pause {
            Request::Pause { id }
        } else {
            Request::Resume { id }
        };
        match send(&mut client, &request).await {
            Ok(_) => {
                let what = if pause { "Paused" } else { "Resumed" };
                anstream::println!("{} {what}: {name}", ui::ok_mark());
            }
            Err(e) => {
                anstream::eprintln!("{} {}: {e}", paint(BAD, "error:"), job.name);
                code = ExitCode::FAILURE;
            }
        }
    }
    Ok(code)
}

/// Is there anything to pause, or to resume?
fn can_change(j: &JobInfo, pause: bool) -> bool {
    match j.status.as_str() {
        "completed" => false,
        "paused" | "failed" => !pause,
        _ => pause,
    }
}

/// "completed" → "finished": the state in a sentence.
fn state(status: &str) -> &str {
    match status {
        "completed" => "finished",
        "failed" => "stopped",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(status: &str) -> JobInfo {
        JobInfo {
            id: 7,
            name: "a-rather-long-name-for-a-file.iso".into(),
            status: status.into(),
            size: Some(2048),
            downloaded: 1024,
            speed: 0.0,
            path: None,
            error: None,
            queue: None,
        }
    }

    #[test]
    fn a_line_for_each_download() {
        let mut j = job("downloading");
        j.speed = 1024.0;
        let line = anstream::adapter::strip_str(&lines(&j, 60)[0]).to_string();
        assert!(line.starts_with("   7  downloading  50%"), "{line}");
        assert!(ui::visible_width(&line) <= 60, "{line}");
        j.error = Some("the server is too busy".into());
        assert_eq!(lines(&j, 80).len(), 2);
    }

    #[test]
    fn what_can_be_paused_and_resumed() {
        assert!(can_change(&job("downloading"), true));
        assert!(can_change(&job("queued"), true));
        assert!(!can_change(&job("paused"), true));
        assert!(can_change(&job("paused"), false));
        assert!(can_change(&job("failed"), false));
        assert!(!can_change(&job("completed"), false));
        assert!(!can_change(&job("completed"), true));
    }
}
