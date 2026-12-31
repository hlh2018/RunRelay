mod agent;
mod cache;
mod client;
mod files;
mod logs;
mod package;
mod protocol;
mod results;
mod scheduler;
#[cfg(windows)]
mod service;
mod transport;
mod update;

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::json;
use std::env::consts::{ARCH, OS};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "runrelay", version, about = "RunRelay command-line client")]
struct Client {
    /// Client identity, packages, cursors and results
    #[arg(
        long,
        global = true,
        env = "RUNRELAY_HOME",
        default_value = ".runrelay/client"
    )]
    home: PathBuf,
    /// Agent address (host:port)
    #[arg(
        long,
        global = true,
        env = "RUNRELAY_SERVER",
        default_value = "127.0.0.1:7643"
    )]
    server: String,
    /// Additional reconnect attempts per command after transient network errors (0-10)
    #[arg(long, global = true, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=10))]
    retries: u8,
    /// Emit machine-readable JSON (one object per log chunk)
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    action: ClientCommand,
}

#[derive(Subcommand)]
enum ClientCommand {
    /// Query the paired agent, configure retention and manage signed releases
    #[command(subcommand)]
    Agent(update::Action),
    /// Show version and local platform
    Info,
    /// Generate a client identity, keeping the private key local
    Init,
    /// Build a local package without contacting the agent
    Build(package::Build),
    /// Build, upload and start a job asynchronously
    Run(package::Build),
    /// Deploy or resume an existing local package
    Submit { id: String },
    /// Read the current job state
    Status { id: String },
    /// Inspect the remote package, state, unread log sizes and result manifest
    Inspect { id: String },
    /// Wait for completion (exit 3 if the job did not succeed)
    Wait { id: String },
    /// Read one log chunk or follow it until the job ends
    Logs(logs::Logs),
    /// Resume downloading a completed job's output files
    Fetch {
        id: String,
        /// Destination directory (default: client home/results/ID)
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Parser)]
#[command(name = "runrelay-agent", version, about = "RunRelay compute agent")]
struct Agent {
    /// Agent identity and job directory
    #[arg(
        long,
        global = true,
        env = "RUNRELAY_AGENT_HOME",
        default_value = ".runrelay/agent"
    )]
    home: PathBuf,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    action: AgentCommand,
}

#[derive(Subcommand)]
enum AgentCommand {
    /// Show version and local platform
    Info,
    /// Generate an agent identity, keeping the private key local
    Init,
    /// Serve paired clients over mutual TLS
    Serve {
        #[arg(long, default_value = "127.0.0.1:7643")]
        listen: String,
    },
    /// Manage the optional signed release worker (Windows)
    #[cfg(windows)]
    #[command(subcommand)]
    Updater(update::worker::Action),
    /// Manage the native RunRelayAgent Windows service
    #[cfg(windows)]
    #[command(subcommand)]
    Service(service::Action),
}

fn info(name: &str, json: bool) {
    let version = env!("CARGO_PKG_VERSION");
    if json {
        println!(
            "{}",
            json!({"name":name, "version":version, "os":OS, "arch":ARCH})
        );
    } else {
        println!("{name} {version}\nos={OS}\narch={ARCH}");
    }
}

fn print_item(item: &impl Serialize, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(item)?);
    } else {
        println!("{}", serde_json::to_string_pretty(item)?);
    }
    Ok(())
}

fn entry<T: Parser>(run: impl FnOnce(T) -> Result<ExitCode>) -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    let json = args
        .iter()
        .take_while(|s| *s != "--")
        .any(|s| s == "--json");
    let parsed = if args.len() == 1 {
        T::try_parse_from([args[0].clone(), "--help".into()])
    } else {
        T::try_parse_from(args)
    };
    let report = |message: String| {
        if json {
            eprintln!("{}", json!({"error":message}));
        } else {
            eprintln!("{message}");
        }
    };
    match parsed {
        Err(err) if err.use_stderr() => {
            report(err.to_string());
            ExitCode::from(2)
        }
        Err(help) => {
            let _ = help.print();
            ExitCode::SUCCESS
        }
        Ok(command) => run(command).unwrap_or_else(|err| {
            report(format!("{err:#}"));
            ExitCode::FAILURE
        }),
    }
}

