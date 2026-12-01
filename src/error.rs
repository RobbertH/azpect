//! Central error type. We use [`anyhow::Error`] in public signatures across the
//! crate for ergonomics; this module exists so individual modules can reach for
//! a richer typed error if they need to expose specific failure modes (e.g. the
//! Logs view distinguishing "no diagnostic settings configured" from a 401).

use thiserror::Error;

#[derive(Debug, Error)]
pub enum AzpectError {
    #[error("resource has no log destination configured")]
    NoLogDestination,

    #[error("metric {0} not available for this resource type")]
    UnsupportedMetric(String),
}
