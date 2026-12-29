//! Offline tests against every computable vector in docs/mpg272urx/test-vectors.json
//! and docs/mpg322urx/test-vectors.json, plus framing/format & cross-model refusal
//! edge cases. No hardware required.

use msiflash::hub::{
    extract_idh_tag, parse_hub_header, pd_info, spi_addr, validate_pd_image,
    validate_pd_image_for, BOARD_TAG, PD_SLOT_SIZE,
};
use msiflash::mcu::{
    aprom_query, aprom_sum16, detect_aprom_profile, ldrom_packet, packet_checksum, parse_b0,
    parse_b2, validate_aprom, validate_aprom_for, verify_response,
};
use msiflash::models::{match_by_edid, ModelId, MPG272URX, MPG322URX};
use msiflash::scaler::*;
use msiflash::util::{le16, parse_hex};
use msiflash::hidraw::HidIo;
use serde_json::Value;
use std::collections::VecDeque;
use std::io;
use std::time::Duration;

fn vectors() -> Value {
    serde_json::from_str(include_str!("../docs/mpg272urx/test-vectors.json")).unwrap()
}

fn vectors_322() -> Value {
    serde_json::from_str(include_str!("../docs/mpg322urx/test-vectors.json")).unwrap()
}

fn hx(v: &Value, ptr: &str) -> Vec<u8> {
    parse_hex(v.pointer(ptr).unwrap().as_str().unwrap()).unwrap()
}

// --- CRC-8 (scaler) ---------------------------------------------------------

#[test]
fn crc8_vectors() {
    let v = vectors();
    let p = "/scaler_rtd2739/crc8_poly_0x07";
    assert_eq!(crc8(b"123456789"), u8::from_str_radix(v.pointer(&format!("{p}/ascii_123456789")).unwrap().as_str().unwrap().trim_start_matches("0x"), 16).unwrap());
    assert_eq!(crc8(&[0xFF; 65536]), 0xDE);
    assert_eq!(crc8(&[0xFF; 4096]), 0x09);
    // cross-check the JSON erased values too
    assert_eq!(format!("{:#04X}", crc8(&[0xFF; 65536])), v.pointer(&format!("{p}/erased_64k_0xff")).unwrap().as_str().unwrap());
    assert_eq!(format!("{:#04X}", crc8(&[0xFF; 4096])), v.pointer(&format!("{p}/erased_4k_0xff")).unwrap().as_str().unwrap());
}

#[test]
fn ddcci_wake_and_exit() {
    let v = vectors();
    let p = "/scaler_rtd2739/ddcci_wake_0x6e";
    let payload = hx(&v, &format!("{p}/payload_hex"));
    assert_eq!(payload, vec![0x71, 0x81, 0xAA, 0x34]);
    assert_eq!(ddcci_payload(0x6E, &[0x71, 0x81, 0xAA]), payload);
    assert_eq!(0x6E ^ 0x71 ^ 0x81 ^ 0xAA, 0x34);
    assert_eq!(hx(&v, &format!("{p}/exit_0x6a_payload_hex")), vec![0x71, 0x01]);
}

// --- Bank-0 A/B partition table ----------------------------------------------

#[test]
fn bank0_ab_table() {
    let v = vectors();
    let base = "/scaler_rtd2739/bank0_ab_partition_table";
    let mut bank0 = vec![0xFFu8; 0x10000];
    let ra = hx(&v, &format!("{base}/slot_a_raw_hex"));
    let rb = hx(&v, &format!("{base}/slot_b_raw_hex"));
    bank0[TABLE_A_OFFSET..TABLE_A_OFFSET + 20].copy_from_slice(&ra);
    bank0[TABLE_B_OFFSET..TABLE_B_OFFSET + 20].copy_from_slice(&rb);
    let a = parse_slot(&bank0[TABLE_A_OFFSET..TABLE_A_OFFSET + 20]).unwrap();
    let b = parse_slot(&bank0[TABLE_B_OFFSET..TABLE_B_OFFSET + 20]).unwrap();
    check_geometry(&a, &b).unwrap();
    assert_eq!(a.flag_bank, 1);
    assert_eq!(a.flag_offset, 0xE304);
    assert_eq!(a.flag_len, 5);
    assert_eq!(a.start_bank, 2);
    assert_eq!(a.end_bank, 57);
    assert_eq!(a.flag_sector, 14);
    assert_eq!(a.sector_base, 0xE000);
    assert_eq!(a.flag_end, 0xE309);
    assert_eq!(a.flag_addr(), 0x01E304);
    assert_eq!(b.flag_bank, 1);
    assert_eq!(b.flag_offset, 0xF304);
    assert_eq!(b.start_bank, 58);
    assert_eq!(b.end_bank, 113);
    assert_eq!(b.flag_sector, 15);
    assert_eq!(b.sector_base, 0xF000);
    assert_eq!(b.flag_end, 0xF309);
    assert_eq!(b.flag_addr(), 0x01F304);
    assert_eq!(a.bank_count(), 56);
    assert_eq!(b.bank_count(), 56);
    // JSON decoded values agree
    for (slot, rec) in [("a", &a), ("b", &b)] {
        let d = v.pointer(&format!("{base}/slot_{slot}_decoded")).unwrap();
        assert_eq!(rec.start_bank as u64, d["start_bank"].as_u64().unwrap());
        assert_eq!(rec.end_bank as u64, d["end_bank"].as_u64().unwrap());
        assert_eq!(rec.flag_sector as u64, d["flag_sector"].as_u64().unwrap());
    }
    // corrupted terminator must be refused
    let mut bad = ra.clone();
    bad[18] = 0x00;
    assert!(parse_slot(&bad).is_err());
}

