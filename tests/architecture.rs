//! The direction of dependencies, between the crates of the workspace and
//! between the modules of the app. Test code is not checked: it may reach
//! anything to set up a case.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use syn::visit::Visit;

/// The workspace crates each crate may depend on, outside its
/// dev-dependencies. pathos-core comes first and depends on nothing, so the
/// Lean model is its whole specification (ADR 3). pathos-dsp knows nothing of
/// the project (ADR 38), and neither does pathos-assets (ADR 40).
/// pathos-folder is where the hashes of the project and the files of
/// pathos-assets meet, so the core and the render read no files.
const CRATES: &[(&str, &[&str])] = &[
    ("pathos-core", &[]),
    ("pathos-dsp", &[]),
    ("pathos-assets", &[]),
    ("pathos-render", &["pathos-core", "pathos-dsp"]),
    (
        "pathos-folder",
        &["pathos-assets", "pathos-core", "pathos-render"],
    ),
    ("pathos-measure", &["pathos-core", "pathos-render"]),
    // The rules for live plugins: who starts them and what they are sent.
    // It starts nothing, so the window and pathos-plugins may use it, and no
    // agent can (ADR 41).
    ("pathos-live", &["pathos-core"]),
    // It plays live plugins through a link, and starts no process.
    (
        "pathos-playback",
        &["pathos-core", "pathos-plugin-ipc", "pathos-render"],
    ),
    ("pathos-plugin-ipc", &[]),
    ("pathos-plugin-host", &["pathos-plugin-ipc"]),
    // It starts processes, so only the window may use it, and no agent can
    // (ADR 41). The tests with the real host are in pathos-plugin-host.
    (
        "pathos-plugins",
        &[
            "pathos-assets",
            "pathos-core",
            "pathos-folder",
            "pathos-live",
            "pathos-plugin-ipc",
            "pathos-render",
        ],
    ),
    // Only the tests of pathos-plugin-host use it, so it is never shipped.
    ("pathos-test-plugin", &[]),
    ("pathos-reaper", &["pathos-core", "pathos-render"]),
    // Only `pathos-mcp` uses the folder, and passes what it reads in. The
    // window passes its check in.
    (
        "pathos-agent",
        &["pathos-core", "pathos-folder", "pathos-measure"],
    ),
    // Pure Silon Feature for the window: no gpui, no tokio, no IO.
    (
        "pathos-window",
        &["pathos-core", "pathos-live", "pathos-render"],
    ),
    (
        "pathos",
        &[
            "pathos-agent",
            "pathos-assets",
            "pathos-core",
            "pathos-folder",
            "pathos-live",
            "pathos-playback",
            "pathos-plugins",
            "pathos-render",
            "pathos-window",
        ],
    ),
];

/// Crates that `pathos-window` must never depend on (Silon `<app>-core` rule:
/// pure TEA state and update without gpui or tokio).
const WINDOW_FORBIDDEN: &[&str] = &[
    "gpui",
    "silon-gpui",
    "silon-ui",
    "silon-introspect",
    "tokio",
];

/// The crates that may depend on each crate that binds a plugin format, also
/// in their tests. Only pathos-plugin-host loads plugins, in a process of its
/// own (ADR 41), and only the test plugin is one.
const PLUGIN_FORMATS: &[(&str, &[&str])] = &[
    ("clack-host", &["pathos-plugin-host"]),
    ("clack-plugin", &["pathos-test-plugin"]),
    (
        "clack-extensions",
        &["pathos-plugin-host", "pathos-test-plugin"],
    ),
];

/// The window systems that a crate may use directly, also in its tests, and
/// the crates that may: the plugin host, which opens a plugin's window in
/// its process, and the test plugin, whose window it opens (ADR 41).
const WINDOW_SYSTEMS: &[&str] = &["x11rb", "objc2-app-kit"];
const PLUGIN_WINDOWS: &[&str] = &["pathos-plugin-host", "pathos-test-plugin"];

/// The modules of the app, lowest layer first. A module may use the modules
/// of the layers before its own, never those of its own layer or later ones;
/// `main.rs` is above all of them.
const LAYERS: &[&[&str]] = &[
    // Plain Rust, with no window: their tests run without one.
    &["file", "live"],
    &["controller", "theme"],
    // The Silon runner and the views that gpui draws.
    &["agent", "plugin_panel", "runner"],
    &["view"],
];

/// The modules that use gpui. The others are plain Rust, so their tests need
/// no window.
const VIEWS: &[&str] = &["agent", "plugin_panel", "runner", "theme", "view"];

/// Uses of `main.rs` from a module that are allowed: none, since views
/// dispatch actions via Silon's `Dispatcher`.
const ROOT_ITEMS: &[(&str, &str)] = &[];

