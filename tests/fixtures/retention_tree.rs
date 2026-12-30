//! A bounded computation with an independently writing child.
use std::{env, fs, process::Command, thread, time::Duration};

fn main() {
    let mut args = env::args_os().skip(1);
    let marker = args.next().unwrap();
    if args.next().is_some() {
        let mut heartbeat = fs::File::create(marker).unwrap();
        for _ in 0..200 {
            use std::io::Write;
            if std::path::Path::new("finish").exists() {
                break;
            }
            heartbeat.write_all(b"x").unwrap();
            thread::sleep(Duration::from_millis(100));
        }
    } else {
        let mut child = Command::new(env::current_exe().unwrap())
            .arg(marker)
            .arg("child")
            .spawn()
            .unwrap();
        let _ = child.wait().unwrap();
    }
}
