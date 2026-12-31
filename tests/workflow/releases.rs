use super::*;

#[test]
fn agent_status_and_release_identity_are_separate_from_tls() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    pair(root);
    let node = Node::start(root);
    let version = success(node.call(root, &["agent", "version"]));
    assert_eq!(version["version"], env!("CARGO_PKG_VERSION"));
    let info = success(node.call(root, &["agent", "status"]));
    assert_eq!(info["running"], 0);
    assert!(info["update"].is_null());
    let key = root.join(".runrelay/client/release.key");
    success(cli(root, &["agent", "keygen"]));
    let original = fs::read(&key).unwrap();
    assert!(!cli(root, &["agent", "keygen"]).status.success());
    assert_eq!(original, fs::read(key).unwrap());
    assert!(!node.call(root, &["agent", "rollback"]).status.success());
    assert!(!root.join(".runrelay/agent/release.key").exists());
}

#[test]
fn cache_copies_verified_content_and_rejects_poisoned_entries() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    pair(root);
    project(root);
    let node = Node::start(root);
    fs::write(root.join("sample.dll"), b"fake asset").unwrap();
    let run = |id: &str| {
        success(node.call(
            root,
            &[
                "run",
                id,
                "--bin",
                "relay-demo",
                "--asset",
                "sample.dll",
                "--input",
                "sample.txt",
            ],
        ));
        success(node.call(root, &["inspect", id]))
    };
    let first = run("seed");
    assert_eq!(first["cache"]["hits"], 0);
    let base = root.join(".runrelay/agent");
    let sha = first["manifest"]["files"][1]["sha256"].as_str().unwrap();
    fs::write(base.join("jobs/seed/work/sample.dll"), b"changed").unwrap();
    let second = run("reuse");
    assert_eq!(second["cache"]["hits"], 2);
    assert_eq!(
        fs::read(base.join("jobs/reuse/work/sample.dll")).unwrap(),
        fs::read(root.join("sample.dll")).unwrap()
    );
    fs::write(base.join("cache").join(sha), b"invalid").unwrap();
    assert_eq!(run("repair")["cache"]["hits"], 1);
    assert!(
        !base
            .join("cache")
            .join(first["manifest"]["files"][2]["sha256"].as_str().unwrap())
            .exists()
    );
    fs::write(root.join("sample.dll"), b"new asset").unwrap();
    assert_eq!(run("changed")["cache"]["hits"], 1);
    for id in ["seed", "reuse", "repair", "changed"] {
        success(node.call(root, &["wait", id]));
    }
}

#[test]
fn jobs_queue_on_budget_without_duplicate_execution() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    pair(root);
    let exe = projects::adapter(root, "v1");
    fs::write(root.join("case.txt"), "queue").unwrap();
    fs::write(
        root.join(".runrelay/agent/limits.json"),
        br#"{"max_jobs":1}"#,
    )
    .unwrap();
    let node = Node::start(root);
    let start = |id: &str, mode: &str| {
        success(node.call(
            root,
            &[
                "run",
                id,
                "--exe",
                exe.to_str().unwrap(),
                "--input",
                "case.txt",
                "--",
                mode,
            ],
        ))
    };
    // Keep the slot occupied until after the queue and live policy checks.
    assert_eq!(start("first", "wait")["status"], "running");
    let second = start("second", "receipt");
    assert_eq!(second["status"], "queued");
    assert!(second["started_at_ms"].is_null());
    assert_eq!(success(node.call(root, &["submit", "second"])), second);
    success(node.call(
        root,
        &["agent", "config", "set", "--job-retention-days", "90"],
    ));
    let status = success(node.call(root, &["agent", "status"]));
    assert_eq!(status["job_retention_days"], 90);
    assert_eq!(status["running"], 1);
    assert_eq!(status["queued"], 1);
    projects::publish(
        &root.join(".runrelay/agent/jobs/first/work"),
        "response.txt",
        "done",
    );
    let first = success(node.call(root, &["wait", "first"]));
    let second = success(node.call(root, &["wait", "second"]));
    assert!(second["started_at_ms"].as_u64() >= first["finished_at_ms"].as_u64());
    assert_eq!(success(node.call(root, &["submit", "second"])), second);
}

