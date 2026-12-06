//! Where the daemon's output goes.
//!
//! The UI starts the daemon with no console, so without this everything it
//! prints — including the message a panic prints before `abort` — is lost. The
//! log lives in [`siphon_shared::riffle::state_dir`], next to nothing the user edits, and
//! is rotated at startup so a daemon left running for weeks cannot fill a disk.
//!
//! The file is JSONL: one object per event, with fields flattened and the
//! current span attached, so a stream's logs can be pulled out with `jq`.
//! A console is still a console: when stdout is a terminal the same events are
//! printed in the normal multi-line format, which is what makes
//! `cargo run -p daemon -- play` read like a normal program.

use std::fs::File;
use std::io::IsTerminal as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::prelude::*;

/// A log this large is rotated to `daemon.log.old` at the next start. One
/// generation is enough to debug a crash that came with a restart.
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// Installs the subscriber: JSON events are appended to the log, and the same
/// events are printed in full when stdout is a terminal.
pub fn init(app_id: &str) {
    let console = std::io::stdout().is_terminal();
    let path = siphon_shared::riffle::log_path(app_id);
    let file = open(&path);
    let failed = file.is_none();

    // The default is `error` only, which would make the file useless: it exists
    // to be read back after something went wrong. One filter per layer, so a
    // `RUST_LOG` directive means the same thing in both places.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let file_layer = fmt::layer()
        .json()
        .flatten_event(true)
        .with_current_span(true)
        .with_span_list(false)
        .with_ansi(false)
        .with_writer(FileWriter {
            file: Arc::new(Mutex::new(file)),
        })
        .with_filter(filter.clone());
    let console_layer = console.then(|| {
        fmt::layer()
            .with_ansi(true)
            .with_writer(std::io::stdout)
            .with_filter(filter)
    });

    tracing_subscriber::registry()
        .with(file_layer)
        .with(console_layer)
        .init();

    if failed {
        // Nothing to fall back to: keep running, it is a log.
        eprintln!("could not open {}; output is discarded", path.display());
    }
    tracing::info!(target: "logging", path = %path.display(), "daemon log");
}

/// Opens the log for appending, rotating a full one out of the way first.
fn open(path: &Path) -> Option<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok()?;
    }
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("log.old"));
    }
    File::options().create(true).append(true).open(path).ok()
}

/// One file per event line. The lock is held for the duration of a write, which
/// is fine on a single-threaded reactor and keeps the file append-only.
struct FileWriter {
    file: Arc<Mutex<Option<File>>>,
}

struct Sink<'a> {
    file: MutexGuard<'a, Option<File>>,
}

impl std::io::Write for Sink<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // The log is best-effort: a full disk must not stop playback.
        self.file
            .as_mut()
            .map_or(Ok(buf.len()), |file| file.write(buf))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.as_mut().map_or(Ok(()), std::io::Write::flush)
    }
}

impl<'a> fmt::MakeWriter<'a> for FileWriter {
    type Writer = Sink<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        Sink {
            file: self.file.lock().unwrap_or_else(PoisonError::into_inner),
        }
    }
}
