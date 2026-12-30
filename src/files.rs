use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, Metadata};
use std::io::{self, Write};
use std::path::Path;
use tempfile::NamedTempFile;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileInfo {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

impl FileInfo {
    pub fn read(path: &Path, name: String) -> Result<Self> {
        regular(path)?;
        let mut digest = Sha256::new();
        let size = io::copy(&mut File::open(path)?, &mut digest)?;
        Ok(Self {
            name,
            size,
            sha256: format!("{:x}", digest.finalize()),
        })
    }

    pub fn matches(&self, path: &Path) -> Result<bool> {
        Ok(*self == Self::read(path, self.name.clone())?)
    }
}

pub(crate) fn component(name: &str) -> Result<()> {
    let stem = name
        .split('.')
        .next()
        .unwrap()
        .trim_end()
        .to_ascii_lowercase();
    let device = matches!(
        stem.as_str(),
        "aux" | "com" | "con" | "prn" | "nul" | "conin$" | "conout$"
    ) || ["com", "lpt"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            matches!(
                n,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    ensure!(
        !name.is_empty()
            && name.len() <= 240
            && !name.ends_with([' ', '.'])
            && !name.contains(['/', '\\', ':', '<', '>', '|', '"', '?', '*', '~'])
            && !name.chars().any(char::is_control)
            && !device,
        "invalid portable file name {name:?}"
    );
    Ok(())
}

pub(crate) fn job_id(id: &str) -> Result<()> {
    ensure!(
        id.len() <= 64
            && id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_')),
        "job ID must contain 1-64 lowercase ASCII letters, digits, '-' or '_'"
    );
    component(id)
}

pub(crate) fn metadata(path: &Path) -> Result<Metadata> {
    let meta = fs::symlink_metadata(path).with_context(|| path.display().to_string())?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "reparse point: {}",
            path.display()
        );
    }
    ensure!(!meta.is_symlink(), "symbolic link: {}", path.display());
    Ok(meta)
}

pub(crate) fn regular(path: &Path) -> Result<()> {
    ensure!(
        metadata(path)?.is_file(),
        "expected a regular file: {}",
        path.display()
    );
    Ok(())
}

pub(crate) fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut tmp = NamedTempFile::new_in(path.parent().context("missing parent directory")?)?;
    tmp.write_all(&serde_json::to_vec(value)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    regular(path)?;
    serde_json::from_slice(&fs::read(path)?).with_context(|| format!("parse {}", path.display()))
}

pub(crate) fn chunk(path: &Path, offset: u64, limit: usize) -> Result<(Vec<u8>, bool)> {
    use std::io::{Read, Seek, SeekFrom};
    ensure!(
        (1..=crate::protocol::CHUNK).contains(&limit),
        "invalid chunk size"
    );
    regular(path)?;
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    ensure!(offset <= size, "offset beyond file length");
    let len = (size - offset).min(limit as u64) as usize;
    let mut bytes = vec![0; len];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut bytes)?;
    Ok((bytes, offset + len as u64 == size))
}
