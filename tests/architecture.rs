use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use syn::visit::{self, Visit};
use syn::{Attribute, Expr, File, Item, Pat, Path as RustPath, Stmt, UseTree};

const FACES: [(&str, &[&str]); 4] = [
    ("core", &[]),
    ("cli", &["usagi-core"]),
    ("daemon", &["usagi-core"]),
    ("tui", &["usagi-core"]),
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn manifest_usagi_dependencies(path: &Path) -> BTreeSet<String> {
    let source = fs::read_to_string(path).expect("manifest is readable");
    let manifest: toml::Value = toml::from_str(&source).expect("manifest is valid TOML");
    let mut found = BTreeSet::new();
    collect_dependency_tables(&manifest, &mut found);
    found
}

fn collect_dependency_tables(manifest: &toml::Value, found: &mut BTreeSet<String>) {
    let Some(table) = manifest.as_table() else {
        return;
    };
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(dependencies) = table.get(section).and_then(toml::Value::as_table) {
            found.extend(
                dependencies
                    .keys()
                    .filter(|name| name.starts_with("usagi-"))
                    .cloned(),
            );
        }
    }
    if let Some(targets) = table.get("target").and_then(toml::Value::as_table) {
        for target in targets.values() {
            collect_dependency_tables(target, found);
        }
    }
}

#[test]
fn workspace_manifests_keep_faces_independent() {
    let root = workspace_root();
    for (face, expected) in FACES {
        let actual =
            manifest_usagi_dependencies(&root.join("crates").join(face).join("Cargo.toml"));
        let expected = expected
            .iter()
            .map(|dependency| (*dependency).to_owned())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            actual, expected,
            "crates/{face} may depend only on the documented usagi crates"
        );
    }

    assert_eq!(
        manifest_usagi_dependencies(&root.join("Cargo.toml")),
        ["usagi-cli", "usagi-core", "usagi-daemon", "usagi-tui"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        "the composition root owns all face dependencies"
    );
}

#[test]
fn manifest_guard_includes_test_build_and_target_specific_dependencies() {
    let fixture = tempfile::tempdir().expect("fixture directory");
    let manifest = fixture.path().join("Cargo.toml");
    fs::write(
        &manifest,
        r#"
[package]
name = "fixture"
version = "0.0.0"

[dependencies]
usagi-core = "0"

[dev-dependencies]
usagi-tui = "0"

[target.'cfg(unix)'.build-dependencies]
usagi-daemon = "0"
"#,
    )
    .expect("fixture manifest");

    assert_eq!(
        manifest_usagi_dependencies(&manifest),
        ["usagi-core", "usagi-daemon", "usagi-tui"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    );
}

fn rust_sources(root: &Path, sources: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(root).expect("source directory is readable") {
        let entry = entry.expect("source entry is readable");
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_none_or(|name| name != "tests") {
                rust_sources(&path, sources);
            }
        } else if path.extension().is_some_and(|extension| extension == "rs")
            && path.file_stem().is_none_or(|name| name != "tests")
        {
            sources.push(path);
        }
    }
}

fn cfg_test(attributes: &[Attribute]) -> bool {
    attributes.iter().any(|attribute| {
        attribute.path().is_ident("cfg")
            && attribute
                .meta
                .require_list()
                .is_ok_and(|list| list.tokens.to_string() == "test")
    })
}

type ForbiddenPaths = &'static [&'static [&'static str]];

struct DependencyVisitor<'a> {
    forbidden: &'a BTreeSet<&'a str>,
    required_root: Option<&'a str>,
    forbidden_paths: ForbiddenPaths,
    violations: BTreeSet<String>,
}

