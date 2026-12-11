//! Overview command vocabulary and pure parsers.
//!
//! The controller interprets this typed intent and dispatches real effects
//! through its backend ports. There is deliberately no parallel stub-handler
//! hierarchy: one executable path owns each command.

use std::fmt;

/// Overview に登録されるコマンドの表示用 metadata。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandInfo {
    /// 入力するトップレベルのコマンド名。
    pub name: &'static str,
    /// 候補一覧に表示する短い説明。
    pub description: &'static str,
    /// 引数ヒントに表示する 1 行の書式。
    pub usage: &'static str,
    /// command palette の help に表示する詳しい説明。
    pub long_description: &'static str,
}

/// 入力から解釈した Overview コマンド。
///
/// `arguments` は前後の空白だけを除いた未解釈文字列で、文法の検証は各ハンドラに委ねる。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Artifacts { arguments: String },
    Clean { arguments: String },
    Config { arguments: String },
    Daemon { arguments: String },
    Diff { arguments: String },
    Env { arguments: String },
    Garden { arguments: String },
    Restore { arguments: String },
    Roles { arguments: String },
    Session { arguments: String },
}

/// Parsed orphan cleanup intent. Applying and forcing are deliberately
/// separate acknowledgements because only force may discard Git changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanCommand {
    pub apply: bool,
    pub force: bool,
}

/// `session` command の daemon-authoritative 操作意図。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCommand {
    Create {
        name: String,
        role_id: Option<usagi_core::domain::role::RoleId>,
        base_ref: Option<String>,
        github_source: Option<usagi_core::domain::github_source::GitHubSourceRef>,
    },
    List,
    Overview,
    /// Open the merge-confirmed session cleanup queue.
    Cleanup,
    Resume {
        name: String,
    },
    Sleep {
        name: String,
    },
    /// Sleep every eligible session that is not marked keep-alive.
    SleepAll,
    /// Toggle or explicitly set keep-alive on a named session.
    KeepAlive {
        name: String,
        keep_alive: bool,
    },
    /// Queue a cache scan or cleanup, or inspect status.
    Cache {
        apply: bool,
        status: bool,
    },
    /// Open the session checklist instead of removing the currently selected row.
    SelectRemove {
        force: bool,
    },
    Remove {
        name: String,
        force: bool,
        force_delete_branch: bool,
        purge_orphan: bool,
    },
}

type CommandFactory = fn(String) -> Command;

#[derive(Clone, Copy)]
struct CommandDefinition {
    info: CommandInfo,
    factory: CommandFactory,
}

/// Overview 固有コマンドの registry。metadata と入力名の解決で共有する単一情報源。
/// 候補表示が安定するよう名前順に並べる。
const DEFINITIONS: &[CommandDefinition] = &[
    CommandDefinition {
        info: CommandInfo {
            name: "artifact",
            description: "Browse generated files and retained artifacts",
            usage: "artifact [all]",
            long_description: "Browse artifacts from all sessions, including retained archives.",
        },
        factory: |arguments| Command::Artifacts { arguments },
    },
    CommandDefinition {
        info: CommandInfo {
            name: "clean",
            description: "Inspect or remove orphan session resources",
            usage: "clean [--apply [--force]]",
            long_description: "Compare daemon lifecycle state with managed Git worktrees and branches.",
        },
        factory: |arguments| Command::Clean { arguments },
    },
    CommandDefinition {
        info: CommandInfo {
            name: "config",
            description: "Edit this workspace's local settings",
            usage: "config",
            long_description: "Open the local settings surface for this workspace.",
        },
        factory: |arguments| Command::Config { arguments },
    },
    CommandDefinition {
        info: CommandInfo {
            name: "daemon",
            description: "Inspect daemon health and Agent capacity",
            usage: "daemon",
            long_description: "Open the daemon status surface for this workspace.",
        },
        factory: |arguments| Command::Daemon { arguments },
    },
    CommandDefinition {
        info: CommandInfo {
            name: "diff",
            description: "Show the workspace root's Git diff",
            usage: "diff [base]",
            long_description: "Open the read-only Git diff viewer for this workspace.",
        },
        factory: |arguments| Command::Diff { arguments },
    },
    CommandDefinition {
        info: CommandInfo {
            name: "env",
            description: "Edit this workspace's environment variables",
            usage: "env",
            long_description: "View and edit environment variables used by workspace commands.",
        },
        factory: |arguments| Command::Env { arguments },
    },
    CommandDefinition {
        info: CommandInfo {
            name: "garden",
            description: "Watch this workspace's sessions as usagi in a garden",
            usage: "garden",
            long_description: "Open the session garden screen saver. Any key returns to Home.",
        },
        factory: |arguments| Command::Garden { arguments },
    },
    CommandDefinition {
        info: CommandInfo {
            name: "restore",
            description: "Inspect and restore interrupted Agents and Terminals",
            usage: "restore",
            long_description: "Review interrupted or sleeping Agents and Terminals after a daemon restart and resume selected items.",
        },
        factory: |arguments| Command::Restore { arguments },
    },
    CommandDefinition {
        info: CommandInfo {
            name: "roles",
            description: "Edit global or workspace session roles",
            usage: "roles [workspace|global]",
            long_description: "Edit the versioned role catalog without losing TOML formatting.",
        },
        factory: |arguments| Command::Roles { arguments },
    },
    CommandDefinition {
        info: CommandInfo {
            name: "session",
            description: "Create, list, resume, sleep, keep-alive, cache, clean up, or remove sessions",
            usage: "session [cache|cleanup|create|keep-alive|list|overview|remove|resume|sleep] ...",
            long_description: "Manage the sessions that belong to this workspace.",
        },
        factory: |arguments| Command::Session { arguments },
    },
];

