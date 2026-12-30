use std::io::{self, Write};
use std::path::PathBuf;
use std::{env, fs, thread, time::Duration};

fn main() -> io::Result<()> {
    let input = PathBuf::from(env::var_os("runrelay_input_dir").unwrap());
    let output = PathBuf::from(env::var_os("runrelay_output_dir").unwrap());
    let data = fs::read(input.join("sample.txt"))?;
    println!("started");
    io::stdout().flush()?;
    eprintln!("{} bytes", data.len());
    thread::sleep(Duration::from_secs(2));
    fs::create_dir_all(output.join("report"))?;
    fs::write(output.join("report/copy.txt"), data)?;
    println!("finished {}", env::args().nth(1).unwrap_or_default());
    Ok(())
}
