//! Windows SCM adapter. Only installation provisions limits.json. Only the
//! dispatcher runs the agent.
use crate::{agent, print_item, transport};
use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde_json::json;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
    ServiceInfo, ServiceSidType, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{
    self, ServiceControlHandlerResult, ServiceStatusHandle,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

pub(crate) const NAME: &str = "RunRelayAgent";
const DISPLAY: &str = "RunRelay Agent";
const ACCOUNT: &str = r"NT AUTHORITY\LocalService";
const NOT_FOUND: i32 = 1060; // ERROR_SERVICE_DOES_NOT_EXIST
const TIMEOUT: Duration = Duration::from_secs(60);

#[cfg(test)]
mod tests;

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Register and grant the service read/write access to limits.json (administrator)
    Install {
        #[arg(long, value_parser = address, default_value = "127.0.0.1:7643")]
        listen: SocketAddr,
    },
    /// Start and wait until the listener is ready
    Start,
    /// Stop accepting work and drain running jobs
    Stop,
    /// Stop, drain and start the installed service
    Restart,
    /// Query the local Windows service without starting it
    Status,
    /// Remove a stopped service, preserving identity and jobs
    Uninstall,
    #[command(hide = true)]
    Run {
        #[arg(long, value_parser = address)]
        listen: SocketAddr,
    },
}

fn address(value: &str) -> Result<SocketAddr> {
    let addr: SocketAddr = value.parse()?;
    ensure!(addr.port() != 0, "service requires a fixed port");
    Ok(addr)
}

pub(crate) fn manager(access: ServiceManagerAccess) -> Result<ServiceManager> {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | access)
        .context("open Windows service manager (administration requires elevation)")
}

fn install(home: &Path, listen: SocketAddr) -> Result<Service> {
    transport::server_config(home)?;
    let info = ServiceInfo {
        name: NAME.into(),
        display_name: DISPLAY.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: std::env::current_exe()?,
        launch_arguments: vec![
            "--home".into(),
            std::path::absolute(home)?.into_os_string(),
            "service".into(),
            "run".into(),
            "--listen".into(),
            listen.to_string().into(),
        ],
        dependencies: vec![],
        account_name: Some(ACCOUNT.into()),
        account_password: None,
    };
    let service = register(info)?;
    if let Err(error) = grant_limits(home, &format!(r"NT SERVICE\{NAME}")) {
        service
            .delete()
            .context("limits.json setup failed and service rollback failed")?;
        return Err(error.context("configure access to limits.json"));
    }
    Ok(service)
}

fn grant_limits(home: &Path, principal: &str) -> Result<()> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    ensure!(crate::files::metadata(home)?.is_dir(), "invalid Agent home");
    crate::scheduler::Limits::prepare(home)?;
    // Resolve the utility independently of the elevated caller's working
    // directory and PATH. Don't replace existing grants or inherit to children.
    let mut buf = [0u16; 260];
    // SAFETY: buf is writable for the supplied number of UTF-16 code units.
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    ensure!(
        len > 0 && len < buf.len(),
        "cannot find Windows system directory"
    );
    let system = PathBuf::from(OsString::from_wide(&buf[..len]));
    let output = std::process::Command::new(system.join("icacls.exe"))
        .arg(std::path::absolute(home)?.join("limits.json"))
        .arg("/grant")
        .arg(format!("{principal}:(R,W)"))
        .arg("/L")
        .output()?;
    ensure!(
        output.status.success(),
        "grant limits.json read/write access to {principal} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

pub(crate) fn register(info: ServiceInfo) -> Result<Service> {
    let manager = manager(ServiceManagerAccess::CREATE_SERVICE)?;
    let service = manager
        .create_service(
            &info,
            ServiceAccess::CHANGE_CONFIG
                | ServiceAccess::QUERY_STATUS
                | ServiceAccess::START
                | ServiceAccess::DELETE,
        )
        .context("register service (existing registrations are never overwritten)")?;
    if let Err(err) = configure(&service) {
        service
            .delete()
            .context("configuration failed and registration rollback failed")?;
        return Err(err);
    }
    Ok(service)
}

fn configure(service: &Service) -> Result<()> {
    // Enables a distinct ACL principal NT SERVICE\RunRelayAgent under LocalService.
    service.set_config_service_sid_info(ServiceSidType::Unrestricted)?;
    service.set_delayed_auto_start(true)?;
    service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86400)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![ServiceAction {
            action_type: ServiceActionType::Restart,
            delay: Duration::from_secs(5),
        }]),
    })?;
    Ok(())
}

