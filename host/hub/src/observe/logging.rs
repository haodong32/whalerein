//! Structured JSON logging for the Hub.
//!
//! One subscriber owns one writer. The writer fans each formatted event to
//! stderr and to a daily file under the configured log directory, so an event
//! can never be written twice by two competing layers. Log records carry
//! `component`, `event`, `trace_id` and `error_code`; summaries are redacted.
//!
//! Callers must still log only structural facts. Message content, prompts,
//! tool arguments, native paths and credentials never belong in a log call.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tracing::{Level, Subscriber};
use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};
use tracing_subscriber::filter::LevelFilter;

use crate::observe::redact::redact_text;
use crate::runtime::ErrorInfo;

/// Logging settings. The Hub owns the concrete log directory.
#[derive(Clone, Debug)]
pub struct LoggingConfig {
    pub log_dir: PathBuf,
    pub level: LevelFilter,
    pub stderr: bool,
}

impl LoggingConfig {
    pub fn new(log_dir: impl Into<PathBuf>) -> Self {
        Self {
            log_dir: log_dir.into(),
            level: LevelFilter::INFO,
            stderr: true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LoggingError {
    #[error("failed to prepare the Hub log directory: {0}")]
    Io(#[from] io::Error),
    #[error("global logging subscriber is already installed")]
    AlreadyInitialized,
}

/// Keep this guard alive for the process lifetime. Dropping it flushes the
/// non-blocking file worker.
pub struct LoggingGuard {
    _worker: WorkerGuard,
}

/// Install the process-wide subscriber.
pub fn init(config: &LoggingConfig) -> Result<LoggingGuard, LoggingError> {
    let (subscriber, worker) = subscriber(config)?;
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|_| LoggingError::AlreadyInitialized)?;
    Ok(LoggingGuard { _worker: worker })
}

/// Build a subscriber without installing it. Used by `init` and by tests that
/// need a scoped subscriber instead of the process-global one.
pub fn subscriber(
    config: &LoggingConfig,
) -> Result<(impl Subscriber + Send + Sync, WorkerGuard), LoggingError> {
    std::fs::create_dir_all(&config.log_dir)?;
    let appender = PrivateLog::new(config.log_dir.clone())?;
    let (file, worker) = tracing_appender::non_blocking(appender);
    let writer = FanoutWriter {
        stderr: config.stderr,
        file: Arc::new(Mutex::new(file)),
    };
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_ansi(false)
        .with_writer(writer)
        .with_max_level(config.level)
        .with_current_span(true)
        .with_span_list(false)
        .finish();
    Ok((subscriber, worker))
}

/// Structured fields attached to every Hub log record.
#[derive(Clone, Copy, Debug)]
pub struct LogFields<'a> {
    pub component: &'a str,
    pub event: &'a str,
    pub trace_id: Option<&'a str>,
    pub error_code: Option<&'a str>,
}

impl<'a> LogFields<'a> {
    pub fn new(component: &'a str, event: &'a str) -> Self {
        Self {
            component,
            event,
            trace_id: None,
            error_code: None,
        }
    }

    pub fn with_trace_id(mut self, trace_id: &'a str) -> Self {
        self.trace_id = Some(trace_id);
        self
    }

    pub fn with_error_code(mut self, error_code: &'a str) -> Self {
        self.error_code = Some(error_code);
        self
    }
}

pub fn debug(fields: LogFields<'_>, summary: &str) {
    emit(Level::DEBUG, fields, summary);
}

pub fn info(fields: LogFields<'_>, summary: &str) {
    emit(Level::INFO, fields, summary);
}

pub fn warn(fields: LogFields<'_>, summary: &str) {
    emit(Level::WARN, fields, summary);
}

pub fn error(fields: LogFields<'_>, summary: &str) {
    emit(Level::ERROR, fields, summary);
}

const MAX_LOG_DETAIL_BYTES: usize = 200;

/// Redact, collapse control characters, and bound a free-form diagnostic detail
/// so it fits cleanly on one structured log line.
pub fn sanitize_detail(detail: &str) -> String {
    let redacted = redact_text(detail);
    let cleaned: String = redacted
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return "internal error".to_string();
    }
    if trimmed.len() <= MAX_LOG_DETAIL_BYTES {
        return trimmed.to_string();
    }
    let mut end = MAX_LOG_DETAIL_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim_end().to_string()
}

/// Log one stable diagnostic record without adding its free-form content.
pub fn error_info(info: &ErrorInfo) {
    let fields = LogFields::new("hub", "error")
        .with_trace_id(&info.trace_id)
        .with_error_code(&info.code);
    emit(Level::ERROR, fields, &info.message);
}

fn emit(level: Level, fields: LogFields<'_>, summary: &str) {
    let summary = redact_text(summary);
    macro_rules! record {
        ($event:ident) => {
            tracing::$event!(
                component = fields.component,
                event = fields.event,
                trace_id = fields.trace_id.unwrap_or("-"),
                error_code = fields.error_code.unwrap_or("-"),
                summary = %summary,
                "hub"
            )
        };
    }
    match level {
        Level::ERROR => record!(error),
        Level::WARN => record!(warn),
        Level::INFO => record!(info),
        Level::DEBUG => record!(debug),
        Level::TRACE => record!(trace),
    }
}

/// Write each formatted record exactly once to every enabled sink.
/// Daily UTC file selection with permission set before the nonblocking writer
/// appends any event. The tracing appender supplies the buffered worker.
struct PrivateLog {
    dir: PathBuf,
    date: time::Date,
    file: File,
}

impl PrivateLog {
    fn new(dir: PathBuf) -> io::Result<Self> {
        crate::state_acl::secure_state_directory(&dir).map_err(io::Error::other)?;
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("hub.jsonl.")
            {
                crate::state_acl::secure_state_file(&entry.path()).map_err(io::Error::other)?;
            }
        }
        let date = time::OffsetDateTime::now_utc().date();
        let file = Self::open(&dir, date)?;
        Ok(Self { dir, date, file })
    }