impl DependencyVisitor<'_> {
    fn inspect<'a>(&mut self, segments: impl IntoIterator<Item = &'a str>) {
        let segments = segments.into_iter().collect::<Vec<_>>();
        for path in self.forbidden_paths {
            if segments.starts_with(path) {
                self.violations.insert(path.join("::"));
            }
        }
        let in_scope = self.required_root.map_or_else(
            || {
                segments
                    .first()
                    .is_some_and(|segment| matches!(*segment, "crate" | "self" | "super"))
            },
            |root| segments.first() == Some(&root),
        );
        if in_scope {
            for segment in segments {
                if self.forbidden.contains(segment) {
                    self.violations.insert(segment.to_owned());
                }
            }
        }
    }

    fn inspect_use(&mut self, tree: &UseTree, segments: &mut Vec<String>) {
        match tree {
            UseTree::Path(path) => {
                segments.push(path.ident.to_string());
                self.inspect_use(&path.tree, segments);
                segments.pop();
            }
            UseTree::Name(name) => {
                segments.push(name.ident.to_string());
                self.inspect(segments.iter().map(String::as_str));
                segments.pop();
            }
            UseTree::Rename(rename) => {
                segments.push(rename.ident.to_string());
                self.inspect(segments.iter().map(String::as_str));
                segments.pop();
            }
            UseTree::Glob(_) => self.inspect(segments.iter().map(String::as_str)),
            UseTree::Group(group) => {
                for item in &group.items {
                    self.inspect_use(item, segments);
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for DependencyVisitor<'_> {
    fn visit_item(&mut self, node: &'ast Item) {
        let attributes: &[syn::Attribute] = match node {
            Item::Const(item) => &item.attrs,
            Item::Enum(item) => &item.attrs,
            Item::ExternCrate(item) => &item.attrs,
            Item::Fn(item) => &item.attrs,
            Item::ForeignMod(item) => &item.attrs,
            Item::Impl(item) => &item.attrs,
            Item::Macro(item) => &item.attrs,
            Item::Mod(item) => &item.attrs,
            Item::Static(item) => &item.attrs,
            Item::Struct(item) => &item.attrs,
            Item::Trait(item) => &item.attrs,
            Item::TraitAlias(item) => &item.attrs,
            Item::Type(item) => &item.attrs,
            Item::Union(item) => &item.attrs,
            Item::Use(item) => &item.attrs,
            _ => &[],
        };
        if !cfg_test(attributes) {
            visit::visit_item(self, node);
        }
    }

    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        self.inspect_use(&node.tree, &mut Vec::new());
    }

    fn visit_path(&mut self, node: &'ast RustPath) {
        self.inspect(
            node.segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect::<Vec<_>>()
                .iter()
                .map(String::as_str),
        );
        visit::visit_path(self, node);
    }
}

fn layer_violations(root: &Path, forbidden: &[&str]) -> BTreeMap<PathBuf, BTreeSet<String>> {
    source_violations(root, forbidden, |_| &[])
}

fn face_usecase_violations(root: &Path) -> BTreeMap<PathBuf, BTreeSet<String>> {
    source_violations(root, &["infrastructure", "presentation"], |relative| {
        // Session lifecycle storage belongs to adapters. Other usecases still
        // share core's IPC vocabulary and unrelated technical boundaries.
        if relative == Path::new("session_runtime.rs") || relative.starts_with("session_runtime") {
            &[
                &["usagi_core", "infrastructure", "store"],
                &["usagi_core", "infrastructure", "persistence"],
            ]
        } else {
            &[&["usagi_core", "infrastructure", "store", "lifecycle"]]
        }
    })
}

fn source_violations(
    root: &Path,
    forbidden: &[&str],
    forbidden_paths: fn(&Path) -> ForbiddenPaths,
) -> BTreeMap<PathBuf, BTreeSet<String>> {
    let forbidden = forbidden.iter().copied().collect::<BTreeSet<_>>();
    let mut sources = Vec::new();
    rust_sources(root, &mut sources);
    sources
        .into_iter()
        .filter_map(|path| {
            let source = fs::read_to_string(&path).expect("Rust source is readable");
            let syntax: File = syn::parse_file(&source).expect("Rust source parses");
            let mut visitor = DependencyVisitor {
                forbidden: &forbidden,
                required_root: None,
                forbidden_paths: forbidden_paths(path.strip_prefix(root).unwrap()),
                violations: BTreeSet::new(),
            };
            visitor.visit_file(&syntax);
            (!visitor.violations.is_empty()).then_some((path, visitor.violations))
        })
        .collect()
}

/// The TUI's own infrastructure layer translates daemon replies and live input
/// into TUI vocabulary. It must stay free of real IO: terminal backends, PTYs,
/// subprocesses, threads and the filesystem belong to the composition root, which
/// injects what this layer needs. Keeping the layer pure is what lets it be unit
/// tested from payloads alone instead of behind another `#[coverage(off)]`.
#[test]
fn tui_infrastructure_translates_without_owning_real_io() {
    let root = workspace_root().join("crates/tui/src/infrastructure");
    let mut sources = Vec::new();
    rust_sources(&root, &mut sources);
    assert!(
        !sources.is_empty(),
        "the TUI infrastructure layer must hold its adapters"
    );
    let forbidden_crates = [
        "crossterm",
        "portable_pty",
        "libc",
        "signal_hook",
        "fs2",
        "dirs",
    ];
    let violations = sources
        .into_iter()
        .filter_map(|path| {
            let source = fs::read_to_string(&path).expect("TUI infrastructure source is readable");
            let syntax: File = syn::parse_file(&source).expect("TUI infrastructure source parses");
            let forbidden = ["fs", "process", "thread"]
                .into_iter()
                .collect::<BTreeSet<_>>();
            let mut visitor = DependencyVisitor {
                forbidden: &forbidden,
                required_root: Some("std"),
                forbidden_paths: &[],
                violations: BTreeSet::new(),
            };
            visitor.visit_file(&syntax);
            let mut found = visitor.violations;
            for name in forbidden_crates {
                let forbidden = [name].into_iter().collect::<BTreeSet<_>>();
                let mut visitor = DependencyVisitor {
                    forbidden: &forbidden,
                    required_root: Some(name),
                    forbidden_paths: &[],
                    violations: BTreeSet::new(),
                };
                visitor.visit_file(&syntax);
                found.extend(visitor.violations);
            }
            (!found.is_empty()).then_some((path, found))
        })
        .collect::<BTreeMap<_, _>>();

    assert!(
        violations.is_empty(),
        "TUI infrastructure must take real IO from the composition root:\n{violations:#?}"
    );
}

#[test]
fn tui_views_are_pure_projections_without_filesystem_or_process_io() {
    let root = workspace_root().join("crates/tui/src/presentation/views");
    let forbidden = ["fs", "process"].into_iter().collect::<BTreeSet<_>>();
    let mut sources = Vec::new();
    rust_sources(&root, &mut sources);
    let violations = sources
        .into_iter()
        .filter_map(|path| {
            let source = fs::read_to_string(&path).expect("TUI view source is readable");
            let syntax: File = syn::parse_file(&source).expect("TUI view source parses");
            let mut visitor = DependencyVisitor {
                forbidden: &forbidden,
                required_root: Some("std"),
                forbidden_paths: &[],
                violations: BTreeSet::new(),
            };
            visitor.visit_file(&syntax);
            (!visitor.violations.is_empty()).then_some((path, visitor.violations))
        })
        .collect::<BTreeMap<_, _>>();

    assert!(
        violations.is_empty(),
        "TUI views must request IO through an injected port:\n{violations:#?}"
    );
}

#[test]
fn source_guard_reads_syntax_and_ignores_non_production_references() {
    let fixture = tempfile::tempdir().expect("fixture directory");
    let source = fixture.path().join("layer.rs");
    fs::write(
        &source,
        r"
//! A doc link to [`crate::presentation`] is not a dependency.
#[cfg(test)]
mod tests {
    use crate::presentation::TestView;
}
#[cfg(test)]
fn test_only_adapter() {
    crate::infrastructure::run();
}
use crate::{
    presentation::View as RenamedView,
};
fn call_adapter() {
    crate::infrastructure::run();
}
",
    )
    .expect("fixture source");

    assert_eq!(
        layer_violations(fixture.path(), &["presentation", "infrastructure"]),
        [(
            source,
            ["infrastructure".to_owned(), "presentation".to_owned()]
                .into_iter()
                .collect(),
        )]
        .into_iter()
        .collect()
    );
}

#[test]
fn face_usecases_reject_concrete_lifecycle_storage_in_imports_and_expressions() {
    let fixture = tempfile::tempdir().unwrap();
    let runtime = fixture.path().join("session_runtime.rs");
    let recovery = fixture.path().join("session_runtime/recovery.rs");
    let other = fixture.path().join("another_usecase.rs");
    fs::create_dir(recovery.parent().unwrap()).unwrap();
    fs::write(
        &runtime,
        "use usagi_core::{infrastructure::{store::lifecycle::DaemonLifecycleStore as Store,
                                             persistence::{json_file as json, store_lock::*}}};",
    )
    .unwrap();
    fs::write(
        &recovery,
        "fn read() { usagi_core::infrastructure::persistence::json_file::read(path); }",
    )
    .unwrap();
    fs::write(
        &other,
        "use usagi_core::infrastructure::store::{lifecycle::*, dispatch::DispatchStore};",
    )
    .unwrap();
    let store = "usagi_core::infrastructure::store".to_owned();
    let persistence = "usagi_core::infrastructure::persistence".to_owned();
    assert_eq!(
        face_usecase_violations(fixture.path()),
        BTreeMap::from([
            (runtime, BTreeSet::from([store, persistence.clone()])),
            (recovery, BTreeSet::from([persistence])),
            (
                other,
                BTreeSet::from(["usagi_core::infrastructure::store::lifecycle".to_owned()])
            ),
        ])
    );
}

