//! QuickFIX-compatible session settings.
//!
//! The settings format follows the part of QuickFIX's settings grammar that
//! this application consumes: one `[DEFAULT]` section and zero or more
//! `[SESSION]` sections. Values in a session override values from `[DEFAULT]`;
//! values are never flattened across sessions. Parsing validates values up
//! front so a process cannot silently run with a fallback after a typo.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::BufRead;

/// Keys understood by this implementation. `Logging`, `DynamicSessions` and
/// `TargetCompIDs` are project extensions documented in README/ADR-0005/6.
const KNOWN_KEYS: &[&str] = &[
    "ConnectionType",
    "BeginString",
    "SenderCompID",
    "TargetCompID",
    "SocketAcceptPort",
    "SocketConnectHost",
    "SocketConnectPort",
    "HeartBtInt",
    "ResetOnLogout",
    "ResetOnDisconnect",
    "PersistMessages",
    "UseDataDictionary",
    "DataDictionary",
    "FileLogPath",
    "Logging",
    "DynamicSessions",
    "TargetCompIDs",
    "FillPolicy",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Io(String),
    Invalid {
        line: usize,
        message: String,
    },
    UnknownKey {
        line: usize,
        key: String,
    },
    DuplicateKey {
        line: usize,
        key: String,
        section: String,
    },
    Missing {
        section: String,
        key: String,
    },
    Unsupported {
        key: String,
        value: String,
        message: String,
    },
}

impl ConfigError {
    fn invalid(line: usize, message: impl Into<String>) -> Self {
        Self::Invalid {
            line,
            message: message.into(),
        }
    }

    fn missing(section: &str, key: &str) -> Self {
        Self::Missing {
            section: section.into(),
            key: key.into(),
        }
    }

