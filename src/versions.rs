//! WildFly version catalogue and installation.
//!
//! Releases are listed from GitHub when the optional `net:api.github.com`
//! grant is available; otherwise the built-in catalogue is used. A release is
//! downloaded with `curl` and extracted with `unzip` into a **per-project**
//! directory under `host::fs::plugin_dir()`, so two projects can run two
//! different versions (or the same version) at the same time without sharing
//! an instance, a `standalone/` directory or a port.

use crate::config::{self, Paths};
use crate::i18n;
use openidea_plugin::host::{self, Command, Task};
use openidea_plugin::{Error, HttpRequest};
use serde_json::Value;
use std::cmp::Ordering;

/// Recent WildFly finals, newest first. Used when the release API is not
/// reachable and as the fallback list shown in the Versions view.
pub const CATALOG: &[&str] = &[
    "42.0.0.Final",
    "41.0.1.Final",
    "41.0.0.Final",
    "40.0.0.Final",
    "39.0.1.Final",
    "39.0.0.Final",
    "38.0.1.Final",
    "38.0.0.Final",
    "37.0.1.Final",
    "37.0.0.Final",
    "36.0.1.Final",
    "36.0.0.Final",
    "35.0.1.Final",
    "35.0.0.Final",
    "34.0.1.Final",
    "34.0.0.Final",
    "33.0.2.Final",
    "33.0.0.Final",
    "32.0.1.Final",
    "31.0.1.Final",
    "30.0.1.Final",
    "29.0.1.Final",
    "28.0.1.Final",
    "27.0.1.Final",
    "26.1.3.Final",
];

const RELEASES_URL: &str = "https://api.github.com/repos/wildfly/wildfly/releases?per_page=100";
const DEFAULT_URL_TEMPLATE: &str =
    "https://github.com/wildfly/wildfly/releases/download/{version}/wildfly-{version}.zip";

/// The distribution ZIP URL of a version, honouring the plugin setting.
pub fn download_url(version: &str) -> String {
    let template =
        host::setting_string("downloadUrl").unwrap_or_else(|| DEFAULT_URL_TEMPLATE.into());
    template.replace("{version}", version)
}

/// Tags of a GitHub `/releases` response that look like final WildFly versions.
pub fn parse_releases(body: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(list) = value.as_array() else {
        return Vec::new();
    };
    let mut versions: Vec<String> = list
        .iter()
        .filter(|release| !release["draft"].as_bool().unwrap_or(false))
        .filter_map(|release| release["tag_name"].as_str())
        .map(|tag| tag.trim_start_matches('v').to_owned())
        .filter(|tag| is_final(tag))
        .collect();
    versions.sort_by(|a, b| natural_cmp(b, a));
    versions.dedup();
    versions.truncate(60);
    versions
}

fn is_final(tag: &str) -> bool {
    tag.ends_with(".Final")
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        && tag
            .split('.')
            .next()
            .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
}

/// GitHub releases plus the built-in catalogue, newest first, no duplicates.
pub fn merge_catalog(mut fetched: Vec<String>) -> Vec<String> {
    fetched.retain(|v| is_final(v));
    fetched.sort_by(|a, b| natural_cmp(b, a));
    fetched.dedup();
    for known in CATALOG {
        if !fetched.iter().any(|v| v == known) {
            fetched.push((*known).to_owned());
        }
    }
    fetched
}

/// Compares version strings number run by number run (`37.0.1 > 36.0.1`).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    // A pre-release suffix is older than the final release: 1.0.0.Final-rc1
    // < 1.0.0.Final, even though it has more chunks.
    if let Some((base, _)) = a.split_once('-') {
        if base == b {
            return Ordering::Less;
        }
    }
    if let Some((base, _)) = b.split_once('-') {
        if base == a {
            return Ordering::Greater;
        }
    }
    let mut left = Chunks::new(a);
    let mut right = Chunks::new(b);
    loop {
        match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some((ad, ac)), Some((bd, bc))) => {
                let order = if ad && bd {
                    let an = ac.trim_start_matches('0');
                    let bn = bc.trim_start_matches('0');
                    an.len().cmp(&bn.len()).then_with(|| an.cmp(bn))
                } else if ad != bd {
                    bd.cmp(&ad)
                } else {
                    ac.to_ascii_lowercase().cmp(&bc.to_ascii_lowercase())
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
        }
    }
}

