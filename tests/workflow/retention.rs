use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

const DAY: u64 = 86_400_000;

fn age(path: &Path, field: &str, days: u64) {
    let mut record: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    record[field] = json!(now - days * DAY);
    fs::write(path, record.to_string()).unwrap();
}

fn configure(node: &Node, root: &Path, days: &str) -> Output {
    node.call(
        root,
        &["agent", "config", "set", "--job-retention-days", days],
    )
}

fn tree_program(root: &Path) -> std::path::PathBuf {
    let exe = root.join(format!("tree{}", std::env::consts::EXE_SUFFIX));
    assert!(
        Command::new("rustc")
            .args(["--edition=2024", "tests/fixtures/retention_tree.rs", "-o"])
            .arg(&exe)
            .status()
            .unwrap()
            .success()
    );
    exe
}

#[test]
#[cfg(windows)]
fn restart_keeps_unexpired_tree_then_reclaims_it_by_job_identity() {
    use std::time::{Duration, Instant};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    let exe = tree_program(root);
    let marker = root.join("pulse");
    let job = root.join(".runrelay/agent/jobs/resume");
    let node = Node::start(root);
    success(configure(&node, root, "30"));
    success(node.call(
        root,
        &[
            "run",
            "resume",
            "--exe",
            exe.to_str().unwrap(),
            "--",
            marker.to_str().unwrap(),
        ],
    ));
    let start = Instant::now();
    while !fs::metadata(&marker).is_ok_and(|m| m.len() > 0) {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(node);
    let next = Node::start(root);
    assert_eq!(
        success(next.call(root, &["status", "resume"]))["status"],
        "interrupted"
    );
    let count = || fs::metadata(&marker).unwrap().len();
    let earlier = count();
    std::thread::sleep(Duration::from_millis(400));
    assert!(count() > earlier);
    drop(next);
    age(&job.join("state.json"), "created_at_ms", 31);
    // A Windows handle in the working directory can briefly outlive the
    // process count reaching zero. Release it just after history is published.
    use std::os::windows::fs::OpenOptionsExt;
    let handle = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(3)
        .open(job.join("work/busy"))
        .unwrap();
    let history = job.parent().unwrap().join(".history/resume.json");
    let release = std::thread::spawn(move || {
        let start = Instant::now();
        while !history.exists() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(40));
        drop(handle);
    });
    let restarted = Node::start(root);
    release.join().unwrap();
    let stopped = count();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(count(), stopped);
    assert!(!job.exists());
    assert!(success(restarted.call(root, &["inspect", "resume"]))["job_expired_at_ms"].is_number());
}

#[test]
fn shortening_retention_stops_only_the_due_tree_and_skips_expired_waiters() {
    use std::time::{Duration, Instant};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    let exe = tree_program(root);
    let home = root.join(".runrelay/agent");
    let jobs = home.join("jobs");
    fs::write(home.join("limits.json"), r#"{"max_jobs":2}"#).unwrap();
    let node = Node::start(root);
    for id in ["old", "waiting"] {
        let manifest = success(cli(
            root,
            &[
                "build",
                id,
                "--exe",
                exe.to_str().unwrap(),
                "--",
                root.join(id).to_str().unwrap(),
            ],
        ));
        node.upload_prefix(root, &manifest, &fs::read(&exe).unwrap()[..512]);
    }
    drop(node);
    for id in ["old", "waiting"] {
        age(&jobs.join(id).join("state.json"), "created_at_ms", 8);
    }
    let node = Node::start(root);
    assert_eq!(
        success(node.call(root, &["submit", "old"]))["status"],
        "running"
    );
    assert_eq!(
        success(node.call(
            root,
            &[
                "run",
                "live",
                "--exe",
                exe.to_str().unwrap(),
                "--",
                root.join("live").to_str().unwrap()
            ]
        ))["status"],
        "running"
    );
    assert_eq!(
        success(node.call(root, &["submit", "waiting"]))["status"],
        "queued"
    );
    let until = |condition: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < Duration::from_secs(6), "timed out");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    until(&|| fs::metadata(root.join("old")).is_ok_and(|m| m.len() > 0));
    until(&|| fs::metadata(root.join("live")).is_ok_and(|m| m.len() > 0));
    success(configure(&node, root, "7"));
    until(&|| !jobs.join("old").exists() && !jobs.join("waiting").exists());
    let size = fs::metadata(root.join("old")).unwrap().len();
    let live = fs::metadata(root.join("live")).unwrap().len();
    for id in ["old", "waiting"] {
        let state = success(node.call(root, &["submit", id]));
        assert_eq!(state["status"], "interrupted");
        assert!(state["error"].as_str().unwrap().contains("expired"));
    }
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(fs::metadata(root.join("old")).unwrap().len(), size);
    assert!(fs::metadata(root.join("live")).unwrap().len() > live);
    assert!(!root.join("waiting").exists());
    let status = success(node.call(root, &["agent", "status"]));
    assert_eq!(status["running"], 1);
    assert_eq!(status["queued"], 0);
    fs::write(jobs.join("live/work/finish"), "ok").unwrap();
    success(node.call(root, &["wait", "live"]));
}

