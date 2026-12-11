//! Per-project state: the WildFly version, JVM/startup options and server
//! status. Everything lives in `host::storage`, keyed by a stable hash of the
//! project root, so several projects (and several IDE windows) can use
//! different versions and run at the same time without sharing an instance.

use openidea_plugin::{Error, host};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Storage prefix for a project's state.
const STATE_PREFIX: &str = "wildfly:state:";
/// Storage prefix for the `run id -> project` map (Run/Debug completions).
pub const RUN_PREFIX: &str = "wildfly:run:";

pub const DEFAULT_VERSION: &str = "37.0.1.Final";
pub const DEFAULT_SERVER_CONFIG: &str = "standalone.xml";

/// Standard WildFly standalone profiles, offered when the distribution is not
/// installed yet (their exact set varies a little between versions).
pub const STANDARD_CONFIGS: &[&str] = &[
    "standalone.xml",
    "standalone-ha.xml",
    "standalone-full.xml",
    "standalone-full-ha.xml",
    "standalone-microprofile.xml",
    "standalone-minimalistic.xml",
    "standalone-load-balancer.xml",
];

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
    /// Which `standalone*.xml` profile from `standalone/configuration/` to boot.
    pub server_config: String,
    /// Existing WildFly installation to use instead of the plugin-managed one.
    /// Empty means the isolated `<plugin_dir>/<project>/wildfly-<version>`.
    pub home: String,
    /// Environment variables added to Run/Debug and to the terminal fallback.
    pub env: BTreeMap<String, String>,
    /// Maven (or other) steps imported from IntelliJ's Before launch list.
    pub before_launch: Vec<LaunchStep>,
}

/// One imported "Before launch" task. Only Maven tasks are understood today.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LaunchStep {
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// POM file with `$PROJECT_DIR$`/`$USER_HOME$` already expanded when known.
    pub file: String,
    /// Maven goals and options, kept in the order IntelliJ stores them.
    pub goals: String,
}

fn enabled_by_default() -> bool {
    true
}

impl Default for LaunchStep {
    fn default() -> Self {
        Self {
            enabled: enabled_by_default(),
            file: String::new(),
            goals: String::new(),
        }
    }
}

/// One named configuration imported from IntelliJ (or created by the user).
/// A project can keep several — e.g. two JBoss run configurations for the same
/// server — and switch the active one at any time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    /// Display name (the IntelliJ run configuration name).
    pub name: String,
    /// File the configuration came from, relative to the project root.
    pub source: String,
    /// Full settings used when this profile is active.
    pub config: Config,
    pub artifact: Option<String>,
    pub artifact_path: Option<String>,
    pub artifacts: Vec<String>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            name: String::new(),
            source: String::new(),
            config: Config::default(),
            artifact: None,
            artifact_path: None,
            artifacts: Vec::new(),
        }
    }
}

/// A standalone profile outside the project opened for editing through a copy
/// in the plugin's directory: the IDE only opens project/plugin files, so the
/// copy is edited and `target` is updated when it is saved.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileMirror {
    /// The copy opened in the editor (inside the plugin directory).
    pub temp: String,
    /// The real standalone*.xml it is copied back to.
    pub target: String,
    /// Hash of the content last written to `target`, so an unchanged save
    /// does not copy again.
    pub synced: String,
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
            server_config: DEFAULT_SERVER_CONFIG.into(),
            home: String::new(),
            env: BTreeMap::new(),
            before_launch: Vec::new(),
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
    /// Full path of the artifact imported from IntelliJ; preferred by deploy.
    pub artifact_path: Option<String>,
    /// Whether an IntelliJ `.idea`/`.run` configuration was already imported,
    /// so the one-time offer is not repeated.
    pub idea_imported: bool,
    /// Artifact names discovered in `.idea/artifacts/*.xml` and in the imported
    /// run configuration; used as candidates by the deploy command.
    pub artifact_candidates: Vec<String>,
    /// ZIP on this machine chosen by "Install from local ZIP"; reused by the
    /// normal Install command so it does not download again.
    pub local_zip: Option<String>,
    /// `WFLYSRV0026` ("started with errors") boot summary: the server IS up,
    /// but some services failed. Cleared on the next (clean) boot or stop.
    pub boot_warning: Option<String>,
    /// Every configuration imported from IntelliJ, keyed by its display name.
    pub profiles: BTreeMap<String, Profile>,
    /// Name of the profile whose settings are in `config`/`artifact*` right now.
    pub active_profile: Option<String>,
    /// Deployment entries the user removed: hidden from the WildFly view even
    /// while old server.log lines (or marker files that could not be deleted)
    /// still mention them.
    pub hidden_deployments: Vec<String>,
    /// External standalone profile currently edited through a local copy.
    pub profile_mirror: Option<ProfileMirror>,
}

