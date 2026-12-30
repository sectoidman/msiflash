//! Unified cross-platform HID transport (Linux & macOS) backed by `hidapi`
//! (`linux-native-basic-udev` on Linux — pure Rust, zero C / zero libudev,
//! static binary preserved — and `macos-shared-device` IOKit on macOS).
//!
//! No device paths are cached across disconnects or resets; every open
//! re-enumerates live devices and optionally pins a specific physical USB port.

use hidapi::{HidApi, HidDevice, HidError};
use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use std::fs;

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Transport abstraction so protocol engines can be tested offline against a
/// scripted mock (NACK / timeout / malformed-response injection).
pub trait HidIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<()>;
    /// Read one HID record; `Ok(n)` bytes placed in `buf`. Must return
    /// `ErrorKind::TimedOut` when no record arrives within `timeout`.
    fn read(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize>;
}

#[derive(Debug, Clone)]
pub struct HidrawInfo {
    /// Raw `hidapi` device path (`/dev/hidrawN` on Linux, IOKit path on macOS).
    pub path: CString,
    /// Human-readable device label for logs and multi-monitor picker UI.
    pub display_path: String,
    pub vid: u16,
    pub pid: u16,
    pub interface_number: Option<u8>,
    pub descriptor: Vec<u8>,
    /// Stable per-physical-port identifier shared with `nusb` topology matching:
    /// canonical `/sys/devices/.../<bus-port>` on Linux, `0x<location_id>` on macOS.
    pub usb_port: Option<String>,
}

impl HidrawInfo {
    /// Short human-readable USB port label for UI display.
    pub fn usb_port_label(&self) -> String {
        match self.usb_port.as_deref() {
            Some(p) => Path::new(p)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.to_string()),
            None => "unknown".into(),
        }
    }
}

/// Walk a USB HID report descriptor (HID 1.11 §6.2.2) and check whether every
/// Report ID in `required` is declared via a Global Report ID item (`0x85`).
pub fn descriptor_has_report_ids(desc: &[u8], required: &[u8]) -> bool {
    if required.is_empty() {
        return true;
    }
    let mut found = [false; 256];
    let mut i = 0;
    while i < desc.len() {
        let b = desc[i];
        if b == 0xFE {
            // Long item: [0xFE, bDataSize, bLongItemTag, data...]
            if i + 1 >= desc.len() {
                break;
            }
            i += 3 + desc[i + 1] as usize;
            continue;
        }
        let size = match b & 0x03 {
            3 => 4,
            s => s as usize,
        };
        if b == 0x85 && i + 1 < desc.len() {
            found[desc[i + 1] as usize] = true;
        }
        i += 1 + size;
    }
    required.iter().all(|&id| found[id as usize])
}

fn new_hidapi() -> io::Result<HidApi> {
    let api = HidApi::new().map_err(hid_err)?;
    #[cfg(target_os = "macos")]
    api.set_open_exclusive(false);
    Ok(api)
}

fn hid_err(e: HidError) -> io::Error {
    match e {
        HidError::IoError { error } => error,
        other => {
            let msg = other.to_string();
            let lower = msg.to_ascii_lowercase();
            let kind = if lower.contains("permission denied") || lower.contains("not permitted") {
                io::ErrorKind::PermissionDenied
            } else if lower.contains("no such file") || lower.contains("not found") {
                io::ErrorKind::NotFound
            } else if lower.contains("would block") || lower.contains("resource temporarily unavailable") {
                io::ErrorKind::WouldBlock
            } else {
                io::ErrorKind::Other
            };
            io::Error::new(kind, msg)
        }
    }
}

