//! How `relay` talks to the terminal.
//!
//! Colours show only on a terminal that supports them, and not with
//! `NO_COLOR` set or `--color never` (`anstream` strips them otherwise, and on
//! Windows switches the console into the mode that understands them). The
//! status line is redrawn in place and always fits the window: on a narrow
//! one, the least useful parts go first. When the output is a file or a log,
//! there is no status line, just a plain line every 10%.

use anstyle::{AnsiColor, Style};
use std::collections::VecDeque;
use std::fmt::Display;
use std::io::{IsTerminal, Write};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const GOOD: Style = AnsiColor::Green.on_default();
pub const WARN: Style = AnsiColor::Yellow.on_default();
pub const BAD: Style = AnsiColor::Red.on_default().bold();
pub const DIM: Style = Style::new().dimmed();
pub const BOLD: Style = Style::new().bold();
const BAR: Style = AnsiColor::Cyan.on_default();

/// `text` in `style`; the codes are removed on the way out if colours are off.
pub fn paint(style: Style, text: impl Display) -> String {
    format!("{style}{text}{style:#}")
}

/// What the terminal can show.
#[derive(Clone, Copy, Debug)]
pub struct Look {
    pub color: bool,
    pub unicode: bool,
}

impl Look {
    /// For standard error, where the status line goes.
    pub fn stderr() -> Look {
        Look {
            color: anstream::AutoStream::choice(&std::io::stderr()) != anstream::ColorChoice::Never,
            unicode: unicode(),
        }
    }

    /// For standard output, where lists go.
    pub fn stdout() -> Look {
        Look {
            color: anstream::AutoStream::choice(&std::io::stdout()) != anstream::ColorChoice::Never,
            unicode: unicode(),
        }
    }
}

/// Can the terminal show characters beyond ASCII? Windows consoles can; on
/// Unix it's the locale's character set.
fn unicode() -> bool {
    static UNICODE: OnceLock<bool> = OnceLock::new();
    *UNICODE.get_or_init(|| {
        if cfg!(windows) {
            return true;
        }
        ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty()))
            .is_some_and(|s| {
                let s = s.to_ascii_lowercase();
                s.contains("utf-8") || s.contains("utf8")
            })
    })
}

/// Marks at the start of a line.
pub fn ok_mark() -> String {
    paint(GOOD, if unicode() { "✓" } else { "ok" })
}

pub fn fail_mark() -> String {
    paint(BAD, if unicode() { "✗" } else { "x" })
}

pub fn warn_mark() -> String {
    paint(WARN, "!")
}

/// "↓" and "↑", or "down" and "up".
#[cfg_attr(not(feature = "torrent"), allow(dead_code))]
pub fn arrows() -> (&'static str, &'static str) {
    if unicode() {
        ("↓", "↑")
    } else {
        ("down", "up")
    }
}

/// Can a person answer a question here: are input and the messages both
/// a terminal?
pub fn can_ask() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// How questions look: plain when colours are off.
pub fn prompt_look() -> inquire::ui::RenderConfig<'static> {
    if Look::stderr().color {
        inquire::ui::RenderConfig::default()
    } else {
        inquire::ui::RenderConfig::empty()
    }
}

/// Is standard error a terminal (a status line can be redrawn)?
pub fn live() -> bool {
    static LIVE: OnceLock<bool> = OnceLock::new();
    *LIVE.get_or_init(|| std::io::stderr().is_terminal())
}

/// Columns in the terminal window.
pub fn width() -> usize {
    terminal_size::terminal_size_of(std::io::stderr())
        .map(|(w, _)| w.0 as usize)
        .or_else(|| std::env::var("COLUMNS").ok()?.parse().ok())
        .filter(|&w| w >= 20)
        .unwrap_or(80)
}

/// Characters a line takes on screen, without its colour codes.
pub fn visible_width(s: &str) -> usize {
    anstream::adapter::strip_str(s).to_string().chars().count()
}

