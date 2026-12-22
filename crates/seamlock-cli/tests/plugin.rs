//! `seamlock teams` installs its plugin on first use, with no opt-in.
#![cfg(unix)]

use std::process::Command;

#[test]
fn first_use_installs_the_plugin_without_an_opt_in() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_seamlock"))
        .args(["teams", "login"])
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .env("SEAMLOCK_TEAMS_DIST_URL", "http://127.0.0.1:1")
        .env_remove("SEAMLOCK_TEAMS_BIN")
        .env_remove("SEAMLOCK_TEAMS_BETA")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(err.contains("Installing seamlock-teams plugin"), "{err}");
    assert!(err.contains("failed to fetch plugin manifest"), "{err}");
}
