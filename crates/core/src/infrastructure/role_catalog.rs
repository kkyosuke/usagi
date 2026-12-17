//! Versioned global/workspace role-catalog reader.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::persistence::json_file::write_text_atomic;

use crate::domain::role::{
    DelegationPolicy, EffectiveRoleCatalog, MAX_ROLE_INSTRUCTIONS_BYTES, RoleDefaults,
    RoleDefinition, RoleId, RoleScope,
};

const CATALOG_VERSION: u16 = 1;
const MAX_CATALOG_BYTES: u64 = 1024 * 1024;
// Role IDs are at most 64 bytes. Keep the generated list near 1 KiB even
// when both catalog layers add thousands of roles.
const MAX_INLINE_CHILD_ROLES: usize = 16;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleCatalogFile {
    version: u16,
    #[serde(default)]
    defaults: RoleDefaults,
    #[serde(default)]
    roles: BTreeMap<RoleId, RoleDefinition>,
}

#[derive(Debug)]
pub enum RoleCatalogError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    TooLarge(PathBuf),
    Malformed {
        path: PathBuf,
        source: toml::de::Error,
    },
    UnsupportedVersion {
        path: PathBuf,
        version: u16,
    },
    EmptyScopes {
        path: PathBuf,
        role: RoleId,
    },
    InvalidInstructions {
        path: PathBuf,
        role: RoleId,
    },
    InvalidDefault {
        scope: RoleScope,
        role: RoleId,
    },
}

impl fmt::Display for RoleCatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(formatter, "could not read {}: {source}", path.display())
            }
            Self::TooLarge(path) => {
                write!(formatter, "role catalog {} exceeds 1 MiB", path.display())
            }
            Self::Malformed { path, source } => write!(
                formatter,
                "invalid role catalog {}: {source}",
                path.display()
            ),
            Self::UnsupportedVersion { path, version } => write!(
                formatter,
                "unsupported role catalog version {version} in {}",
                path.display()
            ),
            Self::EmptyScopes { path, role } => write!(
                formatter,
                "role \"{role}\" has no scopes in {}",
                path.display()
            ),
            Self::InvalidInstructions { path, role } => write!(
                formatter,
                "role \"{role}\" instructions are invalid in {}",
                path.display()
            ),
            Self::InvalidDefault { scope, role } => write!(
                formatter,
                "default role \"{role}\" is not valid for {scope:?} scope"
            ),
        }
    }
}

impl std::error::Error for RoleCatalogError {}

impl RoleCatalogError {
    /// Formats a diagnostic summary safe for persistent error logs.
    ///
    /// Never includes raw `roles.toml` source lines or `toml::de::Error`
    /// snippets so role `instructions` cannot leak into log files.
    #[must_use]
    pub fn safe_log_summary(&self) -> String {
        match self {
            Self::Io { path, source } => {
                format!("could not read {}: {}", path.display(), source.kind())
            }
            Self::TooLarge(path) => {
                format!("role catalog {} exceeds 1 MiB", path.display())
            }
            Self::Malformed { path, .. } => {
                format!("malformed role catalog {}", path.display())
            }
            Self::UnsupportedVersion { path, version } => {
                format!(
                    "unsupported role catalog version {version} in {}",
                    path.display()
                )
            }
            Self::EmptyScopes { path, role } => {
                format!("role \"{role}\" has no scopes in {}", path.display())
            }
            Self::InvalidInstructions { path, role } => {
                format!(
                    "role \"{role}\" instructions are invalid in {}",
                    path.display()
                )
            }
            Self::InvalidDefault { scope, role } => {
                format!("default role \"{role}\" is not valid for {scope:?} scope")
            }
        }
    }
}

/// Reads, validates, and deterministically merges the global and workspace catalogs.
///
/// # Errors
///
/// Returns [`RoleCatalogError`] when either catalog cannot be read, exceeds
/// the size limit, has an unsupported or malformed schema, or fails semantic
/// role/default validation.
pub fn load_effective(
    data_home: &Path,
    workspace_root: &Path,
) -> Result<EffectiveRoleCatalog, RoleCatalogError> {
    let global = read_optional(&data_home.join("roles.toml"))?;
    let workspace = read_optional(&workspace_root.join(".usagi").join("roles.toml"))?;
    merge_catalogs(global, workspace)
}

fn merge_catalogs(
    global: Option<RoleCatalogFile>,
    workspace: Option<RoleCatalogFile>,
) -> Result<EffectiveRoleCatalog, RoleCatalogError> {
    let effective = catalog_with_layers([global, workspace].into_iter().flatten());
    validate_default(&effective, RoleScope::Root)?;
    validate_default(&effective, RoleScope::Session)?;
    Ok(effective)
}

/// Built-in roles available without any workspace or global configuration.
#[must_use]
pub fn builtin_catalog() -> EffectiveRoleCatalog {
    catalog_with_layers([])
}

fn catalog_with_layers(layers: impl IntoIterator<Item = RoleCatalogFile>) -> EffectiveRoleCatalog {
    let mut effective = builtin_definitions();
    let mut builtins = effective.roles.keys().cloned().collect::<BTreeSet<_>>();
    for layer in layers {
        if layer.defaults.root.is_some() {
            effective.defaults.root = layer.defaults.root;
        }
        if layer.defaults.session.is_some() {
            effective.defaults.session = layer.defaults.session;
        }
        for (id, role) in layer.roles {
            builtins.remove(&id);
            effective.roles.insert(id, role);
        }
    }
    apply_builtin_routes(&mut effective, &builtins);
    effective
}