#[test]
fn local_settings_and_failed_remote_writes_preserve_the_last_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    let home = root.join(".runrelay/agent");
    let limits = home.join("limits.json");
    for (setting, expected) in [("null", 0), ("0", 0), ("14", 14), ("7", 7)] {
        fs::write(&limits, format!(r#"{{"job_retention_days":{setting}}}"#)).unwrap();
        let node = Node::start(root);
        let report = success(node.call(root, &["agent", "status"]));
        assert_eq!(report["job_retention_days"], expected);
        assert_eq!(report["retention_override"], false);
    }
    let node = Node::start(root);
    fs::write(&limits, b"bad administrator edit").unwrap();
    assert_eq!(configure(&node, root, "30").status.code(), Some(1));
    assert_eq!(fs::read(&limits).unwrap(), b"bad administrator edit");
    assert_eq!(
        success(node.call(root, &["agent", "status"]))["job_retention_days"],
        7
    );
    assert!(!home.join("jobs/.retention.json").exists());
}

#[test]
fn linked_limits_file_cannot_redirect_remote_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    let home = root.join(".runrelay/agent");
    let limits = home.join("limits.json");
    let outside = root.join("other.json");
    let original = r#"{"job_retention_days":90}"#;
    fs::write(&limits, original).unwrap();
    let node = Node::start(root);
    fs::hard_link(&limits, &outside).unwrap();
    assert_eq!(configure(&node, root, "7").status.code(), Some(1));
    assert_eq!(fs::read_to_string(&outside).unwrap(), original);
    assert_eq!(
        success(node.call(root, &["agent", "status"]))["job_retention_days"],
        90
    );
}

