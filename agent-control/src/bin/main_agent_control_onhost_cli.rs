use std::process::ExitCode;

use clap::{CommandFactory, Parser, error::ErrorKind};
use newrelic_agent_control::cli::common::agent_type_validation;
#[cfg(windows)]
use newrelic_agent_control::cli::on_host::{data_dir_trust, repair_permissions};
use newrelic_agent_control::cli::{common::logs, on_host::config_gen};
use newrelic_agent_control::cli::on_host::data_dir_trust;
use newrelic_agent_control::cli::{
    common::logs,
    on_host::{check_connectivity, config_gen},
};
use tracing::{Level, error};

#[derive(Debug, clap::Parser)]
#[command()]
struct Cli {
    #[command(subcommand)]
    command: Commands,
    /// Log level for the cli command
    #[arg(long, global = true, default_value = "info")]
    cli_log_level: Level,
}

/// Commands supported by the cli
#[allow(clippy::large_enum_variant)]
#[derive(Debug, clap::Subcommand)]
enum Commands {
    /// Generate Agent Control configuration according to the provided configuration data.
    /// It generates the AC config, and it creates the system identity
    GenerateConfig(config_gen::Args),
    /// Fails if the Agent Control data directory is controlled by users other than Administrators
    /// or SYSTEM, as installing over it would let them run code as SYSTEM. Nothing is modified.
    #[cfg(windows)]
    VerifyDataDir(data_dir_trust::Args),
    /// Repairs permissions that Agent Control 1.18.0 to 1.20.0 left unusable under its managed
    /// directories. Stop the Agent Control service before running it.
    #[cfg(windows)]
    RepairPermissions(repair_permissions::Args),
    /// Checks that the New Relic endpoints needed by Agent Control are reachable, through the proxy
    /// when there is one, and reports why when they are not.
    CheckConnectivity(check_connectivity::Args),
    /// Operations on agent type definitions.
    #[command(subcommand)]
    AgentType(AgentTypeCommand),
}

/// Commands to operate on agent type definitions.
#[derive(Debug, clap::Subcommand)]
enum AgentTypeCommand {
    /// Validates an agent type definition file (schema and semantic checks).
    Validate(agent_type_validation::Args),
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let tracer = logs::init(cli.cli_log_level);
    if let Err(err) = tracer {
        eprintln!("Failed to initialize tracing: {err}");
        return err.into();
    }

    let result = match cli.command {
        Commands::GenerateConfig(args) => match args.validate() {
            Ok(params) => config_gen::generate(params),
            Err(err) => {
                let mut cmd = Cli::command();
                cmd.error(ErrorKind::ArgumentConflict, err.to_string())
                    .exit()
            }
        },
        #[cfg(windows)]
        Commands::VerifyDataDir(args) => data_dir_trust::verify(args),
        #[cfg(windows)]
        Commands::RepairPermissions(args) => repair_permissions::repair(args),
        Commands::CheckConnectivity(args) => check_connectivity::check(args),
        Commands::AgentType(AgentTypeCommand::Validate(args)) => {
            agent_type_validation::validate(args)
        }
    };

    if let Err(err) = result {
        error!("Command failed: {err}");
        return err.into();
    }

    ExitCode::SUCCESS
}
