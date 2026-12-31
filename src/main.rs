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
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_cron_scheduler::{Job, JobScheduler};
use tokio_rustls::TlsConnector;
use tracing::{error, info, warn};

const MAX_SCHEDULABLE_POLL_SECONDS: u64 = i64::MAX as u64;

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
        check_imap_server, check_mail_servers_after_startup, check_smtp_server,
        fio_poll_interval_seconds, imap_login_logout, smtp_ehlo_quit, AppConfig,
        MAX_SCHEDULABLE_POLL_SECONDS,
    };
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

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
