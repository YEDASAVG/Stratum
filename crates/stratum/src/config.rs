//! Settings from the environment (lite.md section 6.2).
//!
//! Every value is read through a lookup function, so tests pass a map
//! instead of changing the process environment. Empty values count as unset
//! (Compose passes `${VAR:-}` through as an empty string). A `STRATUM_*`
//! value that does not parse stops startup with a message naming the
//! variable; nothing falls back to a default silently.

use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::time::Duration;

use logai_collector::{CollectMode, CollectorConfig};
use logai_pipeline::DEFAULT_QUEUE_CAPACITY;

/// Default port for the dashboard and the API.
pub const DEFAULT_PORT: u16 = 3000;
/// Data directory when `STRATUM_DATA_DIR` is unset (the image sets `/data`).
pub const DEFAULT_DATA_DIR: &str = "./stratum-data";
/// Static dashboard files when `STRATUM_WEB_DIR` is unset.
pub const DEFAULT_WEB_DIR: &str = "/app/web";
/// Rules shipped with the image (relative to the working directory `/app`).
pub const BUNDLED_ANOMALY_CONFIG: &str = "config/anomaly-rules.toml";
/// File name of the optional rules override in the data directory.
pub const DATA_DIR_ANOMALY_CONFIG: &str = "anomaly-rules.toml";
/// API the collector posts to when `STRATUM_API_URL` is unset.
pub const DEFAULT_API_URL: &str = "http://localhost:3000";

/// `STRATUM_COLLECT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectSwitch {
    /// On if the Docker endpoint answers at startup.
    Auto,
    /// Always on; warns and keeps retrying while Docker is unreachable.
    On,
    Off,
}

/// Where the anomaly rules come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnomalySource {
    /// `ANOMALY_CONFIG` was set: the file must exist.
    Explicit(PathBuf),
    /// Not set: the data directory override if present, else the bundled
    /// file, else the built-in default rules.
    Default,
}

/// Docker collector settings shared by `serve` and `collect`.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectSettings {
    pub docker_host: Option<String>,
    pub mode: CollectMode,
    pub backfill: Duration,
    pub rate_per_sec: u32,
    pub burst: u32,
    pub self_container_id: Option<String>,
}

impl CollectSettings {
    /// The collector config with the state file in `data_dir`.
    pub fn collector_config(&self, data_dir: &std::path::Path) -> CollectorConfig {
        CollectorConfig {
            docker_host: self.docker_host.clone(),
            mode: self.mode,
            state_file: data_dir.join("collector-state.json"),
            self_container_id: self.self_container_id.clone(),
            backfill: self.backfill,
            rate_per_sec: self.rate_per_sec,
            burst: self.burst,
            ..CollectorConfig::default()
        }
    }

    /// The Docker endpoint that will be used, for log lines and the probe.
    pub fn effective_docker_host(&self, env_docker_host: Option<String>) -> String {
        self.docker_host
            .clone()
            .or(env_docker_host)
            .unwrap_or_else(|| logai_collector::DEFAULT_DOCKER_HOST.to_string())
    }
}

/// Settings for `stratum serve`.
#[derive(Debug, Clone, PartialEq)]
pub struct ServeConfig {
    pub port: u16,
    /// `STRATUM_BIND`: address to listen on, default `0.0.0.0` (every
    /// interface). `127.0.0.1` keeps Stratum local, for example behind a
    /// reverse proxy on the same host or with host networking.
    pub bind: IpAddr,
    pub data_dir: PathBuf,
    pub web_dir: PathBuf,
    pub retention_days: u32,
    pub vector_max: u64,
    pub store_raw: bool,
    pub embed_dedup: bool,
    pub queue_capacity: usize,
    pub collect: CollectSwitch,
    pub collector: CollectSettings,
    /// `LOGAI_API_KEY`. `None` means no auth (network trust).
    pub api_key: Option<String>,
    /// `STRATUM_ALLOWED_HOSTS`, else `DASHBOARD_ALLOWED_HOSTS`. Lower case.
    pub allowed_hosts: Vec<String>,
    pub anomaly: AnomalySource,
    /// `FASTEMBED_CACHE_DIR`, else `<data_dir>/models`.
    pub model_cache_dir: PathBuf,
}

/// Settings for `stratum collect`.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectConfig {
    pub api_url: String,
    pub api_key: Option<String>,
    pub data_dir: PathBuf,
    pub collector: CollectSettings,
}

