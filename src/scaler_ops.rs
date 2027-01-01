//! Scaler backup, dual-slot inspection, and gated A/B flash orchestration.

use crate::hidraw::{self, HidIo, Hidraw};
use crate::models::{self, ModelProfile};
use crate::scaler::*;
use crate::ui;
use crate::util::{self, err, Result, Sidecar};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum SlotChoice {
    A,
    B,
}

/// Live monitor EDID from the DRM subsystem for the given model profile.
pub fn live_edid(profile: &ModelProfile) -> io::Result<Vec<u8>> {
    models::live_edid_for(profile)
}

/// Select the best matching live EDID for `dump` across all connected DRM
/// connectors for `profile` (handles dual identical monitors on mixed DP/HDMI).
fn match_live_edid_in_dump(
    dump: &[u8],
    edids_before: &[models::DrmEdid],
) -> (Option<models::DrmEdid>, Vec<usize>) {
    for e in edids_before {
        let offs = util::find_all(dump, &e.raw);
        if !offs.is_empty() {
            return (Some(e.clone()), offs);
        }
    }
    (edids_before.first().cloned(), Vec::new())
}

fn edid_connector_unchanged(
    profile: &ModelProfile,
    before: Option<&models::DrmEdid>,
) -> bool {
    let Some(b) = before else { return false };
    models::live_edids_for(profile)
        .into_iter()
        .find(|e| e.connector == b.connector)
        .is_some_and(|e| e.raw == b.raw)
}

/// Resolve a companion sidecar/EDID path for an existing backup: prefer the
/// appended form (`<backup>.json`), falling back to `<backup>.with_extension`
/// for legacy dumps.
fn find_companion(backup: &Path, suffix: &str) -> PathBuf {
    let appended = util::append_ext(backup, suffix);
    if appended.exists() {
        return appended;
    }
    let legacy = backup.with_extension(suffix.trim_start_matches('.'));
    if legacy.exists() {
        return legacy;
    }
    appended
}

fn backup_full_with_hid(
    hid: &mut Hidraw,
    profile: &ModelProfile,
    out: &Path,
) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    let sidecar_path = util::append_ext(out, ".json");
    let edid_path = util::append_ext(out, ".edid");
    for p in [out, &sidecar_path, &edid_path] {
        if p.exists() {
            return Err(err(format!("refusing to overwrite existing {}", p.display())).into());
        }
    }
    let mut t = Tunnel::new(hid);

    let _sig = util::defer_interrupts(util::InterruptMode::Read);
    let sp = ui::spinner("Querying active slot, entering ISP & verifying scaler / GD25Q64C / byte-0 overlap…");
    let live_ca = t.dual_slot_query().ok();
    util::check_cancelled()?;
    let legacy_raw = t.legacy_control_setup()?;
    t.isp_enter()?;
    let setup = (|| -> io::Result<((u8, u8), [u8; 8])> {
        let sid = t.identify_scaler()?;
        t.scaler_branches()?;
        let fid = t.identify_flash()?;
        t.address_zero_overlap()?;
        Ok((sid, fid))
    })();
    sp.finish();
    let (sid, fid) = match setup {
        Ok(v) => v,
        Err(e) => {
            let _ = t.exit_isp_nonreset();
            return Err(e.into());
        }
    };

    let edids_before = models::live_edids_for(profile);
    let mut dump: Vec<u8> = Vec::with_capacity(FLASH_SIZE as usize);
    let pb = ui::bytes_bar(FLASH_SIZE as u64, "Scaler 8 MiB");
    let read_result = (|| -> io::Result<()> {
        for off in (0..FLASH_SIZE).step_by(4096) {
            util::check_cancelled()?;
            let d = t.read_range(off, 4096)?;
            dump.extend_from_slice(&d);
            pb.inc(4096);
        }
        Ok(())
    })();
    pb.finish_and_clear();
    if let Err(e) = read_result {
        if let Err(exit_err) = t.exit_isp_nonreset() {
            ui::warn(&format!("ISP exit failed ({exit_err}) — power-cycle the monitor"));
        }
        if e.kind() != io::ErrorKind::Interrupted && !dump.is_empty() {
            let partial = util::append_ext(out, ".partial");
            let _ = util::write_new(&partial, &dump);
            ui::warn(&format!("partial dump preserved at {}", partial.display()));
        }
        return Err(e.into());
    }

    // Repeat-read windows: every 1 MiB boundary and the final 4 KiB (§8.4).
    // Errors here must not discard the completed dump — record and persist.
    let sp2 = ui::spinner("Verifying 8 repeat-read windows (every 1 MiB + final 4 KiB)…");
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
    let edid_available = !edids_before.is_empty();
    let (chosen_edid, edid_offsets) = match_live_edid_in_dump(&dump, &edids_before);
    let edid_before = chosen_edid.as_ref().map(|e| e.raw.clone());

    let exit_result = t.exit_isp_nonreset();
    sp2.finish();
    let edid_unchanged = edid_connector_unchanged(profile, chosen_edid.as_ref());
    let edid_ok = if edid_available {
        !edid_offsets.is_empty() && edid_unchanged
    } else {
        ui::warn("no live EDID exposed by OS — skipping EDID oracle check (proceeding at-risk)");
        true
    };

    let validated = repeat_error.is_none()
        && repeat_failures.is_empty()
        && not_uniform
        && edid_ok;

    let tab_off = profile.table_a_offset;
    let (active_slot, slot_a_fw, slot_b_fw) = match (
        parse_slot(&dump[tab_off..tab_off + 20]),
        parse_slot(&dump[tab_off + 20..tab_off + 40]),
    ) {
        (Ok(a), Ok(b)) if check_geometry(&a, &b).is_ok() => {
            let active = match live_ca {
                Some((start, _, flag)) if start == b.start_bank && flag == b.flag_addr() => Some("A"),
                Some((start, _, flag)) if start == a.start_bank && flag == a.flag_addr() => Some("B"),
                _ => None,
            };
            let fa_off = slot_identity_addr(a.start_bank) as usize;
            let fb_off = slot_identity_addr(b.start_bank) as usize;
            let fw_a = parse_slot_identity(&dump[fa_off..fa_off + SLOT_IDENTITY_LEN])
                .ok()
                .flatten()
                .map(|id| id.fw_version);
            let fw_b = parse_slot_identity(&dump[fb_off..fb_off + SLOT_IDENTITY_LEN])
                .ok()
                .flatten()
                .map(|id| id.fw_version);
            (active, fw_a, fw_b)
        }
        _ => (None, None, None),
    };

    let checks = serde_json::json!({
        "model": profile.slug,
        "address_zero_overlap": true,
        "repeat_window_failures": repeat_failures,
        "repeat_read_error": repeat_error,
        "isp_exit_ok": exit_result.is_ok(),
        "not_uniform": not_uniform,
        "edid_available": edid_available,
        "edid_found": !edid_offsets.is_empty(),
        "edid_offsets": edid_offsets.iter().map(|o| format!("{o:#x}")).collect::<Vec<_>>(),
        "edid_sha256": edid_before.as_ref().map(|e| util::sha256_hex(e)),
        "edid_file": edid_before.as_ref().and_then(|_| edid_path.file_name().map(|n| n.to_string_lossy().into_owned())),
        "live_edid_unchanged": edid_unchanged,
        "scaler_id": [sid.0, sid.1],
        "flash_id": util::hex(&fid),
        "active_slot": active_slot,
        "slot_a_fw": slot_a_fw,
        "slot_b_fw": slot_b_fw,
        "legacy_ca_raw": legacy_raw,
        "no_write_ops": true,
    });
    let sidecar = Sidecar::new("scaler-rtd2739", &dump, validated, checks);
    util::write_new(out, &dump)?;
    if let Some(e) = &edid_before {
        util::write_new(&edid_path, e)?;
    }
    util::write_new(&sidecar_path, serde_json::to_vec_pretty(&sidecar)?.as_slice())?;

    let repeat_str = if repeat_error.is_none() && repeat_failures.is_empty() {
        ui::badge_ok("8/8 windows matched")
    } else {
        ui::badge_err("repeat-read mismatch/error")
    };
    let edid_str = if !edid_available {
        ui::badge_warn("skipped — no live EDID exposed by OS (at-risk)")
    } else if !edid_offsets.is_empty() && edid_unchanged {
        let offs = edid_offsets
            .iter()
            .map(|o| format!("{o:#x}"))
            .collect::<Vec<_>>()
            .join(", ");
        ui::badge_ok(&format!("matched at {offs} · live EDID unchanged"))
    } else {
        ui::badge_err("EDID not found or changed")
    };
    let status = if validated {
        ui::badge_ok("validated rollback image (all integrity checks passed)")
    } else {
        ui::badge_err("NOT validated — see sidecar")
    };

    let active_str = match active_slot {
        Some("A") => format!("Slot A ({})", slot_a_fw.as_deref().map(|v| format!("FW.{v}")).unwrap_or_else(|| "unknown".into())),
        Some("B") => format!("Slot B ({})", slot_b_fw.as_deref().map(|v| format!("FW.{v}")).unwrap_or_else(|| "unknown".into())),
        _ => ui::dim("unknown"),
    };

    ui::card(
        "RTD2739 Scaler · 8 MiB Flash Backup",
        &[
            ("Model", models::format_model_label(profile)),
            ("Output", ui::bold(out.display())),
            ("Sidecar", sidecar_path.display().to_string()),
            ("EDID File", if edid_before.is_some() { edid_path.display().to_string() } else { ui::dim("not available") }),
            ("Size", format!("{} bytes (8 MiB · 128 banks)", ui::commas(dump.len()))),
            ("SHA-256", ui::accent(&sidecar.sha256)),
            ("Active Slot", active_str),
            ("Hardware", format!("scaler {:02x}/{:02x}  ·  GD25Q64C {}", sid.0, sid.1, util::hex(&fid))),
            ("Repeat Check", repeat_str),
            ("EDID Oracle", edid_str),
            ("Status", status),
        ],
    );
    exit_result?;
    if validated {
        Ok((dump, edid_before))
    } else {
        Err(err("backup saved but NOT a validated rollback image — see sidecar checks").into())
    }
}

