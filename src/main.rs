use std::process::ExitCode;

fn main() -> ExitCode {
    runrelay::run(env!("CARGO_BIN_NAME"), "RunRelay command-line client")
}