#[test]
fn ca_reply_decoding() {
    let v = vectors();
    let base = "/scaler_rtd2739/dual_slot_live_ca_replies";
    let (s, n) = decode_ca02(&hx(&v, &format!("{base}/slot_a_active_ca_02_reply_hex"))).unwrap();
    assert_eq!((s, n), (58, 56));
    assert_eq!(decode_ca04(&hx(&v, &format!("{base}/slot_a_active_ca_04_reply_hex"))).unwrap(), 0x01F304);
    let (s, n) = decode_ca02(&hx(&v, &format!("{base}/slot_b_active_ca_02_reply_hex"))).unwrap();
    assert_eq!((s, n), (2, 56));
    assert_eq!(decode_ca04(&hx(&v, &format!("{base}/slot_b_active_ca_04_reply_hex"))).unwrap(), 0x01E304);
    // shifted non-CA replies must never decode
    assert!(decode_ca02(&[0x00, 0x3A, 0x00, 0x38, 0x00]).is_err());
    assert!(decode_ca04(&[0x00, 0x00, 0x01, 0xF3, 0x04]).is_err());
}

// --- 0x70 long-write framing --------------------------------------------------

#[test]
fn long_write_256b_page_headers() {
    let v = vectors();
    let base = "/scaler_rtd2739/long_write_0x70_256b_page_headers";
    let mut logical = vec![0x70u8];
    logical.extend_from_slice(&[0x42; 256]);
    assert_eq!(logical.len(), v.pointer(&format!("{base}/logical_length")).unwrap().as_u64().unwrap() as usize);
    let reports = encode_long_write(0x94, &logical);
    assert_eq!(reports.len(), v.pointer(&format!("{base}/packet_count")).unwrap().as_u64().unwrap() as usize);
    assert_eq!(reports[0][..8], hx(&v, &format!("{base}/report_0_header_hex"))[..]);
    assert_eq!(reports[1][..8], hx(&v, &format!("{base}/report_1_header_hex"))[..]);
    assert_eq!(reports[4][..8], hx(&v, &format!("{base}/report_4_header_hex"))[..]);
    // payload reassembly
    let mut back = Vec::new();
    for (i, r) in reports.iter().enumerate() {
        let s = i * 56;
        let e = (s + 56).min(logical.len());
        back.extend_from_slice(&r[8..8 + (e - s)]);
    }
    assert_eq!(back, logical);
    // continuation reports zero bytes 4..7, slave kept on every report
    for r in &reports[1..] {
        assert_eq!(r[3], 0x94);
        assert_eq!(r[4..8], [0, 0, 0, 0]);
    }
}

#[test]
fn user_flag_commit_vector() {
    let v = vectors();
    let base = "/scaler_rtd2739/user_flag_commit";
    let flag = hx(&v, &format!("{base}/commit_5b_hex"));
    assert_eq!(flag, COMMIT_FLAG);
    assert_eq!(crc8(&flag), 0x14);
    assert_eq!(flag.len() - 1, v.pointer(&format!("{base}/reg_0x71_value")).unwrap().as_u64().unwrap() as usize);
    // N=6 single report
    let mut logical = vec![0x70u8];
    logical.extend_from_slice(&flag);
    let reports = encode_long_write(0x94, &logical);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0][..8], [0x05, 0x01, 0x00, 0x94, 0x06, 0x00, 0x00, 0x00]);
}

