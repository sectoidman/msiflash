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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaultKind {
    Timeout,
    Nack,
    Cancel,
}

enum SimPage {
    Blank,
    Data(Box<[u8; 4096]>),
}

/// Stateful RTD2739 + GD25Q64C hardware simulator implementing `HidIo`.
/// Enforces real protocol state invariants (0x6E/0x6A port exclusivity,
/// ISP mode, post-ISP UART cooldown, SR/#WP write protection, and blocked
/// flash banks) and supports single-shot fault injection at any I/O step.
struct StatefulScalerHid {
    port_6a: bool,
    in_isp: bool,
    post_isp_cooldown: bool,
    mcu_reset: bool,
    ca_sub: u8,
    pending_6b: Vec<u8>,
    pending_6f: Vec<u8>,
    mcu_reg_ptr: u8,
    mcu_regs: [u8; 256],
    scaler_page: u8,
    scaler_reg: u8,
    wp_109b: u8,
    wp_223b: u8,
    sr: [u8; 3],
    read_ptr: u32,
    prog_buf: Vec<u8>,
    long_write_slave: u8,
    long_write_len: usize,
    long_write_buf: Vec<u8>,
    base_flash: std::rc::Rc<[u8]>,
    /// Copy-on-write 4 KiB page overrides so thousands of fault-injection
    /// iterations never clone the 8 MiB backing flash.
    dirty_pages: std::collections::BTreeMap<usize, SimPage>,
    /// Shared memo table for clean `(start, end)` hardware CRC-8 queries.
    crc_cache: std::rc::Rc<std::cell::RefCell<std::collections::HashMap<(usize, usize), u8>>>,
    responses: std::collections::VecDeque<io::Result<[u8; 64]>>,
    write_step: usize,
    fault_at: Option<(usize, FaultKind)>,
    entered_isp: bool,
    cleanup_start: Option<usize>,
    first_erase_step: Option<usize>,
    first_prog_step: Option<usize>,
}

impl StatefulScalerHid {
    fn new(
        base_flash: std::rc::Rc<[u8]>,
        crc_cache: std::rc::Rc<std::cell::RefCell<std::collections::HashMap<(usize, usize), u8>>>,
    ) -> Self {
        assert_eq!(base_flash.len(), FLASH_SIZE as usize);
        Self {
            port_6a: false,
            in_isp: false,
            post_isp_cooldown: false,
            mcu_reset: false,
            ca_sub: 0,
            pending_6b: vec![0x00],
            pending_6f: vec![0x01],
            mcu_reg_ptr: 0,
            mcu_regs: [0u8; 256],
            scaler_page: 0,
            scaler_reg: 0,
            wp_109b: 0x00,
            wp_223b: 0x00,
            sr: [0xFC, 0x00, 0x20],
            read_ptr: 0,
            prog_buf: Vec::new(),
            long_write_slave: 0,
            long_write_len: 0,
            long_write_buf: Vec::new(),
            base_flash,
            dirty_pages: std::collections::BTreeMap::new(),
            crc_cache,
            responses: std::collections::VecDeque::new(),
            write_step: 0,
            fault_at: None,
            entered_isp: false,
            cleanup_start: None,
            first_erase_step: None,
            first_prog_step: None,
        }
    }

    fn flash_read_slice(&self, start: usize, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut pos = start;
        let mut rem = len;
        while rem > 0 {
            let addr = pos & 0x00FF_FFFF;
            let page = addr >> 12;
            let off = addr & 0xFFF;
            let n = rem.min(4096 - off);
            if addr >= self.base_flash.len() {
                out.resize(out.len() + n, 0xFF);
            } else {
                match self.dirty_pages.get(&page) {
                    Some(SimPage::Blank) => out.resize(out.len() + n, 0xFF),
                    Some(SimPage::Data(p)) => out.extend_from_slice(&p[off..off + n]),
                    None => out.extend_from_slice(&self.base_flash[addr..addr + n]),
                }
            }
            pos = (pos + n) & 0x00FF_FFFF;
            rem -= n;
        }
        out
    }

