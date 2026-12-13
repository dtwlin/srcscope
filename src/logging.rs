//! Optional diagnostic log file.
//!
//! Logging is off unless requested with `--log-file PATH` or the `SRCSCOPE_LOG`
//! environment variable (`error`, `warn`, `info`, `debug`, `trace`, or `off`; an empty
//! value counts as unset). With only `SRCSCOPE_LOG`, the log goes to `srcscope.log` in the
//! state directory. Only srcscope's
//! own messages are recorded, control characters are made visible so the file is safe to
//! print, and the file is created readable by its owner only. A log that grows past
//! [`ROTATE_BYTES`], at startup or while running, is renamed to `<name>.old` and started
//! afresh, so it never takes much more than twice that space.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use log::{LevelFilter, Log, Metadata, Record};

/// Size at which the log file is rotated to `<name>.old`.
const ROTATE_BYTES: u64 = 8 << 20;

struct FileLogger {
    level: LevelFilter,
    out: Mutex<LogFile>,
}

/// The open log file and its rotation state.
struct LogFile {
    path: PathBuf,
    /// `None` once rotation failed: logging stops rather than growing without bound.
    file: Option<File>,
    /// Bytes in the current file, or `None` for FIFOs and devices, which are never rotated.
    size: Option<u64>,
    limit: u64,
}

impl LogFile {
    fn open(path: &Path, limit: u64) -> std::io::Result<LogFile> {
        if std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > limit) {
            let _ = std::fs::rename(path, old_path(path));
        }
        let file = open_append(path)?;
        let meta = file.metadata()?;
        let size = meta.is_file().then_some(meta.len());
        Ok(LogFile { path: path.to_path_buf(), file: Some(file), size, limit })
    }

    fn write(&mut self, line: &[u8]) {
        let Some(file) = &mut self.file else { return };
        if file.write_all(line).is_err() {
            return;
        }
        if let Some(size) = &mut self.size {
            *size += line.len() as u64;
            if *size > self.limit {
                self.rotate();
            }
        }
    }

    /// Renames the full log to `<name>.old` and continues in a new file. If that does not
    /// yield a small file (rename or open failed), logging stops.
    fn rotate(&mut self) {
        self.file = None;
        let _ = std::fs::rename(&self.path, old_path(&self.path));
        if let Ok(file) = open_append(&self.path)
            && let Ok(meta) = file.metadata()
            && meta.len() < self.limit
        {
            self.size = Some(meta.len());
            self.file = Some(file);
        }
    }
}

impl Log for FileLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= self.level && metadata.target().starts_with("srcscope")
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        // Format before locking: nothing that can panic runs while the lock is held, so the
        // panic hook can always log.
        let line = format!(
            "{} {:<5} [{}] {}: {}\n",
            utc_timestamp(SystemTime::now()),
            record.level(),
            std::thread::current().name().unwrap_or("unnamed"),
            record.target(),
            crate::text::sanitize_inline(&record.args().to_string())
        );
        if let Ok(mut out) = self.out.lock() {
            out.write(line.as_bytes());
        }
    }

    fn flush(&self) {
        if let Ok(mut out) = self.out.lock()
            && let Some(file) = &mut out.file
        {
            let _ = file.flush();
        }
    }
}

/// Parses a level name as accepted by `SRCSCOPE_LOG`.
pub fn parse_level(name: &str) -> Option<LevelFilter> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "off" | "0" => LevelFilter::Off,
        "error" => LevelFilter::Error,
        "warn" | "warning" => LevelFilter::Warn,
        "info" | "1" => LevelFilter::Info,
        "debug" => LevelFilter::Debug,
        "trace" => LevelFilter::Trace,
        _ => return None,
    })
}

/// The logging that [`init`] sets up.
#[derive(Debug, PartialEq)]
struct Plan {
    level: LevelFilter,
    path: PathBuf,
    /// Created (owner-only) before the log is opened: the state directory when the log
    /// goes there. The directory of a `--log-file` path must already exist.
    create_dir: Option<PathBuf>,
}

