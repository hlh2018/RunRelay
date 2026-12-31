use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread;

mod config;

// Keep explicit null distinct from a missing field when detecting legacy
// configurations. The current job policy represents disabled cleanup as 0.
fn job_days<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Option::<u64>::deserialize(d).map(|days| Some(days.unwrap_or(0)))
}

fn explicit_days<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<u16>>, D::Error> {
    Option::deserialize(d).map(Some)
}

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Limits {
    pub max_jobs: usize,
    pub cache_mib: u64,
    #[serde(deserialize_with = "job_days", skip_serializing_if = "Option::is_none")]
    pub job_retention_days: Option<u64>,
    #[serde(
        deserialize_with = "explicit_days",
        skip_serializing_if = "Option::is_none"
    )]
    pub log_retention_days: Option<Option<u16>>,
    #[serde(
        deserialize_with = "explicit_days",
        skip_serializing_if = "Option::is_none"
    )]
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
    const DEFAULT_DAYS: u64 = 0;

    fn legacy_retention(&self) -> bool {
        self.log_retention_days.is_some() || self.fetched_retention_days.is_some()
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        let limits: Self = serde_json::from_slice(bytes)?;
        ensure!(
            (1..=1024).contains(&limits.max_jobs),
            "max_jobs must be 1..1024"
        );
        ensure!(
            !limits.legacy_retention() || limits.job_retention_days.is_none(),
            "do not combine job_retention_days with legacy retention fields"
        );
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

    pub fn policy(&self) -> Policy {
        if self.legacy_retention() {
            Policy::Legacy {
                logs: self.log_retention_days.flatten(),
                fetched: self.fetched_retention_days.flatten(),
            }
        } else {
            Policy::Jobs {
                days: self.job_retention_days.unwrap_or(Self::DEFAULT_DAYS),
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Policy {
    Jobs {
        days: u64,
    },
    Legacy {
        logs: Option<u16>,
        fetched: Option<u16>,
    },
}

type Work = Box<dyn FnOnce(&Scheduler) + Send>;

#[derive(Default)]
struct Pool {
    limit: usize,
    active: HashSet<String>,
    waiting: VecDeque<(String, Work)>,
}

pub(crate) struct Scheduler {
    pub policy: RwLock<Policy>,
    pool: Mutex<Pool>,
}

impl Scheduler {
    pub fn new(limits: Limits, policy: Policy) -> Arc<Self> {
        Arc::new(Self {
            policy: RwLock::new(policy),
            pool: Mutex::new(Pool {
                limit: limits.max_jobs,
                ..Pool::default()
            }),
        })
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let pool = self.pool.lock().unwrap();
        (pool.active.len(), pool.waiting.len(), pool.limit)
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
        let queued = pool.active.len() >= pool.limit;
        let work = prepare(queued)?;
        if queued {
            pool.waiting.push_back((id, work));
        } else {
            self.worker()?
                .send((id.clone(), work))
                .map_err(|_| anyhow::anyhow!("worker stopped"))?;
            pool.active.insert(id);
        }
        Ok(())
    }

    // Reserve threads before committing a larger budget. Until they receive a job
    // they hold no queue entries and exit automatically if persistence fails.
    fn worker(self: &Arc<Self>) -> Result<mpsc::Sender<(String, Work)>> {
        let owner = self.clone();
        let (tx, rx) = mpsc::channel::<(String, Work)>();
        thread::Builder::new().spawn(move || {
            let Ok((mut current, mut work)) = rx.recv() else {
                return;
            };
            loop {
                work(&owner);
                let mut pool = owner.pool.lock().unwrap();
                pool.active.remove(&current);
                if pool.active.len() >= pool.limit {
                    break;
                }
                let Some((id, next)) = pool.waiting.pop_front() else {
                    break;
                };
                pool.active.insert(id.clone());
                current = id;
                work = next;
            }
        })?;
        Ok(tx)
    }

    pub fn resize<T>(
        self: &Arc<Self>,
        limit: Option<usize>,
        save: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let mut pool = self.pool.lock().unwrap();
        let limit = limit.unwrap_or(pool.limit);
        ensure!((1..=1024).contains(&limit), "max_jobs must be 1..1024");
        let slots = limit
            .saturating_sub(pool.active.len())
            .min(pool.waiting.len());
        let workers = (0..slots)
            .map(|_| self.worker())
            .collect::<Result<Vec<_>>>()?;
        let saved = save()?;
        pool.limit = limit;
        for tx in workers {
            let (id, work) = pool.waiting.pop_front().expect("reserved queue entry");
            pool.active.insert(id.clone());
            assert!(tx.send((id, work)).is_ok(), "reserved worker disappeared");
        }
        Ok(saved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn live_resize_wakes_waiters_in_order_and_never_kills_running_jobs() -> Result<()> {
        let limits = Limits {
            max_jobs: 1,
            ..Limits::default()
        };
        let scheduler = Scheduler::new(limits, Policy::Jobs { days: 0 });
        let (started, events) = mpsc::channel();
        let mut stops = Vec::new();
        for index in 0..3 {
            let (stop, wait) = mpsc::channel();
            stops.push(stop);
            let started = started.clone();
            scheduler.submit(index.to_string(), move |_| {
                Ok(Box::new(move |_| {
                    started.send(index).unwrap();
                    wait.recv().unwrap();
                }))
            })?;
        }
        let next = || events.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(next(), 0);
        assert!(
            scheduler
                .resize(Some(3), || -> Result<()> { anyhow::bail!("write failed") })
                .is_err()
        );
        assert_eq!(scheduler.counts(), (1, 2, 1));
        scheduler.resize(Some(2), || Ok(()))?;
        assert_eq!(next(), 1);
        scheduler.resize(Some(1), || Ok(()))?;
        assert_eq!(scheduler.counts(), (2, 1, 1));
        stops[0].send(())?;
        assert!(events.recv_timeout(Duration::from_millis(100)).is_err());
        stops[1].send(())?;
        assert_eq!(next(), 2);
        stops[2].send(())?;
        Ok(())
    }
}
