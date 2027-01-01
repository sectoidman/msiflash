//! VL817 + VL103R Share-SPI backup, inspection, and gated VL103R PD flashing
//! (docs/protocols/vli-vl817-vl103r.md).
//!
//! VL817 hub regions (0x00000..0x1FFFF), Copy B fallback (0x28000..0x2FFFF),
//! unused flash (0x30000..0x3FFFF), chip erase (0xC7), and hub soft replug
//! (0xF6) are hard-blocked at the transport layer: only the 32 KiB VL103R
//! primary slot (0x20000..0x27FFF) is ever writable.

use crate::hidraw;
use crate::models::{self, DetectedMonitor, ModelProfile};
use crate::ui;
use crate::util::{self, be16, err, le16, Result, Sidecar};
use crc::{Algorithm, Crc, CRC_16_USB};
use nusb::transfer::{ControlIn, ControlOut, ControlType, Recipient};
use nusb::{DeviceInfo, MaybeFuture};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const FLASH_SIZE: u32 = 0x40000; // 256 KiB
const CTRL_TIMEOUT: Duration = Duration::from_millis(1000);
const CRC8_ALG: Algorithm<u8> = Algorithm {
    width: 8,
    poly: 0x07,
    init: 0x00,
    refin: false,
    refout: false,
    xorout: 0x00,
    check: 0xF4,
    residue: 0x00,
};
const CRC8: Crc<u8> = Crc::<u8>::new(&CRC8_ALG);
const CRC16USB: Crc<u16> = Crc::<u16>::new(&CRC_16_USB);

pub const PD_PRIMARY: u32 = 0x20000;
pub const PD_FALLBACK: u32 = 0x28000;
pub const PD_SLOT_SIZE: usize = 0x8000;
pub const SECTOR_SIZE: u32 = 0x1000;
/// VL817 hub regions — hard-blocked from any write.
pub const HUB_REGION: (u32, u32) = (0x00000, 0x20000);
pub const BOARD_TAG: &[u8] = b"idh3552_A0______idc0097_ids0021_";

fn sleep_hw(d: Duration) {
    if !cfg!(test) {
        std::thread::sleep(d);
    }
}

/// Hard address fence for VL103R Share-SPI writes: ONLY the 32 KiB primary PD
/// slot (`0x20000..0x28000`) is writable. VL817 hub copies (`0x00000..0x1FFFF`),
/// Copy B fallback (`0x28000..0x2FFFF`), and unused flash (`0x30000..0x3FFFF`)
/// are unconditionally refused before any USB transfer is issued.
pub fn check_pd_write_range(addr: u32, len: u32) -> io::Result<()> {
    let end = addr
        .checked_add(len)
        .ok_or_else(|| err("SPI write address overflow"))?;
    if len == 0 || addr < PD_PRIMARY || end > PD_PRIMARY + PD_SLOT_SIZE as u32 {
        return Err(err(format!(
            "SPI write range {addr:#07x}..{end:#07x} outside allowed VL103R primary PD slot {PD_PRIMARY:#07x}..{:#07x}",
            PD_PRIMARY + PD_SLOT_SIZE as u32
        )));
    }
    Ok(())
}

/// SPI address/opcode encoding for vendor control transfers (§5).
pub fn spi_addr(a: u32, op: u8) -> (u16, u16) {
    let wvalue = (((a >> 8) & 0xFF00) as u16) | op as u16;
    let windex = (((a << 8) & 0xFF00) as u16) | (((a >> 8) & 0xFF) as u16);
    (wvalue, windex)
}

// ---------------------------------------------------------------------------
// Pure format parsers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct HubHeader {
    pub dev_id: u16,
    pub strapping1: u8,
    pub usb3_fw_addr: u32,
    pub usb3_fw_sz: u32,
    pub prev_ptr: u8,
    pub next_ptr: u8,
    pub variant: u8,
    pub crc_ok: bool,
}

/// VL817 32-byte hub header (§4.1); CRC-8 over bytes 0x00..0x1E.
pub fn parse_hub_header(b: &[u8]) -> io::Result<HubHeader> {
    if b.len() != 32 {
        return Err(err("hub header must be 32 bytes"));
    }
    Ok(HubHeader {
        dev_id: be16(&b[0..2]),
        strapping1: b[2],
        usb3_fw_addr: be16(&b[4..6]) as u32 | ((b[0x0C] as u32) << 16),
        usb3_fw_sz: be16(&b[6..8]) as u32 | ((b[0x0D] as u32) << 16),
        prev_ptr: b[0x1C],
        next_ptr: b[0x1D],
        variant: b[0x1E],
        crc_ok: CRC8.checksum(&b[0..31]) == b[31],
    })
}

#[derive(Debug, Clone)]
pub struct PdInfo {
    pub fwver: u32,
    pub vid: u16,
    pub pid: u16,
    pub crc_stored: u16,
    pub crc_calc: u16,
    pub crc_ok: bool,
    pub tag_found: bool,
}

/// Extract the actual 32-byte `idh...` board identity tag from a VL103R PD slot
/// (for diagnostic display in `hub info` when a new monitor model differs).
pub fn extract_idh_tag(slot: &[u8]) -> Option<String> {
    for pos in util::find_all(slot, b"idh") {
        let end = (pos + 32).min(slot.len());
        let cand = &slot[pos..end];
        if cand.len() >= 16 && cand.iter().all(|&b| b.is_ascii_graphic()) {
            return std::str::from_utf8(cand).ok().map(str::to_string);
        }
    }
    None
}

/// VL103R 32 KiB PD slot inspection against an explicit board identity tag.
pub fn pd_info_for(slot: &[u8], board_tag: &[u8]) -> io::Result<PdInfo> {
    if slot.len() != PD_SLOT_SIZE {
        return Err(err("PD slot must be exactly 32 KiB"));
    }
    let calc = CRC16USB.checksum(&slot[0..0x7FFE]);
    let stored = le16(&slot[0x7FFE..0x8000]);
    Ok(PdInfo {
        fwver: util::be32(&slot[0x1003..0x1007]),
        vid: le16(&slot[0x1007..0x1009]),
        pid: le16(&slot[0x1009..0x100B]),
        crc_stored: stored,
        crc_calc: calc,
        crc_ok: calc == stored,
        tag_found: !util::find_all(slot, board_tag).is_empty(),
    })
}

/// VL103R 32 KiB PD slot inspection (§4.2).
pub fn pd_info(slot: &[u8]) -> io::Result<PdInfo> {
    pd_info_for(slot, BOARD_TAG)
}

/// Validate a candidate 32 KiB VL103R update image against an explicit board tag.
pub fn validate_pd_image_for(img: &[u8], board_tag: &[u8]) -> io::Result<PdInfo> {
    let info = pd_info_for(img, board_tag)?;
    if info.vid != 0x2109 || info.pid != 0x0103 {
        return Err(err(format!("PD image VID:PID {:04x}:{:04x} != 2109:0103", info.vid, info.pid)));
    }
    let prefix = (info.fwver >> 24) as u8;
    if prefix != 0x09 && prefix != 0x0A {
        return Err(err("PD image is not a VL103 version prefix (0x09/0x0A)"));
    }
    if !info.crc_ok {
        return Err(err(format!(
            "PD image CRC-16/USB {:04x} != stored {:04x}",
            info.crc_calc, info.crc_stored
        )));
    }
    if !info.tag_found {
        return Err(err("PD image board identity tag not found"));
    }
    Ok(info)
}

/// Validate a candidate 32 KiB VL103R update image (§5.3 step 3).
pub fn validate_pd_image(img: &[u8]) -> io::Result<PdInfo> {
    validate_pd_image_for(img, BOARD_TAG)
}

