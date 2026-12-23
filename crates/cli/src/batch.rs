//! Several downloads one after another: a heading for each, and what became
//! of them all at the end.

use crate::{error_text, hint, ui};
use std::process::ExitCode;
use ui::{paint, BAD, DIM};

pub struct Batch {
    total: usize,
    started: usize,
    done: usize,
    failed: Vec<String>,
    /// What to try about the first failure that has a suggestion.
    hint: Option<String>,
    quiet: bool,
}

impl Batch {
    pub fn new(total: usize, quiet: bool) -> Batch {
        Batch {
            total,
            started: 0,
            done: 0,
            failed: Vec::new(),
            hint: None,
            quiet: quiet || total < 2,
        }
    }

    /// Head the next download's lines.
    pub fn start(&mut self, name: &str) {
        self.started += 1;
        if !self.quiet {
            ui::note(paint(
                DIM,
                format!("[{}/{}] {name}", self.started, self.total),
            ));
        }
    }

    /// Note how it ended. `Some`: stopped with Ctrl+C or Esc, so the rest
    /// wait too.
    pub fn end(
        &mut self,
        name: &str,
        result: anyhow::Result<ExitCode>,
        proxy: Option<&str>,
    ) -> Option<ExitCode> {
        match result {
            Ok(code) if code == ExitCode::SUCCESS => self.done += 1,
            // Several files of a page, which have said what went wrong.
            Ok(code) if code == ExitCode::FAILURE => self.failed.push(name.to_owned()),
            Ok(code) => {
                let waiting = self.total - self.started;
                if !self.quiet && waiting > 0 {
                    ui::note(paint(DIM, format!("{waiting} more not started.")));
                }
                return Some(code);
            }
            Err(e) => {
                ui::clear_status();
                anstream::eprintln!("{} {name}: {}", paint(BAD, "error:"), error_text(&e));
                self.failed.push(name.to_owned());
                self.hint = self.hint.take().or_else(|| hint(&e, proxy));
            }
        }
        None
    }

    pub fn finish(self) -> ExitCode {
        if let Some(hint) = &self.hint {
            anstream::eprintln!("  {}", paint(DIM, hint));
        }
        if !self.quiet {
            let of = format!("Downloaded {} of {} files", self.done, self.total);
            if self.failed.is_empty() {
                anstream::println!("{} {of}", ui::ok_mark());
            } else {
                let failed = self.failed.join(", ");
                anstream::println!("{} {of}; failed: {failed}", ui::fail_mark());
            }
        }
        if self.failed.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}
