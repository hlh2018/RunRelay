use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};

const CLIENT: &str = env!("CARGO_BIN_EXE_runrelay");
const AGENT: &str = env!("CARGO_BIN_EXE_runrelay-agent");

#[path = "workflow/entry.rs"]
mod entry;
#[path = "workflow/monitor.rs"]
mod monitor;
#[path = "workflow/projects.rs"]
mod projects;
#[path = "workflow/reconnect.rs"]
mod reconnect;
#[path = "workflow/releases.rs"]
mod releases;
#[path = "workflow/retention.rs"]
mod retention;

fn program(exe: &str) -> Command {
    let mut command = Command::new(exe);
    command
        .env_remove("RUNRELAY_HOME")
        .env_remove("RUNRELAY_AGENT_HOME")
        .env_remove("RUNRELAY_SERVER");
    command
}

fn cli(root: &Path, args: &[&str]) -> Output {
    program(CLIENT)
        .current_dir(root)
        .args(["--json"])
        .args(args)
        .output()
        .unwrap()
}

fn success(out: Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn project(root: &Path) {
    fs::create_dir(root.join("src")).unwrap();
    for name in ["Cargo.toml", "src/main.rs", "sample.txt"] {
        fs::copy(Path::new("examples/relay-demo").join(name), root.join(name)).unwrap();
    }
}

#[test]
fn build_only_stages_runtime_and_explicit_data() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root);
    fs::write(root.join("library.dll"), b"test asset").unwrap();
    let manifest = success(cli(
        root,
        &[
            "build",
            "job1",
            "--bin",
            "relay-demo",
            "--input",
            "sample.txt",
            "--asset",
            "library.dll",
            "--",
            "hello world",
        ],
    ));
    assert_eq!(manifest["id"], "job1");
    assert_eq!(manifest["args"][0], "hello world");
    assert_eq!(manifest["files"].as_array().unwrap().len(), 3);
    let package = root.join(".runrelay/client/packages/job1");
    let work = package.join("work");
    let name = format!("relay-demo{}", std::env::consts::EXE_SUFFIX);
    assert_eq!(manifest["files"][0]["role"], "program");
    assert_eq!(manifest["files"][0]["name"], name);
    assert!(work.join(name).is_file());
    assert_eq!(fs::read_dir(&work).unwrap().count(), 3);
    assert_eq!(fs::read(work.join("library.dll")).unwrap(), b"test asset");
    assert_eq!(
        fs::read(work.join("inputs/sample.txt")).unwrap(),
        fs::read(root.join("sample.txt")).unwrap()
    );
    let raw = fs::read_to_string(package.join("manifest.json")).unwrap();
    assert!(!raw.contains("main.rs") && !raw.contains("Cargo.toml") && !raw.contains("target/"));
    assert_eq!(
        cli(root, &["build", "job1", "--exe", CLIENT]).status.code(),
        Some(1)
    );
}

#[test]
fn build_rejects_sources_collisions_and_unsafe_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root);
    fs::write(root.join("key.pem"), "secret").unwrap();
    for args in [
        vec!["build", "bad", "--exe", CLIENT, "--input", "src/main.rs"],
        vec!["build", "bad", "--exe", CLIENT, "--asset", "Cargo.toml"],
        vec!["build", "bad", "--exe", CLIENT, "--input", "key.pem"],
        vec![
            "build",
            "bad",
            "--exe",
            CLIENT,
            "--input",
            "sample.txt",
            "--input",
            "sample.txt",
        ],
        vec!["build", "bad", "--exe", "src/main.rs"],
        vec!["build", "../escape", "--exe", CLIENT],
        vec!["build", "con", "--exe", CLIENT],
    ] {
        let output = cli(root, &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(serde_json::from_slice::<Value>(&output.stderr).unwrap()["error"].is_string());
    }
    assert!(!root.join(".runrelay/client/packages/bad").exists());
}