pub(crate) fn wait(service: &Service, goal: ServiceState) -> Result<()> {
    let started = Instant::now();
    loop {
        let status = service.query_status()?;
        if status.current_state == goal {
            return Ok(());
        }
        if status.current_state == ServiceState::Stopped {
            bail!(
                "service startup failed ({:?}), check home permissions, service.log and listener",
                status.exit_code
            );
        }
        ensure!(
            started.elapsed() < TIMEOUT,
            "service is still {:?}; check service status before retrying",
            status.current_state
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn report(service: &Service, json: bool) -> Result<()> {
    let status = service.query_status()?;
    let state = match status.current_state {
        ServiceState::Running => "running",
        ServiceState::Stopped => "stopped",
        ServiceState::StartPending => "start_pending",
        ServiceState::StopPending => "stop_pending",
        ServiceState::Paused => "paused",
        ServiceState::PausePending => "pause_pending",
        ServiceState::ContinuePending => "continue_pending",
    };
    print_item(
        &json!({"name":NAME,"state":state,"pid":status.process_id}),
        json,
    )
}

pub(crate) fn execute(action: Action, home: &Path, json: bool) -> Result<()> {
    let needed = match action {
        Action::Run { listen } => {
            SETTINGS
                .set((home.to_owned(), listen))
                .map_err(|_| anyhow::anyhow!("dispatcher already configured"))?;
            return service_dispatcher::start(NAME, service_entry).context("run via Windows SCM");
        }
        Action::Install { listen } => return report(&install(home, listen)?, json),
        Action::Status => ServiceAccess::empty(),
        Action::Start => ServiceAccess::START,
        Action::Stop => ServiceAccess::STOP,
        Action::Restart => ServiceAccess::START | ServiceAccess::STOP,
        Action::Uninstall => ServiceAccess::DELETE,
    };
    let manager = manager(ServiceManagerAccess::empty())?;
    let access = ServiceAccess::QUERY_STATUS | needed;
    let access = if needed.is_empty() {
        access
    } else {
        access | ServiceAccess::QUERY_CONFIG
    };
    let service = match manager.open_service(NAME, access) {
        Err(windows_service::Error::Winapi(e))
            if e.raw_os_error() == Some(NOT_FOUND)
                && matches!(action, Action::Status | Action::Uninstall) =>
        {
            return print_item(
                &json!({"name": NAME, "state":"not_installed","pid":null}),
                json,
            );
        }
        r => r.context("open RunRelayAgent (check installation and administrator privileges)")?,
    };
    if matches!(action, Action::Status) {
        return report(&service, json);
    }
    let config = service.query_config()?;
    let command = config.executable_path.to_string_lossy();
    let exe = std::env::current_exe()?;
    let exe = exe.to_string_lossy();
    ensure!(
        config.display_name == DISPLAY
            && (command.starts_with(&format!("\"{exe}\" --home "))
                || command.starts_with(&format!("{exe} --home "))),
        "registration belongs to a different executable; use the installed runrelay-agent"
    );
    if matches!(action, Action::Uninstall) {
        ensure!(
            service.query_status()?.current_state == ServiceState::Stopped,
            "stop the service before uninstalling"
        );
        service.delete()?;
        drop(service);
        return print_item(
            &json!({"name":NAME, "state":"marked_for_deletion","pid":null}),
            json,
        );
    }
    if matches!(action, Action::Stop | Action::Restart) {
        match service.query_status()?.current_state {
            ServiceState::Stopped | ServiceState::StopPending => {}
            _ => {
                service.stop()?;
            }
        }
        wait(&service, ServiceState::Stopped)?;
    }
    if matches!(action, Action::Start | Action::Restart) {
        if service.query_status()?.current_state == ServiceState::Stopped {
            service.start::<&str>(&[])?;
        }
        wait(&service, ServiceState::Running)?;
    }
    report(&service, json)
}

// SCM passes service-start arguments to its callback, not the installed process
// command line. Keep the already parsed, fixed home and endpoint for this process.
static SETTINGS: OnceLock<(PathBuf, SocketAddr)> = OnceLock::new();
define_windows_service!(service_entry, service_main);

pub(crate) struct Runtime {
    status: ServiceStatusHandle,
    pub stop: Arc<AtomicBool>,
    home: &'static Path,
}

impl Runtime {
    pub fn update(
        &self,
        state: ServiceState,
        checkpoint: u32,
        exit_code: ServiceExitCode,
    ) -> Result<()> {
        self.status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running {
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
            } else {
                ServiceControlAccept::empty()
            },
            exit_code,
            checkpoint,
            wait_hint: if checkpoint == 0 {
                Duration::ZERO
            } else {
                Duration::from_secs(30)
            },
            process_id: None,
        })?;
        Ok(())
    }

    fn diagnostic(&self, message: &str) {
        if let Ok(mut file) = OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.home.join("service.log"))
        {
            let _ = writeln!(file, "{} {message}", crate::protocol::now());
        }
    }
}

impl agent::Runtime for Runtime {
    fn ready(&self, _: SocketAddr) -> Result<()> {
        self.update(ServiceState::Running, 0, ServiceExitCode::NO_ERROR)
    }
    fn stop_signal(&self) -> Option<&AtomicBool> {
        Some(&self.stop)
    }
    fn draining(&self, checkpoint: u32) -> Result<()> {
        self.update(
            ServiceState::StopPending,
            checkpoint,
            ServiceExitCode::NO_ERROR,
        )
    }
    fn warning(&self, id: &str, warning: &str) {
        self.diagnostic(&format!("{id}: {warning}"));
    }
}

fn service_main(_: Vec<OsString>) {
    let Some((home, listen)) = SETTINGS.get() else {
        return;
    };
    dispatch(NAME, home, |runtime| {
        agent::serve(home, &listen.to_string(), runtime)
    })
}

pub(crate) fn dispatch(name: &str, home: &'static Path, run: impl FnOnce(&Runtime) -> Result<()>) {
    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    let Ok(status) = service_control_handler::register(name, move |event| match event {
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        ServiceControl::Stop | ServiceControl::Shutdown => {
            signal.store(true, Ordering::Release);
            ServiceControlHandlerResult::NoError
        }
        _ => ServiceControlHandlerResult::NotImplemented,
    }) else {
        return;
    };
    let runtime = Runtime { status, stop, home };
    let outcome = runtime
        .update(ServiceState::StartPending, 1, ServiceExitCode::NO_ERROR)
        .and_then(|_| run(&runtime));
    let code = match outcome {
        Ok(()) => ServiceExitCode::NO_ERROR,
        Err(err) => {
            runtime.diagnostic(&format!("{name}: {err:#}"));
            ServiceExitCode::ServiceSpecific(1)
        }
    };
    let _ = runtime.update(ServiceState::Stopped, 0, code);
}
