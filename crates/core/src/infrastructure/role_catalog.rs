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
use crate::domain::settings::TeamTemplate;
use crate::infrastructure::store::settings::WorkspaceSettingsStore;
use crate::infrastructure::store::workspace::Storage;

const CATALOG_VERSION: u16 = 1;
const MAX_CATALOG_BYTES: u64 = 1024 * 1024;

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
///
/// # Panics
///
/// Never panics in practice: the built-in hierarchical, reviewed and flat team
/// templates always define a `director` role with delegation, and the
/// custom-role merge is skipped whenever `roles.toml` overrides `director`.
pub fn load_effective(
    data_home: &Path,
    workspace_root: &Path,
) -> Result<EffectiveRoleCatalog, RoleCatalogError> {
    let global_path = data_home.join("roles.toml");
    let workspace_path = workspace_root.join(".usagi").join("roles.toml");
    let global = read_optional(&global_path)?;
    let workspace = read_optional(&workspace_path)?;
    let template = load_team_template(data_home, workspace_root);
    let mut effective = builtin_catalog(template);
    let mut director_overridden = false;
    let mut custom_role_ids = BTreeSet::new();
    effective.configured =
        template != TeamTemplate::None || global.is_some() || workspace.is_some();
    if let Some(global) = global {
        if global.defaults.root.is_some() {
            effective.defaults.root = global.defaults.root;
        }
        if global.defaults.session.is_some() {
            effective.defaults.session = global.defaults.session;
        }
        for (id, role) in global.roles {
            if id.as_str() == "director" {
                director_overridden = true;
            }
            custom_role_ids.insert(id.clone());
            effective.roles.insert(id, role);
        }
    }
    if let Some(workspace) = workspace {
        if workspace.defaults.root.is_some() {
            effective.defaults.root = workspace.defaults.root;
        }
        if workspace.defaults.session.is_some() {
            effective.defaults.session = workspace.defaults.session;
        }
        for (id, role) in workspace.roles {
            if id.as_str() == "director" {
                director_overridden = true;
            }
            custom_role_ids.insert(id.clone());
            effective.roles.insert(id, role);
        }
    }
    if matches!(
        template,
        TeamTemplate::Hierarchical | TeamTemplate::Reviewed | TeamTemplate::Flat
    ) && !director_overridden
    {
        let custom_session_roles = custom_role_ids
            .into_iter()
            .filter(|id| {
                effective
                    .roles
                    .get(id)
                    .is_some_and(|role| role.scopes.contains(&RoleScope::Session))
            })
            .collect::<Vec<_>>();
        effective
            .roles
            .get_mut(&role_id("director"))
            .and_then(|director| director.delegation.as_mut())
            .expect("templates extending custom roles define director delegation")
            .child_roles
            .extend(custom_session_roles);
    }
    validate_default(&effective, RoleScope::Root)?;
    validate_default(&effective, RoleScope::Session)?;
    Ok(effective)
}

fn runtime_mode_for_data_home(data_home: &Path) -> crate::infrastructure::paths::RuntimeMode {
    use crate::infrastructure::paths::{DEV_DIR, LOCAL_DIR, RuntimeMode, runtime_mode};

    match data_home.file_name().and_then(|name| name.to_str()) {
        Some(DEV_DIR) => RuntimeMode::Development,
        Some(LOCAL_DIR) => RuntimeMode::Local,
        Some(".usagi") => RuntimeMode::Production,
        _ => runtime_mode(),
    }
}

fn load_team_template(data_home: &Path, workspace_root: &Path) -> TeamTemplate {
    let global = match Storage::new(data_home).load_settings() {
        Ok(settings) => settings,
        Err(error) => {
            crate::infrastructure::error_log::ErrorLog::record(&format!(
                "failed to load global settings for role catalog: {error:#}"
            ));
            return TeamTemplate::None;
        }
    };
    let mode = runtime_mode_for_data_home(data_home);
    let local = match WorkspaceSettingsStore::new_for_mode(workspace_root, mode).load() {
        Ok(settings) => settings,
        Err(error) => {
            crate::infrastructure::error_log::ErrorLog::record(&format!(
                "failed to load workspace settings for role catalog: {error:#}"
            ));
            return TeamTemplate::None;
        }
    };
    global.with_local(&local).team_template
}