#[test]
fn expired_logs_keep_lengths_and_results() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    pair(root);
    project(root);
    let node = Node::start(root);
    let report = success(node.call(root, &["agent", "status"]));
    assert_eq!(report["max_jobs"], 4);
    assert_eq!(report["log_retention_days"], Value::Null);
    success(node.call(
        root,
        &[
            "run",
            "aged",
            "--bin",
            "relay-demo",
            "--input",
            "sample.txt",
        ],
    ));
    let mut state = success(node.call(root, &["wait", "aged"]));
    let before = success(node.call(root, &["inspect", "aged"]));
    drop(node);
    let home = root.join(".runrelay/agent");
    let job = home.join("jobs/aged");
    state["finished_at_ms"] = json!(100);
    fs::write(job.join("state.json"), state.to_string()).unwrap();
    fs::write(job.join("work/custom.log"), "mine").unwrap();
    drop(Node::start(root));
    assert!(job.join("stdout.log").is_file());
    fs::write(home.join("limits.json"), r#"{"log_retention_days":7}"#).unwrap();
    let node = Node::start(root);
    let after = success(node.call(root, &["inspect", "aged"]));
    assert_eq!(after["logs_expired"], true);
    assert_eq!(
        after["logs"]["stdout"]["size"],
        before["logs"]["stdout"]["size"]
    );
    assert!(after["logs"]["stdout"]["unread_bytes"].is_null());
    for name in ["stdout.log", "stderr.log"] {
        assert!(!job.join(name).exists());
    }
    assert!(job.join("work/custom.log").is_file());
    let log = node.call(root, &["logs", "aged"]);
    assert!(String::from_utf8_lossy(&log.stderr).contains("logs expired"));
    assert_eq!(success(node.call(root, &["submit", "aged"])), state);
    success(node.call(root, &["fetch", "aged"]));
}

#[test]
fn cleanup_requires_full_verified_fetch_and_preserves_cache_and_logs() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    pair(root);
    project(root);
    let home = root.join(".runrelay/agent");
    fs::write(home.join("limits.json"), r#"{"fetched_retention_days":7}"#).unwrap();
    let node = Node::start(root);
    for id in ["saved", "pending", "fresh"] {
        success(node.call(
            root,
            &["run", id, "--bin", "relay-demo", "--input", "sample.txt"],
        ));
        success(node.call(root, &["wait", id]));
    }
    let info = success(node.call(root, &["inspect", "saved"]));
    let sha = info["manifest"]["files"][0]["sha256"].as_str().unwrap();
    let file = info["results"][0]["name"].as_str().unwrap();
    let saved = home.join("jobs/saved");
    let work = saved.join("work");
    let program = work.join(format!("relay-demo{}", std::env::consts::EXE_SUFFIX));
    assert!(program.is_file());
    fs::write(work.join("custom.log"), "other").unwrap();
    let conflict = root.join("blocked").join(file);
    fs::create_dir_all(conflict.parent().unwrap()).unwrap();
    fs::write(conflict, "different").unwrap();
    assert!(
        !node
            .call(root, &["fetch", "pending", "--out", "blocked"])
            .status
            .success()
    );
    assert!(!home.join("jobs/pending/fetched.json").exists());
    let fetch = success(node.call(root, &["fetch", "saved"]));
    assert!(fetch["fetched_at_ms"].is_number());
    assert_eq!(
        success(node.call(root, &["fetch", "saved"]))["fetched_at_ms"],
        fetch["fetched_at_ms"]
    );
    success(node.call(root, &["fetch", "fresh"]));
    drop(node);
    for id in ["saved", "pending", "fresh"] {
        let path = home.join("jobs").join(id).join("state.json");
        let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        state["finished_at_ms"] = json!(100);
        fs::write(path, state.to_string()).unwrap();
    }
    let path = saved.join("fetched.json");
    let mut receipt: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    receipt["at"] = json!(101);
    fs::write(path, receipt.to_string()).unwrap();
    let node = Node::start(root);
    let expired = success(node.call(root, &["inspect", "saved"]));
    assert_eq!(expired["files_expired"], true);
    assert_eq!(expired["results"], info["results"]);
    assert_eq!(expired["logs_expired"], false);
    assert!(saved.join("stdout.log").is_file() && saved.join("stderr.log").is_file());
    assert!(work.join("custom.log").is_file());
    assert!(!work.join("inputs/sample.txt").exists());
    assert!(!work.join("outputs").join(file).exists());
    assert!(!program.exists());
    assert!(home.join("cache").join(sha).is_file());
    assert!(!node.call(root, &["fetch", "saved"]).status.success());
    assert_eq!(
        success(node.call(root, &["submit", "saved"]))["status"],
        "succeeded"
    );
    for id in ["pending", "fresh"] {
        assert!(
            home.join("jobs")
                .join(id)
                .join("work/outputs")
                .join(file)
                .is_file()
        );
    }
}

#[test]
fn executable_contains_a_release_marker() {
    let bytes = fs::read(AGENT).unwrap();
    let marker = concat!("RUNRELAY_AGENT_RELEASE:", env!("CARGO_PKG_VERSION"), "\0").as_bytes();
    assert!(bytes.windows(marker.len()).any(|b| b == marker));
}
