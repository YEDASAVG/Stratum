// LogAI CLI - AI-Powered Log Analysis

use clap::{Parser, Subcommand};
use colored::Colorize;
use comfy_table::{presets::UTF8_FULL, Table};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, Write};
use std::process::Command as ProcessCommand;

const DEFAULT_API_URL: &str = "http://localhost:3000";

#[derive(Parser)]
#[command(name = "logai")]
#[command(author = "Stratum contributors")]
#[command(version)]
#[command(about = "AI-Powered Log Analysis CLI", long_about = None)]
struct Cli {
    /// API server URL
    #[arg(short, long, default_value = DEFAULT_API_URL)]
    api_url: String,

    /// API key for authentication (or set LOGAI_API_KEY env var)
    #[arg(short = 'k', long, env = "LOGAI_API_KEY")]
    api_key: Option<String>,

    /// Enable verbose output (debug logging)
    #[arg(short, long)]
    verbose: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Ask AI a question about your logs
    Ask {
        /// Your question in natural language
        question: String,
    },

    /// Semantic search for logs
    Search {
        /// Search query
        query: String,

        /// Maximum results to return
        #[arg(short, long, default_value = "10")]
        limit: usize,
    },

    /// Check system health status
    Status,

    /// Ingest logs from a file
    Ingest {
        /// Path to log file
        file: String,

        /// Log format (json, apache, nginx, syslog, proxmox)
        #[arg(short, long, default_value = "json")]
        format: String,

        /// Service name for raw logs
        #[arg(short, long, default_value = "imported")]
        service: String,
    },

    /// Show recent logs
    Logs {
        /// Number of logs to show
        #[arg(short, long, default_value = "20")]
        limit: usize,

        /// Filter by level (error, warn, info, debug)
        #[arg(short = 'L', long)]
        level: Option<String>,
    },

    /// Show system statistics
    Stats,

    /// Start the API server
    Serve {
        /// Port to listen on
        #[arg(short, long, default_value = "3000")]
        port: u16,
    },

    /// List active alerts
    Alerts {
        /// Filter by status (firing, acknowledged, resolved)
        #[arg(short, long)]
        status: Option<String>,
    },

    /// Check for anomalies now
    Anomalies {
        /// Service to check (default: all)
        #[arg(short, long)]
        service: Option<String>,
    },

    /// Interactive chat mode for debugging
    Chat {
        /// Initial question (optional)
        question: Option<String>,
    },
}

