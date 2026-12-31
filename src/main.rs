use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::extract::State;
use axum::response::Html;
use axum::routing::get;
use axum::Router;
use chrono::{NaiveDate, TimeDelta, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;
use tokio_cron_scheduler::{Job, JobScheduler};
use tracing::{error, info, warn};

const MAX_SCHEDULABLE_POLL_SECONDS: u64 = i64::MAX as u64;

#[derive(Clone)]
struct AppConfig {
    bind_addr: SocketAddr,
    database_url: String,
    data_dir: String,
    fio_api_token: Option<String>,
    fio_poll_seconds: u64,
}

impl AppConfig {
    fn from_env() -> anyhow::Result<Self> {
        let bind_addr: SocketAddr = std::env::var("BIND_ADDR")
            .unwrap_or_else(|_| "0.0.0.0:8000".to_string())
            .parse()
            .context("Invalid BIND_ADDR")?;

        let database_url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "sqlite:///data/mark7g.db?mode=rwc".to_string());

        let data_dir = std::env::var("DATA_DIR").unwrap_or_else(|_| "/data".to_string());

        let fio_api_token = std::env::var("FIO_API_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let fio_poll_seconds = std::env::var("FIO_POLL_INTERVAL_SECONDS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(1800);

        Ok(Self {
            bind_addr,
            database_url,
            data_dir,
            fio_api_token,
            fio_poll_seconds,
        })
    }
}

#[derive(Clone)]
struct AppState {
    config: AppConfig,
    #[allow(dead_code)]
    db: SqlitePool,
    http: reqwest::Client,
}

#[derive(Debug, Deserialize)]
struct FioResponse {
    #[serde(rename = "accountStatement")]
    account_statement: FioStatement,
}

#[derive(Debug, Deserialize)]
struct FioStatement {
    #[serde(rename = "transactionList")]
    transaction_list: FioTransactionList,
}

#[derive(Debug, Deserialize)]
struct FioTransactionList {
    #[serde(default)]
    transaction: Vec<FioTransaction>,
}

#[derive(Debug, Deserialize, serde::Serialize)]
struct FioTransaction {
    #[serde(rename = "column22")]
    transaction_id: Option<FioValue<i64>>,
    #[serde(rename = "column0")]
    date: Option<FioValue<String>>,
    #[serde(rename = "column1")]
    amount: Option<FioValue<Decimal>>,
    #[serde(rename = "column2")]
    account_number: Option<FioValue<String>>,
    #[serde(rename = "column3")]
    bank_code: Option<FioValue<String>>,
    #[serde(rename = "column5")]
    variable_symbol: Option<FioValue<String>>,
    #[serde(rename = "column14")]
    currency: Option<FioValue<String>>,
    #[serde(rename = "column16")]
    message: Option<FioValue<String>>,
}

#[derive(Debug, Deserialize, serde::Serialize)]
struct FioValue<T> {
    value: Option<T>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mark_7_g=info,axum=info".into()),
        )
        .init();

    let config = AppConfig::from_env()?;
    std::fs::create_dir_all(format!("{}/invoices", config.data_dir))
        .context("Failed to create data directory")?;

    let db = SqlitePoolOptions::new()
        .max_connections(5)
        .connect(&config.database_url)
        .await
        .context("Failed to connect to SQLite database")?;

    // Run SQL migrations from ./migrations
    sqlx::migrate!("./migrations").run(&db).await?;

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("Failed to build HTTP client")?;

    let state = Arc::new(AppState {
        config: config.clone(),
        db,
        http,
    });

    start_background_jobs(state.clone()).await?;

    let app = Router::new()
        .route("/health", get(health_handler))
        .route("/", get(dashboard_handler))
        .with_state(state);

    info!(addr = %config.bind_addr, "Starting Mark 7-G server");
    let listener = tokio::net::TcpListener::bind(config.bind_addr)
        .await
        .context("Failed to bind TCP listener")?;

    axum::serve(listener, app)
        .await
        .context("Web server exited with error")?;

    Ok(())
}

async fn start_background_jobs(state: Arc<AppState>) -> anyhow::Result<()> {
    let scheduler = JobScheduler::new().await?;

    let interval = fio_poll_interval_seconds(state.config.fio_poll_seconds);

    let job_state = state.clone();
    let fio_job = Job::new_repeated_async(Duration::from_secs(interval), move |_uuid, _l| {
        let s = job_state.clone();
        Box::pin(async move {
            if let Err(err) = sync_fio_transactions(&s).await {
                error!(error = %err, "Fio sync job failed");
            }
        })
    })?;

    scheduler.add(fio_job).await?;
    scheduler.start().await?;

    // Run an initial sync shortly after startup if token is configured
    let initial_state = state.clone();
    tokio::spawn(async move {
        if let Err(err) = sync_fio_transactions(&initial_state).await {
            warn!(error = %err, "Initial Fio sync skipped or failed");
        }
    });

    Ok(())
}