#[test]
fn slot_identity_header_0xf800_vectors() {
    let v = vectors();
    let base = "/scaler_rtd2739/slot_identity_header_0xf800";
    assert_eq!(slot_identity_addr(2), 0x02F800);
    assert_eq!(slot_identity_addr(58), 0x3AF800);

    let raw_a = hx(&v, &format!("{base}/slot_a_raw_40b_hex"));
    let mut buf_a = [0xFFu8; SLOT_IDENTITY_LEN];
    buf_a[..raw_a.len()].copy_from_slice(&raw_a);
    let id_a = parse_slot_identity(&buf_a).unwrap().unwrap();
    assert_eq!(id_a.fw_version, v.pointer(&format!("{base}/slot_a_decoded/fw_version")).unwrap().as_str().unwrap());
    assert_eq!(id_a.tag, 0x02);
    assert_eq!(id_a.model, v.pointer(&format!("{base}/slot_a_decoded/model")).unwrap().as_str().unwrap());
    assert_eq!(id_a.panel, v.pointer(&format!("{base}/slot_a_decoded/panel")).unwrap().as_str().unwrap());
    assert_eq!(id_a.model_index, None);

    let raw_b = hx(&v, &format!("{base}/slot_b_raw_41b_hex"));
    let mut buf_b = [0xFFu8; SLOT_IDENTITY_LEN];
    buf_b[..raw_b.len()].copy_from_slice(&raw_b);
    let id_b = parse_slot_identity(&buf_b).unwrap().unwrap();
    assert_eq!(id_b.fw_version, v.pointer(&format!("{base}/slot_b_decoded/fw_version")).unwrap().as_str().unwrap());
    assert_eq!(id_b.tag, 0x02);
    assert_eq!(id_b.model, v.pointer(&format!("{base}/slot_b_decoded/model")).unwrap().as_str().unwrap());
    assert_eq!(id_b.panel, v.pointer(&format!("{base}/slot_b_decoded/panel")).unwrap().as_str().unwrap());
    assert_eq!(id_b.model_index, Some(0xAF));

    // Blank slot returns Ok(None)
    assert_eq!(parse_slot_identity(&[0xFF; SLOT_IDENTITY_LEN]).unwrap(), None);

    // Code immediately following panel's 0xFF (no model_index, no extra 0xFF pad) -> model_index = None
    let mut buf_code = buf_a;
    buf_code[raw_a.len() - 1..raw_a.len() + 3].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    let id_code = parse_slot_identity(&buf_code).unwrap().unwrap();
    assert_eq!(id_code.fw_version, id_a.fw_version);
    assert_eq!(id_code.model_index, None);

    // Offline image validation: accepts matching model/panel, refuses blank or wrong model/panel/index
    let mut img = vec![0xFFu8; 0x10000];
    assert!(validate_scaler_image(&img).is_err()); // blank refused
    img[0xF800..0xF800 + raw_b.len()].copy_from_slice(&raw_b);
    assert_eq!(validate_scaler_image(&img).unwrap(), id_b);
    img[0xF800..0xF800 + raw_a.len()].copy_from_slice(&raw_a);
    img[0xF800 + raw_a.len()..0xF800 + SLOT_IDENTITY_LEN].fill(0xFF);
    assert_eq!(validate_scaler_image(&img).unwrap(), id_a);
    // Wrong model refused
    let mut wrong_model = img.clone();
    wrong_model[0xF806] = b'X';
    assert!(validate_scaler_image(&wrong_model).is_err());
    // Wrong model_index refused
    let mut wrong_idx = vec![0xFFu8; 0x10000];
    let mut rb_bad = raw_b.clone();
    let idx_pos = rb_bad.len() - 2;
    rb_bad[idx_pos] = 0x99;
    wrong_idx[0xF800..0xF800 + rb_bad.len()].copy_from_slice(&rb_bad);
    assert!(validate_scaler_image(&wrong_idx).is_err());
}

#[test]
fn zero_isp_rid01_version_query_vectors() {
    let v = vectors();
    let base = "/scaler_rtd2739/zero_isp_rid01_version_queries";

    let pad64 = |prefix: Vec<u8>| -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[..prefix.len()].copy_from_slice(&prefix);
        b
    };

    let fw_out = hx(&v, &format!("{base}/fw_version_out_hex"));
    let mi_out = hx(&v, &format!("{base}/model_index_out_hex"));
    let ct_out = hx(&v, &format!("{base}/controller_out_hex"));
    let pn_out = hx(&v, &format!("{base}/panel_out_hex"));
    assert_eq!(encode_rid01_get(b"58001<0").unwrap()[..fw_out.len()], fw_out[..]);
    assert_eq!(encode_rid01_get(b"5800140").unwrap()[..mi_out.len()], mi_out[..]);
    assert_eq!(encode_rid01_get(b"5800150").unwrap()[..ct_out.len()], ct_out[..]);
    assert_eq!(encode_rid01_get(b"58001?0").unwrap()[..pn_out.len()], pn_out[..]);

    let fw_in = pad64(hx(&v, &format!("{base}/fw_version_in_prefix_hex")));
    let mi_in = pad64(hx(&v, &format!("{base}/model_index_in_prefix_hex")));
    let ct_in = pad64(hx(&v, &format!("{base}/controller_in_prefix_hex")));
    let pn_in = pad64(hx(&v, &format!("{base}/panel_in_prefix_hex")));

    let mut m = MockIo {
        writes: vec![],
        responses: VecDeque::from([fw_in.clone(), mi_in.clone(), ct_in.clone(), pn_in.clone()]),
    };
    let info = query_running_info(&mut m).unwrap();
    assert_eq!(info.fw_version, v.pointer(&format!("{base}/fw_version_decoded")).unwrap().as_str().unwrap());
    assert_eq!(info.model_index, 0xAF);
    assert_eq!(info.controller, v.pointer(&format!("{base}/controller_decoded")).unwrap().as_str().unwrap());
    assert_eq!(info.panel, v.pointer(&format!("{base}/panel_decoded")).unwrap().as_str().unwrap());
    assert_eq!(m.writes.len(), 4);
    assert_eq!(m.writes[0][..fw_out.len()], fw_out[..]);
    assert_eq!(m.writes[3][..pn_out.len()], pn_out[..]);

    // Per-unit serial query (5800130, CR-terminated, no length prefix)
    let sn_out = hx(&v, &format!("{base}/serial_out_hex"));
    let sn_in = pad64(hx(&v, &format!("{base}/serial_in_prefix_redacted_hex")));
    assert_eq!(encode_rid01_get(b"5800130").unwrap()[..sn_out.len()], sn_out[..]);
    let mut m_sn = MockIo {
        writes: vec![],
        responses: VecDeque::from([sn_in.clone()]),
    };
    assert_eq!(
        query_monitor_serial(&mut m_sn).unwrap().as_deref(),
        Some(v.pointer(&format!("{base}/serial_decoded_redacted")).unwrap().as_str().unwrap())
    );
    assert_eq!(m_sn.writes[0][..sn_out.len()], sn_out[..]);
    // Blank/RMA serial (`5b00130\r`) decodes cleanly as Ok(None)
    let blank_sn = pad64(b"\x015b00130\r".to_vec());
    assert_eq!(decode_rid01_serial(&blank_sn).unwrap(), None);
    let mut bad_sn = sn_in;
    bad_sn[1] = b'X';
    assert!(decode_rid01_serial(&bad_sn).is_err());

    // Malformed prefix / missing CR refused
    let mut bad = fw_in;
    bad[1] = b'X';
    assert!(decode_rid01_fw_version(&bad).is_err());
    let mut bad_panel = pn_in;
    bad_panel[8] = 100; // exceeds 64-byte report
    assert!(decode_rid01_panel(&bad_panel).is_err());
}

