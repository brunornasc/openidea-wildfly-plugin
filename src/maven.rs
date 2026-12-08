//! Maven module-aware artifact discovery.
//!
//! WildFly deployments are not always in the root `target/`: a multi-module
//! project usually builds the EAR/WAR inside a nested module. The project index
//! also ignores `target/`, so `find_files` alone cannot see the output. This
//! module reads `pom.xml` files, resolves `build/finalName` (including
//! properties inherited from parent POMs) and probes the usual output folders
//! on disk.

use crate::config;
use openidea_plugin::host::Project;
use quick_xml::Reader;
use quick_xml::events::Event;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default)]
struct Pom {
    dir: String,
    artifact_id: String,
    group_id: String,
    version: String,
    packaging: String,
    final_name: Option<String>,
    parent: Option<String>,
    properties: BTreeMap<String, String>,
}

fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

fn parse_pom(xml: &str, dir: String) -> Pom {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut pom = Pom {
        dir,
        packaging: "jar".into(),
        ..Pom::default()
    };
    let mut stack: Vec<String> = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(tag)) => {
                let name = local_name(tag.name().as_ref()).to_owned();
                stack.push(name);
            }
            Ok(Event::Empty(tag)) => {
                let name = local_name(tag.name().as_ref()).to_owned();
                if name == "relativePath" {
                    pom.parent = Some(String::new());
                }
            }
            Ok(Event::Text(text)) => {
                let Some(current) = stack.last() else {
                    continue;
                };
                let Ok(value) = quick_xml::escape::unescape(text.as_ref()) else {
                    continue;
                };
                let value = value.trim();
                if value.is_empty() {
                    continue;
                }
                let parent = stack
                    .len()
                    .checked_sub(2)
                    .and_then(|i| stack.get(i))
                    .map(String::as_str)
                    .unwrap_or("project");
                match current.as_str() {
                    "artifactId" if parent == "project" => pom.artifact_id = value.to_owned(),
                    "groupId" if parent == "project" => pom.group_id = value.to_owned(),
                    "version" if parent == "project" => pom.version = value.to_owned(),
                    "packaging" if parent == "project" => pom.packaging = value.to_owned(),
                    "finalName" if parent == "build" => pom.final_name = Some(value.to_owned()),
                    "relativePath" if parent == "parent" && !value.is_empty() => {
                        pom.parent = Some(value.to_owned())
                    }
                    property if parent == "properties" => {
                        pom.properties.insert(property.to_owned(), value.to_owned());
                    }
                    _ => {}
                }
            }
            Ok(Event::End(_)) => {
                stack.pop();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    if pom.parent.is_none() {
        // Maven's default parent location.
        pom.parent = Some("../pom.xml".into());
    }
    pom
}

fn is_absolute(path: &str) -> bool {
    path.starts_with('/') || path.starts_with('\\') || path.as_bytes().get(1) == Some(&b':')
}

fn normalize(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let absolute = normalized.starts_with('/');
    let drive = normalized
        .split_once(':')
        .map(|(drive, _)| {
            drive.len() == 1
                && drive
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
        })
        .unwrap_or(false);
    let mut parts: Vec<&str> = Vec::new();
    for part in normalized.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if drive && !joined.contains(':') {
        joined.to_string()
    } else {
        joined
    }
}

fn relative_to_root(path: &str, root: &str) -> Option<String> {
    if !is_absolute(path) {
        return Some(normalize(path));
    }
    let root = normalize(root);
    let path = normalize(path);
    if path == root {
        return Some(String::new());
    }
    path.strip_prefix(&format!("{root}/")).map(str::to_owned)
}

fn parent_dir(path: &str) -> String {
    path.rsplit_once('/')
        .map(|(parent, _)| parent.to_owned())
        .unwrap_or_default()
}

fn rel_join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn resolve(value: &str, properties: &BTreeMap<String, String>) -> String {
    let mut out = value.to_owned();
    for _ in 0..16 {
        let Some(start) = out.find("${") else {
            break;
        };
        let Some(end) = out[start + 2..].find('}') else {
            break;
        };
        let key = &out[start + 2..start + 2 + end];
        let Some(replacement) = properties.get(key) else {
            break;
        };
        out.replace_range(start..start + 2 + end + 1, replacement);
    }
    out
}

fn properties_for(
    index: &BTreeMap<String, Pom>,
    path: &str,
    visiting: &mut BTreeSet<String>,
) -> BTreeMap<String, String> {
    let Some(pom) = index.get(path) else {
        return BTreeMap::new();
    };
    if !visiting.insert(path.to_owned()) {
        return BTreeMap::new();
    }
    let mut out = BTreeMap::new();
    if let Some(parent) = &pom.parent {
        let parent_path = normalize(&rel_join(&pom.dir, parent));
        if parent_path != path {
            out = properties_for(index, &parent_path, visiting);
        }
    }
    out.extend(pom.properties.clone());
    out.insert("project.artifactId".into(), pom.artifact_id.clone());
    out.insert("project.version".into(), pom.version.clone());
    out.insert("project.groupId".into(), pom.group_id.clone());
    visiting.remove(path);
    out
}

fn exists(project: &Project, root: &str, path: &str) -> bool {
    let path = if is_absolute(path) {
        path.to_owned()
    } else {
        config::join(root, path)
    };
    project.exists(&path).unwrap_or(false) || openidea_plugin::host::fs::stat(&path).is_ok()
}

