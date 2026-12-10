//! `server.log` / `queries.log` parsing, incremental `tail -f` reading,
//! WildFly ERROR summaries and deployment state.

use crate::config::Paths;
use crate::i18n;
use openidea_plugin::host::{self, Command};
use openidea_plugin::{Error, ProcessOutput};
use serde::Deserialize;

/// WildFly / JBoss log level, ordered by severity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    #[default]
    Other = 0,
    Trace = 1,
    Debug = 2,
    Info = 3,
    Warn = 4,
    Error = 5,
    Fatal = 6,
}

impl Level {
    pub fn parse(word: &str) -> Option<Self> {
        match word.to_ascii_uppercase().as_str() {
            "TRACE" | "FINEST" | "FINER" | "FINE" => Some(Self::Trace),
            "DEBUG" | "CONFIG" => Some(Self::Debug),
            "INFO" => Some(Self::Info),
            "WARN" | "WARNING" => Some(Self::Warn),
            "ERROR" | "SEVERE" => Some(Self::Error),
            "FATAL" | "CRITICAL" => Some(Self::Fatal),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Other => "OTHER",
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
            Self::Fatal => "FATAL",
        }
    }
}

/// One logical log entry; continuation lines (stack traces) are folded in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogLine {
    /// 1-based line number in the file (0 when read through the `tail` fallback).
    pub no: usize,
    pub raw: String,
    pub timestamp: String,
    pub level: Level,
    pub logger: String,
    pub thread: String,
    /// WildFly message code (`WFLYSRV0025`), when present.
    pub code: String,
    pub message: String,
}

/// A filter sent by the log page. `level` is the *minimum* severity shown.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Filter {
    /// Free text searched in the whole line.
    pub text: String,
    /// A term searched in the WildFly code or logger (`WFLYSRV`, `hibernate`).
    pub term: String,
    /// ALL, TRACE, DEBUG, INFO, WARN, ERROR or FATAL.
    pub level: String,
    pub case_sensitive: bool,
}

impl Filter {
    pub fn errors() -> Self {
        Self {
            level: "ERROR".into(),
            ..Self::default()
        }
    }

    fn min_level(&self) -> Level {
        match self.level.to_ascii_uppercase().as_str() {
            "TRACE" => Level::Trace,
            "DEBUG" => Level::Debug,
            "INFO" => Level::Info,
            "WARN" | "WARNING" => Level::Warn,
            "ERROR" => Level::Error,
            "FATAL" => Level::Fatal,
            _ => Level::Other,
        }
    }

    fn contains(haystack: &str, needle: &str, case_sensitive: bool) -> bool {
        if needle.is_empty() {
            return true;
        }
        if case_sensitive {
            haystack.contains(needle)
        } else {
            haystack
                .to_ascii_lowercase()
                .contains(&needle.to_ascii_lowercase())
        }
    }

    pub fn matches(&self, line: &LogLine) -> bool {
        let min = self.min_level();
        if min > Level::Other && line.level < min {
            return false;
        }
        if !Self::contains(&line.raw, &self.text, self.case_sensitive) {
            return false;
        }
        if self.term.is_empty() {
            return true;
        }
        Self::contains(&line.code, &self.term, self.case_sensitive)
            || Self::contains(&line.logger, &self.term, self.case_sensitive)
            || Self::contains(&line.message, &self.term, self.case_sensitive)
    }
}

pub fn filter_lines(lines: &[LogLine], filter: &Filter) -> Vec<LogLine> {
    lines
        .iter()
        .filter(|line| filter.matches(line))
        .cloned()
        .collect()
}

pub fn errors(lines: &[LogLine]) -> Vec<LogLine> {
    filter_lines(lines, &Filter::errors())
}

fn next_token<'a>(text: &'a str, at: &mut usize) -> Option<&'a str> {
    let bytes = text.as_bytes();
    while *at < bytes.len() && bytes[*at].is_ascii_whitespace() {
        *at += 1;
    }
    let start = *at;
    while *at < bytes.len() && !bytes[*at].is_ascii_whitespace() {
        *at += 1;
    }
    (start < *at).then(|| &text[start..*at])
}