// --- HID record framing --------------------------------------------------------

#[test]
fn single_write_and_read_request_encoding() {
    let w = encode_write(0x94, &[0x6F, 0x81]).unwrap();
    assert_eq!(w[..8], [0x05, 0x01, 0x00, 0x94, 0x02, 0x00, 0x00, 0x00]);
    assert_eq!(w[8..10], [0x6F, 0x81]);
    assert!(w[10..].iter().all(|&b| b == 0));
    let r = encode_read_request(0x95, 256).unwrap();
    assert_eq!(r[..8], [0x05, 0x01, 0x00, 0x95, 0x00, 0x01, 0x00, 0x00]);
    assert!(encode_write(0x94, &[]).is_err());
    assert!(encode_write(0x94, &[0; 57]).is_err());
    assert!(encode_read_request(0x95, 0).is_err());
    assert!(encode_read_request(0x95, 257).is_err());
}

fn read_packets(slave: u8, data: &[u8]) -> Vec<[u8; 64]> {
    let cnt = data.len().div_ceil(56);
    (0..cnt)
        .map(|i| {
            let mut r = [0u8; 64];
            r[0] = 0x05;
            r[1] = cnt as u8;
            r[2] = i as u8;
            if i == 0 {
                r[3] = slave;
                r[4..6].copy_from_slice(&(data.len() as u16).to_le_bytes());
                r[6] = 1;
            }
            let s = i * 56;
            let e = (s + 56).min(data.len());
            r[8..8 + (e - s)].copy_from_slice(&data[s..e]);
            r
        })
        .collect()
}

#[test]
fn multi_record_read_assembly() {
    let data: Vec<u8> = (0..256u32).map(|i| i as u8).collect();
    let pkts = read_packets(0x95, &data);
    assert_eq!(pkts.len(), 5);
    assert_eq!(pkts[0][..8], [0x05, 0x05, 0x00, 0x95, 0x00, 0x01, 0x01, 0x00]);
    assert_eq!(assemble_read(0x95, 256, &pkts).unwrap(), data);
    let single = read_packets(0x95, &data[..56]);
    assert_eq!(assemble_read(0x95, 56, &single).unwrap(), data[..56]);
    // truncation to requested length (last packet zero-padded)
    let pkts200 = read_packets(0x95, &data[..200]);
    assert_eq!(pkts200.len(), 4);
    assert_eq!(assemble_read(0x95, 200, &pkts200).unwrap(), data[..200]);

    // NACK injection
    let mut nack = pkts.clone();
    nack[0][6] = 0;
    assert!(assemble_read(0x95, 256, &nack).is_err());
    // wrong report ID
    let mut bad = pkts.clone();
    bad[0][0] = 0x01;
    assert!(assemble_read(0x95, 256, &bad).is_err());
    // wrong packet count / index
    let mut bad = pkts.clone();
    bad[1][2] = 3;
    assert!(assemble_read(0x95, 256, &bad).is_err());
    assert!(assemble_read(0x95, 256, &pkts[..4]).is_err());
    // wrong slave / length echo
    let mut bad = pkts.clone();
    bad[0][3] = 0x94;
    assert!(assemble_read(0x95, 256, &bad).is_err());
    let mut bad = pkts.clone();
    bad[0][4] = 0x01;
    assert!(assemble_read(0x95, 256, &bad).is_err());
    // continuation bytes 3..7 must be zero
    let mut bad = pkts.clone();
    bad[2][5] = 1;
    assert!(assemble_read(0x95, 256, &bad).is_err());
}

