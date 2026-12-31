//! ofs-mac-nfs daemon.
//!
//!   ofs-mac-nfs --config ~/.config/orangefs/mac-nfs.conf
//!   ofs-mac-nfs --export fs1=/tmp/fs1 --export fs2=/tmp/fs2 --listen 127.0.0.1:0
//!   ofs-mac-nfs --orangefs fs1=/mnt/orangefs --config ...
//!
//! Prints "LISTENING <ip>:<port>" on stdout once bound (used by tests and
//! by the mount helper when port 0 is configured).
use std::path::PathBuf;

use nfsserve::tcp::{NFSTcp, NFSTcpListener};

use ofs_mac_nfs::config::{self, Config, ExportCfg, ExportSpec};

fn usage() -> ! {
    eprintln!(
        "usage: ofs-mac-nfs [--config FILE] [--listen 127.0.0.1:PORT] [--export NAME=DIR]... \
         [--orangefs NAME[=FS]]... [--read-only] [--print-exports]"
    );
    std::process::exit(2)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();

    let mut args = std::env::args().skip(1);
    let mut config_path: Option<PathBuf> = None;
    let mut listen: Option<String> = None;
    let mut unix_socket: Option<PathBuf> = None;
    let mut mount_token_file: Option<PathBuf> = None;
    let mut cli_exports: Vec<ExportCfg> = Vec::new();
    let mut read_only = false;
    let mut print_exports = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" | "-c" => config_path = Some(PathBuf::from(args.next().unwrap_or_else(|| usage()))),
            "--listen" | "-l" => listen = Some(args.next().unwrap_or_else(|| usage())),
            "--unix-socket" => unix_socket = Some(PathBuf::from(args.next().unwrap_or_else(|| usage()))),
            "--mount-token-file" => mount_token_file = Some(PathBuf::from(args.next().unwrap_or_else(|| usage()))),
            "--export" => {
                let v = args.next().unwrap_or_else(|| usage());
                let (n, p) = v.split_once('=').unwrap_or_else(|| usage());
                cli_exports.push(ExportCfg { name: n.to_string(), spec: ExportSpec::Local { path: PathBuf::from(p) } });
            }
            "--orangefs" => {
                let v = args.next().unwrap_or_else(|| usage());
                let (n, fs) = match v.split_once('=') {
                    Some((n, f)) => (n.to_string(), Some(f.to_string())),
                    None => (v.clone(), None),
                };
                cli_exports.push(ExportCfg { name: n, spec: ExportSpec::OrangeFs { tabfile: None, fs } });
            }
            "--read-only" => read_only = true,
            "--print-exports" => print_exports = true,
            "--version" | "-V" => {
                println!("ofs-mac-nfs {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            _ => usage(),
        }
    }

    let mut cfg = match config_path {
        Some(p) => match std::fs::read_to_string(&p).map_err(|e| e.to_string()).and_then(|t| config::parse(&t)) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("ofs-mac-nfs: {}: {e}", p.display());
                std::process::exit(1);
            }
        },
        None => Config::default(),
    };
    if let Some(l) = listen {
        match l.parse() {
            Ok(a) => cfg.listen = a,
            Err(_) => {
                eprintln!("ofs-mac-nfs: invalid --listen {l}");
                std::process::exit(2);
            }
        }
    }
    cfg.exports.extend(cli_exports);
    if let Some(u) = unix_socket { cfg.unix_socket = Some(u); }
    if let Some(t) = mount_token_file { cfg.mount_token_file = Some(t); }
    if read_only {
        cfg.read_only = true;
    }
    if let Err(e) = cfg.validate() {
        eprintln!("ofs-mac-nfs: {e}");
        std::process::exit(1);
    }
    if print_exports {
        for e in &cfg.exports {
            println!("{}", e.name);
        }
        return;
    }

    let fs = match ofs_mac_nfs::build_exports(&cfg).await {
        Ok(f) => f,
        Err(e) => {
            eprintln!("ofs-mac-nfs: {e}");
            std::process::exit(1);
        }
    };
    let names = fs.export_names();
    if cfg.caller_check {
        nfsserve::caller::set_allowed_uid(cfg.allow_uid);
        tracing::info!("loopback caller check: allowing uid {} and root", cfg.allow_uid);
    } else {
        tracing::warn!("loopback caller check disabled");
    }
    if let Some(ref tok_path) = cfg.mount_token_file {
        let mut raw = [0u8; 16];
        use std::io::Read;
        if let Err(e) = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut raw)) {
            eprintln!("ofs-mac-nfs: cannot read /dev/urandom for mount token: {e}");
            std::process::exit(1);
        }
        let mut tok = String::with_capacity(32);
        for b in raw {
            tok.push_str(&format!("{b:02x}"));
        }
        if let Some(parent) = tok_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let tmp = tok_path.with_extension("tmp");
        {
            use std::io::Write;
            let mut f = match std::fs::File::create(&tmp) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("ofs-mac-nfs: cannot create {}: {e}", tmp.display());
                    std::process::exit(1);
                }
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
            if let Err(e) = writeln!(f, "{tok}") {
                eprintln!("ofs-mac-nfs: cannot write mount token: {e}");
                std::process::exit(1);
            }
            let _ = f.sync_all();
        }
        if let Err(e) = std::fs::rename(&tmp, tok_path) {
            eprintln!("ofs-mac-nfs: cannot rename mount token file: {e}");
            std::process::exit(1);
        }
        nfsserve::caller::set_mount_token(Some(tok));
        tracing::info!("per-session mount capability token written to {}", tok_path.display());
    }

    let arcfs = std::sync::Arc::new(fs);
    let listener = match ofs_mac_nfs::bind_arc(cfg.listen, arcfs.clone()).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("ofs-mac-nfs: cannot listen on {}: {e}", cfg.listen);
            std::process::exit(1);
        }
    };
    #[cfg(unix)]
    let unix_listener = match &cfg.unix_socket {
        Some(p) => match ofs_mac_nfs::bind_unix(p, arcfs.clone()) {
            Ok(u) => Some(u),
            Err(e) => {
                eprintln!("ofs-mac-nfs: cannot listen on unix socket {}: {e}", p.display());
                std::process::exit(1);
            }
        },
        None => None,
    };

    println!("LISTENING {}:{}", listener.get_listen_ip(), listener.get_listen_port());
    #[cfg(unix)]
    if let Some(ref u) = unix_listener {
        println!("UNIX_LISTENING {}", u.path().display());
    }
    if let Some(ref t) = cfg.mount_token_file {
        println!("MOUNT_TOKEN_FILE {}", t.display());
    }
    use std::io::Write;
    let _ = std::io::stdout().flush();
    tracing::info!("serving exports {:?} on loopback port {}", names, listener.get_listen_port());

    let unix_fut = async {
        #[cfg(unix)]
        if let Some(u) = unix_listener {
            return u.handle_forever().await;
        }
        std::future::pending::<std::io::Result<()>>().await
    };

    tokio::select! {
        r = listener.handle_forever() => {
            if let Err(e) = r {
                eprintln!("ofs-mac-nfs: server error: {e}");
                std::process::exit(1);
            }
        }
        r = unix_fut => {
            if let Err(e) = r {
                eprintln!("ofs-mac-nfs: unix server error: {e}");
                std::process::exit(1);
            }
        }
        _ = shutdown_signal() => {
            tracing::info!("shutting down");
        }
    }
    if let Some(ref p) = cfg.unix_socket {
        let _ = std::fs::remove_file(p);
    }
    if let Some(ref t) = cfg.mount_token_file {
        let _ = std::fs::remove_file(t);
    }
    #[cfg(feature = "orangefs")]
    ofs_mac_nfs::ffi::finalize();
}

async fn shutdown_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

#[allow(unused_imports)]
use NFSTcpListener as _;