impl State {
    /// Stores (or replaces) one imported configuration without activating it.
    pub fn remember_profile(&mut self, profile: Profile) {
        if !profile.name.trim().is_empty() {
            self.profiles.insert(profile.name.clone(), profile);
        }
    }

    /// Copies the named profile's settings into the active fields.
    pub fn activate_profile(&mut self, name: &str) -> bool {
        let Some(profile) = self.profiles.get(name).cloned() else {
            return false;
        };
        self.config = profile.config;
        self.artifact = profile.artifact;
        self.artifact_path = profile.artifact_path;
        self.artifact_candidates = profile.artifacts;
        self.active_profile = Some(name.to_owned());
        true
    }

    /// Writes the active fields back into their profile, so edits to the form
    /// are not lost when switching configurations.
    pub fn sync_active_profile(&mut self) {
        let Some(name) = self.active_profile.clone() else {
            return;
        };
        if let Some(profile) = self.profiles.get_mut(&name) {
            profile.config = self.config.clone();
            profile.artifact = self.artifact.clone();
            profile.artifact_path = self.artifact_path.clone();
            profile.artifacts = self.artifact_candidates.clone();
        }
    }
}

/// Files of one project's private WildFly installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// `<plugin_dir>/<key>` (parent is the plugin data dir, which exists)
    pub project_dir: String,
    /// `<project_dir>/wildfly-<version>` or the configured existing installation.
    pub home: String,
    /// Whether `home` points outside the plugin-managed directory.
    pub external: bool,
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

/// Stable short hash of text, used to notice that a mirrored profile was saved.
pub fn content_hash(text: &str) -> String {
    format!("{:016x}", fnv1a(text))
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
    // `unzip -d <dir>` only creates `<dir>` itself: its parent must already
    // exist. `plugin_dir` is the parent here, so keep the per-project folder
    // one level below it (no `instances/` mid-level to create first).
    let project_dir = join(&plugin_dir, &project_key(root));
    let configured_home = config.home.trim();
    let external = !configured_home.is_empty();
    let home = if external {
        configured_home.trim_end_matches(['/', '\\']).to_owned()
    } else {
        join(&project_dir, &format!("wildfly-{}", config.version))
    };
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
        external,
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

/// Absolute path of the selected `standalone*.xml` in this project's install.
pub fn server_config_path(paths: &Paths, config: &Config) -> String {
    let name = config.server_config.trim();
    let name = if name.is_empty() {
        DEFAULT_SERVER_CONFIG
    } else {
        name
    };
    join(&paths.configuration, name)
}

/// Every server-profile XML available in the configured installation's
/// `standalone/configuration` folder. Projects often use custom names
/// (`standalone-dev.xml`, `standalone-prod.xml`, …), so all `.xml` files are
/// offered — not only the standard `standalone*.xml` set. Before the
/// distribution is installed the standard list is used as a fallback. The
/// currently selected profile is always included.
pub fn available_server_configs(paths: &Paths, current: &str) -> Vec<String> {
    let mut names: Vec<String> = host::fs::read_dir(&paths.configuration)
        .map(|entries| {
            entries
                .into_iter()
                .map(|e| e.name)
                .filter(|name| {
                    let lower = name.to_ascii_lowercase();
                    lower.ends_with(".xml") && !name.starts_with('.')
                })
                .collect()
        })
        .unwrap_or_default();
    if names.is_empty() {
        names = STANDARD_CONFIGS.iter().map(|s| (*s).to_owned()).collect();
    }
    let current = current.trim();
    if !current.is_empty() && !names.iter().any(|n| n == current) {
        names.push(current.to_owned());
    }
    // Keep the usual profiles first; custom ones are still visible below them.
    names.sort_by_key(|name| {
        let standard = STANDARD_CONFIGS.contains(&name.as_str());
        (!standard, name.to_ascii_lowercase())
    });
    names.dedup();
    names
}

/// Parses the Configuration form's environment field: one `NAME=VALUE` per
/// line, `#` comments and blank lines ignored. Values may contain `=`.
pub fn parse_env(text: &str) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((name, value)) = line.split_once('=') {
            let name = name.trim();
            if !name.is_empty() {
                env.insert(name.to_owned(), value.trim().to_owned());
            }
        }
    }
    env
}

