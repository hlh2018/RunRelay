use super::*;
use crate::{package::Role, protocol::Stream};
use serde::{Deserialize, Serialize};
use std::thread;

const DAY: u64 = 86_400_000;
#[derive(Serialize, Deserialize)]
pub(super) struct Receipt {
    pub at: u64,
    digest: String,
}
#[derive(Serialize, Deserialize)]
struct LogSizes {
    stdout: u64,
    stderr: u64,
}

// The service may only have write access to jobs/ and cache/. Never rewrite
// the administrator's limits.json or widen the service's permissions.
const OVERRIDE: &str = ".retention.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Setting {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    job_retention_days: Option<u16>,
}

impl Policy {
    pub(super) fn load(root: &Path, limits: &Limits) -> Result<Self> {
        ensure!(files::metadata(root)?.is_dir(), "invalid jobs directory");
        let path = root.join(OVERRIDE);
        if path.try_exists()? {
            let setting: Setting = read_json(&path)?;
            Limits::validate_days(setting.job_retention_days)?;
            Ok(Self::Jobs {
                days: setting.job_retention_days,
                remote: true,
            })
        } else if limits.legacy_retention() {
            Ok(Self::Legacy {
                logs: limits.log_retention_days.flatten(),
                fetched: limits.fetched_retention_days.flatten(),
            })
        } else {
            Ok(Self::Jobs {
                days: limits.job_retention_days.unwrap_or(Some(30)),
                remote: false,
            })
        }
    }

    pub(super) fn set(&mut self, root: &Path, days: Option<u16>) -> Result<()> {
        Limits::validate_days(days)?;
        ensure!(files::metadata(root)?.is_dir(), "invalid jobs directory");
        write_json(
            &root.join(OVERRIDE),
            &Setting {
                job_retention_days: days,
            },
        )?;
        *self = Self::Jobs { days, remote: true };
        Ok(())
    }

    pub(super) fn report(self, report: &mut serde_json::Value) {
        let (mode, remote, jobs, logs, fetched) = match self {
            Self::Jobs { days, remote } => ("jobs", remote, days, None, None),
            Self::Legacy { logs, fetched } => ("legacy", false, None, logs, fetched),
        };
        report["retention_mode"] = json!(mode);
        report["retention_override"] = json!(remote);
        report["job_retention_days"] = json!(jobs);
        report["job_retention_basis"] = match self {
            Self::Jobs { .. } => json!("created_at_ms"),
            Self::Legacy { .. } => serde_json::Value::Null,
        };
        report["log_retention_days"] = json!(logs);
        report["fetched_retention_days"] = json!(fetched);
    }

    pub(super) fn expired(self, created_at_ms: u64, time: u64) -> bool {
        matches!(self, Self::Jobs { days, .. } if due(created_at_ms, time, days))
    }
}

pub(super) struct Cleanup(mpsc::Sender<()>, Option<thread::JoinHandle<()>>);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = self.0.send(());
        if let Some(worker) = self.1.take() {
            let _ = worker.join();
        }
    }
}

pub(super) fn start(
    root: &Path,
    scheduler: &Arc<Scheduler>,
    runtime: &impl Runtime,
) -> Result<Cleanup> {
    sweep(root, scheduler, |id, msg| runtime.warning(id, msg))?;
    let root = root.to_owned();
    let worker = scheduler.clone();
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new().spawn(move || {
        while rx.recv_timeout(Duration::from_secs(3600)) == Err(mpsc::RecvTimeoutError::Timeout) {
            if let Err(err) = sweep(&root, &worker, |id, msg| eprintln!("{id}: {msg}")) {
                eprintln!("retention failed: {err:#}");
            }
        }
    })?;
    Ok(Cleanup(tx, Some(handle)))
}

fn sweep(root: &Path, scheduler: &Scheduler, warn: impl Fn(&str, &str)) -> Result<()> {
    ensure!(files::metadata(root)?.is_dir(), "invalid jobs directory");
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let result = if let Some(id) = name.strip_prefix(archive::PENDING) {
            archive::finish(root, id)
        } else if files::job_id(name).is_ok() {
            let job = Job(entry.path());
            let current = scheduler.policy.read().unwrap();
            match *current {
                Policy::Jobs { .. } => {
                    drop(current);
                    job.retire(now(), scheduler, archive::Owner::Sweep)
                }
                Policy::Legacy { logs, fetched } => job.expire(now(), logs, fetched),
            }
        } else {
            continue;
        };
        if let Err(error) = result {
            warn(name, &format!("retention skipped: {error:#}"));
        }
    }
    Ok(())
}

