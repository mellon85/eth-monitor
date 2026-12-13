use std::collections::HashMap;
use std::env;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;
use zbus::blocking::connection::Builder as DbusBuilder;
use zbus::zvariant::Value;

pub const SYSFS_NET_ROOT: &str = "/sys/class/net";
const SIOCETHTOOL: libc::c_ulong = 0x8946;
const ETHTOOL_NWAY_RST: u32 = 0x0000_0009;
const CAP_NET_ADMIN_BIT: u64 = 12;

#[repr(C)]
struct EthtoolValue {
    cmd: u32,
    data: u32,
}

struct SocketFd(libc::c_int);

impl Drop for SocketFd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

pub struct MonitorConfig {
    pub iface: String,
    pub target_speed: u32,
    pub check_interval: f64,
    pub retry_wait: f64,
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

pub fn log_msg(level: &str, message: &str) {
    eprintln!("[{}] {}: {}", format_timestamp(), level, message);
}

pub struct NetPaths {
    pub carrier: PathBuf,
    pub speed: PathBuf,
}

impl NetPaths {
    pub fn new(net_dir: &Path) -> Self {
        Self {
            carrier: net_dir.join("carrier"),
            speed: net_dir.join("speed"),
        }
    }

    pub fn carrier(&self) -> u32 {
        carrier_from_path(&self.carrier)
    }

    pub fn speed(&self) -> u32 {
        speed_from_path(&self.speed)
    }

    pub fn is_healthy(&self, target_speed: u32) -> bool {
        self.carrier() == 1 && self.speed() >= target_speed
    }
}

fn read_sysfs_i64(path: &Path) -> Option<i64> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 32];
    let n = file.read(&mut buf).ok()?;
    std::str::from_utf8(&buf[..n]).ok()?.trim().parse::<i64>().ok()
}

fn carrier_from_path(path: &Path) -> u32 {
    read_sysfs_i64(path)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0)
}

fn speed_from_path(path: &Path) -> u32 {
    // sysfs returns -1 when the link is down
    read_sysfs_i64(path)
        .filter(|&v| v >= 0)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0)
}



pub fn is_wired_ethernet(net_dir: &Path) -> bool {
    if !net_dir.join("device").exists()
        || net_dir.join("wireless").exists()
        || net_dir.join("phy80211").exists()
    {
        return false;
    }
    fs::read_to_string(net_dir.join("type"))
        .ok()
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

fn parse_default_route_ifaces(proc_route: &str) -> Vec<String> {
    proc_route
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let iface = cols.next()?;
            let dest = cols.next()?;
            (dest == "00000000").then(|| iface.to_string())
        })
        .collect()
}

pub fn detect_default_eth_iface(
    sysfs_root: &Path,
    proc_route: Option<&str>,
) -> Result<String, String> {
    if let Some(route_table) = proc_route {
        for iface in parse_default_route_ifaces(route_table) {
            if is_wired_ethernet(&sysfs_root.join(&iface)) {
                return Ok(iface);
            }
        }
    }

    let entries = fs::read_dir(sysfs_root)
        .map_err(|err| format!("Failed to read {}: {err}", sysfs_root.display()))?;
    let mut paths: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        if is_wired_ethernet(&path) {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                return Ok(name.to_string());
            }
        }
    }

    Err(format!(
        "No physical Ethernet interface found in {}/",
        sysfs_root.display()
    ))
}

fn current_euid() -> u32 {
    unsafe { libc::geteuid() }
}

