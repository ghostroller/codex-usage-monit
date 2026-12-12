use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::bounded_io::{BoundedLine, read_bounded_line};
use crate::cache::{
    validate_private_cache_directory, validate_private_cache_file, write_private_atomically,
};
use crate::config::CollectConfig;
use crate::domain::{
    AgentInteraction, AgentInteractionKind, CollectionStats, Confidence, LimitWindow, Provenance,
    RateObservation, RolloutDataset, TaskRecord, TaskStatus, TokenUsage, TurnRecord, TurnStatus,
    UsageCall,
};
use crate::session_index::load_thread_titles;
use crate::startup_progress::{StartupLoadProgressTracker, StartupLoadStage};
use crate::time::{Duration as SignedDuration, UtcTimestamp};
use crate::trace::{TraceFields, TraceOutcome};

mod request_evidence;
use request_evidence::{PendingMirror, covered_request_prefixes, deduplicate_native_calls};
mod parsed_events;
use parsed_events::ParsedEvents;
mod request_timing;
use request_timing::{RequestTiming, RequestTimingEvidence, TimingEvidenceKind, UserInputSource};

const TURN_MESSAGE_PREVIEW_CHARS: usize = 72;
const ROLLOUT_CACHE_FORMAT_VERSION: u32 = 3;
// Bump when the projected event schema or replay semantics change.
const ROLLOUT_PARSER_REVISION: u32 = 23;
// Keep the historical flat namespace as a read-only migration source. The
// active cache lives below a format/parser generation so an incompatible old
// entry can neither shadow a current entry nor consume the current budget.
const ROLLOUT_CACHE_DIRECTORY: &str = "rollouts-v1";
const MAX_PERSISTENT_ENTRY_BYTES: u64 = 256 * 1024 * 1024;
const MAX_PERSISTENT_PREFIX_HASH_BYTES: u64 = 8 * 1024 * 1024;
const LARGE_PREFIX_GUARD_WINDOWS: usize = 3;
const LARGE_PREFIX_GUARD_WINDOW_BYTES: usize = 1024;
const MAX_PERSISTENT_CACHE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_PERSISTENT_CACHE_ENTRIES: usize = 2_000;
const PERSISTENT_WRITE_DEBOUNCE: Duration = Duration::from_secs(30);
const PERSISTENT_WRITE_RETRY_INITIAL: Duration = Duration::from_secs(30);
const PERSISTENT_WRITE_RETRY_MAX: Duration = Duration::from_secs(15 * 60);
const PERSISTENT_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60 * 60);
const STALE_CACHE_TEMP_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const DISCOVERY_FULL_RESCAN_INTERVAL: Duration = Duration::from_secs(30);
const DISCOVERY_INCOMPLETE_RESCAN_INTERVAL: Duration = Duration::from_secs(10);
// Interactive refreshes may observe several active rollout files advancing at
// once. Parsing/reduction remains incremental, but delay the expensive cloned
// dataset + downstream snapshot projections briefly so one burst produces one
// coherent UI update instead of repeatedly deriving the same full lookback.
const SNAPSHOT_MATERIALIZE_COALESCE_INTERVAL: Duration = Duration::from_secs(10);
const TAIL_GUARD_BYTES: usize = 256;
const OWNER_PROBE_MAX_BYTES: u64 = 64 * 1024;
const OWNER_PROBE_MAX_LINES: usize = 32;
const OWNER_PROBE_MAX_FILES_PER_SCAN: usize = 64;
const LOCAL_COVERAGE_BUCKET_SECONDS: i64 = 15 * 60;
// Tool results can legitimately make rollout records large. This ceiling is
// intentionally much larger than ordinary records while still bounding serde.
const ROLLOUT_MAX_LINE_BYTES: usize = 32 * 1024 * 1024;
const ROLLOUT_MAX_WARNINGS_PER_FILE: usize = 64;
const ROLLOUT_MAX_WARNINGS: usize = 128;
const USAGE_EVENT_ID_DOMAIN: &[u8] = b"codex-usage-monit/usage-event/fallback/v1\0";
const USAGE_EVENT_ID_PREFIX: &str = "usage-sha256-v1-";
const NATIVE_USAGE_EVENT_ID_PREFIX: &str = "usage-native-sha256-v1-";

#[derive(Clone, Debug, PartialEq, Eq)]
struct RolloutFile {
    path: PathBuf,
    modified_at: UtcTimestamp,
    fingerprint: FileFingerprint,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FileFingerprint {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(windows)]
    volume_serial: Option<u64>,
    #[cfg(windows)]
    file_id: Option<[u8; 16]>,
    #[cfg(windows)]
    creation_time: u64,
    #[cfg(windows)]
    last_write_time: u64,
}

impl FileFingerprint {
    fn from_path_and_metadata(_path: &Path, metadata: &Metadata) -> std::io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;

        #[cfg(windows)]
        let stable_identity = windows_stable_file_identity(_path).ok();
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            dev: metadata.dev(),
            #[cfg(unix)]
            ino: metadata.ino(),
            #[cfg(unix)]
            ctime: metadata.ctime(),
            #[cfg(unix)]
            ctime_nsec: metadata.ctime_nsec(),
            #[cfg(windows)]
            volume_serial: stable_identity.map(|identity| identity.0),
            #[cfg(windows)]
            file_id: stable_identity.map(|identity| identity.1),
            #[cfg(windows)]
            creation_time: metadata.creation_time(),
            #[cfg(windows)]
            last_write_time: metadata.last_write_time(),
        })
    }

    fn same_source_identity(&self, other: &Self) -> bool {
        #[cfg(unix)]
        {
            return self.dev == other.dev && self.ino == other.ino;
        }
        #[cfg(windows)]
        {
            return windows_stable_identity_matches(
                self.volume_serial,
                self.file_id,
                other.volume_serial,
                other.file_id,
            );
        }
        #[allow(unreachable_code)]
        false
    }
}

impl PartialEq for FileFingerprint {
    fn eq(&self, other: &Self) -> bool {
        if self.len != other.len || self.modified != other.modified {
            return false;
        }
        #[cfg(unix)]
        {
            return self.dev == other.dev
                && self.ino == other.ino
                && self.ctime == other.ctime
                && self.ctime_nsec == other.ctime_nsec;
        }
        #[cfg(windows)]
        {
            return windows_snapshot_identity_matches(
                self.creation_time,
                self.last_write_time,
                self.volume_serial,
                self.file_id,
                other.creation_time,
                other.last_write_time,
                other.volume_serial,
                other.file_id,
            );
        }
        #[allow(unreachable_code)]
        true
    }
}

impl Eq for FileFingerprint {}

#[cfg(windows)]
fn windows_stable_file_identity(path: &Path) -> std::io::Result<(u64, [u8; 16])> {
    use std::mem::size_of;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo, GetFileInformationByHandleEx,
    };

    let mut options = fs::OpenOptions::new();
    options
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    let file = options.open(path)?;
    let mut info = FILE_ID_INFO::default();
    let result = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

#[cfg(any(windows, test))]
fn windows_stable_identity_matches(
    left_volume: Option<u64>,
    left_id: Option<[u8; 16]>,
    right_volume: Option<u64>,
    right_id: Option<[u8; 16]>,
) -> bool {
    matches!(
        (left_volume, left_id, right_volume, right_id),
        (Some(left_volume), Some(left_id), Some(right_volume), Some(right_id))
            if left_volume == right_volume && left_id == right_id
    )
}

