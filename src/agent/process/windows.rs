//! Keep an independently named Windows Job Object for each calculation.
//! A crash must not cancel an unexpired job. A replacement Agent can reopen
//! this object while it still has members, without trusting a reusable PID.
use super::*;
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};
use std::io;
use std::os::windows::{
    io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle},
    process::CommandExt,
};
use std::process::Child;
use std::ptr::{null, null_mut};
use std::time::Instant;
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, GetLastError},
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            JobObjectBasicAccountingInformation, OpenJobObjectW, QueryInformationJobObject,
            TerminateJobObject,
        },
        SystemServices::{JOB_OBJECT_QUERY, JOB_OBJECT_TERMINATE},
        Threading::CREATE_SUSPENDED,
    },
};

struct Group(OwnedHandle);
pub(super) struct Tree {
    child: Child,
    group: Group,
}

fn name(job: &Job, token: &[u8; 32]) -> Vec<u16> {
    let id = Sha256::new()
        .chain_update(job.0.as_os_str().as_encoded_bytes())
        .chain_update(token)
        .finalize();
    format!("Global\\RunRelay-{id:x}\0")
        .encode_utf16()
        .collect()
}

impl Group {
    fn empty(&self) -> io::Result<bool> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the handle is owned and the buffer matches the requested information class.
        let ok = unsafe {
            QueryInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info.ActiveProcesses == 0)
    }

    fn stop(&self) -> io::Result<()> {
        if self.empty()? {
            return Ok(());
        }
        // SAFETY: this handle refers only to the current request's process group.
        if unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let start = Instant::now();
        while !self.empty()? {
            if start.elapsed() > Duration::from_secs(3) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "waiting for job processes to exit",
                ));
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }
}

impl Tree {
    pub(super) fn spawn(job: &Job, mut command: Command) -> Result<Self> {
        let mut token = [0; 32];
        SystemRandom::new()
            .fill(&mut token)
            .map_err(|_| anyhow::anyhow!("could not create process group identity"))?;
        let name = name(job, &token);
        // SAFETY: the NUL-terminated name outlives the call. Do not inherit the handle.
        let raw = unsafe { CreateJobObjectW(null(), name.as_ptr()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: CreateJobObjectW transferred one non-null handle to this owner.
        let group = Group(unsafe { OwnedHandle::from_raw_handle(raw) });
        ensure!(
            unsafe { GetLastError() } != ERROR_ALREADY_EXISTS,
            "process group already exists"
        );
        write_json(&job.0.join("process.json"), &token)?;

        // Windows removes the name when the last handle closes, even if members
        // remain. Give the entry a query-only reference so the name survives a
        // controller crash. Serialize this small inheritance window across jobs.
        static SPAWN: Mutex<()> = Mutex::new(());
        let mut child = {
            let _guard = SPAWN.lock().unwrap();
            // SAFETY: name is NUL terminated and identifies our new object.
            let reference = unsafe { OpenJobObjectW(JOB_OBJECT_QUERY, 1, name.as_ptr()) };
            if reference.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            // SAFETY: the new inheritable handle is owned until spawn returns.
            let _reference = unsafe { OwnedHandle::from_raw_handle(reference) };
            command.creation_flags(CREATE_SUSPENDED).spawn()?
        };
        // SAFETY: both handles remain owned until assignment completes.
        let assigned =
            unsafe { AssignProcessToJobObject(group.0.as_raw_handle(), child.as_raw_handle()) };
        let result = if assigned == 0 {
            Err(io::Error::last_os_error())
        } else {
            process_wrap::std::resume_process(child.as_handle())
        };
        if let Err(err) = result {
            let _ = child.kill();
            child.wait()?;
            return Err(err.into());
        }
        Ok(Self { child, group })
    }

    pub(super) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(exit) = self.child.try_wait()?
            && self.group.empty()?
        {
            return Ok(Some(exit));
        }
        Ok(None)
    }

    pub(super) fn kill(&mut self) -> io::Result<()> {
        self.group.stop()?;
        self.child.wait()?;
        Ok(())
    }
}

pub(in crate::agent) fn stop_recovered(job: &Job) -> Result<()> {
    let path = job.0.join("process.json");
    if !path.try_exists()? {
        return Ok(());
    }
    let name = name(job, &read_json(&path)?);
    // SAFETY: the name is local to this request and NUL terminated.
    let raw = unsafe { OpenJobObjectW(JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE, 0, name.as_ptr()) };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            return Ok(());
        }
        return Err(error.into());
    }
    // SAFETY: a successful OpenJobObjectW returns one owned handle.
    Group(unsafe { OwnedHandle::from_raw_handle(raw) }).stop()?;
    Ok(())
}
