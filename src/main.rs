mod monitor;

use monitor::{
    check_reneg_permissions, detect_default_eth_iface, log_msg, monitor_once, MonitorConfig,
    NetPaths, SYSFS_NET_ROOT,
};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

static RUNNING: AtomicBool = AtomicBool::new(true);

extern "C" fn handle_signal(_sig: libc::c_int) {
    RUNNING.store(false, Ordering::SeqCst);
}

fn install_signal_handlers() -> Result<(), std::io::Error> {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;

        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
struct Args {
    iface: Option<String>,
    target_speed: u32,
    check_interval: f64,
    retry_wait: f64,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            iface: None,
            target_speed: 1000,
            check_interval: 5.0,
            retry_wait: 4.0,
        }
    }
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

enum ParseOutcome {
    Run(Args),
    ExitSuccess,
}

fn print_help() {
    println!(
        "\
Monitor Ethernet link carrier/speed and renegotiate via Linux SIOCETHTOOL.

Usage: eth-monitor [OPTIONS]

Options:
      --iface <IFACE>                  Network interface to monitor (auto-detected if omitted)
      --target-speed <TARGET_SPEED>    Minimum healthy link speed in Mbps [default: 1000]
      --check-interval <SECONDS>       Seconds between health checks when healthy [default: 5]
      --retry-wait <SECONDS>           Seconds to wait after renegotiation [default: 4]
  -h, --help                           Print help
  -V, --version                        Print version"
    );
}

fn next_value<I: Iterator<Item = String>>(
    flag: &str,
    inline: Option<&str>,
    iter: &mut I,
) -> Result<String, String> {
    match inline {
        Some(v) => Ok(v.to_string()),
        None => iter
            .next()
            .ok_or_else(|| format!("a value is required for '{flag}' but none was supplied")),
    }
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<ParseOutcome, String> {
    let mut parsed = Args::default();
    let mut iter = args.into_iter().skip(1);

    while let Some(arg) = iter.next() {
        if arg == "-h" || arg == "--help" {
            print_help();
            return Ok(ParseOutcome::ExitSuccess);
        }
        if arg == "-V" || arg == "--version" {
            println!("eth-monitor {}", env!("CARGO_PKG_VERSION"));
            return Ok(ParseOutcome::ExitSuccess);
        }

        let (flag, inline) = match arg.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (arg.as_str(), None),
        };

        match flag {
            "--iface" => {
                parsed.iface = Some(next_value(flag, inline, &mut iter)?);
            }
            "--target-speed" => {
                let val = next_value(flag, inline, &mut iter)?;
                parsed.target_speed = val
                    .parse::<u32>()
                    .map_err(|_| format!("invalid value '{val}' for '--target-speed'"))?;
            }
            "--check-interval" => {
                let val = next_value(flag, inline, &mut iter)?;
                parsed.check_interval = val
                    .parse::<f64>()
                    .map_err(|_| format!("invalid value '{val}' for '--check-interval'"))?;
            }
            "--retry-wait" => {
                let val = next_value(flag, inline, &mut iter)?;
                parsed.retry_wait = val
                    .parse::<f64>()
                    .map_err(|_| format!("invalid value '{val}' for '--retry-wait'"))?;
            }
            _ => return Err(format!("unexpected argument '{arg}'")),
        }
    }

    Ok(ParseOutcome::Run(parsed))
}

fn main() -> ExitCode {
    let args = match parse_args(env::args()) {
        Ok(ParseOutcome::Run(args)) => args,
        Ok(ParseOutcome::ExitSuccess) => return ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}\n\nFor more information, try '--help'.");
            return ExitCode::from(2);
        }
    };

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

    if let Err(err) = install_signal_handlers() {
        log_msg("WARN", &format!("Failed to install signal handler: {err}"));
    }

    log_msg(
        "INFO",
        &format!(
            "Monitoring {} (target: {} Mbps)...",
            config.iface, config.target_speed
        ),
    );

    let net_paths = NetPaths::new(&net_dir);
    while RUNNING.load(Ordering::SeqCst) {
        monitor_once(&config, &net_paths, &RUNNING);
    }

    log_msg("INFO", "Stopping monitor.");
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_defaults_and_flags() {
        let ParseOutcome::Run(defaults) = parse_args(to_args(&["eth-monitor"])).unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(defaults, Args::default());

        let ParseOutcome::Run(custom) = parse_args(to_args(&[
            "eth-monitor",
            "--iface",
            "eth0",
            "--target-speed=2500",
            "--check-interval",
            "2.5",
            "--retry-wait=1.5",
        ]))
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(
            custom,
            Args {
                iface: Some("eth0".to_string()),
                target_speed: 2500,
                check_interval: 2.5,
                retry_wait: 1.5,
            }
        );
    }

    #[test]
    fn parse_errors_on_unknown_or_missing() {
        assert!(parse_args(to_args(&["eth-monitor", "--unknown"])).is_err());
        assert!(parse_args(to_args(&["eth-monitor", "--iface"])).is_err());
        assert!(parse_args(to_args(&["eth-monitor", "--target-speed", "abc"])).is_err());
    }
}
