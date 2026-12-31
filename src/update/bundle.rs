//! Fixed roles, no archive paths on the server. The ZIP stays with the client.
//! The per-node ticket binds both target digests to the live pair and nonce.
use super::*;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

const AGENT: &str = "runrelay-agent.exe";
const UPDATER: &str = "runrelay-updater.exe";
const DOMAIN: &[u8] = b"RunRelay server manifest v1\0";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u8,
    agent: Build,
    updater: Build,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Change {
    source: String,
    pub(super) target: Build,
}

fn newer(next: &Build, old: &Build) -> Result<bool> {
    if next == old {
        return Ok(false);
    }
    ensure!(
        (1..=MAX).contains(&next.size)
            && next
                .version
                .parse::<semver::Version>()?
                .cmp_precedence(&old.version.parse()?)
                .is_gt(),
        "each changed component requires a newer version"
    );
    Ok(true)
}

impl Change {
    pub(super) fn verify(&self, state: &Record, plan: &Plan) -> Result<()> {
        let old = state.updater.as_ref().context("bootstrap not installed")?;
        ensure!(old.sha256 == self.source, "stale updater request");
        if plan.rollback {
            ensure!(
                state.previous.as_ref() == Some(&plan.target)
                    && state.previous_updater.as_ref() == Some(&self.target),
                "previous server pair does not match"
            );
        } else {
            let agent = newer(&plan.target, &state.current)?;
            let updater = newer(&self.target, old)?;
            ensure!(agent || updater, "server is already up to date");
        }
        Ok(())
    }
}

pub(super) fn create(home: &Path, exe: &Path, worker: &Path, out: &Path) -> Result<Value> {
    let agent = read(exe, MAX)?;
    let updater = read(worker, MAX)?;
    let manifest = Manifest {
        format: 1,
        agent: describe(&agent)?,
        updater: describe(&updater)?,
    };
    let bytes = serde_json::to_vec_pretty(&manifest)?;
    let signer = pair(&read(&home.join("release.key"), 4096)?)?;
    ensure!(
        signer.public_key().as_ref() == read(&home.join("release.pub"), 32)?,
        "release key mismatch"
    );
    let sig = signer.sign(&[DOMAIN, &bytes].concat());
    let out = std::path::absolute(out)?;
    let mut tmp = NamedTempFile::new_in(out.parent().context("missing package directory")?)?;
    let mut zip = ZipWriter::new(&mut tmp);
    for (name, content) in [
        ("manifest.json", bytes.as_slice()),
        ("manifest.sig", sig.as_ref()),
        (AGENT, &agent),
        (UPDATER, &updater),
    ] {
        zip.start_file(
            name,
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
        )?;
        zip.write_all(content)?;
    }
    zip.finish()?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(&out)?;
    Ok(json!({"package":out,"manifest":manifest}))
}

fn unpack(home: &Path, path: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    files::regular(path)?;
    let file = fs::File::open(path)?;
    ensure!(
        file.metadata()?.len() <= 2 * MAX + 65536,
        "oversized package"
    );
    let mut zip = ZipArchive::new(file)?;
    ensure!(zip.len() == 4, "unexpected package entries");
    let mut entry = |name: &str, max: u64| -> Result<Vec<u8>> {
        let f = zip.by_name(name)?;
        ensure!(
            f.is_file() && f.size() <= max && f.compression() == zip::CompressionMethod::Stored,
            "invalid package entry {name}"
        );
        let mut data = vec![];
        f.take(max + 1).read_to_end(&mut data)?;
        ensure!(data.len() as u64 <= max, "oversized entry");
        Ok(data)
    };
    let raw = entry("manifest.json", 16384)?;
    let sig = entry("manifest.sig", 64)?;
    let public = read(&home.join("release.pub"), 32)?;
    signature::UnparsedPublicKey::new(&signature::ED25519, public)
        .verify(&[DOMAIN, &raw].concat(), &sig)
        .map_err(|_| anyhow!("bad manifest signature"))?;
    let manifest: Manifest = serde_json::from_slice(&raw)?;
    ensure!(manifest.format == 1, "unsupported package format");
    let agent = entry(AGENT, MAX)?;
    let updater = entry(UPDATER, MAX)?;
    ensure!(
        manifest.agent == describe(&agent)? && manifest.updater == describe(&updater)?,
        "package digest mismatch"
    );
    Ok((agent, updater))
}

// Transfer the agent first, then the updater only if it has distinct new bytes.
// A rollback references protected snapshots only and carries no file data.
fn parts<'a>(plan: &'a Plan, old: Option<&Build>) -> [Option<&'a Build>; 2] {
    if plan.rollback {
        return [None, None];
    }
    let a = (plan.target.sha256 != plan.source).then_some(&plan.target);
    let b = plan
        .bundle
        .as_ref()
        .map(|b| &b.target)
        .filter(|b| Some(*b) != old && **b != plan.target);
    [a, b]
}

