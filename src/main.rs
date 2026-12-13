use clap::Parser;
use std::env;
use std::ffi::CString;
use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const SYSFS_NET_ROOT: &str = "/sys/class/net";

#[derive(Parser, Debug)]
#[command(
    name = "eth-monitor",
    about = "Monitor Ethernet link carrier/speed and renegotiate via ethtool."
)]
struct Args {
    /// Network interface to monitor
    #[arg(long, default_value = "enp5s0")]
    iface: String,

    /// Minimum healthy link speed in Mbps
    #[arg(long, default_value_t = 1000)]
    target_speed: u32,

    /// Seconds between health checks when healthy
    #[arg(long, default_value_t = 5.0)]
    check_interval: f64,

    /// Seconds to wait after ethtool -r
    #[arg(long, default_value_t = 4.0)]
    retry_wait: f64,

    /// Max renegotiation attempts per incident
    #[arg(long, default_value_t = 20)]
    max_cycles: u32,

    /// Seconds to wait after all cycles fail
    #[arg(long, default_value_t = 30.0)]
    cooldown: f64,
}

fn format_timestamp() -> String {
    unsafe {
        let mut now: libc::time_t = 0;
        libc::time(&mut now);
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return "0000-00-00 00:00:00".to_string();
        }
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

fn log_msg(level: &str, message: &str) {
    eprintln!("[{}] {}: {}", format_timestamp(), level, message);
}

fn get_carrier(net_dir: &Path) -> u32 {
    fs::read_to_string(net_dir.join("carrier"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0)
}

fn get_speed(net_dir: &Path) -> u32 {
    // sysfs returns -1 when the link is down
    fs::read_to_string(net_dir.join("speed"))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|&v| v >= 0)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0)
}

fn is_healthy(net_dir: &Path, target_speed: u32) -> bool {
    get_carrier(net_dir) == 1 && get_speed(net_dir) >= target_speed
}

fn current_euid() -> u32 {
    unsafe { libc::geteuid() }
}

fn run_ethtool_reneg(iface: &str) -> bool {
    let mut cmd = if current_euid() == 0 {
        let mut c = Command::new("ethtool");
        c.args(["-r", iface]);
        c
    } else {
        let mut c = Command::new("sudo");
        c.args(["ethtool", "-r", iface]);
        c
    };

    cmd.status().map(|s| s.success()).unwrap_or(false)
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() && (meta.permissions().mode() & 0o111 != 0) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_socket(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.file_type().is_socket())
        .unwrap_or(false)
}

fn ids_for_username(username: &str) -> Option<(u32, u32)> {
    let c_user = CString::new(username).ok()?;
    unsafe {
        let pw = libc::getpwnam(c_user.as_ptr());
        if pw.is_null() {
            None
        } else {
            Some(((*pw).pw_uid, (*pw).pw_gid))
        }
    }
}

fn gid_for_uid(uid: u32) -> Option<u32> {
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() {
            None
        } else {
            Some((*pw).pw_gid)
        }
    }
}

fn resolve_root_dbus_target() -> Option<(u32, u32, PathBuf)> {
    if let Ok(sudo_user) = env::var("SUDO_USER") {
        if !sudo_user.is_empty() && sudo_user != "root" {
            let (uid, gid) = ids_for_username(&sudo_user)?;
            let bus = PathBuf::from(format!("/run/user/{uid}/bus"));
            return is_socket(&bus).then_some((uid, gid, bus));
        }
    }

    let entries = fs::read_dir("/run/user").ok()?;
    let mut buses: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path().join("bus"))
        .collect();
    buses.sort();

    for bus in buses {
        if !is_socket(&bus) {
            continue;
        }
        let Some(uid_str) = bus.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) else {
            continue;
        };
        if let Ok(uid) = uid_str.parse::<u32>() {
            if uid >= 1000 {
                if let Some(gid) = gid_for_uid(uid) {
                    return Some((uid, gid, bus));
                }
            }
        }
    }
    None
}

fn notify(urgency: &str, icon: &str, summary: &str, body: &str) {
    let Some(notify_bin) = find_in_path("notify-send") else {
        return;
    };

    let euid = current_euid();
    if euid == 0 {
        let Some((uid, gid, bus_path)) = resolve_root_dbus_target() else {
            return;
        };
        let _ = Command::new(notify_bin)
            .uid(uid)
            .gid(gid)
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", bus_path.display()),
            )
            .env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"))
            .args(["-a", "eth-monitor", "-u", urgency, "-i", icon, summary, body])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    } else {
        let dbus_addr = env::var("DBUS_SESSION_BUS_ADDRESS")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                let fallback = PathBuf::from(format!("/run/user/{euid}/bus"));
                if is_socket(&fallback) {
                    format!("unix:path={}", fallback.display())
                } else {
                    String::new()
                }
            });

        let _ = Command::new(notify_bin)
            .env("DBUS_SESSION_BUS_ADDRESS", dbus_addr)
            .args(["-a", "eth-monitor", "-u", urgency, "-i", icon, summary, body])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn sleep_interruptible(duration: Duration, running: &AtomicBool) -> bool {
    let step = Duration::from_millis(100);
    let mut remaining = duration;
    while !remaining.is_zero() {
        if !running.load(Ordering::SeqCst) {
            return false;
        }
        let chunk = remaining.min(step);
        thread::sleep(chunk);
        remaining = remaining.saturating_sub(chunk);
    }
    running.load(Ordering::SeqCst)
}

