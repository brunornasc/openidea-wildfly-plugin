# WildFly — OpenIDEA plugin

Manage **one isolated WildFly instance per project**, with Run/Debug integrated
into the IDE, status and deployment, live `server.log`/`queries.log`, Hibernate
query binding and a navigable error list.

```sh
cargo test                       # logic, against the SDK's MockHost
openidea-plugin build            # -> dist/plugin.wasm, validated as an installation
openidea-plugin check            # validates plugin.toml and the component
openidea-plugin link             # loads this folder into the IDE (Settings › Plugins)
```

Install the generated folder through _Install Plugin from Disk…_. The
`plugin.toml` declares the commands (available in Find Action before the code
loads), the views and the capabilities the code needs.

---

## What it does

### 1. Per-project WildFly version

- Each **project root** keeps its own state in `host::storage`
  (`wildfly:state:<root-hash>`): version, ports, JVM options, status and the
  deployed artifact. Changing one project never affects another.
- **Instance isolation**: every project extracts the distribution into
  `<plugin_dir>/<project-hash>/wildfly-<version>/`. No `standalone/`
  directory, log, deployment or process is shared. The per-project folder sits
  directly under the plugin data dir because `unzip -d` only creates the leaf
  directory — its parent must already exist.
- **Port isolation**: `port_offset` is derived from the project path
  (`0..390`, steps of 10), so HTTP/management/JDWP are `8080/9990/8787 + offset`.
  Several projects can run at the same time without fighting over 8080/9990.
- **Version list**: `WildFly: Select version` and the **Versions** view query
  `https://api.github.com/repos/wildfly/wildfly/releases` (optional
  `net:api.github.com`) and fall back to a built-in catalogue of `.Final`
  releases (42 → 26), newest first.
- **Download and extract**: `WildFly: Download and install version` uses
  `curl -fL` to fetch `wildfly-<version>.zip` (cached in `<plugin_dir>`) and
  `unzip -q -o` to extract it into the project's directory, behind a
  cancellable IDE task. The ZIP is shared between projects; extraction is not.
