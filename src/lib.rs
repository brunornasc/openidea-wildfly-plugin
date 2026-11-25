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
    /// Release list, refreshed on demand (built-in catalogue when empty).
    catalog: Vec<String>,
    /// Active log filter per project (several windows can be open at once).
    filters: BTreeMap<String, logs::Filter>,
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
        let imports = idea::scan(project, root)?;
        if imports.is_empty() {
            let message = i18n::t(
                "No JBoss/WildFly configuration found in .idea/workspace.xml, .idea/runConfigurations or .run/*.run.xml.",
            );
            notify(NotificationLevel::Warning, "WildFly", &message);
            return Ok(message.into());
        }
        let chosen = if imports.len() == 1 {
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
            host::pick(&i18n::t("WildFly: IntelliJ configuration"), &items)?
                .ok_or(Error::Cancelled)?
                .parse::<usize>()
                .unwrap_or(0)
        };
        let Some(import) = imports.get(chosen) else {
            return Err(Error::NotFound(i18n::t("chosen configuration")));
        };
        let summary = import.summary();
        if !host::confirm(&i18n::t("WildFly: import from IntelliJ"), &summary)? {
            return Ok(i18n::t("Import canceled; nothing was changed."));
        }
        idea::apply(root, import)?;
        refresh_all();
        notify(
            NotificationLevel::Info,
            "WildFly",
            &i18n::t("IntelliJ settings imported."),
        );
        Ok(i18n::tf(
            "Imported from {source}:\n{summary}",
            &[("source", &import.source), ("summary", &summary)],
        ))
    }

    fn catalog(&self) -> Vec<String> {
        if self.catalog.is_empty() {
            versions::CATALOG.iter().map(|v| (*v).to_owned()).collect()
        } else {
            self.catalog.clone()
        }
    }

    fn status_text(&self, root: &str) -> String {
        let state = config::load(root);
        let errors = self.error_lines(root).map(|l| l.len()).unwrap_or(0);
        i18n::tf(
            "WildFly {version} · {status} · HTTP {http} · management {mgmt} · JDWP {jdwp} · {errors} error(s) in server.log",
            &[
                ("version", &state.config.version),
                ("status", &i18n::t(state.status.label())),
                ("http", &state.config.http_port.to_string()),
                ("mgmt", &state.config.management_port.to_string()),
                ("jdwp", &state.config.debug_port.to_string()),
                ("errors", &errors.to_string()),
            ],
        )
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

    /// Starts the server through the IDE's Run/Debug flow, falling back to a
    /// host-owned terminal session when the run configuration has not been
    /// detected yet (projects without one of the marker files).
    fn launch(&mut self, _ctx: &Invocation, root: &str, debug: bool) -> Result<String, Error> {
        let state = config::load(root);
        let paths = config::paths(root, &state.config)?;
        if !versions::installed(&paths) {
            return Err(Error::Failed(i18n::tf(
                "WildFly {version} is not installed in this project. Run 'WildFly: Download and install version'.",
                &[("version", &state.config.version)],
            )));
        }
        let id = if debug { DEBUG_CONFIG } else { RUN_CONFIG };
        let started = host::start_run(id, &[], debug);
        let run_id = match started {
            Ok(run_id) => run_id,
            Err(error) => {
                let args =
                    config::java_args(&state.config, &paths, debug, config::is_windows(root));
                let title = if debug {
                    "WildFly (Debug)"
                } else {
                    "WildFly (Run)"
                };
                let key = format!("wildfly-{}", config::project_key(root));
                let run_id =
                    host::open_terminal_session(&key, title, &Command::new("java").args(args))?;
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

    fn deploy(&self, ctx: &Invocation, root: &str) -> Result<String, Error> {
        let state = config::load(root);
        let paths = config::paths(root, &state.config)?;
        let project = ctx.project().ok_or(i18n::t("Open a project first"))?;
        let mut found = Vec::new();
        for glob in [
            "**/target/*.war",
            "**/target/*.ear",
            "**/build/libs/*.war",
            "**/build/libs/*.ear",
            "**/*.war",
            "**/*.ear",
        ] {
            if let Ok(mut files) = project.find_files(glob, 20) {
                found.append(&mut files);
            }
        }
        found.sort();
        found.dedup();
        found.truncate(20);
        let chosen = if found.len() == 1 {
            found.remove(0)
        } else if found.is_empty() {
            return Err(Error::Failed(i18n::t(
                "No .war/.ear found in the project (build the application first).",
            )));
        } else {
            let items: Vec<_> = found
                .iter()
                .map(|path| {
                    openidea_plugin::PickItem::new(path, path.rsplit('/').next().unwrap_or(path))
                })
                .collect();
            host::pick(&i18n::t("WildFly: artifact to deploy"), &items)?.ok_or(Error::Cancelled)?
        };
        let bytes = project.read_bytes(&chosen)?;
        let name = chosen
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("app.war")
            .to_owned();
        host::fs::write_bytes(&config::join(&paths.deployments, &name), &bytes)?;
        let mut state = config::load(root);
        state.artifact = Some(name.clone());
        config::save(root, &state)?;
        refresh_all();
        Ok(i18n::tf(
            "{name} copied to the WildFly deployment scanner.",
            &[("name", &name)],
        ))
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

    fn update_queries(&mut self, paths: &config::Paths) -> Result<(), Error> {
        let path = self.query_source(paths);
        let text = logs::read_text(&path, tail_lines()).unwrap_or_default();
        let parsed = queries::parse_queries(&text);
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
        self.update_queries(&paths)?;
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
        self.update_queries(&paths)?;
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

    fn skip_to_end(&mut self, root: &str, paths: &config::Paths) {
        for (source, path) in [
            ("server.log", &paths.server_log),
            ("queries.log", &paths.queries_log),
        ] {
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
            self.update_queries(&paths)?;
        }
        Ok(())
    }

    fn on_exit(&mut self, run_id: &str, status: Option<i32>, stopped: bool, ctx: &Invocation) {
        let root = config::run_project(run_id).or_else(|| root_of(ctx).ok());
        let Some(root) = root else {
            return;
        };
        let next = if stopped || status == Some(0) {
            config::Status::Stopped
        } else {
            config::Status::Error(i18n::tf(
                "process exited with status {status:?}",
                &[("status", &format!("{status:?}"))],
            ))
        };
        let state = config::set_status(&root, next);
        self.update_status_item(Some(&state));
        refresh_all();
    }

    fn refresh_status(&mut self, ctx: &Invocation) {
        let Ok(root) = root_of(ctx) else {
            self.update_status_item(None);
            return;
        };
        let state = config::load(&root);
        if state.status == config::Status::Starting {
            let text = match config::paths(&root, &state.config) {
                Ok(paths) => logs::read_text(&paths.server_log, 200).unwrap_or_default(),
                Err(_) => String::new(),
            };
            if text.contains("WFLYSRV0025") {
                let state = config::set_status(&root, config::Status::Running);
                self.update_status_item(Some(&state));
                refresh_all();
                return;
            }
        }
        self.update_status_item(Some(&state));
        refresh_all();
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
                self.refresh_status(ctx);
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
                let paths = config::paths(&root, &config::load(&root).config)?;
                versions::enable_queries_log(&paths)?;
                Ok(Some(i18n::t(
                    "OPENIDEA_QUERIES handler and Hibernate loggers configured in standalone.xml.",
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
                self.on_exit(&exit.id, exit.status, exit.killed, ctx);
            } else if let Some(exit) = event.terminal_exited() {
                self.on_exit(&exit.id, exit.status, exit.closed, ctx);
            } else if matches!(event, Event::Scheduled) {
                self.refresh_status(ctx);
            } else if matches!(event, Event::FilesChanged(_)) {
                refresh_all();
            }
        }
    }
}

impl LaunchConfigurations for WildFly {
    fn launch_configurations(&mut self, root: &str) -> Vec<PluginLaunchConfiguration> {
        let state = config::load(root);
        let Ok(paths) = config::paths(root, &state.config) else {
            return Vec::new();
        };
        if !versions::installed(&paths) {
            return Vec::new();
        }
        let windows = config::is_windows(root);
        let configuration = |id: &str, name: String, debug: bool| PluginLaunchConfiguration {
            config: PluginRunConfiguration {
                id: id.into(),
                name,
                program: "java".into(),
                args: config::java_args(&state.config, &paths, debug, windows),
                cwd: None,
                test: false,
                framework: None,
            },
            env: Vec::new(),
            debugger: debug.then(|| Debugger::Launch {
                language: "java".into(),
            }),
        };
        vec![
            configuration(
                RUN_CONFIG,
                format!("WildFly {} (Run)", state.config.version),
                false,
            ),
            configuration(
                DEBUG_CONFIG,
                format!("WildFly {} (Debug)", state.config.version),
                true,
            ),
        ]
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
                if let ViewEvent::Button(id) = event {
                    let _ = self.command(&id, ctx, None);
                    host::refresh_view(OVERVIEW);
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
        let installed = versions::installed(&paths);
        let lines = self.server_lines(&root).unwrap_or_default();
        let error_count = logs::errors(&lines).len();
        let deploys = logs::deploy_states(&paths, &lines);
        let query_count = self.parsed_queries.len();
        let version_detail = if installed {
            i18n::t("installed")
        } else {
            i18n::t("not installed")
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
                "deploy",
                &i18n::tf(
                    "Deploy — {count} artifact(s)",
                    &[("count", &deploys.len().to_string())],
                ),
            )
            .icon("package")
            .expandable(true),
        ];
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
        for (id, label, icon) in [
            ("run", "Run", "run"),
            ("debug", "Debug", "debug"),
            ("stop", "Stop", "stop"),
            ("install", "Install", "download"),
            ("deploy", "Deploy", "export"),
            ("refresh", "Refresh", "refresh"),
            ("configure", "Configure", "settings"),
            ("import-idea", "Import .idea", "folder"),
        ] {
            view = view.button(Button::new(id, &i18n::t(label)).icon(icon));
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
                ListItem::new(&line.no.to_string(), &label)
                    .icon("error")
                    .detail(&i18n::tf(
                        "line {line} · {timestamp} · {logger}",
                        &[
                            ("line", &line.no.to_string()),
                            ("timestamp", &line.timestamp),
                            ("logger", &line.logger),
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

    fn render_config(&mut self, ctx: &Invocation) -> Result<View, Error> {
        let Ok(root) = root_of(ctx) else {
            return Ok(View::message(&i18n::t(
                "Open a project to configure WildFly.",
            )));
        };
        let config = config::load(&root).config;
        let choices: Vec<String> = self.catalog();
        let gc_choices = vec!["default", "g1", "zgc", "parallel", "serial", "shenandoah"]
            .into_iter()
            .map(String::from)
            .collect();
        let fields = vec![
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
        ];
        Ok(View::new(Body::Form(fields))
            .button(Button::new("reset", &i18n::t("Restore defaults")).icon("refresh"))
            .status(&i18n::t(
                "Changes are saved per project and applied on the next Run/Debug. Use 'Import .idea' to bring over IntelliJ options.",
            )))
    }

    fn render_versions(&mut self, ctx: &Invocation) -> Result<View, Error> {
        let root = root_of(ctx).unwrap_or_default();
        let selected = config::load(&root).config.version;
        let catalog = self.catalog();
        let items: Vec<ListItem> = catalog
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
        Ok(View::new(Body::List(items))
            .button(Button::new("refresh", &i18n::t("Refresh catalog")).icon("refresh"))
            .button(Button::new("install", &i18n::t("Install selected version")).icon("download"))
            .status(&i18n::t(
                "Select a version for this project; each project can use a different version.",
            )))
    }

    fn handle_config(&mut self, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        let root = root_of(ctx)?;
        let mut state = config::load(&root);
        match event {
            ViewEvent::Button(id) if id == "reset" => {
                state.config = config::Config::for_root(&root);
                state.config.version = config::default_version();
                config::save(&root, &state)?;
            }
            ViewEvent::Field(key, value) => {
                let old = state.config.clone();
                match key.as_str() {
                    "version" => state.config.version = value,
                    "httpPort" => state.config.http_port = value.parse().unwrap_or(old.http_port),
                    "managementPort" => {
                        state.config.management_port = value.parse().unwrap_or(old.management_port)
                    }
                    "debugPort" => {
                        state.config.debug_port = value.parse().unwrap_or(old.debug_port)
                    }
                    "portOffset" => {
                        state.config.port_offset = value.parse().unwrap_or(old.port_offset);
                        state.config.rebase_ports(&old);
                    }
                    "bindAddress" => state.config.bind_address = value,
                    "xms" => state.config.xms = value,
                    "xmx" => state.config.xmx = value,
                    "gc" => state.config.gc = value,
                    "javaOpts" => state.config.java_opts = value,
                    "serverArgs" => state.config.server_args = value,
                    _ => {}
                }
                config::save(&root, &state)?;
            }
            _ => {}
        }
        refresh_all();
        Ok(())
    }

    fn handle_versions(&mut self, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        let root = root_of(ctx)?;
        match event {
            ViewEvent::Select(version) | ViewEvent::Activate(version) => {
                if arg_is_version(&version) {
                    let mut state = config::load(&root);
                    state.config.version = version;
                    config::save(&root, &state)?;
                    refresh_all();
                }
            }
            ViewEvent::Button(id) if id == "refresh" => {
                self.catalog = versions::list_versions();
                refresh_all();
            }
            ViewEvent::Button(id) if id == "install" => {
                let _ = self.command("install", ctx, None);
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
                self.skip_to_end(&root, &paths);
                post(&json!({ "op": "reset" }))?;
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
                self.update_queries(&paths)?;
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

    const ROOT: &str = "/work/meu-projeto";

    fn host() -> MockHost {
        let host = MockHost::install().with_capabilities(&[
            "project.read",
            "storage",
            "events",
            "process:java",
            "process:curl",
            "process:unzip",
            "process:tail",
            "clipboard",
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
        let mut plugin = WildFly::default();
        let configs = plugin.launch_configurations(ROOT);
        host.set_run_configurations(configs.iter().map(|c| c.config.clone()).collect());
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].config.program, "java");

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
            "2026-11-25 10:00:00,000 INFO [org.jboss.as] (main) WFLYSRV0025: started\nHibernate: select u.id from users u where u.name=?\nbinding parameter [1] as [VARCHAR] - [bruno]\n2026-11-25 10:00:02,000 ERROR [org.jboss.as] (main) WFLYCTL0001: boom\n",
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
            "Hibernate: select u.id from users u where u.name=?\nbinding parameter [1] as [VARCHAR] - [bruno]\n",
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
        assert_eq!(sql, "select u.id from users u where u.name='bruno'");
        assert_eq!(host.clipboard().as_deref(), Some(sql.as_str()));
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

    #[test]
    fn install_uses_curl_and_unzip_behind_a_task() {
        let host = host();
        host.on_process("curl", |_args, _| {
            Ok(openidea_plugin::ProcessOutput {
                status: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        });
        host.on_process("unzip", |_args, _| {
            Ok(openidea_plugin::ProcessOutput {
                status: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        });
        let paths = config::paths(ROOT, &config::Config::for_root(ROOT)).unwrap();
        // The ZIP is cached, so only `unzip` runs. The distribution itself is
        // not pre-registered: `install()` must actually invoke the extractor.
        host.add_external_file(&paths.zip, "zip");
        let mut plugin = WildFly::default();
        let home = plugin
            .run_command("install", &host.invocation(), None)
            .unwrap()
            .unwrap();
        assert_eq!(home, paths.home);
        assert!(host.tasks().len() == 1);
        let runs = host.process_runs();
        assert!(runs.iter().any(|r| r.program == "unzip"));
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
        let mut plugin = WildFly::default();
        let out = plugin
            .run_command("deploy", &host.invocation(), None)
            .unwrap()
            .unwrap();
        assert!(out.contains("app.war"));
        assert_eq!(config::load(ROOT).artifact.as_deref(), Some("app.war"));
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
        assert_eq!(state.config.server_args, "-c standalone-full.xml");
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
