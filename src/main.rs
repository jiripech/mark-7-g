use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::extract::{Multipart, Path as AxumPath, State};
use axum::http::{header, StatusCode};
use axum::response::Html;
use axum::routing::{delete, get};
use axum::{Json, Router};
use chrono::{NaiveDate, TimeDelta, Utc};
use chrono_tz::Europe::Prague;
use regex::Regex;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_cron_scheduler::{Job, JobScheduler};
use tokio_rustls::TlsConnector;
use tower_http::cors::{Any, CorsLayer};
use tracing::{error, info, warn};
use uuid::Uuid;

const MAX_SCHEDULABLE_POLL_SECONDS: u64 = i64::MAX as u64;
const MAX_UPLOAD_FILE_BYTES: usize = 20 * 1024 * 1024;

#[derive(Clone)]
struct AppConfig {
    bind_addr: SocketAddr,
    database_url: String,
    data_dir: String,
    fio_api_token: Option<String>,
    fio_poll_seconds: u64,
    imap_host: Option<String>,
    imap_port: u16,
    imap_user: Option<String>,
    imap_password: Option<String>,
    smtp_host: Option<String>,
    smtp_port: u16,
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

        let imap_host = env_optional("IMAP_HOST");
        let imap_port = env_u16("IMAP_PORT", 993);
        let imap_user = env_optional("IMAP_USER");
        let imap_password = std::env::var("IMAP_PASSWORD")
            .ok()
            .filter(|value| !value.is_empty());
        let smtp_host = env_optional("SMTP_HOST");
        let smtp_port = env_u16("SMTP_PORT", 587);

        Ok(Self {
            bind_addr,
            database_url,
            data_dir,
            fio_api_token,
            fio_poll_seconds,
            imap_host,
            imap_port,
            imap_user,
            imap_password,
            smtp_host,
            smtp_port,
        })
    }
}

fn env_optional(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_u16(name: &str, default: u16) -> u16 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[derive(Clone)]
struct AppState {
    config: AppConfig,
    #[allow(dead_code)]
    db: SqlitePool,
    http: reqwest::Client,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ExpenseCategory {
    OverheadCosts,
    AdvanceSettlement,
    DirectProductionCosts,
    VariousAssets,
}

impl ExpenseCategory {
    fn as_str(self) -> &'static str {
        match self {
            Self::OverheadCosts => "overhead_costs",
            Self::AdvanceSettlement => "advance_settlement",
            Self::DirectProductionCosts => "direct_production_costs",
            Self::VariousAssets => "various_assets",
        }
    }

    fn from_db(value: &str) -> Self {
        match value {
            "advance_settlement" => Self::AdvanceSettlement,
            "direct_production_costs" => Self::DirectProductionCosts,
            "various_assets" => Self::VariousAssets,
            _ => Self::OverheadCosts,
        }
    }

    fn detect(filename: &str, extracted_text: Option<&str>) -> Self {
        let text = format!(
            "{} {}",
            filename.to_lowercase(),
            extracted_text.unwrap_or("").to_lowercase()
        );

        if ["zaloha", "záloha", "advance", "vyuctovani", "vyúčtování"]
            .iter()
            .any(|keyword| text.contains(keyword))
        {
            return Self::AdvanceSettlement;
        }
        if ["material", "materiál", "production", "vyroba", "výroba"]
            .iter()
            .any(|keyword| text.contains(keyword))
        {
            return Self::DirectProductionCosts;
        }
        if [
            "asset",
            "equipment",
            "laptop",
            "computer",
            "vehicle",
            "stroj",
            "nastroj",
        ]
        .iter()
        .any(|keyword| text.contains(keyword))
        {
            return Self::VariousAssets;
        }

        Self::OverheadCosts
    }

    fn account_code(self) -> &'static str {
        match self {
            Self::OverheadCosts => "518000",
            Self::AdvanceSettlement => "314000",
            Self::DirectProductionCosts => "501000",
            Self::VariousAssets => "042000",
        }
    }
}

#[derive(Serialize)]
struct ApiError {
    error: String,
}

#[derive(Serialize)]
struct UploadBatchResponse {
    uploaded: Vec<UploadedDocumentResult>,
}

#[derive(Serialize)]
struct UploadedDocumentResult {
    document_id: i64,
    entry_id: i64,
    filename: String,
    issue_date: Option<String>,
    booking_date: String,
    category: ExpenseCategory,
    status: &'static str,
}

#[derive(Serialize)]
struct AccountResponse {
    code: String,
    name: String,
    category: ExpenseCategory,
    is_active: bool,
}

#[derive(Deserialize)]
struct UpsertAccountRequest {
    code: String,
    name: String,
    category: ExpenseCategory,
    is_active: Option<bool>,
}

#[derive(Serialize)]
struct JournalEntrySummary {
    entry_id: i64,
    document_id: i64,
    entry_date: String,
    description: String,
    status: String,
    source_filename: String,
    category: ExpenseCategory,
}

#[derive(Deserialize)]
struct JournalListQuery {
    status: Option<String>,
}

#[derive(Deserialize)]
struct ReplaceLinesRequest {
    entry_date: Option<String>,
    lines: Vec<LineInput>,
}

#[derive(Deserialize)]
struct LineInput {
    account_code: String,
    side: String,
    amount_minor: i64,
    currency: Option<String>,
    line_description: Option<String>,
}

#[derive(Serialize)]
struct JournalLinesResponse {
    entry_id: i64,
    status: String,
}

#[derive(Serialize)]
struct JournalEntryDetail {
    entry_id: i64,
    document_id: i64,
    entry_date: String,
    description: String,
    status: String,
    lines: Vec<JournalLineDetail>,
}

#[derive(Serialize)]
struct JournalLineDetail {
    id: i64,
    account_code: String,
    side: String,
    amount_minor: i64,
    currency: String,
    line_description: String,
}

type ApiResult<T> = Result<(StatusCode, Json<T>), (StatusCode, Json<ApiError>)>;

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
    std::fs::create_dir_all(format!("{}/uploads", config.data_dir))
        .context("Failed to create upload directory")?;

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

    seed_chart_of_accounts(&state.db).await?;
    start_background_jobs(state.clone()).await?;

    let app = build_app(state);

    info!(addr = %config.bind_addr, "Starting Mark 7-G server");
    let listener = tokio::net::TcpListener::bind(config.bind_addr)
        .await
        .context("Failed to bind TCP listener")?;

    check_mail_servers_after_startup(&config).await;

    axum::serve(listener, app)
        .await
        .context("Web server exited with error")?;

    Ok(())
}

async fn check_mail_servers_after_startup(config: &AppConfig) {
    let config = config.clone();
    tokio::spawn(async move {
        run_mail_server_checks(&config).await;
    });
}

