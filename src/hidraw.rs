//! Minimal Linux hidraw transport: sysfs enumeration + open/poll/read/write.
//! No ioctls needed: VID/PID come from the hidraw uevent (HID_ID) and the
//! report descriptor from the HID core's sysfs `report_descriptor` attribute.

use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::time::Duration;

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
    pub descriptor: Vec<u8>,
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
        let descriptor = fs::read(dev.join("report_descriptor")).unwrap_or_default();
        out.push(HidrawInfo {
            node: PathBuf::from("/dev").join(&name),
            vid,
            pid,
            descriptor,
        });
    }
    out
}

/// Find the hidraw node for VID:PID, optionally requiring a report-descriptor
/// prefix (used to pick the scaler ISP interface on the composite MCU).
pub fn find(vid: u16, pid: u16, desc_prefix: Option<&[u8]>) -> io::Result<HidrawInfo> {
    enumerate()
        .into_iter()
        .find(|d| {
            d.vid == vid
                && d.pid == pid
                && desc_prefix.is_none_or(|p| d.descriptor.starts_with(p))
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no hidraw node for {vid:04x}:{pid:04x} (udev rules installed? device connected?)"),
            )
        })
}

/// Poll for a hidraw node to (re-)enumerate after a reset/reboot.
pub fn wait_for(vid: u16, pid: u16, desc_prefix: Option<&[u8]>, timeout: Duration) -> io::Result<HidrawInfo> {
    let start = std::time::Instant::now();
    loop {
        if let Ok(i) = find(vid, pid, desc_prefix) {
            return Ok(i);
        }
        if start.elapsed() >= timeout {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{vid:04x}:{pid:04x} did not re-enumerate within {timeout:?}"),
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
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

    fn poll(&self, events: i16, timeout: Duration) -> io::Result<()> {
        let mut pfd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events,
            revents: 0,
        };
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        let r = unsafe { libc::poll(&mut pfd, 1, ms) };
        if r < 0 {
            return Err(io::Error::last_os_error());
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
        Ok(())
    }
}

impl HidIo for Hidraw {
    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        let mut off = 0;
        while off < buf.len() {
            self.poll(libc::POLLOUT, Duration::from_secs(5))?;
            let n = unsafe {
                libc::write(
                    self.fd.as_raw_fd(),
                    buf[off..].as_ptr() as *const libc::c_void,
                    buf.len() - off,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock {
                    continue;
                }
                return Err(e);
            }
            off += n as usize;
        }
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        self.poll(libc::POLLIN, timeout)?;
        let n = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }
}

/// Advisory exclusive lock across all 1462:3FA4 (and companion hub) sessions.
/// Held for the lifetime of the returned guard.
pub struct SessionLock {
    _fd: OwnedFd,
}

pub fn session_lock() -> io::Result<SessionLock> {
    let path = "/tmp/msiflash-1462-3fa4.lock";
    let cpath = std::ffi::CString::new(path).unwrap();
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC, 0o666) };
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