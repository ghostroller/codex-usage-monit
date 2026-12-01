# codex-usage-monit

**English** · [简体中文](README.zh-CN.md)

[![CI](https://github.com/ghostroller/codex-usage-monit/actions/workflows/ci.yml/badge.svg)](https://github.com/ghostroller/codex-usage-monit/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/ghostroller/codex-usage-monit)](https://github.com/ghostroller/codex-usage-monit/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**Codex usage monitoring, entirely in your terminal.**

`codex-usage-monit` tracks Codex quota windows, reset times, reset credits, tasks, turns, models, locally observed token usage, API-equivalent model-call cost, and usage history. Run it as an interactive TUI, or use its non-interactive CLI to produce plain text or JSON for scripts, cron jobs, and CI.

It is local-first and terminal-native: no desktop application, browser, external database service, or listening port is required. The TUI works as a standalone process; an optional per-user background recorder can keep quota history continuous while the TUI is closed. Prebuilt binaries run on Windows, macOS, and Linux, including headless development servers over SSH.

## TUI preview

[![Codex usage monitor TUI overview in a 120 by 40 dark terminal](docs/assets/tui/overview-dark-120x40.svg)](docs/assets/tui/overview-dark-120x40.svg)

_Deterministically rendered from the integration-test fixture. Local and hosted verification check that this preview matches the current TUI._

## Highlights

- **Account usage at a glance** — See used/remaining percentages, all available quota buckets, and server-reported reset times.
- **Reset-credit details** — See the authoritative available count plus grant and expiry times when the server returns per-credit details.
- **Expiry reminder** — The weekly Overview gauge warns when the earliest fully known available reset credit expires before the ordinary Codex weekly reset, with the exact local expiry time.
- **Local usage breakdown** — Explore tasks, turns, models, token totals, and token share for the current 5-hour or weekly reset cycle.
- **API-equivalent model cost** — Value locally observed model tokens at current API rates with exact fixed-point math, long-context ranges, and explicit priced coverage; non-model tool charges are excluded.
- **Usage trends** — Record server remaining quota, weekly local tokens, low-confidence weekly estimates, and 15-minute token/estimate buckets in local state.
- **Project usage summary** — Rank projects for the current cycle, last 7 days, or last 30 days; expand a compact project/session/user-turn tree and compare token, estimated credit-rate, or API-equivalent usage with ranked bars and a project-colored stacked-area chart from 1-day down to 1-hour buckets. Usage from an exactly linked subagent subtree is folded into the user turn that spawned it.
- **Opt-in multi-machine history** — v0.4 lets one central machine pull normalized usage deltas from individually allowlisted SSH hosts, retain source identity, and merge only explicitly mapped projects and evidence-backed session replicas.
- **Optional background recorder** — Keep collecting while the TUI is closed with launchd, systemd user services, or Windows Task Scheduler; no administrator account is required.
- **Interactive terminal UI** — Filter, search, switch scopes, expand task trees, inspect turns/models, and resume tasks without leaving the terminal.
- **Scriptable CLI** — Export the same Summary, Trends, and unified health data used by the TUI as human-readable text or stable camelCase JSON, select snapshot sections, and filter turns by thread.
- **Server-friendly** — Works in SSH, tmux, and Zellij sessions; Linux release binaries are static musl builds with no host glibc dependency.
- **Read-only collection, explicit session deletion** — Reads local Codex data and account gauges without reading `auth.json` or consuming reset credits. Confirmed deletion from session details preserves usage before calling Codex.
- **Low-overhead refreshes** — Uses a persistent incremental cache and event-driven TUI updates to avoid repeatedly parsing unchanged rollouts.

## Installation

### Install a release binary

The shell installer supports macOS and Linux on x86_64 and ARM64. It checks `SHA256SUMS` and the shared `release-manifest.json`, then installs the complete application into a managed version directory. The default command entry is `~/.local/bin/codex-usage-monit`; installation requires no `sudo`.

```bash
curl --proto '=https' --tlsv1.2 -fsSLO \
  https://github.com/ghostroller/codex-usage-monit/releases/latest/download/install.sh
sh install.sh
```

You can inspect `install.sh` before running it. The installer adds its directory to PATH for common POSIX shells when it can do so safely; otherwise it prints the exact PATH command to run manually.

Useful installer options:

```bash
# Install a specific release
sh install.sh --version vX.Y.Z

# Choose the destination
sh install.sh --install-dir "$HOME/bin"

# Leave shell profiles unchanged
sh install.sh --no-modify-path
```

For an application-managed installation, update the CLI and any existing recorder together:

```bash
codex-usage-monit update
codex-usage-monit update --version X.Y.Z
codex-usage-monit update status --format json
```

`update` defaults to the latest official Release and `--scope node`. Use `--scope sync` to update the synchronization executable and existing recorder while preserving the CLI entry. `--install-dir DIR` selects the initial managed CLI directory; `--adopt` explicitly migrates an existing standalone, manually installed CLI. On first registration, the updater selects the existing CLI found in the target process's PATH before falling back to the default directory. Package-manager locations, including Cargo and Homebrew, are rejected even with `--adopt`: update those installations through their original manager. `--bundle-dir DIR` selects an explicitly trusted local release bundle instead of a download and cannot be combined with `--version`.

Rerunning the shell installer uses the same updater, including migration of a prior manual CLI at the chosen destination. It preserves recorder options, data paths and enabled state, and verifies an enabled recorder's new heartbeat. It does not create a missing service. Restart any already-open TUI after updating. Older binaries without `update` need the new release's installer first; existing old Releases and their installers remain available.

The command entry is a stable launcher that reads a version selection from `installation.json`, not a symlink that the service follows. The recorder uses an immutable version's absolute path. This lets subsequent Windows updates change the selection without overwriting a running launcher; the first migration of an old Windows executable can still require closing it. Installation roots, PATH diagnostics and recovery are described in [application updates](docs/remote-updates.md).

On 64-bit Windows, run the user installer from PowerShell. It verifies the release manifest and executable, creates a managed installation, and registers its command directory in your user `PATH`; no administrator account is needed:

The Windows PowerShell installer is included in v0.5.2 and later releases. Use a matching installer and application version when installing from a local release bundle.

```powershell
Invoke-WebRequest -UseBasicParsing -Uri 'https://github.com/ghostroller/codex-usage-monit/releases/latest/download/install.ps1' -OutFile .\install.ps1
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\install.ps1
& "$env:LOCALAPPDATA\codex-usage-monit\bin\codex-usage-monit.exe" --version
```

Reopen your terminal application before using the bare `codex-usage-monit` command. Add `-Recorder on-logon` to install the current user's background recorder, or `-NoModifyPath` to keep PATH unchanged. Version pinning, offline bundles, repair, uninstall, and the separate administrator-managed server mode are documented in the [Windows installation guide](docs/windows-installation.md).

### Install from source

The repository pins Rust 1.97.0.

```bash
git clone https://github.com/ghostroller/codex-usage-monit.git
cd codex-usage-monit
cargo install --locked --path .
codex-usage-monit
```

For a repository-local build instead:

```bash
cargo build --locked --release
./target/release/codex-usage-monit
```

On Windows, the repository-local binary is `.\target\release\codex-usage-monit.exe`.

## Quick start

Start the interactive TUI:

```bash
codex-usage-monit
```

Print account limits and reset times:

```bash
codex-usage-monit limits
```

Export a compact JSON snapshot:

```bash
codex-usage-monit snapshot --format json --compact
```

Run on a remote development server with a pseudo-terminal:

```bash
ssh -t dev-server codex-usage-monit
```

For local history, run the monitor as the same Unix user that runs Codex. If the data belongs to another location, pass `--codex-home`:

```bash
codex-usage-monit --codex-home /path/to/.codex
```

The live account gauges require an installed, signed-in Codex CLI, whose App Server this program queries. Local rollout monitoring still works without Codex Desktop. If the App Server is unavailable or network access is intentionally disabled, use offline mode:

```bash
codex-usage-monit --offline snapshot --format json --compact
```

Offline quota data comes from the newest usable snapshot in local rollouts and is marked stale/partial when appropriate.

## Usage

Running `codex-usage-monit` without a subcommand starts the TUI. One-shot subcommands are intended for shell scripts and automation.

| Command | Purpose |
| --- | --- |
| `snapshot` | Print a complete snapshot or selected sections. |
| `limits` | Print account quota windows and reset credits. |
| `tasks` | Print recent tasks. |
| `turns` | Print turns, optionally for one thread. |
| `models` | Print model usage for the preferred current quota window. |
| `attribution` | Print quota-attribution and data-quality details. |
| `windows` | Print task, turn, and model usage for every current reset cycle. |
| `summary` | Print the TUI's history-backed project/session/turn Summary. |
| `trends` | Print the TUI's quota and local-usage trend series. |
| `health` | Print unified snapshot, history, recorder, and service health. |
| `record` | Continuously record local and account history without opening the TUI. |
| `service` | Install, upgrade, inspect, or remove the optional per-user recorder. |
| `update` | Update the managed application and existing recorder, or inspect them with `update status`. |
| `remote` | Configure, inspect, deploy agents, test, and synchronize explicitly allowlisted SSH machines. Available in v0.4. |
| `debug-startup` | Profile both the TUI's placeholder first frame and its initial data-ready work without entering interactive mode. |

The one-shot data commands support `--format text|json` and `--compact`, which writes JSON on one line instead of pretty-printing it. `debug-startup` instead provides `--width` and `--height` for its headless render. The snapshot-family commands (`snapshot`, `limits`, `tasks`, `turns`, `models`, `attribution`, and `windows`) plus `summary` and `trends` accept `--long-context` to select the optional Longx estimate for that invocation; the default remains the base estimate, and API-equivalent cost never changes.

```bash
# Only selected snapshot sections
codex-usage-monit snapshot \
  --section limits \
  --section tasks \
  --format json

# Turns from one Codex thread
codex-usage-monit turns \
  --thread 019abcde-0000-7000-8000-000000000000 \
  --format json

# Account limits in a shell pipeline
codex-usage-monit limits --format json | jq '.limits'

# Redact titles and omit message previews in output and new cache entries
codex-usage-monit --redact-content tasks --format json
```

`jq` is optional and is only used in the pipeline example above.

### History-backed and health reports

`summary` and `trends` call the same report builders as their TUI views, so range boundaries, reset-cycle selection, estimates, coverage, and partial markers have one definition in both interfaces. `health` combines the snapshot diagnostics shown under Other with history, recorder, and background-service status.

```bash
# Project/session/turn usage; canonical values are shown below
codex-usage-monit summary \
  --range 30d \
  --grain 6h \
  --metric estimated \
  --long-context \
  --format json \
  --compact

# The current aligned 24-hour Trends window is offset 0; 1 selects the prior window
codex-usage-monit trends --day-offset 1 --long-context --format json

# Unified diagnostics, suitable for automation
codex-usage-monit health --format json --compact
codex-usage-monit service status --format json --compact
```

`summary --range` accepts `cycle`, `7d`, or `30d`; `--grain` accepts `1d`, `12h`, `6h`, `3h`, or `1h`; and `--metric` accepts `tokens`, `estimated`, or `api-equivalent`. `trends --day-offset` accepts `0` through `7`. The `summary`, `trends`, and `health` commands each accept `--history-dir <DIR>` to override the platform history location. Summary calendar buckets use the host's real local offset at each timestamp, including DST changes; its JSON `window` stays RFC 3339 UTC while bucket `startsAt` values are local wall-clock times. Trends observations and 15-minute interval bounds remain exact RFC 3339 timestamps and are displayed in local time by the TUI.

The valid `snapshot --section` values are `limits`, `tasks`, `turns`, `models`, `attribution`, `windows`, and `health`. The snapshot `health` section covers collection health only; use the dedicated `health` command for the unified snapshot/history/recorder/service report. The TUI's top-level tabs are **Overview**, **Trends**, **Summary**, **Other**, and **Settings**.

`turns` and the TUI Overview's session and turn details show estimated output speed from local rollout request timings. Requests whose start becomes ambiguous during inter-agent communication are skipped. Session and turn details also show combined output speed when linked local subagents have usable timings. The turn rate uses the child turns explicitly attributed to that turn, and the combined rates count overlapping request time once.

JSON exposes the own per-turn rate in `turns[].estimatedOutputSpeed` and the combined rates in `turns[].estimatedOutputSpeedWithSubagents` and `tasks[].estimatedOutputSpeedWithSubagents`. These include `tokensPerSecond`, `requestCount`, `outputTokens`, and `durationMs` for the included requests. The timed spans include first-token wait.

### Remote machine usage sync (v0.4)

v0.4 can use a central machine to pull normalized aggregate history, bounded session facts, and a compact Overview snapshot from another machine over the system OpenSSH client. The remote runs the same executable as a short-lived exporter; it does not need a listening port, database, or resident remote service, and raw rollout JSONL is not copied to the center. Current account quota gauges and reset credits still come only from the central machine. Recorded quota remaining history also synchronizes, and Settings → Remote sources → **O Same account quota** explicitly opts a source into the merged account history. Keep this off for other accounts; the default is off.

Remote sync is fail-closed and opt-in at two levels. The application never enumerates or connects every host in SSH config. `add` only creates one disabled, unpaired allowlist entry and does not connect; `pair`, `test`, and manual `sync` contact exactly the ID named by the user. Automatic sync starts only after that host is paired, its per-host switch is enabled, and the global switch is enabled:

```bash
# Both machines need a compatible codex-usage-monit on PATH.
# dev-server is an existing system OpenSSH config alias.
codex-usage-monit --redact-content remote add buildbox --ssh-host dev-server
codex-usage-monit --redact-content remote pair buildbox
codex-usage-monit --redact-content remote test buildbox

# A one-off pull does not change automatic-sync settings.
codex-usage-monit --redact-content remote sync buildbox

# These two explicit switches opt this one host into recorder scheduling.
codex-usage-monit remote enable buildbox
codex-usage-monit remote config --auto-sync true
codex-usage-monit --redact-content record
```

Remote previews are redacted by default; the center's TUI, reports and recorder must use the same policy, hence `--redact-content` above. Opening the TUI alone does not start automatic SSH collection. For prerequisites, background setup, preview opt-in, source selection and troubleshooting, follow the [SSH usage guide](docs/remote-usage.md).

Use `remote inspect HOST` to compare versions, source build IDs and data protocols.
Settings → **B Update node** opens a scope selector: **Sync components** updates
the exporter and existing recorder; **Node application** also updates the remote
user's managed CLI. The CLI equivalents are `remote deploy HOST --scope sync`
(the default) and `remote deploy HOST --scope node`. A manual CLI needs explicit
`--adopt` or **Adopt manual CLI**; package-manager installations are preserved.
The TUI remembers the scope per host, but never remembers adoption permission.

Both scopes download the official Release matching this center's exact build and
use the same target-machine updater as local `update`. They preserve the source
pin and recorder configuration. Service, CLI and verification-sync outcomes are
reported separately; see [update recovery](docs/remote-updates.md). During rapid
iteration we **do not support older data protocols or downgrade negotiation**.
Unpublished builds require the explicit development-only `remote deploy-dev HOST
--bundle-dir DIR --scope sync|node` path; official deployment never falls back to
uploading a local executable. See [deployment and version policy](docs/remote-usage.md#version-policy-during-rapid-iteration).

If the recorder uses a non-default history location, pass that same source-aware directory to stateful remote commands, for example `codex-usage-monit --redact-content remote --history-dir /srv/codex-state/history-v1 sync buildbox`. Pairing, unpairing/removal, retained-source management, and manual sync then share the recorder's exact persistence domain instead of silently using the platform default. The TUI and service commands use the state-root override described in the guide.

Production history uses SQLite at `history-v2/{profile}/history.sqlite3`; the existing `history-v1` CLI path remains a binding name. Initialization retains old sampled quota, source policy, local revision high-water marks, and unfinished source-purge intent. The purge intent is user control state: an interrupted deletion must keep blocking re-pairing even if its source metadata was already removed. Identity and configuration files stay in place; other derived history is rebuilt through existing collection, bounded Summary backfill and SSH bootstrap as needed, without a full historical parse at startup. Missing/corrupt active databases and unsupported initialization receipts fail closed, with no automatic empty rebuild or file-history fallback. The current schema is version 2; earlier schema-1 development databases and full-migration receipts are unsupported and are not automatically deleted. This does not prevent retaining sampled quota from older file-based releases. Full deduplication and the remote protocol remain; see the [storage plan and current verification status](docs/storage-rewrite-execution-plan-2026-10-02.zh-CN.md#73-sqlite-唯一后端与按需重建).

Weekly history distinguishes an unused window's rolling reset estimate from an established reset, including when a local call arrives before the account gauge refreshes. Reset schedules may change within a week; reads bound projection work rather than imposing a fixed cycle count. These corrections leave stored history intact. If weekly projection cannot complete, a diagnostic explains why weekly totals and quota estimates are unavailable; account quota, 15-minute token history, and independently reconciled Summary/Overview totals remain usable. Storage and replica-reconciliation failures still stop the affected query.

The same per-host controls and explicit project mappings are available under **Settings**. Git evidence remains a suggestion that must be accepted; unmapped instances are listed separately and can be multi-selected for an explicit manual merge, while Split reverses logical membership. Overview uses two local layers after a sync: source-aware unified history supplies replica-deduplicated task/turn rows and 5-hour/weekly window usage, independently of the Summary/Trends source selector, while a bounded live snapshot supplies recent status and metadata. The live layer contains active/uncertain tasks plus terminal rows from the latest 24 hours; a semantic revision handshake sends at most 128 tasks, 512 turns, and 64 KiB of live content only when it changed. Unchanged polls carry the revision alone, and a missing local baseline forces a full replacement. Remote rows are read-only and become `STALE` after 15 minutes without a successful refresh. A live cumulative task/turn counter is never substituted for missing 5-hour or weekly history; incomplete historical coverage remains an explicit lower bound instead.

The rolling bandwidth budget is per configured source: automatic bulk transfer pauses at 150 MiB per 24 hours and ordinary automatic transfer pauses at 250 MiB. The scheduler uses one worker and connects to at most one host at a time, but explicitly enabling several hosts still makes the total allowance scale linearly. Enable only the hosts you want polled. Excluding a retained source removes it from **All** and replica authority calculations without deleting it; selecting that exact source in Summary or Trends still opens its inspect-only data and labels it `EXCLUDED`.

If the application cannot prove that an SSH process tree and its inherited pipes were fully reclaimed, **Other** reports a `process-pause` and automatic sync for that exact host remains stopped across restarts. Editing that host or completing an explicit manual test/sync successfully clears the pause. On Unix, a user-defined `ProxyCommand` that deliberately escapes its process group may be impossible to kill from the parent; the monitor still bounds its own readers and does not keep retrying it automatically.

Removing an SSH connection does not delete retained history; `remote source list/include/exclude/purge` manages detached source data separately. SSH authentication, host-key policy, `IdentityFile`, ports, and `ProxyJump` remain system OpenSSH responsibilities. Remote sync requires v0.4 endpoints; see the [SSH usage guide](docs/remote-usage.md) and [protocol design](docs/v0.4-remote-usage-sync-design.md).

### Continuous history recording

The TUI records history while it is open. Local token buckets can usually be reconstructed from rollout files after a restart, but server quota gauges cannot be recovered retroactively. To keep the remaining-quota line continuous while the TUI is closed, install the optional user-level recorder:

```bash
codex-usage-monit service install
codex-usage-monit service status
```

The installer uses a LaunchAgent on macOS, a `systemd --user` unit on Linux, and a least-privilege current-user Task Scheduler task on Windows. For online recording it registers absolute paths for both the running monitor and the Codex executable, preserves the install-time collection options, `PATH`, and the exact remote-sync configuration file selected at installation, and starts `record --foreground`. This also preserves a `CODEX_USAGE_MONIT_CONFIG_DIR` override after the installing shell exits. The application does not daemonize itself. Use `--codex-bin <FILE>` before `service install` to override automatic Codex discovery; an offline recorder does not require Codex. The Windows task is isolated by user SID, has no 72-hour execution limit, may run on battery power, and restarts after failures. Registration is always explicit and can be removed without deleting history:

```bash
codex-usage-monit service uninstall
```

Windows tasks run through an embedded, version-bound GUI host that starts the recorder without a console and supervises its process tree. `service start` enables automatic starts and starts recording; `service stop` disables automatic starts and stops recording. `service restart` requires an enabled registration, while `service repair` preserves its enabled/disabled state and resumes the existing upgrade workflow. `service status --format json` separates manager state, heartbeat health, and `waiting_for_logon`. The default Windows task requires the same user to remain logged in; SSH access alone does not satisfy that condition. See the [Windows guide](docs/windows-installation.md) for server mode and recovery.

Use `update` for an application upgrade; it coordinates an existing service automatically. Use `service upgrade` when applying an already prepared executable to the recorder alone. Run `service install` again when intentionally changing `--codex-home`, Codex executable location, or collection options. Because each platform exposes one recorder registration per user, service changes and pending SQLite history initialization share one current-user-global gate even when custom history directories differ. Before touching the manager, the installer writes a durable cutover blocker, removes any stale trust marker, disables and stops the previous managed recorder, and verifies that no separate foreground recorder owns the target history. Every new definition contains both the source-aware protocol and a deterministic identity derived from the executable, complete recorder arguments, and install-time environment. The installer binds the exact on-disk definition to the manager's loaded identity, verifies it again immediately before clearing the blocker, and only then permits the recorder to start. Linux units and Windows tasks remain inactive during this check; launchd must load a job before exposing its loaded arguments, so the installer keeps the target history's recorder lock until trust is complete and any eager launch attempt fails before it can write history. This also makes an old binary at the same path reject the new service command instead of becoming a legacy writer. A failed replacement never restores an older auto-start definition; trust, blocker-clear, and registration failures all enter verified cleanup, and an unproven cleanup leaves the blocker in place without a timeout. A dormant or changed registration without the matching trust record blocks first-time initialization and crash recovery, while an already-active v2 history does not query the service manager again. Concurrent mutation by a pre-v0.4 installer or an administrator is outside the supported cutover protocol; the final recheck narrows that unavoidable cross-version window and fails closed when it observes a change. If no managed registration exists but a recent foreground-recorder status remains, installation and uninstallation also fail closed until that process is stopped. A LaunchAgent belongs to the logged-in macOS GUI user. A systemd user unit normally follows the user's login session unless lingering is enabled. The Windows task uses an interactive user token and therefore runs while that user is logged in. On a headless host whose user session does not persist, enable the platform's supported user-service persistence or use an existing supervisor.

On systems without a supported service manager, run the recorder under tmux, Zellij, or another supervisor:

```bash
codex-usage-monit record --foreground
```

### Common options

Global options should appear before the subcommand.

| Option | Meaning |
| --- | --- |
| `--codex-home <DIR>` | Read a custom Codex data directory instead of `$CODEX_HOME` or `~/.codex`. |
| `--codex-bin <FILE>` | Use a specific Codex executable for App Server collection; service installation pins its resolved absolute path. |
| `--days <N>` | Scan rollouts from the last N days; default: `7`. |
| `--max-files <N>` | Scan at most N rollout files; default: `500`. |
| `--active-grace-minutes <N>` | Freshness window used to infer active task state; default: `5`. |
| `--offline` | Do not query the App Server; use local fallback data. |
| `--redact-content` | Replace titles with `[redacted]`, omit message previews, and use separate redacted cache and history namespaces. |
| `--no-rollout-cache` | Disable the persistent parsed-rollout cache. |
| `--theme dark|light` | Choose the TUI theme. `bright` is accepted as an alias for `light`. |
| `--startup-log <FILE>` | Write startup timing events as JSONL. |
| `--perf-log <FILE>` | Write runtime performance events as JSONL. |
| `--trace-log <FILE>` | Write opt-in, per-operation diagnostic traces as JSONL. |
| `--log-file <FILE>` | Append application warnings/errors as JSONL; TUI defaults to a session file under the state directory's `logs` folder. |
| `--log-level <LEVEL>` | Application log threshold: `off`, `error`, `warn` (default), `info`, or `debug`. |

Run `codex-usage-monit --help` or `codex-usage-monit <command> --help` for the complete option list.

## Interactive TUI

The **Overview** tab combines account limits with Tasks, Turns, Models, and the token-only API-equivalent cost of model calls observed across all included sources. Its weekly quota gauge also shows an expiry reminder when a fully known available Codex reset credit expires before the current server-defined weekly reset. **Trends** shows remaining quota, weekly local token and estimate trajectories, and 15-minute bars. **Summary** ranks project usage for the current cycle, 7 days, or 30 days and provides a collapsed project/session/user-turn tree, top-project bars, and a non-cumulative stacked-area chart colored by project. A turn row includes that root turn's own model usage plus all descendants of a subagent branch that was exactly spawned by that turn; unavailable legacy links remain in a compact `Unassigned delegated usage` row instead of being guessed from timestamps. The wide layout keeps the tree and ranking side by side above a full-width chart. Cycle the chart through local `1d`, `12h`, `6h`, `3h`, and `1h` buckets; it defaults to the top six projects plus `Other`, or can show all projects. Summary preserves the selected range, metric, chart grain, and project-set preference across restarts. Click or drag across an uncompressed plot to inspect an exact time bucket, or use Inspect with keyboard navigation. Exact inspection is disabled when a long fine-grained series must be compressed to fit the terminal. Each project's stable color is reused for its tree swatch, ranking bar, legend marker, and chart area. The chart labels complete (`C`), partial (`P`), and missing (`M`) buckets; missing project-level history is left as a gap instead of being plotted as zero. **Other** shows source health, collection statistics, diagnostics, quota windows, reset-credit details, and recorder health. **Settings** provides one place to manage display preferences and the metric columns shared by all tables.

The default scan covers the last 7 days and at most 500 rollout files. The TUI refreshes changing local rollouts incrementally and refreshes remote account state less frequently.

Models reserves its body for per-model usage and the `TOTAL` row. Click `[I]Details` in its title or press `i` on Overview to jump to **Other → Diagnostics → Models details** for the selected 5-hour or weekly cycle. This scrollable group contains the reset period, quota-estimation method, API pricing coverage/date, and individual partial-data reasons; Overview keeps a compact partial indicator and the table's estimate markers.

Press `F2` or click `[F2]Details` on Tasks, Turns, or a Summary session/turn to open its details. The popup preserves the selected entity and capture time while showing complete IDs and paths, state evidence, token and pricing coverage, known durations, and related sessions. Session totals include the complete trusted subagent subtree, independent of search filters and tree expansion, and observed turns are ranked separately. Local rollout evidence loads in the background and adds recorded message and attachment metadata, tool arguments/results, command outcomes, file changes, compactions, failures, model/hourly usage, exact subagent links, and recorded configuration and Git metadata. Current Git state is labelled separately.

For sessions opened from Overview, Usage compares `Own`, `Delegated`, and `Total` for the selected quota cycle side by side, or sequentially in narrow terminals. Token composition uses six mutually exclusive categories: uncached input, cache read, cache write, non-reasoning output, reasoning output, and unclassified. Each column's category percentages share that column's total-token denominator; exact counts remain visible for small categories. Inconsistent cache or output counts are flagged instead of producing an invented breakdown. Local token share, estimated quota with confidence, and API-equivalent cost are shown separately with their own denominators and coverage. Missing token/sample evidence and incomplete windows are explicit; cost ranges and partial subtotals retain their markers. Usage samples can span multiple model requests. Lifetime usage and calculation details start collapsed. Turn details do not assign delegated usage without exact turn links; Summary details use the selected history range.

Overview and Usage stay open; other sections start collapsed. The popup uses up to 140 terminal columns and shrinks to fit smaller terminals. While scrolling expanded content, its section headings stay at the top, with up to three nested headings and room reserved for the body in short terminals. Use `Tab` / `Shift+Tab` to select a heading and `Enter` or click its full label to toggle it. Related agents, configuration/Git, analysis, tool calls, and recorded evidence use nested groups. The tool list, each call, its arguments, and its output use the same Enter/click controls; collapsed bodies do not consume the visible-content budget. Scroll with the keyboard, mouse wheel, or scrollbar, and use `Esc`, `←`, or `[←]Back` to return.

`Message preview` starts collapsed in turn details, including Summary turns with an exact turn ID. A single line beneath its heading keeps the captured short preview visible, with whitespace normalized and text shortened to fit the terminal. Select the heading with `Tab` and press `Enter`, or click it, to display the matching user message from verified local logs. Unless content is redacted, the collected preview, at most 72 characters, remains a fallback when the full text is unavailable. Full text is marked unavailable for remote or redacted content, missing or no longer retained logs, or unverified local associations; ambiguous matches and retention limits are labelled. Verified current-turn user text has a dedicated 64 KiB total retention reserve so tool output and other evidence cannot exhaust its budget. Read and display limits still apply, and a truncated prefix is labelled accordingly. Other Messages and context sections continue to hide their bodies.

```text
[↵] ▸ Message preview
  Saved preview: Add a scrollable session detail popup.
```

Recorded detail reads are bounded. Expanded message text stays in memory and is not written into parsed-rollout or history caches. Redact-content mode skips supplemental reads. Remote rows and ambiguous local associations retain their collected summary without reading another session's logs. Missing fields and truncation are explicit. Context capacity is shown only when recorded, and a matched request-input ratio describes that past request rather than live context occupancy. API-equivalent values use the existing pricing rules with explicit coverage; they cover model tokens and do not represent subscription bills or tool charges.

Press `?` from any main view, or click `[?]Version info` in **Settings**, to view the running application's version, source build ID, target, and bundled release notes for that version. The information is available offline. Use `↑` / `↓`, `PgUp` / `PgDn`, `Home` / `End`, or the mouse wheel to scroll, or click and drag the scrollbar on the right; press `Esc` or `←`, or click `[←]Back`, to return to the previous view.

### Keyboard controls

| Keys | Action |
| --- | --- |
| `F2` on Tasks, Turns, or a Summary session/turn | Open the selected entity's scrollable details. |
| `↑` / `↓`, `PgUp` / `PgDn`, `Home` / `End` in details | Scroll; `Esc` / `←` returns to the original selection. |
| `Tab` / `Shift+Tab`, `Enter` in details | Select a section heading and expand/collapse it, including message previews, tool calls, arguments, and output. |
| `Tab` / `→`, `Shift+Tab` / `←` | Move between views. |
| `1`, `2`, `u`, `3`, `4` | Open Overview, Trends, Summary, Other, or Settings. |
| `?` | Open the current version's information and bundled release notes. |
| `↑` / `↓`, `PgUp` / `PgDn`, `Home` / `End` in version information | Scroll the version information; `Esc` / `←` returns to the previous view. |
| `c`, `7`, `m` on Summary | Select the current cycle, last 7 days, or last 30 days. |
| `K`, `e`, `a` on Summary | Rank and chart Tokens, estimated credit-rate equivalents, or API-equivalent cost. |
| `b` on Summary | Cycle the chart bucket size through `1d`, `12h`, `6h`, `3h`, and `1h`. |
| `g` on Summary | Toggle the stacked chart between Top 6 + Other and all projects. |
| `i` on Summary | Toggle exact time-bucket inspection when the series fits the plot; use `Left` / `Right`, `[` / `]`, `Home`, or `End` to navigate while active. |
| `Enter` / `Space`, `+` / `-`, `x`, `l` on Summary | Toggle, expand/collapse the selected tree node, collapse the whole tree, or toggle the optional Longx estimate. |
| `r`, `w`, `h` on compact Trends | Show Remaining, Weekly, or 15-minute charts. |
| `[`, `]`, `n` on Trends | Move the 24-hour chart window backward/forward, or return to Now. |
| `i` on Trends | Toggle Inspect mode. |
| `←` / `→`, `Home`, `End` in Inspect mode | Select the previous/next, first, or last recorded point. |
| `↑` / `↓` in Inspect mode | Move between the visible charts. |
| `5`, `w` | Select the 5-hour or weekly reset cycle. |
| `↑` / `k`, `↓` / `j`, `Home`, `End`, `PgUp`, `PgDn` | Navigate lists. |
| `Enter`, `Backspace` | Open a task's turns or return to Tasks. |
| `/` or `f` | Filter the focused Tasks or Turns list. |
| `r`, `E`, `-`, `+` | Toggle flat/tree mode, collapse/expand all, or collapse/expand one parent. |
| `a`, `d`, `s`, `c`, `[` / `]` | Filter All, Desktop, Subagent, or CLI sources, or cycle source filters. |
| `v`, `m` | Show/hide Turns or Models. |
| `i` on Overview | Open Models details in Other → Diagnostics when the Models details control is visible. |
| `l` on Overview | Toggle the optional long-context multiplier for TUI quota `~EST` values (`EST Longx`). |
| `↑` / `↓`, `Enter`, or the highlighted letter on Settings | Select or toggle a display/column preference. |
| `o` | Open the selected stopped root task in a new Zellij pane, or offer a resume command for other terminals. |
| `t` | Toggle dark/light theme. |
| `q` | Quit; in details, close the popup. `Esc` opens quit confirmation from the main view. |

Printable keys are consumed by a focused text field before global shortcuts. Mouse input is also available for controls, Tasks/Turns rows, tabs, and scrollbars. On Trends, click a chart to inspect its nearest recorded point, or hold the left mouse button and drag to scrub across points.

The `4 Settings` page has two groups. **Display** controls the theme, Turns and Models panel visibility, and `EST Longx`. **Table columns** globally control Tokens, Token share, Estimated quota, and API equivalent for the Tasks, Turns, and Models tables. Settings are persisted across TUI runs. The task/model identity and turn model/effort/message columns stay fixed; if a panel is too narrow, the layout may temporarily omit lower-priority enabled metric columns without changing the saved choices.

## Understanding the fields

### Account and reset fields

| Field | Meaning |
| --- | --- |
| `5h` / `Week` | The current server-defined 5-hour or weekly reset cycle. Week is not a rolling seven-day period or necessarily a calendar week. |
| `USED` | Account quota consumed in the window, from the App Server gauge. |
| `LEFT` | `100 - USED`, clamped to 0–100%. |
| `ITEM` | A quota bucket `limitId` or a reset-credit title; reset credits fall back to `resetType` when no title is available. |
| `RESET TIME` on a quota window | The server-provided `resetsAt` time. |
| Reset-credit available count | The authoritative number of reset opportunities currently available. |
| `GRANTED` on a reset credit | When that reset opportunity was granted, if returned by the server. |
| `RESET TIME` on a reset credit | The credit's `expiresAt`; `never` means the server returned no expiry time. |
| `STATE` | The raw reset-credit status returned by the server. |
| `resetType` in JSON | The raw reset-credit type returned by the server. |

The service can return fewer detail rows than the available count. In that case, `DETAILS n/N` means the server supplied details for only `n` of `N` available credits; the count remains authoritative. `SHOWING n/N` means the terminal is currently too short to display all credit details already received, and `WINDOWS n/N` means it is too short to display all quota-window rows.

The Overview reminder is conservative: it uses only complete, current details whose status is `available` and whose `resetType` is `codexRateLimits`. It compares the earliest future expiry strictly before the ordinary `codex` weekly reset. Truncated, partial, or stale details do not produce a reminder.

Reset and turn timestamps in the TUI are shown in local time; Collection/Snapshot `asOf` timestamps remain UTC. One-shot text output uses UTC except for Summary's explicitly labelled local-wall-clock buckets, and JSON uses RFC 3339 timestamps for absolute times.

### Task, turn, and model fields

| Field | Meaning |
| --- | --- |
| `TOKENS` | Locally observed total tokens. In scoped TUI views, this is eligible non-Spark usage inside the selected ordinary `codex` reset cycle; in one-shot `tasks`/`turns` and their JSON `tokenUsage`, it covers the configured scan range. |
| `TOKEN5H%` / `TOKENWK%` / `TOKEN%` | The entity's share of locally observed, eligible non-Spark tokens in the selected ordinary `codex` cycle. This is a token share, not an account quota percentage. |
| `EST.Q5H` / `EST.QWK` / `EST.Q` | A low-confidence estimate of account quota percentage points attributed to the entity. `~` means approximate; `-` means unavailable. |
| `API EQ.` / `API.EQ5H` | Local model tokens valued at the active OpenAI API rate catalog. Each Tasks and Turns row in the TUI has its own value for the selected 5-hour or weekly scope; it is not a lifetime total, shows `-` when that window is unavailable, and is independent of `EST Longx`. One-shot task/turn rows use the current 5-hour reset cycle. A range means request boundaries could be short or long context; trailing `+` marks a lower bound because unpriced samples or incomplete local rollout coverage may hide additional cost; `-` also means no usable local data or no applicable public price. |
| `~EST CR.` on Summary | Additive Codex credit-rate equivalent for the selected arbitrary time range, normalized from estimator weight units and shown in credits. It is useful for relative comparison, not an account quota percentage or subscription invoice. |
| `EFFORT` | The reasoning-effort value recorded by Codex. |
| `F` | A yellow model name and suffix mark a Fast turn (`serviceTier=fast` or the compatible `priority` value). Filter by `fast`. |
| `U` | A purple model name and suffix mark an Ultrafast turn (`serviceTier=ultrafast`). Filter by `ultrafast` or `ultra`. |
| `MESSAGE` | A short local preview of the turn message, up to 72 characters. Turn details retain one preview line while collapsed; expand Message preview to read its matching retained local user text when available. |
| `SOURCE` | The recorded task source. TUI filters include All (no source filter), Desktop (including `vscode`), Subagent, and CLI. |

The estimator follows OpenAI's current [token-based Codex rate card](https://learn.chatgpt.com/docs/pricing). The November 18, 2026 audit adds profiles for the exact IDs `gpt-6.2-astra`, `gpt-6.2-sol`, and `gpt-6.1-terra`. In input/cached-input/output credits per million tokens, their Standard rates are `(200, 10, 1000)`, `(50, 2.5, 250)`, and `(25, 1.25, 125)`, respectively. The table also covers GPT-6.1 Sol and GPT-6 Astra, Sol, and Luna. [Credit rates by model](docs/codex-data-capabilities.md#可以估算但不能精确归因)

`gpt-5.6` (the GPT-5.6 Sol alias), `gpt-5.6-sol`, and Daybreak Blue's current `daybreak-blue-latest` / `gpt-daybreak-blue-latest` aliases use `(100, 10, 500)`; OpenAI documents this GPT-5.6 Sol promotional pricing as available at least through November 21, 2026. Daybreak Red's current `daybreak-red-latest` / `gpt-daybreak-red-latest` aliases and `gpt-5.6-cyber` ID use `(312.5, 31.25, 1875)`, while the legacy `gpt-5.5-cyber` slug remains mapped to that row for historical rollouts. The current card also supplies the GPT-5.6 Terra and Luna credit rates. GPT-5.5, GPT-5.4, GPT-5.4 mini, GPT-5.3-Codex, GPT-5.2, and the historical `gpt-5.2-codex` slug retain earlier credit weights for historical rollouts.

For recognized ChatGPT Fast calls, the estimator uses `2x` for GPT-6.2 Astra and Sol and `2.5x` for GPT-6.1 Sol and Terra and GPT-6 Astra, Sol, and Luna. These are the published multipliers for included subscription usage. The separately purchased-credit multiplier for these models is `2x`. GPT-5.6 and GPT-5.5 keep their earlier `2.5x` multipliers, and GPT-5.4 profiles keep their earlier `2x` multipliers. [Codex speed multipliers](https://learn.chatgpt.com/docs/pricing#speed-multipliers)

For recorded Ultrafast calls, the subscription estimate uses `6x` Standard for GPT-6.2 Astra and Sol and `8x` Standard for GPT-6 Astra and GPT-6.1 Sol. Eligible purchased credits and pay-as-you-go usage have separate rates. [Codex Ultrafast rates](https://learn.chatgpt.com/docs/pricing#speed-multipliers)

The compatible `serviceTier=priority` value found in local signed-in rollouts is treated as Fast for this attribution; this is not API Priority billing, which the official Speed page describes separately. Exact `gpt-5.3-codex-spark` calls remain outside this attribution because its credit rate is still a research preview; an unlisted or missing non-Spark model uses the active catalog's explicit credit fallback and marks the scope partial.

The optional Longx projection is **off by default**. Enable it persistently in the TUI with `[L]EST Longx`, or for one CLI query with `--long-context`. It additionally applies OpenAI's API-published long-context rule to supported models for the Codex quota `~EST` projection. OpenAI's Codex subscription credit card says context affects credits but does not publish this same per-request formula, so Longx is an optional proxy assumption, not subscription billing fact. The TUI setting is saved with its other preferences; the CLI flag does not read or change that preference. The recorder always stores both base and optional weights, so switching either interface does not require reinstalling the background service.

`API EQ.` uses the bundled API catalog, revision 7. It covers Standard and Fast plus Ultrafast for GPT-6.2 Astra and Sol, GPT-6 Astra, and GPT-6.1 Sol. For the GPT-6.2 pair, the recorded usage timestamp selects `3x` Standard through February 28, 2027, Pacific time. The rate switches to `6x` at the start of March 1 Pacific time. GPT-6 Astra and GPT-6.1 Sol use `6x` Standard. Pricing uses regular input, cached input, 30-minute cache writes, and output, including reasoning tokens. [API rates by model](docs/codex-data-capabilities.md#api-等价模型费用) · [OpenAI API pricing](https://developers.openai.com/api/docs/pricing)

The calculation applies a published API long-context price when an exact request exceeds 272K input tokens; models with one flat price keep it across their supported context. If a larger cumulative delta has unknown request boundaries, the UI shows a short/long cost range. For current structured plain ThreadSpawn subagents, the parser can recover the effective tier from provenance-gated settings snapshots only when spawn metadata explicitly records no custom role and the child model exactly matches; a newer snapshot always supersedes older state, and only here does an absent or null tier mean API `default`. In the bundled catalog, `codex-auto-review` is an explicit application pricing proxy: it uses `gpt-5.6-luna` rates, honors a recorded Standard/Fast tier, treats a missing tier as Standard, keeps the observed `codex-auto-review` label, and reports `api_price_codex_auto_review_luna_proxy` only while the active catalog still gives both entries identical API rates. This routing assumption is not an official API model alias. Legacy or custom-role spawns, model mismatches, other missing or unknown tiers, unknown models, unavailable tier or long-context rates, missing token breakdowns, and cache writes without a published rate reduce the displayed priced coverage instead of using a fallback. Per-call tool and other non-model charges are not included; model input/output tokens surrounding tool execution are still valued at model rates. This is an equivalent value at current API rates, not an API invoice or a Codex subscription charge.

GPT-Image-2.0 is not assigned one of its published rows: the official card separates image and text billing, while rollout usage does not expose enough modality information to choose reliably. If such a model name appears in an ordinary token call, it uses the partial-marked unknown-model fallback instead of pretending the image rate is exact.

Task trees start fully collapsed. A visible parent row includes the tokens, shares, estimates, and API-equivalent costs of its hidden descendants; expanding it restores the independent per-session rows.

### Model catalog overrides

At process startup, the monitor looks for `model-catalog.json` in its normal configuration directory: `~/Library/Application Support/codex-usage-monit` on macOS, `$XDG_CONFIG_HOME/codex-usage-monit` or `~/.config/codex-usage-monit` on Linux, and `%LOCALAPPDATA%\codex-usage-monit` on Windows. `CODEX_USAGE_MONIT_CONFIG_DIR` overrides that directory consistently with the other configuration files. The file is optional and is never created automatically: when it is absent, the bundled catalog is used; when it exists but cannot be read or validated, commands that calculate pricing or negotiate pricing revisions fail instead of silently using different rates.

An external file is a complete replacement, including aliases, Codex credit rates, the credit fallback, API short/long rates, cache-write support, metadata, and the long-context threshold. Ultrafast rates and the API promotion are optional entries. Decimal strings are accepted so rates such as `31.25` remain exact. Its `estimatorRevision` and `apiPricingCatalogRevision` must initially be greater than the bundled revisions (currently 10 and 7), and the affected revision must increase whenever its mappings or rates change. Restart the TUI and recorder after editing. Synchronized machines must use the same revisions and the same normalized catalog fingerprint. Remote protocol v5 rejects any mismatch before merging data. [Complete example catalog](docs/model-catalog.example.json)

For new-model and pricing maintenance, follow [the agent workflow and official sources](docs/model-catalog-maintenance.md) to verify current rules and update the bundled code, example, and tests together. Updating an installed program is a separate step.

### Status markers

| Marker | Meaning |
| --- | --- |
| `R RUN` | Running task or in-progress turn. For rollout-only tasks, recency is inferred; it does not prove an OS process is alive. |
| `W WAIT` | Groups waiting-for-approval and waiting-for-input states when such a state is available. |
| `D DONE` | Completed turn/task or an idle task. |
| `X STOP` | Interrupted. |
| `F FAIL` | Failed. |
| `? STALE` | Stale or unknown. |

Task status evidence and confidence are separate JSON fields. Task `statusProvenance` can be `live`, `server_snapshot`, `local_exact`, `inferred`, `estimated`, `stale`, or `unknown`; `statusConfidence` values are `high`, `medium`, `low`, or `unknown`. Turn records currently expose `status` without these two evidence fields.

Quota-attribution confidence uses the same enum for schema consistency, but the current estimator emits only `low` when it can calculate an estimate and `unknown` when it cannot. The TUI intentionally communicates this as `~` or `-` instead of adding a confidence column to every row.

### Trend fields

| Chart | Meaning |
| --- | --- |
| `Quota Remaining` | Persisted server observations of `100 - usedPercent`. Five-hour and weekly reset cycles are separate series; gaps while no recorder was running are not interpolated. |
| `Weekly Local Tokens` | A cumulative sum of eligible local token deltas inside the current server-defined weekly cycle. |
| `Weekly ~EST Usage` | The latest weekly server gauge distributed across local Codex credit-rate-weighted activity up to each point. It is a low-confidence allocation, not an independent server measurement. |
| `15m Local Tokens` | Local token deltas whose observed completion timestamps fall in UTC-aligned 15-minute buckets. |
| `15m ~EST Usage` | The same weekly low-confidence allocation split across those 15-minute credit-rate-weight buckets. |

History is stored in UTC and displayed in local time. Weekly cumulative samples use original call timestamps, so an arbitrary server reset minute is cut exactly. Summary's project breakdown is recorded prospectively and its `1h` through `1d` chart buckets are derived from the same persisted 15-minute observations; switching chart grain does not rescan rollout files or require another recorder mode. The first time an incomplete 30-day range is selected in the TUI or requested with `summary --range 30d`, the shared coverage policy performs one local-only scan with a 31-day lookback and an expanded file limit; the TUI runs it in the background, while the one-shot command completes it before rendering. The normal recorder remains on its lightweight configured lookback. A namespace-scoped marker prevents a partial scan from repeating on every launch or command, while incomplete coverage becomes eligible for another automatic attempt after seven days. Buckets that cannot be reconstructed remain `PARTIAL`, totals are labeled as the known lower bound, and unknown time buckets are gaps rather than zero. EST aggregates carry an estimator revision so incompatible weighting definitions are not silently mixed. The bundled dual-weight mapping is estimator revision 10; an external catalog supplies its own newer revision. Every new local observation stores the base Codex credit proxy and the optional API long-context extra together. With Longx off, an unverifiable large aggregate does not affect completeness; with it on, the aggregate keeps its base rate and reports `long_context_usage_unknown` instead of guessing. SQLite initialization retains sampled quota but does not import older derived usage; needed usage is rebuilt from available Codex logs using the current estimator. Incompatible weighting definitions are never silently reused. Mixed estimator revisions still cannot be combined. Because the latest weekly gauge and full-cycle denominator are used, previously drawn `~EST` bars may be revised when new local calls, a new server sample, the selected projection, or an estimator update changes. A `15m ~EST` bar that straddles a weekly reset is excluded and marked partial rather than mixed across cycles.

Trends Inspect shows each selected observation's exact stored timestamp and value rather than reconstructing it from chart coordinates. For a 15-minute Trends bar, the readout shows the precise UTC-aligned bucket interval in local time. Summary Inspect instead shows the selected derived local aggregation bucket's start, interval, and value for the active `1h` through `1d` grain; it is not an original event timestamp.

## Accuracy and limitations

- **Tokens are rollout observations.** Task/turn/model counts are derived from monotonic counter deltas. They are exact within each scanned local or explicitly synchronized source when the relevant logs are complete and counters have not reset ambiguously.
- **Account gauges are server data.** Current quota-window percentages and reset times come from the Codex App Server, or from a stale local fallback in offline/degraded mode.
- **Entity quota is always estimated.** Codex does not provide an official per-task or per-turn quota bill. `EST.Q*` projects the current ordinary `codex` gauge onto observed model/service-tier Codex credit-rate weights. The optional API long-context multiplier is disabled by default; either projection can still be distorted by machines or clients that have not been synchronized.
- **API equivalent is token-only and observation-backed.** It values model calls observed locally or imported from explicitly included remote sources at the active API catalog prices. The Models panel is a unified all-source model/service-tier aggregate after replica deduplication; it does not infer a model split for an individual task, session, or turn. It excludes per-call tool fees, container, storage, search-call, tax, regional, and negotiated-contract charges; an unsynchronized source remains absent rather than being estimated. Remote history written before per-model API cost persistence remains an explicit lower bound until it is replayed or bootstrapped with richer data. If an already-ingested remote generation carries a different catalog fingerprint, its raw token/call evidence remains visible but its old EST/API-derived values are masked and marked partial until a compatible resync.
- **Workspace rate-card migration matters.** The token-based card applies to most plans, but OpenAI says a small subset of Enterprise workspaces remains on the legacy per-message card. The monitor cannot infer that workspace migration state from local rollouts, so those users should treat `~EST` as not representative of their applicable billing card.
- **Partial is still usable, not complete.** A short lookback, `--max-files`, unreadable/bad lines, counter resets, stale sources, or a missing cycle boundary can mark a snapshot/window `partial`. An estimate may still be displayed.
- **Attribution is bucket-specific.** All quota buckets are displayed, but task/turn/model attribution currently uses the ordinary `codex` bucket. Exact `gpt-5.3-codex-spark` usage is excluded from the local attribution denominator.
- **Finished does not mean billable-exact.** Settled tasks can have exact locally observed token totals, while their quota estimate remains low confidence.
- **History distinguishes zero from missing.** A program outage creates a gap in server quota history. SQLite initialization retains old quota samples but does not import derived weekly cumulative history or local buckets. Needed usage is rebuilt from available rollout files within the configured scan range/file cap and the existing bounded Summary backfill policy; missing or truncated logs leave explicit partial coverage. Legacy 30-minute buckets are never split approximately into 15-minute buckets.

See [Data capabilities and limits](docs/codex-data-capabilities.md) for formulas, rate-card fallbacks, counter handling, and detailed partial-reason semantics.

## JSON output

JSON output uses stable camelCase field names. Snapshot-family output currently reports `"schemaVersion": 2`.

| Field | Meaning |
| --- | --- |
| `asOf` | Snapshot timestamp. |
| `apiPricing` | Version, rates-as-of date, source URL, and the `current_api_rates_model_tokens_only` basis of the active bundled or configured API price catalog. |
| `apiEquivalentCost` | Preferred current 5-hour token-only total, coverage, and partial reasons; omitted when no current 5-hour analysis exists. |
| `partial` | The result is usable but one or more sources/cycles are incomplete or degraded. |
| `sources` | Source freshness, provenance, and collection details. |
| `limits` | All quota windows. |
| `rateLimitResetCredits` | Authoritative reset-credit count plus optional per-credit details. |
| `tasks`, `turns`, `models` | Local entity records and preferred-window compatibility fields. |
| `attribution` | Preferred-window attribution summary and data-quality details. |
| `windowAnalyses` | Independent task/turn/model attribution for every current reset cycle. |
| `accountUsage` | Lifetime, daily, longest-turn, and activity-streak summaries returned by the App Server when available. |
| `stats` | Scan and parser statistics. |
| `warnings`, `errors` | Warning and error diagnostics from collection. A source error does not necessarily make the whole snapshot unusable. |

The dedicated reports serialize the complete shared data objects rather than scraping their text or TUI rendering:

- `summary` reports its query, UTC window, selected metric and exact additive totals, coverage state (`complete`, `partial`, or `missing`), `valueIsLowerBound`, partial reasons, local-wall-clock chart buckets, sparse per-project buckets, and the project/session/turn hierarchy. Exact `u128` metric/value fields are decimal strings. It has its own report `schemaVersion`.
- `trends` reports 5-hour and weekly remaining-quota points, weekly token and estimate points, `fifteenMinuteTokens` / `fifteenMinuteEstimated`, exact readouts and intervals, selected 24-hour bounds, and history availability/warnings. Exact token readout values are decimal strings.
- `health` reports versioned snapshot, history, recorder, and optional service health together, including recorder/service read errors. It omits task records and the dedicated `codexHome` field; preserved diagnostics can still contain source paths. It has its own report `schemaVersion`.
- `service status --format json` reports `platform`, `state`, `installed`, `running`, registration path, latest history heartbeat, `heartbeatRecent`, and detail.

Pretty and compact modes differ only in whitespace. `--long-context` does not switch to a different schema; it records the selected estimate projection (`estimateProjection`, `apiLongContext`, or `apiLongContextMultiplier`, depending on the command), so consumers do not have to infer it from values.

Token usage contains `inputTokens`, `cachedInputTokens`, `cacheWriteInputTokens`, `outputTokens`, `reasoningOutputTokens`, and `totalTokens`. Do not sum them: cached input and cache write input are subsets of input, reasoning output is part of output, and `totalTokens` is already the total.

`apiEquivalentCost` reports `minimumPicoUsd` and `maximumPicoUsd` as exact decimal strings, plus observed/priced rollout usage-sample and token counts. One non-exact sample can represent multiple requests, so `observedSamples` and `pricedSamples` are not request counts. `modelBreakdown` includes every observed model, including unpriced models excluded from the quota estimator. The top-level value and task/turn/model projections use the preferred current 5-hour window; `windowAnalyses[]` also exposes weekly values. A thread-filtered Turns response omits the all-thread top-level total while retaining per-turn costs. The amounts cover only priced model calls; inspect `partialReasons` and coverage before treating the subtotal as complete. Equal minimum and maximum values represent a single price, while differing values represent an unresolved short/long-context request-boundary range.

For reset credits, `availableCount` is authoritative. `credits: null` means only the count is known; `credits: []` means details were fetched and the returned list was empty. A non-empty list can still be shorter than `availableCount` if the service truncated details.

The legacy per-entity attribution fields project the preferred 5-hour window for compatibility. Use `windowAnalyses[]` when you need both 5-hour and weekly cycle data.

### Exit codes

| Code | Meaning |
| --- | --- |
| `0` | Complete result. |
| `1` | No valid result could be produced. |
| `2` | Usable partial result. |
| `64` | Command-line usage error. |

For data reports, `1` specifically means the requested data has no usable result—for example, missing Summary coverage or no Trends observations. `2` still returns the available values together with coverage and diagnostics. The unified `health` command normally returns only `0` or `2`, because its purpose is to report degraded components rather than discard them.

## Privacy and local data

The monitor reads Codex rollouts under `sessions` and `archived_sessions`, reads `session_index.jsonl`, and queries the local App Server. It does not read `auth.json`, and monitoring never consumes a reset credit.

Opening a task is an explicit action: `o` can launch `codex resume` in Zellij, while choosing Copy only writes the resume command to the terminal clipboard. See [Terminal resume behavior](docs/codex-terminal-resume.md) for details.

Session details also provide an explicit, confirmed deletion action for eligible local sessions. Before asking Codex to delete a session and its spawned descendants, monit durably saves their own usage events and the small amount of metadata needed for identification and project attribution. Messages, tool arguments/output, Git data and session configuration are not part of this usage ledger. Active sessions, ambiguous targets and incomplete captures cannot be deleted through this action.

Deletion connects to the existing App Server at `$CODEX_HOME/app-server-control/app-server-control.sock` through Codex's official proxy and Unix-socket WebSocket protocol. The service must already be running; monit never starts a replacement server or silently falls back to an independent instance. Preparation and confirmation are bound to the same endpoint. A successful delete requires both the RPC response and the matching `thread/deleted` notifications for the confirmed sessions, so other desktop connections to that service receive the same deletion broadcast. Unavailable endpoints or missing notifications produce an explicit error without retrying the delete. The saved Deleted state confirms the local data is gone; it cannot prove that a disconnected desktop client refreshed its sidebar.

Sessions confirmed deleted by monit appear under one initially collapsed **由 monit 删除的会话** (Monit-deleted sessions) root in Overview's Tasks list, in both flat and tree modes. The root sorts alongside ordinary tasks using the most recent deletion time among its matching children. Enter or click the root to expand it. Its children provide saved usage details; the root is a display group, not another task. Their original usage remains in window totals, model breakdowns and historical calculations, using its original event times and without counting it again. Sessions deleted elsewhere receive no additional tracking.

The deletion ledger is persistent user data, independent of the rollout cache and rebuildable history. Keep it with application-state backups: after the Codex logs are deleted it supplies the retained usage evidence. A failed or interrupted deletion retains its operation record for verification; monit does not automatically repeat a deletion with an uncertain result. Online refreshes can confirm these saved operations through read-only checks of Codex's complete stored-thread index and the local session logs. These checks never send another delete request. Codex may refuse deletion while another process holds the session's writer, even after its turn completes. Captured usage is evidence through the recorded capture time, not a guarantee that another Codex process could not write between capture and deletion.

The persistent cache can contain limited task titles and message previews. Use `--redact-content` to replace titles with `[redacted]`, omit message previews, and write new data to a separate redacted cache, or use `--no-rollout-cache` to disable the parsed cache. Redacted mode does not delete a cache created by an earlier non-redacted run.

Default cache locations:

- macOS: `~/Library/Caches/codex-usage-monit`
- Linux: `$XDG_CACHE_HOME/codex-usage-monit`, or `~/.cache/codex-usage-monit` when `XDG_CACHE_HOME` is unset
- Windows: `%LOCALAPPDATA%\codex-usage-monit\cache`

Set `CODEX_USAGE_MONIT_CACHE_DIR` to override the cache directory.

History and recorder state are user data rather than a rebuildable parse cache. They use:

- macOS: `~/Library/Application Support/codex-usage-monit`
- Linux: `$XDG_STATE_HOME/codex-usage-monit`, or `~/.local/state/codex-usage-monit`
- Windows: `%LOCALAPPDATA%\codex-usage-monit`

Set `CODEX_USAGE_MONIT_STATE_DIR` to override the state directory. Source-aware history uses SQLite under `history-v2`, with a 90-day retention policy. The separate `deleted-sessions-v1` ledger is scoped to the Codex home and is not removed by history retention or rebuilds. `--no-rollout-cache` does not disable history or this ledger, and uninstalling the background service does not delete them.

## Troubleshooting and diagnostics

### TUI warnings and errors on Windows

Ordinary `cargo run` starts the TUI with a persistent application event log at
`%LOCALAPPDATA%\codex-usage-monit\logs\tui-<timestamp>-<pid>.jsonl`.
`CODEX_USAGE_MONIT_STATE_DIR` also relocates this log directory. Other → Diagnostics
shows the current log path and any failure to write it. The TUI continues running
if logging is unavailable; the failure is also printed to stderr after exit.

```powershell
# Default: save warnings and errors automatically.
cargo run
# Also retain operation start/success events, at an explicit path.
cargo run -- --log-file .\logs\tui.jsonl --log-level info
# Disable application logging.
cargo run -- --log-level off
```

Application logs include collection/history warnings, local-state/ACL failures,
remote configuration and health errors, settings-save failures, and manual remote
operation error details. Repeated unchanged diagnostics are deduplicated; resolved
issues are recorded again if they recur. Each manual remote operation has an
operation ID and a hashed source identifier. Background synchronization diagnostics
reflect the persisted health state observed by the TUI, including failure category
and attempt time; they do not reconstruct remote stderr from earlier recorder runs.
Each observation scope tracks at most 1024 entries. An oversized observation
retains already published states instead of declaring them resolved, admits new
entries only into free slots, and emits a deduplicated `log.observation_truncated`
warning. A subsequent complete observation closes absent diagnostics and the
truncation warning; repeated oversized samples cannot grow the retained map.

These logs contain bounded diagnostic text, unlike the content-free `--trace-log`.
Common credential-bearing lines are redacted and the local home directory is
replaced by `<home>`; task/session bodies are not logged. Diagnostic paths and
other SSH error context may remain. Windows event files are created with private
DACLs and can be read while the TUI is running. Existing explicit files must already
have private permissions; symlinks/reparse points and hard links are rejected.

Each application log rotates at 8 MiB, keeping one `.1` backup. Default session
logs retain the newest 20 sessions, skipping files still held by active TUIs.
An explicit `--log-file` is appended across launches and is excluded from session
cleanup. Use different files for simultaneous processes. `--log-file` is also
accepted by CLI subcommands for runtime failures; it is not automatically forwarded
to TUI helper processes or installed recorder services. TUI helpers return their
error details to the parent, which writes the operation result to its own log.

`--startup-log`, `--perf-log`, and `--trace-log` remain separate timing/performance
streams and can be enabled alongside the application log using distinct paths.

Application event records distinguish their purpose with `kind` and `status`:

| Kind | Events and meaning |
| --- | --- |
| `lifecycle` | `tui.initializing`, `tui.ready` (first frame), and `tui.initialized` (initial data and history backend available, or legacy fallback marked `degraded`). |
| `state` | Info-level `remote.auto_sync`, `remote.auto_sync_host`, and `remote.live_overlay`. They explain configuration/recorder eligibility and the live-versus-history display without raising a warning. Unchanged states are deduplicated. |
| `diagnostic` | Observed TUI warnings/errors have `status: active` and a `diagnosticId`. `diagnostic.resolved` refers to the same ID and original `diagnosticEvent` when that specific issue is no longer observed. One-shot CLI failures are reported without an active/recovered state. |
| `operation` | Manual operations carry `status: started`, `completed`, or `failed`, linked by `operationId`. |
| `telemetry` | Debug-level `tui.refresh` counts explicitly distinguish `snapshotErrors`, `snapshotWarnings`, and `historyWarnings`; they are not a total of every diagnostic component. |

Loading deferred history does not emit an unavailable warning. Actual legacy
fallback and state-access failures remain diagnostics after initialization. Stale
remote data remains a warning; the bounded live-overlay explanation is info.
Auto-sync state reports observed switches and recorder heartbeat, not proof that
an SSH attempt occurred. It does not change configuration or start the recorder.

Use `--log-level info` or `debug` for lifecycle and state events. A recovery for
an already logged warning/error is retained even at `warn`/`error` level, with
`level: info`, so the original diagnostic can be closed. Recovery means the
specific diagnostic disappeared from the observed state, not that connectivity
was independently retested. If it recurs, another active record uses the same
ID within the run. Existing log files retain their original contents and schema
fields; these additional fields apply to new records.

For Windows development, the PowerShell launcher enables all four streams and
sets the application log level to `debug`:

```powershell
& .\scripts\windows\dev.ps1
# Optional log parent directory and additional TUI arguments.
& .\scripts\windows\dev.ps1 -LogRoot 'D:\TUI logs' -TuiArgs @('--offline', '--days', '14')
```

The launcher uses `cargo run --locked` with the development profile. Each run gets
a new directory under `.codex-usage-monit\logs\dev\`, containing `events.jsonl`
(warnings, errors, operation results and refresh diagnostics), `trace.jsonl`
(operation timing), `perf.jsonl` (performance/resource samples), and `startup.jsonl`
(startup stages). It prints the directory before launch and after exit. These
explicit logs are excluded from automatic session cleanup; remove old run
directories when no longer needed. The default directory is ignored by Git.

Run it from PowerShell 5.1 or 7 with the usual Rust/MSVC development prerequisites.
If the shell blocks local scripts, invoke
`powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\windows\dev.ps1`;
this does not change the saved execution policy. The launcher keeps the terminal
attached for TUI keyboard/mouse input and sets `RUST_BACKTRACE=full` for the child.
Build output and panic backtraces remain in the terminal, outside the four JSONL
streams. The caller's location and backtrace setting are restored on exit.
`-LogRoot` resolves relative to the caller; paths in `-TuiArgs` resolve relative
to the repository root.

### `codex-usage-monit: command not found`

Open a new shell, or follow the PATH command printed by the installer. With the default destination:

```bash
export PATH="$HOME/.local/bin:$PATH"
```

### Missing or stale account limits

Confirm that `codex` is installed and signed in for the same user. Use `--offline` when only local rollout data is available. Offline/stale limits deliberately produce a partial result.

### Incomplete weekly totals

Increase the scan range and file cap so they cover the complete server reset cycle:

```bash
codex-usage-monit --days 14 --max-files 2000
```

### Startup or runtime performance

```bash
codex-usage-monit debug-startup
codex-usage-monit --startup-log /tmp/codex-usage-startup.jsonl
codex-usage-monit --perf-log /tmp/codex-usage-perf.jsonl
codex-usage-monit --trace-log /tmp/codex-usage-trace.jsonl
```

The first run, a parser-version change, or a disabled cache can be slower because rollouts must be parsed from scratch.
Runtime logs include collection refreshes, history record/load timings and shard counts, draw aggregates, and periodic CPU/memory/I/O samples without session content.
The trace log is more detailed and may add diagnostic I/O, so it is disabled by default. When enabled it records expensive-operation and external-process boundaries, including App Server RPCs, bounded Git probes, and SSH exchanges with durations, result classes, byte counts, limits, and a one-way remote-target fingerprint. It never records credentials, session text, raw host names, filesystem paths, stderr text, or complete command lines. Trace files are created with private permissions on Unix; service installation preserves an explicitly selected trace path for the recorder.

## Documentation

Run platform verification locally first: Linux in Docker, Windows in the UTM
VM, and macOS on the host. Hosted CI is a manually dispatched checkpoint after
a substantial batch of changes; ordinary pushes and pull requests do not run
tests. Version tags run full release verification before publishing.
The TUI interaction suite uses Unix PTYs or Windows ConPTY; cross-target
compilation checks do not establish Windows runtime results.

- [Local-first testing and manual CI](docs/testing.md)
- [Rust style and review policy](docs/rust-style.md)
- [Linux Docker testing](docs/linux-testing.md)
- [Data capabilities and limits](docs/codex-data-capabilities.md)
- [Terminal resume behavior](docs/codex-terminal-resume.md)
- [TUI integration testing](docs/tui-integration-testing.md)
- [Windows and UTM testing](docs/windows-testing.md)
- [Changelog](CHANGELOG.md)

## License

[MIT](LICENSE)