struct Chunks<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Chunks<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, at: 0 }
    }
}

impl<'a> Iterator for Chunks<'a> {
    type Item = (bool, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        if self.at >= self.text.len() {
            return None;
        }
        let rest = &self.text[self.at..];
        let digit = rest.as_bytes()[0].is_ascii_digit();
        let end = rest
            .char_indices()
            .find(|(_, c)| c.is_ascii_digit() != digit)
            .map_or(rest.len(), |(i, _)| i);
        let chunk = &rest[..end];
        self.at += end;
        Some((digit, chunk))
    }
}

/// Asks GitHub for the releases, falling back to the built-in catalogue.
pub fn list_versions() -> Vec<String> {
    let request = HttpRequest::get(RELEASES_URL)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "openidea-wildfly")
        .header("X-GitHub-Api-Version", "2022-11-28");
    let fetched = match host::fetch(&request) {
        Ok(response) if (200..300).contains(&response.status) => parse_releases(&response.text()),
        _ => Vec::new(),
    };
    merge_catalog(fetched)
}

/// Whether the project's WildFly distribution has already been extracted.
/// Only `jboss-modules.jar` and the `standalone/configuration` directory are
/// required: these are what `java … org.jboss.as.standalone` actually needs.
/// The shell scripts are optional (Windows uses `.bat`, some packs omit them).
pub fn installed(paths: &Paths) -> bool {
    installation_problem(paths).is_none()
}

/// Whether a launch can use `paths`. An external installation is trusted:
/// inspecting it with `fs::stat` may need a grant the plugin does not have,
/// and the server process itself reports a bad path.
pub fn available(paths: &Paths) -> bool {
    paths.external || installed(paths)
}

/// Why the install is considered incomplete, or `None` when it is complete.
/// Used both by `install()` (to fail loudly) and by the overview (to explain
/// a "not installed" label instead of leaving the user guessing).
pub fn installation_problem(paths: &Paths) -> Option<String> {
    if host::fs::stat(&paths.jboss_modules).is_err() {
        return Some("jboss-modules.jar".into());
    }
    if host::fs::stat(&paths.configuration).is_err() {
        return Some("standalone/configuration".into());
    }
    None
}

/// Whether the ZIP is cached in the plugin's data directory.
pub fn zip_cached(paths: &Paths) -> bool {
    host::fs::stat(&paths.zip).is_ok_and(|stat| stat.size > 0)
}

/// WildFly ZIPs already downloaded into the plugin's data directory, newest
/// first. These are offered by "Install from local ZIP" so a 250 MB download
/// never has to be repeated (across projects or after a failed extraction).
pub fn cached_zips() -> Vec<String> {
    let Ok(dir) = host::fs::plugin_dir() else {
        return Vec::new();
    };
    let Ok(entries) = host::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .into_iter()
        .map(|e| e.name)
        .filter(|name| name.starts_with("wildfly-") && name.ends_with(".zip"))
        .map(|name| config::join(&dir, &name))
        .collect();
    out.sort_by(|a, b| natural_cmp(b, a));
    out
}

/// `…/wildfly-42.0.0.Final.zip` -> `42.0.0.Final`. The extracted ZIP has a
/// `wildfly-<version>/` root, so the project's version must match it.
pub fn version_from_zip(path: &str) -> Option<String> {
    let name = path.rsplit(['/', '\\']).next()?;
    let stem = name.strip_suffix(".zip").unwrap_or(name);
    let version = stem.strip_prefix("wildfly-").unwrap_or(stem);
    let valid = version.chars().next()?.is_ascii_digit()
        && version.contains('.')
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    valid.then(|| version.to_owned())
}