fn due(at: u64, time: u64, days: Option<u16>) -> bool {
    days.is_some_and(|d| time.saturating_sub(at) >= u64::from(d) * DAY)
}

impl Job {
    pub(super) fn receipt(&self) -> Result<Option<Receipt>> {
        let path = self.0.join("fetched.json");
        if path.try_exists()? {
            Ok(Some(read_json(&path)?))
        } else {
            Ok(None)
        }
    }

    pub(super) fn confirm(&self, digest: &str) -> Result<Reply> {
        let results = self.results()?;
        ensure!(
            !results.is_empty()
                && results::missing(&self.manifest()?.expected_outputs, &results).is_none()
                && results::digest(&results)? == digest,
            "invalid result receipt"
        );
        let fetched_at_ms = match self.receipt()? {
            Some(r) => {
                ensure!(r.digest == digest, "receipt mismatch");
                r.at
            }
            None => {
                let at = now();
                write_json(
                    &self.0.join("fetched.json"),
                    &Receipt {
                        at,
                        digest: digest.into(),
                    },
                )?;
                at
            }
        };
        Ok(Reply::Confirmed { fetched_at_ms })
    }

    pub(super) fn files_expired(&self) -> Result<bool> {
        Ok(self.0.join("files_expired.json").try_exists()?)
    }

    pub(super) fn log_sizes(&self) -> Result<(u64, u64, bool)> {
        let sizes = || -> Result<_> {
            Ok((
                files::metadata(&self.0.join("stdout.log"))?.len(),
                files::metadata(&self.0.join("stderr.log"))?.len(),
                false,
            ))
        };
        let marker = self.0.join("logs_expired.json");
        if !marker.try_exists()?
            && let Ok(s) = sizes()
        {
            return Ok(s);
        }
        let s: LogSizes = read_json(&marker)?;
        Ok((s.stdout, s.stderr, true))
    }

    pub(super) fn read_log(
        &self,
        stream: Stream,
        offset: u64,
        limit: usize,
    ) -> Result<(Vec<u8>, bool)> {
        let data = files::chunk(&self.0.join(stream.filename()), offset, limit);
        ensure!(
            !self.0.join("logs_expired.json").try_exists()?,
            "logs expired"
        );
        data
    }

    // Commit the expiry markers first. Retry partial cleanups on the next sweep.
    fn expire(&self, time: u64, logs: Option<u16>, fetched: Option<u16>) -> Result<()> {
        let state = self.state()?;
        if !matches!(state.status, Status::Succeeded | Status::Failed) {
            return Ok(());
        }
        let Some(finish) = state.finished_at_ms else {
            return Ok(());
        };
        if due(finish, time, logs) {
            let (stdout, stderr, expired) = self.log_sizes()?;
            if !expired {
                write_json(
                    &self.0.join("logs_expired.json"),
                    &LogSizes { stdout, stderr },
                )?
            }
            for name in ["stdout.log", "stderr.log"] {
                let path = self.0.join(name);
                if path.try_exists()? {
                    files::regular(&path)?;
                    fs::remove_file(path)?;
                }
            }
        }
        if fetched.is_none() {
            return Ok(());
        }
        let Some(r) = self.receipt()? else {
            return Ok(());
        };
        if !due(r.at.max(finish), time, fetched) {
            return Ok(());
        }
        let list = self.results()?;
        ensure!(
            !list.is_empty() && results::digest(&list)? == r.digest,
            "result receipt mismatch"
        );
        let manifest = self.manifest()?;
        ensure!(
            results::missing(&manifest.expected_outputs, &list).is_none(),
            "expected result missing"
        );
        let work = self.work();
        ensure!(files::metadata(&work)?.is_dir(), "invalid work directory");
        let mut remove = Vec::new();
        let mut check = |path: PathBuf, info: &files::FileInfo| -> Result<()> {
            if path.try_exists()? {
                ensure!(info.matches(&path)?, "changed file retained");
                remove.push(path);
            }
            Ok(())
        };
        for item in &manifest.files {
            if item.role == Role::Input {
                ensure!(
                    files::metadata(&work.join("inputs"))?.is_dir(),
                    "invalid inputs"
                );
            }
            check(item.path(&work), &item.info)?;
        }
        for info in &list {
            check(
                results::result_path(&work.join("outputs"), &info.name, false)?,
                info,
            )?;
        }
        if !self.files_expired()? {
            write_json(&self.0.join("files_expired.json"), &time)?;
        }
        for path in remove {
            fs::remove_file(path)?;
        }
        Ok(())
    }
}
