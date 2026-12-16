//! Worker settings from the environment. A value that does not parse stops
//! startup with a clear message (no silent defaults, lite.md section 6.2).

use logai_pipeline::DEFAULT_QUEUE_CAPACITY;

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub nats_url: String,
    pub clickhouse_url: String,
    pub qdrant_url: String,
    /// `STRATUM_EMBED_DEDUP`: Full default false (one vector per log).
    pub dedup: bool,
    /// `STRATUM_QUEUE_CAPACITY`: entries held between NATS and the store.
    pub queue_capacity: usize,
    /// `STRATUM_RETENTION_DAYS`: unset keeps everything (v0.2.0 behaviour).
    pub retention_days: Option<u32>,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Reads settings through `get`. Empty values count as unset, because
    /// Compose passes `${VAR:-}` through as an empty string.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let get = |name: &str| {
            get(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let or = |name: &str, default: &str| get(name).unwrap_or_else(|| default.to_string());
        Ok(Self {
            nats_url: or("NATS_URL", "localhost:4222"),
            clickhouse_url: or("CLICKHOUSE_URL", "http://localhost:8123"),
            qdrant_url: or("QDRANT_URL", "http://localhost:6334"),
            dedup: match get("STRATUM_EMBED_DEDUP") {
                None => false,
                Some(v) => parse_bool("STRATUM_EMBED_DEDUP", &v)?,
            },
            queue_capacity: match get("STRATUM_QUEUE_CAPACITY") {
                None => DEFAULT_QUEUE_CAPACITY,
                Some(v) => parse_positive("STRATUM_QUEUE_CAPACITY", &v)?,
            },
            retention_days: match get("STRATUM_RETENTION_DAYS") {
                None => None,
                Some(v) => Some(parse_positive("STRATUM_RETENTION_DAYS", &v)?),
            },
        })
    }
}

fn parse_bool(name: &str, value: &str) -> Result<bool, String> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(format!("{name}={value:?} is not valid: use true or false")),
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config(vars: &[(&str, &str)]) -> Result<Config, String> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|name| map.get(name).cloned())
    }

    #[test]
    fn defaults_match_v0_2_0() {
        let c = config(&[]).unwrap();
        assert_eq!(c.nats_url, "localhost:4222");
        assert_eq!(c.clickhouse_url, "http://localhost:8123");
        assert_eq!(c.qdrant_url, "http://localhost:6334");
        assert!(!c.dedup, "Full keeps one vector per log by default");
        assert_eq!(c.queue_capacity, 10_000);
        assert_eq!(c.retention_days, None, "no deletes unless asked");
    }

    #[test]
    fn empty_values_count_as_unset() {
        let c = config(&[
            ("STRATUM_EMBED_DEDUP", ""),
            ("STRATUM_RETENTION_DAYS", " "),
            ("NATS_URL", ""),
        ])
        .unwrap();
        assert!(!c.dedup);
        assert_eq!(c.retention_days, None);
        assert_eq!(c.nats_url, "localhost:4222");
    }

    #[test]
    fn values_are_read() {
        let c = config(&[
            ("NATS_URL", "nats:4222"),
            ("STRATUM_EMBED_DEDUP", "TRUE"),
            ("STRATUM_QUEUE_CAPACITY", "500"),
            ("STRATUM_RETENTION_DAYS", "30"),
        ])
        .unwrap();
        assert_eq!(c.nats_url, "nats:4222");
        assert!(c.dedup);
        assert_eq!(c.queue_capacity, 500);
        assert_eq!(c.retention_days, Some(30));
    }

    #[test]
    fn bad_values_stop_startup_with_the_variable_name() {
        for (name, value) in [
            ("STRATUM_EMBED_DEDUP", "maybe"),
            ("STRATUM_QUEUE_CAPACITY", "0"),
            ("STRATUM_QUEUE_CAPACITY", "lots"),
            ("STRATUM_RETENTION_DAYS", "0"),
            ("STRATUM_RETENTION_DAYS", "-3"),
            ("STRATUM_RETENTION_DAYS", "7d"),
        ] {
            let err = config(&[(name, value)]).unwrap_err();
            assert!(err.contains(name), "{err}");
        }
    }
}