/// Where `install` gets its ZIP, without downloading when possible:
/// a ZIP chosen for this project, then the `localZip` setting, then the cache.
fn zip_source(root: &str, paths: &Paths) -> Option<String> {
    if let Some(path) = config::load(root)
        .local_zip
        .filter(|p| !p.trim().is_empty())
    {
        return Some(path);
    }
    if let Some(path) = host::setting_string("localZip").filter(|p| !p.trim().is_empty()) {
        return Some(path);
    }
    zip_cached(paths).then(|| paths.zip.clone())
}

/// Shared extraction step for downloads and local ZIPs.
fn extract(root: &str, version: &str, zip: &str, paths: &Paths, task: &Task) -> Result<(), Error> {
    if task.is_cancelled() {
        return Err(Error::Cancelled);
    }
    task.report(
        1,
        Some(2),
        Some(&i18n::tf(
            "Extracting WildFly {version}",
            &[("version", version)],
        )),
    );
    // `unzip -d` creates only the leaf directory: `paths.project_dir`'s parent
    // (the plugin data dir) must exist. It does, by construction.
    let out = host::run_command(
        &Command::new("unzip").args(["-q", "-o", zip, "-d", &paths.project_dir]),
        None,
        None,
    )?;
    check(out, "unzip")?;
    // A successful unzip is not enough: the expected layout must exist too.
    // Reporting success here was the old "installed but not installed" bug.
    if let Some(missing) = installation_problem(paths) {
        return Err(Error::Failed(i18n::tf(
            "Extraction finished but {missing} is missing in {path}. The install is incomplete; run Install again.",
            &[("missing", &missing), ("path", &paths.home)],
        )));
    }
    // Hibernate's queries.log is appender-driven: patch this project's
    // standalone.xml so SQL and the bind values go to their own log. Both are
    // best-effort (the WildFly ZIP has no standalone/log directory yet; the
    // server creates it on first boot).
    let _ = enable_queries_log(paths, &config::load(root).config);
    let _ = host::fs::write_file(&paths.queries_log, "");
    let mut state = config::load(root);
    state.status = config::Status::Stopped;
    config::save(root, &state)?;
    Ok(())
}

/// Downloads (unless a local/cached ZIP is available) and extracts the
/// configured version. Both steps run behind a cancellable IDE task so a
/// 250 MB download is not cut off by the normal 5 s call deadline.
pub fn install(root: &str, version: &str, paths: &Paths, task: &Task) -> Result<(), Error> {
    if installed(paths) {
        return Ok(());
    }
    if paths.external {
        return Err(Error::Failed(i18n::tf(
            "This project is configured to use the existing WildFly installation at {path}. Change the installation path in the configuration (or re-import .idea) to use a plugin-managed download.",
            &[("path", &paths.home)],
        )));
    }
    let zip = match zip_source(root, paths) {
        Some(zip) => zip,
        None => {
            task.report(
                0,
                Some(2),
                Some(&i18n::tf(
                    "Downloading WildFly {version}",
                    &[("version", version)],
                )),
            );
            // --remove-on-error keeps a truncated download from being mistaken
            // for a cached ZIP on the next attempt.
            let out = host::run_command(
                &Command::new("curl").args([
                    "-fL",
                    "--retry",
                    "2",
                    "--remove-on-error",
                    "-o",
                    &paths.zip,
                    &download_url(version),
                ]),
                None,
                None,
            )?;
            check(out, "curl")?;
            paths.zip.clone()
        }
    };
    extract(root, version, &zip, paths, task)
}

/// Installs from a ZIP already on this machine: **never downloads** and always
/// re-extracts, so a different local build can replace the current one. The
/// `unzip` process reads the file itself, so no `fs.read` grant is needed for
/// paths outside the plugin directory.
pub fn install_local(
    root: &str,
    version: &str,
    zip: &str,
    paths: &Paths,
    task: &Task,
) -> Result<(), Error> {
    if paths.external {
        return Err(Error::Failed(i18n::tf(
            "This project is configured to use the existing WildFly installation at {path}; a local ZIP would not replace it. Clear the installation path in the configuration first.",
            &[("path", &paths.home)],
        )));
    }
    extract(root, version, zip, paths, task)
}