#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments)]
fn windows_snapshot_identity_matches(
    left_creation_time: u64,
    left_last_write_time: u64,
    left_volume: Option<u64>,
    left_id: Option<[u8; 16]>,
    right_creation_time: u64,
    right_last_write_time: u64,
    right_volume: Option<u64>,
    right_id: Option<[u8; 16]>,
) -> bool {
    if left_creation_time != right_creation_time || left_last_write_time != right_last_write_time {
        return false;
    }
    match (left_volume, left_id, right_volume, right_id) {
        (Some(left_volume), Some(left_id), Some(right_volume), Some(right_id)) => {
            left_volume == right_volume && left_id == right_id
        }
        // Some filesystems and network shares do not support FileIdInfo. A
        // stable metadata fallback keeps pre/post-read and directory checks
        // usable, while `same_source_identity` above still refuses tail reuse
        // unless both sides have a complete stable identity.
        (None, None, None, None) => true,
        // A one-sided identity query failure cannot prove that the path still
        // names the same object. A later stable probe can recover naturally.
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectedFile {
    path: PathBuf,
    fingerprint: FileFingerprint,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum ParsedEvent {
    RequestUsage(Box<RequestUsageEvent>),
    SessionMeta {
        timestamp: UtcTimestamp,
        payload: Map<String, Value>,
    },
    ForeignCounterBaseline {
        timestamp: UtcTimestamp,
        total_usage: TokenUsage,
    },
    ForeignThreadSettingsBaseline {
        timestamp: UtcTimestamp,
        model: Option<String>,
        service_tier: Option<String>,
    },
    UserMessage {
        timestamp: UtcTimestamp,
        preview: String,
        turn_id: Option<String>,
        source: UserMessageSource,
    },
    AgentCall {
        requested_at: Option<UtcTimestamp>,
        call_id: String,
        parent_turn_id: String,
        kind: AgentInteractionKind,
    },
    AgentActivity {
        recorded_at: Option<UtcTimestamp>,
        occurred_at: Option<UtcTimestamp>,
        call_id: String,
        child_thread_id: String,
        kind: AgentInteractionKind,
    },
    ThreadSettingsApplied {
        timestamp: UtcTimestamp,
        service_tier: Option<String>,
    },
    Activity {
        timestamp: UtcTimestamp,
    },
    TurnContext {
        timestamp: UtcTimestamp,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        has_explicit_timestamp: bool,
        payload: Map<String, Value>,
    },
    RequestTiming {
        timestamp: Option<UtcTimestamp>,
        turn_id: Option<String>,
        kind: TimingEvidenceKind,
    },
    TaskStarted {
        timestamp: UtcTimestamp,
        turn_id: String,
        started_at: Option<UtcTimestamp>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        causality: Option<Box<TurnCausalityEvidence>>,
    },
    TaskComplete {
        timestamp: UtcTimestamp,
        turn_id: String,
        completed_at: Option<UtcTimestamp>,
        duration_ms: Option<u64>,
    },
    TurnAborted {
        timestamp: UtcTimestamp,
        turn_id: String,
        completed_at: Option<UtcTimestamp>,
        duration_ms: Option<u64>,
        failed: bool,
    },
    TokenCount(Box<TokenCountEvent>),
}

// These two payloads would otherwise set the inline size of every Activity
// event. Box keeps their existing externally tagged serialized object shape.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct RequestUsageEvent {
    timestamp: UtcTimestamp,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    has_explicit_timestamp: bool,
    turn_id: String,
    response_id: String,
    usage: TokenUsage,
    turn_usage: Option<TokenUsage>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct TokenCountEvent {
    timestamp: UtcTimestamp,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    has_explicit_timestamp: bool,
    line_number: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_id: Option<Box<str>>,
    total_usage: Option<TokenUsage>,
    #[serde(default)]
    last_usage: Option<TokenUsage>,
    // An absent quota should not reserve both limit windows in every counter.
    rate_limits: Option<Box<CachedRateLimits>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum UserMessageSource {
    ResponseItem,
    EventMessage,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct CachedRateLimits {
    limit_id: String,
    primary: Option<LimitWindow>,
    secondary: Option<LimitWindow>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TokenCounterSample<'a> {
    turn_id: Option<&'a str>,
    total: Option<TokenUsage>,
    last: Option<TokenUsage>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TailGuard {
    len: u16,
    hash: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ParsedFile {
    owner_thread_id: Option<String>,
    activity_updated_at: Option<UtcTimestamp>,
    events: ParsedEvents,
    parsed_lines: usize,
    skipped_lines: usize,
    unreadable_files: usize,
    warnings: Vec<String>,
    #[serde(default)]
    suppressed_warnings: usize,
    complete: bool,
    #[serde(default)]
    source_lines: usize,
    #[serde(default)]
    owning_created_at: Option<UtcTimestamp>,
    /// Stable, content-derived bounds used to order multiple files belonging
    /// to the same thread. Unlike filesystem mtimes these survive copies,
    /// restores, and explicit `touch` operations.
    #[serde(default)]
    replay_started_at: Option<UtcTimestamp>,
    #[serde(default)]
    replay_updated_at: Option<UtcTimestamp>,
    /// Whether every content event that participates in replay supplied a
    /// stable timestamp. This must be true before timestamp bounds can safely
    /// order multiple files for the same thread.
    #[serde(default)]
    replay_timestamps_complete: bool,
    #[serde(default)]
    replaying_foreign_history: bool,
    #[serde(default)]
    ends_with_newline: bool,
    #[serde(default)]
    tail_guard: TailGuard,
    #[serde(default)]
    foreign_baseline_events: usize,
    #[serde(default)]
    inherit_foreign_thread_settings: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedFile {
    fingerprint: FileFingerprint,
    #[serde(with = "shared_parsed_file")]
    parsed: Arc<ParsedFile>,
}

// Arc is an in-process ownership detail. Keep the persisted ParsedFile object
// identical without enabling serde's global rc feature.
mod shared_parsed_file {
    use super::*;

    pub(super) fn serialize<S: serde::Serializer>(
        parsed: &Arc<ParsedFile>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        parsed.as_ref().serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Arc<ParsedFile>, D::Error> {
        ParsedFile::deserialize(deserializer).map(Arc::new)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CacheKey {
    codex_home: PathBuf,
    redact_content: bool,
}

#[derive(Clone, Debug, Default)]
struct ReducedRollouts {
    threads: HashMap<String, ThreadBuilder>,
    dataset: RolloutDataset,
    replay_warnings: HashMap<PathBuf, Vec<String>>,
    ambiguous_token_resets: HashMap<PathBuf, usize>,
    replay_order_warnings: HashMap<PathBuf, Vec<String>>,
    ambiguous_replay_orders: HashMap<PathBuf, usize>,
    incomplete_counter_threads: HashSet<String>,
    suppressed_warnings: usize,
    replay_order_suppressed_warnings: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum OwnerProbe {
    Found(String),
    NoOwner,
    Uncertain,
}

#[derive(Clone, Debug)]
struct CachedOwnerProbe {
    fingerprint: FileFingerprint,
    result: OwnerProbe,
}

#[derive(Debug, Default)]
struct ReplayPlan {
    subsumed_archives: HashSet<PathBuf>,
    enriched_active: HashMap<PathBuf, Arc<ParsedFile>>,
    incomplete_counter_threads: HashSet<String>,
    replay_order_warnings: HashMap<PathBuf, Vec<String>>,
    ambiguous_replay_orders: HashMap<PathBuf, usize>,
    suppressed_warnings: usize,
}

#[derive(Clone, Copy, Debug)]
struct ReplayRange {
    started_at: Option<UtcTimestamp>,
    updated_at: Option<UtcTimestamp>,
    timestamps_complete: bool,
}

/// Diagnostics for the most recent cached scan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RolloutCacheRefresh {
    /// Whether this refresh walked the complete rollout directory tree.
    pub discovery_full_scan: bool,
    /// Whether the inventory used by this refresh was complete. Defaults to
    /// false until discovery has produced an inventory for the current scan.
    pub discovery_complete: bool,
    /// Whether the in-memory discovery inventory was reused.
    pub discovery_cache_hit: bool,
    /// Whether a cached inventory was discarded after a metadata/config check.
    pub discovery_invalidated: bool,
    /// Rollout files probed directly during discovery.
    pub discovery_probed_files: usize,
    /// Rollout directories probed directly during discovery.
    pub discovery_probed_dirs: usize,
    pub reused_files: usize,
    pub reparsed_files: usize,
    /// Changed append-only files parsed from their previous byte boundary.
    pub tail_parsed_files: usize,
    /// New bytes consumed by successful append-only tail parsing.
    pub tail_parsed_bytes: u64,
    /// Source bytes read to validate cached byte-boundary tail guards. A
    /// restart tail hit validates once during hydration and once before seek.
    pub tail_guard_validation_bytes: u64,
    /// Files parsed from byte zero, including new/replaced/truncated files.
    pub full_parsed_files: usize,
    /// Source bytes consumed when the stable result required a parse from byte
    /// zero. Earlier failed/tail retries are included because they are real I/O.
    pub full_parsed_bytes: u64,
    /// Files hydrated from the user-level parsed rollout cache.
    pub disk_reused_files: usize,
    /// Unchanged files hydrated from disk without parsing rollout JSON.
    pub disk_exact_reused_files: usize,
    /// Growing files whose validated persisted prefix was hydrated so parsing
    /// could resume at the previous byte boundary in a fresh process.
    pub disk_tail_reused_files: usize,
    /// Unchanged large files validated with bounded guards and hydrated from
    /// disk without parsing rollout JSON.
    pub disk_large_exact_reused_files: usize,
    /// Growing large files validated with bounded guards and resumed from a
    /// persisted byte boundary in a fresh process.
    pub disk_large_tail_reused_files: usize,
    /// Source bytes read solely to validate or create persistent cache hashes.
    pub persistent_hash_bytes: u64,
    /// Subset of `persistent_hash_bytes` read for bounded large-prefix guards.
    pub persistent_large_guard_bytes: u64,
    /// Persistent entries that were absent or stale for the current fingerprint.
    pub disk_misses: usize,
    /// Persistent entries that could not be decoded or validated.
    pub disk_corrupt_files: usize,
    /// Parsed entries successfully persisted during this refresh.
    pub disk_written_files: usize,
    /// Best-effort persistent writes that failed without affecting the snapshot.
    pub disk_write_failures: usize,
    /// Dirty entries deferred while a previous write failure is backing off.
    pub disk_deferred_files: usize,
    /// Entries whose bounded serialized form exceeded a cache safety limit and
    /// were not written.
    pub disk_oversized_files: usize,
    /// Milliseconds until deferred persistent writes are eligible to retry.
    pub disk_write_retry_ms: u64,
    /// Old persistent entries removed by best-effort size pruning.
    pub disk_pruned_files: usize,
    /// Stale atomic-write temporary files removed during maintenance.
    pub disk_pruned_temp_files: usize,
    /// Number of files parsed a second time after changing during the first read.
    pub stability_retries: usize,
    pub rebuilt: bool,
    /// Threads replayed without rebuilding unrelated thread state.
    pub incrementally_reduced_threads: usize,
    /// Whether this refresh rebuilt all selected rollout state.
    pub full_rebuild: bool,
    pub discover_us: u64,
    pub cache_load_us: u64,
    pub parse_us: u64,
    pub cache_save_us: u64,
    pub reduce_us: u64,
    pub materialize_us: u64,
    /// Number of `session_index.jsonl` content-read attempts.
    pub session_index_reads: usize,
    /// Whether the cached session-title snapshot was reused unchanged.
    pub session_index_reused: bool,
}

/// Cheap, content-free counters for runtime performance diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RolloutCacheMetrics {
    pub selected_files: usize,
    pub selected_bytes: u64,
    pub parsed_lines: usize,
    pub cached_events: usize,
    pub foreign_baseline_events: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DiscoveryState {
    stats: CollectionStats,
    warnings: Vec<String>,
    suppressed_warnings: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DiscoveryKey {
    codex_home: PathBuf,
    lookback_days: i64,
    max_files: usize,
}

#[derive(Debug)]
struct DiscoveryCache {
    key: DiscoveryKey,
    inventory: HashMap<PathBuf, RolloutFile>,
    owner_index: DiscoveryOwnerIndex,
    directories: HashMap<PathBuf, FileFingerprint>,
    roots: Vec<(PathBuf, Option<FileFingerprint>)>,
    warnings: Vec<String>,
    suppressed_warnings: usize,
    unreadable_files: usize,
    complete: bool,
    full_scan_at: Instant,
    logical_now: UtcTimestamp,
}

#[derive(Debug, Default)]
struct DiscoveryOwnerIndex {
    selected_paths: HashSet<PathBuf>,
    omitted_filename_threads: HashSet<String>,
    /// Paths without a canonical thread UUID in the filename. Keep one extra
    /// sentinel entry so replay can distinguish an exact bounded set from an
    /// overflow without traversing the lifetime inventory again.
    omitted_ambiguous_candidates: Vec<PathBuf>,
    /// Canonical paths are only content-probe candidates when selected
    /// filenames cannot themselves establish a trustworthy UUID mapping.
    omitted_canonical_candidates: Vec<PathBuf>,
}

/// Reuses parsed rollout files across refreshes while preserving global token
/// counter semantics during reduction.
#[derive(Debug, Default)]
pub struct RolloutCache {
    key: Option<CacheKey>,
    files: HashMap<PathBuf, CachedFile>,
    selected: Vec<SelectedFile>,
    reduced: Option<ReducedRollouts>,
    session_titles: SessionTitleCache,
    dirty_files: HashSet<PathBuf>,
    unpersistable_files: HashMap<PathBuf, u64>,
    disk_last_write: HashMap<PathBuf, Instant>,
    disk_write_retry_after: Option<Instant>,
    disk_write_backoff: Duration,
    last_disk_prune: Option<Instant>,
    last_refresh: RolloutCacheRefresh,
    metrics: RolloutCacheMetrics,
    last_materialized_at: Option<UtcTimestamp>,
    last_materialized_active_grace: Option<Duration>,
    next_freshness_deadline: Option<UtcTimestamp>,
    next_as_of_evidence_boundary: Option<UtcTimestamp>,
    as_of_reduced: Option<ReducedRollouts>,
    #[cfg(test)]
    as_of_reduce_count: usize,
    last_external_materialized_at: Option<UtcTimestamp>,
    next_external_evidence_boundary: Option<UtcTimestamp>,
    last_discovery: Option<DiscoveryState>,
    discovery_cache: Option<DiscoveryCache>,
    omitted_owner_probes: HashMap<PathBuf, CachedOwnerProbe>,
    local_coverage_started_at: Option<UtcTimestamp>,
    local_coverage_last_complete_at: Option<UtcTimestamp>,
    materialization_pending: bool,
    deleted_ledger_fingerprint: Option<String>,
    startup_progress: Option<StartupLoadProgressTracker>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PersistentPrefixGuard {
    offset: u64,
    len: u16,
    sha256: [u8; 32],
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum PersistentSourceValidation {
    FullPrefixSha256 {
        sha256: [u8; 32],
    },
    BoundedPrefixGuards {
        prefix_len: u64,
        guards: [PersistentPrefixGuard; LARGE_PREFIX_GUARD_WINDOWS],
    },
}

impl PersistentSourceValidation {
    fn uses_bounded_guards(&self) -> bool {
        matches!(self, Self::BoundedPrefixGuards { .. })
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistentFileEntry {
    format_version: u32,
    parser_revision: u32,
    key: CacheKey,
    source_path: PathBuf,
    #[serde(default)]
    source_validation: Option<PersistentSourceValidation>,
    cached: CachedFile,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistentFileEntryRef<'a> {
    format_version: u32,
    parser_revision: u32,
    key: &'a CacheKey,
    source_path: &'a Path,
    source_validation: &'a PersistentSourceValidation,
    cached: &'a CachedFile,
}

#[derive(Clone, Copy)]
enum PersistentEntryLocation {
    Current,
    Legacy,
}

enum PersistentLoad {
    Exact {
        cached: Box<CachedFile>,
        bounded_guards: bool,
        needs_migration: bool,
    },
    AppendPrefix {
        cached: Box<CachedFile>,
        bounded_guards: bool,
        needs_migration: bool,
    },
    Miss,
    Corrupt,
}

#[derive(Debug)]
enum PersistentWriteError {
    Oversized,
    Other,
}

#[derive(Default)]
struct PersistentWriteSummary {
    written: usize,
    failures: usize,
    deferred: usize,
    oversized: usize,
    retry_ms: u64,
    pruned_entries: usize,
    pruned_temps: usize,
    maintenance_ran: bool,
    hash_bytes: u64,
    large_guard_bytes: u64,
}

#[derive(Clone, Copy, Default)]
struct PersistentCacheUsage {
    entries: usize,
    bytes: u64,
}

#[derive(Default)]
struct PersistentPruneSummary {
    entries: usize,
    stale_temps: usize,
    usage: PersistentCacheUsage,
}

struct PersistentCacheBudget {
    directory: PathBuf,
    usage: PersistentCacheUsage,
    max_entries: usize,
    max_bytes: u64,
    pruned_entries: usize,
    pruned_temps: usize,
}

struct LimitedBuffer {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl LimitedBuffer {
    fn new(limit: u64) -> Self {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        Self {
            bytes: Vec::with_capacity(limit.min(64 * 1024)),
            limit,
            exceeded: false,
        }
    }
}

impl Write for LimitedBuffer {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if buffer.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.exceeded = true;
            return Err(std::io::Error::other(
                "parsed rollout cache entry exceeds the safety limit",
            ));
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl PersistentCacheBudget {
    fn new(directory: PathBuf, usage: PersistentCacheUsage) -> Self {
        Self {
            directory,
            usage,
            max_entries: MAX_PERSISTENT_CACHE_ENTRIES,
            max_bytes: MAX_PERSISTENT_CACHE_BYTES,
            pruned_entries: 0,
            pruned_temps: 0,
        }
    }

    fn reserve(&mut self, target: &Path, new_bytes: u64) -> std::io::Result<Option<u64>> {
        let old_bytes = existing_cache_file_len(target);
        if self.can_write_atomically(old_bytes, new_bytes) {
            return Ok(old_bytes);
        }

        let added_entries = usize::from(old_bytes.is_none());
        let pruned = prune_cache_directory(
            &self.directory,
            Some(target),
            self.max_entries.saturating_sub(added_entries),
            // Atomic replacement temporarily keeps both the old target and
            // the complete new temporary file on disk.
            self.max_bytes.saturating_sub(new_bytes),
            stale_cache_temp_cutoff(),
        );
        self.usage = pruned.usage;
        self.pruned_entries += pruned.entries;
        self.pruned_temps += pruned.stale_temps;

        let old_bytes = existing_cache_file_len(target);
        if self.can_write_atomically(old_bytes, new_bytes) {
            Ok(old_bytes)
        } else {
            Err(std::io::Error::other(
                "could not reserve space within the persistent cache limit",
            ))
        }
    }

    fn commit(&mut self, old_bytes: Option<u64>, new_bytes: u64) {
        self.usage.entries = self
            .usage
            .entries
            .saturating_sub(usize::from(old_bytes.is_some()))
            .saturating_add(1);
        self.usage.bytes = self
            .usage
            .bytes
            .saturating_sub(old_bytes.unwrap_or(0))
            .saturating_add(new_bytes);
    }

    fn projected_usage(&self, old_bytes: Option<u64>, new_bytes: u64) -> PersistentCacheUsage {
        PersistentCacheUsage {
            entries: self
                .usage
                .entries
                .saturating_sub(usize::from(old_bytes.is_some()))
                .saturating_add(1),
            bytes: self
                .usage
                .bytes
                .saturating_sub(old_bytes.unwrap_or(0))
                .saturating_add(new_bytes),
        }
    }

    fn can_write_atomically(&self, old_bytes: Option<u64>, new_bytes: u64) -> bool {
        self.projected_usage(old_bytes, new_bytes)
            .is_within(self.max_entries, self.max_bytes)
            && self.usage.bytes.saturating_add(new_bytes) <= self.max_bytes
    }
}

impl PersistentCacheUsage {
    fn is_within(self, max_entries: usize, max_bytes: u64) -> bool {
        self.entries <= max_entries && self.bytes <= max_bytes
    }
}

#[derive(Debug, Default)]
struct SessionTitleCache {
    state: SessionTitleState,
    titles: HashMap<String, String>,
    materialized_at: Option<UtcTimestamp>,
    next_update_at: Option<UtcTimestamp>,
}

#[derive(Debug, Default)]
enum SessionTitleState {
    #[default]
    Unknown,
    Missing,
    Loaded(FileFingerprint),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ParentThreadRank {
    Fork,
    Direct,
    Nested,
}

#[derive(Clone, Debug, Default)]
struct ThreadBuilder {
    thread_id: String,
    parent_thread_id: Option<String>,
    parent_thread_rank: Option<ParentThreadRank>,
    seen_active_file: bool,
    seen_archived_file: bool,
    title: Option<String>,
    title_source: Option<UserMessageSource>,
    title_turn_id: Option<String>,
    cwd: Option<PathBuf>,
    source: Option<String>,
    created_at: Option<UtcTimestamp>,
    updated_at: Option<UtcTimestamp>,
    session_metadata_updated_at: Option<UtcTimestamp>,
    service_tier: Option<String>,
    service_tier_observed: bool,
    inherited_thread_settings: Option<(String, String)>,
    active_turn_ids: Vec<String>,
    last_turn_id: Option<String>,
    previous_cumulative: Option<TokenUsage>,
    incomplete_counter_boundary: bool,
    token_usage: TokenUsage,
    turns: HashMap<String, TurnBuilder>,
    request_timing: Arc<HashMap<String, RequestTimingEvidence>>,
    agent_calls: Vec<AgentCallEvidence>,
    agent_activities: Vec<AgentActivityEvidence>,
}

impl ThreadBuilder {
    fn counter_turn_id(&self, explicit: Option<&str>) -> Option<&str> {
        if let Some(id) = explicit {
            // Never attach an unknown explicit owner to the active turn.
            return self.turns.get(id).map(|turn| turn.turn_id.as_str());
        }
        self.active_turn_ids
            .last()
            .map(String::as_str)
            .or(self.last_turn_id.as_deref())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AgentCallEvidence {
    requested_at: Option<UtcTimestamp>,
    call_id: String,
    parent_turn_id: String,
    kind: AgentInteractionKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AgentActivityEvidence {
    occurred_at: Option<UtcTimestamp>,
    call_id: String,
    child_thread_id: String,
    kind: AgentInteractionKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TurnCausality {
    parent_turn_id: Option<String>,
    root_turn_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
enum TurnCausalityEvidence {
    #[default]
    Unobserved,
    RootOnly(String),
    Observed(TurnCausality),
    Conflicting,
}

impl TurnCausalityEvidence {
    fn parent_turn_id(&self) -> Option<&str> {
        match self {
            Self::Observed(value) => value.parent_turn_id.as_deref(),
            Self::Unobserved | Self::RootOnly(_) | Self::Conflicting => None,
        }
    }

    fn root_turn_id(&self) -> Option<&str> {
        match self {
            Self::RootOnly(root) => Some(root),
            Self::Observed(value) => value.root_turn_id.as_deref(),
            Self::Unobserved | Self::Conflicting => None,
        }
    }

    fn observe(&mut self, turn_id: &str, causality: &Self) {
        match (&*self, causality) {
            (_, Self::Unobserved) | (Self::Conflicting, _) => {}
            (Self::Unobserved, _) | (_, Self::Conflicting) => self.clone_from(causality),
            _ if *self == *causality => {}
            _ => {
                // Copies may supply the parent and root separately. Replaying
                // a partial copy must preserve both known fields.
                let (parent, next_parent) = (self.parent_turn_id(), causality.parent_turn_id());
                let (root, next_root) = (self.root_turn_id(), causality.root_turn_id());
                let parent_turn_id = parent.or(next_parent);
                let root_turn_id = root.or(next_root);
                *self = if parent.zip(next_parent).is_some_and(|(a, b)| a != b)
                    || root.zip(next_root).is_some_and(|(a, b)| a != b)
                    || (parent_turn_id.is_some() && root_turn_id == Some(turn_id))
                {
                    Self::Conflicting
                } else {
                    Self::Observed(TurnCausality {
                        parent_turn_id: parent_turn_id.map(str::to_owned),
                        root_turn_id: root_turn_id.map(str::to_owned),
                    })
                };
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
struct TurnBuilder {
    turn_id: String,
    model: Option<String>,
    reasoning_effort: Option<String>,
    service_tier: Option<String>,
    message_preview: Option<String>,
    message_source: Option<UserMessageSource>,
    started_at: Option<UtcTimestamp>,
    completed_at: Option<UtcTimestamp>,
    duration_ms: Option<u64>,
    status: TurnStatus,
    token_usage: TokenUsage,
    causality: TurnCausalityEvidence,
}

/// Scans recent Codex rollout files without reading authentication material.
///
/// Rollout formats are internal to Codex, so this adapter deliberately parses
/// only the fields it understands and ignores unknown records and fields.
pub fn scan_rollouts(config: &CollectConfig, now: UtcTimestamp) -> Result<RolloutDataset> {
    RolloutCache::default().scan(config, now)
}

/// Configured root links are allowed, but their resolved targets and directory
/// identities stay fixed throughout an explicit deletion operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionCaptureRoots {
    home: PathBuf,
    roots: Vec<SessionCaptureRoot>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionCaptureRoot {
    configured: PathBuf,
    canonical: Option<PathBuf>,
    #[cfg(unix)]
    identity: Option<(u64, u64)>,
    #[cfg(windows)]
    identity: Option<(u64, [u8; 16])>,
}

impl SessionCaptureRoots {
    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Self {
        Self {
            home: PathBuf::new(),
            roots: Vec::new(),
        }
    }

    pub(crate) fn resolve(home: &Path) -> Result<Self> {
        ensure!(home.is_dir(), "local Codex home is unavailable");
        let home = home.to_path_buf();
        let mut roots = Vec::new();
        for name in ["sessions", "archived_sessions"] {
            let configured = home.join(name);
            let exists = match fs::symlink_metadata(&configured) {
                Err(error) if error.kind() == ErrorKind::NotFound => false,
                Err(error) => return Err(error).context("could not inspect session capture root"),
                Ok(_) => true,
            };
            let canonical = if exists {
                let path = fs::canonicalize(&configured)
                    .context("session capture root target is unavailable")?;
                ensure!(
                    path.is_dir(),
                    "session capture root must resolve to a directory"
                );
                Some(path)
            } else {
                None
            };
            #[cfg(unix)]
            let identity = {
                use std::os::unix::fs::MetadataExt;
                canonical
                    .as_ref()
                    .map(|path| fs::metadata(path).map(|metadata| (metadata.dev(), metadata.ino())))
                    .transpose()?
            };
            #[cfg(windows)]
            let identity = canonical
                .as_deref()
                .map(windows_stable_file_identity)
                .transpose()?;
            roots.push(SessionCaptureRoot {
                configured,
                canonical,
                #[cfg(any(unix, windows))]
                identity,
            });
        }
        if let (Some(active), Some(archived)) = (&roots[0].canonical, &roots[1].canonical) {
            ensure!(
                !active.starts_with(archived) && !archived.starts_with(active),
                "active and archived session capture roots must not overlap"
            );
        }
        Ok(Self { home, roots })
    }

    pub(crate) fn validate_unchanged(&self) -> Result<()> {
        ensure!(
            Self::resolve(&self.home)? == *self,
            "session capture root targets changed; prepare deletion again"
        );
        Ok(())
    }

    pub(crate) fn validate_log_path(&self, path: &Path) -> Result<()> {
        let canonical = fs::canonicalize(path).context("persisted session log is unavailable")?;
        let root = self
            .roots
            .iter()
            .find(|root| {
                root.canonical
                    .as_ref()
                    .is_some_and(|target| canonical.starts_with(target))
            })
            .context("session log is outside the local Codex sessions directories")?;
        let target = root.canonical.as_ref().expect("matched an existing root");
        // Only the configured root may be a link. Inspect the supplied relative
        // path too, so a descendant alias cannot hide behind canonicalization.
        let relative = path
            .strip_prefix(&root.configured)
            .or_else(|_| path.strip_prefix(target))
            .unwrap_or_else(|_| canonical.strip_prefix(target).expect("matched root"));
        let mut current = target.clone();
        for component in relative.components() {
            ensure!(
                matches!(component, std::path::Component::Normal(_)),
                "session log path has an invalid descendant component"
            );
            current.push(component.as_os_str());
            let metadata = fs::symlink_metadata(&current)?;
            ensure!(
                !metadata.file_type().is_symlink(),
                "session log descendants must not be symbolic links"
            );
        }
        ensure!(
            fs::canonicalize(&current)? == canonical && current.is_file(),
            "persisted session log must be an ordinary file within its capture root"
        );
        Ok(())
    }

    pub(crate) fn remaining_owned_threads(
        &self,
        targets: &HashSet<String>,
    ) -> Result<HashSet<String>> {
        ensure!(
            !targets.is_empty() && targets.len() <= 1024,
            "invalid session absence verification target set"
        );
        let cancel = std::sync::atomic::AtomicBool::new(false);
        Ok(discover_session_capture_files(self, targets, &cancel)?
            .into_iter()
            .map(|(_, owner)| owner)
            .collect())
    }
}

/// Complete, owner-verified inputs for one explicit deletion operation. This
/// never reads the persistent rollout cache or writes a history observation.
#[derive(Clone, Debug)]
pub(crate) struct SessionUsageCapture {
    pub(crate) dataset: RolloutDataset,
    roots: SessionCaptureRoots,
    targets: HashSet<String>,
    files: Vec<(RolloutFile, String)>,
}

impl SessionUsageCapture {
    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Self {
        Self {
            dataset: RolloutDataset::default(),
            roots: SessionCaptureRoots::empty_for_test(),
            targets: HashSet::new(),
            files: Vec::new(),
        }
    }

    pub(crate) fn paths(&self) -> Vec<PathBuf> {
        self.files
            .iter()
            .map(|(file, _)| file.path.clone())
            .collect()
    }

    pub(crate) fn paths_for_thread(&self, thread_id: &str) -> Vec<PathBuf> {
        self.files
            .iter()
            .filter(|(_, owner)| owner == thread_id)
            .map(|(file, _)| file.path.clone())
            .collect()
    }

    pub(crate) fn validate_unchanged(&self) -> Result<()> {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let current = discover_session_capture_files(&self.roots, &self.targets, &cancel)?;
        ensure!(
            current == self.files,
            "session rollout files changed after usage capture; prepare deletion again"
        );
        Ok(())
    }

    pub(crate) fn remaining_owned_threads(&self) -> Result<HashSet<String>> {
        self.roots.remaining_owned_threads(&self.targets)
    }
}

fn discover_session_capture_files(
    roots: &SessionCaptureRoots,
    targets: &HashSet<String>,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Vec<(RolloutFile, String)>> {
    use std::sync::atomic::Ordering;
    let mut files = Vec::new();
    let mut entries = 0usize;
    let mut probes = 0usize;
    roots.validate_unchanged()?;
    for root in &roots.roots {
        let Some(target) = &root.canonical else {
            continue;
        };
        for entry in WalkDir::new(target).follow_links(false).max_depth(16) {
            ensure!(
                !cancel.load(Ordering::Relaxed),
                "session usage capture cancelled"
            );
            entries += 1;
            ensure!(
                entries <= 100_000,
                "session ownership discovery exceeded its bounded entry limit; deletion refused"
            );
            let entry = entry.context("session ownership discovery was incomplete")?;
            ensure!(
                entry.depth() < 16 || !entry.file_type().is_dir(),
                "session ownership discovery reached its directory-depth bound; deletion refused"
            );
            ensure!(
                !entry.file_type().is_symlink(),
                "session ownership discovery encountered a symbolic link; deletion refused"
            );
            if !entry.file_type().is_file() || entry.path().extension() != Some(OsStr::new("jsonl"))
            {
                continue;
            }
            probes += 1;
            ensure!(
                probes <= 16_384,
                "session ownership discovery exceeded its file limit; deletion refused"
            );
            // Keep the configured logical path for active/archive replay rules;
            // only traversal uses the frozen canonical target.
            let path = root.configured.join(entry.path().strip_prefix(target)?);
            let handle = open_rollout_source_for_validation(&path)?;
            let metadata = handle.metadata()?;
            let file = RolloutFile {
                fingerprint: FileFingerprint::from_path_and_metadata(&path, &metadata)?,
                path,
                modified_at: rollout_modified_at(metadata.modified()?)?,
            };
            let mut reader = BufReader::new(handle.take(OWNER_PROBE_MAX_BYTES));
            let mut line = Vec::new();
            let mut owner = None;
            let mut spawned_parent = None;
            for _ in 0..OWNER_PROBE_MAX_LINES {
                match read_bounded_line(&mut reader, &mut line, OWNER_PROBE_MAX_BYTES as usize)? {
                    BoundedLine::Eof => break,
                    BoundedLine::TooLong => break,
                    BoundedLine::Line => {
                        if let Ok(value) = serde_json::from_slice::<Value>(&line)
                            && value.get("type").and_then(Value::as_str) == Some("session_meta")
                        {
                            owner = value
                                .pointer("/payload/id")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            if let Some(payload) = value.get("payload").and_then(Value::as_object)
                                && is_subagent_session(payload)
                            {
                                spawned_parent =
                                    nested_subagent_parent_thread_id(payload, owner.as_deref())
                                        .or_else(|| {
                                            valid_parent_thread_id_in(
                                                payload,
                                                &["parent_thread_id", "parentThreadId"],
                                                owner.as_deref(),
                                            )
                                        })
                                        .map(str::to_owned);
                            }
                            break;
                        }
                    }
                }
                line.clear();
            }
            let owner = owner.with_context(|| {
                format!(
                    "could not establish rollout owner for {}; deletion refused",
                    file.path.display()
                )
            })?;
            ensure!(
                targets.contains(&owner)
                    || !spawned_parent
                        .as_ref()
                        .is_some_and(|parent| targets.contains(parent)),
                "owned rollout identifies an unlisted spawned descendant {owner}; deletion scope is incomplete"
            );
            if targets.contains(&owner) {
                files.push((file, owner));
            }
        }
    }
    files.sort_by(|left, right| left.0.path.cmp(&right.0.path));
    ensure!(
        files.len() <= 4_096,
        "session capture exceeded its file-count budget"
    );
    roots.validate_unchanged()?;
    Ok(files)
}

pub(crate) fn capture_session_usage(
    config: &CollectConfig,
    targets: &HashSet<String>,
    as_of: UtcTimestamp,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<SessionUsageCapture> {
    use std::sync::atomic::Ordering;
    struct CaptureRead<'a> {
        reader: File,
        cancel: &'a std::sync::atomic::AtomicBool,
    }
    impl Read for CaptureRead<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(std::io::Error::other("session usage capture cancelled"));
            }
            self.reader.read(buffer)
        }
    }
    ensure!(
        !targets.is_empty() && targets.len() <= 1024,
        "invalid session usage capture target set"
    );
    let roots = SessionCaptureRoots::resolve(&config.codex_home)?;
    let owned = discover_session_capture_files(&roots, targets, cancel)?;
    let mut cache = HashMap::new();
    let mut files = Vec::new();
    let mut bytes = 0u64;
    let mut safe_config = config.clone();
    safe_config.redact_content = true;
    for (file, owner) in &owned {
        ensure!(
            !cancel.load(Ordering::Relaxed),
            "session usage capture cancelled"
        );
        bytes = bytes.saturating_add(file.fingerprint.len);
        ensure!(
            file.fingerprint.len <= 1024 * 1024 * 1024 && bytes <= 4 * 1024 * 1024 * 1024,
            "complete deletion usage capture exceeds its byte budget; deletion refused"
        );
        let handle = open_rollout_source_for_validation(&file.path)?;
        let parsed = parse_rollout_reader(
            file,
            &safe_config,
            ParsedFile {
                replay_timestamps_complete: true,
                ..ParsedFile::default()
            },
            BufReader::new(CaptureRead {
                reader: handle,
                cancel,
            }),
        );
        ensure!(
            parsed.complete && parsed.skipped_lines == 0 && parsed.unreadable_files == 0,
            "session rollout was unreadable or incomplete; deletion usage cannot be safely saved"
        );
        ensure!(
            parsed.owner_thread_id.as_deref() == Some(owner),
            "rollout owner changed during deletion capture"
        );
        ensure!(
            !parsed
                .events
                .iter()
                .filter_map(parsed_event_available_at)
                .any(|timestamp| timestamp > as_of),
            "session rollout contains evidence after the capture boundary; deletion refused"
        );
        ensure!(
            inspect_rollout_file(&file.path)?.fingerprint == file.fingerprint,
            "rollout changed during deletion capture; prepare again"
        );
        let forked = parsed.events.iter().any(|event| {
            matches!(event,
            ParsedEvent::SessionMeta { payload, .. } if is_forked_session(payload))
        });
        let has_counter = parsed
            .events
            .iter()
            .any(|event| matches!(event, ParsedEvent::TokenCount(_)));
        let explicit_own_zero_baseline = parsed
            .events
            .iter()
            .enumerate()
            .find_map(|(index, event)| match event {
                ParsedEvent::TokenCount(counter) => Some((index, counter)),
                _ => None,
            })
            .is_some_and(|(index, counter)| {
                counter.total_usage.is_some_and(TokenUsage::is_zero)
                    && counter.last_usage.is_none_or(TokenUsage::is_zero)
                    && parsed.events.iter().take(index).any(|event| {
                        matches!(event,
                        ParsedEvent::TaskStarted { started_at:Some(started_at), .. }
                            if parsed.owning_created_at.is_some_and(|created_at|
                                *started_at >= created_at - SignedDuration::seconds(2)
                                    && *started_at <= counter.timestamp))
                    })
            });
        ensure!(
            !forked
                || !has_counter
                || parsed.foreign_baseline_events > 0
                || explicit_own_zero_baseline,
            "forked session has no retained parent counter baseline; deletion refused"
        );
        cache.insert(
            file.path.clone(),
            CachedFile {
                fingerprint: file.fingerprint.clone(),
                parsed: Arc::new(parsed),
            },
        );
        files.push(file.clone());
    }
    for target in targets {
        ensure!(
            owned.iter().any(|(_, owner)| owner == target),
            "no owned rollout was found for deletion target {target}"
        );
    }
    sort_rollout_files_for_replay_as_of(&mut files, &cache, Some(as_of));
    let plan = build_replay_plan(
        &files,
        &cache,
        None,
        &mut HashMap::new(),
        &safe_config,
        Some(as_of),
    );
    ensure!(
        plan.incomplete_counter_threads.is_empty(),
        "session counter replay is incomplete or ambiguous; deletion refused"
    );
    let reduced = reduce_cached_files_as_of(&files, &cache, &safe_config, &plan, as_of);
    let dataset = materialize_dataset(
        &reduced,
        RolloutDataset::default(),
        0,
        &safe_config,
        as_of,
        &HashMap::new(),
    );
    ensure!(
        dataset.stats.unreadable_files == 0
            && dataset.stats.skipped_lines == 0
            && dataset.stats.ambiguous_token_resets == 0,
        "session usage could not be completely reconstructed; deletion refused"
    );
    let capture = SessionUsageCapture {
        dataset,
        roots,
        targets: targets.clone(),
        files: owned,
    };
    capture.validate_unchanged()?;
    Ok(capture)
}

#[cfg(test)]
mod deleted_capture_tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicBool;

    const THREAD: &str = "01a10855-6354-7043-be0b-dfebaaa70758";
    fn time() -> UtcTimestamp {
        UtcTimestamp::from_utc(2026, 10, 20, 12, 0, 0).unwrap()
    }
    fn log(future: bool, fork: bool) -> String {
        let at = time() - SignedDuration::hours(6);
        let mut owner = json!({"id":THREAD});
        if fork {
            owner["forked_from_id"] = json!("01a10855-6354-7043-be0b-dfebaaa70759");
        }
        [
            json!({"timestamp":at,"type":"session_meta","payload":owner}),
            json!({"timestamp":at+SignedDuration::seconds(1),"type":"event_msg","payload":{"type":"task_started","turn_id":"turn","started_at":at+SignedDuration::seconds(1)}}),
            json!({"timestamp":if future {time()+SignedDuration::seconds(1)} else {at+SignedDuration::seconds(2)},"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":17,"total_tokens":17},"last_token_usage":{"input_tokens":17,"total_tokens":17}}}}),
            json!({"timestamp":at+SignedDuration::seconds(3),"type":"event_msg","payload":{"type":"task_complete","turn_id":"turn"}}),
        ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n")+"\n"
    }
    fn fixture(contents: &str) -> (tempfile::TempDir, CollectConfig, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let path = sessions.join(format!("rollout-{THREAD}.jsonl"));
        fs::write(&path, contents).unwrap();
        let config = CollectConfig {
            codex_home: directory.path().into(),
            offline: true,
            deleted_sessions_dir: Some(directory.path().join("user-data")),
            ..CollectConfig::default()
        };
        (directory, config, path)
    }

    #[test]
    fn deleted_sessions_capture_is_complete_and_detects_changed_file_sets() {
        let (_directory, config, path) = fixture(&log(false, false));
        let targets = HashSet::from([THREAD.to_string()]);
        let capture =
            capture_session_usage(&config, &targets, time(), &AtomicBool::new(false)).unwrap();
        assert_eq!(
            capture
                .dataset
                .calls
                .iter()
                .map(|call| call.tokens.total_tokens)
                .sum::<u64>(),
            17
        );
        assert_eq!(capture.paths_for_thread(THREAD), vec![path.clone()]);
        capture.validate_unchanged().unwrap();
        fs::copy(&path, path.with_file_name("copied.jsonl")).unwrap();
        assert!(
            capture.validate_unchanged().is_err(),
            "new same-owner copies must invalidate the destructive plan"
        );
    }

    #[cfg(unix)]
    #[test]
    fn deleted_sessions_capture_accepts_root_links_and_preserves_archive_replay() {
        use std::os::unix::fs::symlink;
        for archived_only in [false, true] {
            let (directory, config, original) = fixture(&log(false, false));
            let active_target = directory.path().join("active-target");
            let archive_target = directory.path().join("archive-target");
            fs::rename(config.codex_home.join("sessions"), &active_target).unwrap();
            fs::create_dir(&archive_target).unwrap();
            symlink(&active_target, config.codex_home.join("sessions")).unwrap();
            symlink(&archive_target, config.codex_home.join("archived_sessions")).unwrap();
            let archived = config
                .codex_home
                .join("archived_sessions")
                .join(original.file_name().unwrap());
            fs::copy(&original, &archived).unwrap();
            if archived_only {
                fs::remove_file(&original).unwrap();
            }
            let capture = capture_session_usage(
                &config,
                &HashSet::from([THREAD.to_owned()]),
                time(),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(
                capture
                    .dataset
                    .calls
                    .iter()
                    .map(|call| call.tokens.total_tokens)
                    .sum::<u64>(),
                17
            );
            assert_eq!(capture.dataset.tasks.len(), 1);
            assert_eq!(capture.dataset.tasks[0].archived, archived_only);
            assert!(capture.paths().contains(&archived));
            assert_eq!(capture.paths().len(), if archived_only { 1 } else { 2 });
            capture.validate_unchanged().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn deleted_sessions_capture_freezes_root_links_even_for_identical_copies() {
        use std::os::unix::fs::symlink;
        for name in ["sessions", "archived_sessions"] {
            let (directory, config, original) = fixture(&log(false, false));
            let target = directory.path().join("root-target");
            fs::rename(config.codex_home.join("sessions"), &target).unwrap();
            let root = config.codex_home.join(name);
            symlink(&target, &root).unwrap();
            let capture = capture_session_usage(
                &config,
                &HashSet::from([THREAD.to_owned()]),
                time(),
                &AtomicBool::new(false),
            )
            .unwrap();
            let replacement = directory.path().join("replacement");
            fs::create_dir(&replacement).unwrap();
            fs::copy(
                target.join(original.file_name().unwrap()),
                replacement.join(original.file_name().unwrap()),
            )
            .unwrap();
            fs::remove_file(&root).unwrap();
            symlink(&replacement, &root).unwrap();
            assert!(
                target.join(original.file_name().unwrap()).is_file(),
                "old scope still exists"
            );
            assert!(capture.validate_unchanged().is_err());
            assert!(capture.remaining_owned_threads().is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn deleted_sessions_capture_rejects_descendant_links_beneath_a_linked_root() {
        use std::os::unix::fs::symlink;
        for directory_link in [false, true] {
            let (directory, config, original) = fixture(&log(false, false));
            let target = directory.path().join("root-target");
            fs::rename(config.codex_home.join("sessions"), &target).unwrap();
            symlink(&target, config.codex_home.join("sessions")).unwrap();
            let outside = directory.path().join("outside");
            fs::create_dir(&outside).unwrap();
            let external_file = outside.join("copied.jsonl");
            fs::copy(&original, &external_file).unwrap();
            symlink(
                if directory_link {
                    &outside
                } else {
                    &external_file
                },
                target.join(if directory_link {
                    "nested"
                } else {
                    "alias.jsonl"
                }),
            )
            .unwrap();
            let error = capture_session_usage(
                &config,
                &HashSet::from([THREAD.to_owned()]),
                time(),
                &AtomicBool::new(false),
            )
            .unwrap_err();
            assert!(error.to_string().contains("symbolic link"), "{error:#}");
        }
    }

    #[test]
    fn deleted_sessions_capture_freezes_a_missing_archive_root() {
        let (_directory, config, _) = fixture(&log(false, false));
        let capture = capture_session_usage(
            &config,
            &HashSet::from([THREAD.to_owned()]),
            time(),
            &AtomicBool::new(false),
        )
        .unwrap();
        fs::create_dir(config.codex_home.join("archived_sessions")).unwrap();
        assert!(capture.validate_unchanged().is_err());
        assert!(capture.remaining_owned_threads().is_err());
    }

    #[test]
    fn deleted_sessions_capture_refuses_an_unlisted_spawned_child_but_not_a_plain_fork() {
        let (_directory, config, _) = fixture(&log(false, false));
        let targets = HashSet::from([THREAD.to_string()]);
        let capture =
            capture_session_usage(&config, &targets, time(), &AtomicBool::new(false)).unwrap();
        let extra = config.codex_home.join("sessions/unlisted.jsonl");
        let child = "22222222-2222-4222-8222-222222222222";
        let write_metadata = |payload: Value| {
            fs::write(
                &extra,
                format!(
                    "{}\n",
                    json!({
                        "timestamp":time(), "type":"session_meta", "payload":payload,
                    })
                ),
            )
            .unwrap();
        };
        write_metadata(json!({"id":child,"source":{"subagent":{"thread_spawn":{
            "parent_thread_id":THREAD,"depth":1,
        }}}}));
        assert!(
            capture.validate_unchanged().is_err(),
            "a new child outside the confirmed API inventory must invalidate deletion"
        );
        let error =
            capture_session_usage(&config, &targets, time(), &AtomicBool::new(false)).unwrap_err();
        assert!(error.to_string().contains("unlisted spawned descendant"));
        write_metadata(json!({"id":child,"source":"cli","forked_from_id":THREAD}));
        capture.validate_unchanged().unwrap();
        capture_session_usage(&config, &targets, time(), &AtomicBool::new(false)).unwrap();
    }

    #[test]
    fn deleted_sessions_capture_rejects_future_usage_and_missing_fork_baseline() {
        for (future, fork) in [(true, false), (false, true)] {
            let (_directory, config, _) = fixture(&log(future, fork));
            assert!(
                capture_session_usage(
                    &config,
                    &HashSet::from([THREAD.to_string()]),
                    time(),
                    &AtomicBool::new(false)
                )
                .is_err()
            );
        }
    }

    #[test]
    fn deleted_sessions_capture_accepts_fresh_child_with_explicit_owned_zero_baseline() {
        for last in [0, 3] {
            let mut records: Vec<Value> = log(false, true)
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            records.insert(
                2,
                json!({"timestamp":time()-SignedDuration::hours(6)+SignedDuration::seconds(1),
                "type":"event_msg","payload":{"type":"token_count","info":{
                    "total_token_usage":{"input_tokens":0,"total_tokens":0},
                    "last_token_usage":{"input_tokens":last,"total_tokens":last}}}}),
            );
            let contents = records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            let (_directory, config, _) = fixture(&contents);
            let capture = capture_session_usage(
                &config,
                &HashSet::from([THREAD.to_string()]),
                time(),
                &AtomicBool::new(false),
            );
            if last == 0 {
                let capture = capture.expect("the first owned zero cumulative sample proves the fresh child's counter baseline");
                assert_eq!(
                    capture
                        .dataset
                        .calls
                        .iter()
                        .map(|call| call.tokens.total_tokens)
                        .sum::<u64>(),
                    17
                );
            } else {
                assert!(
                    capture.is_err(),
                    "an inconsistent zero-total/positive-last sample proves no zero baseline"
                );
            }
        }
    }

    #[test]
    fn deleted_sessions_capture_rejects_cancelled_and_unknown_owner_input() {
        let (_directory, config, path) = fixture(&log(false, false));
        let targets = HashSet::from([THREAD.to_string()]);
        assert!(capture_session_usage(&config, &targets, time(), &AtomicBool::new(true)).is_err());
        fs::write(path.with_file_name("unknown.jsonl"), "{}\n").unwrap();
        assert!(capture_session_usage(&config, &targets, time(), &AtomicBool::new(false)).is_err());
    }

    #[test]
    fn deleted_sessions_cache_reloads_saved_usage_and_survives_restart_without_raw_logs() {
        let (_directory, config, path) = fixture(&log(false, false));
        let mut cache = RolloutCache::new();
        let original = cache.scan(&config, time()).unwrap();
        assert_eq!(original.calls.len(), 1);
        let record = crate::deleted_sessions::DeletedSessionRecord::from_dataset(
            THREAD,
            "Deleted short title",
            time(),
            &original,
        )
        .unwrap();
        crate::deleted_sessions::prepare_delete(&config, "saved", &[record]).unwrap();
        crate::deleted_sessions::set_deletion_outcome(
            &config,
            "saved",
            THREAD,
            crate::deleted_sessions::DeletionStatus::Deleted,
            time(),
        )
        .unwrap();
        let overlap = cache
            .scan_if_changed(&config, time())
            .unwrap()
            .expect("ledger revision invalidates an otherwise unchanged scan");
        assert_eq!(
            overlap.calls.len(),
            1,
            "same-source saved and live observations count once"
        );
        fs::remove_file(path).unwrap();
        cache.invalidate_after_session_mutation();
        let removed = cache.scan(&config, time()).unwrap();
        let restarted = RolloutCache::new().scan(&config, time()).unwrap();
        for dataset in [removed, restarted] {
            assert_eq!(dataset.calls.len(), 1);
            assert_eq!(dataset.tasks[0].token_usage.total_tokens, 17);
            assert_eq!(
                dataset.calls[0].timestamp,
                time() - SignedDuration::hours(6) + SignedDuration::seconds(2)
            );
            assert!(dataset.turns[0].message_preview.is_none());
            assert_eq!(dataset.tasks[0].title, "Deleted short title");
        }
    }

    #[test]
    fn deleted_sessions_ledger_only_change_bypasses_materialization_coalescing() {
        let (_directory, config, path) = fixture(&log(false, false));
        let original = RolloutCache::new().scan(&config, time()).unwrap();
        let record = crate::deleted_sessions::DeletedSessionRecord::from_dataset(
            THREAD,
            "Saved during coalescing",
            time(),
            &original,
        )
        .unwrap();
        fs::remove_file(path).unwrap();

        let mut cache = RolloutCache::new();
        assert!(cache.scan(&config, time()).unwrap().calls.is_empty());
        assert!(
            cache
                .scan_if_changed_coalesced_with_external_boundary(&config, time(), None)
                .unwrap()
                .is_none()
        );

        crate::deleted_sessions::prepare_delete(&config, "coalesced", &[record]).unwrap();
        crate::deleted_sessions::set_deletion_outcome(
            &config,
            "coalesced",
            THREAD,
            crate::deleted_sessions::DeletionStatus::Deleted,
            time(),
        )
        .unwrap();

        // Keep the scan clock and rollout inventory unchanged: neither the
        // coalescing interval nor a freshness boundary can trigger this result.
        let refreshed = cache
            .scan_if_changed_coalesced_with_external_boundary(&config, time(), None)
            .unwrap()
            .expect("new saved usage must be visible before the coalescing interval elapses");
        assert_eq!(refreshed.calls.len(), 1);
        assert_eq!(refreshed.calls[0].tokens.total_tokens, 17);
        assert_eq!(refreshed.tasks.len(), 1);
        assert_eq!(refreshed.tasks[0].title, "Saved during coalescing");
        assert_eq!(refreshed.tasks[0].status, TaskStatus::Completed);
        assert!(
            cache
                .scan_if_changed_coalesced_with_external_boundary(&config, time(), None)
                .unwrap()
                .is_none(),
            "the ledger change must be consumed by the immediate result"
        );
    }

    #[test]
    fn limits_only_collection_is_independent_of_an_unavailable_deleted_session_ledger() {
        let (_directory, config, path) = fixture(&log(false, false));
        let ledger_root = config.deleted_sessions_dir.as_ref().unwrap();
        let sentinel = b"this file must not be opened as a ledger directory";
        fs::write(ledger_root, sentinel).unwrap();
        let scan_error = RolloutCache::new().scan(&config, time()).unwrap_err();
        assert!(
            scan_error
                .to_string()
                .contains("deleted-session usage ledger unavailable")
        );
        let cached = crate::domain::AccountSnapshot {
            rate_limit_reset_credits: Some(crate::domain::RateLimitResetCreditsSnapshot {
                available_count: 2,
                credits: None,
                provenance: Provenance::ServerSnapshot,
                as_of: UtcTimestamp::now() - SignedDuration::hours(1),
            }),
            ..crate::domain::AccountSnapshot::default()
        };

        let result = crate::snapshot::collect_limits_snapshot(&config, Some(cached), false);

        assert_eq!(
            result
                .snapshot
                .rate_limit_reset_credits
                .unwrap()
                .available_count,
            2
        );
        assert!(result.snapshot.errors.is_empty());
        assert!(result.snapshot.tasks.is_empty());
        assert!(
            result
                .snapshot
                .sources
                .iter()
                .all(|source| source.source != "rollout_jsonl")
        );
        assert_eq!(fs::read(ledger_root).unwrap(), sentinel.as_slice());
        assert_eq!(fs::read_to_string(path).unwrap(), log(false, false));
    }
}

/// Reuse the collector's counter, fork, request and replay rules for an
/// on-demand detail projection. This never writes the rollout/history cache.
pub(crate) fn load_detail_usage(
    paths: &[PathBuf],
    codex_home: &Path,
    thread_id: &str,
    as_of: UtcTimestamp,
    cancel: &std::sync::atomic::AtomicBool,
) -> RolloutDataset {
    use std::sync::atomic::Ordering;

    struct CancellableRead<'a, R> {
        reader: R,
        cancel: &'a std::sync::atomic::AtomicBool,
    }
    impl<R: Read> Read for CancellableRead<'_, R> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(std::io::Error::other("detail loading cancelled"));
            }
            self.reader.read(buffer)
        }
    }

    let config = CollectConfig {
        codex_home: codex_home.to_owned(),
        redact_content: true,
        offline: true,
        ..CollectConfig::default()
    };
    let mut discovery = RolloutDataset::default();
    let mut files = Vec::new();
    let mut cache = HashMap::new();
    let mut budget = 32 * 1024 * 1024u64;
    let mut seen = HashSet::new();
    for path in paths.iter().take(8) {
        if cancel.load(Ordering::Relaxed) || budget == 0 {
            break;
        }
        if !seen.insert(path) {
            continue;
        }
        let opened = (|| -> std::io::Result<_> {
            let handle = open_rollout_source_for_validation(path)?;
            let metadata = handle.metadata()?;
            if !metadata.is_file() {
                return Err(std::io::Error::other("rollout is not a regular file"));
            }
            let fingerprint = FileFingerprint::from_path_and_metadata(path, &metadata)?;
            Ok((
                handle,
                RolloutFile {
                    path: path.clone(),
                    modified_at: rollout_modified_at(metadata.modified()?)?,
                    fingerprint,
                },
            ))
        })();
        let (handle, file) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                discovery.stats.unreadable_files += 1;
                discovery.warnings.push(format!(
                    "detail usage could not open {}: {error}",
                    path.display()
                ));
                continue;
            }
        };
        let limit = file.fingerprint.len.min(8 * 1024 * 1024).min(budget);
        budget -= limit;
        let reader = CancellableRead {
            reader: handle.take(limit),
            cancel,
        };
        let mut parsed = parse_rollout_reader_with_limit(
            &file,
            &config,
            ParsedFile {
                replay_timestamps_complete: true,
                ..ParsedFile::default()
            },
            BufReader::new(reader),
            2 * 1024 * 1024,
        );
        if file.fingerprint.len > limit {
            parsed.complete = false;
            discovery.stats.truncated_files += 1;
            discovery.warnings.push(
                "Detail usage reached its read limit; model/hourly totals are partial.".to_owned(),
            );
        }
        if parsed.owner_thread_id.as_deref() != Some(thread_id) {
            continue;
        }
        cache.insert(
            path.clone(),
            CachedFile {
                fingerprint: file.fingerprint.clone(),
                parsed: Arc::new(parsed),
            },
        );
        files.push(file);
    }
    if paths.len() > 8 || budget == 0 {
        discovery
            .warnings
            .push("Detail usage reached its file/byte budget; totals may omit records.".to_owned());
    }
    sort_rollout_files_for_replay_as_of(&mut files, &cache, Some(as_of));
    let plan = build_replay_plan(
        &files,
        &cache,
        None,
        &mut HashMap::new(),
        &config,
        Some(as_of),
    );
    let reduced = reduce_cached_files_as_of(&files, &cache, &config, &plan, as_of);
    materialize_dataset(&reduced, discovery, 0, &config, as_of, &HashMap::new())
}

impl RolloutCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Force filesystem discovery after an explicitly requested mutation while
    /// preserving the ongoing observer's prospective coverage interval.
    pub(crate) fn invalidate_after_session_mutation(&mut self) {
        self.discovery_cache = None;
        self.last_discovery = None;
        self.last_materialized_at = None;
        self.materialization_pending = true;
    }

    /// Shares immutable parsed inputs with a one-shot history scan. Selection,
    /// discovery, reduction, as-of boundaries, coverage and writer scheduling
    /// belong to the new scan; changing its lookback cannot widen the live UI.
    pub(crate) fn fork_for_history_scan(&self) -> Self {
        Self {
            key: self.key.clone(),
            files: self.files.clone(),
            ..Self::default()
        }
    }

    pub fn last_refresh(&self) -> RolloutCacheRefresh {
        self.last_refresh
    }

    pub fn metrics(&self) -> RolloutCacheMetrics {
        self.metrics
    }

    /// Membership in the actual rollout reduction, before deletion evidence
    /// is overlaid. A restored thread must behave like a live session again.
    pub(crate) fn has_live_thread(&self, thread_id: &str) -> bool {
        self.reduced
            .as_ref()
            .is_some_and(|reduced| reduced.threads.contains_key(thread_id))
    }

    pub(crate) fn set_startup_progress(&mut self, progress: StartupLoadProgressTracker) {
        self.startup_progress = Some(progress);
    }

    /// Advances the in-process lower bound for continuous, complete local
    /// rollout observation. A single complete scan proves coverage only from
    /// the time this cache began observing; it cannot prove that older missing
    /// rollout files represented zero usage.
    pub(crate) fn update_local_coverage(
        &mut self,
        now: UtcTimestamp,
        complete: bool,
    ) -> Option<UtcTimestamp> {
        let discovery_complete = self
            .discovery_cache
            .as_ref()
            .is_some_and(|discovery| discovery.complete);
        if !complete || !discovery_complete {
            self.local_coverage_started_at = None;
            self.local_coverage_last_complete_at = None;
            return None;
        }
        let lookback = self
            .discovery_cache
            .as_ref()
            .and_then(|discovery| SignedDuration::try_days(discovery.key.lookback_days.max(0)));
        let coverage_is_continuous =
            self.local_coverage_last_complete_at
                .is_some_and(|last_complete_at| {
                    last_complete_at <= now
                        && lookback.is_none_or(|lookback| {
                            now.signed_duration_since(last_complete_at) <= lookback
                        })
                });
        if !coverage_is_continuous {
            self.local_coverage_started_at = Some(now);
        }
        self.local_coverage_last_complete_at = Some(now);
        self.local_coverage_started_at
    }

    fn discover_rollout_files(
        &mut self,
        config: &CollectConfig,
        now: UtcTimestamp,
        dataset: &mut RolloutDataset,
        suppressed_warnings: &mut usize,
        refresh: &mut RolloutCacheRefresh,
    ) -> Vec<RolloutFile> {
        let key = DiscoveryKey {
            codex_home: config.codex_home.clone(),
            lookback_days: config.lookback_days,
            max_files: config.max_files,
        };
        let selected = self.selected.clone();
        let had_cache = self.discovery_cache.is_some();
        let mut cache_hit = false;
        let mut cache_invalidated = false;

        if let Some(cache) = self.discovery_cache.as_mut() {
            let rescan_interval = if cache.complete {
                DISCOVERY_FULL_RESCAN_INTERVAL
            } else {
                DISCOVERY_INCOMPLETE_RESCAN_INTERVAL
            };
            let due = cache.full_scan_at.elapsed() >= rescan_interval;
            let key_changed = cache.key != key;
            let clock_rolled_back = now < cache.logical_now;
            if !due && !key_changed && !clock_rolled_back {
                if cache.complete {
                    match refresh_cached_discovery(cache, &selected, now, refresh) {
                        Ok(()) => cache_hit = true,
                        Err(()) => cache_invalidated = true,
                    }
                } else {
                    // Preserve the warning-bearing partial inventory without
                    // repeating an expensive failing walk every two seconds,
                    // while still following active selected-file appends.
                    match refresh_selected_rollout_files(cache, &selected, now, refresh) {
                        Ok(()) => cache_hit = true,
                        Err(()) => cache_invalidated = true,
                    }
                }
            } else if key_changed || clock_rolled_back {
                cache_invalidated = true;
            }
        }

        if !cache_hit {
            self.discovery_cache = Some(discover_rollout_inventory(config, now, &key, refresh));
            refresh.discovery_full_scan = true;
            refresh.discovery_invalidated = had_cache && cache_invalidated;
        } else {
            refresh.discovery_cache_hit = true;
        }

        let cache = self
            .discovery_cache
            .as_ref()
            .expect("discovery always initializes its inventory");
        refresh.discovery_complete = cache.complete;
        let files = select_rollout_files(cache, config, now, dataset, suppressed_warnings);
        let selected_paths = files
            .iter()
            .map(|file| file.path.clone())
            .collect::<HashSet<_>>();
        if cache.owner_index.selected_paths != selected_paths {
            let cache = self
                .discovery_cache
                .as_mut()
                .expect("discovery always initializes its inventory");
            cache.owner_index = build_discovery_owner_index(&cache.inventory, selected_paths);
        }
        files
    }

    /// Scans recent rollouts, reparsing rollout files and reloading the session
    /// title index only when their metadata fingerprints change.
    pub fn scan(&mut self, config: &CollectConfig, now: UtcTimestamp) -> Result<RolloutDataset> {
        Ok(self
            .scan_inner(config, now, true, false, None)?
            .expect("a forced rollout scan always materializes a dataset"))
    }

    pub(crate) fn scan_with_external_boundary(
        &mut self,
        config: &CollectConfig,
        now: UtcTimestamp,
        next_external_boundary: Option<UtcTimestamp>,
    ) -> Result<RolloutDataset> {
        Ok(self
            .scan_inner(config, now, true, false, next_external_boundary)?
            .expect("a forced rollout scan always materializes a dataset"))
    }

    /// Returns a new dataset only when rollout/title/discovery state changed or
    /// an active task crossed its freshness deadline since the prior result.
    pub fn scan_if_changed(
        &mut self,
        config: &CollectConfig,
        now: UtcTimestamp,
    ) -> Result<Option<RolloutDataset>> {
        self.scan_inner(config, now, false, false, None)
    }

    pub(crate) fn scan_if_changed_with_external_boundary(
        &mut self,
        config: &CollectConfig,
        now: UtcTimestamp,
        next_external_boundary: Option<UtcTimestamp>,
    ) -> Result<Option<RolloutDataset>> {
        self.scan_inner(config, now, false, false, next_external_boundary)
    }

    /// Interactive variant which preserves every parsed/reduced change while
    /// coalescing repeated full-lookback materialization into a bounded window.
    /// A pending update is emitted even when the next discovery pass itself is
    /// unchanged, so the latest state cannot be lost.
    pub(crate) fn scan_if_changed_coalesced_with_external_boundary(
        &mut self,
        config: &CollectConfig,
        now: UtcTimestamp,
        next_external_boundary: Option<UtcTimestamp>,
    ) -> Result<Option<RolloutDataset>> {
        self.scan_inner(config, now, false, true, next_external_boundary)
    }

    pub(crate) fn set_external_boundary(
        &mut self,
        now: UtcTimestamp,
        next_external_boundary: Option<UtcTimestamp>,
    ) {
        self.last_external_materialized_at = Some(now);
        self.next_external_evidence_boundary = next_external_boundary;
    }

    fn scan_inner(
        &mut self,
        config: &CollectConfig,
        now: UtcTimestamp,
        force_materialize: bool,
        coalesce_materialization: bool,
        next_external_boundary: Option<UtcTimestamp>,
    ) -> Result<Option<RolloutDataset>> {
        if self
            .startup_progress
            .as_ref()
            .is_some_and(|progress| progress.snapshot().stage == StartupLoadStage::Complete)
        {
            self.startup_progress = None;
        }
        if let Some(progress) = &self.startup_progress {
            progress.begin();
        }
        let operation_trace = config.trace_log.span_with("rollout.scan", || {
            TraceFields::new()
                .bool("forceMaterialize", force_materialize)
                .bool("coalesceMaterialization", coalesce_materialization)
                .u64(
                    "lookbackDays",
                    u64::try_from(config.lookback_days).unwrap_or(0),
                )
                .usize("maxFiles", config.max_files)
                .bool("persistentCache", config.rollout_cache_dir.is_some())
                .bool("redactContent", config.redact_content)
        });
        let trace_active = config.startup_trace.is_active();
        let perf_active = config.perf_log.is_enabled();
        let scan_started = trace_active.then(Instant::now);
        let mut refresh = RolloutCacheRefresh::default();
        let key = CacheKey {
            codex_home: config.codex_home.clone(),
            redact_content: config.redact_content,
        };
        if self.key.as_ref() != Some(&key) {
            self.files.clear();
            self.selected.clear();
            self.reduced = None;
            self.session_titles = SessionTitleCache::default();
            self.dirty_files.clear();
            self.unpersistable_files.clear();
            self.disk_last_write.clear();
            self.disk_write_retry_after = None;
            self.disk_write_backoff = Duration::ZERO;
            self.last_disk_prune = None;
            self.metrics = RolloutCacheMetrics::default();
            self.last_materialized_at = None;
            self.last_materialized_active_grace = None;
            self.next_freshness_deadline = None;
            self.next_as_of_evidence_boundary = None;
            self.as_of_reduced = None;
            #[cfg(test)]
            {
                self.as_of_reduce_count = 0;
            }
            self.last_external_materialized_at = None;
            self.next_external_evidence_boundary = None;
            self.last_discovery = None;
            self.discovery_cache = None;
            self.omitted_owner_probes.clear();
            self.local_coverage_started_at = None;
            self.local_coverage_last_complete_at = None;
            self.materialization_pending = false;
            self.deleted_ledger_fingerprint = None;
            self.key = Some(key.clone());
        }
        let external_boundary_changed = self
            .last_external_materialized_at
            .is_some_and(|last| last > now)
            || self
                .next_external_evidence_boundary
                .is_some_and(|boundary| {
                    self.last_external_materialized_at
                        .is_some_and(|last| last < boundary && boundary <= now)
                });
        self.last_external_materialized_at = Some(now);
        self.next_external_evidence_boundary = next_external_boundary;

        let mut discovery = RolloutDataset::default();
        let mut discovery_suppressed_warnings = 0_usize;
        let discovery_started = perf_active.then(Instant::now);
        let discovery_span = config.startup_trace.span("rollout.discover");
        let discovery_trace = config
            .trace_log
            .span_with("rollout.discover", TraceFields::new);
        let mut files = self.discover_rollout_files(
            config,
            now,
            &mut discovery,
            &mut discovery_suppressed_warnings,
            &mut refresh,
        );
        let (selected_bytes, largest_file_bytes) = files
            .iter()
            .map(|file| file.fingerprint.len)
            .fold((0_u64, 0_u64), |(total, largest), bytes| {
                (total.saturating_add(bytes), largest.max(bytes))
            });
        if let Some(progress) = &self.startup_progress {
            progress.set_rollout_totals(
                StartupLoadStage::LoadingRolloutCache,
                files.len(),
                selected_bytes,
            );
        }
        refresh.discover_us = elapsed_micros(discovery_started);
        discovery_span.finish_with(|| format!(
            "full={} cache_hit={} invalidated={} probed_files={} probed_dirs={} discovered={} selected={} truncated={} bytes={selected_bytes} largest_bytes={largest_file_bytes}",
            refresh.discovery_full_scan,
            refresh.discovery_cache_hit,
            refresh.discovery_invalidated,
            refresh.discovery_probed_files,
            refresh.discovery_probed_dirs,
            discovery.stats.discovered_files,
            files.len(),
            discovery.stats.truncated_files
        ));
        discovery_trace.finish_with(TraceOutcome::Ok, || {
            TraceFields::new()
                .bool("fullScan", refresh.discovery_full_scan)
                .bool("cacheHit", refresh.discovery_cache_hit)
                .bool("invalidated", refresh.discovery_invalidated)
                .usize("probedFiles", refresh.discovery_probed_files)
                .usize("probedDirs", refresh.discovery_probed_dirs)
                .usize("selectedFiles", files.len())
                .u64("selectedBytes", selected_bytes)
                .u64("largestFileBytes", largest_file_bytes)
        });

        // Parsing itself is file-local. Use a stable path order here, then
        // derive the semantic replay order from parsed event timestamps below.
        let sort_span = config.startup_trace.span("rollout.sort_selected");
        files.sort_by(|left, right| left.path.cmp(&right.path));
        sort_span.finish_with(|| format!("files={}", files.len()));

        let title_span = config.startup_trace.span("rollout.session_titles");
        self.refresh_session_titles(
            config,
            now,
            &mut discovery,
            &mut discovery_suppressed_warnings,
            &mut refresh,
        );
        title_span.finish_with(|| {
            format!(
                "reads={} reused={} titles={} redacted={}",
                refresh.session_index_reads,
                refresh.session_index_reused,
                self.session_titles.titles.len(),
                config.redact_content
            )
        });

        let maintenance_due = self
            .last_disk_prune
            .is_none_or(|last| last.elapsed() >= PERSISTENT_MAINTENANCE_INTERVAL);
        let mut cache_usage = None;
        let maintenance_span = config.startup_trace.span("rollout.cache_maintenance");
        if config.rollout_cache_dir.is_some() && maintenance_due {
            let pruned = prune_persistent_files(config, &key, None);
            refresh.disk_pruned_files = pruned.entries;
            refresh.disk_pruned_temp_files = pruned.stale_temps;
            cache_usage = Some(pruned.usage);
            self.last_disk_prune = Some(Instant::now());
        }
        maintenance_span.finish_with(|| {
            format!(
                "enabled={} due={} pruned={} temp_pruned={}",
                config.rollout_cache_dir.is_some(),
                maintenance_due,
                refresh.disk_pruned_files,
                refresh.disk_pruned_temp_files
            )
        });

        let cache_load_started = perf_active.then(Instant::now);
        let cache_load_span = config.startup_trace.span("rollout.cache_load");
        let cache_load_trace = config
            .trace_log
            .span_with("rollout.cache_load", TraceFields::new);
        let mut disk_tail_candidates = HashMap::new();
        let mut cache_progress_files = 0_usize;
        let mut cache_progress_bytes = 0_u64;
        if let Some(cache_root) = config.rollout_cache_dir.as_deref() {
            for file in &files {
                if self.files.contains_key(&file.path) {
                    cache_progress_files = cache_progress_files.saturating_add(1);
                    cache_progress_bytes =
                        cache_progress_bytes.saturating_add(file.fingerprint.len);
                    if let Some(progress) = &self.startup_progress {
                        progress.processed_files(
                            StartupLoadStage::LoadingRolloutCache,
                            cache_progress_files,
                            cache_progress_bytes,
                        );
                    }
                    continue;
                }
                match load_persistent_file(
                    cache_root,
                    &key,
                    file,
                    &mut refresh.persistent_hash_bytes,
                    &mut refresh.persistent_large_guard_bytes,
                    &mut refresh.tail_guard_validation_bytes,
                ) {
                    PersistentLoad::Exact {
                        cached,
                        bounded_guards,
                        needs_migration,
                    } => {
                        self.files.insert(file.path.clone(), *cached);
                        if needs_migration {
                            self.dirty_files.insert(file.path.clone());
                        }
                        refresh.disk_reused_files += 1;
                        refresh.disk_exact_reused_files += 1;
                        if bounded_guards {
                            refresh.disk_large_exact_reused_files += 1;
                        }
                    }
                    PersistentLoad::AppendPrefix {
                        cached,
                        bounded_guards,
                        needs_migration,
                    } => {
                        self.files.insert(file.path.clone(), *cached);
                        if needs_migration {
                            self.dirty_files.insert(file.path.clone());
                        }
                        disk_tail_candidates.insert(file.path.clone(), bounded_guards);
                    }
                    PersistentLoad::Miss => refresh.disk_misses += 1,
                    PersistentLoad::Corrupt => refresh.disk_corrupt_files += 1,
                }
                cache_progress_files = cache_progress_files.saturating_add(1);
                cache_progress_bytes = cache_progress_bytes.saturating_add(file.fingerprint.len);
                if let Some(progress) = &self.startup_progress {
                    progress.processed_files(
                        StartupLoadStage::LoadingRolloutCache,
                        cache_progress_files,
                        cache_progress_bytes,
                    );
                }
            }
        } else if let Some(progress) = &self.startup_progress {
            progress.processed_files(
                StartupLoadStage::LoadingRolloutCache,
                files.len(),
                selected_bytes,
            );
        }
        refresh.cache_load_us = elapsed_micros(cache_load_started);
        cache_load_span.finish_with(|| {
            format!(
                "enabled={} loaded={} exact={} large_exact={} tail_candidates={} misses={} corrupt={} hash_bytes={} large_guard_bytes={}",
                config.rollout_cache_dir.is_some(),
                refresh.disk_reused_files,
                refresh.disk_exact_reused_files,
                refresh.disk_large_exact_reused_files,
                disk_tail_candidates.len(),
                refresh.disk_misses,
                refresh.disk_corrupt_files,
                refresh.persistent_hash_bytes,
                refresh.persistent_large_guard_bytes
            )
        });
        cache_load_trace.finish_with(TraceOutcome::Ok, || {
            TraceFields::new()
                .usize("exactHits", refresh.disk_exact_reused_files)
                .usize("tailCandidates", disk_tail_candidates.len())
                .usize("misses", refresh.disk_misses)
                .usize("corrupt", refresh.disk_corrupt_files)
                .u64("validationBytes", refresh.persistent_hash_bytes)
        });

        let parse_started = perf_active.then(Instant::now);
        let parse_span = config.startup_trace.span("rollout.parse_files");
        let parse_trace = config.trace_log.span_with("rollout.parse", || {
            TraceFields::new().usize("selectedFiles", files.len())
        });
        let mut slowest_parse_us = 0_u128;
        let mut slowest_file_bytes = 0_u64;
        let mut changed_thread_ids = HashSet::new();
        let mut changed_paths = HashSet::new();
        let mut progress_files = 0_usize;
        let mut progress_bytes = 0_u64;
        if let Some(progress) = &self.startup_progress {
            progress.set_stage(StartupLoadStage::ParsingRollouts);
        }
        for file in &files {
            if let Some(progress) = &self.startup_progress {
                progress.parsing_file(progress_files, progress_bytes, file.fingerprint.len);
            }
            let reusable = self.files.get(&file.path).is_some_and(|cached| {
                cached.fingerprint == file.fingerprint && cached.parsed.complete
            });
            if reusable {
                refresh.reused_files += 1;
                progress_files = progress_files.saturating_add(1);
                progress_bytes = progress_bytes.saturating_add(file.fingerprint.len);
                if let Some(progress) = &self.startup_progress {
                    progress.parsed_file(progress_files, progress_bytes);
                }
                continue;
            }

            changed_paths.insert(file.path.clone());
            let previous = self.files.remove(&file.path);
            if let Some(thread_id) = previous
                .as_ref()
                .and_then(|cached| cached.parsed.owner_thread_id.as_ref())
            {
                changed_thread_ids.insert(thread_id.clone());
            }
            let file_started = trace_active.then(Instant::now);
            let parsed = refresh_stable_rollout_file(file, config, previous);
            refresh.tail_guard_validation_bytes = refresh
                .tail_guard_validation_bytes
                .saturating_add(parsed.tail_guard_validation_bytes);
            let cached = parsed.cached;
            if let Some(file_started) = file_started {
                let parse_us = file_started.elapsed().as_micros();
                if parse_us > slowest_parse_us {
                    slowest_parse_us = parse_us;
                    slowest_file_bytes = file.fingerprint.len;
                }
            }
            if let Some(thread_id) = cached.parsed.owner_thread_id.as_ref() {
                changed_thread_ids.insert(thread_id.clone());
            }
            if parsed.tail_parsed {
                refresh.tail_parsed_files += 1;
                refresh.tail_parsed_bytes = refresh
                    .tail_parsed_bytes
                    .saturating_add(parsed.parsed_bytes);
                if let Some(bounded_guards) = disk_tail_candidates.remove(&file.path) {
                    refresh.disk_reused_files += 1;
                    refresh.disk_tail_reused_files += 1;
                    if bounded_guards {
                        refresh.disk_large_tail_reused_files += 1;
                    }
                }
            } else {
                disk_tail_candidates.remove(&file.path);
                refresh.full_parsed_files += 1;
                refresh.full_parsed_bytes = refresh
                    .full_parsed_bytes
                    .saturating_add(parsed.parsed_bytes);
            }
            let cacheable = cached.parsed.complete;
            let fingerprint_len = cached.fingerprint.len;
            self.files.insert(file.path.clone(), cached);
            if cacheable && config.rollout_cache_dir.is_some() {
                let still_too_large = self
                    .unpersistable_files
                    .get(&file.path)
                    .is_some_and(|previous_len| fingerprint_len >= *previous_len);
                if still_too_large {
                    refresh.disk_oversized_files += 1;
                } else {
                    self.unpersistable_files.remove(&file.path);
                    self.dirty_files.insert(file.path.clone());
                }
            }
            refresh.reparsed_files += 1;
            refresh.stability_retries += parsed.stability_retries;
            progress_files = progress_files.saturating_add(1);
            progress_bytes = progress_bytes.saturating_add(file.fingerprint.len);
            if let Some(progress) = &self.startup_progress {
                progress.parsed_file(progress_files, progress_bytes);
            }
        }
        refresh.parse_us = elapsed_micros(parse_started);
        let (parsed_lines, cached_events, foreign_baseline_events) = files
            .iter()
            .filter_map(|file| self.files.get(&file.path))
            .fold((0_usize, 0_usize, 0_usize), |totals, cached| {
                (
                    totals.0.saturating_add(cached.parsed.parsed_lines),
                    totals.1.saturating_add(cached.parsed.events.len()),
                    totals
                        .2
                        .saturating_add(cached.parsed.foreign_baseline_events),
                )
            });
        self.metrics = RolloutCacheMetrics {
            selected_files: files.len(),
            selected_bytes,
            parsed_lines,
            cached_events,
            foreign_baseline_events,
        };
        parse_span.finish_with(|| format!(
            "files={} reparsed={} tail_parsed={} tail_bytes={} tail_guard_bytes={} full_parsed={} full_bytes={} reused={} disk_reused={} disk_exact_reused={} disk_tail_reused={} disk_large_exact_reused={} disk_large_tail_reused={} retries={} bytes={selected_bytes} lines={parsed_lines} slowest_us={slowest_parse_us} slowest_bytes={slowest_file_bytes}",
            files.len(),
            refresh.reparsed_files,
            refresh.tail_parsed_files,
            refresh.tail_parsed_bytes,
            refresh.tail_guard_validation_bytes,
            refresh.full_parsed_files,
            refresh.full_parsed_bytes,
            refresh.reused_files,
            refresh.disk_reused_files,
            refresh.disk_exact_reused_files,
            refresh.disk_tail_reused_files,
            refresh.disk_large_exact_reused_files,
            refresh.disk_large_tail_reused_files,
            refresh.stability_retries
        ));
        parse_trace.finish_with(TraceOutcome::Ok, || {
            TraceFields::new()
                .usize("reparsedFiles", refresh.reparsed_files)
                .usize("reusedFiles", refresh.reused_files)
                .usize("tailParsedFiles", refresh.tail_parsed_files)
                .u64("tailParsedBytes", refresh.tail_parsed_bytes)
                .usize("fullParsedFiles", refresh.full_parsed_files)
                .u64("fullParsedBytes", refresh.full_parsed_bytes)
                .usize("parsedLines", parsed_lines)
                .usize("cachedEvents", cached_events)
        });

        sort_rollout_files_for_replay(&mut files, &self.files);
        let replay_plan = build_replay_plan(
            &files,
            &self.files,
            self.discovery_cache.as_ref(),
            &mut self.omitted_owner_probes,
            config,
            None,
        );

        let cache_save_started = perf_active.then(Instant::now);
        if let Some(progress) = &self.startup_progress {
            progress.set_stage(StartupLoadStage::SavingRolloutCache);
        }
        let cache_save_span = config.startup_trace.span("rollout.cache_save");
        let cache_save_trace = config
            .trace_log
            .span_with("rollout.cache_save", TraceFields::new);
        let write = self.persist_dirty_files(config, &key, cache_usage);
        refresh.disk_written_files = write.written;
        refresh.disk_write_failures = write.failures;
        refresh.disk_deferred_files = write.deferred;
        refresh.disk_oversized_files += write.oversized;
        refresh.disk_write_retry_ms = write.retry_ms;
        refresh.disk_pruned_files += write.pruned_entries;
        refresh.disk_pruned_temp_files += write.pruned_temps;
        refresh.persistent_hash_bytes = refresh
            .persistent_hash_bytes
            .saturating_add(write.hash_bytes);
        refresh.persistent_large_guard_bytes = refresh
            .persistent_large_guard_bytes
            .saturating_add(write.large_guard_bytes);
        if write.maintenance_ran {
            self.last_disk_prune = Some(Instant::now());
        }
        refresh.cache_save_us = elapsed_micros(cache_save_started);
        cache_save_span.finish_with(|| {
            format!(
                "enabled={} written={} failures={} deferred={} oversized={} retry_ms={} pruned={} temp_pruned={} hash_bytes={} large_guard_bytes={}",
                config.rollout_cache_dir.is_some(),
                refresh.disk_written_files,
                refresh.disk_write_failures,
                refresh.disk_deferred_files,
                refresh.disk_oversized_files,
                refresh.disk_write_retry_ms,
                refresh.disk_pruned_files,
                refresh.disk_pruned_temp_files,
                write.hash_bytes,
                write.large_guard_bytes
            )
        });
        cache_save_trace.finish_with(
            if refresh.disk_write_failures == 0 {
                TraceOutcome::Ok
            } else {
                TraceOutcome::Partial
            },
            || {
                TraceFields::new()
                    .usize("writtenFiles", refresh.disk_written_files)
                    .usize("failures", refresh.disk_write_failures)
                    .usize("deferredFiles", refresh.disk_deferred_files)
                    .usize("oversizedFiles", refresh.disk_oversized_files)
                    .usize("prunedFiles", refresh.disk_pruned_files)
            },
        );

        let selected = files
            .iter()
            .filter_map(|file| {
                self.files.get(&file.path).map(|cached| SelectedFile {
                    path: file.path.clone(),
                    fingerprint: cached.fingerprint.clone(),
                })
            })
            .collect::<Vec<_>>();
        {
            let previous_by_path = self
                .selected
                .iter()
                .map(|file| (file.path.as_path(), &file.fingerprint))
                .collect::<HashMap<_, _>>();
            let current_by_path = selected
                .iter()
                .map(|file| (file.path.as_path(), &file.fingerprint))
                .collect::<HashMap<_, _>>();
            for previous in &self.selected {
                if current_by_path
                    .get(previous.path.as_path())
                    .is_none_or(|fingerprint| **fingerprint != previous.fingerprint)
                {
                    changed_paths.insert(previous.path.clone());
                    if let Some(thread_id) = self
                        .files
                        .get(&previous.path)
                        .and_then(|cached| cached.parsed.owner_thread_id.as_ref())
                    {
                        changed_thread_ids.insert(thread_id.clone());
                    }
                }
            }
            for current in &selected {
                if previous_by_path
                    .get(current.path.as_path())
                    .is_none_or(|fingerprint| **fingerprint != current.fingerprint)
                {
                    changed_paths.insert(current.path.clone());
                    if let Some(thread_id) = self
                        .files
                        .get(&current.path)
                        .and_then(|cached| cached.parsed.owner_thread_id.as_ref())
                    {
                        changed_thread_ids.insert(thread_id.clone());
                    }
                }
            }
        }
        mark_threads_with_changed_file_order(
            &self.selected,
            &selected,
            &self.files,
            &mut changed_thread_ids,
        );
        let replay_plan_changed = self.reduced.as_ref().is_none_or(|reduced| {
            reduced.incomplete_counter_threads != replay_plan.incomplete_counter_threads
                || reduced.replay_order_warnings != replay_plan.replay_order_warnings
                || reduced.ambiguous_replay_orders != replay_plan.ambiguous_replay_orders
                || reduced.replay_order_suppressed_warnings != replay_plan.suppressed_warnings
        });
        if let Some(reduced) = self.reduced.as_ref()
            && replay_plan_changed
        {
            changed_thread_ids.extend(
                reduced
                    .incomplete_counter_threads
                    .symmetric_difference(&replay_plan.incomplete_counter_threads)
                    .cloned(),
            );
            let changed_order_paths = reduced
                .replay_order_warnings
                .keys()
                .chain(replay_plan.replay_order_warnings.keys())
                .collect::<HashSet<_>>();
            changed_thread_ids.extend(changed_order_paths.into_iter().filter_map(|path| {
                self.files
                    .get(path)
                    .and_then(|cached| cached.parsed.owner_thread_id.clone())
            }));
        }
        let selected_changed = selected != self.selected;
        let must_rebuild = self.reduced.is_none()
            || selected_changed
            || refresh.reparsed_files > 0
            || replay_plan_changed;

        let reduce_started = perf_active.then(Instant::now);
        if let Some(progress) = &self.startup_progress {
            progress.set_stage(StartupLoadStage::ReducingRollouts);
        }
        let reduce_span = config.startup_trace.span("rollout.reduce");
        let reduce_trace = config.trace_log.span_with("rollout.reduce", || {
            TraceFields::new().bool("required", must_rebuild)
        });
        if must_rebuild {
            let mut replay_warnings_truncated = false;
            if let Some(reduced) = self.reduced.as_mut() {
                incrementally_reduce_cached_files(
                    reduced,
                    &changed_thread_ids,
                    &changed_paths,
                    &files,
                    &self.files,
                    config,
                    &replay_plan,
                );
                refresh.incrementally_reduced_threads = changed_thread_ids.len();
                replay_warnings_truncated = replay_warnings_are_truncated(reduced);
            } else {
                self.reduced = Some(reduce_cached_files(
                    &files,
                    &self.files,
                    config,
                    &replay_plan,
                ));
                refresh.full_rebuild = true;
            }
            if replay_warnings_truncated {
                self.reduced = Some(reduce_cached_files(
                    &files,
                    &self.files,
                    config,
                    &replay_plan,
                ));
                refresh.incrementally_reduced_threads = 0;
                refresh.full_rebuild = true;
            }
            refresh.rebuilt = true;
        }
        refresh.reduce_us = elapsed_micros(reduce_started);
        let (reduced_threads, reduced_calls) = if trace_active || config.trace_log.is_enabled() {
            self.reduced
                .as_ref()
                .map(|reduced| (reduced.threads.len(), reduced.dataset.calls.len()))
                .unwrap_or_default()
        } else {
            (0, 0)
        };
        reduce_span.finish_with(|| {
            format!(
                "rebuilt={} full_rebuild={} incremental_threads={} threads={reduced_threads} calls={reduced_calls}",
                refresh.rebuilt,
                refresh.full_rebuild,
                refresh.incrementally_reduced_threads
            )
        });
        reduce_trace.finish_with(TraceOutcome::Ok, || {
            TraceFields::new()
                .bool("rebuilt", refresh.rebuilt)
                .bool("fullRebuild", refresh.full_rebuild)
                .usize("incrementalThreads", refresh.incrementally_reduced_threads)
                .usize("threads", reduced_threads)
                .usize("calls", reduced_calls)
        });
        self.selected = selected;

        let selected_paths = files
            .iter()
            .map(|file| file.path.as_path())
            .collect::<std::collections::HashSet<_>>();
        self.files
            .retain(|path, _| selected_paths.contains(path.as_path()));
        self.disk_last_write
            .retain(|path, _| selected_paths.contains(path.as_path()));
        self.unpersistable_files
            .retain(|path, _| selected_paths.contains(path.as_path()));
        self.dirty_files
            .retain(|path| selected_paths.contains(path.as_path()));
        if let Some(discovery_cache) = self.discovery_cache.as_ref() {
            self.omitted_owner_probes
                .retain(|path, _| discovery_cache.inventory.contains_key(path));
        }
        let discovery_state = DiscoveryState {
            stats: discovery.stats.clone(),
            warnings: discovery.warnings.clone(),
            suppressed_warnings: discovery_suppressed_warnings,
        };
        let discovery_changed = self.last_discovery.as_ref() != Some(&discovery_state);
        let title_changed = !config.redact_content && !refresh.session_index_reused;
        let freshness_changed = self.last_materialized_at.is_some_and(|last| last > now)
            || self.last_materialized_active_grace != Some(config.active_grace)
            || (self.local_coverage_started_at.is_some()
                && self
                    .last_materialized_at
                    .is_some_and(|last| crossed_local_coverage_bucket(last, now)))
            || self
                .next_freshness_deadline
                .is_some_and(|deadline| deadline < now)
            || self.next_as_of_evidence_boundary.is_some_and(|boundary| {
                self.last_materialized_at
                    .is_some_and(|last| last < boundary && boundary <= now)
            });
        let deleted_ledger_fingerprint = crate::deleted_sessions::ledger_fingerprint(config)
            .context("deleted-session usage ledger unavailable; previously saved statistics were not discarded")?;
        let deleted_ledger_changed = self.deleted_ledger_fingerprint != deleted_ledger_fingerprint;
        let projection_changed =
            refresh.rebuilt || discovery_changed || title_changed || deleted_ledger_changed;
        if projection_changed {
            // A coalesced scan may update `reduced` without materializing it.
            // The prior as-of projection was derived from the old reduced
            // state and must never be reused by a later deadline-only scan.
            self.as_of_reduced = None;
        }
        self.materialization_pending |= projection_changed;
        let coalesce_due = !coalesce_materialization
            || self.last_materialized_at.is_none_or(|last| {
                now < last
                    || now
                        .signed_duration_since(last)
                        .to_std()
                        .is_ok_and(|elapsed| elapsed >= SNAPSHOT_MATERIALIZE_COALESCE_INTERVAL)
            });
        let should_materialize = force_materialize
            || deleted_ledger_changed
            || self.last_materialized_at.is_none()
            || external_boundary_changed
            || freshness_changed
            || (self.materialization_pending && coalesce_due);
        self.last_discovery = Some(discovery_state);
        if !should_materialize {
            self.last_refresh = refresh;
            operation_trace.finish_with(TraceOutcome::Skipped, || {
                TraceFields::new()
                    .label(
                        "reason",
                        if self.materialization_pending {
                            "coalescing"
                        } else {
                            "unchanged"
                        },
                    )
                    .bool("materializationPending", self.materialization_pending)
                    .usize("selectedFiles", files.len())
                    .u64("selectedBytes", selected_bytes)
            });
            return Ok(None);
        }

        let materialize_started = perf_active.then(Instant::now);
        if let Some(progress) = &self.startup_progress {
            progress.set_stage(StartupLoadStage::MaterializingSnapshot);
        }
        let materialize_span = config.startup_trace.span("rollout.materialize");
        let materialize_trace = config
            .trace_log
            .span_with("rollout.materialize", TraceFields::new);
        let reuse_as_of_reduced = !refresh.rebuilt
            && self.as_of_reduced.is_some()
            && self
                .last_materialized_at
                .is_some_and(|materialized_at| materialized_at <= now)
            && self
                .next_as_of_evidence_boundary
                .is_some_and(|boundary| now < boundary);
        let next_as_of_evidence_boundary = if reuse_as_of_reduced {
            self.next_as_of_evidence_boundary
        } else {
            next_as_of_evidence_boundary(&files, &self.files, now)
        };
        if next_as_of_evidence_boundary.is_some() && !reuse_as_of_reduced {
            let mut as_of_files = files.clone();
            sort_rollout_files_for_replay_as_of(&mut as_of_files, &self.files, Some(now));
            let as_of_replay_plan = build_replay_plan(
                &as_of_files,
                &self.files,
                self.discovery_cache.as_ref(),
                &mut self.omitted_owner_probes,
                config,
                Some(now),
            );
            self.as_of_reduced = Some(reduce_cached_files_as_of(
                &as_of_files,
                &self.files,
                config,
                &as_of_replay_plan,
                now,
            ));
            #[cfg(test)]
            {
                self.as_of_reduce_count = self.as_of_reduce_count.saturating_add(1);
            }
        } else if next_as_of_evidence_boundary.is_none() {
            self.as_of_reduced = None;
        }
        let materialized_reduced = self.as_of_reduced.as_ref().unwrap_or_else(|| {
            self.reduced
                .as_ref()
                .expect("a scan always initializes reduced rollout state")
        });
        let next_freshness_deadline =
            next_freshness_deadline(materialized_reduced, now, config.active_grace);
        let mut dataset = materialize_dataset(
            materialized_reduced,
            discovery,
            discovery_suppressed_warnings,
            config,
            now,
            &self.session_titles.titles,
        );
        let deleted = crate::deleted_sessions::load_deleted_sessions(config)
            .context("deleted-session usage ledger could not be read; usage refresh refused")?;
        crate::deleted_sessions::overlay_deleted_sessions(&mut dataset, &deleted, now)?;
        self.deleted_ledger_fingerprint = deleted_ledger_fingerprint;
        refresh.materialize_us = elapsed_micros(materialize_started);
        self.last_refresh = refresh;
        self.last_materialized_at = Some(now);
        self.materialization_pending = false;
        self.last_materialized_active_grace = Some(config.active_grace);
        self.next_freshness_deadline = next_freshness_deadline;
        self.next_as_of_evidence_boundary = next_as_of_evidence_boundary;
        materialize_span.finish_with(|| {
            format!(
                "tasks={} turns={} calls={} observations={}",
                dataset.tasks.len(),
                dataset.turns.len(),
                dataset.calls.len(),
                dataset.rate_observations.len()
            )
        });
        materialize_trace.finish_with(TraceOutcome::Ok, || {
            TraceFields::new()
                .usize("tasks", dataset.tasks.len())
                .usize("turns", dataset.turns.len())
                .usize("calls", dataset.calls.len())
                .usize("observations", dataset.rate_observations.len())
        });
        if let Some(scan_started) = scan_started {
            config
                .startup_trace
                .record_with("rollout.total", scan_started, || {
                format!(
                "files={} lines={} bytes={selected_bytes} reparsed={} full_bytes={} tail_guard_bytes={} reused={} disk_reused={} disk_exact_reused={} disk_tail_reused={} disk_large_exact_reused={} disk_large_tail_reused={} persistent_hash_bytes={} persistent_large_guard_bytes={} disk_written={} disk_failures={} disk_deferred={} disk_oversized={} disk_retry_ms={} disk_pruned={} disk_temp_pruned={} retries={} rebuilt={}",
                dataset.stats.scanned_files,
                dataset.stats.parsed_lines,
                refresh.reparsed_files,
                refresh.full_parsed_bytes,
                refresh.tail_guard_validation_bytes,
                refresh.reused_files,
                refresh.disk_reused_files,
                refresh.disk_exact_reused_files,
                refresh.disk_tail_reused_files,
                refresh.disk_large_exact_reused_files,
                refresh.disk_large_tail_reused_files,
                refresh.persistent_hash_bytes,
                refresh.persistent_large_guard_bytes,
                refresh.disk_written_files,
                refresh.disk_write_failures,
                refresh.disk_deferred_files,
                refresh.disk_oversized_files,
                refresh.disk_write_retry_ms,
                refresh.disk_pruned_files,
                refresh.disk_pruned_temp_files,
                refresh.stability_retries,
                refresh.rebuilt
                )
            });
        }
        operation_trace.finish_with(TraceOutcome::Ok, || {
            TraceFields::new()
                .usize("scannedFiles", dataset.stats.scanned_files)
                .usize("parsedLines", dataset.stats.parsed_lines)
                .u64("selectedBytes", selected_bytes)
                .bool("rebuilt", refresh.rebuilt)
        });
        Ok(Some(dataset))
    }

    fn persist_dirty_files(
        &mut self,
        config: &CollectConfig,
        key: &CacheKey,
        cache_usage: Option<PersistentCacheUsage>,
    ) -> PersistentWriteSummary {
        self.persist_dirty_files_inner(config, key, MAX_PERSISTENT_ENTRY_BYTES, cache_usage)
    }

    #[cfg(test)]
    fn persist_dirty_files_with_limit(
        &mut self,
        config: &CollectConfig,
        key: &CacheKey,
        max_entry_bytes: u64,
    ) -> PersistentWriteSummary {
        self.persist_dirty_files_inner(config, key, max_entry_bytes, None)
    }

    fn persist_dirty_files_inner(
        &mut self,
        config: &CollectConfig,
        key: &CacheKey,
        max_entry_bytes: u64,
        cache_usage: Option<PersistentCacheUsage>,
    ) -> PersistentWriteSummary {
        let Some(cache_root) = config.rollout_cache_dir.as_deref() else {
            self.dirty_files.clear();
            self.unpersistable_files.clear();
            self.disk_last_write.clear();
            self.disk_write_retry_after = None;
            self.disk_write_backoff = Duration::ZERO;
            return PersistentWriteSummary::default();
        };

        let mut summary = PersistentWriteSummary::default();
        if self.dirty_files.is_empty() {
            return summary;
        }

        let now = Instant::now();
        if let Some(retry_after) = self.disk_write_retry_after
            && let Some(remaining) = retry_after.checked_duration_since(now)
        {
            summary.deferred = self.dirty_files.len();
            summary.retry_ms = duration_millis(remaining);
            return summary;
        }
        self.disk_write_retry_after = None;
        let namespace = persistent_namespace_path(cache_root, key);
        let mut budget =
            cache_usage.map(|usage| PersistentCacheBudget::new(namespace.clone(), usage));

        let mut paths = std::mem::take(&mut self.dirty_files)
            .into_iter()
            .collect::<Vec<_>>();
        paths.sort();
        for path in paths {
            if let Some(last_write) = self.disk_last_write.get(&path)
                && let Some(remaining) = PERSISTENT_WRITE_DEBOUNCE
                    .checked_sub(now.saturating_duration_since(*last_write))
                && !remaining.is_zero()
            {
                summary.deferred += 1;
                record_earliest_retry(&mut summary.retry_ms, remaining);
                self.dirty_files.insert(path);
                continue;
            }
            let Some(cached) = self
                .files
                .get(&path)
                .filter(|cached| cached.parsed.complete)
            else {
                continue;
            };
            if self
                .unpersistable_files
                .get(&path)
                .is_some_and(|previous_len| cached.fingerprint.len >= *previous_len)
            {
                summary.oversized += 1;
                continue;
            }
            self.unpersistable_files.remove(&path);
            let contents = match serialize_persistent_entry(
                key,
                &path,
                cached,
                max_entry_bytes,
                &mut summary.hash_bytes,
                &mut summary.large_guard_bytes,
            ) {
                Ok(contents) => contents,
                Err(PersistentWriteError::Oversized) => {
                    summary.oversized += 1;
                    self.unpersistable_files
                        .insert(path, cached.fingerprint.len);
                    continue;
                }
                Err(PersistentWriteError::Other) => {
                    summary.failures += 1;
                    self.dirty_files.insert(path);
                    continue;
                }
            };
            if budget.is_none() {
                let pruned = prune_persistent_files(config, key, None);
                summary.pruned_entries += pruned.entries;
                summary.pruned_temps += pruned.stale_temps;
                summary.maintenance_ran = true;
                budget = Some(PersistentCacheBudget::new(namespace.clone(), pruned.usage));
            }
            let budget = budget
                .as_mut()
                .expect("a persistent write always initializes its cache budget");
            let target = persistent_entry_path(cache_root, key, &path);
            let old_bytes = match budget.reserve(&target, contents.len() as u64) {
                Ok(old_bytes) => old_bytes,
                Err(_) => {
                    summary.failures += 1;
                    self.dirty_files.insert(path);
                    continue;
                }
            };
            if write_private_atomically(&target, &contents).is_err() {
                summary.failures += 1;
                self.dirty_files.insert(path);
                continue;
            }
            budget.commit(old_bytes, contents.len() as u64);
            remove_legacy_persistent_entry(cache_root, key, &path);
            summary.written += 1;
            self.disk_last_write.insert(path, Instant::now());
        }

        if let Some(budget) = budget {
            summary.pruned_entries += budget.pruned_entries;
            summary.pruned_temps += budget.pruned_temps;
        }

        if summary.failures > 0 {
            self.disk_write_backoff = next_write_backoff(self.disk_write_backoff);
            self.disk_write_retry_after = Instant::now().checked_add(self.disk_write_backoff);
            summary.retry_ms = duration_millis(self.disk_write_backoff);
        } else {
            self.disk_write_backoff = Duration::ZERO;
            self.disk_write_retry_after = None;
        }
        summary
    }

    fn refresh_session_titles(
        &mut self,
        config: &CollectConfig,
        now: UtcTimestamp,
        discovery: &mut RolloutDataset,
        suppressed_warnings: &mut usize,
        refresh: &mut RolloutCacheRefresh,
    ) {
        if config.redact_content {
            self.session_titles = SessionTitleCache::default();
            return;
        }

        let path = config.codex_home.join("session_index.jsonl");
        let metadata = match path.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if matches!(self.session_titles.state, SessionTitleState::Missing) {
                    refresh.session_index_reused = true;
                } else {
                    self.session_titles.state = SessionTitleState::Missing;
                    self.session_titles.titles.clear();
                    self.session_titles.next_update_at = None;
                }
                self.session_titles.materialized_at = Some(now);
                return;
            }
            Err(error) => {
                self.session_titles = SessionTitleCache::default();
                push_bounded_rollout_warning(
                    &mut discovery.warnings,
                    suppressed_warnings,
                    format!(
                        "session title index unavailable: could not inspect {}: {error}",
                        path.display()
                    ),
                );
                return;
            }
        };
        let fingerprint = match FileFingerprint::from_path_and_metadata(&path, &metadata) {
            Ok(fingerprint) => fingerprint,
            Err(error) => {
                self.session_titles = SessionTitleCache::default();
                push_bounded_rollout_warning(
                    &mut discovery.warnings,
                    suppressed_warnings,
                    format!(
                        "session title index unavailable: could not fingerprint {}: {error}",
                        path.display()
                    ),
                );
                return;
            }
        };
        let timeline_changed = self
            .session_titles
            .materialized_at
            .is_none_or(|materialized_at| materialized_at > now)
            || self.session_titles.next_update_at.is_some_and(|boundary| {
                self.session_titles
                    .materialized_at
                    .is_some_and(|materialized_at| materialized_at < boundary && boundary <= now)
            });
        if !timeline_changed
            && matches!(
                &self.session_titles.state,
                SessionTitleState::Loaded(cached) if cached == &fingerprint
            )
        {
            refresh.session_index_reused = true;
            return;
        }

        refresh.session_index_reads += 1;
        match load_thread_titles(&config.codex_home, now) {
            Ok(loaded) => {
                self.session_titles.state = SessionTitleState::Loaded(fingerprint);
                self.session_titles.titles = loaded.titles;
                self.session_titles.materialized_at = Some(now);
                self.session_titles.next_update_at = loaded.next_update_at;
            }
            Err(error) => {
                self.session_titles = SessionTitleCache::default();
                push_bounded_rollout_warning(
                    &mut discovery.warnings,
                    suppressed_warnings,
                    format!("session title index unavailable: {error:#}"),
                );
            }
        }
    }
}

fn load_persistent_file(
    cache_root: &Path,
    key: &CacheKey,
    file: &RolloutFile,
    hash_bytes: &mut u64,
    large_guard_bytes: &mut u64,
    tail_guard_bytes: &mut u64,
) -> PersistentLoad {
    let entry_path = persistent_entry_path(cache_root, key, &file.path);
    let (contents, location) = match read_persistent_entry_bounded(&entry_path) {
        Ok(contents) => (contents, PersistentEntryLocation::Current),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let legacy_path = legacy_persistent_entry_path(cache_root, key, &file.path);
            match read_persistent_entry_bounded(&legacy_path) {
                Ok(contents) => (contents, PersistentEntryLocation::Legacy),
                // The flat namespace belongs to older releases. Missing,
                // malformed, insecure, and incompatible legacy entries are
                // all ordinary misses for the active generation, not active
                // cache corruption.
                Err(_) => return PersistentLoad::Miss,
            }
        }
        Err(_) => return PersistentLoad::Corrupt,
    };

    load_persistent_file_contents(
        &contents,
        location,
        key,
        file,
        hash_bytes,
        large_guard_bytes,
        tail_guard_bytes,
    )
}

fn load_persistent_file_contents(
    contents: &[u8],
    location: PersistentEntryLocation,
    key: &CacheKey,
    file: &RolloutFile,
    hash_bytes: &mut u64,
    large_guard_bytes: &mut u64,
    tail_guard_bytes: &mut u64,
) -> PersistentLoad {
    // Decode exactly once on the hot path. The location already tells us how
    // to classify schema failures: an active-generation decode failure is
    // corruption, while any unreadable flat legacy entry is a compatibility
    // miss that must be reparsed from its rollout source.
    let entry: PersistentFileEntry = match serde_json::from_slice(contents) {
        Ok(entry) => entry,
        Err(_) => {
            return match location {
                PersistentEntryLocation::Current => PersistentLoad::Corrupt,
                PersistentEntryLocation::Legacy => PersistentLoad::Miss,
            };
        }
    };
    if entry.format_version != ROLLOUT_CACHE_FORMAT_VERSION
        || entry.parser_revision != ROLLOUT_PARSER_REVISION
        || entry.key != *key
        || entry.source_path != file.path
        || !entry.cached.parsed.complete
    {
        return PersistentLoad::Miss;
    }
    if inspect_rollout_file(&file.path)
        .map(|current| current.fingerprint != file.fingerprint)
        .unwrap_or(true)
    {
        return PersistentLoad::Miss;
    }
    let Some(source_validation) = entry.source_validation.as_ref() else {
        return PersistentLoad::Miss;
    };
    let exact = entry.cached.fingerprint == file.fingerprint;
    let append_prefix = can_tail_parse(&entry.cached, file);
    if !source_validation_shape_is_valid(
        entry.cached.fingerprint.len,
        file.fingerprint.len,
        source_validation,
    ) {
        return PersistentLoad::Miss;
    }
    let bounded_guards = source_validation.uses_bounded_guards();
    if exact {
        return if inspect_rollout_file(&file.path)
            .is_ok_and(|current| current.fingerprint == file.fingerprint)
        {
            PersistentLoad::Exact {
                cached: Box::new(entry.cached),
                bounded_guards,
                needs_migration: matches!(location, PersistentEntryLocation::Legacy),
            }
        } else {
            PersistentLoad::Miss
        };
    }
    if !append_prefix
        || !source_validation_matches(
            &file.path,
            entry.cached.fingerprint.len,
            &file.fingerprint,
            source_validation,
            hash_bytes,
            large_guard_bytes,
        )
        || !inspect_rollout_file(&file.path)
            .is_ok_and(|current| current.fingerprint == file.fingerprint)
    {
        return PersistentLoad::Miss;
    }

    // A short-lived exporter normally starts with an empty in-memory cache.
    // Reuse a persisted complete prefix when the same rollout file only grew,
    // but prove that the old boundary still names the same bytes before
    // hydrating it. `refresh_stable_rollout_file` repeats the tail guard and
    // post-read fingerprint checks, so a concurrent append or rewrite still
    // falls back safely instead of trusting a stale prefix.
    if open_rollout_source_for_validation(&file.path).is_ok_and(|mut handle| {
        tail_guard_matches_counted(
            &mut handle,
            entry.cached.fingerprint.len,
            entry.cached.parsed.tail_guard,
            tail_guard_bytes,
        )
    }) {
        PersistentLoad::AppendPrefix {
            cached: Box::new(entry.cached),
            bounded_guards,
            needs_migration: matches!(location, PersistentEntryLocation::Legacy),
        }
    } else {
        PersistentLoad::Miss
    }
}

#[cfg(test)]
fn persist_file_entry(
    cache_root: &Path,
    key: &CacheKey,
    source_path: &Path,
    cached: &CachedFile,
    max_entry_bytes: u64,
) -> std::result::Result<(), PersistentWriteError> {
    let mut hash_bytes = 0;
    let mut large_guard_bytes = 0;
    let contents = serialize_persistent_entry(
        key,
        source_path,
        cached,
        max_entry_bytes,
        &mut hash_bytes,
        &mut large_guard_bytes,
    )?;
    write_private_atomically(
        &persistent_entry_path(cache_root, key, source_path),
        &contents,
    )
    .map_err(|_| PersistentWriteError::Other)
}

fn serialize_persistent_entry(
    key: &CacheKey,
    source_path: &Path,
    cached: &CachedFile,
    max_entry_bytes: u64,
    hash_bytes: &mut u64,
    large_guard_bytes: &mut u64,
) -> std::result::Result<Vec<u8>, PersistentWriteError> {
    if inspect_rollout_file(source_path)
        .map(|file| file.fingerprint != cached.fingerprint)
        .unwrap_or(true)
    {
        return Err(PersistentWriteError::Other);
    }
    let source_validation = build_source_validation(
        source_path,
        &cached.fingerprint,
        hash_bytes,
        large_guard_bytes,
    )
    .map_err(|_| PersistentWriteError::Other)?;
    if inspect_rollout_file(source_path)
        .map(|file| file.fingerprint != cached.fingerprint)
        .unwrap_or(true)
    {
        return Err(PersistentWriteError::Other);
    }
    let entry = PersistentFileEntryRef {
        format_version: ROLLOUT_CACHE_FORMAT_VERSION,
        parser_revision: ROLLOUT_PARSER_REVISION,
        key,
        source_path,
        source_validation: &source_validation,
        cached,
    };
    let mut contents = LimitedBuffer::new(max_entry_bytes);
    if serde_json::to_writer(&mut contents, &entry).is_err() {
        return Err(if contents.exceeded {
            PersistentWriteError::Oversized
        } else {
            PersistentWriteError::Other
        });
    }
    Ok(contents.bytes)
}

fn read_persistent_entry_bounded(path: &Path) -> std::io::Result<Vec<u8>> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    validate_private_cache_directory(parent)?;
    let path_metadata = fs::symlink_metadata(path)?;
    if path_metadata.file_type().is_symlink() || !path_metadata.file_type().is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "persistent rollout cache entry is not a regular file",
        ));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    validate_private_cache_file(path, &file)?;
    if !metadata.is_file() || metadata.len() > MAX_PERSISTENT_ENTRY_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "persistent rollout cache entry exceeds its limit",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "persistent rollout cache entry is a reparse point",
            ));
        }
    }
    let mut contents = Vec::with_capacity((metadata.len() as usize).min(64 * 1024));
    Read::by_ref(&mut file)
        .take(MAX_PERSISTENT_ENTRY_BYTES + 1)
        .read_to_end(&mut contents)?;
    if contents.len() as u64 > MAX_PERSISTENT_ENTRY_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "persistent rollout cache entry exceeds its limit",
        ));
    }
    Ok(contents)
}

fn build_source_validation(
    path: &Path,
    fingerprint: &FileFingerprint,
    hash_bytes: &mut u64,
    large_guard_bytes: &mut u64,
) -> std::io::Result<PersistentSourceValidation> {
    if fingerprint.len <= MAX_PERSISTENT_PREFIX_HASH_BYTES {
        return sha256_file_prefix(path, fingerprint.len, hash_bytes)
            .map(|sha256| PersistentSourceValidation::FullPrefixSha256 { sha256 });
    }
    let guards = hash_large_prefix_guards(path, fingerprint.len, hash_bytes, large_guard_bytes)?;
    Ok(PersistentSourceValidation::BoundedPrefixGuards {
        prefix_len: fingerprint.len,
        guards,
    })
}

fn source_validation_matches(
    path: &Path,
    prefix_len: u64,
    current_fingerprint: &FileFingerprint,
    validation: &PersistentSourceValidation,
    hash_bytes: &mut u64,
    large_guard_bytes: &mut u64,
) -> bool {
    if !source_validation_shape_is_valid(prefix_len, current_fingerprint.len, validation) {
        return false;
    }
    match validation {
        PersistentSourceValidation::FullPrefixSha256 { sha256 } => {
            prefix_sha256_matches(path, prefix_len, *sha256, hash_bytes)
        }
        PersistentSourceValidation::BoundedPrefixGuards { guards, .. } => {
            hash_large_prefix_guards(path, prefix_len, hash_bytes, large_guard_bytes)
                .is_ok_and(|actual| actual == *guards)
        }
    }
}

fn source_validation_shape_is_valid(
    prefix_len: u64,
    current_len: u64,
    validation: &PersistentSourceValidation,
) -> bool {
    match validation {
        PersistentSourceValidation::FullPrefixSha256 { sha256 } => {
            prefix_len <= MAX_PERSISTENT_PREFIX_HASH_BYTES && *sha256 != [0; 32]
        }
        PersistentSourceValidation::BoundedPrefixGuards {
            prefix_len: guarded_len,
            guards,
        } => {
            if prefix_len <= MAX_PERSISTENT_PREFIX_HASH_BYTES
                || *guarded_len != prefix_len
                || prefix_len > current_len
            {
                return false;
            }
            guards
                .iter()
                .zip(large_prefix_guard_specs(prefix_len))
                .all(|(guard, (offset, len))| guard.offset == offset && guard.len == len)
        }
    }
}

fn large_prefix_guard_specs(prefix_len: u64) -> [(u64, u16); LARGE_PREFIX_GUARD_WINDOWS] {
    debug_assert!(prefix_len > MAX_PERSISTENT_PREFIX_HASH_BYTES);
    let guard_len = LARGE_PREFIX_GUARD_WINDOW_BYTES as u64;
    let last_offset = prefix_len - guard_len;
    [
        (0, guard_len as u16),
        (last_offset / 2, guard_len as u16),
        (last_offset, guard_len as u16),
    ]
}

fn hash_large_prefix_guards(
    path: &Path,
    prefix_len: u64,
    hash_bytes: &mut u64,
    large_guard_bytes: &mut u64,
) -> std::io::Result<[PersistentPrefixGuard; LARGE_PREFIX_GUARD_WINDOWS]> {
    if prefix_len <= MAX_PERSISTENT_PREFIX_HASH_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "bounded prefix guards are reserved for large rollout prefixes",
        ));
    }
    let mut file = open_rollout_source_for_validation(path)?;
    let mut guards = Vec::with_capacity(LARGE_PREFIX_GUARD_WINDOWS);
    for (offset, len) in large_prefix_guard_specs(prefix_len) {
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![0_u8; usize::from(len)];
        file.read_exact(&mut bytes)?;
        *hash_bytes = (*hash_bytes).saturating_add(u64::from(len));
        *large_guard_bytes = (*large_guard_bytes).saturating_add(u64::from(len));
        guards.push(PersistentPrefixGuard {
            offset,
            len,
            sha256: Sha256::digest(&bytes).into(),
        });
    }
    guards.try_into().map_err(|_| {
        std::io::Error::new(
            ErrorKind::InvalidData,
            "large rollout guard count is not canonical",
        )
    })
}

fn prefix_sha256_matches(
    path: &Path,
    prefix_len: u64,
    expected: [u8; 32],
    hash_bytes: &mut u64,
) -> bool {
    sha256_file_prefix(path, prefix_len, hash_bytes).is_ok_and(|actual| actual == expected)
}

fn sha256_file_prefix(
    path: &Path,
    prefix_len: u64,
    hash_bytes: &mut u64,
) -> std::io::Result<[u8; 32]> {
    if prefix_len > MAX_PERSISTENT_PREFIX_HASH_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "rollout prefix exceeds the persistent hash I/O limit",
        ));
    }
    let mut file = open_rollout_source_for_validation(path)?;
    let mut remaining = prefix_len;
    let mut buffer = [0_u8; 64 * 1024];
    let mut hasher = Sha256::new();
    while remaining > 0 {
        let wanted = usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
        let read = file.read(&mut buffer[..wanted])?;
        if read == 0 {
            return Err(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "rollout prefix ended before its cached boundary",
            ));
        }
        *hash_bytes = (*hash_bytes).saturating_add(read as u64);
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }
    Ok(hasher.finalize().into())
}

pub(crate) fn open_rollout_source_for_validation(path: &Path) -> std::io::Result<File> {
    let path_metadata = fs::symlink_metadata(path)?;
    if path_metadata.file_type().is_symlink() || !path_metadata.file_type().is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "rollout source validation requires a regular non-link file",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if path_metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "rollout source validation refuses a reparse point",
            ));
        }
    }

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    if !opened.file_type().is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "opened rollout source is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if path_metadata.dev() != opened.dev() || path_metadata.ino() != opened.ino() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "rollout source changed while it was being opened",
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if opened.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "opened rollout source is a reparse point",
            ));
        }
    }
    Ok(file)
}

