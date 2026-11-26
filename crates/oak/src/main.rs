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

        /// Serve as if no R installation were found. Hidden because the
        /// missing-R diagnostic it produces asks the user to install R; a
        /// user-facing switch needs a diagnostic that says R was turned off.
        #[arg(long, hide = true)]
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
