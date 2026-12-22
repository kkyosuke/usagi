//! Aggregate explicitly supplied provider exports without consulting daemon state.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, Read};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

const LIMIT: u64 = 16 * 1024 * 1024;
const BAD: &str = "invalid or incomplete usage export";
fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, BAD)
}

fn text(value: &Value) -> io::Result<&str> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .ok_or_else(invalid)
}

fn count(value: &Value) -> io::Result<u64> {
    value.as_u64().ok_or_else(invalid)
}

// Uncached input, cache reads, cache writes, output. Reasoning is included in output.
type Tokens = [u64; 4];
type ConversationId = (&'static str, String);

struct CodexDelta<'a> {
    timestamp: &'a str,
    model: &'a str,
    tokens: Tokens,
}

#[derive(Default)]
struct Export {
    identity: Option<ConversationId>,
    model: String,
    previous: Tokens,
    claude_messages: BTreeMap<String, (String, String, Tokens)>,
}

impl Export {
    fn identify(
        &mut self,
        provider: &'static str,
        id: &Value,
        seen: &BTreeSet<ConversationId>,
    ) -> io::Result<()> {
        let id = text(id)?;
        if let Some((previous_provider, previous_id)) = &self.identity {
            if *previous_provider != provider || previous_id != id {
                return Err(invalid());
            }
            return Ok(());
        }
        let key = (provider, id.to_owned());
        if seen.contains(&key) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "duplicate conversation",
            ));
        }
        self.identity = Some(key);
        Ok(())
    }

    fn record<'a>(
        &'a mut self,
        row: &'a Value,
        seen: &BTreeSet<ConversationId>,
    ) -> io::Result<Option<CodexDelta<'a>>> {
        let payload = &row["payload"];
        match row["type"].as_str() {
            Some("session_meta") => self.identify("codex", &payload["id"], seen)?,
            Some("turn_context") => text(&payload["model"])?.clone_into(&mut self.model),
            Some("event_msg") if payload["type"] == "token_count" && !payload["info"].is_null() => {
                if !matches!(self.identity, Some(("codex", _))) || self.model.is_empty() {
                    return Err(invalid());
                }
                let usage = &payload["info"]["total_token_usage"];
                let cached = count(&usage["cached_input_tokens"])?;
                let input = count(&usage["input_tokens"])?
                    .checked_sub(cached)
                    .ok_or_else(invalid)?;
                let totals = [input, cached, 0, count(&usage["output_tokens"])?];
                if self.previous != totals {
                    let mut delta = totals;
                    for (part, old) in delta.iter_mut().zip(self.previous) {
                        *part = part.checked_sub(old).ok_or_else(invalid)?;
                    }
                    self.previous = totals;
                    return Ok(Some(CodexDelta {
                        timestamp: text(&row["timestamp"])?,
                        model: &self.model,
                        tokens: delta,
                    }));
                }
            }
            Some("assistant") => {
                self.identify("claude", &row["sessionId"], seen)?;
                let message = &row["message"];
                let usage = &message["usage"];
                let mut tokens = [
                    count(&usage["input_tokens"])?,
                    0,
                    0,
                    count(&usage["output_tokens"])?,
                ];
                for (index, name) in [
                    (1, "cache_read_input_tokens"),
                    (2, "cache_creation_input_tokens"),
                ] {
                    if let Some(value) = usage.get(name) {
                        tokens[index] = count(value)?;
                    }
                }
                // A streamed response may have multiple snapshots with the same message ID.
                self.claude_messages.insert(
                    text(&message["id"])?.to_owned(),
                    (
                        text(&row["timestamp"])?.to_owned(),
                        text(&message["model"])?.to_owned(),
                        tokens,
                    ),
                );
            }
            Some(_) => (),
            None => return Err(invalid()),
        }
        Ok(None)
    }
}

/// Each native conversation must appear once. Provider IDs never leave this accumulator.
#[derive(Default)]
pub struct Usage {
    seen: BTreeSet<ConversationId>,
    groups: BTreeMap<(String, String), Totals>,
}

#[derive(Clone, Copy, Default)]
struct Totals {
    tokens: Tokens,
    cost: u128,
    unpriced: bool,
}

