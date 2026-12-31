use super::*;
use sha2::{Digest, Sha256};
use std::env::consts::{ARCH, EXE_SUFFIX, OS};
use std::path::PathBuf;

fn executable(root: &Path, source: &Path, dir: &str, name: &str) -> PathBuf {
    let dir = root.join(dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    fs::copy(source, &path).unwrap();
    path
}

#[test]
fn build_submit_and_run_preserve_real_image_names_even_on_cache_hits() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let exe = projects::adapter(root, "original");
    pair(root);
    let node = Node::start(root);
    fs::write(root.join("case.txt"), "payload").unwrap();
    for (id, command, name) in [
        ("metro", "build", format!("metroscheduler_cli{EXE_SUFFIX}")),
        (
            "other",
            "run",
            if cfg!(windows) {
                "Fleet 计算.EXE"
            } else {
                "Fleet 计算"
            }
            .to_owned(),
        ),
    ] {
        let path = executable(root, &exe, "private-build-folder", &name);
        let args = [
            command,
            id,
            "--exe",
            path.to_str().unwrap(),
            "--input",
            "case.txt",
            "--",
            "receipt",
        ];
        if command == "build" {
            let m = success(cli(root, &args));
            assert_eq!(m["files"][0]["name"], name);
            assert!(!m.to_string().contains("private-build-folder"));
            fs::remove_file(&path).unwrap();
            success(node.call(root, &["submit", id]));
        } else {
            success(node.call(root, &args));
        }
        let done = success(node.call(root, &["wait", id]));
        let inspection = success(node.call(root, &["inspect", id]));
        assert_eq!(inspection["manifest"]["files"][0]["name"], name);
        assert_eq!(inspection["manifest"]["args"], json!(["receipt"]));
        assert!(!inspection.to_string().contains("private-build-folder"));
        assert!(
            root.join(".runrelay/client/packages")
                .join(id)
                .join("work")
                .join(&name)
                .is_file()
        );
        let work = root.join(".runrelay/agent/jobs").join(id).join("work");
        let image = fs::read_to_string(work.join("image.txt")).unwrap();
        assert_eq!(Path::new(&image).file_name().unwrap(), name.as_str());
        assert_eq!(
            Path::new(&image).canonicalize().unwrap(),
            work.join(&name).canonicalize().unwrap()
        );
        assert_eq!(
            fs::read_to_string(work.join("ticket.txt")).unwrap(),
            "original:payload"
        );
        assert_eq!(success(node.call(root, &["submit", id])), done);
        if id == "other" {
            assert_eq!(inspection["cache"]["hits"], 1);
        }
    }
}

#[test]
fn submit_uses_the_program_role_for_locking_validation_and_launch() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    pair(root);
    let node = Node::start(root);
    let exe = progress_program(root);
    // A legitimate ordinary asset may have the old fixed entry name.
    let decoy = format!("app{EXE_SUFFIX}");
    fs::write(root.join(&decoy), b"plain asset").unwrap();
    let mut m = success(cli(
        root,
        &[
            "build",
            "order",
            "--exe",
            exe.to_str().unwrap(),
            "--asset",
            &decoy,
            "--",
            "1",
            "0",
            "0",
        ],
    ));
    m["files"].as_array_mut().unwrap().swap(0, 1);
    let package = root.join(".runrelay/client/packages/order");
    fs::write(package.join("manifest.json"), m.to_string()).unwrap();
    success(node.call(root, &["submit", "order"]));
    success(node.call(root, &["wait", "order"]));
    let locks = root.join(".runrelay/client/transfers");
    assert!(
        locks
            .join(m["files"][1]["sha256"].as_str().unwrap())
            .is_file()
    );
    assert!(
        !locks
            .join(m["files"][0]["sha256"].as_str().unwrap())
            .exists()
    );
    let inspected = success(node.call(root, &["inspect", "order"]));
    assert_eq!(inspected["manifest"], m);
    let work = root.join(".runrelay/agent/jobs/order/work");
    assert_eq!(fs::read(work.join(&decoy)).unwrap(), b"plain asset");
    assert_eq!(fs::read(work.join("starts")).unwrap(), b"1");
}

#[test]
fn legacy_package_resumes_without_rewriting_manifest_or_history() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    pair(root);
    let node = Node::start(root);
    let file = format!("app{EXE_SUFFIX}");
    let exe = progress_program(root);
    let bytes = fs::read(exe).unwrap();
    let package = root.join(".runrelay/client/packages/old");
    let work = package.join("work");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join(&file), &bytes).unwrap();
    let old = json!({"id":"old","os":OS,"arch":ARCH,"args":["1","0","0"],
        "files":[{"role":"program","name":file,"size":bytes.len(),"sha256":format!("{:x}",Sha256::digest(&bytes))}]});
    let original = old.to_string();
    fs::write(package.join("manifest.json"), &original).unwrap();
    node.upload_prefix(root, &old, &bytes[..512]);
    success(node.call(root, &["submit", "old"]));
    let done = success(node.call(root, &["wait", "old"]));
    let dir = root.join(".runrelay/agent/jobs/old");
    assert!(dir.join("work").join(&file).is_file());
    assert_eq!(
        success(node.call(root, &["inspect", "old"]))["manifest"],
        old
    );
    assert_eq!(
        fs::read_to_string(package.join("manifest.json")).unwrap(),
        original
    );
    drop(node);
    let mut aged = done;
    aged["created_at_ms"] = json!(1);
    fs::write(dir.join("state.json"), aged.to_string()).unwrap();
    fs::write(
        root.join(".runrelay/agent/limits.json"),
        r#"{"job_retention_days":7}"#,
    )
    .unwrap();
    let node = Node::start(root);
    let archived = success(node.call(root, &["inspect", "old"]));
    assert!(archived["job_expired_at_ms"].is_number());
    assert_eq!(success(node.call(root, &["submit", "old"])), aged);
    assert_eq!(success(node.call(root, &["inspect", "old"])), archived);
    assert!(!dir.exists());
}