/// Active-slot 56-bank backup (`0x380000` bytes / 3.5 MiB, ~7.5 min): produces
/// a manufacturer-format payload identical to an official update image,
/// verified by hardware range CRC-8 on all 56 banks, 4 repeat-read windows,
/// `+0x00F800` header validation, and live EDID match.
fn backup_slot_with_hid(
    hid: &mut Hidraw,
    profile: &ModelProfile,
    out: &Path,
) -> Result<(SlotRecord, SlotRecord, Option<Vec<u8>>)> {
    let sidecar_path = util::append_ext(out, ".json");
    let edid_path = util::append_ext(out, ".edid");
    for p in [out, &sidecar_path, &edid_path] {
        if p.exists() {
            return Err(err(format!("refusing to overwrite existing {}", p.display())).into());
        }
    }
    let mut t = Tunnel::new(hid);

    let _sig = util::defer_interrupts(util::InterruptMode::Read);
    let sp = ui::spinner("Querying active slot, entering ISP & verifying scaler / GD25Q64C…");
    let (ca_start, _ca_size, ca_flag) = t.dual_slot_query()?;
    util::check_cancelled()?;
    t.isp_enter()?;
    let setup = (|| -> io::Result<_> {
        let sid = t.identify_scaler()?;
        t.scaler_branches()?;
        let fid = t.identify_flash()?;
        let table = t.read_range(profile.table_a_offset as u32, 40)?;
        let a = parse_slot(&table[0..20])?;
        let b = parse_slot(&table[20..40])?;
        check_geometry(&a, &b)?;
        let (active, active_name) = if ca_start == b.start_bank && ca_flag == b.flag_addr() {
            (a, "A")
        } else if ca_start == a.start_bank && ca_flag == a.flag_addr() {
            (b, "B")
        } else {
            return Err(err(
                "live CA 02/04 does not match either slot in bank 0's table — refusing active-slot backup",
            ));
        };
        Ok((sid, fid, table, a, b, active, active_name))
    })();
    sp.finish();
    let (sid, fid, table, a, b, active, active_name) = match setup {
        Ok(v) => v,
        Err(e) => {
            let _ = t.exit_isp_nonreset();
            return Err(e.into());
        }
    };

    let edids_before = models::live_edids_for(profile);
    let slot_base = active.start_bank as u32 * BANK_SIZE;
    let slot_len = 56 * BANK_SIZE;
    let mut dump: Vec<u8> = Vec::with_capacity(slot_len as usize);
    let pb = ui::bytes_bar(slot_len as u64, &format!("Slot {active_name} 3.5 MiB"));
    let read_result = (|| -> io::Result<()> {
        for off in (0..slot_len).step_by(4096) {
            util::check_cancelled()?;
            let d = t.read_range(slot_base + off, 4096)?;
            dump.extend_from_slice(&d);
            pb.inc(4096);
        }
        Ok(())
    })();
    pb.finish_and_clear();
    if let Err(e) = read_result {
        if let Err(exit_err) = t.exit_isp_nonreset() {
            ui::warn(&format!("ISP exit failed ({exit_err}) — power-cycle the monitor"));
        }
        if e.kind() != io::ErrorKind::Interrupted && !dump.is_empty() {
            let partial = util::append_ext(out, ".partial");
            let _ = util::write_new(&partial, &dump);
            ui::warn(&format!("partial dump preserved at {}", partial.display()));
        }
        return Err(e.into());
    }

    // Hardware range CRC-8 on all 56 banks (~2 s) + 4 repeat-read 4 KiB windows.
    let sp2 = ui::spinner("Verifying 56 hardware bank CRC-8s & 4 repeat-read windows…");
    let mut crc_failures = Vec::new();
    let mut crc_error: Option<String> = None;
    for bank in 0..56u32 {
        let flash_addr = slot_base + bank * BANK_SIZE;
        let slice = &dump[bank as usize * BANK_SIZE as usize..(bank as usize + 1) * BANK_SIZE as usize];
        match t.range_crc(flash_addr, flash_addr + BANK_SIZE - 1) {
            Ok(hw) => {
                if hw != crc8(slice) {
                    crc_failures.push(active.start_bank as u32 + bank);
                }
            }
            Err(e) => {
                crc_error = Some(e.to_string());
                break;
            }
        }
    }
    let mut repeat_failures = Vec::new();
    let mut repeat_error: Option<String> = None;
    for off in [0x000000u32, 0x100000, 0x200000, slot_len - 4096] {
        match t.read_range(slot_base + off, 4096) {
            Ok(r) => {
                if r != dump[off as usize..off as usize + 4096] {
                    repeat_failures.push(format!("{:#x}", slot_base + off));
                }
            }
            Err(e) => {
                repeat_error = Some(e.to_string());
                break;
            }
        }
    }

    let not_uniform = !(dump.iter().all(|&x| x == 0x00) || dump.iter().all(|&x| x == 0xFF));
    let id_res = validate_scaler_image_for(&dump, profile);
    let edid_available = !edids_before.is_empty();
    let (chosen_edid, edid_offsets) = match_live_edid_in_dump(&dump, &edids_before);
    let edid_before = chosen_edid.as_ref().map(|e| e.raw.clone());

    let exit_result = t.exit_isp_nonreset();
    sp2.finish();
    let edid_unchanged = edid_connector_unchanged(profile, chosen_edid.as_ref());
    let edid_ok = if edid_available {
        !edid_offsets.is_empty() && edid_unchanged
    } else {
        ui::warn("no live EDID exposed by OS — skipping EDID oracle check (proceeding at-risk)");
        true
    };

    let validated = crc_error.is_none()
        && crc_failures.is_empty()
        && repeat_error.is_none()
        && repeat_failures.is_empty()
        && not_uniform
        && id_res.is_ok()
        && edid_ok;

    let fw_version = id_res.as_ref().ok().map(|id| id.fw_version.clone());
    let checks = serde_json::json!({
        "model": profile.slug,
        "backup_kind": "active-slot",
        "active_slot": active_name,
        "start_bank": active.start_bank,
        "end_bank": active.end_bank,
        "fw_version": fw_version,
        "bank0_table_hex": util::hex(&table),
        "bank_crc_failures": crc_failures,
        "bank_crc_error": crc_error,
        "repeat_window_failures": repeat_failures,
        "repeat_read_error": repeat_error,
        "header_valid": id_res.is_ok(),
        "isp_exit_ok": exit_result.is_ok(),
        "not_uniform": not_uniform,
        "edid_available": edid_available,
        "edid_found": !edid_offsets.is_empty(),
        "edid_offsets": edid_offsets.iter().map(|o| format!("{o:#x}")).collect::<Vec<_>>(),
        "edid_sha256": edid_before.as_ref().map(|e| util::sha256_hex(e)),
        "edid_file": edid_before.as_ref().and_then(|_| edid_path.file_name().map(|n| n.to_string_lossy().into_owned())),
        "live_edid_unchanged": edid_unchanged,
        "scaler_id": [sid.0, sid.1],
        "flash_id": util::hex(&fid),
        "no_write_ops": true,
    });
    let sidecar = Sidecar::new("scaler-rtd2739-slot", &dump, validated, checks);
    util::write_new(out, &dump)?;
    if let Some(e) = &edid_before {
        util::write_new(&edid_path, e)?;
    }
    util::write_new(&sidecar_path, serde_json::to_vec_pretty(&sidecar)?.as_slice())?;

    let crc_str = if crc_error.is_none() && crc_failures.is_empty() {
        ui::badge_ok("56/56 hardware bank CRC-8s matched")
    } else {
        ui::badge_err("hardware bank CRC mismatch/error")
    };
    let repeat_str = if repeat_error.is_none() && repeat_failures.is_empty() {
        ui::badge_ok("4/4 windows matched")
    } else {
        ui::badge_err("repeat-read mismatch/error")
    };
    let edid_str = if !edid_available {
        ui::badge_warn("skipped — no live EDID exposed by OS (at-risk)")
    } else if !edid_offsets.is_empty() && edid_unchanged {
        let offs = edid_offsets
            .iter()
            .map(|o| format!("{o:#x}"))
            .collect::<Vec<_>>()
            .join(", ");
        ui::badge_ok(&format!("matched at {offs} · live EDID unchanged"))
    } else {
        ui::badge_err("EDID not found or changed")
    };
    let status = if validated {
        ui::badge_ok("validated active-slot rollback image (manufacturer 56-bank format)")
    } else {
        ui::badge_err("NOT validated — see sidecar")
    };

    ui::card(
        "RTD2739 Scaler · Active-Slot Backup",
        &[
            ("Model", models::format_model_label(profile)),
            ("Output", ui::bold(out.display())),
            ("Sidecar", sidecar_path.display().to_string()),
            ("EDID File", if edid_before.is_some() { edid_path.display().to_string() } else { ui::dim("not available") }),
            (
                "Slot",
                format!(
                    "Slot {active_name}  banks {}..{}  {}",
                    active.start_bank,
                    active.end_bank,
                    fw_version.as_deref().map(|v| ui::accent(format!("FW.{v}"))).unwrap_or_else(|| ui::dim("unknown"))
                ),
            ),
            ("Size", format!("{} bytes (3.5 MiB · 56 banks)", ui::commas(dump.len()))),
            ("SHA-256", ui::accent(&sidecar.sha256)),
            ("Hardware", format!("scaler {:02x}/{:02x}  ·  GD25Q64C {}", sid.0, sid.1, util::hex(&fid))),
            ("Bank CRCs", crc_str),
            ("Repeat Check", repeat_str),
            ("EDID Oracle", edid_str),
            ("Status", status),
        ],
    );
    exit_result?;
    if validated {
        Ok((a, b, edid_before))
    } else {
        Err(err("backup saved but NOT a validated rollback image — see sidecar checks").into())
    }
}

pub fn backup(out: Option<&Path>, full: bool, serial_opt: Option<&str>) -> Result<()> {
    let out = out
        .map(Path::to_path_buf)
        .unwrap_or_else(|| util::default_backup_path("scaler_backup", &[".json", ".edid"]));
    let sidecar_path = util::append_ext(&out, ".json");
    let edid_path = util::append_ext(&out, ".edid");
    for p in [&out, &sidecar_path, &edid_path] {
        if p.exists() {
            return Err(err(format!("refusing to overwrite existing {}", p.display())).into());
        }
    }
    let _lock = hidraw::session_lock()?;
    let mon = models::select_monitor(serial_opt)?;
    ui::warn("entering ISP mode — screen will briefly blank/reset");
    if full {
        ui::note("full 8 MiB backup takes ~18 min — consider running under `systemd-inhibit --what=sleep:idle`");
    } else {
        ui::note("active-slot 56-bank backup takes ~7.5 min (pass --full for full 8 MiB chip dump) — consider `systemd-inhibit --what=sleep:idle`");
    }
    let mut hid = Hidraw::open(&mon.hidraw)?;
    if full {
        backup_full_with_hid(&mut hid, mon.profile, &out)?;
    } else {
        backup_slot_with_hid(&mut hid, mon.profile, &out)?;
    }
    Ok(())
}

fn fmt_slot_ver(id: &Option<SlotIdentity>) -> String {
    match id {
        Some(i) => format!("FW.{}", i.fw_version),
        None => "(blank)".into(),
    }
}

pub fn info(use_isp: bool, serial_opt: Option<&str>) -> Result<()> {
    let _lock = hidraw::session_lock()?;
    let mon = models::select_monitor(serial_opt)?;
    let _sig = util::defer_interrupts(util::InterruptMode::Lockout);
    let mut hid = Hidraw::open(&mon.hidraw)?;
    let serial = match mon.serial {
        Some(s) => Some(s),
        None => query_monitor_serial(&mut hid).ok().flatten(),
    };
    let serial_row = serial
        .as_deref()
        .map(str::to_string)
        .unwrap_or_else(|| ui::dim("(not set)"));

    if use_isp {
        ui::warn("entering ISP mode — screen will briefly blank/reset");
    }
    let sp = ui::spinner(if use_isp {
        "Querying live CA, flash ID, protection regs & per-slot headers…"
    } else {
        "Querying live dual-slot status…"
    });
    let (start, size, flag) = Tunnel::new(&mut hid).dual_slot_query()?;

    if !use_isp {
        let running = &mon.running;
        sp.finish();
        let slot_summary = match (start, flag) {
            (58, 0x01F304) => format!("Slot A {}  ·  Slot B {}", ui::badge_ok("ACTIVE"), ui::accent("TARGET")),
            (2, 0x01E304) => format!("Slot B {}  ·  Slot A {}", ui::badge_ok("ACTIVE"), ui::accent("TARGET")),
            _ => ui::badge_warn("non-standard CA slot mapping"),
        };
        ui::card(
            "RTD2739 Scaler · Dual-Slot Status",
            &[
                ("Model", models::format_model_label(mon.profile)),
                ("Serial", serial_row),
                (
                    "Running FW",
                    format!(
                        "{}  ·  controller {}  ·  model {:#04x}",
                        ui::accent(format!("FW.{}", running.fw_version)),
                        running.controller,
                        running.model_index
                    ),
                ),
                ("Panel", running.panel.clone()),
                ("Live CA", format!("start_bank={start}  fw_code_size={size}  flag={flag:#08x}")),
                ("Slots", slot_summary),
                ("Mode", ui::badge_ok("live query (pass --isp to read both slot versions & protection regs; briefly blanks screen)")),
            ],
        );
        return Ok(());
    }

    util::check_cancelled()?;
    let mut t = Tunnel::new(&mut hid);
    t.isp_enter()?;
    let res = (|| -> io::Result<_> {
        let sid = t.identify_scaler()?;
        t.scaler_branches()?;
        let fid = t.identify_flash_raw()?;
        let sr = (
            t.read_sr_ro(0x05)?,
            t.read_sr_ro(0x35)?,
            t.read_sr_ro(0x15)?,
        );
        let wp_109b = t.read_scaler(0x109B)?;
        let wp_223b = t.read_scaler(0x223B)?;

        // Read Bank-0 A/B table at the profile offset; on experimental models,
        // if that offset doesn't match live CA, scan Bank 0 to report where it lives.
        let tab_off = mon.profile.table_a_offset;
        let table = t.read_range(tab_off as u32, 40)?;
        let direct = match (parse_slot(&table[0..20]), parse_slot(&table[20..40])) {
            (Ok(a), Ok(b))
                if (start == a.start_bank && flag == a.flag_addr())
                    || (start == b.start_bank && flag == b.flag_addr()) =>
            {
                Some((tab_off, a, b))
            }
            _ => None,
        };
        let (found_off, a, b) = match direct {
            Some(v) => v,
            None if mon.profile.experimental => {
                let bank0 = t.read_range(0, BANK_SIZE as usize)?;
                scan_bank0_table(&bank0, start, flag)
                    .ok_or_else(|| err("no Bank-0 A/B partition table matching live CA 02/04 found"))?
            }
            None => {
                let a = parse_slot(&table[0..20])?;
                let b = parse_slot(&table[20..40])?;
                check_geometry(&a, &b)?;
                (tab_off, a, b)
            }
        };
        let geom_ok = check_geometry(&a, &b).is_ok();
        let fa = t.read_range(a.flag_addr(), a.flag_len as usize)?;
        let fb = t.read_range(b.flag_addr(), b.flag_len as usize)?;
        let raw_a = t.read_range(slot_identity_addr(a.start_bank), SLOT_IDENTITY_LEN)?;
        let raw_b = t.read_range(slot_identity_addr(b.start_bank), SLOT_IDENTITY_LEN)?;
        let id_a = parse_slot_identity(&raw_a)?;
        let id_b = parse_slot_identity(&raw_b)?;
        Ok((sid, fid, sr, wp_109b, wp_223b, found_off, geom_ok, a, b, fa, fb, id_a, id_b))
    })();
    let exit_res = t.exit_isp_nonreset();
    let (sid, fid, sr, wp_109b, wp_223b, found_off, geom_ok, a, b, fa, fb, id_a, id_b) = res?;
    exit_res?;
    let running = query_running_info(&mut hid)?;
    sp.finish();

    let inactive = if start == a.start_bank && flag == a.flag_addr() {
        "A"
    } else if start == b.start_bank && flag == b.flag_addr() {
        "B"
    } else {
        return Err(err("live CA query matches neither bank-0 slot entry").into());
    };
    let active = if inactive == "A" { "B" } else { "A" };
    let active_id = if active == "A" { &id_a } else { &id_b };
    let jedec_ok = fid[0..3] == JEDEC_GD25Q64C && fid[4..7] == JEDEC_GD25Q64C;
    let flash_str = if jedec_ok {
        format!("{}  {}", util::hex(&fid), ui::dim("(GD25Q64C · 8 MiB)"))
    } else {
        format!("{}  {}", util::hex(&fid), ui::badge_warn("non-GD25Q64C JEDEC"))
    };
    let cross_check = if !geom_ok || found_off != TABLE_A_OFFSET {
        ui::badge_warn(&format!(
            "table @{found_off:#06x} differs from confirmed 272URX geometry (slots {}..{} / {}..{})",
            a.start_bank, a.end_bank, b.start_bank, b.end_bank
        ))
    } else {
        match active_id {
            Some(id) if id.fw_version == running.fw_version => {
                ui::badge_ok(&format!("bank-0 table @{found_off:#06x}, live CA & running FW.{} all agree", running.fw_version))
            }
            Some(id) => ui::badge_warn(&format!(
                "bank-0 table agrees with CA, but active slot says FW.{} vs running FW.{}",
                id.fw_version, running.fw_version
            )),
            None => ui::badge_warn("bank-0 table agrees with CA, but active slot +0xF800 header is blank"),
        }
    };

    ui::card(
        "RTD2739 Scaler · Dual-Slot Inspection",
        &[
            ("Model", models::format_model_label(mon.profile)),
            ("Serial", serial_row),
            (
                "Running FW",
                format!(
                    "{}  ·  controller {}  ·  model {:#04x}",
                    ui::accent(format!("FW.{}", running.fw_version)),
                    running.controller,
                    running.model_index
                ),
            ),
            ("Panel", running.panel),
            ("Scaler ID", format!("{:02x}/{:02x}  {}", sid.0, sid.1, ui::dim("(RTD2739 class, type 0x47)"))),
            ("SPI Flash", flash_str),
            (
                "Protection",
                format!(
                    "SR1/2/3={:02x}/{:02x}/{:02x}  ·  #WP 0x109B={wp_109b:#04x} 0x223B={wp_223b:#04x}",
                    sr.0, sr.1, sr.2
                ),
            ),
            (
                "Slot A",
                format!(
                    "{}  banks {:>2}..{:<3}  flag @{:#08x}  [{}]  {}",
                    ui::bold(format!("{:<7}", fmt_slot_ver(&id_a))),
                    a.start_bank,
                    a.end_bank,
                    a.flag_addr(),
                    ui::hex_spaced(&fa),
                    if active == "A" { ui::badge_ok("ACTIVE") } else { ui::accent("TARGET") }
                ),
            ),
            (
                "Slot B",
                format!(
                    "{}  banks {:>2}..{:<3}  flag @{:#08x}  [{}]  {}",
                    ui::bold(format!("{:<7}", fmt_slot_ver(&id_b))),
                    b.start_bank,
                    b.end_bank,
                    b.flag_addr(),
                    ui::hex_spaced(&fb),
                    if active == "B" { ui::badge_ok("ACTIVE") } else { ui::accent("TARGET") }
                ),
            ),
            ("Live CA", format!("start_bank={start}  fw_code_size={size}  flag={flag:#08x}")),
            ("Cross-Check", cross_check),
        ],
    );
    Ok(())
}

