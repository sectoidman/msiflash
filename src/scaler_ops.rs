//! Scaler backup, dual-slot inspection, and gated A/B flash orchestration.

use crate::hidraw::{self, Hidraw};
use crate::scaler::*;
use crate::util::{self, err, Result, Sidecar};
use std::fs;
use std::io;
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

/// Live monitor EDID from the DRM subsystem, matched by EDID product code
/// 0x4CD7 (spec §2.1). Never assume a flash offset for it.
pub fn live_edid() -> io::Result<Vec<u8>> {
    let rd = fs::read_dir("/sys/class/drm").map_err(|e| err(format!("no DRM sysfs: {e}")))?;
    for ent in rd.flatten() {
        let p = ent.path().join("edid");
        let Ok(blob) = fs::read(&p) else { continue };
        if blob.len() >= 128
            && blob[..8] == [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]
            && util::le16(&blob[10..12]) == 0x4CD7
        {
            return Ok(blob);
        }
    }
    Err(err("no live EDID with product code 0x4CD7 found in /sys/class/drm (is the monitor connected via DP/HDMI?)"))
}

pub fn backup(out: &Path) -> Result<()> {
    let sidecar_path = out.with_extension("json");
    let edid_path = out.with_extension("edid");
    for p in [out, &sidecar_path, &edid_path] {
        if p.exists() {
            return Err(err(format!("refusing to overwrite existing {}", p.display())).into());
        }
    }
    let _lock = hidraw::session_lock()?;
    let info = hidraw::find(VID, PID, Some(DESC_PREFIX))?;
    let mut hid = Hidraw::open(&info)?;
    let mut t = Tunnel::new(&mut hid);

    let legacy_raw = t.legacy_control_setup()?;
    t.isp_enter()?;
    let sid = t.identify_scaler()?;
    t.scaler_branches()?;
    let fid = t.identify_flash()?;
    t.address_zero_overlap()?;

    let edid_before = live_edid().ok();
    let mut dump: Vec<u8> = Vec::with_capacity(FLASH_SIZE as usize);
    let read_result = (|| -> io::Result<()> {
        for bank in 0..128u32 {
            let d = t.read_range(bank * BANK_SIZE, BANK_SIZE as usize)?;
            dump.extend_from_slice(&d);
            if bank % 16 == 15 {
                eprintln!("backup: {} / 8 MiB", (bank + 1) * 64 / 1024);
            }
        }
        Ok(())
    })();
    if let Err(e) = read_result {
        if !dump.is_empty() {
            let partial = out.with_extension("partial");
            let _ = util::write_new(&partial, &dump);
            eprintln!("partial dump preserved at {}", partial.display());
        }
        return Err(e.into());
    }

    // Repeat-read windows: every 1 MiB boundary and the final 4 KiB (§8.4).
    // Errors here must not discard the completed dump — record and persist.
    let mut repeat_failures = Vec::new();
    let mut repeat_error: Option<String> = None;
    for off in (0x100000..0x800000u32).step_by(0x100000).chain([0x7FF000]) {
        match t.read_range(off, 4096) {
            Ok(r) => {
                if r != dump[off as usize..off as usize + 4096] {
                    repeat_failures.push(format!("{off:#x}"));
                }
            }
            Err(e) => {
                repeat_error = Some(e.to_string());
                break;
            }
        }
    }

    let not_uniform = !(dump.iter().all(|&b| b == 0x00) || dump.iter().all(|&b| b == 0xFF));
    let edid_offsets: Vec<usize> = edid_before
        .as_ref()
        .map(|e| util::find_all(&dump, e))
        .unwrap_or_default();

    let exit_result = t.exit_isp_nonreset();
    let edid_after = live_edid().ok();
    let edid_unchanged = match (&edid_before, &edid_after) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    };

    let validated = repeat_error.is_none()
        && repeat_failures.is_empty()
        && not_uniform
        && !edid_offsets.is_empty()
        && edid_unchanged;

    let checks = serde_json::json!({
        "address_zero_overlap": true,
        "repeat_window_failures": repeat_failures,
        "repeat_read_error": repeat_error,
        "isp_exit_ok": exit_result.is_ok(),
        "not_uniform": not_uniform,
        "edid_found": !edid_offsets.is_empty(),
        "edid_offsets": edid_offsets.iter().map(|o| format!("{o:#x}")).collect::<Vec<_>>(),
        "edid_sha256": edid_before.as_ref().map(|e| util::sha256_hex(e)),
        "edid_file": edid_path.file_name().map(|n| n.to_string_lossy().into_owned()),
        "live_edid_unchanged": edid_unchanged,
        "scaler_id": [sid.0, sid.1],
        "flash_id": util::hex(&fid),
        "legacy_ca_raw": legacy_raw,
        "no_write_ops": true,
    });
    let sidecar = Sidecar::new("scaler-rtd2739", &dump, validated, checks);
    util::write_new(out, &dump)?;
    if let Some(e) = &edid_before {
        util::write_new(&edid_path, e)?;
    }
    util::write_new(&sidecar_path, serde_json::to_vec_pretty(&sidecar)?.as_slice())?;

    println!("backup: {} bytes, sha256 {}", dump.len(), sidecar.sha256);
    println!("sidecar: {}", sidecar_path.display());
    exit_result?;
    if validated {
        println!("validated rollback image: all §8 checks passed");
        Ok(())
    } else {
        Err(err("backup saved but NOT a validated rollback image — see sidecar checks").into())
    }
}

