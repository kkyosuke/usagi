//! GitHub Pull Request and Issue reference parsing, deterministic session name
//! derivation, and initial scratchpad memo construction.
//!
//! Pure domain rules shared across CLI, MCP, TUI, and daemon so every surface
//! agrees on valid reference grammar, slug bounds, and safe memo text.

use std::fmt;

use crate::domain::presentation_text::sanitize_presentation_line;
use crate::domain::session_lifecycle::MAX_SESSION_NAME_LEN;

const MAX_MEMO_BODY_CHARS: usize = 1_600;

/// Kind of GitHub item used to seed a managed session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHubSourceKind {
    PullRequest,
    Issue,
}

impl GitHubSourceKind {
    /// Short lowercase identifier for payloads and structured responses.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PullRequest => "pr",
            Self::Issue => "issue",
        }
    }

    /// URL path segment expected on `github.com`.
    #[must_use]
    const fn url_segment(self) -> &'static str {
        match self {
            Self::PullRequest => "pull",
            Self::Issue => "issues",
        }
    }

    /// Prefix used when deriving a deterministic session name.
    #[must_use]
    const fn name_prefix(self) -> &'static str {
        match self {
            Self::PullRequest => "pr",
            Self::Issue => "issue",
        }
    }

    /// Human-readable heading prefix in the seeded session memo.
    #[must_use]
    const fn heading_label(self) -> &'static str {
        match self {
            Self::PullRequest => "PR",
            Self::Issue => "Issue",
        }
    }
}

/// Validated reference to a GitHub Pull Request or Issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubSourceRef {
    pub kind: GitHubSourceKind,
    pub number: u64,
    pub repository: Option<String>,
}

/// Error returned when a GitHub PR or Issue reference cannot be parsed safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHubSourceParseError {
    Empty,
    InvalidReference,
    KindMismatch,
}

impl fmt::Display for GitHubSourceParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("GitHub reference must not be empty"),
            Self::InvalidReference => f.write_str(
                "expected a positive number (#123 / 123) or https://github.com/<owner>/<repo>/(pull|issues)/<number>",
            ),
            Self::KindMismatch => {
                f.write_str("GitHub URL kind does not match the requested PR or Issue option")
            }
        }
    }
}

impl std::error::Error for GitHubSourceParseError {}

impl GitHubSourceRef {
    /// Parse a user-provided reference for a known `kind` (`--pr` or `--issue`).
    ///
    /// # Errors
    ///
    /// Returns [`GitHubSourceParseError`] when the input is empty, malformed,
    /// non-GitHub, zero, or points to the opposite item kind.
    pub fn parse(kind: GitHubSourceKind, raw: &str) -> Result<Self, GitHubSourceParseError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(GitHubSourceParseError::Empty);
        }
        if let Some(parsed) = parse_github_url(trimmed)? {
            if parsed.kind != kind {
                return Err(GitHubSourceParseError::KindMismatch);
            }
            return Ok(parsed);
        }
        let digits = trimmed.strip_prefix('#').unwrap_or(trimmed);
        let number = parse_positive_number(digits)?;
        Ok(Self {
            kind,
            number,
            repository: None,
        })
    }

    /// Recognize an inline PR/Issue shorthand (`pr#<N>`, `issue#<N>`) or full
    /// `https://github.com/...` URL in the TUI `+ new session` input.
    ///
    /// Returns `None` for ordinary session names so normal validation runs
    /// unchanged.
    #[must_use]
    pub fn parse_inline(raw: &str) -> Option<Result<Self, GitHubSourceParseError>> {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix("pr#") {
            return Some(parse_positive_number(rest).map(|number| Self {
                kind: GitHubSourceKind::PullRequest,
                number,
                repository: None,
            }));
        }
        if let Some(rest) = trimmed.strip_prefix("issue#") {
            return Some(parse_positive_number(rest).map(|number| Self {
                kind: GitHubSourceKind::Issue,
                number,
                repository: None,
            }));
        }
        if trimmed.starts_with("https://github.com/") || trimmed.starts_with("http://github.com/") {
            return Some(
                parse_github_url(trimmed)
                    .and_then(|opt| opt.ok_or(GitHubSourceParseError::InvalidReference)),
            );
        }
        None
    }

    /// Safe argument string passed to `gh pr view` / `gh issue view`.
    /// Never begins with `-`.
    #[must_use]
    pub fn gh_argument(&self) -> String {
        match &self.repository {
            Some(repo) => format!(
                "https://github.com/{repo}/{}/{}",
                self.kind.url_segment(),
                self.number
            ),
            None => self.number.to_string(),
        }
    }

    /// Compact inline label suitable for pending UI rows (e.g. `pr#42` or `issue#9`).
    #[must_use]
    pub fn short_label(&self) -> String {
        format!("{}#{}", self.kind.as_str(), self.number)
    }

    /// Canonical string representation suitable for IPC payloads (`pr` / `issue` field).
    #[must_use]
    pub fn wire_value(&self) -> String {
        self.gh_argument()
    }
}

