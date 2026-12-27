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

/// Turn a raw Azure / Log Analytics error string into something readable.
///
/// The transport prefixes errors like `azure api error 400: { ...JSON... }`.
/// Log Analytics nests its real diagnostic inside an `innererror` chain whose
/// deepest entry names the actual problem (missing column, malformed timespan,
/// etc.) — so we walk the chain and surface the deepest message rather than
/// the generic outer one. Also folds the well-known "no diagnostic settings"
/// variants into a single actionable hint.
pub fn friendly_azure_error(raw: &str) -> String {
    let body = raw.trim();
    let lowered = body.to_lowercase();

    // SEM0529 is "union: must have at least one operand that can be evaluated
    // successfully when running with 'Fuzzy' mode" — i.e. every table in the
    // fuzzy union failed to resolve. For our resource-centric queries that
    // means the workspace has no rows from any of the expected tables, which
    // is functionally identical to "diagnostic settings aren't forwarding
    // anything here yet."
    let no_destination = lowered.contains("nologdestination")
        || lowered.contains("no log destination")
        || lowered.contains("pathnotfounderror")
        || lowered.contains("workspace not found")
        || lowered.contains("diagnostic settings")
        || lowered.contains("sem0529");

    if no_destination {
        return "No diagnostic settings configured for this resource. \
                Forward logs to a Log Analytics workspace to see them here."
            .to_string();
    }

    if let Some(start) = body.find('{') {
        // Metrics can fail with several joined errors. We read only the first JSON object, the rest is usually the same.
        let mut objects =
            serde_json::Deserializer::from_str(&body[start..]).into_iter::<serde_json::Value>();
        if let Some(Ok(v)) = objects.next() {
            // Azure Monitor sends the error object without the `error` envelope
            let err = v.get("error").unwrap_or(&v);
            let (message, code) = deepest_error(err);
            if let Some(message) = message {
                return match code {
                    Some(c) => format!("{message} ({c})"),
                    None => message,
                };
            }
        }
    }

    body.to_string()
}

/// Walk the `innererror` chain and return the deepest available
/// `(message, code)`. Falls back to the outer level if no inner entry has
/// a message.
fn deepest_error(err: &serde_json::Value) -> (Option<String>, Option<String>) {
    let mut current = err;
    let mut best_message = current
        .get("message")
        .and_then(|m| m.as_str())
        .map(str::to_owned);
    let mut best_code = current
        .get("code")
        .and_then(|c| c.as_str())
        .map(str::to_owned);
    while let Some(inner) = current
        .get("innererror")
        .or_else(|| current.get("innerError"))
    {
        if let Some(msg) = inner.get("message").and_then(|m| m.as_str()) {
            best_message = Some(msg.to_string());
        }
        if let Some(code) = inner.get("code").and_then(|c| c.as_str()) {
            best_code = Some(code.to_string());
        }
        current = inner;
    }
    (best_message, best_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friendly_azure_error_extracts_message_and_code() {
        let raw = r#"azure api error 400: {"error":{"message":"The request had some invalid properties","code":"BadArgumentError","correlationId":"abc"}}"#;
        let out = friendly_azure_error(raw);
        assert!(out.contains("The request had some invalid properties"));
        assert!(out.contains("BadArgumentError"));
        assert!(!out.contains("correlationId"));
    }

    #[test]
    fn friendly_azure_error_walks_innererror_chain_for_real_diagnostic() {
        // Real Log Analytics shape: outer "BadArgumentError" is generic; the
        // useful detail lives in the deepest innererror.message.
        let raw = r#"azure api error 400: {"error":{"message":"The request had some invalid properties","code":"BadArgumentError","innererror":{"code":"SyntaxError","message":"A recognition error occurred","innererror":{"code":"SEM0100","message":"'where' operator: Failed to resolve column or table 'Success'"}}}}"#;
        let out = friendly_azure_error(raw);
        assert!(
            out.contains("Failed to resolve column or table 'Success'"),
            "expected deepest message, got {out:?}",
        );
        assert!(
            out.contains("SEM0100"),
            "expected deepest code, got {out:?}"
        );
    }

    #[test]
    fn friendly_azure_error_collapses_no_destination_variants() {
        for variant in [
            "NoLogDestination",
            "azure api error 404: {\"error\":{\"code\":\"PathNotFoundError\"}}",
            "diagnostic settings missing",
            // SEM0529: fuzzy union resolved zero tables — same root cause as
            // "no destination configured" from the user's perspective.
            r#"azure api error 400: {"error":{"message":"x","code":"BadArgumentError","innererror":{"code":"SemanticError","message":"union: must have at least one operand that can be evaluated successfully when running with 'Fuzzy' mode. (SEM0529)"}}}"#,
        ] {
            let out = friendly_azure_error(variant);
            assert!(
                out.to_lowercase().contains("diagnostic"),
                "expected destination hint for {variant:?}, got {out:?}"
            );
        }
    }

    #[test]
    fn friendly_azure_error_passes_through_plain_text() {
        let out = friendly_azure_error("connection reset by peer");
        assert_eq!(out, "connection reset by peer");
    }

    #[test]
    fn friendly_azure_error_reads_the_first_of_joined_errors() {
        let one = r#"azure api error 403: {"error":{"code":"AuthorizationFailed","message":"No access"}}"#;
        assert_eq!(
            friendly_azure_error(&format!("{one}; {one}")),
            "No access (AuthorizationFailed)"
        );
    }

    #[test]
    fn friendly_azure_error_reads_an_error_without_envelope() {
        let raw = r#"azure api error 400: {"code":"BadRequest","message":"Failed to find metric"}"#;
        assert_eq!(
            friendly_azure_error(raw),
            "Failed to find metric (BadRequest)"
        );
    }
}
