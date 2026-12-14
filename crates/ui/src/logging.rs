//! Where the window's output goes.
//!
//! A release build has no console (`windows_subsystem`), so a subscriber that
//! writes to stdout writes nowhere: the daemon has had a log file since it
//! gained one for exactly this reason, and the window's equivalent — the
//! `notify` and `riffle` targets most of all — was invisible until now. The
//! file is `ui.log` beside the daemon's, in
//! [`siphon_shared::riffle::state_dir`], JSONL like the daemon's so one `jq`
//! reads both, and rotated at startup past the same size.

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

/// A log this large is rotated to `ui.log.old` at the next start.
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// Installs the subscriber: JSON events are appended to the log, and the same
/// JSON events go to stdout when it is a terminal. The default filter is
/// `info`, matching the daemon's: the file exists to be read back after
/// something went wrong, and a notification that failed to show is exactly
/// the kind of thing nobody can report without it.
pub fn init() {
    let console = std::io::stdout().is_terminal();
    let path = siphon_shared::riffle::state_dir(crate::service::APP_ID).join("ui.log");
    let file = open(&path);
    let failed = file.is_none();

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
            .json()
            .flatten_event(true)
            .with_current_span(true)
            .with_span_list(false)
            .with_ansi(false)
            .with_writer(std::io::stdout)
            .with_filter(filter)
    });

    tracing_subscriber::registry()
        .with(file_layer)
        .with(console_layer)
        .init();

    if failed {
        // Nothing to fall back to: keep running, it is a log. The failure is
        // itself one of the JSON events, not a stray text line.
        tracing::error!(target: "logging", path = %path.display(), "could not open the ui log; output is discarded");
    }
    tracing::info!(target: "logging", path = %path.display(), "ui log");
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

/// One file per event line, behind the lock a write by any thread takes: the
/// window, the RPC worker and the notification thread all log here.
struct FileWriter {
    file: Arc<Mutex<Option<File>>>,
}

struct Sink<'a> {
    file: MutexGuard<'a, Option<File>>,
}

impl std::io::Write for Sink<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // The log is best-effort: a full disk must not stop the window.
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