    fn flash_page_mut(&mut self, page: usize) -> &mut [u8; 4096] {
        let base = &self.base_flash;
        let entry = self.dirty_pages.entry(page).or_insert_with(|| {
            let mut arr = Box::new([0xFFu8; 4096]);
            arr.copy_from_slice(&base[page * 4096..(page + 1) * 4096]);
            SimPage::Data(arr)
        });
        if matches!(entry, SimPage::Blank) {
            *entry = SimPage::Data(Box::new([0xFFu8; 4096]));
        }
        match entry {
            SimPage::Data(arr) => arr.as_mut(),
            SimPage::Blank => unreachable!(),
        }
    }

    fn flash_erase_range(&mut self, addr: usize, len: usize) {
        assert_eq!(addr & 0xFFF, 0);
        assert_eq!(len & 0xFFF, 0);
        for p in (addr >> 12)..((addr + len) >> 12) {
            self.dirty_pages.insert(p, SimPage::Blank);
        }
    }

    fn flash_and_write(&mut self, addr: usize, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            let a = addr + i;
            self.flash_page_mut(a >> 12)[a & 0xFFF] &= b;
        }
    }

    fn flash_crc8(&self, start: usize, end: usize) -> u8 {
        let p0 = start >> 12;
        let p1 = end >> 12;
        if self.dirty_pages.range(p0..=p1).next().is_none() {
            if let Some(&c) = self.crc_cache.borrow().get(&(start, end)) {
                return c;
            }
            let c = crc8(&self.base_flash[start..=end]);
            self.crc_cache.borrow_mut().insert((start, end), c);
            return c;
        }
        if (p0..=p1).all(|p| matches!(self.dirty_pages.get(&p), Some(SimPage::Blank))) {
            let len = end - start + 1;
            if let Some(&c) = self.crc_cache.borrow().get(&(usize::MAX, len)) {
                return c;
            }
            let c = crc8(&vec![0xFFu8; len]);
            self.crc_cache.borrow_mut().insert((usize::MAX, len), c);
            return c;
        }
        crc8(&self.flash_read_slice(start, end - start + 1))
    }

    fn wp_released(&self) -> bool {
        (self.wp_109b & 0x0F) == 0x01 && (self.wp_223b & 0x01) == 0x01
    }

    fn push_ack(&mut self, slave: u8, ok: bool) {
        if !ok {
            self.push_nack(slave, 0);
            return;
        }
        let mut r = [0u8; 64];
        r[0] = 0x05;
        r[1] = 1;
        r[3] = slave;
        r[6] = 1;
        self.responses.push_back(Ok(r));
    }

    fn push_nack(&mut self, slave: u8, len: usize) {
        let total = if slave & 1 == 1 { len.div_ceil(56).max(1) } else { 1 };
        for i in 0..total {
            let mut r = [0u8; 64];
            r[0] = 0x05;
            r[1] = total as u8;
            r[2] = i as u8;
            if i == 0 {
                r[3] = slave;
                r[4..6].copy_from_slice(&(len as u16).to_le_bytes());
                r[6] = 0; // NACK
            }
            self.responses.push_back(Ok(r));
        }
    }

    fn push_read(&mut self, slave: u8, data: &[u8]) {
        let total = data.len().div_ceil(56).max(1);
        for i in 0..total {
            let mut r = [0u8; 64];
            r[0] = 0x05;
            r[1] = total as u8;
            r[2] = i as u8;
            if i == 0 {
                r[3] = slave;
                r[4..6].copy_from_slice(&(data.len() as u16).to_le_bytes());
                r[6] = 1;
            }
            let start = i * 56;
            let end = (start + 56).min(data.len());
            r[8..8 + (end - start)].copy_from_slice(&data[start..end]);
            self.responses.push_back(Ok(r));
        }
    }

    fn handle_write_payload(&mut self, slave: u8, data: &[u8]) {
        match slave {
            0x6E => {
                if self.port_6a {
                    self.push_ack(0x6E, false);
                    return;
                }
                if data == [0x71, 0x81, 0xAA, 0x34] {
                    self.port_6a = true;
                } else if data == [0x23] {
                    self.pending_6f = vec![0x01];
                }
                self.push_ack(0x6E, true);
            }
            0x6A => {
                if !self.port_6a {
                    self.push_ack(0x6A, false);
                    return;
                }
                if data == [0x71, 0x01] {
                    self.port_6a = false;
                } else if data == [0x00] {
                    self.pending_6b = vec![0x00];
                } else if data.len() == 2 && data[0] == 0xCA {
                    self.ca_sub = data[1];
                } else if data == [0xCA] {
                    self.pending_6b = match self.ca_sub {
                        0x01 => vec![0xCA, 0x00],
                        0x02 => vec![0xCA, 0x3A, 0x00, 0x38, 0x00],
                        0x04 => vec![0xCA, 0x00, 0x01, 0xF3, 0x04],
                        _ => vec![0x00],
                    };
                }
                self.push_ack(0x6A, true);
            }
            0x94 => {
                if data.len() == 1 {
                    self.mcu_reg_ptr = data[0];
                } else if data.len() == 2 {
                    let (reg, val) = (data[0], data[1]);
                    match reg {
                        0x6F => {
                            if val == 0x81 {
                                self.in_isp = true;
                                self.entered_isp = true;
                                self.post_isp_cooldown = false;
                                self.mcu_regs[0x6F] = 0x91; // ISP enabled + write buf ready
                            } else if (val & 0x80) == 0 {
                                self.in_isp = false;
                                self.post_isp_cooldown = true;
                                self.cleanup_start.get_or_insert(self.write_step.saturating_sub(3));
                                self.mcu_regs[0x6F] = val & 0x7F;
                            } else if (val & 0x04) != 0 {
                                let s = ((self.mcu_regs[0x64] as usize) << 16)
                                    | ((self.mcu_regs[0x65] as usize) << 8)
                                    | (self.mcu_regs[0x66] as usize);
                                let e = ((self.mcu_regs[0x72] as usize) << 16)
                                    | ((self.mcu_regs[0x73] as usize) << 8)
                                    | (self.mcu_regs[0x74] as usize);
                                self.mcu_regs[0x75] = self.flash_crc8(s, e);
                                self.mcu_regs[0x6F] = val & !0x04;
                            } else if (val & 0x20) != 0 {
                                assert!(self.in_isp && self.wp_released(), "program requires ISP + #WP released");
                                assert!(self.sr[0] == 0 && self.sr[1] == 0, "program requires SR1/SR2 unprotected");
                                assert_eq!(self.mcu_regs[0x62], 0x06, "program requires WREN reg 0x62=0x06");
                                let addr = ((self.mcu_regs[0x64] as usize) << 16)
                                    | ((self.mcu_regs[0x65] as usize) << 8)
                                    | (self.mcu_regs[0x66] as usize);
                                let len = self.mcu_regs[0x71] as usize + 1;
                                assert_eq!(self.prog_buf.len(), len);
                                let in_slot_b = addr >= 58 * BANK_SIZE as usize && addr + len <= 114 * BANK_SIZE as usize;
                                let in_flag_b = addr >= 0x01F000 && addr + len <= 0x020000;
                                assert!(in_slot_b || in_flag_b, "program address {addr:#x}+{len} outside inactive Slot B / flag");
                                let prog = self.prog_buf.clone();
                                if addr >= 58 * BANK_SIZE as usize {
                                    self.first_prog_step.get_or_insert(self.write_step.saturating_sub(1));
                                }
                                self.flash_and_write(addr, &prog);
                                self.mcu_regs[0x6F] = val & !0x20;
                            } else {
                                self.mcu_regs[0x6F] = val;
                            }
                        }
                        0xF4 => self.scaler_reg = val,
                        0xF5 => {
                            if self.scaler_reg == 0x9F {
                                self.scaler_page = val;
                            } else {
                                match ((self.scaler_page as u16) << 8) | (self.scaler_reg as u16) {
                                    0x109B => self.wp_109b = val,
                                    0x223B => self.wp_223b = val,
                                    _ => {}
                                }
                            }
                        }
                        0x60 => {
                            self.mcu_regs[0x60] = val & !0x01;
                            match val {
                                0x47 => {
                                    self.mcu_regs[0x67] = 0xC8;
                                    self.mcu_regs[0x68] = 0x40;
                                    self.mcu_regs[0x69] = 0x17;
                                }
                                0x5B => self.mcu_regs[0x67] = 0x16,
                                0x5D => {
                                    self.mcu_regs[0x67] = 0xC8;
                                    self.mcu_regs[0x68] = 0x16;
                                }
                                0x43 => {
                                    self.mcu_regs[0x67] = match self.mcu_regs[0x61] {
                                        0x05 => self.sr[0],
                                        0x35 => self.sr[1],
                                        0x15 => self.sr[2],
                                        _ => 0,
                                    };
                                }
                                0x69 => {
                                    assert!(self.in_isp && self.wp_released(), "WRSR requires ISP + #WP released");
                                    if self.mcu_regs[0x61] == 0x01 && self.mcu_regs[0x64] == 0xFC {
                                        // sr_reprotect begins 3 writes earlier (0x60=0x68, 0x61=0x01, 0x64=0xFC, 0x60=0x69)
                                        self.cleanup_start.get_or_insert(self.write_step.saturating_sub(4));
                                    }
                                    match self.mcu_regs[0x61] {
                                        0x01 => self.sr[0] = self.mcu_regs[0x64],
                                        0x31 => self.sr[1] = self.mcu_regs[0x64],
                                        0x11 => self.sr[2] = self.mcu_regs[0x64],
                                        _ => panic!("unexpected WRSR opcode"),
                                    }
                                }
                                0xB9 => {
                                    assert!(self.in_isp && self.wp_released(), "erase requires ISP + #WP released");
                                    assert!(self.sr[0] == 0 && self.sr[1] == 0, "erase requires SR1/SR2 unprotected");
                                    assert_eq!(self.mcu_regs[0x62], 0x06, "erase requires WREN reg 0x62=0x06");
                                    let addr = ((self.mcu_regs[0x64] as usize) << 16)
                                        | ((self.mcu_regs[0x65] as usize) << 8)
                                        | (self.mcu_regs[0x66] as usize);
                                    match self.mcu_regs[0x61] {
                                        0xD8 => {
                                            let bank = self.mcu_regs[0x64];
                                            assert!((58..=113).contains(&bank), "erase bank {bank} outside inactive Slot B");
                                            self.flash_erase_range(addr, BANK_SIZE as usize);
                                        }
                                        0x20 => {
                                            assert_eq!(addr, 0x01F000, "sector erase outside Slot B flag sector");
                                            self.first_erase_step.get_or_insert(self.write_step.saturating_sub(1));
                                            self.flash_erase_range(addr, 4096);
                                        }
                                        op => panic!("unexpected erase opcode {op:#x}"),
                                    }
                                }
                                _ => {}
                            }
                        }
                        0x6A if val == 0x03 => {
                            self.read_ptr = ((self.mcu_regs[0x64] as u32) << 16)
                                | ((self.mcu_regs[0x65] as u32) << 8)
                                | (self.mcu_regs[0x66] as u32);
                        }
                        0xEE if (val & 0x02) != 0 => {
                            self.mcu_reset = true;
                            self.in_isp = false;
                            self.cleanup_start.get_or_insert(self.write_step.saturating_sub(3));
                        }
                        _ => self.mcu_regs[reg as usize] = val,
                    }
                } else if data.len() > 2 && data[0] == 0x70 {
                    self.prog_buf = data[1..].to_vec();
                }
                self.push_ack(0x94, true);
            }
            _ => panic!("unexpected write slave {slave:#x}"),
        }
    }

    fn handle_read_req(&mut self, slave: u8, len: usize) {
        let payload: Vec<u8> = match slave {
            0x6B => {
                assert!(self.port_6a, "read 0x6B while debug port is on 0x6E");
                self.pending_6b.clone()
            }
            0x6F => {
                assert!(!self.port_6a, "read 0x6F while debug port is on 0x6A");
                self.pending_6f.clone()
            }
            0x95 => match self.mcu_reg_ptr {
                0xF5 => {
                    let v = match ((self.scaler_page as u16) << 8) | (self.scaler_reg as u16) {
                        0x0000 => 0xD4,
                        0x000F => 0x12,
                        0x6666 | 0x6C66 => 0x00,
                        0x109B => self.wp_109b,
                        0x223B => self.wp_223b,
                        _ => 0x00,
                    };
                    vec![v; len]
                }
                0x70 => {
                    let out = self.flash_read_slice(self.read_ptr as usize, len);
                    self.read_ptr = (self.read_ptr + len as u32) & 0x00FF_FFFF;
                    out
                }
                reg => vec![self.mcu_regs[reg as usize]; len],
            },
            _ => panic!("unexpected read slave {slave:#x}"),
        };
        assert_eq!(payload.len(), len, "slave {slave:#x} reply len mismatch");
        self.push_read(slave, &payload);
    }
}