fn next_write_backoff(current: Duration) -> Duration {
    if current.is_zero() {
        PERSISTENT_WRITE_RETRY_INITIAL
    } else {
        current.saturating_mul(2).min(PERSISTENT_WRITE_RETRY_MAX)
    }
}

fn duration_millis(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

fn elapsed_micros(started: Option<Instant>) -> u64 {
    started
        .map(|started| started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default()
}

fn record_earliest_retry(slot: &mut u64, duration: Duration) {
    let candidate = duration_millis(duration);
    if *slot == 0 || candidate < *slot {
        *slot = candidate;
    }
}

fn prune_persistent_files(
    config: &CollectConfig,
    key: &CacheKey,
    protected: Option<&Path>,
) -> PersistentPruneSummary {
    let Some(cache_root) = config.rollout_cache_dir.as_deref() else {
        return PersistentPruneSummary::default();
    };
    let directory = persistent_namespace_path(cache_root, key);
    prune_cache_directory(
        &directory,
        protected,
        MAX_PERSISTENT_CACHE_ENTRIES,
        MAX_PERSISTENT_CACHE_BYTES,
        stale_cache_temp_cutoff(),
    )
}

fn prune_cache_directory(
    directory: &Path,
    protected: Option<&Path>,
    max_entries: usize,
    max_bytes: u64,
    stale_temp_before: SystemTime,
) -> PersistentPruneSummary {
    if validate_private_cache_directory(directory).is_err() {
        return PersistentPruneSummary::default();
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return PersistentPruneSummary::default();
    };
    let mut cache_entries = Vec::new();
    let mut summary = PersistentPruneSummary::default();
    for entry in entries.filter_map(|entry| entry.ok()) {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if path.extension().and_then(|value| value.to_str()) == Some("json") {
            cache_entries.push((path, metadata.len(), modified));
        } else if is_cache_temporary_file(path.file_name())
            && modified <= stale_temp_before
            && fs::remove_file(&path).is_ok()
        {
            summary.stale_temps += 1;
        }
    }
    let mut entries = cache_entries;
    entries.sort_by(|left, right| left.2.cmp(&right.2).then_with(|| left.0.cmp(&right.0)));
    let mut entry_count = entries.len();
    let mut total_bytes = entries
        .iter()
        .map(|(_, bytes, _)| *bytes)
        .fold(0_u64, u64::saturating_add);
    for (path, bytes, _) in entries {
        if entry_count <= max_entries && total_bytes <= max_bytes {
            break;
        }
        if protected == Some(path.as_path()) {
            continue;
        }
        if fs::remove_file(path).is_ok() {
            entry_count = entry_count.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(bytes);
            summary.entries += 1;
        }
    }
    summary.usage = PersistentCacheUsage {
        entries: entry_count,
        bytes: total_bytes,
    };
    summary
}

fn stale_cache_temp_cutoff() -> SystemTime {
    SystemTime::now()
        .checked_sub(STALE_CACHE_TEMP_AGE)
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn existing_cache_file_len(path: &Path) -> Option<u64> {
    fs::symlink_metadata(path)
        .ok()
        .filter(|metadata| metadata.file_type().is_file())
        .map(|metadata| metadata.len())
}

fn is_cache_temporary_file(file_name: Option<&OsStr>) -> bool {
    let Some(file_name) = file_name.and_then(OsStr::to_str) else {
        return false;
    };
    let parts = file_name.split('.').collect::<Vec<_>>();
    parts.len() == 6
        && parts[0].is_empty()
        && parts[1].len() == 16
        && parts[1].bytes().all(|byte| byte.is_ascii_hexdigit())
        && parts[2] == "json"
        && parts[3].parse::<u32>().is_ok()
        && parts[4].parse::<u64>().is_ok()
        && parts[5] == "tmp"
}

fn persistent_entry_path(cache_root: &Path, key: &CacheKey, source_path: &Path) -> PathBuf {
    persistent_namespace_path(cache_root, key)
        .join(format!("{:016x}.json", stable_path_hash(source_path)))
}

fn persistent_namespace_path(cache_root: &Path, key: &CacheKey) -> PathBuf {
    cache_root
        .join(ROLLOUT_CACHE_DIRECTORY)
        .join(persistent_cache_generation())
        .join(cache_namespace(key))
}

fn legacy_persistent_entry_path(cache_root: &Path, key: &CacheKey, source_path: &Path) -> PathBuf {
    legacy_persistent_namespace_path(cache_root, key)
        .join(format!("{:016x}.json", stable_path_hash(source_path)))
}

fn legacy_persistent_namespace_path(cache_root: &Path, key: &CacheKey) -> PathBuf {
    cache_root
        .join(ROLLOUT_CACHE_DIRECTORY)
        .join(cache_namespace(key))
}

fn remove_legacy_persistent_entry(cache_root: &Path, key: &CacheKey, source_path: &Path) {
    let path = legacy_persistent_entry_path(cache_root, key, source_path);
    let Some(parent) = path.parent() else {
        return;
    };
    if validate_private_cache_directory(parent).is_err()
        || !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_file())
    {
        return;
    }
    let _ = fs::remove_file(path);
}

fn persistent_cache_generation() -> String {
    format!("format-{ROLLOUT_CACHE_FORMAT_VERSION}-parser-{ROLLOUT_PARSER_REVISION}")
}

fn cache_namespace(key: &CacheKey) -> String {
    let home = key.codex_home.to_string_lossy();
    let redaction = if key.redact_content {
        b"redacted".as_slice()
    } else {
        b"visible".as_slice()
    };
    format!(
        "{:016x}-{}",
        stable_hash(&[home.as_bytes(), redaction]),
        if key.redact_content { "r" } else { "v" }
    )
}

fn stable_path_hash(path: &Path) -> u64 {
    let path = path.to_string_lossy();
    stable_hash(&[path.as_bytes()])
}

fn stable_hash(parts: &[&[u8]]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;

    let mut hash = FNV_OFFSET;
    for part in parts {
        for byte in *part {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn sort_rollout_files_for_replay(files: &mut [RolloutFile], cache: &HashMap<PathBuf, CachedFile>) {
    sort_rollout_files_for_replay_as_of(files, cache, None);
}

fn sort_rollout_files_for_replay_as_of(
    files: &mut [RolloutFile],
    cache: &HashMap<PathBuf, CachedFile>,
    as_of: Option<UtcTimestamp>,
) {
    let visible_starts = as_of.map(|as_of| {
        files
            .iter()
            .map(|file| {
                let started_at = cache
                    .get(&file.path)
                    .and_then(|cached| replay_range(&cached.parsed, Some(as_of)))
                    .and_then(|range| range.started_at);
                (file.path.clone(), started_at)
            })
            .collect::<HashMap<_, _>>()
    });
    files.sort_by(|left, right| {
        let started_at = |file: &RolloutFile| match visible_starts.as_ref() {
            Some(starts) => starts.get(&file.path).copied().flatten(),
            None => cache
                .get(&file.path)
                .and_then(|cached| cached.parsed.replay_started_at),
        };
        let left_started_at = started_at(left);
        let right_started_at = started_at(right);
        match (left_started_at, right_started_at) {
            (Some(left_started_at), Some(right_started_at)) => left_started_at
                .cmp(&right_started_at)
                .then_with(|| left.path.cmp(&right.path)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => left.path.cmp(&right.path),
        }
    });
}

fn build_replay_plan(
    files: &[RolloutFile],
    cache: &HashMap<PathBuf, CachedFile>,
    discovery: Option<&DiscoveryCache>,
    owner_probes: &mut HashMap<PathBuf, CachedOwnerProbe>,
    config: &CollectConfig,
    as_of: Option<UtcTimestamp>,
) -> ReplayPlan {
    let mut plan = ReplayPlan::default();
    let mut files_by_thread = HashMap::<String, Vec<(&RolloutFile, ReplayRange)>>::new();
    let mut selected_owner_uncertain = false;
    for file in files {
        let Some(parsed) = cache.get(&file.path).map(|cached| &cached.parsed) else {
            selected_owner_uncertain = true;
            continue;
        };
        if plan.merge_archive(file, parsed, files, cache, config, as_of) {
            continue;
        }
        if let Some(thread_id) = parsed.owner_thread_id.as_ref() {
            let Some(replay_range) = replay_range(parsed, as_of) else {
                continue;
            };
            files_by_thread
                .entry(thread_id.clone())
                .or_default()
                .push((file, replay_range));
            if !parsed.complete || parsed.skipped_lines > 0 || parsed.unreadable_files > 0 {
                plan.incomplete_counter_threads.insert(thread_id.clone());
            }
        } else {
            selected_owner_uncertain = true;
        }
    }

    for (thread_id, thread_files) in &files_by_thread {
        if thread_files.len() < 2 {
            continue;
        }
        let mut previous_end = None;
        let mut ambiguous = false;
        for (_, replay_range) in thread_files {
            if !replay_range.timestamps_complete {
                ambiguous = true;
                break;
            }
            let Some(started_at) = replay_range.started_at else {
                ambiguous = true;
                break;
            };
            let Some(updated_at) = replay_range.updated_at else {
                ambiguous = true;
                break;
            };
            if previous_end.is_some_and(|previous_end| previous_end >= started_at) {
                ambiguous = true;
                break;
            }
            previous_end = Some(updated_at);
        }
        if ambiguous {
            let path = thread_files[0].0.path.clone();
            plan.incomplete_counter_threads.insert(thread_id.clone());
            if plan.replay_order_warnings.len() < ROLLOUT_MAX_WARNINGS.saturating_sub(1) {
                plan.replay_order_warnings.insert(
                    path.clone(),
                    vec![format!(
                        "could not establish a non-overlapping content timestamp order for thread {thread_id}; replayed its rollout files in a stable fallback order"
                    )],
                );
            } else {
                plan.suppressed_warnings = plan.suppressed_warnings.saturating_add(1);
            }
            plan.ambiguous_replay_orders.insert(path, 1);
        }
    }

    let selected_threads = files_by_thread.keys().cloned().collect::<HashSet<_>>();
    if selected_owner_uncertain {
        plan.incomplete_counter_threads
            .extend(selected_threads.iter().cloned());
    }
    let Some(discovery) = discovery else {
        return plan;
    };
    if !discovery.complete || discovery.unreadable_files > 0 {
        plan.incomplete_counter_threads
            .extend(selected_threads.iter().cloned());
    }
    let selected_filenames_are_trustworthy = !selected_threads.is_empty()
        && selected_threads.iter().all(|thread_id| {
            uuid_text(thread_id)
                && files_by_thread.get(thread_id).is_some_and(|thread_files| {
                    thread_files.iter().all(|(file, _)| {
                        rollout_filename_thread_id(&file.path)
                            .is_none_or(|owner| owner == thread_id)
                    })
                })
        });
    let mut owner_uncertain = false;
    let mut owner_probe_reads = 0_usize;
    for thread_id in &selected_threads {
        if discovery
            .owner_index
            .omitted_filename_threads
            .contains(thread_id)
        {
            plan.incomplete_counter_threads.insert(thread_id.clone());
        }
    }
    let candidate_paths = if selected_filenames_are_trustworthy {
        discovery
            .owner_index
            .omitted_ambiguous_candidates
            .iter()
            .take(OWNER_PROBE_MAX_FILES_PER_SCAN + 1)
            .collect::<Vec<_>>()
    } else {
        discovery
            .owner_index
            .omitted_ambiguous_candidates
            .iter()
            .chain(discovery.owner_index.omitted_canonical_candidates.iter())
            .take(OWNER_PROBE_MAX_FILES_PER_SCAN + 1)
            .collect::<Vec<_>>()
    };
    let mut omitted_files =
        Vec::with_capacity(candidate_paths.len().min(OWNER_PROBE_MAX_FILES_PER_SCAN));
    if candidate_paths.len() > OWNER_PROBE_MAX_FILES_PER_SCAN {
        owner_uncertain = true;
    } else {
        for path in candidate_paths {
            match discovery.inventory.get(path) {
                Some(file) => omitted_files.push(file),
                None => {
                    owner_uncertain = true;
                    break;
                }
            }
        }
    }
    omitted_files.sort_by(|left, right| {
        right
            .modified_at
            .cmp(&left.modified_at)
            .then_with(|| left.path.cmp(&right.path))
    });
    for omitted in omitted_files {
        if plan.incomplete_counter_threads.len() == selected_threads.len() {
            break;
        }
        let probe = match owner_probes.get(&omitted.path) {
            Some(cached) if cached.fingerprint == omitted.fingerprint => cached.result.clone(),
            _ => {
                if owner_probe_reads >= OWNER_PROBE_MAX_FILES_PER_SCAN {
                    owner_uncertain = true;
                    break;
                }
                owner_probe_reads += 1;
                let result = probe_rollout_owner(omitted);
                owner_probes.insert(
                    omitted.path.clone(),
                    CachedOwnerProbe {
                        fingerprint: omitted.fingerprint.clone(),
                        result: result.clone(),
                    },
                );
                result
            }
        };
        match probe {
            OwnerProbe::Found(thread_id) if selected_threads.contains(&thread_id) => {
                plan.incomplete_counter_threads.insert(thread_id);
            }
            OwnerProbe::Uncertain => owner_uncertain = true,
            OwnerProbe::Found(_) | OwnerProbe::NoOwner => {}
        }
    }
    if owner_uncertain {
        // If an omitted file cannot be identified, no selected thread can
        // safely claim its first cumulative counter started at zero.
        plan.incomplete_counter_threads.extend(selected_threads);
        if let Some(file) = files.first() {
            plan.replay_order_warnings.entry(file.path.clone()).or_default().push(
                "rollout owner evidence is incomplete: an omitted file could not be identified within the bounded owner probe; initial cumulative counters are not assumed to start at zero".to_owned()
            );
        }
    }
    plan
}

fn replay_range(parsed: &ParsedFile, as_of: Option<UtcTimestamp>) -> Option<ReplayRange> {
    let Some(as_of) = as_of else {
        return Some(ReplayRange {
            started_at: parsed.replay_started_at,
            updated_at: parsed.replay_updated_at,
            timestamps_complete: parsed.replay_timestamps_complete,
        });
    };

    let mut range = ReplayRange {
        started_at: None,
        updated_at: None,
        timestamps_complete: parsed.replay_timestamps_complete,
    };
    let mut visible = false;
    for event in &parsed.events {
        if matches!(
            event,
            ParsedEvent::ForeignCounterBaseline { .. }
                | ParsedEvent::ForeignThreadSettingsBaseline { .. }
        ) || is_undated_request_timing(event)
        {
            continue;
        }
        match parsed_event_available_at(event) {
            Some(timestamp) if timestamp <= as_of => {
                visible = true;
                set_min_timestamp(&mut range.started_at, timestamp);
                set_max_timestamp(&mut range.updated_at, timestamp);
            }
            Some(_) => {}
            None => {
                visible = true;
                range.timestamps_complete = false;
            }
        }
    }
    visible.then_some(range)
}

fn rollout_filename_thread_id(path: &Path) -> Option<&str> {
    let stem = path.file_stem()?.to_str()?;
    let start = stem.len().checked_sub(36)?;
    let candidate = stem.get(start..)?;
    // Copy names append another UUID. Their owner comes from session_meta,
    // not from the copy suffix. Only these ambiguous files need a head probe.
    if start > 0 && stem.as_bytes()[start - 1] == b'_' {
        return None;
    }
    uuid_text(candidate).then_some(candidate)
}

fn uuid_text(candidate: &str) -> bool {
    let bytes = candidate.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().copied().enumerate() {
        if matches!(index, 8 | 13 | 18 | 23) {
            if byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn probe_rollout_owner(file: &RolloutFile) -> OwnerProbe {
    let handle = match File::open(&file.path) {
        Ok(handle) => handle,
        Err(_) => return OwnerProbe::Uncertain,
    };
    let mut reader = BufReader::new(handle).take(OWNER_PROBE_MAX_BYTES);
    let mut line = String::new();
    for _ in 0..OWNER_PROBE_MAX_LINES {
        line.clear();
        let read = match reader.read_line(&mut line) {
            Ok(read) => read,
            Err(_) => return OwnerProbe::Uncertain,
        };
        if read == 0 {
            return if reader.limit() == 0 {
                OwnerProbe::Uncertain
            } else {
                OwnerProbe::NoOwner
            };
        }
        let Ok(Value::Object(record)) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if string_field_in(&record, &["type"]) != Some("session_meta") {
            continue;
        }
        let Some(payload) = record.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if let Some(thread_id) = string_field_in(payload, &["id"])
            .map(str::trim)
            .filter(|thread_id| !thread_id.is_empty())
        {
            return OwnerProbe::Found(thread_id.to_owned());
        }
    }
    OwnerProbe::Uncertain
}

fn reduce_cached_files(
    files: &[RolloutFile],
    cache: &HashMap<PathBuf, CachedFile>,
    config: &CollectConfig,
    replay_plan: &ReplayPlan,
) -> ReducedRollouts {
    reduce_cached_files_inner(files, cache, config, replay_plan, None)
}

fn reduce_cached_files_as_of(
    files: &[RolloutFile],
    cache: &HashMap<PathBuf, CachedFile>,
    config: &CollectConfig,
    replay_plan: &ReplayPlan,
    as_of: UtcTimestamp,
) -> ReducedRollouts {
    reduce_cached_files_inner(files, cache, config, replay_plan, Some(as_of))
}

fn reduce_cached_files_inner(
    files: &[RolloutFile],
    cache: &HashMap<PathBuf, CachedFile>,
    config: &CollectConfig,
    replay_plan: &ReplayPlan,
    as_of: Option<UtcTimestamp>,
) -> ReducedRollouts {
    let mut reduced = ReducedRollouts {
        incomplete_counter_threads: replay_plan.incomplete_counter_threads.clone(),
        replay_order_warnings: replay_plan.replay_order_warnings.clone(),
        ambiguous_replay_orders: replay_plan.ambiguous_replay_orders.clone(),
        replay_order_suppressed_warnings: replay_plan.suppressed_warnings,
        ..ReducedRollouts::default()
    };
    for file in files {
        let Some(parsed) = replay_plan.file_for_replay(&file.path, cache) else {
            continue;
        };
        replay_file_into_reduced(&mut reduced, file, parsed, config, as_of);
    }
    rebuild_reduced_metadata(&mut reduced, files, cache);
    reduced
}

fn replay_warnings_are_truncated(reduced: &ReducedRollouts) -> bool {
    let total_replay_warnings = reduced
        .ambiguous_token_resets
        .values()
        .copied()
        .fold(0_usize, usize::saturating_add);
    let retained_replay_warnings = reduced
        .replay_warnings
        .values()
        .map(Vec::len)
        .fold(0_usize, usize::saturating_add);
    total_replay_warnings > retained_replay_warnings
}

fn mark_threads_with_changed_file_order(
    previous: &[SelectedFile],
    current: &[SelectedFile],
    cache: &HashMap<PathBuf, CachedFile>,
    changed_thread_ids: &mut HashSet<String>,
) {
    let paths_by_thread = |selected: &[SelectedFile]| {
        let mut paths = HashMap::<String, Vec<PathBuf>>::new();
        for file in selected {
            let Some(thread_id) = cache
                .get(&file.path)
                .and_then(|cached| cached.parsed.owner_thread_id.as_ref())
            else {
                continue;
            };
            paths
                .entry(thread_id.clone())
                .or_default()
                .push(file.path.clone());
        }
        paths
    };
    let previous_paths = paths_by_thread(previous);
    let current_paths = paths_by_thread(current);

    for thread_id in previous_paths.keys().chain(current_paths.keys()) {
        if previous_paths.get(thread_id) != current_paths.get(thread_id) {
            changed_thread_ids.insert(thread_id.clone());
        }
    }
}

fn incrementally_reduce_cached_files(
    reduced: &mut ReducedRollouts,
    changed_thread_ids: &HashSet<String>,
    changed_paths: &HashSet<PathBuf>,
    files: &[RolloutFile],
    cache: &HashMap<PathBuf, CachedFile>,
    config: &CollectConfig,
    replay_plan: &ReplayPlan,
) {
    for thread_id in changed_thread_ids {
        reduced.threads.remove(thread_id);
    }
    reduced
        .dataset
        .calls
        .retain(|call| !changed_thread_ids.contains(&call.thread_id));
    reduced
        .dataset
        .rate_observations
        .retain(|observation| !changed_thread_ids.contains(&observation.thread_id));

    let selected_paths = files
        .iter()
        .map(|file| file.path.as_path())
        .collect::<HashSet<_>>();
    reduced.replay_warnings.retain(|path, _| {
        !changed_paths.contains(path)
            && selected_paths.contains(path.as_path())
            && cache
                .get(path)
                .and_then(|cached| cached.parsed.owner_thread_id.as_ref())
                .is_none_or(|thread_id| !changed_thread_ids.contains(thread_id))
    });
    reduced.ambiguous_token_resets.retain(|path, _| {
        !changed_paths.contains(path)
            && selected_paths.contains(path.as_path())
            && cache
                .get(path)
                .and_then(|cached| cached.parsed.owner_thread_id.as_ref())
                .is_none_or(|thread_id| !changed_thread_ids.contains(thread_id))
    });
    reduced.incomplete_counter_threads = replay_plan.incomplete_counter_threads.clone();
    reduced.replay_order_warnings = replay_plan.replay_order_warnings.clone();
    reduced.ambiguous_replay_orders = replay_plan.ambiguous_replay_orders.clone();
    reduced.replay_order_suppressed_warnings = replay_plan.suppressed_warnings;

    for file in files {
        let Some(parsed) = replay_plan.file_for_replay(&file.path, cache) else {
            continue;
        };
        let owner_changed = parsed
            .owner_thread_id
            .as_ref()
            .is_some_and(|thread_id| changed_thread_ids.contains(thread_id));
        if !changed_paths.contains(&file.path) && !owner_changed {
            continue;
        }
        replay_file_into_reduced(reduced, file, parsed, config, None);
    }
    rebuild_reduced_metadata(reduced, files, cache);
}

fn replay_file_into_reduced(
    reduced: &mut ReducedRollouts,
    file: &RolloutFile,
    parsed: &ParsedFile,
    config: &CollectConfig,
    as_of: Option<UtcTimestamp>,
) {
    let incomplete_counter_boundary = parsed
        .owner_thread_id
        .as_ref()
        .is_some_and(|thread_id| reduced.incomplete_counter_threads.contains(thread_id));
    let mut replay = RolloutDataset::default();
    replay_rollout_file(
        &file.path,
        parsed,
        config,
        &mut reduced.threads,
        &mut replay,
        as_of,
        incomplete_counter_boundary,
    );
    reduced.dataset.calls.extend(replay.calls);
    reduced
        .dataset
        .rate_observations
        .extend(replay.rate_observations);
    let retained_replay_warnings = reduced
        .replay_warnings
        .values()
        .map(Vec::len)
        .sum::<usize>();
    replay.warnings.truncate(
        ROLLOUT_MAX_WARNINGS
            .saturating_sub(1)
            .saturating_sub(retained_replay_warnings),
    );
    if !replay.warnings.is_empty() {
        reduced
            .replay_warnings
            .insert(file.path.clone(), replay.warnings);
    }
    if replay.stats.ambiguous_token_resets > 0 {
        reduced
            .ambiguous_token_resets
            .insert(file.path.clone(), replay.stats.ambiguous_token_resets);
    }
}

fn rebuild_reduced_metadata(
    reduced: &mut ReducedRollouts,
    files: &[RolloutFile],
    cache: &HashMap<PathBuf, CachedFile>,
) {
    reduced.dataset.stats = Default::default();
    reduced.dataset.warnings.clear();
    let total_replay_warnings = reduced
        .ambiguous_token_resets
        .values()
        .copied()
        .fold(0_usize, usize::saturating_add);
    let retained_replay_warnings = reduced
        .replay_warnings
        .values()
        .map(Vec::len)
        .fold(0_usize, usize::saturating_add);
    reduced.suppressed_warnings = reduced
        .replay_order_suppressed_warnings
        .saturating_add(total_replay_warnings.saturating_sub(retained_replay_warnings));
    for file in files {
        reduced.dataset.stats.scanned_files += 1;
        let Some(cached) = cache.get(&file.path) else {
            continue;
        };
        let parsed = &cached.parsed;
        reduced.dataset.stats.parsed_lines += parsed.parsed_lines;
        reduced.dataset.stats.skipped_lines += parsed.skipped_lines;
        reduced.dataset.stats.unreadable_files += parsed.unreadable_files;
        reduced.suppressed_warnings = reduced
            .suppressed_warnings
            .saturating_add(parsed.suppressed_warnings);
        append_bounded_rollout_warnings(
            &mut reduced.dataset.warnings,
            &mut reduced.suppressed_warnings,
            parsed.warnings.iter().cloned(),
        );
        if let Some(warnings) = reduced.replay_warnings.get(&file.path) {
            append_bounded_rollout_warnings(
                &mut reduced.dataset.warnings,
                &mut reduced.suppressed_warnings,
                warnings.iter().cloned(),
            );
        }
        if let Some(warnings) = reduced.replay_order_warnings.get(&file.path) {
            append_bounded_rollout_warnings(
                &mut reduced.dataset.warnings,
                &mut reduced.suppressed_warnings,
                warnings.iter().cloned(),
            );
        }
        reduced.dataset.stats.ambiguous_token_resets += reduced
            .ambiguous_token_resets
            .get(&file.path)
            .copied()
            .unwrap_or_default();
        reduced.dataset.stats.ambiguous_token_resets += reduced
            .ambiguous_replay_orders
            .get(&file.path)
            .copied()
            .unwrap_or_default();
    }
}

fn append_bounded_rollout_warnings(
    destination: &mut Vec<String>,
    suppressed: &mut usize,
    warnings: impl IntoIterator<Item = String>,
) {
    for warning in warnings {
        push_bounded_rollout_warning(destination, suppressed, warning);
    }
}

fn push_bounded_rollout_warning(
    destination: &mut Vec<String>,
    suppressed: &mut usize,
    warning: String,
) {
    let retained_limit = ROLLOUT_MAX_WARNINGS.saturating_sub(1);
    if destination.len() < retained_limit {
        destination.push(warning);
    } else {
        *suppressed = suppressed.saturating_add(1);
    }
}

impl ReplayPlan {
    fn file_for_replay<'a>(
        &'a self,
        path: &Path,
        cache: &'a HashMap<PathBuf, CachedFile>,
    ) -> Option<&'a ParsedFile> {
        if self.subsumed_archives.contains(path) {
            return None;
        }
        self.enriched_active
            .get(path)
            .or_else(|| cache.get(path).map(|file| &file.parsed))
            .map(Arc::as_ref)
    }

    // Merge before deciding replay order. Extra evidence belongs only to this
    // selection, never to the cached file or a later scan without the archive.
    fn merge_archive(
        &mut self,
        file: &RolloutFile,
        archived: &ParsedFile,
        files: &[RolloutFile],
        cache: &HashMap<PathBuf, CachedFile>,
        config: &CollectConfig,
        as_of: Option<UtcTimestamp>,
    ) -> bool {
        if !archived.complete
            || archived.owner_thread_id.is_none()
            || !file
                .path
                .starts_with(config.codex_home.join("archived_sessions"))
        {
            return false;
        }
        let root = config.codex_home.join("sessions");
        for candidate in files.iter().filter(|entry| entry.path.starts_with(&root)) {
            let path = &candidate.path;
            let Some(active) = self
                .enriched_active
                .get(path)
                .or_else(|| cache.get(path).map(|file| &file.parsed))
            else {
                continue;
            };
            if !active.complete
                || active.owner_thread_id != archived.owner_thread_id
                || replay_range(active, as_of).is_none()
            {
                continue;
            }
            let Some(merged) = active.with_archived_prefix(archived) else {
                continue;
            };
            if !Arc::ptr_eq(active, &merged) {
                self.enriched_active.insert(path.clone(), merged);
            }
            self.subsumed_archives.insert(file.path.clone());
            return true;
        }
        false
    }
}

fn materialize_dataset(
    reduced: &ReducedRollouts,
    mut discovery: RolloutDataset,
    discovery_suppressed_warnings: usize,
    config: &CollectConfig,
    now: UtcTimestamp,
    thread_titles: &HashMap<String, String>,
) -> RolloutDataset {
    discovery.stats.scanned_files = reduced.dataset.stats.scanned_files;
    discovery.stats.parsed_lines = reduced.dataset.stats.parsed_lines;
    discovery.stats.skipped_lines = reduced.dataset.stats.skipped_lines;
    discovery.stats.ambiguous_token_resets = reduced.dataset.stats.ambiguous_token_resets;
    discovery.stats.unreadable_files += reduced.dataset.stats.unreadable_files;
    let mut bounded_warnings = Vec::new();
    let mut suppressed_warnings = reduced
        .suppressed_warnings
        .saturating_add(discovery_suppressed_warnings);
    append_bounded_rollout_warnings(
        &mut bounded_warnings,
        &mut suppressed_warnings,
        std::mem::take(&mut discovery.warnings),
    );
    append_bounded_rollout_warnings(
        &mut bounded_warnings,
        &mut suppressed_warnings,
        reduced.dataset.warnings.iter().cloned(),
    );
    if suppressed_warnings > 0 {
        bounded_warnings.push(format!(
            "suppressed {suppressed_warnings} additional rollout warnings"
        ));
    }
    discovery.warnings = bounded_warnings;
    discovery.calls = reduced.dataset.calls.clone();
    discovery.rate_observations = reduced.dataset.rate_observations.clone();
    finish_dataset(config, now, &reduced.threads, thread_titles, &mut discovery);
    discovery
}

fn next_freshness_deadline(
    reduced: &ReducedRollouts,
    now: UtcTimestamp,
    active_grace: Duration,
) -> Option<UtcTimestamp> {
    let Ok(active_grace) = SignedDuration::from_std(active_grace) else {
        return None;
    };
    reduced
        .threads
        .values()
        .filter(|thread| !thread.active_turn_ids.is_empty())
        .filter_map(|thread| thread.updated_at?.checked_add_signed(active_grace))
        .filter(|deadline| *deadline >= now)
        .min()
}

fn next_as_of_evidence_boundary(
    files: &[RolloutFile],
    cache: &HashMap<PathBuf, CachedFile>,
    now: UtcTimestamp,
) -> Option<UtcTimestamp> {
    let mut next = None;
    let mut consider = |timestamp: UtcTimestamp| {
        if timestamp > now && next.is_none_or(|current| timestamp < current) {
            next = Some(timestamp);
        }
    };

    for parsed in files
        .iter()
        .filter_map(|file| cache.get(&file.path).map(|cached| &cached.parsed))
    {
        if let Some(timestamp) = parsed.activity_updated_at {
            consider(timestamp);
        }
        for timestamp in parsed.events.iter().filter_map(parsed_event_available_at) {
            consider(timestamp);
        }
    }
    next
}

fn crossed_local_coverage_bucket(last_materialized_at: UtcTimestamp, now: UtcTimestamp) -> bool {
    last_materialized_at
        .timestamp()
        .div_euclid(LOCAL_COVERAGE_BUCKET_SECONDS)
        != now.timestamp().div_euclid(LOCAL_COVERAGE_BUCKET_SECONDS)
}

fn discover_rollout_inventory(
    config: &CollectConfig,
    now: UtcTimestamp,
    key: &DiscoveryKey,
    refresh: &mut RolloutCacheRefresh,
) -> DiscoveryCache {
    let roots = [
        config.codex_home.join("sessions"),
        config.codex_home.join("archived_sessions"),
    ];
    let mut inventory = HashMap::new();
    let mut directories = HashMap::new();
    let mut root_fingerprints = Vec::with_capacity(roots.len());
    let mut warnings = Vec::new();
    let mut suppressed_warnings = 0_usize;
    let mut unreadable_files = 0_usize;
    let mut complete = true;
    let mut found_root = false;

    for root in &roots {
        match inspect_rollout_directory(root) {
            Ok(Some(fingerprint)) => {
                found_root = true;
                root_fingerprints.push((root.clone(), Some(fingerprint)));
            }
            Ok(None) => root_fingerprints.push((root.clone(), None)),
            Err(error) => {
                complete = false;
                unreadable_files += 1;
                push_bounded_rollout_warning(
                    &mut warnings,
                    &mut suppressed_warnings,
                    format!(
                        "could not inspect rollout directory {}: {error}",
                        root.display()
                    ),
                );
                root_fingerprints.push((root.clone(), None));
            }
        }
    }

    if !found_root {
        unreadable_files += 1;
        push_bounded_rollout_warning(
            &mut warnings,
            &mut suppressed_warnings,
            format!(
                "no Codex rollout directories found under {}",
                config.codex_home.display()
            ),
        );
    }

    for (root, fingerprint) in &root_fingerprints {
        if fingerprint.is_none() {
            continue;
        }

        for entry in WalkDir::new(root).follow_links(false) {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    complete = false;
                    unreadable_files += 1;
                    push_bounded_rollout_warning(
                        &mut warnings,
                        &mut suppressed_warnings,
                        format!(
                            "could not inspect rollout path under {}: {error}",
                            root.display()
                        ),
                    );
                    continue;
                }
            };

            if entry.file_type().is_dir() {
                // Windows directory entries can retain stale enumeration
                // metadata. Query fresh metadata here so an unchanged nested
                // directory does not make the inventory appear incomplete.
                // Preserve WalkDir's no-follow semantics if the entry changes
                // into a symlink between enumeration and this probe.
                match fs::symlink_metadata(entry.path()) {
                    Ok(metadata) => {
                        match FileFingerprint::from_path_and_metadata(entry.path(), &metadata) {
                            Ok(fingerprint) => {
                                refresh.discovery_probed_dirs += 1;
                                directories.insert(entry.path().to_owned(), fingerprint);
                            }
                            Err(error) => {
                                complete = false;
                                unreadable_files += 1;
                                push_bounded_rollout_warning(
                                    &mut warnings,
                                    &mut suppressed_warnings,
                                    format!(
                                        "could not fingerprint rollout directory {}: {error}",
                                        entry.path().display()
                                    ),
                                );
                            }
                        }
                    }
                    Err(error) => {
                        complete = false;
                        unreadable_files += 1;
                        push_bounded_rollout_warning(
                            &mut warnings,
                            &mut suppressed_warnings,
                            format!(
                                "could not fingerprint rollout directory {}: {error}",
                                entry.path().display()
                            ),
                        );
                    }
                }
                continue;
            }
            if !entry.file_type().is_file()
                || entry.path().extension().and_then(|value| value.to_str()) != Some("jsonl")
            {
                continue;
            }

            refresh.discovery_probed_files += 1;
            match inspect_rollout_file(entry.path()) {
                Ok(file) => {
                    inventory.insert(file.path.clone(), file);
                }
                Err(error) => {
                    complete = false;
                    unreadable_files += 1;
                    push_bounded_rollout_warning(
                        &mut warnings,
                        &mut suppressed_warnings,
                        format!("could not fingerprint {}: {error}", entry.path().display()),
                    );
                }
            }
        }
    }

    // A directory changing while it is walked can otherwise make a new file
    // invisible until the periodic full rescan. Mark this inventory incomplete
    // so the next refresh retries the complete walk.
    for (path, fingerprint) in &directories {
        refresh.discovery_probed_dirs += 1;
        if inspect_rollout_directory(path).ok().flatten().as_ref() != Some(fingerprint) {
            complete = false;
        }
    }

    let selected_paths = selected_rollout_inventory_paths(&inventory, config, now);
    let owner_index = build_discovery_owner_index(&inventory, selected_paths);
    DiscoveryCache {
        key: key.clone(),
        inventory,
        owner_index,
        directories,
        roots: root_fingerprints,
        warnings,
        suppressed_warnings,
        unreadable_files,
        complete,
        full_scan_at: Instant::now(),
        logical_now: now,
    }
}

fn selected_rollout_inventory_paths(
    inventory: &HashMap<PathBuf, RolloutFile>,
    config: &CollectConfig,
    now: UtcTimestamp,
) -> HashSet<PathBuf> {
    let lookback_days = config.lookback_days.max(0);
    let cutoff = SignedDuration::try_days(lookback_days)
        .and_then(|lookback| now.checked_sub_signed(lookback))
        .unwrap_or(UtcTimestamp::MIN);
    let mut files = inventory
        .values()
        .filter(|file| file.modified_at >= cutoff)
        .collect::<Vec<_>>();
    files.sort_by(|left, right| {
        right
            .modified_at
            .cmp(&left.modified_at)
            .then_with(|| left.path.cmp(&right.path))
    });
    files
        .into_iter()
        .take(config.max_files)
        .map(|file| file.path.clone())
        .collect()
}

fn build_discovery_owner_index(
    inventory: &HashMap<PathBuf, RolloutFile>,
    selected_paths: HashSet<PathBuf>,
) -> DiscoveryOwnerIndex {
    let mut index = DiscoveryOwnerIndex {
        selected_paths,
        ..DiscoveryOwnerIndex::default()
    };
    for file in inventory.values() {
        if index.selected_paths.contains(&file.path) {
            continue;
        }
        if let Some(thread_id) = rollout_filename_thread_id(&file.path) {
            index.omitted_filename_threads.insert(thread_id.to_owned());
            push_bounded_owner_candidate(
                &mut index.omitted_canonical_candidates,
                file.path.clone(),
            );
        } else {
            push_bounded_owner_candidate(
                &mut index.omitted_ambiguous_candidates,
                file.path.clone(),
            );
        }
    }
    index
}

fn push_bounded_owner_candidate(candidates: &mut Vec<PathBuf>, path: PathBuf) {
    if candidates.len() <= OWNER_PROBE_MAX_FILES_PER_SCAN {
        candidates.push(path);
    }
}

fn refresh_cached_discovery(
    cache: &mut DiscoveryCache,
    selected: &[SelectedFile],
    now: UtcTimestamp,
    refresh: &mut RolloutCacheRefresh,
) -> Result<(), ()> {
    for (path, expected) in &cache.roots {
        refresh.discovery_probed_dirs += 1;
        let current = inspect_rollout_directory(path).map_err(|_| ())?;
        if current.as_ref() != expected.as_ref() {
            return Err(());
        }
    }
    for (path, expected) in &cache.directories {
        refresh.discovery_probed_dirs += 1;
        let current = inspect_rollout_directory(path).map_err(|_| ())?;
        if current.as_ref() != Some(expected) {
            return Err(());
        }
    }
    refresh_selected_rollout_files(cache, selected, now, refresh)
}

fn refresh_selected_rollout_files(
    cache: &mut DiscoveryCache,
    selected: &[SelectedFile],
    now: UtcTimestamp,
    refresh: &mut RolloutCacheRefresh,
) -> Result<(), ()> {
    for selected in selected {
        refresh.discovery_probed_files += 1;
        let current = inspect_rollout_file(&selected.path).map_err(|_| ())?;
        cache.inventory.insert(current.path.clone(), current);
    }
    cache.logical_now = now;
    Ok(())
}

fn inspect_rollout_directory(path: &Path) -> std::io::Result<Option<FileFingerprint>> {
    let metadata = match path.metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_dir() {
        return Ok(None);
    }
    FileFingerprint::from_path_and_metadata(path, &metadata).map(Some)
}

fn select_rollout_files(
    cache: &DiscoveryCache,
    config: &CollectConfig,
    now: UtcTimestamp,
    dataset: &mut RolloutDataset,
    suppressed_warnings: &mut usize,
) -> Vec<RolloutFile> {
    let lookback_days = config.lookback_days.max(0);
    let cutoff = SignedDuration::try_days(lookback_days)
        .and_then(|lookback| now.checked_sub_signed(lookback))
        .unwrap_or(UtcTimestamp::MIN);
    dataset.stats.unreadable_files = cache.unreadable_files;
    dataset.warnings = cache.warnings.clone();
    *suppressed_warnings = cache.suppressed_warnings;
    let mut files = cache
        .inventory
        .values()
        .filter(|file| file.modified_at >= cutoff)
        .cloned()
        .collect::<Vec<_>>();
    dataset.stats.discovered_files = files.len();
    files.sort_by(|left, right| {
        right
            .modified_at
            .cmp(&left.modified_at)
            .then_with(|| left.path.cmp(&right.path))
    });
    dataset.stats.truncated_files = files.len().saturating_sub(config.max_files);
    files.truncate(config.max_files);
    files
}

struct StableParse {
    cached: CachedFile,
    stability_retries: usize,
    tail_parsed: bool,
    parsed_bytes: u64,
    tail_guard_validation_bytes: u64,
}

#[cfg(test)]
fn parse_stable_rollout_file(file: &RolloutFile, config: &CollectConfig) -> (CachedFile, usize) {
    let parsed = refresh_stable_rollout_file(file, config, None);
    (parsed.cached, parsed.stability_retries)
}

fn refresh_stable_rollout_file(
    file: &RolloutFile,
    config: &CollectConfig,
    previous: Option<CachedFile>,
) -> StableParse {
    let mut candidate = file.clone();
    let mut previous = previous;
    let mut parsed_bytes = 0_u64;
    let mut tail_guard_validation_bytes = 0_u64;
    for attempt in 0..2 {
        let (mut parsed, tail_parsed, bytes_read, guard_bytes) =
            parse_rollout_candidate(&candidate, config, previous.take());
        parsed_bytes = parsed_bytes.saturating_add(bytes_read);
        tail_guard_validation_bytes = tail_guard_validation_bytes.saturating_add(guard_bytes);
        let after = match inspect_rollout_file(&candidate.path) {
            Ok(after) => after,
            Err(error) => {
                parsed.complete = false;
                parsed.unreadable_files += 1;
                push_parsed_warning(
                    &mut parsed,
                    format!(
                        "could not inspect {} after reading: {error}",
                        candidate.path.display()
                    ),
                );
                return StableParse {
                    cached: CachedFile {
                        fingerprint: candidate.fingerprint,
                        parsed: Arc::new(parsed),
                    },
                    stability_retries: attempt,
                    tail_parsed: false,
                    parsed_bytes,
                    tail_guard_validation_bytes,
                };
            }
        };

        if after.fingerprint == candidate.fingerprint {
            if parsed.complete
                && let Err(error) =
                    update_tail_guard(&candidate.path, &mut parsed, after.fingerprint.len)
            {
                parsed.complete = false;
                parsed.unreadable_files += 1;
                push_parsed_warning(
                    &mut parsed,
                    format!(
                        "could not fingerprint parsed tail for {}: {error}",
                        candidate.path.display()
                    ),
                );
            }
            let final_fingerprint = inspect_rollout_file(&candidate.path)
                .map(|final_file| final_file.fingerprint)
                .unwrap_or_else(|_| after.fingerprint.clone());
            if final_fingerprint == after.fingerprint {
                return StableParse {
                    cached: CachedFile {
                        fingerprint: after.fingerprint,
                        parsed: Arc::new(parsed),
                    },
                    stability_retries: attempt,
                    tail_parsed,
                    parsed_bytes,
                    tail_guard_validation_bytes,
                };
            }
            if attempt == 0
                && let Ok(modified_at) = rollout_modified_at(final_fingerprint.modified)
            {
                candidate = RolloutFile {
                    path: candidate.path,
                    modified_at,
                    fingerprint: final_fingerprint,
                };
                continue;
            }
        }
        if attempt == 0 {
            candidate = after;
            continue;
        }

        parsed.complete = false;
        parsed.unreadable_files += 1;
        push_parsed_warning(
            &mut parsed,
            format!(
                "{} changed repeatedly while being read; the snapshot contains a stable parsed prefix",
                candidate.path.display()
            ),
        );
        return StableParse {
            cached: CachedFile {
                fingerprint: after.fingerprint,
                parsed: Arc::new(parsed),
            },
            stability_retries: attempt,
            tail_parsed: false,
            parsed_bytes,
            tail_guard_validation_bytes,
        };
    }
    unreachable!("stable rollout parsing attempts are bounded")
}

fn parse_rollout_candidate(
    file: &RolloutFile,
    config: &CollectConfig,
    previous: Option<CachedFile>,
) -> (ParsedFile, bool, u64, u64) {
    if let Some(previous) = previous {
        let previous_len = previous.fingerprint.len;
        if can_tail_parse(&previous, file) {
            let (parsed, guard_bytes) = parse_rollout_tail(file, config, previous);
            if let Some(parsed) = parsed {
                return (
                    parsed,
                    true,
                    file.fingerprint.len.saturating_sub(previous_len),
                    guard_bytes,
                );
            }
            return (
                parse_rollout_file(file, config),
                false,
                file.fingerprint.len,
                guard_bytes,
            );
        }
    }
    (
        parse_rollout_file(file, config),
        false,
        file.fingerprint.len,
        0,
    )
}

fn can_tail_parse(previous: &CachedFile, file: &RolloutFile) -> bool {
    previous.parsed.complete
        && previous.parsed.ends_with_newline
        && previous.fingerprint.len < file.fingerprint.len
        && previous.fingerprint.same_source_identity(&file.fingerprint)
        && (previous.fingerprint.len == 0 || previous.parsed.tail_guard.len > 0)
}

fn parse_rollout_tail(
    file: &RolloutFile,
    config: &CollectConfig,
    previous: CachedFile,
) -> (Option<ParsedFile>, u64) {
    let mut guard_bytes = 0_u64;
    let mut handle = match open_rollout_source_for_validation(&file.path) {
        Ok(handle) => handle,
        Err(_) => return (None, guard_bytes),
    };
    if !tail_guard_matches_counted(
        &mut handle,
        previous.fingerprint.len,
        previous.parsed.tail_guard,
        &mut guard_bytes,
    ) {
        return (None, guard_bytes);
    }
    if handle
        .seek(SeekFrom::Start(previous.fingerprint.len))
        .is_err()
    {
        return (None, guard_bytes);
    }
    // Failed validation discards the shared prefix without copying it. After
    // validation a shared ParsedFile only copies its metadata/chunk handles;
    // parsing appends through a bounded final-chunk COW, never a whole Vec COW.
    let mut parsed = Arc::unwrap_or_clone(previous.parsed);
    parsed.complete = false;
    (
        Some(parse_rollout_reader(
            file,
            config,
            parsed,
            BufReader::new(handle),
        )),
        guard_bytes,
    )
}

fn tail_guard_matches_counted(
    handle: &mut File,
    prefix_len: u64,
    expected: TailGuard,
    bytes_read: &mut u64,
) -> bool {
    let guard_len = usize::from(expected.len);
    if prefix_len == 0 {
        return guard_len == 0;
    }
    if guard_len == 0 || u64::from(expected.len) > prefix_len {
        return false;
    }
    if handle
        .seek(SeekFrom::Start(prefix_len - u64::from(expected.len)))
        .is_err()
    {
        return false;
    }
    let mut bytes = vec![0_u8; guard_len];
    if handle.read_exact(&mut bytes).is_err() {
        return false;
    }
    *bytes_read = (*bytes_read).saturating_add(guard_len as u64);
    stable_hash(&[&bytes]) == expected.hash
}

fn update_tail_guard(path: &Path, parsed: &mut ParsedFile, file_len: u64) -> std::io::Result<()> {
    if file_len == 0 {
        parsed.ends_with_newline = false;
        parsed.tail_guard = TailGuard::default();
        return Ok(());
    }
    let guard_len = usize::try_from(file_len.min(TAIL_GUARD_BYTES as u64)).unwrap_or(0);
    let mut handle = open_rollout_source_for_validation(path)?;
    handle.seek(SeekFrom::Start(file_len - guard_len as u64))?;
    let mut bytes = vec![0_u8; guard_len];
    handle.read_exact(&mut bytes)?;
    parsed.ends_with_newline = bytes.last() == Some(&b'\n');
    parsed.tail_guard = TailGuard {
        len: guard_len as u16,
        hash: stable_hash(&[&bytes]),
    };
    Ok(())
}

fn inspect_rollout_file(path: &Path) -> std::io::Result<RolloutFile> {
    let metadata = path.metadata()?;
    let fingerprint = FileFingerprint::from_path_and_metadata(path, &metadata)?;
    Ok(RolloutFile {
        path: path.to_owned(),
        modified_at: rollout_modified_at(fingerprint.modified)?,
        fingerprint,
    })
}

fn rollout_modified_at(modified: SystemTime) -> std::io::Result<UtcTimestamp> {
    UtcTimestamp::try_from(modified)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn parse_rollout_file(file: &RolloutFile, config: &CollectConfig) -> ParsedFile {
    let handle = match open_rollout_source_for_validation(&file.path) {
        Ok(handle) => handle,
        Err(error) => {
            let mut parsed = ParsedFile::default();
            parsed.unreadable_files += 1;
            parsed
                .warnings
                .push(format!("could not open {}: {error}", file.path.display()));
            return parsed;
        }
    };

    parse_rollout_reader(
        file,
        config,
        ParsedFile {
            replay_timestamps_complete: true,
            ..ParsedFile::default()
        },
        BufReader::new(handle),
    )
}

fn parse_rollout_reader<R: BufRead>(
    file: &RolloutFile,
    config: &CollectConfig,
    parsed: ParsedFile,
    reader: R,
) -> ParsedFile {
    parse_rollout_reader_with_limit(file, config, parsed, reader, ROLLOUT_MAX_LINE_BYTES)
}

fn parse_rollout_reader_with_limit<R: BufRead>(
    file: &RolloutFile,
    config: &CollectConfig,
    mut parsed: ParsedFile,
    mut reader: R,
    max_line_bytes: usize,
) -> ParsedFile {
    let mut owning_thread_id = parsed.owner_thread_id.clone();
    let mut owning_created_at = parsed.owning_created_at;
    let mut replaying_foreign_history = parsed.replaying_foreign_history;
    let mut inherit_foreign_thread_settings = parsed.inherit_foreign_thread_settings;
    let mut line = Vec::new();
    let mut read_failed = false;

    loop {
        let status = match read_bounded_line(&mut reader, &mut line, max_line_bytes) {
            Ok(BoundedLine::Eof) => break,
            Ok(status) => status,
            Err(error) => {
                let line_number = parsed.source_lines.saturating_add(1);
                parsed.skipped_lines = parsed.skipped_lines.saturating_add(1);
                parsed.unreadable_files = parsed.unreadable_files.saturating_add(1);
                push_parsed_warning(
                    &mut parsed,
                    format!(
                        "could not read {} line {line_number}: {error}",
                        file.path.display()
                    ),
                );
                read_failed = true;
                break;
            }
        };
        parsed.source_lines = parsed.source_lines.saturating_add(1);
        let line_number = parsed.source_lines;
        if status == BoundedLine::TooLong {
            parsed.skipped_lines = parsed.skipped_lines.saturating_add(1);
            request_timing::push_gap(&mut parsed.events, None);
            push_parsed_warning(
                &mut parsed,
                format!(
                    "ignored oversized JSON at {} line {line_number}; the {max_line_bytes}-byte line limit was exceeded",
                    file.path.display()
                ),
            );
            continue;
        }

        let record: Value = match serde_json::from_slice(&line) {
            Ok(Value::Object(record)) => Value::Object(record),
            Ok(_) => {
                parsed.skipped_lines = parsed.skipped_lines.saturating_add(1);
                request_timing::push_gap(&mut parsed.events, None);
                push_parsed_warning(
                    &mut parsed,
                    format!(
                        "ignored non-object JSON at {} line {line_number}",
                        file.path.display()
                    ),
                );
                continue;
            }
            Err(error) => {
                parsed.skipped_lines = parsed.skipped_lines.saturating_add(1);
                request_timing::push_gap(&mut parsed.events, None);
                push_parsed_warning(
                    &mut parsed,
                    format!(
                        "ignored malformed JSON at {} line {line_number}: {error}",
                        file.path.display()
                    ),
                );
                continue;
            }
        };
        parsed.parsed_lines += 1;

        let record_type = string_field(&record, &["type"]);
        let explicit_timestamp = value_at(&record, &["timestamp"]).and_then(parse_timestamp);
        let timestamp = explicit_timestamp.unwrap_or(file.modified_at);

        if record_type == Some("session_meta") {
            let Some(payload) = object_at(&record, &["payload"]) else {
                continue;
            };
            let Some(thread_id) = string_field_in(payload, &["id"]).map(str::to_owned) else {
                push_parsed_warning(
                    &mut parsed,
                    format!(
                        "session metadata without an id at {} line {line_number}",
                        file.path.display()
                    ),
                );
                continue;
            };
            let payload_timestamp = payload.get("timestamp").and_then(parse_timestamp);
            let session_timestamp = match (explicit_timestamp, payload_timestamp) {
                (Some(recorded_at), Some(effective_at)) => recorded_at.max(effective_at),
                (Some(timestamp), None) | (None, Some(timestamp)) => timestamp,
                (None, None) => file.modified_at,
            };

            match owning_thread_id.as_deref() {
                None => {
                    owning_created_at = payload
                        .get("timestamp")
                        .and_then(parse_timestamp)
                        .or(Some(timestamp));
                    owning_thread_id = Some(thread_id.clone());
                    parsed.owner_thread_id = Some(thread_id);
                    replaying_foreign_history = is_forked_session(payload);
                    inherit_foreign_thread_settings =
                        inherits_plain_thread_spawn_settings(payload, owning_thread_id.as_deref());
                    let stable_timestamp = explicit_timestamp
                        .or_else(|| payload.get("timestamp").and_then(parse_timestamp));
                    if let Some(stable_timestamp) = stable_timestamp {
                        set_min_timestamp(&mut parsed.replay_started_at, stable_timestamp);
                        set_max_timestamp(&mut parsed.replay_updated_at, stable_timestamp);
                    } else {
                        parsed.replay_timestamps_complete = false;
                    }
                    parsed.events.push(ParsedEvent::SessionMeta {
                        timestamp: session_timestamp,
                        payload: projected_payload(
                            payload,
                            &[
                                "cwd",
                                "source",
                                "thread_source",
                                "threadSource",
                                "originator",
                                "timestamp",
                                "parent_thread_id",
                                "parentThreadId",
                                "forked_from_id",
                                "forkedFromId",
                            ],
                        ),
                    });
                }
                Some(owner) if owner == thread_id => {
                    replaying_foreign_history = false;
                    let stable_timestamp = explicit_timestamp
                        .or_else(|| payload.get("timestamp").and_then(parse_timestamp));
                    if let Some(stable_timestamp) = stable_timestamp {
                        set_min_timestamp(&mut parsed.replay_started_at, stable_timestamp);
                        set_max_timestamp(&mut parsed.replay_updated_at, stable_timestamp);
                    } else {
                        parsed.replay_timestamps_complete = false;
                    }
                    parsed.events.push(ParsedEvent::SessionMeta {
                        timestamp: session_timestamp,
                        payload: projected_payload(
                            payload,
                            &[
                                "cwd",
                                "source",
                                "thread_source",
                                "threadSource",
                                "originator",
                                "timestamp",
                                "parent_thread_id",
                                "parentThreadId",
                                "forked_from_id",
                                "forkedFromId",
                            ],
                        ),
                    });
                }
                Some(_) => {
                    // Forked/subagent rollouts can embed a complete parent
                    // history after their own metadata. It is context, not
                    // activity owned by this file's thread.
                    replaying_foreign_history = true;
                    request_timing::push_gap(&mut parsed.events, None);
                }
            }
            continue;
        }

        let Some(thread_id) = owning_thread_id.as_deref() else {
            // Valid unknown/prelude records are tolerated. A standard rollout
            // always starts with session_meta, so there is no safe attribution.
            continue;
        };

        let payload = object_at(&record, &["payload"]);
        let foreign_owner = matches!(
            record_type,
            Some("event_msg" | "turn_context" | "response_item" | "token_usage_record")
        ) && payload
            .is_some_and(|payload| record_has_foreign_thread(payload, thread_id));
        // A native request can be the first record produced by a fork. Use
        // the same payload owner for both the boundary and the request itself.
        if record_type == Some("token_usage_record")
            && (foreign_owner
                || payload.and_then(|fields| string_field_in(fields, &["thread_id", "threadId"]))
                    != Some(thread_id))
        {
            continue;
        }
        if replaying_foreign_history && record_type != Some("token_usage_record") {
            if !foreign_owner
                && starts_owning_segment(record_type, payload, thread_id, owning_created_at)
            {
                replaying_foreign_history = false;
            } else {
                // The child counter normally continues from the embedded
                // parent's cumulative total. Retain only that baseline so the
                // first child call is an exact delta; do not emit parent calls,
                // turns, titles, or rate observations.
                if record_type == Some("event_msg")
                    && let Some(payload) = object_at(&record, &["payload"])
                {
                    if string_field_in(payload, &["type"]) == Some("token_count")
                        && let Some(total_usage) = total_token_usage(payload)
                        && retain_latest_foreign_baseline(
                            &mut parsed.events,
                            timestamp,
                            total_usage,
                        )
                    {
                        parsed.foreign_baseline_events += 1;
                    } else if inherit_foreign_thread_settings
                        && string_field_in(payload, &["type"]) == Some("thread_settings_applied")
                    {
                        let (model, service_tier) = inherited_thread_settings_snapshot(payload);
                        retain_latest_foreign_thread_settings(
                            &mut parsed.events,
                            timestamp,
                            model,
                            service_tier,
                        );
                    }
                }
                continue;
            }
        }
        if foreign_owner {
            continue;
        }
        if let Some(explicit_timestamp) = explicit_timestamp {
            set_min_timestamp(&mut parsed.replay_started_at, explicit_timestamp);
            set_max_timestamp(&mut parsed.replay_updated_at, explicit_timestamp);
        } else if matches!(
            record_type,
            Some("turn_context" | "event_msg" | "response_item")
        ) {
            parsed.replay_timestamps_complete = false;
        }
        set_max_timestamp(&mut parsed.activity_updated_at, timestamp);
        let event_count_before = parsed.events.len();

        match record_type {
            Some(
                "inter_agent_communication" | "inter_agent_communication_metadata" | "compacted",
            ) => {
                // Delivery and compaction can invalidate an earlier request anchor.
                request_timing::push_gap(&mut parsed.events, explicit_timestamp);
            }
            Some("token_usage_record") => {
                let Some(payload) = payload else {
                    continue;
                };
                if let Some(request) = native_request(payload) {
                    // A malformed request cannot end the inherited segment.
                    // Its following unscoped messages may still be the parent's.
                    replaying_foreign_history = false;
                    parsed
                        .events
                        .push(ParsedEvent::RequestUsage(Box::new(RequestUsageEvent {
                            timestamp,
                            has_explicit_timestamp: explicit_timestamp.is_some(),
                            turn_id: request.turn_id.to_owned(),
                            response_id: request.response_id.to_owned(),
                            usage: request.usage,
                            turn_usage: request.turn_usage,
                        })));
                } else {
                    parsed.skipped_lines += 1;
                    request_timing::push_gap(&mut parsed.events, explicit_timestamp);
                    push_parsed_warning(
                        &mut parsed,
                        format!(
                            "invalid native request usage at {} line {line_number}",
                            file.path.display()
                        ),
                    );
                }
            }
            Some("turn_context") => {
                if let Some(payload) = object_at(&record, &["payload"]) {
                    parsed.events.push(ParsedEvent::TurnContext {
                        timestamp,
                        has_explicit_timestamp: explicit_timestamp.is_some(),
                        payload: projected_payload(
                            payload,
                            &[
                                "turn_id",
                                "turnId",
                                "model",
                                "effort",
                                "reasoning_effort",
                                "reasoningEffort",
                            ],
                        ),
                    });
                }
            }
            Some("event_msg") => {
                if let Some(payload) = object_at(&record, &["payload"]) {
                    if string_field_in(payload, &["type"]) == Some("user_message") {
                        parsed.events.push(ParsedEvent::RequestTiming {
                            timestamp: explicit_timestamp,
                            turn_id: nonempty_string_field_in(payload, &["turn_id", "turnId"])
                                .map(str::to_owned),
                            kind: TimingEvidenceKind::UserInput(UserInputSource::EventMessage),
                        });
                        if !config.redact_content
                            && let Some(title) = payload
                                .get("message")
                                .and_then(Value::as_str)
                                .and_then(user_authored_input_text)
                                .and_then(title_preview)
                        {
                            parsed.events.push(ParsedEvent::UserMessage {
                                timestamp,
                                preview: title,
                                turn_id: string_field_in(payload, &["turn_id", "turnId"])
                                    .map(str::to_owned),
                                source: UserMessageSource::EventMessage,
                            });
                        }
                    } else if string_field_in(payload, &["type"]) == Some("thread_settings_applied")
                    {
                        let service_tier = payload
                            .get("thread_settings")
                            .or_else(|| payload.get("threadSettings"))
                            .and_then(Value::as_object)
                            .and_then(|settings| {
                                normalized_service_tier(settings, inherit_foreign_thread_settings)
                            });
                        parsed.events.push(ParsedEvent::ThreadSettingsApplied {
                            timestamp,
                            service_tier,
                        });
                    } else if let Some((call_id, child_thread_id, kind)) =
                        subagent_activity(payload)
                    {
                        let occurred_at = payload
                            .get("occurred_at_ms")
                            .or_else(|| payload.get("occurredAtMs"))
                            .and_then(parse_timestamp)
                            .or(explicit_timestamp);
                        parsed.events.push(ParsedEvent::AgentActivity {
                            recorded_at: explicit_timestamp,
                            occurred_at,
                            call_id,
                            child_thread_id,
                            kind,
                        });
                    } else {
                        cache_event_message(
                            &mut parsed.events,
                            payload,
                            timestamp,
                            explicit_timestamp,
                            line_number,
                        );
                    }
                }
            }
            Some("response_item") => {
                if let Some(payload) = object_at(&record, &["payload"]) {
                    if let Some(event) = request_timing::response_item(payload, explicit_timestamp)
                    {
                        parsed.events.push(event);
                    }
                    if let Some((call_id, parent_turn_id, kind)) = response_item_agent_call(payload)
                    {
                        parsed.events.push(ParsedEvent::AgentCall {
                            requested_at: explicit_timestamp,
                            call_id,
                            parent_turn_id,
                            kind,
                        });
                    }
                    if !config.redact_content
                        && let Some((preview, turn_id)) = response_item_user_message(payload)
                    {
                        parsed.events.push(ParsedEvent::UserMessage {
                            timestamp,
                            preview,
                            turn_id,
                            source: UserMessageSource::ResponseItem,
                        });
                    }
                }
            }
            _ => {}
        }
        let timing_only_without_timestamp = parsed.events.len() == event_count_before + 1
            && parsed
                .events
                .iter()
                .next_back()
                .is_some_and(is_undated_request_timing);
        if parsed.events.len() == event_count_before || timing_only_without_timestamp {
            parsed.events.push(ParsedEvent::Activity { timestamp });
        }
    }
    parsed.owning_created_at = owning_created_at;
    parsed.replaying_foreign_history = replaying_foreign_history;
    parsed.inherit_foreign_thread_settings = inherit_foreign_thread_settings;
    parsed.complete = !read_failed;
    parsed
}

fn push_parsed_warning(parsed: &mut ParsedFile, warning: String) {
    if parsed.warnings.len() < ROLLOUT_MAX_WARNINGS_PER_FILE {
        parsed.warnings.push(warning);
    } else {
        parsed.suppressed_warnings = parsed.suppressed_warnings.saturating_add(1);
    }
}

fn retain_latest_foreign_baseline(
    events: &mut ParsedEvents,
    timestamp: UtcTimestamp,
    total_usage: TokenUsage,
) -> bool {
    // Locate without mutable iteration: inspecting an immutable shared prefix
    // must not copy all chunks traversed before the baseline is found.
    let mut baseline_index = None;
    for (index, event) in events.iter().enumerate().rev() {
        match event {
            ParsedEvent::ForeignCounterBaseline { .. } => {
                baseline_index = Some(index);
                break;
            }
            ParsedEvent::ForeignThreadSettingsBaseline { .. } | ParsedEvent::SessionMeta { .. } => {
            }
            _ => break,
        }
    }
    if let Some(index) = baseline_index {
        let ParsedEvent::ForeignCounterBaseline {
            timestamp: previous_timestamp,
            total_usage: previous,
        } = events.get_mut(index).expect("the located baseline exists")
        else {
            unreachable!("the located event is a foreign baseline")
        };
        *previous_timestamp = timestamp;
        *previous = total_usage;
        return false;
    }
    events.push(ParsedEvent::ForeignCounterBaseline {
        timestamp,
        total_usage,
    });
    true
}

fn retain_latest_foreign_thread_settings(
    events: &mut ParsedEvents,
    timestamp: UtcTimestamp,
    model: Option<String>,
    service_tier: Option<String>,
) {
    events.push(ParsedEvent::ForeignThreadSettingsBaseline {
        timestamp,
        model,
        service_tier,
    });
}

fn cache_event_message(
    events: &mut ParsedEvents,
    payload: &Map<String, Value>,
    timestamp: UtcTimestamp,
    explicit_timestamp: Option<UtcTimestamp>,
    line_number: usize,
) {
    let turn_id = || string_field_in(payload, &["turn_id", "turnId"]).map(str::to_owned);
    match string_field_in(payload, &["type"]) {
        Some("task_started") => {
            let Some(turn_id) = turn_id() else {
                return;
            };
            events.push(ParsedEvent::TaskStarted {
                timestamp,
                causality: parse_turn_causality(payload, &turn_id).map(Box::new),
                turn_id,
                started_at: payload
                    .get("started_at")
                    .or_else(|| payload.get("startedAt"))
                    .and_then(parse_timestamp),
            });
        }
        Some("task_complete") => {
            let Some(turn_id) = turn_id() else {
                return;
            };
            events.push(ParsedEvent::TaskComplete {
                timestamp,
                turn_id,
                completed_at: payload
                    .get("completed_at")
                    .or_else(|| payload.get("completedAt"))
                    .and_then(parse_timestamp),
                duration_ms: u64_field_in(payload, &["duration_ms", "durationMs"]),
            });
        }
        Some("turn_aborted") => {
            let Some(turn_id) = turn_id() else {
                return;
            };
            let reason = string_field_in(payload, &["reason"]).unwrap_or_default();
            events.push(ParsedEvent::TurnAborted {
                timestamp,
                turn_id,
                completed_at: payload
                    .get("completed_at")
                    .or_else(|| payload.get("completedAt"))
                    .and_then(parse_timestamp),
                duration_ms: u64_field_in(payload, &["duration_ms", "durationMs"]),
                failed: reason.contains("fail") || reason.contains("error"),
            });
        }
        Some("stream_error" | "error" | "context_compacted") => {
            request_timing::push_gap(events, explicit_timestamp);
        }
        Some("item_completed") => {
            if let Some(event) = request_timing::completed_item(payload, explicit_timestamp) {
                events.push(event);
            }
        }
        Some("token_count") => {
            let total_usage = total_token_usage(payload);
            let last_usage = last_token_usage(payload);
            let rate_limits = payload
                .get("rate_limits")
                .or_else(|| payload.get("rateLimits"))
                .and_then(Value::as_object)
                .and_then(parse_cached_rate_limits)
                .map(Box::new);
            if total_usage.is_some() || last_usage.is_some() || rate_limits.is_some() {
                events.push(ParsedEvent::TokenCount(Box::new(TokenCountEvent {
                    timestamp,
                    has_explicit_timestamp: explicit_timestamp.is_some(),
                    line_number,
                    turn_id: nonempty_string_field_in(payload, &["turn_id", "turnId"])
                        .map(Box::from),
                    total_usage,
                    last_usage,
                    rate_limits,
                })));
            }
        }
        _ => {}
    }
}

fn parse_turn_causality(
    payload: &Map<String, Value>,
    turn_id: &str,
) -> Option<TurnCausalityEvidence> {
    let envelope_root = nonempty_string_field_in(payload, &["root_turn_id", "rootTurnId"]);
    let Some(attribution) = payload
        .get("turn_attribution")
        .or_else(|| payload.get("turnAttribution"))
        .filter(|value| !value.is_null())
    else {
        return envelope_root.map(|root| TurnCausalityEvidence::RootOnly(root.to_owned()));
    };
    let Some(attribution) = attribution.as_object() else {
        return Some(TurnCausalityEvidence::Conflicting);
    };
    if nonempty_string_field_in(attribution, &["turn_id", "turnId"]) != Some(turn_id) {
        return Some(TurnCausalityEvidence::Conflicting);
    }
    let parent = nonempty_string_field_in(attribution, &["parent_turn_id", "parentTurnId"]);
    let root = nonempty_string_field_in(attribution, &["root_turn_id", "rootTurnId"]);
    if parent == Some(turn_id)
        || root
            .zip(envelope_root)
            .is_some_and(|(inner, outer)| inner != outer)
    {
        return Some(TurnCausalityEvidence::Conflicting);
    }
    let root = root.or(envelope_root);
    if parent.is_some() && root == Some(turn_id) {
        return Some(TurnCausalityEvidence::Conflicting);
    }
    Some(TurnCausalityEvidence::Observed(TurnCausality {
        parent_turn_id: parent.map(str::to_owned),
        root_turn_id: root.map(str::to_owned),
    }))
}

fn response_item_agent_call(
    payload: &Map<String, Value>,
) -> Option<(String, String, AgentInteractionKind)> {
    if string_field_in(payload, &["type"]) != Some("function_call") {
        return None;
    }
    let kind = match nonempty_string_field_in(payload, &["name"])? {
        "spawn_agent" => AgentInteractionKind::SpawnStarted,
        "followup_task" | "send_message" => AgentInteractionKind::Interacted,
        _ => return None,
    };
    let call_id = nonempty_string_field_in(payload, &["call_id", "callId"])?;
    let metadata = payload
        .get("internal_chat_message_metadata_passthrough")
        .or_else(|| payload.get("internalChatMessageMetadataPassthrough"))?
        .as_object()?;
    let parent_turn_id = nonempty_string_field_in(metadata, &["turn_id", "turnId"])?;
    Some((call_id.to_owned(), parent_turn_id.to_owned(), kind))
}

fn subagent_activity(
    payload: &Map<String, Value>,
) -> Option<(String, String, AgentInteractionKind)> {
    if string_field_in(payload, &["type"]) != Some("sub_agent_activity") {
        return None;
    }
    let kind = match nonempty_string_field_in(payload, &["kind"])? {
        "started" => AgentInteractionKind::SpawnStarted,
        "interacted" => AgentInteractionKind::Interacted,
        _ => return None,
    };
    let call_id = nonempty_string_field_in(payload, &["event_id", "eventId"])?;
    let child_thread_id = nonempty_string_field_in(payload, &["agent_thread_id", "agentThreadId"])?;
    Some((call_id.to_owned(), child_thread_id.to_owned(), kind))
}

fn response_item_user_message(payload: &Map<String, Value>) -> Option<(String, Option<String>)> {
    if string_field_in(payload, &["type"]) != Some("message")
        || string_field_in(payload, &["role"]) != Some("user")
    {
        return None;
    }

    let message = payload
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(Value::as_object)
        .filter(|item| string_field_in(item, &["type"]) == Some("input_text"))
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .filter_map(user_authored_input_text)
        .collect::<Vec<_>>()
        .join(" ");
    let preview = title_preview(&message)?;
    let turn_id = string_field_in(payload, &["turn_id", "turnId"])
        .or_else(|| {
            payload
                .get("internal_chat_message_metadata_passthrough")
                .or_else(|| payload.get("internalChatMessageMetadataPassthrough"))
                .and_then(Value::as_object)
                .and_then(|metadata| string_field_in(metadata, &["turn_id", "turnId"]))
        })
        .map(str::to_owned);
    Some((preview, turn_id))
}

fn user_authored_input_text(value: &str) -> Option<&str> {
    let value = value.trim();
    if value.is_empty() || is_synthetic_user_context(value) {
        return None;
    }

    const REQUEST_MARKERS: [&str; 4] = [
        "## My request:",
        "# My request:",
        "## My request for Codex:",
        "# My request for Codex:",
    ];
    let request = REQUEST_MARKERS
        .into_iter()
        .filter_map(|marker| value.rfind(marker).map(|index| (index, marker)))
        .max_by_key(|(index, _)| *index)
        .map(|(index, marker)| value[index + marker.len()..].trim())
        .filter(|request| !request.is_empty());
    request.or(Some(value))
}

fn is_synthetic_user_context(value: &str) -> bool {
    value.starts_with("# AGENTS.md instructions for ")
        || value.starts_with("<environment_context>")
        || value.starts_with("<codex_internal_context")
        || value.starts_with("<turn_aborted>")
        || value.starts_with("<recommended_plugins>")
}

fn is_forked_session(payload: &Map<String, Value>) -> bool {
    [
        "parent_thread_id",
        "parentThreadId",
        "forked_from_id",
        "forkedFromId",
    ]
    .into_iter()
    .filter_map(|field| payload.get(field).and_then(Value::as_str))
    .any(|parent| !parent.trim().is_empty())
        || is_subagent_session(payload)
}

fn inherits_plain_thread_spawn_settings(
    payload: &Map<String, Value>,
    owner_thread_id: Option<&str>,
) -> bool {
    // Current plain ThreadSpawn children start from the parent's effective turn
    // configuration. Keep this deliberately version/provenance gated: older
    // metadata and role-customized agents do not prove the same inheritance.
    if nested_subagent_parent_thread_id(payload, owner_thread_id).is_none() {
        return false;
    }
    let Some(thread_spawn) = payload
        .get("source")
        .and_then(Value::as_object)
        .and_then(|source| source.get("subagent").or_else(|| source.get("subAgent")))
        .and_then(Value::as_object)
        .and_then(|subagent| {
            subagent
                .get("thread_spawn")
                .or_else(|| subagent.get("threadSpawn"))
        })
        .and_then(Value::as_object)
    else {
        return false;
    };

    thread_spawn
        .get("agent_role")
        .or_else(|| thread_spawn.get("agentRole"))
        .is_some_and(Value::is_null)
}

fn inherited_thread_settings_snapshot(
    payload: &Map<String, Value>,
) -> (Option<String>, Option<String>) {
    let Some(settings) = payload
        .get("thread_settings")
        .or_else(|| payload.get("threadSettings"))
        .and_then(Value::as_object)
    else {
        return (None, None);
    };
    let model = string_field_in(settings, &["model"])
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned);
    (model, normalized_service_tier(settings, true))
}

fn normalized_service_tier(
    settings: &Map<String, Value>,
    implicit_default_is_proven: bool,
) -> Option<String> {
    match settings
        .get("service_tier")
        .or_else(|| settings.get("serviceTier"))
    {
        // Only a provenance-gated plain ThreadSpawn proves that absent/null is
        // the inherited implicit API default. Other records remain unknown.
        None | Some(Value::Null) if implicit_default_is_proven => Some("default".to_owned()),
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.trim().to_owned()),
        _ => None,
    }
}

fn session_parent_thread_id<'a>(
    payload: &'a Map<String, Value>,
    owner_thread_id: Option<&str>,
) -> Option<(&'a str, ParentThreadRank)> {
    if !is_subagent_session(payload) {
        return None;
    }

    nested_subagent_parent_thread_id(payload, owner_thread_id)
        .map(|parent| (parent, ParentThreadRank::Nested))
        .or_else(|| {
            valid_parent_thread_id_in(
                payload,
                &["parent_thread_id", "parentThreadId"],
                owner_thread_id,
            )
            .map(|parent| (parent, ParentThreadRank::Direct))
        })
        .or_else(|| {
            valid_parent_thread_id_in(
                payload,
                &["forked_from_id", "forkedFromId"],
                owner_thread_id,
            )
            .map(|parent| (parent, ParentThreadRank::Fork))
        })
}

fn is_subagent_session(payload: &Map<String, Value>) -> bool {
    string_field_in(payload, &["thread_source", "threadSource"])
        .is_some_and(|source| source.eq_ignore_ascii_case("subagent"))
        || payload
            .get("source")
            .and_then(Value::as_object)
            .is_some_and(|source| {
                source.contains_key("subagent") || source.contains_key("subAgent")
            })
}

fn nested_subagent_parent_thread_id<'a>(
    payload: &'a Map<String, Value>,
    owner_thread_id: Option<&str>,
) -> Option<&'a str> {
    let source = payload.get("source")?.as_object()?;
    let subagent = source
        .get("subagent")
        .or_else(|| source.get("subAgent"))?
        .as_object()?;
    let thread_spawn = subagent
        .get("thread_spawn")
        .or_else(|| subagent.get("threadSpawn"))?
        .as_object()?;
    valid_parent_thread_id_in(
        thread_spawn,
        &["parent_thread_id", "parentThreadId"],
        owner_thread_id,
    )
}

fn valid_parent_thread_id_in<'a>(
    value: &'a Map<String, Value>,
    fields: &[&str],
    owner_thread_id: Option<&str>,
) -> Option<&'a str> {
    fields.iter().find_map(|field| {
        valid_parent_thread_id(value.get(*field).and_then(Value::as_str), owner_thread_id)
    })
}