fn parse_code(message: &str) -> (String, String) {
    let Some((head, tail)) = message.split_once(':') else {
        return (String::new(), message.to_owned());
    };
    let valid = !head.is_empty()
        && head.len() <= 24
        && head
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && head.chars().any(|c| c.is_ascii_digit());
    if valid {
        (head.to_owned(), tail.trim_start().to_owned())
    } else {
        (String::new(), message.to_owned())
    }
}

/// Parses one WildFly/JBoss log header. `None` means a continuation or a plain
/// line (Hibernate SQL, for example).
pub fn parse_line(no: usize, raw: &str) -> Option<LogLine> {
    let mut at = 0;
    let first = next_token(raw, &mut at)?;
    let (timestamp, level_word) = if first.contains(':') && first.len() >= 8 {
        (first.to_owned(), next_token(raw, &mut at)?)
    } else if first.contains('-') && first.len() >= 8 {
        let second = next_token(raw, &mut at)?;
        if !second.contains(':') {
            return None;
        }
        (format!("{first} {second}"), next_token(raw, &mut at)?)
    } else {
        return None;
    };
    let level = Level::parse(level_word)?;
    let mut rest = raw[at..].trim_start();
    let logger = if rest.starts_with('[') {
        let end = rest.find(']')?;
        let value = rest[1..end].to_owned();
        rest = rest[end + 1..].trim_start();
        value
    } else {
        String::new()
    };
    let thread = if rest.starts_with('(') {
        let end = rest.find(')')?;
        let value = rest[1..end].to_owned();
        rest = rest[end + 1..].trim_start();
        value
    } else {
        String::new()
    };
    let (code, message) = parse_code(rest);
    Some(LogLine {
        no,
        raw: raw.to_owned(),
        timestamp,
        level,
        logger,
        thread,
        code,
        message,
    })
}

/// Parses a whole log, folding indented continuation lines into their entry.
pub fn parse_log(text: &str) -> Vec<LogLine> {
    let mut lines: Vec<LogLine> = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        if let Some(line) = parse_line(i + 1, raw) {
            lines.push(line);
            continue;
        }
        let trimmed = raw.trim_start();
        let indented = raw.len() != trimmed.len();
        let continuation = lines.last().is_some()
            && (indented
                || trimmed.starts_with("at ")
                || trimmed.starts_with("Caused by")
                || trimmed.starts_with("Suppressed")
                || trimmed.starts_with("... ")
                || trimmed.starts_with("| "));
        if continuation {
            let last = lines.last_mut().expect("checked");
            last.raw.push('\n');
            last.raw.push_str(raw);
            last.message.push('\n');
            last.message.push_str(trimmed);
        } else if !trimmed.is_empty() {
            lines.push(LogLine {
                no: i + 1,
                raw: raw.to_owned(),
                level: Level::Other,
                message: trimmed.to_owned(),
                ..LogLine::default()
            });
        }
    }
    lines
}

/// Where the live reader left off in a log file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    /// Byte offset of the first unread, complete line.
    pub offset: usize,
    /// 1-based line number the next entry will have.
    pub line_no: usize,
}

/// The whole file as text, with a `tail` fallback for files over the 16 MiB
/// read cap (the fallback needs the optional `process:tail` grant).
pub fn read_text(path: &str, max_lines: usize) -> Result<String, Error> {
    match host::fs::read_bytes(path) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        // The server has not written the log yet: nothing to show, no error.
        Err(Error::NotFound(_)) => Ok(String::new()),
        Err(_) => tail_text(path, max_lines),
    }
}

fn tail_text(path: &str, max_lines: usize) -> Result<String, Error> {
    let out = host::run_command(
        &Command::new("tail").args(["-n", &max_lines.to_string(), path]),
        None,
        None,
    )
    .map_err(|e| match e {
        Error::Denied(_) => Error::Failed(i18n::t(
            "the log passed 16 MiB: grant process:tail (or clear the log) to keep reading",
        )),
        other => other,
    })?;
    let ProcessOutput { stdout, .. } = out;
    Ok(stdout)
}

