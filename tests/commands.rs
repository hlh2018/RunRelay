use std::process::Command;

const PROGRAMS: [(&str, &str); 3] = [
    ("runrelay", env!("CARGO_BIN_EXE_runrelay")),
    ("runrelay-agent", env!("CARGO_BIN_EXE_runrelay-agent")),
    (
        "runrelay-bootstrap",
        env!("CARGO_BIN_EXE_runrelay-bootstrap"),
    ),
];

#[test]
fn reports_version_and_local_platform() {
    for (name, exe) in PROGRAMS {
        let version = Command::new(exe).arg("--version").output().unwrap();
        assert!(version.status.success());
        assert!(version.stderr.is_empty());
        assert_eq!(
            String::from_utf8(version.stdout).unwrap().trim(),
            format!("{name} {}", env!("CARGO_PKG_VERSION"))
        );
        let json = Command::new(exe).args(["--json", "info"]).output().unwrap();
        assert!(json.status.success());
        assert!(json.stderr.is_empty());
        let report: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        assert_eq!(report["name"], name);
        assert_eq!(report["version"], env!("CARGO_PKG_VERSION"));
        let info = Command::new(exe).arg("info").output().unwrap();
        assert!(info.status.success());
        let text = String::from_utf8(info.stdout).unwrap();
        assert!(text.contains(&format!("{name} {}", env!("CARGO_PKG_VERSION"))));
        assert!(text.contains(&format!("os={}", std::env::consts::OS)));
        assert!(text.contains(&format!("arch={}", std::env::consts::ARCH)));
    }
}

#[test]
fn no_arguments_shows_help_and_invalid_arguments_fail() {
    for (_, exe) in PROGRAMS {
        let help = Command::new(exe).output().unwrap();
        assert!(help.status.success());
        assert!(String::from_utf8_lossy(&help.stdout).contains("Usage:"));
        for args in [vec!["unknown"], vec!["info", "unexpected"]] {
            let output = Command::new(exe).args(args).output().unwrap();
            assert_eq!(output.status.code(), Some(2));
            assert!(!output.stderr.is_empty());
        }
    }
}
