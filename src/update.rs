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
pub(crate) mod bootstrap;
mod bundle;
#[cfg(windows)]
mod slot;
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
    /// Create a signed server ZIP locally (no network connection)
    Package {
        #[arg(long)]
        exe: PathBuf,
        /// Optional distinct updater build. Defaults to the same dual-role binary
        #[arg(long)]
        updater: Option<PathBuf>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Upgrade a single agent or both server components
    Upgrade {
        #[arg(long, required_unless_present = "package", conflicts_with = "package")]
        exe: Option<PathBuf>,
        #[arg(long)]
        package: Option<PathBuf>,
        /// Verify and compare locally without uploading or restarting
        #[arg(long)]
        dry_run: bool,
    },
    /// Sign a request to restore the previous server release
    Rollback,
}

#[derive(Subcommand)]
pub(crate) enum Config {
    /// Adjust live limits. Shorter retention can stop overdue jobs
    Set {
        /// Whole days from first submission, including running jobs. 0 disables cleanup (also never or null)
        #[arg(long, value_parser = parse_days)]
        job_retention_days: Option<u64>,
        /// Concurrent computations (1 to 1024)
        #[arg(long)]
        max_jobs: Option<usize>,
        /// Shared program cache in MiB (0 disables it)
        #[arg(long)]
        cache_mib: Option<u64>,
    },
}

fn parse_days(value: &str) -> Result<u64, String> {
    match value {
        "never" | "null" => Ok(0),
        _ => value
            .parse()
            .map_err(|_| "expected 0 or a positive whole number of days".into()),
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updater: Option<Build>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_updater: Option<Build>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bootstrap: Option<Build>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bundle: Option<Box<bundle::Change>>,
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Ticket {
    plan: Plan,
    signature: String,
}

#[cfg(windows)]
fn challenge() -> Result<String> {
    use ring::rand::SecureRandom;
    let mut nonce = [0; 32];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow!("nonce generation failed"))?;
    Ok(encode(&nonce))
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
    describe_role(bytes, b"RUNRELAY_AGENT_RELEASE:")
}

fn describe_role(bytes: &[u8], tag: &[u8]) -> Result<Build> {
    let version = bytes
        .windows(tag.len())
        .enumerate()
        .filter(|(_, candidate)| *candidate == tag)
        .find_map(|(i, _)| {
            let tail = &bytes[i + tag.len()..];
            let end = tail.iter().take(80).position(|c| *c == 0)?;
            std::str::from_utf8(&tail[..end])
                .ok()?
                .parse::<semver::Version>()
                .ok()
        })
        .context("missing RunRelay executable version marker")?;
    Ok(Build {
        version: version.to_string(),
        size: bytes.len() as u64,
        sha256: format!("{:x}", Sha256::digest(bytes)),
    })
}

fn message(plan: &Plan) -> Result<Vec<u8>> {
    let mut data = if plan.bundle.is_some() {
        b"RunRelay server deployment v2\0".to_vec()
    } else {
        b"RunRelay agent deployment v1\0".to_vec()
    };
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
    if let Some(change) = &plan.bundle {
        return change.verify(state, plan);
    }
    ensure!(
        state.updater.is_none(),
        "use a package-aware client with this bootstrap"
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
    let size = bundle::transfer_size(plan, state.updater.as_ref());
    if size == 0 {
        ensure!(next == 0, "release needs no payload");
    } else {
        ensure!(!data.is_empty() && next <= size, "invalid release chunk");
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
        if next < size {
            return Ok(next);
        }
        bundle::validate_payload(plan, state.updater.as_ref(), &read(&candidate, size)?)?;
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
    if let Action::Package { exe, updater, out } = action {
        return bundle::create(home, &exe, updater.as_deref().unwrap_or(&exe), &out);
    }
    if matches!(action, Action::Keygen) {
        return keygen(home);
    }
    let mut session = Session::new(home, server, retries)?;
    let report = query(&mut session)?;
    match action {
        Action::Version => return Ok(json!({"version":report["version"]})),
        Action::Status => return Ok(report),
        Action::Config(Config::Set {
            job_retention_days,
            max_jobs,
            cache_mib,
        }) => {
            if max_jobs.is_some() || cache_mib.is_some() {
                ensure!(
                    report["live_limits"] == true,
                    "upgrade agent to 0.5.0 for live limits"
                );
                let Reply::AgentStatus { report } = session.call(Request::SetLimits {
                    max_jobs,
                    cache_mib,
                    job_retention_days,
                })?
                else {
                    bail!("expected updated limits")
                };
                ensure!(
                    max_jobs.is_none_or(|v| report["max_jobs"] == v)
                        && cache_mib.is_none_or(|v| report["cache_mib"] == v)
                        && job_retention_days.is_none_or(|v| report["job_retention_days"] == v
                            && report["retention_mode"] == "jobs"),
                    "agent did not confirm settings"
                );
                return Ok(report);
            }
            let job_retention_days = job_retention_days
                .context("specify --max-jobs, --cache-mib or --job-retention-days")?;
            ensure!(
                report.get("job_retention_basis").is_some(),
                "agent does not support retention from submission, upgrade first"
            );
            let days = match job_retention_days {
                n if report["job_retention_any_days"] == true => Some(n),
                // 0.4.1 only accepts fixed presets and explicit null.
                0 => None,
                7 | 30 | 90 => Some(job_retention_days),
                _ => bail!(
                    "this agent only supports 0, 7, 30 or 90 days. Upgrade for custom retention"
                ),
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
    let (plan, payload, dry_run) = bundle::prepare(home, action, &state)?;
    let target = plan.target.clone();
    let expected_updater = plan.bundle.as_ref().map(|b| b.target.clone());
    let summary = json!({"agent":target,"updater":expected_updater,"agent_changed":target!=state.current,
        "updater_changed":expected_updater!=state.updater,"upload_bytes":payload.len(),"dry_run":dry_run,
        "rollback":plan.rollback});
    if dry_run && target == state.current && expected_updater == state.updater {
        return Ok(summary);
    }
    let signer = pair(&read(&home.join("release.key"), 4096)?)?;
    let ticket = Ticket {
        signature: encode(signer.sign(&message(&plan)?).as_ref()),
        plan,
    };
    verify(home, &ticket, &state)?;
    if dry_run {
        return Ok(summary);
    }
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
        if let Ok(mut report) = query(&mut Session::new(home, server, 0)?) {
            let latest: Record = serde_json::from_value(report["update"].clone())?;
            if !latest.pending && latest.challenge != state.challenge {
                if let Some(error) = latest.error {
                    bail!("update failed: {error}")
                }
                ensure!(
                    latest.current == target
                        && latest.updater == expected_updater
                        && report["version"] == target.version,
                    "unexpected installed build"
                );
                report["deployment"] = summary;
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
            updater: None,
            previous_updater: None,
            bootstrap: None,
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
            bundle: None,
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