/// Construct one trusted built-in team catalog.
#[must_use]
pub fn builtin_catalog(template: TeamTemplate) -> EffectiveRoleCatalog {
    match template {
        TeamTemplate::None => EffectiveRoleCatalog::default(),
        TeamTemplate::Hierarchical => hierarchical_catalog(),
        TeamTemplate::Flat => flat_catalog(),
        TeamTemplate::Pipeline => pipeline_catalog(),
        TeamTemplate::Reviewed => reviewed_catalog(),
    }
}

fn hierarchical_catalog() -> EffectiveRoleCatalog {
    let mut team = catalog(
        defaults("director", "manager"),
        [
            built_in_role(
                "director",
                "全体方針と結果統合",
                RoleScope::Root,
                concat!(
                    "利用者の窓口として、目的からチームを編成し、担当者の指定を待たずに着手する。\n",
                    "独立した依頼ごとに Manager を立て、目的・制約・完了条件を伝える。",
                    "依存しない依頼は並行して進め、上限を超える分は空き次第着手する。",
                    "小さな単発作業は Worker へ直接委譲できる。\n",
                    "追加指示は既存の担当へ伝え、同じ作業を二重に委譲しない。",
                    "別 Agent によるレビューは利用者が明示した場合だけ Reviewer に依頼する。\n",
                    "各担当の報告を確認し、依頼ごとに進捗・成果・検証結果・未解決事項をまとめて利用者へ返す。",
                ),
                &["manager", "worker", "reviewer"],
                2,
            ),
            built_in_role(
                "manager",
                "タスクの分解と統合",
                RoleScope::Session,
                concat!(
                    "依頼を作業に分解し、Worker ごとに担当範囲と完了条件を伝える。\n",
                    "独立した作業が複数あるときは上限内で複数の Worker に並列で任せる。",
                    "単独で完結する作業は分割せず、変更箇所が重なる作業は順に進める。",
                    "依存する作業には検証済みの先行成果を引き継ぐ。追加指示は既存の担当へ伝える。\n",
                    "別 Agent によるレビューは利用者が明示した場合だけ Reviewer に依頼する。",
                    "各担当の報告を確認し、不足があれば差し戻す。\n",
                    "必要な成果を統合して完了条件を検証する。未報告や失敗を成功として扱わない。",
                    "結果と未解決事項を直近の依頼元へ報告する。手動起動で依頼元がない場合は利用者へ報告する。",
                ),
                &["worker", "reviewer"],
                2,
            ),
            built_in_role(
                "worker",
                "実行と検証",
                RoleScope::Session,
                "割り当てられた範囲で作業し、完了条件を検証する。成果の参照先（変更時はコミット等）・検証結果・未解決事項を直近の依頼元へ報告する。",
                &[],
                2,
            ),
            built_in_role(
                "reviewer",
                "差分と品質のレビュー",
                RoleScope::Session,
                "対象のPRや差分を正しさ・回帰・テスト・規約の観点で検証し、コードを直接変更せず指摘と判定をcallerへ報告する。",
                &[],
                2,
            ),
        ],
    );
    add_delegation_hints(&mut team);
    team
}