async fn run_mail_server_checks(config: &AppConfig) {
    let timeout = Duration::from_secs(5);

    let imap_check = async {
        let (Some(host), Some(user), Some(password)) = (
            config.imap_host.as_deref(),
            config.imap_user.as_deref(),
            config.imap_password.as_deref(),
        ) else {
            info!(
                service = "imap",
                "IMAP availability check skipped: configuration incomplete"
            );
            return;
        };

        match check_imap_server(host, config.imap_port, user, password, timeout).await {
            Ok(()) => info!(
                service = "imap",
                host = %host,
                port = config.imap_port,
                "IMAP availability check succeeded"
            ),
            Err(error) => warn!(
                service = "imap",
                host = %host,
                port = config.imap_port,
                error = %error,
                "IMAP availability check failed"
            ),
        }
    };

    let smtp_check = async {
        let Some(host) = config.smtp_host.as_deref() else {
            info!(
                service = "smtp",
                "SMTP availability check skipped: configuration incomplete"
            );
            return;
        };

        match check_smtp_server(host, config.smtp_port, timeout).await {
            Ok(()) => info!(
                service = "smtp",
                host = %host,
                port = config.smtp_port,
                "SMTP availability check succeeded"
            ),
            Err(error) => warn!(
                service = "smtp",
                host = %host,
                port = config.smtp_port,
                error = %error,
                "SMTP availability check failed"
            ),
        }
    };

    tokio::join!(imap_check, smtp_check);
}

async fn check_imap_server(
    host: &str,
    port: u16,
    user: &str,
    password: &str,
    timeout: Duration,
) -> anyhow::Result<()> {
    tokio::time::timeout(timeout, async {
        let tcp = TcpStream::connect((host, port))
            .await
            .with_context(|| format!("Could not connect to IMAP server {host}:{port}"))?;

        if port == 993 {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let tls_config = rustls::ClientConfig::builder_with_provider(
                rustls::crypto::aws_lc_rs::default_provider().into(),
            )
            .with_safe_default_protocol_versions()
            .context("Could not configure IMAP TLS protocol versions")?
            .with_root_certificates(roots)
            .with_no_client_auth();
            let connector = TlsConnector::from(Arc::new(tls_config));
            let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
                .context("Invalid IMAP TLS server name")?;
            let tls = connector
                .connect(server_name, tcp)
                .await
                .context("Could not establish IMAP TLS connection")?;
            imap_login_logout(tls, user, password).await
        } else {
            anyhow::bail!("IMAP credentials require a TLS connection")
        }
    })
    .await
    .context("IMAP availability check timed out")?
}

async fn imap_login_logout<S>(stream: S, user: &str, password: &str) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if user.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
        || password.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
    {
        anyhow::bail!("IMAP credentials must not contain CR, LF, or NUL characters");
    }

    let mut stream = BufReader::new(stream);
    let mut greeting = String::new();
    stream
        .read_line(&mut greeting)
        .await
        .context("Could not read IMAP greeting")?;
    let mut greeting_fields = greeting.split_ascii_whitespace();
    let greeting_is_ok = greeting_fields.next() == Some("*")
        && greeting_fields
            .next()
            .is_some_and(|status| status.eq_ignore_ascii_case("OK"));
    if !greeting_is_ok {
        anyhow::bail!("IMAP server rejected the connection: {}", greeting.trim());
    }

    let escaped_user = imap_quote(user);
    let escaped_password = imap_quote(password);
    stream
        .write_all(format!("A001 LOGIN \"{escaped_user}\" \"{escaped_password}\"\r\n").as_bytes())
        .await
        .context("Could not send IMAP LOGIN")?;

    let mut login = String::new();
    loop {
        login.clear();
        let bytes_read = stream
            .read_line(&mut login)
            .await
            .context("Could not read IMAP LOGIN response")?;
        if bytes_read == 0 {
            anyhow::bail!("IMAP server closed before completing LOGIN");
        }

        if let Some(response) = login.strip_prefix("A001 ") {
            let status = response.split_ascii_whitespace().next().unwrap_or("");
            if status.eq_ignore_ascii_case("OK") {
                break;
            }
            anyhow::bail!("IMAP LOGIN failed: {}", login.trim());
        }
    }

    stream
        .write_all(b"A002 LOGOUT\r\n")
        .await
        .context("Could not send IMAP LOGOUT")?;

    let mut logout = String::new();
    loop {
        logout.clear();
        let bytes_read = stream
            .read_line(&mut logout)
            .await
            .context("Could not read IMAP LOGOUT response")?;
        if bytes_read == 0 {
            anyhow::bail!("IMAP server closed before completing LOGOUT");
        }

        let mut response = logout.split_ascii_whitespace();
        if response
            .next()
            .is_some_and(|tag| tag.eq_ignore_ascii_case("A002"))
        {
            let status = response.next().unwrap_or("");
            if status.eq_ignore_ascii_case("OK") {
                return Ok(());
            }
            anyhow::bail!("IMAP LOGOUT failed: {}", logout.trim());
        }
    }
}

