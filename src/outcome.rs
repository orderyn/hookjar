use std::fmt;

use serde::Serialize;

/// How one try to deliver a webhook ended.
#[derive(Clone, Debug, Serialize)]
pub struct Outcome {
    pub status: Option<u16>,
    pub error: Option<String>,
    pub duration_ms: i64,
}

impl Outcome {
    /// Only a 2xx reply means that the app accepted the webhook.
    pub fn is_success(&self) -> bool {
        matches!(self.status, Some(200..=299))
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match (self.status, &self.error) {
            (Some(status), _) => write!(f, "{status} in {}ms", self.duration_ms),
            (None, Some(error)) => f.write_str(error),
            (None, None) => f.write_str("no reply"),
        }
    }
}
