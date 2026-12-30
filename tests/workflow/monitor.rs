use super::*;

#[test]
fn recovery_keeps_unrelated_jobs_available_and_preserves_damaged_records() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root);
    pair(root);
    let node = Node::start(root);
    success(node.call(
        root,
        &["run", "old", "--bin", "relay-demo", "--input", "sample.txt"],
    ));
    let done = success(node.call(root, &["wait", "old"]));
    drop(node);
    let jobs = root.join(".runrelay/agent/jobs");
    fs::create_dir(jobs.join("truncated")).unwrap();
    fs::write(jobs.join("truncated/state.json"), b"{").unwrap();
    fs::create_dir(jobs.join("mismatch")).unwrap();
    let mut wrong_id = done.clone();
    wrong_id["status"] = json!("running");
    let wrong = serde_json::to_vec(&wrong_id).unwrap();
    fs::write(jobs.join("mismatch/state.json"), &wrong).unwrap();
    success(cli(root, &["build", "mismatch", "--bin", "relay-demo"]));

    let report = root.join("startup.log");
    let node = Node::start_with_stderr(root, fs::File::create(&report).unwrap().into());
    let warnings: Vec<Value> = fs::read_to_string(&report)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for id in ["mismatch", "truncated"] {
        assert!(
            warnings
                .iter()
                .any(|w| w["id"] == id && w["warning"].is_string())
        );
        let output = node.call(root, &["status", id]);
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr).contains("unavailable"));
    }
    assert_eq!(
        node.call(root, &["submit", "mismatch"]).status.code(),
        Some(1)
    );
    assert_eq!(fs::read(jobs.join("truncated/state.json")).unwrap(), b"{");
    assert_eq!(fs::read(jobs.join("mismatch/state.json")).unwrap(), wrong);
    assert_eq!(success(node.call(root, &["status", "old"])), done);
    assert_eq!(
        success(node.call(root, &["fetch", "old"]))["files"][0]["name"],
        "report/copy.txt"
    );
    success(node.call(root, &["run", "new", "--bin", "relay-demo"]));
    assert_eq!(node.call(root, &["wait", "new"]).status.code(), Some(3));
}

#[test]
fn inspect_hands_off_without_submitting_or_consuming_data() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exe = progress_program(root);
    pair(root);
    let node = Node::start(root);
    let absent = node.call(root, &["inspect", "absent"]);
    assert_eq!(absent.status.code(), Some(1));
    assert!(!root.join(".runrelay/agent/jobs/absent").exists());

    let manifest = success(cli(
        root,
        &[
            "build",
            "transfer",
            "--exe",
            exe.to_str().unwrap(),
            "--",
            "1",
            "10",
            "7",
        ],
    ));
    success(node.call(root, &["submit", "transfer"]));
    assert_eq!(
        node.call(root, &["wait", "transfer"]).status.code(),
        Some(3)
    );
    let home = root.join(".runrelay/client");
    // Only the paired identity and job ID are necessary for a handoff.
    fs::rename(home.join("packages"), root.join("archive")).unwrap();
    let first = success(node.call(root, &["inspect", "transfer"]));
    assert_eq!(first["state"]["exit_code"], 7);
    assert_eq!(first["manifest"], manifest);
    assert!(first["upload_offsets"].is_null());
    assert_eq!(
        first["logs"]["stdout"],
        json!({"size":19,"cursor":0,"unread_bytes":19})
    );
    assert_eq!(
        first["logs"]["stderr"],
        json!({"size":3,"cursor":0,"unread_bytes":3})
    );
    assert_eq!(first["results"][0]["name"], "diagnostic.txt");
    assert_eq!(first["results"][0]["size"], 8);
    assert!(!home.join("results").exists() && !home.join("cursors").exists());
    success(node.call(root, &["logs", "transfer", "--limit", "7", "--resume"]));
    let after = success(node.call(root, &["inspect", "transfer"]));
    assert_eq!(
        after["logs"]["stdout"],
        json!({"size":19,"cursor":7,"unread_bytes":12})
    );
    assert_eq!(after["logs"]["stderr"], first["logs"]["stderr"]);
    let tail = success(node.call(root, &["logs", "transfer", "--resume"]));
    assert_eq!(tail["text"], "中文尾部");
    let fetched = success(node.call(root, &["fetch", "transfer"]));
    assert_eq!(fetched["files"], first["results"]);
    let work = root.join(".runrelay/agent/jobs/transfer/work");
    assert_eq!(fs::read(work.join("starts")).unwrap(), b"1");

    fs::write(home.join("cursors/transfer/stdout.log.json"), b"99").unwrap();
    let stale = success(node.call(root, &["inspect", "transfer"]));
    assert_eq!(
        stale["logs"]["stdout"],
        json!({"size":19,"cursor":99,"unread_bytes":null})
    );
    assert_eq!(
        node.call(root, &["logs", "transfer", "--resume"])
            .status
            .code(),
        Some(1)
    );
}

fn records(output: Output) -> Vec<Value> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    output
        .stdout
        .lines()
        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
        .collect()
}

#[test]
fn both_streams_share_single_stream_cursors_and_drain_independently() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exe = progress_program(root);
    pair(root);
    let node = Node::start(root);
    success(node.call(
        root,
        &[
            "run",
            "two",
            "--exe",
            exe.to_str().unwrap(),
            "--",
            "5",
            "100",
            "0",
        ],
    ));
    success(node.call(root, &["wait", "two"]));
    let one = success(node.call(root, &["logs", "two", "--resume", "--limit", "2"]));
    assert_eq!(one["text"], "li");
    let snapshot = records(node.call(
        root,
        &[
            "logs", "two", "--stream", "both", "--limit", "1", "--resume",
        ],
    ));
    assert_eq!(snapshot.len(), 2);
    assert_eq!(snapshot[0]["text"], "n");
    assert_eq!(snapshot[1]["text"], "e");
    let events = records(node.call(
        root,
        &[
            "logs", "two", "--stream", "both", "--limit", "2", "--resume", "--follow",
        ],
    ));
    let mut stdout = b"lin".to_vec();
    let mut stderr = b"e".to_vec();
    let mut ends = Vec::new();
    for event in events {
        let stream = event["stream"].as_str().unwrap();
        assert!(!ends.contains(&stream.to_owned()));
        let got = match stream {
            "stdout" => &mut stdout,
            "stderr" => &mut stderr,
            _ => panic!("unknown stream"),
        };
        assert_eq!(event["offset"], got.len());
        got.extend(
            STANDARD
                .decode(event["data_base64"].as_str().unwrap())
                .unwrap(),
        );
        assert_eq!(event["next_offset"], got.len());
        if event["eof"] == true {
            ends.push(stream.to_owned());
        }
    }
    assert_eq!(ends, ["stderr", "stdout"]);
    assert_eq!(
        stdout,
        "line 1\nline 2\nline 3\nline 4\nline 5\n中文尾部".as_bytes()
    );
    assert_eq!(stderr, b"error 1\n\xff\0\x01");
    for stream in ["stdout", "stderr"] {
        let eof = success(node.call(root, &["logs", "two", "--stream", stream, "--resume"]));
        assert_eq!(eof["data_base64"], "");
    }
}