/// Reads only the lines appended since the last poll — the `tail -f` behaviour
/// the live log view uses. Handles rotation (file got smaller) by re-reading.
pub fn read_new(path: &str, cursor: &mut Cursor, max_lines: usize) -> Result<Vec<LogLine>, Error> {
    let size = match host::fs::stat(path) {
        Ok(stat) => stat.size as usize,
        Err(_) => return Ok(Vec::new()),
    };
    if size < cursor.offset {
        *cursor = Cursor::default();
    }
    if size == cursor.offset {
        return Ok(Vec::new());
    }
    let bytes = match host::fs::read_bytes(path) {
        Ok(bytes) => bytes,
        Err(Error::NotFound(_)) => return Ok(Vec::new()),
        Err(_) => {
            let text = tail_text(path, max_lines)?;
            let lines = parse_log(&text);
            cursor.offset = size;
            cursor.line_no += lines.len();
            return Ok(lines);
        }
    };
    let from = cursor.offset.min(bytes.len());
    let chunk = &bytes[from..];
    let consumed = chunk.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    if consumed == 0 {
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(&chunk[..consumed]);
    let mut lines = parse_log(&text);
    for line in &mut lines {
        line.no += cursor.line_no;
    }
    cursor.line_no += lines.len();
    cursor.offset = from + consumed;
    if lines.len() > max_lines {
        lines = lines.split_off(lines.len() - max_lines);
    }
    Ok(lines)
}

/// A deployment event found in `server.log`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeployEvent {
    pub artifact: String,
    pub kind: DeployKind,
    pub context: String,
    pub message: String,
    pub line: usize,
    pub timestamp: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeployKind {
    #[default]
    Deployed,
    Failed,
    Undeployed,
}

/// The first `"` or `'`-quoted value after `marker` (WildFly uses both).
fn quoted(text: &str, marker: &str) -> Option<String> {
    let start = text.find(marker)? + marker.len();
    let rest = &text[start..];
    let quote = rest.chars().find(|c| *c == '"' || *c == '\'')?;
    let value = rest.trim_start_matches(|c| c == '"' || c == '\'');
    let end = value.find(quote)?;
    Some(value[..end].to_owned())
}

pub fn deploy_events(lines: &[LogLine]) -> Vec<DeployEvent> {
    let mut events: Vec<DeployEvent> = Vec::new();
    for line in lines {
        let msg = &line.message;
        let mut event = DeployEvent {
            line: line.no,
            timestamp: line.timestamp.clone(),
            message: msg.lines().next().unwrap_or("").to_owned(),
            ..DeployEvent::default()
        };
        if let Some(artifact) = quoted(msg, "Deployed \"") {
            event.artifact = artifact;
            event.kind = DeployKind::Deployed;
        } else if let Some(artifact) = quoted(msg, "Undeployed \"") {
            event.artifact = artifact;
            event.kind = DeployKind::Undeployed;
        } else if let Some(artifact) = quoted(msg, "Failed to deploy \"") {
            event.artifact = artifact;
            event.kind = DeployKind::Failed;
        } else if msg.contains("Failed to deploy") || line.code.starts_with("WFLYUT0022") {
            event.kind = DeployKind::Failed;
        } else if let Some(context) = quoted(msg, "Registered web context: ") {
            if let Some(last) = events.last_mut() {
                last.context = context;
            }
            continue;
        } else {
            continue;
        }
        events.push(event);
    }
    events
}

/// State of one artifact, combining WildFly's deployment-scanner marker files
/// with the deployments announced in the log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeployState {
    pub artifact: String,
    pub state: String,
    pub context: String,
    pub detail: String,
}

/// Suffixes WildFly's deployment scanner writes next to an artifact, and the
/// label each one means.
pub const MARKERS: &[(&str, &str)] = &[
    (".failed", "Falhou"),
    (".isdeploying", "Implantando"),
    (".deployed", "Implantado"),
    (".isundeploying", "Removendo"),
    (".undeployed", "Removido"),
    (".skipdeploy", "Ignorado"),
    (".dodeploy", "Pendente"),
    (".pending", "Pendente"),
];

