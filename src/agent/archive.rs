//! A job keeps its identity after its directory has been retired.
//! Commit the small record before moving the directory out of the live namespace.
use super::*;
use crate::protocol::History;
use sha2::{Digest, Sha256};

pub(super) enum Owner {
    Sweep,
    Worker,
}

pub(super) const PENDING: &str = ".retiring-";

fn digest(manifest: &Manifest) -> Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(manifest)?)
    ))
}

pub(super) fn reply(root: &Path, request: &Request) -> Result<Option<Reply>> {
    let id = match request {
        Request::Begin { manifest } => &manifest.id,
        Request::Status { id }
        | Request::Inspect { id }
        | Request::Start { id }
        | Request::Log { id, .. }
        | Request::Results { id }
        | Request::Get { id, .. }
        | Request::ConfirmFetch { id, .. }
        | Request::Put { id, .. } => id,
        _ => return Ok(None),
    };
    files::job_id(id)?;
    let Some(mut history) = Job(root.join(id)).history()? else {
        if matches!(request, Request::Begin { .. }) {
            ensure!(
                !root.join(format!("{PENDING}{id}")).try_exists()?,
                "retirement pending, history unavailable"
            );
        }
        return Ok(None);
    };
    // Preserve the original record on disk for crash recovery. Never expose an
    // expired upload/queue entry as resumable or tell wait to keep polling.
    if !history.state.terminal() {
        history.state.status = Status::Interrupted;
        history.state.finished_at_ms = Some(history.job_expired_at_ms);
        history.state.error = Some("job expired before completion".into());
    }
    Ok(Some(match request {
        Request::Begin { manifest } => {
            manifest.validate()?;
            ensure!(
                digest(manifest)? == history.manifest_sha256,
                "job ID already associated with a different package"
            );
            Reply::Accepted {
                state: history.state,
                offsets: Vec::new(),
            }
        }
        Request::Status { .. } | Request::Start { .. } => Reply::State {
            state: history.state,
        },
        Request::Inspect { .. } => Reply::Archived { history },
        Request::Log { .. } => bail!("logs expired"),
        _ => bail!("job files expired"),
    }))
}

// Reject links (including Windows junctions) anywhere in a job. Never resolve
// a child path supplied by the program to select a recursive deletion target.
fn check_tree(root: &Path) -> Result<()> {
    ensure!(files::metadata(root)?.is_dir(), "invalid job directory");
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let meta = files::metadata(&path)?;
            if meta.is_dir() {
                dirs.push(path);
            } else {
                ensure!(meta.is_file(), "unexpected file type");
            }
        }
    }
    Ok(())
}

fn move_expired(job: &Path, pending: &Path) -> Result<()> {
    // Windows can briefly keep a child file open after the job has stopped.
    // Only retry the rename, never republish history or repeat termination.
    #[cfg(windows)]
    for delay in [10, 20, 40, 80, 160] {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
        match fs::rename(job, pending) {
            Ok(()) => return Ok(()),
            Err(e)
                if matches!(
                    e.raw_os_error().map(|code| code as u32),
                    Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
                ) =>
            {
                std::thread::sleep(Duration::from_millis(delay))
            }
            Err(e) => return Err(e.into()),
        }
    }
    fs::rename(job, pending).context("move expired job to pending deletion")
}

pub(super) fn finish(root: &Path, id: &str) -> Result<()> {
    files::job_id(id)?;
    let pending = root.join(format!("{PENDING}{id}"));
    if !pending.try_exists()? {
        return Ok(());
    }
    ensure!(
        Job(root.join(id)).history()?.is_some(),
        "missing retirement record"
    );
    check_tree(&pending)?;
    ensure!(
        pending.canonicalize()? == pending,
        "unexpected retirement path"
    );
    fs::remove_dir_all(pending)?;
    Ok(())
}

impl Job {
    fn root_id(&self) -> Result<(&Path, &str)> {
        let root = self.0.parent().context("missing jobs directory")?;
        let id = self
            .0
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid job name")?;
        files::job_id(id)?;
        Ok((root, id))
    }

    pub(super) fn history(&self) -> Result<Option<History>> {
        let (root, id) = self.root_id()?;
        let dir = root.join(".history");
        if !dir.try_exists()? {
            return Ok(None);
        }
        ensure!(files::metadata(&dir)?.is_dir(), "invalid history directory");
        let path = dir.join(format!("{id}.json"));
        if !path.try_exists()? {
            return Ok(None);
        }
        let h: History = read_json(&path)?;
        ensure!(
            h.state.id == id && h.manifest_sha256.len() == 64,
            "invalid job history"
        );
        Ok(Some(h))
    }

    pub(super) fn retire(&self, time: u64, scheduler: &Scheduler, owner: Owner) -> Result<()> {
        let (root, id) = self.root_id()?;
        let created = self.state()?.created_at_ms;
        if !scheduler.policy.read().unwrap().expired(created, time) && self.history()?.is_none() {
            return Ok(());
        }
        check_tree(&self.0)?;
        ensure!(self.0.canonicalize()? == self.0, "unexpected job path");
        let pending = root.join(format!("{PENDING}{id}"));
        {
            // Keep long file checks and recursive removal outside the request lock.
            #[expect(
                clippy::readonly_write_lock,
                reason = "publication and rename must exclude in-flight job requests"
            )]
            let current = scheduler.policy.write().unwrap();
            let previous = self.history()?;
            if previous.is_none() && !current.expired(created, time) {
                return Ok(());
            }
            if matches!(owner, Owner::Sweep) && !scheduler.withdraw(id) {
                // A live worker will stop and wait on its own process group first.
                return Ok(());
            }
            let state = self.state()?;
            ensure!(created == state.created_at_ms, "changed job identity");
            let manifest_sha256 = digest(&self.manifest()?)?;
            #[cfg(windows)]
            if matches!(owner, Owner::Sweep)
                && matches!(state.status, Status::Running | Status::Interrupted)
            {
                process::windows::stop_recovered(self)?;
            }
            ensure!(!pending.try_exists()?, "previous retirement pending");
            if let Some(h) = previous {
                ensure!(
                    h.manifest_sha256 == manifest_sha256 && h.state == state,
                    "history conflict"
                );
            } else {
                let (stdout_bytes, stderr_bytes, _) = self.log_sizes().unwrap_or_default();
                let h = History {
                    state,
                    manifest_sha256,
                    job_expired_at_ms: time,
                    fetched_at_ms: self.receipt().ok().flatten().map(|r| r.at),
                    stdout_bytes,
                    stderr_bytes,
                };
                let dir = root.join(".history");
                fs::create_dir_all(&dir)?;
                ensure!(files::metadata(&dir)?.is_dir(), "invalid history directory");
                write_json(&dir.join(format!("{id}.json")), &h)?;
            }
            move_expired(&self.0, &pending)?;
        }
        finish(root, id)
    }
}