#[test]
fn ack_validation() {
    let mut ok = [0u8; 64];
    ok[0] = 0x05;
    ok[3] = 0x94;
    ok[6] = 1;
    assert!(check_ack(&ok).is_ok());
    ok[6] = 0;
    assert!(check_ack(&ok).is_err()); // NACK
    ok[6] = 1;
    ok[0] = 0x06;
    assert!(check_ack(&ok).is_err()); // wrong report ID
}

#[test]
fn predecessor_arithmetic() {
    assert_eq!(predecessor(0), (0xFF, 0xFFFF));
    assert_eq!(predecessor(1), (0x00, 0x0000));
    assert_eq!(predecessor(0x20000), (0x01, 0xFFFF));
    assert_eq!(predecessor(0x3A0000), (0x39, 0xFFFF));
}

#[test]
fn write_address_guards() {
    let slot_b = (0x3A0000u32, 0x720000u32);
    assert!(guard_range(0x3A0000, 0x10000, slot_b).is_ok());
    assert!(guard_range(0x71FFF0, 16, slot_b).is_ok());
    assert!(guard_range(0x20000, 0x10000, slot_b).is_err()); // active slot A
    assert!(guard_range(0, 0x10000, slot_b).is_err()); // bank 0
    assert!(guard_range(0x7B0000, 0x10000, slot_b).is_err()); // bank 123
    assert!(guard_range(0x7D0000, 0x10000, slot_b).is_err()); // bank 125
    assert!(guard_range(0x7F0000, 0x10000, slot_b).is_err()); // bank 127
    assert!(guard_range(0x720000, 1, slot_b).is_err()); // outside slot
    assert!(guard_range(0x3A0000, 0, slot_b).is_err());
    assert!(guard_range(u32::MAX, 2, slot_b).is_err()); // overflow
    // even a forged "allowed" range cannot authorize blocked banks
    assert!(guard_range(0, 0x10000, (0, 0x800000)).is_err());
    assert!(guard_range(0x7B0000, 0x10000, (0, 0x800000)).is_err());
}

// --- USB-C hub vectors ----------------------------------------------------------

#[test]
fn hub_header_vectors() {
    let v = vectors();
    let base = "/usb_c_hub_vl817_vl103r";
    let h1 = hx(&v, &format!("{base}/hd1_header_32b_hex"));
    let h2 = hx(&v, &format!("{base}/hd2_header_32b_hex"));
    let hd1 = parse_hub_header(&h1).unwrap();
    let hd2 = parse_hub_header(&h2).unwrap();
    assert!(hd1.crc_ok && hd2.crc_ok);
    assert_eq!(h1[31], u8::from_str_radix(v.pointer(&format!("{base}/hd1_crc8")).unwrap().as_str().unwrap().trim_start_matches("0x"), 16).unwrap());
    assert_eq!(h2[31], u8::from_str_radix(v.pointer(&format!("{base}/hd2_crc8")).unwrap().as_str().unwrap().trim_start_matches("0x"), 16).unwrap());
    assert_eq!(hd1.dev_id, 0x0538);
    assert_eq!(hd1.usb3_fw_addr, 0x2000);
    assert_eq!(hd1.usb3_fw_sz, 0x78EC);
    assert_eq!(hd1.prev_ptr, 0xFF);
    assert_eq!(hd1.next_ptr, 0x80);
    assert_eq!(hd2.usb3_fw_addr, 0x10000);
    assert_eq!(hd2.prev_ptr, 0x00);
    assert_eq!(hd2.next_ptr, 0xFF);
    // corrupted CRC must fail
    let mut bad = h1.clone();
    bad[10] ^= 0xFF;
    assert!(!parse_hub_header(&bad).unwrap().crc_ok);
}

#[test]
fn crc16_usb_vector() {
    let v = vectors();
    let expected = v.pointer("/usb_c_hub_vl817_vl103r/vl103r_crc16_usb/ascii_123456789").unwrap().as_str().unwrap();
    let c = crc::Crc::<u16>::new(&crc::CRC_16_USB);
    assert_eq!(format!("{:#06X}", c.checksum(b"123456789")), expected);
}