/// Return all HID endpoints matching VID:PID, optional USB `bInterfaceNumber`,
/// and required HID Report IDs. Deduplicates `hidapi`'s per-collection entries
/// so each physical monitor appears once.
pub fn find_all(
    vid: u16,
    pid: u16,
    iface: Option<u8>,
    required_report_ids: &[u8],
) -> Vec<HidrawInfo> {
    let Ok(api) = new_hidapi() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for d in api.device_list() {
        if d.vendor_id() != vid || d.product_id() != pid {
            continue;
        }
        let dev_iface = u8::try_from(d.interface_number()).ok();
        if let Some(want) = iface {
            if dev_iface != Some(want) {
                continue;
            }
        }

        #[cfg(target_os = "linux")]
        {
            let Ok(path_str) = d.path().to_str() else {
                continue;
            };
            if !seen.insert(path_str.to_string()) {
                continue;
            }
            let Some(name) = Path::new(path_str).file_name() else {
                continue;
            };
            let sys_dev = Path::new("/sys/class/hidraw").join(name).join("device");
            let descriptor = fs::read(sys_dev.join("report_descriptor")).unwrap_or_default();
            if !descriptor_has_report_ids(&descriptor, required_report_ids) {
                continue;
            }
            let usb_port = fs::canonicalize(sys_dev.join("../.."))
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            out.push(HidrawInfo {
                path: d.path().to_owned(),
                display_path: path_str.to_string(),
                vid,
                pid,
                interface_number: dev_iface,
                descriptor,
                usb_port,
            });
        }

        #[cfg(target_os = "macos")]
        {
            // On macOS, IOHIDManager exposes one entry per top-level collection;
            // open the candidate to inspect its report descriptor and locationID.
            let Ok(dev) = api.open_path(d.path()) else {
                continue;
            };
            let mut desc_buf = [0u8; 4096];
            let descriptor = match dev.get_report_descriptor(&mut desc_buf) {
                Ok(n) => desc_buf[..n].to_vec(),
                Err(_) => Vec::new(),
            };
            if !descriptor_has_report_ids(&descriptor, required_report_ids) {
                continue;
            }
            let loc = dev.get_location_id().ok();
            let usb_port = loc.map(|id| format!("{id:#010x}"));
            let dedup_key = usb_port
                .clone()
                .unwrap_or_else(|| d.path().to_string_lossy().into_owned());
            if !seen.insert(dedup_key) {
                continue;
            }
            let display_path = match loc {
                Some(id) => format!("IOKit@{id:#010x}"),
                None => d.path().to_string_lossy().into_owned(),
            };
            out.push(HidrawInfo {
                path: d.path().to_owned(),
                display_path,
                vid,
                pid,
                interface_number: dev_iface,
                descriptor,
                usb_port,
            });
        }
    }

    out.sort_by(|a, b| {
        a.usb_port
            .cmp(&b.usb_port)
            .then(a.display_path.cmp(&b.display_path))
    });
    out
}

/// Find the first HID endpoint matching VID:PID, optional `bInterfaceNumber`,
/// and required HID Report IDs.
pub fn find(
    vid: u16,
    pid: u16,
    iface: Option<u8>,
    required_report_ids: &[u8],
) -> io::Result<HidrawInfo> {
    find_all(vid, pid, iface, required_report_ids)
        .into_iter()
        .next()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "no HID device for {vid:04x}:{pid:04x} (USB connected? permissions/udev rules installed?)"
                ),
            )
        })
}

