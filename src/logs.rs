use crate::files::{self, read_json, write_json};
use crate::protocol::{CHUNK, Reply, Request, Status, Stream, decode};
use crate::transport::Session;
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, ValueEnum};
use serde_json::{Value, json};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::{fs, thread, time::Duration};

#[derive(Clone, Copy, ValueEnum)]
enum Selection {
    Stdout,
    Stderr,
    Both,
}

impl Selection {
    fn streams(self) -> &'static [Stream] {
        match self {
            Self::Stdout => &[Stream::Stdout],
            Self::Stderr => &[Stream::Stderr],
            Self::Both => &[Stream::Stdout, Stream::Stderr],
        }
    }
}

#[derive(Args)]
pub(crate) struct Logs {
    id: String,
    /// Both streams always produce labeled JSON Lines
    #[arg(long, value_enum, default_value = "stdout")]
    stream: Selection,
    /// Initial byte offset for each selected stream
    #[arg(long, default_value_t = 0, conflicts_with = "resume")]
    offset: u64,
    /// Load and advance a separate local cursor for each stream
    #[arg(long)]
    resume: bool,
    /// Maximum bytes per stream per chunk, up to 262144
    #[arg(long, default_value_t = 65536)]
    limit: usize,
    /// Poll until the task ends and all bytes have been read
    #[arg(long)]
    follow: bool,
}

fn cursor_file(home: &Path, id: &str, stream: Stream) -> PathBuf {
    home.join("cursors")
        .join(id)
        .join(format!("{}.json", stream.filename()))
}

fn saved_offset(path: &Path) -> Result<u64> {
    if path.try_exists()? {
        read_json(path)
    } else {
        Ok(0)
    }
}

pub(crate) fn summary(
    home: &Path,
    id: &str,
    stream: Stream,
    size: u64,
    expired: bool,
) -> Result<Value> {
    let cursor = saved_offset(&cursor_file(home, id, stream))?;
    Ok(
        json!({"size": size, "cursor": cursor, "unread_bytes": if expired {None} else {size.checked_sub(cursor)}}),
    )
}

struct Reader {
    stream: Stream,
    offset: u64,
    cursor: Option<PathBuf>,
    done: bool,
}

impl Reader {
    fn open(home: &Path, options: &Logs, stream: Stream) -> Result<Self> {
        let cursor = options
            .resume
            .then(|| cursor_file(home, &options.id, stream));
        let offset = match &cursor {
            Some(path) => saved_offset(path)?,
            None => options.offset,
        };
        Ok(Self {
            stream,
            offset,
            cursor,
            done: false,
        })
    }

    // Return whether this stream is caught up for now. It may still grow.
    fn poll(
        &mut self,
        session: &mut Session,
        options: &Logs,
        json: bool,
        output: &mut impl Write,
    ) -> Result<bool> {
        let Reply::Log { state, data, eof } = session.call(Request::Log {
            id: options.id.clone(),
            stream: self.stream,
            offset: self.offset,
            limit: options.limit,
        })?
        else {
            bail!("expected log response");
        };
        ensure!(state.id == options.id, "log job ID mismatch");
        let bytes = decode(&data)?;
        ensure!(
            bytes.len() <= options.limit && (eof || !bytes.is_empty()),
            "invalid log response"
        );
        let next = self
            .offset
            .checked_add(bytes.len() as u64)
            .context("invalid offset")?;
        self.done = !options.follow || (state.terminal() && eof);
        if !bytes.is_empty() || self.done {
            if json {
                let event = json!({
                    "id": options.id, "stream": self.stream, "offset": self.offset, "next_offset": next,
                    "status": state.status, "eof": eof, "data_base64": data,
                    "text":std::str::from_utf8(&bytes).ok()
                });
                writeln!(output, "{event}")?;
            } else {
                output.write_all(&bytes)?;
            }
            output.flush()?;
            if let Some(path) = &self.cursor
                && next != self.offset
            {
                fs::create_dir_all(path.parent().context("missing cursor directory")?)?;
                write_json(path, &next)?;
            }
            self.offset = next;
        }
        ensure!(
            !options.follow || state.status != Status::Uploading,
            "upload incomplete, retry submit"
        );
        Ok(eof)
    }
}

pub(crate) fn read(session: &mut Session, home: &Path, options: Logs, json: bool) -> Result<()> {
    files::job_id(&options.id)?;
    ensure!(
        (1..=CHUNK).contains(&options.limit),
        "limit must be 1..={CHUNK}"
    );
    let mut readers = options
        .stream
        .streams()
        .iter()
        .map(|&stream| Reader::open(home, &options, stream))
        .collect::<Result<Vec<_>>>()?;
    let json = json || readers.len() > 1;
    let mut output = io::stdout().lock();
    loop {
        let mut caught_up = true;
        for reader in readers.iter_mut().filter(|r| !r.done) {
            caught_up &= reader.poll(session, &options, json, &mut output)?;
        }
        if readers.iter().all(|r| r.done) {
            return Ok(());
        }
        if caught_up {
            thread::sleep(Duration::from_millis(250));
        }
    }
}