/// Parse the same explicit confirmation vocabulary as `usagi clean`.
///
/// # Errors
///
/// Returns a usage error unless the arguments are empty, `--apply`, or the
/// explicit `--apply --force` pair.
pub fn parse_clean(arguments: &str) -> Result<CleanCommand, &'static str> {
    match arguments.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => Ok(CleanCommand {
            apply: false,
            force: false,
        }),
        ["--apply"] => Ok(CleanCommand {
            apply: true,
            force: false,
        }),
        ["--apply", "--force"] | ["--force", "--apply"] => Ok(CleanCommand {
            apply: true,
            force: true,
        }),
        _ => Err("invalid clean arguments (usage: clean [--apply [--force]])"),
    }
}

/// `session` が受け付ける workspace-level subcommand。実行の解釈は session
/// handler が所有し、ここは palette の補完候補と展開一覧を一元化する。
pub const SESSION_SUBCOMMANDS: &[&str] = &[
    "cache",
    "cleanup",
    "create",
    "keep-alive",
    "list",
    "overview",
    "remove",
    "resume",
    "sleep",
];

/// Overview 固有コマンドの metadata を名前順に返す。
pub fn commands() -> impl ExactSizeIterator<Item = CommandInfo> {
    DEFINITIONS.iter().map(|definition| definition.info)
}

/// registry metadata に対する読み取り専用の境界。
///
/// palette はこの境界だけを使うため、テストでは小さな fake registry で completion と help を
/// 固定できる。実装側の registry は [`commands`] を単一情報源にする。
pub trait CommandRegistry {
    /// 登録済み command metadata を名前順で返す。
    fn commands(&self) -> Vec<CommandInfo>;
}

/// 実行用 registry metadata を読む default 実装。
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultRegistry;

impl CommandRegistry for DefaultRegistry {
    fn commands(&self) -> Vec<CommandInfo> {
        commands().collect()
    }
}

/// `input` の先頭 token に前方一致する command metadata。
#[must_use]
pub fn complete(registry: &impl CommandRegistry, input: &str) -> Vec<CommandInfo> {
    let typed = input.split_whitespace().next().unwrap_or_default();
    registry
        .commands()
        .into_iter()
        .filter(|command| command.name.starts_with(typed))
        .collect()
}

