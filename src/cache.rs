use crate::files::{self, FileInfo};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tempfile::NamedTempFile;

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Stats {
    pub hits: usize,
    pub reused_bytes: u64,
}

pub(crate) struct Cache {
    dir: PathBuf,
    limit: u64,
}

impl Cache {
    pub fn new(home: &Path, mib: u64) -> Result<Self> {
        let cache = Self::prepare(home, mib)?;
        cache.trim()?;
        Ok(cache)
    }

    pub fn mib(&self) -> u64 {
        self.limit >> 20
    }

    pub fn prepare(home: &Path, mib: u64) -> Result<Self> {
        let dir = home.join("cache");
        if mib != 0 {
            fs::create_dir_all(&dir)?;
            ensure!(files::metadata(&dir)?.is_dir(), "invalid cache directory");
        }
        Ok(Self {
            dir,
            limit: mib
                .checked_mul(1 << 20)
                .ok_or_else(|| anyhow::anyhow!("invalid cache size"))?,
        })
    }

    // Only called with validated manifests, under the agent's write lock.
    pub fn restore(&self, info: &FileInfo, dest: &Path, stats: &mut Stats) -> Result<()> {
        let src = self.dir.join(&info.sha256);
        if self.limit != 0 && info.size <= self.limit && info.matches(&src).unwrap_or(false) {
            // Never link mutable job files to the cache or another job.
            let mut dst = File::create_new(dest)?;
            let mut input = File::open(&src)?;
            std::io::copy(&mut input, &mut dst)?;
            drop(dst);
            if info.matches(dest)? {
                stats.hits += 1;
                stats.reused_bytes += info.size;
                if let Ok(file) = File::options().write(true).open(src) {
                    let _ = file.set_modified(SystemTime::now());
                }
            } else {
                File::create(dest)?;
            }
        } else {
            File::create_new(dest)?;
        }
        Ok(())
    }

    pub fn publish(&self, info: &FileInfo, source: &Path) -> Result<()> {
        if self.limit == 0 || info.size == 0 || info.size > self.limit {
            return Ok(());
        }
        let path = self.dir.join(&info.sha256);
        if info.matches(&path).unwrap_or(false) {
            return Ok(());
        }
        let mut temp = NamedTempFile::new_in(&self.dir)?;
        std::io::copy(&mut File::open(source)?, &mut temp)?;
        ensure!(info.matches(temp.path())?, "cache copy changed");
        temp.persist(path)?;
        self.trim()
    }

    pub fn trim(&self) -> Result<()> {
        if self.limit == 0 {
            return Ok(());
        }
        let mut total = 0u64;
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.len() != 64 || !name.bytes().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            let meta = files::metadata(&entry.path())?;
            if !meta.is_file() {
                continue;
            }
            total = total.saturating_add(meta.len());
            files.push((meta.modified()?, entry.path(), meta.len()));
        }
        files.sort_unstable();
        for (_, path, size) in files {
            if total <= self.limit {
                break;
            }
            fs::remove_file(path)?;
            total -= size;
        }
        Ok(())
    }
}
