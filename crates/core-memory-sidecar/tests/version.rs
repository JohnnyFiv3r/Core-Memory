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