fn builtin_definitions() -> EffectiveRoleCatalog {
    EffectiveRoleCatalog {
        configured: true,
        defaults: RoleDefaults {
            root: Some(role_id("director")),
            session: None,
        },
        roles: BTreeMap::from([
            built_in_role(
                "director",
                "依頼に応じたチーム編成と成果の確認",
                RoleScope::Root,
                concat!(
                    "利用者の明示指示を優先し、目的・制約・リスクに応じて必要最小限の体制を選ぶ。",
                    "手元で答えられる質問には直接回答する。以下の担当例は委譲が許可された範囲で使う。小さな単発作業は Worker に直接委譲する。\n",
                    "独立した作業は並列に進める。複数人の調整や成果の統合が必要なら、目的ごとに Manager を立てる。",
                    "必要に応じて計画は Planner、実装は Implementer、検証は Tester に直接依頼できる。",
                    "受入条件を伝え、追加指示は既存の担当に送る。報告に応じて分担と計画を見直す。\n",
                    "認証などリスクの高い変更では独立レビューを検討する。Reviewer には完全な base_sha と head_sha を渡し、",
                    "修正後は再テストと再レビューを依頼する。最新の両 SHA に対する approved だけを承認とする。",
                    "失敗・未報告を成功扱いにしない。成果・検証結果・未解決事項を確認し、目的ごとに利用者へ返す。",
                ),
                &[
                    "manager",
                    "worker",
                    "reviewer",
                    "planner",
                    "implementer",
                    "tester",
                ],
                3,
            ),
            built_in_role(
                "manager",
                "作業の分担・統合と検証",
                RoleScope::Session,
                concat!(
                    "利用者の明示指示を優先し、目的とリスクに合わせて担当と進め方を選ぶ。単独で完結する作業は分割しない。",
                    "必要に応じて計画・実装・検証を任せ、担当範囲と完了条件を伝える。",
                    "独立した作業は並列で進め、変更箇所が重なる作業や依存する作業は順に進める。",
                    "追加指示は既存の担当へ送り、結果に応じて計画を見直す。\n",
                    "各成果を検証し、変更を自分の作業ブランチに統合してテストする。",
                    "Reviewer に委譲できる場合はリスクに応じて独立レビューを依頼し、基点の base_sha と統合後の head_sha を完全な SHA で渡す。",
                    "指摘は担当へ差し戻し、修正後は再統合・再テスト・再レビューを行う。最新の両 SHA に対する approved だけを承認とする。\n",
                    "失敗・未報告を成功扱いにしない。成果・検証結果・未解決事項を直近の依頼元へ報告する。依頼元がない場合は利用者へ報告する。",
                ),
                &["worker", "reviewer", "planner", "implementer", "tester"],
                3,
            ),
            built_in_role(
                "worker",
                "担当作業の実行と検証",
                RoleScope::Session,
                "担当範囲で作業し、完了条件を検証する。成果・変更したコミットの完全な SHA・検証結果・未解決事項を直近の依頼元へ報告する。",
                &[],
                3,
            ),
            built_in_role(
                "reviewer",
                "変更の独立レビュー",
                RoleScope::Session,
                concat!(
                    "コードを変更せず、指定の base_sha と head_sha を確認して両者の差分全体を正しさ・回帰・テスト・規約の観点で検証する。",
                    "両 SHA と判定（approved または changes_requested）・根拠・指摘を直近の依頼元へ報告する。",
                    "指定の差分を確認できない場合は承認せず、失敗を報告する。",
                ),
                &[],
                3,
            ),
            built_in_role(
                "planner",
                "計画と受入条件の定義",
                RoleScope::Session,
                "要求から計画と受入条件を定める。実装まで依頼され、委譲が許可されていれば必要に応じて Implementer に任せる。結果を確認して直近の依頼元へ報告する。",
                &["implementer"],
                3,
            ),
            built_in_role(
                "implementer",
                "計画の実装",
                RoleScope::Session,
                "担当範囲を実装して検証する。委譲が許可されていれば必要に応じて Tester に検証を依頼する。成果・検証結果・未解決事項を直近の依頼元へ報告する。",
                &["tester"],
                3,
            ),
            built_in_role(
                "tester",
                "受入条件の検証",
                RoleScope::Session,
                "対象の成果物を受入条件に照らして検証し、対象・結果・未確認事項を直近の依頼元へ報告する。",
                &[],
                3,
            ),
        ]),
    }
}

