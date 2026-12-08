#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsagePayload {
    pub providers: Vec<ProviderPayload>,
    pub last_updated_at: u64,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderPayload {
    pub id: String,
    pub title: String,
    pub status: ProviderStatus,
    /// None when the plan has no session window at all (GPT accounts on a
    /// weekly-only limit), so the popup can drop the row instead of showing 0%.
    pub session_percent: Option<u32>,
    pub session_resets_at: Option<String>,
    pub weekly_percent: u32,
    pub weekly_resets_at: Option<String>,
    /// None for providers with no monthly window; the popup then has no
    /// Monthly row. The tray never draws it.
    pub monthly_percent: Option<u32>,
    pub monthly_resets_at: Option<String>,
    pub models: Vec<ModelPayload>,
    pub extra: ProviderExtra,
    pub error_message: Option<String>,
    /// Set when the response parsed but didn't look the way we expect, so a
    /// silent shape change surfaces instead of just rendering less data.
    pub shape_warning: Option<String>,
}

/// `Error` is the catch-all for failures that are neither auth nor rate-limit
/// (5xx, network, invalid JSON) — those paths predate the providers[] shape
/// and keep their existing messages. `Disabled` is reserved for providers with
/// no credentials configured; nothing emits it today — issue 03 chose to omit
/// a keyless provider from providers[] instead, so a never-configured provider
/// leaves no trace in the popup.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderStatus {
    Ok,
    AuthError,
    RateLimited,
    // Reserved; see the enum-level comment above.
    #[allow(dead_code)]
    Disabled,
    Error,
}

/// Provider-specific metrics, tagged so the frontend can narrow by `kind`.
/// Claude reports Extra Usage; Kimi reports parallel sessions; GPT reports
/// nothing beyond its two windows.
#[derive(Clone, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderExtra {
    ExtraUsage { enabled: bool, percent: u32 },
    Parallel { used: u32, limit: u32 },
    None,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPayload {
    pub name: String,
    pub percent: u32,
    pub resets_at: Option<String>,
}

const CLAUDE_ID: &str = "claude";
const CLAUDE_TITLE: &str = "Claude Usage";

impl UsagePayload {
    /// Assembles the payload from per-provider results. Provider order is the
    /// caller's choice; the tray reads `providers[0]`, so Claude goes first.
    pub fn new(providers: Vec<ProviderPayload>) -> Self {
        Self {
            providers,
            last_updated_at: now_millis(),
        }
    }
}

impl ProviderPayload {
    pub(crate) fn claude_error(status: ProviderStatus, message: &str) -> Self {
        Self {
            id: CLAUDE_ID.to_string(),
            title: CLAUDE_TITLE.to_string(),
            status,
            session_percent: Some(0),
            session_resets_at: None,
            weekly_percent: 0,
            weekly_resets_at: None,
            monthly_percent: None,
            monthly_resets_at: None,
            models: vec![],
            extra: ProviderExtra::ExtraUsage {
                enabled: false,
                percent: 0,
            },
            error_message: Some(message.to_string()),
            shape_warning: None,
        }
    }
}

/// An unclassified HTTP failure puts the response body in `error_message`,
/// which the popup renders verbatim and then sizes its window around. Bodies
/// are usually a short JSON error, but a proxy or gateway answers with a full
/// HTML page — enough to push the footer buttons off a popup that has no
/// scrollbar. Keep enough to identify the failure and drop the rest.
const MAX_ERROR_BODY_CHARS: usize = 200;