#[test]
fn crates_depend_only_on_the_crates_below_them() {
    let metadata = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert!(
        metadata.status.success(),
        "cargo metadata: {}",
        String::from_utf8_lossy(&metadata.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&metadata.stdout).unwrap();
    let allowed: BTreeMap<&str, &[&str]> = CRATES.iter().copied().collect();
    let mut problems = Vec::new();
    for package in metadata["packages"].as_array().into_iter().flatten() {
        let name = package["name"].as_str().unwrap_or_default();
        let Some(allowed) = allowed.get(name) else {
            problems.push(format!(
                "{name} is not in CRATES in tests/architecture.rs; add it with the workspace crates it may use"
            ));
            continue;
        };
        for dependency in package["dependencies"].as_array().into_iter().flatten() {
            let to = dependency["name"].as_str().unwrap_or_default();
            let users = PLUGIN_FORMATS.iter().find(|(format, _)| *format == to);
            if users.is_some_and(|(_, users)| !users.contains(&name)) {
                problems.push(format!(
                    "{name} depends on {to}, which binds a plugin format. Only pathos-plugin-host loads plugins (ADR 41): \
                     put the code there, and reach it through pathos-plugin-ipc"
                ));
            }
            if WINDOW_SYSTEMS.contains(&to) && !PLUGIN_WINDOWS.contains(&name) {
                problems.push(format!(
                    "{name} depends on {to}, a window system. Only pathos-plugin-host opens a plugin's window, in its \
                     own process (ADR 41), and gpui draws the app's: ask the host through pathos-plugin-ipc"
                ));
            }
            if name == "pathos-window" && WINDOW_FORBIDDEN.contains(&to) {
                problems.push(format!(
                    "pathos-window depends on {to}. pathos-window is a pure Silon Feature crate: \
                     keep gpui, silon-gpui, silon-ui, silon-introspect and tokio in the root pathos crate"
                ));
            }
            if dependency["kind"].as_str() == Some("dev") {
                continue;
            }
            if name == "pathos-core" {
                problems.push(format!(
                    "pathos-core depends on {to}. pathos-core stays dependency-free so that the Lean model is its whole \
                     specification (ADR 3): put the code that needs {to} in pathos-render, pathos-agent or a new crate above the core"
                ));
            } else if to.starts_with("pathos") && !allowed.contains(&to) {
                problems.push(format!(
                    "{name} depends on {to}, which CRATES in tests/architecture.rs does not allow. Move what both need into a \
                     crate below them, or let the caller pass it in; do not add the edge to CRATES if it makes a cycle"
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn app_modules_use_only_lower_layers() {
    let (unknown, violations) = check(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    assert!(
        unknown.is_empty(),
        "These modules of the app are not in LAYERS in tests/architecture.rs: {unknown:?}.\n\
         Put each in the lowest layer that holds everything it uses."
    );
    let new: Vec<_> = violations.iter().map(|v| v.message.as_str()).collect();
    assert!(
        new.is_empty(),
        "{} uses break the layers of the app:\n  {}\n\n\
         A module may use only modules in lower layers (LAYERS in tests/architecture.rs), and only the views in VIEWS \
         may use gpui. Fix the design, not the check: move what both modules need into a lower module, such as the \
         colors into theme.rs, or let the caller pass it in. Move drawing to main.rs or a view; layout returns rects.",
        new.len(),
        new.join("\n  ")
    );
}

#[test]
fn the_check_reports_uses_of_higher_layers_and_gpui_and_ignores_tests() {
    let src = std::env::temp_dir().join(format!("pathos-architecture-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&src);
    std::fs::create_dir_all(&src).unwrap();
    let write = |name: &str, text: &str| std::fs::write(src.join(name), text).unwrap();
    write(
        "main.rs",
        "mod agent;\nmod controller;\nmod file;\nmod live;\nmod theme;\nconst TEXT: u32 = 0;\n",
    );
    write("agent.rs", "use crate::TEXT;\nuse crate::theme::MONO;\n");
    write(
        "file.rs",
        "pub struct Saved;\nfn up() { crate::controller::Controller::default(); }\n#[cfg(test)]\nmod tests { use crate::agent::Card; }\n",
    );
    write("controller.rs", "use gpui::Div;\n");
    for name in ["live.rs", "theme.rs"] {
        write(name, "");
    }
    let (unknown, violations) = check(&src);
    let _ = std::fs::remove_dir_all(&src);
    assert!(unknown.is_empty(), "{unknown:?}");
    let found: BTreeSet<_> = violations
        .iter()
        .map(|v| (v.from.as_str(), v.item.as_str()))
        .collect();
    assert_eq!(
        found,
        BTreeSet::from([
            ("agent", "TEXT"),
            ("file", "controller"),
            ("controller", "gpui"),
        ]),
    );
}

/// A use that points up or sideways: the module, the item or module it uses,
/// and a message with its place.
struct Violation {
    from: String,
    item: String,
    message: String,
}

/// Modules missing from LAYERS, and each use that breaks the layers.
fn check(src: &Path) -> (BTreeSet<String>, Vec<Violation>) {
    let mut rank = BTreeMap::new();
    for (index, layer) in LAYERS.iter().enumerate() {
        for module in *layer {
            assert!(
                rank.insert(*module, index).is_none(),
                "{module} is in LAYERS twice"
            );
        }
    }
    let root = parse(&src.join("main.rs"));
    let modules: BTreeSet<String> = root
        .items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Mod(module) if !is_test_only(&module.attrs) => {
                Some(module.ident.to_string())
            }
            _ => None,
        })
        .collect();
    let unknown = modules
        .iter()
        .filter(|module| !rank.contains_key(module.as_str()))
        .cloned()
        .collect();
    let mut violations = Vec::new();
    for module in &modules {
        let file = src.join(format!("{module}.rs"));
        let mut uses = Uses::default();
        uses.visit_file(&parse(&file));
        for (path, line) in uses.paths {
            let at = format!("src/{module}.rs:{line}");
            let mut found = |item: &str, why: String| {
                violations.push(Violation {
                    from: module.clone(),
                    item: item.to_string(),
                    message: format!("{at}: `{module}` uses `{}`, {why}", path.join("::")),
                });
            };
            match path.first().map(String::as_str) {
                Some("gpui") if !VIEWS.contains(&module.as_str()) => {
                    found(
                        "gpui",
                        "but only the views in VIEWS draw with gpui".to_string(),
                    );
                }
                Some("crate") => {
                    let Some(second) = path.get(1) else { continue };
                    if modules.contains(second) {
                        let allowed = match (rank.get(module.as_str()), rank.get(second.as_str())) {
                            (Some(from), Some(to)) => to < from,
                            _ => true,
                        };
                        if !allowed {
                            found(
                                second,
                                format!("which is not in a lower layer than `{module}`"),
                            );
                        }
                    } else if !ROOT_ITEMS.contains(&(module.as_str(), second.as_str())) {
                        found(
                            second,
                            "which belongs to main.rs, above every module".to_string(),
                        );
                    }
                }
                _ => {}
            }
        }
    }
    (unknown, violations)
}

fn parse(file: &Path) -> syn::File {
    let text = std::fs::read_to_string(file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    syn::parse_file(&text).unwrap_or_else(|e| panic!("{}: {e}", file.display()))
}

/// Whether an item is compiled only for tests: `#[cfg(test)]`, or a `cfg`
/// whose condition requires `test`, such as `cfg(all(test, unix))`.
fn is_test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr.meta.require_list().is_ok_and(|list| {
                let condition = list.tokens.to_string().replace(' ', "");
                condition == "test"
                    || condition.starts_with("all(")
                        && condition.split([',', '(', ')']).any(|part| part == "test")
            })
    })
}

/// Every path a file names outside test code, each `use` flattened into
/// one path per name, with its line.
#[derive(Default)]
struct Uses {
    paths: Vec<(Vec<String>, usize)>,
}

impl Uses {
    fn flatten(&mut self, tree: &syn::UseTree, prefix: Vec<String>) {
        let with = |segment: String| {
            let mut path = prefix.clone();
            path.push(segment);
            path
        };
        match tree {
            syn::UseTree::Path(path) => self.flatten(&path.tree, with(path.ident.to_string())),
            syn::UseTree::Name(name) => {
                let ident = name.ident.to_string();
                let line = name.ident.span().start().line;
                let path = if ident == "self" { prefix } else { with(ident) };
                self.paths.push((path, line));
            }
            syn::UseTree::Rename(rename) => {
                let line = rename.ident.span().start().line;
                self.paths.push((with(rename.ident.to_string()), line));
            }
            syn::UseTree::Glob(glob) => {
                self.paths
                    .push((prefix, glob.star_token.spans[0].start().line));
            }
            syn::UseTree::Group(group) => {
                for tree in &group.items {
                    self.flatten(tree, prefix.clone());
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for Uses {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        let attrs = match item {
            syn::Item::Const(i) => &i.attrs,
            syn::Item::Enum(i) => &i.attrs,
            syn::Item::Fn(i) => &i.attrs,
            syn::Item::Impl(i) => &i.attrs,
            syn::Item::Mod(i) => &i.attrs,
            syn::Item::Static(i) => &i.attrs,
            syn::Item::Struct(i) => &i.attrs,
            syn::Item::Use(i) => &i.attrs,
            _ => return syn::visit::visit_item(self, item),
        };
        if !is_test_only(attrs) {
            syn::visit::visit_item(self, item);
        }
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.flatten(&item.tree, Vec::new());
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        if segments.len() > 1 {
            let line = path.segments[0].ident.span().start().line;
            self.paths.push((segments, line));
        }
        syn::visit::visit_path(self, path);
    }
}