    fn unsupported(key: &str, value: &str, message: &str) -> Self {
        Self::Unsupported {
            key: key.into(),
            value: value.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Io(message) => write!(f, "unable to read FIX settings: {message}"),
            ConfigError::Invalid { line, message } => {
                write!(f, "invalid FIX settings at line {line}: {message}")
            }
            ConfigError::UnknownKey { line, key } => {
                write!(f, "unknown FIX setting {key:?} at line {line}")
            }
            ConfigError::DuplicateKey { line, key, section } => {
                write!(f, "duplicate setting {key:?} in {section} at line {line}")
            }
            ConfigError::Missing { section, key } => {
                write!(f, "missing required setting {key:?} in {section}")
            }
            ConfigError::Unsupported {
                key,
                value,
                message,
            } => {
                write!(f, "unsupported value {value:?} for {key}: {message}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<std::io::Error> for ConfigError {
    fn from(value: std::io::Error) -> Self {
        ConfigError::Io(value.to_string())
    }
}

/// A resolved QuickFIX settings map. `FixConfig::session` returns this type
/// after applying DEFAULT inheritance and SESSION overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionSettings {
    pub settings: HashMap<String, String>,
}

impl SessionSettings {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.settings.get(key).map(String::as_str)
    }

    pub fn get_or(&self, key: &str, default: &str) -> String {
        self.get(key).unwrap_or(default).to_string()
    }

    pub fn required(&self, section: &str, key: &str) -> Result<&str, ConfigError> {
        self.get(key)
            .ok_or_else(|| ConfigError::missing(section, key))
    }

    /// Parse a QuickFIX boolean. QuickFIX settings use uppercase Y/N; other
    /// spellings are rejected rather than treated as false.
    pub fn bool(&self, key: &str, default: bool) -> Result<bool, ConfigError> {
        self.get(key)
            .map_or(Ok(default), |value| parse_bool(key, value))
    }

    pub fn required_bool(&self, section: &str, key: &str) -> Result<bool, ConfigError> {
        parse_bool(key, self.required(section, key)?)
    }

    pub fn u16(&self, key: &str, default: u16) -> Result<u16, ConfigError> {
        self.get(key)
            .map_or(Ok(default), |value| parse_u16(key, value))
    }

    pub fn required_u16(&self, section: &str, key: &str) -> Result<u16, ConfigError> {
        parse_u16(key, self.required(section, key)?)
    }

    pub fn u32(&self, key: &str, default: u32) -> Result<u32, ConfigError> {
        self.get(key)
            .map_or(Ok(default), |value| parse_u32(key, value))
    }

    pub fn required_u32(&self, section: &str, key: &str) -> Result<u32, ConfigError> {
        parse_u32(key, self.required(section, key)?)
    }

    fn validate_allowed(
        &self,
        key: &str,
        allowed: &[&str],
        message: &str,
    ) -> Result<(), ConfigError> {
        if let Some(value) = self.get(key).filter(|value| !allowed.contains(value)) {
            return Err(ConfigError::unsupported(key, value, message));
        }
        Ok(())
    }
}

fn parse_bool(key: &str, value: &str) -> Result<bool, ConfigError> {
    match value {
        "Y" => Ok(true),
        "N" => Ok(false),
        _ => Err(ConfigError::unsupported(key, value, "expected Y or N")),
    }
}

fn parse_u16(key: &str, value: &str) -> Result<u16, ConfigError> {
    let error = |message| ConfigError::unsupported(key, value, message);
    match value.parse() {
        Ok(0) => Err(error("port must be between 1 and 65535")),
        Ok(port) => Ok(port),
        Err(_) => Err(error("expected an unsigned 16-bit integer")),
    }
}

fn parse_u32(key: &str, value: &str) -> Result<u32, ConfigError> {
    let error = |message| ConfigError::unsupported(key, value, message);
    match value.parse() {
        Ok(0) if key == "HeartBtInt" => Err(error("must be greater than zero")),
        Ok(number) => Ok(number),
        Err(_) => Err(error("expected an unsigned 32-bit integer")),
    }
}

/// Parsed settings file. `defaults` contains only `[DEFAULT]` values and
/// `sessions` contains only the values written in each `[SESSION]` block.
/// Use [`FixConfig::session`] for a resolved map.
#[derive(Debug, Clone, Default)]
pub struct FixConfig {
    pub defaults: SessionSettings,
    pub sessions: Vec<SessionSettings>,
}

impl FixConfig {
    pub fn load<R: BufRead>(reader: R) -> Result<FixConfig, ConfigError> {
        let mut config = Self::default();
        let mut section = None;

        for (line_index, raw_line) in reader.lines().enumerate() {
            let line_number = line_index + 1;
            let invalid = |message: &str| ConfigError::invalid(line_number, message);
            let raw_line = raw_line?;
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
                continue;
            }
            if line.starts_with('[') {
                section = Some(match line {
                    "[DEFAULT]" => (&mut config.defaults, "[DEFAULT]"),
                    "[SESSION]" => (
                        config.sessions.push_mut(SessionSettings::default()),
                        "[SESSION]",
                    ),
                    _ if !line.ends_with(']') => {
                        return Err(invalid("section header must end with ]"))
                    }
                    _ => {
                        return Err(ConfigError::invalid(
                            line_number,
                            format!(
                                "unsupported section {line:?}; expected [DEFAULT] or [SESSION]"
                            ),
                        ));
                    }
                });
                continue;
            }

            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| invalid("setting must use key=value syntax"))?;
            let key = key.trim();
            let value = value.trim();
            if key.is_empty() {
                return Err(invalid("setting key must not be empty"));
            }
            if value.is_empty() {
                return Err(ConfigError::invalid(
                    line_number,
                    format!("setting {key:?} must not be empty"),
                ));
            }
            if !KNOWN_KEYS.contains(&key) {
                return Err(ConfigError::UnknownKey {
                    line: line_number,
                    key: key.to_string(),
                });
            }

            let (target, name) = section
                .as_mut()
                .ok_or_else(|| invalid("setting appears before [DEFAULT] or [SESSION]"))?;
            if target.settings.insert(key.into(), value.into()).is_some() {
                return Err(ConfigError::DuplicateKey {
                    line: line_number,
                    key: key.to_string(),
                    section: name.to_string(),
                });
            }
        }

        config.validate_values()?;
        Ok(config)
    }