/// Poll for a HID device to (re-)enumerate and open it, tolerating the
/// transient `PermissionDenied`/`NotFound` window while udev / IOKit settles
/// after a USB reset. When `usb_port` is `Some`, only re-opens the device at
/// that exact physical USB port. Always drop the old `Hidraw` handle first.
pub fn wait_and_open_for(
    vid: u16,
    pid: u16,
    iface: Option<u8>,
    required_report_ids: &[u8],
    usb_port: Option<&str>,
    timeout: Duration,
) -> io::Result<Hidraw> {
    let start = Instant::now();
    loop {
        let matched = find_all(vid, pid, iface, required_report_ids)
            .into_iter()
            .find(|d| usb_port.is_none_or(|p| d.usb_port.as_deref() == Some(p)))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no HID device for {vid:04x}:{pid:04x}"),
                )
            });
        let last_err = match matched {
            Ok(info) => match Hidraw::open(&info) {
                Ok(hid) => return Ok(hid),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                    ) =>
                {
                    e
                }
                Err(e) => return Err(e),
            },
            Err(e) => e,
        };
        if start.elapsed() >= timeout {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "{vid:04x}:{pid:04x} did not become accessible within {timeout:?} (last error: {last_err})"
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn wait_and_open(
    vid: u16,
    pid: u16,
    iface: Option<u8>,
    required_report_ids: &[u8],
    timeout: Duration,
) -> io::Result<Hidraw> {
    wait_and_open_for(vid, pid, iface, required_report_ids, None, timeout)
}

pub struct Hidraw {
    dev: HidDevice,
}

impl Hidraw {
    pub fn open(info: &HidrawInfo) -> io::Result<Self> {
        let api = new_hidapi()?;
        let dev = api.open_path(&info.path).map_err(hid_err)?;
        Ok(Self { dev })
    }
}

impl HidIo for Hidraw {
    /// Each `write()` transmits one discrete HID output report; never slice
    /// and re-issue a short write as a malformed second report.
    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        let deadline = Instant::now() + WRITE_TIMEOUT;
        loop {
            match self.dev.write(buf).map_err(hid_err) {
                Ok(n) if n == buf.len() => return Ok(()),
                Ok(n) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        format!("short HID report write: {n} != {} bytes", buf.len()),
                    ));
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "HID write timeout"));
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn read(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            let ms = rem.as_millis().clamp(1, i32::MAX as u128) as i32;
            match self.dev.read_timeout(buf, ms).map_err(hid_err) {
                Ok(0) => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "HID read timeout"));
                    }
                }
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "HID read timeout"));
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// Advisory exclusive lock across all 1462:3FA4 (and companion hub) sessions.
/// Held for the lifetime of the returned guard.
pub struct SessionLock {
    _file: File,
}

fn lock_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(dir);
        if p.is_dir() {
            return p.join("msiflash-1462-3fa4.lock");
        }
    }
    let uid = unsafe { libc::geteuid() };
    std::env::temp_dir().join(format!("msiflash-{uid}-1462-3fa4.lock"))
}

pub fn session_lock() -> io::Result<SessionLock> {
    let path = lock_path();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "another msiflash session holds the monitor lock",
        ));
    }
    Ok(SessionLock { _file: file })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_id_descriptor_parser() {
        // Live 1462:3FA4 Interface 0 report descriptor shape (docs/protocols/rtd2739-isp.md)
        let desc: &[u8] = &[
            0x05, 0x01, 0x09, 0x00, 0xA1, 0x01, // Generic Desktop, Collection
            0x85, 0x01, 0x95, 0x3F, 0x75, 0x08, 0x81, 0x02, // Report ID 0x01
            0x85, 0x05, 0x95, 0x3F, 0x75, 0x08, 0x81, 0x02, // Report ID 0x05
            0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, // Vendor page
            0x85, 0x72, 0x95, 0xA7, 0xB1, 0x02, // Feature 0x72
            0xC0, 0xC0,
        ];
        assert!(descriptor_has_report_ids(desc, &[0x01, 0x05]));
        assert!(descriptor_has_report_ids(desc, &[0x72]));
        assert!(!descriptor_has_report_ids(desc, &[0x01, 0x99]));
        // 0x85 0x05 appearing as 2-byte item data must NOT match Report ID 0x05
        let false_match: &[u8] = &[0x06, 0x85, 0x05, 0x09, 0x01, 0xC0];
        assert!(!descriptor_has_report_ids(false_match, &[0x05]));
        assert!(descriptor_has_report_ids(&[], &[]));
    }
}
