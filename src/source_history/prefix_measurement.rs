use super::{FACT_RECORD_USAGE, FACT_STATE_USAGE};
use crate::source_history::{RedactionProfile, database};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, MAIN_DB, Statement, StatementStatus, ToSql};
use std::fs::OpenOptions;
use std::io::{Cursor, Read};
use std::path::Path;
use std::time::Instant;

// The caller supplies an offline SQLite backup on Unix. Windows can also freeze
// a checkpointed database while copying it into RAM (no write/delete sharing).
fn read_snapshot(path: &Path) -> Result<Connection> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
    }
    let mut file = options
        .open(path)
        .context("cannot read a stable database image")?;
    for suffix in ["-wal", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        ensure!(
            !Path::new(&sidecar).try_exists()?,
            "a journal exists; supply a SQLite backup"
        );
    }
    let size = usize::try_from(file.metadata()?.len())?;
    let mut header = [0; 100];
    file.read_exact(&mut header)?;
    ensure!(
        &header[..16] == b"SQLite format 3\0",
        "expected a SQLite image"
    );
    ensure!(
        matches!((header[18], header[19]), (1, 1) | (2, 2)),
        "unsupported database header"
    );
    // sqlite3_deserialize cannot open a WAL-mode image. An offline checkpoint has
    // no WAL pages, so set rollback journal mode in the in-memory header only.
    header[18..20].fill(1);
    let mut connection = Connection::open_in_memory()?;
    connection.deserialize_read_exact(MAIN_DB, Cursor::new(header).chain(file), size, true)?;
    connection.execute_batch(
        "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; BEGIN",
    )?;
    let app_id: i64 = connection.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    ensure!(
        (app_id, version) == (0x4355_4d48, 2),
        "expected a v2 monitor database"
    );
    Ok(connection)
}

struct Query<'a> {
    sql: &'a str,
    parameters: &'a [&'a dyn ToSql],
}

fn execute(
    statement: &mut Statement<'_>,
    parameters: &[&dyn ToSql],
    aggregate: bool,
) -> Result<(i64, i64)> {
    if aggregate {
        return Ok(statement.query_row(parameters, |row| Ok((row.get(0)?, row.get(1)?)))?);
    }
    let mut rows = statement.query(parameters)?;
    let mut count = 0;
    while rows.next()?.is_some() {
        count += 1;
    }
    Ok((count, 0))
}