fn imap_quote(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

async fn check_smtp_server(host: &str, port: u16, timeout: Duration) -> anyhow::Result<()> {
    tokio::time::timeout(timeout, async {
        let tcp = TcpStream::connect((host, port))
            .await
            .with_context(|| format!("Could not connect to SMTP server {host}:{port}"))?;

        if port == 465 {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let tls_config = rustls::ClientConfig::builder_with_provider(
                rustls::crypto::aws_lc_rs::default_provider().into(),
            )
            .with_safe_default_protocol_versions()
            .context("Could not configure SMTP TLS protocol versions")?
            .with_root_certificates(roots)
            .with_no_client_auth();
            let connector = TlsConnector::from(Arc::new(tls_config));
            let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
                .context("Invalid SMTP TLS server name")?;
            let tls = connector
                .connect(server_name, tcp)
                .await
                .context("Could not establish SMTP TLS connection")?;
            smtp_ehlo_quit(tls).await
        } else {
            smtp_ehlo_quit(tcp).await
        }
    })
    .await
    .context("SMTP availability check timed out")?
}

async fn smtp_ehlo_quit<S>(stream: S) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut stream = BufReader::new(stream);
    let mut greeting = String::new();
    loop {
        let mut line = String::new();
        let bytes_read = stream
            .read_line(&mut line)
            .await
            .context("Could not read SMTP greeting")?;
        if bytes_read == 0 {
            anyhow::bail!("SMTP server closed before completing greeting");
        }
        greeting.push_str(&line);
        if !line.starts_with("220") {
            anyhow::bail!("SMTP server rejected the connection: {}", greeting.trim());
        }
        if line.as_bytes().get(3) == Some(&b' ') {
            break;
        }
    }

    stream
        .write_all(b"EHLO mark-7-g\r\n")
        .await
        .context("Could not send SMTP EHLO")?;

    let mut ehlo = String::new();
    let mut all_250 = true;
    loop {
        let mut line = String::new();
        let bytes_read = stream
            .read_line(&mut line)
            .await
            .context("Could not read SMTP EHLO response")?;
        if bytes_read == 0 {
            anyhow::bail!("SMTP server closed before completing EHLO");
        }
        ehlo.push_str(&line);
        all_250 &= line.as_bytes().starts_with(b"250");
        if line.as_bytes().get(3) == Some(&b' ') {
            break;
        }
    }
    if !ehlo.starts_with("250") {
        anyhow::bail!("SMTP EHLO failed: {}", ehlo.trim());
    }

    stream
        .write_all(b"QUIT\r\n")
        .await
        .context("Could not send SMTP QUIT")?;

    let mut quit = String::new();
    let mut all_221 = true;
    loop {
        let mut line = String::new();
        let bytes_read = stream
            .read_line(&mut line)
            .await
            .context("Could not read SMTP QUIT response")?;
        if bytes_read == 0 {
            anyhow::bail!("SMTP server closed before completing QUIT");
        }
        quit.push_str(&line);
        all_221 &= line.as_bytes().starts_with(b"221");
        if line.as_bytes().get(3) == Some(&b' ') {
            break;
        }
    }
    if !all_221 {
        anyhow::bail!("SMTP QUIT failed: {}", quit.trim());
    }
    if !all_250 {
        anyhow::bail!("SMTP EHLO failed: {}", ehlo.trim());
    }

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

fn build_app(state: Arc<AppState>) -> Router {
    let cors = CorsLayer::new()
        .allow_methods(Any)
        .allow_headers([header::CONTENT_TYPE, header::ACCEPT])
        .allow_origin(Any);

    Router::new()
        .route("/health", get(health_handler))
        .route("/", get(dashboard_handler))
        .route("/api/accounts", get(list_accounts).post(upsert_account))
        .route("/api/accounts/:code", delete(deactivate_account))
        .route(
            "/api/documents/upload",
            axum::routing::post(upload_documents),
        )
        .route("/api/journal/entries", get(list_journal_entries))
        .route("/api/journal/entries/:entry_id", get(get_journal_entry))
        .route(
            "/api/journal/entries/:entry_id/lines",
            axum::routing::put(replace_journal_lines),
        )
        .route(
            "/api/journal/entries/:entry_id/signoff",
            axum::routing::post(sign_off_entry),
        )
        .layer(cors)
        .with_state(state)
}

async fn seed_chart_of_accounts(db: &SqlitePool) -> anyhow::Result<()> {
    let defaults = [
        ("518000", "Overhead costs", ExpenseCategory::OverheadCosts),
        (
            "314000",
            "Advance settlement",
            ExpenseCategory::AdvanceSettlement,
        ),
        (
            "501000",
            "Direct production costs",
            ExpenseCategory::DirectProductionCosts,
        ),
        ("042000", "Various assets", ExpenseCategory::VariousAssets),
        (
            "321000",
            "Supplier payables",
            ExpenseCategory::OverheadCosts,
        ),
    ];

    for (code, name, category) in defaults {
        sqlx::query(
            r#"
            INSERT INTO chart_of_accounts (code, name, category, is_active)
            VALUES (?1, ?2, ?3, 1)
            ON CONFLICT(code) DO NOTHING
            "#,
        )
        .bind(code)
        .bind(name)
        .bind(category.as_str())
        .execute(db)
        .await?;
    }

    Ok(())
}

async fn list_accounts(State(state): State<Arc<AppState>>) -> ApiResult<Vec<AccountResponse>> {
    let rows = sqlx::query_as::<_, (String, String, String, i64)>(
        r#"
        SELECT code, name, category, is_active
        FROM chart_of_accounts
        ORDER BY code
        "#,
    )
    .fetch_all(&state.db)
    .await
    .map_err(internal_error)?;

    let payload = rows
        .into_iter()
        .map(|(code, name, category, is_active)| AccountResponse {
            code,
            name,
            category: ExpenseCategory::from_db(&category),
            is_active: is_active != 0,
        })
        .collect();

    Ok((StatusCode::OK, Json(payload)))
}

async fn upsert_account(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<UpsertAccountRequest>,
) -> ApiResult<AccountResponse> {
    let code = payload.code.trim().to_uppercase();
    if code.is_empty() || payload.name.trim().is_empty() {
        return Err(bad_request("Account code and name are required"));
    }

    let is_active = payload.is_active.unwrap_or(true);
    sqlx::query(
        r#"
        INSERT INTO chart_of_accounts (code, name, category, is_active, updated_at)
        VALUES (?1, ?2, ?3, ?4, datetime('now'))
        ON CONFLICT(code) DO UPDATE SET
            name = excluded.name,
            category = excluded.category,
            is_active = excluded.is_active,
            updated_at = datetime('now')
        "#,
    )
    .bind(&code)
    .bind(payload.name.trim())
    .bind(payload.category.as_str())
    .bind(if is_active { 1 } else { 0 })
    .execute(&state.db)
    .await
    .map_err(internal_error)?;

    Ok((
        StatusCode::OK,
        Json(AccountResponse {
            code,
            name: payload.name.trim().to_string(),
            category: payload.category,
            is_active,
        }),
    ))
}

async fn deactivate_account(
    State(state): State<Arc<AppState>>,
    AxumPath(code): AxumPath<String>,
) -> ApiResult<AccountResponse> {
    let normalized = code.trim().to_uppercase();
    let in_use: i64 = sqlx::query_scalar(
        r#"
        SELECT COUNT(*)
        FROM journal_lines jl
        JOIN journal_entries je ON je.id = jl.entry_id
        WHERE jl.account_code = ?1 AND je.status = 'signed_off'
        "#,
    )
    .bind(&normalized)
    .fetch_one(&state.db)
    .await
    .map_err(internal_error)?;
    if in_use > 0 {
        return Err(bad_request(
            "Cannot deactivate account used in signed-off journal entries",
        ));
    }

    let updated = sqlx::query(
        "UPDATE chart_of_accounts SET is_active = 0, updated_at = datetime('now') WHERE code = ?1",
    )
    .bind(&normalized)
    .execute(&state.db)
    .await
    .map_err(internal_error)?;
    if updated.rows_affected() == 0 {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ApiError {
                error: "Account not found".to_string(),
            }),
        ));
    }

    let row = sqlx::query_as::<_, (String, String, String, i64)>(
        "SELECT code, name, category, is_active FROM chart_of_accounts WHERE code = ?1",
    )
    .bind(&normalized)
    .fetch_one(&state.db)
    .await
    .map_err(internal_error)?;

    Ok((
        StatusCode::OK,
        Json(AccountResponse {
            code: row.0,
            name: row.1,
            category: ExpenseCategory::from_db(&row.2),
            is_active: row.3 != 0,
        }),
    ))
}