/// Load a validated 32 KiB VL103R PD payload against an explicit board tag.
pub fn load_pd_payload_for(raw: &[u8], board_tag: &[u8]) -> io::Result<(Vec<u8>, PdInfo, String)> {
    match raw.len() {
        PD_SLOT_SIZE => {
            let info = validate_pd_image_for(raw, board_tag)?;
            Ok((raw.to_vec(), info, "32 KiB VL103R PD image".into()))
        }
        n if n == FLASH_SIZE as usize => {
            let checks = validate_dump_for(raw, board_tag)?;
            if !dump_validated(&checks) {
                return Err(err("256 KiB combined image failed Share-SPI structural/CRC validation"));
            }
            let primary = &raw[PD_PRIMARY as usize..PD_PRIMARY as usize + PD_SLOT_SIZE];
            let fallback = &raw[PD_FALLBACK as usize..PD_FALLBACK as usize + PD_SLOT_SIZE];
            let info = validate_pd_image_for(primary, board_tag)?;
            let fb_info = validate_pd_image_for(fallback, board_tag)?;
            let src = if primary == fallback {
                "32 KiB PD slice @0x20000 from 256 KiB image (VL817 hub ignored)".into()
            } else {
                format!(
                    "32 KiB primary PD @0x20000 from 256 KiB image (fallback @0x28000 is {}; VL817 hub ignored)",
                    fmt_quad(fb_info.fwver)
                )
            };
            Ok((primary.to_vec(), info, src))
        }
        n => Err(err(format!(
            "PD image must be 32 KiB (0x8000) or 256 KiB combined Share-SPI image (0x40000), got {n} bytes"
        ))),
    }
}

/// Load a validated 32 KiB VL103R PD payload (default board tag).
pub fn load_pd_payload(raw: &[u8]) -> io::Result<(Vec<u8>, PdInfo, String)> {
    load_pd_payload_for(raw, BOARD_TAG)
}

/// VL817 BCD version from the full flash image (§4.1).
pub fn hub_bcd_version(image: &[u8], strapping1: u8) -> io::Result<u16> {
    if image.len() < 0x8002 {
        return Err(err("image too short for version lookup"));
    }
    let adr_ofs = be16(&image[0x8000..0x8002]) as usize;
    let at = adr_ofs + 0x2004;
    if at + 2 > image.len() {
        return Err(err("version pointer outside image"));
    }
    Ok(le16(&image[at..at + 2]) | (((strapping1 >> 4) & 0x07) as u16))
}

/// Structural validation of a complete 256 KiB dump against an explicit board tag.
pub fn validate_dump_for(d: &[u8], board_tag: &[u8]) -> io::Result<serde_json::Value> {
    if d.len() != FLASH_SIZE as usize {
        return Err(err("dump must be exactly 256 KiB"));
    }
    let hd1 = parse_hub_header(&d[0..32])?;
    let hd2 = parse_hub_header(&d[0x1000..0x1020])?;
    if hd1.dev_id != 0x0538 || hd2.dev_id != 0x0538 {
        return Err(err("hub header dev_id != 0x0538 (VL817)"));
    }
    let sz = hd1.usb3_fw_sz as usize;
    let a = hd1.usb3_fw_addr as usize;
    let b = hd2.usb3_fw_addr as usize;
    if a + sz > d.len() || b + sz > d.len() {
        return Err(err("hub firmware pointers outside flash"));
    }
    let copies_identical = d[a..a + sz] == d[b..b + sz];
    let pd_a = pd_info_for(&d[PD_PRIMARY as usize..PD_PRIMARY as usize + PD_SLOT_SIZE], board_tag)?;
    let pd_b = pd_info_for(&d[PD_FALLBACK as usize..PD_FALLBACK as usize + PD_SLOT_SIZE], board_tag)?;
    let bcd = hub_bcd_version(d, hd1.strapping1).ok();
    Ok(serde_json::json!({
        "hd1_crc_ok": hd1.crc_ok,
        "hd2_crc_ok": hd2.crc_ok,
        "hd1": format!("{hd1:?}"),
        "hd2": format!("{hd2:?}"),
        "hub_copies_identical": copies_identical,
        "hub_bcd_version": bcd.map(|v| format!("{v:#06x}")),
        "pd_primary": format!("{pd_a:?}"),
        "pd_fallback": format!("{pd_b:?}"),
        "pd_primary_crc_ok": pd_a.crc_ok,
        "pd_fallback_crc_ok": pd_b.crc_ok,
        "unused_region_all_ff": d[0x30000..].iter().all(|&x| x == 0xFF),
    }))
}

pub fn validate_dump(d: &[u8]) -> io::Result<serde_json::Value> {
    validate_dump_for(d, BOARD_TAG)
}

pub fn dump_validated(checks: &serde_json::Value) -> bool {
    checks["hd1_crc_ok"].as_bool() == Some(true)
        && checks["hd2_crc_ok"].as_bool() == Some(true)
        && checks["hub_copies_identical"].as_bool() == Some(true)
        && checks["pd_primary_crc_ok"].as_bool() == Some(true)
        && checks["pd_fallback_crc_ok"].as_bool() == Some(true)
}

// ---------------------------------------------------------------------------
// Topology verification (cross-platform nusb bus_id + port_chain)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct UsbNode {
    index: usize,
    vid: u16,
    pid: u16,
    bus_id: String,
    port_chain: Vec<u8>,
    /// Matches `HidrawInfo::usb_port` (canonical sysfs path on Linux, `0x<location_id>` on macOS).
    port_key: String,
    #[cfg(not(target_os = "linux"))]
    device_version: u16,
}

#[cfg(target_os = "linux")]
fn nusb_port_key(d: &DeviceInfo) -> String {
    fs::canonicalize(d.sysfs_path())
        .unwrap_or_else(|_| d.sysfs_path().to_path_buf())
        .to_string_lossy()
        .into_owned()
}

#[cfg(target_os = "macos")]
fn nusb_port_key(d: &DeviceInfo) -> String {
    format!("{:#010x}", d.location_id())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn nusb_port_key(d: &DeviceInfo) -> String {
    format!("{}:{:?}", d.bus_id(), d.port_chain())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HubLink {
    Usb3Peer,
    Usb2Direct,
}

impl HubLink {
    fn label(self) -> &'static str {
        match self {
            HubLink::Usb3Peer => "VL817 USB3 peer 2109:0817",
            HubLink::Usb2Direct => "VL817 USB2 direct 2109:2817 (no USB3 peer)",
        }
    }

    fn json_label(self) -> &'static str {
        match self {
            HubLink::Usb3Peer => "usb3-peer",
            HubLink::Usb2Direct => "usb2-direct",
        }
    }
}

