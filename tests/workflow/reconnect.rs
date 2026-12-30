use super::*;
use std::time::{Duration, Instant};

fn client(root: &Path, node: &Node, args: &[&str]) -> Child {
    program(CLIENT)
        .current_dir(root)
        .args(["--json", "--server", &node.addr, "--retries", "3"])
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn follow_reconnects_at_last_output_offset_without_relaunching() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    let node = Node::start(root);
    let exe = progress_program(root);
    success(node.call(
        root,
        &[
            "run",
            "observe",
            "--exe",
            exe.to_str().unwrap(),
            "--",
            "5",
            "350",
            "0",
        ],
    ));
    let mut follower = client(
        root,
        &node,
        &["logs", "observe", "--follow", "--limit", "7"],
    );
    let mut lines = BufReader::new(follower.stdout.take().unwrap()).lines();
    let first: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(first["status"], "running");
    assert_eq!(first["text"], "line 1\n");

    let addr = node.addr.clone();
    drop(node);
    // Let the finite child finish. No local --resume cursor is available to this reader.
    let work = root.join(".runrelay/agent/jobs/observe/work");
    let start = Instant::now();
    while !work.join("outputs/diagnostic.txt").exists() && start.elapsed() < Duration::from_secs(2)
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let restarted = Node::listen(root, &addr, Stdio::inherit());
    let mut observed = b"line 1\n".to_vec();
    let mut last = first;
    for line in lines {
        last = serde_json::from_str(&line.unwrap()).unwrap();
        assert_eq!(last["offset"], observed.len());
        observed.extend(
            STANDARD
                .decode(last["data_base64"].as_str().unwrap())
                .unwrap(),
        );
    }
    assert!(follower.wait().unwrap().success());
    assert_eq!(last["status"], "interrupted");
    assert_eq!(last["eof"], true);
    assert_eq!(
        observed,
        "line 1\nline 2\nline 3\nline 4\nline 5\n中文尾部".as_bytes()
    );
    assert_eq!(
        success(restarted.call(root, &["status", "observe"]))["status"],
        "interrupted"
    );
    assert_eq!(fs::read(work.join("starts")).unwrap(), b"1");
}

#[test]
fn disconnect_before_tls_is_reported_as_a_handshake_failure() {
    let tmp = tempfile::tempdir().unwrap();
    pair(tmp.path());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // Close after the client starts TLS, before returning any TLS records.
        socket.read_exact(&mut [0; 1]).unwrap();
        socket.shutdown(std::net::Shutdown::Write).unwrap();
        let _ = std::io::copy(&mut socket, &mut std::io::sink());
    });
    let output = cli(tmp.path(), &["--server", &addr, "status", "observe"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let diagnostic: Value = serde_json::from_slice(&output.stderr).unwrap();
    let error = diagnostic["error"].as_str().unwrap();
    assert!(error.contains("TLS handshake"), "{error}");
    peer.join().unwrap();
}

#[test]
fn retry_limit_is_checked_before_connecting() {
    let root = tempfile::tempdir().unwrap();
    let invalid = cli(root.path(), &["--retries", "11", "status", "job"]);
    assert_eq!(invalid.status.code(), Some(2));
    let valid = cli(root.path(), &["--retries", "10", "status", "job"]);
    assert_eq!(valid.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&valid.stderr).contains("server.der"));
}

fn wait_for_chunk(child: &mut Child, dir: &Path, prefix: &str) -> std::path::PathBuf {
    let start = Instant::now();
    loop {
        if let Ok(files) = fs::read_dir(dir) {
            for entry in files.flatten() {
                if entry.file_name().to_string_lossy().starts_with(prefix)
                    && entry.metadata().unwrap().len() >= 262144
                {
                    return entry.path();
                }
            }
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "transfer finished before interruption"
        );
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
#[ignore = "A03/A08: restart the real agent during 32 MiB upload and download"]
fn reconnect_during_transfers() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    project(root);
    let sample = (0..=255u8)
        .cycle()
        .take(32 * 1024 * 1024)
        .collect::<Vec<_>>();
    fs::write(root.join("sample.txt"), &sample).unwrap();
    success(cli(
        root,
        &[
            "build",
            "large",
            "--bin",
            "relay-demo",
            "--input",
            "sample.txt",
        ],
    ));
    let node = Node::start(root);
    let addr = node.addr.clone();
    let mut upload = client(root, &node, &["submit", "large"]);
    let file = wait_for_chunk(
        &mut upload,
        &root.join(".runrelay/agent/jobs/large/work/inputs"),
        "sample.txt",
    );
    drop(node);
    let uploaded = fs::metadata(&file).unwrap().len();
    assert!(uploaded < sample.len() as u64);
    let node = Node::listen(root, &addr, Stdio::inherit());
    success(upload.wait_with_output().unwrap());
    assert_eq!(
        success(node.call(root, &["wait", "large"]))["status"],
        "succeeded"
    );
    let mut download = client(root, &node, &["fetch", "large"]);
    let output = root.join(".runrelay/client/results/large/report");
    let part = wait_for_chunk(&mut download, &output, ".runrelay-part-");
    drop(node);
    assert!(!output.join("copy.txt").exists());
    let _node = Node::listen(root, &addr, Stdio::inherit());
    let done = success(download.wait_with_output().unwrap());
    // The CLI's counter spans all network attempts of the same invocation.
    assert_eq!(done["downloaded_bytes"], sample.len());
    assert_eq!(fs::read(output.join("copy.txt")).unwrap(), sample);
    assert!(!part.exists());
    eprintln!(
        "Reconnected at upload byte {uploaded}, verified {} result bytes",
        sample.len()
    );
}