    pub fn load_file(path: &str) -> Result<FixConfig, ConfigError> {
        let file = std::fs::File::open(path)?;
        Self::load(std::io::BufReader::new(file))
    }

    /// Resolve one `[SESSION]` block by inheriting all DEFAULT values and
    /// applying its session-specific overrides.
    pub fn session(&self, index: usize) -> Option<SessionSettings> {
        self.sessions
            .get(index)
            .map(|session| self.resolve(session))
    }

    pub fn resolved_sessions(&self) -> Vec<SessionSettings> {
        self.sessions
            .iter()
            .map(|session| self.resolve(session))
            .collect()
    }

    fn resolve(&self, session: &SessionSettings) -> SessionSettings {
        let mut resolved = self.defaults.clone();
        resolved.settings.extend(
            session
                .settings
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        resolved
    }

    fn session_value<'a>(&'a self, session: &'a SessionSettings, key: &str) -> Option<&'a str> {
        session.get(key).or_else(|| self.defaults.get(key))
    }

    fn sessions_with_role(&self, role: &'static str) -> impl Iterator<Item = &SessionSettings> {
        self.sessions
            .iter()
            .filter(move |session| self.session_value(session, "ConnectionType") == Some(role))
    }

    /// Resolve the single acceptor session. Multiple acceptors are an
    /// explicit configuration error so a binary cannot pick one silently.
    pub fn acceptor(&self) -> Result<SessionSettings, ConfigError> {
        self.unique_session(
            "acceptor",
            None,
            "multiple acceptor sessions are not supported by this binary",
        )
    }

    /// Resolve all declared acceptor sessions in file order. A listener may
    /// serve several QuickFIX sessions on one socket; callers should use the
    /// returned identities for admission and reject incompatible ports or
    /// protocol versions before starting it.
    pub fn acceptors(&self) -> Vec<SessionSettings> {
        self.sessions_with_role("acceptor")
            .map(|session| self.resolve(session))
            .collect()
    }

    /// Resolve one initiator session. `sender_comp_id` selects among multiple
    /// configured initiators when the command line supplies `-id`.
    pub fn initiator(&self, sender_comp_id: Option<&str>) -> Result<SessionSettings, ConfigError> {
        self.unique_session(
            "initiator",
            sender_comp_id,
            "multiple initiator sessions match; specify -id",
        )
    }

    pub fn initiators(&self) -> Vec<SessionSettings> {
        self.sessions_with_role("initiator")
            .map(|session| self.resolve(session))
            .collect()
    }

    /// Validate settings for the in-memory session engine, which resets on
    /// logout and disconnect and uses the built-in FIX dictionary.
    pub fn validate_supported_runtime(settings: &SessionSettings) -> Result<(), ConfigError> {
        for (key, default, expected, message) in [
            (
                "PersistMessages",
                true,
                false,
                "message persistence is not implemented; use PersistMessages=N",
            ),
            (
                "ResetOnDisconnect",
                false,
                true,
                "non-resetting disconnect recovery is not implemented; use ResetOnDisconnect=Y",
            ),
            (
                "ResetOnLogout",
                false,
                true,
                "non-resetting logout recovery is not implemented; use ResetOnLogout=Y",
            ),
            (
                "UseDataDictionary",
                true,
                true,
                "the built-in FIX.4.2 dictionary is required; use UseDataDictionary=Y",
            ),
        ] {
            let actual = settings.bool(key, default)?;
            if actual != expected {
                let value = if actual { "Y" } else { "N" };
                return Err(ConfigError::unsupported(key, value, message));
            }
        }
        settings.validate_allowed(
            "DataDictionary",
            &["FIX42.xml", "builtin"],
            "only the built-in FIX.4.2 profile is supported",
        )
    }

    /// Compatibility accessor for callers that only need DEFAULT values.
    /// New code should resolve a session first.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.defaults.get(key)
    }