fn verify_existing_backup(
    backup_path: &Path,
    profile: &ModelProfile,
) -> Result<(SlotRecord, SlotRecord, Option<Vec<u8>>)> {
    let backup = fs::read(backup_path)?;
    let sidecar_path = find_companion(backup_path, ".json");
    let sidecar = Sidecar::load(&sidecar_path)?;
    if !sidecar.validated || sidecar.sha256 != util::sha256_hex(&backup) || sidecar.size != backup.len() as u64 {
        return Err(err("backup sidecar missing/invalid or hash mismatch — refusing to flash").into());
    }
    if let Some(m) = sidecar.checks.get("model").and_then(|v| v.as_str()) {
        if m != profile.slug {
            return Err(err(format!(
                "backup sidecar is for model {m}, not target model {}",
                profile.slug
            ))
            .into());
        }
    }
    let baseline_edid = if sidecar.checks.get("edid_available").and_then(|v| v.as_bool()) == Some(false) {
        None
    } else {
        let edid_path = sidecar
            .checks
            .get("edid_file")
            .and_then(|v| v.as_str())
            .and_then(|name| backup_path.parent().map(|dir| dir.join(name)))
            .filter(|p| p.exists())
            .unwrap_or_else(|| find_companion(backup_path, ".edid"));
        let edid = fs::read(&edid_path)
            .map_err(|_| err(format!("baseline EDID {} missing — refusing to flash", edid_path.display())))?;
        if sidecar.checks.get("edid_sha256").and_then(|v| v.as_str()) != Some(util::sha256_hex(&edid).as_str()) {
            return Err(err("baseline EDID does not match sidecar hash").into());
        }
        Some(edid)
    };
    let tab_off = profile.table_a_offset;
    let (a, b) = match backup.len() {
        n if n == FLASH_SIZE as usize => {
            let a = parse_slot(&backup[tab_off..tab_off + 20])?;
            let b = parse_slot(&backup[tab_off + 20..tab_off + 40])?;
            check_geometry(&a, &b)?;
            let off_a = slot_identity_addr(a.start_bank) as usize;
            let off_b = slot_identity_addr(b.start_bank) as usize;
            let id_a = check_slot_identity_if_present("A", &backup[off_a..off_a + SLOT_IDENTITY_LEN], profile)?;
            let id_b = check_slot_identity_if_present("B", &backup[off_b..off_b + SLOT_IDENTITY_LEN], profile)?;
            if id_a.is_none() && id_b.is_none() {
                return Err(err("8 MiB backup has no populated slot header matching target model").into());
            }
            (a, b)
        }
        n if n == 56 * BANK_SIZE as usize => {
            validate_scaler_image_for(&backup, profile)?;
            let hex = sidecar
                .checks
                .get("bank0_table_hex")
                .and_then(|v| v.as_str())
                .ok_or_else(|| err("56-bank backup sidecar missing bank0_table_hex"))?;
            let table = util::parse_hex(hex).map_err(|e| err(format!("bad bank0_table_hex: {e}")))?;
            if table.len() != 40 {
                return Err(err("56-bank backup sidecar bank0_table_hex is not 40 bytes").into());
            }
            (parse_slot(&table[0..20])?, parse_slot(&table[20..40])?)
        }
        n => {
            return Err(err(format!(
                "backup must be a 56-bank active-slot backup ({} B) or full 8 MiB dump ({} B), got {n} B",
                56 * BANK_SIZE,
                FLASH_SIZE
            ))
            .into());
        }
    };
    check_geometry(&a, &b)?;
    Ok((a, b, baseline_edid))
}

fn check_slot_identity_if_present(
    slot_name: &str,
    raw: &[u8],
    profile: &ModelProfile,
) -> Result<Option<SlotIdentity>> {
    let Some(id) = parse_slot_identity(raw)? else {
        return Ok(None);
    };
    if id.model != profile.scaler_model {
        return Err(err(format!(
            "Slot {slot_name} model {:?} != expected {:?} ({})",
            id.model, profile.scaler_model, profile.slug
        ))
        .into());
    }
    if id.panel != profile.scaler_panel {
        return Err(err(format!(
            "Slot {slot_name} panel {:?} != expected {:?} ({})",
            id.panel, profile.scaler_panel, profile.slug
        ))
        .into());
    }
    if let Some(idx) = id.model_index {
        if idx != profile.model_index {
            return Err(err(format!(
                "Slot {slot_name} model index {idx:#04x} != expected {:#04x} ({})",
                profile.model_index, profile.slug
            ))
            .into());
        }
    }
    Ok(Some(id))
}

fn detect_full_dump_profile(data: &[u8], a: &SlotRecord, b: &SlotRecord) -> Result<&'static ModelProfile> {
    let off_a = slot_identity_addr(a.start_bank) as usize;
    let off_b = slot_identity_addr(b.start_bank) as usize;
    let id_a = parse_slot_identity(&data[off_a..off_a + SLOT_IDENTITY_LEN])?;
    let id_b = parse_slot_identity(&data[off_b..off_b + SLOT_IDENTITY_LEN])?;
    let mut found: Option<&'static ModelProfile> = None;
    for id in [id_a, id_b].into_iter().flatten() {
        let p = models::match_by_scaler_header(&id).ok_or_else(|| {
            err(format!(
                "8 MiB dump slot model={:?} panel={:?} does not match any supported MSI monitor profile",
                id.model, id.panel
            ))
        })?;
        if let Some(prev) = found {
            if prev.id != p.id {
                return Err(err("8 MiB dump Slot A and Slot B belong to different models").into());
            }
        }
        found = Some(p);
    }
    found.ok_or_else(|| err("8 MiB dump has no populated Slot A or Slot B identity header").into())
}

pub fn check_image(path: &Path) -> Result<()> {
    let data = fs::read(path)?;
    match data.len() {
        n if n == 56 * BANK_SIZE as usize => {
            let (id, profile) = detect_scaler_image_profile(&data)?;
            let non_blank = data
                .as_chunks::<{ BANK_SIZE as usize }>()
                .0
                .iter()
                .filter(|b| !b.iter().all(|&x| x == 0xFF))
                .count();
            let sha = util::sha256_hex(&data);
            let idx_str = match id.model_index {
                Some(idx) => format!("{idx:#04x}  {}", ui::badge_ok("matched")),
                None => ui::dim("omitted"),
            };
            let sidecar_path = find_companion(path, ".json");
            let mut rows = vec![
                ("File", ui::bold(path.display())),
                ("Target Model", models::format_model_label(profile)),
                ("Type", "56-bank update payload / active-slot backup (0x380000)".into()),
                ("Size", format!("{} bytes (3.5 MiB · 56 banks)", ui::commas(n))),
                ("FW Version", ui::accent(format!("FW.{}", id.fw_version))),
                ("Header Model", format!("{}  {}", id.model, ui::badge_ok("matched"))),
                ("Panel", format!("{}  {}", id.panel, ui::badge_ok("matched"))),
                ("Model Index", idx_str),
                ("Non-Blank", format!("{non_blank} / 56 banks")),
            ];
            if sidecar_path.exists() {
                let sc = Sidecar::load(&sidecar_path)?;
                if !sc.validated || sc.sha256 != sha || sc.size != n as u64 {
                    return Err(err(format!(
                        "companion sidecar {} is invalid or SHA-256 does not match",
                        sidecar_path.display()
                    ))
                    .into());
                }
                let slot_note = sc
                    .checks
                    .get("active_slot")
                    .and_then(|v| v.as_str())
                    .map(|s| format!(" · Slot {s}"))
                    .unwrap_or_default();
                rows.push((
                    "Sidecar",
                    ui::badge_ok(&format!("{} · SHA-256 verified{slot_note}", sidecar_path.display())),
                ));
            }
            rows.push(("SHA-256", sha));
            rows.push(("Status", ui::badge_ok("valid 56-bank scaler image")));
            ui::card("RTD2739 Scaler · 56-Bank Image", &rows);
            Ok(())
        }
        n if n == FLASH_SIZE as usize => {
            if data.iter().all(|&b| b == 0x00) || data.iter().all(|&b| b == 0xFF) {
                return Err(err("8 MiB dump is uniform 0x00 or 0xFF — not a valid flash backup").into());
            }
            let a = parse_slot(&data[TABLE_A_OFFSET..TABLE_A_OFFSET + 20])?;
            let b = parse_slot(&data[TABLE_B_OFFSET..TABLE_B_OFFSET + 20])?;
            check_geometry(&a, &b)?;
            let profile = detect_full_dump_profile(&data, &a, &b)?;
            let fa = &data[a.flag_addr() as usize..a.flag_addr() as usize + a.flag_len as usize];
            let fb = &data[b.flag_addr() as usize..b.flag_addr() as usize + b.flag_len as usize];
            let off_a = slot_identity_addr(a.start_bank) as usize;
            let off_b = slot_identity_addr(b.start_bank) as usize;
            let id_a = check_slot_identity_if_present("A", &data[off_a..off_a + SLOT_IDENTITY_LEN], profile)?;
            let id_b = check_slot_identity_if_present("B", &data[off_b..off_b + SLOT_IDENTITY_LEN], profile)?;
            if id_a.is_none() && id_b.is_none() {
                return Err(err("8 MiB dump has no populated Slot A or Slot B identity header").into());
            }
            let sha = util::sha256_hex(&data);
            let sidecar_path = find_companion(path, ".json");
            let mut recorded_active: Option<String> = None;
            let sidecar_str = if sidecar_path.exists() {
                let sc = Sidecar::load(&sidecar_path)?;
                if !sc.validated || sc.sha256 != sha || sc.size != n as u64 {
                    return Err(err(format!(
                        "companion sidecar {} is invalid or SHA-256 does not match",
                        sidecar_path.display()
                    ))
                    .into());
                }
                recorded_active = sc
                    .checks
                    .get("active_slot")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let edid_path = sc
                    .checks
                    .get("edid_file")
                    .and_then(|v| v.as_str())
                    .and_then(|name| path.parent().map(|dir| dir.join(name)))
                    .filter(|p| p.exists())
                    .unwrap_or_else(|| find_companion(path, ".edid"));
                if edid_path.exists() {
                    let edid = fs::read(&edid_path)?;
                    if sc.checks.get("edid_sha256").and_then(|v| v.as_str())
                        != Some(util::sha256_hex(&edid).as_str())
                    {
                        return Err(err(format!(
                            "companion EDID {} does not match sidecar hash",
                            edid_path.display()
                        ))
                        .into());
                    }
                    ui::badge_ok(&format!("{} · SHA-256 & EDID verified", sidecar_path.display()))
                } else {
                    ui::badge_warn(&format!("{} verified (companion .edid missing)", sidecar_path.display()))
                }
            } else {
                ui::dim("not found (dump validated structurally only)")
            };
            let active_tag = |slot: &str| {
                if recorded_active.as_deref() == Some(slot) {
                    format!("  {}", ui::badge_ok("ACTIVE (recorded)"))
                } else {
                    String::new()
                }
            };
            ui::card(
                "RTD2739 Scaler · 8 MiB Backup Dump",
                &[
                    ("File", ui::bold(path.display())),
                    ("Target Model", models::format_model_label(profile)),
                    ("Type", "Full-chip 8 MiB backup dump (usable as --backup or rollback <IMAGE>)".into()),
                    ("Size", format!("{} bytes (8 MiB · 128 banks)", ui::commas(n))),
                    (
                        "Slot A",
                        format!(
                            "{}  banks {:>2}..{:<3}  flag @{:#08x}  [{}]{}",
                            ui::bold(format!("{:<7}", fmt_slot_ver(&id_a))),
                            a.start_bank,
                            a.end_bank,
                            a.flag_addr(),
                            ui::hex_spaced(fa),
                            active_tag("A"),
                        ),
                    ),
                    (
                        "Slot B",
                        format!(
                            "{}  banks {:>2}..{:<3}  flag @{:#08x}  [{}]{}",
                            ui::bold(format!("{:<7}", fmt_slot_ver(&id_b))),
                            b.start_bank,
                            b.end_bank,
                            b.flag_addr(),
                            ui::hex_spaced(fb),
                            active_tag("B"),
                        ),
                    ),
                    ("Sidecar", sidecar_str),
                    ("SHA-256", sha),
                    ("Status", ui::badge_ok("valid 8 MiB scaler backup dump")),
                ],
            );
            Ok(())
        }
        n => Err(err(format!(
            "expected a 56-bank update payload ({} bytes / 0x380000) or an 8 MiB backup dump ({} bytes / 0x800000), got {n} bytes",
            56 * BANK_SIZE,
            FLASH_SIZE
        ))
        .into()),
    }
}