/// Metadata observed from GitHub for a Pull Request or Issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubSourceMetadata {
    pub kind: GitHubSourceKind,
    pub number: u64,
    pub title: String,
    pub url: String,
    pub body: String,
    pub author: Option<String>,
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
}

/// Derive a deterministic, schema-valid session name from a GitHub PR or Issue.
///
/// Format is `pr-<number>-<slug>` or `issue-<number>-<slug>` (omitting the slug
/// when the title contains no ASCII alphanumerics), clamped to
/// [`MAX_SESSION_NAME_LEN`].
#[must_use]
pub fn derive_session_name(kind: GitHubSourceKind, number: u64, title: &str) -> String {
    let prefix = format!("{}-{number}", kind.name_prefix());
    let mut slug = String::new();
    let mut prev_hyphen = true;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_hyphen = false;
        } else if !prev_hyphen {
            slug.push('-');
            prev_hyphen = true;
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        prefix
    } else {
        let budget = MAX_SESSION_NAME_LEN - prefix.len() - 1;
        let clipped = slug[..budget.min(slug.len())].trim_end_matches('-');
        format!("{prefix}-{clipped}")
    }
}

/// Build a bounded, presentation-safe initial markdown scratchpad memo for a
/// PR/Issue-seeded session.
#[must_use]
pub fn build_initial_memo(metadata: &GitHubSourceMetadata) -> String {
    let title = sanitize_presentation_line(metadata.title.trim());
    let url = sanitize_presentation_line(metadata.url.trim());
    let mut lines = vec![format!(
        "# {} #{}: {}",
        metadata.kind.heading_label(),
        metadata.number,
        title
    )];
    if !url.is_empty() {
        lines.push(format!("URL: {url}"));
    }
    if let Some(author) = metadata
        .author
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        lines.push(format!("Author: @{}", sanitize_presentation_line(author)));
    }
    if let (Some(head), Some(base)) = (
        metadata
            .head_ref
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()),
        metadata
            .base_ref
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()),
    ) {
        lines.push(format!(
            "Branch: {} -> {}",
            sanitize_presentation_line(head),
            sanitize_presentation_line(base)
        ));
    }

    let cleaned_body = sanitize_multiline_excerpt(&metadata.body, MAX_MEMO_BODY_CHARS);
    if !cleaned_body.is_empty() {
        lines.push(String::new());
        lines.push(cleaned_body);
    }
    lines.join("\n")
}

fn sanitize_multiline_excerpt(raw: &str, max_chars: usize) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let sanitized_lines = normalized
        .lines()
        .map(sanitize_presentation_line)
        .collect::<Vec<_>>();
    let joined = sanitized_lines.join("\n");
    let trimmed = joined.trim();
    let mut chars = trimmed.chars();
    let excerpt: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", excerpt.trim_end())
    } else {
        excerpt
    }
}

fn parse_positive_number(digits: &str) -> Result<u64, GitHubSourceParseError> {
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(GitHubSourceParseError::InvalidReference);
    }
    let number = digits
        .parse::<u64>()
        .map_err(|_| GitHubSourceParseError::InvalidReference)?;
    if number == 0 {
        return Err(GitHubSourceParseError::InvalidReference);
    }
    Ok(number)
}