pub fn run_ethtool_reneg(iface: &str) -> io::Result<()> {
    if iface.len() >= libc::IFNAMSIZ {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Interface name '{iface}' exceeds IFNAMSIZ"),
        ));
    }

    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let _sock = SocketFd(fd);

    let mut eval = EthtoolValue {
        cmd: ETHTOOL_NWAY_RST,
        data: 0,
    };

    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, &src) in ifr.ifr_name.iter_mut().zip(iface.as_bytes()) {
        *dst = src as libc::c_char;
    }
    ifr.ifr_ifru.ifru_data = (&mut eval as *mut EthtoolValue).cast::<libc::c_char>();

    let rc = unsafe { libc::ioctl(fd, SIOCETHTOOL as _, &mut ifr) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

pub fn parse_cap_net_admin(proc_status: &str) -> Option<bool> {
    for line in proc_status.lines() {
        if let Some(hex) = line.strip_prefix("CapEff:") {
            let mask = u64::from_str_radix(hex.trim(), 16).ok()?;
            return Some((mask & (1 << CAP_NET_ADMIN_BIT)) != 0);
        }
    }
    None
}

fn has_cap_net_admin() -> bool {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|content| parse_cap_net_admin(&content))
        .unwrap_or(false)
}

pub fn check_reneg_permissions(iface: &str) -> Result<(), String> {
    if iface.len() >= libc::IFNAMSIZ {
        return Err(format!(
            "Interface name '{iface}' is too long (max {} bytes).",
            libc::IFNAMSIZ - 1
        ));
    }

    if !has_cap_net_admin() {
        return Err(
            "Missing CAP_NET_ADMIN capability (run as root or grant cap_net_admin+ep)."
                .to_string(),
        );
    }

    Ok(())
}

struct EffectiveIdGuard {
    active: bool,
}

impl EffectiveIdGuard {
    fn switch_to(uid: u32, gid: u32) -> Option<Self> {
        unsafe {
            if libc::setegid(gid) != 0 {
                return None;
            }
            if libc::seteuid(uid) != 0 {
                libc::setegid(0);
                return None;
            }
        }
        Some(Self { active: true })
    }
}

impl Drop for EffectiveIdGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                libc::seteuid(0);
                libc::setegid(0);
            }
        }
    }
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

fn send_dbus_notification(
    conn: &zbus::blocking::Connection,
    urgency: u8,
    icon: &str,
    summary: &str,
    body: &str,
) -> zbus::Result<()> {
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("urgency", Value::U8(urgency));
    let actions: Vec<&str> = Vec::new();

    conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &("eth-monitor", 0u32, icon, summary, body, actions, hints, -1i32),
    )?;
    Ok(())
}

fn notify(urgency: u8, icon: &str, summary: &str, body: &str) {
    let euid = current_euid();
    if euid == 0 {
        let Some((uid, gid, bus_path)) = resolve_root_dbus_target() else {
            return;
        };
        let Some(_guard) = EffectiveIdGuard::switch_to(uid, gid) else {
            return;
        };
        let addr = format!("unix:path={}", bus_path.display());
        if let Ok(builder) = DbusBuilder::address(addr.as_str()) {
            if let Ok(conn) = builder.build() {
                let _ = send_dbus_notification(&conn, urgency, icon, summary, body);
            }
        }
    } else {
        let addr = env::var("DBUS_SESSION_BUS_ADDRESS")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| {
                let fallback = PathBuf::from(format!("/run/user/{euid}/bus"));
                is_socket(&fallback).then(|| format!("unix:path={}", fallback.display()))
            });

        let Some(addr) = addr else {
            return;
        };
        if let Ok(builder) = DbusBuilder::address(addr.as_str()) {
            if let Ok(conn) = builder.build() {
                let _ = send_dbus_notification(&conn, urgency, icon, summary, body);
            }
        }
    }
}