// API Response types
#[derive(Deserialize)]
struct AskResponse {
    answer: String,
    sources_count: usize,
    response_time_ms: u128,
    provider: String,
    query_analysis: QueryAnalysis,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct QueryAnalysis {
    search_query: String,
    time_filter: Option<String>,
    service_filter: Option<String>,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct SearchResult {
    score: f32,
    log_id: String,
    service: String,
    level: String,
    message: String,
    timestamp: String,
}

#[derive(Serialize)]
#[allow(dead_code)]
struct LogEntry {
    message: String,
    service: String,
    level: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    // Set up logging based on verbose flag
    if cli.verbose {
        std::env::set_var("RUST_LOG", "debug");
        eprintln!("{}", "Verbose mode enabled".dimmed());
    }

    let client = build_client(cli.api_key.as_deref())?;

    match cli.command {
        Commands::Ask { question } => {
            ask_ai(&client, &cli.api_url, &question).await?;
        }
        Commands::Search { query, limit } => {
            search_logs(&client, &cli.api_url, &query, limit).await?;
        }
        Commands::Status => {
            check_status(&client, &cli.api_url).await?;
        }
        Commands::Ingest {
            file,
            format,
            service,
        } => {
            ingest_file(&client, &cli.api_url, &file, &format, &service, cli.verbose).await?;
        }
        Commands::Logs { limit, level } => {
            show_logs(&client, &cli.api_url, limit, level).await?;
        }
        Commands::Stats => {
            show_stats(&client, &cli.api_url).await?;
        }
        Commands::Serve { port } => {
            start_server(port)?;
        }
        Commands::Alerts { status } => {
            show_alerts(&client, &cli.api_url, status).await?;
        }
        Commands::Anomalies { service } => {
            check_anomalies(&client, &cli.api_url, service).await?;
        }
        Commands::Chat { question } => {
            interactive_chat(&client, &cli.api_url, question).await?;
        }
    }

    Ok(())
}

async fn ask_ai(
    client: &reqwest::Client,
    api_url: &str,
    question: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("\n{}", "🤖 Asking AI...".cyan().bold());
    println!("{}", "─".repeat(50).dimmed());

    let url = format!("{}/api/ask?q={}", api_url, urlencoding::encode(question));
    let response = client.get(&url).send().await?;

    if !response.status().is_success() {
        let error = response.text().await?;
        println!("{} {}", "Error:".red().bold(), error);
        return Ok(());
    }

    let result: AskResponse = response.json().await?;

    // Print answer
    println!("\n{}", "Answer:".green().bold());
    println!("{}", result.answer);

    // Print metadata
    println!("\n{}", "─".repeat(50).dimmed());
    println!(
        "{} {} | {} {} | {} {}ms",
        "Sources:".dimmed(),
        result.sources_count.to_string().yellow(),
        "Provider:".dimmed(),
        result.provider.cyan(),
        "Time:".dimmed(),
        result.response_time_ms.to_string().yellow()
    );

    if let Some(service) = result.query_analysis.service_filter {
        println!("{} {}", "Service filter:".dimmed(), service.magenta());
    }
    if let Some(time) = result.query_analysis.time_filter {
        println!("{} {}", "Time filter:".dimmed(), time.magenta());
    }

    Ok(())
}

async fn search_logs(
    client: &reqwest::Client,
    api_url: &str,
    query: &str,
    limit: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("\n{} \"{}\"", "🔍 Searching:".cyan().bold(), query);
    println!("{}", "─".repeat(60).dimmed());

    let url = format!(
        "{}/api/search?q={}&limit={}",
        api_url,
        urlencoding::encode(query),
        limit
    );
    let response = client.get(&url).send().await?;

    if !response.status().is_success() {
        let error = response.text().await?;
        println!("{} {}", "Error:".red().bold(), error);
        return Ok(());
    }

    let results: Vec<SearchResult> = response.json().await?;

    if results.is_empty() {
        println!("{}", "No results found.".yellow());
        return Ok(());
    }

    // Create table
    let mut table = Table::new();
    table.load_preset(UTF8_FULL);
    table.set_header(vec!["Score", "Level", "Service", "Message", "Time"]);

    for r in &results {
        let level_colored = match r.level.to_lowercase().as_str() {
            "error" => r.level.red().to_string(),
            "warn" => r.level.yellow().to_string(),
            "info" => r.level.green().to_string(),
            _ => r.level.clone(),
        };

        // Truncate message
        let msg = if r.message.len() > 40 {
            format!("{}...", &r.message[..37])
        } else {
            r.message.clone()
        };

        // Parse and format time
        let time = if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&r.timestamp) {
            dt.format("%H:%M:%S").to_string()
        } else {
            r.timestamp.clone()
        };

        table.add_row(vec![
            format!("{:.2}", r.score),
            level_colored,
            r.service.clone(),
            msg,
            time,
        ]);
    }

    println!("{table}");
    println!(
        "\n{} {}",
        "Found:".dimmed(),
        results.len().to_string().green()
    );

    Ok(())
}

/// The HTTP client for every command: sends `X-API-Key` when a key is
/// given, and never follows redirects, so the key is only ever sent to
/// `--api-url` and not to a host a redirect names.
fn build_client(api_key: Option<&str>) -> Result<reqwest::Client, Box<dyn std::error::Error>> {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(key) = api_key {
        let mut value = reqwest::header::HeaderValue::from_str(key)?;
        value.set_sensitive(true);
        headers.insert("X-API-Key", value);
    }
    Ok(reqwest::Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

/// Why `/api/stats` gave no mode.
#[derive(Debug, PartialEq)]
enum ModeError {
    /// 401, 403 or 429: the API refuses us. Carries the server's own
    /// explanation when it gave one.
    Refused(reqwest::StatusCode, Option<String>),
    Other(String),
}

/// Plain words for an API that refuses the CLI.
fn refused_hint(status: reqwest::StatusCode, message: Option<&str>) -> String {
    match status {
        reqwest::StatusCode::UNAUTHORIZED => {
            format!("wrong or missing API key ({status}): set LOGAI_API_KEY or pass --api-key")
        }
        reqwest::StatusCode::TOO_MANY_REQUESTS => {
            format!("too many wrong API keys ({status}): wait a minute, then check the key")
        }
        _ => format!(
            "refused ({status}): {}",
            message.unwrap_or("check the API key and STRATUM_ALLOWED_HOSTS")
        ),
    }
}

/// Which runtime answers at `api_url`, from `/api/stats`. `Ok(None)` when
/// the API does not say (v0.2.0 APIs have no `mode`).
async fn api_mode(client: &reqwest::Client, api_url: &str) -> Result<Option<String>, ModeError> {
    let resp = client
        .get(format!("{}/api/stats", api_url))
        .send()
        .await
        .map_err(|e| ModeError::Other(e.to_string()))?;
    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED
        || status == reqwest::StatusCode::FORBIDDEN
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        let message = resp
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|v| v.get("error")?.as_str().map(str::to_string));
        return Err(ModeError::Refused(status, message));
    }
    if !status.is_success() {
        return Err(ModeError::Other(format!("HTTP {status}")));
    }
    let stats: StatsResponse = resp
        .json()
        .await
        .map_err(|e| ModeError::Other(e.to_string()))?;
    Ok(stats.mode)
}

async fn check_status(
    client: &reqwest::Client,
    api_url: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("\n{}", "🔧 System Status".cyan().bold());
    println!("{}", "─".repeat(40).dimmed());

    // Check API
    print!("  API Server ({})... ", api_url);
    io::stdout().flush()?;

    let mode = match client.get(format!("{}/health", api_url)).send().await {
        Ok(resp) if resp.status().is_success() => {
            println!("{}", "✓ Running".green());
            match api_mode(client, api_url).await {
                Ok(mode) => mode,
                Err(ModeError::Refused(status, message)) => {
                    // The API runs but refuses us: probing ClickHouse, Qdrant
                    // and NATS would only add confusing lines.
                    println!(
                        "  {} {}",
                        "✗".red(),
                        refused_hint(status, message.as_deref())
                    );
                    println!();
                    return Ok(());
                }
                Err(ModeError::Other(e)) => {
                    println!("  {} /api/stats: {}", "!".yellow(), e);
                    None
                }
            }
        }
        Ok(resp) => {
            println!("{} ({})", "✗ Error".red(), resp.status());
            None
        }
        Err(e) => {
            println!("{} ({})", "✗ Down".red(), e);
            None
        }
    };

    // Lite runs everything in one process: no Qdrant, ClickHouse or NATS.
    if mode.as_deref() == Some("lite") {
        return show_lite_status(client, api_url).await;
    }

    // Check Qdrant
    print!("  Qdrant (localhost:6333)... ");
    io::stdout().flush()?;

    match client.get("http://localhost:6333/collections").send().await {
        Ok(resp) if resp.status().is_success() => {
            println!("{}", "✓ Running".green());
        }
        _ => {
            println!("{}", "✗ Down".red());
        }
    }

    // Check ClickHouse
    print!("  ClickHouse (localhost:8123)... ");
    io::stdout().flush()?;

    match client.get("http://localhost:8123/ping").send().await {
        Ok(resp) if resp.status().is_success() => {
            println!("{}", "✓ Running".green());
        }
        _ => {
            println!("{}", "✗ Down".red());
        }
    }

    // Check NATS
    print!("  NATS (localhost:8222)... ");
    io::stdout().flush()?;

    match client.get("http://localhost:8222/healthz").send().await {
        Ok(resp) if resp.status().is_success() => {
            println!("{}", "✓ Running".green());
        }
        _ => {
            println!("{}", "✗ Down".red());
        }
    }

    println!();
    Ok(())
}

/// `/api/status` of `stratum serve` (Lite).
#[derive(Deserialize)]
struct LiteStatus {
    version: String,
    uptime_secs: u64,
    embedding: LiteEmbedding,
    queue: LiteQueue,
    ingest: LiteIngest,
    collector: LiteCollector,
    /// Missing in builds before the anomaly runner was watched.
    #[serde(default)]
    anomaly: Option<LiteAnomaly>,
    storage: LiteStorage,
}

#[derive(Deserialize)]
struct LiteAnomaly {
    state: String,
    error: Option<String>,
}

#[derive(Deserialize)]
struct LiteEmbedding {
    state: String,
    error: Option<String>,
}

#[derive(Deserialize)]
struct LiteQueue {
    capacity: u64,
    depth: u64,
}

#[derive(Deserialize)]
struct LiteIngest {
    received: u64,
    stored: u64,
    store_errors: u64,
    embedded: u64,
    embed_dropped: u64,
}

#[derive(Deserialize)]
struct LiteCollector {
    state: String,
    containers: u64,
    lines_sent: u64,
    last_error: Option<String>,
}

#[derive(Deserialize)]
struct LiteStorage {
    db_bytes: u64,
    retention_days: u64,
    vectors: u64,
    vector_cap: u64,
}

async fn show_lite_status(
    client: &reqwest::Client,
    api_url: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let resp = client.get(format!("{}/api/status", api_url)).send().await?;
    if !resp.status().is_success() {
        println!("  {} /api/status: HTTP {}", "✗".red(), resp.status());
        println!();
        return Ok(());
    }
    let s: LiteStatus = resp.json().await?;
    let ok = |good: bool, text: &str| {
        if good {
            text.green()
        } else {
            text.yellow()
        }
    };
    println!(
        "  {} Stratum Lite {} (up {})",
        "Mode:".dimmed(),
        s.version,
        format_uptime(s.uptime_secs)
    );
    print!(
        "  {} {}",
        "Embedding model:".dimmed(),
        ok(s.embedding.state == "ready", &s.embedding.state)
    );
    match s.embedding.error {
        Some(e) => println!(" ({})", e.red()),
        None => println!(),
    }
    println!(
        "  {} {} / {}",
        "Ingest queue:".dimmed(),
        s.queue.depth,
        s.queue.capacity
    );
    println!(
        "  {} {} received, {} stored, {} store errors, {} embedded, {} without vector",
        "Ingest:".dimmed(),
        s.ingest.received,
        s.ingest.stored,
        s.ingest.store_errors,
        s.ingest.embedded,
        s.ingest.embed_dropped
    );
    print!(
        "  {} {}",
        "Docker collector:".dimmed(),
        ok(s.collector.state == "running", &s.collector.state)
    );
    if s.collector.state != "off" {
        print!(
            ", {} containers, {} lines sent",
            s.collector.containers, s.collector.lines_sent
        );
    }
    match s.collector.last_error {
        Some(e) => println!(" ({})", e.red()),
        None => println!(),
    }
    if let Some(a) = s.anomaly {
        print!(
            "  {} {}",
            "Anomaly runner:".dimmed(),
            ok(a.state == "running", &a.state)
        );
        match a.error {
            Some(e) => println!(" ({})", e.red()),
            None => println!(),
        }
    }
    println!(
        "  {} {:.1} MB, {} vectors (cap {}), retention {} days",
        "Storage:".dimmed(),
        s.storage.db_bytes as f64 / (1024.0 * 1024.0),
        s.storage.vectors,
        s.storage.vector_cap,
        s.storage.retention_days
    );
    println!();
    Ok(())
}

fn format_uptime(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h {}m", s / 3600, (s % 3600) / 60),
        s => format!("{}d {}h", s / 86_400, (s % 86_400) / 3600),
    }
}