#[cfg(unix)]
#[test]
fn build_rejects_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(CLIENT, tmp.path().join("alias")).unwrap();
    assert_eq!(
        cli(tmp.path(), &["build", "bad", "--exe", "alias"])
            .status
            .code(),
        Some(1)
    );
}

#[test]
fn reject_development_metadata_even_when_selected_explicitly() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for name in [
        ".git/config",
        "config.toml",
        ".cargo/credentials.toml",
        ".ssh/id_ed25519",
        "plugin.pdb",
        "source.tsx",
    ] {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture").unwrap();
        let output = cli(
            root,
            &["build", "metadata", "--exe", CLIENT, "--input", name],
        );
        assert_eq!(output.status.code(), Some(1), "{name}");
        assert!(!root.join(".runrelay/client/packages/metadata").exists());
    }
}

struct Node {
    child: Child,
    addr: String,
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn pair(root: &Path) {
    success(cli(root, &["init"]));
    success(
        program(AGENT)
            .current_dir(root)
            .args(["--json", "init"])
            .output()
            .unwrap(),
    );
    for (from, to, name) in [
        ("client", "agent", "client.der"),
        ("agent", "client", "server.der"),
    ] {
        let dir = root.join(".runrelay");
        fs::copy(dir.join(from).join(name), dir.join(to).join(name)).unwrap();
    }
}

impl Node {
    fn start(root: &Path) -> Self {
        Self::start_with_stderr(root, Stdio::inherit())
    }

    fn start_with_stderr(root: &Path, stderr: Stdio) -> Self {
        Self::listen(root, "127.0.0.1:0", stderr)
    }

    fn listen(root: &Path, addr: &str, stderr: Stdio) -> Self {
        Self::listen_with_env(root, addr, stderr, &[])
    }

    fn listen_with_env(root: &Path, addr: &str, stderr: Stdio, env: &[(&str, &str)]) -> Self {
        let mut child = program(AGENT)
            .envs(env.iter().copied())
            .current_dir(root)
            .args(["--json", "serve", "--listen", addr])
            .stderr(stderr)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let addr = serde_json::from_str::<Value>(&line).unwrap()["listen"]
            .as_str()
            .unwrap()
            .into();
        Self { child, addr }
    }

    fn call(&self, root: &Path, args: &[&str]) -> Output {
        let mut args_with_server = vec!["--server", &self.addr];
        args_with_server.extend_from_slice(args);
        cli(root, &args_with_server)
    }

    fn rpc(&self, root: &Path) -> impl FnMut(Value) -> Value {
        use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
        let dir = root.join(".runrelay/client");
        let mut roots = RootCertStore::empty();
        roots
            .add(fs::read(dir.join("server.der")).unwrap().into())
            .unwrap();
        #[expect(deprecated, reason = "use the same ring provider as the client")]
        let config =
            ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_client_auth_cert(
                    vec![fs::read(dir.join("client.der")).unwrap().into()],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(
                        fs::read(dir.join("client.key")).unwrap(),
                    )
                    .into(),
                )
                .unwrap();
        let conn =
            ClientConnection::new(config.into(), "runrelay.internal".try_into().unwrap()).unwrap();
        let mut stream = StreamOwned::new(conn, std::net::TcpStream::connect(&self.addr).unwrap());
        move |message: Value| {
            let bytes = serde_json::to_vec(&message).unwrap();
            stream
                .write_all(&(bytes.len() as u32).to_be_bytes())
                .unwrap();
            stream.write_all(&bytes).unwrap();
            stream.flush().unwrap();
            let mut n = [0; 4];
            stream.read_exact(&mut n).unwrap();
            let mut data = vec![0; u32::from_be_bytes(n) as usize];
            stream.read_exact(&mut data).unwrap();
            serde_json::from_slice::<Value>(&data).unwrap()
        }
    }