#[test]
fn spi_addr_encoding_vectors() {
    let v = vectors();
    for ex in v.pointer("/usb_c_hub_vl817_vl103r/spi_addr_encoding_examples").unwrap().as_array().unwrap() {
        let addr = u32::from_str_radix(ex["addr"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
        let op = u8::from_str_radix(ex["opcode"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
        let (wv, wi) = spi_addr(addr, op);
        assert_eq!(format!("{wv:#06x}"), ex["wValue"].as_str().unwrap().to_lowercase());
        assert_eq!(format!("{wi:#06x}"), ex["wIndex"].as_str().unwrap().to_lowercase());
    }
}

fn synthetic_pd_image() -> Vec<u8> {
    let mut img = vec![0xFFu8; PD_SLOT_SIZE];
    img[0x1003..0x1007].copy_from_slice(&0x0A970721u32.to_be_bytes());
    img[0x1007..0x1009].copy_from_slice(&0x2109u16.to_le_bytes());
    img[0x1009..0x100B].copy_from_slice(&0x0103u16.to_le_bytes());
    img[0x2000..0x2000 + BOARD_TAG.len()].copy_from_slice(BOARD_TAG);
    let c = crc::Crc::<u16>::new(&crc::CRC_16_USB);
    let crc = c.checksum(&img[0..0x7FFE]);
    img[0x7FFE..0x8000].copy_from_slice(&crc.to_le_bytes());
    img
}

#[test]
fn pd_image_validation() {
    let img = synthetic_pd_image();
    let info = validate_pd_image(&img).unwrap();
    assert_eq!(info.fwver, 0x0A970721);
    assert!(info.crc_ok && info.tag_found);
    // wrong CRC
    let mut bad = img.clone();
    bad[0x100] ^= 0x01;
    assert!(validate_pd_image(&bad).is_err());
    // wrong VID
    let mut bad = img.clone();
    bad[0x1007] = 0x00;
    assert!(validate_pd_image(&bad).is_err());
    // wrong size
    assert!(validate_pd_image(&img[..0x7FFF]).is_err());
    // missing board tag
    let mut bad = img.clone();
    bad[0x2000..0x2000 + BOARD_TAG.len()].fill(0xFF);
    let c = crc::Crc::<u16>::new(&crc::CRC_16_USB);
    let crc = c.checksum(&bad[0..0x7FFE]);
    bad[0x7FFE..0x8000].copy_from_slice(&crc.to_le_bytes());
    assert!(validate_pd_image(&bad).is_err());
    // pd_info on the live-version pattern
    let mut live = img.clone();
    live[0x1003..0x1007].copy_from_slice(&0x0A970621u32.to_be_bytes());
    let c = crc::Crc::<u16>::new(&crc::CRC_16_USB);
    let crc = c.checksum(&live[0..0x7FFE]);
    live[0x7FFE..0x8000].copy_from_slice(&crc.to_le_bytes());
    assert!(pd_info(&live).unwrap().crc_ok);
}

#[test]
fn hub_bcd_version_lookup() {
    let mut img = vec![0xFFu8; 0x40000];
    img[0x8000..0x8002].copy_from_slice(&0x585Eu16.to_be_bytes());
    let at = 0x585E + 0x2004;
    img[at..at + 2].copy_from_slice(&0x0830u16.to_le_bytes());
    assert_eq!(msiflash::hub::hub_bcd_version(&img, 0x30).unwrap(), 0x0833);
}

// --- MCU vectors -----------------------------------------------------------------

/// Queue-scripted mock for APROM query tests.
struct MockIo {
    writes: Vec<Vec<u8>>,
    responses: VecDeque<Vec<u8>>,
}
impl HidIo for MockIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        self.writes.push(buf.to_vec());
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8], _t: Duration) -> io::Result<usize> {
        let r = self.responses.pop_front().ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "no response"))?;
        buf[..r.len()].copy_from_slice(&r);
        Ok(r.len())
    }
}

#[test]
fn aprom_b0_b2_vectors() {
    let v = vectors();
    let base = "/mcu_nuc1261se4ae/aprom_rid01_live_queries";
    let mut reply = [0xFFu8; 64];
    let b0r = hx(&v, &format!("{base}/cmd_b0_reply_prefix_hex"));
    reply[..b0r.len()].copy_from_slice(&b0r);
    let mut m = MockIo { writes: vec![], responses: VecDeque::from([reply.to_vec()]) };
    let r = aprom_query(&mut m, 0xB0).unwrap();
    assert_eq!(m.writes[0][..4], hx(&v, &format!("{base}/cmd_b0_req_prefix_hex"))[..]);
    assert_eq!(m.writes[0].len(), 64);
    assert!(m.writes[0][4..].iter().all(|&b| b == 0xFF));
    let b0 = parse_b0(&r);
    let d = v.pointer(&format!("{base}/cmd_b0_decoded")).unwrap();
    assert_eq!(b0.aprom_ver, 0x60);
    assert_eq!(b0.board_tag, 0x22);
    assert_eq!(b0.ldrom_ver, 0x15);
    assert_eq!(b0.aprom_checksum, 0x594);
    assert_eq!(format!("{:#010x}", b0.aprom_checksum), d["aprom_checksum"].as_str().unwrap());

    let mut reply = [0xFFu8; 64];
    let b2r = hx(&v, &format!("{base}/cmd_b2_reply_prefix_hex"));
    reply[..b2r.len()].copy_from_slice(&b2r);
    let mut m = MockIo { writes: vec![], responses: VecDeque::from([reply.to_vec()]) };
    let r = aprom_query(&mut m, 0xB2).unwrap();
    assert_eq!(m.writes[0][..4], hx(&v, &format!("{base}/cmd_b2_req_prefix_hex"))[..]);
    assert_eq!(parse_b2(&r), 0x01205206);

    // post-update V6.1 B0 prefix
    let mut reply = [0xFFu8; 64];
    let p = hx(&v, "/mcu_nuc1261se4ae/ldrom_0416_3f00_framing/live_ldrom_readback/v61_post_b0_prefix_hex");
    reply[..p.len()].copy_from_slice(&p);
    let b0 = parse_b0(&reply);
    assert_eq!(b0.aprom_ver, 0x61);
    assert_eq!(b0.aprom_checksum, 0x4C4A);

    // NACK / malformed refusal
    let mut bad = reply;
    bad[1] = 0x00;
    let mut m = MockIo { writes: vec![], responses: VecDeque::from([bad.to_vec()]) };
    assert!(aprom_query(&mut m, 0xB0).is_err());
}