/// Tab 補完後の入力。トップレベル command は選択候補の名前へ、`session` の第 1
/// 引数は一意な prefix に対応する subcommand へ補完する。曖昧または未知の入力は
/// 破壊せず `None` を返す。
#[must_use]
pub fn completion(input: &str) -> Option<String> {
    // A trailing separator means the command word (or subcommand) is already
    // complete and the user is starting an argument.  This registry does not
    // complete arguments, so preserve the input verbatim instead of rebuilding
    // it from whitespace-split tokens (which would drop that separator).
    if input.ends_with(char::is_whitespace) {
        return None;
    }
    let mut tokens = input.split_whitespace();
    let command = tokens.next()?;
    let subcommand = tokens.next();
    if tokens.next().is_some() {
        return None;
    }
    match (command, subcommand) {
        ("session", Some(prefix)) => {
            let mut matches = SESSION_SUBCOMMANDS
                .iter()
                .copied()
                .filter(|candidate| candidate.starts_with(prefix));
            let candidate = matches.next()?;
            matches
                .next()
                .is_none()
                .then(|| format!("session {candidate}"))
        }
        _ => None,
    }
}

/// `session` の引数を typed intent へ解釈する。
///
/// Remove は表示名を identity に使わず、controller が現在 active な stable
/// `SessionId` へ解決する。`list` と `overview` は daemon snapshot を refresh する。
///
/// # Errors
///
/// 未知の subcommand、必須 name の欠落、または許可しない引数を返す。
pub fn parse_session(arguments: &str) -> Result<SessionCommand, &'static str> {
    let (verb, rest) = arguments
        .split_once(char::is_whitespace)
        .map_or((arguments, ""), |(verb, rest)| (verb, rest.trim()));
    match verb {
        "create" => parse_create(rest),
        "list" if rest.is_empty() => Ok(SessionCommand::List),
        "overview" if rest.is_empty() => Ok(SessionCommand::Overview),
        "cleanup" if rest.is_empty() => Ok(SessionCommand::Cleanup),
        "resume" if !rest.is_empty() && !rest.contains(char::is_whitespace) => {
            Ok(SessionCommand::Resume {
                name: rest.to_owned(),
            })
        }
        "resume" if !rest.is_empty() => Err("session name must not contain whitespace"),
        "resume" => Err("session name is required"),
        "sleep" => parse_sleep(rest),
        "keep-alive" => parse_keep_alive(rest),
        "cache" => parse_cache(rest),
        "remove" => parse_remove(rest),
        _ => Err("unknown session command"),
    }
}

fn parse_sleep(arguments: &str) -> Result<SessionCommand, &'static str> {
    if arguments.is_empty() {
        return Err("session name is required");
    }
    if arguments == "--all" {
        return Ok(SessionCommand::SleepAll);
    }
    if arguments.contains(char::is_whitespace) {
        return Err("session name must not contain whitespace");
    }
    Ok(SessionCommand::Sleep {
        name: arguments.to_owned(),
    })
}

fn parse_keep_alive(arguments: &str) -> Result<SessionCommand, &'static str> {
    match arguments.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => Err("session name is required"),
        [name] if !name.starts_with('-') => Ok(SessionCommand::KeepAlive {
            name: (*name).to_owned(),
            keep_alive: true,
        }),
        [name, "--off"] | ["--off", name] if !name.starts_with('-') => {
            Ok(SessionCommand::KeepAlive {
                name: (*name).to_owned(),
                keep_alive: false,
            })
        }
        _ => Err("invalid session keep-alive arguments (usage: session keep-alive <name> [--off])"),
    }
}

fn parse_cache(arguments: &str) -> Result<SessionCommand, &'static str> {
    match arguments.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => Ok(SessionCommand::Cache {
            apply: false,
            status: false,
        }),
        ["status" | "--status"] => Ok(SessionCommand::Cache {
            apply: false,
            status: true,
        }),
        ["apply" | "--apply"] => Ok(SessionCommand::Cache {
            apply: true,
            status: false,
        }),
        _ => Err("invalid session cache arguments (usage: session cache [status|apply])"),
    }
}

