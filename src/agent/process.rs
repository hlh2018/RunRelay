//! Each request owns its process tree. Never terminate a process by image name.
use super::*;
#[cfg(not(windows))]
use process_wrap::std::CommandWrap;
use std::process::ExitStatus;
use std::thread;

#[cfg(windows)]
pub(super) mod windows;

/// None means the deadline passed before launch or the owned tree was stopped.
/// Never hand the directory to retention until the OS confirms exit.
pub(super) fn run(
    job: &Job,
    command: Command,
    scheduler: &Scheduler,
    created: u64,
) -> Result<Option<ExitStatus>> {
    let mut child = {
        let policy = scheduler.policy.read().unwrap();
        if policy.expired(created, now()) {
            return Ok(None);
        }
        #[cfg(windows)]
        {
            windows::Tree::spawn(job, command)?
        }
        #[cfg(not(windows))]
        {
            let _ = job;
            let mut command = CommandWrap::from(command);
            #[cfg(unix)]
            command.wrap(process_wrap::std::ProcessGroup::leader());
            command.spawn()?
        }
    };

    let mut stopping = false;
    loop {
        match child.try_wait() {
            Ok(Some(exit)) => return Ok((!stopping).then_some(exit)),
            Ok(None) => {}
            Err(err) => eprintln!("could not confirm process exit: {err}"),
        }
        if stopping || scheduler.policy.read().unwrap().expired(created, now()) {
            stopping = true;
            // Terminate the group and wait for exit. On an
            // error retain ownership and retry, never delete a live directory.
            match child.kill() {
                Ok(()) => return Ok(None),
                Err(err) => eprintln!("could not confirm expired job shutdown: {err}"),
            }
            thread::sleep(Duration::from_secs(2));
        } else {
            thread::sleep(Duration::from_millis(100));
        }
    }
}