#[test]
fn session_runtime_accepts_shared_protocol_types_and_test_fixtures() {
    let fixture = tempfile::tempdir().unwrap();
    fs::write(
        fixture.path().join("session_runtime.rs"),
        r"
use usagi_core::{domain::session_lifecycle::LifecycleEvent,
                 infrastructure::{ipc::SessionAction, session_snapshot::SessionListItem}};
#[cfg(test)]
mod tests {
    use usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore;
}
",
    )
    .unwrap();
    assert!(face_usecase_violations(fixture.path()).is_empty());
}

#[test]
fn source_layers_follow_the_documented_dependency_matrix() {
    let root = workspace_root();
    let mut violations = BTreeMap::new();

    violations.extend(layer_violations(
        &root.join("crates/core/src/domain"),
        &["usecase", "infrastructure", "presentation"],
    ));
    violations.extend(layer_violations(
        &root.join("crates/core/src/infrastructure"),
        &["presentation"],
    ));
    violations.extend(layer_violations(
        &root.join("crates/core/src/usecase"),
        &["infrastructure", "presentation"],
    ));
    for face in ["daemon", "tui"] {
        violations.extend(face_usecase_violations(
            &root.join("crates").join(face).join("src/usecase"),
        ));
        violations.extend(layer_violations(
            &root.join("crates").join(face).join("src/infrastructure"),
            &["presentation"],
        ));
    }

    assert!(
        violations.is_empty(),
        "source dependency matrix violations:\n{violations:#?}"
    );
}

