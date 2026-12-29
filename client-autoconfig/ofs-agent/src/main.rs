use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Serve {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    Rpc,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    match Cli::parse().cmd {
        Cmd::Rpc => ofs_agent::rpc::serve_stdio(),
        Cmd::Serve { socket } => {
            #[cfg(unix)]
            {
                let path = socket.unwrap_or_else(|| {
                    if cfg!(target_os = "macos") {
                        PathBuf::from("/var/run/orangefs/agent.sock")
                    } else {
                        ofs_agent::join::state_dir().join("agent.sock")
                    }
                });
                ofs_agent::rpc::serve_unix(&path)
            }
            #[cfg(windows)]
            {
                let _ = socket;
                ofs_agent::rpc::serve_pipe()
            }
        }
    }
}