/// Resolve the physical USB 3.0 companion (`2109:0817`) for `hub2` (`2109:2817`).
/// Returns `Ok(Some(node_index))` for USB3 peer, `Ok(None)` when linked at USB 2.0
/// (falls back directly to `hub2`), or `Err` if a peer link points to a non-0817 device.
#[cfg(target_os = "linux")]
fn resolve_usb3_peer(hub2: &UsbNode, nodes: &[UsbNode]) -> Result<Option<usize>> {
    let peer_link = Path::new(&hub2.port_key).join("port/peer/device");
    match fs::canonicalize(&peer_link) {
        Ok(peer_path) => {
            let want = peer_path.to_string_lossy();
            let hub3 = nodes
                .iter()
                .find(|d| d.port_key == want.as_ref() && d.vid == 0x2109 && d.pid == 0x0817)
                .ok_or_else(|| {
                    err(format!(
                        "USB peer at {} is not VL817 USB3 hub 2109:0817",
                        peer_path.display()
                    ))
                })?;
            Ok(Some(hub3.index))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(err(format!(
            "failed to resolve USB3 companion peer at {} ({e})",
            peer_link.display()
        ))
        .into()),
    }
}

#[cfg(not(target_os = "linux"))]
fn resolve_usb3_peer(hub2: &UsbNode, nodes: &[UsbNode]) -> Result<Option<usize>> {
    // macOS has no sysfs `port/peer/device` symlink: match `2109:0817` by
    // device_version + downstream `port_chain[1..]` suffix (or unique `0817`).
    let suffix = hub2.port_chain.get(1..).unwrap_or(&[]);
    let cands: Vec<&UsbNode> = nodes
        .iter()
        .filter(|d| d.vid == 0x2109 && d.pid == 0x0817 && d.device_version == hub2.device_version)
        .collect();
    let by_suffix: Vec<&UsbNode> = cands
        .iter()
        .copied()
        .filter(|d| d.port_chain.get(1..).unwrap_or(&[]) == suffix)
        .collect();
    if by_suffix.len() == 1 {
        return Ok(Some(by_suffix[0].index));
    }
    if cands.len() == 1 {
        return Ok(Some(cands[0].index));
    }
    if !cands.is_empty() {
        ui::warn("multiple 2109:0817 USB3 hubs present — using monitor's own 2109:2817 USB2 hub directly");
    }
    Ok(None)
}

/// Shared cross-platform USB topology check: the selected monitor's `1462:3FA4`
/// must sit on `required_port` directly under a VL817 USB2 hub (`2109:2817`).
/// Prefers the USB3 companion (`2109:0817`) when resolved, falling back directly
/// to the monitor's own `2109:2817` when linked at USB 2.0.
fn resolve_topology(
    nodes: &[UsbNode],
    mon_port_key: Option<&str>,
    required_port: Option<u8>,
    peer_resolver: impl Fn(&UsbNode, &[UsbNode]) -> Result<Option<usize>>,
) -> Result<(usize, u8, HubLink)> {
    let mon = nodes
        .iter()
        .find(|d| {
            d.vid == 0x1462
                && d.pid == 0x3FA4
                && mon_port_key.is_none_or(|k| d.port_key == k)
        })
        .ok_or_else(|| err("monitor 1462:3fa4 not found on USB"))?;
    let (&port, parent_chain) = mon
        .port_chain
        .split_last()
        .filter(|(_, parent)| !parent.is_empty())
        .ok_or_else(|| err("monitor is not behind a hub — unexpected topology"))?;
    if let Some(req) = required_port {
        if port != req {
            return Err(err(format!("monitor is on hub port {port}, expected Port {req}")).into());
        }
    }
    let hub2 = nodes
        .iter()
        .find(|d| {
            d.vid == 0x2109
                && d.pid == 0x2817
                && d.bus_id == mon.bus_id
                && d.port_chain.as_slice() == parent_chain
        })
        .ok_or_else(|| err("monitor's parent hub is not 2109:2817 — refusing generic VIA access"))?;
    let (target_idx, link) = match peer_resolver(hub2, nodes)? {
        Some(idx) => (idx, HubLink::Usb3Peer),
        None => (hub2.index, HubLink::Usb2Direct),
    };
    if !nodes.iter().any(|d| {
        d.vid == 0x2109
            && d.pid == 0x8817
            && d.bus_id == hub2.bus_id
            && d.port_chain.len() == parent_chain.len() + 1
            && d.port_chain.starts_with(parent_chain)
    }) {
        ui::warn("billboard 2109:8817 not found on companion hub (topology partially confirmed)");
    }
    Ok((target_idx, port, link))
}

// ---------------------------------------------------------------------------
// Device access (mockable vendor control transport + write authorization)
// ---------------------------------------------------------------------------

pub trait HubIo {
    fn ctrl_in(&self, request: u8, value: u16, index: u16, length: u16) -> io::Result<Vec<u8>>;
    fn ctrl_out(&self, request: u8, value: u16, index: u16, data: &[u8]) -> io::Result<()>;
}

impl HubIo for nusb::Device {
    fn ctrl_in(&self, request: u8, value: u16, index: u16, length: u16) -> io::Result<Vec<u8>> {
        let v = self
            .control_in(
                ControlIn {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request,
                    value,
                    index,
                    length,
                },
                CTRL_TIMEOUT,
            )
            .wait()
            .map_err(|e| err(format!("USB control IN: {e}")))?;
        if v.len() != length as usize {
            return Err(err(format!("short control read: {} != {length}", v.len())));
        }
        Ok(v)
    }

    fn ctrl_out(&self, request: u8, value: u16, index: u16, data: &[u8]) -> io::Result<()> {
        self.control_out(
            ControlOut {
                control_type: ControlType::Vendor,
                recipient: Recipient::Device,
                request,
                value,
                index,
                data,
            },
            CTRL_TIMEOUT,
        )
        .wait()
        .map_err(|e| err(format!("USB control OUT: {e}")))
    }
}

/// Private capability token required for all Share-SPI write/erase methods.
pub(crate) struct PdWriteAuth(());

pub struct Hub<T: HubIo = nusb::Device> {
    io: T,
}

impl Hub<nusb::Device> {
    pub fn open_for(mon: &DetectedMonitor) -> Result<(Hub<nusb::Device>, u8, HubLink)> {
        let devices: Vec<DeviceInfo> = nusb::list_devices().wait()?.collect();
        let nodes: Vec<UsbNode> = devices
            .iter()
            .enumerate()
            .map(|(index, d)| UsbNode {
                index,
                vid: d.vendor_id(),
                pid: d.product_id(),
                bus_id: d.bus_id().to_string(),
                port_chain: d.port_chain().to_vec(),
                port_key: nusb_port_key(d),
                #[cfg(not(target_os = "linux"))]
                device_version: d.device_version(),
            })
            .collect();
        let (target_idx, port, link) = resolve_topology(
            &nodes,
            mon.hidraw.usb_port.as_deref(),
            mon.profile.hub_monitor_port,
            resolve_usb3_peer,
        )?;
        let hub = Hub {
            io: devices[target_idx].open().wait()?,
        };
        hub.verify_chip_id()?;
        Ok((hub, port, link))
    }
}

impl<T: HubIo> Hub<T> {
    #[cfg(test)]
    pub(crate) fn from_io(io: T) -> Self {
        Self { io }
    }

    pub fn verify_chip_id(&self) -> io::Result<(u8, u8)> {
        let a = self.reg_read(0xF88E)?;
        let b = self.reg_read(0xF88F)?;
        if a != 0x38 || b != 0x35 {
            return Err(err(format!(
                "chip ID {a:#04x}/{b:#04x} != 38/35 — not the monitor's VL817"
            )));
        }
        Ok((a, b))
    }

    pub fn reg_read(&self, r: u16) -> io::Result<u8> {
        Ok(self.io.ctrl_in((r >> 8) as u8, r & 0xFF, 0, 1)?[0])
    }

    pub fn rdsr(&self) -> io::Result<u8> {
        Ok(self.io.ctrl_in(0xC1, 0x0005, 0, 1)?[0])
    }

    /// SPI Read Flash ID (`RDID`, 0x9F, wLength=4 per docs/usb-c-hub/protocol.md §5.1).
    pub fn jedec(&self) -> io::Result<Vec<u8>> {
        let (v, i) = spi_addr(0, 0x9F);
        self.io.ctrl_in(0xC4, v, i, 4)
    }

    pub fn spi_read(&self, addr: u32, len: u8) -> io::Result<Vec<u8>> {
        if len == 0 || len > 64 || addr + len as u32 > FLASH_SIZE {
            return Err(err("SPI read out of bounds"));
        }
        let (v, i) = spi_addr(addr, 0x03);
        self.io.ctrl_in(0xC4, v, i, len as u16)
    }

    pub fn read_range(&self, base: u32, len: usize) -> io::Result<Vec<u8>> {
        if len == 0 || base as usize + len > FLASH_SIZE as usize {
            return Err(err("SPI read_range out of bounds"));
        }
        let mut out = Vec::with_capacity(len);
        let mut off = 0usize;
        while off < len {
            let chunk = (len - off).min(64) as u8;
            out.extend_from_slice(&self.spi_read(base + off as u32, chunk)?);
            off += chunk as usize;
        }
        Ok(out)
    }

    pub fn read_full(&self) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(FLASH_SIZE as usize);
        let pb = ui::bytes_bar(FLASH_SIZE as u64, "Share-SPI");
        for addr in (0..FLASH_SIZE).step_by(64) {
            out.extend_from_slice(&self.spi_read(addr, 64)?);
            pb.inc(64);
        }
        pb.finish_and_clear();
        Ok(out)
    }

    // --- Gated primary-PD write primitives (§5.2) ----------------------------
    // Chip erase (0xC7) and hub soft replug (0xF6) are intentionally omitted.

    fn spi_wren(&self, _auth: &PdWriteAuth) -> io::Result<()> {
        self.io.ctrl_out(0xD1, 0x0006, 0x0000, &[])
    }

    fn spi_wrsr_zero(&self, _auth: &PdWriteAuth) -> io::Result<()> {
        self.io.ctrl_out(0xD1, 0x0001, 0x0000, &[0x00])?;
        sleep_hw(Duration::from_millis(100));
        Ok(())
    }

    fn wait_spi_idle(&self) -> io::Result<()> {
        let mut idle = 0u32;
        for _ in 0..40 {
            if (self.rdsr()? & 0x03) == 0 {
                idle += 1;
                if idle >= 2 {
                    return Ok(());
                }
            } else {
                idle = 0;
            }
            sleep_hw(Duration::from_millis(500));
        }
        Err(err("timed out waiting for Share-SPI flash idle (RDSR & 0x03 == 0)"))
    }

    /// Erase one 4 KiB sector inside `0x20000..0x27FFF`, poll idle twice, and
    /// read back all 4,096 bytes confirming every byte is `0xFF` (§5.3 step 4).
    pub(crate) fn spi_erase_sector(&self, auth: &PdWriteAuth, addr: u32) -> io::Result<()> {
        if !addr.is_multiple_of(SECTOR_SIZE) {
            return Err(err(format!("sector erase address {addr:#07x} is not 4 KiB aligned")));
        }
        check_pd_write_range(addr, SECTOR_SIZE)?;
        self.spi_wren(auth)?;
        self.spi_wrsr_zero(auth)?;
        self.spi_wren(auth)?;
        let (v, i) = spi_addr(addr, 0x20);
        self.io.ctrl_out(0xD4, v, i, &[])?;
        self.wait_spi_idle()?;
        let rb = self.read_range(addr, SECTOR_SIZE as usize)?;
        if rb.iter().any(|&b| b != 0xFF) {
            return Err(err(format!("sector {addr:#07x} not fully erased to 0xFF")));
        }
        Ok(())
    }

    /// Program one 1..64 B chunk inside `0x20000..0x27FFF` (no 256 B page wrap),
    /// sleep 2 ms, read back immediately, and byte-compare (§5.2 & §5.3 step 5).
    pub(crate) fn spi_program_chunk(
        &self,
        auth: &PdWriteAuth,
        addr: u32,
        data: &[u8],
    ) -> io::Result<()> {
        if data.is_empty() || data.len() > 64 {
            return Err(err("SPI page program chunk must be 1..=64 bytes"));
        }
        check_pd_write_range(addr, data.len() as u32)?;
        if addr / 256 != (addr + data.len() as u32 - 1) / 256 {
            return Err(err(format!(
                "SPI chunk at {addr:#07x} ({} B) crosses a 256 B page boundary",
                data.len()
            )));
        }
        self.spi_wren(auth)?;
        let (v, i) = spi_addr(addr, 0x02);
        self.io.ctrl_out(0xD4, v, i, data)?;
        // GD25Q20C datasheet max tPP = 3.0 ms (typical 0.7 ms).
        sleep_hw(Duration::from_millis(4));
        let rb = self.spi_read(addr, data.len() as u8)?;
        if rb != data {
            return Err(err(format!(
                "SPI read-back mismatch at {addr:#07x} after page program"
            )));
        }
        Ok(())
    }
}