pub fn deploy_states(paths: &Paths, lines: &[LogLine]) -> Vec<DeployState> {
    let mut states: Vec<DeployState> = Vec::new();
    let mut from_marker: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    if let Ok(entries) = host::fs::read_dir(&paths.deployments) {
        for entry in entries {
            let name = entry.name;
            if let Some((suffix, label)) = MARKERS.iter().find(|(suffix, _)| name.ends_with(suffix))
            {
                let artifact = name[..name.len() - suffix.len()].to_owned();
                from_marker.insert(artifact.clone());
                push_marker(
                    &mut states,
                    DeployState {
                        artifact,
                        state: (*label).into(),
                        detail: name.clone(),
                        ..DeployState::default()
                    },
                );
            } else if ["war", "ear", "jar", "sar"]
                .iter()
                .any(|ext| name.ends_with(&format!(".{ext}")))
            {
                push_marker(
                    &mut states,
                    DeployState {
                        artifact: name.clone(),
                        state: "Pendente".into(),
                        detail: name.clone(),
                        ..DeployState::default()
                    },
                );
            }
        }
    }
    // The scanner's marker files are the current state of a deployment, so a
    // log event only adds its detail to them. For artifacts that exist only in
    // the log, the LAST event wins: an old "failed" must not outlive a newer
    // successful deployment of the same artifact.
    for event in deploy_events(lines) {
        if event.artifact.is_empty() {
            continue;
        }
        let label = match event.kind {
            DeployKind::Deployed => "Implantado",
            DeployKind::Failed => "Falhou",
            DeployKind::Undeployed => "Removido",
        };
        if from_marker.contains(&event.artifact) {
            if let Some(existing) = states.iter_mut().find(|s| s.artifact == event.artifact) {
                if !event.message.is_empty() {
                    existing.detail = event.message.clone();
                }
                if existing.context.is_empty() {
                    existing.context = event.context.clone();
                }
            }
            continue;
        }
        states.retain(|s| s.artifact != event.artifact);
        states.push(DeployState {
            artifact: event.artifact.clone(),
            state: label.into(),
            context: event.context.clone(),
            detail: event.message.clone(),
        });
    }
    states.sort_by(|a, b| a.artifact.cmp(&b.artifact));
    states
}