fn valid_repo_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn parse_github_url(input: &str) -> Result<Option<GitHubSourceRef>, GitHubSourceParseError> {
    let Some(rest) = input.strip_prefix("https://github.com/") else {
        if input.contains("://") {
            return Err(GitHubSourceParseError::InvalidReference);
        }
        return Ok(None);
    };
    let path_only = rest
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let parts = path_only.split('/').collect::<Vec<_>>();
    let [owner, repo, segment, raw_number, trailing @ ..] = parts.as_slice() else {
        return Err(GitHubSourceParseError::InvalidReference);
    };
    if !valid_repo_segment(owner) || !valid_repo_segment(repo) {
        return Err(GitHubSourceParseError::InvalidReference);
    }
    let kind = match *segment {
        "pull" => GitHubSourceKind::PullRequest,
        "issues" => GitHubSourceKind::Issue,
        _ => return Err(GitHubSourceParseError::InvalidReference),
    };
    // Optional known PR sub-views (e.g. /files, /commits, /checks) are allowed;
    // unexpected trailing path segments are rejected.
    match trailing {
        [] => {}
        ["files" | "commits" | "checks"] if kind == GitHubSourceKind::PullRequest => {}
        _ => return Err(GitHubSourceParseError::InvalidReference),
    }
    let number = parse_positive_number(raw_number)?;
    Ok(Some(GitHubSourceRef {
        kind,
        number,
        repository: Some(format!("{owner}/{repo}")),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::session_lifecycle::validate_session_name;

    #[test]
    fn parses_numbers_hashes_and_github_urls_strictly() {
        let pr_num = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "42").unwrap();
        assert_eq!(pr_num.kind, GitHubSourceKind::PullRequest);
        assert_eq!(pr_num.number, 42);
        assert_eq!(pr_num.repository, None);
        assert_eq!(pr_num.gh_argument(), "42");
        assert_eq!(pr_num.short_label(), "pr#42");
        assert_eq!(pr_num.wire_value(), "42");

        let issue_hash = GitHubSourceRef::parse(GitHubSourceKind::Issue, " #108 ").unwrap();
        assert_eq!(issue_hash.kind, GitHubSourceKind::Issue);
        assert_eq!(issue_hash.number, 108);
        assert_eq!(issue_hash.short_label(), "issue#108");

        let pr_url = GitHubSourceRef::parse(
            GitHubSourceKind::PullRequest,
            "https://github.com/kkyosuke/usagi/pull/2125/files?w=1#diff-1",
        )
        .unwrap();
        assert_eq!(pr_url.number, 2125);
        assert_eq!(pr_url.repository.as_deref(), Some("kkyosuke/usagi"));
        assert_eq!(
            pr_url.gh_argument(),
            "https://github.com/kkyosuke/usagi/pull/2125"
        );

        let issue_url = GitHubSourceRef::parse(
            GitHubSourceKind::Issue,
            "https://github.com/kkyosuke/usagi/issues/77/",
        )
        .unwrap();
        assert_eq!(issue_url.number, 77);
        assert_eq!(
            issue_url.gh_argument(),
            "https://github.com/kkyosuke/usagi/issues/77"
        );

        // Kind mismatch and malformed/unsafe references are rejected.
        assert_eq!(
            GitHubSourceRef::parse(GitHubSourceKind::PullRequest, ""),
            Err(GitHubSourceParseError::Empty)
        );
        assert_eq!(
            GitHubSourceRef::parse(
                GitHubSourceKind::PullRequest,
                "https://github.com/kkyosuke/usagi/issues/77"
            ),
            Err(GitHubSourceParseError::KindMismatch)
        );
        for bad in [
            "0",
            "#0",
            "#",
            "+42",
            "-1",
            "abc",
            "99999999999999999999999999999",
            "http://github.com/o/r/pull/1",
            "https://evil.example/o/r/pull/1",
            "https://github.com/",
            "https://github.com/owner",
            "https://github.com/owner/repo",
            "https://github.com/owner/repo/pull",
            "https://github.com/../repo/pull/1",
            "https://github.com/owner/./pull/1",
            "https://github.com/owner/re$po/pull/1",
            "https://github.com/owner/repo/discussions/1",
            "https://github.com/owner/repo/pull/1/unknown",
            "https://github.com/owner/repo/pull/1/files/extra",
            "https://github.com/owner/repo/issues/1/files",
        ] {
            assert_eq!(
                GitHubSourceRef::parse(GitHubSourceKind::PullRequest, bad),
                Err(GitHubSourceParseError::InvalidReference),
                "expected InvalidReference for {bad}"
            );
        }

        // Display impls for all error variants.
        for err in [
            GitHubSourceParseError::Empty,
            GitHubSourceParseError::InvalidReference,
            GitHubSourceParseError::KindMismatch,
        ] {
            assert_ne!(err.to_string(), "");
        }
    }

    #[test]
    fn parse_inline_distinguishes_github_refs_from_ordinary_session_names() {
        assert_eq!(GitHubSourceRef::parse_inline("feature-1"), None);
        assert_eq!(GitHubSourceRef::parse_inline("ok/"), None);
        assert_eq!(
            GitHubSourceRef::parse_inline("pr#15"),
            Some(Ok(GitHubSourceRef {
                kind: GitHubSourceKind::PullRequest,
                number: 15,
                repository: None,
            }))
        );
        assert_eq!(
            GitHubSourceRef::parse_inline("issue#9"),
            Some(Ok(GitHubSourceRef {
                kind: GitHubSourceKind::Issue,
                number: 9,
                repository: None,
            }))
        );
        assert_eq!(
            GitHubSourceRef::parse_inline("https://github.com/a/b/pull/3"),
            Some(Ok(GitHubSourceRef {
                kind: GitHubSourceKind::PullRequest,
                number: 3,
                repository: Some("a/b".to_owned()),
            }))
        );
        assert_eq!(
            GitHubSourceRef::parse_inline("http://github.com/a/b/pull/3"),
            Some(Err(GitHubSourceParseError::InvalidReference))
        );
        assert_eq!(
            GitHubSourceRef::parse_inline("pr#abc"),
            Some(Err(GitHubSourceParseError::InvalidReference))
        );
    }

    #[test]
    fn derive_session_name_produces_valid_bounded_slugs() {
        assert_eq!(
            derive_session_name(GitHubSourceKind::PullRequest, 42, "Fix: Crash on Restart!!"),
            "pr-42-fix-crash-on-restart"
        );
        assert_eq!(
            derive_session_name(GitHubSourceKind::Issue, 7, "日本語だけのタイトル"),
            "issue-7"
        );
        let long_title = "a".repeat(120);
        let clamped = derive_session_name(GitHubSourceKind::PullRequest, 1234, &long_title);
        assert_eq!(clamped.len(), MAX_SESSION_NAME_LEN);
        assert!(clamped.starts_with("pr-1234-a"));
        assert!(validate_session_name(&clamped).is_ok());

        // Hyphen right at clamp boundary is trimmed cleanly.
        let hyphen_boundary = format!("{} rest", "a".repeat(MAX_SESSION_NAME_LEN - 7));
        let trimmed = derive_session_name(GitHubSourceKind::PullRequest, 12, &hyphen_boundary);
        assert!(!trimmed.ends_with('-'));
        assert!(validate_session_name(&trimmed).is_ok());
    }

    #[test]
    fn build_initial_memo_formats_and_sanitizes_metadata_and_truncates_long_bodies() {
        let pr_meta = GitHubSourceMetadata {
            kind: GitHubSourceKind::PullRequest,
            number: 99,
            title: "Add\x1b[31m feature".to_owned(),
            url: "https://github.com/kkyosuke/usagi/pull/99".to_owned(),
            body: format!("First line\r\n{}", "x".repeat(MAX_MEMO_BODY_CHARS + 50)),
            author: Some("alice".to_owned()),
            head_ref: Some("feat/x".to_owned()),
            base_ref: Some("main".to_owned()),
        };
        let memo = build_initial_memo(&pr_meta);
        assert!(memo.starts_with("# PR #99: Add"));
        assert!(!memo.contains('\x1b'));
        assert!(memo.contains("URL: https://github.com/kkyosuke/usagi/pull/99"));
        assert!(memo.contains("Author: @alice"));
        assert!(memo.contains("Branch: feat/x -> main"));
        assert!(memo.ends_with('…'));

        let minimal_issue = GitHubSourceMetadata {
            kind: GitHubSourceKind::Issue,
            number: 5,
            title: "Short bug".to_owned(),
            url: String::new(),
            body: "   ".to_owned(),
            author: None,
            head_ref: None,
            base_ref: None,
        };
        assert_eq!(build_initial_memo(&minimal_issue), "# Issue #5: Short bug");
    }
}
