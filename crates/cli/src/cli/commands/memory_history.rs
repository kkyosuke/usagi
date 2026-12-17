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
    use crate::cli::{Cli, Command};
    use clap::Parser as _;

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
    fn memory_history_rejects_malformed_ids_and_routes_aliases() {
        assert!(Cli::try_parse_from(["usagi", "memory-history", "restore", "bad"]).is_err());
        assert!(Cli::try_parse_from(["usagi", "memory-history", "disable"]).is_err());
        let id = OperationId::new();
        let command = Cli::try_parse_from([
            "usagi",
            "memory-history",
            "restore",
            &id.as_str(),
            "--as",
            "copy",
        ])
        .unwrap();
        assert!(
            matches!(command.command, Some(Command::MemoryHistory { action: MemoryHistory::Restore { id: parsed, alias: Some(name) } }) if parsed == id && name == "copy")
        );
    }
}
