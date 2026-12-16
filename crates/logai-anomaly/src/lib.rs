//! LogAI Anomaly Detection & Alerting

pub mod alerting;
pub mod config;
pub mod detection;
pub mod runner;
pub mod slack;

pub use alerting::AlertEngine;
pub use config::AnomalyConfig;
pub use detection::AnomalyDetector;
pub use runner::AnomalyRunner;
pub use slack::SlackClient;
