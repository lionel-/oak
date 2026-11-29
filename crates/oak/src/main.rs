use std::path::PathBuf;

use clap::Parser;
use clap::Subcommand;

mod find_r;
mod language_server;
mod logging;

#[derive(Parser)]
#[command(name = "oak", version, about = "A language server for R")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the Language Server Protocol over stdin and stdout.
    LanguageServer {
        /// Absolute path of the R executable to use instead of searching
        /// R_HOME, the Windows registry, PATH and standard install locations.
        #[arg(long, value_name = "PATH", conflicts_with = "without_r")]
        r_executable: Option<PathBuf>,

        /// Serve without starting R. Navigation, completions and other
        /// features that read your project's files keep working. Installed
        /// packages and help aren't available, and diagnostics check only
        /// syntax. Unlike a missing R executable, this adds no notice.
        #[arg(long)]
        without_r: bool,
    },
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    logging::init();

    match args.command {
        Command::LanguageServer {
            r_executable,
            without_r,
        } => language_server::run(r_executable, without_r),
    }
}
