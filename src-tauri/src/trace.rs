//! A diagnostic log for slowness we can't reproduce here: what git ran and
//! for how long, what the watcher saw, and what the frontend reports (slow
//! commands, long frames, clicks). Off unless `GITGUD_TRACE` is set:
//!
//! - `GITGUD_TRACE=1` writes `trace.log` in the app's log folder
//!   (`%LOCALAPPDATA%\dev.gitgud.app\logs` on Windows);
//! - any other value is taken as the file to write.
//!
//! Lines are `<ms since start> <kind> <what>`, flushed as they're written so
//! a log from a frozen app that had to be killed is still whole.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

struct Log {
    start: Instant,
    file: Mutex<BufWriter<File>>,
    path: PathBuf,
}

static LOG: OnceLock<Option<Log>> = OnceLock::new();

/// Opens the log when tracing is asked for. `log_dir` is where `=1` puts
/// it. Called once at startup; later calls do nothing.
pub fn init(log_dir: Option<PathBuf>) {
    LOG.get_or_init(|| {
        let value = std::env::var_os("GITGUD_TRACE")?;
        if value.is_empty() || value == "0" {
            return None;
        }
        let path = if value == "1" {
            log_dir?.join("trace.log")
        } else {
            PathBuf::from(value)
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let file = match File::create(&path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("gitgud: can't write the trace to {}: {e}", path.display());
                return None;
            }
        };
        eprintln!("gitgud: tracing to {}", path.display());
        let log = Log {
            start: Instant::now(),
            file: Mutex::new(BufWriter::new(file)),
            path,
        };
        log.write(
            "start",
            &format!(
                "gitgud {} on {} {}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        );
        Some(log)
    });
}

fn log() -> Option<&'static Log> {
    LOG.get().and_then(Option::as_ref)
}

impl Log {
    fn write(&self, kind: &str, what: &str) {
        let ms = self.start.elapsed().as_secs_f64() * 1000.0;
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        // One line per entry, whatever the text holds.
        let what = what.replace(['\n', '\r'], " ");
        let _ = writeln!(file, "{ms:.1} {kind} {what}");
        let _ = file.flush();
    }
}

pub fn enabled() -> bool {
    log().is_some()
}

pub fn path() -> Option<&'static Path> {
    log().map(|l| l.path.as_path())
}

pub fn write(kind: &str, what: impl FnOnce() -> String) {
    if let Some(log) = log() {
        log.write(kind, &what());
    }
}

/// Logs how long it lived when dropped: `git 123.4ms status --porcelain`.
pub struct Span {
    start: Instant,
    kind: &'static str,
    what: String,
}

pub fn span(kind: &'static str, what: impl FnOnce() -> String) -> Option<Span> {
    log()?;
    Some(Span {
        start: Instant::now(),
        kind,
        what: what(),
    })
}

impl Drop for Span {
    fn drop(&mut self) {
        let took = self.start.elapsed();
        write(self.kind, || format!("{} {}", ms(took), self.what));
    }
}

fn ms(d: Duration) -> String {
    format!("{:.1}ms", d.as_secs_f64() * 1000.0)
}

/// git's arguments, short: a commit message or a patch is no one's business
/// in a log meant to be sent around, and its length says enough.
pub fn args(args: &[&str]) -> String {
    let mut out = Vec::with_capacity(args.len());
    let mut message_next = false;
    for a in args {
        if message_next {
            out.push(format!("<{} chars>", a.chars().count()));
            message_next = false;
            continue;
        }
        message_next = matches!(*a, "-m" | "--message" | "-F");
        if a.chars().count() > 60 {
            out.push(format!("{}…", a.chars().take(60).collect::<String>()));
        } else {
            out.push((*a).to_string());
        }
    }
    let all = out.join(" ");
    // Hundreds of hashes say no more than the first few.
    if all.chars().count() > 300 {
        format!(
            "{}… ({} arguments)",
            all.chars().take(300).collect::<String>(),
            args.len()
        )
    } else {
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_messages_and_shortens_long_arguments() {
        let long = "x".repeat(100);
        assert_eq!(
            args(&["commit", "-m", "secret plans", "--", &long]),
            format!("commit -m <12 chars> -- {}…", "x".repeat(60))
        );
    }
}
