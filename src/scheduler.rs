use crate::files;
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::thread;

// Missing chooses the default. Explicit null disables cleanup, including on
// nodes which opted out with the pre-0.4 fields.
fn explicit_days<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<u16>>, D::Error> {
    Option::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Limits {
    pub max_jobs: usize,
    pub cache_mib: u64,
    #[serde(deserialize_with = "explicit_days")]
    pub job_retention_days: Option<Option<u16>>,
    #[serde(deserialize_with = "explicit_days")]
    pub log_retention_days: Option<Option<u16>>,
    #[serde(deserialize_with = "explicit_days")]
    pub fetched_retention_days: Option<Option<u16>>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_jobs: 4,
            cache_mib: 4096,
            job_retention_days: None,
            log_retention_days: None,
            fetched_retention_days: None,
        }
    }
}

impl Limits {
    pub fn legacy_retention(&self) -> bool {
        self.log_retention_days.is_some() || self.fetched_retention_days.is_some()
    }

    pub fn validate_days(days: Option<u16>) -> Result<()> {
        ensure!(
            matches!(days, None | Some(7 | 30 | 90)),
            "job_retention_days must be null, 7, 30 or 90"
        );
        Ok(())
    }

    pub fn load(home: &Path) -> Result<Self> {
        let path = home.join("limits.json");
        let limits: Self = if path.try_exists()? {
            files::read_json(&path)?
        } else {
            Self::default()
        };
        ensure!(
            (1..=1024).contains(&limits.max_jobs),
            "max_jobs must be 1..1024"
        );
        ensure!(
            !limits.legacy_retention() || limits.job_retention_days.is_none(),
            "do not combine job_retention_days with legacy retention fields"
        );
        Self::validate_days(limits.job_retention_days.flatten())?;
        ensure!(
            matches!(
                limits.log_retention_days.flatten(),
                None | Some(7 | 30 | 90)
            ),
            "log_retention_days must be null, 7, 30 or 90"
        );
        ensure!(
            matches!(
                limits.fetched_retention_days.flatten(),
                None | Some(7 | 30 | 90)
            ),
            "fetched_retention_days must be null, 7, 30 or 90"
        );
        Ok(limits)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Policy {
    Jobs {
        days: Option<u16>,
        remote: bool,
    },
    Legacy {
        logs: Option<u16>,
        fetched: Option<u16>,
    },
}

type Work = Box<dyn FnOnce(&Scheduler) + Send>;

#[derive(Default)]
struct Pool {
    active: HashSet<String>,
    waiting: VecDeque<(String, Work)>,
}

pub(crate) struct Scheduler {
    pub limits: Limits,
    pub policy: RwLock<Policy>,
    pool: Mutex<Pool>,
}

impl Scheduler {
    pub fn new(limits: Limits, policy: Policy) -> Arc<Self> {
        Arc::new(Self {
            limits,
            policy: RwLock::new(policy),
            pool: Mutex::default(),
        })
    }

    pub fn counts(&self) -> (usize, usize) {
        let pool = self.pool.lock().unwrap();
        (pool.active.len(), pool.waiting.len())
    }

    // A dequeued task is owned by its worker until the process tree is gone.
    // The sweeper can remove waiting entries but must never retire a live one.
    pub fn withdraw(&self, id: &str) -> bool {
        let mut pool = self.pool.lock().unwrap();
        if pool.active.contains(id) {
            return false;
        }
        pool.waiting.retain(|(waiting, _)| waiting != id);
        true
    }

    // Persist the admission decision before exposing the work to a worker.
    // Waiting jobs take no OS threads or process slots.
    pub fn submit(
        self: &Arc<Self>,
        id: String,
        prepare: impl FnOnce(bool) -> Result<Work>,
    ) -> Result<()> {
        let mut pool = self.pool.lock().unwrap();
        let queued = pool.active.len() >= self.limits.max_jobs;
        let mut work = prepare(queued)?;
        if queued {
            pool.waiting.push_back((id, work));
        } else {
            let owner = self.clone();
            let mut current = id.clone();
            thread::Builder::new().spawn(move || {
                loop {
                    work(&owner);
                    let mut pool = owner.pool.lock().unwrap();
                    pool.active.remove(&current);
                    let Some((id, next)) = pool.waiting.pop_front() else {
                        break;
                    };
                    pool.active.insert(id.clone());
                    current = id;
                    work = next;
                }
            })?;
            pool.active.insert(id);
        }
        Ok(())
    }
}
