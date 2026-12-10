//! Import of IntelliJ IDEA Ultimate's WildFly/JBoss run configurations.
//!
//! IDEA Ultimate (with its bundled WildFly plugin) stores `JBossConfiguration`
//! entries in `.idea/workspace.xml` (`<component name="RunManager">`), in
//! `.idea/runConfigurations/*.xml` / `.run/*.run.xml`
//! (`<component name="ProjectRunConfigurationManager">`). OpenIDEA's own
//! JetBrains importer deliberately skips that type, so this plugin reads it.
//!
//! The import reuses the existing WildFly installation IntelliJ was pointed
//! at, including its environment variables and custom `standalone*.xml`
//! profiles, so "Import .idea and Run" works without a fresh download. Several
//! configurations are kept side by side and can be switched later. The import
//! is always previewed and confirmed by the user, never applied silently.

use crate::config::{self, Config};
use crate::i18n;
use openidea_plugin::Error;
use openidea_plugin::host::{self, Project};
use quick_xml::events::Event;
use quick_xml::{Reader, XmlVersion};
use std::collections::BTreeMap;

/// One importable run configuration, already mapped to this plugin's options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Import {
    /// File the configuration came from (relative to the project root).
    pub source: String,
    /// Name of the IntelliJ run configuration.
    pub name: String,
    /// The resulting per-project settings.
    pub config: Config,
    /// Artifact to deploy, when IDEA declared one.
    pub artifact: Option<String>,
    /// Exact artifact path declared in the deployment entry, when present.
    pub artifact_path: Option<String>,
    /// Every artifact name found in the run configuration and in
    /// `.idea/artifacts/*.xml`; kept as deploy candidates.
    pub artifacts: Vec<String>,
    /// Existing WildFly/JBoss home detected from JBOSS_HOME, the startup
    /// script or the log paths. The user chooses whether to use or copy it.
    pub jboss_home: Option<String>,
    /// Human-readable list of what was recognised (shown before applying).
    pub found: Vec<String>,
    /// Things that were noticed but deliberately not imported.
    pub warnings: Vec<String>,
}

