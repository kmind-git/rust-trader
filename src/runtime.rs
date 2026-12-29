//! Installation-relative defaults and daily application logs for all binaries.
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use crate::fix::config::FixConfig;
use crate::fix::log::LogConfig;
use crate::fix::session::{Callback, Initiator, InitiatorConfig};

/// Packaged binaries live in ROOT/bin; Cargo builds locate their source root
/// from the executable's ancestors, never from the caller's working directory.
pub fn installation_root() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let parent = exe
        .parent()
        .ok_or_else(|| io::Error::other("executable has no parent"))?;
    if parent.file_name().is_some_and(|name| name == "bin") {
        return Ok(parent.parent().unwrap_or(parent).to_path_buf());
    }
    for candidate in parent.ancestors() {
        if candidate.join("Cargo.toml").is_file() && candidate.join("configs").is_dir() {
            return Ok(candidate.to_path_buf());
        }
    }
    Ok(parent.to_path_buf())
}

pub fn resolve(root: &Path, path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

pub struct RuntimeSettings {
    root: PathBuf,
    values: HashMap<String, String>,
}

impl RuntimeSettings {
    pub fn load(root: &Path) -> io::Result<Self> {
        let path = root.join("configs/runtime.env");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let mut values = HashMap::new();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once('=').ok_or_else(|| {
                io::Error::other(format!(
                    "{}:{}: expected KEY=value",
                    path.display(),
                    index + 1
                ))
            })?;
            let key = key.trim();
            if ![
                "RUST_LOG",
                "APP_LOG_PATH",
                "APP_LOG_RETENTION_DAYS",
                "FIX_LOG_RETENTION_DAYS",
                "BIND_IP",
                "FIX_PORT",
                "REST_PORT",
                "START_TIMEOUT",
                "STOP_TIMEOUT",
            ]
            .contains(&key)
            {
                return Err(io::Error::other(format!(
                    "{}:{}: unknown runtime setting {key}",
                    path.display(),
                    index + 1
                )));
            }
            if values
                .insert(key.to_string(), value.trim().to_string())
                .is_some()
            {
                return Err(io::Error::other(format!("duplicate runtime setting {key}")));
            }
        }
        let settings = Self {
            root: root.to_path_buf(),
            values,
        };
        for key in ["APP_LOG_RETENTION_DAYS", "FIX_LOG_RETENTION_DAYS"] {
            settings.days(key)?;
        }
        Ok(settings)
    }

    pub fn value(&self, key: &str, default: &str) -> String {
        self.configured_value(key)
            .unwrap_or_else(|| default.to_owned())
    }

    fn configured_value(&self, key: &str) -> Option<String> {
        std::env::var(key)
            .ok()
            .or_else(|| self.values.get(key).cloned())
    }

    /// FIX and REST share a bind address. Legacy installations default to IPv4 wildcard.
    pub fn bind_ip(&self) -> io::Result<IpAddr> {
        self.configured_value("BIND_IP")
            .map_or(Ok(Ipv4Addr::UNSPECIFIED.into()), |value| {
                value
                    .parse()
                    .map_err(|_| io::Error::other("BIND_IP must be an IPv4 or IPv6 address"))
            })
    }

    /// Only a default QuickFIX configuration inherits this optional port.
    pub fn fix_port(&self, configured_port: u16) -> io::Result<u16> {
        self.configured_value("FIX_PORT")
            .map_or(Ok(configured_port), |value| {
                value
                    .parse::<u16>()
                    .ok()
                    .filter(|&port| port != 0)
                    .ok_or_else(|| {
                        io::Error::other("FIX_PORT must be an integer between 1 and 65535")
                    })
            })
    }

    /// Load the shared connector settings used by the client and playback binaries.
    /// A user-supplied settings file can point to a separate exchange.
    pub fn connect_initiator(
        &self,
        binary: &str,
        explicit_settings: Option<&str>,
        sender_comp_id: &str,
        callback: Box<dyn Callback + Send>,
    ) -> Result<Initiator, String> {
        self.init_logging(binary)
            .map_err(|e| format!("unable to initialize application log: {e}"))?;
        let fallback = self.root.join("configs/qf_connector_settings");
        let fix_path =
            explicit_settings.map_or(fallback.to_string_lossy(), std::borrow::Cow::Borrowed);
        let config = FixConfig::load_file(&fix_path)
            .map_err(|e| format!("unable to load fix settings {fix_path}: {e}"))?;
        let settings = config
            .initiator(Some(sender_comp_id))
            .map_err(|e| e.to_string())?;
        FixConfig::validate_supported_runtime(&settings).map_err(|e| e.to_string())?;

        let section = "initiator [SESSION]";
        let required = |key| {
            settings
                .required(section, key)
                .map(str::to_owned)
                .map_err(|e| e.to_string())
        };
        let mut host = required("SocketConnectHost")?;
        let mut port = settings
            .required_u16(section, "SocketConnectPort")
            .map_err(|e| e.to_string())?;
        if explicit_settings.is_none() {
            let bind_ip = self.bind_ip().map_err(|e| e.to_string())?;
            if !bind_ip.is_unspecified() {
                host = bind_ip.to_string();
            }
            port = self.fix_port(port).map_err(|e| e.to_string())?;
        }
        let mut log = LogConfig::from_settings(&settings, &format!("logs/{binary}"))
            .map_err(|e| e.to_string())?;
        log.dir = resolve(&self.root, &log.dir).to_string_lossy().into_owned();
        let config = InitiatorConfig {
            sender_comp_id: required("SenderCompID")?,
            target_comp_id: required("TargetCompID")?,
            host,
            port,
            heart_bt_int: settings
                .required_u32(section, "HeartBtInt")
                .map_err(|e| e.to_string())?,
            log,
        };
        Initiator::connect(config, callback)
            .map_err(|e| format!("unable to connect to exchange: {e}"))
    }

    pub fn days(&self, key: &str) -> io::Result<u32> {
        self.value(key, "14")
            .parse()
            .map_err(|_| io::Error::other(format!("{key} must be a nonnegative integer")))
    }

    pub fn init_logging(&self, binary: &str) -> io::Result<()> {
        let log_path = self.value("APP_LOG_PATH", "logs/app");
        if log_path.trim().is_empty() {
            return Err(io::Error::other("APP_LOG_PATH must not be empty"));
        }
        let writer = DailyWriter::new(
            resolve(&self.root, log_path),
            binary,
            self.days("APP_LOG_RETENTION_DAYS")?,
        )?;
        let mut builder = env_logger::Builder::new();
        builder.parse_filters(&self.value("RUST_LOG", "info"));
        builder.format(|buf, record| {
            writeln!(
                buf,
                "{} {:<5} {}: {}",
                chrono::Local::now().format("%Y%m%d-%H:%M:%S%.3f"),
                record.level(),
                record.target(),
                record.args()
            )
        });
        builder.target(env_logger::Target::Pipe(Box::new(writer)));
        builder.try_init().map_err(io::Error::other)
    }
}

