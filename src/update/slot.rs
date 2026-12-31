//! Updater files are addressed by the digest in protected service state.
use super::*;
use std::process::Command;

pub(super) fn path(control: &Path, build: &Build) -> Result<PathBuf> {
    ensure!(
        build.sha256.len() == 64 && build.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid updater slot"
    );
    Ok(control.join(format!("updater-{}.exe", build.sha256)))
}

pub(super) fn install(control: &Path, build: &Build, data: &[u8]) -> Result<()> {
    ensure!(describe(data)? == *build, "bad updater digest");
    let slot = path(control, build)?;
    if slot.try_exists()? && describe(&read(&slot, MAX)?)? == *build {
        return Ok(());
    }
    let mut tmp = NamedTempFile::new_in(control)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(&slot)?;
    Ok(())
}

pub(super) fn command(control: &Path, build: &Build) -> Result<Command> {
    let exe = path(control, build)?;
    ensure!(
        describe(&read(&exe, MAX)?)? == *build,
        "updater does not match protected state"
    );
    let mut cmd = Command::new(exe);
    cmd.current_dir(control);
    Ok(cmd)
}

pub(super) fn probe(control: &Path, build: &Build) -> Result<()> {
    let output = command(control, build)?
        .args(["updater", "probe"])
        .output()?;
    ensure!(
        output.status.success()
            && String::from_utf8(output.stdout)?.trim()
                == format!("RunRelay updater v1 {}", build.version),
        "updater probe failed"
    );
    Ok(())
}
