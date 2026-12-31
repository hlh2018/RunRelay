use crate::files::{self, read_json, write_json};
use crate::package::{self, Manifest};
use crate::protocol::{Reply, Request, State, Status, decode, encode, now};
use crate::{
    cache::{Cache, Stats},
    results,
    scheduler::{Limits, Policy, Scheduler},
    transport, update,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

mod archive;
mod process;
mod retention;
#[cfg(test)]
mod tests;

pub(crate) trait Runtime {
    fn ready(&self, address: SocketAddr) -> Result<()>;
    fn stop_signal(&self) -> Option<&AtomicBool> {
        None
    }
    fn draining(&self, _checkpoint: u32) -> Result<()> {
        Ok(())
    }
    fn warning(&self, id: &str, warning: &str);
}

pub(crate) struct Console {
    pub json: bool,
}

impl Runtime for Console {
    fn ready(&self, address: SocketAddr) -> Result<()> {
        if self.json {
            println!("{}", json!({"listen":address.to_string()}));
        } else {
            println!("Listening on {address}");
        }
        std::io::stdout().flush()?;
        Ok(())
    }

    fn warning(&self, id: &str, warning: &str) {
        if self.json {
            eprintln!("{}", json!({"id": id, "warning": warning}));
        } else {
            eprintln!("{id}: {warning}");
        }
    }
}

pub(crate) fn serve(home: &Path, listen: &str, runtime: &impl Runtime) -> Result<()> {
    fs::create_dir_all(home)?;
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(home.join("agent.lock"))?;
    lock.try_lock().context("agent directory already in use")?;
    let jobs = home.canonicalize()?.join("jobs");
    fs::create_dir_all(&jobs)?;
    ensure!(files::metadata(&jobs)?.is_dir(), "invalid jobs directory");
    let limits = Limits::load(home)?;
    let policy = limits.policy();
    let cache = Arc::new(Mutex::new(Cache::new(home, limits.cache_mib)?));
    let scheduler = Scheduler::new(limits, policy);
    let mut queued = Vec::new();
    let _cleanup = retention::start(&jobs, &scheduler, runtime)?;
    let mut unavailable = HashSet::new();
    for entry in fs::read_dir(&jobs)? {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        if files::job_id(&id).is_err() || !entry.file_type()?.is_dir() {
            continue;
        }
        let job = Job(entry.path());
        if let Err(error) = job.recover().and_then(|_| {
            let state = job.state()?;
            if state.status == Status::Queued {
                queued.push((state.created_at_ms, id.clone(), job));
            }
            Ok(())
        }) {
            let warning = format!("job unavailable until repaired and agent restarted: {error:#}");
            runtime.warning(&id, &warning);
            unavailable.insert(id);
        }
    }

    // Each job owns a sender through its final state write. Taking the original
    // sender under the write lock seals all existing client sessions on stop.
    let (active, drained) = mpsc::channel();
    let gate = Arc::new(Mutex::new(Some(active)));
    let writes = gate.clone();
    let ready_pool = scheduler.clone();
    let ready_cache = cache.clone();
    let node = home.to_owned();
    let ready = |addr| {
        queued.sort_by_key(|(created, id, _)| (*created, id.clone()));
        for (_, id, job) in queued {
            let active = gate.lock().unwrap().as_ref().unwrap().clone();
            if let Err(err) = job.start(active, &ready_pool, &ready_cache.lock().unwrap(), true) {
                runtime.warning(&id, &format!("could not recover queued job: {err:#}"));
            }
        }
        runtime.ready(addr)
    };
    let handle = move |request| {
        let job = |id: &str| -> Result<Job> {
            files::job_id(id)?;
            ensure!(
                !unavailable.contains(id),
                "job unavailable, check agent startup warnings"
            );
            Ok(Job(jobs.join(id)))
        };
        let writer = || {
            let guard = writes
                .lock()
                .map_err(|_| anyhow::anyhow!("agent write lock failed"))?;
            ensure!(guard.is_some(), "agent stopping");
            Ok::<_, anyhow::Error>(guard)
        };
        let report = |current: Policy| -> Result<serde_json::Value> {
            let (running, queued, max_jobs) = scheduler.counts();
            let mut report = json!({
                "io_version":1,"version":env!("CARGO_PKG_VERSION"),"running":running,"queued":queued,
                "max_jobs":max_jobs,"cache_mib":cache.lock().unwrap().mib(),"live_limits":true,
                "update":update::status(&node)?
            });
            current.report(&mut report);
            Ok(report)
        };
        let patch = match request {
            Request::SetLimits {
                max_jobs,
                cache_mib,
                job_retention_days,
            } => Some((max_jobs, cache_mib, job_retention_days, false)),
            Request::SetJobRetention { job_retention_days } => Some((
                None,
                None,
                Some(job_retention_days.unwrap_or(0)),
                job_retention_days.is_none(),
            )),
            _ => None,
        };
        if let Some((jobs, mib, days, legacy_null)) = patch {
            ensure!(
                jobs.is_some() || mib.is_some() || days.is_some(),
                "empty settings patch"
            );
            let mut current = scheduler.policy.write().unwrap();
            let _guard = writer()?;
            let next = mib.map(|m| Cache::prepare(&node, m)).transpose()?;
            let saved = scheduler.resize(jobs, || Limits::patch(&node, jobs, mib, days))?;
            if days.is_some() {
                *current = saved.policy();
            }
            if let Some(next) = next {
                if let Err(err) = next.trim() {
                    eprintln!("cache trim deferred: {err:#}");
                }
                *cache.lock().unwrap() = next;
            }
            let mut report = report(*current)?;
            // Old clients compare the acknowledgement with their literal null.
            if legacy_null {
                report["job_retention_days"] = serde_json::Value::Null;
            }
            return Ok(Reply::AgentStatus { report });
        }
        // A request sees either the live directory or the committed history.
        let current = scheduler.policy.read().unwrap();
        if let Some(reply) = archive::reply(&jobs, &request)? {
            return Ok(reply);
        }
        match request {
            Request::AgentStatus => Ok(Reply::AgentStatus {
                report: report(*current)?,
            }),
            Request::SetLimits { .. } | Request::SetJobRetention { .. } => unreachable!(),
            Request::Stage {
                ticket,
                offset,
                data,
            } => {
                let _guard = writer()?;
                let next_offset = update::stage(&node, ticket, offset, &data)?;
                Ok(Reply::Stored { next_offset })
            }
            Request::Begin { manifest } => {
                let _guard = writer()?;
                job(&manifest.id)?.begin(manifest, &cache.lock().unwrap())
            }
            Request::Put {
                id,
                index,
                offset,
                data,
            } => {
                let _guard = writer()?;
                job(&id)?.put(index, offset, &data)
            }
            Request::Start { id } => {
                let guard = writer()?;
                let active = guard.as_ref().context("agent stopping")?.clone();
                Ok(Reply::State {
                    state: job(&id)?.start(active, &scheduler, &cache.lock().unwrap(), false)?,
                })
            }
            Request::Status { id } => Ok(Reply::State {
                state: job(&id)?.state()?,
            }),
            Request::Inspect { id } => job(&id)?.inspect(),
            Request::Log {
                id,
                stream,
                offset,
                limit,
            } => {
                let job = job(&id)?;
                // Capture status first. Observing a terminal state guarantees a final read.
                let state = job.state()?;
                let (bytes, eof) = job.read_log(stream, offset, limit)?;
                Ok(Reply::Log {
                    state,
                    data: encode(&bytes),
                    eof,
                })
            }
            Request::Results { id } => {
                let job = job(&id)?;
                let files = job.results()?;
                let complete =
                    results::missing(&job.manifest()?.expected_outputs, &files).is_none();
                Ok(Reply::Results {
                    files,
                    confirm: complete,
                    expired: job.files_expired()?,
                })
            }
            Request::ConfirmFetch { id, digest } => {
                let _guard = writer()?;
                job(&id)?.confirm(&digest)
            }
            Request::Get { id, index, offset } => {
                let job = job(&id)?;
                ensure!(!job.files_expired()?, "remote files expired");
                results::get(&job.work().join("outputs"), &job.results()?, index, offset)
            }
        }
    };
    let mut result = transport::serve(home, listen, runtime.stop_signal(), ready, handle);
    gate.lock().unwrap_or_else(|e| e.into_inner()).take();
    for checkpoint in 1.. {
        // A failed SCM status update must not abandon running computations.
        if let Err(error) = runtime.draining(checkpoint)
            && result.is_ok()
        {
            result = Err(error);
        }
        if drained.recv_timeout(Duration::from_secs(2)) == Err(mpsc::RecvTimeoutError::Disconnected)
        {
            break;
        }
    }
    result
}

#[derive(Clone)]
struct Job(PathBuf);

impl Job {
    fn work(&self) -> PathBuf {
        self.0.join("work")
    }

    fn save(&self, state: &State) -> Result<()> {
        write_json(&self.0.join("state.json"), state)
    }

    fn recover(&self) -> Result<()> {
        ensure!(self.history()?.is_none(), "job has already expired");
        let mut state = self.state()?;
        if state.status == Status::Running {
            state.status = Status::Interrupted;
            state.error = Some(
                "agent stopped while running, verify process before resubmitting with a new ID"
                    .into(),
            );
            state.finished_at_ms = Some(now());
            self.save(&state)?;
        }
        Ok(())
    }

    fn state(&self) -> Result<State> {
        ensure!(self.0.try_exists()?, "unknown job");
        ensure!(files::metadata(&self.0)?.is_dir(), "invalid job");
        let state: State = read_json(&self.0.join("state.json"))?;
        ensure!(
            self.0.file_name() == Some(state.id.as_ref()),
            "state job ID mismatch"
        );
        Ok(state)
    }

    fn manifest(&self) -> Result<Manifest> {
        let manifest: Manifest = read_json(&self.0.join("manifest.json"))?;
        manifest.validate()?;
        ensure!(
            self.0.file_name() == Some(manifest.id.as_ref()),
            "manifest job ID mismatch"
        );
        Ok(manifest)
    }

    fn results(&self) -> Result<Vec<files::FileInfo>> {
        let state = self.state()?;
        ensure!(
            matches!(state.status, Status::Succeeded | Status::Failed),
            "results unavailable for this state"
        );
        read_json(&self.0.join("results.json"))
    }

    fn inspect(&self) -> Result<Reply> {
        let state = self.state()?;
        let manifest = self.manifest()?;
        let upload_offsets = if state.status == Status::Uploading {
            Some(self.offsets(&manifest)?)
        } else {
            None
        };
        let has_results = matches!(state.status, Status::Succeeded | Status::Failed)
            && self.0.join("results.json").try_exists()?;
        let (stdout_bytes, stderr_bytes, logs_expired) = self.log_sizes()?;
        Ok(Reply::Inspection {
            cache: if self.0.join("cache.json").try_exists()? {
                Some(read_json(&self.0.join("cache.json"))?)
            } else {
                None
            },
            state,
            manifest: Box::new(manifest),
            upload_offsets,
            stdout_bytes,
            stderr_bytes,
            logs_expired,
            fetched_at_ms: self.receipt()?.map(|r| r.at),
            files_expired: self.files_expired()?,
            has_results,
        })
    }

    fn offsets(&self, manifest: &Manifest) -> Result<Vec<u64>> {
        let mut offsets = Vec::with_capacity(manifest.files.len());
        for item in &manifest.files {
            let metadata = files::metadata(&item.path(&self.work()))?;
            ensure!(metadata.is_file(), "expected a regular upload file");
            ensure!(metadata.len() <= item.info.size, "oversized upload");
            offsets.push(metadata.len());
        }
        Ok(offsets)
    }

    fn begin(&self, manifest: Manifest, cache: &Cache) -> Result<Reply> {
        manifest.validate()?;
        if !self.0.try_exists()? {
            let tmp = tempfile::tempdir_in(self.0.parent().unwrap())?;
            let job = Job(tmp.path().to_owned());
            fs::create_dir_all(job.work().join("inputs"))?;
            fs::create_dir(job.work().join("outputs"))?;
            let mut stats = Stats::default();
            for item in &manifest.files {
                let path = item.path(&job.work());
                if item.role == package::Role::Input {
                    File::create_new(path)?;
                } else {
                    cache.restore(&item.info, &path, &mut stats)?;
                }
            }
            write_json(&job.0.join("cache.json"), &stats)?;
            for stream in ["stdout.log", "stderr.log"] {
                File::create_new(job.0.join(stream))?;
            }
            write_json(&job.0.join("manifest.json"), &manifest)?;
            job.save(&State {
                id: manifest.id.clone(),
                status: Status::Uploading,
                created_at_ms: now(),
                started_at_ms: None,
                finished_at_ms: None,
                exit_code: None,
                error: None,
            })?;
            fs::rename(tmp.path(), &self.0)?;
        }
        let state = self.state()?;
        ensure!(
            self.manifest()? == manifest,
            "job ID already associated with a different package"
        );
        let offsets = if state.status == Status::Uploading {
            self.offsets(&manifest)?
        } else {
            Vec::new()
        };
        Ok(Reply::Accepted { state, offsets })
    }

    fn put(&self, index: usize, offset: u64, data: &str) -> Result<Reply> {
        ensure!(
            self.state()?.status == Status::Uploading,
            "package is sealed"
        );
        let manifest = self.manifest()?;
        let item = manifest.files.get(index).context("invalid file index")?;
        let bytes = decode(data)?;
        let next_offset = offset
            .checked_add(bytes.len() as u64)
            .context("offset overflow")?;
        ensure!(
            !bytes.is_empty() && next_offset <= item.info.size,
            "invalid upload length"
        );
        let path = item.path(&self.work());
        files::regular(&path)?;
        let mut file = OpenOptions::new().append(true).open(path)?;
        ensure!(
            file.metadata()?.len() == offset,
            "upload offset mismatch, retry submit"
        );
        file.write_all(&bytes)?;
        Ok(Reply::Stored { next_offset })
    }

    fn start(
        &self,
        active: mpsc::Sender<()>,
        scheduler: &Arc<Scheduler>,
        cache: &Cache,
        recovery: bool,
    ) -> Result<State> {
        let mut state = self.state()?;
        if state.status
            != if recovery {
                Status::Queued
            } else {
                Status::Uploading
            }
        {
            return Ok(state);
        }
        let manifest = self.manifest()?;
        for item in &manifest.files {
            let path = item.path(&self.work());
            ensure!(
                files::metadata(&path)?.len() == item.info.size,
                "incomplete upload"
            );
            if !item.info.matches(&path)? {
                if !recovery {
                    File::create(&path)?;
                }
                bail!("checksum mismatch for {}, retry submit", item.info.name);
            }
        }
        let exe = manifest.program()?.path(&self.work());
        package::check_program(&exe)?;
        for item in &manifest.files {
            if item.role != package::Role::Input
                && let Err(e) = cache.publish(&item.info, &item.path(&self.work()))
            {
                eprintln!("could not cache verified file: {e:#}");
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
        }
        let job = self.clone();
        if let Err(err) = scheduler.submit(state.id.clone(), |queued| {
            state.status = if queued {
                Status::Queued
            } else {
                Status::Running
            };
            state.started_at_ms = (!queued).then(now);
            self.save(&state)?;
            let snapshot = state.clone();
            Ok(Box::new(move |scheduler| {
                let _active = active;
                let created = snapshot.created_at_ms;
                if let Err(err) = job.execute(snapshot, manifest, exe, scheduler) {
                    eprintln!("cannot persist job completion: {err:#}");
                } else if scheduler.policy.read().unwrap().expired(created, now())
                    && let Err(err) = job.retire(now(), scheduler, archive::Owner::Worker)
                {
                    eprintln!("retention skipped: {err:#}");
                }
            }))
        }) {
            state.status = Status::Failed;
            state.finished_at_ms = Some(now());
            state.error = Some(err.to_string());
            self.save(&state)?;
        }
        Ok(state)
    }

    fn execute(
        &self,
        mut state: State,
        manifest: Manifest,
        exe: PathBuf,
        scheduler: &Scheduler,
    ) -> Result<()> {
        if scheduler
            .policy
            .read()
            .unwrap()
            .expired(state.created_at_ms, now())
        {
            return self.expired_before_completion(state);
        }
        if state.status == Status::Queued {
            state.status = Status::Running;
            state.started_at_ms = Some(now());
            self.save(&state)?;
        }
        let work = self.work();
        let run = || -> Result<Option<std::process::ExitStatus>> {
            let mut inputs = manifest
                .files
                .iter()
                .filter(|item| item.role == package::Role::Input);
            let input_file = match (inputs.next(), inputs.next()) {
                (Some(item), None) => Some(item.path(&work).into_os_string()),
                _ => None,
            };
            let output_file = match manifest.expected_outputs.as_slice() {
                [name] => Some(
                    work.join("outputs")
                        .join(name.split('/').collect::<PathBuf>())
                        .into_os_string(),
                ),
                _ => None,
            };
            let vars = [
                ("runrelay_io_version", Some("1".into())),
                ("runrelay_job_id", Some(state.id.clone().into())),
                (
                    "runrelay_input_dir",
                    Some(work.join("inputs").into_os_string()),
                ),
                (
                    "runrelay_output_dir",
                    Some(work.join("outputs").into_os_string()),
                ),
                ("runrelay_input_file", input_file),
                ("runrelay_output_file", output_file),
            ];
            // A file added outside the manifest must not redirect Command either.
            #[cfg(windows)]
            if !exe
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case(std::ffi::OsStr::new("exe")))
            {
                ensure!(
                    !exe.with_added_extension("exe").try_exists()?,
                    "ambiguous Windows executable"
                );
            }
            // Windows may keep the inherited spelling on a case-insensitive
            // replacement. Exclude old keys before setting the per-job values.
            let mut command = Command::new(exe);
            command
                .env_clear()
                .envs(std::env::vars_os().filter(|(key, _)| {
                    !vars
                        .iter()
                        .any(|(name, _)| key.eq_ignore_ascii_case(std::ffi::OsStr::new(name)))
                }));
            for (name, value) in vars {
                if let Some(value) = value {
                    command.env(name, value);
                }
            }
            command
                .args(manifest.args)
                .current_dir(&work)
                .stdin(Stdio::null())
                .stdout(File::create(self.0.join("stdout.log"))?)
                .stderr(File::create(self.0.join("stderr.log"))?);
            process::run(self, command, scheduler, state.created_at_ms)
        };
        state.status = Status::Failed;
        match run() {
            Ok(None) => return self.expired_before_completion(state),
            Ok(Some(exit)) => {
                state.exit_code = exit.code();
                if exit.success() {
                    state.status = Status::Succeeded;
                } else {
                    state.error = Some(exit.to_string());
                }
            }
            Err(err) => state.error = Some(format!("launch or wait failed: {err:#}")),
        }
        match results::snapshot(&work.join("outputs"), &self.0.join("results.json")) {
            Err(err) => {
                state.status = Status::Failed;
                state.error = Some(format!("result collection failed: {err:#}"));
            }
            Ok(files) if state.status == Status::Succeeded => {
                if let Some(missing) = results::missing(&manifest.expected_outputs, &files) {
                    state.status = Status::Failed;
                    state.error = Some(format!("missing expected output: {missing}"));
                }
            }
            Ok(_) => {}
        }
        state.finished_at_ms = Some(now());
        self.save(&state)
    }

    fn expired_before_completion(&self, mut state: State) -> Result<()> {
        state.status = Status::Interrupted;
        state.finished_at_ms = Some(now());
        state.error = Some("job expired before completion".into());
        self.save(&state)
    }
}