fn compare(
    connection: &Connection,
    name: &str,
    queries: [Query<'_>; 2],
    aggregate: bool,
) -> Result<()> {
    let mut reports = Vec::new();
    for query in &queries {
        let mut explain = connection.prepare(&format!("EXPLAIN QUERY PLAN {}", query.sql))?;
        let plan = explain
            .query_map(query.parameters, |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join(" + ");
        let mut statement = connection.prepare(query.sql)?;
        let result = execute(&mut statement, query.parameters, aggregate)?;
        reports.push((statement, plan, result, Vec::new(), 0));
    }
    ensure!(reports[0].2 == reports[1].2, "query results differ");
    for round in 0..15 {
        for slot in [round % 2, 1 - round % 2] {
            let (statement, _, expected, times, steps) = &mut reports[slot];
            statement.reset_status(StatementStatus::VmStep);
            let start = Instant::now();
            let result = execute(statement, queries[slot].parameters, aggregate)?;
            times.push(start.elapsed().as_nanos());
            ensure!(result == *expected, "inconsistent snapshot");
            *steps = statement.get_status(StatementStatus::VmStep);
        }
    }
    for (variant, (_, plan, output, mut times, steps)) in
        ["before", "after"].into_iter().zip(reports)
    {
        times.sort_unstable();
        eprintln!(
            "{name} {variant}: aggregate={output:?} vm={steps} median_ns={} p95_ns={} plan={plan}",
            times[7], times[14]
        );
    }
    Ok(())
}

#[test]
fn fact_cap_range_counts_only_selected_generations_and_excludes_gc() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    connection.execute_batch("CREATE TABLE history_records(namespace TEXT, payload BLOB)")?;
    for (namespace, size) in [
        ("local/facts/a", 8),
        ("local/facts/a", 1),
        ("local/facts/b", 3),
        ("local/facts/c", 5),
        ("local/facts", 13),
        ("local/facts0/a", 21),
        ("local/buckets", 34),
        ("other/facts/a", 55),
    ] {
        connection.execute(
            "INSERT INTO history_records VALUES (?1,zeroblob(?2))",
            rusqlite::params![namespace, size],
        )?;
    }
    for (exempt, expected) in [("", (17, 3)), ("local/facts/b", (14, 2))] {
        let result: (i64, i64) = connection.query_row(
            FACT_RECORD_USAGE,
            ["local/facts/", "local/facts0", exempt],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(result, expected);
    }
    Ok(())
}

#[test]
#[ignore = "opt-in: reads an explicitly selected, checkpointed SQLite snapshot into RAM"]
fn real_snapshot_prefix_measurement() -> Result<()> {
    let path = std::env::var_os("CODEX_USAGE_MONIT_SQLITE_BENCHMARK_SNAPSHOT")
        .context("set CODEX_USAGE_MONIT_SQLITE_BENCHMARK_SNAPSHOT")?;
    let connection = read_snapshot(Path::new(&path))?;
    let counts: (i64, i64, i64) = connection.query_row("SELECT (SELECT count(*) FROM history_state),count(*),count(DISTINCT namespace) FROM history_records", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    let mut statement = connection.prepare("SELECT substr(state_key,1,length(state_key)-11) FROM history_state WHERE state_key>='sources/' AND state_key<'sources0' AND substr(state_key,-12)='/source.json' ORDER BY state_key")?;
    let roots = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    eprintln!(
        "SQLite {} states={} records={} record_namespaces={} sources={} (15 warm pairs)",
        rusqlite::version(),
        counts.0,
        counts.1,
        counts.2,
        roots.len()
    );
    let profile_id = database::state::<String>(&connection, "database/profile")?
        .context("missing database profile")?;
    for (index, source) in roots.iter().enumerate() {
        let source_id = source
            .strip_prefix("sources/")
            .and_then(|id| id.strip_suffix('/'))
            .context("invalid source namespace")?;
        for profile in [RedactionProfile::Redacted, RedactionProfile::PreviewEnabled] {
            let root = format!("{source}{}/", profile.directory_name());
            let end = database::prefix_end(&root);
            let catalog = format!("{root}remote-history-v1/generations/");
            let ingest = format!(
                "remote-ingest/{profile_id}/{}/{source_id}/",
                profile.directory_name()
            );
            for (label, prefix, columns, query) in [
                (
                    "catalog",
                    &catalog,
                    "state_key",
                    database::STATE_KEYS_BY_PREFIX,
                ),
                (
                    "ingest",
                    &ingest,
                    "state_key,payload",
                    database::STATES_BY_PREFIX,
                ),
            ] {
                let original = format!(
                    "SELECT {columns} FROM history_state WHERE substr(state_key,1,length(?1))=?1 ORDER BY state_key"
                );
                let limit = database::prefix_end(prefix);
                compare(
                    &connection,
                    &format!("source-{index} {} {label}", profile.directory_name()),
                    [
                        Query {
                            sql: &original,
                            parameters: &[prefix],
                        },
                        Query {
                            sql: query,
                            parameters: &[prefix, &limit],
                        },
                    ],
                    false,
                )?;
            }
            let rows: i64 = connection.query_row(
                "SELECT count(*) FROM history_records WHERE namespace>=?1 AND namespace<?2",
                [&root, end.as_ref().unwrap()],
                |row| row.get(0),
            )?;
            if rows == 0 {
                continue;
            }
            let facts = format!("{root}facts/");
            let facts_end = database::prefix_end(&facts);
            let (state_bytes, state_entries): (i64, i64) =
                connection.query_row(FACT_STATE_USAGE, rusqlite::params![&root, &end], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
            eprintln!(
                "source-{index} {} source_records={rows} fact_state_bytes={state_bytes} fact_state_entries={state_entries}",
                profile.directory_name()
            );
            let original = "SELECT COALESCE(sum(length(payload)),0),count(DISTINCT namespace) FROM history_records WHERE namespace>=?1 AND namespace<?3 AND substr(namespace,length(?1)+1,6)='facts/' AND namespace<>?2";
            compare(
                &connection,
                &format!("source-{index} {} fact-cap", profile.directory_name()),
                [
                    Query {
                        sql: original,
                        parameters: &[&root, &"", &end],
                    },
                    Query {
                        sql: FACT_RECORD_USAGE,
                        parameters: &[&facts, &facts_end, &""],
                    },
                ],
                true,
            )?;
        }
    }
    Ok(())
}