/// The inverse of [`parse_env`], used to populate the editable form field.
pub fn env_text(env: &BTreeMap<String, String>) -> String {
    env.iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("\n")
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

/// What WildFly's `bin/common.sh` (`setDefaultModularJvmOptions`) adds to
/// `JAVA_OPTS` on a modular JDK (9+). The plugin starts `java` directly instead
/// of `standalone.sh`, so it must add them itself: without `java.util` opened,
/// Infinispan's marshalling aborts the boot (`EnumMapExternalizer` →
/// `InaccessibleObjectException`), and JBoss Marshalling needs the others.
pub const MODULAR_JVM_OPTIONS: [&str; 11] = [
    "--add-exports=java.desktop/sun.awt=ALL-UNNAMED",
    "--add-exports=java.naming/com.sun.jndi.ldap=ALL-UNNAMED",
    "--add-opens=java.base/java.lang=ALL-UNNAMED",
    "--add-opens=java.base/java.lang.invoke=ALL-UNNAMED",
    "--add-opens=java.base/java.lang.reflect=ALL-UNNAMED",
    "--add-opens=java.base/java.io=ALL-UNNAMED",
    "--add-opens=java.base/java.security=ALL-UNNAMED",
    "--add-opens=java.base/java.util=ALL-UNNAMED",
    "--add-opens=java.base/java.util.concurrent=ALL-UNNAMED",
    "--add-opens=java.management/javax.management=ALL-UNNAMED",
    "--add-opens=java.naming/javax.naming=ALL-UNNAMED",
];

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
    // Same rule as common.sh: a user-provided --add-modules means they set up
    // the module options themselves.
    if !config.java_opts.contains("--add-modules") {
        args.extend(MODULAR_JVM_OPTIONS.iter().map(|opt| (*opt).to_owned()));
    }
    if debug {
        if !windows {
            args.push("-XX:+StartAttachListener".into());
        }
        args.push(format!(
            "-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:{}",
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
    let server_args = shell_words(&config.server_args);
    let has_profile = server_args
        .iter()
        .any(|a| a == "-c" || a == "--server-config" || a.starts_with("--server-config="));
    args.extend(server_args);
    if !has_profile {
        let name = config.server_config.trim();
        args.push("-c".into());
        args.push(if name.is_empty() {
            DEFAULT_SERVER_CONFIG.into()
        } else {
            name.into()
        });
    }
    args
}

/// `jboss-cli` argv for one management command (uses `process:java`, already
/// approved).
fn cli_args(config: &Config, paths: &Paths, command: &str) -> Vec<String> {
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
        format!("--command={command}"),
    ]
}

/// `jboss-cli :shutdown` argv.
pub fn shutdown_args(config: &Config, paths: &Paths) -> Vec<String> {
    cli_args(config, paths, ":shutdown")
}

/// `jboss-cli undeploy <artifact>` argv: removes the deployment from a running
/// server (the scanner files are deleted separately).
pub fn undeploy_args(config: &Config, paths: &Paths, artifact: &str) -> Vec<String> {
    cli_args(config, paths, &format!("undeploy \"{artifact}\""))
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
        let a = project_key("/projects/app");
        let b = project_key("/projects/app");
        let c = project_key("/projects/other app");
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
            external: false,
        };
        let run = java_args(&config, &paths, false, false);
        assert!(run.contains(&"-Xms128m".to_owned()));
        assert!(run.contains(&"-Xmx1024m".to_owned()));
        assert!(run.contains(&"-XX:+UseG1GC".to_owned()));
        assert!(run.contains(&format!("-Djboss.http.port=8080")));
        assert!(run.contains(&"org.jboss.as.standalone".to_owned()));
        assert!(!run.iter().any(|a| a.contains("jdwp")));
        // standalone.sh adds these on a modular JDK; starting java directly
        // must not lose them (Infinispan marshalling needs java.util opened).
        assert!(
            run.contains(&"--add-opens=java.base/java.util=ALL-UNNAMED".to_owned()),
            "{run:?}"
        );

        let mut custom = config.clone();
        custom.java_opts = "--add-modules=java.se".into();
        let custom = java_args(&custom, &paths, false, false);
        assert!(!custom.iter().any(|a| a.starts_with("--add-opens=")));

        let debug = java_args(&config, &paths, true, false);
        assert!(
            debug
                .iter()
                .any(|a| a.contains("jdwp") && a.contains(&config.debug_port.to_string()))
        );
        // Debug waits for the debugger (Remote JVM Debug) before booting.
        assert!(
            debug.iter().any(|a| a.contains("suspend=y")),
            "{debug:?}"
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
    fn the_extraction_target_parent_is_the_plugin_dir() {
        // Regression: `unzip -d` cannot create parent directories. The
        // per-project folder must sit directly under the (existing) plugin dir.
        let _host = openidea_plugin::mock::MockHost::install();
        let paths = paths("/proj", &Config::for_root("/proj")).unwrap();
        let dir = host::fs::plugin_dir().unwrap();
        assert_eq!(
            paths.project_dir.rsplit_once('/').map(|(p, _)| p),
            Some(dir.as_str())
        );
        assert_eq!(
            host::fs::stat(&dir).unwrap().kind,
            openidea_plugin::FileKind::Directory
        );
    }

    #[test]
    fn windows_paths_are_detected() {
        assert!(is_windows(r"C:\projects\app"));
        assert!(!is_windows("/projects/app"));
    }

    #[test]
    fn every_xml_profile_of_an_existing_installation_is_offered() {
        let host = openidea_plugin::mock::MockHost::install()
            .with_capabilities(&["fs.read:/opt/wildfly", "storage"]);
        let config = Config {
            home: "/opt/wildfly".into(),
            ..Config::for_root("/proj")
        };
        let paths = paths("/proj", &config).unwrap();
        assert!(paths.external);
        for name in [
            "standalone.xml",
            "standalone-dev.xml",
            "standalone-prod.xml",
            "custom.xml",
        ] {
            host.add_external_file(&join(&paths.configuration, name), "<server/>");
        }
        host.add_external_file(&join(&paths.configuration, "notes.txt"), "not xml");
        let names = available_server_configs(&paths, "standalone-dev.xml");
        assert!(names.contains(&"standalone.xml".to_owned()));
        assert!(names.contains(&"standalone-dev.xml".to_owned()));
        assert!(names.contains(&"standalone-prod.xml".to_owned()));
        assert!(names.contains(&"custom.xml".to_owned()));
        assert!(!names.contains(&"notes.txt".to_owned()));
    }

    #[test]
    fn environment_text_round_trips() {
        let env = parse_env("A=1\n# comment\n\nB=two=three\n  C = spaced value  \n");
        assert_eq!(env.get("A").map(String::as_str), Some("1"));
        assert_eq!(env.get("B").map(String::as_str), Some("two=three"));
        assert_eq!(env.get("C").map(String::as_str), Some("spaced value"));
        assert_eq!(parse_env(&env_text(&env)), env);
    }
}
