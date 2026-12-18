//! Streaming video: HLS playlists and DASH manifests, and videos on sites'
//! pages through yt-dlp.

use crate::ui::{self, paint, Part, BOLD, DIM};
use crate::Args;
use relay_engine::media::{find_ffmpeg, find_ytdlp, site_info, Joined, MediaStage, SiteOptions};
use relay_engine::reqwest::Client;
use relay_engine::{
    download_media, media_info, sanitize_filename, stream_name, MediaChoice, MediaInfo,
    MediaOptions, MediaOutcome, MediaProgress, Quality, SpeedLimit,
};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub async fn run(args: &Args, client: Client, url: &str, site: bool) -> anyhow::Result<ExitCode> {
    let quiet = args.quiet;
    let ffmpeg = args.ffmpeg.clone().or_else(find_ffmpeg);
    let proxy = args.proxy.clone().filter(|p| p != "direct" && p != "none");
    let ytdlp = if site {
        Some(
            args.ytdlp
                .clone()
                .or_else(|| find_ytdlp(None))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                "videos on this site need yt-dlp: install it (https://github.com/yt-dlp/yt-dlp) \
                 or give its path with --ytdlp"
            )
                })?,
        )
    } else {
        None
    };
    let info = match &ytdlp {
        Some(ytdlp) => {
            if !quiet {
                ui::note(paint(DIM, "Asking yt-dlp what the page offers…"));
            }
            let opts = SiteOptions {
                ytdlp: ytdlp.clone(),
                ffmpeg: ffmpeg.clone(),
                browser: None,
                proxy: proxy.clone(),
                // yt-dlp finds Deno on the PATH itself.
                deno: None,
            };
            site_info(url, &opts).await?
        }
        None => {
            if !quiet {
                ui::note(paint(DIM, "Reading the stream's playlist…"));
            }
            media_info(&client, url).await?
        }
    };
    if args.list_formats {
        print_formats(&info);
        return Ok(ExitCode::SUCCESS);
    }
    if info.protected {
        anyhow::bail!("this video is protected with DRM and can't be downloaded");
    }
    let choice = pick(&info, args)?;
    let name = args.output.clone().unwrap_or_else(|| {
        let name = info
            .title
            .as_deref()
            .and_then(sanitize_filename)
            .unwrap_or_else(|| stream_name(url));
        match &args.into {
            Some(dir) => dir.join(name),
            None => PathBuf::from(name),
        }
    });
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
    let cancel = CancellationToken::new();
    let on_ctrl_c = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_ctrl_c.cancel();
        }
    });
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
        let speed = self.rate.update(now, p.downloaded);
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