/// Copies an existing WildFly installation into this project's private data
/// directory. Uses `cp -a` on Unix and `robocopy` on Windows: both run through
/// the normal `process:*` grants, so no `fs.read` grant is needed for a
/// directory outside the project.
#[allow(dead_code)]
pub fn copy_home(
    paths: &Paths,
    source: &str,
    server: &config::Config,
    windows: bool,
    task: &Task,
) -> Result<(), Error> {
    if paths.external {
        return Err(Error::Failed(i18n::t(
            "Clear the existing installation path before copying a distribution into the project.",
        )));
    }
    if task.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let source = source.trim_end_matches(['/', '\\']);
    if source.is_empty() {
        return Err(Error::Invalid(i18n::t(
            "No WildFly installation directory given.",
        )));
    }
    if installed(paths) {
        return Ok(());
    }
    task.report(
        0,
        Some(1),
        Some(&i18n::tf(
            "Copying WildFly from {source}",
            &[("source", source)],
        )),
    );
    let (program, args, success_range) = if windows {
        (
            "robocopy",
            vec![
                source.to_owned(),
                paths.home.clone(),
                "/E".into(),
                "/NFL".into(),
                "/NDL".into(),
                "/NJH".into(),
                "/NJS".into(),
            ],
            true,
        )
    } else {
        (
            "cp",
            vec!["-a".into(), format!("{source}/."), paths.home.clone()],
            false,
        )
    };
    let out = host::run_command(&Command::new(program).args(args), None, None)?;
    let ok = if success_range {
        out.status.is_some_and(|status| (0..8).contains(&status))
    } else {
        out.status == Some(0)
    };
    if !ok {
        return Err(Error::Failed(format!(
            "{} {}",
            i18n::tf(
                "Could not copy the WildFly installation from {source}.",
                &[("source", source)]
            ),
            first_line(&out.stderr)
        )));
    }
    if let Some(missing) = installation_problem(paths) {
        return Err(Error::Failed(i18n::tf(
            "Copy finished but {missing} is missing in {path}.",
            &[("missing", &missing), ("path", &paths.home)],
        )));
    }
    let _ = enable_queries_log(paths, server);
    let _ = host::fs::write_file(&paths.queries_log, "");
    task.report(1, Some(1), Some(&i18n::t("WildFly installation copied.")));
    Ok(())
}

#[allow(dead_code)]
fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_owned()
}

/// Adds a `queries.log` handler and the Hibernate SQL/bind loggers to the
/// project's `standalone.xml`. Without it WildFly writes no `queries.log` at
/// all; the plugin falls back to `server.log`, but this makes the dedicated
/// log work out of the box. Idempotent.
const QUERIES_HANDLER: &str = "OPENIDEA_QUERIES";

const QUERIES_HANDLER_XML: &str = concat!(
    "<periodic-rotating-file-handler name=\"OPENIDEA_QUERIES\" autoflush=\"true\">\n",
    "  <formatter><pattern-formatter pattern=\"%d{yyyy-MM-dd HH:mm:ss,SSS} %-5p [%c] (%t) %s%e%n\"/></formatter>\n",
    "  <file relative-to=\"jboss.server.log.dir\" path=\"queries.log\"/>\n",
    "  <suffix value=\".yyyy-MM-dd\"/>\n",
    "  <append value=\"true\"/>\n",
    "</periodic-rotating-file-handler>\n",
);

/// Categories Hibernate logs SQL and parameter values under.
const QUERY_LOGGERS: [(&str, &str); 3] = [
    ("org.hibernate.SQL", "DEBUG"),
    ("org.hibernate.orm.jdbc.bind", "TRACE"),
    ("org.hibernate.type.descriptor.sql", "TRACE"),
];

