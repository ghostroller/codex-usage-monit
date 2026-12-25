# Changelog

All notable changes to this project are documented in this file.

## [Unreleased]

### Fixed

- Count usage once across nested turns, mixed log formats, repeated responses and quota updates. Check later turn totals before merging equal-sized requests, including when several requests share a counter.
- Reconcile active and archived copies across heartbeat and line number differences with or without content redaction. Normalize total-only usage and accept both spellings of turn totals. Reject conflicting aliases so malformed requests cannot bring inherited messages and usage into child sessions.
- Keep output speed estimates independent of interleaved counters and duplicate attribution order. Exclude descendants with conflicting root IDs from combined turn speed.
- Keep remote previews out of the TUI after restarting with `--redact-content` and mark incompatible retained sources as unavailable.
- Resume interrupted SSH syncs after catalog switches, protect live data from rejected downgrades, and allow sync to finish when changing the content redaction setting.
- Restart a preview sync from the first page if interrupted redaction cleanup removed the history behind its saved cursor.

## [0.8.2] - 2026-12-25

### Fixed

- Keep Windows installations usable from a normal terminal after installing or updating as administrator under the same account. New launchers, version files, installation records and locks explicitly belong to the current user.
- Repair existing Windows installation permissions without requesting audit privileges. If the launcher rejects the owner of `installation.json`, follow the [backup and repair instructions](docs/windows-permissions.md#repair-an-existing-installation) before updating.

## [0.8.1] - 2026-12-20

### Fixed

- Check Windows recorder heartbeats against the registered task for the requested history and privacy profile. A different shell PATH or Codex executable no longer makes a healthy task appear to be waiting for a heartbeat.
- Count each request once when its usage counter arrives just after a nested turn ends or after an intervening quota update. Exclude subagent turns with conflicting root IDs from combined output speed.
- Keep remote title and message previews out of the TUI when restarting with `--redact-content`.
- Reclaim superseded remote history after catalog changes and honor the recorder service's configured project mapping file during sync.
- Refresh Summary and Trends after concurrent recorder writes and update the source picker when retained SSH sources change.
- Keep complete API cost totals marked as complete when only account quota history is unavailable.

## [0.8.0] - 2026-12-12

### Added

- Show estimated output tokens per second for individual turns and combined throughput for linked subagents. Overlapping requests count once toward elapsed time.
- Mark Fast and Ultrafast turns with distinct colors and `F` and `U` suffixes. The Turns filter accepts `fast`, `ultrafast`, and `ultra`.
- Add Standard and Fast rates for GPT-6.3 Astra and Standard rates for GPT-6 Cyber, including long-context API prices and 30-minute cache writes.

### Changed

- Use post-promotion API prices and Codex credit weights for GPT-5.6 Sol and Daybreak Blue. Rebuilt estimates for older rollouts may differ from promotional charges. See the [December pricing audit](docs/model-catalog-maintenance.md#pricing-audit-on-december-12-2026).
- Reuse prepared TUI rows and history queries during navigation. Limit SQLite scans to the relevant records and keep readable token totals available when quota data is damaged.
- Stream executable checksums to reduce memory use during managed startup.

### Fixed

- Keep inherited counters and request timing with the correct session when resuming turns or delegating work.
- Preserve remote sync failure details, reject stale deliveries and keep Linux terminal input responsive during resizing.
- Recover interrupted recorder upgrades and protect Windows recorder registrations and executables still in use.

### Security

- Update `serde_json` to 1.0.157 and replace the withdrawn `pin-project-lite` 0.2.17 with 0.2.19.

### Compatibility

- Advance the bundled estimator and API catalog revisions to 11 and 8. The complete override example uses 12 and 9.
- Use matching catalog revisions and fingerprints across synchronized hosts. The remote protocol remains at version 5.

## [0.7.4] - 2026-11-23

### Fixed

- Keep the stable standalone Codex executable path when automatically configuring a recorder on macOS and Linux. When an existing recorder update encounters a saved path to a removed Codex release, migrate it to the verified current executable in the same installation.

## [0.7.3] - 2026-11-18

### Added

- Add exact pricing profiles for GPT-6.2 Astra, GPT-6.2 Sol, and GPT-6.1 Terra. The profiles cover Codex credit estimates and Standard/Fast API-equivalent pricing, including published long-context and 30-minute cache-write rates. See the [November pricing audit](docs/model-catalog-maintenance.md#pricing-audit-on-november-18-2026).
- Price recorded Ultrafast usage for GPT-6.2 Astra and Sol, GPT-6 Astra, and GPT-6.1 Sol. The GPT-6.2 API-equivalent rate follows the promotion end at midnight Pacific on March 1, 2027. Included Codex credit estimates use the separate subscription multipliers.

### Changed

- Use Jiff for UTC timestamps, elapsed time, and local time zones. Preserve the existing timestamp encoding for supported history and sync data, including fractional seconds and stable event identities.

### Security

- Update bundled SQLite and rustix to address [RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html) and [RUSTSEC-2026-0486](https://rustsec.org/advisories/RUSTSEC-2026-0486.html).

### Compatibility

- The bundled estimator revision is 10 and the API pricing catalog revision is 7. The complete external catalog example uses 11/8. Use matching catalog revisions and fingerprints across synchronized nodes.

## [0.7.2] - 2026-10-27

### Fixed

- Use Unicode task-definition files for Windows recorder registration and accept Task Scheduler's equivalent default-field and account-name normalization while retaining strict definition and user-identity checks.

## [0.7.1] - 2026-10-26

### Fixed

- Restore Trends and Summary when retained history contains frequent changes to weekly reset schedules. Recognize superseded rolling zero-usage reset estimates carried into local usage while preserving established and source-only cycles.
- Replace the fixed 16-cycle limit with a budget for actual projection work, including cycle/source plans, indexed memberships and timeline evaluations.
- Isolate weekly projection failures: keep account quota, 15-minute token history and deduplicated Summary/Overview totals available, and explicitly mark weekly totals and quota estimates unavailable.

### Compatibility

- Existing history is preserved without a database reset or migration. SQLite schema 2, remote protocol v5, estimator revision 8 and API pricing catalog revision 5 remain unchanged.

## [0.7.0] - 2026-10-25

### Added

- Open scrollable session and turn details with `F2` in Overview and Summary, including derived usage/duration metrics and bounded background reads of local message, tool, file-change, configuration, Git and model/hourly evidence. Preserve exact entity attribution, content redaction, capture/range boundaries and explicit missing/partial results.
- View the running application's version, source build ID, target, and bundled current-version release notes in the TUI with `?` or Settings **[?]Version info**. Scroll with keyboard, mouse wheel, or the draggable scrollbar and return with **[←]Back**.
- Delete selected local sessions through the desktop's existing App Server after an explicit confirmation. Retain recorded usage in a private, transactional deleted-session ledger so removing a conversation does not erase its historical usage.

### Changed

- Update Unicode display-width rules to Unicode 17 and the CLI parser to Clap 4.6.7.
- Update terminal-test parsing to vt100 0.16.2 and snapshot tooling to insta 1.49.0, sharing the application's Unicode display-width rules.
- Avoid copying the complete local TUI snapshot during ordinary rollout refreshes; account refreshes still reuse their own local snapshot without rescanning rollouts.
- Share quota, usage-bucket and weekly history arrays between cached projections and report views. Changes copy only the modified array, while warnings, read-only state and backfill markers remain independent.
- Reuse immutable parsed rollout events during 30-day Summary backfill, keeping scan selection, reductions and refresh state independent of the live cache. Store events in shared bounded chunks and move large event payloads out of the common event slot while preserving the on-disk cache format.
- Adopt a scoped Rust review policy, explicit collection policies and documented API contracts; isolate TUI terminal ownership and restoration without changing the application's keyboard bindings.

### Fixed

- Keep session pane titles and launch error messages within their display-width limits without splitting Unicode grapheme clusters.
- Stop refresh and deletion scheduling after interrupted history or rollout-cache updates, preserve the last displayed snapshot, and report the failure without publishing poisoned state during refresh or shutdown.
- Preserve Windows file identity and compare-and-swap checks when reading and replacing private mappings, and avoid repeated history initialization work during startup.
- Show the initial local snapshot while history preparation continues in the background, retaining input responsiveness and explicit loading state until history is ready.
- Reject hard-linked or insufficiently private SQLite side files before opening or committing the deleted-session ledger, while preserving interrupted-transaction recovery.
- Enforce the unresolved-deletion limit inside the durable preparation transaction, so an over-capacity batch cannot disable reconciliation or send a delete request.
- Validate the ledger's final record count, total bytes and largest record before committing capture or outcome updates, keeping saved usage within its complete-read budgets.
- Preserve usage attribution and reject unsafe state-output locations. Make RPC deadline, SSH and lock regressions independent of short scheduler delays.

### Compatibility

- The active history schema remains SQLite schema 2 and the remote protocol remains v5. Update synchronized nodes to the same source build and model-catalog fingerprint; restart already-running TUIs after updating.
- Bundled estimator revision remains 8 and API pricing catalog revision remains 5; the complete external-catalog example remains 9/6. This release does not change model rates.
- Session deletion requires the desktop App Server connection. The retained-usage ledger is independent of the rollout cache; deletion failures are reported explicitly and are not silently retried.

## [0.6.0] - 2026-10-04

### Added

- Recognize GPT-6.1 Sol with an independent exact-ID profile for Codex credit weights and API Standard/Fast short/long-context prices, checked against the official sources on October 1, 2026. Preserve exact fractional rates, legacy model mappings, and explicit partial/unpriced results for unsupported models or tiers.
- Add an opt-in synthetic TUI measurement workflow with frozen comparison binaries, fixed sample batches, and retained failure evidence.

### Changed

- Replace the active file-based history backend with bundled transactional SQLite for local observations, account quota samples, synchronized history, session digests and exact facts. Commit each received page with its cursor and activate completed candidates transactionally; distinguish reserved local revisions from successfully committed observations.
- Retain old quota samples, source policies, the current local source's revision high-water mark, and unfinished source-purge intent during initialization. Rebuild other usage history on demand through normal collection, bounded Summary backfill and remote bootstrap; do not import old buckets, digests, facts, cursors or pending publications, and do not scan all historical logs at startup.
- Share CLI and TUI history preparation, report queries and manual synchronization orchestration. Preserve source selection, replica reconciliation, precision/partial semantics and report output; reuse account quota within a validated query request and invalidate projections when contributing quota sources change.
- Reduce repeated SQLite opens and filesystem validation during TUI startup with a shared history authority, batched state reads and transaction-scoped validated database access. Reuse supplied All-source Overview projections without preparing an optional cache entry, retaining source errors and consistency checks for subsequent queries.
- Validate complete semantic versions during updates, rejecting leading-zero numeric versions and malformed build metadata. Build metadata still does not determine upgrade precedence; source-build conflicts and downgrade protection retain their existing rules.
- Use standard-library file locks in production, retaining explicit unlock guards and compatibility tests with older `fs2` processes.
- Parse launchd plist fields structurally with bounded XML input while preserving generated service definitions and fingerprints. Share the durable private-file replacement sequence where publication contracts match.
- Validate the native Windows test account and inherited temporary-directory permissions before running tests, with an explicit private temporary-directory override and restored caller environment. Make Git evidence and manifest-lock regressions independent of scheduler timing.

### Fixed

- Fence SQLite initialization and publication against ownership changes, database loss/replacement, unsafe side files and incompatible receipts. Preserve interrupted source-deletion claims even after metadata is removed, and bind evidence/garbage collection to the correct privacy namespace and committed generation.
- Publish the complete bounded local observation batch so late changes to older buckets and session digests are committed together, and invalidate cached projections after query-visible garbage collection.
- Keep Windows TUI initial data loading within the existing ConPTY regression deadline by removing repeated validation work while preserving permission, object-identity and ownership checks.
- Bound Windows portable-launcher probe cleanup retries and require terminal child-process cleanup before accepting its real proxy contract.
- Invoke Windows SSH agents with visible literal commands. Save bootstrap bytes to a private script file and use a separate PowerShell `-File` invocation instead of encoded or dynamically evaluated scripts, preserving path quoting and process/exit-code handling.
- Verify configuration-lock protection directly in concurrency tests and replace short durable-write timing assertions with bounded worker completion checks, retaining revision, persisted configuration and stale-publication assertions.
- Replace avoidable unsafe operations and zeroize temporary password buffers used for Windows machine-service installation.

### Compatibility

- History now requires SQLite schema 2 with matching ownership manifests and initialization receipts. Old schema 1 development databases and receipts from the abandoned full-history migration are rejected explicitly. Missing, empty, damaged or incompatible active databases are not silently recreated or replaced with the old file backend.
- Old file-version quota samples remain eligible for retention. Source identity, configuration, ownership coordination and installation/service metadata keep their existing file responsibilities; old derived-history files are left on disk but are no longer the active backend. Usage cannot be reconstructed from deleted/truncated logs or beyond scan budgets, so coverage may remain partial. See the [storage scope and rebuild policy](docs/storage-rewrite-execution-plan-2026-10-02.zh-CN.md#73-sqlite-唯一后端与按需重建).
- Remote protocol remains v5 and replica/fork deduplication and exact-fact handling remain supported. Upgrade the center and synchronized nodes to the same source build and model-catalog fingerprint; version strings alone do not establish compatibility. Restart already-running TUIs after updating, and follow [forward recovery](docs/remote-updates.md#recovery-and-component-results) rather than starting an old writer against initialized SQLite history.
- Bundled estimator revision is now 8 and API pricing catalog revision is 5, with rates checked on October 1, 2026. External catalogs must use higher revisions; the complete example uses 9/6. Longx remains an optional estimate and API-equivalent values remain separate from Codex subscription charges.
- The SQLite rewrite does not remove the existing deduplication feature set or claim a fixed performance improvement. Platform and real SSH validation results, including their remaining coverage limits, are recorded in the [storage execution plan](docs/storage-rewrite-execution-plan-2026-10-02.zh-CN.md) and [real-machine sync report](docs/sqlite-real-machine-sync-validation-2026-10-03.zh-CN.md).

## [0.5.2] - 2026-09-26

### Added

- Recognize GPT-6 Sol and Luna using the official Codex credit rates and API Standard/Fast prices, including cache writes and short/long-context requests. Preserve fractional rates exactly and retain the existing GPT-5.6 aliases and unknown-model fallback.
- Publish the Windows PowerShell user installer with managed installation, user PATH registration, optional on-logon recording, repair and uninstall commands. The Windows application embeds its version-bound recorder host, so desktop recording runs without a console window.
- Add an explicitly configured Windows machine-service mode for unattended recording, with installation ownership, process identity and recovery checks.

### Fixed

- Preserve an already-running Windows recorder when another start is requested, and retain recovery state when machine-service installation is incomplete.
- Render the remote update dialog background consistently with the selected TUI theme.

### Compatibility

- The bundled estimator revision is now 7 and the API pricing catalog revision is 4, with rates checked on September 26, 2026. External catalogs must use higher revisions; the complete example uses 8/5. Update synchronized nodes together so their source build and model-catalog fingerprint match. Task-level quota attribution remains an estimate.
- Windows release binaries remain x64. This release includes `install.ps1` and the application executable; it does not include a signed graphical User Setup installer. See [Windows installation and background recording](docs/windows-installation.md) for supported installation modes and recovery.

## [0.5.1] - 2026-09-21

### Added

- Use one target-machine updater for local `update`, the installer and SSH deployment. Choose `sync` to update the exporter and an existing recorder, or `node` to also update the current user's CLI. The TUI remembers the selected scope per host and requests adoption explicitly for unmanaged standalone CLI installations.
- Store complete executables in immutable version directories with a stable managed CLI entry. Preserve adopted CLI backups, support interrupted update recovery, report each component's outcome and provide reference-aware version cleanup.

### Changed

- Publish one application artifact per platform, a shared release manifest and checksums. The CLI, TUI, exporter and recorder use the same executable; new releases no longer include duplicate `.agent` assets.
- Preserve recorder settings and enabled state during updates, verify the new recorder's persisted heartbeat before activating the CLI, and prevent incompatible older updaters from replacing an upgraded recorder.
- Validate CLI ownership and installation directories before replacement. Package-managed installations remain under their package manager; user-owned standalone installations require explicit adoption.

### Compatibility

- Remote protocol remains v5. Managed SSH deployment still requires the center and remote to use the same source build. Existing source identities, configuration/history paths and disabled sync settings are preserved; updates do not install a recorder when none exists.
- Retain old version directories and legacy agent references until they can be cleaned safely. Restart already-running TUIs to use the selected new version. See [update scopes and recovery](docs/remote-updates.md).

## [0.5.0] - 2026-09-19

### Added

- Synchronize quota-remaining observations from explicitly configured sources and merge opted-in same-account histories without summing quota percentages across devices. Preserve observation times, reset-window boundaries and data-quality differences.
- Inspect remote agent version, source build ID, target and protocol before synchronization. Settings **[B] Update node** and `remote deploy HOST` fetch the matching official GitHub Release directly on the SSH host; published assets now include machine-generated agent manifests.
- Replace an existing remote recorder together with its agent, preserving collection options, paths, environment and enabled state. Durable upgrade journals support forward recovery; matching process/build/definition IDs and successful history heartbeats establish readiness before configuration activation and verification sync.
- Add an explicit development-only `remote deploy-dev` entry point, structured lifecycle/diagnostic/operation logs, and a PowerShell development TUI launcher with separate application, trace and performance logs.

### Fixed

- Preserve Windows private-state ACL boundaries without rejecting normal SSH configuration discovery, and harden Windows SSH invocation, temporary-state handling and diagnostics.
- Keep multiple remote sources visible in compact TUI layouts and distinguish operational status, persistent diagnostics and telemetry in logs.
- Bind remote live revisions to the exporter journal generation. Automatically recover legacy live caches and interrupted synchronization pages after updates, retain original receive timestamps and prevent stale bootstraps from overwriting newer active history.
- Avoid terminating a newly registered launchd recorder during activation, and distinguish a successful node update from incomplete verification sync so transient local locks or bandwidth limits do not roll back a working service.
- Read source-owned `token_usage_record` request evidence, deduplicate response identities across rollout copies, and suppress legacy counter mirrors only when coverage is proven. Subagent counters without a trustworthy baseline no longer attribute inherited cumulative usage.
- Preserve total-only usage explicitly as `unclassifiedTokens` when it is mixed with known input/output breakdowns. Invalid local session digests no longer discard healthy sessions or authorize deletion of their previous evidence.
- Resolve copied rollout filenames through session metadata without making unrelated canonical filenames exhaust the bounded owner probe budget.
- Publish safe remote lower bounds even when isolated rollout counters are incomplete. Partial scans cannot lower existing token/price/group evidence, degrade complete coverage, or delete omitted keys; exact session-fact publication remains gated on complete scans.

### Compatibility

- Remote protocol is now v5, history metric revision is 5, and rollout parser cache revision is 14. Upgrade both SSH endpoints together. During rapid development, older wire protocols are not translated or negotiated; managed deployment requires the matching source build ID, not only a matching version string.
- Local persisted-state recovery is separate from wire compatibility: live caches and interrupted pages recover automatically across exporter journal changes. Preserve source identities, configuration and account quota observations; follow [rebuild guidance](docs/remote-usage.md#rebuilding-incompatible-derived-data) only for incompatible pre-release derived aggregates. See the [node update and recorder recovery procedure](docs/remote-updates.md).
- A node update preserves disabled services and does not create a recorder when none is registered. Local bundle upload is explicitly development-only; normal updates never fall back from official Release downloads to arbitrary local executables. Restart already-running TUIs after upgrading.

## [0.4.0] - 2026-09-08

### Added

- Added opt-in SSH usage aggregation with an explicit per-host allowlist, node/generation pairing, manual readiness checks and synchronization, and independent global/per-host switches for recorder-driven automatic collection.
- Added source-aware history, bounded aggregate and session-fact synchronization, replica deduplication backed by digest/event evidence, read-only remote Overview rows, and All/Local/Node selection in Summary and Trends. Account quotas remain global and are not summed across machines.
- Added TUI remote-source management, explicit project merge/split mappings, retained-source include/exclude/purge controls, and per-host health, stale, fact-attention and process-pause diagnostics.
- Added recoverable remote cursors, live replacements and fact publication, per-source rolling bandwidth budgets, fair scheduling and retry backoff. Remote content previews remain redacted by default.
- Added local Docker Linux and UTM Windows verification runners with isolated source snapshots and recorded results, plus real SSH loopback coverage for bootstrap, incremental sync, replica facts, source selection and offline retention.
- Added GPT-6 Astra to the bundled Codex credit and API-equivalent pricing tables, including Standard/Fast and short/long-context rates.
- Added an optional startup-loaded `model-catalog.json` so model IDs, aliases, Codex credit weights, API prices, long-context behavior, and pricing metadata can be updated without recompiling. A complete example catalog is included in `docs/model-catalog.example.json`.
- Added history-backed `summary` and `trends` one-shot commands that use the same derived reports as the TUI, including Summary range/grain/metric selection, project/session/turn hierarchy and coverage, and Trends quota, weekly, and 15-minute series/readouts.
- Added a unified `health` command for snapshot, history, recorder, and service diagnostics, plus camelCase JSON output for `service status`. Text, pretty JSON, and compact single-line JSON are available without changing report contents.
- Added `--long-context` to Summary, Trends, and the existing snapshot/limits/tasks/turns/models/attribution/windows commands so scripts can explicitly select the optional Longx estimate without changing the saved TUI preference.

### Changed

- Hosted integration CI now runs on explicit manual checkpoints; version tags retain full release verification and weekly dependency auditing remains enabled. Local platform tests are the normal development path.
- Prefer a validated external model catalog when present and fall back to the bundled catalog only when the file is absent. Invalid, oversized, non-regular, or unsafe catalog files fail rate-dependent commands explicitly instead of silently changing pricing semantics.
- Shared Summary and Trends query derivation between CLI and TUI, including reset-cycle boundaries, partial/coverage semantics, local-wall-clock Summary buckets, and the namespace-scoped automatic 31-day backfill for incomplete `summary --range 30d` history.
- Defined one-shot report exit semantics as `0` for complete, `2` for usable partial, and `1` when no requested data is usable; unified health reports use `0` or `2` during normal reporting.
- Kept exact Summary metrics/values and Trends token readouts lossless in JSON with decimal strings, exposed Summary lower-bound state and recent service heartbeat explicitly, and persisted incomplete backfill cooldown markers after warning-bearing writes.
- Preserved the current Summary/Trends observation in memory when history persistence is unavailable, and limited `valueIsLowerBound` to selected values with omitted non-negative contributions instead of treating every partial diagnostic or clipped chart edge as a lower bound.
- Hardened report-path handling for non-Unicode paths and output aliases, including actual macOS volume case semantics, Unicode-aware comparisons, and Windows 128-bit file identities.

### Fixed

- Release diagnostic and state-file locks explicitly when their owners finish, including error paths, so inherited subprocess handles cannot leave log rotation, remote export or fact publication falsely busy.
- Recovered validated session-digest bindings on unchanged fact deltas, and stopped scheduling replica facts for sources excluded from aggregate queries.
- Kept independent fact failures and persistent SSH cleanup pauses visible after aggregate success, during bandwidth pauses, and across host re-pairing.
- Reclaimed SSH primary processes that leave their original Unix process group, accepted explicitly cache-free remote exporters, and allowed fresh history initialization on systems proven to have neither systemd nor an old recorder definition.
- Improved redaction mismatch recovery guidance so users can preserve default remote privacy instead of being directed only toward enabling previews.
- Bounded external service/terminal commands, preserved interrupted local history observations for replay, hardened recorder retries and quota projection, and updated dependencies to resolve audited advisories.

### Compatibility

- Both SSH endpoints need compatible v0.4 protocol/data revisions and effective model catalogs. No remote is imported, paired or enabled automatically during upgrade.
- History v1→v2 migration is one-way. Stop old collectors and replace/reinstall recorder services before cutover; existing legacy service definitions remain a migration blocker. Back up state before upgrading or attempting a rollback.
- Center and remote history profiles must agree on content redaction. With the default redacted remote configuration, use `--redact-content` consistently for the center's sync, TUI, reports and recorder. See [SSH usage and upgrade instructions](docs/remote-usage.md).
- Bumped the bundled estimator/API pricing revisions to 6/3 and remote protocol to v3. Remote negotiation and persisted remote projections now bind to the normalized model-catalog fingerprint so different mappings cannot be combined under matching numeric revisions.

## [0.3.1] - 2026-08-29

### Added

- Added a project usage Summary view for the current cycle, the last 7 days, and the last 30 days, with Tokens, estimated credit-rate, and API-equivalent metrics. Its project-colored stacked-area chart supports local `1d`, `12h`, `6h`, `3h`, and `1h` buckets, Top 6 + Other or all-project composition, exact mouse and keyboard inspection when points fit the plot, and honest Complete/Partial/Missing coverage gaps.

### Changed

- Balanced the wide Summary layout with a 1:1 tree/top-project row and a full-width chart below it, changed the expandable hierarchy to project/session/user turn, added a collapse-all control, and assigned project colors from stable project identities instead of the current ranking. Exact subagent branches are folded into the user turn that spawned them; unavailable delegated and direct-session turn links remain separate compact rows instead of being guessed.
- Persisted the Summary range, metric, chart grain, and all-project display preference across TUI restarts. Exact inspection, tree expansion, selection, and scrolling remain run-local navigation state.

### Compatibility

- Bumped the rollout parser cache revision and project-history breakdown revision for exact `spawn_agent` event linkage and per-turn message/usage attribution. Retained rollout evidence rebuilds older nonzero buckets, while trustworthy closed zero buckets are promoted without fabricating a turn split.
- Bumped the TUI preference state to version 5. Older state files load the new Summary preferences with the existing `Cycle`, `Tokens`, `1d`, and Top 6 + Other defaults.

## [0.3.0] - 2026-08-28

### Added

- Added token-only API-equivalent model-call costs for the current 5-hour and weekly Codex reset cycles. The calculation uses a versioned OpenAI API price catalog, preserves Standard/Fast and short/long-context request boundaries, prices regular input, cached input, cache writes, and output separately, and reports unpriced coverage instead of applying a fallback to unknown models or tiers.
- Added exact fixed-point pico-USD values to snapshot JSON and API-equivalent totals/ranges to the Models summary, per-model rows, task/turn window output, and selected-turn detail. Totals include per-model coverage and distinguish rollout usage samples from request counts. Tool-call, container, storage, search-call, tax, regional, and contract-specific charges are intentionally excluded.
- Added a `4 Settings` top-level TUI page. Its Display group controls theme, Turns/Models panels, and `EST Longx`; its global Table columns group controls Tokens, Token share, Estimated quota, and API equivalent columns across Tasks, Turns, and Models. These choices are persisted with the other TUI preferences.

### Changed

- Clarified the Overview long-context control as `[L]EST Longx`: it changes only the optional Codex quota estimate projection. API-equivalent cost always follows the API pricing catalog and is unaffected by this display preference.
- Tasks and Turns now show an independent `API EQ.` value for each visible row in the selected 5-hour or weekly scope. These values are not lifetime totals, show `-` when the selected window or all local data is unavailable, append `+` when incomplete rollout coverage makes the subtotal a lower bound, and do not change when `EST Longx` is toggled. API columns size to the rendered values instead of truncating ranges; identity columns remain fixed, while narrow panels may temporarily omit lower-priority enabled metric columns.
- Current plain ThreadSpawn subagents can now recover their effective service tier from provenance-gated settings snapshots when structured spawn metadata explicitly records no custom role and the child model matches. Newer settings always supersede older state; only in this gated path does an absent or null tier mean API `default`. Legacy/custom-role/model-mismatch records and other missing or unknown tiers remain unpriced instead of using a guessed API rate.
- `codex-auto-review` now uses `gpt-5.6-luna` as an explicit API-pricing proxy while retaining its observed model label. Recorded Standard/Fast tiers are honored, a missing tier defaults to Standard, and `api_price_codex_auto_review_luna_proxy` discloses the routing assumption without reducing priced coverage; the API pricing catalog revision is now 2.

### Fixed

- Added a rendered tree regression for collapsed API-equivalent totals: the visible parent includes its own amount and every hidden descendant, preserves min/max ranges, and appends `+` when any hidden usage remains unpriced.

### Compatibility

- Bumped snapshot JSON to schema version 2 and added `apiPricing`, per-window `apiEquivalentCost`, and per-entity fixed-point cost fields. Pico-USD values serialize as decimal strings so large totals remain exact in JavaScript clients.
- Bumped the TUI preference state to version 4 and added default-on global `tableColumns` flags. Older state files load the new columns as enabled; future-version files remain protected from overwrite.

## [0.2.9] - 2026-08-27

### Changed

- Added an opt-in `[L]Long×` TUI switch for API-style long-context weighting. It is off by default because the Codex subscription credit card does not publish the API's exact per-request formula. When enabled, verified requests with more than 272K input tokens use the API-published 2x input/cached-input and 1.5x output multipliers for supported model profiles; unverifiable large cumulative deltas retain the base rate and report `long_context_usage_unknown` instead of being guessed.
- Recorder history now stores the base Codex credit proxy and the optional API long-context extra together. Overview attribution and Trends `~EST` charts switch between those paired projections immediately, without recollecting data or changing the recorder service configuration. The saved TUI preference defaults to off on first use.
- Preserved `cache_write_input_tokens` from rollout counters as an input subset for exact deltas and request-boundary checks. The Codex credit proxy does not add a separate cache-write charge because the published Codex credit card has no cache-write row.

### Fixed

- On Windows, automatic Codex CLI discovery now skips the non-launchable Desktop packaged resource, prefers a runnable CLI from `PATH` or the installed standalone fallback, and reports an actionable error when neither is available.
- Prioritized the ordinary `codex` 5h and weekly quota gauges ahead of auxiliary rate-limit buckets while keeping reset-credit reminder placement aligned with the reordered gauges.

### Internal

- Normalized Windows executable-path assertions so release verification does not depend on verbatim temporary-path formatting.

### Compatibility

- Bumped the rollout parser cache revision to 4, the estimator revision to 5, the history metric revision to 3, and the TUI state version to 3. Released estimator-revision-3 base history is retained but cannot provide the optional multiplier until rebuilt; development-only revision-4 single-projection history is discarded because its base and API extra cannot be separated safely. Other incompatible revisions remain isolated, and mixed-revision `~EST` stays unavailable/partial.
- Existing recorder-service processes should be restarted after upgrading so resident writers use parser revision 4 and the dual-projection history schema. Switching `[L]Long×` afterward does not require reinstalling or restarting the service.

## [0.2.8] - 2026-08-26

### Changed

- Aligned Codex credit weighting with OpenAI's [August 21, 2026 token-based rate card](https://learn.chatgpt.com/docs/pricing): GPT-5.6 Sol and Daybreak Blue now use 100/10/500 input/cached-input/output credits per 1M tokens, while the unchanged Terra, Luna, GPT-5.5, GPT-5.4, GPT-5.4 mini, and Daybreak Red rows retain their published rates. Sol's promotional pricing is currently documented as available at least through November 21, 2026.
- Added the current `daybreak-blue-latest` and `daybreak-red-latest` aliases plus the `gpt-5.6-cyber` model ID. The legacy `gpt-5.5-cyber` slug remains mapped to the Daybreak Red row, and GPT-5.3-Codex/GPT-5.2 mappings remain only for historical rollout compatibility rather than being described as current official rate-card rows.

### Fixed

- Restored Windows account-quota collection by preferring the installed standalone Codex CLI over the non-launchable Desktop packaged resource, using the current default stdio App Server transport, and allowing additional CLI cold-start time.
- Treated an unavailable optional `account/usage/read` RPC as protocol-compatible, bounded external diagnostics, and kept a stable actionable App Server/CLI warning between the session panels and Models instead of letting transient refresh state consume the session area.

### Compatibility

- Bumped the estimator revision to 3 for the updated Sol weight and Daybreak mappings. Rebuildable points inside the configured rollout scan range may replace older revisions when their unweighted evidence is no worse; unrebuildable revision-1/2 points remain stored, and mixed-revision windows keep `~EST` unavailable and partial instead of combining incompatible weights.

## [0.2.7] - 2026-08-18

### Fixed

- Restored turn message previews for Codex rollout files that emit user prompts as `response_item` records, while excluding injected AGENTS, environment, internal-context, and plugin envelopes.
- Counted exact first samples after resumed rollout token-counter epochs when `total_token_usage` and `last_token_usage` prove the reset boundary, instead of reporting and dropping them as ambiguous.

## [0.2.6] - 2026-08-10

### Changed

- Deferred the Codex App Server account refresh until after the TUI's first frame, while keeping the initial local rollout snapshot and history load synchronous.
- Added bounded 5-second and 10-second retries for missing, partial, stale, or failed reset-credit refreshes before returning to the normal 45-second account interval.

### Fixed

- Preserved recently fetched reset-credit details across transient omitted or `null` responses for at most five minutes, without extending their original observation time or retaining expired details.
- Avoided persisting stale online quota-window samples while the deferred account refresh is incomplete; offline history collection continues to retain its local fallback observations.

## [0.2.5] - 2026-08-10

### Changed

- Replaced the API-dollar short-context weighting proxy with OpenAI's token-based Codex credit rate card for the `gpt-5.6` Sol alias, GPT-5.6 Sol/Terra/Luna, GPT-5.5, GPT-5.5 Cyber, GPT-5.4, GPT-5.4 mini, GPT-5.3-Codex, GPT-5.2, and the historical `gpt-5.2-codex` slug.
- Applied the published Fast credit multipliers to both `serviceTier=fast` and `serviceTier=priority`, retained GPT-5.6 Luna as the explicit fallback for unknown non-Spark models, and continued excluding GPT-5.3-Codex-Spark while its rate remains a research preview.
- Renamed user-facing estimate explanations from price-weighted to Codex credit-rate-weighted; `~EST` remains a low-confidence allocation of the account gauge rather than server per-task accounting.

### Compatibility

- Bumped the estimator revision to 2. Overlapping local buckets and weekly points are rebuilt from rollout calls still in the configured scan range, and revision-aware upsert replaces older points when unweighted evidence is no worse. Older points that cannot be rebuilt remain isolated; mixed-revision windows keep `~EST` unavailable and partial instead of silently combining mappings.
- Changed the attribution method identifier from `current_codex_gauge_short_context_price_weighted_proxy` to `current_codex_gauge_credit_rate_weighted_proxy`.
- A small subset of Enterprise workspaces still uses OpenAI's legacy per-message rate card. The monitor cannot detect that migration state from local rollout data, so revision-2 estimates do not represent the applicable legacy card for those workspaces.

## [0.2.4] - 2026-07-31

### Added

- Added an interactive Trends inspector with keyboard navigation and mouse click/drag selection. Readouts preserve exact sampled values and timestamps, and 15-minute bars show their precise bucket interval.

### Changed

- Increased local token and `~EST` bar resolution from 30-minute to UTC-aligned 15-minute buckets while keeping weekly cumulative sampling at 30 minutes.
- Added exact as-of values to Quota and Weekly line charts while leaving point-in-time values off the 15-minute bar charts.

### Compatibility

- Bumped history shards to format and metric revision 2. Legacy quota and weekly cumulative history are retained, while indivisible 30-minute local buckets are discarded and recent 15-minute buckets are rebuilt from rollout files still in the configured scan range.
- Bumped performance-log schema to version 4 and renamed the history volume field from `halfHourBuckets` to `localBuckets`.
- Existing recorder-service installations must be reinstalled after upgrading so the resident process restarts with history format 2 support.

## [0.2.3] - 2026-07-29

### Added

- Added native 64-bit Windows CI and direct GitHub Release distribution as a checksummed `x86_64-pc-windows-msvc` executable.
- Added PowerShell-safe copied resume commands and Windows `codex.cmd`/`PATHEXT` command discovery.
- Added persistent 90-day quota, local-token, and estimated-usage history with weekly trajectories and 30-minute bars in the new Trends view.
- Added an optional foreground recorder and per-user launchd, systemd, or Windows Task Scheduler service so quota history can continue while the TUI is closed.

### Changed

- Collapsed every task-tree node by default while preserving explicit expansion choices across refreshes.
- Reduced steady-state refresh overhead by caching rollout discovery, batching TUI history writes, retaining live staged data, and expanding performance diagnostics.

### Fixed

- Used `%USERPROFILE%\.codex` when Windows does not provide `HOME`, and made persisted TUI state replacement work on Windows.
- Kept the latest Trends window and recorder-health age tied to wall-clock time, and included both weekly cycles when a 30-minute estimate view crosses a reset.
- Preserved distinct history namespaces for non-UTF-8 Codex home paths.
- Made recorder health account for custom collection intervals, preserved the install-time `PATH` on Windows, and unloaded launchd services even when their plist was already missing.
- Reported native Windows process CPU, memory, peak-memory, and generic I/O counters in performance logs; renamed the cross-platform process counters to `ioReadBytes` and `ioWrittenBytes` under performance-log schema v2.
- Preserved all loaded Quota Remaining reset cycles so resets appear as observed jumps while genuine recorder gaps remain disconnected.

## [0.2.2] - 2026-07-26

### Added

- Added an exact local expiry reminder inside the Overview weekly quota gauge when the earliest complete, current, available Codex reset credit expires before the ordinary Codex weekly reset.

## [0.2.1] - 2026-07-18

### Added

- Added opt-in `--perf-log <FILE>` JSONL diagnostics for refresh stages, redraws, event wakeups, process CPU, memory footprint, page-ins, and disk I/O.

### Changed

- Parsed append-only rollout tails and incrementally reduced only affected threads, while safely falling back to a full parse for rewrites, truncation, replacement, or unstable files.
- Skipped materialization and snapshot derivation when rollout data and freshness state are unchanged.
- Replaced fixed-rate TUI drawing with dirty, event-driven redraws and ignored passive mouse motion.
- Compacted cached rollout events and collapsed consecutive foreign token baselines to reduce steady-state memory use.

### Internal

- Added cache fast-path, incremental-equivalence, redraw-state, mouse-capture, and performance-log coverage.
- Expanded refresh metrics with cache size, parsed-line, tail/full parse, incremental-reduce, and per-stage timing counters.

### Compatibility

- Snapshot JSON remains schema version 1. The rollout parser cache revision is bumped, so the first run rebuilds parsed rollout cache entries once before returning to the incremental path.

## [0.2.0] - 2026-07-17

### Added

- Renamed the Data Health view to Other and added a unified Resets table for quota windows and reset credits.
- Display reset-credit status, grant time, exact local reset time, provenance, stale state, missing details, and backend or viewport truncation.
- Added reset-credit details to Limits text and JSON output while preserving the distinction between `credits: null` and `credits: []`.

### Changed

- Simplified estimated-quota confidence presentation: entity rows now use `~` or `-`, while method, external-activity risk, and partial reasons live in the scope summary.
- Moved the task-status legend under the Tasks panel so it remains visible when Turns is collapsed.
- Preserved reset-credit details across failed refreshes as stale data without reading `auth.json` or calling the reset-credit consume API.

### Fixed

- Avoided double-counting rollout copies when an active session already covers the matching archived rollout.
- Rejected non-finite quota percentages so invalid windows cannot enter snapshots or estimates.
- Kept valid quota windows, reset-credit counts, and valid credit rows when optional reset-credit details are malformed.

### Internal

- Split large TUI, output, rollout, and session-launch test modules into focused helpers and test files.
- Expanded coverage for reset-credit parsing, cache compatibility, narrow terminals, keyboard and mouse behavior, and release installation.

### Compatibility

- JSON schema remains version 1. Existing confidence and preferred five-hour fields keep their prior meaning; reset-credit fields are additive and backward compatible.

[Unreleased]: https://github.com/ghostroller/codex-usage-monit/compare/v0.8.2...HEAD
[0.8.2]: https://github.com/ghostroller/codex-usage-monit/compare/v0.8.1...v0.8.2
[0.8.1]: https://github.com/ghostroller/codex-usage-monit/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/ghostroller/codex-usage-monit/compare/v0.7.4...v0.8.0
[0.7.4]: https://github.com/ghostroller/codex-usage-monit/compare/v0.7.3...v0.7.4
[0.7.3]: https://github.com/ghostroller/codex-usage-monit/compare/v0.7.2...v0.7.3
[0.7.2]: https://github.com/ghostroller/codex-usage-monit/compare/v0.7.1...v0.7.2
[0.7.1]: https://github.com/ghostroller/codex-usage-monit/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/ghostroller/codex-usage-monit/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/ghostroller/codex-usage-monit/compare/v0.5.2...v0.6.0
[0.5.2]: https://github.com/ghostroller/codex-usage-monit/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/ghostroller/codex-usage-monit/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/ghostroller/codex-usage-monit/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/ghostroller/codex-usage-monit/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/ghostroller/codex-usage-monit/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/ghostroller/codex-usage-monit/compare/v0.2.9...v0.3.0
[0.2.9]: https://github.com/ghostroller/codex-usage-monit/compare/v0.2.8...v0.2.9
[0.2.8]: https://github.com/ghostroller/codex-usage-monit/compare/v0.2.7...v0.2.8
[0.2.7]: https://github.com/ghostroller/codex-usage-monit/compare/v0.2.6...v0.2.7
[0.2.6]: https://github.com/ghostroller/codex-usage-monit/compare/v0.2.5...v0.2.6
[0.2.5]: https://github.com/ghostroller/codex-usage-monit/compare/v0.2.4...v0.2.5
[0.2.4]: https://github.com/ghostroller/codex-usage-monit/compare/v0.2.3...v0.2.4
[0.2.3]: https://github.com/ghostroller/codex-usage-monit/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/ghostroller/codex-usage-monit/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/ghostroller/codex-usage-monit/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/ghostroller/codex-usage-monit/compare/v0.1.1...v0.2.0
