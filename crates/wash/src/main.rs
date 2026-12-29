#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]
#![cfg_attr(all(test, coverage_nightly), allow(unstable_features))]
// Increase the default recursion limit
#![recursion_limit = "256"]

use std::{
    io::{BufWriter, IsTerminal},
    path::PathBuf,
};

use anyhow::Context as _;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use clap_complete::generate;
use tracing::{Level, error, info, instrument, trace, warn};

use wash::cli::{
    CONFIG_DIR_NAME, CONFIG_FILE_NAME, CliCommand, CliContext, CommandOutput, OutputKind,
};

// Preserve additive allocator features when mimalloc takes precedence.
#[cfg(all(feature = "jemalloc", feature = "mimalloc", not(target_env = "msvc")))]
use tikv_jemallocator as _;

// Opt-in global allocator; see the `mimalloc` and `jemalloc` features in
// Cargo.toml. mimalloc wins when both are enabled, and jemalloc is skipped on
// MSVC, which it does not support.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(
    feature = "jemalloc",
    not(feature = "mimalloc"),
    not(target_env = "msvc")
))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

// `wash --version` names an opt-in allocator, since a `jemalloc` build on MSVC
// or one with both features silently gets another. Default builds are unchanged.
#[cfg(feature = "mimalloc")]
const LONG_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\nallocator: mimalloc");
#[cfg(all(
    feature = "jemalloc",
    not(feature = "mimalloc"),
    not(target_env = "msvc")
))]
const LONG_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\nallocator: jemalloc");
#[cfg(all(feature = "jemalloc", not(feature = "mimalloc"), target_env = "msvc"))]
const LONG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "\nallocator: system (jemalloc is unsupported on MSVC)"
);
#[cfg(not(any(feature = "mimalloc", feature = "jemalloc")))]
const LONG_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Parser)]
#[command(
    name = "wash",
    about,
    version,
    long_version = LONG_VERSION,
    arg_required_else_help = true,
    color = clap::ColorChoice::Auto
)]
struct Cli {
    /// Specify output format (text or json)
    #[arg(short = 'o', long = "output", default_value = "text", global = true)]
    pub(crate) output: OutputKind,

    /// Print help in markdown format (conflicts with --help and --output json)
    #[arg(long = "help-markdown", hide = true, global = true)]
    help_markdown: bool,

    /// Set the opentelemetry log level (trace, debug, info, warn, error)
    #[arg(short = 'l', long = "log-level", default_value_t = Level::INFO, global = true)]
    log_level: Level,

    /// Enable verbose output
    #[arg(long = "verbose", global = true)]
    verbose: bool,

    /// Run in non-interactive mode: skip terminal checks for host exec and accept the default answer for any confirmation prompts. Automatically enabled when stdin is not a TTY
    #[arg(long = "non-interactive", global = true)]
    non_interactive: bool,

    /// Path to user configuration file
    #[arg(long = "user-config", global = true)]
    user_config: Option<PathBuf>,

    /// Path to the project directory
    #[arg(short = 'C', default_value = find_project_root().into_os_string())]
    project_path: PathBuf,

    /// What to measure about guests: `off`, `duration`, or `fuel`.
    ///
    /// `duration` reports how many invocations there were, how many failed and
    /// how long they took, for two clock reads a call — the default, because it
    /// is what an operator needs first and costs the guest nothing. `fuel` adds
    /// an exact count of the operations a guest executed, at the price of a
    /// counter compiled into every block of its code.
    #[arg(long = "meters", global = true, default_value = "duration")]
    meters: wash_runtime::observability::MeterKind,

    /// Deprecated spelling of `--meters fuel`.
    #[arg(
        long = "enable-meters",
        global = true,
        hide = true,
        conflicts_with = "meters"
    )]
    enable_meters: bool,

    #[command(subcommand)]
    command: Option<WashCliCommand>,
}

impl Cli {
    /// The meter to run, honoring the deprecated `--enable-meters`, which turned
    /// on the fuel counter.
    fn meters(&self) -> wash_runtime::observability::MeterKind {
        if self.enable_meters {
            wash_runtime::observability::MeterKind::Fuel
        } else {
            self.meters
        }
    }
}

/// The main CLI commands for wash
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Subcommand)]
enum WashCliCommand {
    /// Build a Wasm component
    Build(wash::cli::component_build::ComponentBuildCommand),
    /// Generate shell completions
    Completion(wash::cli::completion::CompletionCommand),
    /// View configuration for wash
    Config(wash::cli::config::ConfigArgs),
    /// Start a development server for a Wasm component
    Dev(wash::cli::dev::DevCommand),
    /// Inspect a Wasm component's embedded WIT
    Inspect(wash::cli::inspect::InspectCommand),
    /// Act as a Host
    Host(wash::cli::host::HostCommand),
    /// Create a new project from a template or git repository
    New(wash::cli::new::NewCommand),
    /// Push or pull Wasm components to/from an OCI registry
    #[command(alias = "docker")]
    Oci(wash::cli::oci::OciArgs),
    /// Update wash to the latest version
    #[command(alias = "upgrade")]
    Update(wash::cli::update::UpdateCommand),
    /// Manage WIT dependencies
    Wit(wash::cli::wit::WitArgs),
}