async fn upload_documents(
    State(state): State<Arc<AppState>>,
    mut multipart: Multipart,
) -> ApiResult<UploadBatchResponse> {
    let upload_dir = Path::new(&state.config.data_dir).join("uploads");
    tokio::fs::create_dir_all(&upload_dir)
        .await
        .map_err(internal_error)?;

    let mut uploaded = Vec::new();
    let mut received_file = false;
    while let Some(field) = multipart.next_field().await.map_err(internal_error)? {
        let Some(original_name) = field.file_name() else {
            continue;
        };
        received_file = true;
        let filename = Path::new(original_name)
            .file_name()
            .and_then(|value| value.to_str())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("upload-{}", Uuid::new_v4()));
        let mime = field.content_type().map(ToString::to_string);
        let bytes = field.bytes().await.map_err(internal_error)?;
        if bytes.is_empty() {
            continue;
        }
        if bytes.len() > MAX_UPLOAD_FILE_BYTES {
            return Err(bad_request(
                "Uploaded file exceeds 20 MB limit in this MVP implementation",
            ));
        }
        let ingested = ingest_document(
            &state.db,
            &upload_dir,
            "web_upload",
            &filename,
            mime.as_deref(),
            &bytes,
        )
        .await
        .map_err(internal_error)?;
        uploaded.push(UploadedDocumentResult {
            document_id: ingested.document_id,
            entry_id: ingested.entry_id,
            filename: filename.clone(),
            issue_date: ingested.issue_date.clone(),
            booking_date: ingested.booking_date,
            category: ingested.category,
            status: "draft",
        });
    }

    if !received_file {
        return Err(bad_request(
            "Multipart payload must contain at least one file field",
        ));
    }
    if uploaded.is_empty() {
        return Err(bad_request(
            "No non-empty files were provided in the multipart payload",
        ));
    }

    Ok((StatusCode::OK, Json(UploadBatchResponse { uploaded })))
}

struct IngestedDocument {
    document_id: i64,
    entry_id: i64,
    issue_date: Option<String>,
    booking_date: String,
    category: ExpenseCategory,
}

async fn ingest_document(
    db: &SqlitePool,
    upload_dir: &Path,
    source: &str,
    filename: &str,
    mime: Option<&str>,
    bytes: &[u8],
) -> anyhow::Result<IngestedDocument> {
    let sha256 = format!("{:x}", Sha256::digest(bytes));
    if let Some((document_id, entry_id, issue_date, booking_date, category_raw)) =
        sqlx::query_as::<_, (i64, i64, Option<String>, String, String)>(
            r#"
            SELECT sd.id, je.id, sd.issue_date, sd.booking_date, sd.category
            FROM source_documents sd
            JOIN journal_entries je ON je.document_id = sd.id
            WHERE sd.sha256 = ?1
            ORDER BY je.id DESC
            LIMIT 1
            "#,
        )
        .bind(&sha256)
        .fetch_optional(db)
        .await?
    {
        return Ok(IngestedDocument {
            document_id,
            entry_id,
            issue_date,
            booking_date,
            category: ExpenseCategory::from_db(&category_raw),
        });
    }

    let upload_id = Uuid::new_v4();
    let safe_name = sanitize_filename(filename);
    let stored_path = upload_dir.join(format!("{upload_id}-{safe_name}"));
    let extracted_text = extract_text_for_analysis(bytes, mime);
    let issue_date = extract_issue_date(filename, extracted_text.as_deref());
    let booking_date = issue_date.clone().unwrap_or_else(today_in_prague_iso);
    let category = ExpenseCategory::detect(filename, extracted_text.as_deref());
    let amount_minor = extract_amount_minor(extracted_text.as_deref());

    let analysis_json = serde_json::json!({
        "source": source,
        "filename": filename,
        "content_type": mime,
        "issue_date_detected": issue_date,
        "category": category,
        "amount_minor_detected": amount_minor
    })
    .to_string();

    tokio::fs::write(&stored_path, bytes).await?;

    let mut tx = db.begin().await?;
    let result = async {
        let insert_doc = sqlx::query(
            r#"
            INSERT INTO source_documents (
                source, original_filename, stored_path, mime_type, sha256, file_size_bytes,
                issue_date, booking_date, amount_minor, currency, category, analysis_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'CZK', ?10, ?11)
            "#,
        )
        .bind(source)
        .bind(filename)
        .bind(stored_path.to_string_lossy().to_string())
        .bind(mime)
        .bind(&sha256)
        .bind(bytes.len() as i64)
        .bind(issue_date.as_deref())
        .bind(&booking_date)
        .bind(amount_minor)
        .bind(category.as_str())
        .bind(&analysis_json)
        .execute(&mut *tx)
        .await?;
        let document_id = insert_doc.last_insert_rowid();

        let insert_entry = sqlx::query(
            r#"
            INSERT INTO journal_entries (document_id, entry_date, description, status)
            VALUES (?1, ?2, ?3, 'draft')
            "#,
        )
        .bind(document_id)
        .bind(&booking_date)
        .bind(format!("Auto-booked from upload: {filename}"))
        .execute(&mut *tx)
        .await?;
        let entry_id = insert_entry.last_insert_rowid();
        let line_amount = amount_minor.unwrap_or(0);

        sqlx::query(
            r#"
            INSERT INTO journal_lines (entry_id, account_code, side, amount_minor, currency, line_description)
            VALUES (?1, ?2, 'debit', ?3, 'CZK', ?4)
            "#,
        )
        .bind(entry_id)
        .bind(category.account_code())
        .bind(line_amount)
        .bind("Auto-classified expense")
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            r#"
            INSERT INTO journal_lines (entry_id, account_code, side, amount_minor, currency, line_description)
            VALUES (?1, '321000', 'credit', ?2, 'CZK', ?3)
            "#,
        )
        .bind(entry_id)
        .bind(line_amount)
        .bind("Auto-booked supplier payable")
        .execute(&mut *tx)
        .await?;

        Ok::<_, anyhow::Error>(IngestedDocument {
            document_id,
            entry_id,
            issue_date,
            booking_date,
            category,
        })
    }
    .await;

    match result {
        Ok(value) => {
            tx.commit().await?;
            Ok(value)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            let _ = tokio::fs::remove_file(&stored_path).await;
            Err(error)
        }
    }
}

async fn list_journal_entries(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<JournalListQuery>,
) -> ApiResult<Vec<JournalEntrySummary>> {
    let rows = if let Some(status) = query.status {
        sqlx::query_as::<_, (i64, i64, String, String, String, String, String)>(
            r#"
            SELECT je.id, je.document_id, je.entry_date, je.description, je.status, sd.original_filename, sd.category
            FROM journal_entries je
            JOIN source_documents sd ON sd.id = je.document_id
            WHERE je.status = ?1
            ORDER BY je.id DESC
            "#,
        )
        .bind(status)
        .fetch_all(&state.db)
        .await
    } else {
        sqlx::query_as::<_, (i64, i64, String, String, String, String, String)>(
            r#"
            SELECT je.id, je.document_id, je.entry_date, je.description, je.status, sd.original_filename, sd.category
            FROM journal_entries je
            JOIN source_documents sd ON sd.id = je.document_id
            ORDER BY je.id DESC
            "#,
        )
        .fetch_all(&state.db)
        .await
    }
    .map_err(internal_error)?;

    let payload = rows
        .into_iter()
        .map(
            |(
                entry_id,
                document_id,
                entry_date,
                description,
                status,
                source_filename,
                category,
            )| {
                JournalEntrySummary {
                    entry_id,
                    document_id,
                    entry_date,
                    description,
                    status,
                    source_filename,
                    category: ExpenseCategory::from_db(&category),
                }
            },
        )
        .collect();
    Ok((StatusCode::OK, Json(payload)))
}

