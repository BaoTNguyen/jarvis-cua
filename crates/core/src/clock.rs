//! Six-clock monotonic telemetry for measuring observation, transport,
//! inference, dispatch, app response, and feedback latency.

use std::time::Instant;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct SessionClock {
    t0: Instant,
}

impl Default for SessionClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionClock {
    pub fn new() -> Self {
        Self { t0: Instant::now() }
    }

    pub fn now_s(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActionTiming {
    pub command: String,
    pub observation_ms: Option<f64>,
    pub transport_ms: Option<f64>,
    pub inference_ms: Option<f64>,
    pub dispatch_ms: Option<f64>,
    pub app_response_ms: Option<f64>,
    pub feedback_ms: Option<f64>,
}

impl ActionTiming {
    pub fn summary(&self) -> String {
        let fmt = |v: Option<f64>| v.map(|x| format!("{x:.1}ms")).unwrap_or_else(|| "-".into());
        format!(
            "obs={} net={} inf={} disp={} app={} fb={}",
            fmt(self.observation_ms),
            fmt(self.transport_ms),
            fmt(self.inference_ms),
            fmt(self.dispatch_ms),
            fmt(self.app_response_ms),
            fmt(self.feedback_ms),
        )
    }
}