impl HidIo for StatefulScalerHid {
    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        assert_eq!(buf.len(), 64);
        assert!(
            !(buf[0] == 0x01 && self.post_isp_cooldown),
            "RID 0x01 UART query sent immediately after exit_isp_nonreset (post-ISP cooldown)"
        );
        assert_eq!(buf[0], 0x05);
        let step = self.write_step;
        self.write_step += 1;

        let total = buf[1];
        let idx = buf[2];
        if total > 1 {
            if idx == 0 {
                self.long_write_slave = buf[3];
                self.long_write_len = util::le16(&buf[4..6]) as usize;
                self.long_write_buf.clear();
            }
            let need = (self.long_write_len - self.long_write_buf.len()).min(56);
            self.long_write_buf.extend_from_slice(&buf[8..8 + need]);
            if idx + 1 < total {
                if let Some((at, kind)) = self.fault_at {
                    if step == at {
                        self.fault_at = None;
                        match kind {
                            FaultKind::Timeout => {
                                return Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "injected mid-long-write timeout",
                                ));
                            }
                            // Intermediate long-write packets have no ACK; NACK on the final packet.
                            FaultKind::Nack => self.fault_at = Some((step + (total - 1 - idx) as usize, FaultKind::Nack)),
                            FaultKind::Cancel => util::set_test_cancelled(true),
                        }
                    }
                }
                return Ok(());
            }
            // Final packet of long write: inject or execute.
            if let Some((at, kind)) = self.fault_at {
                if step == at {
                    self.fault_at = None;
                    match kind {
                        FaultKind::Timeout => {
                            self.responses.push_back(Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "injected timeout",
                            )));
                            return Ok(());
                        }
                        FaultKind::Nack => {
                            self.push_ack(self.long_write_slave, false);
                            return Ok(());
                        }
                        FaultKind::Cancel => util::set_test_cancelled(true),
                    }
                }
            }
            let data = std::mem::take(&mut self.long_write_buf);
            self.handle_write_payload(self.long_write_slave, &data);
            return Ok(());
        }

        let slave = buf[3];
        let len = util::le16(&buf[4..6]) as usize;
        if let Some((at, kind)) = self.fault_at {
            if step == at {
                self.fault_at = None;
                match kind {
                    FaultKind::Timeout => {
                        self.responses.push_back(Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "injected timeout",
                        )));
                        return Ok(());
                    }
                    FaultKind::Nack => {
                        self.push_nack(slave, len);
                        return Ok(());
                    }
                    FaultKind::Cancel => util::set_test_cancelled(true),
                }
            }
        }
        if slave & 1 == 1 {
            self.handle_read_req(slave, len);
        } else {
            self.handle_write_payload(slave, &buf[8..8 + len]);
        }
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8], _timeout: Duration) -> io::Result<usize> {
        match self.responses.pop_front().expect("read without queued response") {
            Ok(pkt) => {
                buf[..64].copy_from_slice(&pkt);
                Ok(64)
            }
            Err(e) => Err(e),
        }
    }
}

