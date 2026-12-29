//! Minimal Linux hidraw transport: sysfs enumeration + open/poll/read/write.
//! No ioctls needed: VID/PID come from the hidraw uevent (HID_ID), USB
//! interface number from `device/../bInterfaceNumber`, and the report
//! descriptor from the HID core's sysfs `report_descriptor` attribute.

use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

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
    pub node: PathBuf,
    pub vid: u16,
    pub pid: u16,
    pub interface_number: Option<u8>,
    pub descriptor: Vec<u8>,
    /// Canonical `/sys/bus/usb/devices/<bus-port>` path of the parent USB device,
    /// used to pin a specific physical monitor across multi-monitor setups and reboots.
    pub usb_syspath: Option<PathBuf>,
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

/// Enumerate all hidraw nodes via sysfs (re-run after every re-enumeration;
/// never cache /dev/hidrawN across disconnects).
pub fn enumerate() -> Vec<HidrawInfo> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/sys/class/hidraw") else {
        return out;
    };
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        let dev = ent.path().join("device");
        let Ok(uevent) = fs::read_to_string(dev.join("uevent")) else {
            continue;
        };
        let Some(line) = uevent.lines().find(|l| l.starts_with("HID_ID=")) else {
            continue;
        };
        // HID_ID=0003:00001462:00003FA4  (bus:vid:pid, hex)
        let parts: Vec<&str> = line["HID_ID=".len()..].split(':').collect();
        if parts.len() != 3 {
            continue;
        }
        let (Ok(vid), Ok(pid)) = (
            u16::from_str_radix(parts[1], 16),
            u16::from_str_radix(parts[2], 16),
        ) else {
            continue;
        };
        let interface_number = fs::read_to_string(dev.join("../bInterfaceNumber"))
            .ok()
            .and_then(|s| u8::from_str_radix(s.trim(), 16).ok());
        let descriptor = fs::read(dev.join("report_descriptor")).unwrap_or_default();
        let usb_syspath = fs::canonicalize(dev.join("../..")).ok();
        out.push(HidrawInfo {
            node: PathBuf::from("/dev").join(&name),
            vid,
            pid,
            interface_number,
            descriptor,
            usb_syspath,
        });
    }
    out.sort_by(|a, b| a.node.cmp(&b.node));
    out
}

/// Return all hidraw nodes matching VID:PID, optional USB `bInterfaceNumber`,
/// and required HID Report IDs.
pub fn find_all(
    vid: u16,
    pid: u16,
    iface: Option<u8>,
    required_report_ids: &[u8],
) -> Vec<HidrawInfo> {
    enumerate()
        .into_iter()
        .filter(|d| {
            d.vid == vid
                && d.pid == pid
                && iface.is_none_or(|n| d.interface_number == Some(n))
                && descriptor_has_report_ids(&d.descriptor, required_report_ids)
        })
        .collect()
}

/// Find the hidraw node for VID:PID, optionally filtering by USB
/// `bInterfaceNumber` and required HID Report IDs in the report descriptor.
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
                    "no hidraw node for {vid:04x}:{pid:04x} (udev rules installed? device connected?)"
                ),
            )
        })
}

/// Poll for a hidraw node to (re-)enumerate and open it, tolerating the
/// transient `PermissionDenied`/`NotFound` window while systemd-udevd applies
/// `TAG+="uaccess"` rules after a USB reset. When `usb_syspath` is `Some`,
/// only re-opens the device at that exact physical USB port. Always drop the
/// old `Hidraw` handle before calling this.
pub fn wait_and_open_for(
    vid: u16,
    pid: u16,
    iface: Option<u8>,
    required_report_ids: &[u8],
    usb_syspath: Option<&std::path::Path>,
    timeout: Duration,
) -> io::Result<Hidraw> {
    let start = Instant::now();
    loop {
        let matched = find_all(vid, pid, iface, required_report_ids)
            .into_iter()
            .find(|d| usb_syspath.is_none_or(|p| d.usb_syspath.as_deref() == Some(p)))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no hidraw node for {vid:04x}:{pid:04x}"),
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
    fd: OwnedFd,
}

impl Hidraw {
    pub fn open(info: &HidrawInfo) -> io::Result<Self> {
        let cpath = std::ffi::CString::new(info.node.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad device path"))?;
        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    fn poll_until(&self, events: i16, deadline: Instant) -> io::Result<()> {
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            let mut pfd = libc::pollfd {
                fd: self.fd.as_raw_fd(),
                events,
                revents: 0,
            };
            let ms = rem.as_millis().min(i32::MAX as u128) as i32;
            let r = unsafe { libc::poll(&mut pfd, 1, ms) };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "hidraw poll timeout"));
                    }
                    continue;
                }
                return Err(e);
            }
            if r == 0 {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "hidraw poll timeout"));
            }
            if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "hidraw device error/disconnect",
                ));
            }
            return Ok(());
        }
    }
}

impl HidIo for Hidraw {
    /// Each `write()` transmits one discrete HID output report; never slice
    /// and re-issue a short write as a malformed second report.
    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.poll_until(libc::POLLOUT, deadline)?;
            let n = unsafe {
                libc::write(
                    self.fd.as_raw_fd(),
                    buf.as_ptr() as *const libc::c_void,
                    buf.len(),
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "hidraw write timeout"));
                    }
                    continue;
                }
                return Err(e);
            }
            if n as usize != buf.len() {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    format!("short hidraw report write: {n} != {} bytes", buf.len()),
                ));
            }
            return Ok(());
        }
    }

    fn read(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        let deadline = Instant::now() + timeout;
        loop {
            self.poll_until(libc::POLLIN, deadline)?;
            let n = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "hidraw read timeout"));
                    }
                    continue;
                }
                return Err(e);
            }
            return Ok(n as usize);
        }
    }
}

/// Advisory exclusive lock across all 1462:3FA4 (and companion hub) sessions.
/// Held for the lifetime of the returned guard.
pub struct SessionLock {
    _fd: OwnedFd,
}

fn lock_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(dir);
        if p.is_dir() {
            return p.join("msiflash-1462-3fa4.lock");
        }
    }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/msiflash-{uid}-1462-3fa4.lock"))
}

pub fn session_lock() -> io::Result<SessionLock> {
    let path = lock_path();
    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad lock path"))?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "another msiflash session holds the monitor lock",
        ));
    }
    Ok(SessionLock { _fd: fd })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_id_descriptor_parser() {
        // Live 1462:3FA4 Interface 0 report descriptor shape (docs/scaler/protocol.md §2.1)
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