fn apply_builtin_routes(team: &mut EffectiveRoleCatalog, builtins: &BTreeSet<RoleId>) {
    use std::fmt::Write as _;

    // Only the built-in Director discovers new session roles. Other built-ins
    // retain their own routes except for roles narrowed to root by an override.
    let session_roles = team
        .roles
        .iter()
        .filter(|(_, role)| role.scopes.contains(&RoleScope::Session))
        .map(|(id, _)| id.clone())
        .collect::<BTreeSet<_>>();
    for (id, role) in &mut team.roles {
        if !builtins.contains(id) {
            continue;
        }
        let policy = role
            .delegation
            .as_mut()
            .expect("built-in delegation policy");
        if !policy.enabled {
            continue;
        }
        if id.as_str() == "director" {
            policy.child_roles.clone_from(&session_roles);
        } else {
            policy.child_roles.retain(|id| session_roles.contains(id));
        }
        if policy.child_roles.is_empty() {
            role.instructions.push_str("\n現在、新規に委譲できる role はない。必要な作業を委譲できない場合は依頼元に報告する。");
            continue;
        }
        let children = if policy.child_roles.len() > MAX_INLINE_CHILD_ROLES {
            "tools/list の role 候補から選ぶ".to_owned()
        } else {
            policy
                .child_roles
                .iter()
                .map(RoleId::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        write!(
            role.instructions,
            "\n新規委譲で担当を指定する場合は許可された role を明示する。委譲先は {children}。直下の同時実行上限は {} 件、Director を 0 として深さ {} まで。上限に達した場合は無理に分割しない。",
            policy.max_concurrency, policy.max_depth
        )
        .expect("writing to a String cannot fail");
    }
}

fn built_in_role(
    id: &str,
    summary: &str,
    scope: RoleScope,
    instructions: &str,
    children: &[&str],
    max_depth: usize,
) -> (RoleId, RoleDefinition) {
    (
        role_id(id),
        RoleDefinition {
            effort: crate::domain::role::RoleEffort::default(),
            summary: summary.to_owned(),
            scopes: BTreeSet::from([scope]),
            instructions: instructions.to_owned(),
            delegation: Some(DelegationPolicy {
                enabled: !children.is_empty(),
                reuse_unassigned: id == "director",
                child_roles: children.iter().map(|child| role_id(child)).collect(),
                max_depth,
                max_concurrency: 4,
            }),
        },
    )
}

fn role_id(value: &str) -> RoleId {
    RoleId::new(value).expect("built-in role IDs are valid")
}

fn read_bounded_source(path: &Path) -> Result<Option<String>, RoleCatalogError> {
    use std::io::Read as _;
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(RoleCatalogError::Io {
                path: path.to_owned(),
                source,
            });
        }
    };
    let mut bytes = Vec::new();
    file.take(MAX_CATALOG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| RoleCatalogError::Io {
            path: path.to_owned(),
            source,
        })?;
    if bytes.len() as u64 > MAX_CATALOG_BYTES {
        return Err(RoleCatalogError::TooLarge(path.to_owned()));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| RoleCatalogError::Io {
            path: path.to_owned(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, error),
        })
}

fn read_optional(path: &Path) -> Result<Option<RoleCatalogFile>, RoleCatalogError> {
    let Some(source) = read_bounded_source(path)? else {
        return Ok(None);
    };
    parse_source(path, &source).map(Some)
}

fn parse_source(path: &Path, source: &str) -> Result<RoleCatalogFile, RoleCatalogError> {
    let catalog: RoleCatalogFile =
        toml::from_str(source).map_err(|source| RoleCatalogError::Malformed {
            path: path.to_owned(),
            source,
        })?;
    if catalog.version != CATALOG_VERSION {
        return Err(RoleCatalogError::UnsupportedVersion {
            path: path.to_owned(),
            version: catalog.version,
        });
    }
    for (role, definition) in &catalog.roles {
        if definition.scopes.is_empty() {
            return Err(RoleCatalogError::EmptyScopes {
                path: path.to_owned(),
                role: role.clone(),
            });
        }
        if definition.instructions.len() > MAX_ROLE_INSTRUCTIONS_BYTES
            || definition.instructions.contains('\0')
        {
            return Err(RoleCatalogError::InvalidInstructions {
                path: path.to_owned(),
                role: role.clone(),
            });
        }
    }
    Ok(catalog)
}

/// Read one catalog layer as exact editable TOML. A missing file starts with a
/// valid versioned document; existing comments, ordering, and whitespace are
/// returned unchanged.
///
/// # Errors
///
/// Returns a catalog IO, size, schema, or semantic validation error.
pub fn read_source(path: &Path) -> Result<String, RoleCatalogError> {
    let Some(source) = read_bounded_source(path)? else {
        return Ok("version = 1\n".to_owned());
    };
    parse_source(path, &source)?;
    Ok(source)
}

/// Validate and atomically replace one catalog layer without reserializing it.
/// This preserves every comment and formatting choice in the supplied document.
///
/// # Errors
///
/// Returns a validation or atomic persistence error without replacing the target.
pub fn write_source(path: &Path, source: &str) -> Result<(), RoleCatalogError> {
    if source.len() as u64 > MAX_CATALOG_BYTES {
        return Err(RoleCatalogError::TooLarge(path.to_owned()));
    }
    parse_source(path, source)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| RoleCatalogError::Io {
        path: parent.to_owned(),
        source,
    })?;
    write_text_atomic(path, source).map_err(|error| RoleCatalogError::Io {
        path: path.to_owned(),
        source: std::io::Error::other(error.to_string()),
    })
}

/// Which versioned catalog layer the editor owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogLayer {
    Global,
    Workspace,
}

fn layer_path(data_home: &Path, workspace_root: &Path, layer: CatalogLayer) -> PathBuf {
    match layer {
        CatalogLayer::Global => data_home.join("roles.toml"),
        CatalogLayer::Workspace => workspace_root.join(".usagi").join("roles.toml"),
    }
}