fn parse_create(arguments: &str) -> Result<SessionCommand, &'static str> {
    use usagi_core::domain::github_source::{GitHubSourceKind, GitHubSourceRef};
    use usagi_core::domain::role::RoleId;

    let mut tokens = arguments.split_whitespace();
    let mut name: Option<String> = None;
    let mut role_id: Option<RoleId> = None;
    let mut base_ref: Option<String> = None;
    let mut github_source: Option<GitHubSourceRef> = None;
    while let Some(token) = tokens.next() {
        match token {
            "--pr" => {
                let raw = tokens.next().ok_or("missing value for --pr")?;
                if let Some(existing) = &github_source {
                    return Err(if existing.kind == GitHubSourceKind::PullRequest {
                        "duplicate --pr option"
                    } else {
                        "cannot specify both --pr and --issue"
                    });
                }
                let parsed = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, raw)
                    .map_err(|_| "invalid GitHub PR reference")?;
                github_source = Some(parsed);
            }
            "--issue" => {
                let raw = tokens.next().ok_or("missing value for --issue")?;
                if let Some(existing) = &github_source {
                    return Err(if existing.kind == GitHubSourceKind::Issue {
                        "duplicate --issue option"
                    } else {
                        "cannot specify both --pr and --issue"
                    });
                }
                let parsed = GitHubSourceRef::parse(GitHubSourceKind::Issue, raw)
                    .map_err(|_| "invalid GitHub Issue reference")?;
                github_source = Some(parsed);
            }
            "--role" => {
                let raw = tokens.next().ok_or("missing value for --role")?;
                let parsed = RoleId::new(raw).map_err(|_| "invalid role id")?;
                role_id = Some(parsed);
            }
            "--base" => {
                let raw = tokens.next().ok_or("missing value for --base")?;
                base_ref = Some(raw.to_owned());
            }
            token if token.starts_with('-') => return Err("unknown option for session create"),
            token => {
                if name.is_some() {
                    return Err("unexpected extra argument for session create");
                }
                name = Some(token.to_owned());
            }
        }
    }
    if base_ref.is_some()
        && github_source
            .as_ref()
            .is_some_and(|source| source.kind == GitHubSourceKind::PullRequest)
    {
        return Err("cannot combine --pr with --base");
    }
    if name.is_none() && github_source.is_none() {
        return Err("session name is required");
    }
    Ok(SessionCommand::Create {
        name: name.unwrap_or_default(),
        role_id,
        base_ref,
        github_source,
    })
}

/// Parse the explicit deletion target or the selector flags. A bare `remove`
/// is deliberately rejected: it must never infer a target from the current row.
fn parse_remove(arguments: &str) -> Result<SessionCommand, &'static str> {
    let tokens: Vec<_> = arguments.split_whitespace().collect();
    match tokens.as_slice() {
        ["-s" | "--select"] => Ok(SessionCommand::SelectRemove { force: false }),
        ["-s" | "--select", "--force"] | ["--force", "-s" | "--select"] => {
            Ok(SessionCommand::SelectRemove { force: true })
        }
        [name] if !name.starts_with('-') => Ok(SessionCommand::Remove {
            name: (*name).to_owned(),
            force: false,
            force_delete_branch: false,
            purge_orphan: false,
        }),
        [name, "--force"] | ["--force", name] if !name.starts_with('-') => {
            Ok(SessionCommand::Remove {
                name: (*name).to_owned(),
                force: true,
                force_delete_branch: true,
                purge_orphan: false,
            })
        }
        _ => Err("invalid session remove arguments"),
    }
}

/// `input` の先頭 token と一致する command の help metadata。
#[must_use]
pub fn help(registry: &impl CommandRegistry, input: &str) -> Option<CommandInfo> {
    let name = input.split_whitespace().next()?;
    registry
        .commands()
        .into_iter()
        .find(|command| command.name == name)
}

impl Command {
    /// registry に登録された command 名。
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Artifacts { .. } => "artifact",
            Self::Clean { .. } => "clean",
            Self::Config { .. } => "config",
            Self::Daemon { .. } => "daemon",
            Self::Diff { .. } => "diff",
            Self::Env { .. } => "env",
            Self::Garden { .. } => "garden",
            Self::Restore { .. } => "restore",
            Self::Roles { .. } => "roles",
            Self::Session { .. } => "session",
        }
    }
}

/// Overview コマンド名を解釈できなかった理由。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// 空白以外の入力がない。
    Empty,
    /// 登録されていないトップレベル名だった。
    Unknown(String),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("overview command is empty"),
            Self::Unknown(name) => write!(f, "unknown overview command: \"{name}\""),
        }
    }
}

impl std::error::Error for ParseError {}