pub fn inspect() -> Result<()> {
    let _lock = hidraw::session_lock()?;
    let info = hidraw::find(VID, PID, Some(DESC_PREFIX))?;
    let mut hid = Hidraw::open(&info)?;
    let mut t = Tunnel::new(&mut hid);

    let (start, size, flag) = t.dual_slot_query()?;
    t.isp_enter()?;
    let sid = t.identify_scaler()?;
    t.scaler_branches()?;
    let fid = t.identify_flash()?;
    let bank0 = t.read_range(0, BANK_SIZE as usize)?;
    let bank1 = t.read_range(BANK_SIZE, BANK_SIZE as usize)?;
    t.exit_isp_nonreset()?;

    let a = parse_slot(&bank0[TABLE_A_OFFSET..TABLE_A_OFFSET + 20])?;
    let b = parse_slot(&bank0[TABLE_B_OFFSET..TABLE_B_OFFSET + 20])?;
    check_geometry(&a, &b)?;
    let fa = &bank1[a.flag_offset as usize..a.flag_offset as usize + a.flag_len as usize];
    let fb = &bank1[b.flag_offset as usize..b.flag_offset as usize + b.flag_len as usize];

    let inactive = if start == a.start_bank && flag == a.flag_addr() {
        "A"
    } else if start == b.start_bank && flag == b.flag_addr() {
        "B"
    } else {
        return Err(err("live CA query matches neither bank-0 slot entry").into());
    };
    let active = if inactive == "A" { "B" } else { "A" };

    println!("scaler ID: {:02x}/{:02x} (RTD2739 class, type 0x47)", sid.0, sid.1);
    println!("flash ID:  {} (GD25Q64C)", util::hex(&fid));
    println!("slot A: banks {}..{}, flag @ {:#08x} = {}", a.start_bank, a.end_bank, a.flag_addr(), util::hex(fa));
    println!("slot B: banks {}..{}, flag @ {:#08x} = {}", b.start_bank, b.end_bank, b.flag_addr(), util::hex(fb));
    println!("live CA: start_bank={start}, fw_code_size={size}, user_flag_addr={flag:#08x}");
    println!("active slot: {active}; inactive (update target): {inactive}");
    println!("bank-0 table agrees with live CA: yes");
    Ok(())
}

