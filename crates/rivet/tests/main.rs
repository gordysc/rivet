//! Desktop app integration tests compiled into a single binary.
//!
//! Linking every file under `crates/rivet/tests/` into one target avoids linking the full Rune UI
//! dependency graph once per test file. When adding a new `.rs` file to `crates/rivet/tests/`,
//! list it below; [`every_test_file_is_registered`] fails if any file is omitted.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// Declares each integration test module and records its name so
/// [`every_test_file_is_registered`] can check for unregistered `.rs` files in `tests/`.
macro_rules! register_test_modules {
    ($($name:ident),+ $(,)?) => {
        $(
            /// Integration test suite module.
            mod $name;
        )+

        /// File stems compiled into this integration test binary.
        const REGISTERED_MODULES: &[&str] = &[$(stringify!($name)),+];
    };
}

register_test_modules!(
    actions,
    activity_threads,
    app_updates_and_links,
    apps,
    attach,
    blocks,
    bookmarks,
    cache,
    canvases,
    details_profiles,
    emoji,
    files,
    find,
    groups,
    later,
    link_previews,
    lists,
    mcp,
    message_actions,
    notifications,
    people,
    scenes,
    sidebar,
    status,
    workspace_settings,
);

/// Verifies that every `.rs` file in `crates/rivet/tests/` (other than `main.rs`) is registered
/// in this binary, so a newly added test file cannot be silently skipped under `autotests = false`.
#[test]
fn every_test_file_is_registered() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let registered: BTreeSet<&str> = REGISTERED_MODULES.iter().copied().collect();
    let mut missing = Vec::new();

    for entry in fs::read_dir(&dir).expect("crates/rivet/tests directory exists") {
        let path = entry.expect("test directory entry is readable").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem != "main" && !registered.contains(stem) {
            missing.push(stem.to_owned());
        }
    }

    missing.sort();
    assert!(missing.is_empty(), "Add these test modules to `register_test_modules!` in crates/rivet/tests/main.rs: {missing:?}",);
}
