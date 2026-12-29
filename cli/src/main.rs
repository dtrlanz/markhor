//! The `markhor` command-line interface.

mod commands;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use commands::{chat::ChatArgs, copy::CopyArgs, import::ImportArgs, init::InitArgs, mv::MoveArgs};

/// Markhor: chat with AI models and import documents into collections.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Chat with an AI assistant in the terminal.
    Chat(ChatArgs),
    /// Copy a document, along with its metadata and attachments.
    Copy(CopyArgs),
    /// Import a document, recognizing its text with OCR.
    Import(ImportArgs),
    /// Create a collection in the current folder.
    Init(InitArgs),
    /// Move or rename a document, along with its metadata and attachments.
    Move(MoveArgs),
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    match Cli::parse().command {
        Command::Chat(args) => commands::chat::run(args).await,
        Command::Copy(args) => commands::copy::run(args).await,
        Command::Import(args) => commands::import::run(args).await,
        Command::Init(args) => commands::init::run(args).await,
        Command::Move(args) => commands::mv::run(args).await,
    }
}