pub(super) fn transfer_size(plan: &Plan, old: Option<&Build>) -> u64 {
    parts(plan, old).into_iter().flatten().map(|b| b.size).sum()
}

pub(super) fn validate_payload<'a>(
    plan: &Plan,
    old: Option<&Build>,
    data: &'a [u8],
) -> Result<[Option<&'a [u8]>; 2]> {
    let mut rest = data;
    let mut out = [None, None];
    for (i, build) in parts(plan, old).into_iter().enumerate() {
        if let Some(build) = build {
            let (bytes, tail) = rest
                .split_at_checked(build.size.try_into()?)
                .context("short release payload")?;
            ensure!(describe(bytes)? == *build, "bad release digest");
            out[i] = Some(bytes);
            rest = tail;
        }
    }
    ensure!(rest.is_empty(), "trailing release payload");
    Ok(out)
}

pub(super) fn prepare(
    home: &Path,
    action: Action,
    state: &Record,
) -> Result<(Plan, Vec<u8>, bool)> {
    let mut plan = Plan {
        source: state.current.sha256.clone(),
        challenge: state.challenge.clone(),
        target: state.current.clone(),
        rollback: false,
        bundle: state.updater.as_ref().map(|old| {
            Box::new(Change {
                source: old.sha256.clone(),
                target: old.clone(),
            })
        }),
    };
    let Action::Upgrade {
        exe,
        package,
        dry_run,
    } = action
    else {
        ensure!(
            matches!(action, Action::Rollback),
            "expected deployment command"
        );
        plan.rollback = true;
        plan.target = state.previous.clone().context("no previous build")?;
        if let Some(change) = plan.bundle.as_mut() {
            change.target = state
                .previous_updater
                .clone()
                .context("no previous updater")?;
        }
        return Ok((plan, vec![], false));
    };
    let (agent, updater) = if let Some(path) = package {
        let change = plan
            .bundle
            .as_mut()
            .context("install the server bootstrap before package upgrades")?;
        let (agent, updater) = unpack(home, &path)?;
        change.target = describe(&updater)?;
        (agent, updater)
    } else {
        (read(&exe.context("missing executable")?, MAX)?, vec![])
    };
    plan.target = describe(&agent)?;
    let [a, b] = parts(&plan, state.updater.as_ref());
    let mut bytes = if a.is_some() { agent } else { vec![] };
    if b.is_some() {
        bytes.extend(updater);
    }
    Ok((plan, bytes, dry_run))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_manifest_and_only_changed_roles_are_transferred() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path();
        keygen(home)?;
        let old = b"RUNRELAY_AGENT_RELEASE:1.0.0\0";
        let new = b"RUNRELAY_AGENT_RELEASE:2.0.0\0";
        let other = b"RUNRELAY_AGENT_RELEASE:3.0.0\0";
        let state = Record {
            current: describe(old)?,
            previous: None,
            updater: Some(describe(old)?),
            previous_updater: None,
            bootstrap: Some(describe(old)?),
            challenge: "test".into(),
            pending: false,
            error: None,
        };
        let a = home.join("agent.exe");
        let b = home.join("updater.exe");
        for (i, (agent, worker, count)) in [
            (old, old, 0),
            (new, old, 1),
            (old, new, 1),
            (new, new, 1),
            (new, other, 2),
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(&a, agent)?;
            fs::write(&b, worker)?;
            let out = home.join(format!("{i}.zip"));
            create(home, &a, &b, &out)?;
            let action = Action::Upgrade {
                exe: None,
                package: Some(out.clone()),
                dry_run: true,
            };
            let (plan, data, dry) = prepare(home, action, &state)?;
            let change = plan.bundle.as_ref().unwrap();
            assert!(dry);
            assert_eq!(change.verify(&state, &plan).is_ok(), count > 0);
            assert_eq!(data.len(), count * old.len());
            validate_payload(&plan, state.updater.as_ref(), &data)?;
            let mut bad = data.clone();
            bad.push(0);
            assert!(validate_payload(&plan, state.updater.as_ref(), &bad).is_err());
            if count > 0 {
                bad.truncate(data.len());
                bad[0] ^= 1;
                assert!(validate_payload(&plan, state.updater.as_ref(), &bad).is_err());
            }
            let mut bytes = fs::read(&out)?;
            let at = bytes.windows(agent.len()).position(|x| x == agent).unwrap();
            bytes[at] ^= 1;
            fs::write(&out, bytes)?;
            assert!(unpack(home, &out).is_err());
        }
        let foreign = tempfile::tempdir()?;
        keygen(foreign.path())?;
        let out = home.join("foreign.zip");
        create(foreign.path(), &a, &b, &out)?;
        assert!(unpack(home, &out).is_err());
        Ok(())
    }
}
