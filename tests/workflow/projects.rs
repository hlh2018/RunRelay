use super::*;
use std::path::PathBuf;

pub(super) fn adapter(root: &Path, version: &str) -> PathBuf {
    let dir = root.join(version);
    fs::create_dir(&dir).unwrap();
    let exe = dir.join(format!("adapter{}", std::env::consts::EXE_SUFFIX));
    let status = Command::new("rustc")
        .env("TEST_RELEASE", version)
        .args(["--edition=2024", "tests/fixtures/service_adapter.rs", "-o"])
        .arg(&exe)
        .status()
        .unwrap();
    assert!(status.success());
    exe
}

fn submit(node: &Node, root: &Path, id: &str, exe: &Path, input: &str, mode: &str) -> PathBuf {
    fs::write(root.join("case.txt"), input).unwrap();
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
    ));
    root.join(".runrelay/agent/jobs").join(id).join("work")
}

// Publish the simulated service's files only when they are complete.
pub(super) fn publish(work: &Path, name: &str, contents: &str) {
    fs::write(work.join("pending"), contents).unwrap();
    fs::rename(work.join("pending"), work.join(name)).unwrap();
}

#[test]
fn same_named_inputs_and_program_revisions_are_isolated() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let v1 = adapter(root, "v1");
    let v2 = adapter(root, "v2");
    pair(root);
    let node = Node::start(root);
    let first = submit(&node, root, "a-1", &v1, "alpha", "wait");
    let other = submit(&node, root, "b-1", &v1, "beta", "wait");
    let latest = submit(&node, root, "a-2", &v2, "alpha", "wait");
    let previous = success(node.call(root, &["inspect", "a-1"]));
    assert_eq!(previous["state"]["status"], "running");
    assert!(previous["results"].is_null());
    let next = success(node.call(root, &["inspect", "a-2"]));
    assert_ne!(
        previous["manifest"]["files"][0]["sha256"],
        next["manifest"]["files"][0]["sha256"]
    );
    assert_eq!(
        previous["manifest"]["files"][1],
        next["manifest"]["files"][1]
    );
    for (work, id, ticket, result) in [
        (latest, "a-2", "v2:alpha", "new"),
        (other, "b-1", "v1:beta", "other"),
        (first, "a-1", "v1:alpha", "old"),
    ] {
        publish(&work, "response.txt", result);
        assert_eq!(
            success(node.call(root, &["wait", id]))["status"],
            "succeeded"
        );
        let image = fs::read_to_string(work.join("image.txt")).unwrap();
        let expected = work.join(format!("adapter{}", std::env::consts::EXE_SUFFIX));
        assert_eq!(Path::new(&image).file_name(), expected.file_name());
        assert_eq!(
            Path::new(&image).canonicalize().unwrap(),
            expected.canonicalize().unwrap()
        );
        let log = success(node.call(root, &["logs", id]));
        assert_eq!(
            log["text"],
            format!("accepted {ticket}\ncompleted {ticket}\n")
        );
        success(node.call(root, &["fetch", id]));
        let local = root
            .join(".runrelay/client/results")
            .join(id)
            .join("result.txt");
        assert_eq!(
            fs::read_to_string(local).unwrap(),
            format!("{ticket}:{result}")
        );
    }
    let completed = success(node.call(root, &["inspect", "a-1"]));
    assert_eq!(completed["manifest"], previous["manifest"]);
}