async fn ingest_file(
    client: &reqwest::Client,
    api_url: &str,
    file_path: &str,
    format: &str,
    service: &str,
    verbose: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::fs::File;
    use std::io::{BufRead, BufReader};

    println!("\n{} {}", "📥 Ingesting:".cyan().bold(), file_path);
    println!("{} {}", "Format:".dimmed(), format);
    println!("{} {}", "Service:".dimmed(), service);
    println!("{} {}", "API:".dimmed(), api_url);
    println!("{}", "─".repeat(40).dimmed());

    let file = File::open(file_path)?;
    let reader = BufReader::new(file);
    let lines: Vec<String> = reader
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .collect();

    let total = lines.len();
    println!("Found {} lines to process", total);

    if verbose && !lines.is_empty() {
        println!("\n{}", "Sample lines:".yellow());
        for (i, line) in lines.iter().take(3).enumerate() {
            let preview = if line.len() > 80 {
                format!("{}...", &line[..77])
            } else {
                line.clone()
            };
            println!("  [{}] {}", i + 1, preview.dimmed());
        }
        println!();
    }

    if format == "json" {
        // JSON format: send each line individually
        let pb = indicatif::ProgressBar::new(total as u64);
        pb.set_style(
            indicatif::ProgressStyle::default_bar()
                .template(
                    "{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} ({eta})",
                )?
                .progress_chars("#>-"),
        );

        let mut success = 0;
        let mut failed = 0;
        let mut last_error: Option<String> = None;

        for line in &lines {
            let url = format!("{}/api/logs", api_url);
            match client
                .post(&url)
                .header("Content-Type", "application/json")
                .body(line.clone())
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => success += 1,
                Ok(resp) => {
                    failed += 1;
                    if verbose {
                        let status = resp.status();
                        let text = resp.text().await.unwrap_or_default();
                        last_error = Some(format!("{}: {}", status, text));
                    }
                }
                Err(e) => {
                    failed += 1;
                    if verbose {
                        last_error = Some(e.to_string());
                    }
                }
            }
            pb.inc(1);
        }

        pb.finish_with_message("Done!");
        println!("\n{}", "Results:".green().bold());
        println!("  {} {}", "Success:".dimmed(), success.to_string().green());
        println!("  {} {}", "Failed:".dimmed(), failed.to_string().red());

        if verbose {
            if let Some(err) = last_error {
                println!("\n{} {}", "Last error:".red(), err);
            }
        }
    } else {
        // Raw format (apache, nginx, syslog): send all lines in one batch
        println!("Sending {} lines as batch...", total);

        let url = format!("{}/api/logs/raw", api_url);
        let body = serde_json::json!({
            "format": format,
            "service": service,
            "lines": lines
        });

        if verbose {
            println!("{} POST {}", "Request:".yellow(), url);
        }

        match client
            .post(&url)
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
        {
            Ok(resp) => {
                if resp.status().is_success() {
                    let response_text = resp.text().await.unwrap_or_default();
                    println!(
                        "\n{} Ingested {} logs successfully!",
                        "✓".green().bold(),
                        total
                    );
                    if verbose && !response_text.is_empty() {
                        println!("{} {}", "Response:".yellow(), response_text);
                    }
                } else {
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    println!("\n{} Failed: {} - {}", "✗".red().bold(), status, text);
                    if verbose {
                        println!("\n{}", "Troubleshooting tips:".yellow().bold());
                        println!("  1. Check if API is running: curl {}/api/health", api_url);
                        println!("  2. Check log format matches your file type");
                        println!("  3. View sample of your file to verify format");
                    }
                }
            }
            Err(e) => {
                println!("\n{} Error: {}", "✗".red().bold(), e);
                if verbose {
                    println!("\n{}", "Connection troubleshooting:".yellow().bold());
                    println!("  1. Verify API URL is correct: {}", api_url);
                    println!("  2. Check if service is running");
                    println!("  3. Check network connectivity");
                }
            }
        }
    }

    Ok(())
}

