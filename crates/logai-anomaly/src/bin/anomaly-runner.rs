use logai_anomaly::AnomalyRunner;
use logai_anomaly::config::load_config;
use logai_store_full::{ClickHouseLogStore, DEFAULT_DATABASE};
use std::sync::Arc;
use tracing::{error, info, warn};

const DEFAULT_CONFIG_PATH: &str = "config/anomaly-rules.toml";
const DEFAULT_CLICKHOUSE_URL: &str = "http://localhost:8123";

fn env_non_empty(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// Strip any `user:pass@` userinfo from a URL before logging so credentials never leak.
fn redact_url_userinfo(raw: &str) -> String {
    let (scheme_prefix, after_scheme) = match raw.find("://") {
        Some(idx) if !raw[..idx].contains(['/', '?', '#']) => (&raw[..idx + 3], &raw[idx + 3..]),
        _ => ("", raw),
    };

    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let rest = &after_scheme[authority_end..];

    match authority.rfind('@') {
        Some(at_idx) => format!("{scheme_prefix}{}{rest}", &authority[at_idx + 1..]),
        None => raw.to_string(),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Load .env file when running locally (existing env vars take precedence)
    dotenvy::dotenv().ok();

    // Initialize tracing subscriber (matches logai-api and logai-worker)
    tracing_subscriber::fmt::init();

    let config_path = env_non_empty("ANOMALY_CONFIG", DEFAULT_CONFIG_PATH);
    let clickhouse_url = env_non_empty("CLICKHOUSE_URL", DEFAULT_CLICKHOUSE_URL);

    info!(config_path = %config_path, "Loading anomaly detection rules");
    let mut config = load_config(&config_path).map_err(|e| {
        error!(config_path = %config_path, error = %e, "Failed to load anomaly config");
        e
    })?;

    let from_env = config.apply_env_overrides().map_err(|e| {
        error!(error = %e, "Invalid notifier environment variables");
        e
    })?;
    if from_env.slack {
        info!("Slack notifications ENABLED (via SLACK_WEBHOOK_URL environment variable)");
    } else if config.slack.enabled {
        if config.slack.webhook_url.trim().is_empty() {
            warn!(
                "Slack notifications ENABLED in config, but webhook_url is empty; alerts will fail until a webhook is set"
            );
        } else {
            info!("Slack notifications ENABLED (via config file)");
        }
    }
    for (set, kind, variable) in [
        (from_env.ntfy, "ntfy", "STRATUM_NTFY_URL"),
        (from_env.discord, "discord", "STRATUM_DISCORD_WEBHOOK_URL"),
        (from_env.gotify, "gotify", "STRATUM_GOTIFY_URL"),
        (from_env.webhook, "webhook", "STRATUM_WEBHOOK_URL"),
    ] {
        if set {
            info!(
                notifier_kind = kind,
                variable,
                "Notifier configured from environment (replaces config entries of this type)"
            );
        }
    }

    // Validate every notifier now so a bad entry stops startup instead of
    // being skipped at run time. Logs name notifiers by kind and name only.
    let notifiers = logai_anomaly::notify::try_build_notifiers(&config).map_err(|e| {
        error!(error = %e, "Invalid notifier configuration");
        e
    })?;
    if notifiers.is_empty() {
        info!(
            "No notifiers configured; alerts are only logged (add [[notifiers]] to the config or set SLACK_WEBHOOK_URL, STRATUM_NTFY_URL, STRATUM_DISCORD_WEBHOOK_URL, STRATUM_GOTIFY_URL + STRATUM_GOTIFY_TOKEN or STRATUM_WEBHOOK_URL)"
        );
    }
    for notifier in &notifiers {
        info!(
            notifier_kind = notifier.kind(),
            notifier_name = notifier.name(),
            min_severity = notifier.min_severity().as_str(),
            notify_resolved = notifier.notify_resolved(),
            "Notifier enabled"
        );
    }
    drop(notifiers);

    let safe_clickhouse_url = redact_url_userinfo(&clickhouse_url);
    info!(
        clickhouse_url = %safe_clickhouse_url,
        database = DEFAULT_DATABASE,
        "Connecting anomaly detector to ClickHouse"
    );

    let store = Arc::new(ClickHouseLogStore::new(&clickhouse_url, DEFAULT_DATABASE));
    let mut runner = AnomalyRunner::from_config(config, store);
    runner
        .run_until(shutdown_signal())
        .await
        .map_err(|e| e as Box<dyn std::error::Error>)?;

    info!("Anomaly runner shut down cleanly");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            error!(error = %e, "Failed to install Ctrl+C signal handler");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(e) => {
                error!(error = %e, "Failed to install SIGTERM signal handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            info!("Received Ctrl+C");
        }
        _ = terminate => {
            info!("Received SIGTERM");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_redact_url_userinfo() {
        assert_eq!(
            redact_url_userinfo("http://localhost:8123"),
            "http://localhost:8123"
        );
        assert_eq!(
            redact_url_userinfo("http://admin:secret@clickhouse:8123"),
            "http://clickhouse:8123"
        );
        assert_eq!(
            redact_url_userinfo("https://user:p@ss@ch.internal:8443/logai?email=a@b.com"),
            "https://ch.internal:8443/logai?email=a@b.com"
        );
        assert_eq!(
            redact_url_userinfo("http://readonly@clickhouse:8123/"),
            "http://clickhouse:8123/"
        );
        assert_eq!(
            redact_url_userinfo("http://:secret@clickhouse:8123"),
            "http://clickhouse:8123"
        );
        assert_eq!(
            redact_url_userinfo("http://clickhouse:8123/path?email=a@b.com"),
            "http://clickhouse:8123/path?email=a@b.com"
        );
        assert_eq!(
            redact_url_userinfo("user:secret@localhost:8123"),
            "localhost:8123"
        );
    }
}
