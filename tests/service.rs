#![cfg(windows)]

use serde_json::Value;
use std::{fs, process::Command};

fn agent() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_runrelay-agent"));
    cmd.env_remove("RUNRELAY_AGENT_HOME");
    cmd
}

#[test]
fn service_commands_and_read_only_status() {
    let help = agent().args(["service", "--help"]).output().unwrap();
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    for command in ["install", "uninstall", "start", "stop", "restart", "status"] {
        assert!(
            help.lines()
                .any(|l| l.split_whitespace().next() == Some(command))
        );
    }
    let status = agent()
        .args(["--json", "service", "status"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{:?}", status.stderr);
    assert!(status.stderr.is_empty());
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["name"], "RunRelayAgent");
    assert!(status["state"].is_string());
}

#[test]
fn service_install_checks_address_and_identity_before_registration() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("unpaired agent");
    for (address, exit, message) in [
        ("not-an-address", 2, "invalid value"),
        ("127.0.0.1:0", 2, "port"),
        ("127.0.0.1:7643", 1, "client.der"),
    ] {
        let output = agent()
            .arg("--home")
            .arg(&home)
            .args(["service", "install", "--listen", address, "--json"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(exit));
        assert!(output.stdout.is_empty());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert!(
            error["error"].as_str().unwrap().contains(message),
            "{error}"
        );
        assert!(!home.exists());
    }
}

const BOOT: &str = env!("CARGO_BIN_EXE_runrelay-bootstrap");
const AGENT: &str = env!("CARGO_BIN_EXE_runrelay-agent");

#[test]
fn bootstrap_is_a_distinct_service_only_program() {
    let out = Command::new(BOOT).arg("--help").output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("install") && text.contains("check"));
    for args in [
        &["serve"][..],
        &["updater", "apply"],
        &["updater", "probe"],
        &["service", "run"],
        &["init"],
    ] {
        let out = Command::new(BOOT).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
    }
    assert_ne!(fs::read(BOOT).unwrap(), fs::read(AGENT).unwrap());
    let out = agent().args(["updater", "probe"]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        format!("RunRelay updater v1 {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn bootstrap_check_is_read_only_and_detects_a_changed_slot() {
    use serde_json::json;
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("node with spaces");
    let control = home.join("updates/control");
    for dir in [&control, &home.join("updates/inbox"), &home.join("updater")] {
        fs::create_dir_all(dir).unwrap();
    }
    let installed = home.join("updater/runrelay-bootstrap.exe");
    fs::copy(BOOT, &installed).unwrap();
    fs::copy(AGENT, home.join("runrelay-agent.exe")).unwrap();
    fs::write(home.join("release.pub"), [3; 32]).unwrap();
    let check = || {
        Command::new(&installed)
            .arg("--home")
            .arg(&home)
            .args(["--json", "check"])
            .output()
            .unwrap()
    };
    let checked = || {
        let out = check();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let new = checked();
    assert_ne!(new["bootstrap"]["sha256"], new["agent"]["sha256"]);
    assert_eq!(new["agent"], new["updater"]);
    assert_eq!(new["initialized"], false);
    assert_eq!(fs::read_dir(&control).unwrap().count(), 0);
    let hash = format!("{:x}", Sha256::digest(fs::read(AGENT).unwrap()));
    let slot = control.join(format!("updater-{hash}.exe"));
    fs::copy(AGENT, &slot).unwrap();
    let state = control.join("state.json");
    let mut record = json!({
        "current":new["agent"], "previous":null, "updater":new["updater"],
        "bootstrap":new["agent"], "previous_updater":null, "challenge":"unchanged",
        "pending":false, "error":null
    });
    let original = record.to_string();
    fs::write(&state, &original).unwrap();
    let existing = checked();
    assert_eq!(existing["initialized"], true);
    assert_eq!(existing["bootstrap"], new["bootstrap"]);
    assert_eq!(fs::read_to_string(&state).unwrap(), original);
    let image = home.join("runrelay-agent.exe");
    fs::write(&image, b"half-written").unwrap();
    assert!(!check().status.success());
    record["pending"] = json!(true);
    fs::write(&state, record.to_string()).unwrap();
    assert_eq!(checked()["pending"], true);
    // Recovery requires a verified worker even if the main image is broken.
    fs::write(&slot, b"damaged").unwrap();
    assert!(!check().status.success());
    fs::copy(AGENT, &image).unwrap();
    fs::write(&state, &original).unwrap();
    assert!(!check().status.success());
    assert_eq!(fs::read_to_string(&state).unwrap(), original);
}
