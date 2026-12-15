use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::json;
use std::collections::BTreeMap;

pub(crate) const GET_ACCOUNT_USAGE_TOOL_NAME: &str = "get_account_usage";

pub(crate) fn create_get_account_usage_tool() -> ToolSpec {
    let window = json!({
        "type": ["object", "null"],
        "properties": {
            "window_minutes": {
                "type": ["integer", "null"],
                "description": "Backend-reported window duration in minutes, or null if unknown."
            },
            "is_weekly": {
                "type": ["boolean", "null"],
                "description": "True only for a 10080-minute window; null when the duration is unknown."
            },
            "used_percent": {"type": "number", "description": "Reported percentage used; may exceed 100."},
            "remaining_percent": {"type": ["number", "null"], "description": "100 minus used_percent, clamped to 0–100; null if the reported reset has already elapsed."},
            "resets_at": {"type": ["integer", "null"], "description": "Backend-reported reset time as Unix seconds, or null if unknown."},
            "reset_elapsed": {"type": ["boolean", "null"], "description": "Whether the reported reset was at or before fetched_at; null if no reset time was provided. An elapsed window's used_percent is historical."}
        },
        "required": ["window_minutes", "is_weekly", "used_percent", "remaining_percent", "resets_at", "reset_elapsed"],
        "additionalProperties": false
    });
    ToolSpec::Function(ResponsesApiTool {
        name: GET_ACCOUNT_USAGE_TOOL_NAME.to_string(),
        description: "Read the signed-in account's Codex usage and remaining allowance from the account usage API. This is account-wide usage, not this thread's token totals, and may not apply to the active provider/model. Returns every quota bucket and its primary/secondary windows. Identify a weekly window by window_minutes=10080 in either slot, never by slot name. Missing/elapsed windows or unavailable/error results do not imply unused or unlimited allowance. fetched_at is local retrieval time, not the backend's counter update time. No arguments."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(BTreeMap::new(), None, Some(false.into())),
        output_schema: Some(json!({
            "type": "object",
            "properties": {
                "status": {"type": "string", "enum": ["available", "unavailable", "error"], "description": "Usage-window data availability. available means at least one window has a reset time in the future or no reported reset time; it does not guarantee a weekly window, positive remaining allowance, or permission to use the active provider/model."},
                "source": {"type": "string", "enum": ["codex_backend_usage"]},
                "fetched_at": {"type": ["string", "null"], "description": "Local UTC retrieval timestamp in RFC3339 format; null if no trustworthy response was obtained. Backend update time is unknown."},
                "reason": {"type": ["string", "null"], "description": "Machine-readable unavailability/error reason, or null on success."},
                "message": {"type": ["string", "null"]},
                "ordinary_usage_allowed": {"type": ["boolean", "null"], "description": "Backend-reported ordinary included usage decision, or null if not provided or no trustworthy response was obtained."},
                "buckets": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "limit_id": {"type": ["string", "null"]},
                            "limit_name": {"type": ["string", "null"]},
                            "normal_model_slug": {"type": ["string", "null"], "description": "Backend-reported model associated with this quota bucket, if provided."},
                            "primary": window,
                            "secondary": window
                        },
                        "required": ["limit_id", "limit_name", "normal_model_slug", "primary", "secondary"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["status", "source", "fetched_at", "reason", "message", "ordinary_usage_allowed", "buckets"],
            "additionalProperties": false
        }).into()),
    })
}
