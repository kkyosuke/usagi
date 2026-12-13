#![allow(dead_code)] // Shared across multiple integration test binaries that each use a subset of helpers.

use std::path::Path;
use std::process::Command;

fn fixture_git_command(repo: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(repo)
        // Disable commit/tag signing so developer host GPG/SSH signing configs
        // never break temporary fixture repositories.
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgSign=false"])
        .args(args)
        // Hooks export these for their own worktree. Fixture repositories
        // must not inherit them, or parallel runs mutate the parent checkout.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE");
    command
}

pub fn run(repo: &Path, args: &[&str]) {
    let _ = output(repo, args);
}

pub fn run_with_path(repo: &Path, path: &str, args: &[&str]) {
    let mut command = fixture_git_command(repo, args);
    command.env("PATH", path);
    let output = command
        .output()
        .expect("git must start for the temporary fixture repository");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}

pub fn output(repo: &Path, args: &[&str]) -> String {
    let output = fixture_git_command(repo, args)
        .output()
        .expect("git must start for the temporary fixture repository");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("fixture git stdout is UTF-8")
        .trim()
        .to_owned()
}