fn probe(project: &Project, root: &str, path: &str) -> Option<String> {
    if !exists(project, root, path) {
        return None;
    }
    Some(if is_absolute(path) {
        path.to_owned()
    } else {
        config::join(root, path)
    })
}

/// Every existing `.war`/`.ear` that belongs to a Maven module. Returned paths
/// are absolute (the deploy command reads the bytes with `project.read_bytes`).
pub fn artifacts(project: &Project, root: &str, candidates: &[String]) -> Vec<String> {
    let mut poms = BTreeMap::new();
    let mut files: Vec<String> = project.find_files("**/pom.xml", 500).unwrap_or_default();
    if project.exists("pom.xml").unwrap_or(false) {
        files.push("pom.xml".into());
    }
    files.sort();
    files.dedup();
    for file in files {
        let Some(relative) = relative_to_root(&file, root) else {
            continue;
        };
        let Ok(text) = project.read_file(&file) else {
            continue;
        };
        let dir = parent_dir(&relative);
        poms.insert(relative.clone(), parse_pom(&text, dir));
    }

    let mut found = Vec::new();
    for (path, pom) in &poms {
        let extension = match pom.packaging.trim() {
            "ear" => "ear",
            "war" => "war",
            _ => continue,
        };
        let mut properties = properties_for(&poms, path, &mut BTreeSet::new());
        // Child coordinates are useful for the default target file name.
        properties.insert("project.artifactId".into(), pom.artifact_id.clone());
        if !pom.version.is_empty() {
            properties.insert("project.version".into(), pom.version.clone());
        }
        let mut names: Vec<String> = Vec::new();
        if let Some(final_name) = &pom.final_name {
            let final_name = resolve(final_name, &properties);
            if !final_name.contains('$') && !final_name.is_empty() {
                names.push(final_name);
            }
        }
        let artifact_id = resolve(&pom.artifact_id, &properties);
        if !artifact_id.is_empty() && !artifact_id.contains('$') {
            names.push(artifact_id.clone());
        }
        let version = resolve(&pom.version, &properties);
        if !artifact_id.is_empty() && !version.is_empty() && !version.contains('$') {
            names.push(format!("{artifact_id}-{version}"));
        }
        for candidate in candidates {
            let stem = candidate
                .strip_suffix(".war")
                .or_else(|| candidate.strip_suffix(".ear"))
                .unwrap_or(candidate);
            names.push(stem.to_owned());
        }
        names.sort();
        names.dedup();
        for name in names {
            if name.is_empty() {
                continue;
            }
            for folder in ["target", "build/libs", "out/artifacts"] {
                let rel = rel_join(&pom.dir, &format!("{folder}/{name}.{extension}"));
                if let Some(path) = probe(project, root, &rel) {
                    found.push(path);
                }
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_properties_from_parent_modules() {
        let root = Pom {
            dir: String::new(),
            artifact_id: "root".into(),
            version: "1.0".into(),
            properties: BTreeMap::from([("appName".into(), "app".into())]),
            ..Pom::default()
        };
        let child = Pom {
            dir: "app/app-ear".into(),
            artifact_id: "app-ear".into(),
            version: "1.0".into(),
            packaging: "ear".into(),
            final_name: Some("${appName}".into()),
            parent: Some("../../pom.xml".into()),
            ..Pom::default()
        };
        let index = BTreeMap::from([
            ("pom.xml".to_owned(), root),
            ("app/app-ear/pom.xml".to_owned(), child),
        ]);
        let mut visiting = BTreeSet::new();
        let properties = properties_for(&index, "app/app-ear/pom.xml", &mut visiting);
        assert_eq!(resolve("${appName}", &properties), "app");
    }

    #[test]
    fn normalizes_windows_separators_and_parent_segments() {
        assert_eq!(
            normalize("app\\app-ear\\..\\pom.xml"),
            "app/pom.xml".to_owned()
        );
        assert_eq!(
            relative_to_root("/work/project/app/pom.xml", "/work/project"),
            Some("app/pom.xml".into())
        );
    }

    #[test]
    fn finds_final_name_artifact_in_a_nested_ear_module() {
        let host = openidea_plugin::mock::MockHost::install()
            .with_capabilities(&["project.read", "project.write"]);
        host.set_project_root(Some("/proj"));
        let project = host.invocation().project().unwrap();
        project
            .write_file(
                "pom.xml",
                r#"<project><groupId>br</groupId><artifactId>root</artifactId><version>1.0</version><packaging>pom</packaging><properties><appName>app</appName></properties></project>"#,
            )
            .unwrap();
        project
            .write_file(
                "app/app-ear/pom.xml",
                r#"<project><parent><groupId>br</groupId><artifactId>root</artifactId><version>1.0</version><relativePath>../../pom.xml</relativePath></parent><artifactId>app-ear</artifactId><packaging>ear</packaging><build><finalName>${appName}</finalName></build></project>"#,
            )
            .unwrap();
        project
            .write_file("app/app-ear/target/app.ear", "")
            .unwrap();
        assert_eq!(
            artifacts(&project, "/proj", &[]),
            ["/proj/app/app-ear/target/app.ear"]
        );
    }
}