impl CliCommand for WashCliCommand {
    /// Handle the wash command
    #[instrument(level = "debug", skip_all, name = "wash")]
    async fn handle(&self, ctx: &CliContext) -> anyhow::Result<CommandOutput> {
        match self {
            WashCliCommand::Build(cmd) => cmd.handle(ctx).await,
            WashCliCommand::Completion(cmd) => completions(cmd),
            WashCliCommand::Config(cmd) => cmd.handle(ctx).await,
            WashCliCommand::Dev(cmd) => cmd.handle(ctx).await,
            WashCliCommand::Inspect(cmd) => cmd.handle(ctx).await,
            WashCliCommand::Host(cmd) => cmd.handle(ctx).await,
            WashCliCommand::New(cmd) => cmd.handle(ctx).await,
            WashCliCommand::Oci(cmd) => cmd.handle(ctx).await,
            WashCliCommand::Update(cmd) => cmd.handle(ctx).await,
            WashCliCommand::Wit(cmd) => cmd.handle(ctx).await,
        }
    }
}

/// Generate the completion script for the requested shell. This lives here rather than with the
/// command because it needs the full CLI.
fn completions(cmd: &wash::cli::completion::CompletionCommand) -> anyhow::Result<CommandOutput> {
    let mut wash_cmd = Cli::command();
    let cli_name = wash_cmd.get_name().to_owned();
    // `generate` panics when a write fails, so give it a buffer rather than stdout.
    let mut script = Vec::new();
    generate(cmd.shell(), &mut wash_cmd, cli_name, &mut script);
    let script = String::from_utf8(script).context("completion script is not UTF-8")?;
    Ok(CommandOutput::ok(script, None))
}

/// The stack wash's top-level future runs on. Linux (by default, through
/// `ulimit -s`) and macOS give the main thread 8 MiB, but Windows gives it only
/// 1 MiB, which a debug build of wash can overrun. So wash runs on a thread of
/// its own with the stack the other platforms usually give. Tasks spawned onto
/// the runtime, and `spawn_blocking` closures, still run on tokio's own
/// threads with tokio's default stack.
const MAIN_STACK_SIZE: usize = 8 * 1024 * 1024;

fn main() {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("failed to start the async runtime: {e}");
            std::process::exit(1);
        }
    };
    let wash = std::thread::Builder::new()
        .name("main".to_string())
        .stack_size(MAIN_STACK_SIZE)
        .spawn(move || runtime.block_on(run()));
    match wash.map(std::thread::JoinHandle::join) {
        Ok(Ok(())) => {}
        // The panic has already been reported; keep its exit status.
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(e) => {
            eprintln!("failed to start wash: {e}");
            std::process::exit(1);
        }
    }
}

