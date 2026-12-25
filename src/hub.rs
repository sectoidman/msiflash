//! VL817 + VL103R Share-SPI read-only access (docs/usb-c-hub/protocol.md).
//!
//! PD firmware updates are delegated to fwupd (VIA Labs plugin); this module
//! intentionally contains NO write-shaped control transfers. It provides the
//! verified 256 KiB backup and identity/health inspection that must precede
//! any fwupd write.

use crate::hidraw;
use crate::util::{self, be16, err, le16, Result, Sidecar};
use crc::{Algorithm, Crc, CRC_16_USB};
use nusb::transfer::{ControlIn, ControlType, Recipient};
use nusb::{DeviceInfo, MaybeFuture};
use std::fs;
use std::io;
use std::path::Path;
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
/// VL817 hub regions — hard-blocked from any write by policy (and this module
/// has no write path at all).
pub const HUB_REGION: (u32, u32) = (0x00000, 0x20000);
pub const BOARD_TAG: &[u8] = b"idh3552_A0______idc0097_ids0021_";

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

/// VL103R 32 KiB PD slot inspection (§4.2).
pub fn pd_info(slot: &[u8]) -> io::Result<PdInfo> {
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
        tag_found: !util::find_all(slot, BOARD_TAG).is_empty(),
    })
}

/// Validate a candidate 32 KiB VL103R update image (§5.3 step 3). Used by
/// `hub check-image` so operators can pre-validate images for fwupd.
pub fn validate_pd_image(img: &[u8]) -> io::Result<PdInfo> {
    let info = pd_info(img)?;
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

/// Structural validation of a complete 256 KiB dump (§3, §5.3 preconditions).
pub fn validate_dump(d: &[u8]) -> io::Result<serde_json::Value> {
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
    let pd_a = pd_info(&d[PD_PRIMARY as usize..PD_PRIMARY as usize + PD_SLOT_SIZE])?;
    let pd_b = pd_info(&d[PD_FALLBACK as usize..PD_FALLBACK as usize + PD_SLOT_SIZE])?;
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

pub fn dump_validated(checks: &serde_json::Value) -> bool {
    checks["hd1_crc_ok"].as_bool() == Some(true)
        && checks["hd2_crc_ok"].as_bool() == Some(true)
        && checks["hub_copies_identical"].as_bool() == Some(true)
        && checks["pd_primary_crc_ok"].as_bool() == Some(true)
        && checks["pd_fallback_crc_ok"].as_bool() == Some(true)
}

// ---------------------------------------------------------------------------
// Topology verification (sysfs)
// ---------------------------------------------------------------------------

struct UsbDev {
    vid: u16,
    pid: u16,
    devpath: String,
    busnum: u8,
    devnum: u8,
}

fn usb_devices() -> Vec<UsbDev> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/sys/bus/usb/devices") else {
        return out;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let rd16 = |f: &str| fs::read_to_string(p.join(f)).ok().and_then(|s| u16::from_str_radix(s.trim(), 16).ok());
        let rd8 = |f: &str| fs::read_to_string(p.join(f)).ok().and_then(|s| s.trim().parse::<u8>().ok());
        let (Some(vid), Some(pid)) = (rd16("idVendor"), rd16("idProduct")) else {
            continue;
        };
        let Ok(devpath) = fs::read_to_string(p.join("devpath")) else {
            continue;
        };
        out.push(UsbDev {
            vid,
            pid,
            devpath: devpath.trim().into(),
            busnum: rd8("busnum").unwrap_or(0),
            devnum: rd8("devnum").unwrap_or(0),
        });
    }
    out
}