#[derive(Parser)]
#[command(
    name = "runrelay-bootstrap",
    version,
    about = "Fixed launcher for RunRelayUpdater on Windows"
)]
struct Bootstrap {
    #[cfg(windows)]
    #[arg(long, global = true, env = "RUNRELAY_AGENT_HOME")]
    home: Option<PathBuf>,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    action: BootstrapCommand,
}

#[derive(Subcommand)]
enum BootstrapCommand {
    /// Show version and local platform
    Info,
    /// Check installed program files and protected state without executing the updater
    #[cfg(windows)]
    Check,
    /// Register the RunRelayUpdater service (administrator, fresh installation only)
    #[cfg(windows)]
    Install,
    #[cfg(windows)]
    #[command(hide = true)]
    Run,
}

pub fn bootstrap_main() -> ExitCode {
    entry(|cli: Bootstrap| {
        match cli.action {
            BootstrapCommand::Info => info("runrelay-bootstrap", cli.json),
            #[cfg(windows)]
            action => {
                let home = cli
                    .home
                    .ok_or_else(|| anyhow::anyhow!("specify the server directory with --home"))?;
                update::bootstrap::execute(action, &home, cli.json)?;
            }
        }
        Ok(ExitCode::SUCCESS)
    })
}

pub fn client_main() -> ExitCode {
    entry(|cli: Client| {
        let session = || transport::Session::new(&cli.home, &cli.server, cli.retries);
        match cli.action {
            ClientCommand::Info => info("runrelay", cli.json),
            ClientCommand::Agent(action) => print_item(
                &update::execute(action, &cli.home, &cli.server, cli.retries)?,
                cli.json,
            )?,
            ClientCommand::Init => print_item(&transport::init(&cli.home, "client")?, cli.json)?,
            ClientCommand::Build(options) => {
                print_item(&package::build(&cli.home, options)?, cli.json)?
            }
            ClientCommand::Run(options) => {
                let manifest = package::build(&cli.home, options)?;
                print_item(
                    &client::submit(&cli.home, &cli.server, cli.retries, manifest.id)?,
                    cli.json,
                )?;
            }
            ClientCommand::Submit { id } => {
                print_item(
                    &client::submit(&cli.home, &cli.server, cli.retries, id)?,
                    cli.json,
                )?;
            }
            ClientCommand::Status { id } => {
                print_item(&client::status(&mut session()?, id, false)?, cli.json)?;
            }
            ClientCommand::Inspect { id } => {
                files::job_id(&id)?;
                print_item(&client::inspect(&mut session()?, &cli.home, &id)?, cli.json)?;
            }
            ClientCommand::Wait { id } => {
                let state = client::status(&mut session()?, id, true)?;
                print_item(&state, cli.json)?;
                if state.status != protocol::Status::Succeeded {
                    return Ok(ExitCode::from(3));
                }
            }
            ClientCommand::Logs(options) => {
                logs::read(&mut session()?, &cli.home, options, cli.json)?;
            }
            ClientCommand::Fetch { id, out } => {
                files::job_id(&id)?;
                let out = out.unwrap_or_else(|| cli.home.join("results").join(&id));
                print_item(&results::fetch(&mut session()?, &id, &out)?, cli.json)?;
            }
        }
        Ok(ExitCode::SUCCESS)
    })
}

pub fn agent_main() -> ExitCode {
    entry(|cli: Agent| {
        match cli.action {
            AgentCommand::Info => info("runrelay-agent", cli.json),
            AgentCommand::Init => print_item(&transport::init(&cli.home, "server")?, cli.json)?,
            AgentCommand::Serve { listen } => {
                agent::serve(&cli.home, &listen, &agent::Console { json: cli.json })?
            }
            #[cfg(windows)]
            AgentCommand::Updater(action) => update::worker::execute(action, &cli.home, cli.json)?,
            #[cfg(windows)]
            AgentCommand::Service(action) => service::execute(action, &cli.home, cli.json)?,
        }
        Ok(ExitCode::SUCCESS)
    })
}