fn fmt_quad(v: u32) -> String {
    format!(
        "{}.{}.{}.{} ({v:#010x})",
        v >> 24,
        (v >> 16) & 0xFF,
        (v >> 8) & 0xFF,
        v & 0xFF
    )
}

fn backup_with_hub<T: HubIo>(
    hub: &Hub<T>,
    profile: &ModelProfile,
    port: u8,
    link: HubLink,
    out: &Path,
) -> Result<(Vec<u8>, Sidecar)> {
    let sidecar_path = util::append_ext(out, ".json");
    for p in [out, &sidecar_path] {
        if p.exists() {
            return Err(err(format!("refusing to overwrite existing {}", p.display())).into());
        }
    }
    let sp = ui::spinner("Verifying VL817 SPI flash identity & status…");
    let rdsr = hub.rdsr()?;
    if rdsr & 0x03 != 0 {
        return Err(err(format!("SPI status {rdsr:#04x} busy — another operation in progress?")).into());
    }
    let jedec = hub.jedec()?;
    if jedec[..2] != [0xC8, 0x40] {
        return Err(err(format!("SPI JEDEC {:02x?} != GD25Q20C prefix C8 40", jedec)).into());
    }
    sp.finish();
    let dump = hub.read_full()?;
    let mut checks = validate_dump_for(&dump, profile.hub_board_tag)?;
    checks["model"] = serde_json::json!(profile.slug);
    checks["monitor_hub_port"] = serde_json::json!(port);
    checks["hub_link"] = serde_json::json!(link.json_label());
    checks["chip_id"] = serde_json::json!([0x38, 0x35]);
    checks["jedec"] = serde_json::json!(util::hex(&jedec));
    checks["rdsr"] = serde_json::json!(rdsr);
    let validated = dump_validated(&checks);
    let sidecar = Sidecar::new("vl817-vl103r-share-spi", &dump, validated, checks);
    util::write_new(out, &dump)?;
    util::write_new(&sidecar_path, serde_json::to_vec_pretty(&sidecar)?.as_slice())?;
    let status = if validated {
        ui::badge_ok("validated (both hub & PD copies verified)")
    } else {
        ui::badge_err("validation FAILED — inspect sidecar")
    };
    ui::card(
        "VL817 + VL103R · Share-SPI Backup",
        &[
            ("Model", profile.retail_name.to_string()),
            ("Topology", format!("1462:3fa4 on 2109:2817 Port {port}  ·  {}", link.label())),
            ("Output", ui::bold(out.display())),
            ("Sidecar", sidecar_path.display().to_string()),
            ("Size", format!("{} bytes (256 KiB)", ui::commas(dump.len()))),
            ("SHA-256", ui::accent(&sidecar.sha256)),
            ("SPI Flash", format!("JEDEC {}  RDSR {rdsr:#04x}", ui::hex_spaced(&jedec))),
            ("Status", status),
        ],
    );
    if validated {
        Ok((dump, sidecar))
    } else {
        Err(err("backup saved but validation FAILED — see sidecar; do not authorize writes").into())
    }
}

pub fn backup(out: Option<&Path>, serial_opt: Option<&str>) -> Result<()> {
    let out = out.map(Path::to_path_buf).unwrap_or_else(default_backup_path);
    let sidecar_path = util::append_ext(&out, ".json");
    for p in [&out, &sidecar_path] {
        if p.exists() {
            return Err(err(format!("refusing to overwrite existing {}", p.display())).into());
        }
    }
    let _lock = hidraw::session_lock()?;
    let mon = models::select_monitor(serial_opt)?;
    let sp = ui::spinner("Verifying VL817 USB topology…");
    let (hub, port, link) = Hub::open_for(&mon)?;
    sp.finish();
    backup_with_hub(&hub, mon.profile, port, link, &out)?;
    Ok(())
}

