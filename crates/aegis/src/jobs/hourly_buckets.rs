//! Drain pending requests in two passes. Usage and guardrail buckets are sums,
//! so they fill from the newest request back and recent charts return first.
//! Tool buckets count a replayed call in the first request that carried it, so
//! they follow in start order, one hour at a time. Request stamps are durable
//! checkpoints; a restart resumes where each pass stopped.
use crate::{db::begin_immediate, tool_usage_hourly, usage_hourly};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, TransactionTrait};
use std::time::{Duration, Instant};

const GENERATION: &str = "hourly_buckets_generation_v2";
const USAGE_BATCH: usize = 128;
const TOOL_BATCH: usize = 32;

/// Invalidate in the same transaction that relabels counted requests. The
/// worker discards prepared reads from an older generation before committing.
/// Pricing a counted request needs no rebuild; it adds to the buckets instead.
pub async fn invalidate(database: &impl ConnectionTrait) -> Result<(), DbErr> {
    database
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "DELETE FROM background_jobs WHERE name = ?",
            [GENERATION.into()],
        ))
        .await?;
    Ok(())
}

async fn generation(database: &impl ConnectionTrait) -> Result<Option<String>, DbErr> {
    database
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT completed_at FROM background_jobs WHERE name = ?",
            [GENERATION.into()],
        ))
        .await?
        .map(|r| r.try_get_by_index(0))
        .transpose()
}

async fn initialize(database: &DatabaseConnection) -> Result<(), DbErr> {
    if generation(database).await?.is_some() {
        return Ok(());
    }
    let tx = begin_immediate(database).await?;
    if generation(&tx).await?.is_none() {
        // Also repairs a deployment interrupted after writing only some of the
        // old migration's buckets. No payload scans happen while holding this lock.
        for sql in [
            "DELETE FROM gateway_tool_usage_hourly",
            "DELETE FROM gateway_tool_calls_seen",
            "DELETE FROM gateway_usage_hourly",
            "DELETE FROM gateway_guardrails_hourly",
            "DELETE FROM gateway_guardrail_detectors_hourly",
            "DELETE FROM gateway_guardrail_values_hourly",
            "UPDATE gateway_requests SET aggregated_at = NULL, tools_aggregated_at = NULL",
        ] {
            tx.execute_unprepared(sql).await?;
        }
        tx.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO background_jobs (name, completed_at) VALUES (?, ?)",
            [
                GENERATION.into(),
                chrono::Utc::now()
                    .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
                    .into(),
            ],
        ))
        .await?;
        tracing::info!("hourly bucket rebuild initialized");
    }
    tx.commit().await
}

pub async fn run(database: &DatabaseConnection) {
    loop {
        let delay = match batch(database).await {
            Ok(0) => Duration::from_secs(1),
            Ok(_) => Duration::from_millis(100),
            Err(error) => {
                tracing::error!(%error, "hourly bucket batch failed; retrying in five seconds");
                Duration::from_secs(5)
            }
        };
        tokio::time::sleep(delay).await;
    }
}

pub(crate) async fn batch(database: &DatabaseConnection) -> Result<u64, DbErr> {
    initialize(database).await?;
    match usage_batch(database).await? {
        0 => tool_batch(database).await,
        counted => Ok(counted),
    }
}

/// Opens no payloads, so a whole batch shares one transaction. The index is
/// named because SQLite otherwise picks the one on `started_at` at this limit,
/// and reads every request to find that none is pending.
async fn usage_batch(database: &DatabaseConnection) -> Result<u64, DbErr> {
    let rows = database
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            format!(
                "SELECT id FROM gateway_requests INDEXED BY ix_gateway_requests_unaggregated \
                 WHERE completed_at IS NOT NULL AND aggregated_at IS NULL \
                 ORDER BY started_at DESC, id DESC LIMIT {USAGE_BATCH}"
            ),
        ))
        .await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let started = Instant::now();
    let mut processed = 0;
    let tx = begin_immediate(database).await?;
    for row in rows {
        let id: String = row.try_get("", "id")?;
        processed += usage_hourly::aggregate(&tx, Some(&id)).await?;
    }
    tx.commit().await?;
    tracing::info!(
        processed,
        elapsed_ms = started.elapsed().as_millis(),
        "hourly usage batch committed"
    );
    Ok(processed)
}

