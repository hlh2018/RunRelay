use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::{env, thread, time::Duration};

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().collect();
    let count: u32 = args[1].parse().unwrap();
    let millis: u64 = args[2].parse().unwrap();
    let exit_code = args[3].parse().unwrap();
    OpenOptions::new()
        .create(true)
        .append(true)
        .open("starts")?
        .write_all(b"1")?;
    for i in 1..=count {
        println!("line {i}");
        io::stdout().flush()?;
        if i % 5 == 0 {
            eprintln!("error {}", i / 5);
            io::stderr().flush()?;
        }
        thread::sleep(Duration::from_millis(millis));
    }
    fs::write("outputs/diagnostic.txt", b"complete")?;
    io::stdout().write_all("中文尾部".as_bytes())?;
    io::stdout().flush()?;
    io::stderr().write_all(&[0xff, 0, 1])?;
    io::stderr().flush()?;
    std::process::exit(exit_code)
}