/// Decides from the `SRCSCOPE_LOG` value, the `--log-file` path, and the state directory
/// whether to log, at which level, and where. `Ok(None)` means logging is off. Kept free
/// of the process environment so tests can call it.
fn plan(env: Option<&str>, path_override: Option<&Path>, state_dir: Option<&Path>) -> Result<Option<Plan>, String> {
    // An empty value is a common way to clear a variable (`SRCSCOPE_LOG= srcscope`).
    let level = match env.filter(|v| !v.trim().is_empty()) {
        Some(v) => parse_level(v)
            .ok_or_else(|| format!("SRCSCOPE_LOG={v}: unknown level (use error, warn, info, debug, trace, or off)"))?,
        None if path_override.is_some() => LevelFilter::Info,
        None => return Ok(None),
    };
    if level == LevelFilter::Off {
        return Ok(None);
    }
    Ok(Some(match path_override {
        Some(p) => Plan { level, path: p.to_path_buf(), create_dir: None },
        None => {
            let dir = state_dir.ok_or("SRCSCOPE_LOG: no state directory ($HOME is not set)")?;
            Plan { level, path: dir.join("srcscope.log"), create_dir: Some(dir.to_path_buf()) }
        }
    }))
}

/// Starts logging when requested. Returns the log file path when logging is on, or a
/// message for the status bar when the request cannot be honored.
pub fn init(path_override: Option<&Path>) -> Result<Option<PathBuf>, String> {
    let env = std::env::var("SRCSCOPE_LOG").ok();
    let state_dir = crate::config::state_dir();
    let Some(Plan { level, path, create_dir }) = plan(env.as_deref(), path_override, state_dir.as_deref())? else {
        return Ok(None);
    };
    if let Some(dir) = create_dir {
        crate::util::create_private_dir(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let out =
        LogFile::open(&path, ROTATE_BYTES).map_err(|e| format!("cannot open log file {}: {e}", path.display()))?;
    // The logger lives for the rest of the process.
    let logger: &'static FileLogger = Box::leak(Box::new(FileLogger { level, out: Mutex::new(out) }));
    log::set_logger(logger).map_err(|e| e.to_string())?;
    log::set_max_level(level);
    Ok(Some(path))
}

fn old_path(path: &Path) -> PathBuf {
    let mut old = path.as_os_str().to_owned();
    old.push(".old");
    PathBuf::from(old)
}

fn open_append(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` (UTC) without a date-time dependency.
pub fn utc_timestamp(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn timestamps_are_utc_iso8601() {
        assert_eq!(utc_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        assert_eq!(utc_timestamp(UNIX_EPOCH + Duration::from_secs(951_782_400)), "2000-02-29T00:00:00.000Z");
        assert_eq!(utc_timestamp(UNIX_EPOCH + Duration::from_millis(1_700_000_000_123)), "2023-11-14T22:13:20.123Z");
        assert_eq!(utc_timestamp(UNIX_EPOCH + Duration::from_secs(4_102_444_799)), "2099-12-31T23:59:59.000Z");
    }

    #[test]
    fn level_names() {
        assert_eq!(parse_level(" Debug "), Some(LevelFilter::Debug));
        assert_eq!(parse_level("warning"), Some(LevelFilter::Warn));
        assert_eq!(parse_level("off"), Some(LevelFilter::Off));
        assert_eq!(parse_level("verbose"), None);
    }

    const STATE: &str = "/state/srcscope";
    const FILE: &str = "/logs/x.log";

    fn planned(level: LevelFilter, path: &str, create_dir: Option<&str>) -> Result<Option<Plan>, String> {
        Ok(Some(Plan { level, path: path.into(), create_dir: create_dir.map(PathBuf::from) }))
    }

    #[test]
    fn logging_is_off_unless_requested() {
        let (state, file) = (Some(Path::new(STATE)), Some(Path::new(FILE)));
        assert_eq!(plan(None, None, state), Ok(None));
        assert_eq!(plan(Some("off"), file, state), Ok(None), "`off` overrides --log-file");
        for blank in ["", "  ", "\t\n"] {
            assert_eq!(plan(Some(blank), None, state), Ok(None), "{blank:?} counts as unset");
            assert_eq!(
                plan(Some(blank), file, state),
                planned(LevelFilter::Info, FILE, None),
                "{blank:?} with --log-file"
            );
        }
    }

    #[test]
    fn log_level_and_location_follow_the_request() {
        let (state, file) = (Some(Path::new(STATE)), Some(Path::new(FILE)));
        assert_eq!(plan(None, file, state), planned(LevelFilter::Info, FILE, None), "--log-file alone logs at info");
        let in_state_dir = format!("{STATE}/srcscope.log");
        assert_eq!(plan(Some("debug"), None, state), planned(LevelFilter::Debug, &in_state_dir, Some(STATE)));
        assert_eq!(plan(Some("trace"), file, None), planned(LevelFilter::Trace, FILE, None), "no state dir needed");
    }

    #[test]
    fn unusable_logging_requests_are_reported() {
        let (state, file) = (Some(Path::new(STATE)), Some(Path::new(FILE)));
        for path in [None, file] {
            let err = plan(Some("verbose"), path, state).unwrap_err();
            assert!(err.contains("verbose"), "{err}");
            for level in ["error", "warn", "info", "debug", "trace", "off"] {
                assert!(err.contains(level), "the valid levels should include `{level}`: {err}");
            }
        }
        let err = plan(Some("debug"), None, None).unwrap_err();
        assert!(err.contains("no state directory"), "{err}");
    }

    #[test]
    fn logger_sanitizes_filters_and_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("srcscope.log");
        std::fs::write(&path, vec![b'x'; (ROTATE_BYTES + 1) as usize]).unwrap();
        let out = LogFile::open(&path, ROTATE_BYTES).unwrap();
        let logger = FileLogger { level: LevelFilter::Info, out: Mutex::new(out) };
        assert!(old_path(&path).exists(), "an oversized log is rotated");
        let rec = |target: &'static str, level, msg: &'static str| {
            logger.log(&Record::builder().args(format_args!("{msg}")).level(level).target(target).build());
        };
        rec("srcscope::index", log::Level::Warn, "bad \x1b[31mname\n");
        rec("srcscope::index", log::Level::Debug, "too verbose");
        rec("ignore::walk", log::Level::Warn, "dependency noise");
        logger.flush();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("WARN") && text.contains("srcscope::index"), "{text}");
        assert!(!text.contains('\x1b'), "control characters must not reach the log: {text:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn log_is_rotated_while_running_and_stays_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("srcscope.log");
        let logger = FileLogger { level: LevelFilter::Info, out: Mutex::new(LogFile::open(&path, 1024).unwrap()) };
        for i in 0..200 {
            logger.log(
                &Record::builder()
                    .args(format_args!("message number {i} with some padding"))
                    .level(log::Level::Info)
                    .target("srcscope::test")
                    .build(),
            );
        }
        let current = std::fs::metadata(&path).unwrap().len();
        let old = std::fs::metadata(old_path(&path)).unwrap().len();
        assert!(current <= 1024 + 200 && old <= 1024 + 200, "current={current} old={old}");
        let text = std::fs::read_to_string(old_path(&path)).unwrap() + &std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("message number 199"), "the newest message is kept");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn logging_stops_when_rotation_cannot_make_room() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("srcscope.log");
        let mut out = LogFile::open(&path, 64).unwrap();
        // A non-empty directory where the `.old` file should go makes the rename fail.
        std::fs::create_dir(old_path(&path)).unwrap();
        std::fs::write(old_path(&path).join("keep"), "x").unwrap();
        out.write(&[b'a'; 100]);
        assert!(out.file.is_none(), "logging must stop instead of growing past the limit");
        out.write(&[b'b'; 100]);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 100);
    }
}