fn fio_poll_interval_seconds(configured_seconds: u64) -> u64 {
    configured_seconds.clamp(1, MAX_SCHEDULABLE_POLL_SECONDS)
}

async fn sync_fio_transactions(state: &AppState) -> anyhow::Result<()> {
    let Some(token) = &state.config.fio_api_token else {
        info!("FIO_API_TOKEN not set; skipping Fio sync");
        return Ok(());
    };

    let today = Utc::now().date_naive();
    // Fio allows data up to 90 days old without strong auth; 89 days gives a safe margin.
    let from_date = today - TimeDelta::days(89);

    let url = format!(
        "https://fioapi.fio.cz/v1/rest/periods/{}/{}/{}/transactions.json",
        token,
        from_date.format("%Y-%m-%d"),
        today.format("%Y-%m-%d")
    );

    let resp = state
        .http
        .get(&url)
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Fio API request failed"))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let preview: String = body.trim().chars().take(400).collect();
        anyhow::bail!("Fio API returned status {} with body: {}", status, preview);
    }

    let payload: FioResponse = resp
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("Failed to parse Fio API JSON response"))?;

    let count = payload.account_statement.transaction_list.transaction.len();
    info!(
        fetched_transactions = count,
        from_date = %from_date,
        to_date = %today,
        "Fetched transactions from Fio API"
    );

    let mut inserted = 0u64;

    for tx in payload.account_statement.transaction_list.transaction {
        let raw_json = serde_json::to_string(&tx)?;

        let Some(fio_tx_id) = tx.transaction_id.and_then(|v| v.value) else {
            warn!("Skipping Fio transaction without column22 transaction_id");
            continue;
        };

        let Some(amount) = tx.amount.and_then(|v| v.value) else {
            warn!(fio_tx_id, "Skipping Fio transaction without amount");
            continue;
        };

        let date_raw = tx.date.and_then(|v| v.value).unwrap_or_default();
        let booking_date = date_raw
            .trim()
            .get(..10)
            .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
            .map(|d| d.to_string())
            .unwrap_or_else(|| date_raw.trim().to_string());

        let currency = tx
            .currency
            .and_then(|v| v.value)
            .unwrap_or_else(|| "CZK".to_string());
        let counterparty_account = tx.account_number.and_then(|v| v.value);
        let counterparty_bank_code = tx.bank_code.and_then(|v| v.value);
        let variable_symbol = tx.variable_symbol.and_then(|v| v.value);
        let message = tx.message.and_then(|v| v.value);

        let res = sqlx::query(
            r#"
            INSERT INTO bank_transactions (
                fio_tx_id,
                booking_date,
                amount,
                currency,
                counterparty_account,
                counterparty_bank_code,
                variable_symbol,
                message,
                raw_json
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(fio_tx_id) DO NOTHING
            "#,
        )
        .bind(fio_tx_id)
        .bind(&booking_date)
        .bind(amount.to_string())
        .bind(&currency)
        .bind(counterparty_account)
        .bind(counterparty_bank_code)
        .bind(variable_symbol)
        .bind(message)
        .bind(&raw_json)
        .execute(&state.db)
        .await?;

        inserted += res.rows_affected();

        info!(
            fetched_transactions = count,
            newly_inserted = inserted,
            "Fio sync completed"
        );
    }

    Ok(())
}

async fn health_handler() -> &'static str {
    "ok"
}

async fn dashboard_handler(State(_state): State<Arc<AppState>>) -> Html<&'static str> {
    Html(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Mark 7-G — Accountant View</title>
</head>
<body>
  <h1>Mark 7-G</h1>
  <p>Service is running. Database, Fio sync, invoice ingestion, and reconciliation modules are being wired up.</p>
</body>
</html>"#,
    )
}

#[cfg(test)]
mod tests {
    use super::{fio_poll_interval_seconds, MAX_SCHEDULABLE_POLL_SECONDS};

    #[test]
    fn preserves_fio_poll_seconds_precision() {
        assert_eq!(fio_poll_interval_seconds(90), 90);
    }

    #[test]
    fn normalizes_zero_to_one_second() {
        assert_eq!(fio_poll_interval_seconds(0), 1);
    }

    #[test]
    fn clamps_values_above_scheduler_limit() {
        assert_eq!(
            fio_poll_interval_seconds(MAX_SCHEDULABLE_POLL_SECONDS.saturating_add(1)),
            MAX_SCHEDULABLE_POLL_SECONDS
        );
    }
}