impl Usage {
    /// Parse one complete provider JSONL conversation in chronological order.
    /// A failed import leaves both totals and conversation IDs unchanged.
    ///
    /// # Errors
    /// Rejects missing usage, duplicate exports, malformed counters and invalid labels.
    pub fn ingest(
        &mut self,
        scope: &str,
        reader: &mut dyn BufRead,
        group: &str,
        period: &str,
        rates: &BTreeMap<String, [u32; 4]>,
    ) -> io::Result<()> {
        let labels: Vec<_> = scope.split('/').collect();
        if labels.len() != 3
            || labels
                .iter()
                .any(|s| s.is_empty() || s.chars().any(char::is_control))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected project/session/agent",
            ));
        }
        // Stage replacements for touched groups only, including their prior totals
        // so overflow across conversations is detected before anything is committed.
        let mut pending = BTreeMap::new();
        let mut stage =
            |provider: &str, timestamp: &str, model: &str, tokens: Tokens| -> io::Result<()> {
                let date = timestamp.parse::<DateTime<Utc>>().map_err(|_| invalid())?;
                let bucket = match period {
                    "day" => date.format("%F").to_string(),
                    "week" => date.format("%G-W%V").to_string(),
                    "month" => date.format("%Y-%m").to_string(),
                    _ => "all".to_owned(),
                };
                let model = format!("{provider}/{model}");
                let key = match group {
                    "project" => labels[0].to_owned(),
                    "session" => format!("{}/{}", labels[0], labels[1]),
                    "agent" => labels[2].to_owned(),
                    "model" => model.clone(),
                    _ => format!("{scope}/{model}"),
                };
                let totals = pending
                    .entry((bucket, key))
                    .or_insert_with_key(|key| self.groups.get(key).copied().unwrap_or_default());
                for (sum, n) in totals.tokens.iter_mut().zip(tokens) {
                    *sum = sum.checked_add(n).ok_or_else(invalid)?;
                }
                if let Some(prices) = rates.get(&model) {
                    for (price, n) in prices.iter().zip(tokens) {
                        totals.cost += u128::from(*price) * u128::from(n);
                    }
                } else {
                    totals.unpriced = true;
                }
                Ok(())
            };
        let mut export = Export::default();
        let mut line = Vec::new();
        loop {
            line.clear();
            let size = Read::take(&mut *reader, LIMIT).read_until(b'\n', &mut line)?;
            if size == 0 {
                break;
            }
            if size as u64 == LIMIT {
                return Err(invalid());
            }
            let row = serde_json::from_slice(&line).map_err(|_| invalid())?;
            if let Some(delta) = export.record(&row, &self.seen)? {
                stage("codex", delta.timestamp, delta.model, delta.tokens)?;
            }
        }
        for (timestamp, model, tokens) in export.claude_messages.into_values() {
            stage("claude", &timestamp, &model, tokens)?;
        }
        if pending.is_empty() {
            return Err(invalid());
        }
        let identity = export.identity.ok_or_else(invalid)?;
        self.seen.insert(identity);
        self.groups.extend(pending);
        Ok(())
    }

    /// Report exact integer counts and estimates in USD (rates in cents per million).
    #[must_use]
    pub fn report(&self, budget_cents: Option<u64>) -> Value {
        let mut rows = Vec::new();
        for ((period, group), totals) in &self.groups {
            let [input, read, write, output] = totals.tokens;
            let cost = (!totals.unpriced).then_some(totals.cost);
            rows.push(json!({
                "period":period,"group":group,
                "input_tokens":input,"cache_read_tokens":read,"cache_write_tokens":write,"output_tokens":output,
                "estimated_usd":cost.map(|n|format!("{}.{:08}",n/100_000_000,n%100_000_000)),
                "budget_reached":cost.zip(budget_cents).map(|(n,limit)|n>=u128::from(limit)*1_000_000)
            }));
        }
        Value::Array(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODEX: &str = r#"{"type":"session_meta","payload":{"id":"private"}}
{"type":"turn_context","payload":{"model":"first"}}
{"type":"event_msg","timestamp":"2025-12-31T23:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":8000,"cached_input_tokens":2000,"output_tokens":500}}}}
{"type":"turn_context","payload":{"model":"second"}}
{"type":"event_msg","timestamp":"2026-01-05T00:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":8000,"cached_input_tokens":2000,"output_tokens":500}}}}
{"type":"event_msg","timestamp":"2026-01-05T00:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":8020,"cached_input_tokens":2005,"output_tokens":510}}}}"#;

    #[test]
    fn usage_attributes_deltas_to_the_current_model_and_checks_exact_budget() {
        let rates = BTreeMap::from([("codex/first".to_owned(), [100, 25, 0, 700])]);
        for (group, period, first_key, first_period) in [
            ("project", "day", "p", "2025-12-31"),
            ("session", "week", "p/s", "2026-W01"),
            ("agent", "month", "a", "2025-12"),
            ("model", "all", "codex/first", "all"),
            ("detail", "all", "p/s/a/codex/first", "all"),
        ] {
            let mut usage = Usage::default();
            usage
                .ingest("p/s/a", &mut CODEX.as_bytes(), group, period, &rates)
                .unwrap();
            let rows = usage.report(Some(1));
            assert_eq!(rows.as_array().unwrap().len(), 2);
            assert_eq!(rows[0]["group"], first_key);
            assert_eq!(rows[0]["period"], first_period);
            assert_eq!(rows[0]["estimated_usd"], "0.01000000");
            assert_eq!(rows[0]["budget_reached"], true);
            assert_eq!(rows[1]["input_tokens"], 15);
            assert_eq!(rows[1]["cache_read_tokens"], 5);
            assert_eq!(rows[1]["output_tokens"], 10);
            assert!(rows[1]["estimated_usd"].is_null());
            assert!(rows[1]["budget_reached"].is_null());
        }
    }

    #[test]
    fn codex_invalid_late_timestamp_stops_reading_and_allows_retry() {
        let rates = BTreeMap::new();
        let mut usage = Usage::default();
        let bad = CODEX.replace("2026-01-05T00:00:00Z", "invalid");
        let input = format!("{bad}\n{{\"type\":\"other\"}}");
        let mut reader = input.as_bytes();
        let err = usage
            .ingest("p/s/a", &mut reader, "project", "all", &rates)
            .unwrap_err();
        assert_eq!(err.to_string(), BAD);
        assert_eq!(usage.report(None), json!([]));
        assert_eq!(reader, br#"{"type":"other"}"#);

        usage
            .ingest("p/s/a", &mut CODEX.as_bytes(), "project", "all", &rates)
            .unwrap();
        let rows = usage.report(None);
        assert_eq!(rows[0]["input_tokens"], 6015);
        assert_eq!(rows[0]["output_tokens"], 510);
    }

    #[test]
    fn claude_overflow_preserves_existing_groups_and_allows_corrected_retry() {
        let message = |session: &str, id: &str, model: &str, input: u64, output: u64| {
            json!({
                "type": "assistant",
                "sessionId": session,
                "timestamp": "2026-01-05T00:00:00Z",
                "message": {
                    "id": id,
                    "model": model,
                    "usage": {"input_tokens": input, "output_tokens": output},
                }
            })
        };
        let rates = BTreeMap::from([("claude/m".to_owned(), [1, 0, 0, 1])]);
        let mut usage = Usage::default();
        let seed = message("seed", "a", "m", 2, 1).to_string();
        usage
            .ingest("p/s/a", &mut seed.as_bytes(), "model", "all", &rates)
            .unwrap();
        let before = usage.report(None);
        let first = message("retry", "a", "new", 1, 3);
        let overflow = message("retry", "b", "m", 4, u64::MAX);
        let bad = format!("{first}\n{overflow}");
        let err = usage
            .ingest("p/s/a", &mut bad.as_bytes(), "model", "all", &rates)
            .unwrap_err();
        assert_eq!(err.to_string(), BAD);
        assert_eq!(usage.report(None), before);

        // Only the final snapshot of message b should count.
        let corrected = format!("{bad}\n{}", message("retry", "b", "m", 5, 6));
        usage
            .ingest("p/s/a", &mut corrected.as_bytes(), "model", "all", &rates)
            .unwrap();
        let rows = usage.report(None);
        assert_eq!(rows.as_array().unwrap().len(), 2);
        assert_eq!(rows[0]["input_tokens"], 7);
        assert_eq!(rows[0]["output_tokens"], 7);
        assert_eq!(rows[0]["estimated_usd"], "0.00000014");
        assert_eq!(rows[1]["input_tokens"], 1);
    }

    #[test]
    fn usage_rejects_bad_scope_and_duplicate_conversation_without_changing_totals() {
        let input = r#"{"type":"assistant","sessionId":"s","timestamp":"2026-01-05T00:00:00Z","message":{"id":"a","model":"m","usage":{"input_tokens":18446744073709551615,"cache_creation_input_tokens":3,"output_tokens":1}}}"#;
        let mut usage = Usage::default();
        let rates = BTreeMap::new();
        for scope in ["p/s", "p//a", "p/s/a\n"] {
            let err = usage
                .ingest(scope, &mut input.as_bytes(), "agent", "all", &rates)
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        usage
            .ingest("p/s/a", &mut input.as_bytes(), "agent", "all", &rates)
            .unwrap();
        // Reject a duplicate before adding its counters could overflow the same group.
        for scope in ["p/s/a", "p/s/b"] {
            let err = usage
                .ingest(scope, &mut input.as_bytes(), "agent", "all", &rates)
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(err.to_string(), "duplicate conversation");
        }
        let rows = usage.report(None);
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["group"], "a");
        assert_eq!(rows[0]["cache_write_tokens"], 3);
    }

    #[test]
    fn usage_rejects_ambiguous_or_invalid_data_without_echoing_payload() {
        for input in [
            "secret",
            "{}",
            r#"{"type":"other"}"#,
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{}}}"#,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"a\"}}\n{\"type\":\"session_meta\",\"payload\":{\"id\":\"b\"}}",
            r#"{"type":"assistant","sessionId":"secret","message":{"usage":{"input_tokens":-1}}}"#,
            r#"{"type":"assistant","sessionId":"s","timestamp":"invalid","message":{"id":"m","model":"a","usage":{"input_tokens":1,"output_tokens":2}}}"#,
            &"x".repeat(16 * 1024 * 1024),
        ] {
            let err = Usage::default()
                .ingest(
                    "p/s/a",
                    &mut input.as_bytes(),
                    "detail",
                    "all",
                    &BTreeMap::new(),
                )
                .unwrap_err();
            assert_eq!(err.to_string(), BAD);
        }
    }
}
