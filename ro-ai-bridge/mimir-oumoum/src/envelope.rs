//! The ToolResult envelope every Mimir skill returns (mimir-skills/README.md).

use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Full result.
    Ok,
    /// Degraded but usable, e.g. packages from a stale copy, or a plain
    /// booking link because the score could not be handed over.
    Partial,
    /// Nothing usable; `error_message` says why.
    Error,
}

/// One entry of `sources`. `type` is one of the template's kinds plus
/// `guideline` and `manual`, which this skill adds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Source {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolResult {
    pub tool_name: &'static str,
    pub status: Status,
    pub data: Value,
    pub sources: Vec<Source>,
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

impl ToolResult {
    pub fn new(tool_name: &'static str, status: Status, data: Value, sources: Vec<Source>) -> Self {
        Self { tool_name, status, data, sources, latency_ms: 0, error_message: None }
    }

    pub fn error(tool_name: &'static str, message: impl Into<String>) -> Self {
        Self {
            tool_name,
            status: Status::Error,
            data: Value::Object(Default::default()),
            sources: Vec::new(),
            latency_ms: 0,
            error_message: Some(message.into()),
        }
    }

    pub fn with_latency(mut self, ms: u64) -> Self {
        self.latency_ms = ms;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn serialises_to_the_readme_shape() {
        let r = ToolResult::new(
            "oumoum_ask",
            Status::Ok,
            json!({"kind": "answer"}),
            vec![Source { id: "g".into(), kind: "guideline".into(), title: "t".into(), chunk_id: Some("7".into()) }],
        )
        .with_latency(12);
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["tool_name"], "oumoum_ask");
        assert_eq!(v["status"], "ok");
        assert_eq!(v["sources"][0]["type"], "guideline");
        assert_eq!(v["sources"][0]["chunk_id"], "7");
        assert_eq!(v["latency_ms"], 12);
        assert!(v.get("error_message").is_none());
    }

    #[test]
    fn an_error_carries_its_message_and_empty_data() {
        let v = serde_json::to_value(ToolResult::error("oumoum_recommend", "bad")).unwrap();
        assert_eq!(v["status"], "error");
        assert_eq!(v["error_message"], "bad");
        assert_eq!(v["data"], json!({}));
        assert_eq!(v["sources"], json!([]));
    }
}