/// Load a validated 56-bank (`0x380000`) scaler payload against a target `ModelProfile`.
pub(crate) fn load_scaler_payload_for(
    image_path: &Path,
    from_slot: Option<SlotChoice>,
    profile: Option<&ModelProfile>,
) -> Result<(Vec<u8>, SlotIdentity, &'static ModelProfile, String)> {
    let raw = fs::read(image_path)?;
    match raw.len() {
        n if n == 56 * BANK_SIZE as usize => {
            if from_slot.is_some() {
                return Err(err(
                    "--from-slot only applies when <IMAGE> is an 8 MiB full-chip backup dump",
                )
                .into());
            }
            let (id, p) = match profile {
                Some(prof) => {
                    let id = validate_scaler_image_for(&raw, prof)?;
                    (id, models::profile(prof.id))
                }
                None => detect_scaler_image_profile(&raw)?,
            };
            Ok((raw, id, p, "56-bank update payload".into()))
        }
        n if n == FLASH_SIZE as usize => {
            let tab_off = profile.map(|p| p.table_a_offset).unwrap_or(TABLE_A_OFFSET);
            let a = parse_slot(&raw[tab_off..tab_off + 20])?;
            let b = parse_slot(&raw[tab_off + 20..tab_off + 40])?;
            check_geometry(&a, &b)?;
            let (slot_choice, reason) = match from_slot {
                Some(s) => (s, "selected via --from-slot"),
                None => {
                    let sidecar_path = find_companion(image_path, ".json");
                    let sc = Sidecar::load(&sidecar_path).map_err(|_| {
                        err("8 MiB backup has no companion .json sidecar with recorded active_slot — pass --from-slot a or --from-slot b (run `msiflash scaler check-image <dump>` to inspect both slots)")
                    })?;
                    if !sc.validated || sc.sha256 != util::sha256_hex(&raw) || sc.size != n as u64 {
                        return Err(err(
                            "8 MiB backup sidecar is not validated or SHA-256 does not match",
                        )
                        .into());
                    }
                    match sc.checks.get("active_slot").and_then(|v| v.as_str()) {
                        Some("A") => (SlotChoice::A, "recorded active slot in sidecar"),
                        Some("B") => (SlotChoice::B, "recorded active slot in sidecar"),
                        _ => {
                            return Err(err(
                                "8 MiB backup sidecar has no recorded active_slot — pass --from-slot a or --from-slot b (run `msiflash scaler check-image <dump>` to inspect both slots)",
                            )
                            .into());
                        }
                    }
                }
            };
            let (rec, label) = match slot_choice {
                SlotChoice::A => (&a, "A"),
                SlotChoice::B => (&b, "B"),
            };
            let start = (rec.start_bank as usize) * (BANK_SIZE as usize);
            let len = 56 * (BANK_SIZE as usize);
            let slice = &raw[start..start + len];
            let (id, p) = match profile {
                Some(prof) => (validate_scaler_image_for(slice, prof)?, models::profile(prof.id)),
                None => detect_scaler_image_profile(slice)?,
            };
            Ok((
                slice.to_vec(),
                id,
                p,
                format!(
                    "Slot {label} (banks {}..{}) from 8 MiB backup ({reason})",
                    rec.start_bank, rec.end_bank
                ),
            ))
        }
        n => Err(err(format!(
            "expected a 56-bank update payload ({} bytes / 0x380000) or an 8 MiB backup dump ({} bytes / 0x800000), got {n} bytes",
            56 * BANK_SIZE,
            FLASH_SIZE
        ))
        .into()),
    }
}

#[cfg(test)]
pub(crate) fn load_scaler_payload(
    image_path: &Path,
    from_slot: Option<SlotChoice>,
) -> Result<(Vec<u8>, SlotIdentity, String)> {
    let (img, id, _, src) = load_scaler_payload_for(image_path, from_slot, Some(&models::MPG272URX))?;
    Ok((img, id, src))
}

pub(crate) struct VerifyReport {
    pub target_label: String,
    pub total_banks: usize,
    pub header_checked: bool,
    pub header_matched: bool,
    pub flash_fw: Option<String>,
    pub crc_mismatches: Vec<u16>,
    pub byte_diffs: usize,
    pub first_diff_addr: Option<u32>,
    pub flash_sha256: Option<String>,
}

/// Core read-only flash verification session over any `HidIo`.
///
/// - Fast mode (`full == false`): checks `+0x00F800` header (when verifying a
///   56-bank slot) plus hardware `range_crc` on every bank (~2–3 s for a slot,
///   ~5 s for full 8 MiB).
/// - Full mode (`full == true`): reads every byte back from flash and compares
///   byte-for-byte + SHA-256.
///
/// Always exits ISP non-resettingly before returning.
pub(crate) fn verify_session(
    io: &mut dyn HidIo,
    expected: &[u8],
    slot: Option<SlotChoice>,
    full: bool,
) -> io::Result<VerifyReport> {
    let is_full_dump = expected.len() == FLASH_SIZE as usize;
    let is_slot_img = expected.len() == 56 * BANK_SIZE as usize;
    if !is_full_dump && !is_slot_img {
        return Err(err(format!(
            "verify image must be 56 banks ({} B) or full 8 MiB ({} B), got {} B",
            56 * BANK_SIZE,
            FLASH_SIZE,
            expected.len()
        )));
    }

    let mut t = Tunnel::new(io);
    let sp = ui::spinner("Entering ISP & identifying scaler / GD25Q64C…");
    // Only need live CA when verifying a 56-bank image without explicit --slot.
    let live_ca = if is_slot_img && slot.is_none() {
        let ca = t.dual_slot_query()?;
        util::check_cancelled()?;
        Some(ca)
    } else {
        None
    };
    let _sig = util::defer_interrupts(if full {
        util::InterruptMode::Read
    } else {
        util::InterruptMode::Lockout
    });
    t.isp_enter()?;
    let run = (|| -> io::Result<VerifyReport> {
        t.identify_scaler()?;
        t.scaler_branches()?;
        t.identify_flash()?;

        let (start_bank, bank_count, target_label, expected_slice, check_header): (
            u16,
            usize,
            String,
            &[u8],
            bool,
        ) = if is_full_dump && slot.is_none() {
            (0, 128, "Full 8 MiB flash (banks 0..127)".into(), expected, false)
        } else {
            let table = t.read_range(TABLE_A_OFFSET as u32, 40)?;
            let a = parse_slot(&table[0..20])?;
            let b = parse_slot(&table[20..40])?;
            check_geometry(&a, &b)?;
            let (rec, name, active_note) = match slot {
                Some(SlotChoice::A) => (a, "A", ""),
                Some(SlotChoice::B) => (b, "B", ""),
                None => match live_ca {
                    Some((ca_start, _, ca_flag))
                        if ca_start == b.start_bank && ca_flag == b.flag_addr() =>
                    {
                        (a, "A", " · active")
                    }
                    Some((ca_start, _, ca_flag))
                        if ca_start == a.start_bank && ca_flag == a.flag_addr() =>
                    {
                        (b, "B", " · active")
                    }
                    _ => {
                        return Err(err(
                            "live CA 02/04 does not match bank 0's table — pass --slot a or --slot b explicitly",
                        ));
                    }
                },
            };
            let slice = if is_full_dump {
                let off = rec.start_bank as usize * BANK_SIZE as usize;
                &expected[off..off + 56 * BANK_SIZE as usize]
            } else {
                expected
            };
            (
                rec.start_bank,
                56,
                format!("Slot {name} (banks {}..{}{active_note})", rec.start_bank, rec.end_bank),
                slice,
                true,
            )
        };

        let (header_matched, flash_fw) = if check_header {
            let hdr_flash = t.read_range(slot_identity_addr(start_bank), SLOT_IDENTITY_LEN)?;
            let hdr_img = &expected_slice
                [SLOT_IDENTITY_OFFSET as usize..SLOT_IDENTITY_OFFSET as usize + SLOT_IDENTITY_LEN];
            let fw = parse_slot_identity(&hdr_flash)
                .ok()
                .flatten()
                .map(|id| id.fw_version);
            (hdr_flash.as_slice() == hdr_img, fw)
        } else {
            (true, None)
        };
        sp.finish();

        if !full {
            let pb = ui::steps_bar(bank_count as u64, "Verify CRCs");
            let mut crc_mismatches = Vec::new();
            for i in 0..bank_count {
                let bank = start_bank + i as u16;
                let addr = bank as u32 * BANK_SIZE;
                pb.set_message(format!("bank {bank:>3}"));
                let hw = t.range_crc(addr, addr + BANK_SIZE - 1)?;
                let sw = crc8(&expected_slice[i * BANK_SIZE as usize..(i + 1) * BANK_SIZE as usize]);
                if hw != sw {
                    crc_mismatches.push(bank);
                }
                pb.inc(1);
            }
            pb.finish_and_clear();
            Ok(VerifyReport {
                target_label,
                total_banks: bank_count,
                header_checked: check_header,
                header_matched,
                flash_fw,
                crc_mismatches,
                byte_diffs: 0,
                first_diff_addr: None,
                flash_sha256: None,
            })
        } else {
            let total_bytes = bank_count as u64 * BANK_SIZE as u64;
            let pb = ui::bytes_bar(total_bytes, "Verify flash");
            let mut flash_buf = Vec::with_capacity(total_bytes as usize);
            let mut byte_diffs = 0usize;
            let mut first_diff_addr = None;
            let mut crc_mismatches = Vec::new();
            for i in 0..bank_count {
                let bank = start_bank + i as u16;
                let base = bank as u32 * BANK_SIZE;
                let exp_bank = &expected_slice[i * BANK_SIZE as usize..(i + 1) * BANK_SIZE as usize];
                let mut bank_bad = false;
                for off in (0..BANK_SIZE).step_by(4096) {
                    util::check_cancelled()?;
                    let rb = t.read_range(base + off, 4096)?;
                    let exp = &exp_bank[off as usize..off as usize + 4096];
                    if rb != exp {
                        bank_bad = true;
                        for (j, (&a_b, &b_b)) in rb.iter().zip(exp.iter()).enumerate() {
                            if a_b != b_b {
                                byte_diffs += 1;
                                if first_diff_addr.is_none() {
                                    first_diff_addr = Some(base + off + j as u32);
                                }
                            }
                        }
                    }
                    flash_buf.extend_from_slice(&rb);
                    pb.inc(4096);
                }
                if bank_bad {
                    crc_mismatches.push(bank);
                }
            }
            pb.finish_and_clear();
            Ok(VerifyReport {
                target_label,
                total_banks: bank_count,
                header_checked: check_header,
                header_matched,
                flash_fw,
                crc_mismatches,
                byte_diffs,
                first_diff_addr,
                flash_sha256: Some(util::sha256_hex(&flash_buf)),
            })
        }
    })();
    let exit_res = t.exit_isp_nonreset();
    let rep = run?;
    exit_res?;
    Ok(rep)
}