    // Disconnect between real wire requests, without a final Start.
    fn upload_prefix(&self, root: &Path, manifest: &Value, prefix: &[u8]) {
        let mut rpc = self.rpc(root);
        let begin = json!({"op":"begin","manifest":manifest});
        let accepted = rpc(begin.clone());
        assert_eq!(accepted["offsets"][0], 0, "{accepted}");
        let put = json!({"op":"put","id":manifest["id"],"index":0,"offset":0,"data":STANDARD.encode(prefix)});
        assert_eq!(rpc(put.clone())["next_offset"], prefix.len());
        assert!(rpc(put)["error"].is_string());
        assert_eq!(rpc(begin)["offsets"][0], prefix.len());
        assert!(rpc(json!({"op":"start","id":manifest["id"]}))["error"].is_string());
    }
}

#[test]
fn pairing_rejects_other_clients_and_keeps_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    let node = Node::start(root);
    let key = root.join(".runrelay/client/client.key");
    let original = fs::read(&key).unwrap();
    assert_eq!(cli(root, &["init"]).status.code(), Some(1));
    assert_eq!(fs::read(key).unwrap(), original);
    let out = node.call(root, &["status", "absent"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown job"));
    success(cli(root, &["--home", "other", "init"]));
    fs::copy(
        root.join(".runrelay/agent/server.der"),
        root.join("other/server.der"),
    )
    .unwrap();
    let out = node.call(root, &["--home", "other", "status", "absent"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("unknown job"));
    project(root);
    success(cli(
        root,
        &[
            "--home",
            "other",
            "build",
            "unpaired",
            "--bin",
            "relay-demo",
        ],
    ));
    assert_eq!(
        node.call(root, &["--home", "other", "submit", "unpaired"])
            .status
            .code(),
        Some(1)
    );
    assert!(!root.join(".runrelay/agent/jobs/unpaired").exists());
    fs::copy(
        root.join("other/client.der"),
        root.join(".runrelay/client/server.der"),
    )
    .unwrap();
    let rejected = node.call(root, &["status", "absent"]);
    assert_eq!(rejected.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&rejected.stderr).contains("unknown job"));
}

#[test]
fn deployment_resumes_and_cannot_relaunch_or_run_corruption() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    pair(root);
    project(root);
    let manifest = success(cli(
        root,
        &[
            "build",
            "once",
            "--bin",
            "relay-demo",
            "--input",
            "sample.txt",
        ],
    ));
    let work = root.join(".runrelay/client/packages/once/work");
    let exe = work.join(manifest["files"][0]["name"].as_str().unwrap());
    let bytes = fs::read(&exe).unwrap();
    let node = Node::start(root);
    node.upload_prefix(root, &manifest, &bytes[..512]);
    let partial = success(node.call(root, &["status", "once"]));
    assert_eq!(partial["status"], "uploading");
    let inspection = success(node.call(root, &["inspect", "once"]));
    assert_eq!(inspection["state"], partial);
    assert_eq!(inspection["manifest"], manifest);
    assert_eq!(inspection["upload_offsets"], json!([512, 0]));
    assert!(inspection["results"].is_null());
    assert!(!root.join(".runrelay/client/cursors").exists());
    let running = success(node.call(root, &["submit", "once"]));
    assert_eq!(running["status"], "running");
    assert_eq!(
        success(node.call(root, &["submit", "once"]))["started_at_ms"],
        running["started_at_ms"]
    );
    let done = success(node.call(root, &["wait", "once"]));
    assert_eq!(done["status"], "succeeded");
    assert_eq!(done["exit_code"], 0);
    assert_eq!(success(node.call(root, &["submit", "once"])), done);
    let job = root.join(".runrelay/agent/jobs/once");
    assert!(!job.join("work/src").exists());
    assert_eq!(
        fs::read(job.join("work/outputs/report/copy.txt")).unwrap(),
        fs::read(root.join("sample.txt")).unwrap()
    );
    let mut conflict = manifest.clone();
    conflict["args"] = json!(["different"]);
    fs::write(
        work.parent().unwrap().join("manifest.json"),
        conflict.to_string(),
    )
    .unwrap();
    assert_eq!(node.call(root, &["submit", "once"]).status.code(), Some(1));

    // Force an actual upload rather than a cache hit for the corruption test.
    let bad_exe = root.join(if cfg!(windows) { "bad.exe" } else { "bad" });
    let mut other = bytes.clone();
    other.extend_from_slice(b"new-build");
    fs::write(&bad_exe, other).unwrap();
    let bad = success(cli(
        root,
        &["build", "bad", "--exe", bad_exe.to_str().unwrap()],
    ));
    node.upload_prefix(root, &bad, &[0; 512]);
    let rejected = node.call(root, &["submit", "bad"]);
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("checksum"));
    assert_eq!(
        success(node.call(root, &["status", "bad"]))["status"],
        "uploading"
    );
    success(node.call(root, &["submit", "bad"]));
    let failed = node.call(root, &["wait", "bad"]);
    assert_eq!(failed.status.code(), Some(3));
    assert_eq!(
        serde_json::from_slice::<Value>(&failed.stdout).unwrap()["exit_code"],
        1
    );
}