fn calls_heavy_e2e_lock(statement: &Stmt) -> bool {
    let Stmt::Local(local) = statement else {
        return false;
    };
    // A wildcard (`let _ = ...`) drops the guard at this statement and does not
    // serialize the test body. Require a real binding so the RAII lock remains
    // alive until the function scope ends.
    if !matches!(local.pat, Pat::Ident(_)) {
        return false;
    }
    let Some(initializer) = &local.init else {
        return false;
    };
    let Expr::Call(call) = initializer.expr.as_ref() else {
        return false;
    };
    let Expr::Path(path) = call.func.as_ref() else {
        return false;
    };
    path.path
        .segments
        .last()
        .is_some_and(|segment| segment.ident == "heavy_e2e_lock" || segment.ident == "serial")
}

#[test]
fn heavy_e2e_guard_must_be_retained_by_a_local_binding() {
    let retained: Stmt = syn::parse_str("let _guard = daemon_fixture::heavy_e2e_lock();")
        .expect("retained guard statement parses");
    let discarded: Stmt = syn::parse_str("let _ = daemon_fixture::heavy_e2e_lock();")
        .expect("discarded guard statement parses");

    assert!(calls_heavy_e2e_lock(&retained));
    assert!(!calls_heavy_e2e_lock(&discarded));
}

#[test]
fn shipping_cli_integration_tests_enter_the_shared_e2e_lane_first() {
    for suite in [
        "tests/cli_tui.rs",
        "tests/cli_tui_pty.rs",
        "tests/agent_ipc_e2e.rs",
        "tests/claude_sandbox_e2e.rs",
        "tests/mcp_e2e.rs",
    ] {
        let source = fs::read_to_string(workspace_root().join(suite))
            .expect("shipping CLI integration source is readable");
        let syntax: File =
            syn::parse_file(&source).expect("shipping CLI integration source parses");
        let unlocked = syntax
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Fn(function)
                    if function
                        .attrs
                        .iter()
                        .any(|attribute| attribute.path().is_ident("test")) =>
                {
                    Some(function)
                }
                _ => None,
            })
            .filter(|function| {
                !function
                    .block
                    .stmts
                    .iter()
                    .find(|statement| !matches!(statement, Stmt::Item(_)))
                    .is_some_and(calls_heavy_e2e_lock)
            })
            .map(|function| function.sig.ident.to_string())
            .collect::<Vec<_>>();

        assert!(
            unlocked.is_empty(),
            "every {suite} test must acquire heavy_e2e_lock first: {unlocked:?}"
        );
    }
}

