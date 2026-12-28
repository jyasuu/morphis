use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

use crate::config::DatabaseConfig;

/// Connect the pool. `statement_timeout_ms` (from `limits.query_timeout_ms`)
/// is applied to every pooled connection as Postgres `statement_timeout`, so
/// a runaway query is cancelled server-side — the wall-clock timeout alone
/// only stops waiting for it. 0 disables it (maintenance CLI paths pass 0:
/// migrations may legitimately run longer than a query budget).
///
/// Every pooled connection also pins the session `TimeZone` to UTC: that is
/// what defines `date_time` semantics. A naive input (`2026-01-01T12:00:00`)
/// is read as UTC and `timestamptz` values read back with a `+00:00` offset,
/// regardless of the database's configured timezone — otherwise the same
/// request would mean different instants on differently configured servers.
/// (`timestamp without time zone` columns keep their naive wall-clock values;
/// comparing them against an offset-bearing input treats the stored value as
/// UTC.)
pub async fn connect(config: &DatabaseConfig, statement_timeout_ms: u64) -> anyhow::Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(config.max_connections)
        .acquire_timeout(Duration::from_secs(5))
        .after_connect(move |conn, _meta| {
            Box::pin(async move {
                sqlx::query("SET TIME ZONE 'UTC'")
                    .execute(&mut *conn)
                    .await?;
                if statement_timeout_ms > 0 {
                    // Integer from config, never user input: safe to inline.
                    sqlx::query(&format!("SET statement_timeout = {statement_timeout_ms}"))
                        .execute(conn)
                        .await?;
                }
                Ok(())
            })
        })
        .connect(&config.url)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Failed to connect to PostgreSQL");
            e
        })?;

    tracing::info!(
        max_connections = config.max_connections,
        statement_timeout_ms,
        "Connected to PostgreSQL database"
    );
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real-PG: the pooled connection must carry statement_timeout so a
    /// pg_sleep past the budget is cancelled by the server (57014), not
    /// merely abandoned by the client. Env-gated like the schema tests.
    #[tokio::test]
    async fn statement_timeout_cancels_server_side_against_real_pg() {
        let Ok(url) = std::env::var("MORPHIS_TEST_PG_URL") else {
            return;
        };
        let cfg = DatabaseConfig {
            url,
            max_connections: 2,
        };
        let pool = connect(&cfg, 200).await.unwrap();
        let shown: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(shown, "200ms");
        let err = sqlx::query("SELECT pg_sleep(5)")
            .execute(&pool)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("statement timeout"),
            "expected server-side cancellation, got: {err}"
        );
        // 0 disables: no timeout set.
        let pool = connect(&cfg, 0).await.unwrap();
        let shown: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(shown, "0");
    }

    /// Real-PG: the session TimeZone is pinned to UTC even when the
    /// database default is not, so naive `date_time` inputs mean UTC and
    /// `timestamptz` reads carry `+00` on any server configuration.
    #[tokio::test]
    async fn session_timezone_pinned_to_utc_against_real_pg() {
        let Ok(url) = std::env::var("MORPHIS_TEST_PG_URL") else {
            return;
        };
        let cfg = DatabaseConfig {
            url,
            max_connections: 2,
        };
        // Make the database default non-UTC; new sessions would inherit it.
        let admin = connect(&cfg, 0).await.unwrap();
        let db: String = sqlx::query_scalar("SELECT current_database()")
            .fetch_one(&admin)
            .await
            .unwrap();
        sqlx::query(&format!(
            "ALTER DATABASE \"{db}\" SET timezone = 'Asia/Taipei'"
        ))
        .execute(&admin)
        .await
        .unwrap();
        let pool = connect(&cfg, 0).await.unwrap();
        let tz: String = sqlx::query_scalar("SHOW TimeZone")
            .fetch_one(&pool)
            .await
            .unwrap();
        let naive: String = sqlx::query_scalar("SELECT '2026-01-01 12:00:00'::timestamptz::text")
            .fetch_one(&pool)
            .await
            .unwrap();
        sqlx::query(&format!("ALTER DATABASE \"{db}\" RESET timezone"))
            .execute(&admin)
            .await
            .unwrap();
        assert_eq!(tz, "UTC");
        assert_eq!(naive, "2026-01-01 12:00:00+00");
    }
}