pub fn verify(
    image_path: &Path,
    full: bool,
    slot: Option<SlotChoice>,
    serial_opt: Option<&str>,
) -> Result<()> {
    // Offline pre-check: validate image & identify its target model with zero USB I/O.
    let data = fs::read(image_path)?;
    let img_profile = match data.len() {
        n if n == 56 * BANK_SIZE as usize => detect_scaler_image_profile(&data)?.1,
        n if n == FLASH_SIZE as usize => {
            let a = parse_slot(&data[TABLE_A_OFFSET..TABLE_A_OFFSET + 20])?;
            let b = parse_slot(&data[TABLE_B_OFFSET..TABLE_B_OFFSET + 20])?;
            check_geometry(&a, &b)?;
            detect_full_dump_profile(&data, &a, &b)?
        }
        n => {
            return Err(err(format!(
                "expected a 56-bank image ({} B) or full 8 MiB dump ({} B), got {n} B",
                56 * BANK_SIZE,
                FLASH_SIZE
            ))
            .into());
        }
    };

    let _lock = hidraw::session_lock()?;
    let mon = models::select_monitor(serial_opt)?;
    if img_profile.id != mon.profile.id {
        return Err(err(format!(
            "cross-model refusal: image is for {}, connected monitor is {}",
            img_profile.slug, mon.profile.slug
        ))
        .into());
    }
    ui::warn("entering ISP mode — screen will briefly blank/reset");
    if full {
        let est = if data.len() == FLASH_SIZE as usize && slot.is_none() {
            "~18 min"
        } else {
            "~7.5 min"
        };
        ui::note(&format!(
            "full byte-for-byte verification takes {est} — consider `systemd-inhibit --what=sleep:idle`"
        ));
    }

    let mut hid = Hidraw::open(&mon.hidraw)?;
    let rep = verify_session(&mut hid, &data, slot, full)?;

    let ok = rep.header_matched && rep.crc_mismatches.is_empty() && rep.byte_diffs == 0;
    let mode_str = if full {
        format!("full byte-for-byte ({} banks)", rep.total_banks)
    } else {
        format!("fast hardware range CRC-8 ({} banks)", rep.total_banks)
    };
    let mut rows = vec![
        ("Model", models::format_model_label(mon.profile)),
        ("Image", ui::bold(image_path.display())),
        ("Target", rep.target_label),
        ("Mode", mode_str),
    ];
    if rep.header_checked {
        let fw = rep
            .flash_fw
            .as_deref()
            .map(|v| format!("FW.{v}"))
            .unwrap_or_else(|| "(blank/unreadable)".into());
        let hdr_str = if rep.header_matched {
            format!("{fw}  {}", ui::badge_ok("+0x00F800 header matches"))
        } else {
            format!("{fw}  {}", ui::badge_err("+0x00F800 header DIFFERS"))
        };
        rows.push(("Flash Header", hdr_str));
    }
    if let Some(fsha) = &rep.flash_sha256 {
        rows.push(("Flash SHA-256", fsha.clone()));
    }
    let result_str = if ok {
        if full {
            ui::badge_ok(&format!("all {} banks matched byte-for-byte (0 diffs)", rep.total_banks))
        } else {
            ui::badge_ok(&format!("all {}/{} hardware bank CRC-8s matched", rep.total_banks, rep.total_banks))
        }
    } else {
        let sample: Vec<String> = rep.crc_mismatches.iter().take(8).map(|b| b.to_string()).collect();
        let more = if rep.crc_mismatches.len() > 8 { ", …" } else { "" };
        if full {
            let first = rep
                .first_diff_addr
                .map(|a| format!("; first diff @{a:#08x}"))
                .unwrap_or_default();
            ui::badge_err(&format!(
                "{} differing bytes across {} bank(s) [{}{}]{first}",
                ui::commas(rep.byte_diffs),
                rep.crc_mismatches.len(),
                sample.join(", "),
                more
            ))
        } else {
            ui::badge_err(&format!(
                "{}/{} bank CRC-8s mismatched [{}{}]",
                rep.crc_mismatches.len(),
                rep.total_banks,
                sample.join(", "),
                more
            ))
        }
    };
    rows.push(("Result", result_str));
    ui::card("RTD2739 Scaler · Flash Verification", &rows);
    if !ok {
        return Err(err("flash contents do not match image").into());
    }
    Ok(())
}

pub fn flash(
    image_path: &Path,
    backup_opt: Option<&Path>,
    no_backup: bool,
    from_slot: Option<SlotChoice>,
    serial_opt: Option<&str>,
    yes: bool,
) -> Result<()> {
    if no_backup && backup_opt.is_some() {
        return Err(err("--no-backup cannot be combined with --backup").into());
    }
    // --- Offline gate 1: validated 56-bank payload (direct or from 8 MiB backup)
    let (image, img_id, img_profile, image_src) =
        load_scaler_payload_for(image_path, from_slot, None)?;
    let image_sha = util::sha256_hex(&image);

    // --- Offline gate 2: check existing --backup or overwrite refusal before USB
    if let Some(p) = backup_opt {
        if p.exists() {
            verify_existing_backup(p, img_profile)?;
        } else {
            for ext in [".json", ".edid"] {
                let c = util::append_ext(p, ext);
                if c.exists() {
                    return Err(err(format!("refusing to overwrite existing {}", c.display())).into());
                }
            }
        }
    }

    // --- Live target detection & cross-model gate (non-intrusive RID 0x01) ---
    let _lock = hidraw::session_lock()?;
    let mon = models::select_monitor(serial_opt)?;
    if img_profile.id != mon.profile.id {
        return Err(err(format!(
            "cross-model refusal: image is for {}, connected monitor is {}",
            img_profile.slug, mon.profile.slug
        ))
        .into());
    }

    enum BackupPlan {
        Existing { path: PathBuf, slots: (SlotRecord, SlotRecord), edid: Option<Vec<u8>> },
        AutoSave { path: PathBuf },
        Skip,
    }
    let inhibit = models::SLEEP_INHIBIT_HINT;
    let (plan, backup_row, runtime_row) = if no_backup {
        (
            BackupPlan::Skip,
            ui::badge_warn("SKIPPED (--no-backup · relying on A/B redundancy only)"),
            format!("~11–12 min · run under `{inhibit}`"),
        )
    } else {
        match backup_opt {
            Some(p) if p.exists() => {
                let (a, b, edid) = verify_existing_backup(p, mon.profile)?;
                (
                    BackupPlan::Existing { path: p.to_path_buf(), slots: (a, b), edid },
                    format!("{}  {}", p.display(), ui::badge_ok("existing verified")),
                    format!("~11–12 min · run under `{inhibit}`"),
                )
            }
            Some(p) => (
                BackupPlan::AutoSave { path: p.to_path_buf() },
                format!("{}  (will save verified active-slot 56-bank backup first)", p.display()),
                format!("~19 min (~7.5 min active-slot backup + ~11–12 min flash) · use `{inhibit}`"),
            ),
            None => {
                let p = util::default_backup_path("scaler_backup", &[".json", ".edid"]);
                (
                    BackupPlan::AutoSave { path: p.clone() },
                    format!("{}  (will auto-save verified active-slot 56-bank backup first)", p.display()),
                    format!("~19 min (~7.5 min active-slot backup + ~11–12 min flash) · use `{inhibit}`"),
                )
            }
        }
    };

    let edids_before = models::live_edids_for(mon.profile);
    let mut confirm_rows = vec![
        ("Model", models::format_model_label(mon.profile)),
        ("Image", format!("{}  ({})", ui::bold(image_path.display()), image_src)),
        (
            "Payload ID",
            format!(
                "{}  ·  {}  ·  {}",
                ui::accent(format!("FW.{}", img_id.fw_version)),
                img_id.model,
                img_id.panel
            ),
        ),
        ("SHA-256", image_sha),
        ("Target", "inactive slot (live CA; active slot & bank 0 locked)".into()),
        ("Backup", backup_row),
        ("Runtime", runtime_row),
    ];
    if edids_before.is_empty() {
        confirm_rows.push((
            "EDID Oracle",
            ui::badge_warn("SKIPPED — no live EDID exposed by OS (proceeding at-risk)"),
        ));
    }
    if mon.profile.experimental {
        confirm_rows.push((
            "Warning",
            ui::badge_warn("EXPERIMENTAL model — unverified on live hardware; proceed at your own risk"),
        ));
    }
    ui::confirm_card(
        yes,
        "FLASH",
        "Gated Operation · RTD2739 Scaler A/B Flash",
        &confirm_rows,
    )?;

    // --- Optional backup + ISP flash + reset -------------------------------
    let mut hid = Hidraw::open(&mon.hidraw)?;
    let (slots_opt, baseline_edid, saved_backup, took_backup) = match plan {
        BackupPlan::Existing { path, slots, edid } => (Some(slots), edid, Some(path), false),
        BackupPlan::AutoSave { path } => {
            let (a, b, edid) = backup_slot_with_hid(&mut hid, mon.profile, &path)?;
            (Some((a, b)), edid, Some(path), true)
        }
        BackupPlan::Skip => {
            let edid = live_edid(mon.profile).ok();
            (None, edid, None, false)
        }
    };
    let prev_active = match flash_session(
        &mut hid,
        &image,
        slots_opt.as_ref().map(|(a, b)| (a, b)),
    ) {
        Ok(v) => v,
        Err(e) => {
            if took_backup {
                if let Some(p) = &saved_backup {
                    ui::note(&format!(
                        "verified active-slot backup is saved at {} — pass `--backup {}` on retry to skip re-dumping",
                        p.display(),
                        p.display()
                    ));
                }
            }
            return Err(e.into());
        }
    };
    drop(hid);

    let sp = ui::spinner("Reset issued · waiting for monitor reboot & HID re-enumeration…");
    sleep(Duration::from_secs(6));
    let mut hid2 = hidraw::wait_and_open_for(
        VID,
        PID,
        Some(IFACE),
        REQUIRED_REPORT_IDS,
        mon.hidraw.usb_port.as_deref(),
        Duration::from_secs(20),
    )?;
    let (start2, _size2, flag2) = Tunnel::new(&mut hid2).dual_slot_query()?;
    let running2 = query_running_info(&mut hid2).ok();
    sp.finish();
    if start2 != prev_active.start_bank || flag2 != prev_active.flag_addr() {
        return Err(err(format!(
            "post-boot CA query ({start2}, {flag2:#x}) does not point at the previous active slot — boot switch NOT confirmed"
        )).into());
    }
    let (edid_ok, edid_str) = match &baseline_edid {
        Some(base) => {
            let sp2 = ui::spinner("Waiting for DisplayPort EDID link retrain…");
            // When multiple identical monitors are connected, verify EVERY matching
            // connector matches its pre-flash snapshot so the rebooted unit is checked too.
            let ok = if !edids_before.is_empty() {
                models::wait_live_edids_for(mon.profile, &edids_before, Duration::from_secs(10))
                    && edids_before.iter().any(|e| e.raw == *base)
            } else {
                models::wait_live_edid_for(mon.profile, base, Duration::from_secs(10)).as_deref()
                    == Some(base.as_slice())
            };
            sp2.finish();
            let s = if ok {
                ui::badge_ok("matches baseline")
            } else {
                ui::badge_err("MISMATCH — inspect before further use")
            };
            (ok, s)
        }
        None => (true, ui::badge_warn("skipped (no live EDID exposed by OS)")),
    };
    let fw_str = match &running2 {
        Some(r) if r.fw_version == img_id.fw_version => {
            ui::badge_ok(&format!("FW.{} confirmed live", r.fw_version))
        }
        Some(r) => ui::badge_warn(&format!(
            "running FW.{} (expected FW.{})",
            r.fw_version, img_id.fw_version
        )),
        None => ui::dim("not reported"),
    };
    let backup_done = match &saved_backup {
        Some(p) => p.display().to_string(),
        None => ui::dim("skipped (--no-backup)"),
    };
    ui::card(
        "RTD2739 Scaler · A/B Update Complete",
        &[
            ("Model", models::format_model_label(mon.profile)),
            ("Boot Switch", ui::badge_ok(&format!("confirmed (next target: bank {start2}, flag {flag2:#08x})"))),
            ("Running FW", fw_str),
            ("Live EDID", edid_str),
            ("Backup", backup_done),
            ("Next Step", "Reset OSD settings and AC power cycle the monitor".into()),
        ],
    );
    if !edid_ok {
        return Err(err("post-update EDID differs from baseline").into());
    }
    Ok(())
}