async fn get_journal_entry(
    State(state): State<Arc<AppState>>,
    AxumPath(entry_id): AxumPath<i64>,
) -> ApiResult<JournalEntryDetail> {
    let entry = sqlx::query_as::<_, (i64, i64, String, String, String)>(
        r#"
        SELECT id, document_id, entry_date, description, status
        FROM journal_entries
        WHERE id = ?1
        "#,
    )
    .bind(entry_id)
    .fetch_optional(&state.db)
    .await
    .map_err(internal_error)?;
    let Some((id, document_id, entry_date, description, status)) = entry else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ApiError {
                error: "Journal entry not found".to_string(),
            }),
        ));
    };

    let lines = sqlx::query_as::<_, (i64, String, String, i64, String, String)>(
        r#"
        SELECT id, account_code, side, amount_minor, currency, line_description
        FROM journal_lines
        WHERE entry_id = ?1
        ORDER BY id
        "#,
    )
    .bind(entry_id)
    .fetch_all(&state.db)
    .await
    .map_err(internal_error)?
    .into_iter()
    .map(
        |(line_id, account_code, side, amount_minor, currency, line_description)| {
            JournalLineDetail {
                id: line_id,
                account_code,
                side,
                amount_minor,
                currency,
                line_description,
            }
        },
    )
    .collect();

    Ok((
        StatusCode::OK,
        Json(JournalEntryDetail {
            entry_id: id,
            document_id,
            entry_date,
            description,
            status,
            lines,
        }),
    ))
}

async fn replace_journal_lines(
    State(state): State<Arc<AppState>>,
    AxumPath(entry_id): AxumPath<i64>,
    Json(payload): Json<ReplaceLinesRequest>,
) -> ApiResult<JournalLinesResponse> {
    if payload.lines.is_empty() {
        return Err(bad_request("At least one journal line is required"));
    }
    if payload
        .lines
        .iter()
        .any(|line| line.amount_minor < 0 || !matches!(line.side.as_str(), "debit" | "credit"))
    {
        return Err(bad_request(
            "Lines must use side debit/credit and non-negative amounts",
        ));
    }
    if let Some(entry_date) = payload.entry_date.as_deref() {
        if NaiveDate::parse_from_str(entry_date, "%Y-%m-%d").is_err() {
            return Err(bad_request("entry_date must be in YYYY-MM-DD format"));
        }
    }

    let mut tx = state.db.begin().await.map_err(internal_error)?;
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM journal_entries WHERE id = ?1")
            .bind(entry_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal_error)?;
    let Some(status) = status else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ApiError {
                error: "Journal entry not found".to_string(),
            }),
        ));
    };
    if status != "draft" {
        return Err(bad_request("Only draft entries can be edited"));
    }

    let account_codes: HashSet<String> = payload
        .lines
        .iter()
        .map(|line| line.account_code.clone())
        .collect();
    let placeholders = std::iter::repeat("?")
        .take(account_codes.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT code FROM chart_of_accounts WHERE is_active = 1 AND code IN ({placeholders})"
    );
    let mut q = sqlx::query_scalar::<_, String>(&sql);
    for account in &account_codes {
        q = q.bind(account);
    }
    let existing: HashSet<String> = q
        .fetch_all(&mut *tx)
        .await
        .map_err(internal_error)?
        .into_iter()
        .collect();
    if existing.len() != account_codes.len() {
        return Err(bad_request(
            "All journal lines must reference active account codes",
        ));
    }

    sqlx::query("DELETE FROM journal_lines WHERE entry_id = ?1")
        .bind(entry_id)
        .execute(&mut *tx)
        .await
        .map_err(internal_error)?;

    if let Some(entry_date) = payload.entry_date.as_deref() {
        sqlx::query("UPDATE journal_entries SET entry_date = ?1 WHERE id = ?2")
            .bind(entry_date)
            .bind(entry_id)
            .execute(&mut *tx)
            .await
            .map_err(internal_error)?;
    }

    for line in payload.lines {
        let currency = line.currency.unwrap_or_else(|| "CZK".to_string());
        let normalized_currency = currency.trim().to_uppercase();
        if normalized_currency.len() != 3
            || !normalized_currency
                .chars()
                .all(|character| character.is_ascii_alphabetic())
        {
            return Err(bad_request(
                "Journal line currency must be a 3-letter alphabetic code",
            ));
        }
        sqlx::query(
            r#"
            INSERT INTO journal_lines (entry_id, account_code, side, amount_minor, currency, line_description)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            "#,
        )
        .bind(entry_id)
        .bind(line.account_code)
        .bind(line.side)
        .bind(line.amount_minor)
        .bind(normalized_currency)
        .bind(
            line.line_description
                .unwrap_or_else(|| "Manual update".to_string()),
        )
        .execute(&mut *tx)
        .await
        .map_err(internal_error)?;
    }

    tx.commit().await.map_err(internal_error)?;
    Ok((
        StatusCode::OK,
        Json(JournalLinesResponse {
            entry_id,
            status: "draft".to_string(),
        }),
    ))
}

async fn sign_off_entry(
    State(state): State<Arc<AppState>>,
    AxumPath(entry_id): AxumPath<i64>,
) -> ApiResult<JournalLinesResponse> {
    let mut tx = state.db.begin().await.map_err(internal_error)?;
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM journal_entries WHERE id = ?1")
            .bind(entry_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal_error)?;
    let Some(status) = status else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ApiError {
                error: "Journal entry not found".to_string(),
            }),
        ));
    };
    if status != "draft" {
        return Err(bad_request("Journal entry is already signed off"));
    }

    let entry_date: String =
        sqlx::query_scalar("SELECT entry_date FROM journal_entries WHERE id = ?1")
            .bind(entry_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(internal_error)?;
    if NaiveDate::parse_from_str(&entry_date, "%Y-%m-%d").is_err() {
        return Err(bad_request(
            "Journal entry date must be in YYYY-MM-DD format",
        ));
    }

    let lines = sqlx::query_as::<_, (String, String, i64, String, i64)>(
        r#"
        SELECT jl.side, jl.currency, jl.amount_minor, jl.account_code, coa.is_active
        FROM journal_lines jl
        JOIN chart_of_accounts coa ON coa.code = jl.account_code
        WHERE jl.entry_id = ?1
        "#,
    )
    .bind(entry_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(internal_error)?;
    if lines.is_empty() {
        return Err(bad_request("Journal entry has no lines"));
    }

    let mut per_currency: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    for (side, currency_raw, amount_minor, _account_code, is_active) in lines {
        if amount_minor <= 0 {
            return Err(bad_request(
                "Journal lines must have a positive amount before sign-off",
            ));
        }
        if is_active == 0 {
            return Err(bad_request(
                "Journal lines must reference active chart-of-account records",
            ));
        }
        let currency = currency_raw.trim().to_uppercase();
        if currency.len() != 3 || !currency.chars().all(|c| c.is_ascii_alphabetic()) {
            return Err(bad_request(
                "Journal lines must use 3-letter alphabetic currency codes",
            ));
        }
        let totals = per_currency.entry(currency).or_insert((0, 0));
        match side.as_str() {
            "debit" => {
                totals.0 = totals.0.checked_add(amount_minor).ok_or_else(|| {
                    bad_request("Debit sum is too large and would overflow accounting totals")
                })?
            }
            "credit" => {
                totals.1 = totals.1.checked_add(amount_minor).ok_or_else(|| {
                    bad_request("Credit sum is too large and would overflow accounting totals")
                })?
            }
            _ => return Err(bad_request("Journal line side must be debit or credit")),
        }
    }
    if per_currency.values().any(|(debit, credit)| debit != credit) {
        return Err(bad_request(
            "Journal entry is not balanced (debit must equal credit per currency)",
        ));
    }

    sqlx::query(
        "UPDATE journal_entries SET status = 'signed_off', signed_off_at = datetime('now') WHERE id = ?1",
    )
    .bind(entry_id)
    .execute(&mut *tx)
    .await
    .map_err(internal_error)?;

    tx.commit().await.map_err(internal_error)?;
    Ok((
        StatusCode::OK,
        Json(JournalLinesResponse {
            entry_id,
            status: "signed_off".to_string(),
        }),
    ))
}

fn sanitize_filename(filename: &str) -> String {
    filename
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' | '_' => c,
            _ => '_',
        })
        .collect()
}