#[test]
fn tui_application_runtime_ports_are_not_declared_by_presentation() {
    let root = workspace_root();
    let source = fs::read_to_string(root.join("crates/tui/src/presentation/mod.rs"))
        .expect("TUI presentation source is readable");
    let syntax: File = syn::parse_file(&source).expect("TUI presentation source parses");
    let declared = syntax
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Trait(item) => Some(item.ident.to_string()),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    let application_ports = [
        "AgentCommandPort",
        "AgentCommandPortFactory",
        "DecisionCommandPort",
        "DesktopNotificationPort",
        "EnvironmentStorePort",
        "ExternalTerminalPort",
        "GardenInventoryPort",
        "MetricsPort",
        "PaneLaunchCommandPort",
        "RestoreConnectionPort",
        "SessionBranchCatalogPort",
        "SessionCatalogPort",
        "SessionCommandPort",
        "SessionCommandPortFactory",
        "SessionRefreshPort",
        "SessionWorktreeScanPort",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<BTreeSet<_>>();

    assert!(
        declared.is_disjoint(&application_ports),
        "application runtime ports belong in tui/usecase, not presentation: {:?}",
        declared
            .intersection(&application_ports)
            .collect::<Vec<_>>()
    );
    let coordinator = fs::read_to_string(root.join("crates/tui/src/presentation/workspace_io.rs"))
        .expect("TUI transport coordinator is readable");
    assert!(
        coordinator.contains("struct WorkspaceIoRuntime"),
        "the presentation loop must name its transport-only coordinator explicitly"
    );
    assert!(
        !source.contains("WorkspaceUi") && !coordinator.contains("WorkspaceUi"),
        "the retired dual-state WorkspaceUi name must not return"
    );
}

#[test]
fn tui_presentation_discovers_session_catalogs_through_an_application_port() {
    let root = workspace_root();
    // The frame loop and its bounded contexts now live in sibling modules, so the
    // contract is checked across the whole presentation layer rather than one file.
    let mut sources = Vec::new();
    rust_sources(&root.join("crates/tui/src/presentation"), &mut sources);
    let presentation = sources
        .iter()
        .filter(|path| !path.ends_with("tests.rs"))
        .map(|path| fs::read_to_string(path).expect("TUI presentation source is readable"))
        .collect::<String>();
    let ports =
        fs::read_to_string(root.join("crates/tui/src/usecase/application/runtime_ports.rs"))
            .expect("TUI runtime ports are readable");

    assert!(ports.contains("trait SessionCatalogPort"));
    assert!(ports.contains("trait SessionBranchCatalogPort"));
    assert!(ports.contains("fn branch_worker(&self) -> Box<dyn SessionBranchCatalogPort>"));
    assert!(presentation.contains("session_catalogs.roles("));
    assert!(presentation.contains("session_catalogs.branches("));
    assert!(presentation.contains("session_catalogs.branch_worker()"));
    assert!(!presentation.contains("Arc::clone(&session_catalogs)"));
    for forbidden in [
        "infrastructure::role_catalog",
        "infrastructure::git::confined_git_command",
    ] {
        assert!(
            !presentation.contains(forbidden),
            "session catalog IO belongs to the binary composition adapter: {forbidden}"
        );
    }
}

#[test]
fn tui_frame_loop_reports_a_carried_session_outcome_after_its_entry_restores() {
    // A composition's one-shot entry restores apply an `Enter` (Closeup) and a
    // `VisitSession` (Garden), and both close whatever overlay is open. Reporting
    // a carried create failure before them would open the create-failure dialog
    // and dismiss it on the same frame, which is the silence #768 set out to fix.
    // The frame loop has no seam to observe this from a unit test, so the order
    // is fixed here.
    let root = workspace_root();
    let frame_loop = fs::read_to_string(root.join("crates/tui/src/presentation/frame_loop.rs"))
        .expect("TUI frame loop is readable");
    let deliver = frame_loop
        .find("deliver_carried_outcome(lane,")
        .expect("the frame loop delivers a carried session outcome");
    for restore in [
        "restore_workspace_closeup(deck,",
        "pending_garden_visit.take()",
    ] {
        let at = frame_loop
            .find(restore)
            .unwrap_or_else(|| panic!("the frame loop still runs {restore}"));
        assert!(
            at < deliver,
            "a carried session outcome must be reported after {restore}, or the \
             entry restore dismisses the dialog on the frame it opened"
        );
    }
}

#[derive(serde::Deserialize)]
struct CoverageBudget {
    paths: BTreeMap<PathBuf, usize>,
}

// The parent test module excludes fixture wiring. Each child must explicitly
// opt in unless its own file has one budgeted module-wide exclusion.
fn presentation_test_coverage_matches(attributes: &[Attribute], budget: Option<usize>) -> bool {
    let expected = match budget {
        None => "on",
        Some(1) => "off",
        Some(_) => return false,
    };
    let mut markers = attributes
        .iter()
        .filter(|attr| attr.path().is_ident("coverage"));
    markers.next().is_some_and(|attr| {
        attr.parse_args::<syn::Ident>()
            .is_ok_and(|mode| mode == expected)
    }) && markers.next().is_none()
}

#[test]
fn presentation_test_coverage_requires_a_single_explicit_budgeted_mode() {
    let matches = |source, budget| {
        let syntax = syn::parse_file(source).expect("test module parses");
        presentation_test_coverage_matches(&syntax.attrs, budget)
    };
    let on = "#![coverage(on)]";
    let off = "#![coverage(off)]";
    assert!(matches(on, None));
    assert!(matches(off, Some(1)));
    assert!(!matches(off, None));
    assert!(!matches(on, Some(1)));
    assert!(!matches(off, Some(2)));
    assert!(!matches("// #![coverage(on)]", None));
    assert!(!matches("// #![coverage(off)]", Some(1)));
    assert!(!matches("#![coverage(on)] #![coverage(off)]", None));
}

#[test]
fn tui_presentation_keeps_tests_and_observation_policy_out_of_its_composition_module() {
    let root = workspace_root();
    let composition = fs::read_to_string(root.join("crates/tui/src/presentation/mod.rs"))
        .expect("TUI presentation source is readable");
    let banner = fs::read_to_string(root.join("crates/tui/src/presentation/banner.rs"))
        .expect("TUI banner presentation is readable");
    let startup = fs::read_to_string(root.join("crates/tui/src/presentation/startup.rs"))
        .expect("TUI startup presentation is readable");
    // Each bounded context owns a separate test module and its coverage mode.
    let mut test_sources = Vec::new();
    rust_sources(
        &root.join("crates/tui/src/presentation/tests"),
        &mut test_sources,
    );
    assert!(
        !test_sources.is_empty(),
        "the presentation tests must live in their own module"
    );
    let observation =
        fs::read_to_string(root.join("crates/tui/src/usecase/application/observation_lane.rs"))
            .expect("TUI observation policy is readable");

    for module in [
        "mod banner;",
        "mod startup;",
        "mod tests;",
        "mod director;",
        "mod flow_steps;",
        "mod frame_loop;",
        "mod garden;",
        "mod restore;",
        "mod session_commands;",
        "mod terminal_io;",
        "mod workspace_io;",
    ] {
        assert!(composition.contains(module));
    }
    // Each bounded context keeps its own module. Moving one back into the
    // composition module is what let it grow to ten thousand lines before, so
    // the split is fixed here rather than left to review.
    for (module, marker) in [
        ("director.rs", "fn director_drawer_projection"),
        ("flow_steps.rs", "fn step_welcome"),
        ("frame_loop.rs", "fn drive_workspace_controller"),
        ("garden.rs", "fn route_garden_input"),
        ("restore.rs", "fn spawn_restore_job"),
        ("session_commands.rs", "fn begin_session_command"),
        ("terminal_io.rs", "fn forward_live_terminal_input"),
        ("workspace_io.rs", "struct WorkspaceIoRuntime"),
    ] {
        let source = fs::read_to_string(root.join("crates/tui/src/presentation").join(module))
            .unwrap_or_else(|error| panic!("{module} is readable: {error}"));
        assert!(source.contains(marker), "{module} must hold {marker}");
        assert!(
            !composition.contains(marker),
            "{marker} belongs in {module}, not the composition module"
        );
    }
    assert!(!composition.contains("mod tests {"));
    assert!(!composition.contains("pub struct BannerScreenRunner"));
    assert!(!composition.contains("pub struct StartupSplash"));
    assert!(banner.contains("pub struct BannerScreenRunner"));
    assert!(startup.contains("pub struct StartupSplash"));
    let budget: CoverageBudget = serde_json::from_str(include_str!("../coverage-off-budget.json"))
        .expect("coverage budget has a path inventory");
    for path in &test_sources {
        let source = fs::read_to_string(path).expect("TUI presentation tests are readable");
        let syntax = syn::parse_file(&source).expect("TUI presentation tests parse");
        let relative = path
            .strip_prefix(&root)
            .expect("presentation tests are in the workspace");
        assert!(
            presentation_test_coverage_matches(&syntax.attrs, budget.paths.get(relative).copied()),
            "{} must explicitly match the coverage budget",
            relative.display()
        );
    }
    assert!(observation.contains("struct ObservationLane"));
    assert!(!composition.contains("struct GardenObservation {"));
    assert!(
        composition.lines().count() <= 10_000,
        "TUI presentation composition grew beyond its reviewable boundary"
    );
}

fn coverage_off(attributes: &[Attribute]) -> bool {
    attributes.iter().any(|attr| {
        attr.path().is_ident("coverage")
            && attr
                .parse_args::<syn::Ident>()
                .is_ok_and(|mode| mode == "off")
    })
}

fn has_external_test_module(source: &str) -> bool {
    let syntax = syn::parse_file(source).expect("controller source parses");
    let modules = syntax
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Mod(module) if module.ident == "tests" => Some(module),
            _ => None,
        })
        .collect::<Vec<_>>();
    matches!(
        modules.as_slice(),
        [module] if module.content.is_none()
            && cfg_test(&module.attrs)
            && !coverage_off(&module.attrs)
            && !module.attrs.iter().any(|attr| attr.path().is_ident("path"))
    )
}

