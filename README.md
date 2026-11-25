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
  `<plugin_dir>/instances/<project>/wildfly-<version>/`. No `standalone/`
  directory, log, deployment or process is shared.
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
- Installation patches this project's `standalone.xml`: it creates the
  `OPENIDEA_QUERIES` handler (`queries.log`) and the `org.hibernate.SQL`,
  `org.hibernate.orm.jdbc.bind` and `org.hibernate.type.descriptor.sql` loggers.
  `WildFly: Enable queries.log (Hibernate logging)` re-applies the idempotent
  patch.

### 2. Run and Debug

The `launch_configurations` export publishes two configurations per project:

| id | name | effect |
| --- | --- | --- |
| `wildfly-run` | `WildFly <version> (Run)` | starts `java … org.jboss.as.standalone` |
| `wildfly-debug` | `WildFly <version> (Debug)` | the same command + `-agentlib:jdwp=…` and `Debugger::Launch { language: "java" }` |

- `WildFly: Run` → `host::start_run("wildfly-run", …, false)`;
  `WildFly: Debug` → `host::start_run("wildfly-debug", …, true)`, integrated
  with the IDE's Run/Debug tool window (Stop, Rerun, console, and highlighting
  of `ERROR`/`WARN`/`WFLY*` codes).
- If the configuration has not been detected yet (no `pom.xml`,
  `build.gradle`, `build.gradle.kts`, `build.xml`, `wildfly.json` or `.wildfly`
  in the root), the command falls back to a host-owned terminal session that
  survives idle reclaim.
- `run-exited` / `terminal-exited` events update the project's status.
- Debug opens JDWP on `127.0.0.1:<debug_port>`; if the IDE's Java debugger is
  not installed, use _Remote JVM Debug_ on that port.

### 3. Status and deployment

- `Status` is `Stopped`, `Starting`, `Running`, `Stopping` or `Error`, stored per
  project and shown in the **WildFly** view, the status bar (`WildFly: <status>`
  with an action menu) and the log view's status line. `WFLYSRV0025` promotes
  `Starting` → `Running`.
- The **WildFly** view lists each artifact with its state, combining deployment
  scanner marker files (`.deployed`, `.failed`, `.isdeploying`, `.undeployed`, …)
  with `WFLYUT0021`/`WFLYUT0022` events from `server.log`.
- `WildFly: Deploy artifact` finds `.war`/`.ear` files in the project
  (`target/`, `build/libs/`, …) and copies one to `standalone/deployments/`.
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
  including named parameters.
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
| HTTP port | `8080 + offset` | `-Djboss.http.port` |
| Management port | `9990 + offset` | `-Djboss.management.http.port` |
| JDWP port | `8787 + offset` | `-agentlib:jdwp=…address=` |
| Port offset | derived from the project | `-Djboss.socket.binding.port-offset` |
| Bind | `0.0.0.0` | `-Djboss.bind.address*` and `-b` |
| `-Xms` / `-Xmx` | `128m` / `1024m` | JVM memory |
| GC | `g1` | `default`, `g1`, `zgc`, `parallel`, `serial`, `shenandoah` |
| Other JVM options | — | free `-D…`, `-XX:…` (quotes respected) |
| Server arguments | — | after `org.jboss.as.standalone` |

`defaultVersion`, `tailLines`, `pollMs`, `downloadUrl` and `hibernateSource`
are also in `settings.schema.json`. Each change is saved per project and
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
- with more than one configuration it opens a picker, then **shows a summary and
  asks for confirmation** — nothing is applied silently;
- opening the overview shows **one** notification with an _Import_ button when
  `.idea`/`.run` exists and nothing has been imported yet.

Mapped settings: WildFly version from `JBOSS_HOME`/`SERVER_NAME`, `-Xms`/`-Xmx`,
GC flags, `PORT_OFFSET`/`-Djboss.socket.binding.port-offset`, HTTP and management
ports, JDWP port, `PROGRAM_PARAMETERS`, other `-D…`/`-XX:…` flags and the
deployment artifact.

**Deliberately not imported** (and listed in the summary): `JBOSS_HOME` and the
installation path (the plugin keeps its own isolated distribution per project),
an alternative JDK (the approved `java` on PATH is used), credentials and
environment variables. The parser tolerates differences between IntelliJ
versions by scanning all option values for `-X`, `-D` and `jdwp`.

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
| `overview` | Tree: server/status/version/ports/JVM/directory, deployment per artifact, error and query counts + Run/Debug/Stop/Install/Deploy/Refresh/Configure/Import .idea toolbar |
| `logs` | Live `server.log` and `queries.log` with filters + Hibernate queries |
| `errors` | Navigable error list |
| `config` | Startup form |
| `versions` | Version catalogue (select/install) |

## Commands

`WildFly: Overview`, `Run`, `Debug`, `Stop server`, `Status`, `Select version`,
`Download and install version`, `Configure startup`, `Deploy artifact`,
`Live logs`, `Error list`, `Tail server.log`, `Tail queries.log`,
`Hibernate queries`, `Bind query values`, `Convert JPQL query to native SQL`,
`Enable queries.log (Hibernate logging)`, `Import IntelliJ settings (.idea)`
and `Refresh`.

## Capabilities

| Capability | Risk | Why |
| --- | --- | --- |
| `project.read` | low | project root, `.war`/`.ear`, `.idea`/`.run` XMLs |
| `storage` | low | per-project config/status and `run id → project` |
| `events` | low | Run/Debug/terminal completion, periodic refresh |
| `process:java` | high | start the server, `:shutdown`, direct `java` |
| `process:curl` | high | download the distribution |
| `process:unzip` | high | extract the distribution |
| `net:api.github.com` | medium (optional) | live release catalogue |
| `process:tail` | high (optional) | native `tail -f` tabs and logs > 16 MiB |
| `clipboard` | medium (optional) | copy bound/native SQL |

Instance files and directories live under `host::fs::plugin_dir()`, which needs
no `fs.read`/`fs.write`: nothing is written inside the user's project (apart
from reading the artifact to deploy).

## Machine requirements

- **Java** on `PATH` (the server is started directly by `java`, without a
  shell), plus `curl` and `unzip` for installation.
- `java`, `curl` and `unzip` are *pinned* by the IDE when the capability is
  granted; if they are missing then, grant the capability again after
  installing them.

## Known limitations

- Debug needs the IDE's Java debugger (`java-debug`/jdtls); without it the
  server still starts with JDWP and accepts _Remote JVM Debug_.
- Run/Debug configurations from the widget appear in projects with one of the
  marker files; other projects use the terminal (the command is identical).
- JPQL → SQL conversion is heuristic (no JPA metadata).
- IntelliJ import covers only `JBossConfiguration` and startup options; domain
  configurations, credentials and the IDEA installation path are not reused.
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
src/lib.rs               Plugin, Views, LaunchConfigurations, handle_events
src/idea.rs              IntelliJ JBoss/WildFly configuration import
src/config.rs            per-project state, paths, java argv, ports, status
src/versions.rs          catalogue, GitHub releases, download/extract, queries.log
src/logs.rs              log parser, filters, incremental tail, errors, deploy
src/queries.rs           Hibernate queries, binding, JPQL -> SQL
src/i18n.rs              language setting and catalog lookup
src/page.html            sandboxed log UI (filters, queries, actions)
```

All parsing logic is pure and covered by `cargo test` (53 tests); host
integrations are exercised against `MockHost`.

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