/// Adds the `queries.log` handler and logger categories to a server profile.
///
/// Existing `<logger category="...">` declarations are **updated in place**,
/// never duplicated: WildFly refuses to boot with two loggers of the same
/// category (`WFLYCTL0073`). Unrelated attributes and handlers are preserved,
/// and the profile is validated before it is replaced on disk.
pub fn enable_queries_log(paths: &Paths, server: &config::Config) -> Result<(), Error> {
    let config_path = config::server_config_path(paths, server);
    let xml = host::fs::read_file(&config_path)?;
    let (from, to) = logging_subsystem(&xml)?;
    let mut section = xml[from..to].to_owned();

    if !has_queries_handler(&section) {
        let at = root_logger_at(&section)?;
        section.insert_str(at, QUERIES_HANDLER_XML);
    }

    for (category, level) in QUERY_LOGGERS {
        let spans = logger_spans(&section, category);
        if spans.is_empty() {
            let at = root_logger_at(&section)?;
            section.insert_str(at, &new_logger(category, level));
            continue;
        }
        // Repair a profile already broken by an earlier version: keep the
        // first declaration and remove the duplicates before updating it.
        for (start, end) in spans.iter().skip(1).rev() {
            section.replace_range(*start..*end, "");
        }
        let (start, end) = spans[0];
        let updated = update_logger(&section[start..end], level);
        section.replace_range(start..end, &updated);
    }

    let mut patched = String::with_capacity(xml.len() + section.len() + 512);
    patched.push_str(&xml[..from]);
    patched.push_str(&section);
    patched.push_str(&xml[to..]);
    validate_profile(&patched, &section)?;
    host::fs::write_file(&config_path, &patched)
}

fn logging_subsystem(xml: &str) -> Result<(usize, usize), Error> {
    let Some(start) = xml.find("urn:jboss:domain:logging:") else {
        return Err(Error::Invalid(i18n::t(
            "logging subsystem not found in standalone.xml",
        )));
    };
    let Some(end_rel) = xml[start..].find("</subsystem>") else {
        return Err(Error::Invalid(i18n::t("</subsystem> of logging not found")));
    };
    Ok((start, start + end_rel + "</subsystem>".len()))
}

fn root_logger_at(section: &str) -> Result<usize, Error> {
    section
        .find("<root-logger")
        .ok_or_else(|| Error::Invalid(i18n::t("<root-logger> not found in standalone.xml")))
}

fn has_queries_handler(xml: &str) -> bool {
    xml.contains("name=\"OPENIDEA_QUERIES\"") || xml.contains("name='OPENIDEA_QUERIES'")
}

fn attr_value(tag: &str, key: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let pattern = format!("{key}={quote}");
        if let Some(pos) = tag.find(&pattern) {
            let from = pos + pattern.len();
            let end = tag[from..].find(quote)? + from;
            return Some(tag[from..end].to_owned());
        }
    }
    None
}

/// Byte ranges of every `<logger>` in `section` whose `category` matches.
fn logger_spans(section: &str, category: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(rel) = section[from..].find("<logger") {
        let start = from + rel;
        let Some(gt_rel) = section[start..].find('>') else {
            break;
        };
        let open_end = start + gt_rel + 1;
        let opening = &section[start..open_end];
        if attr_value(opening, "category").as_deref() == Some(category) {
            let end = if opening.trim_end().ends_with("/>") {
                open_end
            } else if let Some(close) = section[open_end..].find("</logger>") {
                open_end + close + "</logger>".len()
            } else {
                break;
            };
            out.push((start, end));
            from = end;
        } else {
            from = open_end;
        }
    }
    out
}

fn new_logger(category: &str, level: &str) -> String {
    format!(
        "<logger category=\"{category}\" use-parent-handlers=\"false\">\n  <level name=\"{level}\"/><handlers><handler name=\"{QUERIES_HANDLER}\"/></handlers>\n</logger>\n"
    )
}