/// The monitor's 1462:3FA4 must sit downstream of the VL817 USB2 hub
/// (2109:2817) Port 4, and the USB3 companion (2109:0817) must share the
/// same physical port path. Generic VIA VID:PIDs are shared by unrelated
/// hubs — refuse without this topology (spec §1 rule 3, HANDOFF §3).
fn verify_topology() -> Result<UsbDev> {
    let devs = usb_devices();
    let mon = devs
        .iter()
        .find(|d| d.vid == 0x1462 && d.pid == 0x3FA4)
        .ok_or_else(|| err("monitor 1462:3fa4 not found on USB"))?;
    let (parent_dp, port) = mon
        .devpath
        .rsplit_once('.')
        .ok_or_else(|| err("monitor is not behind a hub — unexpected topology"))?;
    if port != "4" {
        return Err(err(format!("monitor is on hub port {port}, expected Port 4")).into());
    }
    let hub2 = devs
        .iter()
        .find(|d| d.vid == 0x2109 && d.pid == 0x2817 && d.devpath == parent_dp)
        .ok_or_else(|| err("monitor's parent hub is not 2109:2817 — refusing generic VIA access"))?;
    let hub3 = devs
        .iter()
        .find(|d| d.vid == 0x2109 && d.pid == 0x0817 && d.devpath == hub2.devpath)
        .ok_or_else(|| err("no 2109:0817 USB3 companion at the same port path"))?;
    if !devs.iter().any(|d| d.vid == 0x2109 && d.pid == 0x8817 && d.devpath == format!("{parent_dp}.5")) {
        eprintln!("warning: billboard 2109:8817 not found at Port 5 (topology partially confirmed)");
    }
    Ok(UsbDev {
        vid: hub3.vid,
        pid: hub3.pid,
        devpath: hub3.devpath.clone(),
        busnum: hub3.busnum,
        devnum: hub3.devnum,
    })
}

// ---------------------------------------------------------------------------
// Device access (read-only)
// ---------------------------------------------------------------------------

pub struct Hub {
    dev: nusb::Device,
}

impl Hub {
    pub fn open() -> Result<Hub> {
        let target = verify_topology()?;
        let di: DeviceInfo = nusb::list_devices()
            .wait()?
            .find(|d| d.busnum() == target.busnum && d.device_address() == target.devnum)
            .ok_or_else(|| err("VL817 USB3 device disappeared"))?;
        let hub = Hub { dev: di.open().wait()? };
        let a = hub.reg_read(0xF88E)?;
        let b = hub.reg_read(0xF88F)?;
        if a != 0x38 || b != 0x35 {
            return Err(err(format!("chip ID {a:#04x}/{b:#04x} != 38/35 — not the monitor's VL817")).into());
        }
        Ok(hub)
    }

    fn ctrl_in(&self, request: u8, value: u16, index: u16, length: u16) -> io::Result<Vec<u8>> {
        let v = self
            .dev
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
            .map_err(|e| err(format!("USB control transfer: {e}")))?;
        if v.len() != length as usize {
            return Err(err(format!("short control read: {} != {length}", v.len())));
        }
        Ok(v)
    }

    pub fn reg_read(&self, r: u16) -> io::Result<u8> {
        Ok(self.ctrl_in((r >> 8) as u8, r & 0xFF, 0, 1)?[0])
    }

    pub fn rdsr(&self) -> io::Result<u8> {
        Ok(self.ctrl_in(0xC1, 0x0005, 0, 1)?[0])
    }

    /// JEDEC ID via the general opcode encoding (0x9F at address 0).
    pub fn jedec(&self) -> io::Result<Vec<u8>> {
        let (v, i) = spi_addr(0, 0x9F);
        self.ctrl_in(0xC4, v, i, 3)
    }

    pub fn spi_read(&self, addr: u32, len: u8) -> io::Result<Vec<u8>> {
        if len == 0 || len > 64 || addr + len as u32 > FLASH_SIZE {
            return Err(err("SPI read out of bounds"));
        }
        let (v, i) = spi_addr(addr, 0x03);
        self.ctrl_in(0xC4, v, i, len as u16)
    }

    pub fn read_full(&self) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(FLASH_SIZE as usize);
        for addr in (0..FLASH_SIZE).step_by(64) {
            out.extend_from_slice(&self.spi_read(addr, 64)?);
            if (addr + 64) % 0x10000 == 0 {
                eprintln!("hub backup: {} / 256 KiB", out.len() / 1024);
            }
        }
        Ok(out)
    }
}

