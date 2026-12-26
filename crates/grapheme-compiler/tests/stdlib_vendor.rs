//! Packaging guard: vendored crate stdlib copies must match repo-root `stdlib/`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const MODULES: &[&str] = &[
    "strings", "lists", "maps", "encode", "url", "json", "http", "io", "sql", "csv", "yaml", "html",
];

fn crate_stdlib_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("stdlib")
}

fn workspace_stdlib_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../stdlib")
}

fn gr_names(dir: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let entries = fs::read_dir(dir).unwrap_or_else(|err| {
        panic!("read {}: {err}", dir.display());
    });
    for entry in entries {
        let entry = entry.expect("stdlib directory entry");
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("gr") {
            names.insert(
                path.file_name()
                    .expect("stdlib file name")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    names
}

fn workspace_canonical_stdlib_present(dir: &Path) -> bool {
    dir.join("strings.gr").is_file()
        && dir
            .parent()
            .map(|root| root.join("Cargo.toml").is_file() && root.join("crates").is_dir())
            .unwrap_or(false)
}

#[test]
fn vendored_stdlib_matches_workspace_canonical_sources() {
    let vendored_dir = crate_stdlib_dir();
    assert!(
        vendored_dir.is_dir(),
        "missing vendored stdlib directory {}",
        vendored_dir.display()
    );

    let expected: BTreeSet<String> = MODULES.iter().map(|name| format!("{name}.gr")).collect();
    let vendored_names = gr_names(&vendored_dir);
    assert_eq!(
        vendored_names, expected,
        "vendored stdlib/*.gr set must match the embedded RFC-0019 modules"
    );

    for name in MODULES {
        let vendored = vendored_dir.join(format!("{name}.gr"));
        assert!(
            vendored.is_file(),
            "missing vendored stdlib module {}",
            vendored.display()
        );
        let embedded = grapheme_compiler::resolve_stdlib_module(&format!("std::{name}"))
            .unwrap_or_else(|err| panic!("embedded std::{name}: {err}"));
        let vendored_bytes = fs::read(&vendored).expect("read vendored stdlib module");
        assert_eq!(
            embedded.source.as_bytes(),
            vendored_bytes.as_slice(),
            "embedded std::{name} must match vendored stdlib/{name}.gr"
        );
    }

    let workspace_dir = workspace_stdlib_dir();
    if !workspace_canonical_stdlib_present(&workspace_dir) {
        // Packaged crate builds unpack into target/package/, where repo-root
        // stdlib/ is absent. Skip the workspace equality check in that case.
        return;
    }

    let workspace_names = gr_names(&workspace_dir);
    assert_eq!(
        workspace_names, expected,
        "repo-root stdlib/*.gr set must match the vendored compiler crate copies"
    );

    for name in MODULES {
        let canonical = fs::read(workspace_dir.join(format!("{name}.gr")))
            .unwrap_or_else(|err| panic!("read canonical stdlib/{name}.gr: {err}"));
        let vendored = fs::read(vendored_dir.join(format!("{name}.gr")))
            .unwrap_or_else(|err| panic!("read vendored stdlib/{name}.gr: {err}"));
        assert_eq!(
            canonical, vendored,
            "vendored crates/grapheme-compiler/stdlib/{name}.gr drifted from repo-root stdlib/{name}.gr"
        );
    }
}