    pub fn get_or(&self, key: &str, default: &str) -> String {
        self.get(key).unwrap_or(default).to_string()
    }

    fn unique_session(
        &self,
        role: &'static str,
        sender: Option<&str>,
        multiple_message: &str,
    ) -> Result<SessionSettings, ConfigError> {
        let mut matching = self.sessions_with_role(role).filter(|session| {
            sender.is_none_or(|sender| self.session_value(session, "SenderCompID") == Some(sender))
        });
        let session = matching
            .next()
            .ok_or_else(|| ConfigError::missing("[SESSION]", &format!("{role} session")))?;
        if matching.next().is_some() {
            return Err(ConfigError::invalid(0, multiple_message));
        }
        Ok(self.resolve(session))
    }

    fn validate_values(&self) -> Result<(), ConfigError> {
        // The DEFAULT values are checked once before checking SESSION overrides.
        for settings in std::iter::once(&self.defaults).chain(&self.sessions) {
            settings.validate_allowed(
                "ConnectionType",
                &["acceptor", "initiator"],
                "expected acceptor or initiator",
            )?;
            settings.validate_allowed(
                "BeginString",
                &["FIX.4.2"],
                "only the FIX.4.2 profile is implemented",
            )?;
            for key in [
                "ResetOnLogout",
                "ResetOnDisconnect",
                "PersistMessages",
                "UseDataDictionary",
                "Logging",
                "DynamicSessions",
            ] {
                settings.bool(key, false)?;
            }
            settings.u32("HeartBtInt", 1)?;
            for key in ["SocketAcceptPort", "SocketConnectPort"] {
                settings.u16(key, 1)?;
            }
            for key in ["SenderCompID", "TargetCompID"] {
                if let Some(value) = settings.get(key) {
                    validate_comp_id(key, value)?;
                }
            }
            if let Some(value) = settings.get("TargetCompIDs") {
                for target in value.split(',') {
                    let target = target.trim();
                    if target.is_empty() {
                        return Err(ConfigError::unsupported(
                            "TargetCompIDs",
                            value,
                            "comma-separated IDs must not contain empty entries",
                        ));
                    }
                    validate_comp_id("TargetCompIDs", target)?;
                }
            }
        }

        // FillPolicy is process-wide and belongs in DEFAULT (tiered plan §3.6).
        self.defaults.validate_allowed(
            "FillPolicy",
            &["Real", "Tiered"],
            "expected Real or Tiered in [DEFAULT]",
        )?;
        if let Some(value) = self
            .sessions
            .iter()
            .find_map(|session| session.get("FillPolicy"))
        {
            return Err(ConfigError::unsupported(
                "FillPolicy",
                value,
                "FillPolicy may only appear in [DEFAULT]",
            ));
        }

        let mut identities = HashSet::new();
        for (index, session) in self.sessions.iter().enumerate() {
            let section = || format!("[SESSION] #{index}");
            let get = |key| self.session_value(session, key);
            let required = |key| get(key).ok_or_else(|| ConfigError::missing(&section(), key));
            required("ConnectionType")?;
            let begin = required("BeginString")?;
            if let (Some(sender), Some(target)) = (get("SenderCompID"), get("TargetCompID")) {
                let identity = format!("{begin}|{sender}|{target}");
                if !identities.insert(identity) {
                    return Err(ConfigError::invalid(
                        0,
                        format!("duplicate QuickFIX session identity in {}", section()),
                    ));
                }
            }
        }
        Ok(())
    }
}

