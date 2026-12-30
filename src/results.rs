use crate::files::{self, FileInfo};
use crate::protocol::{CHUNK, Reply, Request, decode, encode};
use crate::transport::Session;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use tempfile::TempPath;

const PART: &str = ".runrelay-part-";

fn validate_component(name: &str) -> Result<()> {
    files::component(name)?;
    ensure!(
        !name.to_ascii_lowercase().starts_with(PART),
        "reserved result name"
    );
    Ok(())
}

pub(crate) fn missing<'a>(expected: &'a [String], list: &[FileInfo]) -> Option<&'a String> {
    let available: HashSet<_> = list.iter().map(|f| &f.name).collect();
    expected.iter().find(|name| !available.contains(*name))
}

pub(crate) fn validate_expected(paths: &[String]) -> Result<()> {
    ensure!(paths.len() <= 4096, "too many expected results");
    let mut seen = HashSet::new();
    for path in paths {
        ensure!(
            path.split('/').count() <= 33,
            "expected result path too deep"
        );
        for part in path.split('/') {
            validate_component(part)?;
        }
        ensure!(
            seen.insert(path.to_lowercase()),
            "duplicate expected result"
        );
    }
    for path in &seen {
        for (pos, _) in path.match_indices('/') {
            ensure!(
                !seen.contains(&path[..pos]),
                "file and directory conflict in expected results"
            );
        }
    }
    Ok(())
}

fn walk(dir: &Path, prefix: &str, depth: usize, list: &mut Vec<FileInfo>) -> Result<()> {
    ensure!(depth <= 32, "result tree too deep");
    ensure!(files::metadata(dir)?.is_dir(), "invalid result directory");
    let mut names = HashSet::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("non-UTF8 result name"))?;
        validate_component(&name)?;
        ensure!(names.insert(name.to_lowercase()), "duplicate result name");
        let relative = format!("{prefix}{name}");
        let path = entry.path();
        if files::metadata(&path)?.is_dir() {
            walk(&path, &format!("{relative}/"), depth + 1, list)?;
        } else {
            ensure!(list.len() < 4096, "too many result files");
            list.push(FileInfo::read(&path, relative)?);
        }
    }
    Ok(())
}

pub(crate) fn snapshot(root: &Path, path: &Path) -> Result<Vec<FileInfo>> {
    let mut list = Vec::new();
    walk(root, "", 0, &mut list)?;
    list.sort_by(|a, b| a.name.cmp(&b.name));
    ensure!(
        serde_json::to_vec(&list)?.len() <= 768 * 1024,
        "result manifest too large"
    );
    files::write_json(path, &list)?;
    Ok(list)
}

// Validate each path segment before using it. Never follow an existing directory link.
pub(crate) fn result_path(root: &Path, name: &str, create: bool) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    ensure!(files::metadata(&path)?.is_dir(), "invalid output directory");
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        validate_component(part)?;
        path.push(part);
        if parts.peek().is_some() {
            if create
                && let Err(err) = fs::create_dir(&path)
                && err.kind() != ErrorKind::AlreadyExists
            {
                return Err(err.into());
            }
            ensure!(
                files::metadata(&path)?.is_dir(),
                "not a directory: {}",
                path.display()
            );
        }
    }
    Ok(path)
}

pub(crate) fn get(root: &Path, list: &[FileInfo], index: usize, offset: u64) -> Result<Reply> {
    let info = list.get(index).context("invalid result index")?;
    let path = result_path(root, &info.name, false)?;
    ensure!(
        files::metadata(&path)?.len() == info.size,
        "result size changed"
    );
    let (bytes, _) = files::chunk(&path, offset, CHUNK)?;
    Ok(Reply::Data {
        data: encode(&bytes),
    })
}

pub(crate) fn manifest(session: &mut Session, id: &str) -> Result<Vec<FileInfo>> {
    let Reply::Results { files, .. } = session.call(Request::Results { id: id.into() })? else {
        bail!("expected result manifest");
    };
    Ok(files)
}

pub(crate) fn digest(list: &[FileInfo]) -> Result<String> {
    use sha2::{Digest, Sha256};
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(list)?)))
}

pub(crate) fn fetch(session: &mut Session, id: &str, out: &Path) -> Result<Value> {
    let Reply::Results {
        files,
        confirm,
        expired,
    } = session.call(Request::Results { id: id.into() })?
    else {
        bail!("expected result manifest");
    };
    ensure!(
        !expired,
        "remote files expired; see inspect for original manifest"
    );
    fs::create_dir_all(out)?;
    let mut downloaded = 0u64;
    for (index, info) in files.iter().enumerate() {
        ensure!(
            info.sha256.len() == 64 && info.sha256.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid result digest"
        );
        let path = result_path(out, &info.name, true)?;
        if path.try_exists()? {
            ensure!(
                info.matches(&path)?,
                "refusing to overwrite {}",
                path.display()
            );
            continue;
        }
        let partial = path.with_file_name(format!("{PART}{index}-{}", info.sha256));
        let mut file = match OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&partial)
        {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                files::regular(&partial)?;
                OpenOptions::new().read(true).append(true).open(&partial)?
            }
            Err(err) => return Err(err.into()),
        };
        file.try_lock().context("another fetch in progress")?;
        let mut offset = file.metadata()?.len();
        ensure!(
            offset <= info.size,
            "oversized partial download: {}",
            partial.display()
        );
        while offset < info.size {
            let Reply::Data { data } = session.call(Request::Get {
                id: id.into(),
                index,
                offset,
            })?
            else {
                bail!("expected result data");
            };
            let bytes = decode(&data)?;
            ensure!(
                !bytes.is_empty() && bytes.len() as u64 <= info.size - offset,
                "invalid result chunk"
            );
            file.write_all(&bytes)?;
            offset += bytes.len() as u64;
            downloaded += bytes.len() as u64;
        }
        file.sync_all()?;
        drop(file);
        if !info.matches(&partial)? {
            fs::remove_file(&partial)?;
            bail!("checksum mismatch for {}, retry fetch", info.name);
        }
        TempPath::try_from_path(partial)?.persist_noclobber(&path)?;
    }
    let fetched_at_ms = if confirm && !files.is_empty() {
        let Reply::Confirmed { fetched_at_ms } = session
            .call(Request::ConfirmFetch {
                id: id.into(),
                digest: digest(&files)?,
            })
            .context("results verified locally, retry fetch to confirm receipt")?
        else {
            bail!("expected receipt")
        };
        Some(fetched_at_ms)
    } else {
        None
    };
    Ok(
        json!({"id":id,"out":out,"files":files,"downloaded_bytes":downloaded,"fetched_at_ms":fetched_at_ms}),
    )
}