fn reviewed_catalog() -> EffectiveRoleCatalog {
    let mut team = catalog(
        defaults("director", "manager"),
        [
            built_in_role(
                "director",
                "依頼に応じたチーム編成とレビューの判断",
                RoleScope::Root,
                concat!(
                    "利用者の明示指示を優先する。reviewed では必要に応じて別 Agent にレビューを任せられる。",
                    "手元で答えられる質問には直接回答する。小さな単発作業は Worker に直接委譲できる。\n",
                    "難易度・リスク・作業の独立性を踏まえて Manager の要否、担当人数、専任 Reviewer の要否を判断する。",
                    "認証の変更や複数の変更を伴う依頼では、目的ごとの Manager と独立レビューを積極的に活用する。",
                    "目的・制約・完了条件を伝え、追加指示は既存の担当へ送る。\n",
                    "レビューを直接依頼するときは Reviewer に完全な base_sha と head_sha を渡す。",
                    "指摘は担当へ差し戻し、修正後は再テストと再レビューを依頼する。最新の両 SHA に対する approved だけを承認とする。",
                    "失敗・未報告を成功扱いにしない。各担当の成果・検証結果・未解決事項を確認し、目的ごとに利用者へ返す。",
                ),
                &["manager", "worker", "reviewer"],
                2,
            ),
            built_in_role(
                "manager",
                "作業の分担・統合とレビューの判断",
                RoleScope::Session,
                concat!(
                    "利用者の明示指示を優先する。reviewed では必要に応じて別 Agent にレビューを任せられる。",
                    "難易度・リスク・作業の独立性から担当人数と専任 Reviewer の要否を判断し、認証や複数箇所の変更では独立レビューを積極的に活用する。\n",
                    "作業開始時の基点を記録する。Worker ごとに担当範囲と完了条件を伝え、追加指示は既存の担当に送る。",
                    "独立した作業は並列で任せられる。変更箇所が重なる作業や依存する作業は順に進め、検証済みの成果を引き継ぐ。\n",
                    "各成果を確認し、変更を自分の作業ブランチに統合してテストする。独立レビューを行う場合は専任の Reviewer を別セッションで起動し、",
                    "基点の base_sha と統合後の head_sha を完全な SHA で渡し、変更全体のレビューを依頼する。\n",
                    "指摘は担当へ差し戻す。修正後は再統合・再テストし、SHA が変われば再レビューを依頼する。",
                    "最新の両 SHA に対する approved だけを承認とする。失敗・未報告を成功扱いにしない。\n",
                    "成果・テスト結果・未解決事項と、レビューした場合は対象の両 SHA と判定を直近の依頼元へ報告する。手動起動で依頼元がない場合は利用者へ報告する。",
                ),
                &["worker", "reviewer"],
                2,
            ),
            built_in_role(
                "worker",
                "担当作業の実行と検証",
                RoleScope::Session,
                "担当範囲で作業し、完了条件を検証する。成果・変更したコミットの完全な SHA・検証結果・未解決事項を直近の依頼元へ報告する。",
                &[],
                2,
            ),
            built_in_role(
                "reviewer",
                "対象の変更の独立レビュー",
                RoleScope::Session,
                concat!(
                    "コードを変更せず、指定の base_sha と head_sha を確認して両者の差分全体を正しさ・回帰・テスト・規約の観点で検証する。",
                    "両 SHA と判定（approved または changes_requested）・根拠・指摘を直近の依頼元へ報告する。",
                    "指定の差分を確認できない場合は承認せず、失敗を報告する。",
                ),
                &[],
                2,
            ),
        ],
    );
    add_delegation_hints(&mut team);
    team
}