fn make_sim_flash_and_image() -> (Vec<u8>, Vec<u8>) {
    let mut flash = vec![0xFFu8; FLASH_SIZE as usize];
    // Bank 0: distinct canary + valid A/B table
    flash[0] = 0x11;
    flash[1] = 0x22;
    let tab_a = util::parse_hex("01 00 04 e3 05 00 02 00 39 00 0e 00 0e 00 00 e0 09 e3 ff ff").unwrap();
    let tab_b = util::parse_hex("01 00 04 f3 05 00 3a 00 71 00 0f 00 0f 00 00 f0 09 f3 ff ff").unwrap();
    flash[TABLE_A_OFFSET..TABLE_A_OFFSET + 20].copy_from_slice(&tab_a);
    flash[TABLE_B_OFFSET..TABLE_B_OFFSET + 20].copy_from_slice(&tab_b);
    // Bank 1: Slot A active flag + Slot B flag sector with a preserved byte and stale flag
    flash[0x01E304..0x01E309].copy_from_slice(&COMMIT_FLAG);
    flash[0x01F000] = 0x77;
    flash[0x01F304..0x01F309].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0x55, 0xAA]);
    // Active Slot A (bank 2..=57): valid identity header + canary byte
    let mut image = vec![0xFFu8; 56 * BANK_SIZE as usize];
    let hdr = util::parse_hex(
        "46 57 2e 30 31 35 00 00 00 00 00 00 00 00 00 00 \
         53 44 43 20 51 4d 43 32 36 35 41 41 30 31 2d 44 \
         30 31 00 00 00 00 00 00 00 00 00 00 00 00 00 00",
    )
    .unwrap();
    image[0x00F800..0x00F800 + SLOT_IDENTITY_LEN].copy_from_slice(&hdr);
    flash[2 * BANK_SIZE as usize..2 * BANK_SIZE as usize + image.len()].copy_from_slice(&image);
    // Blocked banks 123/125/127 canaries
    for bank in [123usize, 125, 127] {
        flash[bank * BANK_SIZE as usize] = 0xCC;
    }
    (flash, image)
}