async fn show_logs(
    client: &reqwest::Client,
    api_url: &str,
    limit: usize,
    level: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let query = level.unwrap_or_else(|| "*".to_string());

    println!("\n{}", "📋 Recent Logs".cyan().bold());
    println!("{}", "─".repeat(80).dimmed());

    let url = format!(
        "{}/api/search?q={}&limit={}",
        api_url,
        urlencoding::encode(&query),
        limit
    );
    let response = client.get(&url).send().await?;

    if !response.status().is_success() {
        let error = response.text().await?;
        println!("{} {}", "Error:".red().bold(), error);
        return Ok(());
    }

    let results: Vec<SearchResult> = response.json().await?;

    for r in results {
        let level_colored = match r.level.to_lowercase().as_str() {
            "error" => format!("[{}]", r.level).red().to_string(),
            "warn" => format!("[{}]", r.level).yellow().to_string(),
            "info" => format!("[{}]", r.level).green().to_string(),
            "debug" => format!("[{}]", r.level).blue().to_string(),
            _ => format!("[{}]", r.level),
        };

        let time = if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&r.timestamp) {
            dt.format("%Y-%m-%d %H:%M:%S").to_string()
        } else {
            r.timestamp.clone()
        };

        println!(
            "{} {} {} {}",
            time.dimmed(),
            level_colored,
            r.service.cyan(),
            r.message
        );
    }

    Ok(())
}

// Response types for stats API
#[derive(Deserialize)]
struct StatsResponse {
    total_logs: u64,
    logs_24h: u64,
    error_count: u64,
    services_count: u64,
    embeddings_count: u64,
    storage_mb: f64,
    /// "full" or "lite"; missing on v0.2.0 APIs.
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    log_backend: Option<String>,
    #[serde(default)]
    vector_backend: Option<String>,
}

