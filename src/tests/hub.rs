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
    fail_at: Option<usize>,
    io_step: std::cell::Cell<usize>,
    first_erase_step: std::cell::Cell<Option<usize>>,
    first_prog_step: std::cell::Cell<Option<usize>>,
    chunk0_step: std::cell::Cell<Option<usize>>,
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
            fail_at: None,
            io_step: std::cell::Cell::new(0),
            first_erase_step: std::cell::Cell::new(None),
            first_prog_step: std::cell::Cell::new(None),
            chunk0_step: std::cell::Cell::new(None),
        }
    }

    fn check_fault(&self) -> io::Result<()> {
        let step = self.io_step.get();
        self.io_step.set(step + 1);
        if self.fail_at == Some(step) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "injected USB fault"));
        }
        Ok(())
    }

    fn decode_addr(value: u16, index: u16) -> u32 {
        (((value & 0xFF00) as u32) << 8)
            | (((index & 0x00FF) as u32) << 8)
            | (((index & 0xFF00) as u32) >> 8)
    }
}

impl HubIo for MockHub {
    fn ctrl_in(&self, req: u8, val: u16, idx: u16, len: u16) -> io::Result<Vec<u8>> {
        self.check_fault()?;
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
        self.check_fault()?;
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
                if self.first_erase_step.get().is_none() {
                    self.first_erase_step.set(Some(self.io_step.get().saturating_sub(1)));
                }
                let a = Self::decode_addr(v, i);
                assert!(a >= PD_PRIMARY && a + SECTOR_SIZE <= PD_PRIMARY + PD_SLOT_SIZE as u32);
                self.flash.borrow_mut()[a as usize..(a + SECTOR_SIZE) as usize].fill(0xFF);
                self.wel.set(false);
                Ok(())
            }
            (0xD4, v, i) if (v & 0xFF) == 0x02 => {
                assert!(self.wel.get(), "PP 0x02 requires prior WREN");
                let a = Self::decode_addr(v, i);
                if self.first_prog_step.get().is_none() {
                    self.first_prog_step.set(Some(self.io_step.get().saturating_sub(1)));
                }
                if a == PD_PRIMARY {
                    self.chunk0_step.set(Some(self.io_step.get().saturating_sub(1)));
                }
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
fn fault_injection_flash_pd_preserves_invariants_at_every_step() {
    let pd_old = make_valid_pd(0x0A970621, 0xA5);
    let pd_new = make_valid_pd(0x0A970721, 0x5A);
    let orig_flash = make_full_flash(&pd_old, &pd_old);

    let base = Hub::from_io(MockHub::new(orig_flash.clone()));
    flash_pd_session(&base, &pd_new, &PdWriteAuth(())).unwrap();
    let total_steps = base.io.io_step.get();
    let erase0 = base.io.first_erase_step.get().unwrap();
    let prog0 = base.io.first_prog_step.get().unwrap();
    let chunk0 = base.io.chunk0_step.get().unwrap();
    assert!(total_steps > 50);

    // Every step of setup, all 8 sector erases, first/last chunk writes, chunk-0
    // commit, and final readback boundaries, plus a prime stride through the
    // identical middle 64 B read/write chunks.
    let steps: Vec<usize> = (0..total_steps)
        .filter(|&s| {
            s < 16
                || (s >= erase0.saturating_sub(4) && s < prog0 + 16)
                || (s >= chunk0.saturating_sub(12) && s < chunk0 + 16)
                || s >= total_steps.saturating_sub(12)
                || s % 211 == 0
        })
        .collect();

    for step in steps {
        let mut mock = MockHub::new(orig_flash.clone());
        mock.fail_at = Some(step);
        let hub = Hub::from_io(mock);
        assert!(
            flash_pd_session(&hub, &pd_new, &PdWriteAuth(())).is_err(),
            "hub flash fault at USB transfer {step} should fail"
        );
        let final_flash = hub.io.flash.borrow();
        assert_eq!(
            &final_flash[0..PD_PRIMARY as usize],
            &orig_flash[0..PD_PRIMARY as usize],
            "VL817 hub area modified on fault at step {step}"
        );
        assert_eq!(
            &final_flash[PD_FALLBACK as usize..],
            &orig_flash[PD_FALLBACK as usize..],
            "VL103R Copy B fallback or unused area modified on fault at step {step}"
        );
        assert!(
            !hub.io.ops.borrow().iter().any(|(req, val, _, _)| *req == 0xF6 || (*req == 0xD1 && (*val & 0xFF) == 0xC7)),
            "forbidden 0xF6/0xC7 emitted on fault at step {step}"
        );
    }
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