/// Read one editable layer verbatim.
///
/// # Errors
///
/// Returns an IO or catalog validation error for the selected layer.
pub fn read_layer_source(
    data_home: &Path,
    workspace_root: &Path,
    layer: CatalogLayer,
) -> Result<String, RoleCatalogError> {
    read_source(&layer_path(data_home, workspace_root, layer))
}

/// Validate the replacement in the effective two-layer context, then atomically
/// write only the selected layer. No serialization occurs, so unrelated TOML is
/// lossless.
///
/// # Errors
///
/// Returns an effective-catalog validation or atomic persistence error.
pub fn write_layer_source(
    data_home: &Path,
    workspace_root: &Path,
    layer: CatalogLayer,
    source: &str,
) -> Result<(), RoleCatalogError> {
    let target = layer_path(data_home, workspace_root, layer);
    let replacement = parse_source(&target, source)?;
    let global_path = layer_path(data_home, workspace_root, CatalogLayer::Global);
    let workspace_path = layer_path(data_home, workspace_root, CatalogLayer::Workspace);
    let global = if layer == CatalogLayer::Global {
        Some(replacement.clone())
    } else {
        read_optional(&global_path)?
    };
    let workspace = if layer == CatalogLayer::Workspace {
        Some(replacement)
    } else {
        read_optional(&workspace_path)?
    };
    merge_catalogs(global, workspace)?;
    write_source(&target, source)
}