fn monitor_once(args: &Args, net_dir: &Path, running: &AtomicBool) {
    if is_healthy(net_dir, args.target_speed) {
        sleep_interruptible(Duration::from_secs_f64(args.check_interval.max(0.0)), running);
        return;
    }

    let carrier = get_carrier(net_dir);
    let speed = get_speed(net_dir);
    log_msg(
        "WARN",
        &format!(
            "Link degraded or down (carrier={carrier}, speed={speed} Mbps). Starting renegotiation..."
        ),
    );
    notify(
        "normal",
        "network-error",
        "Ethernet link degraded",
        &format!(
            "{}: carrier={carrier}, speed={speed} Mbps. Starting renegotiation...",
            args.iface
        ),
    );

    let mut restored = false;
    for cycle in 1..=args.max_cycles {
        if !running.load(Ordering::SeqCst) {
            return;
        }

        log_msg(
            "INFO",
            &format!("--- Renegotiation cycle {cycle}/{} ---", args.max_cycles),
        );
        if !run_ethtool_reneg(&args.iface) {
            log_msg("WARN", &format!("ethtool -r {} failed", args.iface));
        }

        if !sleep_interruptible(Duration::from_secs_f64(args.retry_wait.max(0.0)), running) {
            return;
        }

        let carrier = get_carrier(net_dir);
        let speed = get_speed(net_dir);
        log_msg(
            "INFO",
            &format!("Status after cycle {cycle}: carrier={carrier}, speed={speed} Mbps"),
        );

        if carrier == 1 && speed >= args.target_speed {
            log_msg("INFO", &format!("Connection restored to {speed} Mbps."));
            notify(
                "normal",
                "network-wired",
                "Ethernet link restored",
                &format!("{} restored to {speed} Mbps.", args.iface),
            );
            restored = true;
            break;
        }
    }

    if !restored && running.load(Ordering::SeqCst) {
        log_msg(
            "ERROR",
            &format!(
                "Failed to restore {} Mbps after {} cycles. Cooling down for {}s...",
                args.target_speed, args.max_cycles, args.cooldown
            ),
        );
        notify(
            "critical",
            "dialog-error",
            "Ethernet renegotiation failed",
            &format!(
                "{} failed to reach {} Mbps after {} cycles. Cooling down for {}s.",
                args.iface, args.target_speed, args.max_cycles, args.cooldown
            ),
        );
        sleep_interruptible(Duration::from_secs_f64(args.cooldown.max(0.0)), running);
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    let net_dir = PathBuf::from(SYSFS_NET_ROOT).join(&args.iface);

    if !net_dir.is_dir() {
        log_msg(
            "ERROR",
            &format!("Interface '{}' not found in /sys/class/net/", args.iface),
        );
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
            args.iface, args.target_speed
        ),
    );

    while running.load(Ordering::SeqCst) {
        monitor_once(&args, &net_dir, &running);
    }

    log_msg("INFO", "Stopping monitor.");
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("eth_monitor_test_{}_{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sysfs_healthy_and_degraded() {
        let dir = temp_dir("healthy");
        fs::write(dir.join("carrier"), "1\n").unwrap();
        fs::write(dir.join("speed"), "1000\n").unwrap();
        assert_eq!(get_carrier(&dir), 1);
        assert_eq!(get_speed(&dir), 1000);
        assert!(is_healthy(&dir, 1000));

        fs::write(dir.join("speed"), "100\n").unwrap();
        assert!(!is_healthy(&dir, 1000));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sysfs_down_negative_and_missing() {
        let dir = temp_dir("down");
        assert_eq!(get_carrier(&dir), 0);
        assert_eq!(get_speed(&dir), 0);
        assert!(!is_healthy(&dir, 1000));

        fs::write(dir.join("carrier"), "1\n").unwrap();
        fs::write(dir.join("speed"), "-1\n").unwrap();
        assert_eq!(get_speed(&dir), 0);

        fs::write(dir.join("speed"), "unknown\n").unwrap();
        assert_eq!(get_speed(&dir), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sleep_interruptible_stops_immediately() {
        let running = AtomicBool::new(false);
        assert!(!sleep_interruptible(Duration::from_secs(10), &running));
    }
}
