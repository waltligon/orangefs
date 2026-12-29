//! Admin and negative-test client for ofs-keyd.

use clap::{Parser, Subcommand};
use ofs_key_client::Client;
use ofs_key_proto::*;
use rustls::pki_types::ServerName;
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Create { #[arg(long)] fs: u32, #[arg(long)] kek: String, #[arg(long)] handle: u64 },
    Unwrap { #[arg(long)] fs: u32, #[arg(long)] kek: String, #[arg(long)] handle: u64, #[arg(long)] version: u32, #[arg(long)] wrapped_hex: String },
    Rotate { #[arg(long)] fs: u32, #[arg(long)] kek: String },
    Rewrap { #[arg(long)] fs: u32, #[arg(long)] kek: String, #[arg(long)] handle: u64, #[arg(long)] version: u32, #[arg(long)] wrapped_hex: String },
    Export { #[arg(long)] out: PathBuf },
    Restore { #[arg(long)] input: PathBuf },
    Health,
    SetRevoked { #[arg(long)] ids: String },
    SetPolicy { #[arg(long)] text: String },
}

fn load_cfg(path: &PathBuf) -> ofs_key_client::ClientConfigFile {
    let t = std::fs::read_to_string(path).expect("client config");
    toml::from_str(&t).expect("client config toml")
}

async fn rpc(cfg: &ofs_key_client::ClientConfigFile, op: Op, payload: &[u8]) -> Result<Vec<u8>, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    let mut rd = BufReader::new(File::open(&cfg.ca).unwrap());
    for c in rustls_pemfile::certs(&mut rd) {
        roots.add(c.unwrap()).unwrap();
    }
    let mut cr = BufReader::new(File::open(&cfg.cert).unwrap());
    let certs: Vec<_> = rustls_pemfile::certs(&mut cr).map(|c| c.unwrap()).collect();
    let mut kr = BufReader::new(File::open(&cfg.key).unwrap());
    let key = rustls_pemfile::private_key(&mut kr).unwrap().unwrap();
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_client_auth_cert(certs, key)
        .unwrap();
    let tcp = tokio::net::TcpStream::connect(&cfg.servers[0]).await.map_err(|e| e.to_string())?;
    let name = ServerName::try_from(cfg.server_name.clone()).unwrap();
    let mut s = tokio_rustls::TlsConnector::from(std::sync::Arc::new(tls))
        .connect(name, tcp)
        .await
        .map_err(|e| e.to_string())?;
    let frame = encode_frame(op, 1, payload);
    s.write_all(&frame).await.map_err(|e| e.to_string())?;
    let mut lenb = [0u8; 4];
    s.read_exact(&mut lenb).await.map_err(|e| e.to_string())?;
    let n = u32::from_le_bytes(lenb) as usize;
    let mut body = vec![0u8; n];
    s.read_exact(&mut body).await.map_err(|e| e.to_string())?;
    if body[1] != 0 {
        return Err(format!("status {}", body[1]));
    }
    Ok(body[6..].to_vec())
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let cfg = load_cfg(&args.config);
    match args.cmd {
        Cmd::SetRevoked { ids } => {
            rpc(&cfg, Op::SetRevoked, ids.as_bytes()).await.expect("set revoked");
            println!("revoked");
        }
        Cmd::SetPolicy { text } => {
            rpc(&cfg, Op::SetPolicy, text.as_bytes()).await.expect("set policy");
            println!("policy");
        }
        Cmd::Health => {
            if let Err(e) = rpc(&cfg, Op::Health, &[]).await {
                eprintln!("health: {e}");
                std::process::exit(1);
            }
            println!("ok");
        }
        Cmd::Rotate { fs, kek } => {
            let mut p = Vec::new();
            p.extend_from_slice(&fs.to_le_bytes());
            put_kek_id(&mut p, &kek);
            let b = match rpc(&cfg, Op::Rotate, &p).await {
                Ok(b) => b,
                Err(e) => { eprintln!("rotate: {e}"); std::process::exit(1); }
            };
            let ver = u32::from_le_bytes(b[0..4].try_into().unwrap());
            println!("version {ver}");
        }
        Cmd::Create { fs, kek, handle } => {
            let oid = oid_from_handle(fs, handle);
            let mut p = Vec::new();
            p.extend_from_slice(&fs.to_le_bytes());
            p.extend_from_slice(&oid);
            put_kek_id(&mut p, &kek);
            p.extend_from_slice(&65520u32.to_le_bytes());
            p.push(1);
            let body = match rpc(&cfg, Op::CreateDek, &p).await {
                Ok(b) => b,
                Err(e) => { eprintln!("create: {e}"); std::process::exit(1); }
            };
            let ver = u32::from_le_bytes(body[0..4].try_into().unwrap());
            println!("version {} wrapped {}", ver, hex_encode(&body[37..]));
        }
        Cmd::Unwrap { fs, kek, handle, version, wrapped_hex } => {
            let oid = oid_from_handle(fs, handle);
            let wrapped = hex_decode(&wrapped_hex);
            let mut p = Vec::new();
            p.extend_from_slice(&fs.to_le_bytes());
            p.extend_from_slice(&oid);
            put_kek_id(&mut p, &kek);
            p.extend_from_slice(&version.to_le_bytes());
            p.push(wrapped.len() as u8);
            p.extend_from_slice(&wrapped);
            p.extend_from_slice(&65520u32.to_le_bytes());
            p.push(1);
            let cfg_path = args.config.clone();
            let unwrap_result = std::thread::spawn(move || {
                Client::open(&cfg_path).and_then(|c| c.get_dek(fs, &oid, &kek, &wrapped, version).map(|_| ()))
            }).join().unwrap_or_else(|_| Err("thread".into()));
            match unwrap_result {
                Ok(_) => println!("unwrap ok"),
                Err(e) => {
                    eprintln!("unwrap failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Cmd::Rewrap { fs, kek, handle, version, wrapped_hex } => {
            let oid = oid_from_handle(fs, handle);
            let wrapped = hex_decode(&wrapped_hex);
            let mut p = Vec::new();
            p.extend_from_slice(&fs.to_le_bytes());
            p.extend_from_slice(&oid);
            put_kek_id(&mut p, &kek);
            p.extend_from_slice(&version.to_le_bytes());
            p.push(wrapped.len() as u8);
            p.extend_from_slice(&wrapped);
            p.extend_from_slice(&65520u32.to_le_bytes());
            p.push(1);
            let b = match rpc(&cfg, Op::Rewrap, &p).await {
                Ok(b) => b,
                Err(e) => { eprintln!("rewrap: {e}"); std::process::exit(1); }
            };
            let ver = u32::from_le_bytes(b[0..4].try_into().unwrap());
            println!("version {ver} wrapped {}", hex_encode(&b[5..]));
        }
        Cmd::Export { out } => {
            let b = match rpc(&cfg, Op::Export, &[]).await {
                Ok(b) => b,
                Err(e) => { eprintln!("export: {e}"); std::process::exit(1); }
            };
            std::fs::write(out, b).unwrap();
            println!("exported");
        }
        Cmd::Restore { input } => {
            let b = std::fs::read(input).unwrap();
            if let Err(e) = rpc(&cfg, Op::Restore, &b).await {
                eprintln!("restore: {e}");
                std::process::exit(1);
            }
            println!("restored");
        }
    }
}

fn hex_encode(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
fn hex_decode(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i+2], 16).unwrap()).collect()
}