#[test]
fn controller_test_module_guard_requires_one_external_test_only_declaration() {
    assert!(has_external_test_module("#[cfg(test)] mod tests;"));
    for invalid in [
        "// #[cfg(test)] mod tests;",
        "mod tests;",
        "#[cfg(test)] mod tests {}",
        "#[cfg(test)] #[coverage(off)] mod tests;",
        "#[cfg(test)] mod tests; #[cfg(not(test))] mod tests;",
        r#"#[cfg(test)] #[path = "other.rs"] mod tests;"#,
    ] {
        assert!(!has_external_test_module(invalid), "{invalid}");
    }
}

#[test]
fn tui_controller_keeps_its_bounded_contexts_and_tests_out_of_the_home_reducer() {
    let root = workspace_root();
    let controller =
        fs::read_to_string(root.join("crates/tui/src/usecase/application/controller.rs"))
            .expect("TUI Home controller is readable");
    let new = fs::read_to_string(root.join("crates/tui/src/usecase/application/controller/new.rs"))
        .expect("TUI new-workspace validation is readable");
    let mut controller_test_sources = Vec::new();
    rust_sources(
        &root.join("crates/tui/src/usecase/application/controller/tests"),
        &mut controller_test_sources,
    );
    assert!(
        !controller_test_sources.is_empty(),
        "the controller tests must live in their own module"
    );
    let pull_requests = fs::read_to_string(
        root.join("crates/tui/src/usecase/application/controller/pull_requests.rs"),
    )
    .expect("TUI pull request controller is readable");

    for module in ["mod new;", "mod preview;", "mod pull_requests;"] {
        assert!(controller.contains(module));
    }
    assert!(
        has_external_test_module(&controller),
        "the Home reducer must declare its tests with #[cfg(test)] mod tests;"
    );
    assert!(!controller.contains("pub struct PrOverlay"));
    assert!(!controller.contains("pub struct PreviewOverlay"));
    assert!(pull_requests.contains("pub struct PrOverlay"));
    assert!(new.contains("pub fn validate_new_form("));
    // The lint checks exact counts, including item-level exclusions. A budget
    // entry never requires us to exclude a whole module.
    let budget: CoverageBudget = serde_json::from_str(include_str!("../coverage-off-budget.json"))
        .expect("coverage budget has a path inventory");
    for path in &controller_test_sources {
        let source = fs::read_to_string(path).expect("TUI controller tests are readable");
        let syntax = syn::parse_file(&source).expect("TUI controller tests parse");
        let relative = path
            .strip_prefix(&root)
            .expect("controller tests are in the workspace");
        assert!(
            !coverage_off(&syntax.attrs) || budget.paths.contains_key(relative),
            "{} has an unregistered module-wide coverage exclusion",
            relative.display()
        );
    }
    assert!(
        controller.lines().count() <= 6_500,
        "TUI Home controller grew beyond its reviewable boundary"
    );
}