fn extract_text_for_analysis(bytes: &[u8], mime: Option<&str>) -> Option<String> {
    let looks_text = mime
        .map(|m| m.starts_with("text/") || m.contains("json") || m.contains("xml"))
        .unwrap_or(false);
    if !looks_text {
        return None;
    }
    std::str::from_utf8(bytes)
        .ok()
        .map(|s| s.chars().take(50_000).collect())
}

fn extract_issue_date(filename: &str, extracted_text: Option<&str>) -> Option<String> {
    if let Some(text) = extracted_text {
        if let Some(date) = find_first_date(text) {
            return Some(date);
        }
    }
    find_first_date(filename)
}

fn find_first_date(input: &str) -> Option<String> {
    let iso = Regex::new(r"(?P<y>\d{4})[-_/](?P<m>\d{2})[-_/](?P<d>\d{2})").ok()?;
    if let Some(caps) = iso.captures(input) {
        let candidate = format!("{}-{}-{}", &caps["y"], &caps["m"], &caps["d"]);
        if NaiveDate::parse_from_str(&candidate, "%Y-%m-%d").is_ok() {
            return Some(candidate);
        }
    }

    let cz = Regex::new(r"(?P<d>\d{2})[.](?P<m>\d{2})[.](?P<y>\d{4})").ok()?;
    if let Some(caps) = cz.captures(input) {
        let candidate = format!("{}-{}-{}", &caps["y"], &caps["m"], &caps["d"]);
        if NaiveDate::parse_from_str(&candidate, "%Y-%m-%d").is_ok() {
            return Some(candidate);
        }
    }

    let compact = Regex::new(r"(?P<y>\d{4})(?P<m>\d{2})(?P<d>\d{2})").ok()?;
    if let Some(caps) = compact.captures(input) {
        let candidate = format!("{}-{}-{}", &caps["y"], &caps["m"], &caps["d"]);
        if NaiveDate::parse_from_str(&candidate, "%Y-%m-%d").is_ok() {
            return Some(candidate);
        }
    }

    None
}

fn extract_amount_minor(extracted_text: Option<&str>) -> Option<i64> {
    let amount_re = Regex::new(
        r"(?i)(?:celkem|total|amount|castka|částka)\D{0,12}(?P<amount>\d{1,7}(?:[.,]\d{1,2})?)",
    )
    .ok()?;
    let source = extracted_text?;
    let raw = amount_re
        .captures(source)?
        .name("amount")?
        .as_str()
        .replace(',', ".");
    let decimal = Decimal::from_str_exact(&raw).ok()?;
    (decimal * Decimal::new(100, 0)).round().to_i64()
}

fn today_in_prague_iso() -> String {
    let now = Utc::now().with_timezone(&Prague);
    now.format("%Y-%m-%d").to_string()
}

fn bad_request(message: &str) -> (StatusCode, Json<ApiError>) {
    (
        StatusCode::BAD_REQUEST,
        Json(ApiError {
            error: message.to_string(),
        }),
    )
}