#[cfg(windows)]
#[test]
fn denied_migration_keeps_the_previous_settings_and_does_not_start_cleanup() {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    let home = root.join(".runrelay/agent");
    let limits = home.join("limits.json");
    let old = home.join("jobs/.retention.json");
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    let original = r#"{"fetched_retention_days":7}"#;
    fs::write(&limits, original).unwrap();
    fs::write(&old, r#"{"job_retention_days":30}"#).unwrap();
    let guard = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&limits)
        .unwrap();
    let mut child = program(AGENT)
        .current_dir(root)
        .args(["--json", "serve", "--listen", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    if !line.is_empty() {
        let _ = child.kill();
    }
    let out = child.wait_with_output().unwrap();
    assert!(line.is_empty());
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("limits.json"));
    assert!(old.is_file());
    assert_eq!(fs::read_to_string(&limits).unwrap(), original);
    drop(guard);
    let node = Node::start(root);
    assert_eq!(
        success(node.call(root, &["agent", "status"]))["job_retention_days"],
        30
    );
    assert!(!old.exists());
}

#[test]
fn override_migrates_once_before_cleanup_and_local_edits_survive() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    let home = root.join(".runrelay/agent");
    let limits = home.join("limits.json");
    let old = home.join("jobs/.retention.json");
    fs::create_dir_all(home.join("jobs")).unwrap();
    fs::write(
        &limits,
        r#"{"fetched_retention_days":7,"log_retention_days":null,"max_jobs":4,"cache_mib":4096}"#,
    )
    .unwrap();
    fs::write(&old, r#"{"job_retention_days":30}"#).unwrap();
    let node = Node::start(root);
    let status = |node: &Node| success(node.call(root, &["agent", "status"]));
    let current = status(&node);
    assert_eq!(current["job_retention_days"], 30);
    assert_eq!(current["retention_override"], false);
    assert!(!old.exists());
    let saved = || serde_json::from_slice::<Value>(&fs::read(&limits).unwrap()).unwrap();
    assert_eq!(
        saved(),
        json!({"max_jobs":4,"cache_mib":4096,"job_retention_days":30})
    );
    // An administrator may already have prepared the next restart's budgets.
    fs::write(
        &limits,
        r#"{"max_jobs":3,"cache_mib":64,"job_retention_days":30}"#,
    )
    .unwrap();
    let reply = success(configure(&node, root, "never"));
    assert_eq!(reply["max_jobs"], 4);
    assert_eq!(
        saved(),
        json!({"max_jobs":3,"cache_mib":64,"job_retention_days":0})
    );
    assert!(!old.exists());
    drop(node);
    let node = Node::start(root);
    let current = status(&node);
    assert_eq!(current["max_jobs"], 3);
    assert_eq!(current["cache_mib"], 64);
    assert_eq!(current["job_retention_days"], 0);
}

#[test]
fn interrupted_limits_write_recovers_before_migrating_disabled_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    let home = root.join(".runrelay/agent");
    let limits = home.join("limits.json");
    let backup = home.join("jobs/.limits.rollback");
    let old = home.join("jobs/.retention.json");
    fs::create_dir_all(home.join("jobs")).unwrap();
    fs::write(
        &limits,
        r#"{"max_jobs":1,"cache_mib":1,"job_retention_days":7}"#,
    )
    .unwrap();
    fs::write(
        &backup,
        r#"{"max_jobs":2,"cache_mib":55,"job_retention_days":90}"#,
    )
    .unwrap();
    fs::write(&old, r#"{"job_retention_days":null}"#).unwrap();
    let node = Node::start(root);
    let current = success(node.call(root, &["agent", "status"]));
    assert_eq!(current["max_jobs"], 2);
    assert_eq!(current["job_retention_days"], 0);
    let recovered: Value = serde_json::from_slice(&fs::read(&limits).unwrap()).unwrap();
    assert_eq!(recovered["job_retention_days"], 0);
    assert!(!old.exists() && !backup.exists());
    drop(node);
    fs::write(&limits, r#"{"job_retention_days":90}"#).unwrap();
    let node = Node::start(root);
    let current = success(node.call(root, &["agent", "status"]));
    assert_eq!(current["job_retention_days"], 90);
}

#[test]
fn pending_deletion_requires_history_and_never_reopens_the_id() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    let jobs = root.join(".runrelay/agent/jobs");
    let pending = jobs.join(".retiring-orphan");
    fs::create_dir_all(&pending).unwrap();
    fs::write(pending.join("data"), "keep").unwrap();
    let exe = progress_program(root);
    success(cli(
        root,
        &[
            "build",
            "orphan",
            "--exe",
            exe.to_str().unwrap(),
            "--",
            "1",
            "0",
            "0",
        ],
    ));
    let node = Node::start_with_stderr(root, Stdio::null());
    assert_eq!(
        node.call(root, &["submit", "orphan"]).status.code(),
        Some(1)
    );
    assert!(!jobs.join("orphan").exists());
    assert!(pending.join("data").is_file());
}

#[test]
fn links_in_application_data_block_retirement_and_preserve_the_target() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let exe = progress_program(root);
    pair(root);
    let node = Node::start(root);
    success(configure(&node, root, "30"));
    success(node.call(
        root,
        &[
            "run",
            "linked",
            "--exe",
            exe.to_str().unwrap(),
            "--",
            "1",
            "0",
            "2",
        ],
    ));
    assert_eq!(node.call(root, &["wait", "linked"]).status.code(), Some(3));
    drop(node);
    let job = root.join(".runrelay/agent/jobs/linked");
    age(&job.join("state.json"), "created_at_ms", 31);
    let outside = root.join("outside");
    let link = job.join("work/other");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep"), "unrelated").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    #[cfg(windows)]
    assert!(Command::new("powershell.exe")
        .args(["-NoProfile","-NonInteractive","-Command",
            "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:RR_LINK -Target $env:RR_TARGET | Out-Null"])
        .env("RR_LINK",&link).env("RR_TARGET",&outside)
        .status().unwrap().success());
    let node = Node::start_with_stderr(root, Stdio::null());
    assert!(job.join("work/outputs/diagnostic.txt").is_file());
    assert_eq!(fs::read(outside.join("keep")).unwrap(), b"unrelated");
    assert_eq!(
        success(node.call(root, &["inspect", "linked"]))["files_expired"],
        false
    );
    drop(node);
    #[cfg(windows)]
    fs::remove_dir(link).unwrap();
    #[cfg(unix)]
    fs::remove_file(link).unwrap();
    let _node = Node::start(root);
    assert!(!job.exists());
    assert!(outside.join("keep").exists());
}

