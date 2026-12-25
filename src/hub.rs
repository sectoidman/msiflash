//! VL817 + VL103R Share-SPI read-only access (docs/usb-c-hub/protocol.md).
//!
//! PD firmware updates are delegated to fwupd (VIA Labs plugin); this module
//! intentionally contains NO write-shaped control transfers. It provides the
//! verified 256 KiB backup and identity/health inspection that must precede
//! any fwupd write.

use crate::hidraw;
use crate::ui;
use crate::util::{self, be16, err, le16, Result, Sidecar};
use crc::{Algorithm, Crc, CRC_16_USB};
use nusb::transfer::{ControlIn, ControlType, Recipient};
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
    syspath: PathBuf,
    vid: u16,
    pid: u16,
    devpath: String,
    busnum: u8,
    devnum: u8,
}

fn read_usb_dev(p: &Path) -> Option<UsbDev> {
    let rd16 = |f: &str| {
        fs::read_to_string(p.join(f))
            .ok()
            .and_then(|s| u16::from_str_radix(s.trim(), 16).ok())
    };
    let rd8 = |f: &str| {
        fs::read_to_string(p.join(f))
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok())
    };
    let (vid, pid) = (rd16("idVendor")?, rd16("idProduct")?);
    let devpath = fs::read_to_string(p.join("devpath")).ok()?;
    Some(UsbDev {
        syspath: p.to_path_buf(),
        vid,
        pid,
        devpath: devpath.trim().into(),
        busnum: rd8("busnum").unwrap_or(0),
        devnum: rd8("devnum").unwrap_or(0),
    })
}

fn usb_devices_in(root: &Path) -> Vec<UsbDev> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(root) else {
        return out;
    };
    for ent in rd.flatten() {
        if let Some(d) = read_usb_dev(&ent.path()) {
            out.push(d);
        }
    }
    out
}

/// The monitor's 1462:3FA4 must sit downstream of the VL817 USB2 hub
/// (2109:2817) Port 4, and the USB3 companion (2109:0817) is resolved via the
/// Linux kernel sysfs peer symlink `<hub2>/port/peer/device` (because xHCI
/// USB2 and USB3 root hubs commonly assign different root port numbers).
/// Generic VIA VID:PIDs are shared by unrelated hubs — refuse without this
/// topology (spec §1 rule 3, §2, HANDOFF §3).
fn verify_topology_in(root: &Path) -> Result<UsbDev> {
    let devs = usb_devices_in(root);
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
        .find(|d| {
            d.vid == 0x2109
                && d.pid == 0x2817
                && d.busnum == mon.busnum
                && d.devpath == parent_dp
        })
        .ok_or_else(|| err("monitor's parent hub is not 2109:2817 — refusing generic VIA access"))?;
    let peer_link = hub2.syspath.join("port/peer/device");
    let peer_path = fs::canonicalize(&peer_link).map_err(|e| {
        err(format!(
            "no USB3 companion peer at {} ({e}; is the monitor connected over USB 3.0?)",
            peer_link.display()
        ))
    })?;
    let hub3 = read_usb_dev(&peer_path)
        .filter(|d| d.vid == 0x2109 && d.pid == 0x0817)
        .ok_or_else(|| {
            err(format!(
                "USB peer at {} is not VL817 USB3 hub 2109:0817",
                peer_path.display()
            ))
        })?;
    if !devs.iter().any(|d| {
        d.vid == 0x2109
            && d.pid == 0x8817
            && d.busnum == hub2.busnum
            && d.devpath == format!("{parent_dp}.5")
    }) {
        ui::warn("billboard 2109:8817 not found at Port 5 (topology partially confirmed)");
    }
    Ok(hub3)
}