pub fn sleep_interruptible(duration: Duration, running: &AtomicBool) -> bool {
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

pub fn monitor_once(config: &MonitorConfig, net_paths: &NetPaths, running: &AtomicBool) {
    if net_paths.is_healthy(config.target_speed) {
        sleep_interruptible(
            Duration::from_secs_f64(config.check_interval.max(0.0)),
            running,
        );
        return;
    }

    let carrier = net_paths.carrier();
    let speed = net_paths.speed();
    log_msg(
        "WARN",
        &format!(
            "Link degraded or down (carrier={carrier}, speed={speed} Mbps). Starting renegotiation..."
        ),
    );
    notify(
        1,
        "network-error",
        "Ethernet link degraded",
        &format!(
            "{}: carrier={carrier}, speed={speed} Mbps. Starting renegotiation...",
            config.iface
        ),
    );

    let mut cycle: u64 = 1;
    while running.load(Ordering::SeqCst) {
        log_msg("INFO", &format!("--- Renegotiation cycle {cycle} ---"));
        if let Err(err) = run_ethtool_reneg(&config.iface) {
            log_msg(
                "WARN",
                &format!("SIOCETHTOOL renegotiation on {} failed: {err}", config.iface),
            );
        }

        if !sleep_interruptible(Duration::from_secs_f64(config.retry_wait.max(0.0)), running) {
            return;
        }

        let carrier = net_paths.carrier();
        let speed = net_paths.speed();
        log_msg(
            "INFO",
            &format!("Status after cycle {cycle}: carrier={carrier}, speed={speed} Mbps"),
        );

        if carrier == 1 && speed >= config.target_speed {
            log_msg("INFO", &format!("Connection restored to {speed} Mbps."));
            notify(
                1,
                "network-wired",
                "Ethernet link restored",
                &format!("{} restored to {speed} Mbps.", config.iface),
            );
            break;
        }

        cycle += 1;
    }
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
        let paths = NetPaths::new(&dir);
        fs::write(&paths.carrier, "1\n").unwrap();
        fs::write(&paths.speed, "1000\n").unwrap();
        assert_eq!(paths.carrier(), 1);
        assert_eq!(paths.speed(), 1000);
        assert!(paths.is_healthy(1000));

        fs::write(&paths.speed, "100\n").unwrap();
        assert!(!paths.is_healthy(1000));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sysfs_down_negative_and_missing() {
        let dir = temp_dir("down");
        let paths = NetPaths::new(&dir);
        assert_eq!(paths.carrier(), 0);
        assert_eq!(paths.speed(), 0);
        assert!(!paths.is_healthy(1000));

        fs::write(&paths.carrier, "1\n").unwrap();
        fs::write(&paths.speed, "-1\n").unwrap();
        assert_eq!(paths.speed(), 0);

        fs::write(&paths.speed, "unknown\n").unwrap();
        assert_eq!(paths.speed(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sleep_interruptible_stops_immediately() {
        let running = AtomicBool::new(false);
        assert!(!sleep_interruptible(Duration::from_secs(10), &running));
    }

    #[test]
    fn parse_cap_net_admin_from_proc_status() {
        let with_cap = "Name:\teth-monitor\nCapEff:\t000001ffffffffff\n";
        assert_eq!(parse_cap_net_admin(with_cap), Some(true));

        let without_cap = "Name:\teth-monitor\nCapEff:\t0000000000000000\n";
        assert_eq!(parse_cap_net_admin(without_cap), Some(false));

        assert_eq!(parse_cap_net_admin("Name:\teth-monitor\n"), None);
    }

    #[test]
    fn detect_default_eth_skips_loopback_and_wireless() {
        let root = temp_dir("sysfs");

        let lo = root.join("lo");
        fs::create_dir_all(&lo).unwrap();
        fs::write(lo.join("type"), "772\n").unwrap();

        let wifi = root.join("wlp2s0");
        fs::create_dir_all(wifi.join("device")).unwrap();
        fs::create_dir_all(wifi.join("wireless")).unwrap();
        fs::write(wifi.join("type"), "1\n").unwrap();

        let eth = root.join("enp5s0");
        fs::create_dir_all(eth.join("device")).unwrap();
        fs::write(eth.join("type"), "1\n").unwrap();

        let eth2 = root.join("enp6s0");
        fs::create_dir_all(eth2.join("device")).unwrap();
        fs::write(eth2.join("type"), "1\n").unwrap();

        // Fallback picks first sorted wired Ethernet interface
        assert_eq!(
            detect_default_eth_iface(&root, None).unwrap(),
            "enp5s0"
        );

        // Route table prefers wired default-route interface over alphabetical order
        let route = "Iface\tDestination\tGateway\n\
                     wlp2s0\t00000000\t0100A8C0\n\
                     enp6s0\t00000000\t0101A8C0\n";
        assert_eq!(
            detect_default_eth_iface(&root, Some(route)).unwrap(),
            "enp6s0"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