    fn open(dir: &std::path::Path, date: time::Date) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
            options.mode(0o600);
            let file = options.open(dir.join(format!("hub.jsonl.{date}")))?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            let path = dir.join(format!("hub.jsonl.{date}"));
            let file = options.open(&path)?;
            crate::state_acl::secure_state_file(&path).map_err(io::Error::other)?;
            Ok(file)
        }
    }

    fn roll(&mut self, date: time::Date) -> io::Result<()> {
        if date > self.date {
            self.file.flush()?;
            self.file = Self::open(&self.dir, date)?;
            self.date = date;
        }
        Ok(())
    }
}

impl Write for PrivateLog {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.roll(time::OffsetDateTime::now_utc().date())?;
        self.file.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[derive(Clone)]
struct FanoutWriter {
    stderr: bool,
    file: Arc<Mutex<NonBlocking>>,
}

impl io::Write for FanoutWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let mut first_error = None;
        if self.stderr {
            if let Err(error) = io::stderr().write_all(buffer) {
                first_error = Some(error);
            }
        }
        let mut file = self
            .file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Err(error) = file.write_all(buffer) {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(buffer.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut first_error = None;
        if self.stderr {
            if let Err(error) = io::stderr().flush() {
                first_error = Some(error);
            }
        }
        let mut file = self
            .file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Err(error) = file.flush() {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for FanoutWriter {
    type Writer = FanoutWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[cfg(unix)]
    #[test]
    fn active_and_rotated_logs_are_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempdir().unwrap();
        let mut writer = PrivateLog::new(dir.path().to_path_buf()).unwrap();
        writer.write_all(b"day one").unwrap();
        writer.roll(writer.date.next_day().unwrap()).unwrap();
        writer.write_all(b"day two").unwrap();
        let entries = std::fs::read_dir(dir.path())
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(entries.len(), 2);
        for entry in entries {
            assert_eq!(
                entry.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn reopening_logs_secures_prior_rotations_and_preserves_unrelated_files() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempdir().unwrap();
        let previous = dir.path().join("hub.jsonl.2000-01-01");
        let unrelated = dir.path().join("fixture-notes.txt");
        for path in [&previous, &unrelated] {
            std::fs::write(path, b"fixture").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        let _writer = PrivateLog::new(dir.path().to_path_buf()).unwrap();
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&previous), 0o600);
        assert_eq!(mode(&unrelated), 0o644);
        assert_eq!(std::fs::read(&previous).unwrap(), b"fixture");
    }

    fn log_file(directory: &std::path::Path) -> PathBuf {
        let mut entries = std::fs::read_dir(directory)
            .expect("log directory")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("hub.jsonl"))
            })
            .collect::<Vec<_>>();
        entries.sort();
        entries.pop().expect("log file was created")
    }

    #[test]
    fn json_logging_writes_one_redacted_record_per_event() {
        let directory = tempdir().expect("temporary directory");
        let config = LoggingConfig {
            log_dir: directory.path().to_path_buf(),
            level: LevelFilter::INFO,
            stderr: false,
        };
        let (subscriber, worker) = subscriber(&config).expect("subscriber builds");
        tracing::subscriber::with_default(subscriber, || {
            info(
                LogFields::new("runtime", "started"),
                "Hub started with password=hunter2",
            );
            error(
                LogFields::new("cloud", "connect_failed")
                    .with_trace_id("trace-1")
                    .with_error_code("cloud_connect_failed"),
                "Authorization: Bearer top-secret",
            );
        });
        drop(worker);

        let contents =
            std::fs::read_to_string(log_file(directory.path())).expect("log file is readable");
        let lines = contents.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 2);
        assert!(contents.contains("\"component\":\"runtime\""));
        assert!(contents.contains("\"event\":\"started\""));
        assert!(contents.contains("\"trace_id\":\"trace-1\""));
        assert!(contents.contains("\"error_code\":\"cloud_connect_failed\""));
        assert!(contents.contains("\"trace_id\":\"-\""));
        assert!(!contents.contains("hunter2"));
        assert!(!contents.contains("top-secret"));
        assert!(contents.contains("[REDACTED]"));
    }