pub fn flash(image_path: &Path, backup_path: &Path, yes: bool) -> Result<()> {
    // --- Offline gates: verified backup + baseline EDID ---------------------
    let backup = fs::read(backup_path)?;
    if backup.len() != FLASH_SIZE as usize {
        return Err(err("backup is not a full 8 MiB image").into());
    }
    let sidecar = Sidecar::load(&backup_path.with_extension("json"))?;
    if !sidecar.validated || sidecar.sha256 != util::sha256_hex(&backup) || sidecar.size != backup.len() as u64 {
        return Err(err("backup sidecar missing/invalid or hash mismatch — refusing to flash").into());
    }
    let edid_path = backup_path.with_extension("edid");
    let baseline_edid = fs::read(&edid_path)
        .map_err(|_| err(format!("baseline EDID {} missing — refusing to flash", edid_path.display())))?;
    if sidecar.checks.get("edid_sha256").and_then(|v| v.as_str()) != Some(util::sha256_hex(&baseline_edid).as_str()) {
        return Err(err("baseline EDID does not match sidecar hash").into());
    }
    let a = parse_slot(&backup[TABLE_A_OFFSET..TABLE_A_OFFSET + 20])?;
    let b = parse_slot(&backup[TABLE_B_OFFSET..TABLE_B_OFFSET + 20])?;
    check_geometry(&a, &b)?;

    let image = fs::read(image_path)?;
    if image.len() != 56 * BANK_SIZE as usize {
        return Err(err(format!(
            "update payload must be exactly 56 banks ({} bytes, e.g. public V021 0x380000); never pad to 8 MiB",
            56 * BANK_SIZE
        )).into());
    }
    let image_sha = util::sha256_hex(&image);

    util::confirm(
        yes,
        &format!(
            "scaler A/B update\n  image: {} ({} bytes)\n  sha256: {image_sha}\n  target: inactive slot (resolved from live CA query; active slot and bank 0 are never touched)\n  verified backup: {}",
            image_path.display(),
            image.len(),
            backup_path.display()
        ),
    )?;

    // --- Live gates ----------------------------------------------------------
    let _lock = hidraw::session_lock()?;
    let info = hidraw::find(VID, PID, Some(DESC_PREFIX))?;
    let mut hid = Hidraw::open(&info)?;
    let mut t = Tunnel::new(&mut hid);

    let (start, size, flag_addr) = t.dual_slot_query()?;
    let (inactive, active) = if start == a.start_bank && flag_addr == a.flag_addr() {
        (&a, &b)
    } else if start == b.start_bank && flag_addr == b.flag_addr() {
        (&b, &a)
    } else {
        return Err(err("live CA 02/04 does not match the inactive slot in bank 0's table — refusing").into());
    };
    if size as u32 != inactive.bank_count() || inactive.bank_count() != 56 {
        return Err(err("fw_code_size / slot geometry mismatch — refusing").into());
    }
    eprintln!(
        "target: slot banks {}..{} ({}), flag @ {flag_addr:#08x}",
        inactive.start_bank,
        inactive.end_bank,
        if inactive.start_bank == a.start_bank { "A" } else { "B" }
    );

    t.isp_enter()?;
    t.identify_scaler()?;
    t.scaler_branches()?;
    t.identify_flash()?;

    t.set_write_phase();
    let auth = WriteAuth::new();
    t.three_byte_check(&auth)?;
    let sr = (t.read_sr(&auth, 0x05)?, t.read_sr(&auth, 0x35)?, t.read_sr(&auth, 0x15)?);
    eprintln!("saved SR1/SR2/SR3: {:02x}/{:02x}/{:02x}", sr.0, sr.1, sr.2);
    let wp = t.wp_release(&auth)?;

    let body = flash_body(&mut t, &auth, &image, inactive, flag_addr);
    // Restore hardware protection on BOTH success and error paths (§11.1.8).
    let restore = (|| -> io::Result<()> {
        t.sr_reprotect(&auth, sr)?;
        t.wp_restore(&auth, wp)
    })();
    body?;
    restore?;

    // --- Reset / auto-switch --------------------------------------------------
    t.reset_mcu(&auth)?;
    drop(hid);
    eprintln!("reset issued; waiting for reboot...");
    sleep(Duration::from_secs(6));
    let info2 = hidraw::wait_for(VID, PID, Some(DESC_PREFIX), Duration::from_secs(20))?;
    let mut hid2 = Hidraw::open(&info2)?;
    let mut t2 = Tunnel::new(&mut hid2);
    let (start2, _size2, flag2) = t2.dual_slot_query()?;
    if start2 != active.start_bank || flag2 != active.flag_addr() {
        return Err(err(format!(
            "post-boot CA query ({start2}, {flag2:#x}) does not point at the previous active slot — boot switch NOT confirmed"
        )).into());
    }
    let edid_now = live_edid().ok();
    let edid_ok = edid_now.as_deref() == Some(baseline_edid.as_slice());
    println!("boot switch confirmed: start_bank={start2}, user_flag_addr={flag2:#08x}");
    println!("live EDID matches baseline: {}", if edid_ok { "yes" } else { "NO — inspect before further use" });
    println!("per manufacturer update guidance: reset OSD settings and AC power cycle the monitor");
    if !edid_ok {
        return Err(err("post-update EDID differs from baseline").into());
    }
    Ok(())
}