/// Core live A/B flash sequence over an open HID tunnel. Separated from device
/// discovery/re-enumeration so offline tests exercise the exact write, restore,
/// and error-recovery path end to end. Returns the previously active slot
/// (which becomes the inactive slot after reboot).
pub(crate) fn flash_session(
    io: &mut dyn HidIo,
    image: &[u8],
    existing_slots: Option<(&SlotRecord, &SlotRecord)>,
) -> io::Result<SlotRecord> {
    let _sig = util::defer_interrupts(util::InterruptMode::ScalerFlash);
    let mut t = Tunnel::new(io);
    let sp = ui::spinner("Querying dual-slot status & verifying target identity…");
    let (start, size, flag_addr) = t.dual_slot_query()?;
    let resolve_slots = |a: SlotRecord, b: SlotRecord| -> io::Result<(SlotRecord, SlotRecord, &'static str)> {
        let (inactive, active) = if start == a.start_bank && flag_addr == a.flag_addr() {
            (a, b)
        } else if start == b.start_bank && flag_addr == b.flag_addr() {
            (b, a)
        } else {
            return Err(err(
                "live CA 02/04 does not match the inactive slot in bank 0's table — refusing",
            ));
        };
        if size as u32 != inactive.bank_count() || inactive.bank_count() != 56 {
            return Err(err("fw_code_size / slot geometry mismatch — refusing"));
        }
        let slot_name = if inactive.start_bank == a.start_bank { "A" } else { "B" };
        Ok((inactive, active, slot_name))
    };
    let pre_resolved = match existing_slots {
        Some((a, b)) => Some(resolve_slots(*a, *b)?),
        None => None,
    };
    t.isp_enter()?;
    let prep = (|| -> io::Result<_> {
        t.identify_scaler()?;
        t.scaler_branches()?;
        t.identify_flash()?;
        let (inactive, active, slot_name) = match pre_resolved {
            Some(v) => v,
            None => {
                let table = t.read_range(TABLE_A_OFFSET as u32, 40)?;
                let a = parse_slot(&table[0..20])?;
                let b = parse_slot(&table[20..40])?;
                check_geometry(&a, &b)?;
                resolve_slots(a, b)?
            }
        };
        t.set_write_phase();
        let auth = WriteAuth::new();
        t.three_byte_check(&auth)?;
        let sr = (
            t.read_sr(&auth, 0x05)?,
            t.read_sr(&auth, 0x35)?,
            t.read_sr(&auth, 0x15)?,
        );
        let wp = t.wp_release(&auth)?;
        Ok((inactive, active, slot_name, auth, sr, wp))
    })();
    sp.finish();
    let (inactive, active, slot_name, auth, sr, wp) = match prep {
        Ok(v) => v,
        Err(e) => {
            let _ = t.exit_isp_nonreset();
            return Err(e);
        }
    };
    ui::step(&format!(
        "Target Slot {slot_name} (banks {}..{}, flag {flag_addr:#08x})  ·  saved SR {:02x}/{:02x}/{:02x}",
        inactive.start_bank, inactive.end_bank, sr.0, sr.1, sr.2
    ));
    if (sr.0 & 0xFC) != 0xFC {
        ui::warn(&format!("SR1 was {:#04x} on entry (unprotected?); will re-protect to 0xFC", sr.0));
    }

    // Unprotect + flash body run under mandatory SR/#WP restore on both paths.
    let body = (|| -> io::Result<()> {
        util::check_cancelled()?;
        t.sr_unprotect(&auth, sr.2)?;
        flash_body(&mut t, &auth, image, &inactive, slot_name, flag_addr)
    })();

    // Restore hardware protection on BOTH success and error paths (§11.1.8).
    // Attempt both independently so an SR error still drives #WP low.
    let _cleanup_lock = util::defer_interrupts(util::InterruptMode::Lockout);
    let sp_res = ui::spinner("Re-protecting flash SR1/SR2/SR3 & restoring #WP…");
    let r_sr = t.sr_reprotect(&auth, sr);
    let r_wp = t.wp_restore(&auth, wp);
    let restore = r_sr.and(r_wp);
    sp_res.finish();

    if let Err(e) = body {
        let _ = t.exit_isp_nonreset();
        return Err(e);
    }
    if let Err(e) = restore {
        let _ = t.exit_isp_nonreset();
        return Err(e);
    }

    t.reset_mcu(&auth)?;
    Ok(active)
}

fn confirm_flash_abort(slot_name: &str, banks_done: u64, total_banks: u64) -> io::Result<()> {
    use std::io::{IsTerminal, Write};
    if !util::take_cancelled() {
        return Ok(());
    }
    if cfg!(test) || !io::stdin().is_terminal() {
        util::mark_cancelled();
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "scaler flash aborted by signal — SR/#WP restored and ISP exited cleanly",
        ));
    }
    let active_name = if slot_name == "A" { "B" } else { "A" };
    let state = if banks_done < total_banks {
        ui::badge_err(&format!(
            "Slot {slot_name} is partially written ({banks_done}/{total_banks} banks) — will be left CORRUPTED / unbootable"
        ))
    } else {
        ui::badge_warn(&format!(
            "All {total_banks}/{total_banks} banks are written & verified — only the 5-byte boot flag remains"
        ))
    };
    ui::danger_card(
        "FLASH INTERRUPTED IN PROGRESS",
        &[
            ("State", state),
            (
                "Safe Side",
                format!("Active Slot {active_name} & Bank 0 are untouched; boot flag has NOT been written"),
            ),
            (
                "If Aborted",
                "Flash write-protection (SR/#WP) will be restored and ISP exited cleanly".into(),
            ),
        ],
    );
    eprint!(
        "  {} ",
        ui::bold(format!(
            "REALLY abort flash and leave Slot {slot_name} corrupted? [y/N]:"
        ))
    );
    let _ = io::stderr().flush();
    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
    if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        util::mark_cancelled();
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("scaler flash aborted by user — Slot {slot_name} incomplete, SR/#WP restored and ISP exited cleanly"),
        ))
    } else {
        let _ = util::take_cancelled();
        ui::step("Resuming scaler flash…");
        Ok(())
    }
}

fn flash_body(
    t: &mut Tunnel,
    auth: &WriteAuth,
    image: &[u8],
    inactive: &SlotRecord,
    slot_name: &str,
    flag_addr: u32,
) -> io::Result<()> {
    let slot_range = inactive.addr_range();

    // Initialize page-program engine (0x6D = 0x02) before ANY program_page,
    // including flag-sector preservation writes in Step 5.
    t.program_init(auth)?;

    // Step 5: clear the inactive slot flag before erasing any firmware bank.
    let flag = t.read_range(flag_addr, 5)?;
    if flag != [0xFF; 5] {
        let sp = ui::spinner("Clearing inactive slot flag sector…");
        let sector_base = flag_addr & 0xFFFFF000;
        let sector = t.read_range(sector_base, 4096)?;
        let fo = (flag_addr - sector_base) as usize;
        let mut preserved = sector;
        preserved[fo..fo + 5].fill(0xFF);
        let has_preserved = preserved.iter().any(|&b| b != 0xFF);
        t.erase_flag_sector(auth, flag_addr, inactive.flag_sector)?;
        let crc = t.range_crc(sector_base, sector_base + 4095)?;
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
            let rb = t.read_range(sector_base, 4096)?;
            if rb != preserved {
                return Err(err("flag sector preserved bytes read-back mismatch"));
            }
        }
        if t.read_range(flag_addr, 5)? != [0xFF; 5] {
            return Err(err("flag bytes not cleared to FF"));
        }
        sp.finish();
    }

    // Step 6: erase/program/verify every mapped bank, descending.
    let total_banks = (inactive.end_bank - inactive.start_bank + 1) as u64;
    let pb = ui::steps_bar(total_banks, "Scaler A/B");
    let loop_res = (|| -> io::Result<()> {
        for (done, bank) in (inactive.start_bank..=inactive.end_bank).rev().enumerate() {
            pb.suspend(|| confirm_flash_abort(slot_name, done as u64, total_banks))?;
            let src = (bank - inactive.start_bank) as usize;
            let img = &image[src * BANK_SIZE as usize..(src + 1) * BANK_SIZE as usize];
            let addr = bank as u32 * BANK_SIZE;
            pb.set_message(format!("bank {bank:>3} · erasing"));
            t.erase_bank(auth, bank, slot_range)?;
            let crc = t.range_crc(addr, addr + BANK_SIZE - 1)?;
            if crc != 0xDE {
                return Err(err(format!("bank {bank} erase CRC {crc:#04x} != 0xDE")));
            }
            // Edge read-back on erase (first + last 256 B); full 64 KiB read-back
            // runs after programming each non-blank bank.
            if t.read_range(addr, 256)?.iter().any(|&b| b != 0xFF)
                || t.read_range(addr + BANK_SIZE - 256, 256)?.iter().any(|&b| b != 0xFF)
            {
                return Err(err(format!("bank {bank} edge read-back not erased to FF")));
            }
            if img.iter().all(|&b| b == 0xFF) {
                pb.set_message(format!("bank {bank:>3} · blank ✓"));
                pb.inc(1);
                continue;
            }
            let mut first_page = true;
            for p in 0..256u32 {
                let page = &img[p as usize * 256..(p as usize + 1) * 256];
                if page.iter().all(|&b| b == 0xFF) {
                    continue; // skip only fully-FF pages
                }
                if p % 16 == 0 || first_page {
                    pb.set_message(format!("bank {bank:>3} · prog {p}/256"));
                }
                let pa = addr + p * 256;
                t.program_page(auth, pa, page, slot_range)?;
                if first_page {
                    let pc = t.range_crc(pa, pa + 255)?;
                    if pc != crc8(page) {
                        return Err(err(format!("bank {bank} first-page CRC mismatch")));
                    }
                    first_page = false;
                }
            }
            pb.set_message(format!("bank {bank:>3} · verifying 64 KiB"));
            let rb = t.read_range(addr, BANK_SIZE as usize)?;
            if rb != img {
                return Err(err(format!("bank {bank} full read-back mismatch")));
            }
            let bc = t.range_crc(addr, addr + BANK_SIZE - 1)?;
            if bc != crc8(img) {
                return Err(err(format!("bank {bank} range CRC {bc:#04x} != image CRC {:#04x}", crc8(img))));
            }
            pb.set_message(format!("bank {bank:>3} · verified ✓"));
            pb.inc(1);
        }
        Ok(())
    })();
    pb.finish_and_clear();
    loop_res?;

    // Step 7: commit only after every bank passed CRC and byte verification.
    confirm_flash_abort(slot_name, total_banks, total_banks)?;
    let sp = ui::spinner(&format!("Committing 5-byte slot flag at {flag_addr:#08x}…"));
    t.commit_flag(auth, flag_addr)?;
    sp.finish();
    ui::step(&format!("Slot flag committed & verified at {flag_addr:#08x}"));
    Ok(())
}