#[test]
fn settings_are_live_persistent_and_do_not_widen_legacy_cleanup_on_upgrade() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    let node = Node::start(root);
    let status = |node: &Node| success(node.call(root, &["agent", "status"]));
    assert_eq!(status(&node)["job_retention_any_days"], true);
    assert_eq!(status(&node)["job_retention_days"], 0);
    assert_eq!(status(&node)["job_retention_basis"], "created_at_ms");
    let limits = root.join(".runrelay/agent/limits.json");
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&limits).unwrap()).unwrap(),
        json!({"max_jobs":4,"cache_mib":4096,"job_retention_days":0})
    );
    drop(node);
    let before =
        r#"{"max_jobs":2,"cache_mib":55,"fetched_retention_days":7,"log_retention_days":null}"#;
    fs::write(&limits, before).unwrap();
    let node = Node::start(root);
    assert_eq!(status(&node)["retention_mode"], "legacy");
    for (arg, want) in [
        ("1", json!(1)),
        ("7", json!(7)),
        ("0", json!(0)),
        ("90", json!(90)),
        ("never", json!(0)),
        ("100000", json!(100000)),
        ("null", json!(0)),
        ("14", json!(14)),
    ] {
        let reply = success(configure(&node, root, arg));
        assert_eq!(reply["job_retention_days"], want);
        let actual = status(&node);
        assert_eq!(actual["retention_mode"], "jobs");
        assert_eq!(actual["retention_override"], false);
        assert_eq!(actual["job_retention_days"], want);
        assert_eq!(actual["fetched_retention_days"], Value::Null);
        assert_eq!(actual["max_jobs"], 2);
        assert_eq!(actual["cache_mib"], 55);
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&limits).unwrap()).unwrap(),
            json!({"max_jobs":2,"cache_mib":55,"job_retention_days":want})
        );
    }
    for bad in ["-1", "1.5", "1d", "18446744073709551616"] {
        assert_eq!(configure(&node, root, bad).status.code(), Some(2), "{bad}");
    }
    drop(node);
    let node = Node::start(root);
    assert_eq!(status(&node)["job_retention_days"], 14);
    assert!(!root.join(".runrelay/agent/jobs/.retention.json").exists());
}

