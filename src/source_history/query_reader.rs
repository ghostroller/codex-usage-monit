//! Typed reads pinned to the same SQLite snapshot for one history query.
use super::{
    AccountHistoryData, ActiveFactSet, FACTS_QUERY_PUBLICATION_FILE,
    GARBAGE_COLLECTION_PUBLICATION_FILE, LocalObservationSnapshot, MAX_HISTORY_QUERY_SOURCES,
    MAX_METADATA_FILE_BYTES, RedactionProfile, SourceHistoryReadBudget, SourceHistoryStore,
    SourceMetadata, SourceMetadataEnvelope, V2SummaryBackfillAttempt, database,
    history_query_budget_exceeded, invalid_data,
};
use crate::source_identity::{NodeId, SourceIdentity};
use crate::source_model::ThreadId;
use crate::time::UtcTimestamp;
use rusqlite::Connection;
use std::io;

pub(crate) struct SourceHistoryReader<'a> {
    pub(super) store: &'a SourceHistoryStore,
    pub(crate) connection: &'a Connection,
}

impl SourceHistoryStore {
    /// Opens existing SQLite history read-only and holds its snapshot until the callback returns.
    pub(crate) fn read_snapshot<T>(
        &self,
        read: impl FnOnce(&SourceHistoryReader<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        self.sqlite_database().read(|connection| {
            read(&SourceHistoryReader {
                store: self,
                connection,
            })
        })
    }
}

impl SourceHistoryReader<'_> {
    pub(crate) fn load_facts_projection_revision(&self) -> io::Result<u64> {
        let database = self.store.sqlite_database();
        let connection = self.connection;
        let key = database.namespace(
            &self
                .store
                .profile_directory()
                .join(FACTS_QUERY_PUBLICATION_FILE),
        )?;
        Ok(database::state::<u64>(connection, &key)?.unwrap_or(0))
    }
    pub(crate) fn load_history_gc_projection_revision(&self) -> io::Result<u64> {
        let database = self.store.sqlite_database();
        let connection = self.connection;
        let key = database.namespace(
            &self
                .store
                .profile_directory()
                .join(GARBAGE_COLLECTION_PUBLICATION_FILE),
        )?;
        Ok(database::state::<u64>(connection, &key)?.unwrap_or(0))
    }
    pub(crate) fn list_source_metadata(&self) -> io::Result<Vec<SourceMetadata>> {
        let database = self.store.sqlite_database();
        let connection = self.connection;
        let prefix = format!("{}/", database.namespace(&self.store.sources_directory())?);
        let mut sources = Vec::new();
        let mut statement = connection.prepare("SELECT state_key,payload FROM history_state WHERE state_key>=?1 AND state_key<?2 AND substr(state_key,-12)='/source.json' ORDER BY state_key").map_err(database::sql_error)?;
        let mut rows = statement
            .query(rusqlite::params![&prefix, database::prefix_end(&prefix)])
            .map_err(database::sql_error)?;
        while let Some(row) = rows.next().map_err(database::sql_error)? {
            let key = row
                .get_ref(0)
                .map_err(database::sql_error)?
                .as_str()
                .map_err(|error| invalid_data(error.to_string()))?;
            let Some(relative) = key
                .strip_prefix(&prefix)
                .and_then(|value| value.strip_suffix("/source.json"))
            else {
                continue;
            };
            if relative.contains('/') {
                continue;
            }
            let source_id = relative
                .parse::<NodeId>()
                .map_err(|error| invalid_data(error.to_string()))?;
            if sources.len() >= MAX_HISTORY_QUERY_SOURCES {
                return Err(history_query_budget_exceeded("sources"));
            }
            let bytes = row
                .get_ref(1)
                .map_err(database::sql_error)?
                .as_blob()
                .map_err(|error| invalid_data(error.to_string()))?;
            if bytes.len() as u64 > MAX_METADATA_FILE_BYTES {
                return Err(invalid_data("source metadata exceeds its size budget"));
            }
            let envelope: SourceMetadataEnvelope =
                serde_json::from_slice(bytes).map_err(|error| invalid_data(error.to_string()))?;
            sources.push(
                self.store
                    .validate_sqlite_source_metadata(envelope, &source_id)?,
            );
        }
        sources.sort_by(|left, right| left.source_id().as_str().cmp(right.source_id().as_str()));
        Ok(sources)
    }
    pub(crate) fn load_local_observation_projection_revision(
        &self,
        identity: &SourceIdentity,
        redaction_profile: RedactionProfile,
    ) -> io::Result<u64> {
        self.store
            .sqlite_local_projection_revision(self.connection, identity, redaction_profile)
    }
    pub(crate) fn load_local_observation_snapshot_since_with_budget(
        &self,
        source_id: &NodeId,
        redaction_profile: RedactionProfile,
        since: UtcTimestamp,
        include_session_digests: bool,
        budget: &mut SourceHistoryReadBudget,
    ) -> io::Result<LocalObservationSnapshot> {
        self.store.sqlite_local_snapshot(
            self.connection,
            source_id,
            redaction_profile,
            since,
            include_session_digests,
            budget,
        )
    }
    pub(crate) fn load_account_since_with_budget(
        &self,
        since: UtcTimestamp,
        budget: &mut SourceHistoryReadBudget,
    ) -> io::Result<AccountHistoryData> {
        self.store
            .sqlite_account_since(self.connection, since, budget)
    }
    pub(crate) fn load_v2_summary_backfill_attempt(
        &self,
        redaction_profile: RedactionProfile,
        ownership_epoch: u64,
    ) -> io::Result<Option<V2SummaryBackfillAttempt>> {
        self.store
            .sqlite_backfill_attempt(self.connection, redaction_profile, ownership_epoch)
    }
    pub(crate) fn load_active_fact_set_with_budget(
        &self,
        source_id: &NodeId,
        redaction_profile: RedactionProfile,
        thread_id: &ThreadId,
        budget: &mut SourceHistoryReadBudget,
    ) -> io::Result<Option<ActiveFactSet>> {
        self.store.sqlite_load_active_fact_set_on(
            self.connection,
            source_id,
            redaction_profile,
            thread_id,
            budget,
        )
    }
}