/// How wide the status line currently on screen is, so a shorter one can
/// cover it.
static SHOWN: Mutex<usize> = Mutex::new(0);

/// Draw the status line in place of the last one.
pub fn status(line: &str) {
    let mut shown = SHOWN.lock().unwrap();
    let width = visible_width(line);
    let mut err = anstream::stderr().lock();
    let _ = write!(
        err,
        "\r{line}{:pad$}",
        "",
        pad = shown.saturating_sub(width)
    );
    let _ = err.flush();
    *shown = width;
}

/// Leave the status line where it is and go to the next line.
pub fn end_status() {
    let mut shown = SHOWN.lock().unwrap();
    if *shown > 0 {
        let _ = writeln!(anstream::stderr().lock());
        *shown = 0;
    }
}

/// Remove the status line, e.g. before an error.
pub fn clear_status() {
    let mut shown = SHOWN.lock().unwrap();
    if *shown > 0 {
        let mut err = anstream::stderr().lock();
        let _ = write!(err, "\r{:w$}\r", "", w = *shown);
        let _ = err.flush();
        *shown = 0;
    }
}

/// Print a message above the status line (it's drawn again on the next
/// update).
pub fn note(text: impl Display) {
    let mut shown = SHOWN.lock().unwrap();
    let mut err = anstream::stderr().lock();
    if *shown > 0 {
        let _ = write!(err, "\r{:w$}\r", "", w = *shown);
        *shown = 0;
    }
    let _ = writeln!(err, "{text}");
}

/// A warning above the status line: "! text", in yellow.
pub fn warn(text: impl Display) {
    note(format!("{} {}", warn_mark(), paint(WARN, text)));
}

/// On a terminal, `s` padded to `width` (on the left if `right`), so the
/// status line keeps its layout as the numbers change. In a log, `s` as is.
pub fn steady(s: String, width: usize, right: bool) -> String {
    match (live(), right) {
        (false, _) => s,
        (true, true) => format!("{s:>width$}"),
        (true, false) => format!("{s:<width$}"),
    }
}

/// "28.6 MiB".
pub fn size(bytes: u64) -> String {
    let (div, unit) = unit_for(bytes);
    if div == 1 {
        format!("{bytes} B")
    } else {
        format!("{:.1} {unit}", bytes as f64 / div as f64)
    }
}

/// "16.8 / 28.6 MiB": both in the total's unit.
pub fn sizes(done: u64, total: u64) -> String {
    let (div, unit) = unit_for(total);
    if div == 1 {
        format!("{done} / {total} B")
    } else {
        format!(
            "{:.1} / {:.1} {unit}",
            done as f64 / div as f64,
            total as f64 / div as f64
        )
    }
}

fn unit_for(bytes: u64) -> (u64, &'static str) {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut div = 1u64;
    for unit in UNITS {
        if bytes < div * 1024 || unit == "TiB" {
            return (div, unit);
        }
        div *= 1024;
    }
    unreachable!()
}

/// "22.3 MiB/s".
pub fn speed(bytes_per_sec: f64) -> String {
    format!("{}/s", size(bytes_per_sec.max(0.0) as u64))
}

/// "45s", "1m 12s", "2h 05m", "3d 4h".
pub fn duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {:02}s", s / 60, s % 60),
        3600..86400 => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d {}h", s / 86400, s % 86400 / 3600),
    }
}

/// Like `duration`, with tenths of a second under ten seconds: "1.1s".
pub fn took(d: Duration) -> String {
    if d < Duration::from_secs(10) {
        format!("{:.1}s", d.as_secs_f64())
    } else {
        duration(d)
    }
}

/// Speed over the last few seconds, so it follows changes quickly but
/// doesn't jump with every update.
#[derive(Default)]
pub struct Rate {
    samples: VecDeque<(Instant, u64)>,
}

impl Rate {
    const WINDOW: Duration = Duration::from_secs(5);

