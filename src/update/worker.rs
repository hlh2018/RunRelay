//! One-shot update worker. The dedicated bootstrap service verifies and
//! launches this executable from the protected control directory.
use super::*;
use crate::service;
use windows_service::{
    service::{Service, ServiceAccess, ServiceState},
    service_manager::ServiceManagerAccess,
};

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Register the separately installed runrelay-bootstrap.exe (administrator)
    Install,
    #[command(hide = true)]
    Apply,
    #[command(hide = true)]
    Probe,
}

pub(crate) fn execute(action: Action, home: &Path, json: bool) -> Result<()> {
    let home = std::path::absolute(home)?;
    match action {
        Action::Install => bootstrap::install(&home, json),
        Action::Apply => process(&home),
        Action::Probe => {
            println!("RunRelay updater v1 {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}

struct Worker<'a, S = Service> {
    home: &'a Path,
    control: PathBuf,
    service: S,
    image: PathBuf,
}

trait Controller {
    fn drain(&self) -> Result<()>;
    fn launch(&self) -> Result<()>;
    fn check_worker(&self, control: &Path, build: &Build) -> Result<()> {
        slot::probe(control, build)
    }
}

impl Controller for Service {
    fn drain(&self) -> Result<()> {
        match self.query_status()?.current_state {
            ServiceState::Stopped | ServiceState::StopPending => {}
            ServiceState::Running => {
                self.stop()?;
            }
            other => bail!("cannot replace during {other:?}"),
        }
        // ControlService returns when the handler accepts the signal. The
        // listener may still be finishing its accept loop before StopPending.
        wait_stopped(
            || Ok(self.query_status()?.current_state),
            || thread::sleep(Duration::from_millis(200)),
        )?;
        Ok(())
    }
    fn launch(&self) -> Result<()> {
        self.start::<&str>(&[])?;
        service::wait(self, ServiceState::Running)?;
        thread::sleep(Duration::from_secs(1));
        ensure!(
            self.query_status()?.current_state == ServiceState::Running,
            "agent did not stay running"
        );
        Ok(())
    }
}

impl<S: Controller> Worker<'_, S> {
    fn save(&self, record: &Record) -> Result<()> {
        files::write_json(&self.control.join("state.json"), record)
    }
    fn snapshot(&self, build: &Build) -> Result<PathBuf> {
        ensure!(
            build.sha256.len() == 64 && build.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "bad snapshot id"
        );
        Ok(self.control.join(format!("{}.bak", build.sha256)))
    }
    fn backup(&self, build: &Build) -> Result<()> {
        let data = read(&self.image, MAX)?;
        ensure!(&describe(&data)? == build, "installed image changed");
        let mut file = NamedTempFile::new_in(&self.control)?;
        file.write_all(&data)?;
        file.as_file().sync_all()?;
        file.persist(self.snapshot(build)?)?;
        Ok(())
    }
    fn replace(&self, build: &Build, data: &[u8]) -> Result<()> {
        ensure!(&describe(data)? == build, "invalid candidate image");
        self.service.drain()?;
        files::regular(&self.image)?;
        // Keep the existing file ACL, path and firewall rule. A protected backup
        // and pending journal are already durable if the machine loses power.
        let start = Instant::now();
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&self.image)
            {
                Ok(mut file) => {
                    file.write_all(data)?;
                    file.sync_all()?;
                    break;
                }
                Err(_) if start.elapsed() < Duration::from_secs(8) => {
                    thread::sleep(Duration::from_millis(200))
                }
                Err(e) => return Err(e.into()),
            }
        }
        ensure!(
            &describe(&read(&self.image, MAX)?)? == build,
            "installed image verification failed"
        );
        self.service.launch()
    }
    fn restore(&self, state: &mut Record, error: String) -> Result<()> {
        let data = read(&self.snapshot(&state.current)?, MAX)?;
        self.replace(&state.current, &data)
            .context("failed to restore agent")?;
        state.pending = false;
        state.challenge = challenge()?;
        state.error = Some(error);
        self.save(state)
    }
    fn apply(&self, state: &mut Record, ticket: Ticket) -> Result<()> {
        verify(self.home, &ticket, state)?;
        let plan = ticket.plan;
        let change = plan.bundle.as_ref().context("missing server release")?;
        let old = state.updater.as_ref().context("missing updater")?;
        let size = bundle::transfer_size(&plan, Some(old));
        let payload = if size == 0 {
            vec![]
        } else {
            read(&self.home.join("updates/inbox/candidate"), size)?
        };
        let [agent, updater] = bundle::validate_payload(&plan, Some(old), &payload)?;
        let data = match agent {
            Some(bytes) => bytes.to_owned(),
            None if plan.target == state.current => read(&self.image, MAX)?,
            None if plan.rollback => read(&self.snapshot(&plan.target)?, MAX)?,
            _ => bail!("missing agent bytes"),
        };
        ensure!(describe(&data)? == plan.target, "bad agent digest");
        // Materialize and probe the new worker before requesting any downtime.
        // The old worker remains selected until the final atomic state write.
        if change.target != *old && !plan.rollback {
            let bytes = if change.target == plan.target {
                data.as_slice()
            } else {
                updater.context("missing updater bytes")?
            };
            slot::install(&self.control, &change.target, bytes)?;
        }
        self.service.check_worker(&self.control, &change.target)?;
        self.backup(&state.current)?;
        state.pending = true;
        self.save(state)?;
        if plan.target != state.current
            && let Err(e) = self.replace(&plan.target, &data)
        {
            return self.restore(state, format!("{e:#}"));
        }
        let old = state.previous.take();
        state.previous_updater = state.updater.replace(change.target.clone());
        state.previous = Some(std::mem::replace(&mut state.current, plan.target));
        state.pending = false;
        state.error = None;
        state.challenge = challenge()?;
        self.save(state)?;
        if let Some(build) = old
            && Some(&build) != state.previous.as_ref()
            && build != state.current
        {
            let _ = fs::remove_file(self.snapshot(&build)?);
        }
        Ok(())
    }

    fn process_inbox(&self, mut state: Record) -> Result<()> {
        let inbox = self.home.join("updates/inbox");
        let request = inbox.join("request.json");
        if state.pending {
            self.restore(&mut state, "interrupted replacement".into())?;
        } else {
            let result = read(&request, 16 * 1024)
                .and_then(|bytes| Ok(serde_json::from_slice::<Ticket>(&bytes)?))
                .and_then(|ticket| {
                    // A crash can leave the request behind after the final state
                    // write rotated the challenge. Discard it without changing
                    // the recorded outcome. Only apply verifies and acts on a request.
                    if ticket.plan.challenge != state.challenge {
                        return Ok(());
                    }
                    self.apply(&mut state, ticket)
                });
            if let Err(err) = result {
                if state.pending || status(self.home)?.is_some_and(|s| s.pending) {
                    return Err(err);
                }
                state.error = Some(format!("{err:#}"));
                state.challenge = challenge()?;
                self.save(&state)?;
            }
        }
        let _ = fs::remove_file(inbox.join("candidate"));
        if request.try_exists()? {
            fs::remove_file(&request)?;
        }
        Ok(())
    }
}