fn element_span(text: &str, tag: &str) -> Option<(usize, usize)> {
    let open = format!("<{tag}");
    let (start, _) = text.match_indices(&open).find(|(i, _)| {
        let rest = &text[i + open.len()..];
        rest.starts_with(char::is_whitespace) || rest.starts_with('>') || rest.starts_with("/>")
    })?;
    let gt = start + text[start..].find('>')? + 1;
    if text[start..gt].trim_end().ends_with("/>") {
        return Some((start, gt));
    }
    let close = format!("</{tag}>");
    let end = gt + text[gt..].find(&close)? + close.len();
    Some((start, end))
}

/// Updates one logger in place, preserving attributes, other handlers and
/// everything else the user configured. Idempotent: applying it twice yields
/// the exact same XML.
fn update_logger(original: &str, level: &str) -> String {
    let trimmed = original.trim_end();
    if trimmed.ends_with("/>") {
        let open = trimmed[..trimmed.len() - 2].trim_end();
        return format!(
            "{open}>\n  <level name=\"{level}\"/>\n  <handlers><handler name=\"{QUERIES_HANDLER}\"/></handlers>\n</logger>"
        );
    }
    let Some(gt) = original.find('>') else {
        return original.to_owned();
    };
    let Some(close_rel) = original.rfind("</logger>") else {
        return original.to_owned();
    };
    let mut body = original[gt + 1..close_rel].to_owned();
    if let Some((start, end)) = element_span(&body, "level") {
        body.replace_range(start..end, &format!("<level name=\"{level}\"/>"));
    } else {
        body.insert_str(0, &format!("\n  <level name=\"{level}\"/>"));
    }
    match element_span(&body, "handlers") {
        Some((start, end)) => {
            if has_queries_handler(&body[start..end]) {
                // Already wired up: leave the existing handler list alone.
            } else if body[start..end].trim_end().ends_with("/>") {
                body.replace_range(
                    start..end,
                    &format!("<handlers><handler name=\"{QUERIES_HANDLER}\"/></handlers>"),
                );
            } else {
                let at = end - "</handlers>".len();
                body.insert_str(at, &format!("<handler name=\"{QUERIES_HANDLER}\"/>"));
            }
        }
        None => body.push_str(&format!(
            "\n  <handlers><handler name=\"{QUERIES_HANDLER}\"/></handlers>\n"
        )),
    }
    format!("{}{}{}", &original[..=gt], body, &original[close_rel..])
}

/// Reject a patch that would produce malformed XML or duplicate categories.
/// Called **before** the profile is replaced, so a bad patch cannot leave an
/// unbootable server behind.
fn validate_profile(xml: &str, logging: &str) -> Result<(), Error> {
    let invalid = |error: String| {
        Error::Invalid(i18n::tf(
            "Refusing to replace the server profile: {error}",
            &[("error", &error)],
        ))
    };
    let mut reader = quick_xml::Reader::from_str(xml);
    reader.config_mut().check_end_names = true;
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Eof) => break,
            Ok(_) => {}
            Err(error) => return Err(invalid(error.to_string())),
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut from = 0;
    while let Some(rel) = logging[from..].find("<logger") {
        let start = from + rel;
        let Some(gt_rel) = logging[start..].find('>') else {
            break;
        };
        let open_end = start + gt_rel + 1;
        if let Some(category) = attr_value(&logging[start..open_end], "category") {
            if !seen.insert(category.clone()) {
                return Err(invalid(i18n::tf(
                    "duplicate logger category {category}",
                    &[("category", &category)],
                )));
            }
        }
        from = open_end;
    }
    for (category, level) in QUERY_LOGGERS {
        let spans = logger_spans(logging, category);
        if spans.len() != 1 {
            return Err(invalid(i18n::tf(
                "expected one logger for {category}, found {count}",
                &[("category", category), ("count", &spans.len().to_string())],
            )));
        }
        let logger = &logging[spans[0].0..spans[0].1];
        if !logger.contains(&format!("level name=\"{level}\"")) || !has_queries_handler(logger) {
            return Err(invalid(i18n::tf(
                "logger {category} was not configured correctly",
                &[("category", category)],
            )));
        }
    }
    Ok(())
}