type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

fn get(lookup: Lookup<'_>, name: &str) -> Option<String> {
    lookup(name)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

impl ServeConfig {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(&|name| std::env::var(name).ok())
    }

    pub fn from_lookup(lookup: Lookup<'_>) -> Result<Self, String> {
        let data_dir = data_dir(lookup);
        let model_cache_dir = get(lookup, "FASTEMBED_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("models"));
        let allowed_hosts = get(lookup, "STRATUM_ALLOWED_HOSTS")
            .or_else(|| get(lookup, "DASHBOARD_ALLOWED_HOSTS"))
            .map(|v| parse_host_list(&v))
            .unwrap_or_default();
        Ok(Self {
            port: match get(lookup, "PORT") {
                None => DEFAULT_PORT,
                Some(v) => v.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| {
                    format!("PORT={v:?} is not valid: use a port from 1 to 65535")
                })?,
            },
            bind: match get(lookup, "STRATUM_BIND") {
                None => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                Some(v) => v.trim_matches(['[', ']']).parse::<IpAddr>().map_err(|_| {
                    format!("STRATUM_BIND={v:?} is not valid: use an IP address such as 0.0.0.0 or 127.0.0.1")
                })?,
            },
            web_dir: get(lookup, "STRATUM_WEB_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_WEB_DIR)),
            retention_days: match get(lookup, "STRATUM_RETENTION_DAYS") {
                None => 7,
                Some(v) => parse_positive("STRATUM_RETENTION_DAYS", &v)?,
            },
            vector_max: match get(lookup, "STRATUM_VECTOR_MAX") {
                None => 200_000,
                Some(v) => parse_positive("STRATUM_VECTOR_MAX", &v)?,
            },
            store_raw: match get(lookup, "STRATUM_STORE_RAW") {
                None => false,
                Some(v) => parse_bool("STRATUM_STORE_RAW", &v)?,
            },
            embed_dedup: match get(lookup, "STRATUM_EMBED_DEDUP") {
                None => true,
                Some(v) => parse_bool("STRATUM_EMBED_DEDUP", &v)?,
            },
            queue_capacity: match get(lookup, "STRATUM_QUEUE_CAPACITY") {
                None => DEFAULT_QUEUE_CAPACITY,
                Some(v) => parse_positive("STRATUM_QUEUE_CAPACITY", &v)?,
            },
            collect: match get(lookup, "STRATUM_COLLECT") {
                None => CollectSwitch::Auto,
                Some(v) => match v.to_ascii_lowercase().as_str() {
                    "auto" => CollectSwitch::Auto,
                    "on" | "true" | "1" | "yes" => CollectSwitch::On,
                    "off" | "false" | "0" | "no" => CollectSwitch::Off,
                    _ => {
                        return Err(format!(
                            "STRATUM_COLLECT={v:?} is not valid: use auto, on or off"
                        ));
                    }
                },
            },
            collector: CollectSettings::from_lookup(lookup)?,
            api_key: get(lookup, "LOGAI_API_KEY"),
            allowed_hosts,
            anomaly: match get(lookup, "ANOMALY_CONFIG") {
                Some(path) => AnomalySource::Explicit(PathBuf::from(path)),
                None => AnomalySource::Default,
            },
            model_cache_dir,
            data_dir,
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("stratum.db")
    }
}

impl CollectConfig {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(&|name| std::env::var(name).ok())
    }

    pub fn from_lookup(lookup: Lookup<'_>) -> Result<Self, String> {
        let api_url = get(lookup, "STRATUM_API_URL").unwrap_or_else(|| DEFAULT_API_URL.into());
        if !(api_url.starts_with("http://") || api_url.starts_with("https://")) {
            return Err(format!(
                "STRATUM_API_URL={api_url:?} is not valid: use a URL such as http://api:3000"
            ));
        }
        Ok(Self {
            api_url,
            api_key: get(lookup, "LOGAI_API_KEY"),
            data_dir: data_dir(lookup),
            collector: CollectSettings::from_lookup(lookup)?,
        })
    }
}

impl CollectSettings {
    fn from_lookup(lookup: Lookup<'_>) -> Result<Self, String> {
        Ok(Self {
            docker_host: get(lookup, "DOCKER_HOST"),
            mode: match get(lookup, "STRATUM_COLLECT_MODE") {
                None => CollectMode::All,
                Some(v) => match v.to_ascii_lowercase().as_str() {
                    "all" => CollectMode::All,
                    "labeled" | "labelled" => CollectMode::Labeled,
                    _ => {
                        return Err(format!(
                            "STRATUM_COLLECT_MODE={v:?} is not valid: use all or labeled"
                        ));
                    }
                },
            },
            backfill: match get(lookup, "STRATUM_COLLECT_BACKFILL") {
                None => Duration::from_secs(3600),
                Some(v) => parse_duration("STRATUM_COLLECT_BACKFILL", &v)?,
            },
            rate_per_sec: match get(lookup, "STRATUM_COLLECT_RATE") {
                None => 200,
                Some(v) => parse_number("STRATUM_COLLECT_RATE", &v)?,
            },
            burst: match get(lookup, "STRATUM_COLLECT_BURST") {
                None => 2000,
                Some(v) => parse_positive("STRATUM_COLLECT_BURST", &v)?,
            },
            self_container_id: get(lookup, "STRATUM_SELF_CONTAINER"),
        })
    }
}

fn data_dir(lookup: Lookup<'_>) -> PathBuf {
    get(lookup, "STRATUM_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIR))
}

/// Comma-separated host names, as `DASHBOARD_ALLOWED_HOSTS` takes them.
pub fn parse_host_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .collect()
}

fn parse_bool(name: &str, value: &str) -> Result<bool, String> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(format!("{name}={value:?} is not valid: use true or false")),
    }
}