async fn show_stats(
    client: &reqwest::Client,
    api_url: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("\n{}", "📊 System Statistics".cyan().bold());
    println!("{}", "─".repeat(50).dimmed());

    // Try API first, fallback to direct queries
    let url = format!("{}/api/stats", api_url);
    match client.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => {
            let stats: StatsResponse = resp.json().await?;
            if let Some(mode) = &stats.mode {
                println!(
                    "  {} {} ({} + {})",
                    "Mode:".dimmed(),
                    mode.cyan(),
                    stats.log_backend.as_deref().unwrap_or("?"),
                    stats.vector_backend.as_deref().unwrap_or("?")
                );
            }
            println!(
                "  {} {}",
                "Total Logs:".dimmed(),
                stats.total_logs.to_string().green()
            );
            println!(
                "  {} {}",
                "Logs (24h):".dimmed(),
                stats.logs_24h.to_string().yellow()
            );
            println!(
                "  {} {}",
                "Errors:".dimmed(),
                stats.error_count.to_string().red()
            );
            println!(
                "  {} {}",
                "Services:".dimmed(),
                stats.services_count.to_string().cyan()
            );
            println!(
                "  {} {}",
                "Embeddings:".dimmed(),
                stats.embeddings_count.to_string().magenta()
            );
            println!("  {} {:.2} MB", "Storage:".dimmed(), stats.storage_mb);
        }
        Ok(resp) => {
            // The API answered but refused (for example a wrong API key).
            // Lite has no ClickHouse to fall back to, so say what happened.
            println!("  {} /api/stats: HTTP {}", "✗".red(), resp.status());
        }
        Err(_) => {
            // Fallback when the API is down (Full only: Lite runs the API,
            // so there is nothing else to ask). Query ClickHouse directly.
            println!("  {} (querying directly...)", "API unavailable".yellow());

            // Get basic counts from ClickHouse
            let ch_url = "http://localhost:8123";

            // Total logs
            match client
                .get(format!(
                    "{}/?query=SELECT%20count(*)%20FROM%20logai.logs",
                    ch_url
                ))
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    let count = resp.text().await?.trim().to_string();
                    println!("  {} {}", "Total Logs:".dimmed(), count.green());
                }
                _ => println!("  {} {}", "Total Logs:".dimmed(), "N/A".red()),
            }

            // Logs last 24h
            match client.get(format!("{}/?query=SELECT%20count(*)%20FROM%20logai.logs%20WHERE%20timestamp%20%3E%20now()%20-%20INTERVAL%201%20DAY", ch_url)).send().await {
                Ok(resp) if resp.status().is_success() => {
                    let count = resp.text().await?.trim().to_string();
                    println!("  {} {}", "Logs (24h):".dimmed(), count.yellow());
                }
                _ => println!("  {} {}", "Logs (24h):".dimmed(), "N/A".red()),
            }

            // Error count
            match client.get(format!("{}/?query=SELECT%20count(*)%20FROM%20logai.logs%20WHERE%20level%20%3D%20%27Error%27", ch_url)).send().await {
                Ok(resp) if resp.status().is_success() => {
                    let count = resp.text().await?.trim().to_string();
                    println!("  {} {}", "Errors:".dimmed(), count.red());
                }
                _ => println!("  {} {}", "Errors:".dimmed(), "N/A".red()),
            }

            // Unique services
            match client
                .get(format!(
                    "{}/?query=SELECT%20count(DISTINCT%20service)%20FROM%20logai.logs",
                    ch_url
                ))
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    let count = resp.text().await?.trim().to_string();
                    println!("  {} {}", "Services:".dimmed(), count.cyan());
                }
                _ => println!("  {} {}", "Services:".dimmed(), "N/A".red()),
            }

            // Qdrant embeddings count
            match client
                .get("http://localhost:6333/collections/log_embeddings")
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    let body: serde_json::Value = resp.json().await?;
                    if let Some(count) = body["result"]["points_count"].as_u64() {
                        println!(
                            "  {} {}",
                            "Embeddings:".dimmed(),
                            count.to_string().magenta()
                        );
                    }
                }
                _ => println!("  {} {}", "Embeddings:".dimmed(), "N/A".red()),
            }
        }
    }

    println!();
    Ok(())
}

fn start_server(port: u16) -> Result<(), Box<dyn std::error::Error>> {
    println!("\n{}", "🚀 Starting LogAI API Server...".cyan().bold());
    println!("{}", "─".repeat(40).dimmed());
    println!("  {} {}", "Port:".dimmed(), port.to_string().green());
    println!("  {} http://localhost:{}", "URL:".dimmed(), port);
    println!();
    println!("{}", "Press Ctrl+C to stop".dimmed());
    println!();

    // Find the logai-api binary
    let binary = std::env::current_exe()?
        .parent()
        .map(|p| p.join("logai-api"))
        .unwrap_or_else(|| std::path::PathBuf::from("./target/release/logai-api"));

    if !binary.exists() {
        println!(
            "{} logai-api binary not found at {:?}",
            "Error:".red().bold(),
            binary
        );
        println!("Run: cargo build --release");
        return Ok(());
    }

    // Start the API server
    let status = ProcessCommand::new(&binary)
        .env("PORT", port.to_string())
        .status()?;

    if !status.success() {
        println!(
            "{} Server exited with status: {}",
            "Error:".red().bold(),
            status
        );
    }

    Ok(())
}

