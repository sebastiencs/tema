use std::os::unix::prelude::OpenOptionsExt;

/// When false, suppresses high-frequency logs: seat events,
/// Wayland protocol trace (in/out), per-frame EGL fence,
/// DRM cursor plane chatter.
pub const ENABLE_NOISY_LOG: bool = false;

struct MyLogger {
    file: Option<std::fs::File>,
    /// Monotonic clock origin for easy delta between log lines (e.g. client commits).
    start: std::time::Instant,
    max_level: log::LevelFilter,
}

fn parse_log_level(raw: Option<&str>) -> log::LevelFilter {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return log::LevelFilter::Trace;
    };
    match raw.to_ascii_lowercase().as_str() {
        "off" | "none" => log::LevelFilter::Off,
        "error" => log::LevelFilter::Error,
        "warn" | "warning" => log::LevelFilter::Warn,
        "info" => log::LevelFilter::Info,
        "debug" => log::LevelFilter::Debug,
        "trace" => log::LevelFilter::Trace,
        _ => log::LevelFilter::Trace,
    }
}

impl MyLogger {
    #[allow(unused)]
    fn new(max_level: log::LevelFilter) -> std::io::Result<Self> {
        let start = std::time::Instant::now();
        return Ok(Self { file: None, start, max_level });

        if crate::utils::is_x11() {
            return Ok(Self { file: None, start, max_level });
        }

        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open("/tmp/wayland.log")?;

        let file = Some(file);
        // let file = None;

        redirect_to_file(file.as_ref())?;
        Ok(Self { file, start, max_level })
    }
}

#[cfg(not(test))]
fn redirect_to_file(file: Option<&std::fs::File>) -> std::io::Result<()> {
    use std::{
        mem,
        os::fd::{FromRawFd, OwnedFd},
    };

    use nix::fcntl::OFlag;

    let Some(file) = file else { return Ok(()) };

    // `dup3` replaces the destination. Dropping the `OwnedFd` it writes
    // through would close stdout or stderr, so that owner is forgotten.
    for slot in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        let mut installed = unsafe { OwnedFd::from_raw_fd(slot) };
        let result = nix::unistd::dup3(file, &mut installed, OFlag::O_CLOEXEC);
        mem::forget(installed);
        result?;
    }
    Ok(())
}

#[cfg(test)]
fn redirect_to_file(_: Option<&std::fs::File>) -> std::io::Result<()> {
    Ok(())
}

impl log::Log for MyLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= self.max_level
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        use owo_colors::{OwoColorize, Style};

        let mono = self.start.elapsed();
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();

        let target = record.target();
        let target = target.strip_prefix("state_management::").unwrap_or(target);
        let target = target.on_black().bright_black();

        let level_style = Style::new();
        let level_style = match record.level() {
            log::Level::Error => level_style.red().bold(),
            log::Level::Warn => level_style.yellow(),
            log::Level::Info => level_style.green(),
            log::Level::Debug => level_style.blue(),
            log::Level::Trace => level_style.cyan(),
        };

        eprintln!(
            "[t+{:>5}.{:03}s | unix.{:}.{:03}] [{:5}] {}{}{} {}",
            mono.as_secs(),
            mono.subsec_millis(),
            wall.as_secs(),
            wall.subsec_millis(),
            record.level().style(level_style),
            "[".on_black().bright_black(),
            target,
            "]".on_black().bright_black(),
            record.args()
        );
    }

    fn flush(&self) {
        use std::io::Write;
        let _ = std::io::stderr().flush();
        if let Some(file) = &self.file {
            let _ = file.sync_all();
        }
    }
}

#[cfg(test)]
fn is_initialized() -> bool {
    use std::sync::atomic::AtomicBool;

    static IS_INITIALIZED: AtomicBool = AtomicBool::new(false);

    IS_INITIALIZED.swap(true, std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(test))]
fn is_initialized() -> bool {
    false
}

pub fn install() -> std::io::Result<()> {
    if is_initialized() {
        return Ok(());
    }

    let rust_log = std::env::var("RUST_LOG").ok();
    let max_level = parse_log_level(rust_log.as_deref());
    let logger = MyLogger::new(max_level)?;
    log::set_boxed_logger(Box::new(logger))
        .map_err(|error| std::io::Error::other(format!("logger was already installed: {error}")))?;
    log::set_max_level(max_level);
    Ok(())

    // let mut builder = Builder::from_default_env();

    // builder
    //     .format_module_path(false)
    //     .format_target(false)
    //     .filter(None, log::LevelFilter::Trace)
    //     .init();
}

#[cfg(test)]
mod tests {
    #[test]
    fn flush_does_not_fail_when_logging_stays_on_stderr() {
        super::install().expect("logger");
        log::info!("flush");
        log::logger().flush();
    }

    #[test]
    fn parse_log_level_respects_rust_log_and_defaults_to_trace() {
        assert_eq!(super::parse_log_level(None), log::LevelFilter::Trace);
        assert_eq!(super::parse_log_level(Some("")), log::LevelFilter::Trace);
        assert_eq!(super::parse_log_level(Some("off")), log::LevelFilter::Off);
        assert_eq!(super::parse_log_level(Some("NONE")), log::LevelFilter::Off);
        assert_eq!(super::parse_log_level(Some("error")), log::LevelFilter::Error);
        assert_eq!(super::parse_log_level(Some("Warn")), log::LevelFilter::Warn);
        assert_eq!(super::parse_log_level(Some("info")), log::LevelFilter::Info);
        assert_eq!(super::parse_log_level(Some("debug")), log::LevelFilter::Debug);
        assert_eq!(super::parse_log_level(Some("trace")), log::LevelFilter::Trace);
        assert_eq!(super::parse_log_level(Some("bogus")), log::LevelFilter::Trace);
    }
}
