//! Admin and negative-test client for ofs-keyd.
//! Uses every configured server and follows failover.

use clap::{Parser, Subcommand};
use ofs_key_client::Client;
use ofs_key_proto::*;
use std::path::PathBuf;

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
    Rotate {
        #[arg(long)]
        fs: u32,
        #[arg(long)]
        kek: String,
        /// 32 hex digits sent as the rotate request id.  Reuse the same id
        /// when retrying a rotate whose outcome is unknown, so the retry
        /// returns the original version instead of rotating again.
        #[arg(long)]
        request_id: Option<String>,
    },
    Rewrap { #[arg(long)] fs: u32, #[arg(long)] kek: String, #[arg(long)] handle: u64, #[arg(long)] version: u32, #[arg(long)] wrapped_hex: String },
    Export { #[arg(long)] out: PathBuf },
    Restore { #[arg(long)] input: PathBuf },
    Health,
    SetRevoked { #[arg(long)] ids: String },
    SetPolicy { #[arg(long)] text: String },
    /// Crypto-shred every version of a KEK up to and including --upto.
    Retire { #[arg(long)] fs: u32, #[arg(long)] kek: String, #[arg(long)] upto: u32 },
    Handshake,
}

fn main() {
    let args = Args::parse();
    let cli = Client::open(&args.config).expect("client");
    match args.cmd {
        Cmd::SetRevoked { ids } => {
            cli.admin_rpc(Op::SetRevoked, ids.as_bytes()).expect("set revoked");
            println!("revoked");
        }
        Cmd::SetPolicy { text } => {
            cli.admin_rpc(Op::SetPolicy, text.as_bytes()).expect("set policy");
            println!("policy");
        }
        Cmd::Health => {
            if let Err(e) = cli.admin_rpc(Op::Health, &[]) {
                eprintln!("health: {e}");
                std::process::exit(1);
            }
            println!("ok");
        }
        Cmd::Handshake => {
            match cli.probe_handshake() {
                Ok(resumed) => println!("handshake resumed={resumed}"),
                Err(e) => {
                    eprintln!("handshake: {e}");
                    std::process::exit(1);
                }
            }
        }
        Cmd::Retire { fs, kek, upto } => {
            let mut p = Vec::new();
            p.extend_from_slice(&fs.to_le_bytes());
            put_kek_id(&mut p, &kek);
            p.extend_from_slice(&upto.to_le_bytes());
            match cli.admin_rpc(Op::Retire, &p) {
                Ok(_) => println!("retired through version {upto}"),
                Err(e) => { eprintln!("retire: {e}"); std::process::exit(1); }
            }
        }
        Cmd::Rotate { fs, kek, request_id } => {
            let mut p = Vec::new();
            p.extend_from_slice(&fs.to_le_bytes());
            put_kek_id(&mut p, &kek);
            if let Some(h) = request_id {
                let h = h.trim();
                let ok = h.len() == 32 && h.chars().all(|c| c.is_ascii_hexdigit());
                if !ok {
                    eprintln!("rotate: --request-id must be 32 hex digits");
                    std::process::exit(2);
                }
                for i in 0..16 {
                    p.push(u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap());
                }
            }
            let b = match cli.admin_rpc(Op::Rotate, &p) {
                Ok(b) => b,
                Err(e) => { eprintln!("rotate: {e}"); std::process::exit(1); }
            };
            let ver = u32::from_le_bytes(b[0..4].try_into().unwrap());
            println!("version {ver}");
        }
        Cmd::Create { fs, kek, handle } => {
            let oid = oid_from_handle(fs, handle);
            match cli.get_dek(fs, &oid, &kek, &[], 0) {
                Ok(out) => println!("version {} wrapped {}", out.version, hex_encode(&out.wrapped)),
                Err(e) => { eprintln!("create: {e}"); std::process::exit(1); }
            }
        }
        Cmd::Unwrap { fs, kek, handle, version, wrapped_hex } => {
            let oid = oid_from_handle(fs, handle);
            let wrapped = hex_decode(&wrapped_hex);
            match cli.get_dek(fs, &oid, &kek, &wrapped, version) {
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
            let b = match cli.admin_rpc(Op::Rewrap, &p) {
                Ok(b) => b,
                Err(e) => { eprintln!("rewrap: {e}"); std::process::exit(1); }
            };
            let ver = u32::from_le_bytes(b[0..4].try_into().unwrap());
            println!("version {ver} wrapped {}", hex_encode(&b[5..]));
        }
        Cmd::Export { out } => {
            let b = match cli.admin_rpc(Op::Export, &[]) {
                Ok(b) => b,
                Err(e) => { eprintln!("export: {e}"); std::process::exit(1); }
            };
            std::fs::write(out, b).unwrap();
            println!("exported");
        }
        Cmd::Restore { input } => {
            let b = std::fs::read(input).unwrap();
            if let Err(e) = cli.admin_rpc(Op::Restore, &b) {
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
