//! Read only explicitly requested exports. Never follow paths found inside JSON.
use crate::cli::{Run, RunOutcome};
use std::fs::File;
use std::io::{self, BufReader, Write};

#[derive(Debug, clap::Args)]
#[group(id = "UsageOptions")]
pub struct Usage {
    /// One complete conversation per file. Repeat for multiple exports
    #[arg(long, required = true, value_name = "PROJECT/SESSION/AGENT=PATH")]
    input: Vec<String>,
    /// Aggregate across inputs by label or provider/model
    #[arg(long, default_value = "detail", value_parser = ["detail", "project", "session", "agent", "model"])]
    group_by: String,
    /// UTC calendar period (ISO week starts Monday)
    #[arg(long, default_value = "all", value_parser = ["all", "day", "week", "month"])]
    period: String,
    /// JSON map provider/model -> [input, cache read, cache write, output] cents per million tokens
    #[arg(long, default_value = "{}")]
    rates: String,
    /// Mark groups reaching this estimated USD cent amount per period
    #[arg(long, requires = "rates")]
    budget_cents: Option<u64>,
}

impl Run for Usage {
    fn run(&self, out: &mut dyn Write) -> io::Result<RunOutcome> {
        let rates = serde_json::from_str(&self.rates)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid usage rates"))?;
        let mut usage = usagi_core::usecase::usage::Usage::default();
        for input in &self.input {
            let (scope, path) = input.split_once('=').ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected project/session/agent=path",
                )
            })?;
            usage.ingest(
                scope,
                &mut BufReader::new(File::open(path)?),
                &self.group_by,
                &self.period,
                &rates,
            )?;
        }
        writeln!(out, "{:#}", usage.report(self.budget_cents))?;
        Ok(RunOutcome::Exit(0))
    }
}

#[cfg(test)]
mod tests {
    use crate::cli::{RunOutcome, run};
    use serde_json::{Value, json};
    use std::io;

    const CODEX: &str = "app/build/worker=tests/fixtures/usage/codex.jsonl";
    const CLAUDE: &str = "app/build/reviewer=tests/fixtures/usage/claude.jsonl";
    fn invoke(args: &[&str]) -> io::Result<Value> {
        let mut out = Vec::new();
        let command = ["usagi", "usage"]
            .iter()
            .chain(args)
            .map(Into::into)
            .collect();
        assert_eq!(
            run(command, "1", &mut out, &mut Vec::new())?,
            RunOutcome::Exit(0)
        );
        Ok(serde_json::from_slice(&out)?)
    }

    #[test]
    fn usage_aggregates_native_exports_and_checks_price_threshold() {
        let rates = r#"{"codex/model-a":[100,10,0,500],"claude/model-b":[200,20,250,1000]}"#;
        let rows = invoke(&[
            "--input",
            CODEX,
            "--input",
            CLAUDE,
            "--rates",
            rates,
            "--budget-cents",
            "1",
            "--group-by",
            "session",
        ])
        .unwrap();
        assert_eq!(
            rows,
            json!([{"period":"all","group":"app/build","input_tokens":4100,"cache_read_tokens":2500,"cache_write_tokens":200,"output_tokens":1250,"estimated_usd":"0.01150000","budget_reached":true}])
        );
        let rows = invoke(&[
            "--input",
            CODEX,
            "--input",
            CLAUDE,
            "--rates",
            r#"{"codex/model-a":[100,10,0,500]}"#,
            "--budget-cents",
            "1",
            "--group-by",
            "project",
        ])
        .unwrap();
        assert_eq!(rows[0]["group"], "app");
        assert!(rows[0]["estimated_usd"].is_null());
        assert!(rows[0]["budget_reached"].is_null());
    }

    #[test]
    fn usage_splits_deltas_by_utc_calendar() {
        for (period, label, group, key) in [
            ("day", "2025-12-31", "agent", "worker"),
            ("week", "2026-W01", "model", "codex/model-a"),
            (
                "month",
                "2025-12",
                "detail",
                "app/build/worker/codex/model-a",
            ),
        ] {
            let rows =
                invoke(&["--input", CODEX, "--period", period, "--group-by", group]).unwrap();
            assert_eq!(rows[0]["period"], label);
            assert_eq!(rows[0]["group"], key);
            assert_eq!(rows[0]["input_tokens"], 3000);
            assert_eq!(rows[1]["input_tokens"], 1000);
            assert_eq!(rows[1]["output_tokens"], 200);
        }
    }

    #[test]
    fn usage_rejects_private_exports_without_echoing_or_printing_partial_results() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("private-export.jsonl");
        let input = format!("p/s/a={}", file.display());
        for export in [
            "private-token",
            r#"{"payload":"private-token"}"#,
            r#"{"type":"user","message":"private-token"}"#,
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"payload":"private-token"}}}"#,
            r#"{"type":"session_meta","payload":{"id":"private-token"}}
{"type":"session_meta","payload":{"id":"other"}}"#,
            r#"{"type":"assistant","sessionId":"s","timestamp":"private-token","message":{"id":"a","model":"m","usage":{"input_tokens":1,"output_tokens":1}}}"#,
            &"private-token".repeat(1_300_000),
        ] {
            std::fs::write(&file, export).unwrap();
            let command = ["usagi", "usage", "--input", CODEX, "--input", &input]
                .into_iter()
                .map(Into::into)
                .collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let error = run(command, "1", &mut out, &mut err).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "invalid or incomplete usage export");
            assert!(out.is_empty() && err.is_empty());
        }
    }

    #[test]
    fn usage_rejects_invalid_or_duplicate_inputs() {
        for args in [
            vec!["--input", "bad"],
            vec!["--input", "bad=tests/fixtures/usage/codex.jsonl"],
            vec!["--input", CODEX, "--rates", "bad"],
            vec!["--input", CODEX, "--input", CODEX],
        ] {
            assert!(invoke(&args).is_err());
        }
    }
}