async fn run() {
    let global_parser = Cli::command_for_update()
        .arg_required_else_help(false)
        .subcommand_required(false)
        .disable_help_flag(true)
        .disable_help_subcommand(true)
        .ignore_errors(true)
        .get_matches();
    // Use unwrap_or to provide defaults when the first parse fails.
    // This can happen when a nested subcommand is missing (e.g., `wash config`
    // without a subcommand like `init`). By falling through with defaults,
    // the second parse below can show proper help via arg_required_else_help.
    let global_args = Cli::from_arg_matches(&global_parser).unwrap_or(Cli {
        output: OutputKind::Text,
        help_markdown: false,
        log_level: Level::INFO,
        verbose: false,
        non_interactive: false,
        user_config: None,
        project_path: find_project_root(),
        meters: wash_runtime::observability::MeterKind::Off,
        enable_meters: false,
        command: None,
    });

    // Check for --non-interactive flag before parsing (to avoid requiring plugin commands to be registered)
    let non_interactive_flag = global_args.non_interactive;

    // Auto-detect non-interactive mode if stdin is not a TTY or flag is set
    let non_interactive = non_interactive_flag || !std::io::stdin().is_terminal();

    let (mut stdout, mut stderr) = (Box::new(std::io::stdout()), Box::new(std::io::stderr()));

    // For `wash dev`, export `dev.environment` from the project config into the
    // wash process before observability initializes. The tracing subscriber reads
    // `RUST_LOG` and the OTel exporter checks for `OTEL_*` once during
    // `initialize_observability`. Neither honors changes made later, so values
    // set inside `DevCommand::handle()` arrive too late.
    if matches!(global_args.command, Some(WashCliCommand::Dev(_))) {
        wash::config::apply_dev_environment(
            global_args.user_config.as_deref(),
            &global_args.project_path,
        );
    }

    // Initialize observability as early as possible, with the specified log level
    let observability_shutdown = wash_runtime::observability::initialize_observability(
        global_args.log_level,
        !non_interactive,
        global_args.verbose,
    )
    .unwrap_or_else(|e| {
        exit_with_output(
            &mut stderr,
            CommandOutput::error(format!("failed to initialize observability: {e:?}"), None)
                .with_output_kind(global_args.output),
        );
    });

    if global_args.enable_meters {
        warn!("`--enable-meters` is deprecated, use `--meters fuel` instead");
    }

    // Check if project path exists
    if !global_args.project_path.exists() {
        exit_with_output(
            &mut stderr,
            CommandOutput::error(
                format!("{:?} does not exist", global_args.project_path),
                None,
            )
            .with_output_kind(global_args.output),
        );
    }

    let project_absolute_path = match std::fs::canonicalize(&global_args.project_path) {
        Ok(path) => path,
        Err(e) => {
            exit_with_output(
                &mut stderr,
                CommandOutput::error(
                    format!(
                        "failed to canonicalize project path {:?}: {}",
                        global_args.project_path, e
                    ),
                    None,
                )
                .with_output_kind(global_args.output),
            );
        }
    };

    // ************* WARNING *************
    // From now on relative paths will be relative to the project path
    // ***********************************

    let wash_cmd = Cli::command();
    // Create global context with output kind and directory paths
    let mut ctx_builder = CliContext::builder()
        .non_interactive(non_interactive)
        .project_dir(project_absolute_path)
        .meters(global_args.meters());

    // Load custom config if provided, otherwise will default to XDG config path
    if let Some(config_path) = global_args.user_config {
        if !config_path.exists() {
            exit_with_output(
                &mut stderr,
                CommandOutput::error(format!("{config_path:?} does not exist"), None)
                    .with_output_kind(global_args.output),
            );
        }

        ctx_builder = ctx_builder.config(config_path)
    }

    let ctx = match ctx_builder.build().await {
        Ok(ctx) => ctx,
        Err(e) => {
            error!(error = ?e, "failed to infer global context");
            // In the rare case that this fails, we'll parse and initialize the CLI here to output properly.
            exit_with_output(
                &mut stdout,
                CommandOutput::error(format!("{e:?}"), None).with_output_kind(global_args.output),
            );
        }
    };
    trace!(ctx = ?ctx, "inferred global context");

    let help_cmd = wash_cmd.clone();
    let matches = wash_cmd.get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    // Only the subcommand name: the parsed arguments carry credentials
    // (`--postgres-url`, NATS URLs, `oci --password`).
    trace!(command = matches.subcommand_name(), "parsed CLI");

    // Implements clap_markdown for markdown generation of command line documentation. Most straightforward way to invoke is probably `wash app get --help-markdown > help.md`
    if cli.help_markdown {
        let help_output = clap_markdown::help_markdown_command(&help_cmd);
        println!("{help_output}");
        wash_runtime::observability::flush();
        std::process::exit(0);
    }

    // Use a buffered writer to prevent broken pipe errors
    let mut stdout_buf = BufWriter::new(stdout);

    // Recommend a new version of wash if available
    // Don't show the update message if the user is updating
    if !non_interactive && !matches!(cli.command, Some(WashCliCommand::Update(_))) {
        match ctx.check_new_version().await {
            Ok(version) => info!(
                new_version = %version,
                "a new version of wash is available! Update to the latest version with `wash update`"
            ),
            Err(e) => trace!(error = ?e, "version check"),
        }
    }

    let command_output = if let Some(command) = cli.command {
        run_command(ctx, command).await
    } else {
        Ok(CommandOutput::error(
            "No command provided. Use `wash --help` to see available commands.",
            None,
        ))
    };

    observability_shutdown();

    exit_with_output(
        &mut stdout_buf,
        command_output
            .unwrap_or_else(|e| {
                // NOTE: This format!() invocation specifically outputs the anyhow backtrace, which is why
                // it's used over a `.to_string()` call.
                CommandOutput::error(format!("{e:?}"), None).with_output_kind(global_args.output)
            })
            .with_output_kind(global_args.output),
    )
}

/// Helper function to execute a command that impl's [`CliCommand`], returning the output
async fn run_command<C>(ctx: CliContext, command: C) -> anyhow::Result<CommandOutput>
where
    C: CliCommand,
{
    command.handle(&ctx).await
}