pub fn info(serial_opt: Option<&str>) -> Result<()> {
    let _lock = hidraw::session_lock()?;
    let mon = models::select_monitor(serial_opt)?;
    let _sig = util::defer_interrupts(util::InterruptMode::Lockout);
    let sp = ui::spinner("Reading VL817 registers, headers & VL103R PD slots…");
    let (hub, port, link) = Hub::open_for(&mon)?;
    let id_e = hub.reg_read(0xF88E)?;
    let id_f = hub.reg_read(0xF88F)?;
    let rdsr = hub.rdsr()?;
    let jedec = hub.jedec()?;
    let hd1 = parse_hub_header(&hub.spi_read(0x00000, 32)?)?;
    let hd2 = parse_hub_header(&hub.spi_read(0x01000, 32)?)?;
    let mut pd_slots = Vec::new();
    for (name, base) in [("PD Primary", PD_PRIMARY), ("PD Fallback", PD_FALLBACK)] {
        let mut slot = Vec::with_capacity(PD_SLOT_SIZE);
        for off in (0..PD_SLOT_SIZE as u32).step_by(64) {
            slot.extend_from_slice(&hub.spi_read(base + off, 64)?);
        }
        let info = pd_info_for(&slot, mon.profile.hub_board_tag)?;
        let actual_tag = extract_idh_tag(&slot);
        pd_slots.push((name, base, info, actual_tag));
    }
    sp.finish();

    let crc_badge = |ok: bool| if ok { ui::badge_ok("CRC") } else { ui::badge_err("CRC") };
    let mut rows = vec![
        ("Model", mon.profile.retail_name.to_string()),
        ("Topology", format!("1462:3fa4 on 2109:2817 Port {port}  ·  {}", link.label())),
        ("Chip ID", format!("0xF88E={id_e:#04x}  0xF88F={id_f:#04x}  {}", ui::dim("(VL817)"))),
        ("SPI Flash", format!("JEDEC {}  {}  RDSR={rdsr:#04x}", ui::hex_spaced(&jedec), ui::dim("(GD25Q20C)"))),
        (
            "HD1 @0x00000",
            format!(
                "dev={:#06x}  fw@{:#07x}+{:#x}  next={:#04x}  {}",
                hd1.dev_id, hd1.usb3_fw_addr, hd1.usb3_fw_sz, hd1.next_ptr, crc_badge(hd1.crc_ok)
            ),
        ),
        (
            "HD2 @0x01000",
            format!(
                "dev={:#06x}  fw@{:#07x}+{:#x}  prev={:#04x}  {}",
                hd2.dev_id, hd2.usb3_fw_addr, hd2.usb3_fw_sz, hd2.prev_ptr, crc_badge(hd2.crc_ok)
            ),
        ),
    ];
    for (name, base, p, actual_tag) in pd_slots {
        let tag = if p.tag_found {
            ui::badge_ok("tag")
        } else if let Some(t) = actual_tag {
            ui::badge_warn(&format!("tag={t}"))
        } else {
            ui::badge_err("tag")
        };
        rows.push((
            name,
            format!(
                "@{base:#07x}  {}  crc={:#06x} {}  {tag}",
                ui::accent(fmt_quad(p.fwver)),
                p.crc_calc,
                crc_badge(p.crc_ok)
            ),
        ));
    }
    ui::card("VL817 + VL103R · USB-C Hub & PD", &rows);
    ui::note("Update primary PD slot (0x20000..0x27FFF) with `msiflash hub flash <image>` (auto-backs up first)");
    Ok(())
}

pub fn check_image(path: &Path) -> Result<()> {
    let raw = fs::read(path)?;
    let (payload, p, src) = load_pd_payload_for(&raw, BOARD_TAG)?;
    ui::card(
        "VL103R · PD Image Validation",
        &[
            ("File", ui::bold(path.display())),
            ("Target Model", "MSI MPG 272URX QD-OLED  /  MSI MPG 322URX QD-OLED".into()),
            ("Source", src),
            ("Payload", format!("{} bytes (32 KiB)", ui::commas(payload.len()))),
            ("Version", ui::accent(fmt_quad(p.fwver))),
            ("VID:PID", format!("{:04x}:{:04x}", p.vid, p.pid)),
            ("CRC-16/USB", format!("{:#06x}  {}", p.crc_calc, ui::badge_ok("matches stored"))),
            ("Board Tag", ui::badge_ok("present")),
        ],
    );
    Ok(())
}

pub(crate) struct PdFlashOutcome {
    pub prev_primary: Option<u32>,
    pub new_primary: PdInfo,
    pub fallback_ver: u32,
}

/// Core §5.3 VL103R primary-slot update sequence over any `HubIo` (separated so
/// offline mock tests exercise the exact erase/chunk-order/verify/fence logic).
pub(crate) fn flash_pd_session<T: HubIo>(
    hub: &Hub<T>,
    payload: &[u8],
    auth: &PdWriteAuth,
) -> io::Result<PdFlashOutcome> {
    let target_meta = validate_pd_image(payload)?;

    let sp = ui::spinner("Verifying VL817 chip ID, GD25Q20C flash & Copy B fallback…");
    hub.verify_chip_id()?;
    let rdsr = hub.rdsr()?;
    if rdsr & 0x03 != 0 {
        return Err(err(format!("SPI status {rdsr:#04x} busy — another operation in progress?")));
    }
    let jedec = hub.jedec()?;
    if jedec[..2] != [0xC8, 0x40] {
        return Err(err(format!("SPI JEDEC {:02x?} != GD25Q20C prefix C8 40", jedec)));
    }
    // Step 2: Copy B fallback (0x28000..0x2FFFF) must be valid before any erase.
    let fallback_before = hub.read_range(PD_FALLBACK, PD_SLOT_SIZE)?;
    let fallback_info = validate_pd_image(&fallback_before).map_err(|e| {
        err(format!(
            "live Copy B fallback @0x28000 failed validation ({e}) — refusing primary-slot erase"
        ))
    })?;
    let primary_before = hub.read_range(PD_PRIMARY, PD_SLOT_SIZE)?;
    let prev_primary = pd_info(&primary_before).ok().filter(|p| p.crc_ok).map(|p| p.fwver);
    // Snapshot VL817 hub region (0x00000..0x1FFFF) for post-write invariance check.
    let hub_before = hub.read_range(HUB_REGION.0, (HUB_REGION.1 - HUB_REGION.0) as usize)?;
    sp.finish();

    // Step 4: erase eight 4 KiB sectors across 0x20000..0x27FFF.
    let pb_e = ui::steps_bar(8, "Erase PD");
    let erase_res = (|| -> io::Result<()> {
        for s in 0..8u32 {
            let addr = PD_PRIMARY + s * SECTOR_SIZE;
            pb_e.set_message(format!("sector {addr:#07x}"));
            hub.spi_erase_sector(auth, addr)?;
            pb_e.inc(1);
        }
        Ok(())
    })();
    pb_e.finish_and_clear();
    erase_res?;

    // Step 5: program 512 x 64 B chunks — chunks 1..511 FIRST, chunk 0 LAST.
    let pb_w = ui::bytes_bar(PD_SLOT_SIZE as u64, "Write PD");
    let write_res = (|| -> io::Result<()> {
        for idx in (1..512usize).chain(std::iter::once(0usize)) {
            let off = idx * 64;
            hub.spi_program_chunk(auth, PD_PRIMARY + off as u32, &payload[off..off + 64])?;
            pb_w.inc(64);
        }
        Ok(())
    })();
    pb_w.finish_and_clear();
    write_res?;

    // Step 7: full post-write verification of primary PD, VL817 hub, and Copy B fallback.
    let sp_v = ui::spinner("Verifying primary PD slot & confirming VL817 hub / fallback untouched…");
    let primary_after = hub.read_range(PD_PRIMARY, PD_SLOT_SIZE)?;
    if primary_after != payload {
        return Err(err("post-write primary PD slot read-back differs from payload"));
    }
    let new_primary = validate_pd_image(&primary_after)?;
    if new_primary.fwver != target_meta.fwver || new_primary.crc_calc != target_meta.crc_calc {
        return Err(err("post-write primary PD metadata/CRC mismatch"));
    }
    let hub_after = hub.read_range(HUB_REGION.0, (HUB_REGION.1 - HUB_REGION.0) as usize)?;
    if hub_after != hub_before {
        return Err(err("CRITICAL: VL817 hub region 0x00000..0x1FFFF changed unexpectedly"));
    }
    let fallback_after = hub.read_range(PD_FALLBACK, PD_SLOT_SIZE)?;
    if fallback_after != fallback_before {
        return Err(err("CRITICAL: Copy B fallback 0x28000..0x2FFFF changed unexpectedly"));
    }
    sp_v.finish();

    Ok(PdFlashOutcome {
        prev_primary,
        new_primary,
        fallback_ver: fallback_info.fwver,
    })
}

fn default_backup_path() -> PathBuf {
    util::default_backup_path("vl103r_backup", &[".json"])
}

