//! OpenCode Go usage provider: pure translation from an HTTP response to a
//! `ProviderPayload`. Mirrors kimi_parser.rs — same status classification,
//! same shape_warning rationale. Has no side effects; the fetch layer owns the
//! keychain read.

use crate::parser::{truncate_body, ProviderExtra, ProviderPayload, ProviderStatus};

const OPENCODE_ID: &str = "opencode";
const OPENCODE_TITLE: &str = "OpenCode Go Usage";

pub fn classify(status: u16, retry_after: Option<u64>, body: &str) -> ProviderPayload {
    match status {
        200..=299 => match serde_json::from_str::<serde_json::Value>(body) {
            Ok(json) => parse_api_response(&json),
            Err(e) => error_payload(ProviderStatus::Error, &format!("Invalid JSON: {}", e)),
        },
        // The key stays in the keychain on auth errors — the user updates it
        // from the popup's Settings panel, it is never deleted here.
        401 => error_payload(
            ProviderStatus::AuthError,
            "Invalid API key. Update it in Settings.",
        ),
        // A valid key that Go doesn't cover (no active subscription, say). The
        // server says which, so its message is shown instead of "invalid key".
        403 => error_payload(ProviderStatus::AuthError, &forbidden_message(body)),
        429 => {
            let msg = match retry_after {
                Some(secs) => format!("Rate limited. Try again in {}s.", secs),
                None => "Rate limited. Please try again later.".to_string(),
            };
            error_payload(ProviderStatus::RateLimited, &msg)
        }
        s => error_payload(
            ProviderStatus::Error,
            &format!("HTTP {}: {}", s, truncate_body(body)),
        ),
    }
}

fn forbidden_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|json| json["error"]["message"].as_str().map(truncate_body))
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| "This key has no access to OpenCode Go.".to_string())
}

/// The meters are named, so they are looked up by name: `rolling` is the
/// 5-hour window, which is what makes the popup's "Session (5h)" label true.
/// A meter's own `status` ("rate-limited" once used up) is ignored — it comes
/// on a 200, and 100% already says it.
pub(crate) fn parse_api_response(json: &serde_json::Value) -> ProviderPayload {
    let usage = &json["usage"];
    let rolling = meter_percent(&usage["rolling"]);
    let weekly = meter_percent(&usage["weekly"]);
    let monthly = meter_percent(&usage["monthly"]);

    // All three are documented as always present, so a missing one means the
    // API reshaped — warn rather than quietly show less.
    let shape_warning = (rolling.is_none() || weekly.is_none() || monthly.is_none()).then(|| {
        "Unexpected API response shape — some usage data may be missing.".to_string()
    });

    ProviderPayload {
        id: OPENCODE_ID.to_string(),
        title: OPENCODE_TITLE.to_string(),
        status: ProviderStatus::Ok,
        session_percent: rolling,
        session_resets_at: resets_at(&usage["rolling"]),
        weekly_percent: weekly.unwrap_or(0),
        weekly_resets_at: resets_at(&usage["weekly"]),
        monthly_percent: monthly,
        monthly_resets_at: resets_at(&usage["monthly"]),
        models: vec![],
        extra: ProviderExtra::None,
        error_message: None,
        shape_warning,
    }
}

fn meter_percent(meter: &serde_json::Value) -> Option<u32> {
    meter["percent"]
        .as_f64()
        .map(|percent| percent.clamp(0.0, 100.0).round() as u32)
}

fn resets_at(meter: &serde_json::Value) -> Option<String> {
    meter["resetsAt"].as_str().map(String::from)
}