fn add_delegation_hints(team: &mut EffectiveRoleCatalog) {
    use std::fmt::Write as _;

    // Derive the hints before custom layers replace whole definitions or add
    // session roles. The listed IDs cover the built-in routes only.
    for role in team.roles.values_mut() {
        if let Some(policy) = &role.delegation
            && policy.enabled
        {
            let children = policy
                .child_roles
                .iter()
                .map(RoleId::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            write!(
                role.instructions,
                "\n新規の子セッションには role を明示する。委譲できる組み込み role ID は {children}。直下の同時実行上限は {} 件。",
                policy.max_concurrency
            )
            .expect("writing to a String cannot fail");
        }
    }
}

fn flat_catalog() -> EffectiveRoleCatalog {
    catalog(
        defaults("director", "worker"),
        [
            built_in_role(
                "director",
                "全体調整と結果統合",
                RoleScope::Root,
                "独立した作業をWorkerやReviewerへ直接委譲し、結果を統合する。",
                &["worker", "reviewer"],
                1,
            ),
            built_in_role(
                "worker",
                "実行と検証",
                RoleScope::Session,
                "依頼された作業を自律的に実行し、結果と検証内容をDirectorへ報告する。",
                &[],
                1,
            ),
            built_in_role(
                "reviewer",
                "差分と品質のレビュー",
                RoleScope::Session,
                "対象のPRや差分を正しさ・回帰・テスト・規約の観点で検証し、コードを直接変更せず指摘と判定をDirectorへ報告する。",
                &[],
                1,
            ),
        ],
    )
}

fn pipeline_catalog() -> EffectiveRoleCatalog {
    catalog(
        defaults("director", "planner"),
        [
            built_in_role(
                "director",
                "パイプライン全体の統合",
                RoleScope::Root,
                "要求をPlannerへ渡し、完了した工程の結果を統合する。",
                &["planner"],
                3,
            ),
            built_in_role(
                "planner",
                "計画と受入条件の定義",
                RoleScope::Session,
                "要求を実行可能な計画と受入条件にしてImplementerへ委譲し、工程結果を確認してcallerへ報告する。",
                &["implementer"],
                3,
            ),
            built_in_role(
                "implementer",
                "計画の実装",
                RoleScope::Session,
                "計画を実装して成果物と受入条件をTesterへ委譲し、検証結果を反映してcallerへ報告する。",
                &["tester"],
                3,
            ),
            built_in_role(
                "tester",
                "受入条件の検証",
                RoleScope::Session,
                "成果物を受入条件に照らして検証し、結果をcallerへ報告する。",
                &[],
                3,
            ),
        ],
    )
}

fn catalog<const N: usize>(
    defaults: RoleDefaults,
    roles: [(RoleId, RoleDefinition); N],
) -> EffectiveRoleCatalog {
    EffectiveRoleCatalog {
        configured: true,
        defaults,
        roles: BTreeMap::from(roles),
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

fn defaults(root: &str, session: &str) -> RoleDefaults {
    RoleDefaults {
        root: Some(role_id(root)),
        session: Some(role_id(session)),
    }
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
    let mut effective = builtin_catalog(load_team_template(data_home, workspace_root));
    effective.configured = true;
    if let Some(global) = global {
        if global.defaults.root.is_some() {
            effective.defaults.root = global.defaults.root;
        }
        if global.defaults.session.is_some() {
            effective.defaults.session = global.defaults.session;
        }
        effective.roles.extend(global.roles);
    }
    if let Some(workspace) = workspace {
        if workspace.defaults.root.is_some() {
            effective.defaults.root = workspace.defaults.root;
        }
        if workspace.defaults.session.is_some() {
            effective.defaults.session = workspace.defaults.session;
        }
        effective.roles.extend(workspace.roles);
    }
    validate_default(&effective, RoleScope::Root)?;
    validate_default(&effective, RoleScope::Session)?;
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
    fn missing_files_preserve_legacy_mode() {
        let root = tempdir().unwrap();
        let catalog =
            load_effective(&root.path().join("home"), &root.path().join("workspace")).unwrap();
        assert!(!catalog.configured);
        assert!(catalog.roles.is_empty());
    }

    #[test]
    fn built_in_templates_define_distinct_defaults_and_enforced_routes() {
        let none = builtin_catalog(TeamTemplate::None);
        assert!(none.roles.is_empty());

        let hierarchical = builtin_catalog(TeamTemplate::Hierarchical);
        assert_eq!(hierarchical.defaults.session.unwrap().as_str(), "manager");
        assert_eq!(hierarchical.roles.len(), 4);
        let director = &hierarchical.roles[&role_id("director")];
        assert_eq!(
            director
                .delegation
                .as_ref()
                .unwrap()
                .child_roles
                .iter()
                .map(RoleId::as_str)
                .collect::<Vec<_>>(),
            ["manager", "reviewer", "worker"]
        );
        assert!(
            hierarchical.roles[&role_id("manager")]
                .delegation
                .as_ref()
                .unwrap()
                .child_roles
                .contains(&role_id("reviewer"))
        );
        assert!(
            !hierarchical.roles[&role_id("reviewer")]
                .delegation
                .as_ref()
                .unwrap()
                .enabled
        );

        let flat = builtin_catalog(TeamTemplate::Flat);
        assert_eq!(flat.defaults.session.unwrap().as_str(), "worker");
        assert_eq!(flat.roles.len(), 3);
        assert_eq!(
            flat.roles[&role_id("director")]
                .delegation
                .as_ref()
                .unwrap()
                .max_depth,
            1
        );
        assert!(
            flat.roles[&role_id("director")]
                .delegation
                .as_ref()
                .unwrap()
                .child_roles
                .contains(&role_id("reviewer"))
        );
        assert!(
            !flat.roles[&role_id("reviewer")]
                .delegation
                .as_ref()
                .unwrap()
                .enabled
        );

        let pipeline = builtin_catalog(TeamTemplate::Pipeline);
        assert_eq!(pipeline.defaults.session.unwrap().as_str(), "planner");
        assert_eq!(pipeline.roles.len(), 4);
        assert!(
            pipeline.roles[&role_id("implementer")]
                .delegation
                .as_ref()
                .unwrap()
                .child_roles
                .contains(&role_id("tester"))
        );
        assert!(
            !pipeline.roles[&role_id("tester")]
                .delegation
                .as_ref()
                .unwrap()
                .enabled
        );
    }

    #[test]
    fn hierarchical_defaults_can_form_teams_and_split_work_without_role_overrides() {
        let team = builtin_catalog(TeamTemplate::Hierarchical);
        let director = team.resolve(None, RoleScope::Root).unwrap().unwrap();
        let manager = team.resolve(None, RoleScope::Session).unwrap().unwrap();
        let worker = role_id("worker");

        for (parent, child, ids) in [
            (&director, &manager, "manager, reviewer, worker"),
            (&manager, &worker, "reviewer, worker"),
        ] {
            let role = &team.roles[parent];
            let policy = role.delegation.as_ref().unwrap();
            assert!(policy.enabled && policy.max_concurrency > 1);
            assert!(policy.child_roles.contains(child));
            assert!(role.instructions.contains(&format!(
                "組み込み role ID は {ids}。直下の同時実行上限は {} 件。",
                policy.max_concurrency
            )));
            assert!(
                role.instructions
                    .contains("利用者が明示した場合だけ Reviewer")
            );
        }
        assert!(
            team.roles[&director]
                .instructions
                .contains("独立した依頼ごとに")
        );
        let assignment = &team.roles[&manager].instructions;
        assert!(assignment.contains("単独で完結する作業は分割せず"));
        assert!(assignment.contains("依頼元がない場合は利用者へ報告"));
        assert!(assignment.contains("検証済みの先行成果"));
        assert!(assignment.contains("未報告や失敗を成功として扱わない"));
        assert!(team.roles[&worker].instructions.contains("成果の参照先"));
        assert!(!team.roles[&worker].instructions.contains("同時実行上限"));
    }

    #[test]
    fn reviewed_teams_can_delegate_directly_or_use_a_manager_and_choose_review_as_needed() {
        let team = builtin_catalog(TeamTemplate::Reviewed);
        assert_eq!(
            team.resolve(None, RoleScope::Root).unwrap(),
            Some(role_id("director"))
        );
        assert_eq!(
            team.resolve(None, RoleScope::Session).unwrap(),
            Some(role_id("manager"))
        );
        assert_eq!(team.roles.len(), 4);
        for (id, children) in [
            ("director", &["manager", "worker", "reviewer"][..]),
            ("manager", &["worker", "reviewer"][..]),
            ("worker", &[][..]),
            ("reviewer", &[][..]),
        ] {
            let role = &team.roles[&role_id(id)];
            let policy = role.delegation.as_ref().unwrap();
            assert_eq!(
                policy.child_roles,
                children.iter().map(|id| role_id(id)).collect()
            );
            assert_eq!(policy.enabled, !children.is_empty());
            assert_eq!(policy.max_depth, 2);
            assert_eq!(policy.max_concurrency, 4);
            if policy.enabled {
                assert!(role.instructions.contains("直下の同時実行上限は 4 件"));
                assert!(role.instructions.contains("利用者の明示指示を優先"));
                assert!(
                    role.instructions
                        .contains("必要に応じて別 Agent にレビュー")
                );
                assert!(role.instructions.contains("専任 Reviewer の要否を判断"));
                assert!(role.instructions.contains("最新の両 SHA に対する approved"));
            } else {
                assert!(role.instructions.contains("直近の依頼元へ報告"));
            }
        }
        let director = &team.roles[&role_id("director")].instructions;
        assert!(director.contains("Worker に直接委譲"));
        assert!(director.contains("Manager の要否"));
        assert!(director.contains("質問には直接回答"));
        let manager = &team.roles[&role_id("manager")].instructions;
        assert!(manager.contains("自分の作業ブランチに統合してテスト"));
        assert!(manager.contains("専任の Reviewer を別セッション"));
        assert!(manager.contains("SHA が変われば再レビュー"));
        let reviewer = &team.roles[&role_id("reviewer")].instructions;
        assert!(reviewer.contains("コードを変更せず"));
        assert!(reviewer.contains("base_sha と head_sha"));
        assert!(reviewer.contains("approved または changes_requested"));
    }

    #[test]
    fn config_selects_a_template_and_workspace_settings_override_global() {
        let _guard = crate::test_support::process_env_guard();
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        let workspace = root.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        Storage::new(&home)
            .save_settings(&crate::domain::settings::Settings {
                team_template: TeamTemplate::Hierarchical,
                ..crate::domain::settings::Settings::default()
            })
            .unwrap();
        write(
            &home.join("roles.toml"),
            "version = 1\n[roles.auditor]\nsummary = \"Custom audit\"\nscopes = [\"session\"]\ninstructions = \"audit\"\n",
        );

        let hierarchical = load_effective(&home, &workspace).unwrap();
        assert!(hierarchical.configured);
        assert_eq!(hierarchical.defaults.session.unwrap().as_str(), "manager");
        assert!(hierarchical.roles.contains_key(&role_id("manager")));
        assert!(hierarchical.roles.contains_key(&role_id("auditor")));

        WorkspaceSettingsStore::new(&workspace)
            .save(&crate::domain::settings::LocalSettings {
                team_template: Some(TeamTemplate::Flat),
                ..crate::domain::settings::LocalSettings::default()
            })
            .unwrap();
        write(
            &workspace.join(".usagi/roles.toml"),
            "version = 1\n[roles.worker]\nsummary = \"Custom worker\"\nscopes = [\"session\"]\ninstructions = \"custom\"\n",
        );
        let flat = load_effective(&home, &workspace).unwrap();
        assert_eq!(flat.defaults.session.unwrap().as_str(), "worker");
        assert_eq!(flat.roles[&role_id("worker")].summary, "Custom worker");
        assert!(!flat.roles.contains_key(&role_id("manager")));

        for (dir_name, mode, template) in [
            (
                "dev",
                crate::infrastructure::paths::RuntimeMode::Development,
                TeamTemplate::Pipeline,
            ),
            (
                "local",
                crate::infrastructure::paths::RuntimeMode::Local,
                TeamTemplate::Flat,
            ),
            (
                ".usagi",
                crate::infrastructure::paths::RuntimeMode::Production,
                TeamTemplate::Hierarchical,
            ),
        ] {
            let mode_home = root.path().join(dir_name);
            Storage::new(&mode_home)
                .save_settings(&crate::domain::settings::Settings {
                    team_template: TeamTemplate::None,
                    ..crate::domain::settings::Settings::default()
                })
                .unwrap();
            WorkspaceSettingsStore::new_for_mode(&workspace, mode)
                .save(&crate::domain::settings::LocalSettings {
                    team_template: Some(template),
                    ..crate::domain::settings::LocalSettings::default()
                })
                .unwrap();
            let catalog = load_effective(&mode_home, &workspace).unwrap();
            assert!(catalog.configured);
        }
    }

    #[test]
    fn damaged_settings_fail_closed_without_granting_template_roles() {
        let _guard = crate::test_support::process_env_guard();
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        let workspace = root.path().join("workspace");
        // SAFETY: guarded by `process_env_guard`.
        unsafe {
            std::env::set_var(crate::infrastructure::paths::DATA_DIR_ENV, &home);
        }
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("settings.json"), "{ broken").unwrap();
        assert!(load_effective(&home, &workspace).unwrap().roles.is_empty());

        Storage::new(&home)
            .save_settings(&crate::domain::settings::Settings {
                team_template: TeamTemplate::Pipeline,
                ..crate::domain::settings::Settings::default()
            })
            .unwrap();
        let local = WorkspaceSettingsStore::new(&workspace);
        fs::create_dir_all(local.path().parent().unwrap()).unwrap();
        fs::write(local.path(), "{ broken").unwrap();
        let catalog = load_effective(&home, &workspace).unwrap();
        // SAFETY: guarded by `process_env_guard`.
        unsafe {
            std::env::remove_var(crate::infrastructure::paths::DATA_DIR_ENV);
        }
        assert!(!catalog.configured);
        assert!(catalog.roles.is_empty());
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
    fn flexible_teams_extend_builtin_director_child_roles_for_custom_session_roles() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir_all(&home).unwrap();

        let save_template = |template: TeamTemplate| {
            let settings = crate::domain::settings::Settings {
                team_template: template,
                ..Default::default()
            };
            crate::infrastructure::store::workspace::Storage::new(&home)
                .save_settings(&settings)
                .unwrap();
        };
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
        for template in [TeamTemplate::Hierarchical, TeamTemplate::Reviewed] {
            save_template(template);
            assert_eq!(
                director_children(),
                vec!["global-qa", "manager", "qa-lead", "reviewer", "worker"]
            );
        }

        // Flat also allows custom session-scoped roles; Pipeline stays strict (`planner` only).
        save_template(TeamTemplate::Flat);
        assert_eq!(
            director_children(),
            vec!["global-qa", "qa-lead", "reviewer", "worker"]
        );
        save_template(TeamTemplate::Pipeline);
        assert_eq!(director_children(), vec!["planner"]);

        // Explicit `[roles.director]` override in workspace or global keeps exact child_roles verbatim.
        save_template(TeamTemplate::Hierarchical);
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
        save_template(TeamTemplate::Reviewed);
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
