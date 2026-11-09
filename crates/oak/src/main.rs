use clap::Parser;
use clap::Subcommand;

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
    LanguageServer,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    logging::init();

    match args.command {
        Command::LanguageServer => language_server::run(),
    }
}
