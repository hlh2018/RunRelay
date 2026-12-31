use crate::{files::FileInfo, package::Manifest};
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const CHUNK: usize = 256 * 1024;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    pub fn filename(self) -> &'static str {
        match self {
            Self::Stdout => "stdout.log",
            Self::Stderr => "stderr.log",
        }
    }
}

pub(crate) fn encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub(crate) fn decode(data: &str) -> Result<Vec<u8>> {
    let bytes = STANDARD.decode(data)?;
    ensure!(bytes.len() <= CHUNK, "chunk too large");
    Ok(bytes)
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Uploading,
    Queued,
    Running,
    Succeeded,
    Failed,
    Interrupted,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub(crate) struct State {
    pub id: String,
    pub status: Status,
    pub created_at_ms: u64,
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
}

impl State {
    pub fn terminal(&self) -> bool {
        !matches!(
            self.status,
            Status::Uploading | Status::Queued | Status::Running
        )
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    AgentStatus,
    SetLimits {
        max_jobs: Option<usize>,
        cache_mib: Option<u64>,
        job_retention_days: Option<u64>,
    },
    SetJobRetention {
        #[serde(deserialize_with = "Deserialize::deserialize")]
        job_retention_days: Option<u64>,
    },
    Stage {
        ticket: crate::update::Ticket,
        offset: u64,
        data: String,
    },
    Begin {
        manifest: Manifest,
    },
    Put {
        id: String,
        index: usize,
        offset: u64,
        data: String,
    },
    Start {
        id: String,
    },
    Status {
        id: String,
    },
    Inspect {
        id: String,
    },
    Log {
        id: String,
        stream: Stream,
        offset: u64,
        limit: usize,
    },
    Results {
        id: String,
    },
    ConfirmFetch {
        id: String,
        digest: String,
    },
    Get {
        id: String,
        index: usize,
        offset: u64,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Reply {
    AgentStatus {
        report: serde_json::Value,
    },
    Accepted {
        state: State,
        offsets: Vec<u64>,
    },
    Stored {
        next_offset: u64,
    },
    State {
        state: State,
    },
    Archived {
        history: History,
    },
    Inspection {
        state: State,
        manifest: Box<Manifest>,
        upload_offsets: Option<Vec<u64>>,
        stdout_bytes: u64,
        stderr_bytes: u64,
        has_results: bool,
        #[serde(default)]
        cache: Option<crate::cache::Stats>,
        #[serde(default)]
        logs_expired: bool,
        #[serde(default)]
        fetched_at_ms: Option<u64>,
        #[serde(default)]
        files_expired: bool,
    },
    Log {
        state: State,
        data: String,
        eof: bool,
    },
    Results {
        files: Vec<FileInfo>,
        #[serde(default)]
        confirm: bool,
        #[serde(default)]
        expired: bool,
    },
    Confirmed {
        fetched_at_ms: u64,
    },
    Data {
        data: String,
    },
    Error {
        error: String,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct History {
    pub state: State,
    pub manifest_sha256: String,
    pub job_expired_at_ms: u64,
    pub fetched_at_ms: Option<u64>,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
}