    /// `total` is the byte count so far, `before` how much of it was there
    /// when this session started; returns bytes per second.
    pub fn update(&mut self, now: Instant, total: u64, before: u64) -> f64 {
        let total = total.saturating_sub(before);
        self.samples.push_back((now, total));
        while self.samples.len() > 2 && now - self.samples[0].0 > Self::WINDOW {
            self.samples.pop_front();
        }
        let (then, first) = self.samples[0];
        let secs = (now - then).as_secs_f64();
        if secs < 0.2 {
            return 0.0;
        }
        total.saturating_sub(first) as f64 / secs
    }
}

/// Time left at this speed: "1m 12s left", or "" if it can't be told.
pub fn left(remaining: u64, speed: f64) -> String {
    if speed < 1.0 || remaining == 0 {
        return String::new();
    }
    let secs = (remaining as f64 / speed).ceil();
    if secs > 100.0 * 86400.0 {
        return String::new();
    }
    format!("{} left", duration(Duration::from_secs(secs as u64)))
}

/// One part of the status line, and how much it matters: on a narrow window
/// the parts that matter least are left out.
#[derive(Clone)]
pub struct Part {
    pub text: String,
    pub rank: u8,
}

impl Part {
    pub fn new(rank: u8, text: impl Into<String>) -> Part {
        Part {
            text: text.into(),
            rank,
        }
    }
}

const NAME_RANK: u8 = 4;
const BAR_RANK: u8 = 5;
const NAME_MIN: usize = 12;
const NAME_MAX: usize = 32;
const BAR_MIN: usize = 10;
const BAR_MAX: usize = 30;

/// The status line: the name, a bar if `frac` is known, then `parts`, in
/// that order; as many as fit in `width` columns, by rank.
pub fn fit(name: &str, frac: Option<f64>, parts: Vec<Part>, width: usize, look: Look) -> String {
    // Leave the last columns free: text in the last one wraps the line, and
    // so would the "^C" a terminal echoes after it.
    let budget = width.saturating_sub(3);
    let parts: Vec<Part> = parts.into_iter().filter(|p| !p.text.is_empty()).collect();
    let name_len = name.chars().count();
    // Slots in display order: name, bar, then the parts.
    let mut slots: Vec<(u8, usize)> = vec![(NAME_RANK, name_len.min(NAME_MIN))];
    slots.push(if frac.is_some() {
        (BAR_RANK, BAR_MIN)
    } else {
        (0, 0)
    });
    slots.extend(parts.iter().map(|p| (p.rank, visible_width(&p.text))));
    let mut order: Vec<usize> = (0..slots.len()).filter(|&i| slots[i].1 > 0).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(slots[i].0), i));
    let mut chosen = vec![false; slots.len()];
    let mut used = 0;
    for i in order {
        let need = slots[i].1 + if used > 0 { 2 } else { 0 };
        if used + need <= budget {
            chosen[i] = true;
            used += need;
        }
    }
    // What's left widens the bar, then the name.
    let mut spare = budget - used;
    let mut bar_width = 0;
    if chosen[1] {
        let more = spare.min(BAR_MAX - BAR_MIN);
        bar_width = BAR_MIN + more;
        spare -= more;
    }
    let name_width = if chosen[0] {
        slots[0].1 + spare.min(name_len.min(NAME_MAX) - slots[0].1)
    } else {
        0
    };

    let mut out: Vec<String> = Vec::new();
    if chosen[0] {
        out.push(paint(BOLD, shorten(name, name_width, look)));
    }
    if chosen[1] {
        out.push(bar(frac.unwrap_or(0.0), bar_width, look));
    }
    for (i, p) in parts.into_iter().enumerate() {
        if chosen[i + 2] {
            out.push(p.text);
        }
    }
    out.join("  ").trim_end().to_owned()
}

/// `s` in at most `width` characters, cut in the middle: "ubuntu-2…amd64.iso".
pub fn shorten(s: &str, width: usize, look: Look) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= width {
        return s.to_owned();
    }
    let dots = if look.unicode { "…" } else { "~" };
    let keep = width.saturating_sub(1);
    let head = keep.div_ceil(2);
    let tail = keep - head;
    let mut out: String = chars[..head].iter().collect();
    out.push_str(dots);
    out.extend(&chars[chars.len() - tail..]);
    out
}