#[test]
fn agent_restart_does_not_relaunch_unconfirmed_task() {
    use std::{
        thread,
        time::{Duration, Instant},
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exe = progress_program(root);
    pair(root);
    let node = Node::start(root);
    success(node.call(
        root,
        &[
            "run",
            "stopped",
            "--exe",
            exe.to_str().unwrap(),
            "--",
            "5",
            "300",
            "0",
        ],
    ));
    let work = root.join(".runrelay/agent/jobs/stopped/work");
    let started = Instant::now();
    while !work.join("starts").exists() {
        assert!(started.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(20));
    }
    success(node.call(root, &["submit", "stopped"]));
    drop(node);
    let restarted = Node::start(root);
    let state = success(restarted.call(root, &["status", "stopped"]));
    assert_eq!(state["status"], "interrupted");
    assert_eq!(success(restarted.call(root, &["submit", "stopped"])), state);
    let observed = success(restarted.call(root, &["inspect", "stopped"]));
    assert_eq!(observed["state"], state);
    assert!(observed["results"].is_null());
    // The fixture is bounded and may still be finishing independently of the agent.
    while !work.join("outputs/diagnostic.txt").exists()
        && started.elapsed() < Duration::from_secs(5)
    {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(fs::read(work.join("starts")).unwrap(), b"1");
}

#[test]
fn logs_follow_resume_and_fetch_across_chunks() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root);
    pair(root);
    let sample: Vec<u8> = (0..650_000).map(|n| (n % 251) as u8).collect();
    fs::write(root.join("sample.txt"), &sample).unwrap();
    let node = Node::start(root);
    let started = success(node.call(
        root,
        &[
            "run",
            "live",
            "--bin",
            "relay-demo",
            "--input",
            "sample.txt",
            "--",
            "带 空格",
        ],
    ));
    assert_eq!(started["status"], "running");
    let mut follower = program(CLIENT)
        .current_dir(root)
        .args([
            "--server", &node.addr, "--json", "logs", "live", "--follow", "--resume", "--limit",
            "4",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(follower.stdout.take().unwrap()).lines();
    let first = serde_json::from_str::<Value>(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(first["offset"], 0);
    assert_eq!(first["text"], "star");
    assert_eq!(first["status"], "running");
    let mut contents = STANDARD
        .decode(first["data_base64"].as_str().unwrap())
        .unwrap();
    for line in lines {
        let entry: Value = serde_json::from_str(&line.unwrap()).unwrap();
        assert_eq!(entry["offset"], contents.len());
        contents.extend(
            STANDARD
                .decode(entry["data_base64"].as_str().unwrap())
                .unwrap(),
        );
    }
    assert!(follower.wait().unwrap().success());
    assert_eq!(contents, "started\nfinished 带 空格\n".as_bytes());
    let eof = success(node.call(root, &["logs", "live", "--resume"]));
    assert_eq!(eof["offset"], contents.len());
    assert_eq!(eof["text"], "");
    let err = success(node.call(root, &["logs", "live", "--stream", "stderr", "--resume"]));
    assert_eq!(err["text"], "650000 bytes\n");
    assert_eq!(
        node.call(root, &["logs", "live", "--offset", "99999"])
            .status
            .code(),
        Some(1)
    );
    let raw = program(CLIENT)
        .current_dir(root)
        .args([
            "--server", &node.addr, "logs", "live", "--offset", "18", "--limit", "3",
        ])
        .output()
        .unwrap();
    assert_eq!(raw.stdout, &contents[18..21]);

    let job = root.join(".runrelay/agent/jobs/live");
    let results: Value =
        serde_json::from_slice(&fs::read(job.join("results.json")).unwrap()).unwrap();
    let report = root.join("saved/report");
    fs::create_dir_all(&report).unwrap();
    let part = report.join(format!(
        ".runrelay-part-0-{}",
        results[0]["sha256"].as_str().unwrap()
    ));
    fs::write(&part, &sample[..12345]).unwrap();
    let fetched = success(node.call(root, &["fetch", "live", "--out", "saved"]));
    assert_eq!(fetched["downloaded_bytes"], 637655);
    assert_eq!(fs::read(report.join("copy.txt")).unwrap(), sample);
    assert!(!part.exists());
    assert_eq!(
        success(node.call(root, &["fetch", "live", "--out", "saved"]))["downloaded_bytes"],
        0
    );
    fs::write(report.join("copy.txt"), b"local edits").unwrap();
    assert_eq!(
        node.call(root, &["fetch", "live", "--out", "saved"])
            .status
            .code(),
        Some(1)
    );
    assert_eq!(fs::read(report.join("copy.txt")).unwrap(), b"local edits");

    // A changed result must not be published under the old digest.
    fs::write(
        job.join("work/outputs/report/copy.txt"),
        vec![0; sample.len()],
    )
    .unwrap();
    let corrupt = node.call(root, &["fetch", "live", "--out", "retry"]);
    assert!(String::from_utf8_lossy(&corrupt.stderr).contains("checksum"));
    assert!(!root.join("retry/report/copy.txt").exists());
    let mut unsafe_results = results;
    unsafe_results[0]["name"] = json!("../escaped.txt");
    fs::write(job.join("results.json"), unsafe_results.to_string()).unwrap();
    assert_eq!(
        node.call(root, &["fetch", "live", "--out", "saved"])
            .status
            .code(),
        Some(1)
    );
    assert!(!root.join("escaped.txt").exists());
}

fn progress_program(root: &Path) -> std::path::PathBuf {
    let exe = root.join(format!("progress{}", std::env::consts::EXE_SUFFIX));
    assert!(
        Command::new("rustc")
            .args(["--edition=2024", "tests/fixtures/progress.rs", "-o"])
            .arg(&exe)
            .status()
            .unwrap()
            .success()
    );
    exe
}

#[test]
fn failed_job_keeps_tail_bytes_and_diagnostics() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exe = progress_program(root);
    pair(root);
    let node = Node::start(root);
    success(node.call(
        root,
        &[
            "run",
            "f7",
            "--exe",
            exe.to_str().unwrap(),
            "--",
            "1",
            "30",
            "7",
        ],
    ));
    let failed = node.call(root, &["wait", "f7"]);
    assert_eq!(failed.status.code(), Some(3));
    let state: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(state["status"], "failed");
    assert_eq!(state["exit_code"], 7);
    let bytes = success(node.call(root, &["logs", "f7", "--stream", "stderr"]));
    assert_eq!(bytes["data_base64"], "/wAB");
    assert!(bytes["text"].is_null());
    let tail = success(node.call(root, &["logs", "f7", "--offset", "7"]));
    assert_eq!(tail["text"], "中文尾部");
    success(node.call(root, &["fetch", "f7"]));
    assert_eq!(
        fs::read(root.join(".runrelay/client/results/f7/diagnostic.txt")).unwrap(),
        b"complete"
    );
}

#[test]
#[ignore = "A05: three concurrent 60-second jobs with six log readers"]
fn live_log_acceptance() {
    use std::time::{Duration, Instant};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exe = progress_program(root);
    pair(root);
    let node = Node::start(root);
    std::thread::scope(|scope| {
        let mut observers = Vec::new();
        for id in ["continuous", "paused", "disconnected"] {
            let started = Instant::now();
            success(node.call(
                root,
                &[
                    "run",
                    id,
                    "--exe",
                    exe.to_str().unwrap(),
                    "--",
                    "60",
                    "1000",
                    "0",
                ],
            ));
            for stream in ["stdout", "stderr"] {
                let addr = &node.addr;
                observers.push(scope.spawn(move || {
                    let mut got = Vec::new();
                    let mut times = Vec::new();
                    let mut resume = None;
                    for pass in 0..=1 {
                        let pause = pass == 0 && id == "paused";
                        let disconnect = pass == 0 && id == "disconnected";
                        if pause {
                            std::thread::sleep(Duration::from_secs(if stream=="stdout" {1} else {5}));
                        }
                        let mut cmd = program(CLIENT);
                        cmd.current_dir(root).args(["--server",addr,"--json","logs",id,"--resume","--stream",stream]);
                        if !pause {cmd.arg("--follow");}
                        let mut proc = cmd.stdout(Stdio::piped()).spawn().unwrap();
                        let mut killed = false;
                        for line in BufReader::new(proc.stdout.take().unwrap()).lines() {
                            let chunk: Value = serde_json::from_str(&line.unwrap()).unwrap();
                            let offset = chunk["offset"].as_u64().unwrap() as usize;
                            let bytes = STANDARD.decode(chunk["data_base64"].as_str().unwrap()).unwrap();
                            assert!(offset <= got.len(), "missing bytes at {offset}");
                            let overlap = got.len()-offset;
                            assert_eq!(&got[offset..],&bytes[..overlap]);
                            if pass==1 && resume.is_none() {resume = Some(offset);}
                            got.extend_from_slice(&bytes[overlap..]);
                            if !bytes.is_empty() && chunk["status"]=="running" {
                                times.push(started.elapsed().as_millis());
                            }
                            if disconnect && started.elapsed()>=Duration::from_secs(20) {
                                proc.kill().unwrap();
                                killed = true;
                                break;
                            }
                        }
                        assert!(proc.wait().unwrap().success() || killed);
                        if !pause && !disconnect {break;}
                        assert!(!got.is_empty());
                        std::thread::sleep(Duration::from_secs(if pause {5} else {10}));
                    }
                    let mut expected = Vec::new();
                    if stream=="stdout" {
                        for n in 1..=60 {writeln!(expected,"line {n}").unwrap();}
                        expected.extend_from_slice("中文尾部".as_bytes());
                    } else {
                        for n in 1..=12 {writeln!(expected,"error {n}").unwrap();}
                        expected.extend_from_slice(&[0xff,0,1]);
                    }
                    assert_eq!(got,expected);
                    let max_gap = times.windows(2).map(|w| w[1]-w[0]).max().unwrap();
                    eprintln!("{id} {stream}: {} bytes, {} live batches, first {} ms, last {} ms, max gap {max_gap} ms, resumed at {resume:?}",got.len(),times.len(),times[0],times.last().unwrap());
                    assert!(times[0] < 10000 && times.last().unwrap() > &50000);
                    assert!(times.iter().any(|ms| (15000..45000).contains(ms)));
                }));
            }
        }
        for observer in observers {
            observer.join().unwrap();
        }
    });
    for id in ["continuous", "paused", "disconnected"] {
        assert_eq!(
            success(node.call(root, &["wait", id]))["status"],
            "succeeded"
        );
        assert_eq!(
            fs::read(
                root.join(".runrelay/agent/jobs")
                    .join(id)
                    .join("work/starts")
            )
            .unwrap(),
            b"1"
        );
    }
}
