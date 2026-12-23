//! What the command says of its own build.

#![allow(clippy::unwrap_used)]

use std::process::Command;

/// Between releases the workspace carries a development version, so that a
/// build of it does not say it is the release. The release workflow relies
/// on the same thing: it checks each wheel by what the command prints.
#[test]
fn the_command_prints_the_workspace_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_core-memory"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        concat!("core-memory ", env!("CARGO_PKG_VERSION"), "\n")
    );
}

/// Claude Code keeps an installed plugin as it is until the plugin's own
/// version changes. So a release gives the plugin its version, or whoever
/// installed it is never given a skill or a hook that changed since. Between
/// releases the plugin keeps the version it was last given.
#[test]
fn a_release_gives_the_plugin_its_version() {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins/claude-code/.claude-plugin/plugin.json");
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(manifest).unwrap()).unwrap();
    let plugin = manifest["version"].as_str().unwrap();
    let workspace = env!("CARGO_PKG_VERSION");
    if workspace.ends_with("-dev") {
        assert!(!plugin.ends_with("-dev"), "{plugin}");
    } else {
        assert_eq!(plugin, workspace);
    }
}