#[derive(Deserialize)]
struct AlertResponse {
    alerts: Vec<AlertItem>,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct AlertItem {
    id: String,
    service: String,
    severity: String,
    message: String,
    status: String,
    fired_at: String,
}

async fn show_alerts(
    client: &reqwest::Client,
    api_url: &str,
    status_filter: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("\n{}", "🚨 Active Alerts".cyan().bold());
    println!("{}", "─".repeat(60).dimmed());

    // Try API first
    let url = match &status_filter {
        Some(s) => format!("{}/api/alerts?status={}", api_url, s),
        None => format!("{}/api/alerts", api_url),
    };

    match client.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => {
            let data: AlertResponse = resp.json().await?;

            if data.alerts.is_empty() {
                println!("  {} No active alerts", "✓".green());
            } else {
                let mut table = Table::new();
                table.load_preset(UTF8_FULL);
                table.set_header(vec!["Status", "Severity", "Service", "Message", "Time"]);

                for alert in &data.alerts {
                    let status_colored = match alert.status.as_str() {
                        "firing" => "🔥 FIRING".red().to_string(),
                        "acknowledged" => "👁 ACK".yellow().to_string(),
                        _ => alert.status.clone(),
                    };

                    let severity_colored = match alert.severity.to_lowercase().as_str() {
                        "critical" => alert.severity.red().bold().to_string(),
                        "warning" => alert.severity.yellow().to_string(),
                        _ => alert.severity.clone(),
                    };

                    let msg = if alert.message.len() > 35 {
                        format!("{}...", &alert.message[..32])
                    } else {
                        alert.message.clone()
                    };

                    table.add_row(vec![
                        status_colored,
                        severity_colored,
                        alert.service.clone(),
                        msg,
                        alert.fired_at.clone(),
                    ]);
                }

                println!("{table}");
                println!(
                    "\n{} {} alerts",
                    "Total:".dimmed(),
                    data.alerts.len().to_string().yellow()
                );
            }
        }
        _ => {
            println!(
                "  {} Could not reach the alerts API at {}",
                "⚠".yellow(),
                api_url
            );
            println!();
            println!("  To run background anomaly detection and Slack alerts directly:");
            println!(
                "  {}",
                "RUST_LOG=info cargo run -p logai-anomaly --bin anomaly-runner".dimmed()
            );
        }
    }

    println!();
    Ok(())
}

#[derive(Deserialize)]
struct AnomalyResponse {
    anomalies: Vec<AnomalyItem>,
    checked_at: String,
}

#[derive(Deserialize)]
struct AnomalyItem {
    service: String,
    rule: String,
    severity: String,
    message: String,
    current_value: f64,
    expected_value: f64,
}

async fn check_anomalies(
    client: &reqwest::Client,
    api_url: &str,
    service_filter: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("\n{}", "🔎 Anomaly Detection".cyan().bold());
    println!("{}", "─".repeat(60).dimmed());

    // Try API
    let url = match &service_filter {
        Some(s) => format!("{}/api/anomalies?service={}", api_url, s),
        None => format!("{}/api/anomalies", api_url),
    };

    match client.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => {
            let data: AnomalyResponse = resp.json().await?;

            println!("  {} {}", "Checked at:".dimmed(), data.checked_at);
            println!();

            if data.anomalies.is_empty() {
                println!("  {} No anomalies detected", "✓".green());
            } else {
                for anomaly in &data.anomalies {
                    let severity_icon = match anomaly.severity.to_lowercase().as_str() {
                        "critical" => "🔴",
                        "warning" => "🟡",
                        _ => "🔵",
                    };

                    println!(
                        "  {} {} {} {}",
                        severity_icon,
                        format!("[{}]", anomaly.severity).red(),
                        anomaly.service.cyan(),
                        anomaly.rule.dimmed()
                    );
                    println!("     {}", anomaly.message);
                    println!(
                        "     {} current={:.1} expected={:.1}",
                        "→".dimmed(),
                        anomaly.current_value,
                        anomaly.expected_value
                    );
                    println!();
                }
                println!(
                    "{} {} anomalies found",
                    "Total:".dimmed(),
                    data.anomalies.len().to_string().red()
                );
            }
        }
        _ => {
            println!(
                "  {} Could not reach the anomalies API at {}",
                "⚠".yellow(),
                api_url
            );
            println!();
            println!("  Ensure the API server is running, or run the anomaly runner directly:");
            println!(
                "  {}",
                "RUST_LOG=info cargo run -p logai-anomaly --bin anomaly-runner".dimmed()
            );
        }
    }

    println!();
    Ok(())
}

// Chat types
#[derive(Serialize)]
struct ChatRequest {
    session_id: String,
    message: String,
    history: Vec<ChatHistoryMessage>,
}

