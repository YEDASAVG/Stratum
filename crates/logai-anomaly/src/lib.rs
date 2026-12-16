//! LogAI Anomaly Detection & Alerting

pub mod alerting;
pub mod config;
pub mod detection;
pub mod notify;
pub mod runner;
pub mod slack;

pub use alerting::AlertEngine;
pub use config::AnomalyConfig;
pub use detection::AnomalyDetector;
pub use notify::{AlertEvent, AlertMessage, Notifier, NotifyError, build_notifiers};
pub use runner::AnomalyRunner;
pub use slack::SlackClient;
