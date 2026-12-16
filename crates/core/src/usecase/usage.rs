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

#[derive(Default)]
struct Export {
    identity: Option<(&'static str, String)>,
    model: String,
    previous: Tokens,
    messages: BTreeMap<String, (String, String, Tokens)>,
}

impl Export {
    fn identify(&mut self, provider: &'static str, id: &Value) -> io::Result<()> {
        let key = (provider, text(id)?.to_owned());
        if self.identity.get_or_insert(key.clone()) != &key {
            return Err(invalid());
        }
        Ok(())
    }

    fn record(&mut self, row: &Value) -> io::Result<()> {
        let payload = &row["payload"];
        match row["type"].as_str() {
            Some("session_meta") => self.identify("codex", &payload["id"])?,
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
                    self.messages.insert(
                        self.messages.len().to_string(),
                        (
                            text(&row["timestamp"])?.to_owned(),
                            self.model.clone(),
                            delta,
                        ),
                    );
                }
            }
            Some("assistant") => {
                self.identify("claude", &row["sessionId"])?;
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
                self.messages.insert(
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
        Ok(())
    }
}

/// Each native conversation must appear once. Provider IDs never leave this accumulator.
#[derive(Default)]
pub struct Usage {
    seen: BTreeSet<(&'static str, String)>,
    groups: BTreeMap<(String, String), Totals>,
}

#[derive(Default)]
struct Totals {
    tokens: Tokens,
    cost: u128,
    unpriced: bool,
}

impl Usage {
    /// Parse one complete provider JSONL conversation in chronological order.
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
            export.record(&serde_json::from_slice(&line).map_err(|_| invalid())?)?;
        }
        if export.messages.is_empty() {
            return Err(invalid());
        }
        let identity = export.identity.ok_or_else(invalid)?;
        let provider = identity.0;
        if !self.seen.insert(identity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "duplicate conversation",
            ));
        }
        for (timestamp, model, tokens) in export.messages.into_values() {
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
            let totals = self.groups.entry((bucket, key)).or_default();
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
        }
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
