//! Per-project state: the WildFly version, JVM/startup options and server
//! status. Everything lives in `host::storage`, keyed by a stable hash of the
//! project root, so several projects (and several IDE windows) can use
//! different versions and run at the same time without sharing an instance.

use openidea_plugin::{Error, host};
use serde::{Deserialize, Serialize};

/// Storage prefix for a project's state.
const STATE_PREFIX: &str = "wildfly:state:";
/// Storage prefix for the `run id -> project` map (Run/Debug completions).
pub const RUN_PREFIX: &str = "wildfly:run:";

pub const DEFAULT_VERSION: &str = "37.0.1.Final";

/// A JVM startup configuration, kept per project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub version: String,
    /// Effective HTTP port (`8080 + port_offset` when left at the default).
    pub http_port: u16,
    /// Effective management HTTP port.
    pub management_port: u16,
    /// JDWP port used by the Debug configuration.
    pub debug_port: u16,
    /// WildFly `jboss.socket.binding.port-offset`; isolates *all* other ports
    /// between projects running simultaneously.
    pub port_offset: u16,
    pub bind_address: String,
    pub xms: String,
    pub xmx: String,
    /// `default`, `g1`, `zgc`, `parallel`, `serial` or `shenandoah`.
    pub gc: String,
    /// Extra JVM options, whitespace separated.
    pub java_opts: String,
    /// Extra arguments passed to `org.jboss.as.standalone`.
    pub server_args: String,
}

impl Config {
    /// Defaults for a new project. The port offset is derived from the root so
    /// two projects opened together never fight over 8080/9990/8787.
    pub fn for_root(root: &str) -> Self {
        let offset = default_offset(root);
        Self {
            version: DEFAULT_VERSION.into(),
            http_port: 8080 + offset,
            management_port: 9990 + offset,
            debug_port: 8787 + offset,
            port_offset: offset,
            bind_address: "0.0.0.0".into(),
            xms: "128m".into(),
            xmx: "1024m".into(),
            gc: "g1".into(),
            java_opts: String::new(),
            server_args: String::new(),
        }
    }

    /// Re-derives the port defaults after `port_offset` changed, but keeps any
    /// port the user explicitly changed from its derived value.
    pub fn rebase_ports(&mut self, old: &Config) {
        let old_offset = old.port_offset;
        let derived = |port: u16, base: u16| port == base + old_offset;
        if derived(self.http_port, 8080) {
            self.http_port = 8080 + self.port_offset;
        }
        if derived(self.management_port, 9990) {
            self.management_port = 9990 + self.port_offset;
        }
        if derived(self.debug_port, 8787) {
            self.debug_port = 8787 + self.port_offset;
        }
    }

    /// The GC's JVM flag, if any.
    pub fn gc_flag(&self) -> Option<&'static str> {
        match self.gc.as_str() {
            "g1" => Some("-XX:+UseG1GC"),
            "zgc" => Some("-XX:+UseZGC"),
            "parallel" => Some("-XX:+UseParallelGC"),
            "serial" => Some("-XX:+UseSerialGC"),
            "shenandoah" => Some("-XX:+UseShenandoahGC"),
            _ => None,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::for_root("")
    }
}

/// The server's lifecycle state, persisted so it survives idle reclamation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "detail")]
pub enum Status {
    #[default]
    Stopped,
    Starting,
    Running,
    Stopping,
    Error(String),
}

impl Status {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Stopped => "Stopped",
            Self::Starting => "Starting",
            Self::Running => "Running",
            Self::Stopping => "Stopping",
            Self::Error(_) => "Error",
        }
    }
}

/// Everything the plugin remembers about one project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub config: Config,
    pub status: Status,
    /// Id of the last Run/Debug or terminal operation, for status updates.
    pub run_id: Option<String>,
    /// Artifact deployed by the plugin (deploy scanner marker files are read
    /// separately, from disk).
    pub artifact: Option<String>,
    /// Whether an IntelliJ `.idea`/`.run` configuration was already imported,
    /// so the one-time offer is not repeated.
    pub idea_imported: bool,
}

/// Files of one project's private WildFly installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// `<plugin_dir>/instances/<key>`
    pub project_dir: String,
    /// `<project_dir>/wildfly-<version>`
    pub home: String,
    pub standalone: String,
    pub log_dir: String,
    pub server_log: String,
    pub queries_log: String,
    pub deployments: String,
    pub configuration: String,
    pub modules: String,
    pub jboss_modules: String,
    pub standalone_script: String,
    /// `<plugin_dir>/wildfly-<version>.zip`
    pub zip: String,
}

/// Joins with `/`; the host's path resolution accepts it on Windows too.
pub fn join(base: &str, name: &str) -> String {
    format!("{}/{}", base.trim_end_matches(['/', '\\']), name)
}

pub fn default_offset(root: &str) -> u16 {
    ((fnv1a(root) % 40) * 10) as u16
}