/// Overview の入力をトップレベルの [`Command`] へ解釈する。
///
/// コマンド名の後ろは最初の空白で分け、残りを未解釈の `arguments` として保持する。
///
/// # Errors
///
/// 入力が空の場合は [`ParseError::Empty`]、登録されていないコマンド名の場合は
/// [`ParseError::Unknown`] を返す。
pub fn interpret(input: &str) -> Result<Command, ParseError> {
    let input = input.trim();
    if input.is_empty() {
        return Err(ParseError::Empty);
    }

    let mut parts = input.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or_default();
    let arguments = parts.next().unwrap_or_default().trim().to_owned();

    DEFINITIONS
        .iter()
        .find(|definition| definition.info.name == name)
        .map(|definition| (definition.factory)(arguments))
        .ok_or_else(|| ParseError::Unknown(name.to_owned()))
}

#[cfg(test)]
mod tests {
    #![coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=module_unit_contract
    use super::{
        CleanCommand, Command, CommandInfo, CommandRegistry, DefaultRegistry, ParseError,
        SessionCommand, commands, complete, completion, help, interpret, parse_clean,
        parse_session,
    };

    struct FakeRegistry(Vec<CommandInfo>);

    impl CommandRegistry for FakeRegistry {
        fn commands(&self) -> Vec<CommandInfo> {
            self.0.clone()
        }
    }

    #[test]
    fn command_metadata_is_complete_and_sorted() {
        let definitions: Vec<_> = commands().collect();
        let names: Vec<_> = definitions.iter().map(|command| command.name).collect();
        assert_eq!(
            names,
            [
                "artifact", "clean", "config", "daemon", "diff", "env", "garden", "restore",
                "roles", "session"
            ]
        );
        assert!(
            definitions
                .iter()
                .all(|command| !command.description.is_empty() && !command.usage.is_empty())
        );
        let session = definitions
            .iter()
            .find(|command| command.name == "session")
            .expect("session command metadata");
        assert!(session.description.contains("sleep"));
        assert!(session.usage.contains("sleep"));
        assert_eq!(
            [
                Command::Artifacts {
                    arguments: String::new()
                },
                Command::Clean {
                    arguments: String::new()
                },
                Command::Config {
                    arguments: String::new()
                },
                Command::Daemon {
                    arguments: String::new()
                },
                Command::Diff {
                    arguments: String::new()
                },
                Command::Env {
                    arguments: String::new()
                },
                Command::Garden {
                    arguments: String::new()
                },
                Command::Restore {
                    arguments: String::new()
                },
                Command::Roles {
                    arguments: String::new()
                },
                Command::Session {
                    arguments: String::new()
                },
            ]
            .map(|command| command.name()),
            [
                "artifact", "clean", "config", "daemon", "diff", "env", "garden", "restore",
                "roles", "session"
            ]
        );
        assert_eq!(
            interpret("diff base"),
            Ok(Command::Diff {
                arguments: "base".to_owned()
            })
        );
        assert_eq!(
            interpret("restore"),
            Ok(Command::Restore {
                arguments: String::new()
            })
        );
    }

    #[test]
    fn clean_requires_explicit_apply_and_force_acknowledgements() {
        assert_eq!(
            parse_clean(""),
            Ok(CleanCommand {
                apply: false,
                force: false,
            })
        );
        assert_eq!(
            parse_clean("--apply"),
            Ok(CleanCommand {
                apply: true,
                force: false,
            })
        );
        assert_eq!(
            parse_clean("--apply --force"),
            Ok(CleanCommand {
                apply: true,
                force: true,
            })
        );
        assert_eq!(
            parse_clean("--force --apply"),
            Ok(CleanCommand {
                apply: true,
                force: true,
            })
        );
        assert!(parse_clean("--force").is_err());
        assert!(parse_clean("--apply extra").is_err());
    }

    #[test]
    fn completion_and_help_use_the_injected_registry_metadata() {
        let fake = FakeRegistry(vec![CommandInfo {
            name: "status",
            description: "Show workspace status",
            usage: "status [--short]",
            long_description: "Summarize the current workspace state without changing it.",
        }]);

        assert_eq!(
            complete(&fake, "st")
                .iter()
                .map(|item| item.name)
                .collect::<Vec<_>>(),
            ["status"]
        );
        assert_eq!(
            help(&fake, "status --short").unwrap().long_description,
            "Summarize the current workspace state without changing it."
        );
        assert_eq!(
            complete(&DefaultRegistry, "zz"),
            [] as [super::CommandInfo; 0]
        );
    }

