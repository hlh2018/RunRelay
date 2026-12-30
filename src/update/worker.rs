//! Optional Windows service. No listener or shell. Only the fixed agent image
//! is writable and the control directory is independent of the upload inbox.
use super::*;
use crate::service::{self, Runtime};
use std::{
    ffi::OsString,
    sync::{OnceLock, atomic::Ordering},
};
use windows_service::{
    define_windows_service,
    service::{
        Service, ServiceAccess, ServiceErrorControl, ServiceExitCode, ServiceInfo,
        ServiceStartType, ServiceState, ServiceType,
    },
    service_dispatcher,
    service_manager::ServiceManagerAccess,
};

const NAME: &str = "RunRelayUpdater";
static HOME: OnceLock<PathBuf> = OnceLock::new();
define_windows_service!(entry, main);

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Register a protected helper copy under HOME/updater (administrator)
    Install,
    #[command(hide = true)]
    Run,
}

pub(crate) fn execute(action: Action, home: &Path, json: bool) -> Result<()> {
    let home = std::path::absolute(home)?;
    match action {
        Action::Install => {
            let exe = std::env::current_exe()?;
            ensure!(
                exe.canonicalize()? == home.join("updater/runrelay-agent.exe").canonicalize()?,
                "use the separate updater copy"
            );
            ensure!(
                read(&home.join("release.pub"), 32)?.len() == 32,
                "missing release public key"
            );
            let info = ServiceInfo {
                name: NAME.into(),
                display_name: "RunRelay Updater".into(),
                service_type: ServiceType::OWN_PROCESS,
                start_type: ServiceStartType::AutoStart,
                error_control: ServiceErrorControl::Normal,
                executable_path: exe,
                launch_arguments: vec![
                    "--home".into(),
                    home.into_os_string(),
                    "updater".into(),
                    "run".into(),
                ],
                dependencies: vec![],
                account_name: Some(r"NT AUTHORITY\LocalService".into()),
                account_password: None,
            };
            service::register(info)?;
            crate::print_item(&json!({"name":NAME,"state":"stopped"}), json)
        }
        Action::Run => {
            HOME.set(home).map_err(|_| anyhow!("already configured"))?;
            service_dispatcher::start(NAME, entry).context("run via Windows SCM")
        }
    }
}

fn main(_: Vec<OsString>) {
    let Some(home) = HOME.get() else { return };
    service::dispatch(NAME, home, |runtime| run(home, runtime))
}

fn challenge() -> Result<String> {
    use ring::rand::SecureRandom;
    let mut nonce = [0; 32];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow!("nonce generation failed"))?;
    Ok(encode(&nonce))
}

struct Worker<'a> {
    home: &'a Path,
    control: PathBuf,
    service: Service,
    image: PathBuf,
}

impl Worker<'_> {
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
        match self.service.query_status()?.current_state {
            ServiceState::Stopped | ServiceState::StopPending => {}
            ServiceState::Running => {
                self.service.stop()?;
            }
            other => bail!("cannot replace during {other:?}"),
        }
        // ControlService returns when the handler accepts the signal. The
        // listener may still be finishing its accept loop before StopPending.
        wait_stopped(
            || Ok(self.service.query_status()?.current_state),
            || thread::sleep(Duration::from_millis(200)),
        )?;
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
        self.service.start::<&str>(&[])?;
        service::wait(&self.service, ServiceState::Running)?;
        thread::sleep(Duration::from_secs(1));
        ensure!(
            self.service.query_status()?.current_state == ServiceState::Running,
            "agent did not stay running"
        );
        Ok(())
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
        let source = if plan.rollback {
            self.snapshot(&plan.target)?
        } else {
            self.home.join("updates/inbox/candidate")
        };
        // Never reopen a user-writable candidate after validation.
        let data = read(&source, MAX)?;
        ensure!(describe(&data)? == plan.target, "bad candidate digest");
        self.backup(&state.current)?;
        state.pending = true;
        self.save(state)?;
        if let Err(e) = self.replace(&plan.target, &data) {
            return self.restore(state, format!("{e:#}"));
        }
        let old = state.previous.take();
        state.previous = Some(std::mem::replace(&mut state.current, plan.target));
        state.pending = false;
        state.error = None;
        state.challenge = challenge()?;
        self.save(state)?;
        if let Some(build) = old
            && Some(&build) != state.previous.as_ref()
        {
            let _ = fs::remove_file(self.snapshot(&build)?);
        }
        Ok(())
    }
}

fn run(home: &Path, runtime: &Runtime) -> Result<()> {
    ensure!(
        read(&home.join("release.pub"), 32)?.len() == 32,
        "bad public key"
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
        control: home.join("updates/control"),
    };
    let mut state = if let Some(mut s) = status(home)? {
        if s.pending {
            worker.restore(&mut s, "interrupted replacement".into())?;
        }
        ensure!(
            describe(&read(&worker.image, MAX)?)? == s.current,
            "installed agent does not match updater record"
        );
        s
    } else {
        let s = Record {
            current: describe(&read(&worker.image, MAX)?)?,
            previous: None,
            challenge: challenge()?,
            pending: false,
            error: None,
        };
        worker.save(&s)?;
        s
    };
    let inbox = home.join("updates/inbox");
    let request = inbox.join("request.json");
    runtime.update(ServiceState::Running, 0, ServiceExitCode::NO_ERROR)?;
    while !runtime.stop.load(Ordering::Acquire) {
        if request.try_exists()? {
            let result = read(&request, 16 * 1024)
                .and_then(|bytes| Ok(serde_json::from_slice::<Ticket>(&bytes)?))
                .and_then(|ticket| worker.apply(&mut state, ticket));
            if let Err(err) = result {
                if state.pending || status(home)?.is_some_and(|s| s.pending) {
                    return Err(err);
                }
                state.error = Some(format!("{err:#}"));
                state.challenge = challenge()?;
                worker.save(&state)?;
            }
            let _ = fs::remove_file(inbox.join("candidate"));
            fs::remove_file(&request)?;
        }
        thread::sleep(Duration::from_millis(500));
    }
    Ok(())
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