/// Stable, filesystem-safe id of a project root.
pub fn project_key(root: &str) -> String {
    let name = root
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("project")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect::<String>();
    let name = if name.is_empty() {
        "project".to_owned()
    } else {
        name
    };
    format!("{name}-{:08x}", fnv1a(root) as u32)
}

/// FNV-1a 64, enough to spread project roots over port offsets and paths.
pub fn fnv1a(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

pub fn is_windows(root: &str) -> bool {
    let bytes = root.as_bytes();
    (bytes.len() > 2 && bytes[1] == b':' && bytes[2] == b'\\')
        || (bytes.len() > 2 && bytes[1] == b':' && bytes[2] == b'/')
        || root.contains('\\')
}

pub fn default_version() -> String {
    host::setting_string("defaultVersion")
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_VERSION.into())
}

pub fn paths(root: &str, config: &Config) -> Result<Paths, Error> {
    let plugin_dir = host::fs::plugin_dir()?;
    let project_dir = join(&join(&plugin_dir, "instances"), &project_key(root));
    let home = join(&project_dir, &format!("wildfly-{}", config.version));
    let standalone = join(&home, "standalone");
    let log_dir = join(&standalone, "log");
    let script = if is_windows(root) {
        "standalone.bat"
    } else {
        "standalone.sh"
    };
    Ok(Paths {
        project_dir,
        home: home.clone(),
        standalone: standalone.clone(),
        log_dir: log_dir.clone(),
        server_log: join(&log_dir, "server.log"),
        queries_log: join(&log_dir, "queries.log"),
        deployments: join(&standalone, "deployments"),
        configuration: join(&standalone, "configuration"),
        modules: join(&home, "modules"),
        jboss_modules: join(&home, "jboss-modules.jar"),
        standalone_script: join(&join(&home, "bin"), script),
        zip: join(&plugin_dir, &format!("wildfly-{}.zip", config.version)),
    })
}

fn state_key(root: &str) -> String {
    format!("{STATE_PREFIX}{}", project_key(root))
}

pub fn load(root: &str) -> State {
    let key = state_key(root);
    let stored = match host::storage::get(&key) {
        Ok(Some(text)) => text,
        _ => {
            return State {
                config: Config::for_root(root),
                ..State::default()
            };
        }
    };
    let mut state: State = match serde_json::from_str(&stored) {
        Ok(state) => state,
        Err(_) => {
            return State {
                config: Config::for_root(root),
                ..State::default()
            };
        }
    };
    // A version installed by an older release may no longer be configured.
    if state.config.version.trim().is_empty() {
        state.config.version = DEFAULT_VERSION.into();
    }
    state
}

pub fn save(root: &str, state: &State) -> Result<(), Error> {
    let text = serde_json::to_string(state).map_err(|e| Error::Failed(e.to_string()))?;
    host::storage::set(&state_key(root), &text)
}

pub fn set_status(root: &str, status: Status) -> State {
    let mut state = load(root);
    state.status = status;
    let _ = save(root, &state);
    state
}

pub fn remember_run(run_id: &str, root: &str) {
    let _ = host::storage::set(&format!("{RUN_PREFIX}{run_id}"), root);
}

pub fn run_project(run_id: &str) -> Option<String> {
    host::storage::get(&format!("{RUN_PREFIX}{run_id}"))
        .ok()
        .flatten()
}

/// The full `java` argv that boots WildFly's `org.jboss.as.standalone`.
///
/// `jboss.socket.binding.port-offset` moves every socket binding (including
/// ones the plugin does not expose), while the two explicit `-Djboss.*.port`
/// properties keep the HTTP/management ports exactly where the user configured
/// them. `debug` adds a JDWP listener on `debug_port`.
pub fn java_args(config: &Config, paths: &Paths, debug: bool, windows: bool) -> Vec<String> {
    let mut args = vec![
        format!("-Djboss.home.dir={}", paths.home),
        format!("-Djboss.server.base.dir={}", paths.standalone),
        format!("-Djboss.server.config.dir={}", paths.configuration),
        format!("-Djboss.server.log.dir={}", paths.log_dir),
        format!(
            "-Dorg.jboss.boot.log.file={}",
            join(&paths.log_dir, "boot.log")
        ),
        format!(
            "-Dlogging.configuration=file:{}",
            join(&paths.configuration, "logging.properties")
        ),
        format!("-Djboss.socket.binding.port-offset={}", config.port_offset),
        format!(
            "-Djboss.http.port={}",
            config.http_port.saturating_sub(config.port_offset)
        ),
        format!(
            "-Djboss.management.http.port={}",
            config.management_port.saturating_sub(config.port_offset)
        ),
        format!("-Djboss.bind.address={}", config.bind_address),
        format!("-Djboss.bind.address.management={}", config.bind_address),
    ];
    if !config.xms.trim().is_empty() {
        args.push(format!("-Xms{}", config.xms.trim()));
    }
    if !config.xmx.trim().is_empty() {
        args.push(format!("-Xmx{}", config.xmx.trim()));
    }
    if let Some(gc) = config.gc_flag() {
        args.push(gc.into());
    }
    args.extend(shell_words(&config.java_opts));
    if debug {
        if !windows {
            args.push("-XX:+StartAttachListener".into());
        }
        args.push(format!(
            "-agentlib:jdwp=transport=dt_socket,server=y,suspend=n,address=127.0.0.1:{}",
            config.debug_port
        ));
    }
    args.extend([
        "-jar".into(),
        paths.jboss_modules.clone(),
        "-mp".into(),
        paths.modules.clone(),
    ]);
    args.push("org.jboss.as.standalone".into());
    args.push("-b".into());
    args.push(config.bind_address.clone());
    args.extend(shell_words(&config.server_args));
    args
}

