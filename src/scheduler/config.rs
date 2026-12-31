//! The service has write access to limits.json, not its parent. Replacing the
//! file would need directory permissions and could discard its explicit ACL.
use super::Limits;
use crate::files;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::path::Path;
use tempfile::NamedTempFile;

const OLD_OVERRIDE: &str = "jobs/.retention.json";
const ROLLBACK: &str = "jobs/.limits.rollback";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OldOverride {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    job_retention_days: Option<u64>,
}

fn exists(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(windows)]
fn single_link(file: &File) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns a live handle and info is valid for this synchronous call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    ensure!(info.nNumberOfLinks == 1, "hard-linked limits.json");
    Ok(())
}

fn open(home: &Path, write: bool) -> Result<File> {
    let path = home.join("limits.json");
    files::regular(&path)?;
    let mut options = OpenOptions::new();
    options.read(true).write(write);
    #[cfg(windows)]
    if write {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let file = options
        .open(path)
        .context("open limits.json (check Agent permissions)")?;
    #[cfg(windows)]
    single_link(&file)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(file.metadata()?.nlink() == 1, "hard-linked limits.json");
    }
    if write {
        file.try_lock().context("limits.json is busy")?;
    }
    Ok(file)
}

fn overwrite(file: &mut File, bytes: &[u8]) -> Result<()> {
    file.rewind()?;
    file.write_all(bytes)?;
    file.set_len(bytes.len() as u64)?;
    file.sync_all()?;
    Ok(())
}

impl Limits {
    // The installer creates this file before granting the service SID access.
    pub(crate) fn prepare(home: &Path) -> Result<Self> {
        let path = home.join("limits.json");
        if !exists(&path)? {
            let initial = Self {
                job_retention_days: Some(Self::DEFAULT_DAYS),
                ..Self::default()
            };
            let mut tmp = NamedTempFile::new_in(home).context("create limits.json")?;
            serde_json::to_writer_pretty(&mut tmp, &initial)?;
            tmp.as_file().sync_all()?;
            tmp.persist_noclobber(&path)
                .context("publish limits.json")?;
        }
        let mut bytes = Vec::new();
        open(home, false)?.read_to_end(&mut bytes)?;
        Self::parse(&bytes).context("invalid limits.json")
    }

    // Called under agent.lock, before job expiration or queue recovery.
    pub fn load(home: &Path) -> Result<Self> {
        let backup = home.join(ROLLBACK);
        if exists(&backup)? {
            files::regular(&backup)?;
            let prior = fs::read(&backup)?;
            Self::parse(&prior).context("invalid limits.json rollback")?;
            overwrite(&mut open(home, true)?, &prior).context("restore limits.json")?;
            fs::remove_file(backup)?;
        }
        let limits = Self::prepare(home)?;
        let old = home.join(OLD_OVERRIDE);
        if !exists(&old)? {
            return Ok(limits);
        }
        let policy: OldOverride = files::read_json(&old)?;
        let migrated = Self::set_retention(home, policy.job_retention_days.unwrap_or(0))
            .context("migrate jobs/.retention.json into limits.json")?;
        fs::remove_file(old).context("remove migrated jobs/.retention.json")?;
        Ok(migrated)
    }

    pub fn set_retention(home: &Path, days: u64) -> Result<Self> {
        Self::patch(home, None, None, Some(days))
    }

    pub fn patch(
        home: &Path,
        jobs: Option<usize>,
        cache: Option<u64>,
        days: Option<u64>,
    ) -> Result<Self> {
        ensure!(
            files::metadata(&home.join("jobs"))?.is_dir(),
            "invalid jobs directory"
        );
        let backup = home.join(ROLLBACK);
        ensure!(
            !exists(&backup)?,
            "pending limits.json recovery, restart Agent"
        );
        // Preserve other fields, including any pending edits made by the administrator.
        let mut file = open(home, true)?;
        let mut prior = Vec::new();
        file.read_to_end(&mut prior)?;
        let mut limits = Self::parse(&prior).context("invalid limits.json")?;
        if let Some(max) = jobs {
            limits.max_jobs = max;
        }
        if let Some(mib) = cache {
            limits.cache_mib = mib;
        }
        if let Some(days) = days {
            limits.job_retention_days = Some(days);
            limits.fetched_retention_days = None;
            limits.log_retention_days = None;
        }
        let next = serde_json::to_vec_pretty(&limits)?;
        Self::parse(&next)?;

        // Publish the recovery copy before the first write. Removing it commits
        // the update. A crash at an earlier step restores the previous bytes.
        let mut tmp = NamedTempFile::new_in(home.join("jobs"))?;
        tmp.write_all(&prior)?;
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(&backup)
            .context("back up limits.json")?;
        let commit = overwrite(&mut file, &next).and_then(|()| Ok(fs::remove_file(&backup)?));
        if let Err(err) = commit {
            overwrite(&mut file, &prior)
                .context("restore limits.json, restart Agent to recover")?;
            fs::remove_file(backup).context("finish limits.json recovery, restart Agent")?;
            return Err(err.context("save limits.json"));
        }
        Ok(limits)
    }
}