fn check(out: openidea_plugin::ProcessOutput, program: &str) -> Result<(), Error> {
    if out.status == Some(0) {
        return Ok(());
    }
    let detail = if out.stderr.trim().is_empty() {
        out.stdout.trim()
    } else {
        out.stderr.trim()
    };
    if program == "unzip" && detail.contains("cannot create extraction directory") {
        return Err(Error::Failed(i18n::t(
            "unzip could not create the extraction directory. Its parent must exist; check the plugin data directory permissions.",
        )));
    }
    let status = out
        .status
        .map(|code| code.to_string())
        .unwrap_or_else(|| "?".to_owned());
    Err(Error::Failed(i18n::tf(
        "{program} failed (status {status}): {detail}",
        &[
            ("program", program),
            ("status", &status),
            ("detail", &detail),
        ],
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_uses_the_version_and_setting() {
        let _host = openidea_plugin::mock::MockHost::install();
        let url = download_url("37.0.1.Final");
        assert!(
            url.contains("37.0.1.Final/wildfly-37.0.1.Final.zip"),
            "{url}"
        );
    }

    #[test]
    fn github_releases_are_filtered_and_sorted() {
        let body = r#"[
          {"tag_name":"37.0.1.Final","draft":false},
          {"tag_name":"42.0.0.Final","draft":false},
          {"tag_name":"43.0.0.Beta1","draft":false},
          {"tag_name":"41.0.0.Final","draft":true}
        ]"#;
        let versions = parse_releases(body);
        assert_eq!(versions, ["42.0.0.Final", "37.0.1.Final"]);
    }

    #[test]
    fn catalogue_merges_without_duplicates() {
        let merged = merge_catalog(vec!["42.0.0.Final".into(), "37.0.1.Final".into()]);
        assert_eq!(merged[0], "42.0.0.Final");
        assert_eq!(merged.iter().filter(|v| *v == "42.0.0.Final").count(), 1);
        assert!(merged.contains(&"26.1.3.Final".to_owned()));
    }

    #[test]
    fn queries_log_handler_is_inserted_once() {
        let host = openidea_plugin::mock::MockHost::install();
        let server = config::Config::for_root("/proj");
        let paths = config::paths("/proj", &server).unwrap();
        let path = config::server_config_path(&paths, &server);
        let xml = concat!(
            "<server><profile><subsystem xmlns=\"urn:jboss:domain:logging:8.0\">",
            "<console-handler name=\"CONSOLE\"/>",
            "<root-logger><level name=\"INFO\"/></root-logger>",
            "</subsystem></profile></server>"
        );
        host.add_external_file(&path, xml);
        enable_queries_log(&paths, &server).unwrap();
        let patched = host::fs::read_file(&path).unwrap();
        assert!(patched.contains("path=\"queries.log\""));
        assert!(patched.contains("category=\"org.hibernate.SQL\""));
        assert!(patched.contains("category=\"org.hibernate.orm.jdbc.bind\""));
        enable_queries_log(&paths, &server).unwrap();
        let twice = host::fs::read_file(&path).unwrap();
        assert_eq!(
            twice
                .matches("<periodic-rotating-file-handler name=\"OPENIDEA_QUERIES\"")
                .count(),
            1
        );
        assert_eq!(twice, patched);
    }

    #[test]
    fn an_existing_logger_is_updated_in_place_and_preserved() {
        let host = openidea_plugin::mock::MockHost::install();
        let server = config::Config::for_root("/proj");
        let paths = config::paths("/proj", &server).unwrap();
        let path = config::server_config_path(&paths, &server);
        let xml = concat!(
            "<server><profile><subsystem xmlns=\"urn:jboss:domain:logging:8.0\">",
            "<console-handler name=\"CONSOLE\"/>",
            "<logger category=\"org.hibernate.SQL\" use-parent-handlers=\"true\">",
            "<level name=\"INFO\"/><handlers><handler name=\"CONSOLE\"/></handlers>",
            "</logger>",
            "<root-logger><level name=\"INFO\"/></root-logger>",
            "</subsystem></profile></server>"
        );
        host.add_external_file(&path, xml);
        enable_queries_log(&paths, &server).unwrap();
        let patched = host::fs::read_file(&path).unwrap();
        assert_eq!(
            logger_spans(&patched, "org.hibernate.SQL").len(),
            1,
            "a duplicate category would make WildFly fail with WFLYCTL0073"
        );
        assert!(patched.contains("use-parent-handlers=\"true\""));
        assert!(patched.contains("<handler name=\"CONSOLE\"/>"));
        assert!(patched.contains("<handler name=\"OPENIDEA_QUERIES\"/>"));
        let span = logger_spans(&patched, "org.hibernate.SQL")[0];
        assert!(patched[span.0..span.1].contains("level name=\"DEBUG\""));
        enable_queries_log(&paths, &server).unwrap();
        assert_eq!(host::fs::read_file(&path).unwrap(), patched);
    }

    #[test]
    fn duplicate_logger_declarations_are_repaired() {
        let host = openidea_plugin::mock::MockHost::install();
        let server = config::Config::for_root("/proj");
        let paths = config::paths("/proj", &server).unwrap();
        let path = config::server_config_path(&paths, &server);
        let xml = concat!(
            "<server><profile><subsystem xmlns=\"urn:jboss:domain:logging:8.0\">",
            "<logger category=\"org.hibernate.SQL\"><level name=\"INFO\"/></logger>",
            "<logger category=\"org.hibernate.SQL\"><level name=\"TRACE\"/></logger>",
            "<root-logger><level name=\"INFO\"/></root-logger>",
            "</subsystem></profile></server>"
        );
        host.add_external_file(&path, xml);
        enable_queries_log(&paths, &server).unwrap();
        let patched = host::fs::read_file(&path).unwrap();
        for (category, _) in QUERY_LOGGERS {
            assert_eq!(logger_spans(&patched, category).len(), 1, "{category}");
        }
    }

    #[test]
    fn an_invalid_profile_is_not_replaced() {
        let host = openidea_plugin::mock::MockHost::install();
        let server = config::Config::for_root("/proj");
        let paths = config::paths("/proj", &server).unwrap();
        let path = config::server_config_path(&paths, &server);
        let xml = concat!(
            "<server><profile><subsystem xmlns=\"urn:jboss:domain:logging:8.0\">",
            "<root-logger><level name=\"INFO\"/></subsystem></profile></server>"
        );
        host.add_external_file(&path, xml);
        assert!(enable_queries_log(&paths, &server).is_err());
        assert_eq!(host::fs::read_file(&path).unwrap(), xml);
    }

    #[test]
    fn version_of_a_local_zip_is_derived_from_its_name() {
        assert_eq!(
            version_from_zip("/opt/wildfly-42.0.0.Final.zip"),
            Some("42.0.0.Final".into())
        );
        assert_eq!(
            version_from_zip(r"C:\Downloads\wildfly-37.0.1.Final.zip"),
            Some("37.0.1.Final".into())
        );
        assert_eq!(version_from_zip("/opt/server.zip"), None);
        assert_eq!(version_from_zip("/opt/wildfly-preview.zip"), None);
    }

    #[test]
    fn natural_order_handles_two_digit_minors() {
        assert_eq!(
            natural_cmp("42.0.0.Final", "39.0.1.Final"),
            Ordering::Greater
        );
        assert_eq!(natural_cmp("26.1.3.Final", "26.1.3.Final"), Ordering::Equal);
        assert_eq!(
            natural_cmp("1.0.0.Final-rc1", "1.0.0.Final"),
            Ordering::Less
        );
    }
}