impl Import {
    pub fn summary(&self) -> String {
        let mut out = format!("{} ({}):\n", self.name, self.source);
        out.push_str(
            &self
                .found
                .iter()
                .map(|f| format!("  • {f}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        if !self.warnings.is_empty() {
            out.push_str(&i18n::t("\n\nNot imported:\n"));
            out.push_str(
                &self
                    .warnings
                    .iter()
                    .map(|w| format!("  • {w}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        out
    }
}

// --------------------------------------------------------------------------- XML

#[derive(Debug, Default)]
struct El {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<El>,
    /// Text content (`<output-path>` in `.idea/artifacts/*.xml`).
    text: String,
}

impl El {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn descendants<'a>(&'a self, out: &mut Vec<&'a El>) {
        for child in &self.children {
            out.push(child);
            child.descendants(out);
        }
    }
}

fn attributes(tag: &quick_xml::events::BytesStart<'_>) -> Vec<(String, String)> {
    tag.attributes()
        .filter_map(|a| a.ok())
        .map(|a| {
            let key = a.key.as_ref().to_owned();
            let value = a
                .normalized_value(XmlVersion::Implicit1_0)
                .map(|v| v.into_owned())
                .unwrap_or_default();
            (key, value)
        })
        .collect()
}

/// A small tolerant DOM: enough for `<configuration>` trees, with XML entities
/// unescaped. Invalid or truncated XML yields no configurations instead of an
/// error — IDEA's workspace.xml is large and often half-written.
fn parse(xml: &str) -> El {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<El> = vec![El::default()];
    loop {
        let Ok(event) = reader.read_event() else {
            break;
        };
        match event {
            Event::Start(tag) => {
                let name = tag.name().as_ref().to_owned();
                stack.push(El {
                    name,
                    attrs: attributes(&tag),
                    ..El::default()
                });
            }
            Event::Empty(tag) => {
                let name = tag.name().as_ref().to_owned();
                let el = El {
                    name,
                    attrs: attributes(&tag),
                    ..El::default()
                };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(el);
                }
            }
            Event::Text(tag) => {
                if let Some(el) = stack.last_mut() {
                    let text = quick_xml::escape::unescape(tag.as_ref())
                        .map(|v| v.into_owned())
                        .unwrap_or_else(|_| tag.as_ref().to_owned());
                    el.text.push_str(&text);
                }
            }
            Event::CData(tag) => {
                if let Some(el) = stack.last_mut() {
                    el.text.push_str(tag.as_ref());
                }
            }
            Event::End(_) => {
                if stack.len() > 1 {
                    let el = stack.pop().expect("len checked");
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(el);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    while stack.len() > 1 {
        let el = stack.pop().expect("len checked");
        if let Some(parent) = stack.last_mut() {
            parent.children.push(el);
        }
    }
    stack.pop().unwrap_or_default()
}

fn is_wildfly(configuration: &El) -> bool {
    let ty = configuration.attr("type").unwrap_or_default();
    let factory = configuration.attr("factoryName").unwrap_or_default();
    ty.eq_ignore_ascii_case("JBossConfiguration")
        || ty.contains("WildFly")
        || ty.contains("JBoss")
        || factory.contains("WildFly")
        || factory.contains("JBoss")
}

fn configurations<'a>(doc: &'a El, out: &mut Vec<&'a El>) {
    let mut all = Vec::new();
    doc.descendants(&mut all);
    for el in all {
        if el.name == "configuration"
            && el.attr("default") != Some("true")
            && el.attr("temporary") != Some("true")
            && is_wildfly(el)
        {
            out.push(el);
        }
    }
}

// --------------------------------------------------------------------------- mapping

#[derive(Debug, Default)]
struct Raw {
    name: String,
    /// Options declared directly on the configuration (not in wrappers).
    options: BTreeMap<String, String>,
    values: Vec<String>,
    artifacts: Vec<String>,
    artifact_path: Option<String>,
    env: BTreeMap<String, String>,
    before_launch: Vec<config::LaunchStep>,
    jboss_home: Option<String>,
    vm: String,
    program: String,
}

fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

fn option_value<'a>(el: &'a El, name: &str) -> Option<&'a str> {
    el.children.iter().find_map(|child| {
        (local_name(&child.name) == "option" && child.attr("name") == Some(name))
            .then(|| child.attr("value"))
            .flatten()
    })
}

fn collect_named<'a>(el: &'a El, name: &str, out: &mut Vec<&'a El>) {
    for child in &el.children {
        if local_name(&child.name) == name {
            out.push(child);
        }
        collect_named(child, name, out);
    }
}

/// `$USER_HOME$` is not a shell variable; expand it when the process happens to
/// expose HOME/USERPROFILE, and keep `~` as a portable fallback the IDE's
/// directory picker understands.
fn user_home() -> Option<String> {
    std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok())
        .filter(|home| !home.trim().is_empty())
}

fn expand_user(value: &str) -> String {
    match user_home() {
        Some(home) => value.replace("$USER_HOME$", home.trim_end_matches(['/', '\\'])),
        None => value.replace("$USER_HOME$", "~"),
    }
}

fn has_tilde(value: &str) -> bool {
    value == "~"
        || value.starts_with("~/")
        || value.starts_with("~\\")
        || value.contains("~/")
        || value.contains("~\\")
}

/// Expands a `~` path prefix. Maven goals keep the settings file after other
/// arguments (`-s ~/.m2/settings.xml`), so replace it anywhere, not only at 0.
fn expand_tilde(value: &str, home: &str) -> String {
    let home = home.trim_end_matches(['/', '\\']);
    if value == "~" {
        return home.to_owned();
    }
    value
        .replace("~/", &format!("{home}/"))
        .replace("~\\", &format!("{home}\\"))
}

/// Infers WildFly's home from a script (`…/bin/standalone.sh`) or a log path
/// (`…/standalone/log/server.log`).
fn home_from_path(path: &str) -> Option<String> {
    let path = expand_user(path);
    let normalized = path.replace('\\', "/");
    for marker in ["/bin/standalone.sh", "/bin/standalone.bat"] {
        if let Some(home) = normalized.strip_suffix(marker)
            && !home.is_empty()
        {
            return Some(home.to_owned());
        }
    }
    for marker in [
        "/standalone/log/server.log",
        "/standalone/log/queries.log",
        "/standalone/log",
    ] {
        if let Some(home) = normalized.strip_suffix(marker)
            && !home.is_empty()
        {
            return Some(home.to_owned());
        }
    }
    None
}

fn raw(configuration: &El, root: &str) -> Raw {
    let mut out = Raw {
        name: configuration.attr("name").unwrap_or_default().to_owned(),
        ..Raw::default()
    };
    for child in &configuration.children {
        let name = local_name(&child.name);
        if name == "option" {
            let key = child.attr("name").unwrap_or_default().to_owned();
            let value = child.attr("value").unwrap_or_default().to_owned();
            if !key.is_empty() && !value.is_empty() {
                out.options.insert(key, value);
            }
        }
    }

    let mut descendants = Vec::new();
    configuration.descendants(&mut descendants);
    for el in descendants {
        let name = local_name(&el.name);
        if name == "option" {
            if let Some(value) = el.attr("value").filter(|v| !v.is_empty()) {
                out.values.push(value.to_owned());
            }
        } else if name == "deployment" {
            if let Some(name) = el.attr("name") {
                out.artifacts.push(name.to_owned());
            }
            let mut files = Vec::new();
            collect_named(el, "file", &mut files);
            for file in files {
                if let Some(path) = file.attr("path").filter(|p| !p.trim().is_empty()) {
                    let expanded = idea_path(path, root);
                    let base = expanded.rsplit(['/', '\\']).next().unwrap_or("").to_owned();
                    if let Some(name) = artifact_name(&base) {
                        out.artifacts.push(name);
                    }
                    out.artifact_path.get_or_insert(expanded);
                }
            }
        } else if name == "artifact"
            && let Some(name) = el.attr("name")
        {
            out.artifacts.push(name.to_owned());
        }
    }

    // Environment variables are stored in sibling <EnvironmentVariables>
    // blocks, once per Run/Debug wrapper. Merge by name (same values in IDEA).
    let mut environments = Vec::new();
    collect_named(configuration, "EnvironmentVariables", &mut environments);
    for env in environments {
        let Some(name) = option_value(env, "NAME").filter(|n| !n.is_empty()) else {
            continue;
        };
        let value = option_value(env, "VALUE").unwrap_or_default();
        out.env
            .insert(name.to_owned(), expand_user(&idea_path(value, root)));
    }

    // IntelliJ stores "Before launch" Maven tasks as enabled option attributes.
    let mut options = Vec::new();
    collect_named(configuration, "option", &mut options);
    for option in &options {
        if option.attr("name") == Some("DEBUG_PORT")
            && let Some(value) = option.attr("value").filter(|v| !v.is_empty())
        {
            out.options.insert("DEBUG_PORT".into(), value.to_owned());
        }
    }
    for option in options {
        if option.attr("name") != Some("Maven.BeforeRunTask") {
            continue;
        }
        let file = option
            .attr("file")
            .map(|f| expand_user(&idea_path(f, root)))
            .unwrap_or_default();
        let goals = option.attr("goal").map(expand_user).unwrap_or_default();
        if file.is_empty() && goals.is_empty() {
            continue;
        }
        out.before_launch.push(config::LaunchStep {
            enabled: option.attr("enabled") != Some("false"),
            file,
            goals,
        });
    }

    // JBOSS_HOME, the first startup script and any log path all identify the
    // installation IDEA was using.
    if let Some(home) = out
        .options
        .get("JBOSS_HOME")
        .map(|value| expand_user(&idea_path(value, root)))
        .filter(|value| !value.trim().is_empty())
    {
        out.jboss_home = Some(home.trim_end_matches(['/', '\\']).to_owned());
    }
    let mut wrappers = Vec::new();
    collect_named(configuration, "ConfigurationWrapper", &mut wrappers);
    let mut wrapper_vm = Vec::new();
    for wrapper in wrappers {
        let runner = wrapper.attr("RunnerId").unwrap_or_default();
        let mut startups = Vec::new();
        collect_named(wrapper, "STARTUP", &mut startups);
        for startup in startups {
            let use_default = option_value(startup, "USE_DEFAULT") == Some("true");
            let script = option_value(startup, "SCRIPT").unwrap_or_default();
            if out.jboss_home.is_none() {
                out.jboss_home = home_from_path(script);
            }
            if !use_default {
                // JVM options come from the Run wrapper; Program arguments
                // also carry the Debug wrapper's bind address, which the
                // plugin uses for both Run and Debug.
                if runner == "Run"
                    && let Some(vm) =
                        option_value(startup, "VM_PARAMETERS").filter(|v| !v.trim().is_empty())
                {
                    wrapper_vm.push(vm.to_owned());
                }
                if let Some(program) = option_value(startup, "PROGRAM_PARAMETERS") {
                    out.program.push(' ');
                    out.program.push_str(program);
                }
            }
        }
    }
    let mut logs = Vec::new();
    collect_named(configuration, "log_file", &mut logs);
    for log in logs {
        if out.jboss_home.is_none()
            && let Some(path) = log.attr("path")
        {
            out.jboss_home = home_from_path(path);
        }
    }

    if let Some(vm) = out
        .options
        .get("COMMON_VM_ARGUMENTS")
        .or_else(|| out.options.get("VM_PARAMETERS"))
        .or_else(|| out.options.get("VM_OPTIONS"))
        .or_else(|| out.options.get("SCRIPT_PARAMETERS"))
        .cloned()
    {
        out.vm = vm;
    }
    if !wrapper_vm.is_empty() {
        if !out.vm.is_empty() {
            out.vm.push(' ');
        }
        out.vm.push_str(&wrapper_vm.join(" "));
    }
    if let Some(program) = out.options.get("PROGRAM_PARAMETERS").cloned() {
        out.program = format!("{program} {}", out.program);
    }
    out
}

/// IDEA writes `app:war exploded`; the deployment scanner wants `app.war`.
pub fn artifact_name(name: &str) -> Option<String> {
    let name = name.trim().trim_end_matches(" exploded").trim();
    if name.ends_with(".war") || name.ends_with(".ear") || name.ends_with(".jar") {
        return Some(name.to_owned());
    }
    for (marker, ext) in [(":war", ".war"), (":ear", ".ear"), (":jar", ".jar")] {
        if let Some(pos) = name.find(marker) {
            let clean = name[..pos].trim().trim_start_matches(':');
            if clean.is_empty() || clean.chars().any(|c| c.is_whitespace() || c == ':') {
                return None;
            }
            return Some(format!("{}{}", clean, ext));
        }
    }
    None
}

fn last_digits(text: &str) -> Option<u16> {
    let digits: String = text
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
}

fn version_in(text: &str) -> Option<String> {
    // `wildfly-37.0.1.Final`, `WildFly 37.0.1.Final`, or a bare `37.0.1`.
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit()
            || (i > 0 && (bytes[i - 1].is_ascii_digit() || bytes[i - 1] == b'.'))
        {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'.') {
            j += 1;
        }
        let number = text[i..j].trim_end_matches('.');
        let parts: Vec<&str> = number.split('.').collect();
        let numeric = parts.len() >= 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        let tail = &text[j..];
        let finalish = tail.is_empty()
            || tail.starts_with("Final")
            || tail.starts_with(|c: char| !c.is_ascii_alphanumeric());
        if numeric && finalish {
            return Some(format!("{number}.Final"));
        }
        i = j.max(i + 1);
    }
    None
}

fn token_value(token: &str, prefix: &str) -> Option<String> {
    token
        .strip_prefix(prefix)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// Maps one IntelliJ `JBossConfiguration` into this plugin's `Config`.
fn map(root: &str, source: &str, configuration: &El) -> Import {
    let r = raw(configuration, root);
    let mut config = Config::for_root(root);
    let mut found: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // Version: the configuration name, JBOSS_HOME or the startup script. Do
    // not scan every option value: bind addresses (10.52.141.55) and port
    // numbers look like versions and used to override the default.
    let version_hint = format!(
        "{} {} {}",
        r.name,
        r.jboss_home.as_deref().unwrap_or_default(),
        r.options
            .get("JBOSS_HOME")
            .map(String::as_str)
            .unwrap_or_default(),
    );
    if let Some(version) = version_in(&version_hint) {
        config.version = version.clone();
        found.push(i18n::tf("version {version}", &[("version", &version)]));
    }

    // Explicit IDEA options, when present.
    if let Some(offset) = r
        .options
        .get("PORT_OFFSET")
        .and_then(|v| v.parse::<u16>().ok())
    {
        config.port_offset = offset;
    }
    if let Some(port) = r.options.get("PORT").and_then(|v| v.parse::<u16>().ok()) {
        config.debug_port = port;
    }
    if let Some(port) = r
        .options
        .get("DEBUG_PORT")
        .and_then(|v| v.parse::<u16>().ok())
    {
        config.debug_port = port;
    }

    // VM options: memory, GC, port offset, ports, JDWP, extra -D/-XX flags.
    let vm = if r.vm.trim().is_empty() {
        r.values
            .iter()
            .filter(|v| v.contains("-X") || v.contains("-D") || v.contains("jdwp"))
            .cloned()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        r.vm.clone()
    };
    let mut java_opts = Vec::new();
    // `-Djboss.http.port` / `-Djboss.management.http.port` are *base* ports:
    // export() writes them as effective-port minus offset, and launch applies
    // the offset again. Collect them here and normalise once, after the whole
    // VM string (which may declare the offset later) has been read.
    let mut base_http: Option<u16> = None;
    let mut base_management: Option<u16> = None;
    for token in config::shell_words(&vm) {
        if let Some(value) = token_value(&token, "-Xms") {
            config.xms = value.clone();
            found.push(format!("-Xms{value}"));
        } else if let Some(value) = token_value(&token, "-Xmx") {
            config.xmx = value.clone();
            found.push(format!("-Xmx{value}"));
        } else if token.starts_with("-XX:+Use") && token.ends_with("GC") {
            let gc = &token[8..token.len() - 2];
            let id = match gc {
                "G1" => "g1",
                "Z" => "zgc",
                "Parallel" => "parallel",
                "Serial" => "serial",
                "Shenandoah" => "shenandoah",
                _ => "default",
            };
            config.gc = id.into();
            found.push(format!("GC {id}"));
        } else if let Some(value) = token_value(&token, "-Djboss.socket.binding.port-offset=") {
            if let Ok(offset) = value.parse::<u16>() {
                config.port_offset = offset;
                found.push(i18n::tf(
                    "port offset {offset}",
                    &[("offset", &offset.to_string())],
                ));
            }
        } else if let Some(value) = token_value(&token, "-Djboss.http.port=") {
            if let Ok(port) = value.parse::<u16>() {
                base_http = Some(port);
            }
        } else if let Some(value) = token_value(&token, "-Djboss.management.http.port=") {
            if let Ok(port) = value.parse::<u16>() {
                base_management = Some(port);
            }
        } else if let Some(value) = token_value(&token, "-Djboss.server.default.config=") {
            config.server_config = value;
            found.push(i18n::tf(
                "server profile {profile}",
                &[("profile", &config.server_config)],
            ));
        } else if let Some(value) = token_value(&token, "-Djboss.bind.address=") {
            config.bind_address = value;
        } else if token.contains("jdwp") {
            if let Some(port) = last_digits(&token) {
                config.debug_port = port;
                found.push(i18n::tf("JDWP port {port}", &[("port", &port.to_string())]));
            }
        } else if token.starts_with("-D") || token.starts_with("-XX:") || token.starts_with("-X") {
            java_opts.push(token);
        }
    }
    if !java_opts.is_empty() {
        found.push(i18n::tf(
            "{count} extra JVM option(s)",
            &[("count", &java_opts.len().to_string())],
        ));
        config.java_opts = java_opts.join(" ");
    }

    // Program parameters: `-c standalone-full.xml` selects the server profile,
    // `-b` sets the bind address, everything else stays as server arguments.
    if !r.program.trim().is_empty() {
        let args = config::shell_words(&r.program);
        let mut rest: Vec<String> = Vec::new();
        let mut profile_from_program = false;
        let mut i = 0;
        while i < args.len() {
            let token = &args[i];
            if token == "-c" && i + 1 < args.len() {
                config.server_config = args[i + 1].clone();
                profile_from_program = true;
                i += 2;
                continue;
            }
            if (token == "-b" || token == "--bind-address") && i + 1 < args.len() {
                config.bind_address = args[i + 1].clone();
                found.push(i18n::tf(
                    "bind address {address}",
                    &[("address", &config.bind_address)],
                ));
                i += 2;
                continue;
            }
            if let Some(name) = token.strip_prefix("--server-config=") {
                config.server_config = name.to_owned();
                profile_from_program = true;
            } else if let Some(address) = token.strip_prefix("--bind-address=") {
                config.bind_address = address.to_owned();
            } else {
                rest.push(token.clone());
            }
            i += 1;
        }
        if profile_from_program && config.server_config != config::DEFAULT_SERVER_CONFIG {
            found.push(i18n::tf(
                "server profile {profile}",
                &[("profile", &config.server_config)],
            ));
        }
        if !rest.is_empty() {
            config.server_args = rest.join(" ");
            found.push(i18n::tf(
                "server arguments: {args}",
                &[("args", &config.server_args)],
            ));
        }
    }

    // Normalise imported base ports to effective ports exactly once.
    if let Some(base) = base_http {
        config.http_port = base.saturating_add(config.port_offset);
        found.push(i18n::tf(
            "HTTP port {port}",
            &[("port", &config.http_port.to_string())],
        ));
    }
    if let Some(base) = base_management {
        config.management_port = base.saturating_add(config.port_offset);
        found.push(i18n::tf(
            "management port {port}",
            &[("port", &config.management_port.to_string())],
        ));
    }
    // Rebase the ports that were not explicitly overridden.
    let derived = Config::for_root(root);
    if base_http.is_none() && config.port_offset != derived.port_offset {
        config.http_port = 8080 + config.port_offset;
    }
    if base_management.is_none() && config.port_offset != derived.port_offset {
        config.management_port = 9990 + config.port_offset;
    }
    if config.debug_port == derived.debug_port && config.port_offset != derived.port_offset {
        config.debug_port = 8787 + config.port_offset;
    }
    if config.port_offset != derived.port_offset {
        found.push(i18n::tf(
            "HTTP {http} · management {mgmt} · JDWP {jdwp}",
            &[
                ("http", &config.http_port.to_string()),
                ("mgmt", &config.management_port.to_string()),
                ("jdwp", &config.debug_port.to_string()),
            ],
        ));
    }

    let mut artifacts: Vec<String> = Vec::new();
    for name in &r.artifacts {
        if let Some(name) = artifact_name(name)
            && !artifacts.contains(&name)
        {
            artifacts.push(name);
        }
    }
    let artifact = artifacts.first().cloned();
    if let Some(artifact) = &artifact {
        found.push(i18n::tf("artifact {artifact}", &[("artifact", artifact)]));
    }
    if let Some(path) = &r.artifact_path {
        found.push(i18n::tf("artifact path {path}", &[("path", path)]));
    }
    if let Some(home) = &r.jboss_home {
        found.push(i18n::tf(
            "existing WildFly installation {home}",
            &[("home", home)],
        ));
    }
    if !r.env.is_empty() {
        found.push(i18n::tf(
            "{count} environment variable(s)",
            &[("count", &r.env.len().to_string())],
        ));
    }
    if !r.before_launch.is_empty() {
        found.push(i18n::tf(
            "{count} before-launch step(s)",
            &[("count", &r.before_launch.len().to_string())],
        ));
    }
    config.env = r.env;
    config.before_launch = r.before_launch;
    // Use the installation IntelliJ itself was running: this is what makes
    // "Import .idea and Run" work with an already-installed WildFly and its
    // custom `standalone*.xml` profiles. JBOSS_HOME is also exported to the
    // server process so scripts and tools that read it keep working.
    if let Some(home) = &r.jboss_home {
        config.home = home.clone();
        config
            .env
            .entry("JBOSS_HOME".into())
            .or_insert_with(|| home.clone());
        found.push(i18n::tf("JBOSS_HOME {home}", &[("home", home)]));
    }

    if r.options
        .keys()
        .any(|k| k.contains("JRE") || k.contains("SDK"))
    {
        warnings.push(i18n::t(
            "IntelliJ alternative JDK (the server uses the approved `java` on PATH)",
        ));
    }
    if r.options
        .keys()
        .any(|k| k.contains("USER") || k.contains("PASSWORD"))
    {
        warnings.push(i18n::t("server credentials (not imported for security)"));
    }
    if found.is_empty() {
        found.push(i18n::t(
            "no recognized setting — the default configuration will be used",
        ));
    }

    Import {
        source: source.into(),
        name: r.name,
        config,
        artifact,
        artifact_path: r.artifact_path,
        artifacts,
        jboss_home: r.jboss_home,
        found,
        warnings,
    }
}

// --------------------------------------------------------------------------- discovery

const GLOBS: [&str; 2] = [".run/*.run.xml", ".idea/runConfigurations/*.xml"];
const ARTIFACT_GLOB: &str = ".idea/artifacts/*.xml";

/// IDEA's `$PROJECT_DIR$` / `$MODULE_DIR$` placeholders are the project root
/// here; other path variables are left alone (they cannot be resolved safely).
fn idea_path(value: &str, root: &str) -> String {
    let mut out = value.trim().to_owned();
    for variable in [
        "$PROJECT_DIR$",
        "$MODULE_DIR$",
        "$MODULE_WORKING_DIR$",
        "$ContentRoot$",
        "$ProjectFileDir$",
    ] {
        out = out.replace(variable, root);
    }
    out
}

/// Files IDEA may keep run configurations in, in OpenIDEA's own precedence
/// order; only those that exist are returned.
fn sources(project: &Project) -> Vec<String> {
    let mut out = Vec::new();
    for glob in GLOBS {
        if let Ok(files) = project.find_files(glob, 50) {
            out.extend(files);
        }
    }
    if project.exists(".idea/workspace.xml").unwrap_or(false) {
        out.push(".idea/workspace.xml".into());
    }
    out.sort();
    out.dedup();
    out
}

/// Artifact names from `.idea/artifacts/*.xml`. IDEA stores both the artifact
/// declaration (`<artifact name="app:war">`) and, for archive artifacts, an
/// `<output-path>` ending in `.war`/`.ear`.
pub fn artifact_candidates(project: &Project, root: &str) -> Vec<String> {
    let Ok(files) = project.find_files(ARTIFACT_GLOB, 100) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for file in files {
        let Ok(text) = project.read_file(&file) else {
            continue;
        };
        let doc = parse(&text);
        let mut elements = Vec::new();
        doc.descendants(&mut elements);
        for el in elements {
            if el.name == "artifact" {
                if let Some(name) = el.attr("name").and_then(artifact_name) {
                    out.push(name);
                }
            } else if el.name == "output-path" {
                let path = idea_path(&el.text, root);
                let name = path.rsplit(['/', '\\']).next().unwrap_or("").trim();
                if (name.ends_with(".war") || name.ends_with(".ear")) && !name.contains('$') {
                    out.push(name.to_owned());
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out.truncate(50);
    out
}

/// Whether the project has anything that looks like IntelliJ configuration.
pub fn detect(project: &Project) -> bool {
    !sources(project).is_empty()
}

/// All WildFly/JBoss run configurations found in `.idea` / `.run`.
pub fn scan(project: &Project, root: &str) -> Result<Vec<Import>, Error> {
    let extra = artifact_candidates(project, root);
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for source in sources(project) {
        let label = source
            .strip_prefix(&format!("{}/", root.trim_end_matches('/')))
            .unwrap_or(&source)
            .to_owned();
        let Ok(text) = project.read_file(&source) else {
            continue;
        };
        if !text.contains("configuration") {
            continue;
        }
        let doc = parse(&text);
        let mut found_configs = Vec::new();
        configurations(&doc, &mut found_configs);
        for configuration in found_configs {
            let mut import = map(root, &label, configuration);
            for name in &extra {
                if !import.artifacts.contains(name) {
                    import.artifacts.push(name.clone());
                }
            }
            if import.artifact.is_none() {
                import.artifact = import.artifacts.first().cloned();
                if let Some(artifact) = &import.artifact {
                    import
                        .found
                        .push(i18n::tf("artifact {artifact}", &[("artifact", artifact)]));
                }
            }
            if extra.len() > 1 {
                import.found.push(i18n::tf(
                    "{count} artifacts in .idea/artifacts",
                    &[("count", &extra.len().to_string())],
                ));
            }
            if seen.insert(import.name.clone()) {
                out.push(import);
            }
        }
    }
    Ok(out)
}

fn into_profile(import: &Import) -> config::Profile {
    config::Profile {
        name: import.name.clone(),
        source: import.source.clone(),
        config: import.config.clone(),
        artifact: import.artifact.clone(),
        artifact_path: import.artifact_path.clone(),
        artifacts: import.artifacts.clone(),
    }
}

/// Applies a single import to the project's stored state.
#[allow(dead_code)]
pub fn apply(root: &str, import: &Import) -> Result<(), Error> {
    apply_many(root, std::slice::from_ref(import), &import.name)
}

/// Saves every discovered configuration as a selectable profile and makes
/// `active` the one currently in use. All profiles survive the import, so the
/// user can switch between them later without re-importing.
pub fn apply_many(root: &str, imports: &[Import], active: &str) -> Result<(), Error> {
    let mut state = config::load(root);
    for import in imports {
        state.remember_profile(into_profile(import));
    }
    state.idea_imported = true;
    if !state.activate_profile(active)
        && let Some(first) = imports.first()
    {
        state.activate_profile(&first.name);
    }
    config::save(root, &state)
}

/// The user's home folder without relying on the WASI environment (the plugin
/// sandbox has no `HOME`): `java` is a required capability of this plugin, and
/// its `user.home` system property is exactly the folder IntelliJ's
/// `$USER_HOME$` meant. `None` when java cannot run; the caller then asks.
fn detected_user_home() -> Option<String> {
    let out = host::run_command(
        &host::Command::new("java").args(["-XshowSettings:properties", "-version"]),
        None,
        None,
    )
    .ok()?;
    format!("{}\n{}", out.stdout, out.stderr)
        .lines()
        .find_map(|line| line.trim().strip_prefix("user.home = "))
        .map(|home| home.trim().trim_end_matches(['/', '\\']).to_owned())
        .filter(|home| !home.is_empty())
}

/// Replaces `~` paths that stayed unresolved because the plugin's WASI exposes
/// no `HOME`. Java and the host's process API do not expand `~`, so an imported
/// script (`$USER_HOME$/programas/wildfly/bin/standalone.sh`) or Maven goal
/// (`-s ~/.m2/settings.xml`) needs a real path before it can run. The home
/// folder comes from `java`'s `user.home`; only when that is unavailable is the
/// user asked to pick it. Every `~` path is expanded with it, including
/// symlinked installation directories.
pub fn resolve_user_paths(imports: &mut [Import]) -> Result<(), Error> {
    let needs_home = imports.iter().any(|import| {
        import.jboss_home.as_deref().is_some_and(has_tilde)
            || has_tilde(&import.config.home)
            || import.artifact_path.as_deref().is_some_and(has_tilde)
            || import.config.env.values().any(|value| has_tilde(value))
            || import
                .config
                .before_launch
                .iter()
                .any(|step| has_tilde(&step.file) || has_tilde(&step.goals))
    });
    if !needs_home {
        return Ok(());
    }
    let home = match detected_user_home() {
        Some(home) => home,
        None => {
            let Some(picked) =
                host::pick_directory(&i18n::t("User home folder ($USER_HOME$ / ~)"), None)?
            else {
                return Ok(());
            };
            picked.trim_end_matches(['/', '\\']).to_owned()
        }
    };
    if home.is_empty() {
        return Ok(());
    }
    for import in imports {
        if let Some(raw) = import.jboss_home.clone() {
            let expanded = expand_tilde(&raw, &home);
            if expanded != raw {
                import.jboss_home = Some(expanded.clone());
                import.config.home = expanded.clone();
                import
                    .config
                    .env
                    .insert("JBOSS_HOME".into(), expanded.clone());
                for text in &mut import.found {
                    *text = text.replace(&raw, &expanded);
                }
            }
        }
        import.config.home = expand_tilde(&import.config.home, &home);
        if let Some(path) = import.artifact_path.take() {
            import.artifact_path = Some(expand_tilde(&path, &home));
        }
        for value in import.config.env.values_mut() {
            *value = expand_tilde(value, &home);
        }
        for step in &mut import.config.before_launch {
            step.file = expand_tilde(&step.file, &home);
            step.goals = expand_tilde(&step.goals, &home);
        }
        for text in &mut import.found {
            *text = expand_tilde(text, &home);
        }
    }
    Ok(())
}

/// The configuration IntelliJ marks as selected in its RunManager
/// (`RunManager selected="JBoss/WildFly Server.Wildfly Dev"`).
pub fn selected_name(project: &Project) -> Option<String> {
    for source in sources(project) {
        let Ok(text) = project.read_file(&source) else {
            continue;
        };
        if !text.contains("RunManager") {
            continue;
        }
        let doc = parse(&text);
        let mut elements = Vec::new();
        doc.descendants(&mut elements);
        for el in elements {
            if el.name != "component" || el.attr("name") != Some("RunManager") {
                continue;
            }
            let Some(selected) = el.attr("selected").filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            // IntelliJ prefixes the run configuration name with the factory
            // (`JBoss/WildFly Server.`, `JBoss Server.`, …).
            let name = selected
                .split_once('.')
                .filter(|(prefix, _)| prefix.contains("JBoss") || prefix.contains("WildFly"))
                .map(|(_, name)| name)
                .unwrap_or(selected);
            return Some(name.trim().to_owned());
        }
    }
    None
}

// --------------------------------------------------------------------------- export

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// The shared `.run` file IntelliJ (and OpenIDEA's own importer) reads.
pub const EXPORT_PATH: &str = ".run/WildFly.run.xml";

/// Writes the plugin's per-project settings back as an IntelliJ
/// `JBossConfiguration`. The XML uses exactly the `option` names `map()`
/// understands, so importing it again round-trips.
pub fn export(project: &Project, root: &str, state: &config::State) -> Result<String, Error> {
    let paths = config::paths(root, &state.config)?;
    let c = &state.config;
    let mut vm = vec![
        format!("-Xms{}", c.xms.trim()),
        format!("-Xmx{}", c.xmx.trim()),
        format!("-Djboss.socket.binding.port-offset={}", c.port_offset),
        format!(
            "-Djboss.http.port={}",
            c.http_port.saturating_sub(c.port_offset)
        ),
        format!(
            "-Djboss.management.http.port={}",
            c.management_port.saturating_sub(c.port_offset)
        ),
    ];
    if let Some(gc) = c.gc_flag() {
        vm.push(gc.to_owned());
    }
    if !c.java_opts.trim().is_empty() {
        vm.push(c.java_opts.trim().to_owned());
    }
    let mut program = vec!["-c".to_owned(), c.server_config.clone()];
    if !c.bind_address.trim().is_empty() {
        program.push("-b".to_owned());
        program.push(c.bind_address.trim().to_owned());
    }
    program.extend(config::shell_words(&c.server_args));
    let artifact = state
        .artifact
        .clone()
        .or_else(|| state.artifact_candidates.first().cloned());
    let before_launch: String = c
        .before_launch
        .iter()
        .map(|step| {
            format!(
                "      <option name=\"Maven.BeforeRunTask\" enabled=\"{enabled}\" file=\"{file}\" goal=\"{goals}\" />\n",
                enabled = step.enabled,
                file = xml_escape(&step.file),
                goals = xml_escape(&step.goals),
            )
        })
        .collect();
    let method = if before_launch.is_empty() {
        "    <method v=\"2\" />\n".to_owned()
    } else {
        format!("    <method v=\"2\">\n{before_launch}    </method>\n")
    };
    let environment: String = c
        .env
        .iter()
        .map(|(name, value)| {
            format!(
                "      <EnvironmentVariables>\n        <option name=\"NAME\" value=\"{name}\" />\n        <option name=\"VALUE\" value=\"{value}\" />\n      </EnvironmentVariables>\n",
                name = xml_escape(name),
                value = xml_escape(value),
            )
        })
        .collect();
    let environment = if environment.is_empty() {
        String::new()
    } else {
        format!(
            "    <ConfigurationWrapper VM_VAR=\"JAVA_OPTS\" RunnerId=\"Run\">\n      <option name=\"USE_ENV_VARIABLES\" value=\"true\" />\n{environment}    </ConfigurationWrapper>\n"
        )
    };
    let deployment = if let Some(path) = state.artifact_path.clone() {
        format!(
            "    <deployment><file path=\"{}\" /></deployment>\n",
            xml_escape(&path)
        )
    } else {
        artifact
            .map(|name| {
                format!(
                    "    <deployment><artifact name=\"{}\" /></deployment>\n",
                    xml_escape(&name)
                )
            })
            .unwrap_or_default()
    };
    let xml = format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<!-- Generated by the OpenIDEA WildFly plugin. Edit in IntelliJ or re-export. -->\n",
            "<component name=\"ProjectRunConfigurationManager\">\n",
            "  <configuration default=\"false\" name=\"{}\" type=\"JBossConfiguration\" factoryName=\"JBoss Server\">\n",
            "    <option name=\"JBOSS_HOME\" value=\"{}\" />\n",
            "    <option name=\"VM_PARAMETERS\" value=\"{}\" />\n",
            "    <option name=\"PROGRAM_PARAMETERS\" value=\"{}\" />\n",
            "    <option name=\"PORT\" value=\"{}\" />\n",
            "    <option name=\"PORT_OFFSET\" value=\"{}\" />\n",
            "{}",
            "{}",
            "{}",
            "  </configuration>\n",
            "</component>\n"
        ),
        xml_escape(&format!("WildFly {} (OpenIDEA)", c.version)),
        xml_escape(&paths.home),
        xml_escape(&vm.join(" ")),
        xml_escape(&program.join(" ")),
        c.debug_port,
        c.port_offset,
        deployment,
        method,
        environment,
    );
    project.write_file(EXPORT_PATH, &xml)?;
    Ok(EXPORT_PATH.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUN_XML: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<component name="ProjectRunConfigurationManager">
  <configuration default="false" name="WildFly 37" type="JBossConfiguration" factoryName="JBoss Server">
    <option name="JBOSS_HOME" value="$PROJECT_DIR$/wildfly-37.0.1.Final" />
    <option name="VM_PARAMETERS" value="-Xms256m -Xmx2048m -XX:+UseG1GC -Djboss.socket.binding.port-offset=100 -Dmy.flag=1" />
    <option name="PROGRAM_PARAMETERS" value="-c standalone-full.xml" />
    <option name="PORT" value="8987" />
    <deployment><artifact name="app:war exploded" /></deployment>
    <method v="2" />
  </configuration>
  <configuration default="true" name="Template" type="JBossConfiguration">
    <option name="VM_PARAMETERS" value="-Xmx999m" />
  </configuration>
</component>"##;

    #[test]
    fn maps_vm_options_ports_version_and_artifact() {
        let _host = openidea_plugin::mock::MockHost::install();
        let doc = parse(RUN_XML);
        let mut configs = Vec::new();
        configurations(&doc, &mut configs);
        assert_eq!(configs.len(), 1, "templates must be skipped");
        let import = map("/proj", ".run/WildFly.run.xml", configs[0]);
        assert_eq!(import.name, "WildFly 37");
        assert_eq!(import.config.version, "37.0.1.Final");
        assert_eq!(import.config.xms, "256m");
        assert_eq!(import.config.xmx, "2048m");
        assert_eq!(import.config.gc, "g1");
        assert_eq!(import.config.port_offset, 100);
        assert_eq!(import.config.http_port, 8180);
        assert_eq!(import.config.management_port, 10090);
        assert_eq!(import.config.debug_port, 8987);
        assert_eq!(import.config.server_config, "standalone-full.xml");
        assert_eq!(import.config.server_args, "");
        assert_eq!(import.config.java_opts, "-Dmy.flag=1");
        assert_eq!(import.artifact.as_deref(), Some("app.war"));
        assert_eq!(
            import.jboss_home.as_deref(),
            Some("/proj/wildfly-37.0.1.Final")
        );
        assert!(import.warnings.is_empty());
    }

    #[test]
    fn workspace_run_manager_is_parsed_too() {
        let _host = openidea_plugin::mock::MockHost::install();
        let xml = r##"<project><component name="RunManager">
          <configuration default="false" name="WF" type="JBossConfiguration" factoryName="JBoss">
            <option name="VM_PARAMETERS" value="-Xmx512m -XX:+UseZGC -agentlib:jdwp=transport=dt_socket,server=y,suspend=n,address=127.0.0.1:9999" />
            <option name="PROGRAM_PARAMETERS" value="--debug" />
          </configuration>
        </component></project>"##;
        let doc = parse(xml);
        let mut configs = Vec::new();
        configurations(&doc, &mut configs);
        assert_eq!(configs.len(), 1);
        let import = map("/proj", ".idea/workspace.xml", configs[0]);
        assert_eq!(import.config.xmx, "512m");
        assert_eq!(import.config.gc, "zgc");
        assert_eq!(import.config.debug_port, 9999);
        assert_eq!(import.config.server_args, "--debug");
    }

    #[test]
    fn unescapes_xml_entities_in_options() {
        let _host = openidea_plugin::mock::MockHost::install();
        let xml = r##"<component name="ProjectRunConfigurationManager"><configuration name="WF" type="JBossConfiguration"><option name="VM_PARAMETERS" value="-Dmsg=&quot;hello world&quot; -Xmx256m"/></configuration></component>"##;
        let doc = parse(xml);
        let mut configs = Vec::new();
        configurations(&doc, &mut configs);
        let import = map("/proj", ".idea/runConfigurations/WF.xml", configs[0]);
        assert_eq!(import.config.xmx, "256m");
        assert!(import.config.java_opts.contains("hello world"));
    }

    #[test]
    fn artifact_names_and_versions() {
        assert_eq!(
            artifact_name("app:war exploded").as_deref(),
            Some("app.war")
        );
        assert_eq!(artifact_name("service.ear").as_deref(), Some("service.ear"));
        assert_eq!(artifact_name("Gradle :app :war"), None);
        assert_eq!(
            version_in("/opt/wildfly-42.0.0.Final/bin"),
            Some("42.0.0.Final".into())
        );
        assert_eq!(last_digits("address=*:8787"), Some(8787));
    }

    #[test]
    fn non_jboss_configurations_are_ignored() {
        let xml = r##"<component name="RunManager"><configuration default="false" name="App" type="Application"><option name="VM_PARAMETERS" value="-Xmx1g"/></configuration></component>"##;
        let doc = parse(xml);
        let mut configs = Vec::new();
        configurations(&doc, &mut configs);
        assert!(configs.is_empty());
    }

    const ARTIFACT_XML: &str = r##"<component name="ArtifactManager">
  <artifact type="war" name="app:war">
    <output-path>$PROJECT_DIR$/out/artifacts/app.war</output-path>
    <root id="root"><element id="module-output" name="app" /></root>
  </artifact>
  <artifact type="exploded-war" name="web:war exploded">
    <output-path>$PROJECT_DIR$/out/artifacts/web_war_exploded</output-path>
  </artifact>
  <artifact type="ear" name="service:ear">
    <output-path>$PROJECT_DIR$/out/artifacts/service.ear</output-path>
  </artifact>
</component>"##;

    fn mock_project() -> (
        openidea_plugin::mock::MockHost,
        openidea_plugin::host::Project,
    ) {
        let host = openidea_plugin::mock::MockHost::install().with_capabilities(&[
            "project.read",
            "project.write",
            "storage",
        ]);
        host.set_project_root(Some("/proj"));
        let project = host.invocation().project().unwrap();
        (host, project)
    }

    #[test]
    fn idea_artifacts_xml_yields_deploy_candidates() {
        let (_host, project) = mock_project();
        project
            .write_file(".idea/artifacts/app.xml", ARTIFACT_XML)
            .unwrap();
        assert_eq!(
            artifact_candidates(&project, "/proj"),
            ["app.war", "service.ear", "web.war"]
        );
    }

    #[test]
    fn scan_attaches_artifacts_xml_names_to_the_import() {
        let (_host, project) = mock_project();
        project
            .write_file(".idea/artifacts/app.xml", ARTIFACT_XML)
            .unwrap();
        project
            .write_file(
                ".run/WildFly.run.xml",
                r##"<component name="ProjectRunConfigurationManager"><configuration default="false" name="WF" type="JBossConfiguration"><option name="VM_PARAMETERS" value="-Xmx512m"/></configuration></component>"##,
            )
            .unwrap();
        let imports = scan(&project, "/proj").unwrap();
        assert_eq!(imports.len(), 1);
        assert!(imports[0].artifacts.contains(&"app.war".to_owned()));
        assert!(imports[0].artifacts.contains(&"service.ear".to_owned()));
        assert_eq!(imports[0].artifact.as_deref(), Some("app.war"));
    }

    #[test]
    fn exporting_round_trips_through_the_importer() {
        let (_host, project) = mock_project();
        let mut state = config::load("/proj");
        state.config.version = "37.0.1.Final".into();
        state.config.xmx = "2048m".into();
        state.config.port_offset = 100;
        state
            .config
            .rebase_ports(&config::Config::for_root("/proj"));
        state.config.http_port = 8180;
        state.config.management_port = 10090;
        state.config.server_config = "standalone-full.xml".into();
        state.config.bind_address = "127.0.0.1".into();
        state.config.server_args = "--debug".into();
        state.config.env.insert("API_KEY".into(), "a&b".into());
        state.config.before_launch.push(config::LaunchStep {
            enabled: true,
            file: "/proj/app/pom.xml".into(),
            goals: "clean package -DskipTests".into(),
        });
        state.artifact = Some("app.war".into());
        state.artifact_candidates = vec!["app.war".into(), "web.war".into()];
        let path = export(&project, "/proj", &state).unwrap();
        assert_eq!(path, EXPORT_PATH);
        let text = project.read_file(&path).unwrap();
        assert!(text.contains("JBossConfiguration"));
        assert!(text.contains("standalone-full.xml"));
        assert!(text.contains("2048m"));
        // The generated file must be readable by our own importer.
        let doc = parse(&text);
        let mut configs = Vec::new();
        configurations(&doc, &mut configs);
        assert_eq!(configs.len(), 1);
        let back = map("/proj", &path, configs[0]);
        assert_eq!(back.config.xmx, "2048m");
        assert_eq!(back.config.version, "37.0.1.Final");
        assert_eq!(back.config.port_offset, 100);
        assert_eq!(
            back.config.http_port, 8180,
            "export writes base 8080; import must add the offset once"
        );
        assert_eq!(
            back.config.management_port, 10090,
            "export writes base 9990; import must add the offset once"
        );
        assert_eq!(back.config.server_config, "standalone-full.xml");
        assert_eq!(back.config.bind_address, "127.0.0.1");
        assert_eq!(back.config.server_args, "--debug");
        assert_eq!(
            back.config.env.get("API_KEY").map(String::as_str),
            Some("a&b")
        );
        assert_eq!(back.config.before_launch.len(), 1);
        assert_eq!(back.config.before_launch[0].file, "/proj/app/pom.xml");
        assert_eq!(
            back.config.before_launch[0].goals,
            "clean package -DskipTests"
        );
        assert_eq!(back.artifact.as_deref(), Some("app.war"));
    }

    #[test]
    fn imported_base_ports_get_the_offset_added_once() {
        let _host = openidea_plugin::mock::MockHost::install();
        // Ports appear *before* the offset: the result must not depend on
        // token order.
        let xml = r##"<component name="ProjectRunConfigurationManager">
          <configuration name="WF" type="JBossConfiguration">
            <option name="VM_PARAMETERS" value="-Djboss.http.port=8080 -Djboss.management.http.port=9990 -Djboss.socket.binding.port-offset=100" />
          </configuration>
        </component>"##;
        let doc = parse(xml);
        let mut configs = Vec::new();
        configurations(&doc, &mut configs);
        let import = map("/proj", ".run/WF.run.xml", configs[0]);
        assert_eq!(import.config.port_offset, 100);
        assert_eq!(import.config.http_port, 8180);
        assert_eq!(import.config.management_port, 10090);
    }

    #[test]
    fn offset_zero_round_trips_without_changing_ports() {
        let (_host, project) = mock_project();
        let mut state = config::load("/proj");
        state.config.port_offset = 0;
        state
            .config
            .rebase_ports(&config::Config::for_root("/proj"));
        state.config.http_port = 8080;
        state.config.management_port = 9990;
        let path = export(&project, "/proj", &state).unwrap();
        let text = project.read_file(&path).unwrap();
        let doc = parse(&text);
        let mut configs = Vec::new();
        configurations(&doc, &mut configs);
        let back = map("/proj", &path, configs[0]);
        assert_eq!(back.config.http_port, 8080);
        assert_eq!(back.config.management_port, 9990);
    }

    #[test]
    fn exported_xml_escapes_special_characters() {
        assert_eq!(xml_escape("a&b\"<c>"), "a&amp;b&quot;&lt;c&gt;");
    }

    const TWO_CONFIGS_XML: &str = r##"<project>
  <component name="RunManager" selected="JBoss/WildFly Server.Wildfly Dev">
    <configuration default="false" name="Wildfly Staging" type="JBossConfiguration" factoryName="Local">
      <option name="COMMON_VM_ARGUMENTS" value="-Xms1G -Djboss.server.default.config=standalone-staging.xml -Djboss.socket.binding.port-offset=1" />
      <deployment><file path="$PROJECT_DIR$/app/app-ear/target/app.ear" /></deployment>
      <ConfigurationWrapper RunnerId="Debug"><STARTUP>
        <option name="USE_DEFAULT" value="false" />
        <option name="SCRIPT" value="$USER_HOME$/servers/wildfly/bin/standalone.sh" />
        <option name="PROGRAM_PARAMETERS" value="-b 192.0.2.10" />
      </STARTUP></ConfigurationWrapper>
      <method v="2" />
    </configuration>
    <configuration default="false" name="Wildfly Dev" type="JBossConfiguration" factoryName="Local">
      <option name="COMMON_VM_ARGUMENTS" value="-Xms2G -Djboss.server.default.config=standalone-dev.xml" />
      <deployment><file path="$PROJECT_DIR$/app/app-ear/target/app.ear" /></deployment>
      <ConfigurationWrapper RunnerId="Run">
        <option name="USE_ENV_VARIABLES" value="true" />
        <EnvironmentVariables><option name="NAME" value="API_KEY" /><option name="VALUE" value="secret" /></EnvironmentVariables>
        <STARTUP>
          <option name="USE_DEFAULT" value="false" />
          <option name="SCRIPT" value="$USER_HOME$/servers/wildfly/bin/standalone.sh" />
        </STARTUP>
      </ConfigurationWrapper>
      <method v="2" />
    </configuration>
  </component>
</project>"##;

    #[test]
    fn imports_all_configurations_and_activates_intellijs_selected_one() {
        let (_host, project) = mock_project();
        project
            .write_file(".idea/workspace.xml", TWO_CONFIGS_XML)
            .unwrap();
        let imports = scan(&project, "/proj").unwrap();
        assert_eq!(imports.len(), 2);
        assert_eq!(selected_name(&project).as_deref(), Some("Wildfly Dev"));
        apply_many("/proj", &imports, "Wildfly Dev").unwrap();
        let state = config::load("/proj");
        assert_eq!(state.profiles.len(), 2);
        assert_eq!(state.active_profile.as_deref(), Some("Wildfly Dev"));
        assert_eq!(state.config.server_config, "standalone-dev.xml");
        assert_eq!(state.config.xms, "2G");
        let home = format!(
            "{}/servers/wildfly",
            user_home().unwrap_or_else(|| "~".into())
        );
        for profile in state.profiles.values() {
            assert_eq!(profile.config.home, home);
            assert_eq!(
                profile.config.env.get("JBOSS_HOME").map(String::as_str),
                Some(home.as_str())
            );
        }
        // Switching back restores the other configuration untouched.
        let mut state = state;
        assert!(state.activate_profile("Wildfly Staging"));
        assert_eq!(state.config.server_config, "standalone-staging.xml");
        assert_eq!(state.config.xms, "1G");
        assert_eq!(state.config.bind_address, "192.0.2.10");
    }

    #[test]
    fn imports_environment_before_launch_and_existing_home() {
        let _host = openidea_plugin::mock::MockHost::install();
        let xml = r##"<component name="ProjectRunConfigurationManager">
          <configuration default="false" name="Wildfly Dev" type="JBossConfiguration">
            <option name="COMMON_VM_ARGUMENTS" value="-Djboss.server.default.config=standalone-dev.xml" />
            <deployment><file path="$PROJECT_DIR$/app/app-ear/target/app.ear"><settings /></file></deployment>
            <ConfigurationWrapper VM_VAR="JAVA_OPTS" RunnerId="Run">
              <option name="USE_ENV_VARIABLES" value="true" />
              <EnvironmentVariables>
                <option name="NAME" value="API_KEY" />
                <option name="VALUE" value="example-key" />
              </EnvironmentVariables>
              <EnvironmentVariables>
                <option name="NAME" value="URL_API" />
                <option name="VALUE" value="http://example.invalid/" />
              </EnvironmentVariables>
              <EnvironmentVariables>
                <option name="NAME" value="CONFIG_DIR" />
                <option name="VALUE" value="$PROJECT_DIR$/config" />
              </EnvironmentVariables>
            </ConfigurationWrapper>
            <ConfigurationWrapper VM_VAR="JAVA_OPTS" RunnerId="Debug">
              <STARTUP>
                <option name="USE_DEFAULT" value="false" />
                <option name="SCRIPT" value="$USER_HOME$/servers/wildfly/bin/standalone.sh" />
                <option name="PROGRAM_PARAMETERS" value="-b 192.0.2.10" />
              </STARTUP>
            </ConfigurationWrapper>
            <log_file path="$USER_HOME$/servers/wildfly/standalone/log/server.log" />
            <method v="2">
              <option name="Maven.BeforeRunTask" enabled="true" file="$PROJECT_DIR$/app-core/pom.xml" goal="clean install -Dmaven.test.skip -s $USER_HOME$/.m2/settings.xml" />
              <option name="Maven.BeforeRunTask" enabled="false" file="$PROJECT_DIR$/app/pom.xml" goal="clean package" />
            </method>
          </configuration>
        </component>"##;
        let doc = parse(xml);
        let mut configs = Vec::new();
        configurations(&doc, &mut configs);
        let import = map("/proj", ".idea/workspace.xml", configs[0]);
        assert_eq!(
            import.artifact_path.as_deref(),
            Some("/proj/app/app-ear/target/app.ear")
        );
        assert_eq!(import.artifact.as_deref(), Some("app.ear"));
        assert_eq!(import.config.server_config, "standalone-dev.xml");
        assert_eq!(import.config.version, config::DEFAULT_VERSION);
        assert_eq!(import.config.bind_address, "192.0.2.10");
        assert_eq!(
            import.config.env.get("API_KEY").map(String::as_str),
            Some("example-key")
        );
        assert_eq!(
            import.config.env.get("URL_API").map(String::as_str),
            Some("http://example.invalid/")
        );
        assert_eq!(
            import.config.env.get("CONFIG_DIR").map(String::as_str),
            Some("/proj/config")
        );
        assert_eq!(import.config.before_launch.len(), 2);
        assert!(import.config.before_launch[0].enabled);
        assert_eq!(
            import.config.before_launch[0].file,
            "/proj/app-core/pom.xml"
        );
        assert!(!import.config.before_launch[1].enabled);
        let home = user_home().unwrap_or_else(|| "~".into());
        let expected_home = format!("{home}/servers/wildfly");
        assert_eq!(import.jboss_home.as_deref(), Some(expected_home.as_str()));
    }

    #[test]
    fn user_paths_use_javas_user_home_without_asking() {
        let host = openidea_plugin::mock::MockHost::install().with_capabilities(&["process:java"]);
        host.on_process("java", |_args, _| {
            Ok(openidea_plugin::ProcessOutput {
                status: Some(0),
                stdout: String::new(),
                stderr: "Property settings:\n    user.home = /home/user\n".into(),
            })
        });
        let mut config = config::Config::for_root("/proj");
        config.home = "~/servers/wildfly".into();
        let import = Import {
            name: "Wildfly Dev".into(),
            source: ".idea/workspace.xml".into(),
            config,
            artifact: None,
            artifact_path: Some("~/app.ear".into()),
            artifacts: Vec::new(),
            jboss_home: Some("~/servers/wildfly".into()),
            found: Vec::new(),
            warnings: Vec::new(),
        };
        let mut imports = vec![import];
        resolve_user_paths(&mut imports).unwrap();
        assert_eq!(imports[0].config.home, "/home/user/servers/wildfly");
        assert_eq!(
            imports[0].jboss_home.as_deref(),
            Some("/home/user/servers/wildfly")
        );
        assert_eq!(
            imports[0].artifact_path.as_deref(),
            Some("/home/user/app.ear")
        );
        assert!(host.process_runs().iter().any(|run| run.program == "java"));
    }

    #[test]
    fn unresolved_user_paths_are_asked_for_once_and_rewritten() {
        let (host, _project) = mock_project();
        let mut config = config::Config::for_root("/proj");
        config.home = "~/servers/wildfly".into();
        config
            .env
            .insert("JBOSS_HOME".into(), "~/servers/wildfly".into());
        config
            .env
            .insert("MAVEN_SETTINGS".into(), "~/.m2/settings.xml".into());
        config.before_launch.push(config::LaunchStep {
            enabled: true,
            file: "/proj/pom.xml".into(),
            goals: "-s ~/.m2/settings.xml clean package".into(),
        });
        let import = Import {
            name: "Wildfly Dev".into(),
            source: ".idea/workspace.xml".into(),
            config,
            artifact: None,
            artifact_path: Some("~/app.ear".into()),
            artifacts: Vec::new(),
            jboss_home: Some("~/servers/wildfly".into()),
            found: vec!["JBOSS_HOME ~/servers/wildfly".into()],
            warnings: Vec::new(),
        };
        let mut imports = vec![import.clone(), import];
        host.answer_next_prompt(Some(&["/home/user"]));
        resolve_user_paths(&mut imports).unwrap();
        for import in imports {
            let wildfly = "/home/user/servers/wildfly";
            assert_eq!(import.jboss_home.as_deref(), Some(wildfly));
            assert_eq!(import.config.home, wildfly);
            assert_eq!(
                import.config.env.get("JBOSS_HOME").map(String::as_str),
                Some(wildfly)
            );
            assert_eq!(
                import.config.env.get("MAVEN_SETTINGS").map(String::as_str),
                Some("/home/user/.m2/settings.xml")
            );
            assert_eq!(
                import.config.before_launch[0].goals,
                "-s /home/user/.m2/settings.xml clean package"
            );
            assert_eq!(import.artifact_path.as_deref(), Some("/home/user/app.ear"));
            assert_eq!(import.found, vec![format!("JBOSS_HOME {wildfly}")]);
        }
    }
}