#[test]
fn ldrom_framing_vectors() {
    let v = vectors();
    let base = "/mcu_nuc1261se4ae/ldrom_0416_3f00_framing";
    let connect = hx(&v, &format!("{base}/cmd_connect_64b_hex"));
    let pkt = ldrom_packet(0xAE, 1, &[]).unwrap();
    assert_eq!(pkt.to_vec(), connect);
    assert_eq!(packet_checksum(&pkt), 0x00AF);
    let sync = hx(&v, &format!("{base}/cmd_sync_packno3_64b_hex"));
    let pkt3 = ldrom_packet(0xA4, 3, &3u32.to_le_bytes()).unwrap();
    assert_eq!(pkt3.to_vec(), sync);
    assert_eq!(packet_checksum(&pkt3), 0x00AA);

    // response verification: checksum + packno
    let mut resp = [0u8; 64];
    resp[0..2].copy_from_slice(&0x00AFu16.to_le_bytes());
    resp[4..8].copy_from_slice(&2u32.to_le_bytes());
    assert!(verify_response(&pkt, &resp).is_ok());
    resp[4] = 3; // wrong packno
    assert!(verify_response(&pkt, &resp).is_err());
    resp[4] = 2;
    resp[0] ^= 1; // wrong checksum
    assert!(verify_response(&pkt, &resp).is_err());
    resp[0] ^= 1;
    resp[2] = 1; // reserved nonzero
    assert!(verify_response(&pkt, &resp).is_err());
}

fn synthetic_aprom() -> Vec<u8> {
    let mut img = vec![0u8; 0x200];
    img[0..4].copy_from_slice(&0x20001D80u32.to_le_bytes());
    img[4..8].copy_from_slice(&0x000000E1u32.to_le_bytes());
    img[0xC0..0xC8].copy_from_slice(&[0x49, 0x6E, 0x64, 0x65, 0xAF, 0x00, 0x00, 0x00]);
    img[0xC8] = 0x61;
    img[0x100..0x10C].copy_from_slice(&[0x12, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x40, 0x62, 0x14, 0xA4, 0x3F]);
    img
}

#[test]
fn aprom_image_validation() {
    let img = synthetic_aprom();
    let v = validate_aprom(&img).unwrap();
    assert_eq!(v.version, 0x61);
    assert_eq!(v.model_index, 0xAF);
    // bad SP (outside SRAM)
    let mut bad = img.clone();
    bad[0..4].copy_from_slice(&0x30001D80u32.to_le_bytes());
    assert!(validate_aprom(&bad).is_err());
    // non-Thumb reset
    let mut bad = img.clone();
    bad[4] = 0xE0;
    assert!(validate_aprom(&bad).is_err());
    // reset outside image
    let mut bad = img.clone();
    bad[4..8].copy_from_slice(&0x00100001u32.to_le_bytes());
    assert!(validate_aprom(&bad).is_err());
    // non-Thumb exception vector
    let mut bad = img.clone();
    bad[8..12].copy_from_slice(&0x00000100u32.to_le_bytes());
    assert!(validate_aprom(&bad).is_err());
    // wrong model index
    let mut bad = img.clone();
    bad[0xC4] = 0x01;
    assert!(validate_aprom(&bad).is_err());
    // wrong descriptor VID/PID
    let mut bad = img.clone();
    bad[0x108] = 0x00;
    assert!(validate_aprom(&bad).is_err());
    // oversize
    assert!(validate_aprom(&vec![0u8; 129025]).is_err());
    // sum16
    assert_eq!(aprom_sum16(&[0xFF, 0xFF, 0x02]), 0x0200);
    assert_eq!(aprom_sum16(&img), img.iter().fold(0u16, |a, &b| a.wrapping_add(b as u16)));
}

#[test]
fn le16_helpers() {
    assert_eq!(le16(&[0x34, 0x12]), 0x1234);
}

// --- MPG 322URX vectors & cross-model refusal ----------------------------------

