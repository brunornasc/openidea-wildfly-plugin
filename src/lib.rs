//! WildFly for OpenIDEA.
//!
//! One isolated WildFly installation per project (version, ports, JVM options
//! and status all stored per project root), Run/Debug through the IDE's run
//! flow, deployment state, an incremental `tail -f`-like viewer for
//! `server.log`/`queries.log`, Hibernate query binding / JPQL conversion, a
//! navigable list of the errors found in `server.log`, and an opt-in import of
//! IntelliJ IDEA Ultimate's WildFly/JBoss run configurations (`.idea`/`.run`).

mod config;
mod i18n;
mod idea;
mod logs;
mod maven;
mod queries;
mod versions;

use openidea_plugin::details::ProcessLog;
use openidea_plugin::host::{self, Command};
use openidea_plugin::views::{
    Body, Button, Field, FieldValue, ListItem, TreeItem, View, ViewEvent, Viewport, Views,
};
use openidea_plugin::{
    ConsoleRule, Debugger, Error, Event, EventKind, Invocation, LaunchConfigurations,
    NotificationAction, NotificationLevel, Plugin, PluginLaunchConfiguration,
    PluginRunConfiguration, StatusItem, StatusMenuEntry, register_plugin,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const OVERVIEW: &str = "overview";
const LOGS: &str = "logs";
const ERRORS: &str = "errors";
const CONFIG: &str = "config";
const VERSIONS: &str = "versions";
const ALL_VIEWS: [&str; 5] = [OVERVIEW, LOGS, ERRORS, CONFIG, VERSIONS];
const PAGE: &str = include_str!("page.html");

const RUN_CONFIG: &str = "wildfly-run";
const DEBUG_CONFIG: &str = "wildfly-debug";

#[derive(Default)]
pub struct WildFly {
    /// Incremental `tail` position per (project root, log file).
    cursors: BTreeMap<String, logs::Cursor>,
    /// Hibernate queries parsed from the last log read.
    parsed_queries: Vec<queries::Query>,
    /// Where the Hibernate tab was last cleared: (query source, byte offset,
    /// lines before it). Only what comes after is parsed again, so the old
    /// queries do not reappear on the next poll.
    query_floor: BTreeMap<String, (String, usize, usize)>,
    /// Release list, refreshed on demand (built-in catalogue when empty).
    catalog: Vec<String>,
    /// Active log filter per project (several windows can be open at once).
    filters: BTreeMap<String, logs::Filter>,
    /// The overview tab is showing the configuration form inline. `reveal_view`
    /// does not reliably switch grouped tabs, so the Configure button has a
    /// guaranteed local effect as well.
    show_config: bool,
}

fn filter_for(plugin: &WildFly, root: &str) -> logs::Filter {
    plugin.filters.get(root).cloned().unwrap_or_default()
}

fn post(message: &Value) -> Result<(), Error> {
    host::post_view_message(LOGS, &message.to_string())
}

fn refresh_all() {
    for view in ALL_VIEWS {
        host::refresh_view(view);
    }
}

fn root_of(ctx: &Invocation) -> Result<String, Error> {
    ctx.project().ok_or(i18n::t("Open a project first"))?.root()
}

/// Whether the IDE's editor may open `path`: it only opens files inside the
/// project or the plugin's own directory.
fn profile_openable(root: &str, path: &str) -> bool {
    fn inside(base: &str, path: &str) -> bool {
        let base = base.trim_end_matches(['/', '\\']);
        path == base
            || path.starts_with(&format!("{base}/"))
            || path.starts_with(&format!("{base}\\"))
    }
    inside(root, path) || host::fs::plugin_dir().is_ok_and(|dir| inside(&dir, path))
}

fn tail_lines() -> usize {
    host::setting_number("tailLines")
        .unwrap_or(500.0)
        .clamp(50.0, 5000.0) as usize
}

fn poll_ms() -> f64 {
    host::setting_number("pollMs")
        .unwrap_or(1000.0)
        .clamp(250.0, 60_000.0)
}

fn notify(level: NotificationLevel, title: &str, body: &str) {
    host::notify(level, title, body);
}

fn line_json(line: &logs::LogLine) -> Value {
    json!({
        "no": line.no,
        "raw": clip(&line.raw, 4000),
        "timestamp": line.timestamp,
        "level": line.level.as_str(),
        "logger": line.logger,
        "code": line.code,
        "message": clip(&line.message, 4000),
    })
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_owned()
}

fn is_absolute_path(path: &str) -> bool {
    path.starts_with('/') || path.starts_with('\\') || path.as_bytes().get(1) == Some(&b':')
}

fn env_pairs(config: &config::Config) -> Vec<(String, String)> {
    config
        .env
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// Copies an artifact into an external installation's deployment scanner with
/// the same process grants used to copy a JBOSS_HOME; `fs.write` cannot reach
/// a path outside the project.
fn copy_to_deployment(
    root: &str,
    paths: &config::Paths,
    source: &str,
    name: &str,
) -> Result<(), Error> {
    let target = config::join(&paths.deployments, name);
    let (program, args, success_range) = if config::is_windows(root) {
        let source_dir = source
            .rsplit_once(['/', '\\'])
            .map(|(dir, _)| dir)
            .unwrap_or(".");
        (
            "robocopy",
            vec![
                source_dir.to_owned(),
                paths.deployments.clone(),
                name.to_owned(),
            ],
            true,
        )
    } else {
        ("cp", vec![source.to_owned(), target.clone()], false)
    };
    let out = host::run_command(&Command::new(program).args(args), None, None)?;
    let ok = if success_range {
        out.status.is_some_and(|status| (0..8).contains(&status))
    } else {
        out.status == Some(0)
    };
    if !ok {
        return Err(Error::Failed(i18n::tf(
            "Could not copy {name} to {path}: {detail}",
            &[
                ("name", name),
                ("path", &paths.deployments),
                ("detail", &first_line(&out.stderr)),
            ],
        )));
    }
    Ok(())
}

/// `None` = still booting, `Some(None)` = clean boot,
/// `Some(Some(warning))` = `WFLYSRV0026`, started with errors.
fn boot_outcome(text: &str) -> Option<Option<String>> {
    if text.contains("WFLYSRV0025") {
        return Some(None);
    }
    if !text.contains("WFLYSRV0026") {
        return None;
    }
    let count = failed_services(text).unwrap_or(0);
    let mut warning = i18n::tf(
        "WildFly started WITH ERRORS ({count} service(s) failed), but it IS running. Check the Errors tab.",
        &[("count", &count.to_string())],
    );
    if text.contains("No marshaller registered for Protobuf type") {
        warning.push(' ');
        warning.push_str(&i18n::t(
            "Infinispan/Protostream cache containers (web/ejb) failed — a WildFly/JDK issue, not the plugin; a local WAR still deploys. Try another WildFly release or align JAVA_HOME with the JDK on PATH.",
        ));
    }
    Some(Some(warning))
}

/// Parses `Started 391 of 605 services (2 services failed …)` -> `2`.
fn failed_services(text: &str) -> Option<u32> {
    let marker = "services (";
    let at = text.rfind(marker)? + marker.len();
    let digits: String = text[at..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Applies one form field to the project's configuration. Shared by the
/// standalone Configuration view and the form embedded in the overview tab.
fn apply_config_field(root: &str, key: &str, value: &str) -> Result<(), Error> {
    let mut state = config::load(root);
    let old = state.config.clone();
    match key {
        // Switching configuration must not overwrite the newly activated
        // profile with the fields of the previous one.
        "profile" => {
            if state.activate_profile(value) {
                return config::save(root, &state);
            }
            return Ok(());
        }
        "version" => state.config.version = value.to_owned(),
        "httpPort" => state.config.http_port = value.parse().unwrap_or(old.http_port),
        "managementPort" => {
            state.config.management_port = value.parse().unwrap_or(old.management_port)
        }
        "debugPort" => state.config.debug_port = value.parse().unwrap_or(old.debug_port),
        "portOffset" => {
            state.config.port_offset = value.parse().unwrap_or(old.port_offset);
            state.config.rebase_ports(&old);
        }
        "bindAddress" => state.config.bind_address = value.to_owned(),
        "xms" => state.config.xms = value.to_owned(),
        "xmx" => state.config.xmx = value.to_owned(),
        "gc" => state.config.gc = value.to_owned(),
        "javaOpts" => state.config.java_opts = value.to_owned(),
        "serverArgs" => state.config.server_args = value.to_owned(),
        "serverConfig" => state.config.server_config = value.to_owned(),
        "env" => state.config.env = config::parse_env(value),
        "home" => {
            let home = value.trim().trim_end_matches(['/', '\\']).to_owned();
            let previous = state.config.home.clone();
            state.config.home = home.clone();
            if !home.is_empty() {
                state.config.env.insert("JBOSS_HOME".into(), home);
            } else if state
                .config
                .env
                .get("JBOSS_HOME")
                .is_some_and(|current| current == &previous)
            {
                state.config.env.remove("JBOSS_HOME");
            }
        }
        _ => return Ok(()),
    }
    state.sync_active_profile();
    config::save(root, &state)
}

fn reset_config(root: &str) -> Result<(), Error> {
    let mut state = config::load(root);
    state.config = config::Config::for_root(root);
    state.config.version = config::default_version();
    state.sync_active_profile();
    config::save(root, &state)
}

/// `2026-11-26 12:04:37,891` / `2026-11-26T12:04:37.123Z` -> `12:04:37`.
fn short_time(timestamp: &str) -> String {
    let tail = timestamp.split_whitespace().last().unwrap_or(timestamp);
    let tail = tail.rsplit('T').next().unwrap_or(tail);
    tail.split([',', '.']).next().unwrap_or(tail).to_owned()
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str("…");
    out
}

impl WildFly {
    /// One-time, non-intrusive offer when the project has IntelliJ files and
    /// nothing has been imported yet. Never applies anything by itself.
    fn offer_idea_import(&self, ctx: &Invocation) {
        let Ok(root) = root_of(ctx) else { return };
        if config::load(&root).idea_imported {
            return;
        }
        let Some(project) = ctx.project() else { return };
        if !idea::detect(&project) {
            return;
        }
        let _ = host::notify_with_actions(
            NotificationLevel::Info,
            "WildFly",
            &i18n::t(
                "Found IntelliJ settings (.idea/.run). Import WildFly version, ports, memory, GC and artifact?",
            ),
            &[NotificationAction::new(i18n::t("Import"), "import-idea")],
        );
    }

    /// Scans `.idea` / `.run`, previews what was found, asks for confirmation
    /// and then merges it into this project's stored configuration.
    fn import_idea(
        &self,
        project: &openidea_plugin::host::Project,
        root: &str,
    ) -> Result<String, Error> {
        let mut imports = idea::scan(project, root)?;
        if imports.is_empty() {
            // `.idea/artifacts/*.xml` is still useful on its own: keep the
            // artifact names as deploy candidates even without a run config.
            let candidates = idea::artifact_candidates(project, root);
            if !candidates.is_empty()
                && host::confirm(
                    &i18n::t("WildFly: IntelliJ artifacts"),
                    &i18n::tf(
                        "No run configuration found. Save {count} artifacts from .idea/artifacts as deploy candidates? {names}",
                        &[
                            ("count", &candidates.len().to_string()),
                            ("names", &candidates.join(", ")),
                        ],
                    ),
                )?
            {
                let mut state = config::load(root);
                state.artifact_candidates = candidates.clone();
                state.idea_imported = true;
                config::save(root, &state)?;
                refresh_all();
                return Ok(i18n::tf(
                    "Saved {count} artifact candidates: {names}",
                    &[
                        ("count", &candidates.len().to_string()),
                        ("names", &candidates.join(", ")),
                    ],
                ));
            }
            let message = i18n::t(
                "No JBoss/WildFly configuration found in .idea/workspace.xml, .idea/runConfigurations or .run/*.run.xml.",
            );
            notify(NotificationLevel::Warning, "WildFly", &message);
            return Ok(message);
        }
        // `$USER_HOME$` becomes `~` in the sandbox; Java cannot expand it, so
        // ask once for the real installation folder before previewing.
        idea::resolve_user_paths(&mut imports)?;
        // Keep every discovered configuration. IntelliJ's selected one (when
        // present) becomes active immediately; the others stay available in
        // "WildFly: Choose configuration" without another import.
        let selected = idea::selected_name(project);
        let chosen = if let Some(selected) = selected.as_deref()
            && let Some(index) = imports.iter().position(|entry| entry.name == selected)
        {
            index
        } else if imports.len() == 1 {
            0
        } else {
            let items: Vec<_> = imports
                .iter()
                .enumerate()
                .map(|(i, entry)| {
                    openidea_plugin::PickItem::new(
                        &i.to_string(),
                        &format!("{} ({})", entry.name, entry.source),
                    )
                    .description(&entry.found.join(", "))
                })
                .collect();
            host::pick(&i18n::t("WildFly: configuration to activate"), &items)?
                .ok_or(Error::Cancelled)?
                .parse::<usize>()
                .unwrap_or(0)
        };
        let Some(active) = imports.get(chosen) else {
            return Err(Error::NotFound(i18n::t("chosen configuration")));
        };
        let summary = imports
            .iter()
            .map(|entry| {
                let marker = if entry.name == active.name {
                    i18n::t(" [active]")
                } else {
                    String::new()
                };
                format!("{}{}", entry.summary(), marker)
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        if !host::confirm(&i18n::t("WildFly: import from IntelliJ"), &summary)? {
            return Ok(i18n::t("Import canceled; nothing was changed."));
        }
        idea::apply_many(root, &imports, &active.name)?;
        refresh_all();
        notify(
            NotificationLevel::Info,
            "WildFly",
            &i18n::t("IntelliJ settings imported."),
        );
        Ok(i18n::tf(
            "Imported {count} configuration(s); active: {active}.\n{summary}",
            &[
                ("count", &imports.len().to_string()),
                ("active", &active.name),
                ("summary", &summary),
            ],
        ))
    }

    /// Lets the user switch between configurations imported from IntelliJ
    /// (or any other previously saved profile).
    fn choose_profile(&self, root: &str) -> Result<String, Error> {
        let mut state = config::load(root);
        if state.profiles.is_empty() {
            let message = i18n::t(
                "No saved configuration yet. Run 'WildFly: Import IntelliJ settings (.idea)' first.",
            );
            notify(NotificationLevel::Warning, "WildFly", &message);
            return Ok(message);
        }
        let active = state.active_profile.clone().unwrap_or_default();
        let items: Vec<_> = state
            .profiles
            .iter()
            .map(|(name, profile)| {
                let current = *name == active;
                let label = if current {
                    i18n::tf("{name} (active)", &[("name", name)])
                } else {
                    name.clone()
                };
                openidea_plugin::PickItem::new(name, &label).description(&i18n::tf(
                    "{source} — {profile}",
                    &[
                        ("source", &profile.source),
                        ("profile", &profile.config.server_config),
                    ],
                ))
            })
            .collect();
        let chosen = host::pick(&i18n::t("WildFly: choose configuration"), &items)?
            .ok_or(Error::Cancelled)?;
        if !state.activate_profile(&chosen) {
            return Err(Error::NotFound(chosen));
        }
        config::save(root, &state)?;
        refresh_all();
        Ok(i18n::tf(
            "Active configuration: {name}. It will be used on the next Run/Debug.",
            &[("name", &chosen)],
        ))
    }

    /// Installs from a ZIP already on the machine (cached download or a typed
    /// path). Never downloads; remembers the choice for subsequent Installs.
    fn install_local(&self, root: &str) -> Result<String, Error> {
        let mut state = config::load(root);
        let cached = versions::cached_zips();
        let mut items: Vec<openidea_plugin::PickItem> = cached
            .iter()
            .map(|path| {
                let name = path.rsplit('/').next().unwrap_or(path);
                openidea_plugin::PickItem::new(path, name)
                    .description(&i18n::t("cached download in the plugin data directory"))
            })
            .collect();
        items.push(
            openidea_plugin::PickItem::new("__enter__", &i18n::t("Type another path…"))
                .description(&i18n::t("absolute path to a WildFly .zip on this machine")),
        );
        if state.local_zip.is_some() {
            items.push(
                openidea_plugin::PickItem::new("__download__", &i18n::t("Go back to downloading"))
                    .description(&i18n::t("forget the local ZIP and use the release URL")),
            );
        }
        let chosen = host::pick(&i18n::t("WildFly: install from local ZIP"), &items)?
            .ok_or(Error::Cancelled)?;
        if chosen == "__download__" {
            state.local_zip = None;
            config::save(root, &state)?;
            let paths = config::paths(root, &state.config)?;
            let task = host::begin_task(
                &i18n::tf(
                    "WildFly: installing {version}",
                    &[("version", &state.config.version)],
                ),
                true,
            );
            versions::install(root, &state.config.version, &paths, &task)?;
            refresh_all();
            return Ok(i18n::t(
                "Local ZIP cleared; installed from the release URL.",
            ));
        }
        let zip = if chosen == "__enter__" {
            let default = cached.first().cloned().unwrap_or_default();
            host::input(&i18n::t("Path to a WildFly ZIP"), Some(&default))?
                .ok_or(Error::Cancelled)?
                .trim()
                .to_owned()
        } else {
            chosen
        };
        if zip.is_empty() {
            return Err(Error::Invalid(i18n::t("No ZIP path given.")));
        }
        // The extracted root is `wildfly-<version>/`: keep the project version
        // in sync so the markers are found at the right path.
        let version = versions::version_from_zip(&zip).unwrap_or(state.config.version.clone());
        state.config.version = version.clone();
        state.local_zip = Some(zip.clone());
        config::save(root, &state)?;
        let paths = config::paths(root, &state.config)?;
        let task = host::begin_task(
            &i18n::tf(
                "WildFly: installing {version} from local ZIP",
                &[("version", &version)],
            ),
            true,
        );
        versions::install_local(root, &version, &zip, &paths, &task)?;
        notify(
            NotificationLevel::Info,
            "WildFly",
            &i18n::tf(
                "WildFly {version} installed from {zip}",
                &[("version", &version), ("zip", &zip)],
            ),
        );
        refresh_all();
        Ok(i18n::tf(
            "Installed from {zip}; this ZIP is now reused by Install (no download).",
            &[("zip", &zip)],
        ))
    }

    /// Lets the user pick which `standalone*.xml` profile WildFly boots.
    fn choose_server_config(&self, root: &str) -> Result<String, Error> {
        let mut state = config::load(root);
        let paths = config::paths(root, &state.config)?;
        let names = config::available_server_configs(&paths, &state.config.server_config);
        let items: Vec<_> = names
            .iter()
            .map(|name| {
                let current = *name == state.config.server_config;
                let label = if current {
                    i18n::tf("{name} (current)", &[("name", name)])
                } else {
                    name.clone()
                };
                let description = if current {
                    i18n::t("in use")
                } else {
                    String::new()
                };
                openidea_plugin::PickItem::new(name, &label).description(&description)
            })
            .collect();
        let chosen = host::pick(
            &i18n::t("WildFly: server profile (standalone*.xml)"),
            &items,
        )?
        .ok_or(Error::Cancelled)?;
        state.config.server_config = chosen.clone();
        config::save(root, &state)?;
        refresh_all();
        Ok(i18n::tf(
            "Server profile: {name}. It will be used on the next Run/Debug.",
            &[("name", &chosen)],
        ))
    }

    /// Opens the selected profile in the editor so it can be modified. The
    /// IDE's editor only opens files inside the project or the plugin's own
    /// directory: a profile elsewhere (an external WildFly installation) is
    /// edited through a copy inside the project, copied back when saved.
    fn open_server_config(
        &self,
        project: &openidea_plugin::host::Project,
        root: &str,
    ) -> Result<String, Error> {
        let mut state = config::load(root);
        let paths = config::paths(root, &state.config)?;
        let path = config::server_config_path(&paths, &state.config);
        if host::fs::stat(&path).is_err() {
            return Err(Error::Failed(i18n::tf(
                "{name} was not found. Install this project's WildFly version first.",
                &[("name", &state.config.server_config)],
            )));
        }
        if profile_openable(root, &path) {
            host::open_editor(&path, None)?;
            return Ok(i18n::tf("Opened {path} for editing.", &[("path", &path)]));
        }
        let text = host::fs::read_file(&path)?;
        // The mirror must live inside the project: `file-saved` events are only
        // delivered for project files (the IDE editor can still open it, and
        // the plugin dir, but the save event would be dropped there).
        let name: String = path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("standalone.xml")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let relative = format!(".wildfly-edit-{name}");
        project.write_file(&relative, &text).map_err(|error| match error {
            Error::Denied(_) => Error::Failed(i18n::t(
                "Grant the project.write capability in Settings › Plugins to edit the profile through a copy inside the project.",
            )),
            other => other,
        })?;
        let temp = config::join(root, &relative);
        state.profile_mirror = Some(config::ProfileMirror {
            temp: temp.clone(),
            target: path.clone(),
            synced: config::content_hash(&text),
        });
        config::save(root, &state)?;
        host::open_editor(&temp, None)?;
        Ok(i18n::tf(
            "{path} is outside the project: editing a copy inside the project; it is copied back when you save it.",
            &[("path", &path)],
        ))
    }

    /// Copies a mirrored profile back to the real file after it is saved in the
    /// editor (a `file-saved` event). Only the mirror this project opened is
    /// handled, and only when its content actually changed.
    fn sync_profile_mirror(&mut self, saved: &str, ctx: &Invocation) {
        let Ok(root) = root_of(ctx) else {
            return;
        };
        let Some(project) = ctx.project() else {
            return;
        };
        let mut state = config::load(&root);
        let Some(mirror) = state.profile_mirror.clone() else {
            return;
        };
        if saved != mirror.temp {
            return;
        }
        // The mirror is a project file: read it with project.read (unsaved
        // editor contents win), like Project::write_file created it.
        let Ok(text) = project.read_file(&mirror.temp) else {
            return;
        };
        let hash = config::content_hash(&text);
        if hash == mirror.synced {
            return;
        }
        let result = if profile_openable(&root, &mirror.target) {
            host::fs::write_file(&mirror.target, &text)
        } else {
            let (program, args) = if config::is_windows(&root) {
                (
                    "cmd",
                    vec![
                        "/c".to_owned(),
                        "copy".to_owned(),
                        "/y".to_owned(),
                        mirror.temp.clone(),
                        mirror.target.clone(),
                    ],
                )
            } else {
                ("cp", vec![mirror.temp.clone(), mirror.target.clone()])
            };
            host::run_command(&Command::new(program).args(args), None, None).and_then(|out| {
                // The SDK returns Ok for any executed process: `cp`/`cmd /c copy`
                // report failures only in the exit status. A nonzero status must
                // stay an error so `synced` keeps the old hash and the next save
                // retries instead of silently keeping the stale configuration.
                if out.status == Some(0) {
                    return Ok(());
                }
                let status = out.status.map_or_else(
                    || i18n::t("killed by a signal"),
                    |status| status.to_string(),
                );
                Err(Error::Failed(i18n::tf(
                    "the copy did not succeed (exit status {status}): {detail}",
                    &[("status", &status), ("detail", &first_line(&out.stderr))],
                )))
            })
        };
        match result {
            Ok(()) => {
                state.profile_mirror = Some(config::ProfileMirror {
                    synced: hash,
                    ..mirror.clone()
                });
                let _ = config::save(&root, &state);
                notify(
                    NotificationLevel::Info,
                    "WildFly",
                    &i18n::tf("Saved back to {path}.", &[("path", &mirror.target)]),
                );
            }
            Err(error) => notify(
                NotificationLevel::Warning,
                "WildFly",
                &i18n::tf(
                    "Could not save back to {path}: {error}",
                    &[("path", &mirror.target), ("error", &error.to_string())],
                ),
            ),
        }
    }

    /// Writes an IntelliJ shared run configuration back into `.run/`.
    fn export_idea(
        &self,
        project: &openidea_plugin::host::Project,
        root: &str,
    ) -> Result<String, Error> {
        let state = config::load(root);
        if project.exists(idea::EXPORT_PATH).unwrap_or(false)
            && !host::confirm(
                &i18n::t("WildFly: export to IntelliJ"),
                &i18n::tf(
                    "{path} already exists. Overwrite it with this project's WildFly settings?",
                    &[("path", idea::EXPORT_PATH)],
                ),
            )?
        {
            return Ok(i18n::t("Export canceled; nothing was changed."));
        }
        let path = match idea::export(project, root, &state) {
            Ok(path) => path,
            Err(Error::Denied(cap)) => {
                return Err(Error::Failed(i18n::tf(
                    "Grant the {cap} capability in Settings › Plugins to export to .run/.",
                    &[("cap", cap.as_str())],
                )));
            }
            Err(error) => return Err(error),
        };
        refresh_all();
        notify(
            NotificationLevel::Info,
            "WildFly",
            &i18n::tf(
                "Exported IntelliJ run configuration to {path}.",
                &[("path", &path)],
            ),
        );
        Ok(i18n::tf("Exported to {path}.", &[("path", &path)]))
    }

    /// Runs a command triggered by a view event. The IDE does not show a view
    /// command's return value or error, so failures must be notifications —
    /// otherwise clicking a button/tree row looks like "nothing happened".
    fn view_command(&mut self, id: &str, ctx: &Invocation, view: &str) {
        match self.command(id, ctx, None) {
            Ok(_) | Err(Error::Cancelled) => {}
            // `deploy` already reports its own failures.
            Err(error) if id == "deploy" => {
                host::log(openidea_plugin::LogLevel::Warn, &error.to_string());
            }
            Err(error) => notify(NotificationLevel::Error, "WildFly", &error.to_string()),
        }
        // Do not refresh the current tab after a navigation command: that can
        // pull focus back and undo the tab switch.
        if !matches!(
            id,
            "configure" | "logs" | "errors" | "versions" | "overview"
        ) {
            host::refresh_view(view);
        }
    }

    fn catalog(&self) -> Vec<String> {
        if self.catalog.is_empty() {
            versions::CATALOG.iter().map(|v| (*v).to_owned()).collect()
        } else {
            self.catalog.clone()
        }
    }

    fn status_text(&self, root: &str) -> String {
        // Views render far more often than the 60 s scheduled tick: use them
        // to notice the boot line as soon as it appears.
        self.sync_boot_status(root);
        let state = config::load(root);
        let errors = self.error_lines(root).map(|l| l.len()).unwrap_or(0);
        let mut text = i18n::tf(
            "WildFly {version} · {status} · HTTP {http} · management {mgmt} · JDWP {jdwp} · {errors} error(s) in server.log",
            &[
                ("version", &state.config.version),
                ("status", &i18n::t(state.status.label())),
                ("http", &state.config.http_port.to_string()),
                ("mgmt", &state.config.management_port.to_string()),
                ("jdwp", &state.config.debug_port.to_string()),
                ("errors", &errors.to_string()),
            ],
        );
        if let Some(active) = &state.active_profile
            && !active.is_empty()
        {
            text.push_str(&i18n::tf(" · configuration {name}", &[("name", active)]));
        }
        if let Some(warning) = &state.boot_warning {
            text.push_str(&format!(" · {}", clip(warning, 160)));
        }
        text
    }

    fn server_lines(&self, root: &str) -> Result<Vec<logs::LogLine>, Error> {
        let state = config::load(root);
        let paths = config::paths(root, &state.config)?;
        let text = logs::read_text(&paths.server_log, tail_lines()).unwrap_or_default();
        Ok(logs::parse_log(&text))
    }

    fn error_lines(&self, root: &str) -> Result<Vec<logs::LogLine>, Error> {
        Ok(logs::errors(&self.server_lines(root)?))
    }

    fn update_status_item(&self, state: Option<&config::State>) {
        let label = i18n::t(state.map(|s| s.status.label()).unwrap_or("Stopped"));
        let version = state
            .map(|s| s.config.version.as_str())
            .unwrap_or(config::DEFAULT_VERSION);
        let item = StatusItem {
            text: i18n::tf("WildFly: {label}", &[("label", &label)]),
            tooltip: Some(i18n::tf(
                "WildFly {version} — click to open the overview",
                &[("version", version)],
            )),
            command: Some("overview".into()),
        };
        let menu = vec![
            StatusMenuEntry::Header("WildFly".into()),
            StatusMenuEntry::action(i18n::t("Run"), "run"),
            StatusMenuEntry::action(i18n::t("Debug"), "debug"),
            StatusMenuEntry::action(i18n::t("Stop"), "stop"),
            StatusMenuEntry::Separator,
            StatusMenuEntry::action(i18n::t("Overview"), "overview"),
            StatusMenuEntry::action(i18n::t("Live logs"), "logs"),
            StatusMenuEntry::action(i18n::t("Error list"), "errors"),
            StatusMenuEntry::action(i18n::t("Configuration"), "configure"),
            StatusMenuEntry::action(i18n::t("Versions"), "versions"),
        ];
        let _ = host::set_status_item_menu("wildfly", &item, &menu);
    }

    /// Runs the imported IntelliJ "Before launch" Maven tasks in order. The
    /// plugin's own Run/Debug commands call this; the IDE's dynamic launch
    /// configurations cannot express before-launch tasks yet.
    fn run_before_launch(
        &self,
        ctx: &Invocation,
        _root: &str,
        state: &config::State,
    ) -> Result<(), Error> {
        let steps: Vec<&config::LaunchStep> = state
            .config
            .before_launch
            .iter()
            .filter(|step| step.enabled)
            .filter(|step| !step.goals.trim().is_empty())
            .collect();
        if steps.is_empty() {
            return Ok(());
        }
        let project = ctx.project().ok_or(i18n::t("Open a project first"))?;
        let total = steps.len();
        for (done, step) in steps.into_iter().enumerate() {
            let title = i18n::tf(
                "WildFly: before launch {done}/{total}",
                &[
                    ("done", &(done + 1).to_string()),
                    ("total", &total.to_string()),
                ],
            );
            let task = host::begin_task(&title, true);
            if task.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let mut args = Vec::new();
            if !step.file.trim().is_empty() {
                args.push("-f".to_owned());
                args.push(step.file.clone());
            }
            args.extend(config::shell_words(&step.goals));
            let outline = step
                .file
                .rsplit(['/', '\\'])
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or("Maven");
            task.report(
                0,
                Some(1),
                Some(&i18n::tf(
                    "Maven {goals} ({file})",
                    &[("goals", &clip(&step.goals, 100)), ("file", outline)],
                )),
            );
            let out = host::run_command(&Command::new("mvn").args(args), Some(&project), None)?;
            if out.status != Some(0) {
                let detail = if !out.stderr.trim().is_empty() {
                    first_line(&out.stderr)
                } else {
                    out.stdout
                        .lines()
                        .rev()
                        .find(|line| !line.trim().is_empty())
                        .unwrap_or("")
                        .trim()
                        .to_owned()
                };
                return Err(Error::Failed(i18n::tf(
                    "Before-launch step {done}/{total} failed ({file}): {detail}",
                    &[
                        ("done", &(done + 1).to_string()),
                        ("total", &total.to_string()),
                        ("file", outline),
                        ("detail", &detail),
                    ],
                )));
            }
            task.report(1, Some(1), Some(&i18n::t("Before launch finished.")));
        }
        Ok(())
    }

    /// Adds (or updates) a "Remote JVM Debug (WildFly)" configuration in the
    /// project's `.openidea/run.toml`: the IDE's Java debugger cannot attach by
    /// itself, so after Debug the user only clicks that configuration in the
    /// Run widget. Only the marked block is rewritten; the rest of the file is
    /// kept exactly as it was.
    fn ensure_remote_debug_config(
        project: &openidea_plugin::host::Project,
        port: u16,
    ) -> Result<(), Error> {
        const START: &str =
            "# >>> wildfly-remote-debug (managed by the WildFly plugin; edits are overwritten)";
        const END: &str = "# <<< wildfly-remote-debug";
        const PATH: &str = ".openidea/run.toml";
        let existing = project.read_file(PATH).unwrap_or_default();
        let mut text = String::new();
        if existing.contains(START) {
            let mut inside = false;
            for line in existing.lines() {
                if line.trim() == START {
                    inside = true;
                } else if inside && line.trim() == END {
                    inside = false;
                } else if !inside {
                    text.push_str(line);
                    text.push('\n');
                }
            }
        } else {
            text = existing.clone();
        }
        if !text.trim().is_empty() {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push('\n');
        }
        text.push_str(&format!(
            "{START}\n\
             [[configurations]]\n\
             id = \"wildfly-remote-debug\"\n\
             name = \"Remote JVM Debug (WildFly)\"\n\
             kind = \"remote-jvm\"\n\
             params = {{ mode = \"attach\", host = \"127.0.0.1\", port = \"{port}\", jdk = \"9\" }}\n\
             {END}\n"
        ));
        if existing == text {
            return Ok(());
        }
        project.write_file(PATH, &text)
    }

    /// Starts the server through the IDE's Run/Debug flow, falling back to a
    /// host-owned terminal session when the run configuration has not been
    /// detected yet (projects without one of the marker files).
    fn launch(&mut self, ctx: &Invocation, root: &str, debug: bool) -> Result<String, Error> {
        let state = config::load(root);
        let paths = config::paths(root, &state.config)?;
        if !versions::available(&paths) {
            return Err(Error::Failed(i18n::tf(
                "WildFly {version} is not installed in this project. Run 'WildFly: Download and install version'.",
                &[("version", &state.config.version)],
            )));
        }
        self.run_before_launch(ctx, root, &state)?;
        let id = if debug { DEBUG_CONFIG } else { RUN_CONFIG };
        // The IDE's Java debugger cannot launch this server (it starts only
        // Application/Spring Boot configurations, or attaches to a JDWP agent).
        // Debug therefore starts the debug configuration as a normal run: its
        // arguments carry the JDWP agent with suspend=y, and the ready-made
        // Remote JVM Debug configuration is what attaches to it.
        if debug && let Some(project) = ctx.project() {
            let _ = Self::ensure_remote_debug_config(&project, state.config.debug_port);
        }
        let started = host::start_run(id, &[], false);
        let mut fallback = false;
        let run_id = match started {
            Ok(run_id) => run_id,
            Err(error) => {
                fallback = true;
                let args =
                    config::java_args(&state.config, &paths, debug, config::is_windows(root));
                let title = if debug {
                    "WildFly (Debug)"
                } else {
                    "WildFly (Run)"
                };
                let key = format!("wildfly-{}", config::project_key(root));
                let mut command = Command::new("java").args(args);
                for (name, value) in env_pairs(&state.config) {
                    command = command.env(&name, &value);
                }
                let run_id = host::open_terminal_session(&key, title, &command)?;
                notify(
                    NotificationLevel::Info,
                    "WildFly",
                    &i18n::tf(
                        "Started in a terminal ({error}). Open the run configuration picker once to use the Run tool window; in Debug, JDWP listens on port {port}.",
                        &[
                            ("error", &error.to_string()),
                            ("port", &state.config.debug_port.to_string()),
                        ],
                    ),
                );
                run_id
            }
        };
        if debug && !fallback {
            notify(
                NotificationLevel::Info,
                "WildFly",
                &i18n::tf(
                    "WildFly is waiting for the debugger on 127.0.0.1:{port}. Start the 'Remote JVM Debug (WildFly)' configuration in the Run widget to attach and hit breakpoints.",
                    &[("port", &state.config.debug_port.to_string())],
                ),
            );
        }
        config::remember_run(&run_id, root);
        let state = config::set_status(root, config::Status::Starting);
        self.update_status_item(Some(&state));
        refresh_all();
        Ok(run_id)
    }

    fn stop_server(&mut self, ctx: &Invocation, root: &str) -> Result<String, Error> {
        let state = config::load(root);
        let paths = config::paths(root, &state.config)?;
        let project = ctx.project().ok_or(i18n::t("Open a project first"))?;
        let out = host::run_command(
            &Command::new("java").args(config::shutdown_args(&state.config, &paths)),
            Some(&project),
            None,
        )?;
        if out.status != Some(0) {
            // A JVM waiting at the JDWP handshake (Debug with suspend=y) has no
            // management interface yet: jboss-cli cannot reach it.
            if state.status == config::Status::Starting {
                return Err(Error::Failed(i18n::t(
                    "The server is waiting for the debugger to attach, so jboss-cli cannot reach it. Attach the debugger, or stop the run in the Run tool window.",
                )));
            }
            return Err(Error::Failed(i18n::tf(
                "jboss-cli could not stop the server: {error}",
                &[("error", &first_line(&out.stderr))],
            )));
        }
        let state = config::set_status(root, config::Status::Stopping);
        self.update_status_item(Some(&state));
        refresh_all();
        Ok(i18n::t(":shutdown command sent to WildFly."))
    }

    /// Every built `.war`/`.ear` in the project. `find_files` uses the project
    /// index (which often excludes generated folders such as `target/`), so
    /// classic output paths and Maven module POMs are additionally probed on
    /// disk. An artifact path imported from IntelliJ is preferred.
    fn artifact_paths(
        &self,
        project: &openidea_plugin::host::Project,
        root: &str,
        state: &config::State,
    ) -> Vec<String> {
        let mut preferred: Vec<String> = Vec::new();
        if let Some(path) = state
            .artifact_path
            .as_deref()
            .filter(|p| !p.trim().is_empty())
        {
            let absolute = if is_absolute_path(path) {
                path.to_owned()
            } else {
                config::join(root, path)
            };
            if project.exists(&absolute).unwrap_or(false) || host::fs::stat(&absolute).is_ok() {
                preferred.push(absolute);
            }
        }

        let mut found: Vec<String> = Vec::new();
        for glob in [
            "**/target/*.war",
            "**/target/*.ear",
            "**/build/libs/*.war",
            "**/build/libs/*.ear",
            "**/*.war",
            "**/*.ear",
        ] {
            if let Ok(files) = project.find_files(glob, 50) {
                found.extend(files);
            }
        }
        let name = root
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("app");
        let mut probes: Vec<String> = vec![
            format!("target/{name}.war"),
            format!("target/{name}.ear"),
            format!("build/libs/{name}.war"),
            format!("build/libs/{name}.ear"),
            format!("out/artifacts/{name}.war"),
            format!("out/artifacts/{name}.ear"),
        ];
        for candidate in &state.artifact_candidates {
            probes.push(format!("target/{candidate}"));
            probes.push(format!("build/libs/{candidate}"));
            probes.push(format!("out/artifacts/{candidate}"));
            if let Ok(files) = project.find_files(&format!("**/{candidate}"), 5) {
                found.extend(files);
            }
        }
        for rel in probes {
            if project.exists(&rel).unwrap_or(false) {
                found.push(config::join(root, &rel));
            }
        }
        // Multi-module Maven projects often build the EAR/WAR under
        // `module/target`, and that folder is invisible to the project index.
        found.extend(maven::artifacts(project, root, &state.artifact_candidates));
        found.sort();
        found.dedup();

        let mut out = preferred;
        for path in found {
            if !out.contains(&path) {
                out.push(path);
            }
        }
        out.truncate(50);
        out
    }

    /// Deploy always reports what happened: commands invoked from a view do not
    /// surface their return value, so a notification is the only visible cue.
    fn deploy(&self, ctx: &Invocation, root: &str) -> Result<String, Error> {
        match self.deploy_inner(ctx, root) {
            Ok(text) => {
                notify(NotificationLevel::Info, "WildFly", &text);
                Ok(text)
            }
            Err(error) => {
                if !matches!(error, Error::Cancelled) {
                    notify(NotificationLevel::Error, "WildFly", &error.to_string());
                }
                Err(error)
            }
        }
    }

    fn deploy_inner(&self, ctx: &Invocation, root: &str) -> Result<String, Error> {
        let state = config::load(root);
        let paths = config::paths(root, &state.config)?;
        let project = ctx.project().ok_or(i18n::t("Open a project first"))?;
        let found = self.artifact_paths(&project, root, &state);
        if found.is_empty() {
            let hint = if state.artifact_candidates.is_empty() {
                String::new()
            } else {
                i18n::tf(
                    " IntelliJ artifacts: {names}.",
                    &[("names", &state.artifact_candidates.join(", "))],
                )
            };
            return Err(Error::Failed(format!(
                "{} {}",
                i18n::t(
                    "No .war/.ear found in the project. Build the application first (e.g. ./build.sh), then retry."
                ),
                hint
            )));
        }
        if !paths.external && host::fs::stat(&paths.deployments).is_err() {
            return Err(Error::Failed(i18n::t(
                "The WildFly deployment directory is missing. Install this project's WildFly version first (Install / Install local ZIP).",
            )));
        }
        // Never silently pick an artifact: real projects have several wars and
        // even an ear. With a single one, `autoDeploySingle` can skip the dialog.
        let skip_single = host::setting_bool("autoDeploySingle").unwrap_or(false);
        let chosen = if found.len() == 1 && skip_single {
            found[0].clone()
        } else {
            let items: Vec<_> = found
                .iter()
                .map(|path| {
                    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
                    let kind = if name.ends_with(".ear") { "EAR" } else { "WAR" };
                    let label = i18n::tf("{name} ({kind})", &[("name", name), ("kind", kind)]);
                    openidea_plugin::PickItem::new(path, &label).description(path)
                })
                .collect();
            host::pick(&i18n::t("WildFly: artifact to deploy"), &items)?.ok_or(Error::Cancelled)?
        };
        let name = chosen
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("app.war")
            .to_owned();
        if paths.external {
            copy_to_deployment(root, &paths, &chosen, &name)?;
        } else {
            let bytes = project.read_bytes(&chosen).map_err(|e| {
                Error::Failed(i18n::tf(
                    "Could not read {path}: {error}",
                    &[("path", &chosen), ("error", &e.to_string())],
                ))
            })?;
            host::fs::write_bytes(&config::join(&paths.deployments, &name), &bytes)?;
        }
        let mut state = config::load(root);
        state.artifact = Some(name.clone());
        state.artifact_path = Some(chosen.clone());
        // A fresh deployment of an entry that had been removed brings it back.
        state.hidden_deployments.retain(|hidden| *hidden != name);
        config::save(root, &state)?;
        refresh_all();
        Ok(i18n::tf(
            "{name} copied to the WildFly deployment scanner.",
            &[("name", &name)],
        ))
    }

    /// Removes one deployment the user no longer wants: undeploys it from a
    /// running server, deletes the artifact and its scanner markers, and hides
    /// the entry (old server.log lines would list it again otherwise).
    fn remove_deployment(&self, root: &str, artifact: &str) -> Result<String, Error> {
        // The name comes from a marker file or a log line: never let it
        // escape the deployments folder.
        let name = artifact
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(artifact)
            .trim()
            .to_owned();
        if name.is_empty() || name.starts_with('-') || name.contains(['\0', '"']) {
            return Err(Error::Invalid(i18n::tf(
                "invalid deployment name {name}",
                &[("name", artifact)],
            )));
        }
        let state = config::load(root);
        let paths = config::paths(root, &state.config)?;
        if !host::confirm(
            &i18n::tf("WildFly: remove {name}?", &[("name", &name)]),
            &i18n::t(
                "The deployment is undeployed (when the server is running), its file and marker files are deleted from the deployment scanner, and the entry is hidden from this view.",
            ),
        )? {
            return Err(Error::Cancelled);
        }
        let mut done: Vec<String> = Vec::new();
        let mut problems: Vec<String> = Vec::new();

        // 1. Undeploy from the running server (best effort: it may be stopped).
        match host::run_command(
            &Command::new("java").args(config::undeploy_args(&state.config, &paths, &name)),
            None,
            None,
        ) {
            Ok(out) if out.status == Some(0) => done.push(i18n::t("undeployed")),
            Ok(out) => problems.push(i18n::tf(
                "undeploy: {detail}",
                &[("detail", &first_line(&out.stderr))],
            )),
            Err(error) => problems.push(i18n::tf(
                "undeploy: {detail}",
                &[("detail", &error.to_string())],
            )),
        }

        // 2. Delete the artifact and every scanner marker next to it. Only
        // what exists: a ghost entry (an imported path that was never built)
        // needs no deletion, so no rm grant is required for it.
        let mut files: Vec<String> = Vec::new();
        for path in std::iter::once(config::join(&paths.deployments, &name)).chain(
            logs::MARKERS
                .iter()
                .map(|(suffix, _)| config::join(&paths.deployments, &format!("{name}{suffix}"))),
        ) {
            match host::fs::stat(&path) {
                Ok(_) => files.push(path),
                Err(Error::NotFound(_)) => {}
                // No read grant: let rm decide instead of skipping.
                Err(_) => files.push(path),
            }
        }
        if files.is_empty() {
            done.push(i18n::t("nothing to delete"));
        } else {
            let windows = config::is_windows(root);
            let mut args: Vec<String> = if windows {
                vec!["/c".into(), "del".into(), "/f".into(), "/q".into()]
            } else {
                vec!["-f".into(), "--".into()]
            };
            args.extend(files);
            match host::run_command(
                &Command::new(if windows { "cmd" } else { "rm" }).args(args),
                None,
                None,
            ) {
                Ok(out) if out.status == Some(0) => done.push(i18n::t("files deleted")),
                Ok(out) => problems.push(i18n::tf(
                    "delete: {detail}",
                    &[("detail", &first_line(&out.stderr))],
                )),
                Err(error) => problems.push(i18n::tf(
                    "delete: {detail}",
                    &[("detail", &error.to_string())],
                )),
            }
        }

        // 3. Hide it: an old log tail (or a marker that could not be deleted)
        // would bring the entry right back.
        let mut state = config::load(root);
        if !state
            .hidden_deployments
            .iter()
            .any(|hidden| hidden == &name)
        {
            state.hidden_deployments.push(name.clone());
        }
        config::save(root, &state)?;
        refresh_all();

        let mut summary = i18n::tf(
            "{name}: {done}.",
            &[
                ("name", &name),
                (
                    "done",
                    &if done.is_empty() {
                        i18n::t("hidden from the view")
                    } else {
                        format!("{}; {}", done.join(", "), i18n::t("hidden from the view"))
                    },
                ),
            ],
        );
        if !problems.is_empty() {
            summary = format!("{} {}", summary, problems.join(", "));
        }
        let level = if problems.is_empty() {
            NotificationLevel::Info
        } else {
            NotificationLevel::Warning
        };
        notify(level, "WildFly", &summary);
        Ok(summary)
    }

    fn open_tail(&self, root: &str, source: &str) -> Result<(), Error> {
        let state = config::load(root);
        let paths = config::paths(root, &state.config)?;
        let path = if source == "queries.log" {
            &paths.queries_log
        } else {
            &paths.server_log
        };
        let log = ProcessLog::new("tail", &["-F", "-n", "200", path]).toggle(
            "1000",
            &i18n::t("Last 1000 lines"),
            &["-n", "1000"],
        );
        let key = format!("wildfly-{}-{}", config::project_key(root), source);
        host::open_log_tab(
            &key,
            &i18n::tf("WildFly: {source}", &[("source", source)]),
            &log,
        )
    }

    fn query_source(&self, paths: &config::Paths) -> String {
        let preference = host::setting_string("hibernateSource").unwrap_or_else(|| "auto".into());
        match preference.as_str() {
            "server.log" => paths.server_log.clone(),
            "queries.log" => paths.queries_log.clone(),
            _ => match host::fs::stat(&paths.queries_log) {
                Ok(stat) if stat.size > 0 => paths.queries_log.clone(),
                _ => paths.server_log.clone(),
            },
        }
    }

    fn update_queries(&mut self, root: &str, paths: &config::Paths) -> Result<(), Error> {
        let path = self.query_source(paths);
        let full = logs::read_text(&path, tail_lines()).unwrap_or_default();
        // After the Hibernate tab was cleared, parse only what came after it.
        // The floor is dropped when the log rotated (it is past the new end).
        let floor = self
            .query_floor
            .get(root)
            .filter(|(source, offset, _)| *source == path && *offset <= full.len())
            .map(|(_, offset, _)| *offset);
        if floor.is_none() {
            self.query_floor.remove(root);
        }
        let (text, line_base) = match floor {
            Some(offset) => (&full[offset..], full[..offset].lines().count()),
            None => (full.as_str(), 0),
        };
        let mut parsed = queries::parse_queries(text);
        for query in &mut parsed {
            query.line += line_base;
        }
        self.parsed_queries = parsed.clone();
        let list: Vec<Value> = parsed
            .iter()
            .take(200)
            .map(|q| {
                json!({
                    "id": q.id,
                    "sql": clip(&q.sql, 4000),
                    "line": q.line,
                    "jpql": q.jpql,
                    "binds": q.binds.iter().map(|b| format!("[{}] {} = {}", b.index, b.type_hint, b.value)).collect::<Vec<_>>(),
                    "bound": clip(&queries::bind_query(q), 4000),
                })
            })
            .collect();
        post(&json!({ "op": "queries", "queries": list }))
    }

    fn query_action(&mut self, root: &str, mode: &str, id: usize) -> Result<String, Error> {
        let state = config::load(root);
        let paths = config::paths(root, &state.config)?;
        // Always re-read for this project: one plugin instance serves every
        // window, so a cached list could belong to another project.
        self.update_queries(root, &paths)?;
        let query = self
            .parsed_queries
            .get(id)
            .ok_or_else(|| Error::NotFound(i18n::tf("query {id}", &[("id", &id.to_string())])))?;
        let (sql, note) = match mode {
            "native" => {
                let native = queries::to_native(&query.sql);
                (native.sql, native.note)
            }
            _ => (
                queries::bind_query(query),
                i18n::t(
                    "Binding values substituted; check types before running against the database.",
                ),
            ),
        };
        let _ = host::copy_to_clipboard(&sql);
        post(
            &json!({ "op": if mode == "native" { "native" } else { "bound" }, "id": id, "sql": sql, "note": note }),
        )?;
        Ok(sql)
    }

    /// Interactive version of the query tools, from Find Action.
    fn interactive_query(&mut self, root: &str, mode: &str) -> Result<String, Error> {
        let state = config::load(root);
        let paths = config::paths(root, &state.config)?;
        self.update_queries(root, &paths)?;
        if self.parsed_queries.is_empty() {
            return Err(Error::Failed(i18n::t(
                "No Hibernate queries found in the logs. Enable org.hibernate.SQL logging.",
            )));
        }
        let items: Vec<_> = self
            .parsed_queries
            .iter()
            .map(|q| {
                let label = format!("#{} {}", q.id, first_line(&q.sql));
                let detail = i18n::tf(
                    "line {line} · {count} bind(s)",
                    &[
                        ("line", &q.line.to_string()),
                        ("count", &q.binds.len().to_string()),
                    ],
                );
                openidea_plugin::PickItem::new(&q.id.to_string(), &label).description(&detail)
            })
            .collect();
        let chosen =
            host::pick(&i18n::t("WildFly: Hibernate query"), &items)?.ok_or(Error::Cancelled)?;
        let id: usize = chosen.parse().unwrap_or(0);
        self.query_action(root, mode, id)
    }

    fn skip_to_end(&mut self, root: &str, source: &str, path: &str) {
        let size = host::fs::stat(path).map(|s| s.size as usize).unwrap_or(0);
        let line_no = logs::read_text(path, tail_lines())
            .map(|t| t.lines().count())
            .unwrap_or(0);
        self.cursors.insert(
            format!("{root}|{source}"),
            logs::Cursor {
                offset: size,
                line_no,
            },
        );
    }

    /// One live-log tick: read only what was appended, filter, and push it to
    /// the sandboxed page. This is the plugin-side equivalent of `tail -f`.
    fn poll_logs(&mut self, root: &str) -> Result<(), Error> {
        let state = config::load(root);
        let paths = config::paths(root, &state.config)?;
        let max = tail_lines();
        let mut queries_dirty = false;
        let filter = filter_for(self, root);
        let query_file = self.query_source(&paths);
        for (source, path) in [
            ("server.log", &paths.server_log),
            ("queries.log", &paths.queries_log),
        ] {
            let key = format!("{root}|{source}");
            let mut cursor = self.cursors.get(&key).copied().unwrap_or_default();
            let lines = logs::read_new(path, &mut cursor, max)?;
            self.cursors.insert(key, cursor);
            if lines.is_empty() {
                continue;
            }
            if *path == query_file {
                queries_dirty = true;
            }
            let filtered = logs::filter_lines(&lines, &filter);
            let payload: Vec<Value> = filtered.iter().map(line_json).collect();
            // Small batches keep each view message well below the 8 MiB cap.
            for batch in payload.chunks(100) {
                post(&json!({ "op": "lines", "source": source, "lines": batch }))?;
            }
        }
        post(&json!({ "op": "status", "text": self.status_text(root) }))?;
        if queries_dirty || self.parsed_queries.is_empty() {
            self.update_queries(root, &paths)?;
        }
        Ok(())
    }

    fn on_exit(&mut self, run_id: &str, status: Option<i32>, stopped: bool) {
        // Only this plugin's own runs: the window also reports Maven, shell and
        // other plugins' runs, and those must not set the WildFly status.
        let Some(root) = config::run_project(run_id) else {
            return;
        };
        let next = if stopped || status == Some(0) {
            config::Status::Stopped
        } else {
            let code = status
                .map(|code| code.to_string())
                .unwrap_or_else(|| "?".to_owned());
            config::Status::Error(i18n::tf(
                "process exited with status {status}",
                &[("status", &code)],
            ))
        };
        let mut state = config::load(&root);
        state.status = next;
        state.boot_warning = None;
        let _ = config::save(&root, &state);
        self.update_status_item(Some(&state));
        refresh_all();
    }

    /// Promotes `Starting` -> `Running` as soon as `server.log` reports a boot,
    /// clean (`WFLYSRV0025`) or with errors (`WFLYSRV0026`). Idempotent and
    /// side-effect-light: it never refreshes views (it is called from renders).
    fn sync_boot_status(&self, root: &str) {
        let state = config::load(root);
        if state.status != config::Status::Starting {
            return;
        }
        let text = match config::paths(root, &state.config) {
            Ok(paths) => logs::read_text(&paths.server_log, 400).unwrap_or_default(),
            Err(_) => String::new(),
        };
        let Some(warning) = boot_outcome(&text) else {
            return;
        };
        let changed = state.boot_warning.as_deref() != warning.as_deref();
        let mut next = config::load(root);
        next.status = config::Status::Running;
        next.boot_warning = warning;
        if config::save(root, &next).is_err() {
            return;
        }
        if changed {
            if let Some(warning) = &next.boot_warning {
                notify(NotificationLevel::Warning, "WildFly", warning);
            }
        }
    }

    fn refresh_status(&mut self, ctx: &Invocation) -> Result<(), Error> {
        let Ok(root) = root_of(ctx) else {
            self.update_status_item(None);
            return Ok(());
        };
        self.sync_boot_status(&root);
        let state = config::load(&root);
        self.update_status_item(Some(&state));
        refresh_all();
        Ok(())
    }

    fn command(
        &mut self,
        id: &str,
        ctx: &Invocation,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        match id {
            "overview" => {
                host::reveal_view(OVERVIEW)?;
                self.offer_idea_import(ctx);
                Ok(None)
            }
            "import-idea" => {
                let root = root_of(ctx)?;
                let project = ctx.project().ok_or(i18n::t("Open a project first"))?;
                Ok(Some(self.import_idea(&project, &root)?))
            }
            "choose-profile" => {
                let root = root_of(ctx)?;
                Ok(Some(self.choose_profile(&root)?))
            }
            "export-idea" => {
                let root = root_of(ctx)?;
                let project = ctx.project().ok_or(i18n::t("Open a project first"))?;
                Ok(Some(self.export_idea(&project, &root)?))
            }
            "choose-server-config" => {
                let root = root_of(ctx)?;
                Ok(Some(self.choose_server_config(&root)?))
            }
            "open-server-config" => {
                let root = root_of(ctx)?;
                let project = ctx.project().ok_or(i18n::t("Open a project first"))?;
                Ok(Some(self.open_server_config(&project, &root)?))
            }
            "logs" => {
                host::reveal_view(LOGS)?;
                Ok(None)
            }
            "errors" => {
                host::reveal_view(ERRORS)?;
                Ok(None)
            }
            "configure" => {
                host::reveal_view(CONFIG)?;
                Ok(None)
            }
            "refresh" => {
                self.refresh_status(ctx)?;
                refresh_all();
                Ok(None)
            }
            "run" | "debug" => {
                let root = root_of(ctx)?;
                let run_id = self.launch(ctx, &root, id == "debug")?;
                Ok(Some(i18n::tf(
                    "WildFly started ({run_id}).",
                    &[("run_id", &run_id)],
                )))
            }
            "stop" => {
                let root = root_of(ctx)?;
                Ok(Some(self.stop_server(ctx, &root)?))
            }
            "status" => {
                let root = root_of(ctx)?;
                let text = self.status_text(&root);
                notify(NotificationLevel::Info, "WildFly", &text);
                Ok(Some(text))
            }
            "versions" => {
                let root = root_of(ctx)?;
                self.catalog = versions::list_versions();
                let mut state = config::load(&root);
                let items: Vec<_> = self
                    .catalog()
                    .into_iter()
                    .map(|v| {
                        let selected = v == state.config.version;
                        let label = if selected {
                            i18n::tf("{v} (current)", &[("v", &v)])
                        } else {
                            v.clone()
                        };
                        let description = if selected {
                            i18n::t("version of this project")
                        } else {
                            String::new()
                        };
                        openidea_plugin::PickItem::new(&v, &label).description(&description)
                    })
                    .collect();
                let chosen = if let Some(version) = arg {
                    version.to_owned()
                } else {
                    host::pick(&i18n::t("WildFly: project version"), &items)?
                        .ok_or(Error::Cancelled)?
                };
                state.config.version = chosen.clone();
                config::save(&root, &state)?;
                refresh_all();
                Ok(Some(i18n::tf(
                    "Project version: {chosen}",
                    &[("chosen", &chosen)],
                )))
            }
            "install-local" => {
                let root = root_of(ctx)?;
                Ok(Some(self.install_local(&root)?))
            }
            "install" => {
                let root = root_of(ctx)?;
                let state = config::load(&root);
                let paths = config::paths(&root, &state.config)?;
                let task = host::begin_task(
                    &i18n::tf(
                        "WildFly: installing {version}",
                        &[("version", &state.config.version)],
                    ),
                    true,
                );
                versions::install(&root, &state.config.version, &paths, &task)?;
                notify(
                    NotificationLevel::Info,
                    "WildFly",
                    &i18n::tf(
                        "WildFly {version} installed in {path}",
                        &[("version", &state.config.version), ("path", &paths.home)],
                    ),
                );
                refresh_all();
                Ok(Some(paths.home))
            }
            "deploy" => {
                let root = root_of(ctx)?;
                Ok(Some(self.deploy(ctx, &root)?))
            }
            "configure-logging" => {
                let root = root_of(ctx)?;
                let server = config::load(&root).config;
                let paths = config::paths(&root, &server)?;
                versions::enable_queries_log(&paths, &server)?;
                Ok(Some(i18n::tf(
                    "OPENIDEA_QUERIES handler and Hibernate loggers configured in {name}.",
                    &[("name", &server.server_config)],
                )))
            }
            "tail-server" | "tail-queries" => {
                let root = root_of(ctx)?;
                let source = if id == "tail-queries" {
                    "queries.log"
                } else {
                    "server.log"
                };
                self.open_tail(&root, source)?;
                Ok(None)
            }
            "queries" | "bind-query" | "native-query" => {
                let root = root_of(ctx)?;
                let mode = match id {
                    "native-query" => "native",
                    _ => "bind",
                };
                let sql = match arg.and_then(|a| a.parse::<usize>().ok()) {
                    Some(id) => self.query_action(&root, mode, id)?,
                    None => self.interactive_query(&root, mode)?,
                };
                Ok(Some(sql))
            }
            _ => Err(Error::NotFound(i18n::tf("command {id}", &[("id", &id)]))),
        }
    }
}

impl Plugin for WildFly {
    fn activate(&mut self, _ctx: &openidea_plugin::Context) -> Result<(), Error> {
        let _ = host::set_console_rules(&[
            ConsoleRule::new(r"\bERROR\b")
                .ignore_case()
                .foreground("red")
                .style("bold")
                .whole_line(),
            ConsoleRule::new(r"\bFATAL\b")
                .ignore_case()
                .foreground("red")
                .style("bold")
                .whole_line(),
            ConsoleRule::new(r"\bWARN(?:ING)?\b")
                .ignore_case()
                .foreground("yellow")
                .whole_line(),
            ConsoleRule::new(r"WFLY\w+\d+")
                .foreground("bright-blue")
                .style("bold"),
        ]);
        for kind in [
            EventKind::RunExited,
            EventKind::TerminalExited,
            EventKind::FileSaved,
            EventKind::FilesChanged,
            EventKind::Scheduled,
        ] {
            let _ = host::subscribe(kind);
        }
        self.update_status_item(None);
        Ok(())
    }

    fn run_command(
        &mut self,
        id: &str,
        ctx: &Invocation,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        self.command(id, ctx, arg)
    }

    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        for event in events {
            if let Some(exit) = event.run_exited() {
                self.on_exit(&exit.id, exit.status, exit.killed);
            } else if let Some(exit) = event.terminal_exited() {
                self.on_exit(&exit.id, exit.status, exit.closed);
            } else if let Event::FileSaved(path) = event {
                self.sync_profile_mirror(path, ctx);
            } else if matches!(event, Event::Scheduled) {
                let _ = self.refresh_status(ctx);
            } else if matches!(event, Event::FilesChanged(_)) {
                refresh_all();
            }
        }
    }
}

impl LaunchConfigurations for WildFly {
    fn launch_configurations(&mut self, root: &str) -> Vec<PluginLaunchConfiguration> {
        let state = config::load(root);
        let windows = config::is_windows(root);
        let configuration = |id: &str,
                             name: String,
                             config: &config::Config,
                             paths: &config::Paths,
                             debug: bool|
         -> Option<PluginLaunchConfiguration> {
            if !versions::available(paths) {
                return None;
            }
            Some(PluginLaunchConfiguration {
                config: PluginRunConfiguration {
                    id: id.into(),
                    name,
                    program: "java".into(),
                    args: config::java_args(config, paths, debug, windows),
                    cwd: None,
                    test: false,
                    framework: None,
                },
                env: env_pairs(config),
                debugger: debug.then(|| Debugger::Launch {
                    language: "java".into(),
                }),
            })
        };
        let mut out = Vec::new();
        if let Ok(paths) = config::paths(root, &state.config) {
            out.extend(configuration(
                RUN_CONFIG,
                format!("WildFly {} (Run)", state.config.version),
                &state.config,
                &paths,
                false,
            ));
            out.extend(configuration(
                DEBUG_CONFIG,
                format!("WildFly {} (Debug)", state.config.version),
                &state.config,
                &paths,
                true,
            ));
        }
        // Expose every imported configuration in the IDE's Run picker, so the
        // user can start either one without changing the active profile first.
        for (name, profile) in &state.profiles {
            if state.active_profile.as_deref() == Some(name.as_str()) {
                continue;
            }
            let Ok(paths) = config::paths(root, &profile.config) else {
                continue;
            };
            let slug: String = name
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect();
            out.extend(configuration(
                &format!("wildfly-profile-{slug}-run"),
                format!("{name} (Run)"),
                &profile.config,
                &paths,
                false,
            ));
            out.extend(configuration(
                &format!("wildfly-profile-{slug}-debug"),
                format!("{name} (Debug)"),
                &profile.config,
                &paths,
                true,
            ));
        }
        out
    }
}

impl Views for WildFly {
    fn render(
        &mut self,
        view: &str,
        _viewport: Option<Viewport>,
        ctx: &Invocation,
    ) -> Result<View, Error> {
        match view {
            OVERVIEW => self.render_overview(ctx),
            LOGS => self.render_logs(ctx),
            ERRORS => self.render_errors(ctx),
            CONFIG => self.render_config(ctx),
            VERSIONS => self.render_versions(ctx),
            _ => Err(Error::NotFound(view.into())),
        }
    }

    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        match view {
            LOGS => self.handle_logs(event, ctx),
            CONFIG => self.handle_config(event, ctx),
            VERSIONS => self.handle_versions(event, ctx),
            ERRORS => self.handle_errors(event, ctx),
            OVERVIEW => {
                let root = root_of(ctx)?;
                match event {
                    // `reveal_view` does not reliably select a grouped tab.
                    // Showing the form inline guarantees the button does
                    // something visible; the command still reveals the tab
                    // when invoked from Find Action / Tools.
                    ViewEvent::Button(id) if id == "configure" => {
                        self.show_config = true;
                        host::refresh_view(OVERVIEW);
                    }
                    ViewEvent::Button(id) if id == "back" => {
                        self.show_config = false;
                        host::refresh_view(OVERVIEW);
                    }
                    ViewEvent::Button(id) if self.show_config && id == "reset" => {
                        reset_config(&root)?;
                        host::refresh_view(OVERVIEW);
                    }
                    ViewEvent::Button(id) => self.view_command(&id, ctx, OVERVIEW),
                    ViewEvent::Field(key, value) if self.show_config => {
                        apply_config_field(&root, &key, &value)?;
                        refresh_all();
                    }
                    ViewEvent::Activate(key) if key == "deploy" || key == "deploy:action" => {
                        self.view_command("deploy", ctx, OVERVIEW)
                    }
                    ViewEvent::Activate(key) | ViewEvent::Select(key)
                        if key == "deploy:show-hidden" =>
                    {
                        let mut state = config::load(&root);
                        state.hidden_deployments.clear();
                        config::save(&root, &state)?;
                        refresh_all();
                    }
                    // Single or double click on a deployment row: remove it
                    // (the confirmation dialog is the safeguard).
                    ViewEvent::Activate(key) | ViewEvent::Select(key)
                        if key.starts_with("deploy:") && key != "deploy:action" =>
                    {
                        if let Err(error) = self.remove_deployment(&root, &key["deploy:".len()..])
                            && !matches!(error, Error::Cancelled)
                        {
                            notify(NotificationLevel::Error, "WildFly", &error.to_string());
                        }
                    }
                    ViewEvent::Select(key) if key == "deploy:action" => {
                        self.view_command("deploy", ctx, OVERVIEW)
                    }
                    _ => {}
                }
                Ok(())
            }
            _ => Err(Error::NotFound(view.into())),
        }
    }
}

impl WildFly {
    fn render_overview(&mut self, ctx: &Invocation) -> Result<View, Error> {
        let Ok(root) = root_of(ctx) else {
            return Ok(View::message(&i18n::t("Open a project to manage WildFly.")));
        };
        let state = config::load(&root);
        let paths = config::paths(&root, &state.config)?;
        if self.show_config {
            let fields = self.config_fields(&root, &state.config)?;
            return Ok(View::new(Body::Form(fields))
                .button(Button::new("back", &i18n::t("Back to overview")).icon("back"))
                .button(Button::new("reset", &i18n::t("Restore defaults")).icon("refresh"))
                .button(
                    Button::new("open-server-config", &i18n::t("Open profile in editor"))
                        .icon("edit"),
                )
                .status(&i18n::t(
                    "Configuration is also available in its own tab. Changes are saved per project.",
                )));
        }
        let installed = versions::available(&paths);
        let lines = self.server_lines(&root).unwrap_or_default();
        let error_count = logs::errors(&lines).len();
        let deploys: Vec<logs::DeployState> = logs::deploy_states(&paths, &lines)
            .into_iter()
            .filter(|deploy| !state.hidden_deployments.contains(&deploy.artifact))
            .collect();
        let query_count = self.parsed_queries.len();
        // Explain *why* it is not installed instead of a bare label: the ZIP
        // may be cached while the extraction never happened.
        let version_detail = if installed {
            i18n::t("installed")
        } else {
            let missing = versions::installation_problem(&paths).unwrap_or_default();
            let hint = if missing.is_empty() {
                String::new()
            } else {
                i18n::tf(" (missing {missing})", &[("missing", &missing)])
            };
            let cached = if versions::zip_cached(&paths) {
                i18n::t(" — ZIP cached, extraction missing: run Install again")
            } else {
                String::new()
            };
            format!("{}{}{}", i18n::t("not installed"), hint, cached)
        };

        let mut items = vec![
            TreeItem::new(
                "server",
                &i18n::tf(
                    "Server — {status}",
                    &[("status", &i18n::t(state.status.label()))],
                ),
            )
            .icon("server")
            .detail(&format!("WildFly {}", state.config.version))
            .expandable(true),
            TreeItem::new(
                "version",
                &i18n::tf("Version: {version}", &[("version", &state.config.version)]),
            )
            .parent("server")
            .detail(&version_detail),
            TreeItem::new(
                "ports",
                &i18n::tf(
                    "Ports: HTTP {http} · mgmt {mgmt} · offset {offset} · JDWP {jdwp}",
                    &[
                        ("http", &state.config.http_port.to_string()),
                        ("mgmt", &state.config.management_port.to_string()),
                        ("offset", &state.config.port_offset.to_string()),
                        ("jdwp", &state.config.debug_port.to_string()),
                    ],
                ),
            )
            .parent("server"),
            TreeItem::new(
                "jvm",
                &i18n::tf(
                    "JVM: -Xms{xms} -Xmx{xmx} · GC {gc} · {opts}",
                    &[
                        ("xms", &state.config.xms),
                        ("xmx", &state.config.xmx),
                        ("gc", &state.config.gc),
                        ("opts", &state.config.java_opts),
                    ],
                ),
            )
            .parent("server"),
            TreeItem::new(
                "home",
                &i18n::tf("Directory: {path}", &[("path", &paths.home)]),
            )
            .parent("server"),
            TreeItem::new(
                "profile",
                &i18n::tf(
                    "Server profile: {name}",
                    &[("name", &state.config.server_config)],
                ),
            )
            .parent("server"),
            TreeItem::new(
                "deploy",
                &i18n::tf(
                    "Deploy — {count} artifact(s)",
                    &[("count", &deploys.len().to_string())],
                ),
            )
            .icon("package")
            .detail(&i18n::t("double-click 'Deploy artifact…' below"))
            .expandable(true),
        ];
        if !state.profiles.is_empty() {
            let active = state.active_profile.clone().unwrap_or_default();
            items.push(
                TreeItem::new(
                    "profiles",
                    &i18n::tf(
                        "Configurations — {count} imported (active: {active})",
                        &[
                            ("count", &state.profiles.len().to_string()),
                            ("active", &active),
                        ],
                    ),
                )
                .icon("folder")
                .detail(&i18n::t(
                    "switch at any time with 'Choose configuration' below",
                ))
                .expandable(true),
            );
            for (name, profile) in &state.profiles {
                let label = if *name == active {
                    i18n::tf("{name} (active)", &[("name", name)])
                } else {
                    name.clone()
                };
                items.push(
                    TreeItem::new(&format!("profile:{name}"), &label)
                        .parent("profiles")
                        .detail(&i18n::tf(
                            "{source} · {profile}",
                            &[
                                ("source", &profile.source),
                                ("profile", &profile.config.server_config),
                            ],
                        )),
                );
            }
        }
        if !state.config.env.is_empty() {
            items.push(
                TreeItem::new(
                    "environment",
                    &i18n::tf(
                        "Environment — {count} variable(s)",
                        &[("count", &state.config.env.len().to_string())],
                    ),
                )
                .icon("terminal")
                .detail(&i18n::t("edit NAME=VALUE lines in Configuration"))
                .expandable(true),
            );
            for name in state.config.env.keys() {
                items.push(TreeItem::new(&format!("env:{name}"), name).parent("environment"));
            }
        }
        if !state.config.before_launch.is_empty() {
            items.push(
                TreeItem::new(
                    "before-launch",
                    &i18n::tf(
                        "Before launch — {count} step(s)",
                        &[("count", &state.config.before_launch.len().to_string())],
                    ),
                )
                .icon("run")
                .detail(&i18n::t("Maven tasks run before WildFly Run/Debug"))
                .expandable(true),
            );
            for (index, step) in state.config.before_launch.iter().enumerate() {
                let file = step
                    .file
                    .rsplit(['/', '\\'])
                    .next()
                    .filter(|name| !name.is_empty())
                    .unwrap_or("Maven");
                let label = if step.enabled {
                    i18n::tf(
                        "{index}. {file}",
                        &[("index", &(index + 1).to_string()), ("file", file)],
                    )
                } else {
                    i18n::tf(
                        "{index}. {file} (disabled)",
                        &[("index", &(index + 1).to_string()), ("file", file)],
                    )
                };
                items.push(
                    TreeItem::new(&format!("before-launch:{index}"), &label)
                        .parent("before-launch")
                        .detail(&clip(&step.goals, 180)),
                );
            }
        }
        // Always give the node a real child: an expandable tree item with no
        // children is rendered by the IDE as a perpetual "Loading..." row.
        items.push(
            TreeItem::new("deploy:action", &i18n::t("Deploy artifact…"))
                .parent("deploy")
                .icon("upload")
                .detail(&i18n::t("or use Tools › WildFly: Deploy artifact")),
        );
        for deploy in deploys {
            items.push(
                TreeItem::new(
                    &format!("deploy:{}", deploy.artifact),
                    &format!("{} — {}", deploy.artifact, deploy.state),
                )
                .parent("deploy")
                .detail(&deploy.detail),
            );
        }
        if !state.hidden_deployments.is_empty() {
            items.push(
                TreeItem::new(
                    "deploy:show-hidden",
                    &i18n::tf(
                        "Show {count} hidden deployment(s)",
                        &[("count", &state.hidden_deployments.len().to_string())],
                    ),
                )
                .parent("deploy")
                .icon("refresh")
                .detail(&i18n::t("removed entries; activate to show them again")),
            );
        }
        if let Some(warning) = &state.boot_warning {
            items.push(
                TreeItem::new("boot-warning", &clip(warning, 180))
                    .icon("warning")
                    .detail(&i18n::t(
                        "the server is running; these services failed at boot",
                    )),
            );
        }
        items.push(
            TreeItem::new(
                "errors",
                &i18n::tf(
                    "Errors in server.log — {count}",
                    &[("count", &error_count.to_string())],
                ),
            )
            .icon("error")
            .detail(&i18n::t("click 'Errors' to navigate")),
        );
        items.push(
            TreeItem::new(
                "queries",
                &i18n::tf(
                    "Hibernate queries captured — {count}",
                    &[("count", &query_count.to_string())],
                ),
            )
            .icon("database"),
        );

        let mut view = View::new(Body::Tree(items));
        // Buttons with no icon render as text: keep the two most important
        // commands (Deploy / local install) labelled so they are discoverable.
        // Run/Debug are disabled while the server is up (or coming up/down) and
        // Stop while it is not, so the toolbar matches the server's state.
        let active = matches!(
            &state.status,
            config::Status::Starting | config::Status::Running | config::Status::Stopping
        );
        let running = matches!(
            &state.status,
            config::Status::Starting | config::Status::Running
        );
        for (id, label, icon, enabled) in [
            ("run", "Run", Some("run"), !active),
            ("debug", "Debug", Some("debug"), !active),
            ("stop", "Stop", Some("stop"), running),
            ("install", "Install", Some("download"), true),
            ("deploy", "Deploy", None, true),
            ("refresh", "Refresh", Some("refresh"), true),
            ("configure", "Configure", Some("settings"), true),
            ("import-idea", "Import .idea", Some("folder"), true),
            ("export-idea", "Export .idea", Some("upload"), true),
            (
                "choose-profile",
                "Choose configuration",
                Some("folder"),
                true,
            ),
            ("choose-server-config", "Server profile", Some("file"), true),
        ] {
            let mut button = Button::new(id, &i18n::t(label)).enabled(enabled);
            if let Some(icon) = icon {
                button = button.icon(icon);
            }
            view = view.button(button);
        }
        Ok(view.status(&self.status_text(&root)))
    }

    fn render_logs(&mut self, ctx: &Invocation) -> Result<View, Error> {
        let status = match root_of(ctx) {
            Ok(root) => self.status_text(&root),
            Err(_) => i18n::t("Open a project to watch the logs."),
        };
        let filter = filter_for(self, &root_of(ctx).unwrap_or_default());
        let start = json!({
            "pollMs": poll_ms(),
            "tailLines": tail_lines(),
            "filter": {
                "text": filter.text,
                "term": filter.term,
                "level": filter.level,
                "caseSensitive": filter.case_sensitive,
            },
            "status": status,
            "i18n": if i18n::portuguese() {
                serde_json::from_str::<Value>(i18n::catalog_json()).unwrap_or_else(|_| json!({}))
            } else {
                json!({})
            },
        })
        .to_string()
        .replace('<', "\\u003c");
        Ok(View::new(Body::Html(PAGE.replacen(
            r#""__START__""#,
            &start,
            1,
        ))))
    }

    fn render_errors(&mut self, ctx: &Invocation) -> Result<View, Error> {
        let Ok(root) = root_of(ctx) else {
            return Ok(View::message(&i18n::t(
                "Open a project to see server.log errors.",
            )));
        };
        let errors = self.error_lines(&root).unwrap_or_default();
        let items: Vec<ListItem> = errors
            .iter()
            .rev()
            .take(300)
            .map(|line| {
                let label = if line.code.is_empty() {
                    first_line(&line.message)
                } else {
                    format!("[{}] {}", line.code, first_line(&line.message))
                };
                // A ListItem renders label and detail on the same row: a long
                // wrapping label plus a three-part detail overlap each other.
                // Keep both to a single short line.
                let label = clip(&label.replace(['\n', '\t'], " "), 100);
                ListItem::new(&line.no.to_string(), &label)
                    .icon("error")
                    .detail(&i18n::tf(
                        "line {line} · {time}",
                        &[
                            ("line", &line.no.to_string()),
                            ("time", &short_time(&line.timestamp)),
                        ],
                    ))
            })
            .collect();
        if items.is_empty() {
            return Ok(View::message(&i18n::t("No ERROR found in server.log.")));
        }
        let count = items.len();
        Ok(View::new(Body::List(items))
            .button(Button::new("refresh", &i18n::t("Refresh")).icon("refresh"))
            .status(&i18n::tf(
                "{count} error(s) — click to open server.log at the line",
                &[("count", &count.to_string())],
            )))
    }

    fn config_fields(&self, root: &str, config: &config::Config) -> Result<Vec<Field>, Error> {
        let choices: Vec<String> = self.catalog();
        let gc_choices = vec!["default", "g1", "zgc", "parallel", "serial", "shenandoah"]
            .into_iter()
            .map(String::from)
            .collect();
        let paths = config::paths(root, config)?;
        let profile_choices = config::available_server_configs(&paths, &config.server_config);
        let state = config::load(root);
        let mut fields = Vec::new();
        if !state.profiles.is_empty() {
            let names: Vec<String> = state.profiles.keys().cloned().collect();
            fields.push(Field::new(
                "profile",
                &i18n::t("Configuration (imported from IntelliJ)"),
                FieldValue::Choice(names, state.active_profile.clone().unwrap_or_default()),
            ));
        }
        fields.extend([
            Field::new(
                "version",
                &i18n::t("WildFly version"),
                FieldValue::Choice(choices, config.version.clone()),
            ),
            Field::new(
                "httpPort",
                &i18n::t("HTTP port"),
                FieldValue::Text(config.http_port.to_string()),
            ),
            Field::new(
                "managementPort",
                &i18n::t("Management port"),
                FieldValue::Text(config.management_port.to_string()),
            ),
            Field::new(
                "debugPort",
                &i18n::t("JDWP port (Debug)"),
                FieldValue::Text(config.debug_port.to_string()),
            ),
            Field::new(
                "portOffset",
                &i18n::t("Port offset (project isolation)"),
                FieldValue::Text(config.port_offset.to_string()),
            ),
            Field::new(
                "bindAddress",
                &i18n::t("Bind address"),
                FieldValue::Text(config.bind_address.clone()),
            ),
            Field::new(
                "xms",
                &i18n::t("Initial memory (-Xms)"),
                FieldValue::Text(config.xms.clone()),
            ),
            Field::new(
                "xmx",
                &i18n::t("Maximum memory (-Xmx)"),
                FieldValue::Text(config.xmx.clone()),
            ),
            Field::new(
                "gc",
                &i18n::t("Garbage Collector"),
                FieldValue::Choice(gc_choices, config.gc.clone()),
            ),
            Field::new(
                "javaOpts",
                &i18n::t("Other JVM options"),
                FieldValue::Multiline(config.java_opts.clone()),
            ),
            Field::new(
                "serverArgs",
                &i18n::t("Server arguments"),
                FieldValue::Text(config.server_args.clone()),
            ),
            Field::new(
                "serverConfig",
                &i18n::t("Server profile (standalone*.xml)"),
                FieldValue::Choice(profile_choices, config.server_config.clone()),
            ),
            Field::new(
                "home",
                &i18n::t("Existing WildFly installation (empty = plugin-managed)"),
                FieldValue::Text(config.home.clone()),
            ),
            Field::new(
                "env",
                &i18n::t("Environment variables (one NAME=VALUE per line)"),
                FieldValue::Multiline(config::env_text(&config.env)),
            ),
        ]);
        Ok(fields)
    }

    fn render_config(&mut self, ctx: &Invocation) -> Result<View, Error> {
        let Ok(root) = root_of(ctx) else {
            return Ok(View::message(&i18n::t(
                "Open a project to configure WildFly.",
            )));
        };
        let config = config::load(&root).config;
        let fields = self.config_fields(&root, &config)?;
        Ok(View::new(Body::Form(fields))
            .button(Button::new("reset", &i18n::t("Restore defaults")).icon("refresh"))
            .button(
                Button::new("choose-profile", &i18n::t("Choose configuration")).icon("folder"),
            )
            .button(
                Button::new(
                    "open-server-config",
                    &i18n::tf("Open {name} in editor", &[("name", &config.server_config)]),
                )
                .icon("edit"),
            )
            .status(&i18n::t(
                "Environment variables accept one NAME=VALUE per line. Changes are saved per project and applied on the next Run/Debug.",
            )))
    }

    fn render_versions(&mut self, ctx: &Invocation) -> Result<View, Error> {
        let root = root_of(ctx).unwrap_or_default();
        let selected = config::load(&root).config.version;
        let catalog = self.catalog();
        let mut items: Vec<ListItem> = catalog
            .iter()
            .map(|version| {
                let mut fake = config::Config::for_root(&root);
                fake.version = version.clone();
                let installed =
                    config::paths(&root, &fake).is_ok_and(|paths| versions::installed(&paths));
                let label = if *version == selected {
                    format!("{version}  ●")
                } else {
                    version.clone()
                };
                let detail = if installed {
                    i18n::t("installed in this project")
                } else {
                    i18n::t("available for download")
                };
                ListItem::new(version, &label)
                    .icon(if installed { "check" } else { "download" })
                    .detail(&detail)
            })
            .collect();
        // Local ZIPs are first-class entries here: selecting one points the
        // project at it, so Install never downloads again.
        for zip in versions::cached_zips() {
            let version = versions::version_from_zip(&zip)
                .unwrap_or_else(|| zip.rsplit(['/', '\\']).next().unwrap_or(&zip).to_owned());
            let label = i18n::tf("{version} (local ZIP)", &[("version", &version)]);
            items.push(
                ListItem::new(&format!("local:{zip}"), &label)
                    .icon("archive")
                    .detail(&i18n::tf("no download — {zip}", &[("zip", &zip)])),
            );
        }
        Ok(View::new(Body::List(items))
            .button(Button::new("refresh", &i18n::t("Refresh catalog")).icon("refresh"))
            .button(Button::new("install", &i18n::t("Install selected version")).icon("download"))
            .button(Button::new("install-local", &i18n::t("Install local ZIP")))
            .status(&i18n::t(
                "Select a version for this project; local ZIP entries skip the download.",
            )))
    }

    fn handle_config(&mut self, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        let root = root_of(ctx)?;
        match event {
            ViewEvent::Button(id) if id == "reset" => reset_config(&root)?,
            ViewEvent::Button(id) if id == "choose-profile" => {
                let _ = self.choose_profile(&root)?;
                return Ok(());
            }
            ViewEvent::Button(id) if id == "open-server-config" => {
                let project = ctx.project().ok_or(i18n::t("Open a project first"))?;
                let _ = self.open_server_config(&project, &root)?;
                return Ok(());
            }
            ViewEvent::Field(key, value) => apply_config_field(&root, &key, &value)?,
            _ => {}
        }
        refresh_all();
        Ok(())
    }

    fn handle_versions(&mut self, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        let root = root_of(ctx)?;
        match event {
            ViewEvent::Select(key) | ViewEvent::Activate(key) => {
                let mut state = config::load(&root);
                if let Some(zip) = key.strip_prefix("local:") {
                    // A local ZIP both selects its version and becomes the
                    // source for Install (no download).
                    if let Some(version) = versions::version_from_zip(zip) {
                        state.config.version = version;
                    }
                    state.local_zip = Some(zip.to_owned());
                } else if arg_is_version(&key) {
                    state.config.version = key;
                    state.local_zip = None;
                } else {
                    return Ok(());
                }
                config::save(&root, &state)?;
                refresh_all();
            }
            ViewEvent::Button(id) if id == "refresh" => {
                self.catalog = versions::list_versions();
                refresh_all();
            }
            ViewEvent::Button(id) if id == "install" || id == "install-local" => {
                self.view_command(&id, ctx, VERSIONS);
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_errors(&mut self, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        match event {
            ViewEvent::Button(_) => refresh_all(),
            ViewEvent::Activate(key) | ViewEvent::Select(key) => {
                let line: usize = key.parse().unwrap_or(0);
                if line > 0 {
                    let root = root_of(ctx)?;
                    let paths = config::paths(&root, &config::load(&root).config)?;
                    host::open_location(&paths.server_log, line.saturating_sub(1) as u32, 0)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_logs(&mut self, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        let ViewEvent::Message(text) = event else {
            return Ok(());
        };
        let Ok(message) = serde_json::from_str::<Value>(&text) else {
            return Ok(());
        };
        let root = match root_of(ctx) {
            Ok(root) => root,
            Err(_) => {
                return post(&json!({
                    "op": "error",
                    "error": i18n::t("Open a project to watch the logs."),
                }));
            }
        };
        let op = message["op"].as_str().unwrap_or_default();
        let paths = config::paths(&root, &config::load(&root).config)?;
        match op {
            "filter" => {
                self.filters
                    .insert(root.clone(), filter_from_value(&message["filter"]));
                self.cursors
                    .retain(|key, _| !key.starts_with(&format!("{root}|")));
                post(&json!({ "op": "reset" }))?;
                self.poll_logs(&root)?;
            }
            "poll" => self.poll_logs(&root)?,
            "clear" => {
                // Only the selected tab: server.log, queries.log or the
                // Hibernate list. The others keep their contents.
                match message["source"].as_str().unwrap_or("server") {
                    "queries" => {
                        let path = self.query_source(&paths);
                        let offset = host::fs::stat(&path).map(|s| s.size as usize).unwrap_or(0);
                        let line_no = logs::read_text(&path, tail_lines())
                            .map(|t| t.lines().count())
                            .unwrap_or(0);
                        self.query_floor
                            .insert(root.clone(), (path, offset, line_no));
                        self.parsed_queries.clear();
                        post(&json!({ "op": "cleared", "source": "queries" }))?;
                    }
                    "queries-log" => {
                        self.skip_to_end(&root, "queries.log", &paths.queries_log);
                        post(&json!({ "op": "cleared", "source": "queries.log" }))?;
                    }
                    _ => {
                        self.skip_to_end(&root, "server.log", &paths.server_log);
                        post(&json!({ "op": "cleared", "source": "server.log" }))?;
                    }
                }
            }
            "tail" => {
                let source = message["source"].as_str().unwrap_or("server.log");
                if let Err(error) = self.open_tail(&root, source) {
                    post(&json!({ "op": "error", "error": error.to_string() }))?;
                }
            }
            "bind" | "native" => {
                let id = message["id"].as_u64().unwrap_or(0) as usize;
                if let Err(error) = self.query_action(&root, op, id) {
                    post(&json!({ "op": "error", "error": error.to_string() }))?;
                }
            }
            "refresh" => {
                self.update_queries(&root, &paths)?;
                post(&json!({ "op": "status", "text": self.status_text(&root) }))?;
            }
            _ => {}
        }
        Ok(())
    }
}

fn arg_is_version(version: &str) -> bool {
    version.ends_with(".Final") || versions::CATALOG.iter().any(|v| *v == version)
}

fn filter_from_value(value: &Value) -> logs::Filter {
    logs::Filter {
        text: value["text"].as_str().unwrap_or_default().to_owned(),
        term: value["term"].as_str().unwrap_or_default().to_owned(),
        level: value["level"].as_str().unwrap_or("ALL").to_owned(),
        case_sensitive: value["caseSensitive"].as_bool().unwrap_or(false),
    }
}

register_plugin!(WildFly, views, launch_configurations);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    /// Parser fixture only — not shipped in the plugin's commands.
    const SAMPLE_QUERIES: &str = include_str!("../samples/queries.log");
    const ROOT: &str = "/work/meu-projeto";

    fn host() -> MockHost {
        let host = MockHost::install().with_capabilities(&[
            "project.read",
            "storage",
            "events",
            "process:java",
            "process:curl",
            "process:unzip",
            "process:mvn",
            "process:tail",
            "process:cp",
            "process:robocopy",
            "process:rm",
            "clipboard",
            "project.write",
            "fs.read:/opt/wildfly",
        ]);
        host.set_project_root(Some(ROOT));
        host
    }

    fn installed_files(host: &MockHost, version: &str) {
        let paths = config::paths(
            ROOT,
            &config::Config {
                version: version.into(),
                ..config::Config::for_root(ROOT)
            },
        )
        .unwrap();
        host.add_external_file(&paths.jboss_modules, "");
        host.add_external_file(&paths.standalone_script, "");
        // `installed()` also requires standalone/configuration to exist; in the
        // mock a directory exists when a file lives under it.
        host.add_external_file(
            &config::join(&paths.configuration, "standalone.xml"),
            "<server/>",
        );
    }

    fn server_log(host: &MockHost, version: &str, text: &str) {
        let paths = config::paths(
            ROOT,
            &config::Config {
                version: version.into(),
                ..config::Config::for_root(ROOT)
            },
        )
        .unwrap();
        host.add_external_file(&paths.server_log, text);
    }

    #[test]
    fn activate_subscribes_and_sets_status_item() {
        let host = host();
        let mut plugin = WildFly::default();
        plugin
            .activate(&host.context("brunornasc.wildfly"))
            .unwrap();
        assert!(host.subscriptions().contains(&EventKind::RunExited));
        assert_eq!(host.status_items()["wildfly"].text, "WildFly: Stopped");
        assert!(!host.console_rules().is_empty());
    }

    #[test]
    fn run_starts_the_project_run_configuration_and_tracks_status() {
        let host = host();
        installed_files(&host, config::DEFAULT_VERSION);
        let mut state = config::load(ROOT);
        state.config.env.insert("API_KEY".into(), "value".into());
        config::save(ROOT, &state).unwrap();
        let mut plugin = WildFly::default();
        let configs = plugin.launch_configurations(ROOT);
        host.set_run_configurations(configs.iter().map(|c| c.config.clone()).collect());
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].config.program, "java");
        assert_eq!(configs[0].env, [("API_KEY".to_owned(), "value".to_owned())]);

        let out = plugin.run_command("run", &host.invocation(), None).unwrap();
        assert!(out.unwrap().contains("WildFly started"));
        assert_eq!(host.configuration_runs().len(), 1);
        assert_eq!(config::load(ROOT).status, config::Status::Starting);
        assert!(
            host.storage()
                .keys()
                .any(|k| k.starts_with(config::RUN_PREFIX))
        );
    }

    #[test]
    fn debug_starts_the_debug_configuration_with_jdwp_without_a_debug_session() {
        let host = host();
        installed_files(&host, config::DEFAULT_VERSION);
        let mut plugin = WildFly::default();
        let configs = plugin.launch_configurations(ROOT);
        host.set_run_configurations(configs.iter().map(|c| c.config.clone()).collect());
        let debug = configs
            .iter()
            .find(|c| c.config.id == DEBUG_CONFIG)
            .expect("the debug configuration");
        assert!(debug.config.args.iter().any(|a| a.contains("jdwp")));

        plugin
            .run_command("debug", &host.invocation(), None)
            .unwrap();
        let runs = host.configuration_runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1, DEBUG_CONFIG);
        assert!(
            !runs[0].3,
            "the Java debugger cannot launch the server: it runs normally with JDWP"
        );
        assert!(
            host.notifications()
                .iter()
                .any(|n| n.body.contains("Remote JVM Debug")),
            "the user is told how to attach: {:?}",
            host.notifications()
        );
        // The attach configuration is ready in the project's Run widget.
        let project = host.invocation().project().unwrap();
        let saved = project.read_file(".openidea/run.toml").unwrap();
        let port = config::load(ROOT).config.debug_port;
        assert!(saved.contains("kind = \"remote-jvm\""), "{saved}");
        assert!(saved.contains(&format!("port = \"{port}\"")), "{saved}");
        // Updating the port rewrites only the managed block.
        WildFly::ensure_remote_debug_config(&project, 4321).unwrap();
        let updated = project.read_file(".openidea/run.toml").unwrap();
        assert_eq!(
            updated.matches("[[configurations]]").count(),
            1,
            "a single managed block: {updated}"
        );
        assert!(updated.contains("port = \"4321\""), "{updated}");
    }

    #[test]
    fn before_launch_runs_only_enabled_maven_steps_in_order() {
        let host = host();
        let mut state = config::load(ROOT);
        state.config.before_launch = vec![
            config::LaunchStep {
                enabled: true,
                file: "/work/entidades/pom.xml".into(),
                goals: "clean install -DskipTests".into(),
            },
            config::LaunchStep {
                enabled: false,
                file: "/work/disabled/pom.xml".into(),
                goals: "package".into(),
            },
            config::LaunchStep {
                enabled: true,
                file: "/work/aghu/pom.xml".into(),
                goals: "clean package".into(),
            },
        ];
        config::save(ROOT, &state).unwrap();
        host.on_process("mvn", |_args, _| {
            Ok(openidea_plugin::ProcessOutput {
                status: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        });
        let plugin = WildFly::default();
        plugin
            .run_before_launch(&host.invocation(), ROOT, &state)
            .unwrap();
        let runs = host.process_runs();
        assert_eq!(runs.len(), 2);
        assert_eq!(
            runs[0].args,
            [
                "-f",
                "/work/entidades/pom.xml",
                "clean",
                "install",
                "-DskipTests"
            ]
        );
        assert_eq!(
            runs[1].args,
            ["-f", "/work/aghu/pom.xml", "clean", "package"]
        );
    }

    #[test]
    fn external_deploy_copies_with_the_process_grant() {
        let host = host();
        host.on_process("cp", |_args, _| {
            Ok(openidea_plugin::ProcessOutput {
                status: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        });
        let config = config::Config {
            home: "/opt/wildfly".into(),
            ..config::Config::for_root(ROOT)
        };
        let paths = config::paths(ROOT, &config).unwrap();
        copy_to_deployment(ROOT, &paths, "/work/app/target/app.war", "app.war").unwrap();
        let runs = host.process_runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].program, "cp");
        assert_eq!(
            runs[0].args,
            [
                "/work/app/target/app.war",
                "/opt/wildfly/standalone/deployments/app.war"
            ]
        );
    }

    /// A mirror opened for an external profile, with the editor holding
    /// `content` and `synced` being the hash last written to the target.
    fn profile_mirror(host: &MockHost, content: &str, synced: &str) -> (String, String) {
        let temp = config::join(ROOT, ".wildfly-edit-standalone.xml");
        let target = "/opt/wildfly/standalone/configuration/standalone.xml".to_owned();
        host.add_file(&temp, content);
        let mut state = config::load(ROOT);
        state.profile_mirror = Some(config::ProfileMirror {
            temp: temp.clone(),
            target: target.clone(),
            synced: synced.to_owned(),
        });
        config::save(ROOT, &state).unwrap();
        (temp, target)
    }

    #[test]
    fn failed_profile_mirror_copy_keeps_the_unsynced_hash() {
        let host = host();
        let old = config::content_hash("<server>old</server>");
        let (temp, _target) = profile_mirror(&host, "<server>new</server>", &old);
        host.on_process("cp", |_args, _| {
            Ok(openidea_plugin::ProcessOutput {
                status: Some(1),
                stdout: String::new(),
                stderr: "cp: cannot create regular file: Permission denied".into(),
            })
        });
        let mut plugin = WildFly::default();
        plugin.sync_profile_mirror(&temp, &host.invocation());
        // The copy failed: the hash stays unsynced and the user sees why.
        assert_eq!(config::load(ROOT).profile_mirror.unwrap().synced, old);
        let notifications = host.notifications();
        assert!(
            notifications
                .iter()
                .any(|n| n.body.contains("Permission denied")),
            "{notifications:?}"
        );
        assert!(
            !notifications.iter().any(|n| n.body.contains("Saved back")),
            "{notifications:?}"
        );
        // Saving the same content again retries the copy instead of assuming it
        // was synced.
        plugin.sync_profile_mirror(&temp, &host.invocation());
        assert_eq!(
            host.process_runs()
                .iter()
                .filter(|run| run.program == "cp")
                .count(),
            2
        );
    }

    #[test]
    fn successful_profile_mirror_copy_updates_the_hash() {
        let host = host();
        let old = config::content_hash("<server>old</server>");
        let (temp, _target) = profile_mirror(&host, "<server>new</server>", &old);
        host.on_process("cp", |_args, _| {
            Ok(openidea_plugin::ProcessOutput {
                status: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        });
        let mut plugin = WildFly::default();
        plugin.sync_profile_mirror(&temp, &host.invocation());
        assert_eq!(
            config::load(ROOT).profile_mirror.unwrap().synced,
            config::content_hash("<server>new</server>")
        );
        assert!(
            host.notifications()
                .iter()
                .any(|n| n.body.contains("Saved back")),
            "{:?}",
            host.notifications()
        );
    }

    #[test]
    fn run_exited_marks_the_project_stopped() {
        let host = host();
        let mut plugin = WildFly::default();
        config::remember_run("run-1", ROOT);
        let event = Event::Other {
            kind: "run-exited".into(),
            data: r#"{"id":"run-1","config":"wildfly-run","status":0,"killed":false}"#.into(),
        };
        plugin.handle_events(&[event], &host.invocation());
        assert_eq!(config::load(ROOT).status, config::Status::Stopped);
    }

    #[test]
    fn another_plugins_run_exit_does_not_touch_the_status() {
        let host = host();
        let mut plugin = WildFly::default();
        let mut state = config::load(ROOT);
        state.status = config::Status::Running;
        config::save(ROOT, &state).unwrap();
        let event = Event::Other {
            kind: "run-exited".into(),
            data: r#"{"id":"maven-run-1","config":"Maven","status":1,"killed":false}"#.into(),
        };
        plugin.handle_events(&[event], &host.invocation());
        assert_eq!(config::load(ROOT).status, config::Status::Running);
    }

    #[test]
    fn errors_view_lists_wildfly_errors_and_opens_the_log_line() {
        let host = host();
        server_log(
            &host,
            config::DEFAULT_VERSION,
            "2026-11-25 10:00:00,000 INFO  [org.jboss.as] (main) WFLYSRV0049: ok\n2026-11-25 10:00:01,000 ERROR [org.jboss.as] (main) WFLYCTL0001: falhou\n",
        );
        let mut plugin = WildFly::default();
        let view = plugin.render(ERRORS, None, &host.invocation()).unwrap();
        let Body::List(items) = view.body else {
            panic!("expected a list")
        };
        assert_eq!(items.len(), 1);
        assert!(items[0].label.contains("WFLYCTL0001"));
        plugin
            .handle(ERRORS, ViewEvent::Activate("2".into()), &host.invocation())
            .unwrap();
        let opened = host.opened_locations();
        assert_eq!(opened.last().unwrap().1, 1);
    }

    #[test]
    fn config_view_saves_a_field_per_project() {
        let host = host();
        let mut plugin = WildFly::default();
        let view = plugin.render(CONFIG, None, &host.invocation()).unwrap();
        assert!(matches!(view.body, Body::Form(_)));
        plugin
            .handle(
                CONFIG,
                ViewEvent::Field("xmx".into(), "2048m".into()),
                &host.invocation(),
            )
            .unwrap();
        assert_eq!(config::load(ROOT).config.xmx, "2048m");
    }

    #[test]
    fn log_page_poll_sends_filtered_lines_and_queries() {
        let host = host();
        let version = config::DEFAULT_VERSION;
        server_log(
            &host,
            version,
            "2026-11-25 10:00:00,000 INFO [org.jboss.as] (main) WFLYSRV0025: started\nHibernate: select u.id from users u where u.name=?\nbinding parameter [1] as [VARCHAR] - [example]\n2026-11-25 10:00:02,000 ERROR [org.jboss.as] (main) WFLYCTL0001: boom\n",
        );
        let mut plugin = WildFly::default();
        let view = plugin.render(LOGS, None, &host.invocation()).unwrap();
        assert!(matches!(view.body, Body::Html(_)));

        plugin
            .handle(
                LOGS,
                ViewEvent::Message(r#"{"op":"filter","filter":{"level":"ERROR","text":"","term":"","caseSensitive":false}}"#.into()),
                &host.invocation(),
            )
            .unwrap();
        let messages: Vec<Value> = host
            .view_messages()
            .into_iter()
            .map(|(_, text)| serde_json::from_str(&text).unwrap())
            .collect();
        let lines: Vec<Value> = messages
            .iter()
            .filter(|m| m["op"] == "lines")
            .flat_map(|m| m["lines"].as_array().unwrap().clone())
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["code"], "WFLYCTL0001");
        assert!(messages.iter().any(|m| m["op"] == "status"));
    }

    #[test]
    fn binding_a_query_posts_executable_sql() {
        let host = host();
        let version = config::DEFAULT_VERSION;
        server_log(
            &host,
            version,
            "Hibernate: select u.id from users u where u.name=?\nbinding parameter [1] as [VARCHAR] - [example]\n",
        );
        let mut plugin = WildFly::default();
        plugin
            .handle(
                LOGS,
                ViewEvent::Message(r#"{"op":"refresh"}"#.into()),
                &host.invocation(),
            )
            .unwrap();
        let sql = plugin.query_action(ROOT, "bind", 0).unwrap();
        assert_eq!(sql, "select u.id from users u where u.name='example'");
        assert_eq!(host.clipboard().as_deref(), Some(sql.as_str()));
    }

    #[test]
    fn bind_query_command_keeps_quoted_parenthesis_statements_separate() {
        let host = host();
        server_log(
            &host,
            config::DEFAULT_VERSION,
            "2026-11-25 10:00:00,000 DEBUG [org.hibernate.SQL] (t) select '(' as label\n2026-11-25 10:00:01,000 DEBUG [org.hibernate.SQL] (t) select 2\n",
        );
        let mut plugin = WildFly::default();
        let sql = plugin
            .run_command("bind-query", &host.invocation(), Some("0"))
            .unwrap()
            .unwrap();
        assert_eq!(sql, "select '(' as label");
        assert_eq!(host.clipboard().as_deref(), Some(sql.as_str()));
        // The second statement is still there, not swallowed into the first.
        let second = plugin
            .run_command("bind-query", &host.invocation(), Some("1"))
            .unwrap()
            .unwrap();
        assert_eq!(second, "select 2");
    }

    #[test]
    fn versions_command_sets_a_per_project_version() {
        let host = host();
        let mut plugin = WildFly::default();
        plugin
            .run_command("versions", &host.invocation(), Some("26.1.3.Final"))
            .unwrap();
        assert_eq!(config::load(ROOT).config.version, "26.1.3.Final");
        assert_eq!(
            config::load("/outro-projeto").config.version,
            config::DEFAULT_VERSION
        );
    }

    fn process_ok() -> openidea_plugin::ProcessOutput {
        openidea_plugin::ProcessOutput {
            status: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    #[test]
    fn install_runs_unzip_behind_a_task_and_fails_loudly_on_a_bad_extraction() {
        // Regression for "installed but not installed": a successful `unzip`
        // that produces no WildFly layout must be an error, not a success.
        let host = host();
        host.on_process("curl", |_args, _| Ok(process_ok()));
        host.on_process("unzip", |_args, _| Ok(process_ok()));
        let paths = config::paths(ROOT, &config::Config::for_root(ROOT)).unwrap();
        host.add_external_file(&paths.zip, "zip"); // cached: no download
        let mut plugin = WildFly::default();
        let error = plugin
            .run_command("install", &host.invocation(), None)
            .unwrap_err();
        assert!(format!("{error:?}").contains("incomplete"), "{error:?}");
        assert!(host.tasks().len() == 1);
        let runs = host.process_runs();
        assert!(runs.iter().any(|r| r.program == "unzip"));
        assert!(!runs.iter().any(|r| r.program == "curl"));
    }

    #[test]
    fn install_local_never_downloads_and_reuses_the_zip() {
        let host = host();
        host.on_process("curl", |_args, _| Ok(process_ok()));
        host.on_process("unzip", |_args, _| Ok(process_ok()));
        let plugin_dir = host::fs::plugin_dir().unwrap();
        let zip = config::join(&plugin_dir, "wildfly-42.0.0.Final.zip");
        host.add_external_file(&zip, "zip"); // appears in cached_zips()
        // The extracted root is wildfly-42.0.0.Final/: register its markers.
        let mut server = config::Config::for_root(ROOT);
        server.version = "42.0.0.Final".into();
        let paths = config::paths(ROOT, &server).unwrap();
        host.add_external_file(&paths.jboss_modules, "");
        host.add_external_file(
            &config::join(&paths.configuration, "standalone.xml"),
            "<server/>",
        );
        host.answer_next_prompt(Some(&[zip.as_str()])); // pick the cached ZIP
        let mut plugin = WildFly::default();
        let out = plugin
            .run_command("install-local", &host.invocation(), None)
            .unwrap()
            .unwrap();
        assert!(out.contains("42.0.0.Final"), "{out}");
        let state = config::load(ROOT);
        assert_eq!(state.config.version, "42.0.0.Final");
        assert_eq!(state.local_zip.as_deref(), Some(zip.as_str()));
        let runs = host.process_runs();
        assert!(runs.iter().any(|r| r.program == "unzip"));
        assert!(
            !runs.iter().any(|r| r.program == "curl"),
            "must not download"
        );
        let unzip = runs.iter().find(|r| r.program == "unzip").unwrap();
        assert!(unzip.args.iter().any(|a| a == &zip));
    }

    #[test]
    fn a_cached_local_zip_skips_the_download_on_a_plain_install() {
        let host = host();
        host.on_process("curl", |_args, _| Ok(process_ok()));
        host.on_process("unzip", |_args, _| Ok(process_ok()));
        let local = "/opt/wildfly-37.0.1.Final.zip";
        let mut state = config::load(ROOT);
        state.local_zip = Some(local.into());
        config::save(ROOT, &state).unwrap();
        let mut plugin = WildFly::default();
        // No markers are registered, so extraction fails loudly — but the
        // important part is which ZIP was handed to unzip (no curl at all).
        let _ = plugin.run_command("install", &host.invocation(), None);
        let runs = host.process_runs();
        assert!(
            !runs.iter().any(|r| r.program == "curl"),
            "must not download"
        );
        let unzip = runs.iter().find(|r| r.program == "unzip").unwrap();
        assert!(unzip.args.iter().any(|a| a == local));
    }

    #[test]
    fn debug_configuration_enables_jdwp_and_the_java_debugger() {
        let host = host();
        installed_files(&host, config::DEFAULT_VERSION);
        let mut plugin = WildFly::default();
        let configs = plugin.launch_configurations(ROOT);
        let debug = &configs[1];
        assert!(debug.config.args.iter().any(|a| a.contains("jdwp")));
        assert_eq!(
            debug.debugger,
            Some(Debugger::Launch {
                language: "java".into()
            })
        );
        let run = &configs[0];
        assert!(!run.config.args.iter().any(|a| a.contains("jdwp")));
    }

    #[test]
    fn tail_commands_open_keyed_log_tabs() {
        let host = host();
        let mut plugin = WildFly::default();
        plugin
            .run_command("tail-server", &host.invocation(), None)
            .unwrap();
        plugin
            .run_command("tail-queries", &host.invocation(), None)
            .unwrap();
        let tabs = host.log_tabs();
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].log.program, "tail");
        assert!(tabs[0].log.args.iter().any(|a| a == "-F"));
    }

    #[test]
    fn native_query_action_converts_jpql() {
        let host = host();
        server_log(
            &host,
            config::DEFAULT_VERSION,
            "select u from User u where u.firstName=:name\n",
        );
        let mut plugin = WildFly::default();
        let sql = plugin.query_action(ROOT, "native", 0).unwrap();
        assert!(sql.contains("from users u"), "{sql}");
        assert!(sql.contains("u.first_name"), "{sql}");
    }

    #[test]
    fn deploy_copies_the_project_artifact() {
        let host = host();
        let paths = config::paths(ROOT, &config::Config::for_root(ROOT)).unwrap();
        host.add_external_file(&config::join(&paths.deployments, ".keep"), "");
        host.add_file("/work/meu-projeto/target/app.war", "war-bytes");
        // Deploy always offers a choice (even with one artifact), unless
        // autoDeploySingle is enabled.
        host.answer_next_prompt(Some(&["/work/meu-projeto/target/app.war"]));
        let mut plugin = WildFly::default();
        let out = plugin
            .run_command("deploy", &host.invocation(), None)
            .unwrap()
            .unwrap();
        assert!(out.contains("app.war"));
        assert_eq!(config::load(ROOT).artifact.as_deref(), Some("app.war"));
    }

    #[test]
    fn deploy_offers_every_war_and_ear_for_selection() {
        let host = host();
        let paths = config::paths(ROOT, &config::Config::for_root(ROOT)).unwrap();
        host.add_external_file(&config::join(&paths.deployments, ".keep"), "");
        host.add_file("/work/meu-projeto/target/web.war", "web");
        host.add_file("/work/meu-projeto/target/service.ear", "ear");
        // Pick the EAR, not the first (WAR) artifact.
        host.answer_next_prompt(Some(&["/work/meu-projeto/target/service.ear"]));
        let mut plugin = WildFly::default();
        plugin
            .run_command("deploy", &host.invocation(), None)
            .unwrap();
        assert_eq!(config::load(ROOT).artifact.as_deref(), Some("service.ear"));
    }

    #[test]
    fn auto_deploy_single_skips_the_picker() {
        let host = host();
        let paths = config::paths(ROOT, &config::Config::for_root(ROOT)).unwrap();
        host.add_external_file(&config::join(&paths.deployments, ".keep"), "");
        host.add_file("/work/meu-projeto/target/app.war", "war-bytes");
        host.set_setting("autoDeploySingle", "true");
        let mut plugin = WildFly::default();
        plugin
            .run_command("deploy", &host.invocation(), None)
            .unwrap();
        assert_eq!(config::load(ROOT).artifact.as_deref(), Some("app.war"));
    }

    #[test]
    fn removing_a_deployment_hides_it_and_deletes_its_files() {
        let host = host();
        let paths = config::paths(ROOT, &config::Config::for_root(ROOT)).unwrap();
        host.add_external_file(&config::join(&paths.deployments, "app.war.failed"), "");
        host.on_process("rm", |_args, _| Ok(process_ok()));
        host.on_process("java", |_args, _| Ok(process_ok()));
        host.answer_next_prompt(Some(&["ok"])); // the confirmation
        let mut plugin = WildFly::default();
        plugin
            .handle(
                OVERVIEW,
                ViewEvent::Activate("deploy:app.war".into()),
                &host.invocation(),
            )
            .unwrap();
        assert!(
            config::load(ROOT)
                .hidden_deployments
                .contains(&"app.war".to_owned())
        );
        assert!(host.process_runs().iter().any(|run| run.program == "rm"));
        let view = plugin.render(OVERVIEW, None, &host.invocation()).unwrap();
        let Body::Tree(items) = view.body else {
            panic!("expected a tree")
        };
        assert!(!items.iter().any(|item| item.key == "deploy:app.war"));
        assert!(items.iter().any(|item| item.key == "deploy:show-hidden"));
    }

    #[test]
    fn showing_hidden_deployments_clears_the_list() {
        let host = host();
        let mut state = config::load(ROOT);
        state.hidden_deployments = vec!["app.war".into()];
        config::save(ROOT, &state).unwrap();
        let mut plugin = WildFly::default();
        plugin
            .handle(
                OVERVIEW,
                ViewEvent::Activate("deploy:show-hidden".into()),
                &host.invocation(),
            )
            .unwrap();
        assert!(config::load(ROOT).hidden_deployments.is_empty());
    }

    #[test]
    fn a_failed_view_deploy_error_is_not_swallowed() {
        let host = host();
        // No WildFly installed -> deployments/ missing. A double click on the
        // tree row must surface an error notification, not silence.
        let mut plugin = WildFly::default();
        let result = plugin.handle(
            OVERVIEW,
            ViewEvent::Activate("deploy:action".into()),
            &host.invocation(),
        );
        assert!(result.is_ok());
        let errors: Vec<_> = host
            .notifications()
            .into_iter()
            .filter(|n| n.level == NotificationLevel::Error)
            .collect();
        assert!(!errors.is_empty(), "the failure must be shown to the user");
    }

    #[test]
    fn projects_keep_independent_configuration() {
        let host = host();
        let mut plugin = WildFly::default();
        plugin
            .run_command("versions", &host.invocation(), Some("26.1.3.Final"))
            .unwrap();
        plugin
            .handle(
                CONFIG,
                ViewEvent::Field("xmx".into(), "4096m".into()),
                &host.invocation(),
            )
            .unwrap();
        let other = config::load("/outro/projeto");
        assert_eq!(other.config.version, config::DEFAULT_VERSION);
        assert_eq!(other.config.xmx, "1024m");
        assert_ne!(
            other.config.port_offset,
            config::load(ROOT).config.port_offset
        );
    }

    #[test]
    fn filter_change_resets_only_that_projects_cursors() {
        let host = host();
        server_log(
            &host,
            config::DEFAULT_VERSION,
            "2026-11-25 10:00:00,000 INFO [a] (t) ok\n",
        );
        let mut plugin = WildFly::default();
        plugin.cursors.insert(
            "outro|server.log".into(),
            logs::Cursor {
                offset: 42,
                line_no: 7,
            },
        );
        plugin
            .handle(
                LOGS,
                ViewEvent::Message(r#"{"op":"filter","filter":{"level":"ALL"}}"#.into()),
                &host.invocation(),
            )
            .unwrap();
        assert!(plugin.cursors.contains_key("outro|server.log"));
        assert_eq!(plugin.filters.get(ROOT).unwrap().level, "ALL");
    }

    #[test]
    fn clearing_a_log_tab_skips_only_that_log() {
        let host = host();
        let text = "2026-11-25 10:00:00,000 INFO [a] (t) ok\n";
        server_log(&host, config::DEFAULT_VERSION, text);
        let mut plugin = WildFly::default();
        plugin.cursors.insert(
            format!("{ROOT}|queries.log"),
            logs::Cursor {
                offset: 7,
                line_no: 3,
            },
        );
        plugin
            .handle(
                LOGS,
                ViewEvent::Message(r#"{"op":"clear","source":"server"}"#.into()),
                &host.invocation(),
            )
            .unwrap();
        assert_eq!(
            plugin
                .cursors
                .get(&format!("{ROOT}|server.log"))
                .unwrap()
                .offset,
            text.len()
        );
        assert_eq!(
            plugin
                .cursors
                .get(&format!("{ROOT}|queries.log"))
                .unwrap()
                .offset,
            7,
            "another tab keeps its position"
        );
    }

    #[test]
    fn clearing_hibernate_queries_keeps_them_hidden() {
        let host = host();
        let paths = config::paths(ROOT, &config::Config::for_root(ROOT)).unwrap();
        host.add_external_file(
            &paths.queries_log,
            "2026-11-25 10:00:00,000 DEBUG [org.hibernate.SQL] (t) select u.id from users u\n\
             2026-11-25 10:00:00,001 TRACE [org.hibernate.orm.jdbc.bind] (t) binding parameter (1: VARCHAR) <- [example]\n",
        );
        let mut plugin = WildFly::default();
        plugin.update_queries(ROOT, &paths).unwrap();
        assert_eq!(plugin.parsed_queries.len(), 1);

        plugin
            .handle(
                LOGS,
                ViewEvent::Message(r#"{"op":"clear","source":"queries"}"#.into()),
                &host.invocation(),
            )
            .unwrap();
        assert!(plugin.parsed_queries.is_empty());

        // The next poll re-parses the log (the list is empty): what was
        // cleared must not come back.
        plugin.poll_logs(ROOT).unwrap();
        assert!(plugin.parsed_queries.is_empty());
    }

    #[test]
    fn missing_logs_are_an_empty_view_not_an_error() {
        let host = host();
        let mut plugin = WildFly::default();
        plugin
            .handle(
                LOGS,
                ViewEvent::Message(r#"{"op":"poll"}"#.into()),
                &host.invocation(),
            )
            .unwrap();
        assert!(plugin.render(ERRORS, None, &host.invocation()).is_ok());
        assert!(plugin.render(OVERVIEW, None, &host.invocation()).is_ok());
    }

    const IDEA_XML: &str = r##"<project><component name="RunManager">
  <configuration default="false" name="WildFly local" type="JBossConfiguration" factoryName="JBoss">
    <option name="JBOSS_HOME" value="$PROJECT_DIR$/wildfly-37.0.1.Final" />
    <option name="VM_PARAMETERS" value="-Xms256m -Xmx2048m -XX:+UseZGC -Djboss.socket.binding.port-offset=100" />
    <option name="PROGRAM_PARAMETERS" value="-c standalone-full.xml" />
    <deployment><artifact name="app:war exploded" /></deployment>
  </configuration>
</component></project>"##;

    #[test]
    fn importing_idea_settings_is_previewed_confirmed_and_persisted() {
        let host = host();
        host.add_file(".idea/workspace.xml", IDEA_XML);
        host.answer_next_prompt(Some(&["ok"])); // the confirmation dialog
        let mut plugin = WildFly::default();
        let out = plugin
            .run_command("import-idea", &host.invocation(), None)
            .unwrap()
            .unwrap();
        assert!(out.contains("37.0.1.Final"), "{out}");
        let state = config::load(ROOT);
        assert_eq!(state.config.version, "37.0.1.Final");
        assert_eq!(state.config.xmx, "2048m");
        assert_eq!(state.config.gc, "zgc");
        assert_eq!(state.config.port_offset, 100);
        assert_eq!(state.config.http_port, 8180);
        assert_eq!(state.config.server_config, "standalone-full.xml");
        assert_eq!(state.artifact.as_deref(), Some("app.war"));
        assert!(state.idea_imported);
    }

    #[test]
    fn cancelling_the_import_changes_nothing() {
        let host = host();
        host.add_file(".idea/workspace.xml", IDEA_XML);
        host.answer_next_prompt(None); // user dismissed the confirmation
        let mut plugin = WildFly::default();
        let out = plugin
            .run_command("import-idea", &host.invocation(), None)
            .unwrap()
            .unwrap();
        assert!(out.contains("canceled"));
        assert_eq!(config::load(ROOT).config.xmx, "1024m");
        assert!(!config::load(ROOT).idea_imported);
    }

    #[test]
    fn overview_offers_the_import_once() {
        let host = host();
        host.add_file(".idea/workspace.xml", IDEA_XML);
        host.answer_next_prompt(Some(&["ok"]));
        let mut plugin = WildFly::default();
        plugin
            .run_command("overview", &host.invocation(), None)
            .unwrap();
        assert_eq!(host.notifications_with_actions().len(), 1);
        plugin
            .run_command("import-idea", &host.invocation(), None)
            .unwrap();
        plugin
            .run_command("overview", &host.invocation(), None)
            .unwrap();
        assert_eq!(
            host.notifications_with_actions().len(),
            1,
            "no second offer"
        );
    }

    #[test]
    fn the_config_view_names_the_selected_profile_in_the_open_button() {
        let host = host();
        let mut state = config::load(ROOT);
        state.config.server_config = "standalone-full.xml".into();
        config::save(ROOT, &state).unwrap();
        let mut plugin = WildFly::default();
        let view = plugin.render(CONFIG, None, &host.invocation()).unwrap();
        let Body::Form(fields) = view.body else {
            panic!("expected a form")
        };
        assert!(!fields.iter().any(|field| field.key == "serverConfigPath"));
        let open = view
            .toolbar
            .iter()
            .find(|button| button.id == "open-server-config")
            .expect("the open button");
        assert!(open.label.contains("standalone-full.xml"), "{open:?}");
    }

    #[test]
    fn an_external_profile_is_edited_through_a_copy_in_the_project() {
        let host = host();
        let mut state = config::load(ROOT);
        state.config.home = "/opt/wildfly".into();
        state.config.server_config = "standalone-full.xml".into();
        config::save(ROOT, &state).unwrap();
        let paths = config::paths(ROOT, &state.config).unwrap();
        let profile = config::server_config_path(&paths, &state.config);
        host.add_external_file(&profile, "<server/>");
        host.on_process("cp", |_args, _| Ok(process_ok()));
        let mut plugin = WildFly::default();
        let out = plugin
            .run_command("open-server-config", &host.invocation(), None)
            .unwrap()
            .unwrap();
        assert!(out.contains("outside the project"), "{out}");
        // The editor got a copy inside the project, not the external file.
        let mirror = config::load(ROOT).profile_mirror.expect("the mirror");
        assert!(mirror.temp.starts_with(ROOT), "{}", mirror.temp);
        assert_eq!(mirror.target, profile);
        assert_eq!(host.editor_text(), "<server/>");

        // Saving the copy copies it back to the real file.
        host.open_editor(&mirror.temp, "xml", "<server port=\"9999\"/>", &[]);
        plugin.handle_events(&[Event::FileSaved(mirror.temp.clone())], &host.invocation());
        let copied = host
            .process_runs()
            .into_iter()
            .find(|run| run.program == "cp")
            .expect("cp was run");
        assert_eq!(copied.args, [mirror.temp.clone(), profile.clone()]);
        assert_eq!(
            config::load(ROOT).profile_mirror.unwrap().synced,
            config::content_hash("<server port=\"9999\"/>")
        );
    }

    #[test]
    fn choosing_a_server_profile_is_persisted_and_used_by_java_args() {
        let host = host();
        host.answer_next_prompt(Some(&["standalone-full.xml"]));
        let mut plugin = WildFly::default();
        plugin
            .run_command("choose-server-config", &host.invocation(), None)
            .unwrap();
        let state = config::load(ROOT);
        assert_eq!(state.config.server_config, "standalone-full.xml");
        let paths = config::paths(ROOT, &state.config).unwrap();
        let args = config::java_args(&state.config, &paths, false, false);
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-c" && w[1] == "standalone-full.xml")
        );
    }

    #[test]
    fn opening_the_server_profile_brings_it_into_the_editor() {
        let host = host();
        let state = config::load(ROOT);
        let paths = config::paths(ROOT, &state.config).unwrap();
        let path = config::server_config_path(&paths, &state.config);
        host.add_external_file(&path, "<server/>");
        let mut plugin = WildFly::default();
        let out = plugin
            .run_command("open-server-config", &host.invocation(), None)
            .unwrap()
            .unwrap();
        assert!(out.contains("standalone.xml"), "{out}");
        assert_eq!(host.editor_text(), "<server/>");
    }

    #[test]
    fn opening_a_missing_profile_explains_the_install_step() {
        let host = host();
        let mut plugin = WildFly::default();
        let error = plugin
            .run_command("open-server-config", &host.invocation(), None)
            .unwrap_err();
        let text = format!("{error:?}");
        assert!(text.contains("standalone.xml"), "{text}");
    }

    #[test]
    fn exporting_writes_an_intellij_run_configuration() {
        let host = host();
        let mut plugin = WildFly::default();
        let out = plugin
            .run_command("export-idea", &host.invocation(), None)
            .unwrap()
            .unwrap();
        assert!(out.contains(".run/WildFly.run.xml"), "{out}");
        let project = host.invocation().project().unwrap();
        let xml = project.read_file(idea::EXPORT_PATH).unwrap();
        assert!(xml.contains("JBossConfiguration"));
        assert!(xml.contains("standalone.xml"));
        assert!(xml.contains("VM_PARAMETERS"));
    }

    #[test]
    fn exporting_asks_before_overwriting_an_existing_run_file() {
        let host = host();
        host.add_file(idea::EXPORT_PATH, "existing");
        host.answer_next_prompt(None); // dismissed
        let mut plugin = WildFly::default();
        let out = plugin
            .run_command("export-idea", &host.invocation(), None)
            .unwrap()
            .unwrap();
        assert!(out.to_ascii_lowercase().contains("cancel"));
        let project = host.invocation().project().unwrap();
        assert_eq!(project.read_file(idea::EXPORT_PATH).unwrap(), "existing");
    }

    #[test]
    fn idea_artifacts_alone_are_saved_as_deploy_candidates() {
        let host = host();
        host.add_file(
            ".idea/artifacts/app.xml",
            r##"<component name="ArtifactManager"><artifact type="war" name="app:war"><output-path>$PROJECT_DIR$/out/app.war</output-path></artifact></component>"##,
        );
        host.answer_next_prompt(Some(&["ok"]));
        let mut plugin = WildFly::default();
        let out = plugin
            .run_command("import-idea", &host.invocation(), None)
            .unwrap()
            .unwrap();
        assert!(out.contains("app.war"), "{out}");
        assert_eq!(
            config::load(ROOT).artifact_candidates,
            vec!["app.war".to_owned()]
        );
        assert!(config::load(ROOT).idea_imported);
    }

    #[test]
    fn configure_button_shows_a_working_form_in_the_overview_tab() {
        let host = host();
        let mut plugin = WildFly::default();
        plugin
            .handle(
                OVERVIEW,
                ViewEvent::Button("configure".into()),
                &host.invocation(),
            )
            .unwrap();
        let view = plugin.render(OVERVIEW, None, &host.invocation()).unwrap();
        assert!(matches!(view.body, Body::Form(_)));
        plugin
            .handle(
                OVERVIEW,
                ViewEvent::Field("xmx".into(), "4096m".into()),
                &host.invocation(),
            )
            .unwrap();
        assert_eq!(config::load(ROOT).config.xmx, "4096m");
        plugin
            .handle(
                OVERVIEW,
                ViewEvent::Button("back".into()),
                &host.invocation(),
            )
            .unwrap();
        assert!(matches!(
            plugin
                .render(OVERVIEW, None, &host.invocation())
                .unwrap()
                .body,
            Body::Tree(_)
        ));
    }

    #[test]
    fn environment_field_adds_and_changes_variables() {
        let host = host();
        let mut plugin = WildFly::default();
        plugin
            .handle(
                CONFIG,
                ViewEvent::Field(
                    "env".into(),
                    "API_KEY=abc\nJBOSS_HOME=/opt/wildfly\n".into(),
                ),
                &host.invocation(),
            )
            .unwrap();
        let state = config::load(ROOT);
        assert_eq!(
            state.config.env.get("API_KEY").map(String::as_str),
            Some("abc")
        );
        assert_eq!(
            state.config.env.get("JBOSS_HOME").map(String::as_str),
            Some("/opt/wildfly")
        );
    }

    #[test]
    fn choosing_an_imported_profile_switches_the_active_configuration() {
        let host = host();
        let mut state = config::load(ROOT);
        let mut fab = config::Profile {
            name: "Example Dev".into(),
            source: ".idea/workspace.xml".into(),
            ..config::Profile::default()
        };
        fab.config.server_config = "standalone-dev.xml".into();
        fab.config.env.insert("API_KEY".into(), "dev".into());
        let mut hcpa = config::Profile {
            name: "Example Prod".into(),
            source: ".idea/workspace.xml".into(),
            ..config::Profile::default()
        };
        hcpa.config.server_config = "standalone-prod.xml".into();
        hcpa.config.env.insert("API_KEY".into(), "prod".into());
        state.remember_profile(fab);
        state.remember_profile(hcpa);
        state.activate_profile("Example Dev");
        config::save(ROOT, &state).unwrap();

        host.answer_next_prompt(Some(&["Example Prod"]));
        let mut plugin = WildFly::default();
        plugin
            .run_command("choose-profile", &host.invocation(), None)
            .unwrap();
        let state = config::load(ROOT);
        assert_eq!(state.active_profile.as_deref(), Some("Example Prod"));
        assert_eq!(state.config.server_config, "standalone-prod.xml");
        assert_eq!(
            state.config.env.get("API_KEY").map(String::as_str),
            Some("prod")
        );
        assert_eq!(state.profiles.len(), 2, "both configurations are kept");
    }

    #[test]
    fn sample_queries_exercise_binding_and_jpql_conversion() {
        let _host = openidea_plugin::mock::MockHost::install();
        let parsed = queries::parse_queries(SAMPLE_QUERIES);
        assert!(parsed.len() >= 8, "only {} queries parsed", parsed.len());
        assert_eq!(parsed[0].binds.len(), 2);
        let bound = queries::bind_query(&parsed[0]);
        assert!(bound.contains("'example'"), "{bound}");
        assert!(bound.contains("=1"), "{bound}"); // BOOLEAN true -> 1
        let insert = parsed.iter().find(|q| q.sql.starts_with("insert")).unwrap();
        let inserted = queries::bind_query(insert);
        assert!(inserted.contains("'O''Brien'"), "{inserted}");
        assert!(inserted.contains("NULL"), "{inserted}");
        let jpql = parsed.iter().find(|q| q.sql.contains(":name")).unwrap();
        assert!(queries::bind_query(jpql).contains("'example'"));
        assert!(queries::bind_query(jpql).contains("18"));
        let native = queries::to_native(&jpql.sql);
        assert!(native.converted);
        assert!(native.sql.contains("from users u"), "{}", native.sql);
    }

    #[test]
    fn errors_rows_are_short_enough_not_to_overlap() {
        let host = host();
        let mut long = String::from(
            "2026-11-26 12:04:37,891 ERROR [org.jboss.as] (Controller Boot Thread) WFLYSRV0026: ",
        );
        long.push_str(&"started with a very long message ".repeat(8));
        server_log(&host, config::DEFAULT_VERSION, &long);
        let mut plugin = WildFly::default();
        let view = plugin.render(ERRORS, None, &host.invocation()).unwrap();
        let Body::List(items) = view.body else {
            panic!("expected a list")
        };
        for item in &items {
            assert!(
                item.label.chars().count() <= 101,
                "label too long: {}",
                item.label
            );
            assert!(!item.label.contains('\n'));
            let detail = item.detail.as_deref().unwrap_or("");
            assert!(detail.chars().count() <= 24, "detail too long: {detail}");
            assert!(!detail.contains('\n'));
        }
        assert_eq!(short_time("2026-11-26 12:04:37,891"), "12:04:37");
        assert_eq!(short_time("2026-11-26T12:04:37.123Z"), "12:04:37");
    }

    #[test]
    fn a_boot_with_errors_is_still_running_and_warns() {
        let host = host();
        let log = concat!(
            "2026-11-26 12:04:37,334 ERROR [org.jboss.msc.service.fail] MSC000001: No marshaller registered for Protobuf type java.util.LinkedHashMap\n",
            "2026-11-26 12:04:37,891 ERROR [org.jboss.as] WFLYSRV0026: WildFly 42.0.0.Final started (with errors) in 3010ms - Started 391 of 605 services (2 services failed or missing dependencies, 369 services are lazy) - Server configuration file in use: standalone.xml\n"
        );
        server_log(&host, config::DEFAULT_VERSION, log);
        config::set_status(ROOT, config::Status::Starting);
        let mut plugin = WildFly::default();
        plugin.refresh_status(&host.invocation()).unwrap();
        let state = config::load(ROOT);
        assert_eq!(state.status, config::Status::Running);
        assert!(
            state
                .boot_warning
                .as_deref()
                .unwrap_or("")
                .contains("2 service")
        );
        assert!(
            host.notifications()
                .iter()
                .any(|n| n.level == NotificationLevel::Warning)
        );
    }

    #[test]
    fn a_render_detects_the_boot_without_waiting_for_the_scheduled_tick() {
        let host = host();
        server_log(
            &host,
            config::DEFAULT_VERSION,
            "2026-11-26 12:04:37,891 ERROR [org.jboss.as] WFLYSRV0026: WildFly started (with errors) in 3010ms - Started 391 of 605 services (2 services failed or missing dependencies)\n",
        );
        config::set_status(ROOT, config::Status::Starting);
        let mut plugin = WildFly::default();
        let view = plugin.render(OVERVIEW, None, &host.invocation()).unwrap();
        assert_eq!(config::load(ROOT).status, config::Status::Running);
        assert!(view.status.as_deref().unwrap_or("").contains("2 service"));
    }

    #[test]
    fn boot_outcome_distinguishes_clean_and_failed_boots() {
        assert_eq!(
            boot_outcome("... WFLYSRV0025: WildFly started in 2000ms"),
            Some(None)
        );
        assert_eq!(boot_outcome("still booting"), None);
        assert_eq!(
            failed_services("Started 391 of 605 services (2 services failed)"),
            Some(2)
        );
    }

    #[test]
    fn versions_view_owns_the_local_zip_install() {
        let host = host();
        let plugin_dir = host::fs::plugin_dir().unwrap();
        let zip = config::join(&plugin_dir, "wildfly-42.0.0.Final.zip");
        host.add_external_file(&zip, "zip");
        let mut plugin = WildFly::default();
        let view = plugin.render(VERSIONS, None, &host.invocation()).unwrap();
        assert!(view.toolbar.iter().any(|b| b.id == "install-local"));
        let Body::List(items) = view.body else {
            panic!("expected a list")
        };
        assert!(items.iter().any(|i| i.key == format!("local:{zip}")));
        // It no longer clutters the overview toolbar.
        let overview = plugin.render(OVERVIEW, None, &host.invocation()).unwrap();
        assert!(!overview.toolbar.iter().any(|b| b.id == "install-local"));
    }

    #[test]
    fn selecting_a_local_zip_entry_points_install_at_it() {
        let host = host();
        let plugin_dir = host::fs::plugin_dir().unwrap();
        let zip = config::join(&plugin_dir, "wildfly-42.0.0.Final.zip");
        host.add_external_file(&zip, "zip");
        let mut plugin = WildFly::default();
        plugin
            .handle(
                VERSIONS,
                ViewEvent::Select(format!("local:{zip}")),
                &host.invocation(),
            )
            .unwrap();
        let state = config::load(ROOT);
        assert_eq!(state.config.version, "42.0.0.Final");
        assert_eq!(state.local_zip.as_deref(), Some(zip.as_str()));
    }

    #[test]
    fn deploy_error_mentions_intellij_artifact_candidates() {
        let host = host();
        let mut state = config::load(ROOT);
        state.artifact_candidates = vec!["app.war".into(), "service.ear".into()];
        config::save(ROOT, &state).unwrap();
        let mut plugin = WildFly::default();
        let error = plugin
            .run_command("deploy", &host.invocation(), None)
            .unwrap_err();
        assert!(format!("{error:?}").contains("app.war"));
    }

    #[test]
    fn the_toolbar_follows_the_server_status() {
        let host = host();
        let mut plugin = WildFly::default();
        config::set_status(ROOT, config::Status::Running);
        let view = plugin.render(OVERVIEW, None, &host.invocation()).unwrap();
        let enabled = |id: &str| {
            view.toolbar
                .iter()
                .find(|button| button.id == id)
                .unwrap_or_else(|| panic!("no {id} button"))
                .enabled
        };
        assert!(!enabled("run"), "a running server cannot be started again");
        assert!(!enabled("debug"));
        assert!(enabled("stop"));

        config::set_status(ROOT, config::Status::Stopped);
        let view = plugin.render(OVERVIEW, None, &host.invocation()).unwrap();
        let enabled = |id: &str| {
            view.toolbar
                .iter()
                .find(|button| button.id == id)
                .unwrap_or_else(|| panic!("no {id} button"))
                .enabled
        };
        assert!(enabled("run"));
        assert!(enabled("debug"));
        assert!(!enabled("stop"), "a stopped server has nothing to stop");
    }

    #[test]
    fn overview_shows_status_deploy_and_error_summary() {
        let host = host();
        let version = config::DEFAULT_VERSION;
        server_log(
            &host,
            version,
            "2026-11-25 10:00:00,000 ERROR [org.jboss.as] (main) WFLYCTL0001: boom\n",
        );
        let paths = config::paths(
            ROOT,
            &config::Config {
                version: version.into(),
                ..config::Config::for_root(ROOT)
            },
        )
        .unwrap();
        host.add_external_file(&config::join(&paths.deployments, "app.war.deployed"), "");
        let mut plugin = WildFly::default();
        let view = plugin.render(OVERVIEW, None, &host.invocation()).unwrap();
        let Body::Tree(items) = view.body else {
            panic!("expected a tree")
        };
        assert!(items.iter().any(|i| i.key == "deploy:app.war"));
        assert!(
            items
                .iter()
                .any(|i| i.label.contains("Errors in server.log — 1"))
        );
        assert!(view.toolbar.iter().any(|b| b.id == "run"));
    }

    #[test]
    fn log_page_ships_the_catalog_when_the_ide_is_portuguese() {
        let host = host();
        host.set_locale("pt-BR");
        let mut plugin = WildFly::default();
        let view = plugin.render(LOGS, None, &host.invocation()).unwrap();
        let Body::Html(page) = view.body else {
            panic!("an html body")
        };
        assert!(page.contains(r#""Refresh":"Atualizar""#), "{page}");
        assert!(page.contains("data-i18n"), "{page}");
    }

    #[test]
    fn run_configuration_markers_cover_intellij_multi_module_projects() {
        let manifest = include_str!("../plugin.toml");
        assert!(manifest.contains(r#"".idea/workspace.xml","#));
    }

    #[test]
    fn log_page_has_no_catalog_in_english() {
        let host = host();
        let mut plugin = WildFly::default();
        let view = plugin.render(LOGS, None, &host.invocation()).unwrap();
        let Body::Html(page) = view.body else {
            panic!("an html body")
        };
        assert!(page.contains(r#""i18n":{}"#), "{page}");
    }
}