/// Transport-level failures (request never completed, body unreadable) get the
/// same shape as classified HTTP errors. `message` must never contain the key.
pub fn error_payload(status: ProviderStatus, message: &str) -> ProviderPayload {
    ProviderPayload {
        id: OPENCODE_ID.to_string(),
        title: OPENCODE_TITLE.to_string(),
        status,
        session_percent: Some(0),
        session_resets_at: None,
        weekly_percent: 0,
        weekly_resets_at: None,
        monthly_percent: None,
        monthly_resets_at: None,
        models: vec![],
        extra: ProviderExtra::None,
        error_message: Some(message.to_string()),
        shape_warning: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example body from the OpenCode Go docs, not a live capture —
    /// replace it with a neutralised capture when one exists.
    const DOCUMENTED_BODY: &str = include_str!("../fixtures/opencode_go_usage_response.json");

    fn parse(json: serde_json::Value) -> ProviderPayload {
        classify(200, None, &json.to_string())
    }

    fn meter(percent: u32) -> serde_json::Value {
        serde_json::json!({"status": "ok", "percent": percent, "resetsAt": "2026-11-21T15:00:00.000Z"})
    }

    #[test]
    fn parses_the_documented_response() {
        let payload = classify(200, None, DOCUMENTED_BODY);

        assert_eq!(payload.status, ProviderStatus::Ok);
        assert_eq!(payload.id, "opencode");
        assert_eq!(payload.title, "OpenCode Go Usage");

        // `rolling` is the 5-hour window, which is what the popup's
        // "Session (5h)" row and the tray's S cell mean.
        assert_eq!(payload.session_percent, Some(30));
        assert_eq!(
            payload.session_resets_at.as_deref(),
            Some("2026-11-21T15:00:00.000Z")
        );
        assert_eq!(payload.weekly_percent, 100);
        assert_eq!(
            payload.weekly_resets_at.as_deref(),
            Some("2026-11-23T00:00:00.000Z")
        );
        assert_eq!(payload.monthly_percent, Some(50));
        assert_eq!(
            payload.monthly_resets_at.as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );

        assert!(payload.models.is_empty());
        assert!(matches!(payload.extra, ProviderExtra::None));
        assert_eq!(payload.error_message, None);
    }

    #[test]
    fn documented_response_has_no_shape_warning() {
        let payload = classify(200, None, DOCUMENTED_BODY);
        assert_eq!(payload.shape_warning, None);
    }

    #[test]
    fn a_used_up_window_is_still_an_ok_provider() {
        // A meter's own "rate-limited" arrives on a 200. Mapping it to
        // RateLimited would drop the provider from the tray and replace the
        // other two meters with an error; 100% already says it.
        let payload = classify(200, None, DOCUMENTED_BODY);
        assert_eq!(payload.status, ProviderStatus::Ok);
        assert_eq!(payload.weekly_percent, 100);
    }

    #[test]
    fn missing_usage_object_warns() {
        let payload = parse(serde_json::json!({}));
        assert_eq!(payload.status, ProviderStatus::Ok);
        assert!(payload.shape_warning.is_some());
        assert_eq!(payload.session_percent, None);
        assert_eq!(payload.weekly_percent, 0);
        assert_eq!(payload.monthly_percent, None);
    }

    #[test]
    fn missing_rolling_meter_warns_and_drops_the_session_figure() {
        let payload = parse(serde_json::json!({
            "usage": {"weekly": meter(40), "monthly": meter(50)}
        }));
        assert!(payload.shape_warning.is_some());
        assert_eq!(payload.session_percent, None);
        // The other meters still parse — drift shouldn't blank the popup.
        assert_eq!(payload.weekly_percent, 40);
        assert_eq!(payload.monthly_percent, Some(50));
    }

    #[test]
    fn missing_weekly_meter_warns() {
        let payload = parse(serde_json::json!({
            "usage": {"rolling": meter(30), "monthly": meter(50)}
        }));
        assert!(payload.shape_warning.is_some());
        assert_eq!(payload.session_percent, Some(30));
        assert_eq!(payload.weekly_percent, 0);
    }

    #[test]
    fn missing_monthly_meter_warns() {
        let payload = parse(serde_json::json!({
            "usage": {"rolling": meter(30), "weekly": meter(40)}
        }));
        assert!(payload.shape_warning.is_some());
        assert_eq!(payload.monthly_percent, None);
        assert_eq!(payload.weekly_percent, 40);
    }

    #[test]
    fn a_meter_without_a_numeric_percent_warns() {
        let payload = parse(serde_json::json!({
            "usage": {
                "rolling": {"status": "ok", "percent": "30"},
                "weekly": meter(40),
                "monthly": meter(50),
            }
        }));
        assert!(payload.shape_warning.is_some());
        assert_eq!(payload.session_percent, None);
    }

    #[test]
    fn percent_is_clamped_and_rounded() {
        let payload = parse(serde_json::json!({
            "usage": {
                "rolling": {"percent": 140},
                "weekly": {"percent": 33.4},
                "monthly": {"percent": -5},
            }
        }));
        assert_eq!(payload.session_percent, Some(100));
        assert_eq!(payload.weekly_percent, 33);
        assert_eq!(payload.monthly_percent, Some(0));
        assert_eq!(payload.shape_warning, None);
    }

    #[test]
    fn a_meter_without_a_reset_time_still_parses() {
        let payload = parse(serde_json::json!({
            "usage": {
                "rolling": {"percent": 1},
                "weekly": {"percent": 2},
                "monthly": {"percent": 3},
            }
        }));
        assert_eq!(payload.session_percent, Some(1));
        assert_eq!(payload.session_resets_at, None);
        assert_eq!(payload.monthly_percent, Some(3));
        assert_eq!(payload.monthly_resets_at, None);
        assert_eq!(payload.shape_warning, None);
    }

    #[test]
    fn classify_401_returns_auth_error_and_keeps_message_keyless() {
        let payload = classify(401, None, "");
        assert_eq!(payload.status, ProviderStatus::AuthError);
        assert_eq!(payload.id, "opencode");
        assert!(payload.error_message.unwrap().contains("Invalid API key"));
    }

    #[test]
    fn classify_403_reports_the_servers_reason() {
        // 403 is a valid key that Go doesn't cover, so "invalid key" would
        // send the user to re-paste a key that is fine.
        let body = r#"{"type":"error","error":{"type":"EntitlementError","message":"OpenCode Go subscription required."}}"#;
        let payload = classify(403, None, body);
        assert_eq!(payload.status, ProviderStatus::AuthError);
        assert_eq!(
            payload.error_message.as_deref(),
            Some("OpenCode Go subscription required.")
        );
    }

    #[test]
    fn classify_403_without_a_message_falls_back() {
        let payload = classify(403, None, "<html>forbidden</html>");
        assert_eq!(payload.status, ProviderStatus::AuthError);
        let msg = payload.error_message.unwrap();
        assert!(msg.contains("OpenCode Go"), "unexpected message: {}", msg);
        assert!(!msg.contains("html"));
    }

    #[test]
    fn classify_403_truncates_a_long_server_message() {
        let body = serde_json::json!({"error": {"message": "x".repeat(5_000)}}).to_string();
        let msg = classify(403, None, &body).error_message.unwrap();
        assert!(msg.ends_with('…'));
        assert!(msg.chars().count() < 250);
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
        assert_eq!(payload.status, ProviderStatus::Error);
        let msg = payload.error_message.unwrap();
        assert!(msg.contains("HTTP 503"));
        assert!(msg.contains("upstream down"));
    }

    #[test]
    fn classify_truncates_a_long_error_body() {
        let payload = classify(502, None, &"x".repeat(5_000));
        let msg = payload.error_message.unwrap();
        assert!(msg.contains("HTTP 502"));
        assert!(msg.ends_with('…'));
        assert!(msg.chars().count() < 250);
    }

    #[test]
    fn classify_200_with_invalid_json_returns_error() {
        let payload = classify(200, None, "not json");
        assert_eq!(payload.status, ProviderStatus::Error);
        assert!(payload.error_message.unwrap().contains("Invalid JSON"));
    }

    /// Pins the wire format the frontend consumes for an OpenCode Go provider.
    #[test]
    fn serialized_payload_has_expected_shape() {
        let payload = classify(200, None, DOCUMENTED_BODY);
        let value = serde_json::to_value(&payload).unwrap();

        assert_eq!(value["id"], "opencode");
        assert_eq!(value["title"], "OpenCode Go Usage");
        assert_eq!(value["status"], "ok");
        assert_eq!(value["sessionPercent"], 30);
        assert_eq!(value["weeklyPercent"], 100);
        assert_eq!(value["monthlyPercent"], 50);
        assert_eq!(value["monthlyResetsAt"], "2026-12-01T00:00:00.000Z");
        assert_eq!(value["extra"], serde_json::json!({"kind": "none"}));
        assert_eq!(value["models"], serde_json::json!([]));
        assert_eq!(value["errorMessage"], serde_json::Value::Null);
        assert_eq!(value["shapeWarning"], serde_json::Value::Null);
    }
}
