mod monitor;

use clap::Parser;
use monitor::{
    check_reneg_permissions, detect_default_eth_iface, log_msg, monitor_once, MonitorConfig,
    SYSFS_NET_ROOT,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Parser, Debug)]
#[command(
    name = "eth-monitor",
    about = "Monitor Ethernet link carrier/speed and renegotiate via Linux SIOCETHTOOL."
)]
struct Args {
    /// Network interface to monitor (auto-detected if omitted)
    #[arg(long)]
    iface: Option<String>,

    /// Minimum healthy link speed in Mbps
    #[arg(long, default_value_t = 1000)]
    target_speed: u32,

    /// Seconds between health checks when healthy
    #[arg(long, default_value_t = 5.0)]
    check_interval: f64,

    /// Seconds to wait after renegotiation
    #[arg(long, default_value_t = 4.0)]
    retry_wait: f64,
}

impl Args {
    fn into_config(self, iface: String) -> MonitorConfig {
        MonitorConfig {
            iface,
            target_speed: self.target_speed,
            check_interval: self.check_interval,
            retry_wait: self.retry_wait,
        }
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    let iface = match args.iface.clone() {
        Some(iface) => iface,
        None => {
            let route = fs::read_to_string("/proc/net/route").ok();
            match detect_default_eth_iface(Path::new(SYSFS_NET_ROOT), route.as_deref()) {
                Ok(detected) => {
                    log_msg("INFO", &format!("Detected Ethernet interface: {detected}"));
                    detected
                }
                Err(err) => {
                    log_msg("ERROR", &err);
                    return ExitCode::FAILURE;
                }
            }
        }
    };

    let config = args.into_config(iface);
    let net_dir = PathBuf::from(SYSFS_NET_ROOT).join(&config.iface);

    if !net_dir.is_dir() {
        log_msg(
            "ERROR",
            &format!("Interface '{}' not found in /sys/class/net/", config.iface),
        );
        return ExitCode::FAILURE;
    }

    if let Err(err) = check_reneg_permissions(&config.iface) {
        log_msg("ERROR", &err);
        return ExitCode::FAILURE;
    }

    let running = Arc::new(AtomicBool::new(true));
    let running_handler = Arc::clone(&running);
    if let Err(err) = ctrlc::set_handler(move || {
        running_handler.store(false, Ordering::SeqCst);
    }) {
        log_msg("WARN", &format!("Failed to install signal handler: {err}"));
    }

    log_msg(
        "INFO",
        &format!(
            "Monitoring {} (target: {} Mbps)...",
            config.iface, config.target_speed
        ),
    );

    while running.load(Ordering::SeqCst) {
        monitor_once(&config, &net_dir, &running);
    }

    log_msg("INFO", "Stopping monitor.");
    ExitCode::SUCCESS
}
