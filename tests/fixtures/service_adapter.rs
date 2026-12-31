//! A test service accepts a ticket immediately. The harness publishes its response later.
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use std::{env, fs, thread};

fn main() -> io::Result<()> {
    let mode = env::args().nth(1).unwrap();
    let case = fs::read_to_string("inputs/case.txt")?;
    let ticket = format!("{}:{case}", env!("TEST_RELEASE"));
    // Record the OS-reported process image, independently of argv[0] or the manifest.
    fs::write(
        "image.txt",
        env::current_exe()?.to_string_lossy().as_bytes(),
    )?;
    fs::write("ticket.txt", &ticket)?;
    println!("accepted {ticket}");
    io::stdout().flush()?;
    if mode == "receipt" {
        return Ok(());
    }
    let started = Instant::now();
    let mut reported = false;
    loop {
        if !reported && Path::new("progress.txt").exists() {
            eprintln!("{}", fs::read_to_string("progress.txt")?);
            io::stderr().flush()?;
            reported = true;
        }
        if Path::new("response.txt").exists() {
            let result = fs::read_to_string("response.txt")?;
            fs::write("outputs/result.txt", format!("{ticket}:{result}"))?;
            println!("completed {ticket}");
            return Ok(());
        }
        if started.elapsed() > Duration::from_secs(20) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no service reply"));
        }
        thread::sleep(Duration::from_millis(20));
    }
}