pub fn check_writable_dir(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    let probe = path.join(format!(".rust-trader-write-{}", std::process::id()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)?;
    drop(file);
    std::fs::remove_file(probe)
}

/// Fatal startup errors remain visible when filtering is off or stderr is
/// redirected, and also enter the daily application log when initialized.
pub fn fatal(message: &str) -> ! {
    log::error!("{message}");
    if !log::log_enabled!(log::Level::Error) || !io::stderr().is_terminal() {
        eprintln!("{message}");
    }
    std::process::exit(1)
}

struct DailyWriter {
    dir: PathBuf,
    binary: String,
    date: chrono::NaiveDate,
    retention: u32,
    file: File,
}

impl DailyWriter {
    fn new(dir: PathBuf, binary: &str, retention: u32) -> io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let date = chrono::Local::now().date_naive();
        let file = Self::open(&dir, binary, date)?;
        let writer = Self {
            dir,
            binary: binary.to_string(),
            date,
            retention,
            file,
        };
        writer.prune()?;
        Ok(writer)
    }

    fn open(dir: &Path, binary: &str, date: chrono::NaiveDate) -> io::Result<File> {
        OpenOptions::new()
            .append(true)
            .create(true)
            .open(dir.join(format!("{binary}-{date}.log")))
    }

    fn prune(&self) -> io::Result<()> {
        if self.retention == 0 {
            return Ok(());
        }
        let prefix = format!("{}-", self.binary);
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(day) = name
                .strip_prefix(&prefix)
                .and_then(|s| s.strip_suffix(".log"))
            else {
                continue;
            };
            if let Ok(day) = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d") {
                if self.date.signed_duration_since(day).num_days() >= i64::from(self.retention) {
                    std::fs::remove_file(entry.path())?;
                }
            }
        }
        Ok(())
    }
}

impl Write for DailyWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let today = chrono::Local::now().date_naive();
        if today != self.date {
            let file = Self::open(&self.dir, &self.binary, today)?;
            self.file = file;
            self.date = today;
            self.prune()?;
        }
        self.file.write_all(bytes)?;
        // Background stderr is an early-failure fallback; duplicating every
        // record there would grow the controller's launch-day console forever.
        if io::stderr().is_terminal() {
            io::stderr().write_all(bytes)?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Published only after both listeners bind. Normal exits remove it; supervisors
/// must also remove stale files after signals or crashes and validate the PID.
pub struct ReadyFile(PathBuf);
impl ReadyFile {
    pub fn create(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        writeln!(file, "{}", std::process::id())?;
        Ok(Self(path.to_path_buf()))
    }
}
impl Drop for ReadyFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The second column of trading commands and playback rows can be a quoted symbol.
pub fn command_fields(line: &str) -> Vec<&str> {
    let line = line.trim();
    if let Some((first, rest)) = line.split_once(char::is_whitespace) {
        if let Some(quoted) = rest.trim_start().strip_prefix('"') {
            if let Some((symbol, tail)) = quoted.split_once('"') {
                if symbol.contains(' ')
                    && (tail.is_empty() || tail.starts_with(char::is_whitespace))
                {
                    let mut fields = vec![first, symbol];
                    fields.extend(tail.split_whitespace());
                    return fields;
                }
            }
        }
    }
    line.split_whitespace().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_logs_rotate_and_prune_only_owned_dated_files() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-runs/app-log-unit")
            .join(format!(
                "{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap()
            ));
        std::fs::create_dir_all(&dir).unwrap();
        let old = chrono::Local::now().date_naive() - chrono::Duration::days(30);
        let expired = dir.join(format!("exchange-{old}.log"));
        let unrelated = dir.join(format!("client-{old}.log"));
        std::fs::write(&expired, "old").unwrap();
        std::fs::write(&unrelated, "keep").unwrap();
        let mut writer = DailyWriter::new(dir.clone(), "exchange", 14).unwrap();
        assert!(!expired.exists());
        assert!(unrelated.exists());
        // Simulate the writer's previous day; the write must reopen today's file.
        writer.date = old;
        writer.write_all(b"rotation check\n").unwrap();
        writer.flush().unwrap();
        let today = chrono::Local::now().date_naive();
        assert_eq!(writer.date, today);
        assert!(
            std::fs::read_to_string(dir.join(format!("exchange-{today}.log")))
                .unwrap()
                .contains("rotation check")
        );
    }
}