fn validate_comp_id(key: &str, value: &str) -> Result<(), ConfigError> {
    if value.is_empty() || value.len() > 64 || value.bytes().any(|byte| !byte.is_ascii_graphic()) {
        return Err(ConfigError::unsupported(
            key,
            value,
            "CompID must be 1-64 ASCII non-whitespace printable characters",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_policy_accepts_exact_default_values_and_inherits() {
        let data = "[DEFAULT]
ConnectionType=acceptor
BeginString=FIX.4.2
FillPolicy=Tiered
[SESSION]
SenderCompID=GOX
TargetCompID=CLIENT
SocketAcceptPort=5001
";
        let cfg = FixConfig::load(data.as_bytes()).unwrap();
        assert_eq!(cfg.defaults.get("FillPolicy"), Some("Tiered"));
        // resolved sessions see the inherited default without a session entry
        assert_eq!(cfg.session(0).unwrap().get("FillPolicy"), Some("Tiered"));
    }

    #[test]
    fn fill_policy_rejects_unknown_values_case_sensitively() {
        for bad in ["tiered", "REAL", "Sim", "Auto"] {
            let data = format!(
                "[DEFAULT]
ConnectionType=acceptor
BeginString=FIX.4.2
FillPolicy={bad}
[SESSION]
SenderCompID=GOX
TargetCompID=CLIENT
SocketAcceptPort=5001
"
            );
            match FixConfig::load(data.as_bytes()) {
                Err(ConfigError::Unsupported { key, .. }) => assert_eq!(key, "FillPolicy"),
                other => panic!("FillPolicy={bad} should be rejected, got {other:?}"),
            }
        }
    }

    #[test]
    fn fill_policy_rejects_session_scope_even_when_matching_default() {
        let data = "[DEFAULT]
ConnectionType=acceptor
BeginString=FIX.4.2
FillPolicy=Real
[SESSION]
SenderCompID=GOX
TargetCompID=CLIENT
SocketAcceptPort=5001
FillPolicy=Real
";
        match FixConfig::load(data.as_bytes()) {
            Err(ConfigError::Unsupported { key, message, .. }) => {
                assert_eq!(key, "FillPolicy");
                assert!(message.contains("[DEFAULT]"));
            }
            other => panic!("session-scoped FillPolicy should be rejected, got {other:?}"),
        }
    }

    #[test]
    fn default_values_are_inherited_and_session_values_override() {
        let data = "[DEFAULT]\nConnectionType=initiator\nBeginString=FIX.4.2\nSocketConnectHost=localhost\nSocketConnectPort=5001\nHeartBtInt=30\nLogging=Y\n[SESSION]\nSenderCompID=CLIENT\nTargetCompID=GOX\n[SESSION]\nSenderCompID=PLAYBACK\nTargetCompID=GOX\nHeartBtInt=5\n";
        let cfg = FixConfig::load(data.as_bytes()).unwrap();
        assert_eq!(cfg.sessions.len(), 2);
        let first = cfg.session(0).unwrap();
        let second = cfg.session(1).unwrap();
        assert_eq!(first.get("HeartBtInt"), Some("30"));
        assert_eq!(second.get("HeartBtInt"), Some("5"));
        assert_eq!(first.get("BeginString"), Some("FIX.4.2"));
    }

    #[test]
    fn parser_rejects_unknown_keys_and_invalid_values() {
        let unknown = "[DEFAULT]\nNotAQuickFixKey=Y\n";
        assert!(matches!(
            FixConfig::load(unknown.as_bytes()),
            Err(ConfigError::UnknownKey { .. })
        ));

        let bad_bool = "[DEFAULT]\nLogging=true\n";
        assert!(
            matches!(FixConfig::load(bad_bool.as_bytes()), Err(ConfigError::Unsupported { key, .. }) if key == "Logging")
        );

        let bad_port = "[DEFAULT]\nSocketAcceptPort=nope\n";
        assert!(
            matches!(FixConfig::load(bad_port.as_bytes()), Err(ConfigError::Unsupported { key, .. }) if key == "SocketAcceptPort")
        );
    }

    #[test]
    fn parser_rejects_non_fix42_profile_and_missing_section() {
        let wrong_version = "[SESSION]\nConnectionType=initiator\nBeginString=FIX.4.4\n";
        assert!(
            matches!(FixConfig::load(wrong_version.as_bytes()), Err(ConfigError::Unsupported { key, .. }) if key == "BeginString")
        );
        let missing = "[SESSION]\nBeginString=FIX.4.2\n";
        assert!(
            matches!(FixConfig::load(missing.as_bytes()), Err(ConfigError::Missing { key, .. }) if key == "ConnectionType")
        );
        let non_ascii =
            "[SESSION]\nConnectionType=initiator\nBeginString=FIX.4.2\nSenderCompID=客户\n";
        assert!(
            matches!(FixConfig::load(non_ascii.as_bytes()), Err(ConfigError::Unsupported { key, .. }) if key == "SenderCompID")
        );
    }

    #[test]
    fn role_selection_requires_a_single_matching_session() {
        let data = "[DEFAULT]\nBeginString=FIX.4.2\n[SESSION]\nConnectionType=acceptor\nSenderCompID=GOX\nSocketAcceptPort=5001\n";
        let cfg = FixConfig::load(data.as_bytes()).unwrap();
        assert_eq!(cfg.acceptor().unwrap().get("SenderCompID"), Some("GOX"));
        assert!(cfg.initiator(None).is_err());
    }

    #[test]
    fn strict_helpers_parse_supported_values() {
        let data = "[DEFAULT]\nLogging=N\nSocketAcceptPort=5001\nHeartBtInt=30\n";
        let cfg = FixConfig::load(data.as_bytes()).unwrap();
        assert!(!cfg.defaults.bool("Logging", true).unwrap());
        assert_eq!(cfg.defaults.u16("SocketAcceptPort", 1).unwrap(), 5001);
        assert_eq!(cfg.defaults.u32("HeartBtInt", 1).unwrap(), 30);
    }

    #[test]
    fn unsupported_runtime_switches_fail_explicitly() {
        let data = "[DEFAULT]\nPersistMessages=Y\n";
        let cfg = FixConfig::load(data.as_bytes()).unwrap();
        assert!(
            matches!(FixConfig::validate_supported_runtime(&cfg.defaults), Err(ConfigError::Unsupported { key, .. }) if key == "PersistMessages")
        );

        let data = "[DEFAULT]\nPersistMessages=N\nResetOnDisconnect=N\n";
        let cfg = FixConfig::load(data.as_bytes()).unwrap();
        assert!(
            matches!(FixConfig::validate_supported_runtime(&cfg.defaults), Err(ConfigError::Unsupported { key, .. }) if key == "ResetOnDisconnect")
        );
    }

    #[test]
    fn checked_in_quickfix_samples_resolve_their_sessions() {
        let acceptor =
            FixConfig::load(include_str!("../../configs/qf_exchange_settings").as_bytes()).unwrap();
        // CLIENT, PLAYBACK and ORDERHUB are declared in the checked-in sample
        assert_eq!(acceptor.acceptors().len(), 3);
        assert_eq!(
            acceptor.acceptors()[2].get("TargetCompID"),
            Some("ORDERHUB")
        );
        assert_eq!(
            acceptor.acceptors()[0].get("SocketAcceptPort"),
            Some("5001")
        );
        let initiator =
            FixConfig::load(include_str!("../../configs/qf_connector_settings").as_bytes())
                .unwrap();
        assert_eq!(initiator.initiators().len(), 2);
        assert_eq!(
            initiator
                .initiator(Some("PLAYBACK"))
                .unwrap()
                .get("TargetCompID"),
            Some("GOX")
        );
    }

    #[test]
    fn duplicate_session_identity_is_rejected() {
        let data = "[DEFAULT]\nConnectionType=initiator\nBeginString=FIX.4.2\n[SESSION]\nSenderCompID=CLIENT\nTargetCompID=GOX\n[SESSION]\nSenderCompID=CLIENT\nTargetCompID=GOX\n";
        assert!(matches!(
            FixConfig::load(data.as_bytes()),
            Err(ConfigError::Invalid { .. })
        ));
    }
}