/// Merges two marker files of the same artifact: a failed deploy must not be
/// hidden by a stale `.deployed`.
fn push_marker(states: &mut Vec<DeployState>, incoming: DeployState) {
    if let Some(existing) = states.iter_mut().find(|s| s.artifact == incoming.artifact) {
        if existing.state == "Pendente" || incoming.state == "Falhou" {
            *existing = incoming;
        }
    } else {
        states.push(incoming);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "\
2026-11-25 10:15:30,123 INFO  [org.jboss.as.server] (Controller Boot Thread) WFLYSRV0039: Creating http management service
2026-11-25 10:15:31,001 INFO  [org.jboss.as.server.deployment] (MSC service thread 1-1) WFLYUT0021: Deployed \"app.war\" (runtime-name : \"app.war\")
2026-11-25 10:15:31,050 ERROR [org.jboss.msc.service.fail] (MSC service thread 1-2) MSC000001: Failed to start service jboss.undertow.deployment
\tat org.jboss.msc.service.ServiceControllerImpl$StartTask.execute(ServiceControllerImpl.java:1730)
Caused by: java.lang.RuntimeException: boom
Hibernate: select u.id from users u where u.name=?
";

    #[test]
    fn parses_wildfly_headers_codes_and_continuations() {
        let lines = parse_log(LOG);
        // The stack trace and "Caused by" are folded into the ERROR entry.
        assert_eq!(lines.len(), 4, "{lines:#?}");
        assert_eq!(lines[0].level, Level::Info);
        assert_eq!(lines[0].code, "WFLYSRV0039");
        assert_eq!(lines[0].logger, "org.jboss.as.server");
        assert_eq!(lines[0].thread, "Controller Boot Thread");
        assert_eq!(lines[0].message, "Creating http management service");
        assert!(lines[2].message.contains("at org.jboss.msc"));
        assert!(lines[2].message.contains("Caused by"));
        assert_eq!(lines[3].level, Level::Other);
        assert!(lines[3].message.starts_with("Hibernate:"));
    }

    #[test]
    fn filters_by_text_level_and_term() {
        let lines = parse_log(LOG);
        let by_level = filter_lines(
            &lines,
            &Filter {
                level: "ERROR".into(),
                ..Filter::default()
            },
        );
        assert_eq!(by_level.len(), 1);
        let by_term = filter_lines(
            &lines,
            &Filter {
                term: "WFLYUT".into(),
                ..Filter::default()
            },
        );
        assert_eq!(by_term.len(), 1);
        let by_text = filter_lines(
            &lines,
            &Filter {
                text: "boom".into(),
                ..Filter::default()
            },
        );
        assert_eq!(by_text.len(), 1);
        let combined = filter_lines(
            &lines,
            &Filter {
                text: "BOOM".into(),
                case_sensitive: true,
                ..Filter::default()
            },
        );
        assert!(combined.is_empty());
    }

    #[test]
    fn iso_timestamps_are_accepted() {
        let line = parse_line(
            1,
            "2026-11-25T10:15:30.123Z WARN [org.hibernate] (main) HHH000400: Using dialect",
        )
        .unwrap();
        assert_eq!(line.level, Level::Warn);
        assert_eq!(line.code, "HHH000400");
        assert!(line.timestamp.starts_with("2026-11-25T"));
    }

    #[test]
    fn deploy_events_come_from_the_log() {
        let events = deploy_events(&parse_log(LOG));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].artifact, "app.war");
        assert_eq!(events[0].kind, DeployKind::Deployed);
    }

    #[test]
    fn deploy_markers_win_over_pending() {
        let mut states = vec![DeployState {
            artifact: "app.war".into(),
            state: "Pendente".into(),
            ..DeployState::default()
        }];
        push_marker(
            &mut states,
            DeployState {
                artifact: "app.war".into(),
                state: "Implantado".into(),
                detail: "app.war.deployed".into(),
                ..DeployState::default()
            },
        );
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].state, "Implantado");
    }

    #[test]
    fn a_later_success_replaces_an_earlier_failure_in_the_log() {
        let _host = openidea_plugin::mock::MockHost::install();
        let paths =
            crate::config::paths("/proj", &crate::config::Config::for_root("/proj")).unwrap();
        let lines = parse_log(
            "2026-11-25 10:00:00,000 ERROR [org.jboss.as.server.deployment] (t) WFLYUT0022: Failed to deploy \"app.ear\"\n\
             2026-11-25 10:01:00,000 INFO  [org.jboss.as.server.deployment] (t) WFLYUT0021: Deployed \"app.ear\" (runtime-name : \"app.ear\")\n",
        );
        let states = deploy_states(&paths, &lines);
        assert_eq!(states.len(), 1, "{states:#?}");
        assert_eq!(states[0].state, "Implantado");
    }

    #[test]
    fn a_marker_state_is_only_enriched_by_the_log() {
        let host = openidea_plugin::mock::MockHost::install();
        let paths =
            crate::config::paths("/proj", &crate::config::Config::for_root("/proj")).unwrap();
        host.add_external_file(&format!("{}/app.ear.deployed", paths.deployments), "");
        let lines = parse_log(
            "2026-11-25 10:00:00,000 ERROR [org.jboss.as.server.deployment] (t) WFLYUT0022: Failed to deploy \"app.ear\"\n",
        );
        let states = deploy_states(&paths, &lines);
        assert_eq!(states.len(), 1, "{states:#?}");
        assert_eq!(
            states[0].state, "Implantado",
            "an old log line must not override the scanner's current marker"
        );
        assert!(states[0].detail.contains("Failed to deploy"));
    }
}