fn verify_topology() -> Result<UsbDev> {
    verify_topology_in(Path::new("/sys/bus/usb/devices"))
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

    /// SPI Read Flash ID (`RDID`, 0x9F, wLength=4 per docs/usb-c-hub/protocol.md §5.1).
    pub fn jedec(&self) -> io::Result<Vec<u8>> {
        let (v, i) = spi_addr(0, 0x9F);
        self.ctrl_in(0xC4, v, i, 4)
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
        let pb = ui::bytes_bar(FLASH_SIZE as u64, "Share-SPI");
        for addr in (0..FLASH_SIZE).step_by(64) {
            out.extend_from_slice(&self.spi_read(addr, 64)?);
            pb.inc(64);
        }
        pb.finish_and_clear();
        Ok(out)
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

pub fn backup(out: &Path) -> Result<()> {
    let sidecar_path = util::append_ext(out, ".json");
    for p in [out, &sidecar_path] {
        if p.exists() {
            return Err(err(format!("refusing to overwrite existing {}", p.display())).into());
        }
    }
    let _lock = hidraw::session_lock()?;
    let sp = ui::spinner("Verifying VL817 USB topology & SPI flash identity…");
    let hub = Hub::open()?;
    let rdsr = hub.rdsr()?;
    if rdsr & 0x03 != 0 {
        sp.finish_and_clear();
        return Err(err(format!("SPI status {rdsr:#04x} busy — another operation in progress?")).into());
    }
    let jedec = hub.jedec()?;
    if jedec[..2] != [0xC8, 0x40] {
        sp.finish_and_clear();
        return Err(err(format!("SPI JEDEC {:02x?} != GD25Q20C prefix C8 40", jedec)).into());
    }
    sp.finish_and_clear();
    let dump = hub.read_full()?;
    let mut checks = validate_dump(&dump)?;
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
            ("Output", ui::bold(out.display())),
            ("Sidecar", sidecar_path.display().to_string()),
            ("Size", format!("{} bytes (256 KiB)", ui::commas(dump.len()))),
            ("SHA-256", ui::accent(&sidecar.sha256)),
            ("SPI Flash", format!("JEDEC {}  RDSR {rdsr:#04x}", ui::hex_spaced(&jedec))),
            ("Status", status),
        ],
    );
    if validated {
        Ok(())
    } else {
        Err(err("backup saved but validation FAILED — see sidecar; do not authorize writes").into())
    }
}

pub fn info() -> Result<()> {
    let _lock = hidraw::session_lock()?;
    let sp = ui::spinner("Reading VL817 registers, headers & VL103R PD slots…");
    let hub = Hub::open()?;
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
        pd_slots.push((name, base, pd_info(&slot)?));
    }
    sp.finish_and_clear();

    let crc_badge = |ok: bool| if ok { ui::badge_ok("CRC") } else { ui::badge_err("CRC") };
    let mut rows = vec![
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
    for (name, base, p) in pd_slots {
        let tag = if p.tag_found { ui::badge_ok("tag") } else { ui::badge_err("tag") };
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
    ui::note("VL103R PD updates are handled by fwupd (VIA Labs plugin); take a verified `msiflash hub backup` first");
    Ok(())
}

pub fn check_image(path: &Path) -> Result<()> {
    let img = fs::read(path)?;
    let p = validate_pd_image(&img)?;
    ui::card(
        "VL103R · PD Image Validation",
        &[
            ("File", ui::bold(path.display())),
            ("Size", format!("{} bytes (32 KiB)", ui::commas(img.len()))),
            ("Version", ui::accent(fmt_quad(p.fwver))),
            ("VID:PID", format!("{:04x}:{:04x}", p.vid, p.pid)),
            ("CRC-16/USB", format!("{:#06x}  {}", p.crc_calc, ui::badge_ok("matches stored"))),
            ("Board Tag", ui::badge_ok("present")),
        ],
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn mk_usb(root: &Path, name: &str, vid: &str, pid: &str, bus: u8, dev: u8, dp: &str) -> PathBuf {
        let d = root.join(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("idVendor"), format!("{vid}\n")).unwrap();
        fs::write(d.join("idProduct"), format!("{pid}\n")).unwrap();
        fs::write(d.join("busnum"), format!("{bus}\n")).unwrap();
        fs::write(d.join("devnum"), format!("{dev}\n")).unwrap();
        fs::write(d.join("devpath"), format!("{dp}\n")).unwrap();
        d
    }

    #[test]
    fn xhci_peer_symlink_pairs_differing_root_ports() {
        let tmp = std::env::temp_dir().join(format!("msiflash-usb-topo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        // Model real xHCI layout: USB2 hub 1-2.1 (devpath 2.1) <-> USB3 hub 2-9.1 (devpath 9.1)
        let hub2 = mk_usb(&tmp, "1-2.1", "2109", "2817", 1, 32, "2.1");
        let hub3 = mk_usb(&tmp, "2-9.1", "2109", "0817", 2, 38, "9.1");
        mk_usb(&tmp, "1-2.1.4", "1462", "3fa4", 1, 43, "2.1.4");
        mk_usb(&tmp, "1-2.1.5", "2109", "8817", 1, 35, "2.1.5");
        // An unrelated third-party VIA USB3 hub with matching devpath 2.1 must NOT be chosen
        mk_usb(&tmp, "2-2.1", "2109", "0817", 2, 99, "2.1");
        fs::create_dir_all(hub2.join("port/peer")).unwrap();
        symlink(&hub3, hub2.join("port/peer/device")).unwrap();

        let got = verify_topology_in(&tmp).unwrap();
        assert_eq!((got.busnum, got.devnum, got.devpath.as_str()), (2, 38, "9.1"));

        // Removing the peer symlink must refuse rather than fall back to unrelated hub
        fs::remove_file(hub2.join("port/peer/device")).unwrap();
        assert!(verify_topology_in(&tmp).is_err());
        let _ = fs::remove_dir_all(&tmp);
    }
}