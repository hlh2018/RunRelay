use crate::files::{self, FileInfo};
use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::env::consts::{ARCH, OS};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Args)]
pub(crate) struct Build {
    /// Stable job ID, reused for retry and retrieval
    pub id: String,
    /// Compile this Cargo binary locally and keep the release executable filename
    #[arg(long, required_unless_present = "exe", conflicts_with = "exe")]
    bin: Option<String>,
    /// Cargo.toml to use with --bin
    #[arg(long, requires = "bin")]
    manifest_path: Option<PathBuf>,
    /// Import a native executable, keeping its filename without its local directory
    #[arg(long)]
    exe: Option<PathBuf>,
    /// Include one runtime dependency next to the executable (repeatable)
    #[arg(long)]
    asset: Vec<PathBuf>,
    /// Include one input file under inputs/ (repeatable)
    #[arg(long)]
    input: Vec<PathBuf>,
    /// Require this file relative to outputs/ on successful exit (repeatable)
    #[arg(long = "expect-output", value_name = "PATH")]
    expected_outputs: Vec<String>,
    /// Arguments passed verbatim after --
    #[arg(last = true)]
    args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    Program,
    Asset,
    Input,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Item {
    pub role: Role,
    #[serde(flatten)]
    pub info: FileInfo,
}

impl Item {
    pub fn path(&self, work: &Path) -> PathBuf {
        match self.role {
            Role::Input => work.join("inputs").join(&self.info.name),
            _ => work.join(&self.info.name),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub id: String,
    pub os: String,
    pub arch: String,
    pub files: Vec<Item>,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected_outputs: Vec<String>,
}

impl Manifest {
    // Manifest order determines upload offsets, never which file to execute.
    pub fn program(&self) -> Result<&Item> {
        let mut programs = self.files.iter().filter(|item| item.role == Role::Program);
        let program = programs.next().context("missing program entry")?;
        ensure!(programs.next().is_none(), "multiple program entries");
        ensure!(program.info.size > 0, "empty program");
        Ok(program)
    }

    pub fn validate(&self) -> Result<()> {
        files::job_id(&self.id)?;
        ensure!(
            self.os == OS && self.arch == ARCH,
            "package platform does not match {OS}/{ARCH}"
        );
        ensure!(
            (1..=1024).contains(&self.files.len()),
            "invalid package file count"
        );
        ensure!(
            !self.args.iter().any(|a| a.contains('\0')),
            "NUL in argument"
        );
        crate::results::validate_expected(&self.expected_outputs)?;
        self.program()?;
        let mut names = PackageNames::default();
        for item in &self.files {
            let f = &item.info;
            names.insert(item.role, &f.name)?;
            ensure!(
                f.sha256.len() == 64 && f.sha256.bytes().all(|c| c.is_ascii_hexdigit()),
                "invalid digest"
            );
        }
        ensure!(
            serde_json::to_vec(self)?.len() <= 512 * 1024,
            "manifest too large"
        );
        Ok(())
    }
}

// Both the local builder and the receiving Agent validate destinations before
// using any manifest name as a path. Only inputs have a separate namespace.
#[derive(Default)]
struct PackageNames {
    work: HashSet<String>,
    inputs: HashSet<String>,
}

impl PackageNames {
    fn insert(&mut self, role: Role, name: &str) -> Result<()> {
        files::component(name)?;
        allowed(name)?;
        let key = name.to_lowercase();
        let names = match role {
            Role::Input => &mut self.inputs,
            Role::Program | Role::Asset => {
                ensure!(
                    !matches!(key.as_str(), "inputs" | "outputs"),
                    "reserved directory {name}"
                );
                &mut self.work
            }
        };
        // On Windows Command tries "<program>.exe" first, even for absolute paths.
        // Reserve it regardless of whether the program or the asset arrives first.
        #[cfg(windows)]
        if role == Role::Program && !key.ends_with(".exe") {
            ensure!(
                names.insert(format!("{key}.exe")),
                "conflicting file {name}.exe"
            );
        }
        ensure!(names.insert(key), "duplicate file {name}");
        Ok(())
    }
}

fn allowed(name: &str) -> Result<()> {
    let lower = name.to_ascii_lowercase();
    let ext = lower.rsplit('.').next().unwrap();
    ensure!(
        !lower.starts_with('.')
            && !matches!(
                lower.as_str(),
                "cargo.toml"
                    | "cargo.lock"
                    | "makefile"
                    | "cmakelists.txt"
                    | "config.toml"
                    | "credentials.toml"
                    | "credentials.json"
                    | "id_rsa"
                    | "id_ed25519"
                    | "id_ecdsa"
            )
            && !matches!(
                ext,
                "rs" | "rlib"
                    | "rmeta"
                    | "pdb"
                    | "c"
                    | "cc"
                    | "cpp"
                    | "cxx"
                    | "h"
                    | "hpp"
                    | "cs"
                    | "go"
                    | "py"
                    | "java"
                    | "kt"
                    | "js"
                    | "jsx"
                    | "tsx"
                    | "mjs"
                    | "ts"
                    | "rb"
                    | "sh"
                    | "ps1"
                    | "bat"
                    | "cmd"
                    | "key"
                    | "pem"
                    | "pfx"
                    | "p12"
                    | "ppk"
                    | "der"
                    | "env"
            ),
        "refusing source or sensitive file {name:?}"
    );
    Ok(())
}

fn check_source_path(path: &Path) -> Result<()> {
    files::regular(path)?;
    for parent in path
        .ancestors()
        .skip(1)
        .take_while(|p| !p.as_os_str().is_empty())
    {
        files::metadata(parent)?;
    }
    for part in path.canonicalize()?.components() {
        let name = part.as_os_str().to_string_lossy().to_ascii_lowercase();
        ensure!(
            !matches!(
                name.as_str(),
                ".git" | ".ssh" | ".idea" | ".vs" | ".vscode" | ".aws"
            ),
            "refusing file from private directory {name}"
        );
    }
    Ok(())
}

pub(crate) fn check_program(path: &Path) -> Result<()> {
    files::regular(path)?;
    let mut magic = [0; 4];
    File::open(path)?.read_exact(&mut magic)?;
    ensure!(
        if cfg!(windows) {
            magic.starts_with(b"MZ")
        } else {
            magic == *b"\x7fELF"
        },
        "expected a native {OS} executable"
    );
    Ok(())
}

fn compile(bin: &str, manifest: Option<&Path>) -> Result<PathBuf> {
    let mut cmd = Command::new("cargo");
    cmd.args(["build", "--release", "--message-format=json", "--bin", bin]);
    if let Some(path) = manifest {
        cmd.arg("--manifest-path").arg(path);
    }
    let output = cmd.output().context("launching cargo build")?;
    let mut errors = String::from_utf8_lossy(&output.stderr).into_owned();
    let mut paths = Vec::new();
    for line in output
        .stdout
        .split(|c| *c == b'\n')
        .filter(|line| !line.is_empty())
    {
        let msg: Value = serde_json::from_slice(line)?;
        if let Some(rendered) = msg["message"]["rendered"].as_str() {
            errors.push_str(rendered);
        }
        if msg["reason"] == "compiler-artifact"
            && msg["target"]["name"] == bin
            && let Some(exe) = msg["executable"].as_str()
        {
            paths.push(PathBuf::from(exe));
        }
    }
    ensure!(output.status.success(), "cargo build failed: {errors}");
    ensure!(paths.len() == 1, "expected one Cargo executable for {bin}");
    Ok(paths.remove(0))
}

pub(crate) fn build(home: &Path, options: Build) -> Result<Manifest> {
    files::job_id(&options.id)?;
    crate::results::validate_expected(&options.expected_outputs)?;
    let packages = home.join("packages");
    let dest = packages.join(&options.id);
    ensure!(
        !dest.try_exists()?,
        "package already exists, use submit or choose another ID"
    );
    // Check user selections before invoking Cargo or copying a large binary.
    let mut names = PackageNames::default();
    let mut source = |role, path: PathBuf| -> Result<_> {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid filename")?;
        names.insert(role, name)?;
        check_source_path(&path)?;
        if role == Role::Program {
            check_program(&path)?;
        }
        Ok((role, name.to_owned(), path))
    };
    let mut sources = Vec::new();
    for (role, paths) in [(Role::Asset, options.asset), (Role::Input, options.input)] {
        for path in paths {
            sources.push(source(role, path)?);
        }
    }
    let exe = match options.exe {
        Some(path) => path,
        None => compile(
            options.bin.as_deref().context("missing --bin")?,
            options.manifest_path.as_deref(),
        )?,
    };
    let program = source(Role::Program, exe)?;
    fs::create_dir_all(&packages)?;
    let tmp = tempfile::tempdir_in(&packages)?;
    let work = tmp.path().join("work");
    fs::create_dir(&work)?;
    let mut manifest = Manifest {
        id: options.id,
        os: OS.into(),
        arch: ARCH.into(),
        files: Vec::new(),
        args: options.args,
        expected_outputs: options.expected_outputs,
    };
    for (role, name, src) in std::iter::once(program).chain(sources) {
        let dir = if role == Role::Input {
            work.join("inputs")
        } else {
            work.clone()
        };
        fs::create_dir_all(&dir)?;
        let path = dir.join(&name);
        let mut output = File::create_new(&path).with_context(|| format!("staging {name}"))?;
        files::regular(&src)?;
        std::io::copy(&mut File::open(&src)?, &mut output)?;
        drop(output);
        manifest.files.push(Item {
            role,
            info: FileInfo::read(&path, name)?,
        });
    }
    manifest.validate()?;
    files::write_json(&tmp.path().join("manifest.json"), &manifest)?;
    fs::rename(tmp.path(), dest)?;
    Ok(manifest)
}