pub(crate) fn truncate_body(body: &str) -> String {
    let trimmed = body.trim();
    // Counted in chars, not bytes: slicing a multi-byte body by byte index
    // would panic.
    if trimmed.chars().count() <= MAX_ERROR_BODY_CHARS {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(MAX_ERROR_BODY_CHARS).collect();
    format!("{}…", head)
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Pure translation from an HTTP response to a Claude `ProviderPayload`. Has no
/// side effects — callers handle cache invalidation / persistence based on the
/// returned `status`.
pub fn classify(status: u16, retry_after: Option<u64>, body: &str) -> ProviderPayload {
    match status {
        200..=299 => parse_success_body(body),
        401 | 403 => ProviderPayload::claude_error(
            ProviderStatus::AuthError,
            "Token expired. Run \"claude login\" to re-authenticate.",
        ),
        429 => {
            let msg = match retry_after {
                Some(secs) => format!("Rate limited. Try again in {}s.", secs),
                None => "Rate limited. Please try again later.".to_string(),
            };
            ProviderPayload::claude_error(ProviderStatus::RateLimited, &msg)
        }
        s => ProviderPayload::claude_error(
            ProviderStatus::Error,
            &format!("HTTP {}: {}", s, truncate_body(body)),
        ),
    }
}

fn parse_success_body(body: &str) -> ProviderPayload {
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(json) => parse_api_response(&json),
        Err(e) => ProviderPayload::claude_error(
            ProviderStatus::Error,
            &format!("Invalid JSON: {}", e),
        ),
    }
}

pub(crate) fn parse_api_response(json: &serde_json::Value) -> ProviderPayload {
    let clamp = |v: f64| v.max(0.0).min(100.0).round() as u32;

    // `limits` has been present in every observed response. Its absence means
    // the payload moved again, which would otherwise show up only as a popup
    // that quietly renders less — the exact failure mode that hid the previous
    // two reshapes. An empty array is fine: that legitimately means "nothing
    // reported right now".
    let shape_warning = (!json["limits"].is_array()).then(|| {
        "Unexpected API response shape — some usage data may be missing.".to_string()
    });

    // Per-model limits live in `limits[]` as `weekly_scoped` entries carrying
    // `scope.model.display_name`. The old `seven_day_sonnet` / `seven_day_opus`
    // buckets are deprecated and always null. Don't filter on `is_active` —
    // only the session limit is ever active, so it would hide every model.
    let models = json["limits"]
        .as_array()
        .map(|limits| {
            limits
                .iter()
                .filter(|limit| limit["kind"] == "weekly_scoped")
                .filter_map(|limit| {
                    let name = limit["scope"]["model"]["display_name"].as_str()?;
                    Some(ModelPayload {
                        name: name.to_string(),
                        percent: clamp(limit["percent"].as_f64().unwrap_or(0.0)),
                        resets_at: limit["resets_at"].as_str().map(String::from),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    ProviderPayload {
        id: CLAUDE_ID.to_string(),
        title: CLAUDE_TITLE.to_string(),
        status: ProviderStatus::Ok,
        session_percent: Some(clamp(json["five_hour"]["utilization"].as_f64().unwrap_or(0.0))),
        session_resets_at: json["five_hour"]["resets_at"]
            .as_str()
            .map(String::from),
        weekly_percent: clamp(json["seven_day"]["utilization"].as_f64().unwrap_or(0.0)),
        weekly_resets_at: json["seven_day"]["resets_at"]
            .as_str()
            .map(String::from),
        monthly_percent: None,
        monthly_resets_at: None,
        models,
        extra: ProviderExtra::ExtraUsage {
            enabled: json["extra_usage"]["is_enabled"]
                .as_bool()
                .unwrap_or(false),
            percent: clamp(json["extra_usage"]["utilization"].as_f64().unwrap_or(0.0)),
        },
        error_message: None,
        shape_warning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK_BODY: &str = r#"{
        "five_hour": {"utilization": 45.0, "resets_at": "2024-01-01T00:00:00Z"},
        "seven_day": {"utilization": 67.0, "resets_at": "2024-01-07T00:00:00Z"},
        "seven_day_sonnet": null,
        "seven_day_opus": null,
        "limits": [
            {"kind": "session", "percent": 45, "scope": null},
            {"kind": "weekly_all", "percent": 67, "scope": null},
            {"kind": "weekly_scoped", "percent": 30,
             "scope": {"model": {"id": null, "display_name": "Sonnet"}, "surface": null}},
            {"kind": "weekly_scoped", "percent": 80, "resets_at": "2024-01-07T00:00:00Z",
             "scope": {"model": {"id": null, "display_name": "Opus"}, "surface": null}}
        ]
    }"#;

    #[test]
    fn parse_api_response_ok() {
        let json: serde_json::Value = serde_json::from_str(OK_BODY).unwrap();
        let payload = parse_api_response(&json);
        assert_eq!(payload.status, ProviderStatus::Ok);
        assert_eq!(payload.session_percent, Some(45));
        assert_eq!(payload.weekly_percent, 67);
        assert_eq!(payload.models.len(), 2);
        assert_eq!(payload.models[0].name, "Sonnet");
        assert_eq!(payload.models[0].percent, 30);
        assert_eq!(payload.models[1].name, "Opus");
        assert_eq!(payload.models[1].percent, 80);
        assert_eq!(
            payload.models[1].resets_at.as_deref(),
            Some("2024-01-07T00:00:00Z")
        );
    }

    #[test]
    fn parse_api_response_skips_scoped_without_model_name() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{
                "limits": [
                    {"kind": "weekly_scoped", "percent": 10, "scope": {"surface": "code"}},
                    {"kind": "weekly_scoped", "percent": 20,
                     "scope": {"model": {"display_name": "Fable"}}}
                ]
            }"#,
        )
        .unwrap();
        let payload = parse_api_response(&json);
        assert_eq!(payload.models.len(), 1);
        assert_eq!(payload.models[0].name, "Fable");
        assert_eq!(payload.models[0].percent, 20);
    }

    #[test]
    fn parse_api_response_without_limits_has_no_models() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{"five_hour": {"utilization": 1.0}, "seven_day": {"utilization": 2.0}}"#,
        )
        .unwrap();
        let payload = parse_api_response(&json);
        assert!(payload.models.is_empty());
    }

    #[test]
    fn parse_api_response_ignores_deprecated_per_model_buckets() {
        // Old shape: data lived in seven_day_sonnet/seven_day_opus. Now deprecated
        // (always null in the live API); only limits[] weekly_scoped counts.
        let json: serde_json::Value = serde_json::from_str(
            r#"{
                "seven_day_sonnet": {"utilization": 30.0},
                "seven_day_opus": {"utilization": 80.0},
                "limits": []
            }"#,
        )
        .unwrap();
        let payload = parse_api_response(&json);
        assert!(payload.models.is_empty());
    }

    /// Captured from a live `/api/oauth/usage` response, with the account's
    /// numbers and currency neutralised — the point is the shape, not the
    /// values. The endpoint reshaped twice in July 2026 and both times the app
    /// silently rendered less data, so pin the whole payload: unknown keys,
    /// null per-model buckets and all.
    const REAL_SHAPE_BODY: &str = include_str!("../fixtures/usage_response.json");

    #[test]
    fn parses_captured_live_response() {
        let payload = classify(200, None, REAL_SHAPE_BODY);

        assert_eq!(payload.status, ProviderStatus::Ok);
        assert_eq!(payload.session_percent, Some(45));
        assert_eq!(payload.weekly_percent, 67);

        // Per-model data comes only from limits[] weekly_scoped, never from the
        // deprecated seven_day_sonnet / seven_day_opus keys (null in the capture).
        assert_eq!(payload.models.len(), 1);
        assert_eq!(payload.models[0].name, "Fable");
        assert_eq!(payload.models[0].percent, 30);
        assert!(payload.models[0].resets_at.is_some());

        assert!(matches!(
            payload.extra,
            ProviderExtra::ExtraUsage {
                enabled: false,
                percent: 0
            }
        ));
    }

    #[test]
    fn captured_response_has_no_shape_warning() {
        let payload = classify(200, None, REAL_SHAPE_BODY);
        assert_eq!(payload.shape_warning, None);
    }

    #[test]
    fn missing_limits_array_warns() {
        let json: serde_json::Value =
            serde_json::from_str(r#"{"five_hour": {"utilization": 10.0}}"#).unwrap();
        let payload = parse_api_response(&json);
        assert!(payload.shape_warning.is_some());
        // Session data still parsed — a shape change shouldn't blank the popup.
        assert_eq!(payload.session_percent, Some(10));
    }

    #[test]
    fn non_array_limits_warns() {
        let json: serde_json::Value = serde_json::from_str(r#"{"limits": {"session": 10}}"#).unwrap();
        let payload = parse_api_response(&json);
        assert!(payload.shape_warning.is_some());
    }

    #[test]
    fn empty_limits_array_does_not_warn() {
        // A legitimately empty array means "no limits reported right now",
        // which the API did return before scoped limits existed. Not a drift.
        let json: serde_json::Value = serde_json::from_str(r#"{"limits": []}"#).unwrap();
        let payload = parse_api_response(&json);
        assert_eq!(payload.shape_warning, None);
    }

    #[test]
    fn parse_api_response_clamps() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{"five_hour": {"utilization": 150.0}, "seven_day": {"utilization": -10.0}}"#,
        )
        .unwrap();
        let payload = parse_api_response(&json);
        assert_eq!(payload.session_percent, Some(100));
        assert_eq!(payload.weekly_percent, 0);
    }

    #[test]
    fn classify_200_returns_ok() {
        let payload = classify(200, None, OK_BODY);
        assert_eq!(payload.status, ProviderStatus::Ok);
        assert_eq!(payload.session_percent, Some(45));
    }

    #[test]
    fn classify_401_returns_auth_error() {
        let payload = classify(401, None, "");
        assert_eq!(payload.status, ProviderStatus::AuthError);
        assert!(payload.error_message.unwrap().contains("Token expired"));
    }

    #[test]
    fn classify_403_returns_auth_error() {
        let payload = classify(403, None, "");
        assert_eq!(payload.status, ProviderStatus::AuthError);
    }

    #[test]
    fn classify_429_without_retry_after() {
        let payload = classify(429, None, "");
        assert_eq!(payload.status, ProviderStatus::RateLimited);
        assert!(payload.error_message.unwrap().contains("later"));
    }

    #[test]
    fn classify_429_with_retry_after() {
        let payload = classify(429, Some(42), "");
        assert!(payload.error_message.unwrap().contains("42s"));
    }

    #[test]
    fn classify_5xx_includes_status_and_body() {
        let payload = classify(503, None, "upstream down");
        let msg = payload.error_message.unwrap();
        assert!(msg.contains("HTTP 503"));
        assert!(msg.contains("upstream down"));
    }

    #[test]
    fn long_error_bodies_are_truncated() {
        let html = format!("<html>{}</html>", "x".repeat(5_000));
        let payload = classify(502, None, &html);
        let msg = payload.error_message.unwrap();
        assert!(msg.contains("HTTP 502"));
        assert!(msg.ends_with('…'));
        assert!(msg.chars().count() < 250, "still {} chars", msg.chars().count());
    }

    #[test]
    fn truncating_a_multibyte_body_does_not_panic() {
        // Slicing by byte index would split a character here.
        let body = "é".repeat(5_000);
        let truncated = truncate_body(&body);
        assert!(truncated.ends_with('…'));
        assert_eq!(truncated.chars().count(), 201);
    }

    #[test]
    fn short_error_bodies_are_kept_whole() {
        assert_eq!(truncate_body("  boom  "), "boom");
    }

    #[test]
    fn classify_500_includes_body() {
        let payload = classify(500, None, "boom");
        let msg = payload.error_message.unwrap();
        assert!(msg.contains("HTTP 500"));
        assert!(msg.contains("boom"));
    }

    #[test]
    fn classify_200_with_invalid_json_returns_error() {
        let payload = classify(200, None, "not json");
        assert_eq!(payload.status, ProviderStatus::Error);
        assert!(payload.error_message.unwrap().contains("Invalid JSON"));
    }

    #[test]
    fn classify_200_with_empty_body_returns_error() {
        let payload = classify(200, None, "");
        assert_eq!(payload.status, ProviderStatus::Error);
        assert!(payload.error_message.unwrap().contains("Invalid JSON"));
    }

    #[test]
    fn parse_api_response_extra_usage_enabled() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{
                "five_hour": {"utilization": 10.0},
                "seven_day": {"utilization": 20.0},
                "extra_usage": {"is_enabled": true, "utilization": 42.0}
            }"#,
        )
        .unwrap();
        let payload = parse_api_response(&json);
        assert!(matches!(
            payload.extra,
            ProviderExtra::ExtraUsage {
                enabled: true,
                percent: 42
            }
        ));
    }

    #[test]
    fn parse_api_response_extra_usage_disabled() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{
                "five_hour": {"utilization": 10.0},
                "seven_day": {"utilization": 20.0},
                "extra_usage": {"is_enabled": false, "utilization": 0.0}
            }"#,
        )
        .unwrap();
        let payload = parse_api_response(&json);
        assert!(matches!(
            payload.extra,
            ProviderExtra::ExtraUsage {
                enabled: false,
                percent: 0
            }
        ));
    }

    #[test]
    fn parse_api_response_extra_usage_missing() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{"five_hour": {"utilization": 10.0}, "seven_day": {"utilization": 20.0}}"#,
        )
        .unwrap();
        let payload = parse_api_response(&json);
        assert!(matches!(
            payload.extra,
            ProviderExtra::ExtraUsage {
                enabled: false,
                percent: 0
            }
        ));
    }

    #[test]
    fn new_assembly_wraps_one_provider() {
        let payload = UsagePayload::new(vec![classify(200, None, OK_BODY)]);
        assert_eq!(payload.providers.len(), 1);
        assert_eq!(payload.providers[0].id, "claude");
        assert!(payload.last_updated_at > 0);
    }

    #[test]
    fn new_assembly_keeps_provider_order() {
        let claude = classify(200, None, OK_BODY);
        let kimi = ProviderPayload {
            id: "kimi".to_string(),
            title: "Kimi Usage".to_string(),
            status: ProviderStatus::Ok,
            session_percent: Some(96),
            session_resets_at: None,
            weekly_percent: 19,
            weekly_resets_at: None,
            monthly_percent: None,
            monthly_resets_at: None,
            models: vec![],
            extra: ProviderExtra::Parallel {
                used: 6,
                limit: 30,
            },
            error_message: None,
            shape_warning: None,
        };
        let payload = UsagePayload::new(vec![claude, kimi]);
        assert_eq!(payload.providers.len(), 2);
        // Claude stays first — the tray reads providers[0].
        assert_eq!(payload.providers[0].id, "claude");
        assert_eq!(payload.providers[1].id, "kimi");
    }

    #[test]
    fn parallel_extra_serializes_tagged() {
        let value = serde_json::to_value(ProviderExtra::Parallel {
            used: 6,
            limit: 30,
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({"kind": "parallel", "used": 6, "limit": 30})
        );
    }

    #[test]
    fn provider_status_serializes_snake_case() {
        let cases = [
            (ProviderStatus::Ok, "ok"),
            (ProviderStatus::AuthError, "auth_error"),
            (ProviderStatus::RateLimited, "rate_limited"),
            (ProviderStatus::Disabled, "disabled"),
            (ProviderStatus::Error, "error"),
        ];
        for (status, expected) in cases {
            assert_eq!(serde_json::to_value(status).unwrap(), expected);
        }
    }

    /// Pins the wire format the frontend consumes: camelCase keys, provider
    /// identity, tagged `extra`, top-level `lastUpdatedAt`.
    #[test]
    fn serialized_payload_has_expected_shape() {
        let payload = UsagePayload::new(vec![classify(200, None, OK_BODY)]);
        let value = serde_json::to_value(&payload).unwrap();

        assert!(value.get("lastUpdatedAt").is_some());
        let providers = value["providers"].as_array().unwrap();
        assert_eq!(providers.len(), 1);

        let provider = &providers[0];
        assert_eq!(provider["id"], "claude");
        assert_eq!(provider["title"], "Claude Usage");
        assert_eq!(provider["status"], "ok");
        assert_eq!(provider["sessionPercent"], 45);
        assert_eq!(provider["weeklyPercent"], 67);
        // No monthly window: null, which is what hides the popup's row.
        assert_eq!(provider["monthlyPercent"], serde_json::Value::Null);
        assert_eq!(
            provider["sessionResetsAt"],
            "2024-01-01T00:00:00Z"
        );
        assert_eq!(provider["models"][0]["name"], "Sonnet");
        assert_eq!(provider["models"][0]["resetsAt"], serde_json::Value::Null);
        assert_eq!(
            provider["extra"],
            serde_json::json!({"kind": "extra_usage", "enabled": false, "percent": 0})
        );
        assert_eq!(provider["errorMessage"], serde_json::Value::Null);
        assert_eq!(provider["shapeWarning"], serde_json::Value::Null);
    }
}