fn valid_parent_thread_id<'a>(
    candidate: Option<&'a str>,
    owner_thread_id: Option<&str>,
) -> Option<&'a str> {
    candidate
        .map(str::trim)
        .filter(|candidate| !candidate.is_empty())
        .filter(|candidate| owner_thread_id != Some(*candidate))
}

fn projected_payload(payload: &Map<String, Value>, fields: &[&str]) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|field| {
            payload
                .get(*field)
                .cloned()
                .map(|value| ((*field).to_owned(), value))
        })
        .collect()
}

fn replay_rollout_file(
    path: &Path,
    parsed: &ParsedFile,
    config: &CollectConfig,
    threads: &mut HashMap<String, ThreadBuilder>,
    dataset: &mut RolloutDataset,
    as_of: Option<UtcTimestamp>,
    incomplete_counter_boundary: bool,
) {
    let Some(thread_id) = parsed.owner_thread_id.as_deref() else {
        return;
    };
    let event_is_visible = |event: &ParsedEvent| {
        as_of.is_none_or(|as_of| {
            parsed_event_available_at(event).is_none_or(|available_at| available_at <= as_of)
        })
    };
    if !parsed
        .events
        .iter()
        .any(|event| !is_undated_request_timing(event) && event_is_visible(event))
    {
        return;
    }
    let archived_file = path.starts_with(config.codex_home.join("archived_sessions"));
    let thread = threads
        .entry(thread_id.to_owned())
        .or_insert_with(|| ThreadBuilder {
            thread_id: thread_id.to_owned(),
            incomplete_counter_boundary,
            ..ThreadBuilder::default()
        });
    let visible_session_metadata = parsed
        .events
        .iter()
        .any(|event| matches!(event, ParsedEvent::SessionMeta { .. }) && event_is_visible(event));
    if as_of.is_none() || visible_session_metadata {
        if archived_file {
            thread.seen_archived_file = true;
        } else {
            thread.seen_active_file = true;
        }
    }

    let covered_prefixes = covered_request_prefixes(&parsed.events, as_of);
    let mut pending_mirror = PendingMirror::default();
    let mut timing = RequestTiming::default();
    let mut events = parsed.events.iter().enumerate();
    while let Some((event_index, event)) = events.next() {
        if !event_is_visible(event) {
            pending_mirror = PendingMirror::default();
            timing.reset_turns();
            if matches!(event, ParsedEvent::ForeignCounterBaseline { .. })
                || matches!(event, ParsedEvent::TokenCount(counter) if counter.total_usage.is_some())
            {
                // A later wall-clock timestamp can appear earlier in append
                // order when the system clock is corrected. Do not use that
                // hidden sample as a cumulative baseline, but also do not
                // bridge a visible delta across the unknown counter segment.
                thread.previous_cumulative = None;
                thread.incomplete_counter_boundary = true;
            }
            continue;
        }
        if as_of.is_some()
            && let Some(activity_at) = parsed_event_available_at(event)
        {
            set_max_timestamp(&mut thread.updated_at, activity_at);
        }
        match event {
            ParsedEvent::RequestUsage(request) => {
                let RequestUsageEvent {
                    timestamp,
                    has_explicit_timestamp,
                    turn_id,
                    response_id,
                    usage,
                    ..
                } = request.as_ref();
                let turn = ensure_turn(thread, turn_id);
                // During replay this is the visible turn prefix, including
                // legacy calls. Final totals are rebuilt from deduplicated calls.
                let duplicate = timing.has_seen_response(response_id);
                if !duplicate {
                    turn.token_usage.add_assign(*usage);
                }
                let model = turn.model.clone();
                let service_tier = turn.service_tier.clone();
                let usage_event_id = native_usage_event_id(thread_id, response_id);
                if let Some(window) = timing.native(
                    turn_id,
                    response_id,
                    *usage,
                    has_explicit_timestamp.then_some(*timestamp),
                ) {
                    request_timing::insert_evidence(
                        &mut thread.request_timing,
                        usage_event_id.clone(),
                        RequestTimingEvidence::Window(window),
                    );
                }
                dataset.calls.push(UsageCall {
                    timestamp: *timestamp,
                    thread_id: thread_id.to_owned(),
                    turn_id: Some(turn_id.clone()),
                    usage_event_id: Some(usage_event_id),
                    usage_event_identity_exact: true,
                    model,
                    service_tier,
                    tokens: *usage,
                    request_usage_exact: usage.unclassified() == 0,
                });
                // Retain every copy for conflict detection, but a response
                // already counted cannot become pending again after its mirror.
                if duplicate {
                    continue;
                }
            }
            ParsedEvent::SessionMeta { timestamp, payload } => {
                timing.reset_turns();
                apply_session_meta(thread, payload, *timestamp);
            }
            ParsedEvent::ForeignCounterBaseline { total_usage, .. } => {
                timing.reset_turns();
                thread.previous_cumulative = Some(*total_usage);
                thread.incomplete_counter_boundary = false;
            }
            ParsedEvent::ForeignThreadSettingsBaseline {
                model,
                service_tier,
                ..
            } => {
                thread.inherited_thread_settings = model
                    .as_ref()
                    .zip(service_tier.as_ref())
                    .map(|(model, service_tier)| (model.clone(), service_tier.clone()));
            }
            ParsedEvent::UserMessage {
                preview,
                turn_id,
                source,
                ..
            } => {
                apply_user_message(thread, preview, turn_id.as_deref(), *source);
            }
            ParsedEvent::AgentCall {
                requested_at,
                call_id,
                parent_turn_id,
                kind,
            } => thread.agent_calls.push(AgentCallEvidence {
                requested_at: *requested_at,
                call_id: call_id.clone(),
                parent_turn_id: parent_turn_id.clone(),
                kind: *kind,
            }),
            ParsedEvent::AgentActivity {
                occurred_at,
                call_id,
                child_thread_id,
                kind,
                ..
            } => thread.agent_activities.push(AgentActivityEvidence {
                occurred_at: *occurred_at,
                call_id: call_id.clone(),
                child_thread_id: child_thread_id.clone(),
                kind: *kind,
            }),
            ParsedEvent::ThreadSettingsApplied { service_tier, .. } => {
                apply_thread_settings(thread, service_tier.clone());
            }
            ParsedEvent::Activity { .. } => {}
            ParsedEvent::RequestTiming {
                timestamp,
                turn_id,
                kind,
            } => {
                // A legacy user-message duplicate can follow an outer response
                // after a nested turn starts. Its owner is then ambiguous.
                if turn_id.is_some()
                    || !matches!(kind, TimingEvidenceKind::UserInput(_))
                    || thread.active_turn_ids.len() <= 1
                {
                    timing.observe(turn_id.as_deref(), *kind, *timestamp);
                }
            }
            ParsedEvent::TurnContext {
                timestamp,
                has_explicit_timestamp,
                payload,
            } => {
                timing.context(
                    nonempty_string_field_in(payload, &["turn_id", "turnId"]),
                    has_explicit_timestamp.then_some(*timestamp),
                );
                apply_turn_context(thread, payload, *timestamp);
            }
            ParsedEvent::TaskStarted {
                timestamp,
                turn_id,
                started_at,
                causality,
            } => {
                timing.start_turn(turn_id);
                activate_turn(thread, turn_id, started_at.unwrap_or(*timestamp));
                if let Some(causality) = causality {
                    ensure_turn(thread, turn_id)
                        .causality
                        .observe(turn_id, causality);
                }
            }
            ParsedEvent::TaskComplete {
                timestamp,
                turn_id,
                completed_at,
                duration_ms,
            } => {
                finish_turn(
                    thread,
                    turn_id,
                    completed_at.unwrap_or(*timestamp),
                    *duration_ms,
                    TurnStatus::Completed,
                );
                timing.finish_turn(turn_id, thread.active_turn_ids.last().map(String::as_str));
            }
            ParsedEvent::TurnAborted {
                timestamp,
                turn_id,
                completed_at,
                duration_ms,
                failed,
            } => {
                finish_turn(
                    thread,
                    turn_id,
                    completed_at.unwrap_or(*timestamp),
                    *duration_ms,
                    if *failed {
                        TurnStatus::Failed
                    } else {
                        TurnStatus::Interrupted
                    },
                );
                timing.finish_turn(turn_id, thread.active_turn_ids.last().map(String::as_str));
            }
            ParsedEvent::TokenCount(counter) => {
                let TokenCountEvent {
                    timestamp,
                    has_explicit_timestamp,
                    line_number,
                    turn_id,
                    total_usage,
                    last_usage,
                    rate_limits,
                } = counter.as_ref();
                let covered_owner = pending_mirror.reconcile_counter(
                    thread,
                    counter,
                    &timing,
                    &covered_prefixes,
                    event_index,
                    events
                        .clone()
                        .map(|(_, event)| event)
                        .take_while(|next| event_is_visible(next)),
                );
                let owner = covered_owner.or(turn_id.as_deref());
                let covered = covered_owner.is_some();
                let observed_at = has_explicit_timestamp.then_some(*timestamp);
                let previous_cumulative = thread.previous_cumulative;
                if *total_usage != previous_cumulative
                    && let Some(response_id) =
                        timing.conflicting_mirror(owner, observed_at, *total_usage, *last_usage)
                {
                    request_timing::insert_evidence(
                        &mut thread.request_timing,
                        native_usage_event_id(thread_id, response_id),
                        RequestTimingEvidence::Conflict,
                    );
                }
                let calls_before = dataset.calls.len();
                apply_token_count(
                    thread,
                    TokenCounterSample {
                        turn_id: owner,
                        total: if covered { None } else { *total_usage },
                        last: *last_usage,
                    },
                    rate_limits.as_deref(),
                    *timestamp,
                    path,
                    *line_number,
                    dataset,
                );
                if covered && let Some(total) = total_usage {
                    thread.previous_cumulative = Some(*total);
                    thread.incomplete_counter_boundary = false;
                }
                if let Some(call) = dataset.calls.get(calls_before) {
                    let window = timing.legacy(observed_at, call.turn_id.as_deref());
                    if let Some((window, id)) = window.zip(call.usage_event_id.as_ref())
                        && call.request_usage_exact
                    {
                        request_timing::insert_evidence(
                            &mut thread.request_timing,
                            id.clone(),
                            RequestTimingEvidence::Window(window),
                        );
                    }
                } else if !covered && total_usage.is_some() && *total_usage != previous_cumulative {
                    // A partial/reset sample may be another completed request.
                    // Its missing denominator cannot be borrowed by the next one.
                    timing.observe(owner, TimingEvidenceKind::Gap, observed_at);
                }
            }
        }
        pending_mirror.observe(event, thread);
    }
    if as_of.is_none()
        && let Some(updated_at) = parsed.activity_updated_at
    {
        set_max_timestamp(&mut thread.updated_at, updated_at);
    }
}

