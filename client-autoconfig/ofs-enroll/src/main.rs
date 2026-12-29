use anyhow::Result;
use clap::{Parser, Subcommand};
use ofs_enroll::audit::AuditLog;
use ofs_enroll::ca::Ca;
use ofs_enroll::config::EnrollConfig;
use ofs_enroll::http::{router, AppState};
use ofs_enroll::publish::publish;
use ofs_enroll::store::Store;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Serve { config: PathBuf },
    Publish { config: PathBuf, profile: PathBuf },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Publish { config, profile } => {
            let cfg = EnrollConfig::load(&config)?;
            std::fs::create_dir_all(&cfg.data_dir)?;
            let ca = Ca::load_or_create(
                &cfg.data_dir.join("ca.pem"),
                &cfg.data_dir.join("ca.key"),
            )?;
            let src: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(profile)?)?;
            let published = publish(&cfg, &ca.cert_pem, &src)?;
            println!("published seq {}", published.seq);
        }
        Cmd::Serve { config } => {
            let cfg = EnrollConfig::load(&config)?;
            std::fs::create_dir_all(&cfg.data_dir)?;
            let ca = Ca::load_or_create(
                &cfg.data_dir.join("ca.pem"),
                &cfg.data_dir.join("ca.key"),
            )?;
            let store = Store::open(&cfg.data_dir.join("leases.sqlite"))?;
            let audit = AuditLog::open(&cfg.data_dir.join("audit.log"))?;
            let www = cfg.data_dir.join("www");
            let listen = cfg.listen.clone();
            let state = AppState {
                cfg,
                store: Arc::new(Mutex::new(store)),
                ca: Arc::new(ca),
                audit: Arc::new(Mutex::new(audit)),
                www,
                seen_jti: Arc::new(Mutex::new(std::collections::HashMap::new())),
                rate: Arc::new(Mutex::new(std::collections::HashMap::new())),
            };
            let listener = tokio::net::TcpListener::bind(&listen).await?;
            tracing::info!("ofs-enroll listening on {listen}");
            axum::serve(listener, router(state)).await?;
        }
    }
    Ok(())
}
