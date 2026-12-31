use crate::files::{self, read_json};
use crate::package::Manifest;
use crate::protocol::{CHUNK, Reply, Request, State, Status, Stream, encode};
use crate::transport::{Connection, Session};
use crate::{logs, results};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::{thread, time::Duration};

pub(crate) fn submit(home: &Path, server: &str, retries: u8, id: String) -> Result<State> {
    files::job_id(&id)?;
    let package = home.join("packages").join(&id);
    let manifest: Manifest = read_json(&package.join("manifest.json"))?;
    manifest.validate()?;
    ensure!(manifest.id == id, "package ID mismatch");
    let work = package.join("work");
    let mut sources = Vec::new();
    for item in &manifest.files {
        let path = item.path(&work);
        ensure!(
            item.info.matches(&path)?,
            "local package changed: {}",
            item.info.name
        );
        sources.push((path, item.info.size));
    }
    // Serialize only the upload phase of matching program revisions. A second
    // local submit sees the completed cache entry even when both started together.
    let locks = home.join("transfers");
    std::fs::create_dir_all(&locks)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(locks.join(&manifest.program()?.info.sha256))?;
    lock.lock()?;
    let begin = Request::Begin { manifest };
    Session::new(home, server, retries)?.with_retry(|conn| deploy(conn, &begin, &id, &sources))
}

fn deploy(
    conn: &mut Connection,
    begin: &Request,
    id: &str,
    sources: &[(PathBuf, u64)],
) -> Result<State> {
    if let Request::Begin { manifest } = begin
        && !manifest.expected_outputs.is_empty()
    {
        let Reply::AgentStatus { report } = conn.call(&Request::AgentStatus)? else {
            bail!("expected agent capabilities")
        };
        ensure!(
            report["io_version"] == 1,
            "agent does not support required outputs, upgrade before submitting"
        );
    }
    let Reply::Accepted { state, offsets } = conn.call(begin)? else {
        bail!("expected upload offsets");
    };
    ensure!(state.id == id, "upload job ID mismatch");
    if state.status != Status::Uploading {
        return Ok(state);
    }
    ensure!(sources.len() == offsets.len(), "bad offset count");
    let mut buffer = vec![0; CHUNK];
    for (index, ((path, size), mut offset)) in sources.iter().zip(offsets).enumerate() {
        let size = *size;
        ensure!(offset <= size, "invalid remote offset");
        if offset == size {
            continue;
        }
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(offset))?;
        while offset < size {
            let n = (size - offset).min(CHUNK as u64) as usize;
            file.read_exact(&mut buffer[..n])?;
            let Reply::Stored { next_offset } = conn.call(&Request::Put {
                id: id.into(),
                index,
                offset,
                data: encode(&buffer[..n]),
            })?
            else {
                bail!("expected upload acknowledgement");
            };
            ensure!(next_offset == offset + n as u64, "invalid acknowledgement");
            offset = next_offset;
        }
    }
    let Reply::State { state } = conn.call(&Request::Start { id: id.into() })? else {
        bail!("expected job state");
    };
    Ok(state)
}

pub(crate) fn status(session: &mut Session, id: String, wait: bool) -> Result<State> {
    files::job_id(&id)?;
    loop {
        let Reply::State { state } = session.call(Request::Status { id: id.clone() })? else {
            bail!("expected job state");
        };
        if !wait || state.terminal() {
            return Ok(state);
        }
        ensure!(
            state.status != Status::Uploading,
            "incomplete upload, retry submit"
        );
        thread::sleep(Duration::from_millis(250));
    }
}

pub(crate) fn inspect(session: &mut Session, home: &Path, id: &str) -> Result<Value> {
    let reply = session.call(Request::Inspect { id: id.into() })?;
    if let Reply::Archived { history } = reply {
        ensure!(history.state.id == id, "inspection job ID mismatch");
        return Ok(json!({
            "state": history.state, "manifest_sha256": history.manifest_sha256,
            "job_expired_at_ms": history.job_expired_at_ms, "fetched_at_ms": history.fetched_at_ms,
            "manifest": null, "cache": null, "upload_offsets": null, "results": null,
            "logs_expired": true, "files_expired": true,
            "logs": {
                "stdout": logs::summary(home, id, Stream::Stdout, history.stdout_bytes,true)?,
                "stderr": logs::summary(home, id, Stream::Stderr, history.stderr_bytes,true)?,
            },
        }));
    }
    let Reply::Inspection {
        state,
        manifest,
        upload_offsets,
        stdout_bytes,
        stderr_bytes,
        has_results,
        cache,
        logs_expired,
        fetched_at_ms,
        files_expired,
    } = reply
    else {
        bail!("expected job inspection");
    };
    ensure!(
        state.id == id && manifest.id == id,
        "inspection job ID mismatch"
    );
    // Package and result manifests can exceed one frame when combined.
    let results = if has_results {
        Some(results::manifest(session, id)?)
    } else {
        None
    };
    Ok(json!({
        "state": state,
        "manifest": manifest,
        "cache": cache,
        "logs_expired": logs_expired, "fetched_at_ms":fetched_at_ms, "files_expired":files_expired,
        "upload_offsets": upload_offsets,
        "logs": {
            "stdout": logs::summary(home, id, Stream::Stdout, stdout_bytes,logs_expired)?,
            "stderr": logs::summary(home, id, Stream::Stderr, stderr_bytes,logs_expired)?,
        },
        "results": results,
    }))
}
