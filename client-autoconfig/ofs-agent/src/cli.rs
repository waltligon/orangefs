use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "orangefs-client")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    #[arg(long)]
    join: Option<String>,
}

#[derive(Subcommand)]
enum Cmd {
    Join {
        url: String,
        #[arg(long)]
        headless: bool,
        #[arg(long)]
        mount: Vec<String>,
    },
    Leave,
    Status,
    Renew,
    Preview { url: String },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(url) = cli.join {
        let st = ofs_agent::join::join(&url, &[], true)?;
        println!("{}", serde_json::to_string_pretty(&st)?);
        return Ok(());
    }
    match cli.cmd {
        Some(Cmd::Join {
            url,
            headless,
            mount,
        }) => {
            let st = ofs_agent::join::join(&url, &mount, headless)?;
            println!("{}", serde_json::to_string_pretty(&st)?);
        }
        Some(Cmd::Leave) => {
            ofs_agent::join::leave()?;
            println!("left");
        }
        Some(Cmd::Status) => {
            let st = ofs_agent::join::load_state(&ofs_agent::join::state_dir());
            println!("{}", serde_json::to_string_pretty(&st)?);
        }
        Some(Cmd::Renew) => {
            let st = ofs_agent::join::renew()?;
            println!("{}", serde_json::to_string_pretty(&st)?);
        }
        Some(Cmd::Preview { url }) => {
            println!("{}", serde_json::to_string_pretty(&ofs_agent::join::preview_join(&url)?)?);
        }
        None => {
            eprintln!("usage: orangefs-client --join URL | join | leave | status | renew | preview");
        }
    }
    Ok(())
}