#[derive(Serialize)]
struct ChatHistoryMessage {
    role: String,
    content: String,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct ChatResponse {
    answer: String,
    sources_count: usize,
    response_time_ms: u128,
    provider: String,
    context_logs: usize,
    conversation_turn: usize,
    #[serde(default)]
    source_logs: Vec<String>,
}

/// Interactive chat mode - the core debugging experience
async fn interactive_chat(
    client: &reqwest::Client,
    api_url: &str,
    initial_question: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Generate unique session ID
    let session_id = uuid::Uuid::new_v4().to_string();

    // Print banner
    println!();
    println!(
        "{}",
        "╔════════════════════════════════════════════════════════════════╗".cyan()
    );
    println!(
        "{}",
        "║           🤖 LogAI Interactive Debugging Chat                  ║"
            .cyan()
            .bold()
    );
    println!(
        "{}",
        "╠════════════════════════════════════════════════════════════════╣".cyan()
    );
    println!(
        "{}",
        "║  Ask questions about your logs in natural language.            ║".cyan()
    );
    println!(
        "{}",
        "║  The AI remembers conversation context for follow-up queries.  ║".cyan()
    );
    println!(
        "{}",
        "║                                                                ║".cyan()
    );
    println!(
        "{}",
        "║  Commands:                                                     ║".cyan()
    );
    println!(
        "{}",
        "║    /help     - Show available commands                         ║".cyan()
    );
    println!(
        "{}",
        "║    /clear    - Clear conversation history                      ║".cyan()
    );
    println!(
        "{}",
        "║    /logs     - Show source logs from last query                ║".cyan()
    );
    println!(
        "{}",
        "║    /tips     - Show debugging tips                             ║".cyan()
    );
    println!(
        "{}",
        "║    /status   - Show system status                              ║".cyan()
    );
    println!(
        "{}",
        "║    /exit     - Exit chat                                       ║".cyan()
    );
    println!(
        "{}",
        "╚════════════════════════════════════════════════════════════════╝".cyan()
    );
    println!();
    println!("{} {}", "Session:".dimmed(), session_id[..8].yellow());
    println!();

    // Track conversation
    let mut conversation_history: Vec<(String, String)> = Vec::new();
    let mut last_sources = 0usize;
    let mut last_source_logs: Vec<String> = Vec::new();

    // Handle initial question if provided
    if let Some(ref q) = initial_question {
        process_chat_message(
            client,
            api_url,
            &session_id,
            q,
            &mut conversation_history,
            &mut last_sources,
            &mut last_source_logs,
        )
        .await?;
    }

    // REPL loop
    let stdin = io::stdin();
    loop {
        // Print prompt
        print!("{} ", "You:".green().bold());
        io::stdout().flush()?;

        // Read input
        let mut input = String::new();
        stdin.lock().read_line(&mut input)?;
        let input = input.trim();

        // Skip empty
        if input.is_empty() {
            continue;
        }

        // Handle commands
        if input.starts_with('/') {
            match input.to_lowercase().as_str() {
                "/exit" | "/quit" | "/q" => {
                    println!("\n{}", "Goodbye! Happy debugging! 👋".cyan());
                    break;
                }
                "/help" | "/h" => {
                    println!();
                    println!("{}", "Available Commands:".yellow().bold());
                    println!("  {}  - Show this help", "/help".cyan());
                    println!("  {} - Start fresh conversation", "/clear".cyan());
                    println!("  {}  - Show example questions", "/tips".cyan());
                    println!("  {}  - Exit chat", "/exit".cyan());
                    println!();
                    println!("{}", "Example Questions:".yellow().bold());
                    println!("  • {}", "What errors happened in the last hour?".dimmed());
                    println!(
                        "  • {}",
                        "Are there any timeout issues in payment-service?".dimmed()
                    );
                    println!(
                        "  • {}",
                        "What's causing the database connection failures?".dimmed()
                    );
                    println!("  • {}", "Show me the error pattern for nginx".dimmed());
                    println!("  • {}", "Why is auth-service failing?".dimmed());
                    println!();
                }
                "/clear" | "/new" => {
                    conversation_history.clear();
                    println!("\n{} Starting fresh conversation.\n", "✓".green());
                }
                "/tips" => {
                    println!();
                    println!("{}", "🎯 Debugging Tips:".yellow().bold());
                    println!();
                    println!("  {}", "1. Start broad, then narrow down:".cyan());
                    println!("     \"What are the main errors today?\"");
                    println!("     → \"Tell me more about the timeout errors\"");
                    println!("     → \"What service is causing most timeouts?\"");
                    println!();
                    println!("  {}", "2. Ask for root causes:".cyan());
                    println!("     \"What's the root cause of these connection failures?\"");
                    println!();
                    println!("  {}", "3. Request correlations:".cyan());
                    println!("     \"Are payment errors related to database issues?\"");
                    println!();
                    println!("  {}", "4. Ask for fixes:".cyan());
                    println!("     \"How can I fix these timeout errors?\"");
                    println!();
                }
                "/status" => {
                    check_status(client, api_url).await?;
                }
                "/logs" => {
                    if last_source_logs.is_empty() {
                        println!("\n{} No logs from last query.\n", "⚠".yellow());
                    } else {
                        println!();
                        println!("{}", "📋 Source Logs:".yellow().bold());
                        println!("{}", "─".repeat(60).dimmed());
                        for (i, log) in last_source_logs.iter().enumerate() {
                            println!("{} {}", format!("[{}]", i + 1).dimmed(), log);
                        }
                        println!("{}", "─".repeat(60).dimmed());
                        println!();
                    }
                }
                _ => {
                    println!(
                        "{} Unknown command. Type {} for help.",
                        "⚠".yellow(),
                        "/help".cyan()
                    );
                }
            }
            continue;
        }

        // Process as chat message
        process_chat_message(
            client,
            api_url,
            &session_id,
            input,
            &mut conversation_history,
            &mut last_sources,
            &mut last_source_logs,
        )
        .await?;
    }

    Ok(())
}

async fn process_chat_message(
    client: &reqwest::Client,
    api_url: &str,
    session_id: &str,
    message: &str,
    history: &mut Vec<(String, String)>,
    last_sources: &mut usize,
    last_source_logs: &mut Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    println!();
    println!("{}", "Thinking...".dimmed());

    let url = format!("{}/api/chat", api_url);

    // Build history messages
    let mut history_messages = Vec::new();
    for (q, a) in history.iter() {
        history_messages.push(ChatHistoryMessage {
            role: "user".to_string(),
            content: q.clone(),
        });
        history_messages.push(ChatHistoryMessage {
            role: "assistant".to_string(),
            content: a.clone(),
        });
    }

    let request_body = ChatRequest {
        session_id: session_id.to_string(),
        message: message.to_string(),
        history: history_messages,
    };

    let start = std::time::Instant::now();

    let response = client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&request_body)
        .send()
        .await;