/// `jboss-cli :shutdown` argv (uses `process:java`, already approved).
pub fn shutdown_args(config: &Config, paths: &Paths) -> Vec<String> {
    vec![
        "-jar".into(),
        paths.jboss_modules.clone(),
        "-mp".into(),
        paths.modules.clone(),
        "org.jboss.as.cli".into(),
        "--connect".into(),
        format!(
            "--controller={}:{}",
            normalize_bind(&config.bind_address),
            config.management_port
        ),
        "--command=:shutdown".into(),
    ]
}

fn normalize_bind(bind: &str) -> &str {
    match bind.trim() {
        "0.0.0.0" | "" | "::" => "127.0.0.1",
        other => other,
    }
}

/// Splits an option string on whitespace, honouring simple quotes.
pub fn shell_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for c in text.chars() {
        match (quote, c) {
            (Some(q), ch) if ch == q => quote = None,
            (Some(_), ch) => current.push(ch),
            (None, '\'' | '"') => {
                quote = Some(c);
                started = true;
            }
            (None, ch) if ch.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (None, ch) => {
                current.push(ch);
                started = true;
            }
        }
    }
    if started {
        words.push(current);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_stable_and_filesystem_safe() {
        let a = project_key("/home/bruno/projetos/app");
        let b = project_key("/home/bruno/projetos/app");
        let c = project_key("/home/bruno/projetos/outro app");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(
            a.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }

    #[test]
    fn projects_get_different_port_offsets() {
        assert_ne!(default_offset("/a"), default_offset("/b"));
        assert!(default_offset("/a") < 400);
    }

    #[test]
    fn rebasing_keeps_user_ports() {
        let mut old = Config::for_root("/proj");
        let mut new = old.clone();
        new.port_offset = old.port_offset + 10;
        new.http_port = 9001; // explicitly set by the user
        new.rebase_ports(&old);
        assert_eq!(new.http_port, 9001);
        assert_eq!(new.management_port, 9990 + new.port_offset);
        assert_eq!(new.debug_port, 8787 + new.port_offset);
        old = new;
        assert_eq!(old.port_offset, 10 + default_offset("/proj"));
    }

    #[test]
    fn java_args_carry_memory_gc_ports_and_debug() {
        let config = Config::for_root("/proj");
        let paths = Paths {
            project_dir: "/p/proj".into(),
            home: "/p/proj/wildfly-37".into(),
            standalone: "/p/proj/wildfly-37/standalone".into(),
            log_dir: "/p/proj/wildfly-37/standalone/log".into(),
            server_log: "/p/proj/wildfly-37/standalone/log/server.log".into(),
            queries_log: "/p/proj/wildfly-37/standalone/log/queries.log".into(),
            deployments: "/p/proj/wildfly-37/standalone/deployments".into(),
            configuration: "/p/proj/wildfly-37/standalone/configuration".into(),
            modules: "/p/proj/wildfly-37/modules".into(),
            jboss_modules: "/p/proj/wildfly-37/jboss-modules.jar".into(),
            standalone_script: "/p/proj/wildfly-37/bin/standalone.sh".into(),
            zip: "/p/wildfly-37.zip".into(),
        };
        let run = java_args(&config, &paths, false, false);
        assert!(run.contains(&"-Xms128m".to_owned()));
        assert!(run.contains(&"-Xmx1024m".to_owned()));
        assert!(run.contains(&"-XX:+UseG1GC".to_owned()));
        assert!(run.contains(&format!("-Djboss.http.port=8080")));
        assert!(run.contains(&"org.jboss.as.standalone".to_owned()));
        assert!(!run.iter().any(|a| a.contains("jdwp")));

        let debug = java_args(&config, &paths, true, false);
        assert!(
            debug
                .iter()
                .any(|a| a.contains("jdwp") && a.contains(&config.debug_port.to_string()))
        );
    }

    #[test]
    fn shell_words_respects_quotes() {
        assert_eq!(
            shell_words("-Da=b -Dc=\"two words\"  -Dd='x y'"),
            ["-Da=b", "-Dc=two words", "-Dd=x y"]
        );
        assert!(shell_words("   ").is_empty());
    }

    #[test]
    fn windows_paths_are_detected() {
        assert!(is_windows(r"C:\projects\app"));
        assert!(!is_windows("/home/bruno/app"));
    }
}