fn parse_number<T: std::str::FromStr>(name: &str, value: &str) -> Result<T, String> {
    value
        .parse::<T>()
        .map_err(|_| format!("{name}={value:?} is not valid: use a whole number"))
}

fn parse_positive<T>(name: &str, value: &str) -> Result<T, String>
where
    T: std::str::FromStr + PartialOrd + From<u8>,
{
    match value.parse::<T>() {
        Ok(n) if n >= T::from(1) => Ok(n),
        _ => Err(format!(
            "{name}={value:?} is not valid: use a whole number of at least 1"
        )),
    }
}

/// `90s`, `30m`, `1h`, `2d`, or plain seconds. `0` is allowed.
fn parse_duration(name: &str, value: &str) -> Result<Duration, String> {
    let bad = || {
        format!("{name}={value:?} is not valid: use a number with s, m, h or d, such as 1h or 30m")
    };
    let v = value.trim().to_ascii_lowercase();
    let (digits, unit) = match v.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => v.split_at(i),
        None => (v.as_str(), "s"),
    };
    let n: u64 = digits.parse().map_err(|_| bad())?;
    let secs = match unit {
        "s" => Some(n),
        "m" => n.checked_mul(60),
        "h" => n.checked_mul(3600),
        "d" => n.checked_mul(86_400),
        _ => None,
    }
    .ok_or_else(bad)?;
    Ok(Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn defaults_match_the_design() {
        let c = ServeConfig::from_lookup(&lookup(&[])).unwrap();
        assert_eq!(c.port, 3000);
        assert_eq!(c.bind, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(c.data_dir, PathBuf::from("./stratum-data"));
        assert_eq!(c.web_dir, PathBuf::from("/app/web"));
        assert_eq!(c.retention_days, 7);
        assert_eq!(c.vector_max, 200_000);
        assert!(!c.store_raw);
        assert!(c.embed_dedup);
        assert_eq!(c.queue_capacity, 10_000);
        assert_eq!(c.collect, CollectSwitch::Auto);
        assert_eq!(c.collector.mode, CollectMode::All);
        assert_eq!(c.collector.backfill, Duration::from_secs(3600));
        assert_eq!(c.collector.rate_per_sec, 200);
        assert_eq!(c.collector.burst, 2000);
        assert_eq!(c.api_key, None);
        assert!(c.allowed_hosts.is_empty());
        assert_eq!(c.anomaly, AnomalySource::Default);
        assert_eq!(c.model_cache_dir, PathBuf::from("./stratum-data/models"));
    }

    #[test]
    fn values_are_read() {
        let c = ServeConfig::from_lookup(&lookup(&[
            ("PORT", "8080"),
            ("STRATUM_BIND", "[::1]"),
            ("STRATUM_DATA_DIR", "/data"),
            ("STRATUM_RETENTION_DAYS", "30"),
            ("STRATUM_COLLECT", "off"),
            ("STRATUM_COLLECT_MODE", "labeled"),
            ("STRATUM_COLLECT_BACKFILL", "30m"),
            ("STRATUM_COLLECT_RATE", "0"),
            ("LOGAI_API_KEY", "k"),
            ("DASHBOARD_ALLOWED_HOSTS", "Stratum.lan, 10.0.0.5:3000"),
            ("ANOMALY_CONFIG", "/data/rules.toml"),
        ]))
        .unwrap();
        assert_eq!(c.port, 8080);
        assert_eq!(c.bind, "::1".parse::<IpAddr>().unwrap());
        assert_eq!(c.model_cache_dir, PathBuf::from("/data/models"));
        assert_eq!(c.retention_days, 30);
        assert_eq!(c.collect, CollectSwitch::Off);
        assert_eq!(c.collector.mode, CollectMode::Labeled);
        assert_eq!(c.collector.backfill, Duration::from_secs(1800));
        assert_eq!(c.collector.rate_per_sec, 0);
        assert_eq!(c.api_key.as_deref(), Some("k"));
        assert_eq!(c.allowed_hosts, vec!["stratum.lan", "10.0.0.5:3000"]);
        assert_eq!(
            c.anomaly,
            AnomalySource::Explicit(PathBuf::from("/data/rules.toml"))
        );
    }

    #[test]
    fn stratum_allowed_hosts_wins_over_the_dashboard_variable() {
        let c = ServeConfig::from_lookup(&lookup(&[
            ("STRATUM_ALLOWED_HOSTS", "a.lan"),
            ("DASHBOARD_ALLOWED_HOSTS", "b.lan"),
        ]))
        .unwrap();
        assert_eq!(c.allowed_hosts, vec!["a.lan"]);
    }

    #[test]
    fn empty_values_count_as_unset() {
        let c = ServeConfig::from_lookup(&lookup(&[
            ("LOGAI_API_KEY", ""),
            ("STRATUM_RETENTION_DAYS", " "),
            ("PORT", ""),
        ]))
        .unwrap();
        assert_eq!(c.api_key, None);
        assert_eq!(c.retention_days, 7);
        assert_eq!(c.port, 3000);
    }

    #[test]
    fn bad_values_stop_startup_with_the_variable_name() {
        for (name, value) in [
            ("PORT", "0"),
            ("PORT", "http"),
            ("STRATUM_BIND", "localhost"),
            ("STRATUM_RETENTION_DAYS", "0"),
            ("STRATUM_RETENTION_DAYS", "7d"),
            ("STRATUM_VECTOR_MAX", "-1"),
            ("STRATUM_STORE_RAW", "maybe"),
            ("STRATUM_EMBED_DEDUP", "2"),
            ("STRATUM_QUEUE_CAPACITY", "0"),
            ("STRATUM_COLLECT", "sometimes"),
            ("STRATUM_COLLECT_MODE", "some"),
            ("STRATUM_COLLECT_BACKFILL", "1w"),
            ("STRATUM_COLLECT_BACKFILL", "h"),
            ("STRATUM_COLLECT_RATE", "fast"),
            ("STRATUM_COLLECT_BURST", "0"),
        ] {
            let err = ServeConfig::from_lookup(&lookup(&[(name, value)])).unwrap_err();
            assert!(err.contains(name), "{name}={value}: {err}");
        }
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("X", "0").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration("X", "90").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("X", "90s").unwrap(), Duration::from_secs(90));
        assert_eq!(
            parse_duration("X", "2d").unwrap(),
            Duration::from_secs(172_800)
        );
        assert!(parse_duration("X", "-1h").is_err());
    }

    #[test]
    fn collect_config() {
        let c = CollectConfig::from_lookup(&lookup(&[
            ("STRATUM_API_URL", "http://api:3000"),
            ("LOGAI_API_KEY", "k"),
        ]))
        .unwrap();
        assert_eq!(c.api_url, "http://api:3000");
        assert_eq!(c.api_key.as_deref(), Some("k"));
        assert_eq!(
            c.collector.collector_config(&c.data_dir).state_file,
            PathBuf::from("./stratum-data/collector-state.json")
        );
        let d = CollectConfig::from_lookup(&lookup(&[])).unwrap();
        assert_eq!(d.api_url, "http://localhost:3000");
        assert!(CollectConfig::from_lookup(&lookup(&[("STRATUM_API_URL", "api:3000")])).is_err());
    }
}
