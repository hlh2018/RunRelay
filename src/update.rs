//! Release signing is independent of transport authentication. Only the
//! offline-installed helper can change the service image or rotate the nonce.
use crate::{
    files,
    protocol::{CHUNK, Reply, Request, decode, encode},
    transport::Session,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::Subcommand;
use ring::rand::SystemRandom;
use ring::signature::{self, Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

#[cfg(windows)]
pub(crate) mod worker;

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Query the remote agent version
    Version,
    /// Show remote concurrency, retention and release information
    Status,
    /// Configure the paired agent without restarting it
    #[command(subcommand)]
    Config(Config),
    /// Create a separate release signing key locally (copy only release.pub)
    Keygen,
    /// Sign a newer agent executable and wait for Windows service restart
    Upgrade {
        #[arg(long)]
        exe: PathBuf,
    },
    /// Sign a request to restore the previous agent
    Rollback,
}

#[derive(Subcommand)]
pub(crate) enum Config {
    /// Set retention for all jobs. Overdue running jobs will be stopped
    Set {
        /// Days since first submission for every job, including running jobs, or never
        #[arg(long, value_parser = ["7", "30", "90", "never", "null"])]
        job_retention_days: String,
    },
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
struct Build {
    version: String,
    sha256: String,
    size: u64,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Record {
    current: Build,
    previous: Option<Build>,
    challenge: String,
    pending: bool,
    error: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Plan {
    challenge: String,
    source: String,
    target: Build,
    rollback: bool,
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Ticket {
    plan: Plan,
    signature: String,
}

const MAX: u64 = 64 << 20;
fn read(path: &Path, max: u64) -> Result<Vec<u8>> {
    files::regular(path)?;
    let mut buf = Vec::new();
    fs::File::open(path)?.take(max + 1).read_to_end(&mut buf)?;
    ensure!(buf.len() as u64 <= max, "release file too large");
    Ok(buf)
}

fn describe(bytes: &[u8]) -> Result<Build> {
    const TAG: &[u8] = b"RUNRELAY_AGENT_RELEASE:";
    let version = bytes
        .windows(TAG.len())
        .enumerate()
        .filter(|(_, tag)| *tag == TAG)
        .find_map(|(i, _)| {
            let tail = &bytes[i + TAG.len()..];
            let end = tail.iter().take(80).position(|c| *c == 0)?;
            std::str::from_utf8(&tail[..end])
                .ok()?
                .parse::<semver::Version>()
                .ok()
        })
        .context("missing RunRelay agent version")?;
    Ok(Build {
        version: version.to_string(),
        size: bytes.len() as u64,
        sha256: format!("{:x}", Sha256::digest(bytes)),
    })
}

fn message(plan: &Plan) -> Result<Vec<u8>> {
    let mut data = b"RunRelay agent deployment v1\0".to_vec();
    data.extend(serde_json::to_vec(plan)?);
    Ok(data)
}

fn pair(bytes: &[u8]) -> Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_pkcs8(bytes).map_err(|_| anyhow!("invalid release key"))
}

fn keygen(home: &Path) -> Result<Value> {
    fs::create_dir_all(home)?;
    let public = home.join("release.pub");
    ensure!(!public.try_exists()?, "release identity already exists");
    let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
        .map_err(|_| anyhow!("key generation failed"))?;
    let signer = pair(key.as_ref())?;
    for (name, data) in [
        ("release.key", key.as_ref()),
        ("release.pub", signer.public_key().as_ref()),
    ] {
        let mut tmp = NamedTempFile::new_in(home)?;
        tmp.write_all(data)?;
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(home.join(name))?;
    }
    Ok(
        json!({"public_key":public,"sha256":format!("{:x}",Sha256::digest(signer.public_key().as_ref()))}),
    )
}

fn verify(home: &Path, ticket: &Ticket, state: &Record) -> Result<()> {
    let plan = &ticket.plan;
    let public = read(&home.join("release.pub"), 32)?;
    signature::UnparsedPublicKey::new(&signature::ED25519, public)
        .verify(&message(plan)?, &decode(&ticket.signature)?)
        .map_err(|_| anyhow!("invalid release signature"))?;
    ensure!(
        !state.pending && plan.challenge == state.challenge && plan.source == state.current.sha256,
        "stale release request"
    );
    ensure!(
        (1..=MAX).contains(&plan.target.size),
        "invalid release size"
    );
    if plan.rollback {
        ensure!(
            state.previous.as_ref() == Some(&plan.target),
            "no matching previous release"
        );
    } else {
        ensure!(
            plan.target
                .version
                .parse::<semver::Version>()?
                .cmp_precedence(&state.current.version.parse()?)
                .is_gt(),
            "upgrade requires a newer version"
        );
    }
    Ok(())
}

pub(crate) fn status(home: &Path) -> Result<Option<Record>> {
    let path = home.join("updates/control/state.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    Ok(Some(files::read_json(&path)?))
}

pub(crate) fn stage(home: &Path, ticket: Ticket, offset: u64, data: &str) -> Result<u64> {
    let state = status(home)?.context("updater not enabled")?;
    verify(home, &ticket, &state)?;
    let dir = home.join("updates/inbox");
    let request = dir.join("request.json");
    let candidate = dir.join("candidate");
    let data = decode(data)?;
    let next = offset
        .checked_add(data.len() as u64)
        .context("release offset overflow")?;
    let plan = &ticket.plan;
    if request.try_exists()? {
        let previous: Ticket = files::read_json(&request)?;
        ensure!(
            ticket.signature == previous.signature,
            "update already requested"
        );
        return Ok(next);
    }
    if plan.rollback {
        ensure!(next == 0, "rollback has no payload");
    } else {
        ensure!(
            !data.is_empty() && next <= plan.target.size,
            "invalid release chunk"
        );
        if offset == 0 {
            let mut file = NamedTempFile::new_in(&dir)?;
            file.write_all(&data)?;
            file.persist(&candidate)?;
        } else {
            files::regular(&candidate)?;
            let mut file = fs::OpenOptions::new().append(true).open(&candidate)?;
            ensure!(
                file.metadata()?.len() == offset,
                "unexpected offset; retry upgrade"
            );
            file.write_all(&data)?;
        }
        if next < plan.target.size {
            return Ok(next);
        }
        ensure!(
            describe(&read(&candidate, MAX)?)? == plan.target,
            "bad release digest"
        );
    }
    files::write_json(&request, &ticket)?;
    Ok(next)
}

fn query(session: &mut Session) -> Result<Value> {
    let Reply::AgentStatus { report } = session.call(Request::AgentStatus)? else {
        bail!("expected agent information")
    };
    Ok(report)
}

pub(crate) fn execute(action: Action, home: &Path, server: &str, retries: u8) -> Result<Value> {
    if matches!(action, Action::Keygen) {
        return keygen(home);
    }
    let mut session = Session::new(home, server, retries)?;
    let report = query(&mut session)?;
    match action {
        Action::Version => return Ok(json!({"version":report["version"]})),
        Action::Status => return Ok(report),
        Action::Config(Config::Set { job_retention_days }) => {
            ensure!(
                report.get("job_retention_basis").is_some(),
                "agent does not support retention from submission, upgrade first"
            );
            let days = match job_retention_days.as_str() {
                "never" | "null" => None,
                s => Some(s.parse()?),
            };
            let Reply::AgentStatus { report } = session.call(Request::SetJobRetention {
                job_retention_days: days,
            })?
            else {
                bail!("expected updated agent status")
            };
            ensure!(
                report["retention_mode"] == "jobs"
                    && report["job_retention_basis"] == "created_at_ms"
                    && report["job_retention_days"] == json!(days),
                "agent did not confirm job retention"
            );
            return Ok(report);
        }
        _ => {}
    }
    let state: Record =
        serde_json::from_value(report["update"].clone()).context("updater not enabled")?;
    ensure!(
        !state.pending && report["version"] == state.current.version,
        "update pending or version mismatch"
    );
    let (payload, target, rollback) = match action {
        Action::Upgrade { exe } => {
            let bytes = read(&exe, MAX)?;
            let build = describe(&bytes)?;
            (bytes, build, false)
        }
        Action::Rollback => (
            Vec::new(),
            state.previous.clone().context("no previous build")?,
            true,
        ),
        _ => unreachable!(),
    };
    let plan = Plan {
        source: state.current.sha256.clone(),
        challenge: state.challenge.clone(),
        target: target.clone(),
        rollback,
    };
    let signer = pair(&read(&home.join("release.key"), 4096)?)?;
    let ticket = Ticket {
        signature: encode(signer.sign(&message(&plan)?).as_ref()),
        plan,
    };
    verify(home, &ticket, &state)?;
    session
        .with_retry(|conn| {
            let mut offset = 0usize;
            loop {
                let end = (offset + CHUNK).min(payload.len());
                let Reply::Stored { next_offset } = conn.call(&Request::Stage {
                    ticket: ticket.clone(),
                    offset: offset as u64,
                    data: encode(&payload[offset..end]),
                })?
                else {
                    bail!("expected release acknowledgement")
                };
                ensure!(next_offset == end as u64, "unexpected release offset");
                if end == payload.len() {
                    return Ok(());
                }
                offset = end;
            }
        })
        .context("check agent status before retrying upgrade")?;
    drop(session);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(120) {
        thread::sleep(Duration::from_millis(800));
        if let Ok(report) = query(&mut Session::new(home, server, 0)?) {
            let latest: Record = serde_json::from_value(report["update"].clone())?;
            if !latest.pending && latest.challenge != state.challenge {
                if let Some(error) = latest.error {
                    bail!("update failed: {error}")
                }
                ensure!(
                    latest.current == target && report["version"] == target.version,
                    "unexpected installed build"
                );
                return Ok(report);
            }
        }
    }
    bail!("update not confirmed yet; check agent status after draining jobs")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_pinned_fresh_signed_upgrades_can_be_staged() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        fs::create_dir_all(home.join("updates/control")).unwrap();
        fs::create_dir_all(home.join("updates/inbox")).unwrap();
        keygen(home).unwrap();
        let signer = pair(&read(&home.join("release.key"), 4096).unwrap()).unwrap();
        let data = b"RUNRELAY_AGENT_RELEASE:2.0.0\0";
        let current = describe(b"RUNRELAY_AGENT_RELEASE:1.0.0\0").unwrap();
        let mut state = Record {
            current: current.clone(),
            previous: None,
            challenge: "unique".into(),
            pending: false,
            error: None,
        };
        files::write_json(&home.join("updates/control/state.json"), &state).unwrap();
        let plan = Plan {
            challenge: "unique".into(),
            source: current.sha256.clone(),
            target: describe(data).unwrap(),
            rollback: false,
        };
        let signed = |plan: Plan| Ticket {
            signature: encode(signer.sign(&message(&plan).unwrap()).as_ref()),
            plan,
        };
        let ticket = signed(plan.clone());
        let mut bad = ticket.clone();
        bad.plan.target.size = 10;
        assert!(stage(home, bad, 0, &encode(data)).is_err());
        assert!(!home.join("updates/inbox/candidate").exists());
        let mut same = plan.clone();
        same.target = current;
        assert!(verify(home, &signed(same), &state).is_err());
        let mut rollback = plan.clone();
        rollback.rollback = true;
        assert!(verify(home, &signed(rollback), &state).is_err());
        assert!(stage(home, ticket.clone(), 0, &encode(&vec![0; data.len()])).is_err());
        assert!(!home.join("updates/inbox/request.json").exists());
        assert_eq!(
            stage(home, ticket.clone(), 0, &encode(&data[..2])).unwrap(),
            2
        );
        stage(home, ticket.clone(), 2, &encode(&data[2..])).unwrap();
        assert!(home.join("updates/inbox/request.json").is_file());
        state.challenge = "changed".into();
        assert!(verify(home, &ticket, &state).is_err());
    }
}