fn validate_default(
    catalog: &EffectiveRoleCatalog,
    scope: RoleScope,
) -> Result<(), RoleCatalogError> {
    let Some(role) = catalog.default_for(scope) else {
        return Ok(());
    };
    if catalog
        .roles
        .get(role)
        .is_some_and(|definition| definition.scopes.contains(&scope))
    {
        Ok(())
    } else {
        Err(RoleCatalogError::InvalidDefault {
            scope,
            role: role.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::role::SessionRoleTarget;
    use std::fs;
    use tempfile::tempdir;

    fn write(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    #[test]
    fn layer_editor_preserves_source_and_rejects_invalid_replacements_atomically() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        let workspace = root.path().join("workspace");
        let source = "# keep me\nversion = 1\n\n[roles.coder]\nsummary = \"Code\"\nscopes = [\"session\"]\ninstructions = \"ship\"\n";
        write_layer_source(&home, &workspace, CatalogLayer::Workspace, source).unwrap();
        assert_eq!(
            read_layer_source(&home, &workspace, CatalogLayer::Workspace).unwrap(),
            source
        );

        let error =
            write_layer_source(&home, &workspace, CatalogLayer::Workspace, "version = 99\n")
                .unwrap_err();
        assert!(matches!(error, RoleCatalogError::UnsupportedVersion { .. }));
        assert_eq!(
            fs::read_to_string(workspace.join(".usagi/roles.toml")).unwrap(),
            source
        );
    }

    #[test]
    fn workspace_editor_validates_defaults_against_the_effective_global_layer() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        let workspace = root.path().join("workspace");
        write(
            &home.join("roles.toml"),
            "version = 1\n[roles.coder]\nsummary = \"Code\"\nscopes = [\"session\"]\ninstructions = \"ship\"\n",
        );
        write_layer_source(
            &home,
            &workspace,
            CatalogLayer::Workspace,
            "version = 1\n[defaults]\nsession = \"coder\"\n",
        )
        .unwrap();
        assert_eq!(
            load_effective(&home, &workspace)
                .unwrap()
                .defaults
                .session
                .unwrap()
                .as_str(),
            "coder"
        );
    }

    #[test]
    fn source_editor_reports_missing_large_and_io_boundaries() {
        let root = tempdir().unwrap();
        let missing = root.path().join("missing/roles.toml");
        assert_eq!(read_source(&missing).unwrap(), "version = 1\n");

        let large = root.path().join("large.toml");
        let file = fs::File::create(&large).unwrap();
        file.set_len(MAX_CATALOG_BYTES + 1).unwrap();
        assert!(matches!(
            read_source(&large),
            Err(RoleCatalogError::TooLarge(_))
        ));
        assert!(matches!(
            write_source(
                &large,
                &"x".repeat(usize::try_from(MAX_CATALOG_BYTES).unwrap() + 1),
            ),
            Err(RoleCatalogError::TooLarge(_))
        ));

        let directory = root.path().join("directory");
        fs::create_dir(&directory).unwrap();
        assert!(matches!(
            read_source(&directory),
            Err(RoleCatalogError::Io { .. })
        ));

        let blocked_parent = root.path().join("blocked");
        fs::write(&blocked_parent, "file").unwrap();
        assert!(matches!(
            write_source(&blocked_parent.join("roles.toml"), "version = 1\n"),
            Err(RoleCatalogError::Io { .. })
        ));

        let directory_target = root.path().join("target");
        fs::create_dir(&directory_target).unwrap();
        assert!(matches!(
            write_source(&directory_target, "version = 1\n"),
            Err(RoleCatalogError::Io { .. })
        ));

        assert!(matches!(
            write_source(Path::new(""), "version = 1\n"),
            Err(RoleCatalogError::Io { .. })
        ));
    }

    #[test]
    fn global_editor_validates_with_workspace_overrides_and_preserves_them() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        let workspace = root.path().join("workspace");
        write(
            &workspace.join(".usagi/roles.toml"),
            "version = 1\n[defaults]\nroot = \"lead\"\n[roles.lead]\nsummary = \"Lead\"\nscopes = [\"root\"]\ninstructions = \"lead\"\n[roles.review]\nsummary = \"Review\"\nscopes = [\"session\"]\ninstructions = \"review\"\n",
        );
        write_layer_source(
            &home,
            &workspace,
            CatalogLayer::Global,
            "version = 1\n[defaults]\nroot = \"director\"\nsession = \"coder\"\n[roles.director]\nsummary = \"Director\"\nscopes = [\"root\"]\ninstructions = \"direct\"\n[roles.coder]\nsummary = \"Code\"\nscopes = [\"session\"]\ninstructions = \"code\"\n",
        )
        .unwrap();

        let catalog = load_effective(&home, &workspace).unwrap();
        assert_eq!(catalog.defaults.root.unwrap().as_str(), "lead");
        assert_eq!(catalog.defaults.session.unwrap().as_str(), "coder");
        assert!(catalog.roles.contains_key(&RoleId::new("review").unwrap()));
    }

    #[test]
    fn global_editor_accepts_a_missing_workspace_layer() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        let workspace = root.path().join("workspace");
        let source = "version = 1\n[roles.coder]\nsummary = \"Code\"\nscopes = [\"session\"]\ninstructions = \"code\"\n";

        write_layer_source(&home, &workspace, CatalogLayer::Global, source).unwrap();

        assert_eq!(
            read_layer_source(&home, &workspace, CatalogLayer::Global).unwrap(),
            source
        );
    }

    #[test]
    fn director_is_ready_without_configuration_and_manual_sessions_are_unassigned() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        let workspace = root.path().join("workspace");
        let catalog = load_effective(&home, &workspace).unwrap();
        assert_eq!(catalog, builtin_catalog());
        assert!(catalog.configured);
        assert_eq!(
            catalog.resolve(None, RoleScope::Root).unwrap(),
            Some(role_id("director"))
        );
        assert_eq!(
            catalog
                .resolve_session(None, SessionRoleTarget::Manual)
                .unwrap(),
            None
        );
        assert_eq!(
            catalog
                .resolve_session(None, SessionRoleTarget::Delegated)
                .unwrap(),
            Some(role_id("worker"))
        );

        // Older installations may still carry a saved selection. Role policy
        // is determined by the built-ins and roles.toml alone.
        write(
            &home.join("settings.json"),
            r#"{"team_template":"pipeline"}"#,
        );
        write(
            &workspace.join(".usagi/settings.json"),
            r#"{"team_template":"none"}"#,
        );
        assert_eq!(load_effective(&home, &workspace).unwrap(), catalog);
    }

    #[test]
    fn only_the_builtin_director_may_reuse_an_owned_unassigned_session() {
        use crate::domain::role::SessionRoleTarget;

        let catalog = builtin_catalog();
        let legacy = SessionRoleTarget::Existing(None);
        let director = catalog.roles[&role_id("director")]
            .delegation
            .as_ref()
            .unwrap();
        let manager = catalog.roles[&role_id("manager")]
            .delegation
            .as_ref()
            .unwrap();
        let worker = role_id("worker");
        assert!(director.allows_child(legacy, None));
        assert!(!director.allows_child(SessionRoleTarget::Delegated, None));
        assert!(!manager.allows_child(legacy, None));
        assert!(director.allows_child(SessionRoleTarget::Delegated, Some(&worker)));

        // Replacing the built-in policy must not inherit its legacy exception.
        let custom: DelegationPolicy =
            toml::from_str("enabled = true\nchild_roles = [\"worker\"]\n").unwrap();
        assert!(custom.allows_child(SessionRoleTarget::Delegated, Some(&worker)));
        assert!(!custom.allows_child(legacy, None));
        assert!(!custom.allows_child(SessionRoleTarget::Delegated, Some(&role_id("manager"))));
        assert!(toml::from_str::<DelegationPolicy>("reuse_unassigned = true").is_err());
    }

    #[test]
    fn builtins_keep_saved_roles_resolvable_and_allow_direct_or_nested_work() {
        let catalog = builtin_catalog();
        let session_roles = [
            "manager",
            "worker",
            "reviewer",
            "planner",
            "implementer",
            "tester",
        ];
        assert_eq!(catalog.roles.len(), session_roles.len() + 1);
        for (id, children) in [
            ("director", session_roles.as_slice()),
            ("manager", &session_roles[1..]),
            ("planner", &["implementer"][..]),
            ("implementer", &["tester"][..]),
            ("worker", &[][..]),
            ("reviewer", &[][..]),
            ("tester", &[][..]),
        ] {
            let id = role_id(id);
            let role = &catalog.roles[&id];
            let policy = role.delegation.as_ref().unwrap();
            assert_eq!(
                policy.child_roles,
                children.iter().map(|id| role_id(id)).collect()
            );
            assert_eq!(policy.enabled, !children.is_empty());
            assert_eq!(policy.max_depth, 3);
            assert_eq!(policy.max_concurrency, 4);
            assert_eq!(
                role.instructions.contains("直下の同時実行上限は 4 件"),
                policy.enabled
            );
            assert_eq!(
                role.instructions
                    .contains("Director を 0 として深さ 3 まで"),
                policy.enabled
            );
            if id.as_str() != "director" {
                assert_eq!(
                    catalog
                        .resolve_session(None, SessionRoleTarget::Existing(Some(&id)))
                        .unwrap(),
                    Some(id)
                );
                assert!(role.instructions.contains("直近の依頼元へ報告"));
            }
        }
    }

    #[test]
    fn coordination_uses_the_request_and_results_to_choose_roles_and_review() {
        let catalog = builtin_catalog();
        for id in ["director", "manager"] {
            let instructions = &catalog.roles[&role_id(id)].instructions;
            assert!(instructions.contains("利用者の明示指示を優先"));
            assert!(instructions.contains("計画を見直す"));
            assert!(instructions.contains("独立レビュー"));
            assert!(instructions.contains("最新の両 SHA に対する approved"));
            assert!(instructions.contains("失敗・未報告を成功扱いにしない"));
        }
        let director = &catalog.roles[&role_id("director")].instructions;
        assert!(director.contains("質問には直接回答"));
        assert!(director.contains("Worker に直接委譲"));
        assert!(director.contains("目的ごとに Manager"));
        let manager = &catalog.roles[&role_id("manager")].instructions;
        assert!(manager.contains("単独で完結する作業は分割しない"));
        assert!(manager.contains("自分の作業ブランチに統合してテスト"));
        let reviewer = &catalog.roles[&role_id("reviewer")].instructions;
        assert!(reviewer.contains("コードを変更せず"));
        assert!(reviewer.contains("base_sha と head_sha"));
        assert!(reviewer.contains("approved または changes_requested"));
    }

    #[test]
    fn explicit_default_can_select_a_builtin_session_role_without_redefining_it() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        write_layer_source(
            &home,
            root.path(),
            CatalogLayer::Workspace,
            "version = 1\n[defaults]\nsession = \"planner\"\n",
        )
        .unwrap();
        let catalog = load_effective(&home, root.path()).unwrap();
        for target in [SessionRoleTarget::Manual, SessionRoleTarget::Delegated] {
            assert_eq!(
                catalog.resolve_session(None, target).unwrap(),
                Some(role_id("planner"))
            );
        }
        assert_eq!(
            catalog.resolve(None, RoleScope::Root).unwrap(),
            Some(role_id("director"))
        );
    }

    #[test]
    fn workspace_replaces_whole_definition_and_only_present_defaults() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        let workspace = root.path().join("workspace");
        write(
            &home.join("roles.toml"),
            r#"version = 1
[defaults]
root = "director"
session = "coder"
[roles.director]
summary = "global director"
scopes = ["root"]
instructions = "direct"
[roles.coder]
summary = "global coder"
scopes = ["session"]
instructions = "code"
"#,
        );
        write(
            &workspace.join(".usagi/roles.toml"),
            r#"version = 1
[defaults]
root = "workspace-director"
session = "reviewer"
[roles.workspace-director]
summary = "workspace director"
scopes = ["root"]
instructions = "direct workspace"
[roles.coder]
summary = "workspace coder"
scopes = ["session"]
instructions = "workspace code"
[roles.reviewer]
summary = "review"
scopes = ["session"]
instructions = "review"
"#,
        );
        let catalog = load_effective(&home, &workspace).unwrap();
        assert_eq!(
            catalog.defaults.root.unwrap().as_str(),
            "workspace-director"
        );
        assert_eq!(catalog.defaults.session.unwrap().as_str(), "reviewer");
        assert_eq!(
            catalog.roles[&RoleId::new("coder").unwrap()].summary,
            "workspace coder"
        );
    }

    #[test]
    fn malformed_future_and_invalid_policy_fail_closed() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        write(&home.join("roles.toml"), "version = 2\n");
        assert!(matches!(
            load_effective(&home, root.path()),
            Err(RoleCatalogError::UnsupportedVersion { .. })
        ));
        write(&home.join("roles.toml"), "version = [\n");
        assert!(matches!(
            load_effective(&home, root.path()),
            Err(RoleCatalogError::Malformed { .. })
        ));
        write(
            &home.join("roles.toml"),
            "version = 1\n[defaults]\nsession = \"missing\"\n",
        );
        assert!(matches!(
            load_effective(&home, root.path()),
            Err(RoleCatalogError::InvalidDefault { .. })
        ));
        write(
            &home.join("roles.toml"),
            "version = 1\n[roles.coder]\nsummary = \"x\"\nscopes = []\ninstructions = \"x\"\n",
        );
        assert!(matches!(
            load_effective(&home, root.path()),
            Err(RoleCatalogError::EmptyScopes { .. })
        ));
        let nul = "version = 1\n[roles.coder]\nsummary = \"x\"\nscopes = [\"session\"]\ninstructions = \"x\\u0000y\"\n";
        write(&home.join("roles.toml"), nul);
        assert!(matches!(
            load_effective(&home, root.path()),
            Err(RoleCatalogError::InvalidInstructions { .. })
        ));

        let oversized = format!(
            "version = 1\n[roles.coder]\nsummary = \"x\"\nscopes = [\"session\"]\ninstructions = \"{}\"\n",
            "x".repeat(MAX_ROLE_INSTRUCTIONS_BYTES + 1)
        );
        write(&home.join("roles.toml"), &oversized);
        assert!(matches!(
            load_effective(&home, root.path()),
            Err(RoleCatalogError::InvalidInstructions { .. })
        ));

        write(
            &home.join("roles.toml"),
            "version = 1\n[roles.coder]\nsummary = \"x\"\nscopes = [\"session\"]\ninstructions = \"x\"\nextra = true\n",
        );
        assert!(matches!(
            load_effective(&home, root.path()),
            Err(RoleCatalogError::Malformed { .. })
        ));
    }

    #[test]
    fn catalog_size_and_io_failures_are_distinct() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let large = fs::File::create(home.join("roles.toml")).unwrap();
        large.set_len(MAX_CATALOG_BYTES + 1).unwrap();
        assert!(matches!(
            load_effective(&home, root.path()),
            Err(RoleCatalogError::TooLarge(_))
        ));

        fs::remove_file(home.join("roles.toml")).unwrap();
        fs::write(home.join("roles.toml"), [0xff]).unwrap();
        assert!(matches!(
            load_effective(&home, root.path()),
            Err(RoleCatalogError::Io { .. })
        ));
        fs::remove_file(home.join("roles.toml")).unwrap();
        fs::create_dir(home.join("roles.toml")).unwrap();
        assert!(matches!(
            load_effective(&home, root.path()),
            Err(RoleCatalogError::Io { .. })
        ));

        let blocked_home = root.path().join("not-a-directory");
        fs::write(&blocked_home, "file").unwrap();
        assert!(matches!(
            load_effective(&blocked_home, root.path()),
            Err(RoleCatalogError::Io { .. })
        ));
    }

    #[test]
    fn catalog_errors_have_safe_diagnostic_categories() {
        let path = PathBuf::from("roles.toml");
        let role = RoleId::new("coder").unwrap();
        let malformed = toml::from_str::<RoleCatalogFile>("version = [").unwrap_err();
        let errors = [
            RoleCatalogError::Io {
                path: path.clone(),
                source: std::io::Error::other("denied"),
            },
            RoleCatalogError::TooLarge(path.clone()),
            RoleCatalogError::Malformed {
                path: path.clone(),
                source: malformed,
            },
            RoleCatalogError::UnsupportedVersion {
                path: path.clone(),
                version: 2,
            },
            RoleCatalogError::EmptyScopes {
                path: path.clone(),
                role: role.clone(),
            },
            RoleCatalogError::InvalidInstructions {
                path,
                role: role.clone(),
            },
            RoleCatalogError::InvalidDefault {
                scope: RoleScope::Session,
                role,
            },
        ];
        for error in errors {
            assert_ne!(error.to_string(), "");
        }
    }

    #[test]
    fn builtin_hints_use_only_current_session_routes_and_never_copy_custom_instructions() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        write(
            &home.join("roles.toml"),
            r#"version = 1
[roles.security]
summary = "CUSTOM_SUMMARY"
scopes = ["session"]
instructions = "CUSTOM_POLICY"
[roles.security.delegation]
enabled = true
child_roles = ["tester"]
"#,
        );
        write(
            &root.path().join(".usagi/roles.toml"),
            r#"version = 1
[roles.implementer]
summary = "Root only"
scopes = ["root"]
instructions = "ROOT_POLICY"
"#,
        );
        let catalog = load_effective(&home, root.path()).unwrap();
        let director = &catalog.roles[&role_id("director")].instructions;
        assert!(
            director.contains("委譲先は manager, planner, reviewer, security, tester, worker。")
        );
        assert!(!director.contains("CUSTOM_"));
        let manager = &catalog.roles[&role_id("manager")];
        assert!(
            manager
                .instructions
                .contains("委譲先は planner, reviewer, tester, worker。")
        );
        let planner = &catalog.roles[&role_id("planner")];
        assert!(
            planner
                .instructions
                .contains("新規に委譲できる role はない")
        );
        for role in [manager, planner] {
            let children = &role.delegation.as_ref().unwrap().child_roles;
            assert!(!children.contains(&role_id("implementer")));
            assert!(!children.contains(&role_id("security")));
        }
        assert_eq!(
            catalog.roles[&role_id("security")].instructions,
            "CUSTOM_POLICY"
        );
    }

    #[test]
    fn large_role_sets_keep_all_routes_without_unbounded_prompt_growth() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        let mut source = String::from("version = 1\n");
        for index in 0..MAX_INLINE_CHILD_ROLES {
            use std::fmt::Write as _;
            writeln!(
                source,
                "[roles.extra-{index}]\nsummary = 'role'\nscopes = ['session']\ninstructions = 'extra'"
            ).unwrap();
        }
        write(&home.join("roles.toml"), &source);
        let catalog = load_effective(&home, root.path()).unwrap();
        let director = &catalog.roles[&role_id("director")];
        assert!(director.instructions.contains("tools/list"));
        assert!(!director.instructions.contains("extra-"));
        assert!(director.instructions.len() <= MAX_ROLE_INSTRUCTIONS_BYTES);
        assert_eq!(
            director.delegation.as_ref().unwrap().child_roles.len(),
            catalog.roles.len() - 1
        );
    }

    #[test]
    fn only_the_builtin_director_automatically_includes_custom_session_roles() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        let director_children = || {
            let catalog = load_effective(&home, root.path()).unwrap();
            catalog.roles[&role_id("director")]
                .delegation
                .as_ref()
                .unwrap()
                .child_roles
                .iter()
                .map(|id| id.as_str().to_owned())
                .collect::<Vec<_>>()
        };

        // Global/workspace custom session roles, with demoted overridden to root-only.
        write(
            &home.join("roles.toml"),
            concat!(
                "version = 1\n",
                "[roles.global-qa]\nsummary = \"Global QA\"\nscopes = [\"session\"]\ninstructions = \"x\"\n",
                "[roles.demoted]\nsummary = \"Demoted\"\nscopes = [\"session\"]\ninstructions = \"x\"\n",
            ),
        );
        write(
            &root.path().join(".usagi/roles.toml"),
            concat!(
                "version = 1\n",
                "[roles.qa-lead]\nsummary = \"QA\"\nscopes = [\"session\"]\ninstructions = \"x\"\n",
                "[roles.chief]\nsummary = \"Root only\"\nscopes = [\"root\"]\ninstructions = \"x\"\n",
                "[roles.demoted]\nsummary = \"Now root only\"\nscopes = [\"root\"]\ninstructions = \"x\"\n",
            ),
        );
        assert_eq!(
            director_children(),
            vec![
                "global-qa",
                "implementer",
                "manager",
                "planner",
                "qa-lead",
                "reviewer",
                "tester",
                "worker"
            ]
        );
        let catalog = load_effective(&home, root.path()).unwrap();
        assert_eq!(
            catalog.roles[&role_id("manager")],
            builtin_catalog().roles[&role_id("manager")]
        );

        // Explicit director policy is authoritative at either custom layer.
        write(
            &root.path().join(".usagi/roles.toml"),
            concat!(
                "version = 1\n",
                "[roles.director]\nsummary = \"Strict\"\nscopes = [\"root\"]\ninstructions = \"x\"\n",
                "[roles.director.delegation]\nenabled = true\nchild_roles = [\"manager\"]\n",
                "[roles.qa-lead]\nsummary = \"QA\"\nscopes = [\"session\"]\ninstructions = \"x\"\n",
            ),
        );
        assert_eq!(director_children(), vec!["manager"]);
        let custom = load_effective(&home, root.path()).unwrap();
        assert_eq!(custom.roles[&role_id("director")].instructions, "x");

        fs::remove_file(root.path().join(".usagi/roles.toml")).unwrap();
        write(
            &home.join("roles.toml"),
            concat!(
                "version = 1\n",
                "[roles.director]\nsummary = \"Strict Global\"\nscopes = [\"root\"]\ninstructions = \"x\"\n",
                "[roles.director.delegation]\nenabled = true\nchild_roles = [\"worker\"]\n",
                "[roles.global-qa]\nsummary = \"Global QA\"\nscopes = [\"session\"]\ninstructions = \"x\"\n",
            ),
        );
        assert_eq!(director_children(), vec!["worker"]);
        let custom = load_effective(&home, root.path()).unwrap();
        assert_eq!(custom.roles[&role_id("director")].instructions, "x");
    }

    #[test]
    fn safe_log_summary_covers_all_variants_and_never_leaks_instructions() {
        let sentinel = "ROLE_SECRET_DO_NOT_LOG";
        let path = PathBuf::from("/tmp/roles.toml");

        let syntax_source = format!(
            "version = 1\n[roles.worker]\nsummary = \"w\"\nscopes = [\"session\"]\ninstructions = \"{sentinel}\\q\"\n"
        );
        let syntax_err = parse_source(&path, &syntax_source).unwrap_err();
        assert!(syntax_err.to_string().contains(sentinel));
        let syntax_safe = syntax_err.safe_log_summary();
        assert!(syntax_safe.contains("malformed role catalog /tmp/roles.toml"));
        assert!(!syntax_safe.contains(sentinel));

        let unknown_field_source = format!(
            "version = 1\n[roles.worker]\nsummary = \"w\"\nscopes = [\"session\"]\ninstructions = \"{sentinel}\"\nextra = \"{sentinel}\"\n"
        );
        let unknown_safe = parse_source(&path, &unknown_field_source)
            .unwrap_err()
            .safe_log_summary();
        assert!(unknown_safe.contains("malformed role catalog /tmp/roles.toml"));
        assert!(!unknown_safe.contains(sentinel));

        let other_variants = [
            (
                RoleCatalogError::Io {
                    path: path.clone(),
                    source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, sentinel),
                },
                "could not read /tmp/roles.toml",
            ),
            (RoleCatalogError::TooLarge(path.clone()), "exceeds 1 MiB"),
            (
                RoleCatalogError::UnsupportedVersion {
                    path: path.clone(),
                    version: 99,
                },
                "unsupported role catalog version 99",
            ),
            (
                RoleCatalogError::EmptyScopes {
                    path: path.clone(),
                    role: role_id("worker"),
                },
                "has no scopes",
            ),
            (
                RoleCatalogError::InvalidInstructions {
                    path,
                    role: role_id("worker"),
                },
                "instructions are invalid",
            ),
            (
                RoleCatalogError::InvalidDefault {
                    scope: RoleScope::Root,
                    role: role_id("worker"),
                },
                "not valid for Root scope",
            ),
        ];
        for (error, expected_fragment) in other_variants {
            let summary = error.safe_log_summary();
            assert!(summary.contains(expected_fragment), "{summary}");
            assert!(!summary.contains(sentinel), "{summary}");
        }
    }
}
