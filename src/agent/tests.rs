use super::*;
use crate::{Client, ClientCommand, client};
use clap::Parser;
use std::sync::atomic::Ordering;
use std::thread;

struct Signals {
    ready: mpsc::Sender<SocketAddr>,
    stop: AtomicBool,
    pending: mpsc::Sender<u32>,
}

impl Runtime for Signals {
    fn ready(&self, address: SocketAddr) -> Result<()> {
        self.ready.send(address)?;
        Ok(())
    }

    fn stop_signal(&self) -> Option<&AtomicBool> {
        Some(&self.stop)
    }

    fn draining(&self, checkpoint: u32) -> Result<()> {
        self.pending.send(checkpoint)?;
        Ok(())
    }

    fn warning(&self, id: &str, warning: &str) {
        panic!("{id}: {warning}");
    }
}

#[test]
fn idle_stop_reports_pending_before_releasing_the_home() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    transport::init(tmp.path(), "client")?;
    transport::init(tmp.path(), "server")?;
    let (ready, _listening) = mpsc::channel();
    let (pending, draining) = mpsc::channel();
    let signals = Signals {
        ready,
        stop: AtomicBool::new(true),
        pending,
    };
    serve(tmp.path(), "127.0.0.1:0", &signals)?;
    assert_eq!(draining.try_recv(), Ok(1));
    Ok(())
}

struct StopOnDrop<'a>(&'a AtomicBool);

#[test]
fn invalid_retention_settings_are_rejected_instead_of_enabling_deletion() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for raw in [
        r#"{"job_retention_days":7,"job_retention_days":30}"#,
        r#"{"job_retention_days":0,"fetched_retention_days":7}"#,
        r#"{"job_retention_days":null,"log_retention_days":null}"#,
        r#"{"job_retention_days":-1}"#,
        r#"{"job_retention_days":0.5}"#,
        r#"{"job_retention_days":18446744073709551616}"#,
        r#"{"job_retention_days":"7"}"#,
    ] {
        fs::write(tmp.path().join("limits.json"), raw)?;
        assert!(Limits::load(tmp.path()).is_err(), "{raw}");
    }
    assert!(serde_json::from_str::<Request>(r#"{"op":"set_job_retention"}"#).is_err());
    Ok(())
}

#[test]
fn zero_never_expires_and_other_days_use_full_24_hour_intervals() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let policy = |raw: &str| -> Result<Policy> {
        fs::write(tmp.path().join("limits.json"), raw)?;
        Ok(Limits::load(tmp.path())?.policy())
    };
    for raw in [
        "{}",
        r#"{"job_retention_days":0}"#,
        r#"{"job_retention_days":null}"#,
        r#"{"job_retention_days":18446744073709551615}"#,
    ] {
        assert!(!policy(raw)?.expired(0, u64::MAX), "{raw}");
    }
    for days in [1_u64, 7, 11, 365, 100_000] {
        let current = policy(&json!({"job_retention_days":days}).to_string())?;
        let deadline = 123 + days * 86_400_000;
        assert!(!current.expired(123, 122));
        assert!(!current.expired(123, deadline - 1));
        assert!(current.expired(123, deadline));
    }
    Ok(())
}

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[test]
fn stop_seals_existing_connections_and_waits_for_terminal_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    transport::init(home, "client")?;
    transport::init(home, "server")?;
    let exe = home.join(format!("drain{}", std::env::consts::EXE_SUFFIX));
    assert!(
        Command::new("rustc")
            .args(["tests/fixtures/progress.rs", "-o"])
            .arg(&exe)
            .status()?
            .success()
    );
    let cli = Client::try_parse_from([
        "runrelay",
        "build",
        "drain",
        "--exe",
        exe.to_str().unwrap(),
        "--",
        "10",
        "100",
        "0",
    ])?;
    let ClientCommand::Build(build) = cli.action else {
        unreachable!()
    };
    package::build(home, build)?;
    let (ready, listening) = mpsc::channel();
    let (pending, draining) = mpsc::channel();
    let signals = Signals {
        ready,
        stop: AtomicBool::new(false),
        pending,
    };
    thread::scope(|scope| -> Result<()> {
        let server = scope.spawn(|| serve(home, "127.0.0.1:0", &signals));
        let _stop = StopOnDrop(&signals.stop);
        let endpoint = listening.recv_timeout(Duration::from_secs(5))?.to_string();
        let mut session = transport::Session::new(home, &endpoint, 0)?;
        let running = client::submit(home, &endpoint, 0, "drain".into())?;
        assert_eq!(running.status, Status::Running);
        let status = client::status(&mut session, "drain".into(), false)?;
        signals.stop.store(true, Ordering::Release);
        assert_eq!(draining.recv_timeout(Duration::from_secs(5))?, 1);
        let retry = session.call(Request::Start { id: "drain".into() });
        assert!(matches!(retry, Err(err) if err.to_string().contains("agent stopping")));
        server.join().unwrap()?;
        let job = Job(home.join("jobs/drain"));
        let state = job.state()?;
        assert_eq!(state.status, Status::Succeeded);
        assert_eq!(state.started_at_ms, status.started_at_ms);
        assert_eq!(fs::read(job.work().join("starts"))?, b"1");
        assert_eq!(job.results()?[0].name, "diagnostic.txt");
        Ok(())
    })
}