#[test]
fn receipt_only_and_waiting_adapter_expose_different_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exe = adapter(root, "v1");
    pair(root);
    let node = Node::start(root);
    submit(&node, root, "receipt", &exe, "same", "receipt");
    success(node.call(root, &["wait", "receipt"]));
    let receipt = success(node.call(root, &["inspect", "receipt"]));
    assert_eq!(receipt["state"]["exit_code"], 0);
    assert_eq!(receipt["results"], json!([]));
    assert_eq!(
        success(node.call(root, &["logs", "receipt"]))["text"],
        "accepted v1:same\n"
    );

    let work = submit(&node, root, "adapter", &exe, "same", "wait");
    let mut follower = program(CLIENT)
        .current_dir(root)
        .args([
            "--server", &node.addr, "logs", "adapter", "--stream", "both", "--follow", "--resume",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(follower.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
    let first = lines.next().unwrap();
    assert_eq!(first["stream"], "stdout");
    assert_eq!(first["text"], "accepted v1:same\n");
    assert_eq!(first["status"], "running");
    let message = "phase 1 [fixture text: submit another job]";
    publish(&work, "progress.txt", message);
    let progress = lines.next().unwrap();
    assert_eq!(progress["stream"], "stderr");
    assert_eq!(progress["text"], format!("{message}\n"));
    assert_eq!(progress["status"], "running");
    let during = success(node.call(root, &["inspect", "adapter"]));
    assert_eq!(during["state"]["status"], "running");
    assert!(during["results"].is_null());
    publish(&work, "response.txt", "verified");
    let rest = lines.collect::<Vec<_>>();
    assert!(follower.wait().unwrap().success());
    for stream in ["stdout", "stderr"] {
        assert!(
            rest.iter()
                .any(|e| e["stream"] == stream && e["status"] == "succeeded" && e["eof"] == true)
        );
    }
    let final_state = success(node.call(root, &["inspect", "adapter"]));
    assert_eq!(final_state["results"][0]["name"], "result.txt");
    assert_eq!(final_state["logs"]["stdout"]["unread_bytes"], 0);
    assert_eq!(final_state["logs"]["stderr"]["unread_bytes"], 0);
    assert_eq!(
        fs::read_dir(root.join(".runrelay/agent/jobs"))
            .unwrap()
            .count(),
        2
    );
    success(node.call(root, &["fetch", "adapter"]));
    assert_eq!(
        fs::read_to_string(root.join(".runrelay/client/results/adapter/result.txt")).unwrap(),
        "v1:same:verified"
    );
}

#[test]
fn io_v1_enforces_expected_results_without_solver_rules() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    pair(root);
    let node = Node::listen_with_env(
        root,
        "127.0.0.1:0",
        Stdio::inherit(),
        &[
            ("RUNRELAY_JOB_ID", "parent"),
            ("RUNRELAY_INPUT_FILE", "stale-input"),
            ("RUNRELAY_OUTPUT_FILE", "stale-output"),
        ],
    );
    fs::write(root.join("sample.txt"), "test").unwrap();
    let app = root.join(format!("echo{}", std::env::consts::EXE_SUFFIX));
    assert!(
        Command::new("rustc")
            .args(["--edition=2024", "tests/fixtures/program_io.rs"])
            .arg("-o")
            .arg(&app)
            .status()
            .unwrap()
            .success()
    );
    for bad in [
        "../x",
        "C:/x",
        "a//b",
        "outputs/../x",
        "a\\x",
        "/result",
        ".runrelay-part-0",
    ] {
        assert_eq!(
            cli(
                root,
                &["build", "unsafe", "--exe", CLIENT, "--expect-output", bad]
            )
            .status
            .code(),
            Some(1)
        );
    }
    success(node.call(
        root,
        &[
            "run",
            "io",
            "--exe",
            app.to_str().unwrap(),
            "--input",
            "sample.txt",
            "--expect-output",
            "answer.json",
        ],
    ));
    success(node.call(root, &["wait", "io"]));
    let fetched = success(node.call(root, &["fetch", "io"]));
    assert_eq!(fetched["files"][0]["name"], "answer.json");
    assert_eq!(
        fs::read(root.join(".runrelay/client/results/io/answer.json")).unwrap(),
        b"test"
    );
    fs::write(root.join("second.txt"), "second").unwrap();
    fs::write(root.join("config.json"), "{}").unwrap();
    let run = |id: &str, paths: &[&str]| {
        let mut args = vec!["run", id, "--exe", app.to_str().unwrap()];
        args.extend_from_slice(paths);
        success(node.call(root, &args));
        success(node.call(root, &["wait", id]));
        success(node.call(root, &["fetch", id]))
    };
    let many = run(
        "io-many",
        &[
            "--input",
            "sample.txt",
            "--input",
            "second.txt",
            "--expect-output",
            "first.txt",
            "--expect-output",
            "other.txt",
        ],
    );
    assert_eq!(many["files"].as_array().unwrap().len(), 2);
    let results = root.join(".runrelay/client/results");
    assert_eq!(
        fs::read(results.join("io-many/first.txt")).unwrap(),
        b"test"
    );
    assert_eq!(
        fs::read(results.join("io-many/other.txt")).unwrap(),
        b"second"
    );
    run(
        "io-config",
        &[
            "--input",
            "sample.txt",
            "--input",
            "config.json",
            "--expect-output",
            "nested/answer.json",
        ],
    );
    assert_eq!(
        fs::read(results.join("io-config/nested/answer.json")).unwrap(),
        b"test"
    );
    assert_eq!(run("io-empty", &[])["files"], json!([]));
    success(node.call(
        root,
        &[
            "run",
            "missing",
            "--exe",
            CLIENT,
            "--expect-output",
            "answer.json",
            "--",
            "info",
        ],
    ));
    let out = node.call(root, &["wait", "missing"]);
    assert_eq!(out.status.code(), Some(3));
    let state: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(state["exit_code"], 0);
    assert!(state["error"].as_str().unwrap().contains("answer.json"));
    let info = success(node.call(root, &["inspect", "missing"]));
    assert_eq!(info["manifest"]["expected_outputs"][0], "answer.json");
    assert_eq!(info["results"], json!([]));
    assert!(success(node.call(root, &["fetch", "missing"]))["fetched_at_ms"].is_null());
}