- **Install without downloading**: this lives in the **Versions** view — a
  labelled **Install local ZIP** button plus one list entry per ZIP already
  cached in `<plugin_dir>` (`<version> (local ZIP)`). Selecting such an entry
  sets the version and the project's ZIP source at once, so `Install selected
  version` never downloads. `WildFly: Install from local ZIP (no download)`
  also works from Find Action / Tools and lets you type any absolute path to
  another local ZIP. It never calls `curl`, always re-extracts, derives the
  version from the ZIP name and remembers the choice per project, so a plain
  `Install` reuses it too. A global `localZip` setting does the same for every
  project. The `unzip` process reads the file itself, so paths outside the
  plugin directory need no `fs.read` grant.
- Installation patches this project's `standalone.xml`: it creates the
  `OPENIDEA_QUERIES` handler (`queries.log`) and the `org.hibernate.SQL`,
  `org.hibernate.orm.jdbc.bind` and `org.hibernate.type.descriptor.sql` loggers.
  `WildFly: Enable queries.log (Hibernate logging)` re-applies the idempotent
  patch.
- Installation **fails loudly** if `unzip` succeeds but the expected layout
  (`jboss-modules.jar` + `standalone/configuration`) is missing — no more
  "installed but not installed". The overview explains what is missing and
  whether the ZIP is only cached.

### 2. Run and Debug

The `launch_configurations` export publishes the active configuration plus one
Run/Debug pair for every other saved profile:

| id | name | effect |
| --- | --- | --- |
| `wildfly-run` | `WildFly <version> (Run)` | starts `java … org.jboss.as.standalone` |
| `wildfly-debug` | `WildFly <version> (Debug)` | the same command + `-agentlib:jdwp=…,suspend=y`; the debugger attaches to that port |
| `wildfly-profile-<slug>-run` / `-debug` | `<profile> (Run/Debug)` | the same, for an imported profile that is not active |

- `WildFly: Run` → `host::start_run("wildfly-run", …, false)`.
- `WildFly: Debug` → `host::start_run("wildfly-debug", …, false)`: the IDE's
  Java debugger cannot launch a WildFly server (it starts only Application /
  Spring Boot configurations, or attaches to a JDWP agent), so Debug starts the
  server exactly as Run would, but with the JDWP agent in its arguments.
- If the configuration has not been detected yet (no `pom.xml`,
  `build.gradle`, `build.gradle.kts`, `build.xml`, `wildfly.json` or `.wildfly`
  in the root), the command falls back to a host-owned terminal session that
  survives idle reclaim.
- `run-exited` / `terminal-exited` events update the project's status.

#### Debugging, step by step

1. Click **Debug**. The server starts with
   `-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:<debug_port>`
   and the JVM **waits for the debugger** before booting WildFly.
2. The plugin writes (or updates) the **Remote JVM Debug (WildFly)**
   configuration in `.openidea/run.toml` - host `127.0.0.1`, this project's
   JDWP port - so nothing has to be configured by hand, and notifies the port.
3. Start **Remote JVM Debug (WildFly)** in the Run widget: the debugger
   attaches, the server boots and breakpoints hit - including during boot,
   since the JVM waited.
4. While it waits, stop it from the Run tool window: a JVM suspended at the
   JDWP handshake has no management interface, so `jboss-cli` (the plugin's
   Stop) cannot reach it (the plugin says so instead of a cryptic error).

Only the marked block of `run.toml` is managed by the plugin; the rest of the
file is kept exactly as it was.

### 3. Status and deployment

- `Status` is `Stopped`, `Starting`, `Running`, `Stopping` or `Error`, stored per
  project and shown in the **WildFly** view, the status bar (`WildFly: <status>`
  with an action menu) and the log view's status line. `WFLYSRV0025` promotes
  `Starting` → `Running`.
- The **WildFly** view lists each artifact with its state, combining deployment
  scanner marker files (`.deployed`, `.failed`, `.isdeploying`, `.undeployed`, …)
  with `WFLYUT0021`/`WFLYUT0022` events from `server.log`. A marker file is the
  current state; log events only enrich its detail (the last event wins for an
  artifact that exists only in the log).
- Activating a deployment row in the view removes it: it is undeployed from a
  running server through `jboss-cli`, its artifact and marker files are deleted
  from the scanner (`process:rm` on Unix, `process:cmd` on Windows, when
  granted), and the entry is hidden (a "Show N hidden deployment(s)" row brings
  them back). Hidden entries reappear automatically after a new deployment of
  the same name.
- `WildFly: Deploy artifact` finds every `.war`/`.ear` in the project — from
  the project index **and** from classic output paths probed on disk with
  `Project::exists` (the index often hides generated folders like `target/`),
  plus artifact names imported from `.idea/artifacts/*.xml`. It then **always
  opens a picker** so nothing is chosen automatically: real projects have
  several wars and even an EAR, and the picker labels each with its type and
  full path. Enable `autoDeploySingle` to skip the dialog when there is exactly
  one artifact. Success and failure are always notified (view clicks do not
  surface a command's return value or errors).
- `WildFly: Stop server` sends `:shutdown` through `jboss-cli`.

### 4. Live `server.log` with filters

- The **Logs** view (sandboxed HTML) polls incrementally: `logs::read_new`
  keeps the byte offset and line number and reads **only what was appended** —
  `tail -f` semantics without re-sending the whole file. Rotation restarts the
  read.
- Filters: **text** (whole line), **minimum level**
  (ALL/TRACE/DEBUG/INFO/WARN/ERROR/FATAL), **term/code** (`WFLY*` or logger) and
  **case-sensitive**. Filtering runs in the plugin and applies to live lines
  too.
- `WildFly: Tail server.log` opens a native IDE log tab with `tail -F -n 200`
  (optional `process:tail`), togglable to 1000 lines.
- Files above 16 MiB fall back to `tail -n`.

### 5. `queries.log` and Hibernate queries

- The same view shows `queries.log` (or `server.log` when it does not exist —
  configurable through `hibernateSource`: `auto`, `queries.log`, `server.log`).
- `queries::parse_queries` recognises Hibernate 5 (`Hibernate: …`,
  `binding parameter [1] as [VARCHAR] - [value]`) and 6
  (`[org.hibernate.SQL]`, `binding parameter (1: VARCHAR) <- [value]`),
  including **named** parameters (`(:name: VARCHAR) <- [value]`),
  positional (`?N`), nulls, booleans and quote escaping.
- `samples/queries.log` in this repository is a **parser test fixture** only
  (eight queries in all those formats); there is no plugin command for it.
- Each query appears in the **Hibernate queries** tab with its binds and two
  actions:
  - **Binding** replaces `?`, `?N` and `:name` with the logged values, quoting
    strings/dates and using `NULL` for null binds → executable SQL (also copied
    to the clipboard);
  - **Native** converts JPQL/HQL to native SQL (entities → plural
    `snake_case`, `alias.property` → `alias.snake_case`, `select alias` →
    `select alias.*`, keeping `?N`/`:name`).
- Equivalent commands: `WildFly: Hibernate queries`,
  `WildFly: Bind query values` and
  `WildFly: Convert JPQL query to native SQL`.
- `WildFly: Tail queries.log` opens the native tail tab.

> JPQL → native conversion is **heuristic**: without JPA metadata
> (`@Table`/`@Column`) exact table/column names and JOINs must be reviewed. The
> plugin says so in the result.

### 6. Startup configuration

The **Configuration** view (form) and `host::setting*` (Settings › Plugins):

| Field | Default | Used for |
| --- | --- | --- |
| Version | `37.0.1.Final` | no `-D`; distribution directory |
| Existing installation | empty | uses `JBOSS_HOME` instead of the plugin-managed copy |
| HTTP port | `8080 + offset` | `-Djboss.http.port` |
| Management port | `9990 + offset` | `-Djboss.management.http.port` |
| JDWP port | `8787 + offset` | `-agentlib:jdwp=…address=` |
| Port offset | derived from the project | `-Djboss.socket.binding.port-offset` |
| Bind | `0.0.0.0` | `-Djboss.bind.address*` and `-b` |
| `-Xms` / `-Xmx` | `128m` / `1024m` | JVM memory |
| GC | `g1` | `default`, `g1`, `zgc`, `parallel`, `serial`, `shenandoah` |
| Other JVM options | — | free `-D…`, `-XX:…` (quotes respected) |
| Server arguments | — | after `org.jboss.as.standalone` |
| Server profile | `standalone.xml` | which `standalone*.xml` to boot (`-c <name>`) and to open/edit |

`language`, `defaultVersion`, `localZip`, `tailLines`, `pollMs`, `downloadUrl`,
`hibernateSource` and `autoDeploySingle` are also in `settings.schema.json`.
`localZip` is an absolute path to a WildFly ZIP on the machine: when set,
**every** Install skips the download. Each change is saved per project and
applied on the next Run/Debug. Options can also come from an IntelliJ
configuration (below).

### 6.1 Importing IntelliJ settings

IntelliJ IDEA Ultimate (with its bundled WildFly plugin) stores
`JBossConfiguration` executions in `.idea/workspace.xml`
(`<component name="RunManager">`), in `.idea/runConfigurations/*.xml` or in
`.run/*.run.xml`. OpenIDEA's native importer does not know that type, so the
plugin reads it:

- `WildFly: Import IntelliJ settings (.idea)` scans all three locations (in the
  same precedence order as the IDE's importer), ignores templates and temporary
  configurations, and de-duplicates by name;
- **every** configuration is kept as a profile; IntelliJ's selected
  `RunManager` entry becomes the active one (a picker appears only when the
  selection is missing or unknown), then a summary is shown and confirmed —
  nothing is applied silently;
- `WildFly: Choose configuration` switches between the saved profiles later
  without importing again;
- opening the overview shows **one** notification with an _Import_ button when
  `.idea`/`.run` exists and nothing has been imported yet.

Mapped settings: WildFly version from `JBOSS_HOME`/the configuration name,
`-Xms`/`-Xmx`, GC flags, `PORT_OFFSET`/`-Djboss.socket.binding.port-offset`, HTTP
and management ports, JDWP port, `PROGRAM_PARAMETERS` (`-c <profile>` becomes
the **server profile**, `-b` the bind address, the rest become server
arguments), other `-D…`/`-XX:…` flags, the deployment artifact (including the
exact `<file path>`), every `EnvironmentVariables` entry and IntelliJ's
**Before launch** `Maven.BeforeRunTask` list (enabled/disabled, POM and goals).

When IntelliJ points at a `JBOSS_HOME`/startup script, the importer **uses
that installation directly** — including its custom `standalone*.xml`
profiles — and exports `JBOSS_HOME` to the server process, so an existing
WildFly runs without a fresh download. `$PROJECT_DIR$` is expanded; a
`$USER_HOME$` that cannot be resolved inside the plugin sandbox is asked once
through the directory picker (pick the home folder, e.g. `/home/user`),
because Java and the process API do not expand `~`. That home is then used for
every `~` path: the installation, environment values, Maven `-s ~/.m2/…`
goals and artifact paths.

Artifacts also come from **`.idea/artifacts/*.xml`** and from Maven modules:
nested `<module>/target/*.war`/`*.ear` are found by reading `pom.xml` files and
resolving `build/finalName`/properties (a `<module>/<module>-ear/target`
layout is covered by a test). Imported artifact paths are preferred by **Deploy
artifact**; names remain deploy candidates.

Before-launch Maven steps run before the plugin's own **Run**/**Debug**
commands (the IDE's dynamic launch configurations cannot express them yet), and
the imported environment is passed to both the launch configuration and the
terminal fallback.

**Deliberately not imported** (and listed in the summary): an alternative JDK
(the approved `java` on PATH is used) and credentials.

### 6.2 Exporting back to IntelliJ

`WildFly: Export IntelliJ settings (.run)` writes the current per-project
configuration to **`.run/WildFly.run.xml`** — the shared location IntelliJ and
OpenIDEA's own importer both read. It emits a `JBossConfiguration` with
`JBOSS_HOME` (the plugin-managed install or the external one in use),
`VM_PARAMETERS`, `PROGRAM_PARAMETERS` (including `-c <profile>` and `-b`),
`PORT`, `PORT_OFFSET`, the deployment artifact, environment variables and the
before-launch Maven tasks. Because it uses exactly the `option` names the
importer understands, exporting and importing again round-trips (covered by a
test).

- If the file already exists, the command **asks before overwriting** it.
- It needs the optional **`project.write`** capability; without it the command
  explains how to grant it in Settings › Plugins. It writes only that one file.

### 6.3 Choosing and editing the `standalone*.xml` profile

WildFly ships several profiles (`standalone.xml`, `standalone-full.xml`,
`standalone-ha.xml`, `standalone-full-ha.xml`, …). The plugin lists the ones
actually present in `<install>/standalone/configuration/` (and falls back to the
standard list before the distribution is installed):

- The **Configuration** view has a **Configuration (imported from IntelliJ)**
  choice, a **Server profile** choice and an **Open profile in editor** button;
  `WildFly: Choose configuration` switches the whole imported profile, while
  `WildFly: Choose server profile` and `WildFly: Open server profile in editor`
  pick the `standalone*.xml` of the active one.
- The selection is saved per project and passed as `-c <name>` on the next
  Run/Debug (unless `server_args` already contains `-c`/`--server-config`).
- **Open in editor** opens the file when it lives in the plugin's private
  directory or inside the project. A profile elsewhere (an external WildFly
  installation) is opened as a copy inside the project
  (`.wildfly-edit-<name>`): the IDE's editor only opens project/plugin files,
  so the copy is what you edit, and it is copied back to the real file (with
  `process:cp` / `process:cmd`) when you save it. It is the same file the
  `queries.log` handler is installed into, so selecting a different profile
  also moves the Hibernate appender patch there.
- If the profile is missing (version not installed yet) the command explains
  the install step instead of failing obscurely.

### 7. Error list from `server.log`

- `logs::parse_log` understands the WildFly/JBoss format (date/time, level,
  `[logger]`, `(thread)`, `WFLY…:`/`MSC…:` codes) and ISO timestamps; stack
  trace lines are grouped with the preceding error.
- The **Errors** view lists `ERROR`/`FATAL` entries (line, time, code, message).
  Clicking opens `server.log` at the exact line (`host::open_location`).
- `WildFly: Error list` reveals the view; the **WildFly** view shows the count.
- IDE console rules highlight `ERROR`/`FATAL`/`WARN` lines and `WFLY*` codes in
  Run/Debug output.

---

## Views

All grouped in the bottom **WildFly** tool window:

| View | Contents |
| --- | --- |
| `overview` | Tree: server/status/version/ports/JVM/directory (with install diagnostics), deployment per artifact + a clickable **Deploy artifact…** row, error and query counts. Toolbar: Run/Debug/Stop/Install/**Deploy** (labelled text)/Refresh/Configure/Import .idea/Export .idea/Server profile. **Configure shows the form inline** in this tab (grouped-tab `reveal_view` is not reliable), with Back/Reset/Open profile buttons. |
| `logs` | Live `server.log` and `queries.log` with filters + Hibernate queries |
| `errors` | Navigable error list |
| `config` | Startup form (incl. server profile choice) + Open profile in editor |
| `versions` | Release catalogue, **local ZIP entries** (`<version> (local ZIP)`), and the **Install local ZIP** / Install selected / Refresh catalog buttons |

## Commands

`WildFly: Overview`, `Run`, `Debug`, `Stop server`, `Status`, `Select version`,
`Download and install version`, **`Install from local ZIP (no download)`**
(also a button in the Versions view), `Configure startup`, `Deploy artifact`,
`Live logs`, `Error list`,
`Tail server.log`, `Tail queries.log`, `Hibernate queries`, `Bind query values`,
`Convert JPQL query to native SQL`, `Enable queries.log (Hibernate logging)`,
`Import IntelliJ settings (.idea)`, `Export IntelliJ settings (.run)`,
`Choose configuration (imported from IntelliJ)`,
`Choose server profile (standalone*.xml)`, `Open server profile in editor`
and `Refresh`. The most-used ones (`Install from local ZIP`, `Deploy`,
`Live logs`, `Error list`) are also in the **Tools** menu; Deploy is a labelled
toolbar button and a clickable tree row.

## Capabilities

| Capability | Risk | Why |
| --- | --- | --- |
| `project.read` | low | project root, `.war`/`.ear`, `.idea`/`.run` XMLs |
| `storage` | low | per-project config/status and `run id → project` |
| `events` | low | Run/Debug/terminal completion, periodic refresh |
| `process:java` | high | start the server, `:shutdown`, direct `java` |
| `process:curl` | high | download the distribution (skipped when a local ZIP is used) |
| `process:unzip` | high | extract the distribution, including local ZIPs |
| `process:mvn` | high | imported IntelliJ **Before launch** Maven tasks |
| `net:api.github.com` | medium (optional) | live release catalogue |
| `fs.read:~`, `fs.read:/media` | high (optional) | list every `standalone*.xml` of an existing install (including one symlinked to a mounted disk) and read its logs |
| `process:tail` | high (optional) | native `tail -f` tabs and logs > 16 MiB |
| `process:cp` | high (optional) | copy a `JBOSS_HOME` and deploy to an external install (Unix) |
| `process:robocopy` | high (optional) | the same on Windows |
| `process:rm` | high (optional) | remove a deployment and its scanner markers (Unix) |
| `process:cmd` | high (optional) | the same on Windows (`cmd /c del`) |
| `clipboard` | medium (optional) | copy bound/native SQL |
| `project.write` | high (optional) | export `.run/WildFly.run.xml` to IntelliJ |

Instance files and directories live under `host::fs::plugin_dir()`, which needs
no `fs.read`/`fs.write`. With an external installation, optional `fs.read:~`
lets the plugin list its `standalone*.xml` profiles and read its logs; without
it only the current/standard profiles are offered and log reads fall back to
`process:tail`. Deploy/copy use `process:cp`/`process:robocopy`. The only
file the plugin writes inside the project is
`.run/WildFly.run.xml` during an explicit export (and only after confirmation
when it already exists). Nothing else in the user's project is modified.

## Machine requirements

- **Java** on `PATH` (the server is started directly by `java`, without a
  shell), plus `curl` and `unzip` for installation. With a local ZIP, `curl`
  is never invoked. **Maven** is needed only when imported before-launch tasks
  exist; `cp`/`robocopy` only when copying or deploying to an external install.
- `java`, `curl` and `unzip` are *pinned* by the IDE when the capability is
  granted; if they are missing then, grant the capability again after
  installing them.
- `unzip -d` creates only the leaf directory: the per-project folder therefore
  lives directly under `host::fs::plugin_dir()` (which always exists). Do not
  reintroduce an intermediate directory without creating it first.

## Troubleshooting

### "Started (with errors)" / `WFLYSRV0026`

`WFLYSRV0025` is a clean boot; `WFLYSRV0026` means the server **did start** but
some services failed. The plugin recognises both, sets the status to
**Running**, stores a boot warning (shown in the overview and the status line)
and sends one warning notification. Previously only `0025` was handled, so a
boot with errors stayed `Starting` forever and looked like the server never
came up.

### WildFly 42 + Infinispan `No marshaller registered for Protobuf type`

On a fresh `standalone.xml`, WildFly 42.0.0.Final can log:

```
WFLYCTL0013: Operation ("add") failed - address: ([("subsystem" => "infinispan"), ("cache-container" => "web")])
java.lang.IllegalArgumentException: No marshaller registered for Protobuf type java.util.LinkedHashMap
... 2 services failed ... WFLYSRV0026: WildFly 42.0.0.Final started (with errors)
```

This is an upstream Infinispan/Protostream regression in the `web`/`ejb`
clustering cache containers — **not** the plugin: the only change this plugin
makes to `standalone.xml` is adding the `OPENIDEA_QUERIES` logging handler and
three Hibernate loggers (verifiable with a diff against the ZIP). The server
still starts, the management interface listens and a local `.war` is deployed
(`WFLYSRV0010` / `WFLYUT0021`).

Options, in order of preference:

1. **Ignore it** for local development: the failed services are distributed
   session/SFSB caches, irrelevant to a single-node test WAR.
2. Use a different WildFly release from the **Versions** view (e.g.
   `41.0.1.Final` or `37.0.1.Final`) and install again.
3. Align `JAVA_HOME` with the JDK on `PATH` — a `JAVA_HOME` pointing at a
   different JDK (or at a `bin` directory) than the `java` the plugin launches
   can produce confusing marshalling behaviour.

### Errors view rows overlapping

`ListItem` renders `label` and `detail` on the same row. Long stack-trace
messages plus a three-part detail used to wrap into each other. Labels are now
clipped to 100 characters on one line and the detail is just
`line N · HH:MM:SS`.

## Known limitations

- Debug needs the IDE's Java debugger (`java-debug`/jdtls); without it the
  server still starts with JDWP and accepts _Remote JVM Debug_.
- Run/Debug configurations from the widget appear in projects with one of the
  marker files; other projects use the terminal (the command is identical).
- JPQL → SQL conversion is heuristic (no JPA metadata).
- IntelliJ import covers only `JBossConfiguration` and startup options; domain
  configurations, credentials and the IDEA installation path are not reused.
  Export needs the optional `project.write` grant and writes one shared file.
- `queries.log` depends on the handler in `standalone.xml`; applications using
  another appender may write to `server.log` (automatic fallback).
- Logs above 16 MiB need `process:tail` for complete reading.

## Code layout

```
plugin.toml              commands, views, capabilities, settings, runConfigurations
settings.schema.json     global settings
locales/pt-BR.json       English source -> Portuguese translation
icon.svg / icon-dark.svg horizontal official logo (light / dark)
icon-sidebar.svg         square bird sidebar icon
samples/queries.log      Hibernate query fixture, used only by the parser tests
src/lib.rs               Plugin, Views, LaunchConfigurations, handle_events
src/idea.rs              IntelliJ import/export, .idea/artifacts discovery
src/config.rs            per-project state, paths, java argv, ports, profiles, status
src/versions.rs          catalogue, GitHub releases, download/extract, queries.log
src/logs.rs              log parser, filters, incremental tail, errors, deploy
src/queries.rs           Hibernate queries, binding, JPQL -> SQL
src/i18n.rs              language setting and catalog lookup
src/page.html            sandboxed log UI (filters, queries, actions)
```

All parsing logic is pure and covered by `cargo test` (100 tests); host
integrations are exercised against `MockHost`. There are regression tests for
"a successful `unzip` that produces no WildFly layout must fail loudly", for
"a failed view deploy must show an error notification", for selecting a WAR
vs an EAR in a multi-artifact project, for compact error rows and for
`WFLYSRV0026` being reported as Running with a warning.

## Language

The plugin's text is in English by default and follows the IDE's language when
the IDE is set to Portuguese (Brazil). A **Plugin language** setting can pin it
to `auto`, `en-US` or `pt-BR`. The translation lives in `locales/pt-BR.json`: the
IDE translates the manifest and view text, while the plugin uses the same
catalog for the text it builds itself (errors, notifications and the HTML page).

## Icon and trademark

`icon.svg` and `icon-dark.svg` use the official WildFly wordmark (light and
reverse variants) from the Commonhaus Foundation artwork repository, optimised
with SVGO to fit the 16 KiB icon limit and adapted to the OpenIDEA SVG
sanitizer. `icon-sidebar.svg` is the square bird, vectorised from the PNG the
plugin author supplied, because the manifest only accepts SVG and rejects
embedded bitmaps.

> **Trademark note:** WildFly and the WildFly logo are trademarks of the
> WildFly project / [Commonhaus Foundation](https://www.commonhaus.org/). Use
> here is strictly nominative, to identify the server this plugin manages, and
> does **not** imply endorsement, sponsorship, official affiliation or
> association. See the [Commonhaus trademark policy](https://www.commonhaus.org/policies/trademark-policy/).
