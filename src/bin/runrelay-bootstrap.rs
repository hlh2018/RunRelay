fn main() -> std::process::ExitCode {
    std::hint::black_box(concat!(
        "RUNRELAY_BOOTSTRAP_RELEASE:",
        env!("CARGO_PKG_VERSION"),
        "\0"
    ));
    runrelay::bootstrap_main()
}