pub fn backup(out: &Path) -> Result<()> {
    let sidecar_path = out.with_extension("json");
    for p in [out, &sidecar_path] {
        if p.exists() {
            return Err(err(format!("refusing to overwrite existing {}", p.display())).into());
        }
    }
    let _lock = hidraw::session_lock()?;
    let hub = Hub::open()?;
    let rdsr = hub.rdsr()?;
    if rdsr & 0x03 != 0 {
        return Err(err(format!("SPI status {rdsr:#04x} busy — another operation in progress?")).into());
    }
    let jedec = hub.jedec()?;
    if jedec[..2] != [0xC8, 0x40] {
        return Err(err(format!("SPI JEDEC {:02x?} != GD25Q20C prefix C8 40", jedec)).into());
    }
    let dump = hub.read_full()?;
    let mut checks = validate_dump(&dump)?;
    checks["chip_id"] = serde_json::json!([0x38, 0x35]);
    checks["jedec"] = serde_json::json!(util::hex(&jedec));
    checks["rdsr"] = serde_json::json!(rdsr);
    let validated = dump_validated(&checks);
    let sidecar = Sidecar::new("vl817-vl103r-share-spi", &dump, validated, checks);
    util::write_new(out, &dump)?;
    util::write_new(&sidecar_path, serde_json::to_vec_pretty(&sidecar)?.as_slice())?;
    println!("hub backup: {} bytes, sha256 {}", dump.len(), sidecar.sha256);
    println!("sidecar: {}", sidecar_path.display());
    if validated {
        println!("validated: both hub copies and both PD copies verified");
        Ok(())
    } else {
        Err(err("backup saved but validation FAILED — see sidecar; do not authorize writes").into())
    }
}

pub fn info() -> Result<()> {
    let _lock = hidraw::session_lock()?;
    let hub = Hub::open()?;
    println!("chip ID: 0xF88E={:#04x} 0xF88F={:#04x} (VL817)", hub.reg_read(0xF88E)?, hub.reg_read(0xF88F)?);
    println!("RDSR: {:#04x}", hub.rdsr()?);
    println!("JEDEC: {} (GD25Q20C)", util::hex(&hub.jedec()?));
    let hd1 = parse_hub_header(&hub.spi_read(0x00000, 32)?)?;
    let hd2 = parse_hub_header(&hub.spi_read(0x01000, 32)?)?;
    println!("HD1 @0x00000: dev_id={:#06x} fw@{:#x}+{:#x} crc_ok={} next_ptr={:#04x}", hd1.dev_id, hd1.usb3_fw_addr, hd1.usb3_fw_sz, hd1.crc_ok, hd1.next_ptr);
    println!("HD2 @0x01000: dev_id={:#06x} fw@{:#x}+{:#x} crc_ok={} prev_ptr={:#04x}", hd2.dev_id, hd2.usb3_fw_addr, hd2.usb3_fw_sz, hd2.crc_ok, hd2.prev_ptr);
    for (name, base) in [("primary", PD_PRIMARY), ("fallback", PD_FALLBACK)] {
        let mut slot = Vec::with_capacity(PD_SLOT_SIZE);
        for off in (0..PD_SLOT_SIZE as u32).step_by(64) {
            slot.extend_from_slice(&hub.spi_read(base + off, 64)?);
        }
        let p = pd_info(&slot)?;
        println!(
            "PD {name} @{base:#07x}: fwver={:#010x} vid={:#06x} pid={:#06x} CRC-16/USB stored={:#06x} calc={:#06x} ok={} tag={}",
            p.fwver, p.vid, p.pid, p.crc_stored, p.crc_calc, p.crc_ok, p.tag_found
        );
    }
    println!("note: VL103R PD updates are handled by fwupd (VIA Labs plugin); take a verified `msiflash hub backup` first");
    Ok(())
}

pub fn check_image(path: &Path) -> Result<()> {
    let img = fs::read(path)?;
    let p = validate_pd_image(&img)?;
    println!(
        "PD image OK: {} bytes, fwver={:#010x}, CRC-16/USB={:#06x}, board tag present",
        img.len(), p.fwver, p.crc_calc
    );
    Ok(())
}