#[test]
fn request_age_controls_expiry_even_if_results_are_new_or_unfetched() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exe = progress_program(root);
    pair(root);
    let home = root.join(".runrelay/agent");
    let jobs = home.join("jobs");
    let node = Node::start(root);
    let cases = ["saved", "pending", "fresh", "changed", "invalid", "late"];
    for id in cases {
        success(node.call(
            root,
            &[
                "run",
                id,
                "--exe",
                exe.to_str().unwrap(),
                "--",
                "1",
                "0",
                "0",
            ],
        ));
        success(node.call(root, &["wait", id]));
        if id != "pending" {
            success(node.call(root, &["fetch", id]));
        }
    }
    let before = success(node.call(root, &["inspect", "saved"]));
    drop(node);
    for id in cases {
        age(
            &jobs.join(id).join("state.json"),
            "created_at_ms",
            if id == "fresh" { 10 } else { 365 },
        );
    }
    fs::write(jobs.join("changed/work/outputs/diagnostic.txt"), "modified").unwrap();
    fs::write(jobs.join("late/work/outputs/new.txt"), "not fetched").unwrap();
    let invalid = jobs.join("invalid/fetched.json");
    let mut receipt: Value = serde_json::from_slice(&fs::read(&invalid).unwrap()).unwrap();
    receipt["digest"] = json!("mismatch");
    fs::write(invalid, receipt.to_string()).unwrap();
    fs::create_dir_all(jobs.join("saved/work/custom/archive")).unwrap();
    fs::write(
        jobs.join("saved/work/custom/archive/notes.txt"),
        "temporary",
    )
    .unwrap();
    let node = Node::start(root);
    // Default retention is disabled, even for jobs older than a year.
    assert!(jobs.join("saved/work/custom/archive/notes.txt").exists());
    assert!(jobs.join("pending/work/outputs/diagnostic.txt").exists());
    success(configure(&node, root, "11"));
    drop(node);
    let node = Node::start(root);
    assert!(!jobs.join("saved").exists());
    for id in ["pending", "changed", "invalid", "late"] {
        assert!(!jobs.join(id).exists(), "{id}");
        assert_eq!(
            success(node.call(root, &["status", id]))["status"],
            "succeeded"
        );
    }
    assert!(jobs.join("fresh/work/outputs/diagnostic.txt").is_file());
    assert!(
        home.join("cache")
            .join(before["manifest"]["files"][0]["sha256"].as_str().unwrap())
            .is_file()
    );
    assert!(
        root.join(".runrelay/client/results/saved/diagnostic.txt")
            .is_file()
    );
    let history = success(node.call(root, &["inspect", "saved"]));
    assert!(history["job_expired_at_ms"].is_number());
    assert_eq!(history["files_expired"], true);
    assert_eq!(history["logs_expired"], true);
    assert_eq!(
        history["logs"]["stdout"]["size"],
        before["logs"]["stdout"]["size"]
    );
    assert_eq!(history["manifest_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(history["manifest"], Value::Null);
    assert_eq!(history["results"], Value::Null);
    for action in ["status", "wait", "submit"] {
        assert_eq!(
            success(node.call(root, &[action, "saved"])),
            history["state"]
        );
    }
    for action in ["fetch", "logs"] {
        let out = node.call(root, &[action, "saved"]);
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("expired"));
    }
    drop(node);
    // Simulate a crash after the rename and a partially completed tree removal.
    let pending = jobs.join(".retiring-saved");
    fs::create_dir_all(pending.join("work")).unwrap();
    fs::write(pending.join("work/leftover"), "temporary").unwrap();
    let node = Node::start(root);
    assert!(!pending.exists());
    assert_eq!(success(node.call(root, &["inspect", "saved"])), history);
    let manifest_path = root.join(".runrelay/client/packages/saved/manifest.json");
    let mut manifest = before["manifest"].clone();
    manifest["args"] = json!(["2", "0", "0"]);
    fs::write(manifest_path, manifest.to_string()).unwrap();
    assert_eq!(node.call(root, &["submit", "saved"]).status.code(), Some(1));
    assert!(!jobs.join("saved").exists());
}

