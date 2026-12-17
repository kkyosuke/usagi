//! Human controls for opt-in snapshots of the adopted workspace's Memory.
use std::io::{self, Write};

use crate::cli::{Run, RunOutcome};
use usagi_core::domain::id::OperationId;
use usagi_core::domain::presentation_text::sanitize_presentation_line;
use usagi_core::infrastructure::store::memory::MemoryStore;
use usagi_core::infrastructure::store::memory::history::Revision;

#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
pub enum MemoryHistory {
    /// Keep the last 20 versions before edits or deletions, including plaintext secrets
    Enable,
    /// Show revision IDs, capture times and names, newest first
    List,
    /// Restore a revision without overwriting an existing Memory
    Restore {
        /// Revision ID from memory-history list
        #[arg(value_parser = OperationId::parse)]
        id: OperationId,
        /// Restore under a different unused lowercase slug
        #[arg(long = "as")]
        alias: Option<String>,
    },
    /// Stop recording and permanently remove all saved versions
    Disable {
        /// Confirm deletion of all saved versions for the workspace
        #[arg(long, required = true)]
        purge: bool,
    },
}

impl Run for MemoryHistory {
    fn run(&self, _: &mut dyn Write) -> io::Result<RunOutcome> {
        Ok(RunOutcome::MemoryHistory(self.clone()))
    }
}

impl MemoryHistory {
    /// Execute against the daemon-owned store resolved by the composition root.
    ///
    /// # Errors
    /// Fails if the history operation is refused or output cannot be written.
    pub fn execute(&self, store: &MemoryStore, out: &mut dyn Write) -> io::Result<()> {
        match self {
            Self::Enable => {
                store.enable_history().map_err(io::Error::other)?;
                writeln!(
                    out,
                    "Memory history enabled. Edits and deletions retain previous contents in plaintext."
                )
            }
            Self::Disable { .. } => {
                store.disable_history().map_err(io::Error::other)?;
                writeln!(out, "Memory history disabled. Saved versions removed.")
            }
            Self::List => {
                let Some(entries) = store.history().map_err(io::Error::other)? else {
                    return writeln!(out, "Memory history is disabled.");
                };
                write_list(out, &entries)
            }
            Self::Restore { id, alias } => {
                store
                    .restore_revision(*id, alias.as_deref())
                    .map_err(io::Error::other)?;
                writeln!(out, "Restored Memory revision {id}.")
            }
        }
    }
}

fn write_list(out: &mut dyn Write, entries: &[Revision]) -> io::Result<()> {
    writeln!(out, "REVISION\tSAVED_AT\tNAME")?;
    for entry in entries {
        writeln!(
            out,
            "{}\t{}\t{}",
            entry.id,
            entry.saved_at.to_rfc3339(),
            sanitize_presentation_line(&entry.name)
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, run};
    use clap::Parser as _;

    #[test]
    fn memory_history_lists_one_sanitized_row_per_revision() {
        let id = OperationId::new();
        let saved_at = chrono::Utc::now();
        let entry = Revision {
            id,
            name: "old\tnote\n".to_owned(),
            saved_at,
        };
        let mut output = Vec::new();
        write_list(&mut output, &[entry]).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            format!(
                "REVISION\tSAVED_AT\tNAME\n{id}\t{}\told note\u{fffd}\n",
                saved_at.to_rfc3339()
            )
        );
    }

    #[test]
    fn memory_history_reports_a_write_failure_after_the_list_header() {
        let header = b"REVISION\tSAVED_AT\tNAME\n";
        let mut output = vec![0; header.len()];
        let entry = Revision {
            id: OperationId::new(),
            name: "note".to_owned(),
            saved_at: chrono::Utc::now(),
        };
        let error = write_list(&mut output.as_mut_slice(), &[entry]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        assert_eq!(output, header);
    }

    #[test]
    fn memory_history_rejects_malformed_ids_and_unconfirmed_purges() {
        assert!(Cli::try_parse_from(["usagi", "memory-history", "restore", "bad"]).is_err());
        assert!(Cli::try_parse_from(["usagi", "memory-history", "disable"]).is_err());
    }

    #[test]
    fn memory_history_routes_each_action_to_the_workspace_resolver() {
        let dispatch = |args: &[&str]| {
            let argv = ["usagi", "memory-history"]
                .iter()
                .chain(args)
                .map(std::ffi::OsString::from)
                .collect();
            let mut output = Vec::new();
            let mut errors = Vec::new();
            let outcome = run(argv, "test", &mut output, &mut errors).unwrap();
            assert_eq!(output, b"");
            assert_eq!(errors, b"");
            outcome
        };
        assert_eq!(
            dispatch(&["enable"]),
            RunOutcome::MemoryHistory(MemoryHistory::Enable)
        );
        assert_eq!(
            dispatch(&["list"]),
            RunOutcome::MemoryHistory(MemoryHistory::List)
        );
        assert_eq!(
            dispatch(&["disable", "--purge"]),
            RunOutcome::MemoryHistory(MemoryHistory::Disable { purge: true })
        );
        let id = OperationId::new();
        assert_eq!(
            dispatch(&["restore", &id.as_str()]),
            RunOutcome::MemoryHistory(MemoryHistory::Restore { id, alias: None })
        );
        assert_eq!(
            dispatch(&["restore", &id.as_str(), "--as", "copy"]),
            RunOutcome::MemoryHistory(MemoryHistory::Restore {
                id,
                alias: Some("copy".to_owned())
            })
        );
    }
}