// ---------------------------------------------------------------------------
// Offline orchestrator tests: exercise flash_session() end to end over MockHid,
// covering happy path, flag-sector preservation, SR/#WP restore ordering, and
// error-path recovery including exit_isp_nonreset.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scaler::tests::MockHid;

    fn slots() -> (SlotRecord, SlotRecord) {
        let ra = util::parse_hex("01 00 04 e3 05 00 02 00 39 00 0e 00 0e 00 00 e0 09 e3 ff ff").unwrap();
        let rb = util::parse_hex("01 00 04 f3 05 00 3a 00 71 00 0f 00 0f 00 00 f0 09 f3 ff ff").unwrap();
        (parse_slot(&ra).unwrap(), parse_slot(&rb).unwrap())
    }

    fn script_prep(m: &MockHid) {
        // dual_slot_query: Slot A active -> inactive Slot B (bank 58, 56 banks, 0x01F304)
        m.ack(0x6E); // wake
        m.ack(0x6A); // probe
        m.read_resp(0x6B, &[0x00]);
        m.ack(0x6A); m.ack(0x6A); m.read_resp(0x6B, &[0xCA, 0x00]); // CA 01
        m.ack(0x6A); m.ack(0x6A); m.read_resp(0x6B, &[0xCA, 0x3A, 0x00, 0x38, 0x00]); // CA 02
        m.ack(0x6A); m.ack(0x6A); m.read_resp(0x6B, &[0xCA, 0x00, 0x01, 0xF3, 0x04]); // CA 04
        m.ack(0x6A); // restore 71 01
        m.ack(0x6E); // restore 23
        m.read_resp(0x6F, &[0x01]);
        // isp_enter
        m.mwrite();
        m.mread(&[0x81]);
        // identify_scaler (page 0 select + 0000, same page 000F)
        m.script_read_scaler(true, 0xD4);
        m.script_read_scaler(false, 0x12);
        // scaler_branches (page 0x66, page 0x6C, both 0)
        m.script_read_scaler(true, 0x00);
        m.script_read_scaler(true, 0x00);
        // identify_flash
        for _ in 0..3 { m.mwrite(); }
        m.idle();
        m.mread(&[0xC8]); m.mread(&[0x40]); m.mread(&[0x17]);
        for _ in 0..6 { m.mwrite(); }
        m.idle();
        m.mread(&[0x16]);
        for _ in 0..3 { m.mwrite(); }
        m.idle();
        m.mread(&[0xC8]); m.mread(&[0x40]); m.mread(&[0x17]);
        for _ in 0..6 { m.mwrite(); }
        m.idle();
        m.mread(&[0xC8]); m.mread(&[0x16]);
        // three_byte_check (RMW 0x77 + read 0x77)
        m.mread(&[0x00]); m.mwrite();
        m.mread(&[0x00]);
        // read SR1/SR2/SR3
        m.script_read_sr(0xFC);
        m.script_read_sr(0x00);
        m.script_read_sr(0x20);
        // wp_release: read 0x109B (page 0x10), read 0x223B (page 0x22),
        // rmw 0x109B (page 0x10), rmw 0x223B (page 0x22)
        m.script_read_scaler(true, 0x00);
        m.script_read_scaler(true, 0x00);
        m.script_rmw_scaler(true, 0x00);
        m.script_rmw_scaler(true, 0x00);
    }

    fn script_sr_unprotect(m: &MockHid) {
        m.mwrite(); // 0x62 = 0x06
        m.mread(&[0x06]); // read 0x62
        for _ in 0..3 { m.script_wrsr(); }
        m.script_read_sr(0x00);
        m.script_read_sr(0x00);
    }

    fn script_restore(m: &MockHid, wp_select_first: bool) {
        // sr_reprotect: 3 WRSR + 3 RDSR
        for _ in 0..3 { m.script_wrsr(); }
        m.script_read_sr(0xFC);
        m.script_read_sr(0x00);
        m.script_read_sr(0x20);
        // wp_restore: 0x223B then 0x109B
        m.script_rmw_scaler(wp_select_first, 0x01);
        m.script_rmw_scaler(true, 0x01);
    }

    fn script_exit_isp_nonreset(m: &MockHid) {
        m.mread(&[0x81]); // RMW 0x6F read
        m.mwrite(); // RMW 0x6F write
        m.ack(0x6E); // 0x6E [0x23]
        m.read_resp(0x6F, &[0x01]);
    }

    #[test]
    fn flash_session_full_happy_path_and_flag_preservation_order() {
        let (a, b) = slots();
        let mut image = vec![0xFFu8; 56 * BANK_SIZE as usize];
        // Make bank 58 (source bank 0) non-blank with one non-FF page
        let mut page0 = [0xFFu8; 256];
        page0[0] = 0x5A;
        page0[1] = 0xA5;
        image[0..256].copy_from_slice(&page0);

        let m = MockHid::new();
        script_prep(&m);
        script_sr_unprotect(&m);
        // program_init (0x6D = 0x02)
        m.mwrite();
        // Step 5: non-FF flag AND a preserved byte at offset 0x000 in sector 15
        let mut orig_sector = vec![0xFFu8; 4096];
        orig_sector[0] = 0x77; // preserved byte in page 0
        orig_sector[0x304..0x309].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0x55, 0xAA]);
        let mut preserved = orig_sector.clone();
        preserved[0x304..0x309].fill(0xFF);
        m.script_read_range(&orig_sector[0x304..0x309]); // read 5 flag bytes
        m.script_read_range(&orig_sector); // read 4 KiB sector
        for _ in 0..6 { m.mwrite(); } // erase_flag_sector
        m.idle();
        m.script_range_crc(0x09);
        m.script_read_range(&[0xFF; 4096]); // erased 4 KiB check
        m.script_program_page(); // preserved page 0 write
        m.script_read_range(&preserved); // 4 KiB preserved read-back
        m.script_read_range(&[0xFF; 5]); // flag bytes cleared check
        // Step 6: 56 banks descending (113..=58); 113..=59 blank, 58 has 1 non-FF page
        for bank in (58..=113u16).rev() {
            for _ in 0..6 { m.mwrite(); } // erase_bank
            m.idle();
            m.script_range_crc(0xDE);
            m.script_read_range(&[0xFF; 256]); // leading edge
            m.script_read_range(&[0xFF; 256]); // trailing edge
            if bank == 58 {
                m.script_program_page();
                m.script_range_crc(crc8(&page0)); // first-page CRC
                let bank_img = &image[0..BANK_SIZE as usize];
                m.script_read_range(bank_img); // full 64 KiB read-back
                m.script_range_crc(crc8(bank_img)); // full-bank CRC
            }
        }
        // Step 7: commit_flag
        m.script_program_page();
        m.script_read_range(&COMMIT_FLAG);
        m.script_range_crc(0x14);
        // Step 8: sr_reprotect + wp_restore (cached page is still 0x22 from wp_release!)
        script_restore(&m, false);
        // Step 9: reset_mcu (read 0xEE + write 0xEE + ack)
        m.mread(&[0x00]);
        m.mwrite();

        let mut io = m.clone();
        let next_inactive = flash_session(&mut io, &image, Some((&a, &b))).unwrap();
        assert_eq!(next_inactive, a, "previously active Slot A becomes inactive after switch");

        let w = m.writes();
        // Verify mandatory sequence ordering:
        let pos_wren = w.iter().position(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x62 && x[9] == 0x06).unwrap();
        let pos_wrsr_unp = w.iter().position(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x61 && x[9] == 0x01).unwrap();
        let pos_prog_init = w.iter().position(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x6D && x[9] == 0x02).unwrap();
        let pos_first_long_write = w.iter().position(|x| x[3] == 0x94 && x[8] == 0x70 && x[4] > 1).unwrap();
        let pos_reset = w.iter().position(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0xEE && x[9] == 0x02).unwrap();
        assert!(pos_wren < pos_wrsr_unp, "0x62=0x06 must precede WRSR unprotect");
        assert!(pos_wrsr_unp < pos_prog_init, "WRSR unprotect must precede program_init");
        assert!(pos_prog_init < pos_first_long_write, "program_init (0x6D=0x02) must precede flag preservation writes");
        assert!(pos_first_long_write < pos_reset);
        // No exit_isp_nonreset (0x6F cleared to 0x01) on normal reset path
        assert!(!w.iter().any(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x6F && (x[9] & 0x80) == 0));
    }

    #[test]
    fn flash_session_error_restores_sr_wp_and_exits_isp() {
        let (a, b) = slots();
        let image = vec![0xFFu8; 56 * BANK_SIZE as usize];
        let m = MockHid::new();
        script_prep(&m);
        script_sr_unprotect(&m);
        m.mwrite(); // program_init
        m.script_read_range(&[0xFF; 5]); // flag already FF (skip flag clear)
        // First bank (113) erase succeeds, but range CRC returns wrong value 0x00 != 0xDE
        for _ in 0..6 { m.mwrite(); }
        m.idle();
        m.script_range_crc(0x00);
        // Error recovery must run: sr_reprotect + wp_restore (0x223B before 0x109B) + exit_isp_nonreset
        // Page cache is still 0x22 (no transport error invalidated it), so 0x223B skips page select.
        script_restore(&m, false);
        script_exit_isp_nonreset(&m);

        let mut io = m.clone();
        let err = flash_session(&mut io, &image, Some((&a, &b))).unwrap_err();
        assert!(err.to_string().contains("0xDE"));

        let w = m.writes();
        // SR1 reprotect to 0xFC happened
        assert!(w.iter().any(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x64 && x[9] == 0xFC));
        // exit_isp_nonreset ran (0x6F bit 7 cleared)
        assert!(w.iter().any(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x6F && (x[9] & 0x80) == 0));
        // Never committed flag or reset MCU
        assert!(!w.iter().any(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0xEE));
        assert!(!w.iter().any(|x| x[3] == 0x94 && x[8] == 0x70 && x[4] == 6));
    }

    #[test]
    fn flash_session_sr_unprotect_failure_still_restores_and_exits() {
        let (a, b) = slots();
        let image = vec![0xFFu8; 56 * BANK_SIZE as usize];
        let m = MockHid::new();
        script_prep(&m);
        // sr_unprotect: 0x62=0x06 OK, WRSR runs, but SR1 read-back stays 0xFC -> error
        m.mwrite();
        m.mread(&[0x06]);
        for _ in 0..3 { m.script_wrsr(); }
        m.script_read_sr(0xFC); // failed to unprotect
        m.script_read_sr(0x00);
        // Recovery: sr_reprotect + wp_restore + exit_isp_nonreset
        script_restore(&m, false);
        script_exit_isp_nonreset(&m);

        let mut io = m.clone();
        assert!(flash_session(&mut io, &image, Some((&a, &b))).is_err());

        let w = m.writes();
        assert!(w.iter().any(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x6F && (x[9] & 0x80) == 0));
        // No erase or program emitted
        assert!(!w.iter().any(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x6D));
    }

    #[test]
    fn flash_session_no_backup_reads_bank0_table_live_before_write_phase() {
        let mut table = util::parse_hex("01 00 04 e3 05 00 02 00 39 00 0e 00 0e 00 00 e0 09 e3 ff ff").unwrap();
        table.extend(util::parse_hex("01 00 04 f3 05 00 3a 00 71 00 0f 00 0f 00 00 f0 09 f3 ff ff").unwrap());
        let image = vec![0xFFu8; 56 * BANK_SIZE as usize];
        let m = MockHid::new();
        // Dual-slot CA query returns bogus bank (99) so live bank-0 cross-check must fail cleanly
        m.ack(0x6E);
        m.ack(0x6A);
        m.read_resp(0x6B, &[0x00]);
        m.ack(0x6A); m.ack(0x6A); m.read_resp(0x6B, &[0xCA, 0x00]);
        m.ack(0x6A); m.ack(0x6A); m.read_resp(0x6B, &[0xCA, 99, 0x00, 0x38, 0x00]);
        m.ack(0x6A); m.ack(0x6A); m.read_resp(0x6B, &[0xCA, 0x00, 0x01, 0xF3, 0x04]);
        m.ack(0x6A); m.ack(0x6E); m.read_resp(0x6F, &[0x01]);
        // ISP entry + scaler/flash ID + live 40 B bank-0 table read + non-resetting exit
        script_verify_isp_entry(&m, false);
        m.script_read_range(&table);
        script_exit_isp_nonreset(&m);

        let mut io = m.clone();
        let err = flash_session(&mut io, &image, None).unwrap_err();
        assert!(err.to_string().contains("does not match the inactive slot"));
        // Verify zero write-phase ops (no WREN 0x62, no WRSR 0x60=0x68, no erase 0x60=0xB8)
        let w = m.writes();
        assert!(!w.iter().any(|x| x[3] == 0x94 && x[4] == 2 && (x[8] == 0x62 || (x[8] == 0x60 && (x[9] == 0x68 || x[9] == 0xB8)))));
    }

    #[test]
    fn append_ext_preserves_dots_in_filenames() {
        let p = Path::new("/tmp/dump.2026.12");
        assert_eq!(util::append_ext(p, ".json"), PathBuf::from("/tmp/dump.2026.12.json"));
        assert_eq!(util::append_ext(p, ".edid"), PathBuf::from("/tmp/dump.2026.12.edid"));
    }

    #[test]
    fn load_scaler_payload_handles_56_bank_and_8m_backups() {
        let tmp = std::env::temp_dir().join(format!("msiflash-scaler-load-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let hdr_a = b"010\xff\x02\xffMPG272UX OLED\xffSDC QMC265AA01-D01\xff\xff";
        let hdr_b = b"021\xff\x02\xffMPG272UX OLED\xffSDC QMC265AA01-D01\xff\xaf\xff";

        // 1. Direct 56-bank update payload
        let mut p56 = vec![0xFFu8; 56 * BANK_SIZE as usize];
        p56[0x00F800..0x00F800 + hdr_b.len()].copy_from_slice(hdr_b);
        let p56_path = tmp.join("FW.021.bin");
        fs::write(&p56_path, &p56).unwrap();
        let (got, id, _) = load_scaler_payload(&p56_path, None).unwrap();
        assert_eq!(got.len(), p56.len());
        assert_eq!(id.fw_version, "021");
        // --from-slot refused on a 56-bank payload
        assert!(load_scaler_payload(&p56_path, Some(SlotChoice::A)).is_err());

        // 2. 8 MiB backup dump with Slot A = FW.010 and Slot B = FW.021
        let mut dump = vec![0xFFu8; FLASH_SIZE as usize];
        let tab_a = util::parse_hex("01 00 04 e3 05 00 02 00 39 00 0e 00 0e 00 00 e0 09 e3 ff ff").unwrap();
        let tab_b = util::parse_hex("01 00 04 f3 05 00 3a 00 71 00 0f 00 0f 00 00 f0 09 f3 ff ff").unwrap();
        dump[TABLE_A_OFFSET..TABLE_A_OFFSET + 20].copy_from_slice(&tab_a);
        dump[TABLE_B_OFFSET..TABLE_B_OFFSET + 20].copy_from_slice(&tab_b);
        dump[0x02F800..0x02F800 + hdr_a.len()].copy_from_slice(hdr_a);
        dump[0x3AF800..0x3AF800 + hdr_b.len()].copy_from_slice(hdr_b);
        let bak_path = tmp.join("scaler_bak.bin");
        fs::write(&bak_path, &dump).unwrap();

        // Without sidecar or --from-slot: refused
        assert!(load_scaler_payload(&bak_path, None).is_err());
        // With explicit --from-slot a / b (no sidecar required): works
        let (_, id_a, _) = load_scaler_payload(&bak_path, Some(SlotChoice::A)).unwrap();
        assert_eq!(id_a.fw_version, "010");
        let (_, id_b, _) = load_scaler_payload(&bak_path, Some(SlotChoice::B)).unwrap();
        assert_eq!(id_b.fw_version, "021");

        // With validated sidecar recording active_slot = "B": auto-selects Slot B
        let sc = Sidecar::new(
            "scaler-rtd2739",
            &dump,
            true,
            serde_json::json!({"active_slot": "B"}),
        );
        fs::write(
            util::append_ext(&bak_path, ".json"),
            serde_json::to_vec(&sc).unwrap(),
        )
        .unwrap();
        let (_, id_auto, src) = load_scaler_payload(&bak_path, None).unwrap();
        assert_eq!(id_auto.fw_version, "021");
        assert!(src.contains("Slot B"));
        // Explicit --from-slot a overrides recorded active_slot "B"
        let (_, id_ov, _) = load_scaler_payload(&bak_path, Some(SlotChoice::A)).unwrap();
        assert_eq!(id_ov.fw_version, "010");

        let _ = fs::remove_dir_all(&tmp);
    }

    fn script_verify_isp_entry(m: &MockHid, with_ca: bool) {
        if with_ca {
            m.ack(0x6E); // wake
            m.ack(0x6A); // probe
            m.read_resp(0x6B, &[0x00]);
            m.ack(0x6A); m.ack(0x6A); m.read_resp(0x6B, &[0xCA, 0x00]);
            // CA 02 -> start_bank=58 (Slot B inactive, so Slot A is active)
            m.ack(0x6A); m.ack(0x6A); m.read_resp(0x6B, &[0xCA, 0x3A, 0x00, 0x38, 0x00]);
            m.ack(0x6A); m.ack(0x6A); m.read_resp(0x6B, &[0xCA, 0x00, 0x01, 0xF3, 0x04]);
            m.ack(0x6A); // restore 71 01
            m.ack(0x6E); // restore 23
            m.read_resp(0x6F, &[0x01]);
        }
        // isp_enter
        m.mwrite();
        m.mread(&[0x81]);
        // identify_scaler + branches
        m.script_read_scaler(true, 0xD4);
        m.script_read_scaler(false, 0x12);
        m.script_read_scaler(true, 0x00);
        m.script_read_scaler(true, 0x00);
        // identify_flash
        for _ in 0..3 { m.mwrite(); }
        m.idle();
        m.mread(&[0xC8]); m.mread(&[0x40]); m.mread(&[0x17]);
        for _ in 0..6 { m.mwrite(); }
        m.idle();
        m.mread(&[0x16]);
        for _ in 0..3 { m.mwrite(); }
        m.idle();
        m.mread(&[0xC8]); m.mread(&[0x40]); m.mread(&[0x17]);
        for _ in 0..6 { m.mwrite(); }
        m.idle();
        m.mread(&[0xC8]); m.mread(&[0x16]);
    }

    #[test]
    fn verify_session_fast_checks_header_and_56_bank_crcs_and_exits_isp() {
        let mut image = vec![0xFFu8; 56 * BANK_SIZE as usize];
        let hdr = b"021\xff\x02\xffMPG272UX OLED\xffSDC QMC265AA01-D01\xff\xaf\xff";
        image[0x00F800..0x00F800 + hdr.len()].copy_from_slice(hdr);
        let mut table = util::parse_hex("01 00 04 e3 05 00 02 00 39 00 0e 00 0e 00 00 e0 09 e3 ff ff").unwrap();
        table.extend(util::parse_hex("01 00 04 f3 05 00 3a 00 71 00 0f 00 0f 00 00 f0 09 f3 ff ff").unwrap());
        let hdr48 = &image[0x00F800..0x00F800 + SLOT_IDENTITY_LEN];

        // Happy path: all 56 hardware CRCs match active Slot A (banks 2..57)
        let m = MockHid::new();
        script_verify_isp_entry(&m, true);
        m.script_read_range(&table);
        m.script_read_range(hdr48);
        for i in 0..56 {
            let sw = crc8(&image[i * BANK_SIZE as usize..(i + 1) * BANK_SIZE as usize]);
            m.script_range_crc(sw);
        }
        script_exit_isp_nonreset(&m);
        let mut io = m.clone();
        let rep = verify_session(&mut io, &image, None, false).unwrap();
        assert_eq!(rep.total_banks, 56);
        assert!(rep.header_matched);
        assert_eq!(rep.flash_fw.as_deref(), Some("021"));
        assert!(rep.crc_mismatches.is_empty());
        assert!(rep.target_label.contains("Slot A"));

        // Mismatch path: bank 5 (index 3) CRC disagrees -> reported cleanly & ISP still exited
        let m2 = MockHid::new();
        script_verify_isp_entry(&m2, false);
        m2.script_read_range(&table);
        m2.script_read_range(hdr48);
        for i in 0..56 {
            let sw = crc8(&image[i * BANK_SIZE as usize..(i + 1) * BANK_SIZE as usize]);
            m2.script_range_crc(if i == 3 { sw ^ 0xFF } else { sw });
        }
        script_exit_isp_nonreset(&m2);
        let mut io2 = m2.clone();
        let rep2 = verify_session(&mut io2, &image, Some(SlotChoice::B), false).unwrap();
        assert_eq!(rep2.crc_mismatches, vec![61]); // Slot B start_bank=58, index 3 -> bank 61
    }

    #[test]
    fn verify_existing_backup_accepts_both_56_bank_slot_and_8m_full() {
        let tmp = std::env::temp_dir().join(format!("msiflash-bak-verify-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let edid = vec![0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00];
        let mut table = util::parse_hex("01 00 04 e3 05 00 02 00 39 00 0e 00 0e 00 00 e0 09 e3 ff ff").unwrap();
        table.extend(util::parse_hex("01 00 04 f3 05 00 3a 00 71 00 0f 00 0f 00 00 f0 09 f3 ff ff").unwrap());

        // 56-bank active-slot backup
        let mut slot_bak = vec![0xFFu8; 56 * BANK_SIZE as usize];
        let hdr = b"021\xff\x02\xffMPG272UX OLED\xffSDC QMC265AA01-D01\xff\xaf\xff";
        slot_bak[0x00F800..0x00F800 + hdr.len()].copy_from_slice(hdr);
        let slot_path = tmp.join("slot.bin");
        fs::write(&slot_path, &slot_bak).unwrap();
        fs::write(util::append_ext(&slot_path, ".edid"), &edid).unwrap();
        let sc = Sidecar::new(
            "scaler-rtd2739-slot",
            &slot_bak,
            true,
            serde_json::json!({
                "backup_kind": "active-slot",
                "active_slot": "B",
                "bank0_table_hex": util::hex(&table),
                "edid_file": "slot.bin.edid",
                "edid_sha256": util::sha256_hex(&edid),
            }),
        );
        fs::write(util::append_ext(&slot_path, ".json"), serde_json::to_vec(&sc).unwrap()).unwrap();
        let (a, b, got_edid) = verify_existing_backup(&slot_path, &models::MPG272URX).unwrap();
        assert_eq!((a.start_bank, b.start_bank), (2, 58));
        assert_eq!(got_edid, Some(edid));
        // Cross-model refusal: 272URX backup must be refused for 322URX profile.
        assert!(verify_existing_backup(&slot_path, &models::MPG322URX).is_err());

        // Missing .edid is refused unless sidecar explicitly marks edid_available=false.
        let _ = fs::remove_file(util::append_ext(&slot_path, ".edid"));
        assert!(verify_existing_backup(&slot_path, &models::MPG272URX).is_err());
        let mut sc_no_edid = sc;
        sc_no_edid.checks["edid_available"] = serde_json::json!(false);
        fs::write(
            util::append_ext(&slot_path, ".json"),
            serde_json::to_vec(&sc_no_edid).unwrap(),
        )
        .unwrap();
        let (_, _, got_none) = verify_existing_backup(&slot_path, &models::MPG272URX).unwrap();
        assert_eq!(got_none, None);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn verify_and_flash_sessions_exit_isp_cleanly_when_cancelled() {
        let mut image = vec![0xFFu8; 56 * BANK_SIZE as usize];
        let hdr = b"021\xff\x02\xffMPG272UX OLED\xffSDC QMC265AA01-D01\xff\xaf\xff";
        image[0x00F800..0x00F800 + hdr.len()].copy_from_slice(hdr);
        let mut table = util::parse_hex("01 00 04 e3 05 00 02 00 39 00 0e 00 0e 00 00 e0 09 e3 ff ff").unwrap();
        table.extend(util::parse_hex("01 00 04 f3 05 00 3a 00 71 00 0f 00 0f 00 00 f0 09 f3 ff ff").unwrap());

        // 1a) verify_session cancelled during dual_slot_query -> completes 0x6A->0x6E restore and aborts BEFORE entering ISP.
        let m0 = MockHid::new();
        m0.ack(0x6E);
        m0.ack(0x6A);
        m0.read_resp(0x6B, &[0x00]);
        m0.ack(0x6A); m0.ack(0x6A); m0.read_resp(0x6B, &[0xCA, 0x00]);
        m0.ack(0x6A); m0.ack(0x6A); m0.read_resp(0x6B, &[0xCA, 0x3A, 0x00, 0x38, 0x00]);
        m0.ack(0x6A); m0.ack(0x6A); m0.read_resp(0x6B, &[0xCA, 0x00, 0x01, 0xF3, 0x04]);
        m0.ack(0x6A); // control_restore 71 01
        m0.ack(0x6E); // control_restore 23
        m0.read_resp(0x6F, &[0x01]);
        let mut io0 = m0.clone();
        util::set_test_cancelled(true);
        let res0 = verify_session(&mut io0, &image, None, true);
        util::set_test_cancelled(false);
        assert_eq!(res0.err().unwrap().kind(), io::ErrorKind::Interrupted);
        assert!(m0.writes().iter().any(|w| w[3] == 0x6A && w[8] == 0x71 && w[9] == 0x01));
        assert!(!m0.writes().iter().any(|w| w[3] == 0x94 && w[8] == 0x6F));

        // 1b) verify_session (--full, explicit slot) cancelled inside 4 KiB read loop -> runs exit_isp_nonreset.
        let m = MockHid::new();
        script_verify_isp_entry(&m, false);
        m.script_read_range(&table);
        m.script_read_range(&image[0x00F800..0x00F800 + SLOT_IDENTITY_LEN]);
        script_exit_isp_nonreset(&m);

        let mut io = m.clone();
        util::set_test_cancelled(true);
        let res = verify_session(&mut io, &image, Some(SlotChoice::A), true);
        util::set_test_cancelled(false);
        assert_eq!(res.err().unwrap().kind(), io::ErrorKind::Interrupted);
        assert!(
            m.writes()
                .iter()
                .any(|w| w[3] == 0x94 && w[4] == 2 && w[8] == 0x6F && (w[9] & 0x80) == 0),
            "verify_session must issue exit_isp_nonreset on Ctrl-C"
        );

        // 2) flash_session: cancel before sr_unprotect -> must restore SR/#WP and exit ISP cleanly.
        let (a, b) = slots();
        let m2 = MockHid::new();
        script_prep(&m2);
        script_restore(&m2, false);
        script_exit_isp_nonreset(&m2);

        let mut io2 = m2.clone();
        util::set_test_cancelled(true);
        let res2 = flash_session(&mut io2, &image, Some((&a, &b)));
        util::set_test_cancelled(false);
        let err2 = res2.expect_err("cancelled flash must abort");
        assert_eq!(err2.kind(), io::ErrorKind::Interrupted);
        assert!(
            m2.writes()
                .iter()
                .any(|w| w[3] == 0x94 && w[4] == 2 && w[8] == 0x6F && (w[9] & 0x80) == 0),
            "flash_session must restore protection and issue exit_isp_nonreset on Ctrl-C"
        );
    }
}