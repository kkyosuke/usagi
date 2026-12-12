//! Pure prompt, quoting, and root Git environment helpers for Agent provisioning.

use std::fmt::Write as _;

use usagi_core::domain::agent::{
    EnvironmentVariableName, mcp_tools::McpToolFamilies, prompt::launch_system_prompt,
};
use usagi_core::usecase::claude_sandbox::SandboxMode;
use usagi_daemon::usecase::runtime::SpawnProvision;

use super::prompt_scope;

/// Override process-launching repository configuration and optional index refreshes.
pub(in crate::runtime::daemon) fn insert_root_git_environment(spawn: &mut SpawnProvision) {
    for (name, value) in [
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_COUNT", "10"),
        ("GIT_CONFIG_KEY_0", "core.fsmonitor"),
        ("GIT_CONFIG_VALUE_0", "false"),
        ("GIT_CONFIG_KEY_1", "core.hooksPath"),
        ("GIT_CONFIG_VALUE_1", "/dev/null"),
        ("GIT_CONFIG_KEY_2", "submodule.recurse"),
        ("GIT_CONFIG_VALUE_2", "false"),
        ("GIT_CONFIG_KEY_3", "status.submoduleSummary"),
        ("GIT_CONFIG_VALUE_3", "false"),
        ("GIT_CONFIG_KEY_4", "diff.ignoreSubmodules"),
        ("GIT_CONFIG_VALUE_4", "all"),
        ("GIT_CONFIG_KEY_5", "extensions.worktreeConfig"),
        ("GIT_CONFIG_VALUE_5", "false"),
        ("GIT_CONFIG_KEY_6", "gpg.program"),
        ("GIT_CONFIG_VALUE_6", "/dev/null"),
        ("GIT_CONFIG_KEY_7", "gpg.ssh.program"),
        ("GIT_CONFIG_VALUE_7", "/dev/null"),
        ("GIT_CONFIG_KEY_8", "gpg.x509.program"),
        ("GIT_CONFIG_VALUE_8", "/dev/null"),
        ("GIT_CONFIG_KEY_9", "gpg.openpgp.program"),
        ("GIT_CONFIG_VALUE_9", "/dev/null"),
        ("GIT_OPTIONAL_LOCKS", "0"),
        ("GIT_PAGER", ""),
        ("GIT_EXTERNAL_DIFF", ""),
        ("GH_PAGER", ""),
        ("PAGER", ""),
        ("GH_BROWSER", ""),
        ("BROWSER", ""),
        ("GH_PROMPT_DISABLED", "1"),
    ] {
        spawn.insert_daemon_environment(
            EnvironmentVariableName::new(name).expect("literal environment variable name is valid"),
            value.to_owned(),
        );
    }
}

/// The scope-specific system prompt rendered as one Codex `-c` assignment.
/// Both argv elements stay ephemeral and precede the durable product argv.
pub(in crate::runtime::daemon) fn codex_system_prompt_arguments(
    mode: SandboxMode,
    mcp: Option<McpToolFamilies>,
    role: Option<(&usagi_core::domain::role::RoleId, &str)>,
) -> Vec<String> {
    codex_developer_instructions_arguments(&launch_system_prompt(prompt_scope(mode), mcp, role))
}

pub(in crate::runtime::daemon) fn codex_developer_instructions_arguments(
    prompt: &str,
) -> Vec<String> {
    vec![
        "-c".to_owned(),
        format!("developer_instructions={}", toml_basic_string(prompt)),
    ]
}

/// Renders a TOML basic string without involving a shell. The prompt contains
/// newlines, and callers may supply quotes, backslashes, or control characters,
/// so every character TOML forbids literally is escaped.
pub(in crate::runtime::daemon) fn toml_basic_string(text: &str) -> String {
    let mut rendered = String::with_capacity(text.len() + 2);
    rendered.push('"');
    for character in text.chars() {
        match character {
            '\\' => rendered.push_str(r"\\"),
            '"' => rendered.push_str(r#"\""#),
            '\u{0008}' => rendered.push_str(r"\b"),
            '\t' => rendered.push_str(r"\t"),
            '\n' => rendered.push_str(r"\n"),
            '\u{000c}' => rendered.push_str(r"\f"),
            '\r' => rendered.push_str(r"\r"),
            character if character.is_control() => {
                write!(&mut rendered, r"\u{:04X}", u32::from(character))
                    .expect("writing to a String cannot fail");
            }
            character => rendered.push(character),
        }
    }
    rendered.push('"');
    rendered
}

pub(in crate::runtime::daemon) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'"'"'"#))
}
