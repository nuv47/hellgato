pub mod backend;
pub mod frame;
pub mod hub;
pub mod input;
pub mod model;
pub mod protocol;

use serde::Serialize;
use serde_json::Value;

pub const MAX_FRAME_BYTES: usize = 1_048_576;
pub const MAX_MESSAGE_BYTES: usize = 1_500_000;

#[derive(Debug, Clone, Serialize)]
pub struct AdapterError {
    pub code: String,
    pub message: String,
}

impl AdapterError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for AdapterError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for AdapterError {}

pub type Result<T> = std::result::Result<T, AdapterError>;

pub fn descriptor() -> Value {
    model::descriptor_for(model::current())
}