/// A progress bar `width` columns wide.
pub fn bar(frac: f64, width: usize, look: Look) -> String {
    let frac = frac.clamp(0.0, 1.0);
    if !look.unicode {
        let inner = width.saturating_sub(2);
        let full = ((frac * inner as f64) as usize).min(inner);
        return format!("[{}{}]", "#".repeat(full), "-".repeat(inner - full));
    }
    let cells = frac * width as f64;
    let mut full = (cells as usize).min(width);
    let half = full < width && cells - full as f64 >= 0.5;
    if frac >= 1.0 {
        full = width;
    }
    let empty = width - full - half as usize;
    if look.color {
        format!(
            "{}{}",
            paint(
                BAR,
                format!("{}{}", "━".repeat(full), if half { "╸" } else { "" })
            ),
            paint(DIM, "━".repeat(empty))
        )
    } else {
        format!(
            "{}{}{}",
            "█".repeat(full),
            if half { "▌" } else { "" },
            "░".repeat(empty)
        )
    }
}

/// When the output isn't a terminal: a line at each tenth of the way, or
/// every half minute when the size isn't known.
pub struct Milestones {
    next: u8,
    last: Instant,
}

impl Milestones {
    pub fn new() -> Milestones {
        Milestones {
            next: 1,
            last: Instant::now(),
        }
    }