#[test]
fn clipboard_keeps_one_shared_platform_and_command_policy() {
    struct SharedPolicy;
    impl<'ast> Visit<'ast> for SharedPolicy {
        fn visit_attribute(&mut self, attribute: &'ast Attribute) {
            assert!(
                !attribute.path().is_ident("cfg") && !attribute.path().is_ident("cfg_attr"),
                "clipboard vocabulary and command policy must be shared by all targets and tests"
            );
        }
    }

    let source = fs::read_to_string(workspace_root().join("src/runtime/clipboard.rs"))
        .expect("clipboard adapter is readable");
    let syntax: File = syn::parse_file(&source).expect("clipboard adapter parses");
    let declarations = syntax
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Enum(declaration) => Some((declaration.ident.to_string(), item)),
            Item::Fn(declaration) => Some((declaration.sig.ident.to_string(), item)),
            _ => None,
        })
        .collect::<BTreeMap<_, _>>();

    assert!(!source.contains("allow(dead_code)"));
    // Native selection is checked by the adapter's behavioral unit test.
    // Visit nested variants and match arms too, so an inner cfg cannot split
    // the shared vocabulary or command policy across compilation targets.
    for name in ["Platform", "commands_for", "unix_commands"] {
        SharedPolicy.visit_item(declarations[name]);
    }
}

/// The daemon composition root grew to twenty-five thousand lines because every
/// new concern was appended to one file. Each concern now owns a module, and
/// this guard keeps them there: it fails if a representative symbol reappears in
/// the composition module, or if the module itself grows back past the size the
/// split brought it to.
#[test]
fn daemon_composition_root_keeps_its_concerns_in_their_modules() {
    let root = workspace_root();
    let composition = fs::read_to_string(root.join("src/runtime/daemon.rs"))
        .expect("daemon composition root is readable");
    for (module, marker) in [
        ("agent.rs", "fn open_agent_runtime"),
        ("broker.rs", "fn spawn_bootstrap_broker"),
        ("instance_lock.rs", "fn open_private_lock"),
        ("ipc_accept.rs", "fn start_ipc_accept_loop"),
        ("managed_update.rs", "fn sync_after_update"),
        ("pty.rs", "fn new_terminal_runtime"),
        ("standby.rs", "fn promote_standby_generation"),
        ("workers.rs", "fn spawn_critical_worker"),
    ] {
        let source = fs::read_to_string(root.join("src/runtime/daemon").join(module))
            .unwrap_or_else(|error| panic!("{module} is readable: {error}"));
        assert!(source.contains(marker), "{module} must hold {marker}");
        assert!(
            !composition.contains(marker),
            "{marker} belongs in daemon/{module}, not the composition module"
        );
    }
    assert!(
        composition.contains("mod tests;") && !composition.contains("mod tests {"),
        "the composition module keeps its tests in a sibling file"
    );
    assert!(
        composition.lines().count() <= 4_500,
        "the daemon composition module must stay split: {} lines",
        composition.lines().count()
    );
}

#[test]
fn daemon_tenant_control_stays_out_of_the_socket_and_lifecycle_composition_module() {
    let root = workspace_root();
    let composition = fs::read_to_string(root.join("src/runtime/daemon.rs"))
        .expect("daemon composition source is readable");
    let tenant = fs::read_to_string(root.join("src/runtime/daemon/tenant_control.rs"))
        .expect("tenant control source is readable");
    // The accept loop now lives in its own module; it is the caller that must
    // route tenant requests through the tenant module rather than inline them.
    let accept = fs::read_to_string(root.join("src/runtime/daemon/ipc_accept.rs"))
        .expect("daemon accept loop source is readable");

    assert!(composition.contains("mod tenant_control;"));
    assert!(accept.contains("tenant_control::dispatch("));
    assert!(!composition.contains("fn dispatch_tenant("));
    assert!(!accept.contains("fn dispatch_tenant("));
    for source in [&composition, &tenant] {
        assert!(
            !source
                .lines()
                .any(|line| line.trim_start().starts_with("#![coverage(off)]")),
            "a module split must not remove production composition from coverage"
        );
    }
    assert!(
        tenant.lines().count() <= 250,
        "tenant control composition grew beyond its reviewable boundary"
    );
    assert!(tenant.contains("pub(super) fn dispatch("));
    assert!(tenant.contains("fn inventory("));
    assert!(tenant.contains("fn retire("));
}