    #[test]
    fn completes_a_unique_session_subcommand_prefix() {
        assert_eq!(completion("session c"), None);
        assert_eq!(completion("session ca"), Some("session cache".to_owned()));
        assert_eq!(
            completion("session k"),
            Some("session keep-alive".to_owned())
        );
        assert_eq!(completion("session cl"), Some("session cleanup".to_owned()));
        assert_eq!(completion("session cr"), Some("session create".to_owned()));
        assert_eq!(completion("session o"), Some("session overview".to_owned()));
        assert_eq!(completion("session z"), None);
        assert_eq!(completion("session create "), None);
        assert_eq!(completion("session create extra"), None);
        assert_eq!(completion("roles global"), None);
    }

    #[test]
    fn parses_session_sleep_all_keep_alive_and_cache() {
        assert_eq!(parse_session("sleep --all"), Ok(SessionCommand::SleepAll));
        assert_eq!(
            parse_session("keep-alive worker"),
            Ok(SessionCommand::KeepAlive {
                name: "worker".into(),
                keep_alive: true,
            })
        );
        for input in ["keep-alive worker --off", "keep-alive --off worker"] {
            assert_eq!(
                parse_session(input),
                Ok(SessionCommand::KeepAlive {
                    name: "worker".into(),
                    keep_alive: false,
                })
            );
        }
        assert_eq!(parse_session("keep-alive"), Err("session name is required"));
        for bad in [
            "keep-alive --off",
            "keep-alive --unknown",
            "keep-alive --off --other",
            "keep-alive a b",
        ] {
            assert_eq!(
                parse_session(bad),
                Err(
                    "invalid session keep-alive arguments (usage: session keep-alive <name> [--off])"
                ),
                "input: {bad}"
            );
        }
        assert_eq!(
            parse_session("cache"),
            Ok(SessionCommand::Cache {
                apply: false,
                status: false,
            })
        );
        for input in ["cache status", "cache --status"] {
            assert_eq!(
                parse_session(input),
                Ok(SessionCommand::Cache {
                    apply: false,
                    status: true,
                })
            );
        }
        for input in ["cache apply", "cache --apply"] {
            assert_eq!(
                parse_session(input),
                Ok(SessionCommand::Cache {
                    apply: true,
                    status: false,
                })
            );
        }
        assert_eq!(
            parse_session("cache --apply --status"),
            Err("invalid session cache arguments (usage: session cache [status|apply])")
        );
    }

    #[test]
    fn parses_session_create_with_pr_and_issue_options() {
        assert_eq!(
            parse_session("create --pr #42 --role reviewer"),
            Ok(SessionCommand::Create {
                name: String::new(),
                role_id: Some(usagi_core::domain::role::RoleId::new("reviewer").unwrap()),
                base_ref: None,
                github_source: Some(usagi_core::domain::github_source::GitHubSourceRef {
                    kind: usagi_core::domain::github_source::GitHubSourceKind::PullRequest,
                    number: 42,
                    repository: None,
                }),
            })
        );
        assert_eq!(
            parse_session(
                "create fix-crash --issue https://github.com/kkyosuke/usagi/issues/7 --base refs/heads/main"
            ),
            Ok(SessionCommand::Create {
                name: "fix-crash".into(),
                role_id: None,
                base_ref: Some("refs/heads/main".into()),
                github_source: Some(usagi_core::domain::github_source::GitHubSourceRef {
                    kind: usagi_core::domain::github_source::GitHubSourceKind::Issue,
                    number: 7,
                    repository: Some("kkyosuke/usagi".into()),
                }),
            })
        );
        for (bad, expected) in [
            ("create", "session name is required"),
            ("create --role reviewer", "session name is required"),
            ("create --pr", "missing value for --pr"),
            ("create --issue", "missing value for --issue"),
            ("create --role", "missing value for --role"),
            ("create --base", "missing value for --base"),
            (
                "create --pr 1 --issue 2",
                "cannot specify both --pr and --issue",
            ),
            (
                "create --issue 2 --pr 1",
                "cannot specify both --pr and --issue",
            ),
            ("create --pr 1 --pr 2", "duplicate --pr option"),
            ("create --issue 1 --issue 2", "duplicate --issue option"),
            ("create --pr bad", "invalid GitHub PR reference"),
            ("create --issue bad", "invalid GitHub Issue reference"),
            ("create --role BAD!", "invalid role id"),
            (
                "create --pr 1 --base refs/heads/main",
                "cannot combine --pr with --base",
            ),
            ("create --unknown x", "unknown option for session create"),
            (
                "create one two",
                "unexpected extra argument for session create",
            ),
        ] {
            assert_eq!(parse_session(bad), Err(expected), "input: {bad}");
        }
    }