fn flash_body(
    t: &mut Tunnel,
    auth: &WriteAuth,
    image: &[u8],
    inactive: &SlotRecord,
    flag_addr: u32,
) -> io::Result<()> {
    let slot_range = inactive.addr_range();

    // Step 5: clear the inactive slot flag before erasing any firmware bank.
    let flag = t.read_range(flag_addr, 5)?;
    if flag != [0xFF; 5] {
        let sector_base = flag_addr & 0xFFFFF000;
        let sector = t.read_range(sector_base, 4096)?;
        let fo = (flag_addr - sector_base) as usize;
        let mut preserved = sector.clone();
        preserved[fo..fo + 5].fill(0xFF);
        let has_preserved = preserved.iter().any(|&b| b != 0xFF);
        t.erase_flag_sector(auth, flag_addr, inactive.flag_sector)?;
        let crc = t.range_crc(auth, sector_base, sector_base + 4095)?;
        if crc != 0x09 {
            return Err(err(format!("flag sector erase CRC {crc:#04x} != 0x09")));
        }
        let erased = t.read_range(sector_base, 4096)?;
        if erased.iter().any(|&b| b != 0xFF) {
            return Err(err("flag sector not fully erased"));
        }
        if has_preserved {
            for p in 0..16u32 {
                let page = &preserved[p as usize * 256..(p as usize + 1) * 256];
                if page.iter().any(|&b| b != 0xFF) {
                    t.program_page(auth, sector_base + p * 256, page, (sector_base, sector_base + 4096))?;
                }
            }
        }
        if t.read_range(flag_addr, 5)? != [0xFF; 5] {
            return Err(err("flag bytes not cleared to FF"));
        }
    }

    // Step 6: erase/program/verify every mapped bank, descending.
    t.program_init(auth)?;
    for bank in (inactive.start_bank..=inactive.end_bank).rev() {
        let src = (bank - inactive.start_bank) as usize;
        let img = &image[src * BANK_SIZE as usize..(src + 1) * BANK_SIZE as usize];
        let addr = bank as u32 * BANK_SIZE;
        t.erase_bank(auth, bank, slot_range)?;
        let crc = t.range_crc(auth, addr, addr + BANK_SIZE - 1)?;
        if crc != 0xDE {
            return Err(err(format!("bank {bank} erase CRC {crc:#04x} != 0xDE")));
        }
        let erased = t.read_range(addr, BANK_SIZE as usize)?;
        if erased.iter().any(|&b| b != 0xFF) {
            return Err(err(format!("bank {bank} not fully erased")));
        }
        if img.iter().all(|&b| b == 0xFF) {
            eprintln!("bank {bank}: blank, erased + verified FF");
            continue;
        }
        let mut first_page = true;
        for p in 0..256u32 {
            let page = &img[p as usize * 256..(p as usize + 1) * 256];
            if page.iter().all(|&b| b == 0xFF) {
                continue; // skip only fully-FF pages
            }
            let pa = addr + p * 256;
            t.program_page(auth, pa, page, slot_range)?;
            if first_page {
                let pc = t.range_crc(auth, pa, pa + 255)?;
                if pc != crc8(page) {
                    return Err(err(format!("bank {bank} first-page CRC mismatch")));
                }
                first_page = false;
            }
        }
        let rb = t.read_range(addr, BANK_SIZE as usize)?;
        if rb != img {
            return Err(err(format!("bank {bank} full read-back mismatch")));
        }
        let bc = t.range_crc(auth, addr, addr + BANK_SIZE - 1)?;
        if bc != crc8(img) {
            return Err(err(format!("bank {bank} range CRC {bc:#04x} != image CRC {:#04x}", crc8(img))));
        }
        eprintln!("bank {bank}: programmed + CRC + 64 KiB byte verify OK");
    }

    // Step 7: commit only after every bank passed CRC and byte verification.
    t.commit_flag(auth, flag_addr)?;
    eprintln!("slot flag committed at {flag_addr:#08x}");
    Ok(())
}