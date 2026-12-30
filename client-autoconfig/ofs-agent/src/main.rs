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
    /// Windows Service Control Manager entry point.
    Service,
    /// Register the Windows service. Requires Administrator.
    InstallService,
    Rpc,
    /// Re-establish ownership and ACLs on the state directory and remove any
    /// links in it. Run by the installer as SYSTEM.
    HardenState,
    /// Uninstall: leave for every joined user (revoking each device at its
    /// enrollment server) and remove agent-generated state.
    LeaveAll,
    /// Write the Windows managed config the agent would generate for a profile.
    EmitWindowsConfig {
        profile: PathBuf,
        out: PathBuf,
    },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    match Cli::parse().cmd {
        Cmd::Rpc => ofs_agent::rpc::serve_stdio(),
        Cmd::HardenState => {
            let removed = ofs_agent::protect::harden_state_tree(&ofs_agent::join::state_dir())?;
            for r in removed {
                println!("removed link {r}");
            }
            Ok(())
        }
        Cmd::LeaveAll => {
            for r in ofs_agent::join::leave_all()? {
                println!("left {r}");
            }
            Ok(())
        }
        Cmd::EmitWindowsConfig { profile, out } => {
            let raw = std::fs::read(&profile)?;
            let parsed: ofs_profile::schema::ClientProfile = serde_json::from_slice(&raw)?;
            let generated = ofs_agent::config_out::generate(
                &parsed,
                "https://fs.example",
                "user",
                std::path::Path::new(r"C:\ProgramData\OrangeFS\certs\fs.example"),
                std::path::Path::new(r"C:\ProgramData\OrangeFS\users\user\device.key"),
                std::path::Path::new(r"C:\ProgramData\OrangeFS\certs\fs.example\user.pem"),
                std::path::Path::new(r"C:\ProgramData\OrangeFS\ca-bundle.pem"),
                std::path::Path::new(r"C:\ProgramData\OrangeFS\managed.tab"),
            );
            std::fs::write(out, generated.windows)?;
            Ok(())
        }
        Cmd::Service => {
            #[cfg(windows)]
            {
                windows_service_main()
            }
            #[cfg(not(windows))]
            {
                anyhow::bail!("service mode is Windows only")
            }
        }
        Cmd::InstallService => {
            #[cfg(windows)]
            {
                install_windows_service()
            }
            #[cfg(not(windows))]
            {
                anyhow::bail!("InstallService is Windows only")
            }
        }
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
                ofs_agent::ipc::serve_unix(&path)
            }
            #[cfg(windows)]
            {
                let _ = socket;
                ofs_agent::ipc::serve_pipe()
            }
        }
    }
}

#[cfg(windows)]
fn windows_service_main() -> Result<()> {
    windows_service::service_dispatcher::start("OrangeFSAgent", ffi_service_main)
        .map_err(|e| anyhow::anyhow!("service dispatcher: {e}"))
}

#[cfg(windows)]
windows_service::define_windows_service!(ffi_service_main, service_main);

#[cfg(windows)]
fn service_main(_args: Vec<std::ffi::OsString>) {
    let _ = run_windows_service();
}

#[cfg(windows)]
fn run_windows_service() -> windows_service::Result<()> {
    use std::sync::mpsc;
    use std::time::Duration;
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};

    let (tx, rx) = mpsc::channel();
    let status_handle = service_control_handler::register("OrangeFSAgent", move |event| {
        match event {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let _ = tx.send(());
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    })?;
    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Running,
        controls_accepted: ServiceControlAccept::STOP,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    })?;
    // Take ownership of C:\ProgramData\OrangeFS and replace its DACL before
    // serving any request; see protect::harden_state_root.
    if let Err(e) = ofs_agent::protect::harden_state_tree(&ofs_agent::join::state_dir()) {
        tracing::error!("state directory hardening failed: {e}");
    }
    std::thread::spawn(|| {
        if let Err(e) = ofs_agent::ipc::serve_pipe() {
            tracing::error!("agent pipe stopped: {e}");
        }
    });
    let _ = rx.recv();
    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    })?;
    Ok(())
}

#[cfg(windows)]
fn install_windows_service() -> Result<()> {
    use std::ffi::OsString;
    use windows_service::service::{
        ServiceAccess, ServiceErrorControl, ServiceInfo, ServiceStartType, ServiceType,
    };
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let path = std::env::current_exe()?;
    let info = ServiceInfo {
        name: OsString::from("OrangeFSAgent"),
        display_name: OsString::from("OrangeFS Agent"),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: path,
        launch_arguments: vec![OsString::from("service")],
        dependencies: vec![],
        account_name: None,
        account_password: None,
    };
    let service = manager
        .create_service(&info, ServiceAccess::START | ServiceAccess::CHANGE_CONFIG)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    service.start::<&str>(&[]).ok();
    Ok(())
}