async fn tool_batch(database: &DatabaseConnection) -> Result<u64, DbErr> {
    let rows = database
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            format!(
                "SELECT id, strftime('%Y-%m-%dT%H:00:00.000Z', started_at) hour \
                 FROM gateway_requests \
                 WHERE completed_at IS NOT NULL AND tools_aggregated_at IS NULL \
                 ORDER BY started_at, id LIMIT {TOOL_BATCH}"
            ),
        ))
        .await?;
    let Some(first) = rows.first() else {
        return Ok(0);
    };
    let hour: String = first.try_get("", "hour")?;
    let started = Instant::now();
    let mut processed = 0;
    for row in rows {
        if row.try_get::<String>("", "hour")? != hour {
            break;
        }
        let id: String = row.try_get("", "id")?;
        if process(database, &id).await? {
            processed += 1;
        }
        // Release the connection and writer permit between every request.
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tracing::info!(%hour, processed, elapsed_ms = started.elapsed().as_millis(),
                   "hourly tool batch committed");
    Ok(processed)
}

async fn process(database: &DatabaseConnection, id: &str) -> Result<bool, DbErr> {
    let snapshot = database.begin().await?;
    let expected = generation(&snapshot).await?;
    if expected.is_none() {
        snapshot.rollback().await?;
        return Ok(false);
    }
    let cost = cost(&snapshot, id).await?;
    let prepared = tool_usage_hourly::prepare(&snapshot, id).await?;
    snapshot.commit().await?;
    apply_prepared(database, id, expected, cost, prepared).await
}

async fn cost(database: &impl ConnectionTrait, id: &str) -> Result<Option<i64>, DbErr> {
    Ok(database
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT cost_nanodollars FROM gateway_usage WHERE request_id = ?",
            [id.into()],
        ))
        .await?
        .map(|row| row.try_get_by_index::<Option<i64>>(0))
        .transpose()?
        .flatten())
}

