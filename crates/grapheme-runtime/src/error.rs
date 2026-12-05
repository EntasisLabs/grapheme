use serde_json::Value as JsonValue;
use thiserror::Error;

use crate::fuel::FuelExhausted;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("runtime error: {0}")]
    RuntimeError(String),

    /// A host fuel budget stopped this evaluation. The session can run the next one.
    #[error(transparent)]
    FuelExhausted(#[from] FuelExhausted),

    #[error("artifact compatibility error: {0}")]
    ArtifactCompatibilityError(String),

    #[error("artifact integrity error: {0}")]
    ArtifactIntegrityError(String),

    /// A store task finished without success. Earlier `apply` commits stay.
    /// `effects` is a JSON array of [`crate::EffectReceipt`] values from the
    /// run, including calls that failed or were refused.
    #[error("{message}")]
    TaskFailed { message: String, effects: JsonValue },
}

impl RuntimeError {
    /// The fuel error, when this evaluation stopped for a step budget or deadline.
    pub fn fuel_exhausted(&self) -> Option<&FuelExhausted> {
        match self {
            Self::FuelExhausted(fuel) => Some(fuel),
            _ => None,
        }
    }
}