fn fault_steps(total: usize, windows: &[(usize, usize)], stride: usize) -> Vec<usize> {
    (0..total)
        .filter(|&s| windows.iter().any(|&(a, b)| s >= a && s < b) || s % stride == 0)
        .collect()
}

#[test]
fn fault_injection_scaler_sessions_preserve_hardware_invariants() {
    let (base_flash_vec, image) = make_sim_flash_and_image();
    let base_flash: std::rc::Rc<[u8]> = base_flash_vec.into();
    let crc_cache = std::rc::Rc::new(std::cell::RefCell::new(std::collections::HashMap::new()));
    let (a, b) = slots();

    // 1) dual_slot_query: Cancel at EVERY step -> must ALWAYS restore 0x6A -> 0x6E.
    let mut dq_base = StatefulScalerHid::new(base_flash.clone(), crc_cache.clone());
    assert_eq!(Tunnel::new(&mut dq_base).dual_slot_query().unwrap(), (58, 56, 0x01F304));
    assert!(!dq_base.port_6a);
    for step in 0..dq_base.write_step {
        let mut h = StatefulScalerHid::new(base_flash.clone(), crc_cache.clone());
        h.fault_at = Some((step, FaultKind::Cancel));
        let res = Tunnel::new(&mut h).dual_slot_query();
        util::set_test_cancelled(false);
        assert!(res.is_ok(), "dual_slot_query locks out Ctrl-C (step {step})");
        assert!(!h.port_6a, "debug port stranded on 0x6A after Cancel at step {step}");
    }

    // 2) verify_session (fast): Timeout, Nack, and Cancel across all unique steps.
    let mut v_base = StatefulScalerHid::new(base_flash.clone(), crc_cache.clone());
    let vr = verify_session(&mut v_base, &image, None, false).unwrap();
    assert!(vr.header_matched && vr.crc_mismatches.is_empty());
    assert!(!v_base.port_6a && !v_base.in_isp);
    let v_steps = v_base.write_step;
    let v_cleanup_start = v_base.cleanup_start.unwrap();
    let ca_steps = dq_base.write_step;

    let v_windows = [(0, 95), (v_steps.saturating_sub(25), v_steps)];
    for kind in [FaultKind::Timeout, FaultKind::Nack, FaultKind::Cancel] {
        for step in fault_steps(v_steps, &v_windows, 79) {
            let mut h = StatefulScalerHid::new(base_flash.clone(), crc_cache.clone());
            h.fault_at = Some((step, kind));
            let res = verify_session(&mut h, &image, None, false);
            util::set_test_cancelled(false);
            if kind == FaultKind::Cancel {
                assert!(!h.port_6a, "verify Cancel step {step} stranded port 0x6A");
                assert!(!h.in_isp, "verify Cancel step {step} stranded monitor in ISP");
            } else {
                assert!(res.is_err(), "verify {kind:?} at step {step} should fail");
                if step >= ca_steps {
                    assert!(!h.port_6a, "verify {kind:?} step {step} left port on 0x6A");
                    if step < v_cleanup_start {
                        assert!(!h.in_isp, "verify {kind:?} step {step} stranded monitor in ISP");
                    }
                }
            }
        }
    }

    // 3) flash_session: Timeout, Nack, and Cancel across all unique steps
    // (full prep + SR/WP unlock + flag-sector preservation + first banks +
    // entire non-blank bank 58 program/readback + commit_flag + SR/WP restore + reset).
    let mut f_base = StatefulScalerHid::new(base_flash.clone(), crc_cache.clone());
    assert_eq!(flash_session(&mut f_base, &image, Some((&a, &b))).unwrap().start_bank, a.start_bank);
    assert!(!f_base.port_6a && !f_base.in_isp && f_base.mcu_reset);
    assert_eq!(f_base.sr, [0xFC, 0x00, 0x20]);
    assert!(!f_base.wp_released());
    let f_steps = f_base.write_step;
    let f_cleanup_start = f_base.cleanup_start.unwrap();
    let f_erase = f_base.first_erase_step.unwrap();
    let f_prog = f_base.first_prog_step.unwrap();
    // Cover every step of: CA/ISP/prep/SR+WP unlock, flag-sector erase + preserved
    // page write, non-blank bank page program + first-page CRC, commit_flag,
    // SR/#WP restore, and MCU reset, plus a prime stride across identical loops.
    let f_windows = [
        (0, 115),
        (f_erase.saturating_sub(8), f_erase + 35),
        (f_prog.saturating_sub(15), f_prog + 20),
        (f_cleanup_start.saturating_sub(35), f_steps),
    ];

    for kind in [FaultKind::Timeout, FaultKind::Nack, FaultKind::Cancel] {
        for step in fault_steps(f_steps, &f_windows, 97) {
            let mut h = StatefulScalerHid::new(base_flash.clone(), crc_cache.clone());
            h.fault_at = Some((step, kind));
            let res = flash_session(&mut h, &image, Some((&a, &b)));
            util::set_test_cancelled(false);
            if kind == FaultKind::Cancel {
                assert!(!h.port_6a, "flash Cancel step {step} stranded port 0x6A");
                assert!(!h.in_isp, "flash Cancel step {step} stranded monitor in ISP");
                assert_eq!(h.sr, [0xFC, 0x00, 0x20], "flash Cancel step {step} left SR unprotected");
                assert!(!h.wp_released(), "flash Cancel step {step} left #WP released");
            } else if step >= ca_steps && step < f_cleanup_start {
                assert!(res.is_err(), "flash {kind:?} at step {step} should fail");
                assert!(!h.port_6a, "flash {kind:?} step {step} left port on 0x6A");
                assert!(!h.in_isp, "flash {kind:?} step {step} stranded monitor in ISP");
                assert_eq!(h.sr, [0xFC, 0x00, 0x20], "flash {kind:?} step {step} left SR unprotected");
                assert!(!h.wp_released(), "flash {kind:?} step {step} left #WP released");
            }
            // Protected regions must NEVER have any dirty page under any fault at any step.
            for &page in h.dirty_pages.keys() {
                let bank = page >> 4;
                assert!(
                    bank == 1 && page == 0x1F || (58..=113).contains(&bank),
                    "protected page {page:#x} (bank {bank}) modified ({kind:?} step {step})"
                );
            }
        }
    }
}
