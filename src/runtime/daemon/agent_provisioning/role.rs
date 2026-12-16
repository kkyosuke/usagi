//! Resolve the current role and its ephemeral per-provider launch arguments.

use super::{DefaultModel, ErrorLog, Path, ProvisionContext};

pub(super) type LaunchRole = (
    usagi_core::domain::role::RoleId,
    String,
    usagi_core::domain::role::RoleEffort,
);

/// Apply only ephemeral per-launch overrides, independent of the user prompt.
pub(in crate::runtime::daemon) fn role_effort_arguments(
    provider: DefaultModel,
    role: Option<&LaunchRole>,
    context: &ProvisionContext,
) -> Vec<String> {
    let model = context
        .model
        .as_ref()
        .map(usagi_core::domain::agent::ModelSelector::as_str);
    let Some(level) = role.and_then(|(_, _, effort)| effort.level(provider, model)) else {
        return Vec::new();
    };
    match provider {
        DefaultModel::Claude | DefaultModel::Agy => vec!["--effort".into(), level.into()],
        DefaultModel::OpenAi => {
            let mut args = vec!["-c".into(), format!(r#"model_reasoning_effort="{level}""#)];
            // Codex 0.178 treats an effort override on exec resume as an
            // override of the model as well. With no original selector we
            // cannot reconstruct the pair, so inherit both from the thread.
            if context.resume && context.mode == usagi_core::domain::agent::LaunchMode::Headless {
                let Some(model) = model else {
                    return Vec::new();
                };
                args.extend(["-m".into(), model.to_owned()]);
            }
            args
        }
    }
}

/// Loads the effective role catalog and resolves the launch role for `scope`,
/// logging actionable diagnostics on catalog or resolution errors.
pub(in crate::runtime::daemon) fn resolve_effective_role_from_catalog(
    data_home: &Path,
    workspace_root: &Path,
    assigned: Option<&usagi_core::domain::role::RoleId>,
    scope: usagi_core::domain::role::RoleScope,
) -> Result<Option<LaunchRole>, ()> {
    use usagi_core::domain::role::RoleScope;
    let catalog =
        usagi_core::infrastructure::role_catalog::load_effective(data_home, workspace_root)
            .map_err(|error| {
                let summary = error.safe_log_summary();
                ErrorLog::record_in(
                    data_home,
                    &format!("agent role catalog unavailable during pre-spawn setup: {summary}"),
                );
            })?;
    // Legacy managed sessions stay generic; root launches resolve the current root default.
    let selected = if scope == RoleScope::Session && assigned.is_none() {
        None
    } else {
        catalog.resolve(assigned, scope).map_err(|error| {
            ErrorLog::record_in(
                data_home,
                &format!("agent role resolution failed for scope {scope:?}: {error}"),
            );
        })?
    };
    Ok(selected.and_then(|id| {
        catalog
            .roles
            .get(&id)
            .map(|def| (id, def.instructions.clone(), def.effort.clone()))
    }))
}