#[test]
fn every_state_expires_from_creation_before_queue_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exe = progress_program(root);
    pair(root);
    let jobs = root.join(".runrelay/agent/jobs");
    fs::write(
        root.join(".runrelay/agent/limits.json"),
        r#"{"max_jobs":3,"job_retention_days":7}"#,
    )
    .unwrap();
    let node = Node::start(root);
    let status = success(node.call(root, &["agent", "status"]));
    assert_eq!(status["max_jobs"], 3);
    assert_eq!(status["job_retention_days"], 7);
    let cases = [
        "failed",
        "young",
        "interrupted",
        "running",
        "uploading",
        "queued",
    ];
    for id in cases {
        success(node.call(
            root,
            &[
                "run",
                id,
                "--exe",
                exe.to_str().unwrap(),
                "--",
                "1",
                "0",
                "7",
            ],
        ));
        assert_eq!(node.call(root, &["wait", id]).status.code(), Some(3));
    }
    drop(node);
    for id in cases {
        let path = jobs.join(id).join("state.json");
        if id != "young" && id != "failed" {
            let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            state["status"] = json!(id);
            state["finished_at_ms"] = Value::Null;
            state["exit_code"] = Value::Null;
            fs::write(&path, state.to_string()).unwrap();
        }
        age(&path, "created_at_ms", if id == "young" { 6 } else { 7 });
    }
    let node = Node::start(root);
    assert!(!jobs.join("failed").exists());
    assert_eq!(
        success(node.call(root, &["status", "failed"]))["status"],
        "failed"
    );
    for id in ["interrupted", "running", "uploading", "queued"] {
        assert!(!jobs.join(id).exists(), "{id}");
        let history = success(node.call(root, &["inspect", id]));
        assert_eq!(history["state"]["status"], "interrupted");
        assert_eq!(success(node.call(root, &["submit", id])), history["state"]);
        assert!(!jobs.join(id).exists());
    }
    assert!(jobs.join("young/stdout.log").exists());
    success(configure(&node, root, "0"));
    drop(node);
    age(&jobs.join("young/state.json"), "created_at_ms", 100);
    let node = Node::start(root);
    assert!(jobs.join("young/stdout.log").exists());
    success(configure(&node, root, "90"));
    drop(node);
    let _node = Node::start(root);
    assert!(!jobs.join("young").exists());
}

#[test]
fn live_limits_are_atomic_partial_and_persistent() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    let node = Node::start(root);
    let set = |args: &[&str]| node.call(root, &[&["agent", "config", "set"][..], args].concat());
    let status = success(set(&[
        "--max-jobs",
        "3",
        "--cache-mib",
        "0",
        "--job-retention-days",
        "7",
    ]));
    assert_eq!(status["max_jobs"], 3);
    assert_eq!(status["cache_mib"], 0);
    assert_eq!(status["job_retention_days"], 7);
    let limits = root.join(".runrelay/agent/limits.json");
    let before = fs::read(&limits).unwrap();
    for args in [
        &["--max-jobs", "0", "--job-retention-days", "1"][..],
        &["--max-jobs", "1025"],
        &["--cache-mib", "18446744073709551615"],
        &[],
    ] {
        assert!(!set(args).status.success());
        assert_eq!(fs::read(&limits).unwrap(), before);
    }
    let status = success(set(&["--cache-mib", "24"]));
    assert_eq!(status["max_jobs"], 3);
    assert_eq!(status["job_retention_days"], 7);
    drop(node);
    let node = Node::start(root);
    let status = success(node.call(root, &["agent", "status"]));
    assert_eq!(status["cache_mib"], 24);
    assert_eq!(status["max_jobs"], 3);
    assert_eq!(status["job_retention_days"], 7);
}