    /// Is a line due, at this fraction of the way (`None` if unknown)?
    pub fn due(&mut self, frac: Option<f64>) -> bool {
        match frac {
            Some(f) => {
                let tenth = (f.clamp(0.0, 1.0) * 10.0) as u8;
                if tenth >= self.next && tenth < 10 {
                    self.next = tenth + 1;
                    true
                } else {
                    false
                }
            }
            None => {
                if self.last.elapsed() >= Duration::from_secs(30) {
                    self.last = Instant::now();
                    true
                } else {
                    false
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: Look = Look {
        color: false,
        unicode: true,
    };
    const ASCII: Look = Look {
        color: false,
        unicode: false,
    };

    fn plain(s: &str) -> String {
        anstream::adapter::strip_str(s).to_string()
    }

    fn parts() -> Vec<Part> {
        vec![
            Part::new(9, "58%"),
            Part::new(6, "16.8 / 28.6 MiB"),
            Part::new(8, "22.3 MiB/s"),
            Part::new(7, "1m 12s left"),
            Part::new(2, "8 connections"),
            Part::new(3, "2 mirrors"),
        ]
    }

    #[test]
    fn sizes_and_times() {
        assert_eq!(size(512), "512 B");
        assert_eq!(size(30_000_000), "28.6 MiB");
        assert_eq!(sizes(17_600_000, 30_000_000), "16.8 / 28.6 MiB");
        assert_eq!(speed(23_400_000.0), "22.3 MiB/s");
        assert_eq!(duration(Duration::from_secs(45)), "45s");
        assert_eq!(duration(Duration::from_secs(72)), "1m 12s");
        assert_eq!(duration(Duration::from_secs(7500)), "2h 05m");
        assert_eq!(duration(Duration::from_secs(3 * 86400 + 4 * 3600)), "3d 4h");
        assert_eq!(took(Duration::from_millis(1060)), "1.1s");
        assert_eq!(left(30_000_000, 1_000_000.0), "30s left");
        assert_eq!(left(30_000_000, 0.0), "");
    }

    #[test]
    fn a_wide_window_shows_everything() {
        let line = plain(&fit("ubuntu.iso", Some(0.587), parts(), 140, PLAIN));
        assert!(line.starts_with("ubuntu.iso  "));
        for p in parts() {
            assert!(line.contains(&p.text), "{line}");
        }
        // The bar is at its widest.
        assert!(line.contains(&"█".repeat(17)), "{line}");
        assert!(visible_width(&line) < 140);
    }

    #[test]
    fn narrow_windows_drop_the_least_useful_parts() {
        for width in [20, 40, 60, 80, 100] {
            let line = fit(
                "ubuntu-24.04.1-desktop-amd64.iso",
                Some(0.5),
                parts(),
                width,
                PLAIN,
            );
            assert!(visible_width(&line) < width, "{width}: {line:?}");
            assert!(line.contains("58%"), "{width}: {line:?}");
        }
        let line = fit("ubuntu.iso", Some(0.5), parts(), 60, PLAIN);
        assert!(line.contains("22.3 MiB/s") && line.contains("1m 12s left"));
        assert!(
            !line.contains("connections") && !line.contains("mirrors"),
            "{line}"
        );
        let line = fit("ubuntu.iso", Some(0.5), parts(), 80, PLAIN);
        assert!(
            line.contains("16.8 / 28.6 MiB") && line.contains("ubuntu.iso"),
            "{line}"
        );
    }

    #[test]
    fn long_names_are_cut_in_the_middle() {
        assert_eq!(
            shorten("ubuntu-24.04.1-desktop-amd64.iso", 12, PLAIN),
            "ubuntu…4.iso"
        );
        assert_eq!(shorten("short.iso", 12, PLAIN), "short.iso");
        assert_eq!(
            shorten("ubuntu-24.04.1-desktop-amd64.iso", 12, ASCII),
            "ubuntu~4.iso"
        );
    }

    #[test]
    fn bars() {
        assert_eq!(bar(0.5, 10, PLAIN), "█████░░░░░");
        assert_eq!(bar(0.55, 10, PLAIN), "█████▌░░░░");
        assert_eq!(bar(1.0, 10, PLAIN), "██████████");
        assert_eq!(bar(0.5, 12, ASCII), "[#####-----]");
        let colored = bar(
            0.5,
            10,
            Look {
                color: true,
                unicode: true,
            },
        );
        assert_eq!(visible_width(&colored), 10);
    }

    #[test]
    fn unknown_sizes_have_no_bar() {
        let line = plain(&fit(
            "stream.bin",
            None,
            vec![Part::new(9, "3.0 MiB"), Part::new(8, "1.0 MiB/s")],
            80,
            PLAIN,
        ));
        assert_eq!(line, "stream.bin  3.0 MiB  1.0 MiB/s");
    }

    #[test]
    fn speed_follows_the_last_seconds() {
        let mut r = Rate::default();
        let t = Instant::now();
        assert_eq!(r.update(t, 0, 0), 0.0);
        // 1 MB/s for 10 s, then 4 MB/s: after 5 s at the new speed, that's all it shows.
        for s in 1..=10 {
            r.update(t + Duration::from_secs(s), s * 1_000_000, 0);
        }
        let mut speed = 0.0;
        for s in 1..=6 {
            speed = r.update(
                t + Duration::from_secs(10 + s),
                10_000_000 + s * 4_000_000,
                0,
            );
        }
        assert!((speed - 4_000_000.0).abs() < 1.0, "{speed}");
    }

    #[test]
    fn speed_leaves_out_what_was_there_before() {
        // Resuming at 500 MB once showed hundreds of MB/s, and "1s left".
        let mut r = Rate::default();
        let t = Instant::now();
        r.update(t, 0, 0); // before it knows what is there
        let later = t + Duration::from_secs(1);
        let speed = r.update(later, 502_000_000, 500_000_000);
        assert!((speed - 2_000_000.0).abs() < 1.0, "{speed}");
    }

    #[test]
    fn milestones_every_tenth() {
        let mut m = Milestones::new();
        let due: Vec<bool> = [0.05, 0.1, 0.15, 0.35, 0.36, 0.99, 1.0]
            .iter()
            .map(|&f| m.due(Some(f)))
            .collect();
        assert_eq!(due, [false, true, false, true, false, true, false]);
    }
}