// Undated timing barriers must be replayed in file order without creating activity.
fn is_undated_request_timing(event: &ParsedEvent) -> bool {
    matches!(
        event,
        ParsedEvent::RequestTiming {
            timestamp: None,
            ..
        }
    )
}

fn parsed_event_available_at(event: &ParsedEvent) -> Option<UtcTimestamp> {
    match event {
        ParsedEvent::SessionMeta { timestamp, .. }
        | ParsedEvent::ForeignCounterBaseline { timestamp, .. }
        | ParsedEvent::ForeignThreadSettingsBaseline { timestamp, .. }
        | ParsedEvent::UserMessage { timestamp, .. }
        | ParsedEvent::ThreadSettingsApplied { timestamp, .. }
        | ParsedEvent::Activity { timestamp }
        | ParsedEvent::TurnContext { timestamp, .. } => Some(*timestamp),
        ParsedEvent::RequestUsage(request) => Some(request.timestamp),
        ParsedEvent::RequestTiming { timestamp, .. } => *timestamp,
        ParsedEvent::TokenCount(counter) => Some(counter.timestamp),
        ParsedEvent::AgentCall { requested_at, .. } => *requested_at,
        ParsedEvent::AgentActivity {
            recorded_at,
            occurred_at,
            ..
        } => match (*recorded_at, *occurred_at) {
            (Some(recorded_at), Some(occurred_at)) => Some(recorded_at.max(occurred_at)),
            (Some(timestamp), None) | (None, Some(timestamp)) => Some(timestamp),
            (None, None) => None,
        },
        ParsedEvent::TaskStarted {
            timestamp,
            started_at,
            ..
        } => Some(started_at.map_or(*timestamp, |started_at| (*timestamp).max(started_at))),
        ParsedEvent::TaskComplete {
            timestamp,
            completed_at,
            ..
        }
        | ParsedEvent::TurnAborted {
            timestamp,
            completed_at,
            ..
        } => Some(completed_at.map_or(*timestamp, |completed_at| (*timestamp).max(completed_at))),
    }
}

