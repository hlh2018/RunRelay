#![cfg(windows)]

use serde_json::Value;
use std::process::Command;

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