    match response {
        Ok(resp) if resp.status().is_success() => {
            let result: ChatResponse = resp.json().await?;
            let elapsed = start.elapsed().as_millis();

            // Clear "Thinking..." and print answer
            print!("\x1B[1A\x1B[2K"); // Move up and clear line

            println!("{}", "─".repeat(60).dimmed());
            println!("{}", "AI:".cyan().bold());
            println!();

            // Print answer with word wrapping
            print_wrapped(&result.answer, 70);

            println!();
            println!("{}", "─".repeat(60).dimmed());
            println!(
                "{} {} | {} {} | {} {}ms | {} {}",
                "Sources:".dimmed(),
                result.sources_count.to_string().yellow(),
                "Turn:".dimmed(),
                result.conversation_turn.to_string().cyan(),
                "Time:".dimmed(),
                elapsed.to_string().yellow(),
                "Provider:".dimmed(),
                result.provider.magenta()
            );
            println!();

            // Store in history
            history.push((message.to_string(), result.answer.clone()));
            *last_sources = result.sources_count;
            *last_source_logs = result.source_logs.clone();

            // Keep history manageable (last 10 turns)
            if history.len() > 10 {
                history.remove(0);
            }
        }
        Ok(resp) => {
            print!("\x1B[1A\x1B[2K");
            let status = resp.status();
            let error = resp.text().await.unwrap_or_default();

            if status.as_u16() == 404 {
                // Fallback to /api/ask if /api/chat not available
                println!(
                    "{} Chat API not available, using single-query mode.",
                    "⚠".yellow()
                );
                println!("{}", "─".repeat(60).dimmed());

                // Use ask endpoint as fallback
                let ask_url = format!("{}/api/ask?q={}", api_url, urlencoding::encode(message));
                match client.get(&ask_url).send().await {
                    Ok(ask_resp) if ask_resp.status().is_success() => {
                        let result: AskResponse = ask_resp.json().await?;
                        println!("{}", "AI:".cyan().bold());
                        println!();
                        print_wrapped(&result.answer, 70);
                        println!();
                        println!("{}", "─".repeat(60).dimmed());
                        println!(
                            "{} {} | {} {}ms",
                            "Sources:".dimmed(),
                            result.sources_count.to_string().yellow(),
                            "Time:".dimmed(),
                            result.response_time_ms.to_string().yellow()
                        );
                        println!();

                        history.push((message.to_string(), result.answer.clone()));
                    }
                    _ => {
                        println!("{} Could not get response.", "Error:".red().bold());
                    }
                }
            } else {
                println!("{} {} - {}", "Error:".red().bold(), status, error);
            }
        }
        Err(e) => {
            print!("\x1B[1A\x1B[2K");
            println!("{} Connection failed: {}", "Error:".red().bold(), e);
            println!(
                "{}",
                "Make sure the API server is running (logai serve)".dimmed()
            );
        }
    }

    Ok(())
}

/// Print text with word wrapping
fn print_wrapped(text: &str, width: usize) {
    for line in text.lines() {
        if line.len() <= width {
            println!("  {}", line);
        } else {
            // Word wrap
            let mut current_line = String::new();
            for word in line.split_whitespace() {
                if current_line.len() + word.len() + 1 > width && !current_line.is_empty() {
                    println!("  {}", current_line);
                    current_line.clear();
                }
                if !current_line.is_empty() {
                    current_line.push(' ');
                }
                current_line.push_str(word);
            }
            if !current_line.is_empty() {
                println!("  {}", current_line);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A one-request-per-connection HTTP server: `answer(request text)`
    /// gives the whole response. Returns its base URL and every request.
    async fn fake_server(
        answer: fn(&str) -> String,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                log.lock().unwrap().push(req.clone());
                let _ = sock.write_all(answer(&req).as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (base, seen)
    }

    fn reply(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn a_refused_key_is_reported_as_an_auth_problem() {
        let (base, _) = fake_server(|_| reply("401 Unauthorized", r#"{"error":"x"}"#)).await;
        let client = build_client(Some("wrong")).unwrap();
        assert_eq!(
            api_mode(&client, &base).await,
            Err(ModeError::Refused(
                reqwest::StatusCode::UNAUTHORIZED,
                Some("x".into())
            ))
        );
        let (base, _) = fake_server(|_| {
            reply(
                "403 Forbidden",
                r#"{"error":"This host name is not allowed.","code":403}"#,
            )
        })
        .await;
        let r = api_mode(&client, &base).await;
        assert_eq!(
            r,
            Err(ModeError::Refused(
                reqwest::StatusCode::FORBIDDEN,
                Some("This host name is not allowed.".into())
            ))
        );
        let Err(ModeError::Refused(status, message)) = r else {
            unreachable!()
        };
        assert!(refused_hint(status, message.as_deref()).contains("host name"));
        let (base, _) = fake_server(|_| reply("429 Too Many Requests", "{}")).await;
        let r = api_mode(&client, &base).await;
        assert_eq!(
            r,
            Err(ModeError::Refused(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                None
            ))
        );
        assert!(refused_hint(reqwest::StatusCode::TOO_MANY_REQUESTS, None).contains("too many"));
        let (base, _) = fake_server(|_| reply("500 Internal Server Error", "{}")).await;
        assert!(matches!(
            api_mode(&client, &base).await,
            Err(ModeError::Other(_))
        ));
    }

    #[tokio::test]
    async fn the_api_key_never_follows_a_redirect() {
        let (other, other_seen) = fake_server(|_| reply("200 OK", r#"{"mode":"lite"}"#)).await;
        // The redirect target is only known at run time, so the API under
        // test reads it from the request path it is given.
        static TARGET: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        TARGET.set(other.clone()).unwrap();
        let (api, _) = fake_server(|_| {
            format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: {}/api/stats\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                TARGET.get().unwrap()
            )
        })
        .await;
        let client = build_client(Some("secret-key")).unwrap();
        let r = api_mode(&client, &api).await;
        assert_eq!(
            r,
            Err(ModeError::Other("HTTP 307 Temporary Redirect".into()))
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            other_seen.lock().unwrap().is_empty(),
            "the key was sent to the redirect target"
        );
    }
}