fn apply_session_meta(
    thread: &mut ThreadBuilder,
    payload: &Map<String, Value>,
    timestamp: UtcTimestamp,
) {
    if is_subagent_session(payload) && thread.previous_cumulative.is_none() {
        thread.incomplete_counter_boundary = true;
    }
    set_max_timestamp(&mut thread.session_metadata_updated_at, timestamp);
    if let Some((parent_thread_id, rank)) =
        session_parent_thread_id(payload, Some(&thread.thread_id))
    {
        let should_replace = match thread.parent_thread_rank {
            None => true,
            Some(current_rank) => rank > current_rank,
        };
        if should_replace {
            thread.parent_thread_id = Some(parent_thread_id.to_owned());
            thread.parent_thread_rank = Some(rank);
        }
    }
    if thread.cwd.is_none() {
        thread.cwd = string_field_in(payload, &["cwd"]).map(PathBuf::from);
    }
    if thread.source.is_none() {
        thread.source = session_source_label(payload);
    }

    let created_at = payload
        .get("timestamp")
        .and_then(parse_timestamp)
        .unwrap_or(timestamp);
    set_min_timestamp(&mut thread.created_at, created_at);
    set_max_timestamp(&mut thread.updated_at, timestamp);
}

fn apply_user_message(
    thread: &mut ThreadBuilder,
    message: &str,
    explicit_turn_id: Option<&str>,
    source: UserMessageSource,
) {
    let preview = shorten_preview(message, TURN_MESSAGE_PREVIEW_CHARS);
    let turn_id = explicit_turn_id
        .map(str::to_owned)
        .or_else(|| {
            (source == UserMessageSource::EventMessage)
                .then(|| response_item_turn_with_preview(thread, &preview))
                .flatten()
        })
        .or_else(|| thread.active_turn_ids.last().cloned());
    let replace_title = thread.title.is_none()
        || (thread.title_turn_id == turn_id
            && thread.title_source.is_some_and(|current| source > current));
    if replace_title {
        thread.title = Some(message.to_owned());
        thread.title_source = Some(source);
        thread.title_turn_id = turn_id.clone();
    }

    if let Some(turn_id) = turn_id {
        let turn = ensure_turn(thread, &turn_id);
        if turn.message_preview.is_none()
            || turn.message_source.is_some_and(|current| source > current)
        {
            turn.message_preview = Some(preview);
            turn.message_source = Some(source);
        }
    }
}