/// Helper function to ensure that we're exiting the program consistently and with the correct output format.
#[allow(clippy::expect_used)] // Panicking on stdout failure during exit is acceptable
fn exit_with_output(stdout: &mut impl std::io::Write, output: CommandOutput) -> ! {
    // Every early exit above reaches the process's end through here, after
    // `initialize_observability`; without this they drop what the exporters
    // still hold. Idempotent, so the success path's own call stands.
    wash_runtime::observability::flush();
    let (message, success) = output.render();
    write_message(stdout, &message).expect("failed to write output");
    if success {
        std::process::exit(0);
    } else {
        std::process::exit(1);
    }
}

/// Write a line and flush it. A reader that closed the pipe early, as `head` does, has all it
/// wants, so that is not an error.
fn write_message(out: &mut impl std::io::Write, message: &str) -> std::io::Result<()> {
    match writeln!(out, "{message}").and_then(|()| out.flush()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

fn find_project_root() -> PathBuf {
    let fallback = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut current_dir = match fallback.canonicalize() {
        Ok(dir) => dir,
        Err(_) => return fallback,
    };

    loop {
        // Look for .wash/config.yaml (project config), not just .wash/ directory
        let project_config = current_dir.join(CONFIG_DIR_NAME).join(CONFIG_FILE_NAME);
        if project_config.exists() {
            return current_dir;
        }

        if let Some(parent) = current_dir.parent() {
            current_dir = parent.to_path_buf();
        } else {
            break;
        }
    }

    fallback
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use clap::{ValueEnum as _, error::ErrorKind};
    use clap_complete::Shell;
    use std::collections::HashSet;
    use wash_runtime::observability::MeterKind;

    #[test]
    fn enable_meters_selects_fuel() {
        let cli = Cli::try_parse_from(["wash", "--enable-meters", "inspect", "component.wasm"])
            .expect("--enable-meters should parse");
        assert_eq!(cli.meters(), MeterKind::Fuel);
    }

    #[test]
    fn meters_flag_stands_alone() {
        let cli = Cli::try_parse_from(["wash", "--meters", "off", "inspect", "component.wasm"])
            .expect("--meters should parse");
        assert_eq!(cli.meters(), MeterKind::Off);

        // Rate, errors and duration without being asked: they cost the guest
        // two clock reads, and a host nobody can see is worse than one that is
        // marginally slower.
        let cli = Cli::try_parse_from(["wash", "inspect", "component.wasm"])
            .expect("no meter flag should parse");
        assert_eq!(cli.meters(), MeterKind::Duration);
    }

    #[test]
    fn both_meter_flags_conflict() {
        let error = Cli::try_parse_from([
            "wash",
            "--enable-meters",
            "--meters",
            "off",
            "inspect",
            "component.wasm",
        ])
        .expect_err("the deprecated flag and its replacement should conflict");
        assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{error}");
    }

    #[test]
    fn every_shell_gets_its_own_completion_script() {
        let shells = [
            ("bash", "complete -F _wash"),
            ("elvish", "set edit:completion:arg-completer[wash]"),
            ("fish", "complete -c wash"),
            ("powershell", "Register-ArgumentCompleter"),
            ("zsh", "#compdef wash"),
        ];
        assert_eq!(Shell::value_variants().len(), shells.len());

        for (name, marker) in shells {
            let cli = Cli::try_parse_from(["wash", "completion", name])
                .unwrap_or_else(|error| panic!("{name} should parse: {error}"));
            let Some(WashCliCommand::Completion(command)) = cli.command else {
                panic!("{name} did not parse as the completion command");
            };
            let output = completions(&command).expect("the script should generate");
            let script = output.text();
            assert!(script.contains(marker), "{name}: no `{marker}`");
            // Whole words, since `with` contains `wit`. Not `host`, which the
            // help for `--non-interactive` also says.
            let words: HashSet<_> = script.split(|c: char| !c.is_alphanumeric()).collect();
            for subcommand in ["wit", "inspect"] {
                assert!(words.contains(subcommand), "{name}: no `{subcommand}`");
            }

            // The JSON form is one document that carries the same script.
            let (json, _) = output.clone().with_output_kind(OutputKind::Json).render();
            let json: serde_json::Value = serde_json::from_str(&json).expect("one JSON document");
            assert_eq!(json["message"], script, "{name}");
        }
    }

    #[test]
    fn only_a_closed_pipe_is_a_normal_end_of_output() {
        struct Fails(std::io::ErrorKind);
        impl std::io::Write for Fails {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(self.0.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        // Buffered as stdout is, so a short message fails on the flush and a long one on the write.
        for message in ["short".to_string(), "long".repeat(10_000)] {
            let mut closed = BufWriter::new(Fails(std::io::ErrorKind::BrokenPipe));
            write_message(&mut closed, &message).expect("a closed pipe is not an error");

            let mut full = BufWriter::new(Fails(std::io::ErrorKind::StorageFull));
            let error = write_message(&mut full, &message).expect_err("a full disk is an error");
            assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
        }
    }
}