#[test]
fn mpg322urx_edid_and_scaler_vectors_and_cross_model_refusal() {
    let v = vectors_322();
    // EDID header vector
    let edid_hdr = hx(&v, "/edid/header_16b_hex");
    assert_eq!(edid_hdr.len(), 16);
    assert_eq!(le16(&edid_hdr[8..10]), 0x6936);
    assert_eq!(le16(&edid_hdr[10..12]), 0x4DD2);
    assert_eq!(match_by_edid(le16(&edid_hdr[8..10]), le16(&edid_hdr[10..12])).map(|p| p.id), Some(ModelId::Mpg322urx));

    // Scaler +0x00F800 identity headers: V011 (model_index=null) and V024 (model_index=0xAE)
    let base = "/scaler_rtd2739/slot_identity_header_0xf800";
    let raw_v011 = hx(&v, &format!("{base}/v011_raw_40b_hex"));
    let raw_v024 = hx(&v, &format!("{base}/v024_raw_41b_hex"));

    let mut img_v011 = vec![0xFFu8; 0x10000];
    img_v011[0xF800..0xF800 + raw_v011.len()].copy_from_slice(&raw_v011);
    let id_v011 = validate_scaler_image_for(&img_v011, &MPG322URX).unwrap();
    assert_eq!(id_v011.fw_version, "011");
    assert_eq!(id_v011.model, "MPG322UX OLED");
    assert_eq!(id_v011.panel, "SDC QMC315AA01-D01");
    assert_eq!(id_v011.model_index, None);
    assert_eq!(detect_scaler_image_profile(&img_v011).unwrap().1.id, ModelId::Mpg322urx);

    let mut img_v024 = vec![0xFFu8; 0x10000];
    img_v024[0xF800..0xF800 + raw_v024.len()].copy_from_slice(&raw_v024);
    let id_v024 = validate_scaler_image_for(&img_v024, &MPG322URX).unwrap();
    assert_eq!(id_v024.fw_version, "024");
    assert_eq!(id_v024.model_index, Some(0xAE));
    assert_eq!(detect_scaler_image_profile(&img_v024).unwrap().1.id, ModelId::Mpg322urx);

    // Cross-model refusal: 322URX images MUST fail against 272URX profile
    assert!(validate_scaler_image_for(&img_v011, &MPG272URX).is_err());
    assert!(validate_scaler_image_for(&img_v024, &MPG272URX).is_err());

    // And 272URX image MUST fail against 322URX profile
    let v272 = vectors();
    let raw_272 = hx(&v272, "/scaler_rtd2739/slot_identity_header_0xf800/slot_b_raw_41b_hex");
    let mut img_272 = vec![0xFFu8; 0x10000];
    img_272[0xF800..0xF800 + raw_272.len()].copy_from_slice(&raw_272);
    assert!(validate_scaler_image_for(&img_272, &MPG322URX).is_err());
    assert_eq!(detect_scaler_image_profile(&img_272).unwrap().1.id, ModelId::Mpg272urx);

    // Bank-0 table scanner finds a relocated table matching live CA
    let mut bank0 = vec![0xFFu8; 0x10000];
    let ra = hx(&v272, "/scaler_rtd2739/bank0_ab_partition_table/slot_a_raw_hex");
    let rb = hx(&v272, "/scaler_rtd2739/bank0_ab_partition_table/slot_b_raw_hex");
    bank0[0xB100..0xB100 + 20].copy_from_slice(&ra);
    bank0[0xB114..0xB114 + 20].copy_from_slice(&rb);
    let (off, sa, sb) = scan_bank0_table(&bank0, 58, 0x01F304).unwrap();
    assert_eq!((off, sa.start_bank, sb.start_bank), (0xB100, 2, 58));
}

#[test]
fn mpg322urx_mcu_and_hub_vectors_and_cross_model_refusal() {
    let v = vectors_322();
    // Shared VL103R PD tag vector
    let pd_tag = v.pointer("/usb_c_hub_vl817_vl103r/pd_board_tag").unwrap().as_str().unwrap();
    assert_eq!(pd_tag.as_bytes(), MPG322URX.hub_board_tag);
    let pd = synthetic_pd_image();
    assert!(validate_pd_image_for(&pd, MPG322URX.hub_board_tag).is_ok());
    assert_eq!(extract_idh_tag(&pd).as_deref(), Some(pd_tag));

    // MCU APROM V6.0 vector (model_index 0xAE, version 0x60)
    let inde_hdr = hx(&v, "/mcu_nuc1261se4ae/aprom_v60_static/inde_header_12b_hex");
    let mut img_322 = synthetic_aprom();
    img_322[0xC0..0xC0 + inde_hdr.len()].copy_from_slice(&inde_hdr);
    let meta = validate_aprom_for(&img_322, MPG322URX.model_index).unwrap();
    assert_eq!((meta.model_index, meta.version), (0xAE, 0x60));
    assert_eq!(detect_aprom_profile(&img_322).unwrap().1.id, ModelId::Mpg322urx);

    // Cross-model refusal: 322URX MCU image rejected for 272URX, and 272URX rejected for 322URX
    assert!(validate_aprom_for(&img_322, MPG272URX.model_index).is_err());
    let img_272 = synthetic_aprom();
    assert!(validate_aprom_for(&img_272, MPG322URX.model_index).is_err());
    assert_eq!(detect_aprom_profile(&img_272).unwrap().1.id, ModelId::Mpg272urx);
}