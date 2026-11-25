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
pub fn installed(paths: &Paths) -> bool {
    host::fs::stat(&paths.jboss_modules).is_ok() && host::fs::stat(&paths.standalone_script).is_ok()
}

/// Whether the ZIP is cached in the plugin's data directory.
fn zip_cached(paths: &Paths) -> bool {
    host::fs::stat(&paths.zip).is_ok_and(|stat| stat.size > 0)
}

/// Downloads (unless cached) and extracts the configured version. Both steps
/// run behind a cancellable IDE task so a 250 MB download is not cut off by the
/// normal 5 s call deadline.
pub fn install(root: &str, version: &str, paths: &Paths, task: &Task) -> Result<(), Error> {
    if installed(paths) {
        return Ok(());
    }
    let url = download_url(version);
    if !zip_cached(paths) {
        task.report(
            0,
            Some(2),
            Some(&i18n::tf(
                "Downloading WildFly {version}",
                &[("version", version)],
            )),
        );
        // --remove-on-error keeps a truncated download from being mistaken for
        // a cached ZIP on the next attempt.
        let out = host::run_command(
            &Command::new("curl").args([
                "-fL",
                "--retry",
                "2",
                "--remove-on-error",
                "-o",
                &paths.zip,
                &url,
            ]),
            None,
            None,
        )?;
        check(out, "curl")?;
    }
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
    let out = host::run_command(
        &Command::new("unzip").args(["-q", "-o", &paths.zip, "-d", &paths.project_dir]),
        None,
        None,
    )?;
    check(out, "unzip")?;
    // Hibernate's queries.log is appender-driven: patch this project's
    // standalone.xml so SQL and the bind values go to their own log, and
    // create the file so the live viewer has a target right away.
    let _ = enable_queries_log(paths);
    let _ = host::fs::write_file(&paths.queries_log, "");
    if !installed(paths) {
        // `unzip` already succeeded; a missing marker is worth a warning but
        // not a failed install (some distributions omit the shell scripts).
        host::log(
            openidea_plugin::LogLevel::Warn,
            &i18n::tf(
                "WildFly {version}: bin/standalone.sh not found in {path}",
                &[("version", version), ("path", &paths.home)],
            ),
        );
    }
    let mut state = config::load(root);
    state.status = config::Status::Stopped;
    config::save(root, &state)?;
    Ok(())
}

/// Adds a `queries.log` handler and the Hibernate SQL/bind loggers to the
/// project's `standalone.xml`. Without it WildFly writes no `queries.log` at
/// all; the plugin falls back to `server.log`, but this makes the dedicated
/// log work out of the box. Idempotent.
pub fn enable_queries_log(paths: &Paths) -> Result<(), Error> {
    let config_path = config::join(&paths.configuration, "standalone.xml");
    let xml = host::fs::read_file(&config_path)?;
    if xml.contains("name=\"OPENIDEA_QUERIES\"") {
        return Ok(());
    }
    let Some(start) = xml.find("urn:jboss:domain:logging:") else {
        return Err(Error::Invalid(i18n::t(
            "logging subsystem not found in standalone.xml",
        )));
    };
    let Some(end_rel) = xml[start..].find("</subsystem>") else {
        return Err(Error::Invalid(i18n::t("</subsystem> of logging not found")));
    };
    let section_end = start + end_rel;
    let Some(root_rel) = xml[start..section_end].find("<root-logger") else {
        return Err(Error::Invalid(i18n::t(
            "<root-logger> not found in standalone.xml",
        )));
    };
    let at = start + root_rel;
    let handler = concat!(
        "<periodic-rotating-file-handler name=\"OPENIDEA_QUERIES\" autoflush=\"true\">\n",
        "  <formatter><pattern-formatter pattern=\"%d{yyyy-MM-dd HH:mm:ss,SSS} %-5p [%c] (%t) %s%e%n\"/></formatter>\n",
        "  <file relative-to=\"jboss.server.log.dir\" path=\"queries.log\"/>\n",
        "  <suffix value=\".yyyy-MM-dd\"/>\n",
        "  <append value=\"true\"/>\n",
        "</periodic-rotating-file-handler>\n",
        "<logger category=\"org.hibernate.SQL\" use-parent-handlers=\"false\">\n",
        "  <level name=\"DEBUG\"/><handlers><handler name=\"OPENIDEA_QUERIES\"/></handlers>\n",
        "</logger>\n",
        "<logger category=\"org.hibernate.orm.jdbc.bind\" use-parent-handlers=\"false\">\n",
        "  <level name=\"TRACE\"/><handlers><handler name=\"OPENIDEA_QUERIES\"/></handlers>\n",
        "</logger>\n",
        "<logger category=\"org.hibernate.type.descriptor.sql\" use-parent-handlers=\"false\">\n",
        "  <level name=\"TRACE\"/><handlers><handler name=\"OPENIDEA_QUERIES\"/></handlers>\n",
        "</logger>\n",
    );
    let mut patched = String::with_capacity(xml.len() + handler.len());
    patched.push_str(&xml[..at]);
    patched.push_str(handler);
    patched.push_str(&xml[at..]);
    host::fs::write_file(&config_path, &patched)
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
    Err(Error::Failed(i18n::tf(
        "{program} failed (status {status:?}): {detail}",
        &[
            ("program", &program),
            ("status", &format!("{:?}", out.status)),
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
        let paths = config::paths("/proj", &config::Config::for_root("/proj")).unwrap();
        let path = config::join(&paths.configuration, "standalone.xml");
        let xml = concat!(
            "<server><profile><subsystem xmlns=\"urn:jboss:domain:logging:8.0\">",
            "<console-handler name=\"CONSOLE\"/>",
            "<root-logger><level name=\"INFO\"/></root-logger>",
            "</subsystem></profile></server>"
        );
        host.add_external_file(&path, xml);
        enable_queries_log(&paths).unwrap();
        let patched = host::fs::read_file(&path).unwrap();
        assert!(patched.contains("path=\"queries.log\""));
        assert!(patched.contains("category=\"org.hibernate.SQL\""));
        assert!(patched.contains("category=\"org.hibernate.orm.jdbc.bind\""));
        enable_queries_log(&paths).unwrap();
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
