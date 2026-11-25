//! Import of IntelliJ IDEA Ultimate's WildFly/JBoss run configurations.
//!
//! IDEA Ultimate (with its bundled WildFly plugin) stores `JBossConfiguration`
//! entries in `.idea/workspace.xml` (`<component name="RunManager">`), in
//! `.idea/runConfigurations/*.xml` / `.run/*.run.xml`
//! (`<component name="ProjectRunConfigurationManager">`). OpenIDEA's own
//! JetBrains importer deliberately skips that type, so this plugin reads it.
//!
//! Only JVM/startup settings are imported. Paths, credentials, JDKs and the
//! application-server installation itself are NOT reused: this plugin keeps
//! its own isolated distribution per project. The import is always previewed
//! and confirmed by the user, never applied silently.

use crate::config::{self, Config};
use crate::i18n;
use openidea_plugin::Error;
use openidea_plugin::host::Project;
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
                    children: Vec::new(),
                });
            }
            Event::Empty(tag) => {
                let name = tag.name().as_ref().to_owned();
                let el = El {
                    name,
                    attrs: attributes(&tag),
                    children: Vec::new(),
                };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(el);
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
    options: BTreeMap<String, String>,
    values: Vec<String>,
    artifacts: Vec<String>,
}

fn raw(configuration: &El) -> Raw {
    let mut out = Raw {
        name: configuration.attr("name").unwrap_or_default().to_owned(),
        ..Raw::default()
    };
    let mut descendants = Vec::new();
    configuration.descendants(&mut descendants);
    for el in descendants {
        if el.name == "option" {
            let name = el.attr("name").unwrap_or_default().to_owned();
            let value = el.attr("value").unwrap_or_default().to_owned();
            if !name.is_empty() && !value.is_empty() {
                out.options.insert(name, value.clone());
                out.values.push(value);
            }
        } else if el.name == "artifact" || el.name == "deployment" {
            if let Some(name) = el.attr("name") {
                out.artifacts.push(name.to_owned());
            }
        }
        if let Some(value) = el.attr("value") {
            out.values.push(value.to_owned());
        }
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
    let r = raw(configuration);
    let mut config = Config::for_root(root);
    let mut found: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // Version: any value mentioning wildfly-X.Y.Z.Final (or a bare X.Y.Z).
    let all_values = r.values.join(" ");
    if let Some(version) = version_in(&all_values) {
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
    let vm = r
        .options
        .get("VM_PARAMETERS")
        .or_else(|| r.options.get("VM_OPTIONS"))
        .or_else(|| r.options.get("SCRIPT_PARAMETERS"))
        .cloned()
        .unwrap_or_else(|| {
            r.values
                .iter()
                .filter(|v| v.contains("-X") || v.contains("-D") || v.contains("jdwp"))
                .cloned()
                .collect::<Vec<_>>()
                .join(" ")
        });
    let mut java_opts = Vec::new();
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
                config.http_port = port;
                found.push(i18n::tf("HTTP port {port}", &[("port", &port.to_string())]));
            }
        } else if let Some(value) = token_value(&token, "-Djboss.management.http.port=") {
            if let Ok(port) = value.parse::<u16>() {
                config.management_port = port;
                found.push(i18n::tf(
                    "management port {port}",
                    &[("port", &port.to_string())],
                ));
            }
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

    // Program parameters (e.g. `-c standalone-full.xml`, `-b 0.0.0.0`).
    if let Some(program) = r.options.get("PROGRAM_PARAMETERS") {
        let args = config::shell_words(program);
        if !args.is_empty() {
            config.server_args = args.join(" ");
            found.push(i18n::tf(
                "server arguments: {args}",
                &[("args", &config.server_args)],
            ));
        }
    }

    // Rebase the ports that were not explicitly overridden.
    let derived = Config::for_root(root);
    if config.http_port == derived.http_port && config.port_offset != derived.port_offset {
        config.http_port = 8080 + config.port_offset;
    }
    if config.management_port == derived.management_port
        && config.port_offset != derived.port_offset
    {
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

    let artifact = r.artifacts.iter().find_map(|a| artifact_name(a));
    if let Some(artifact) = &artifact {
        found.push(i18n::tf("artifact {artifact}", &[("artifact", artifact)]));
    }

    if r.options.contains_key("JBOSS_HOME") || all_values.contains("wildfly-") {
        warnings.push(i18n::t(
            "JBOSS_HOME/installation path: the plugin uses its own distribution isolated per project",
        ));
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
        found,
        warnings,
    }
}

// --------------------------------------------------------------------------- discovery

const GLOBS: [&str; 2] = [".run/*.run.xml", ".idea/runConfigurations/*.xml"];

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

/// Whether the project has anything that looks like IntelliJ configuration.
pub fn detect(project: &Project) -> bool {
    !sources(project).is_empty()
}

/// All WildFly/JBoss run configurations found in `.idea` / `.run`.
pub fn scan(project: &Project, root: &str) -> Result<Vec<Import>, Error> {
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
            let import = map(root, &label, configuration);
            if seen.insert(import.name.clone()) {
                out.push(import);
            }
        }
    }
    Ok(out)
}

/// Applies an import to the project's stored state.
pub fn apply(root: &str, import: &Import) -> Result<(), Error> {
    let mut state = config::load(root);
    state.config = import.config.clone();
    state.artifact = import.artifact.clone();
    state.idea_imported = true;
    config::save(root, &state)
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
        assert_eq!(import.config.server_args, "-c standalone-full.xml");
        assert_eq!(import.config.java_opts, "-Dmy.flag=1");
        assert_eq!(import.artifact.as_deref(), Some("app.war"));
        assert!(!import.warnings.is_empty());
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
}