fn response_item_turn_with_preview(thread: &ThreadBuilder, preview: &str) -> Option<String> {
    thread.active_turn_ids.iter().rev().find_map(|turn_id| {
        thread.turns.get(turn_id).and_then(|turn| {
            (turn.message_source == Some(UserMessageSource::ResponseItem)
                && turn.message_preview.as_deref() == Some(preview))
            .then(|| turn_id.clone())
        })
    })
}

fn apply_turn_context(
    thread: &mut ThreadBuilder,
    payload: &Map<String, Value>,
    timestamp: UtcTimestamp,
) {
    let Some(turn_id) = string_field_in(payload, &["turn_id", "turnId"]).map(str::to_owned) else {
        return;
    };

    if !thread
        .active_turn_ids
        .iter()
        .any(|active| active == &turn_id)
    {
        activate_turn(thread, &turn_id, timestamp);
    }
    let explicit_service_tier = thread.service_tier.clone();
    let explicit_service_tier_observed = thread.service_tier_observed;
    let inherited_thread_settings = thread.inherited_thread_settings.clone();
    let turn = ensure_turn(thread, &turn_id);
    if let Some(model) = string_field_in(payload, &["model"]) {
        turn.model = Some(model.to_owned());
        if turn.service_tier.is_none() {
            if explicit_service_tier_observed {
                turn.service_tier = explicit_service_tier;
            } else if let Some((inherited_model, inherited_service_tier)) =
                inherited_thread_settings
                && inherited_model.trim().eq_ignore_ascii_case(model.trim())
            {
                turn.service_tier = Some(inherited_service_tier);
            }
        }
    }
    if let Some(reasoning_effort) =
        string_field_in(payload, &["effort", "reasoning_effort", "reasoningEffort"])
    {
        turn.reasoning_effort = Some(reasoning_effort.to_owned());
    }
}

fn apply_thread_settings(thread: &mut ThreadBuilder, service_tier: Option<String>) {
    thread.service_tier_observed = true;
    thread.service_tier = service_tier.clone();
    // A settings event can arrive after task_started but before the turn's
    // first model call. Supersede the activation snapshot for every live turn;
    // completed historical turns are no longer present in active_turn_ids.
    for turn_id in thread.active_turn_ids.clone() {
        if let Some(turn) = thread.turns.get_mut(&turn_id) {
            turn.service_tier = service_tier.clone();
        }
    }
}

fn activate_turn(thread: &mut ThreadBuilder, turn_id: &str, started_at: UtcTimestamp) {
    let service_tier = thread.service_tier.clone();
    let turn = ensure_turn(thread, turn_id);
    if matches!(
        turn.status,
        TurnStatus::Completed | TurnStatus::Interrupted | TurnStatus::Failed
    ) {
        return;
    }
    if turn.service_tier.is_none() {
        turn.service_tier = service_tier;
    }
    set_min_timestamp(&mut turn.started_at, started_at);
    if matches!(turn.status, TurnStatus::Unknown | TurnStatus::Stale) {
        turn.status = TurnStatus::InProgress;
    }
    thread.active_turn_ids.retain(|active| active != turn_id);
    thread.active_turn_ids.push(turn_id.to_owned());
    thread.last_turn_id = None;
}

fn finish_turn(
    thread: &mut ThreadBuilder,
    turn_id: &str,
    completed_at: UtcTimestamp,
    duration_ms: Option<u64>,
    status: TurnStatus,
) {
    let turn = ensure_turn(thread, turn_id);
    turn.completed_at = Some(completed_at);
    turn.status = status;
    turn.duration_ms = duration_ms.or_else(|| {
        turn.started_at.and_then(|started_at| {
            completed_at
                .signed_duration_since(started_at)
                .num_milliseconds()
                .try_into()
                .ok()
        })
    });
    thread.active_turn_ids.retain(|active| active != turn_id);
    thread.last_turn_id = Some(turn_id.to_owned());
}

fn apply_token_count(
    thread: &mut ThreadBuilder,
    usage: TokenCounterSample<'_>,
    rate_limits: Option<&CachedRateLimits>,
    timestamp: UtcTimestamp,
    path: &Path,
    line_number: usize,
    dataset: &mut RolloutDataset,
) {
    if let Some(rate_limits) = rate_limits {
        dataset.rate_observations.push(RateObservation {
            timestamp,
            thread_id: thread.thread_id.clone(),
            turn_id: thread.counter_turn_id(usage.turn_id).map(str::to_owned),
            limit_id: rate_limits.limit_id.clone(),
            primary: rate_limits.primary.clone(),
            secondary: rate_limits.secondary.clone(),
            provenance: Provenance::LocalExact,
        });
    }

    let Some(total_usage) = usage.total else {
        return;
    };
    if !total_usage.has_valid_breakdown()
        || usage.last.is_some_and(|last| !last.has_valid_breakdown())
    {
        push_replay_warning(
            dataset,
            format!(
                "invalid token breakdown for thread {} at {} line {line_number}; counter baseline is unknown",
                thread.thread_id,
                path.display()
            ),
        );
        thread.previous_cumulative = None;
        thread.incomplete_counter_boundary = true;
        dataset.stats.ambiguous_token_resets += 1;
        return;
    }

    let delta = match thread.previous_cumulative {
        None if thread.incomplete_counter_boundary => {
            thread.incomplete_counter_boundary = false;
            thread.previous_cumulative = Some(total_usage);
            if usage.last == Some(total_usage) {
                total_usage
            } else {
                push_replay_warning(
                    dataset,
                    format!(
                        "token counter baseline for thread {} is outside the selected rollout boundary at {} line {line_number}; counted only the explicitly reported last request, when valid, and did not attribute the unknown cumulative gap",
                        thread.thread_id,
                        path.display()
                    ),
                );
                dataset.stats.ambiguous_token_resets += 1;
                let Some(last_usage) = usage.last.filter(|last_usage| {
                    last_usage.total_tokens <= total_usage.total_tokens
                        && (last_usage.unclassified() == last_usage.total_tokens
                            || total_usage.delta_from(*last_usage).is_some())
                }) else {
                    return;
                };
                last_usage
            }
        }
        None => total_usage,
        Some(previous) if previous == total_usage => return,
        Some(_) if usage.last == Some(total_usage) => total_usage,
        Some(previous) => match total_usage.delta_from(previous) {
            Some(delta) => delta,
            None => {
                push_replay_warning(
                    dataset,
                    format!(
                        "token counter reset for thread {} at {} line {line_number}; re-established the cumulative baseline without counting the ambiguous reset sample",
                        thread.thread_id,
                        path.display()
                    ),
                );
                dataset.stats.ambiguous_token_resets += 1;
                thread.previous_cumulative = Some(total_usage);
                return;
            }
        },
    };
    thread.previous_cumulative = Some(total_usage);
    if delta.is_zero() {
        return;
    }
    let request_usage_exact = usage.last.is_some_and(|last| {
        let breakdown_missing = last.unclassified() > 0;
        last == delta && !breakdown_missing
    });

    thread.token_usage.add_assign(delta);
    let turn_id = thread.counter_turn_id(usage.turn_id).map(str::to_owned);
    let (model, service_tier) = turn_id
        .as_deref()
        .and_then(|turn_id| thread.turns.get(turn_id))
        .map(|turn| (turn.model.clone(), turn.service_tier.clone()))
        .unwrap_or_default();
    if let Some(turn_id) = turn_id.as_deref() {
        ensure_turn(thread, turn_id).token_usage.add_assign(delta);
    }
    dataset.calls.push(UsageCall {
        timestamp,
        thread_id: thread.thread_id.clone(),
        turn_id,
        usage_event_id: Some(fallback_usage_event_id(
            &thread.thread_id,
            timestamp,
            total_usage,
            usage.last,
        )),
        // The normalized identity binds the physical thread, source event
        // timestamp, cumulative counter, and optional last-request counter.
        // It is path-independent for copied rollouts; any same-ID semantic
        // disagreement is still detected and downgraded by the digest/fact
        // materializers before replica union is allowed.
        usage_event_identity_exact: true,
        model,
        service_tier,
        tokens: delta,
        request_usage_exact,
    });
}

fn fallback_usage_event_id(
    thread_id: &str,
    timestamp: UtcTimestamp,
    cumulative: TokenUsage,
    last: Option<TokenUsage>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(USAGE_EVENT_ID_DOMAIN);
    hash_length_prefixed(&mut hasher, thread_id.as_bytes());
    hasher.update(timestamp.timestamp().to_be_bytes());
    hasher.update(timestamp.timestamp_subsec_nanos().to_be_bytes());
    hash_token_usage(&mut hasher, cumulative);
    hasher.update([u8::from(last.is_some())]);
    if let Some(last) = last {
        hash_token_usage(&mut hasher, last);
    }
    let digest = hasher.finalize();
    let mut identity = String::with_capacity(USAGE_EVENT_ID_PREFIX.len() + digest.len() * 2);
    identity.push_str(USAGE_EVENT_ID_PREFIX);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        identity.push(HEX[usize::from(byte >> 4)] as char);
        identity.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    identity
}