fn process(home: &Path) -> Result<()> {
    let control = home.join("updates/control");
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(control.join("worker.lock"))?;
    lock.try_lock().context("another update is active")?;
    let state = status(home)?.context("missing server state")?;
    let exe = std::env::current_exe()?;
    let build = state.updater.as_ref().context("no active updater")?;
    ensure!(
        describe(&read(&exe, MAX)?)? == *build
            && exe.canonicalize()? == slot::path(&control, build)?.canonicalize()?,
        "wrong updater role"
    );
    let manager = service::manager(ServiceManagerAccess::empty())?;
    let service = manager.open_service(
        service::NAME,
        ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::START,
    )?;
    let worker = Worker {
        home,
        service,
        image: home.join("runrelay-agent.exe"),
        control,
    };
    worker.process_inbox(state)
}

fn wait_stopped(
    mut query: impl FnMut() -> Result<ServiceState>,
    mut pause: impl FnMut(),
) -> Result<()> {
    let start = Instant::now();
    loop {
        match query()? {
            ServiceState::Stopped => return Ok(()),
            ServiceState::Running if start.elapsed() < Duration::from_secs(60) => {}
            // Jobs can run for hours. Do not interrupt an acknowledged drain.
            ServiceState::StopPending => {}
            other => bail!("unexpected service state while stopping: {other:?}"),
        }
        pause();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_delayed_stop_notification_and_drain() {
        use ServiceState::*;
        let mut states = [Running, Running, StopPending, StopPending, Stopped].into_iter();
        wait_stopped(|| Ok(states.next().unwrap()), || {}).unwrap();
        assert!(states.next().is_none());
        assert!(wait_stopped(|| Ok(Paused), || {}).is_err());
    }
}

#[cfg(test)]
mod transaction {
    use super::*;
    use std::cell::Cell;

    struct FakeService {
        fail: Cell<bool>,
    }
    impl Controller for FakeService {
        fn drain(&self) -> Result<()> {
            Ok(())
        }
        fn launch(&self) -> Result<()> {
            ensure!(!self.fail.replace(false), "simulated startup failure");
            Ok(())
        }
        fn check_worker(&self, control: &Path, build: &Build) -> Result<()> {
            let path = slot::path(control, build)?;
            ensure!(describe(&read(&path, MAX)?)? == *build, "bad updater slot");
            Ok(())
        }
    }

    #[test]
    fn failure_crash_recovery_and_rollback_keep_the_pair_together() -> Result<()> {
        exercise_releases(false)
    }

    #[test]
    fn restart_after_commit_only_cleans_up_the_finished_request() -> Result<()> {
        exercise_releases(true)
    }

    fn exercise_releases(restart_before_cleanup: bool) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let control = home.join("updates/control");
        fs::create_dir_all(&control)?;
        fs::create_dir_all(home.join("updates/inbox"))?;
        let image = home.join("runrelay-agent.exe");
        let old = b"RUNRELAY_AGENT_RELEASE:1.0.0\0";
        let new = b"RUNRELAY_AGENT_RELEASE:2.0.0\0";
        fs::write(&image, old)?;
        keygen(home)?;
        let signer = pair(&read(&home.join("release.key"), 4096)?)?;
        let worker = Worker {
            home,
            control,
            image,
            service: FakeService {
                fail: Cell::new(true),
            },
        };
        let mut state = Record {
            current: describe(old)?,
            previous: None,
            updater: Some(describe(old)?),
            previous_updater: None,
            bootstrap: Some(describe(old)?),
            challenge: challenge()?,
            pending: false,
            error: None,
        };
        slot::install(&worker.control, &state.current, old)?;
        worker.save(&state)?;
        let exe = home.join("new.exe");
        fs::write(&exe, new)?;
        let out = home.join("server.zip");
        bundle::create(home, &exe, &exe, &out)?;
        let apply = |state: &mut Record, rollback: bool| -> Result<()> {
            let action = if rollback {
                crate::update::Action::Rollback
            } else {
                crate::update::Action::Upgrade {
                    exe: None,
                    package: Some(out.clone()),
                    dry_run: false,
                }
            };
            let (plan, payload, _) = bundle::prepare(home, action, state)?;
            assert_eq!(payload.len(), if rollback { 0 } else { new.len() });
            let ticket = Ticket {
                signature: encode(signer.sign(&message(&plan)?).as_ref()),
                plan,
            };
            stage(home, ticket.clone(), 0, &encode(&payload))?;
            let inbox = home.join("updates/inbox");
            if restart_before_cleanup {
                // Stop after saving the final state but before removing either file.
                worker.apply(state, ticket)?;
                let journal = worker.control.join("state.json");
                let committed = fs::read(&journal)?;
                assert!(inbox.join("request.json").is_file());
                worker.process_inbox(status(home)?.unwrap())?;
                assert!(
                    fs::read(&journal)? == committed,
                    "changed a completed update"
                );
            } else {
                worker.process_inbox(status(home)?.unwrap())?;
            }
            assert!(!inbox.join("request.json").exists());
            assert!(!inbox.join("candidate").exists());
            *state = status(home)?.unwrap();
            Ok(())
        };
        apply(&mut state, false)?;
        assert!(state.error.is_some());
        assert_eq!(fs::read(&worker.image)?, old);
        assert_eq!(state.updater, Some(describe(old)?));
        state.pending = true;
        worker.save(&state)?;
        fs::write(&worker.image, b"incomplete")?;
        worker.process_inbox(status(home)?.unwrap())?;
        let mut state = status(home)?.unwrap();
        assert!(!state.pending);
        assert_eq!(state.error.as_deref(), Some("interrupted replacement"));
        assert_eq!(fs::read(&worker.image)?, old);
        apply(&mut state, false)?;
        assert!(state.error.is_none());
        assert_eq!(state.current, describe(new)?);
        assert_eq!(state.previous_updater, Some(describe(old)?));
        apply(&mut state, true)?;
        assert_eq!(state.current, describe(old)?);
        assert_eq!(state.updater, Some(describe(old)?));
        assert_eq!(state.previous_updater, Some(describe(new)?));
        assert_eq!(fs::read(&worker.image)?, old);
        Ok(())
    }
}