fn internal_error<E: std::fmt::Display>(error: E) -> (StatusCode, Json<ApiError>) {
    error!(error = %error, "API request failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ApiError {
            error: "Internal server error".to_string(),
        }),
    )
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
    use super::{
        build_app, check_imap_server, check_mail_servers_after_startup, check_smtp_server,
        extract_issue_date, find_first_date, fio_poll_interval_seconds, imap_login_logout,
        sanitize_filename, seed_chart_of_accounts, smtp_ehlo_quit, AppConfig, AppState,
        ExpenseCategory, MAX_SCHEDULABLE_POLL_SECONDS,
    };
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use serde_json::Value;
    use sqlx::sqlite::SqlitePoolOptions;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tower::ServiceExt;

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

    #[test]
    fn extracts_issue_date_from_filename_fallbacks() {
        assert_eq!(
            find_first_date("invoice_2026-03-22.pdf"),
            Some("2026-03-22".to_string())
        );
        assert_eq!(
            find_first_date("faktura_22.03.2026.xml"),
            Some("2026-03-22".to_string())
        );
        assert_eq!(
            extract_issue_date("receipt_20260322.png", None),
            Some("2026-03-22".to_string())
        );
    }

    #[test]
    fn classifies_category_from_keywords() {
        assert_eq!(
            ExpenseCategory::detect("invoice_energy_2026-03-22.pdf", None),
            ExpenseCategory::OverheadCosts
        );
        assert_eq!(
            ExpenseCategory::detect("zaloha_electricity_2026-03-22.pdf", None),
            ExpenseCategory::AdvanceSettlement
        );
        assert_eq!(
            ExpenseCategory::detect("material_production_2026-03-22.pdf", None),
            ExpenseCategory::DirectProductionCosts
        );
        assert_eq!(
            ExpenseCategory::detect("new_laptop_asset_2026-03-22.pdf", None),
            ExpenseCategory::VariousAssets
        );
    }

    #[test]
    fn sanitizes_uploaded_filename() {
        assert_eq!(
            sanitize_filename("../faktura č. 1?.pdf"),
            ".._faktura__._1_.pdf"
        );
    }

    #[tokio::test]
    async fn accounts_api_lists_seeded_accounts() {
        let app = test_app().await;
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/accounts")
                    .method("GET")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        let accounts = payload.as_array().unwrap();
        assert!(accounts
            .iter()
            .any(|entry| entry["code"] == "321000" && entry["is_active"] == true));
    }

    #[tokio::test]
    async fn signoff_api_rejects_unbalanced_entry() {
        let app = test_app().await;
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/journal/entries/1/signoff")
                    .method("POST")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert!(payload["error"]
            .as_str()
            .unwrap_or_default()
            .contains("not balanced"));
    }

    async fn test_app() -> axum::Router {
        let data_dir = std::env::temp_dir().join(format!(
            "mark-7-g-api-tests-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(data_dir.join("uploads")).unwrap();
        std::fs::create_dir_all(data_dir.join("invoices")).unwrap();

        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&db).await.unwrap();
        seed_chart_of_accounts(&db).await.unwrap();

        sqlx::query(
            r#"
            INSERT INTO source_documents (
                source, original_filename, stored_path, mime_type, sha256, file_size_bytes,
                issue_date, booking_date, amount_minor, currency, category, analysis_json
            ) VALUES ('web_upload', 'invoice.txt', '/tmp/invoice.txt', 'text/plain', 'deadbeef', 7, '2026-12-31', '2026-12-31', 100, 'CZK', 'overhead_costs', '{}')
            "#,
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO journal_entries (id, document_id, entry_date, description, status) VALUES (1, 1, '2026-12-31', 'test entry', 'draft')",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO journal_lines (entry_id, account_code, side, amount_minor, currency, line_description) VALUES (1, '518000', 'debit', 100, 'CZK', 'line1')",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO journal_lines (entry_id, account_code, side, amount_minor, currency, line_description) VALUES (1, '321000', 'credit', 50, 'CZK', 'line2')",
        )
        .execute(&db)
        .await
        .unwrap();

        let state = Arc::new(AppState {
            config: AppConfig {
                bind_addr: "127.0.0.1:0".parse().unwrap(),
                database_url: "sqlite::memory:".to_string(),
                data_dir: data_dir.to_string_lossy().to_string(),
                fio_api_token: None,
                fio_poll_seconds: 1,
                imap_host: None,
                imap_port: 993,
                imap_user: None,
                imap_password: None,
                smtp_host: None,
                smtp_port: 587,
            },
            db,
            http: reqwest::Client::new(),
        });

        build_app(state)
    }

    #[test]
    fn imap_password_env_preserves_leading_and_trailing_whitespace() {
        let previous_bind_addr = std::env::var_os("BIND_ADDR");
        let previous_password = std::env::var_os("IMAP_PASSWORD");
        std::env::set_var("BIND_ADDR", "127.0.0.1:8000");
        std::env::set_var("IMAP_PASSWORD", "  secret password  ");

        let config = AppConfig::from_env();

        match previous_bind_addr {
            Some(value) => std::env::set_var("BIND_ADDR", value),
            None => std::env::remove_var("BIND_ADDR"),
        }
        match previous_password {
            Some(value) => std::env::set_var("IMAP_PASSWORD", value),
            None => std::env::remove_var("IMAP_PASSWORD"),
        }

        assert_eq!(
            config.unwrap().imap_password.as_deref(),
            Some("  secret password  ")
        );
    }

    #[tokio::test]
    async fn startup_mail_checks_return_immediately_when_servers_stall() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (_imap, _) = listener.accept().await.unwrap();
            let (_smtp, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let config = AppConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            database_url: String::new(),
            data_dir: String::new(),
            fio_api_token: None,
            fio_poll_seconds: 1,
            imap_host: Some("127.0.0.1".to_string()),
            imap_port: port,
            imap_user: Some("test-user".to_string()),
            imap_password: Some("test-password".to_string()),
            smtp_host: Some("127.0.0.1".to_string()),
            smtp_port: port,
        };

        tokio::time::timeout(
            Duration::from_millis(100),
            check_mail_servers_after_startup(&config),
        )
        .await
        .expect("startup mail checks must not block on unavailable endpoints");
    }

    #[tokio::test]
    async fn smtp_check_sends_ehlo_and_quit() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            write_half
                .write_all(b"220 smtp.test ESMTP\r\n")
                .await
                .unwrap();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "EHLO mark-7-g\r\n");
            write_half.write_all(b"250 smtp.test\r\n").await.unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "QUIT\r\n");
            write_half.write_all(b"221 2.0.0 Bye\r\n").await.unwrap();
        });

        check_smtp_server("127.0.0.1", addr.port(), Duration::from_secs(2))
            .await
            .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn smtp_ehlo_consumes_multiline_greeting_before_ehlo() {
        let (client, server) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            write_half
                .write_all(b"220-smtp.test ESMTP\r\n220 smtp.test ready\r\n")
                .await
                .unwrap();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "EHLO mark-7-g\r\n");
            write_half.write_all(b"250 smtp.test\r\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "QUIT\r\n");
            write_half.write_all(b"221 2.0.0 Bye\r\n").await.unwrap();
        });

        smtp_ehlo_quit(client)
            .await
            .expect("a multiline SMTP greeting must be consumed before EHLO");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn smtp_quit_consumes_multiline_reply() {
        let (client, server) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            write_half
                .write_all(b"220 smtp.test ESMTP\r\n")
                .await
                .unwrap();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "EHLO mark-7-g\r\n");
            write_half.write_all(b"250 smtp.test\r\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "QUIT\r\n");
            write_half
                .write_all(b"221-closing connection\r\n221 2.0.0 Bye\r\n")
                .await
                .unwrap();
        });

        smtp_ehlo_quit(client)
            .await
            .expect("a multiline SMTP QUIT reply must be consumed");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn smtp_ehlo_rejects_eof_before_reply_completion() {
        let (client, server) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            write_half
                .write_all(b"220 smtp.test ESMTP\r\n")
                .await
                .unwrap();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "EHLO mark-7-g\r\n");
        });

        let result = tokio::time::timeout(Duration::from_millis(250), smtp_ehlo_quit(client))
            .await
            .expect("EOF during EHLO must be handled without waiting for the timeout");

        assert!(
            result.is_err(),
            "an incomplete EHLO reply ending at EOF must fail"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn smtp_quit_rejects_eof_before_reply_completion() {
        let (client, server) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            write_half
                .write_all(b"220 smtp.test ESMTP\r\n")
                .await
                .unwrap();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "EHLO mark-7-g\r\n");
            write_half.write_all(b"250 smtp.test\r\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "QUIT\r\n");
            write_half
                .write_all(b"221-closing connection\r\n")
                .await
                .unwrap();
        });

        let result = tokio::time::timeout(Duration::from_millis(250), smtp_ehlo_quit(client))
            .await
            .expect("EOF during QUIT must be handled without waiting for the timeout");

        assert!(
            result.is_err(),
            "an incomplete QUIT reply ending at EOF must fail"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn smtp_quit_rejects_mixed_reply_codes() {
        let (client, server) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            write_half
                .write_all(b"220 smtp.test ESMTP\r\n")
                .await
                .unwrap();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "EHLO mark-7-g\r\n");
            write_half.write_all(b"250 smtp.test\r\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "QUIT\r\n");
            write_half
                .write_all(b"221-closing connection\r\n550 command rejected\r\n")
                .await
                .unwrap();
        });

        let result = smtp_ehlo_quit(client).await;

        assert!(
            result.is_err(),
            "a multiline QUIT reply containing a non-221 status must fail"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn smtp_ehlo_rejects_mixed_reply_codes() {
        let (client, server) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            write_half
                .write_all(b"220 smtp.test ESMTP\r\n")
                .await
                .unwrap();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "EHLO mark-7-g\r\n");
            write_half
                .write_all(b"250-smtp.test\r\n550 command rejected\r\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "QUIT\r\n");
            write_half.write_all(b"221 2.0.0 Bye\r\n").await.unwrap();
        });

        let result = smtp_ehlo_quit(client).await;

        assert!(
            result.is_err(),
            "a multiline EHLO reply containing an error code must fail"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn imap_login_logs_in_and_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            write_half.write_all(b"* OK IMAP ready\r\n").await.unwrap();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "A001 LOGIN \"test-user\" \"test-password\"\r\n");
            write_half
                .write_all(b"A001 OK LOGIN completed\r\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "A002 LOGOUT\r\n");
            write_half
                .write_all(b"* BYE closing\r\nA002 OK LOGOUT completed\r\n")
                .await
                .unwrap();
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        imap_login_logout(tcp, "test-user", "test-password")
            .await
            .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn imap_login_accepts_lowercase_ok_greeting_status() {
        let (client, server) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            write_half.write_all(b"* ok IMAP ready\r\n").await.unwrap();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "A001 LOGIN \"test-user\" \"test-password\"\r\n");
            write_half
                .write_all(b"A001 OK LOGIN completed\r\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "A002 LOGOUT\r\n");
            write_half
                .write_all(b"A002 OK LOGOUT completed\r\n")
                .await
                .unwrap();
        });

        let result = imap_login_logout(client, "test-user", "test-password").await;
        if result.is_ok() {
            server.await.unwrap();
        } else {
            server.abort();
        }
        assert!(
            result.is_ok(),
            "a lowercase IMAP OK greeting status must permit LOGIN: {result:?}"
        );
    }

    #[tokio::test]
    async fn imap_login_rejects_lowercase_bye_greeting_status() {
        let (client, server) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            write_half
                .write_all(b"* bye server unavailable; reconnect is OK later\r\n")
                .await
                .unwrap();
            reader.read_line(&mut line).await.unwrap()
        });

        let result = imap_login_logout(client, "test-user", "test-password").await;
        let login_bytes = server.await.unwrap();

        let error = result.expect_err("a lowercase IMAP BYE greeting status must be rejected");
        assert!(
            error
                .to_string()
                .contains("IMAP server rejected the connection"),
            "lowercase BYE must be rejected while parsing the greeting: {error:#}"
        );
        assert_eq!(
            login_bytes, 0,
            "LOGIN must not be sent after a BYE greeting"
        );
    }

    #[tokio::test]
    async fn imap_logout_accepts_multiple_untagged_lines_before_tagged_ok() {
        let (client, server) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            write_half.write_all(b"* OK IMAP ready\r\n").await.unwrap();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "A001 LOGIN \"test-user\" \"test-password\"\r\n");
            write_half
                .write_all(b"A001 OK LOGIN completed\r\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "A002 LOGOUT\r\n");
            write_half
                .write_all(b"* 2 EXISTS\r\n* 1 EXPUNGE\r\nA002 OK LOGOUT completed\r\n")
                .await
                .unwrap();
        });

        let result = imap_login_logout(client, "test-user", "test-password").await;

        assert!(
            result.is_ok(),
            "all untagged LOGOUT responses must be consumed before the tagged A002 completion: {result:?}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn imap_login_accepts_untagged_lines_before_tagged_ok() {
        let (client, server) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            write_half.write_all(b"* OK IMAP ready\r\n").await.unwrap();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "A001 LOGIN \"test-user\" \"test-password\"\r\n");
            write_half
                .write_all(b"* CAPABILITY IMAP4rev1\r\nA001 OK LOGIN completed\r\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "A002 LOGOUT\r\n");
            write_half
                .write_all(b"* BYE closing\r\nA002 OK LOGOUT completed\r\n")
                .await
                .unwrap();
        });

        let result = imap_login_logout(client, "test-user", "test-password").await;
        if result.is_ok() {
            server.await.unwrap();
        } else {
            server.abort();
        }
        assert!(
            result.is_ok(),
            "untagged LOGIN responses must not prevent the tagged A001 OK from succeeding: {result:?}"
        );
    }

    #[tokio::test]
    async fn imap_check_does_not_send_credentials_over_plaintext_ports() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            write_half.write_all(b"* OK IMAP ready\r\n").await.unwrap();

            let read =
                tokio::time::timeout(Duration::from_millis(250), reader.read_line(&mut line)).await;
            match read {
                Err(_) => {}
                Ok(Ok(0)) => {}
                Ok(Ok(_)) => panic!("credentials were sent over plaintext IMAP port: {:?}", line),
                Ok(Err(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::UnexpectedEof
                    ) => {}
                Ok(Err(error)) => panic!("could not read from plaintext IMAP socket: {error}"),
            }
        });

        let result = check_imap_server(
            "127.0.0.1",
            addr.port(),
            "test-user",
            "test-password",
            Duration::from_secs(1),
        )
        .await;
        assert!(result.is_err(), "plaintext IMAP checks must fail");

        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_cr_lf_and_nul_characters() {
        for bad_user in ["bad\ruser", "bad\nuser", "bad\0user"] {
            let (client, server) = tokio::io::duplex(1024);
            let server_task = tokio::spawn(async move {
                let mut reader = BufReader::new(server);
                let mut line = String::new();

                let read =
                    tokio::time::timeout(Duration::from_millis(250), reader.read_line(&mut line))
                        .await;
                match read {
                    Err(_) => {}
                    Ok(Ok(0)) => {}
                    Ok(Ok(_)) => panic!("IMAP_USER with control chars was sent: {:?}", line),
                    Ok(Err(error)) => {
                        panic!("could not read login line for IMAP_USER test: {error}")
                    }
                }
            });

            let result = imap_login_logout(client, bad_user, "safe-password").await;
            assert!(
                result.is_err(),
                "IMAP_USER containing control chars must be rejected: {:?}",
                bad_user
            );
            server_task.await.unwrap();
        }
        for bad_password in ["bad\rpassword", "bad\npassword", "bad\0password"] {
            let (client, server) = tokio::io::duplex(1024);
            let server_task = tokio::spawn(async move {
                let mut reader = BufReader::new(server);
                let mut line = String::new();

                let read =
                    tokio::time::timeout(Duration::from_millis(250), reader.read_line(&mut line))
                        .await;
                match read {
                    Err(_) => {}
                    Ok(Ok(0)) => {}
                    Ok(Ok(_)) => panic!("IMAP_PASSWORD with control chars was sent: {:?}", line),
                    Ok(Err(error)) => {
                        panic!("could not read login line for IMAP_PASSWORD test: {error}")
                    }
                }
            });

            let result = imap_login_logout(client, "safe-user", bad_password).await;
            assert!(
                result.is_err(),
                "IMAP_PASSWORD containing control chars must be rejected: {:?}",
                bad_password
            );
            server_task.await.unwrap();
        }
    }
}