    #[test]
    fn parses_session_commands_with_explicit_remove_targets() {
        assert_eq!(
            parse_session("create feature-x"),
            Ok(SessionCommand::Create {
                name: "feature-x".into(),
                role_id: None,
                base_ref: None,
                github_source: None,
            })
        );
        assert_eq!(parse_session("list"), Ok(SessionCommand::List));
        assert_eq!(parse_session("overview"), Ok(SessionCommand::Overview));
        assert_eq!(parse_session("cleanup"), Ok(SessionCommand::Cleanup));
        assert_eq!(
            parse_session("resume feature-x"),
            Ok(SessionCommand::Resume {
                name: "feature-x".to_owned()
            })
        );
        assert_eq!(
            parse_session("sleep feature-x"),
            Ok(SessionCommand::Sleep {
                name: "feature-x".to_owned()
            })
        );
        assert_eq!(
            parse_session("sleep feature x"),
            Err("session name must not contain whitespace")
        );
        assert_eq!(parse_session("sleep"), Err("session name is required"));
        for input in ["remove feature-x --force", "remove --force feature-x"] {
            assert_eq!(
                parse_session(input),
                Ok(SessionCommand::Remove {
                    name: "feature-x".into(),
                    force: true,
                    force_delete_branch: true,
                    purge_orphan: false,
                })
            );
        }
        assert_eq!(
            parse_session("remove feature-x"),
            Ok(SessionCommand::Remove {
                name: "feature-x".into(),
                force: false,
                force_delete_branch: false,
                purge_orphan: false,
            })
        );
        assert_eq!(
            parse_session("remove -s"),
            Ok(SessionCommand::SelectRemove { force: false })
        );
        assert_eq!(
            parse_session("remove --force --select"),
            Ok(SessionCommand::SelectRemove { force: true })
        );
        assert_eq!(parse_session("create"), Err("session name is required"));
        assert_eq!(parse_session("list extra"), Err("unknown session command"));
        assert_eq!(parse_session("resume"), Err("session name is required"));
        assert_eq!(
            parse_session("resume feature x"),
            Err("session name must not contain whitespace")
        );
        assert_eq!(
            parse_session("overview extra"),
            Err("unknown session command")
        );
        assert_eq!(
            parse_session("remove"),
            Err("invalid session remove arguments")
        );
        assert_eq!(
            parse_session("remove -s -s"),
            Err("invalid session remove arguments")
        );
        assert_eq!(
            parse_session("remove old-name -s"),
            Err("invalid session remove arguments")
        );
        assert_eq!(parse_session("rename x"), Err("unknown session command"));
    }

    #[test]
    fn interprets_every_registered_command_and_trims_arguments() {
        let cases = [
            (
                "config",
                Command::Config {
                    arguments: String::new(),
                },
            ),
            (
                "daemon",
                Command::Daemon {
                    arguments: String::new(),
                },
            ),
            (
                "env   NAME=value  ",
                Command::Env {
                    arguments: "NAME=value".to_owned(),
                },
            ),
            (
                "roles global",
                Command::Roles {
                    arguments: "global".to_owned(),
                },
            ),
            (
                "session create feature-x",
                Command::Session {
                    arguments: "create feature-x".to_owned(),
                },
            ),
        ];

        for (input, expected) in cases {
            assert_eq!(interpret(input), Ok(expected));
        }
    }

    #[test]
    fn rejects_empty_and_unknown_commands_with_display_messages() {
        let empty = interpret(" \t ").unwrap_err();
        assert_eq!(empty, ParseError::Empty);
        assert_eq!(empty.to_string(), "overview command is empty");

        let unknown = interpret("bogus arg").unwrap_err();
        assert_eq!(unknown, ParseError::Unknown("bogus".to_owned()));
        assert_eq!(unknown.to_string(), "unknown overview command: \"bogus\"");
    }
}
