use std::env;
use std::process::ExitCode;

/// Handle the local, read-only commands supported by both programs.
pub fn run(name: &str, description: &str) -> ExitCode {
    let version = env!("CARGO_PKG_VERSION");
    let mut args = env::args_os().skip(1);
    let command = args.next().unwrap_or_else(|| "--help".into());

    match (command.to_str(), args.next()) {
        (Some("-h" | "--help"), None) => {
            println!("{description}\n\nUsage: {name} [info | --version | --help]");
            println!("  info       Show the version and local platform");
            println!("  --version  Print the version and exit");
            println!("  --help     Show this help");
        }
        (Some("-V" | "--version"), None) => println!("{name} {version}"),
        (Some("info"), None) => {
            println!("{name} {version}");
            println!("os={}", env::consts::OS);
            println!("arch={}", env::consts::ARCH);
        }
        _ => {
            eprintln!("Invalid arguments. Try '{name} --help'.");
            return ExitCode::from(2);
        }
    }

    ExitCode::SUCCESS
}