#[test]
fn daemon_request_dispatch_stays_out_of_the_socket_and_lifecycle_composition_module() {
    let root = workspace_root();
    let composition = fs::read_to_string(root.join("src/runtime/daemon.rs"))
        .expect("daemon composition source is readable");
    let dispatch = fs::read_to_string(root.join("src/runtime/daemon/dispatch.rs"))
        .expect("daemon dispatch source is readable");

    assert!(composition.contains("mod dispatch;"));
    assert!(
        !composition.contains("use dispatch::*;"),
        "daemon dispatch must expose an explicit composition surface"
    );
    for symbol in [
        "fn dispatch_agent(",
        "fn dispatch_session(",
        "fn dispatch_user_decision(",
        "fn dispatch_metrics(",
    ] {
        assert!(
            !composition.contains(symbol),
            "{symbol} must stay out of socket and process lifecycle composition"
        );
        assert!(
            dispatch.contains(symbol),
            "{symbol} must remain owned by the request dispatch adapter"
        );
    }
    assert!(
        !dispatch
            .lines()
            .any(|line| line.trim_start().starts_with("#![coverage(off)]")),
        "moving dispatch must not exclude the module from coverage"
    );
    // Each boundary leaves at least a fifth of itself free. A ceiling a few
    // lines above the current size is the state this split was undertaken to
    // escape: the table sat 19 lines under its own, and every change to it
    // failed on arithmetic before it could fail on merit.
    assert!(
        dispatch.lines().count() <= 5_900,
        "daemon request dispatch grew beyond its reviewable boundary"
    );
    // The session family is the one that grows — every new session tool lands in
    // it — so it carries its own boundary instead of spending the table's.
    let session = fs::read_to_string(root.join("src/runtime/daemon/dispatch/session.rs"))
        .expect("session dispatch source is readable");
    assert!(
        session.lines().count() <= 1_600,
        "session dispatch grew beyond its reviewable boundary"
    );
    let scratchpad = fs::read_to_string(root.join("src/runtime/daemon/dispatch/scratchpad.rs"))
        .expect("scratchpad dispatch source is readable");
    assert!(
        scratchpad.lines().count() <= 400,
        "scratchpad dispatch grew beyond its reviewable boundary"
    );
    // Scan the whole file rather than a header window: an inner attribute can
    // only sit above the first item, but a window has to be widened every time
    // the module doc grows, and the day it is not is the day the guard stops
    // looking at the only lines that matter.
    for (name, source) in [("session", &session), ("scratchpad", &scratchpad)] {
        assert!(
            !source
                .lines()
                .any(|line| line.trim_start().starts_with("#![coverage(off)]")),
            "splitting dispatch must not exclude {name} from coverage"
        );
    }
    // The table keeps the families apart: the session action bodies live in
    // their own module, not inline.
    assert!(
        dispatch.contains("mod session;") && dispatch.contains("mod scratchpad;"),
        "the dispatch table must delegate the session family to its own module"
    );
    assert!(
        !dispatch.contains("fn dispatch_session_action(")
            && session.contains("fn dispatch_session_action("),
        "the session action table belongs to the session module"
    );
}

#[test]
fn daemon_agent_provisioning_stays_in_its_product_boundary() {
    let root = workspace_root();
    let composition = fs::read_to_string(root.join("src/runtime/daemon.rs"))
        .expect("daemon composition source is readable");
    let provisioning = fs::read_to_string(root.join("src/runtime/daemon/agent_provisioning.rs"))
        .expect("agent provisioning source is readable");
    let agy = fs::read_to_string(root.join("src/runtime/daemon/agent_provisioning/agy.rs"))
        .expect("Antigravity provisioning source is readable");
    let secure_path = fs::read_to_string(root.join("src/runtime/daemon/secure_path.rs"))
        .expect("daemon secure-path source is readable");

    assert!(composition.contains("mod agent_provisioning;"));
    for symbol in [
        "struct RootCodexProvisioner",
        "struct RootClaudeProvisioner",
        "fn claude_sandbox_launcher(",
        "fn working_directories(",
        "fn effective_role_instruction(",
        "fn repair_agent_codex_arg0_permissions(",
    ] {
        assert!(
            !composition.contains(symbol),
            "{symbol} must stay out of the daemon socket/lifecycle composition"
        );
        assert!(
            provisioning.contains(symbol),
            "{symbol} must remain owned by Agent provisioning"
        );
    }
    assert!(!composition.contains("use agent_provisioning::*;"));
    assert!(!provisioning.contains("use super::*;"));
    assert!(!composition.contains("struct RootAgyProvisioner"));
    assert!(agy.contains("struct RootAgyProvisioner"));
    assert!(!agy.contains("use super::*;"));
    assert!(!provisioning.contains("fn validate_owned_directory("));
    assert!(secure_path.contains("fn validate_owned_directory("));
    assert!(
        provisioning.lines().count() <= 1_400,
        "agent provisioning grew beyond its reviewable product boundary"
    );
    assert!(
        agy.lines().count() <= 300,
        "Antigravity provisioning grew beyond its reviewable product boundary"
    );
}