fn verify_existing_backup(backup_path: &Path, profile: &ModelProfile) -> Result<()> {
    let backup = fs::read(backup_path)?;
    if backup.len() != FLASH_SIZE as usize {
        return Err(err("backup must be a 256 KiB Share-SPI dump").into());
    }
    let sidecar_path = util::append_ext(backup_path, ".json");
    let sidecar: Sidecar = serde_json::from_slice(&fs::read(&sidecar_path).map_err(|e| {
        err(format!(
            "verified backup sidecar {} missing ({e}) — run `msiflash hub backup` or omit --backup to auto-save one",
            sidecar_path.display()
        ))
    })?)?;
    if !sidecar.validated || sidecar.sha256 != util::sha256_hex(&backup) {
        return Err(err("backup sidecar is not validated or SHA-256 does not match").into());
    }
    if let Some(m) = sidecar.checks.get("model").and_then(|v| v.as_str()) {
        if m != profile.slug {
            return Err(err(format!(
                "backup sidecar is for model {m}, not connected model {}",
                profile.slug
            ))
            .into());
        }
    }
    if !dump_validated(&validate_dump_for(&backup, profile.hub_board_tag)?) {
        return Err(err("backup dump failed structural/CRC validation").into());
    }
    Ok(())
}

pub fn flash_pd(
    image_path: &Path,
    backup_opt: Option<&Path>,
    serial_opt: Option<&str>,
    yes: bool,
) -> Result<()> {
    // Offline gate 1: validate 32 KiB PD payload before touching USB.
    let raw = fs::read(image_path)?;
    let (payload, meta, src) = load_pd_payload_for(&raw, BOARD_TAG)?;
    let payload_sha = util::sha256_hex(&payload);

    // Offline gate 2: check --backup overwrite refusal before locking/probing USB.
    if let Some(p) = backup_opt {
        if !p.exists() && util::append_ext(p, ".json").exists() {
            return Err(err(format!(
                "refusing to overwrite existing sidecar {}",
                util::append_ext(p, ".json").display()
            ))
            .into());
        }
    }

    let _lock = hidraw::session_lock()?;
    let mon = models::select_monitor(serial_opt)?;
    // Re-check payload tag against the detected monitor's profile.
    validate_pd_image_for(&payload, mon.profile.hub_board_tag)?;

    let (backup_path, take_backup, backup_row) = match backup_opt {
        Some(p) if p.exists() => {
            verify_existing_backup(p, mon.profile)?;
            (
                p.to_path_buf(),
                false,
                format!("{}  {}", p.display(), ui::badge_ok("existing verified")),
            )
        }
        Some(p) => (
            p.to_path_buf(),
            true,
            format!("{}  (will save verified 256 KiB dump first)", p.display()),
        ),
        None => {
            let p = default_backup_path();
            (
                p.clone(),
                true,
                format!("{}  (will auto-save verified 256 KiB dump first)", p.display()),
            )
        }
    };

    ui::confirm_card(
        yes,
        "FLASH",
        "Gated Operation · VL103R USB-C PD Flash",
        &[
            ("Model", mon.profile.retail_name.to_string()),
            ("Image", format!("{}  ({})", ui::bold(image_path.display()), src)),
            ("Payload", format!("{}  ·  CRC {:#06x}  {}", ui::accent(fmt_quad(meta.fwver)), meta.crc_calc, ui::badge_ok("valid"))),
            ("SHA-256", payload_sha),
            ("Target", "0x20000..0x27FFF primary PD slot ONLY (VL817 hub & Copy B fallback untouched)".into()),
            ("Backup", backup_row),
            ("Reload", "Full AC power cycle required afterwards (no USB soft replug 0xF6)".into()),
        ],
    )?;

    let sp_open = ui::spinner("Verifying VL817 USB topology & chip ID…");
    let (hub, port, link) = Hub::open_for(&mon)?;
    sp_open.finish();
    if take_backup {
        backup_with_hub(&hub, mon.profile, port, link, &backup_path)?;
    }
    let _sig = util::defer_interrupts(util::InterruptMode::Lockout);
    let out = match flash_pd_session(&hub, &payload, &PdWriteAuth(())) {
        Ok(v) => v,
        Err(e) => {
            if take_backup {
                ui::note(&format!(
                    "verified 256 KiB backup is saved at {} — pass `--backup {}` on retry to skip re-dumping",
                    backup_path.display(),
                    backup_path.display()
                ));
            }
            return Err(e.into());
        }
    };
    let prev = out
        .prev_primary
        .map(fmt_quad)
        .unwrap_or_else(|| "unknown".into());
    ui::card(
        "VL103R · USB-C PD Flash Complete",
        &[
            ("Model", mon.profile.retail_name.to_string()),
            ("Topology", format!("1462:3fa4 on 2109:2817 Port {port}  ·  {}", link.label())),
            ("Primary PD", format!("{prev}  ->  {}", ui::accent(fmt_quad(out.new_primary.fwver)))),
            ("CRC-16/USB", format!("{:#06x}  {}", out.new_primary.crc_calc, ui::badge_ok("verified byte-for-byte"))),
            ("VL817 Hub", ui::badge_ok("0x00000..0x1FFFF unchanged (0 byte diffs)")),
            ("Fallback PD", ui::badge_ok(&format!("0x28000..0x2FFFF unchanged ({})", fmt_quad(out.fallback_ver)))),
            ("Backup", backup_path.display().to_string()),
            ("Next Step", "Perform a full AC power cycle of the monitor so VL103R reloads from 0x20000".into()),
        ],
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::symlink;

    fn mk_node(index: usize, vid: u16, pid: u16, bus: &str, chain: &[u8], key: &str) -> UsbNode {
        UsbNode {
            index,
            vid,
            pid,
            bus_id: bus.into(),
            port_chain: chain.to_vec(),
            port_key: key.into(),
            #[cfg(not(target_os = "linux"))]
            device_version: 0x0833,
        }
    }

    #[test]
    fn nusb_topology_pairs_xhci_peers_pins_monitors_and_falls_back_to_usb2() {
        // Real xHCI layout: USB2 hub bus 001 [2, 1] <-> USB3 hub bus 002 [9, 1],
        // plus an unrelated third-party VIA USB3 hub at bus 002 [2, 1] that must NOT match.
        let nodes = vec![
            mk_node(0, 0x2109, 0x2817, "001", &[2, 1], "hub2-a"),
            mk_node(1, 0x2109, 0x0817, "002", &[9, 1], "hub3-a"),
            mk_node(2, 0x1462, 0x3FA4, "001", &[2, 1, 4], "mon-a"),
            mk_node(3, 0x2109, 0x8817, "001", &[2, 1, 5], "bb-a"),
            mk_node(4, 0x2109, 0x0817, "002", &[2, 1], "hub3-unrelated"),
            // Second monitor on a different port
            mk_node(5, 0x2109, 0x2817, "001", &[3, 1], "hub2-b"),
            mk_node(6, 0x2109, 0x0817, "002", &[4, 1], "hub3-b"),
            mk_node(7, 0x1462, 0x3FA4, "001", &[3, 1, 2], "mon-b"),
        ];
        let peer = |h2: &UsbNode, _: &[UsbNode]| -> Result<Option<usize>> {
            match h2.port_key.as_str() {
                "hub2-a" => Ok(Some(1)),
                "hub2-b" => Ok(Some(6)),
                _ => Ok(None),
            }
        };

        let (idx, port, link) = resolve_topology(&nodes, Some("mon-a"), Some(4), peer).unwrap();
        assert_eq!((idx, port, link), (1, 4, HubLink::Usb3Peer));

        // Pinning mon-b enforces port 4 when required, and resolves hub3-b when port is relaxed
        assert!(resolve_topology(&nodes, Some("mon-b"), Some(4), peer).is_err());
        let (idx2, port2, link2) = resolve_topology(&nodes, Some("mon-b"), None, peer).unwrap();
        assert_eq!((idx2, port2, link2), (6, 2, HubLink::Usb3Peer));

        // No USB3 peer -> falls back to the monitor's own 2109:2817 (index 0), never index 4
        let (idx_u2, port_u2, link_u2) =
            resolve_topology(&nodes, Some("mon-a"), Some(4), |_, _| Ok(None)).unwrap();
        assert_eq!((idx_u2, port_u2, link_u2), (0, 4, HubLink::Usb2Direct));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn macos_usb3_peer_matches_unique_and_falls_back_when_ambiguous() {
        let single_usb3 = vec![
            mk_node(0, 0x2109, 0x2817, "01", &[2, 1], "0x01210000"),
            mk_node(1, 0x2109, 0x0817, "02", &[9, 1], "0x02910000"),
        ];
        assert_eq!(resolve_usb3_peer(&single_usb3[0], &single_usb3).unwrap(), Some(1));
        let ambiguous = vec![
            mk_node(0, 0x2109, 0x2817, "01", &[2, 1], "0x01210000"),
            mk_node(1, 0x2109, 0x0817, "02", &[9, 1], "0x02910000"),
            mk_node(2, 0x2109, 0x0817, "02", &[4, 1], "0x02410000"),
        ];
        assert_eq!(resolve_usb3_peer(&ambiguous[0], &ambiguous).unwrap(), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_sysfs_peer_symlink_validates_and_refuses_bogus_peer() {
        let tmp = std::env::temp_dir().join(format!("msiflash-usb-peer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let hub2 = tmp.join("1-2.1");
        let hub3 = tmp.join("2-9.1");
        let bogus = tmp.join("2-9.9");
        fs::create_dir_all(hub2.join("port/peer")).unwrap();
        fs::create_dir_all(&hub3).unwrap();
        fs::create_dir_all(&bogus).unwrap();
        symlink(&hub3, hub2.join("port/peer/device")).unwrap();

        let h2_key = fs::canonicalize(&hub2).unwrap().to_string_lossy().into_owned();
        let h3_key = fs::canonicalize(&hub3).unwrap().to_string_lossy().into_owned();
        let nodes = vec![
            mk_node(0, 0x2109, 0x2817, "001", &[2, 1], &h2_key),
            mk_node(1, 0x2109, 0x0817, "002", &[9, 1], &h3_key),
        ];
        assert_eq!(resolve_usb3_peer(&nodes[0], &nodes).unwrap(), Some(1));

        // Missing peer symlink -> USB2 fallback (Ok(None))
        fs::remove_file(hub2.join("port/peer/device")).unwrap();
        assert_eq!(resolve_usb3_peer(&nodes[0], &nodes).unwrap(), None);

        // Peer symlink pointing to non-0817 device -> Err
        symlink(&bogus, hub2.join("port/peer/device")).unwrap();
        assert!(resolve_usb3_peer(&nodes[0], &nodes).is_err());
        let _ = fs::remove_dir_all(&tmp);
    }

    // --- Offline mock GD25Q20C + VL817 Share-SPI simulator -------------------

    struct MockHub {
        flash: std::cell::RefCell<Vec<u8>>,
        wel: std::cell::Cell<bool>,
        ops: std::cell::RefCell<Vec<(u8, u16, u16, usize)>>,
        prog_addrs: std::cell::RefCell<Vec<u32>>,
        corrupt_chunk_addr: Option<u32>,
    }

    impl MockHub {
        fn new(flash: Vec<u8>) -> Self {
            assert_eq!(flash.len(), FLASH_SIZE as usize);
            Self {
                flash: std::cell::RefCell::new(flash),
                wel: std::cell::Cell::new(false),
                ops: std::cell::RefCell::new(Vec::new()),
                prog_addrs: std::cell::RefCell::new(Vec::new()),
                corrupt_chunk_addr: None,
            }
        }

        fn decode_addr(value: u16, index: u16) -> u32 {
            (((value & 0xFF00) as u32) << 8)
                | (((index & 0x00FF) as u32) << 8)
                | (((index & 0xFF00) as u32) >> 8)
        }
    }

    impl HubIo for MockHub {
        fn ctrl_in(&self, req: u8, val: u16, idx: u16, len: u16) -> io::Result<Vec<u8>> {
            match (req, val, idx, len) {
                (0xF8, 0x8E, 0, 1) => Ok(vec![0x38]),
                (0xF8, 0x8F, 0, 1) => Ok(vec![0x35]),
                (0xC1, 0x0005, 0, 1) => Ok(vec![if self.wel.get() { 0x02 } else { 0x00 }]),
                (0xC4, 0x009F, 0, 4) => Ok(vec![0xC8, 0x40, 0x12, 0x00]),
                (0xC4, v, i, l) if (v & 0xFF) == 0x03 => {
                    let a = Self::decode_addr(v, i) as usize;
                    Ok(self.flash.borrow()[a..a + l as usize].to_vec())
                }
                _ => Err(err(format!("unexpected ctrl_in {req:#x} {val:#x} {idx:#x} {len}"))),
            }
        }

        fn ctrl_out(&self, req: u8, val: u16, idx: u16, data: &[u8]) -> io::Result<()> {
            self.ops.borrow_mut().push((req, val, idx, data.len()));
            assert_ne!(req, 0xF6, "hub soft replug 0xF6 must never be emitted");
            match (req, val, idx) {
                (0xD1, 0x0006, 0) => {
                    self.wel.set(true);
                    Ok(())
                }
                (0xD1, 0x0001, 0) => {
                    assert!(self.wel.get(), "WRSR requires prior WREN");
                    assert_eq!(data, &[0x00]);
                    self.wel.set(false);
                    Ok(())
                }
                (0xD4, v, i) if (v & 0xFF) == 0x20 => {
                    assert!(self.wel.get(), "SE 0x20 requires prior WREN");
                    let a = Self::decode_addr(v, i);
                    assert!(a >= PD_PRIMARY && a + SECTOR_SIZE <= PD_PRIMARY + PD_SLOT_SIZE as u32);
                    self.flash.borrow_mut()[a as usize..(a + SECTOR_SIZE) as usize].fill(0xFF);
                    self.wel.set(false);
                    Ok(())
                }
                (0xD4, v, i) if (v & 0xFF) == 0x02 => {
                    assert!(self.wel.get(), "PP 0x02 requires prior WREN");
                    let a = Self::decode_addr(v, i);
                    assert!(a >= PD_PRIMARY && a + data.len() as u32 <= PD_PRIMARY + PD_SLOT_SIZE as u32);
                    self.prog_addrs.borrow_mut().push(a);
                    let mut f = self.flash.borrow_mut();
                    for (k, &b) in data.iter().enumerate() {
                        // Real NOR flash can only clear 1 -> 0 bits.
                        f[a as usize + k] &= b;
                    }
                    if self.corrupt_chunk_addr == Some(a) {
                        f[a as usize] ^= 0xFF;
                    }
                    self.wel.set(false);
                    Ok(())
                }
                _ => Err(err(format!("unexpected ctrl_out {req:#x} {val:#x} {idx:#x}"))),
            }
        }
    }

    fn make_valid_pd(fwver: u32, fill: u8) -> Vec<u8> {
        let mut s = vec![fill; PD_SLOT_SIZE];
        s[0x1003..0x1007].copy_from_slice(&fwver.to_be_bytes());
        s[0x1007..0x1009].copy_from_slice(&0x2109u16.to_le_bytes());
        s[0x1009..0x100B].copy_from_slice(&0x0103u16.to_le_bytes());
        s[0x2000..0x2000 + BOARD_TAG.len()].copy_from_slice(BOARD_TAG);
        let crc = CRC16USB.checksum(&s[..0x7FFE]);
        s[0x7FFE..0x8000].copy_from_slice(&crc.to_le_bytes());
        s
    }

    fn make_full_flash(pd_a: &[u8], pd_b: &[u8]) -> Vec<u8> {
        let mut f = vec![0xFFu8; FLASH_SIZE as usize];
        // Minimal valid HD1 @0x00000 and HD2 @0x01000 pointing to identical hub copies
        let mk_hdr = |addr: u32, prev: u8, next: u8| {
            let mut h = [0u8; 32];
            h[0..2].copy_from_slice(&0x0538u16.to_be_bytes());
            h[2] = 0x30;
            h[4..6].copy_from_slice(&(addr as u16).to_be_bytes());
            h[6..8].copy_from_slice(&0x0100u16.to_be_bytes());
            h[0x0C] = (addr >> 16) as u8;
            h[0x1C] = prev;
            h[0x1D] = next;
            h[0x1E] = 0x02;
            h[31] = CRC8.checksum(&h[..31]);
            h
        };
        f[0..32].copy_from_slice(&mk_hdr(0x02000, 0xFF, 0x80));
        f[0x1000..0x1020].copy_from_slice(&mk_hdr(0x10000, 0x00, 0xFF));
        for k in 0..0x0100 {
            f[0x02000 + k] = (k & 0xFF) as u8;
            f[0x10000 + k] = (k & 0xFF) as u8;
        }
        f[PD_PRIMARY as usize..PD_PRIMARY as usize + PD_SLOT_SIZE].copy_from_slice(pd_a);
        f[PD_FALLBACK as usize..PD_FALLBACK as usize + PD_SLOT_SIZE].copy_from_slice(pd_b);
        f
    }

    #[test]
    fn pd_write_fence_blocks_hub_fallback_and_unused() {
        let pd = make_valid_pd(0x0A970621, 0xA5);
        let mock = MockHub::new(make_full_flash(&pd, &pd));
        let hub = Hub::from_io(mock);
        let auth = PdWriteAuth(());
        for bad_sector in [0x00000, 0x01000, 0x10000, 0x1F000, 0x28000, 0x30000, 0x20100] {
            assert!(hub.spi_erase_sector(&auth, bad_sector).is_err());
        }
        for bad_chunk in [0x00000, 0x1FFFC, 0x1FFC0, 0x28000, 0x30000, 0x200E0] {
            assert!(hub.spi_program_chunk(&auth, bad_chunk, &[0x55; 64]).is_err());
        }
        assert!(hub.io.ops.borrow().is_empty(), "blocked addresses must emit zero USB transfers");
    }

    #[test]
    fn load_pd_payload_accepts_32k_and_256k_and_refuses_bad() {
        let pd_new = make_valid_pd(0x0A970721, 0x5A);
        let pd_old = make_valid_pd(0x0A970621, 0xA5);
        let (p32, info32, _) = load_pd_payload(&pd_new).unwrap();
        assert_eq!(p32, pd_new);
        assert_eq!(info32.fwver, 0x0A970721);

        let full = make_full_flash(&pd_new, &pd_new);
        let (p256, info256, _) = load_pd_payload(&full).unwrap();
        assert_eq!(p256, pd_new);
        assert_eq!(info256.fwver, 0x0A970721);

        // Distinct valid primary & fallback slots (e.g. post-update backup) are accepted
        // and extract primary @0x20000 while reporting the fallback version.
        let post_update = make_full_flash(&pd_new, &pd_old);
        let (p_pu, info_pu, src_pu) = load_pd_payload(&post_update).unwrap();
        assert_eq!(p_pu, pd_new);
        assert_eq!(info_pu.fwver, 0x0A970721);
        assert!(src_pu.contains("10.151.6.33"));
        // Corrupt fallback slot inside a 256 KiB image is still refused
        let mut bad_fb = pd_old.clone();
        bad_fb[0x7FFE] ^= 0xFF;
        assert!(load_pd_payload(&make_full_flash(&pd_new, &bad_fb)).is_err());
        // Wrong size refused
        assert!(load_pd_payload(&[0xFF; 1024]).is_err());
    }

    #[test]
    fn flash_pd_session_happy_path_chunk0_last_and_zero_hub_diffs() {
        let pd_old = make_valid_pd(0x0A970621, 0xA5);
        let pd_new = make_valid_pd(0x0A970721, 0x5A);
        let orig_flash = make_full_flash(&pd_old, &pd_old);
        let mock = MockHub::new(orig_flash.clone());
        let hub = Hub::from_io(mock);

        let out = flash_pd_session(&hub, &pd_new, &PdWriteAuth(())).unwrap();
        assert_eq!(out.prev_primary, Some(0x0A970621));
        assert_eq!(out.new_primary.fwver, 0x0A970721);
        assert_eq!(out.fallback_ver, 0x0A970621);

        let addrs = hub.io.prog_addrs.borrow();
        assert_eq!(addrs.len(), 512);
        assert_eq!(addrs[0], PD_PRIMARY + 64, "chunk 1 must be programmed first");
        assert_eq!(*addrs.last().unwrap(), PD_PRIMARY, "chunk 0 must be programmed last");

        let final_flash = hub.io.flash.borrow();
        assert_eq!(&final_flash[..0x20000], &orig_flash[..0x20000], "VL817 hub must be untouched");
        assert_eq!(&final_flash[0x20000..0x28000], &pd_new[..], "primary PD must match new image");
        assert_eq!(&final_flash[0x28000..], &orig_flash[0x28000..], "fallback + unused must be untouched");
    }

    #[test]
    fn flash_pd_session_refuses_corrupt_fallback_without_any_writes() {
        let pd_old = make_valid_pd(0x0A970621, 0xA5);
        let pd_new = make_valid_pd(0x0A970721, 0x5A);
        let mut corrupt_fb = pd_old.clone();
        corrupt_fb[0x7FFE] ^= 0xFF;
        let hub = Hub::from_io(MockHub::new(make_full_flash(&pd_old, &corrupt_fb)));

        assert!(flash_pd_session(&hub, &pd_new, &PdWriteAuth(())).is_err());
        assert!(hub.io.ops.borrow().is_empty(), "must abort before any erase/write when fallback is invalid");
    }

    #[test]
    fn flash_pd_session_aborts_on_chunk_readback_mismatch_before_chunk0() {
        let pd_old = make_valid_pd(0x0A970621, 0xA5);
        let pd_new = make_valid_pd(0x0A970721, 0x5A);
        let mut mock = MockHub::new(make_full_flash(&pd_old, &pd_old));
        mock.corrupt_chunk_addr = Some(PD_PRIMARY + 5 * 64);
        let hub = Hub::from_io(mock);

        assert!(flash_pd_session(&hub, &pd_new, &PdWriteAuth(())).is_err());
        assert!(
            !hub.io.prog_addrs.borrow().contains(&PD_PRIMARY),
            "chunk 0 must never be written after an earlier chunk verification failure"
        );
    }

    #[test]
    fn default_backup_path_formats_utc_and_avoids_collisions() {
        let tmp = std::env::temp_dir().join(format!("msiflash-bak-name-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        // 2026-12-25 04:05:06 UTC == 1798171506
        let p0 = util::default_backup_path_in(&tmp, "vl103r_backup", 1_798_171_506, &[".json"]);
        assert_eq!(p0.file_name().unwrap(), "vl103r_backup_20261225_040506Z.bin");
        fs::write(&p0, b"").unwrap();
        let p1 = util::default_backup_path_in(&tmp, "vl103r_backup", 1_798_171_506, &[".json"]);
        assert_eq!(p1.file_name().unwrap(), "vl103r_backup_20261225_040506Z_1.bin");
        // Colliding only on a sidecar (.json or .edid) also advances suffix
        fs::write(util::append_ext(&p1, ".json"), b"").unwrap();
        let p2 = util::default_backup_path_in(&tmp, "vl103r_backup", 1_798_171_506, &[".json"]);
        assert_eq!(p2.file_name().unwrap(), "vl103r_backup_20261225_040506Z_2.bin");
        let s0 = util::default_backup_path_in(&tmp, "scaler_backup", 1_798_171_506, &[".json", ".edid"]);
        assert_eq!(s0.file_name().unwrap(), "scaler_backup_20261225_040506Z.bin");
        fs::write(util::append_ext(&s0, ".edid"), b"").unwrap();
        let s1 = util::default_backup_path_in(&tmp, "scaler_backup", 1_798_171_506, &[".json", ".edid"]);
        assert_eq!(s1.file_name().unwrap(), "scaler_backup_20261225_040506Z_1.bin");
        let _ = fs::remove_dir_all(&tmp);
    }
}