async fn apply_prepared(
    database: &DatabaseConnection,
    id: &str,
    expected: Option<String>,
    expected_cost: Option<i64>,
    prepared: tool_usage_hourly::Prepared,
) -> Result<bool, DbErr> {
    let tx = begin_immediate(database).await?;
    // A request priced since the snapshot was read would be counted without
    // its cost, and the pricing left it to this worker. Read it again.
    if generation(&tx).await? != expected || cost(&tx, id).await? != expected_cost {
        tx.rollback().await?;
        return Ok(false);
    }
    let row = tx.query_one_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "SELECT tools_aggregated_at FROM gateway_requests WHERE id = ? AND completed_at IS NOT NULL",
        [id.into()],
    )).await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(false);
    };
    if row.try_get_by_index::<Option<String>>(0)?.is_none() {
        prepared.apply(&tx, id).await?;
    }
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm_migration::MigratorTrait;

    /// Ids stamped in `column`, in start order.
    async fn stamped(database: &DatabaseConnection, column: &str) -> Vec<String> {
        database
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                format!(
                    "SELECT id FROM gateway_requests WHERE {column} IS NOT NULL ORDER BY started_at"
                ),
            ))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get_by_index(0).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn usage_fills_from_the_newest_request_and_tools_follow_from_the_oldest() {
        use sea_orm_migration::MigratorTrait;

        let database = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        crate::migration::Migrator::up(&database, None)
            .await
            .unwrap();
        let total = USAGE_BATCH + 2;
        for n in 0..total {
            let started = format!("2026-09-01T{:02}:{:02}:00.000Z", n / 60, n % 60);
            database.execute_unprepared(&format!(
                "INSERT INTO gateway_requests(id,request_id,provider,protocol,method,endpoint,started_at,completed_at,request_bytes,response_bytes,client_disconnected) \
                 VALUES('r{n:03}','r{n:03}','claude','anthropic_messages','POST','/v1/messages','{started}','{started}',0,0,FALSE)"
            )).await.unwrap();
        }

        assert_eq!(batch(&database).await.unwrap(), USAGE_BATCH as u64);
        let usage = stamped(&database, "aggregated_at").await;
        assert_eq!(usage.first().unwrap(), "r002", "the two oldest wait");
        assert!(stamped(&database, "tools_aggregated_at").await.is_empty());

        assert_eq!(batch(&database).await.unwrap(), 2);
        assert_eq!(stamped(&database, "aggregated_at").await.len(), total);

        assert_eq!(batch(&database).await.unwrap(), TOOL_BATCH as u64);
        let tools = stamped(&database, "tools_aggregated_at").await;
        assert_eq!(tools.first().unwrap(), "r000");
        assert_eq!(tools.last().unwrap(), "r031");
    }

    #[tokio::test]
    async fn a_writer_can_run_during_preparation_and_invalidation_discards_the_snapshot() {
        let path = std::env::temp_dir().join(format!("aegis-buckets-{}.db", uuid::Uuid::new_v4()));
        let database = crate::db::connect(&format!("sqlite://{}?mode=rwc", path.display()))
            .await
            .unwrap();
        database.execute_unprepared(
            "INSERT INTO gateway_requests(id,request_id,provider,protocol,method,endpoint,started_at,completed_at,request_bytes,response_bytes,client_disconnected) \
             VALUES('a','a','claude','anthropic_messages','POST','/v1/messages','2026-09-01T10:00:00Z','2026-09-01T10:01:00Z',0,0,FALSE)"
        ).await.unwrap();
        initialize(&database).await.unwrap();
        let snapshot = database.begin().await.unwrap();
        let expected = generation(&snapshot).await.unwrap();
        let prepared = tool_usage_hourly::prepare(&snapshot, "a").await.unwrap();
        // A read snapshot must not reserve SQLite's writer while payload joins run.
        tokio::time::timeout(Duration::from_secs(2), async {
            let tx = begin_immediate(&database).await.unwrap();
            invalidate(&tx).await.unwrap();
            tx.commit().await.unwrap();
        })
        .await
        .expect("WAL readers must allow a concurrent writer");
        snapshot.commit().await.unwrap();
        assert!(
            !apply_prepared(&database, "a", expected, None, prepared)
                .await
                .unwrap()
        );
        assert_eq!(batch(&database).await.unwrap(), 1, "usage");
        assert_eq!(batch(&database).await.unwrap(), 1, "tools");
        assert_eq!(batch(&database).await.unwrap(), 0);
        database.close().await.unwrap();
        let database = crate::db::connect(&format!("sqlite://{}?mode=rwc", path.display()))
            .await
            .unwrap();
        assert_eq!(
            batch(&database).await.unwrap(),
            0,
            "reopening resumes the durable checkpoint"
        );
        database.close().await.unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn a_request_priced_after_its_snapshot_is_read_again() {
        let database = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        crate::migration::Migrator::up(&database, None)
            .await
            .unwrap();
        database.execute_unprepared(
            "INSERT INTO gateway_requests(id,request_id,provider,protocol,method,endpoint,started_at,completed_at,request_bytes,response_bytes,client_disconnected) \
             VALUES('a','a','claude','anthropic_messages','POST','/v1/messages','2026-09-01T10:00:00Z','2026-09-01T10:01:00Z',0,0,FALSE); \
             INSERT INTO gateway_usage(request_id,input_tokens,output_tokens) VALUES('a',1,1)"
        ).await.unwrap();
        initialize(&database).await.unwrap();
        let expected = generation(&database).await.unwrap();
        let prepared = tool_usage_hourly::prepare(&database, "a").await.unwrap();
        database
            .execute_unprepared("UPDATE gateway_usage SET cost_nanodollars = 5")
            .await
            .unwrap();

        assert!(
            !apply_prepared(&database, "a", expected, None, prepared)
                .await
                .unwrap()
        );
        assert!(process(&database, "a").await.unwrap());
    }
}
