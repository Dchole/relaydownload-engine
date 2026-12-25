//! Streaming video: HLS playlists and DASH manifests, and videos on sites'
//! pages through yt-dlp.

use crate::ui::{self, paint, Part, BOLD, DIM};
use crate::{stop_token, unless_stopped, Args};
use relay_engine::media::{
    find_ffmpeg, find_ytdlp, site_info, Joined, MediaStage, SiteOptions, Variant,
};
use relay_engine::reqwest::Client;
use relay_engine::{
    download_media, media_info, sanitize_filename, stream_name, MediaChoice, MediaInfo,
    MediaOptions, MediaOutcome, MediaProgress, Quality, SpeedLimit,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub async fn run(args: &Args, client: Client, url: &str, site: bool) -> anyhow::Result<ExitCode> {
    run_with(args, client, url, site, None).await
}

/// yt-dlp, from --ytdlp or found beside relay or on the PATH.
pub fn ytdlp(args: &Args) -> Option<PathBuf> {
    args.ytdlp.clone().or_else(|| find_ytdlp(None))
}

/// What yt-dlp makes of a page: its video's qualities, if it has one.
pub async fn site_video(args: &Args, ytdlp: PathBuf, url: &str) -> anyhow::Result<MediaInfo> {
    let opts = SiteOptions {
        ytdlp,
        ffmpeg: args.ffmpeg.clone().or_else(find_ffmpeg),
        browser: None,
        proxy: args.proxy.clone().filter(|p| p != "direct" && p != "none"),
        // yt-dlp finds Deno on the PATH itself.
        deno: None,
    };
    Ok(site_info(url, &opts).await?)
}

/// As `run`, with what the stream or page offers already read (`known`).
pub async fn run_with(
    args: &Args,
    client: Client,
    url: &str,
    site: bool,
    known: Option<MediaInfo>,
) -> anyhow::Result<ExitCode> {
    let quiet = args.quiet;
    let ffmpeg = args.ffmpeg.clone().or_else(find_ffmpeg);
    let proxy = args.proxy.clone().filter(|p| p != "direct" && p != "none");
    let ytdlp = if site {
        Some(ytdlp(args).ok_or_else(|| {
            anyhow::anyhow!(
                "videos on this site need yt-dlp: install it (https://github.com/yt-dlp/yt-dlp) \
                 or give its path with --ytdlp"
            )
        })?)
    } else {
        None
    };
    let info = match (known, &ytdlp) {
        (Some(info), _) => info,
        (None, Some(ytdlp)) => {
            if !quiet {
                ui::note(paint(DIM, "Asking yt-dlp what the page offers…"));
            }
            match unless_stopped(site_video(args, ytdlp.clone(), url)).await {
                Some(info) => info?,
                None => return Ok(ExitCode::from(130)),
            }
        }
        (None, None) => {
            if !quiet {
                ui::note(paint(DIM, "Reading the stream's playlist…"));
            }
            match unless_stopped(media_info(&client, url)).await {
                Some(info) => info?,
                None => return Ok(ExitCode::from(130)),
            }
        }
    };
    if args.list_formats {
        print_formats(&info);
        return Ok(ExitCode::SUCCESS);
    }
    if info.protected {
        anyhow::bail!("this video is protected with DRM and can't be downloaded");
    }
    let choice = if args.ask && args.format.is_none() {
        match ask(&info, args).await? {
            Some(choice) => choice,
            None => {
                ui::note("Nothing downloaded.");
                return Ok(ExitCode::from(130));
            }
        }
    } else {
        pick(&info, args)?
    };
    let name = match args.named()? {
        Some(name) => name,
        None => args.folder()?.join(
            info.title
                .as_deref()
                .and_then(sanitize_filename)
                .unwrap_or_else(|| stream_name(url)),
        ),
    };
    if args.several {
        // An earlier run's video isn't downloaded again; this run's own is
        // another video with the same title.
        let mut taken = args.taken.lock().unwrap();
        if !taken.contains(&name) {
            taken.push(name.clone());
            if let Some(there) = made_already(&name) {
                if !quiet {
                    anstream::println!(
                        "{} {} is here already",
                        ui::ok_mark(),
                        paint(BOLD, there.display())
                    );
                }
                return Ok(ExitCode::SUCCESS);
            }
        }
    }
    let shown = name
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "video".into());
    if !quiet {
        let video = choice
            .video
            .as_ref()
            .and_then(|id| info.variants.iter().find(|v| &v.id == id));
        let audio = choice
            .audio
            .as_ref()
            .and_then(|id| info.audio.iter().find(|a| &a.id == id));
        let mut what = Vec::new();
        if let Some(v) = video {
            what.push(v.label());
        }
        if let Some(a) = audio {
            what.push(format!("audio {}", a.label()));
        }
        let length = match (info.live, info.duration) {
            (true, _) => "live".to_owned(),
            (false, Some(d)) => ui::duration(Duration::from_secs_f64(d)),
            (false, None) => "length unknown".to_owned(),
        };
        let kind = match info.kind {
            relay_engine::media::StreamKind::Hls => "HLS",
            relay_engine::media::StreamKind::Dash => "DASH",
            relay_engine::media::StreamKind::Site => info.site.as_deref().unwrap_or("site"),
        };
        ui::note(format!(
            "Downloading {} ({kind} video, {length})",
            paint(BOLD, &shown)
        ));
        if !what.is_empty() {
            ui::note(paint(DIM, format!("  {}", what.join(", "))));
        }
        if info.live {
            ui::note(paint(DIM, "  A live stream: recording until Ctrl+C"));
        }
    }

    let opts = MediaOptions {
        connections: match args.connections {
            crate::Connections::Fixed(n) => n,
            crate::Connections::Auto => MediaOptions::default().connections,
        },
        read_timeout: Duration::from_secs(args.timeout),
        limit: args.limit.map(|r| Arc::new(SpeedLimit::new(r.into()))),
        ffmpeg,
        ytdlp,
        proxy,
        ..MediaOptions::default()
    };
    let cancel = stop_token();
    let (tx, rx) = watch::channel(MediaProgress::default());
    let job = {
        let (client, info, choice, name, cancel) = (
            client.clone(),
            info.clone(),
            choice.clone(),
            name.clone(),
            cancel.clone(),
        );
        tokio::spawn(async move {
            download_media(&client, &info, &choice, &name, &opts, cancel, tx).await
        })
    };
    if !quiet {
        let mut view = View::new(shown.clone());
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        while !job.is_finished() {
            tick.tick().await;
            view.show(&rx.borrow());
        }
        ui::end_status();
    }
    match job.await?? {
        MediaOutcome::Completed(s) => {
            if !quiet {
                let file = s
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                anstream::println!(
                    "{} Done: {}, {} in {} ({})",
                    ui::ok_mark(),
                    paint(BOLD, &file),
                    ui::size(s.size),
                    ui::took(s.elapsed),
                    ui::speed(s.transferred as f64 / s.elapsed.as_secs_f64().max(1e-9)),
                );
                match s.joined {
                    Joined::Native => {
                        anstream::println!("  {}", paint(DIM, "Video and audio joined"))
                    }
                    Joined::Ffmpeg => {
                        anstream::println!("  {}", paint(DIM, "Video and audio joined with ffmpeg"))
                    }
                    Joined::Converted => {
                        anstream::println!("  {}", paint(DIM, "Converted to MP4 with ffmpeg"))
                    }
                    Joined::Separate => {
                        for f in &s.other_files {
                            ui::warn(format!(
                                "the audio is in a separate file, {}: install ffmpeg to have them joined",
                                f.display()
                            ));
                        }
                    }
                    Joined::Single => {}
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        MediaOutcome::Paused => {
            ui::note("Paused. Run the same command again to resume.");
            Ok(ExitCode::from(130))
        }
    }
}

/// The quality and audio track the options ask for.
/// The finished video of this name, whose ending depends on what it was
/// made from.
fn made_already(name: &Path) -> Option<PathBuf> {
    ["mp4", "webm", "mkv", "ts", "m4a", "aac"]
        .iter()
        .map(|ext| {
            let mut file = name.as_os_str().to_owned();
            file.push(".");
            file.push(ext);
            PathBuf::from(file)
        })
        .find(|f| f.is_file())
}

fn pick(info: &MediaInfo, args: &Args) -> anyhow::Result<MediaChoice> {
    let mut choice = info.choose(
        args.quality.unwrap_or(Quality::Best),
        args.audio_lang.as_deref(),
    );
    if let Some(f) = &args.format {
        let (v, a) = match f.split_once('+') {
            Some((v, a)) => (v, Some(a)),
            None => (f.as_str(), None),
        };
        let has_video = |id: &str| info.variants.iter().any(|x| x.id == id);
        let has_audio = |id: &str| info.audio.iter().any(|x| x.id == id);
        if has_video(v) {
            choice.video = Some(v.to_owned());
        } else if has_audio(v) && a.is_none() {
            // Just an audio track: sound only.
            choice = MediaChoice {
                video: None,
                audio: Some(v.to_owned()),
            };
        } else {
            anyhow::bail!("there's no format {v:?}; --list-formats shows them");
        }
        if let Some(a) = a {
            if !has_audio(a) {
                anyhow::bail!("there's no audio track {a:?}; --list-formats shows them");
            }
            choice.audio = Some(a.to_owned());
        }
    }
    Ok(choice)
}

/// One line of a menu.
pub struct Line<T> {
    pub value: T,
    pub text: String,
}

impl<T> std::fmt::Display for Line<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// A menu of `lines`, starting at `at`. `None`: cancelled.
pub async fn choose_from<T: Send + 'static>(
    question: &'static str,
    lines: Vec<Line<T>>,
    at: usize,
) -> anyhow::Result<Option<T>> {
    let unicode = ui::Look::stderr().unicode;
    let size = lines.len().clamp(3, 12);
    let answer = tokio::task::spawn_blocking(move || {
        inquire::Select::new(question, lines)
            .with_render_config(ui::prompt_look())
            .with_starting_cursor(at)
            .with_page_size(size)
            .with_help_message(if unicode {
                "↑↓ move, Enter downloads, Esc cancels"
            } else {
                "arrows move, Enter downloads, Esc cancels"
            })
            .prompt()
    })
    .await?;
    match answer {
        Ok(line) => Ok(Some(line.value)),
        Err(inquire::InquireError::OperationCanceled)
        | Err(inquire::InquireError::OperationInterrupted) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Ask which quality, then which sound when there's a choice; the cursor
/// starts on what the options would take (the best). `None`: cancelled.
async fn ask(info: &MediaInfo, args: &Args) -> anyhow::Result<Option<MediaChoice>> {
    let usual = info.choose(
        args.quality.unwrap_or(Quality::Best),
        args.audio_lang.as_deref(),
    );
    // The sound that goes with a quality unless another is asked for.
    let sound_with = |video: Option<&Variant>| info.sound_for(video, args.audio_lang.as_deref());
    let about = |choice: &MediaChoice| match info.estimate(choice) {
        Some(n) if info.variants.iter().all(|v| v.size.is_none()) => {
            format!("~{}", ui::size(n))
        }
        Some(n) => ui::size(n),
        None => String::new(),
    };
    let mut lines: Vec<Line<Option<String>>> = info
        .variants
        .iter()
        .map(|v| {
            let choice = MediaChoice {
                video: Some(v.id.clone()),
                audio: sound_with(Some(v)),
            };
            // The size is shown on its own; the label without it.
            let label = v.label();
            let label = label
                .split(" · ")
                .filter(|p| v.size.is_none_or(|s| *p != relay_engine::media::bytes(s)))
                .collect::<Vec<_>>()
                .join(" · ");
            Line {
                value: Some(v.id.clone()),
                text: format!("{label:<26} {:>11}", about(&choice)),
            }
        })
        .collect();
    if !info.audio.is_empty() && !info.variants.is_empty() {
        let choice = MediaChoice {
            video: None,
            audio: sound_with(None),
        };
        lines.push(Line {
            value: None,
            text: format!("{:<26} {:>11}", "Sound only", about(&choice)),
        });
    }
    let video = if lines.len() > 1 {
        let at = usual
            .video
            .as_ref()
            .and_then(|id| info.variants.iter().position(|v| &v.id == id))
            .unwrap_or(0);
        match choose_from("Quality", lines, at).await? {
            Some(video) => video,
            None => return Ok(None),
        }
    } else {
        usual.video.clone()
    };
    let variant = video
        .as_ref()
        .and_then(|id| info.variants.iter().find(|v| &v.id == id));
    let sounds = info.sounds_for(variant);
    let mut audio = sound_with(variant);
    if sounds.len() > 1 {
        let at = sounds
            .iter()
            .position(|a| Some(&a.id) == audio.as_ref())
            .unwrap_or(0);
        let lines = sounds
            .iter()
            .map(|a| Line {
                value: a.id.clone(),
                text: a.label(),
            })
            .collect();
        match choose_from("Sound", lines, at).await? {
            Some(id) => audio = Some(id),
            None => return Ok(None),
        }
    }
    Ok(Some(MediaChoice { video, audio }))
}

fn print_formats(info: &MediaInfo) {
    let length = match (info.live, info.duration) {
        (true, _) => "live".to_owned(),
        (false, Some(d)) => ui::duration(Duration::from_secs_f64(d)),
        _ => "length unknown".to_owned(),
    };
    anstream::println!(
        "{}",
        paint(
            DIM,
            format!(
                "{length}{}",
                if info.protected {
                    ", protected with DRM"
                } else {
                    ""
                }
            )
        )
    );
    if !info.variants.is_empty() {
        anstream::println!("{}", paint(BOLD, "Video"));
        for v in &info.variants {
            anstream::println!(
                "  {:<8} {:<24} {}",
                v.id,
                v.label(),
                paint(DIM, v.codecs.as_deref().unwrap_or(""))
            );
        }
    }
    if !info.audio.is_empty() {
        anstream::println!("{}", paint(BOLD, "Audio"));
        for a in &info.audio {
            anstream::println!(
                "  {:<8} {:<24} {}",
                a.id,
                a.label(),
                paint(
                    DIM,
                    format!(
                        "{}{}",
                        a.codecs.as_deref().unwrap_or(""),
                        if a.default { "  default" } else { "" }
                    )
                )
            );
        }
    }
    anstream::println!(
        "{}",
        paint(
            DIM,
            "Pick with --quality 720p, or --format ID (VIDEO+AUDIO for both)"
        )
    );
}

/// The status line of a stream download.
struct View {
    name: String,
    look: ui::Look,
    rate: ui::Rate,
    milestones: ui::Milestones,
    /// Where this session started, for the time left.
    first: Option<(Instant, f64)>,
}

impl View {
    fn new(name: String) -> View {
        View {
            name,
            look: ui::Look::stderr(),
            rate: ui::Rate::default(),
            milestones: ui::Milestones::new(),
            first: None,
        }
    }

    fn show(&mut self, p: &MediaProgress) {
        let now = Instant::now();
        let speed = self.rate.update(now, p.downloaded, p.resumed_from);
        let frac = p.fraction();
        let mut parts = Vec::new();
        match p.stage {
            MediaStage::Starting | MediaStage::Joining => {
                if ui::live() {
                    let what = if p.stage == MediaStage::Starting {
                        "starting…"
                    } else {
                        "finishing…"
                    };
                    parts.push(Part::new(9, paint(DIM, what)));
                    ui::status(&ui::fit(&self.name, None, parts, ui::width(), self.look));
                }
                return;
            }
            MediaStage::Recording => {
                parts.push(Part::new(9, paint(ui::BAD, "● recording")));
                parts.push(Part::new(
                    8,
                    ui::duration(Duration::from_secs_f64(p.seconds_done)),
                ));
                parts.push(Part::new(7, ui::size(p.downloaded)));
                parts.push(Part::new(6, ui::steady(ui::speed(speed), 11, true)));
                parts.push(Part::new(2, paint(DIM, "Ctrl+C to stop")));
            }
            MediaStage::Downloading => {
                let f = frac.unwrap_or(0.0);
                let first = *self.first.get_or_insert((now, f));
                let left = if f > first.1 + 0.001 && f < 1.0 {
                    let secs =
                        now.duration_since(first.0).as_secs_f64() * (1.0 - f) / (f - first.1);
                    format!("{} left", ui::duration(Duration::from_secs_f64(secs)))
                } else {
                    String::new()
                };
                parts.push(Part::new(
                    9,
                    paint(
                        BOLD,
                        ui::steady(format!("{:.0}%", (f * 100.0).floor()), 4, true),
                    ),
                ));
                let size = match p.estimated_total {
                    Some(t) if t > p.downloaded => {
                        format!("{} of ~{}", ui::size(p.downloaded), ui::size(t))
                    }
                    _ => ui::size(p.downloaded),
                };
                parts.push(Part::new(6, size));
                parts.push(Part::new(8, ui::steady(ui::speed(speed), 11, true)));
                parts.push(Part::new(7, ui::steady(left, 12, false)));
                if let Some(total) = p.seconds_total {
                    parts.push(Part::new(
                        3,
                        paint(
                            DIM,
                            format!(
                                "{} / {}",
                                ui::duration(Duration::from_secs_f64(p.seconds_done)),
                                ui::duration(Duration::from_secs_f64(total))
                            ),
                        ),
                    ));
                }
            }
        }
        if ui::live() {
            ui::status(&ui::fit(&self.name, frac, parts, ui::width(), self.look));
        } else if self.milestones.due(frac) {
            ui::note(ui::fit(&self.name, None, parts, 200, self.look));
        }
    }
}