    #[test]
    fn a_missing_log_directory_is_created() {
        let directory = tempdir().expect("temporary directory");
        let nested = directory.path().join("nested").join("hub-logs");
        let config = LoggingConfig::new(&nested);
        let (subscriber, worker) = subscriber(&config).expect("subscriber builds");
        drop(subscriber);
        drop(worker);
        assert!(nested.is_dir());
    }

    #[test]
    fn a_diagnostic_record_reaches_the_log_once_with_redaction() {
        use crate::observe::Diagnostics;
        use crate::runtime::ErrorLayer;

        let directory = tempdir().expect("temporary directory");
        let config = LoggingConfig {
            log_dir: directory.path().to_path_buf(),
            level: LevelFilter::INFO,
            stderr: false,
        };
        let (subscriber, worker) = subscriber(&config).expect("subscriber builds");
        tracing::subscriber::with_default(subscriber, || {
            let diagnostics = Diagnostics::new();
            diagnostics.record_error(
                "adapter_attach_failed",
                ErrorLayer::Adapter,
                None::<String>,
                "attach failed Authorization: Bearer top-secret",
            );
        });
        drop(worker);

        let contents =
            std::fs::read_to_string(log_file(directory.path())).expect("log file is readable");
        let lines = contents.lines().collect::<Vec<_>>();
        assert_eq!(
            lines.len(),
            1,
            "one diagnostic writes one record: {contents}"
        );
        assert!(contents.contains("\"event\":\"error\""));
        assert!(contents.contains("\"error_code\":\"adapter_attach_failed\""));
        assert!(!contents.contains("top-secret"));
        assert_eq!(contents.matches("[REDACTED]").count(), 1);
    }

    #[test]
    fn fields_keep_placeholders_for_missing_values() {
        let fields = LogFields::new("store", "open");
        assert_eq!(fields.component, "store");
        assert_eq!(fields.event, "open");
        assert!(fields.trace_id.is_none());
        assert!(fields.error_code.is_none());
    }
}