#[test]
fn build_rejects_unsafe_or_colliding_program_names_before_publication() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let exe = progress_program(root);
    for name in [
        "outputs",
        "InPuTs",
        "bad~1.exe",
        "worker.cmd",
        "source.rs",
        "config.toml",
    ] {
        let named = executable(root, &exe, "src-bin", name);
        let out = cli(root, &["build", "bad", "--exe", named.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(1), "{name}");
        assert!(!root.join(".runrelay/client/packages/bad").exists());
    }
    #[cfg(windows)]
    {
        let entry = executable(root, &exe, "src-bin", "runner");
        let shadow = executable(root, &exe, "lib", "RUNNER.EXE");
        let out = cli(
            root,
            &[
                "build",
                "bad",
                "--exe",
                entry.to_str().unwrap(),
                "--asset",
                shadow.to_str().unwrap(),
            ],
        );
        assert_eq!(out.status.code(), Some(1));
        assert!(!root.join(".runrelay/client/packages/bad").exists());
    }
    let named = executable(root, &exe, "src-bin", "Solver.exe");
    let other = executable(root, &exe, "lib", "sOLVER.EXE");
    let out = cli(
        root,
        &[
            "build",
            "bad",
            "--exe",
            named.to_str().unwrap(),
            "--asset",
            other.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(!root.join(".runrelay/client/packages/bad").exists());
    success(cli(
        root,
        &[
            "build",
            "ok",
            "--exe",
            named.to_str().unwrap(),
            "--input",
            other.to_str().unwrap(),
        ],
    ));
}

#[cfg(windows)]
#[test]
fn windows_never_launches_an_undeclared_exe_instead_of_the_program() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let exe = progress_program(root);
    let entry = executable(root, &exe, "bin", "runner");
    pair(root);
    let node = Node::start(root);
    let args = ["--exe", entry.to_str().unwrap(), "--", "1", "0", "0"];
    let m = success(cli(root, &[&["build", "shadow"][..], &args].concat()));
    let bytes = fs::read(&entry).unwrap();
    node.upload_prefix(root, &m, &bytes[..512]);
    let work = root.join(".runrelay/agent/jobs/shadow/work");
    fs::copy(&exe, work.join("runner.exe")).unwrap();
    success(node.call(root, &["submit", "shadow"]));
    let failed = node.call(root, &["wait", "shadow"]);
    assert_eq!(failed.status.code(), Some(3));
    let state: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert!(
        state["error"]
            .as_str()
            .unwrap()
            .contains("ambiguous Windows executable")
    );
    assert!(!work.join("starts").exists());

    // The same extensionless program on its own still runs under its own name.
    success(node.call(root, &[&["run", "plain"][..], &args].concat()));
    success(node.call(root, &["wait", "plain"]));
    assert!(
        root.join(".runrelay/agent/jobs/plain/work/runner")
            .is_file()
    );
}

#[test]
fn agent_rejects_invalid_entries_before_allocating_job_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    pair(root);
    let node = Node::start(root);
    let mut rpc = node.rpc(root);
    let item =
        |role: &str, name: &str| json!({"role":role,"name":name,"size":2,"sha256":"0".repeat(64)});
    let program = item("program", "Solver.exe");
    let begin = |files: Value| json!({"op":"begin","manifest":{"id":"wire","os":OS,"arch":ARCH,"args":[],"files":files}});
    let job = root.join(".runrelay/agent/jobs/wire");
    for name in [
        "",
        ".",
        "..",
        "../escape.exe",
        r"..\escape.exe",
        "/tmp/tool.exe",
        r"C:\tool.exe",
        r"\\share\tool.exe",
        "C:tool.exe",
        "file.exe:stream",
        "a/b.exe",
        r"a\b.exe",
        "a*.exe",
        "a?.exe",
        "a\"b.exe",
        "a\u{1f}b.exe",
        "x.exe ",
        "x.exe.",
        "CON.exe",
        "NUL .exe",
        "cOm1.exe",
        "lpt².exe",
        "PRN",
        "CONOUT$.exe",
        "aux.exe",
        "inputs",
        "OUTPUTS",
        "bad.cmd",
        "key.pem",
        &"a".repeat(241),
    ] {
        let reply = rpc(begin(json!([item("program", name)])));
        assert!(reply["error"].is_string(), "{name:?}: {reply}");
        assert!(!job.exists());
    }
    let mut empty = program.clone();
    empty["size"] = json!(0);
    for invalid in [
        #[cfg(windows)]
        json!([item("program", "runner"), item("asset", "RUNNER.exe")]),
        json!([empty]),
        json!([item("asset", "only.exe")]),
        json!([program, item("program", "other.exe")]),
        json!([program, item("asset", "sOLVER.exe")]),
        json!([item("asset", "Solver.exe"), program]),
        json!([program, item("input", "A.txt"), item("input", "a.txt")]),
    ] {
        let reply = rpc(begin(invalid));
        assert!(reply["error"].is_string(), "{reply}");
        assert!(!job.exists());
    }
    let reply = rpc(begin(json!([item("input", "solver.exe"), program])));
    assert_eq!(reply["offsets"], json!([0, 0]), "{reply}");
    assert!(job.join("work/Solver.exe").is_file());
    assert!(job.join("work/inputs/solver.exe").is_file());
}