fn native_usage_event_id(thread_id: &str, response_id: &str) -> String {
    let mut identity = Sha256::new();
    identity.update(thread_id.as_bytes());
    identity.update([0]);
    identity.update(response_id.as_bytes());
    format!("{NATIVE_USAGE_EVENT_ID_PREFIX}{:x}", identity.finalize())
}

fn hash_length_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn hash_token_usage(hasher: &mut Sha256, usage: TokenUsage) {
    for value in [
        usage.input_tokens,
        usage.cached_input_tokens,
        usage.cache_write_input_tokens,
        usage.output_tokens,
        usage.reasoning_output_tokens,
        usage.total_tokens,
    ] {
        hasher.update(value.to_be_bytes());
    }
}

fn push_replay_warning(dataset: &mut RolloutDataset, warning: String) {
    if dataset.warnings.len() < ROLLOUT_MAX_WARNINGS_PER_FILE {
        dataset.warnings.push(warning);
    }
}

fn total_token_usage(payload: &Map<String, Value>) -> Option<TokenUsage> {
    payload
        .get("info")
        .and_then(Value::as_object)
        .and_then(|info| {
            info.get("total_token_usage")
                .or_else(|| info.get("totalTokenUsage"))
        })
        .or_else(|| payload.get("total_token_usage"))
        .or_else(|| payload.get("totalTokenUsage"))
        .and_then(parse_token_usage)
}

fn last_token_usage(payload: &Map<String, Value>) -> Option<TokenUsage> {
    payload
        .get("info")
        .and_then(Value::as_object)
        .and_then(|info| {
            info.get("last_token_usage")
                .or_else(|| info.get("lastTokenUsage"))
        })
        .or_else(|| payload.get("last_token_usage"))
        .or_else(|| payload.get("lastTokenUsage"))
        .and_then(parse_token_usage)
}

pub(crate) fn record_has_foreign_thread(payload: &Map<String, Value>, owner: &str) -> bool {
    let metadata = [
        "internal_chat_message_metadata_passthrough",
        "internalChatMessageMetadataPassthrough",
    ]
    .into_iter()
    .filter_map(|key| payload.get(key).and_then(Value::as_object));
    std::iter::once(payload).chain(metadata).any(|fields| {
        ["thread_id", "threadId"].iter().any(|key| {
            fields
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty() && id != owner)
        })
    })
}

pub(crate) fn starts_owning_segment(
    record_type: Option<&str>,
    payload: Option<&Map<String, Value>>,
    owning_thread_id: &str,
    owning_created_at: Option<UtcTimestamp>,
) -> bool {
    if record_type != Some("event_msg") {
        return false;
    }
    let Some(payload) = payload else {
        return false;
    };
    if string_field_in(payload, &["type"]) != Some("task_started") {
        return false;
    }

    if let Some(explicit_thread) = nonempty_string_field_in(payload, &["thread_id", "threadId"]) {
        return explicit_thread == owning_thread_id;
    }
    if let Some((turn_ms, owner_ms)) = string_field_in(payload, &["turn_id", "turnId"])
        .and_then(uuid_v7_timestamp_ms)
        .zip(uuid_v7_timestamp_ms(owning_thread_id))
    {
        return turn_ms >= owner_ms;
    }

    let started_at = payload
        .get("started_at")
        .or_else(|| payload.get("startedAt"))
        .and_then(parse_timestamp);
    match (started_at, owning_created_at) {
        // started_at is second-granularity in current rollouts, hence tolerance.
        (Some(started_at), Some(created_at)) => {
            started_at >= created_at - SignedDuration::seconds(2)
        }
        _ => false,
    }
}

fn uuid_v7_timestamp_ms(value: &str) -> Option<u64> {
    let bytes = value.as_bytes();
    if !uuid_text(value)
        || bytes[14] != b'7'
        || !matches!(bytes[19], b'8' | b'9' | b'a' | b'A' | b'b' | b'B')
    {
        return None;
    }

    let timestamp = format!("{}{}", &value[..8], &value[9..13]);
    u64::from_str_radix(&timestamp, 16).ok()
}

fn parse_cached_rate_limits(value: &Map<String, Value>) -> Option<CachedRateLimits> {
    let primary = value.get("primary").and_then(parse_limit_window);
    let secondary = value.get("secondary").and_then(parse_limit_window);
    let limit_id = string_field_in(value, &["limit_id", "limitId"])
        .unwrap_or("codex")
        .to_owned();

    if primary.is_none()
        && secondary.is_none()
        && !value.contains_key("limit_id")
        && !value.contains_key("limitId")
    {
        return None;
    }

    Some(CachedRateLimits {
        limit_id,
        primary,
        secondary,
    })
}

fn parse_limit_window(value: &Value) -> Option<LimitWindow> {
    let value = value.as_object()?;
    let used_percent = f64_field_in(value, &["used_percent", "usedPercent"])?;
    if !used_percent.is_finite() {
        return None;
    }
    let duration = i64_field_in(
        value,
        &[
            "window_minutes",
            "windowMinutes",
            "window_duration_mins",
            "windowDurationMins",
        ],
    );
    let resets_at = value
        .get("resets_at")
        .or_else(|| value.get("resetsAt"))
        .and_then(parse_timestamp);
    Some(LimitWindow::new(used_percent, duration, resets_at))
}

const TOKEN_USAGE_FIELDS: &[&str] = &[
    "input_tokens",
    "inputTokens",
    "cached_input_tokens",
    "cachedInputTokens",
    "cache_write_input_tokens",
    "cacheWriteInputTokens",
    "output_tokens",
    "outputTokens",
    "reasoning_output_tokens",
    "reasoningOutputTokens",
    "total_tokens",
    "totalTokens",
];

pub(crate) struct NativeRequest<'a> {
    pub(crate) turn_id: &'a str,
    pub(crate) response_id: &'a str,
    pub(crate) usage: TokenUsage,
    turn_usage: Option<TokenUsage>,
}

// Compare parsed values so equivalent representations (e.g. 4 and "4")
// agree, while a second, malformed spelling can never be hidden.
fn native_field<'a, T: Eq>(
    fields: &'a Map<String, Value>,
    aliases: [&str; 2],
    default: T,
    parse: impl Fn(&'a Value) -> Option<T>,
) -> Option<T> {
    match aliases.map(|key| fields.get(key)) {
        [None, None] => Some(default),
        [Some(value), None] | [None, Some(value)] => parse(value),
        [Some(left), Some(right)] => {
            let value = parse(left)?;
            (value == parse(right)?).then_some(value)
        }
    }
}

// Both detail and rollout readers must validate the same evidence before
// ending a fork's inherited segment. The caller checks the thread owner.
pub(crate) fn native_request(payload: &Map<String, Value>) -> Option<NativeRequest<'_>> {
    let id =
        |keys| native_field(payload, keys, "", Value::as_str).filter(|id| !id.trim().is_empty());
    id(["thread_id", "threadId"])?;
    let turn_id = id(["turn_id", "turnId"])?;
    let response_id = id(["response_id", "responseId"])?;
    if response_id.len() > 1024 {
        return None;
    }
    Some(NativeRequest {
        turn_id,
        response_id,
        usage: parse_native_usage(payload.get("usage")?)?,
        turn_usage: native_field(
            payload,
            ["turn_token_usage", "turnTokenUsage"],
            None,
            |value| {
                if value.is_null() {
                    Some(None)
                } else {
                    parse_native_usage(value).map(Some)
                }
            },
        )?,
    })
}

// Only omitted components may default to zero for native evidence.
fn parse_native_usage(value: &Value) -> Option<TokenUsage> {
    let fields = value.as_object()?;
    let count = |keys| native_field(fields, keys, None, |value| unsigned_value(value).map(Some));
    let input = count(["input_tokens", "inputTokens"])?;
    let output = count(["output_tokens", "outputTokens"])?;
    let total = count(["total_tokens", "totalTokens"])?;
    // Cache and reasoning subsets alone cannot establish a request.
    if input.is_none() && output.is_none() && total.is_none() {
        return None;
    }
    let input_tokens = input.unwrap_or_default();
    let output_tokens = output.unwrap_or_default();
    let component = |keys| native_field(fields, keys, 0, unsigned_value);
    let mut usage = TokenUsage {
        input_tokens,
        output_tokens,
        total_tokens: total.unwrap_or(input_tokens.checked_add(output_tokens)?),
        cached_input_tokens: component(["cached_input_tokens", "cachedInputTokens"])?,
        cache_write_input_tokens: component(["cache_write_input_tokens", "cacheWriteInputTokens"])?,
        reasoning_output_tokens: component(["reasoning_output_tokens", "reasoningOutputTokens"])?,
        unclassified_tokens: component(["unclassified_tokens", "unclassifiedTokens"])?,
    };
    // Canonicalize total-only records before archive and mirror comparisons.
    usage.unclassified_tokens = usage.unclassified();
    usage.has_valid_breakdown().then_some(usage)
}

fn parse_token_usage(value: &Value) -> Option<TokenUsage> {
    let value = value.as_object()?;
    if !TOKEN_USAGE_FIELDS
        .iter()
        .any(|field| value.contains_key(*field))
    {
        return None;
    }

    let input_tokens = u64_field_in(value, &["input_tokens", "inputTokens"]).unwrap_or(0);
    let cached_input_tokens =
        u64_field_in(value, &["cached_input_tokens", "cachedInputTokens"]).unwrap_or(0);
    let cache_write_input_tokens = u64_field_in(
        value,
        &["cache_write_input_tokens", "cacheWriteInputTokens"],
    )
    .unwrap_or(0);
    let output_tokens = u64_field_in(value, &["output_tokens", "outputTokens"]).unwrap_or(0);
    let reasoning_output_tokens =
        u64_field_in(value, &["reasoning_output_tokens", "reasoningOutputTokens"]).unwrap_or(0);
    let total_tokens = u64_field_in(value, &["total_tokens", "totalTokens"])
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));

    Some(TokenUsage {
        unclassified_tokens: if input_tokens == 0 && output_tokens == 0 {
            total_tokens
        } else {
            0
        },
        input_tokens,
        cached_input_tokens,
        cache_write_input_tokens,
        output_tokens,
        reasoning_output_tokens,
        total_tokens,
    })
}

fn finish_dataset(
    config: &CollectConfig,
    now: UtcTimestamp,
    threads: &HashMap<String, ThreadBuilder>,
    thread_titles: &HashMap<String, String>,
    dataset: &mut RolloutDataset,
) {
    // The reduced cache intentionally keeps every parsed event. That lets a
    // sample become visible without reparsing after the clock catches up, and
    // lets a clock rollback hide it again. Materialization is the as-of
    // boundary: future evidence must not leak into the current snapshot or its
    // token/quota calculations.
    dataset.calls.retain(|call| call.timestamp <= now);
    deduplicate_native_calls(dataset, threads);
    dataset
        .rate_observations
        .retain(|observation| observation.timestamp <= now);

    let mut usage_by_thread = HashMap::<String, TokenUsage>::new();
    let mut usage_by_turn = HashMap::<(String, String), TokenUsage>::new();
    let mut latest_call_by_thread = HashMap::<String, UtcTimestamp>::new();
    for call in &dataset.calls {
        usage_by_thread
            .entry(call.thread_id.clone())
            .or_default()
            .add_assign(call.tokens);
        if let Some(turn_id) = &call.turn_id {
            usage_by_turn
                .entry((call.thread_id.clone(), turn_id.clone()))
                .or_default()
                .add_assign(call.tokens);
        }
        latest_call_by_thread
            .entry(call.thread_id.clone())
            .and_modify(|timestamp| *timestamp = (*timestamp).max(call.timestamp))
            .or_insert(call.timestamp);
    }

    let visible_threads = threads
        .iter()
        .filter_map(|(thread_id, thread)| {
            materialize_thread_as_of(
                thread,
                now,
                usage_by_thread.get(thread_id).copied().unwrap_or_default(),
                &usage_by_turn,
                latest_call_by_thread.get(thread_id).copied(),
            )
            .map(|thread| (thread_id.clone(), thread))
        })
        .collect::<HashMap<_, _>>();

    // A timestamped usage/quota sample can be current even when a corrupted or
    // rolled-back turn start is still in the future. Preserve the sample, but
    // do not expose or calculate with metadata borrowed from that future turn.
    for call in &mut dataset.calls {
        let turn_is_visible = call.turn_id.as_ref().is_none_or(|turn_id| {
            visible_threads
                .get(&call.thread_id)
                .is_some_and(|thread| thread.turns.contains_key(turn_id))
        });
        if !turn_is_visible {
            call.turn_id = None;
            call.model = None;
            call.service_tier = None;
        }
    }
    for observation in &mut dataset.rate_observations {
        let turn_is_visible = observation.turn_id.as_ref().is_none_or(|turn_id| {
            visible_threads
                .get(&observation.thread_id)
                .is_some_and(|thread| thread.turns.contains_key(turn_id))
        });
        if !turn_is_visible {
            observation.turn_id = None;
        }
    }

    append_exact_agent_interactions(&visible_threads, dataset);
    // An interaction with a dated future half is unavailable in this snapshot.
    dataset.agent_interactions.retain(|interaction| {
        interaction
            .requested_at
            .is_none_or(|timestamp| timestamp <= now)
            && interaction
                .occurred_at
                .is_none_or(|timestamp| timestamp <= now)
    });
    let mut output_speeds = request_timing::aggregate(
        &dataset.calls,
        &visible_threads,
        &dataset.agent_interactions,
    );

    for thread in visible_threads.values() {
        let active_is_fresh = !thread.active_turn_ids.is_empty()
            && timestamp_is_fresh(thread.updated_at, now, config.active_grace);

        let (status, status_provenance, status_confidence) = task_status(thread, active_is_fresh);
        let turn_count = thread.turns.len();
        for turn in thread.turns.values() {
            let duration_ms = turn.duration_ms.or_else(|| {
                turn.started_at
                    .zip(turn.completed_at)
                    .and_then(|(start, end)| {
                        end.signed_duration_since(start)
                            .num_milliseconds()
                            .try_into()
                            .ok()
                    })
            });
            let turn_status = if thread
                .active_turn_ids
                .iter()
                .any(|turn_id| turn_id == &turn.turn_id)
            {
                if active_is_fresh {
                    TurnStatus::InProgress
                } else {
                    TurnStatus::Stale
                }
            } else {
                turn.status
            };
            let turn_key = (thread.thread_id.clone(), turn.turn_id.clone());
            dataset.turns.push(TurnRecord {
                thread_id: thread.thread_id.clone(),
                turn_id: turn.turn_id.clone(),
                model: turn.model.clone(),
                reasoning_effort: turn.reasoning_effort.clone(),
                service_tier: turn.service_tier.clone(),
                message_preview: turn.message_preview.clone(),
                started_at: turn.started_at,
                completed_at: turn.completed_at,
                duration_ms,
                status: turn_status,
                token_usage: turn.token_usage,
                estimated_output_speed: output_speeds.by_turn.remove(&turn_key),
                estimated_output_speed_with_subagents: output_speeds
                    .turns_with_subagents
                    .remove(&turn_key),
                window_token_usage: TokenUsage::default(),
                local_token_share_percent: 0.0,
                estimated_quota_percent: 0.0,
                quota_confidence: Confidence::Unknown,
                api_equivalent_cost: Default::default(),
            });
        }

        let title = if config.redact_content {
            "[redacted]".to_owned()
        } else if thread
            .session_metadata_updated_at
            .is_some_and(|timestamp| timestamp > now)
        {
            "Untitled task".to_owned()
        } else {
            thread_titles
                .get(&thread.thread_id)
                .cloned()
                .or_else(|| thread.title.clone())
                .unwrap_or_else(|| "Untitled task".to_owned())
        };
        dataset.tasks.push(TaskRecord {
            thread_id: thread.thread_id.clone(),
            parent_thread_id: thread.parent_thread_id.clone(),
            archived: thread.seen_archived_file && !thread.seen_active_file,
            title,
            cwd: thread.cwd.clone(),
            source: thread.source.clone(),
            created_at: thread.created_at,
            updated_at: thread.updated_at,
            status,
            status_provenance,
            status_confidence,
            token_usage: thread.token_usage,
            turn_count,
            estimated_output_speed_with_subagents: output_speeds
                .with_subagents
                .remove(&thread.thread_id),
            window_token_usage: TokenUsage::default(),
            local_token_share_percent: 0.0,
            estimated_quota_percent: 0.0,
            quota_confidence: Confidence::Unknown,
            api_equivalent_cost: Default::default(),
        });
    }

    dataset.tasks.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.thread_id.cmp(&right.thread_id))
    });
    dataset.turns.sort_by(|left, right| {
        right
            .started_at
            .cmp(&left.started_at)
            .then_with(|| left.thread_id.cmp(&right.thread_id))
            .then_with(|| left.turn_id.cmp(&right.turn_id))
    });
    dataset.calls.sort_by(|left, right| {
        left.timestamp
            .cmp(&right.timestamp)
            .then_with(|| left.thread_id.cmp(&right.thread_id))
            .then_with(|| left.turn_id.cmp(&right.turn_id))
    });
    dataset.rate_observations.sort_by(|left, right| {
        left.timestamp
            .cmp(&right.timestamp)
            .then_with(|| left.thread_id.cmp(&right.thread_id))
    });
    dataset.agent_interactions.sort_by(|left, right| {
        left.occurred_at
            .cmp(&right.occurred_at)
            .then_with(|| left.requested_at.cmp(&right.requested_at))
            .then_with(|| left.parent_thread_id.cmp(&right.parent_thread_id))
            .then_with(|| left.parent_turn_id.cmp(&right.parent_turn_id))
            .then_with(|| left.child_thread_id.cmp(&right.child_thread_id))
            .then_with(|| left.call_id.cmp(&right.call_id))
    });
}

fn materialize_thread_as_of(
    thread: &ThreadBuilder,
    now: UtcTimestamp,
    token_usage: TokenUsage,
    usage_by_turn: &HashMap<(String, String), TokenUsage>,
    latest_call: Option<UtcTimestamp>,
) -> Option<ThreadBuilder> {
    let mut visible = thread.clone();
    let session_metadata_is_future = thread
        .session_metadata_updated_at
        .is_some_and(|timestamp| timestamp > now);
    if session_metadata_is_future {
        visible.parent_thread_id = None;
        visible.parent_thread_rank = None;
        visible.seen_active_file = false;
        visible.seen_archived_file = false;
        visible.title = None;
        visible.title_source = None;
        visible.title_turn_id = None;
        visible.cwd = None;
        visible.source = None;
        visible.service_tier = None;
        visible.service_tier_observed = false;
        visible.inherited_thread_settings = None;
    }
    visible.created_at = thread.created_at.filter(|timestamp| *timestamp <= now);
    visible.updated_at = thread.updated_at.filter(|timestamp| *timestamp <= now);
    visible.token_usage = token_usage;
    visible
        .agent_calls
        .retain(|call| call.requested_at.is_none_or(|timestamp| timestamp <= now));
    visible.agent_activities.retain(|activity| {
        activity
            .occurred_at
            .is_none_or(|timestamp| timestamp <= now)
    });

    let original_active_turn_ids = thread
        .active_turn_ids
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    visible.active_turn_ids.clear();
    visible.turns.retain(|_, turn| {
        turn.started_at.is_none_or(|started_at| started_at <= now)
            && !(turn.started_at.is_none()
                && turn
                    .completed_at
                    .is_some_and(|completed_at| completed_at > now)
                && usage_by_turn
                    .get(&(thread.thread_id.clone(), turn.turn_id.clone()))
                    .is_none())
    });
    for turn in visible.turns.values_mut() {
        let completed_in_future = turn
            .completed_at
            .is_some_and(|completed_at| completed_at > now);
        if completed_in_future {
            turn.completed_at = None;
            turn.duration_ms = None;
            turn.status = TurnStatus::InProgress;
        }
        turn.token_usage = usage_by_turn
            .get(&(thread.thread_id.clone(), turn.turn_id.clone()))
            .copied()
            .unwrap_or_default();
        if original_active_turn_ids.contains(turn.turn_id.as_str()) || completed_in_future {
            visible.active_turn_ids.push(turn.turn_id.clone());
        }
    }
    visible.last_turn_id = visible
        .turns
        .values()
        .filter(|turn| turn.completed_at.is_some())
        .max_by_key(|turn| turn.completed_at)
        .map(|turn| turn.turn_id.clone());

    if let Some(created_at) = visible.created_at {
        set_max_timestamp(&mut visible.updated_at, created_at);
    }
    if let Some(latest_call) = latest_call {
        set_max_timestamp(&mut visible.updated_at, latest_call);
    }
    for turn in visible.turns.values() {
        if let Some(started_at) = turn.started_at {
            set_max_timestamp(&mut visible.updated_at, started_at);
        }
        if let Some(completed_at) = turn.completed_at {
            set_max_timestamp(&mut visible.updated_at, completed_at);
        }
    }
    for call in &visible.agent_calls {
        if let Some(requested_at) = call.requested_at {
            set_max_timestamp(&mut visible.updated_at, requested_at);
        }
    }
    for activity in &visible.agent_activities {
        if let Some(occurred_at) = activity.occurred_at {
            set_max_timestamp(&mut visible.updated_at, occurred_at);
        }
    }

    // A thread whose only dated evidence is in the future does not exist in
    // this view. Fully untimestamped legacy metadata remains visible because
    // there is no sound basis for classifying it as future.
    let has_visible_evidence = visible.created_at.is_some()
        || visible.updated_at.is_some()
        || !visible.turns.is_empty()
        || !token_usage.is_zero()
        || !visible.agent_calls.is_empty()
        || !visible.agent_activities.is_empty();
    let legacy_untimestamped = thread.created_at.is_none() && thread.updated_at.is_none();
    (has_visible_evidence || legacy_untimestamped).then_some(visible)
}

fn append_exact_agent_interactions(
    threads: &HashMap<String, ThreadBuilder>,
    dataset: &mut RolloutDataset,
) {
    for parent in threads.values() {
        let mut calls_by_id = BTreeMap::<&str, Vec<&AgentCallEvidence>>::new();
        for call in &parent.agent_calls {
            calls_by_id.entry(&call.call_id).or_default().push(call);
        }
        let mut activities_by_id = BTreeMap::<&str, Vec<&AgentActivityEvidence>>::new();
        for activity in &parent.agent_activities {
            activities_by_id
                .entry(&activity.call_id)
                .or_default()
                .push(activity);
        }

        for (call_id, calls) in calls_by_id {
            let Some(activities) = activities_by_id.get(call_id) else {
                continue;
            };
            let call = calls[0];
            let activity = activities[0];
            let call_is_unambiguous = calls.iter().all(|candidate| {
                candidate.parent_turn_id == call.parent_turn_id && candidate.kind == call.kind
            });
            let activity_is_unambiguous = activities.iter().all(|candidate| {
                candidate.child_thread_id == activity.child_thread_id
                    && candidate.kind == activity.kind
            });
            if !call_is_unambiguous || !activity_is_unambiguous || call.kind != activity.kind {
                continue;
            }
            if parent.thread_id == activity.child_thread_id {
                continue;
            }
            // When child metadata is available it must agree with a claimed
            // initial-spawn edge. Interactions may legitimately originate from
            // an ancestor or coordinator other than the child's direct parent.
            if call.kind == AgentInteractionKind::SpawnStarted
                && threads
                    .get(&activity.child_thread_id)
                    .and_then(|child| child.parent_thread_id.as_deref())
                    .is_some_and(|claimed_parent| claimed_parent != parent.thread_id)
            {
                continue;
            }

            dataset.agent_interactions.push(AgentInteraction {
                kind: call.kind,
                parent_thread_id: parent.thread_id.clone(),
                parent_turn_id: call.parent_turn_id.clone(),
                child_thread_id: activity.child_thread_id.clone(),
                call_id: call_id.to_owned(),
                requested_at: calls.iter().filter_map(|call| call.requested_at).min(),
                occurred_at: activities
                    .iter()
                    .filter_map(|activity| activity.occurred_at)
                    .min(),
                provenance: Provenance::LocalExact,
            });
        }
    }

    // A child can have only one initial spawn. Repeated identical observations
    // are harmless cache/file duplicates; contradictory exact-looking edges
    // are unsafe, so omit every candidate for that child rather than guessing.
    let mut spawn_edges_by_child = BTreeMap::<&str, Vec<usize>>::new();
    for (index, interaction) in dataset.agent_interactions.iter().enumerate() {
        if interaction.kind == AgentInteractionKind::SpawnStarted {
            spawn_edges_by_child
                .entry(&interaction.child_thread_id)
                .or_default()
                .push(index);
        }
    }
    let mut remove = HashSet::new();
    for indexes in spawn_edges_by_child.values() {
        let first = &dataset.agent_interactions[indexes[0]];
        let contradictory = indexes.iter().skip(1).any(|index| {
            let candidate = &dataset.agent_interactions[*index];
            candidate.parent_thread_id != first.parent_thread_id
                || candidate.parent_turn_id != first.parent_turn_id
        });
        if contradictory {
            remove.extend(indexes.iter().copied());
        } else {
            remove.extend(indexes.iter().skip(1).copied());
        }
    }
    if !remove.is_empty() {
        let mut index = 0_usize;
        dataset.agent_interactions.retain(|_| {
            let keep = !remove.contains(&index);
            index += 1;
            keep
        });
    }
}

fn task_status(
    thread: &ThreadBuilder,
    active_is_fresh: bool,
) -> (TaskStatus, Provenance, Confidence) {
    if !thread.active_turn_ids.is_empty() {
        return if active_is_fresh {
            (
                TaskStatus::Running,
                Provenance::Inferred,
                Confidence::Medium,
            )
        } else {
            (TaskStatus::Stale, Provenance::Stale, Confidence::Low)
        };
    }

    let latest = thread.turns.values().max_by_key(|turn| {
        turn.completed_at
            .or(turn.started_at)
            .unwrap_or(UtcTimestamp::MIN)
    });
    match latest.map(|turn| turn.status) {
        Some(TurnStatus::Completed) => (
            TaskStatus::Completed,
            Provenance::LocalExact,
            Confidence::High,
        ),
        Some(TurnStatus::Interrupted) => (
            TaskStatus::Interrupted,
            Provenance::LocalExact,
            Confidence::High,
        ),
        Some(TurnStatus::Failed) => (TaskStatus::Failed, Provenance::LocalExact, Confidence::High),
        Some(TurnStatus::Stale | TurnStatus::InProgress) => {
            (TaskStatus::Stale, Provenance::Stale, Confidence::Low)
        }
        Some(TurnStatus::Unknown) | None => {
            (TaskStatus::Idle, Provenance::Inferred, Confidence::Low)
        }
    }
}

fn ensure_turn<'a>(thread: &'a mut ThreadBuilder, turn_id: &str) -> &'a mut TurnBuilder {
    thread
        .turns
        .entry(turn_id.to_owned())
        .or_insert_with(|| TurnBuilder {
            turn_id: turn_id.to_owned(),
            ..TurnBuilder::default()
        })
}

fn timestamp_is_fresh(
    timestamp: Option<UtcTimestamp>,
    now: UtcTimestamp,
    grace: std::time::Duration,
) -> bool {
    let Some(timestamp) = timestamp else {
        return false;
    };
    if timestamp > now {
        return false;
    }
    now.signed_duration_since(timestamp)
        .to_std()
        .map(|age| age <= grace)
        .unwrap_or(false)
}

fn title_preview(message: &str) -> Option<String> {
    let normalized = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    Some(shorten_preview(&normalized, 96))
}

fn shorten_preview(value: &str, max_chars: usize) -> String {
    let char_count = value.chars().count();
    if char_count <= max_chars {
        return value.to_owned();
    }

    if max_chars <= 3 {
        return ".".repeat(max_chars);
    }

    let mut preview = value
        .chars()
        .take(max_chars.saturating_sub(3))
        .collect::<String>();
    preview.push_str("...");
    preview
}

fn source_label(value: &Value) -> Option<String> {
    match value {
        Value::String(source) => Some(source.clone()),
        Value::Object(source) => source.keys().next().cloned(),
        _ => None,
    }
}

fn session_source_label(payload: &Map<String, Value>) -> Option<String> {
    let thread_source = string_field_in(payload, &["thread_source", "threadSource"]);
    let source = payload.get("source");
    let source_is_subagent = source
        .and_then(Value::as_object)
        .is_some_and(|source| source.contains_key("subagent") || source.contains_key("subAgent"));
    if thread_source.is_some_and(|source| source.eq_ignore_ascii_case("subagent"))
        || source_is_subagent
    {
        return Some("subagent".to_string());
    }

    if let Some(originator) = string_field_in(payload, &["originator"])
        .map(str::trim)
        .filter(|originator| !originator.is_empty())
    {
        return Some(if originator.eq_ignore_ascii_case("Codex Desktop") {
            "desktop".to_string()
        } else if originator.eq_ignore_ascii_case("codex-tui") {
            "cli".to_string()
        } else {
            originator.to_string()
        });
    }

    source.and_then(source_label).or_else(|| {
        thread_source
            .filter(|source| !source.eq_ignore_ascii_case("user"))
            .map(str::to_owned)
    })
}

fn parse_timestamp(value: &Value) -> Option<UtcTimestamp> {
    if let Some(timestamp) = value.as_str() {
        if let Ok(timestamp) = UtcTimestamp::parse_from_rfc3339(timestamp) {
            return Some(timestamp);
        }
        if let Ok(timestamp) = timestamp.parse::<i64>() {
            return timestamp_from_integer(timestamp);
        }
        return None;
    }
    if let Some(timestamp) = value.as_i64() {
        return timestamp_from_integer(timestamp);
    }
    value.as_f64().and_then(|timestamp| {
        let seconds = timestamp.trunc() as i64;
        let nanos = (timestamp.fract().abs() * 1_000_000_000.0) as u32;
        UtcTimestamp::from_timestamp(seconds, nanos)
    })
}

fn timestamp_from_integer(timestamp: i64) -> Option<UtcTimestamp> {
    if timestamp.unsigned_abs() >= 100_000_000_000 {
        UtcTimestamp::from_timestamp_millis(timestamp)
    } else {
        UtcTimestamp::from_timestamp(timestamp, 0)
    }
}

fn value_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut value = value;
    for segment in path {
        value = value.get(*segment)?;
    }
    Some(value)
}

fn object_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Map<String, Value>> {
    value_at(value, path)?.as_object()
}

fn string_field<'a>(value: &'a Value, fields: &[&str]) -> Option<&'a str> {
    value
        .as_object()
        .and_then(|value| string_field_in(value, fields))
}

fn string_field_in<'a>(value: &'a Map<String, Value>, fields: &[&str]) -> Option<&'a str> {
    fields
        .iter()
        .find_map(|field| value.get(*field).and_then(Value::as_str))
}

fn nonempty_string_field_in<'a>(value: &'a Map<String, Value>, fields: &[&str]) -> Option<&'a str> {
    fields.iter().find_map(|field| {
        value
            .get(*field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

fn unsigned_value(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn u64_field_in(value: &Map<String, Value>, fields: &[&str]) -> Option<u64> {
    fields
        .iter()
        .find_map(|field| value.get(*field).and_then(unsigned_value))
}

fn i64_field_in(value: &Map<String, Value>, fields: &[&str]) -> Option<i64> {
    fields.iter().find_map(|field| {
        value.get(*field).and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
        })
    })
}

fn f64_field_in(value: &Map<String, Value>, fields: &[&str]) -> Option<f64> {
    fields.iter().find_map(|field| {
        value.get(*field).and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
        })
    })
}

fn set_min_timestamp(slot: &mut Option<UtcTimestamp>, value: UtcTimestamp) {
    if slot.is_none_or(|current| value < current) {
        *slot = Some(value);
    }
}

fn set_max_timestamp(slot: &mut Option<UtcTimestamp>, value: UtcTimestamp) {
    if slot.is_none_or(|current| value > current) {
        *slot = Some(value);
    }
}

#[cfg(test)]
mod memory_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod wire_tests;
