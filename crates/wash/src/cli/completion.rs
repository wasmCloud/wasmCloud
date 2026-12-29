//! CLI command for generating shell completions

use clap::Args;
use clap_complete::Shell;

/// The arguments of `wash completion`. The `wash` binary writes the script itself, since that
/// needs the full CLI.
#[derive(Debug, Clone, Args)]
pub struct CompletionCommand {
    /// The shell to generate completions for
    #[arg(value_enum)]
    shell: Shell,
}

impl CompletionCommand {
    pub fn shell(&self) -> Shell {
        self.shell
    }
}
