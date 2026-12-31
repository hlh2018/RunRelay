//! Windows service host for RunRelayUpdater. This fixed EXE is installed
//! separately from the signed package and is never used as an updater slot.
use super::*;
use crate::{
    BootstrapCommand,
    service::{self, Runtime},
};
use std::{
    ffi::OsString,
    sync::{OnceLock, atomic::Ordering},
};
use windows_service::{
    define_windows_service,
    service::{
        ServiceErrorControl, ServiceExitCode, ServiceInfo, ServiceStartType, ServiceState,
        ServiceType,
    },
    service_dispatcher,
};

const NAME: &str = "RunRelayUpdater";
const FILE: &str = "updater/runrelay-bootstrap.exe";
static HOME: OnceLock<PathBuf> = OnceLock::new();
define_windows_service!(entry, main);

pub(crate) fn execute(action: BootstrapCommand, home: &Path, json: bool) -> Result<()> {
    let home = std::path::absolute(home)?;
    ensure!(
        std::env::current_exe()?.canonicalize()? == home.join(FILE).canonicalize()?,
        "use the installed updater/runrelay-bootstrap.exe"
    );
    match action {
        BootstrapCommand::Check => {
            let (state, bootstrap) = inspect(&home)?;
            let report = json!({"name":NAME,"agent":state.current,"bootstrap":bootstrap,
                "initialized":state.updater.is_some(),"updater":state.updater.as_ref().unwrap_or(&state.current),
                "pending":state.pending});
            crate::print_item(&report, json)
        }
        BootstrapCommand::Install => install(&home, json),
        BootstrapCommand::Run => {
            HOME.set(home).map_err(|_| anyhow!("already configured"))?;
            service_dispatcher::start(NAME, entry).context("run via Windows SCM")
        }
        BootstrapCommand::Info => unreachable!(),
    }
}

pub(super) fn install(home: &Path, json: bool) -> Result<()> {
    let (state, _) = inspect(home)?;
    ensure!(
        !state.pending,
        "finish current deployment before installing"
    );
    let info = ServiceInfo {
        name: NAME.into(),
        display_name: "RunRelay Updater".into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: home.join(FILE),
        launch_arguments: vec!["--home".into(), home.as_os_str().to_owned(), "run".into()],
        dependencies: vec![],
        account_name: Some(r"NT AUTHORITY\LocalService".into()),
        account_password: None,
    };
    service::register(info)?;
    crate::print_item(&json!({"name":NAME,"state":"stopped"}), json)
}

fn main(_: Vec<OsString>) {
    let Some(home) = HOME.get() else { return };
    service::dispatch(NAME, home, |runtime| run(home, runtime))
}

// Only read fixed paths. In particular, the administrator's check command
// must not launch a program chosen by a less privileged service account.
fn inspect(home: &Path) -> Result<(Record, Build)> {
    for rel in ["", "updater", "updates", "updates/control", "updates/inbox"] {
        ensure!(
            files::metadata(&home.join(rel))?.is_dir(),
            "missing node directory {rel}"
        );
    }
    ensure!(
        read(&home.join("release.pub"), 32)?.len() == 32,
        "bad public key"
    );
    let bootstrap = describe_role(
        &read(&home.join(FILE), MAX)?,
        b"RUNRELAY_BOOTSTRAP_RELEASE:",
    )?;
    let image = home.join("runrelay-agent.exe");
    let state = match status(home)? {
        Some(s) => s,
        None => Record {
            current: describe(&read(&image, MAX)?)?,
            previous: None,
            updater: None,
            previous_updater: None,
            bootstrap: None,
            challenge: String::new(),
            pending: false,
            error: None,
        },
    };
    // Recovery must be possible even when the main executable is half-written.
    if !state.pending {
        ensure!(
            describe(&read(&image, MAX)?)? == state.current,
            "installed agent differs from protected state"
        );
    }
    if let Some(build) = &state.updater {
        let path = slot::path(&home.join("updates/control"), build)?;
        ensure!(
            describe(&read(&path, MAX)?)? == *build,
            "selected updater differs from protected state"
        );
    } else {
        ensure!(
            !state.pending && !home.join("updates/inbox/request.json").try_exists()?,
            "finish legacy upgrade before installing bootstrap"
        );
        ensure!(
            state.current.version.parse::<semver::Version>()? >= semver::Version::new(0, 5, 0),
            "first installation requires an agent with updater support (0.5.0 or newer)"
        );
    }
    Ok((state, bootstrap))
}

fn initialize(home: &Path, control: &Path) -> Result<Record> {
    let (mut state, bootstrap) = inspect(home)?;
    let fresh = state.updater.is_none();
    if fresh {
        // A fresh install seeds the updatable worker from the protected Agent,
        // which implements 'updater probe/apply'. The fixed launcher does not.
        let data = read(&home.join("runrelay-agent.exe"), MAX)?;
        slot::install(control, &state.current, &data)?;
        state.updater = Some(state.current.clone());
        state.previous_updater = state.previous.as_ref().map(|_| state.current.clone());
        state.challenge = challenge()?;
    }
    slot::probe(
        control,
        state.updater.as_ref().context("missing active updater")?,
    )?;
    if fresh || state.bootstrap.as_ref() != Some(&bootstrap) {
        state.bootstrap = Some(bootstrap);
        let path = control.join("state.json");
        if fresh {
            files::write_json(&path, &state)?;
        } else {
            // Preserve any metadata introduced by a newer worker.
            let mut raw: Value = files::read_json(&path)?;
            raw["bootstrap"] = json!(state.bootstrap);
            files::write_json(&path, &raw)?;
        }
    }
    Ok(state)
}

fn prune(control: &Path, state: &Record) -> Result<()> {
    if state.pending {
        return Ok(());
    }
    for entry in fs::read_dir(control)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(hash) = name
            .to_str()
            .and_then(|s| s.strip_prefix("updater-"))
            .and_then(|s| s.strip_suffix(".exe"))
        else {
            continue;
        };
        if hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && entry.file_type()?.is_file()
            && ![&state.updater, &state.previous_updater]
                .into_iter()
                .flatten()
                .any(|build| build.sha256 == hash)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

fn invoke(home: &Path, control: &Path, state: &Record) -> Result<()> {
    let output = slot::command(
        control,
        state.updater.as_ref().context("missing active updater")?,
    )?
    .arg("--home")
    .arg(home)
    .args(["updater", "apply"])
    .output()?;
    ensure!(
        output.status.success(),
        "updater failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn run(home: &Path, runtime: &Runtime) -> Result<()> {
    let control = home.join("updates/control");
    let mut state = initialize(home, &control)?;
    let request = home.join("updates/inbox/request.json");
    runtime.update(ServiceState::Running, 0, ServiceExitCode::NO_ERROR)?;
    while !runtime.stop.load(Ordering::Acquire) {
        if state.pending || request.try_exists()? {
            if let Err(err) = invoke(home, &control, &state) {
                state = status(home)?.context("lost protected state")?;
                if !state.pending {
                    return Err(err);
                }
                // A failed/crashed child can leave an interrupted transaction.
                // Recovery runs under the last committed worker's identity.
                invoke(home, &control, &state).context("restore interrupted deployment")?;
            }
            state = status(home)?.context("lost protected state")?;
            let _ = prune(&control, &state);
        }
        thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}
