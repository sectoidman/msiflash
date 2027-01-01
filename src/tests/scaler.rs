use super::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

struct MockState {
    writes: Vec<Vec<u8>>,
    responses: VecDeque<io::Result<Vec<u8>>>,
    write_err: Option<io::ErrorKind>,
    write_err_after: usize,
}

/// Queue-scripted mock with shared state: the tunnel holds a clone while
/// the test inspects the write log and scripts further responses.
#[derive(Clone)]
pub(crate) struct MockHid(Rc<RefCell<MockState>>);

impl MockHid {
    pub(crate) fn new() -> Self {
        Self(Rc::new(RefCell::new(MockState {
            writes: Vec::new(),
            responses: VecDeque::new(),
            write_err: None,
            write_err_after: 0,
        })))
    }
    pub(crate) fn push(&self, b: &[u8]) {
        self.0.borrow_mut().responses.push_back(Ok(b.to_vec()));
    }
    pub(crate) fn ack(&self, slave: u8) {
        let mut r = [0u8; 64];
        r[0] = 0x05;
        r[3] = slave;
        r[6] = 1;
        self.push(&r);
    }
    pub(crate) fn nack(&self, slave: u8) {
        let mut r = [0u8; 64];
        r[0] = 0x05;
        r[3] = slave;
        r[6] = 0;
        self.push(&r);
    }
    pub(crate) fn read_resp(&self, slave: u8, data: &[u8]) {
        let cnt = data.len().div_ceil(56);
        for i in 0..cnt {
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
            self.push(&r);
        }
    }
    /// ACK for a write_mcu(reg, val).
    pub(crate) fn mwrite(&self) {
        self.ack(0x94);
    }
    /// ACK + read response for read_mcu(reg, n).
    pub(crate) fn mread(&self, data: &[u8]) {
        self.ack(0x94);
        self.read_resp(0x95, data);
    }
    pub(crate) fn idle(&self) {
        self.mread(&[0x00]);
    }
    /// Script one 4 KiB-block read setup (64/65/66/6A, 6C RMW, prime).
    pub(crate) fn setup(&self) {
        for _ in 0..4 {
            self.mwrite();
        }
        self.mread(&[0x00]); // 6C read
        self.mwrite(); // 6C write
        self.mread(&[0x00]); // prime
    }
    pub(crate) fn script_read_range(&self, data: &[u8]) {
        let mut off = 0;
        while off < data.len() {
            let n = (data.len() - off).min(4096);
            self.setup();
            let mut got = 0;
            while got < n {
                let c = (n - got).min(256);
                self.mread(&data[off + got..off + got + c]);
                got += c;
            }
            off += n;
        }
    }
    /// Script one `program_page` (no read-back).
    pub(crate) fn script_program_page(&self) {
        self.mread(&[0x91]); // bit7 ISP on, bit4 write buffer ready
        self.mwrite(); // 0x71
        self.ack(0x94); // long-write final ACK
        self.mread(&[0x81]); // bit7 ISP on, bit5 clear
        for _ in 0..3 { self.mwrite(); } // address 64/65/66
        self.mread(&[0x81]); // RMW read of 6F (bit7 stays set)
        self.mwrite(); // trigger write (0xA1)
        self.mread(&[0x81]); // bit5 clear
    }
    /// Script one `range_crc` returning `crc`.
    pub(crate) fn script_range_crc(&self, crc: u8) {
        for _ in 0..6 { self.mwrite(); } // start/end 64/65/66/72/73/74
        self.mread(&[0x81]); // RMW read 6F (bit7 stays set)
        self.mwrite(); // RMW write 6F (0x85)
        self.mread(&[0x81]); // poll 6F bit2 clear
        self.mread(&[crc]); // read 75
    }
    /// Script one `read_sr` returning `val`.
    pub(crate) fn script_read_sr(&self, val: u8) {
        for _ in 0..3 { self.mwrite(); }
        self.idle();
        self.mread(&[val]);
    }
    /// Script one `wrsr`.
    pub(crate) fn script_wrsr(&self) {
        for _ in 0..4 { self.mwrite(); }
        self.idle();
    }
    /// Script one `read_scaler` (when `select_page` is true, includes F4 9F / F5 page).
    pub(crate) fn script_read_scaler(&self, select_page: bool, val: u8) {
        if select_page {
            self.ack(0x94);
            self.ack(0x94);
        }
        self.ack(0x94);
        self.ack(0x94);
        self.read_resp(0x95, &[val]);
    }
    /// Script one `rmw_scaler` (read + write on same page; select_page only on the read).
    pub(crate) fn script_rmw_scaler(&self, select_page: bool, old: u8) {
        self.script_read_scaler(select_page, old);
        self.ack(0x94);
        self.ack(0x94);
    }
    pub(crate) fn writes(&self) -> Vec<Vec<u8>> {
        self.0.borrow().writes.clone()
    }
    pub(crate) fn write_count(&self) -> usize {
        self.0.borrow().writes.len()
    }
    pub(crate) fn set_write_err_after(&self, k: io::ErrorKind, n: usize) {
        let mut s = self.0.borrow_mut();
        s.write_err = Some(k);
        s.write_err_after = n;
    }
}

impl HidIo for MockHid {
    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        let mut s = self.0.borrow_mut();
        if let Some(k) = s.write_err {
            if s.writes.len() >= s.write_err_after {
                return Err(io::Error::new(k, "injected write failure"));
            }
        }
        s.writes.push(buf.to_vec());
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8], _t: Duration) -> io::Result<usize> {
        let mut s = self.0.borrow_mut();
        match s.responses.pop_front() {
            Some(Ok(r)) => {
                if r.len() > buf.len() {
                    return Err(err("mock response too large"));
                }
                buf[..r.len()].copy_from_slice(&r);
                Ok(r.len())
            }
            Some(Err(e)) => Err(e),
            None => Err(io::Error::new(io::ErrorKind::TimedOut, "mock: no scripted response")),
        }
    }
}

#[test]
fn read_phase_refuses_all_destructive_ops_without_io() {
    let m = MockHid::new();
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    assert!(t.write_mcu(0x60, 0xB8).is_err());
    assert!(t.write_mcu(0x60, 0xB9).is_err());
    assert!(t.write_mcu(0x60, 0x68).is_err());
    assert!(t.write_mcu(0x60, 0x69).is_err());
    assert!(t.write_mcu(0x61, 0xD8).is_err());
    assert!(t.write_mcu(0x61, 0x20).is_err());
    assert!(t.write_mcu(0x61, 0x01).is_err());
    assert!(t.write_mcu(0x61, 0x31).is_err());
    assert!(t.write_mcu(0x61, 0x11).is_err());
    assert!(t.write_mcu(0x62, 0x06).is_err());
    assert!(t.write_mcu(0x6D, 0x02).is_err());
    assert!(t.write_mcu(0x71, 0x04).is_err());
    assert!(t.rmw_mcu(0xEE, 0xFD, 0x02).is_err());
    assert!(t.rmw_mcu(0x6F, 0xFF, 0x20).is_err());
    assert!(t.rmw_mcu(0x77, 0xDF, 0x00).is_err());
    assert!(t.rmw_scaler(0x109B, 0xF0, 0x01).is_err());
    assert!(t.rmw_scaler(0x223B, 0xFE, 0x01).is_err());
    assert!(t.write_scaler(0x7F50, 0x84).is_err());
    assert!(t.write_payload(0x94, &[0x70, 0xAA]).is_err());
    assert!(t.write_payload(0x6E, &[0x00]).is_err());
    assert!(t.write_payload(0x96, &[0x01]).is_err());
    assert!(t.read_payload(0x94, 1).is_err());
    assert_eq!(m.write_count(), 0, "refusals must happen before any I/O");
}

#[test]
fn read_range_bounds_refused_without_io() {
    let m = MockHid::new();
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    assert!(t.read_range(0x800000, 1).is_err());
    assert!(t.read_range(0x7FFFFF, 2).is_err());
    assert!(t.read_range(0, 0).is_err());
    assert!(t.read_range(0, 0x800001).is_err());
    assert_eq!(m.write_count(), 0);
}

#[test]
fn read_range_sequential_and_predecessor_setup() {
    let m = MockHid::new();
    let data: Vec<u8> = (0..512u32).map(|i| (i % 251) as u8).collect();
    m.script_read_range(&data);
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    assert_eq!(t.read_range(0, 512).unwrap(), data);
    let w = m.writes();
    assert_eq!(w[0][8..10], [0x64, 0xFF]);
    assert_eq!(w[1][8..10], [0x65, 0xFF]);
    assert_eq!(w[2][8..10], [0x66, 0xFF]);
    assert_eq!(w[3][8..10], [0x6A, 0x03]);
    assert!(w.iter().any(|r| r[8] == 0x70 && r[4] == 1 && r[5] == 0));
}

#[test]
fn address_zero_overlap_pass_and_fail() {
    let m = MockHid::new();
    m.script_read_range(&[0x42]); // x = read_at(1,1)
    m.script_read_range(&[0x11, 0x42]); // y = read_at(0,2)
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    assert!(t.address_zero_overlap().is_ok());

    let m = MockHid::new();
    m.script_read_range(&[0x42]);
    m.script_read_range(&[0x11, 0x99]); // mismatch
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    assert!(t.address_zero_overlap().is_err());
}

#[test]
fn nack_is_fatal_and_invalidates_page_cache() {
    let m = MockHid::new();
    // read_scaler(0x0000): page select (2 acks) + F4/F5 (2 acks) + read
    for _ in 0..4 {
        m.ack(0x94);
    }
    m.read_resp(0x95, &[0xD4]);
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    assert_eq!(t.read_scaler(0x0000).unwrap(), 0xD4);
    let before = m.write_count();
    // next read on same page: NACK on the F4 write
    m.nack(0x94);
    assert!(t.read_scaler(0x000F).is_err());
    assert_eq!(m.write_count(), before + 1, "no operations after NACK");
    // cache invalidated: next read must re-select page 0
    for _ in 0..4 {
        m.ack(0x94);
    }
    m.read_resp(0x95, &[0x12]);
    assert_eq!(t.read_scaler(0x000F).unwrap(), 0x12);
    let w = m.writes();
    assert_eq!(w[before + 1][8..10], [0xF4, 0x9F], "page cache must be invalidated after error");
}

#[test]
fn timeout_stops_immediately_no_retry() {
    let m = MockHid::new();
    m.ack(0x94); // enable write ACKs; status read times out (empty queue)
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    let e = t.isp_enter().unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    // Must NOT issue a second 0x6F=0x81 retry after timeout (only the single
    // entry write + status read + best-effort exit_isp_nonreset cleanup).
    let isp_enables = m
        .writes()
        .into_iter()
        .filter(|w| w[3] == 0x94 && w[4] == 2 && w[8] == 0x6F && w[9] == 0x81)
        .count();
    assert_eq!(isp_enables, 1, "must not retry 0x6F=0x81 after timeout");
}

#[test]
fn malformed_response_size_aborts() {
    let m = MockHid::new();
    m.push(&[0x05; 63]); // short record
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    assert!(t.write_mcu(0x6F, 0x81).is_err());
}

#[test]
fn page_cache_reused_until_error() {
    let m = MockHid::new();
    for _ in 0..4 {
        m.ack(0x94); // F4 9F, F5 00, F4 00, F5
    }
    m.read_resp(0x95, &[0xD4]);
    m.ack(0x94); // F4 0F (no page re-select)
    m.ack(0x94); // F5
    m.read_resp(0x95, &[0x12]);
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    t.read_scaler(0x0000).unwrap();
    t.read_scaler(0x000F).unwrap();
    let selects = m.writes().iter().filter(|w| w[8..10] == [0xF4, 0x9F]).count();
    assert_eq!(selects, 1);
}

/// Script the full read-only backup setup + a 4 KiB read, then prove the
/// write log contains no flash-mutating operation of any class.
#[test]
fn backup_mode_cannot_emit_write_ops() {
    let m = MockHid::new();
    // legacy control setup: 4 writes + 2 query pairs
    for _ in 0..4 {
        m.ack(0x6E);
    }
    for _ in 0..2 {
        m.ack(0x6E);
        m.ack(0x6E);
        m.read_resp(0x6F, &[0xCA, 0, 0, 0, 0]);
    }
    // isp_enter
    m.mwrite();
    m.mread(&[0x81]);
    // identify_scaler: page 0 select + two reads
    for _ in 0..4 {
        m.ack(0x94);
    }
    m.read_resp(0x95, &[0xD4]);
    m.ack(0x94);
    m.ack(0x94);
    m.read_resp(0x95, &[0x12]);
    // scaler_branches: reads of 0x6666 / 0x6C66, both zero
    for _ in 0..2 {
        for _ in 0..4 {
            m.ack(0x94);
        }
        m.read_resp(0x95, &[0x00]);
    }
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
    m.mread(&[0xC8]);
    m.mread(&[0x16]);
    // 4 KiB read
    m.script_read_range(&[0x42; 4096]);

    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    t.legacy_control_setup().unwrap();
    t.isp_enter().unwrap();
    t.identify_scaler().unwrap();
    t.scaler_branches().unwrap();
    let id = t.identify_flash().unwrap();
    assert_eq!(id, [0xC8, 0x40, 0x17, 0x16, 0xC8, 0x40, 0x17, 0x16]);
    assert_eq!(t.read_range(0, 4096).unwrap(), vec![0x42; 4096]);

    for w in m.writes() {
        assert_eq!(w[0], 0x05);
        assert_eq!(w[1], 0x01, "backup must never emit indexed long-write (program) reports");
        if w[3] == 0x94 {
            let n = w[4] as usize | ((w[5] as usize) << 8);
            if n == 2 {
                let p = (w[8], w[9]);
                let forbidden = [
                    (0x60, 0xB8), (0x60, 0xB9), (0x60, 0x68), (0x60, 0x69),
                    (0x61, 0xD8), (0x61, 0x20), (0x61, 0x01), (0x61, 0x31), (0x61, 0x11),
                    (0x6D, 0x02), (0xEE, 0x02),
                ];
                assert!(!forbidden.contains(&p), "forbidden op {p:02x?}");
                assert!(!matches!(p.0, 0x62 | 0x71 | 0x72 | 0x73 | 0x74 | 0xEE));
                if p.0 == 0x6F {
                    assert!(p.1 == 0x81 || p.1 & 0x24 == 0, "no CRC/program trigger in backup");
                }
            }
        }
    }
}

#[test]
fn gated_erase_bank_checks_bounds() {
    let m = MockHid::new();
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    t.set_write_phase();
    let auth = WriteAuth::new();
    let slot_b = (0x3A0000u32, 0x720000u32);
    assert!(t.erase_bank(&auth, 0, slot_b).is_err());
    assert!(t.erase_bank(&auth, 2, slot_b).is_err());
    assert!(t.erase_bank(&auth, 123, (0, 0x800000)).is_err());
    assert_eq!(m.write_count(), 0);
    for _ in 0..6 { m.mwrite(); }
    m.idle();
    t.erase_bank(&auth, 58, slot_b).unwrap();
    let w = m.writes();
    assert_eq!(w[0][8..10], [0x64, 58]);
    assert_eq!(w[4][8..10], [0x61, 0xD8]);
}

#[test]
fn gated_program_page_data_before_address() {
    let m = MockHid::new();
    let flag = COMMIT_FLAG;
    m.script_program_page();
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    t.set_write_phase();
    let auth = WriteAuth::new();
    t.program_page(&auth, 0x3A0000, &flag, (0x3A0000, 0x720000)).unwrap();
    let w = m.writes();
    let pos71 = w.iter().position(|x| x[8] == 0x71).unwrap();
    let pos64 = w.iter().position(|x| x[8] == 0x64).unwrap();
    assert!(pos71 < pos64, "data-before-address order");
    let lw = w.iter().find(|x| x[4] == 6 && x[8] == 0x70).unwrap();
    assert_eq!(lw[..8], [0x05, 0x01, 0x00, 0x94, 0x06, 0x00, 0x00, 0x00]);
    assert_eq!(lw[9..14], flag);
    // no per-page read-back (0x6A=0x03 read setup must not appear)
    assert!(!w.iter().any(|x| x[8] == 0x6A && x[9] == 0x03));
    let before = m.write_count();
    assert!(t.program_page(&auth, 0x20000, &flag, (0x3A0000, 0x720000)).is_err());
    assert_eq!(m.write_count(), before);
}

#[test]
fn commit_flag_readback_mismatch_is_fatal() {
    let m = MockHid::new();
    m.script_program_page();
    m.script_read_range(&[0x00; 5]); // wrong read-back
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    t.set_write_phase();
    let auth = WriteAuth::new();
    assert!(t.commit_flag(&auth, 0x01F304).is_err());
}

#[test]
fn commit_flag_readback_and_crc_checked() {
    let m = MockHid::new();
    let addr = 0x01F304u32;
    m.script_program_page();
    m.script_read_range(&COMMIT_FLAG);
    m.script_range_crc(0x14);
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    t.set_write_phase();
    let auth = WriteAuth::new();
    t.commit_flag(&auth, addr).unwrap();
}

#[test]
fn sr_unprotect_sets_wren_and_reprotect_checks_all_three() {
    let m = MockHid::new();
    // sr_unprotect: 0x62=0x06 + read 0x62 + 3 wrsr + 2 read_sr
    m.mwrite();
    m.mread(&[0x06]);
    for _ in 0..3 { m.script_wrsr(); }
    m.script_read_sr(0x00);
    m.script_read_sr(0x00);
    // sr_reprotect (even if saved SR1 was 0x00, must write 0xFC and verify SR1/SR2/SR3)
    for _ in 0..3 { m.script_wrsr(); }
    m.script_read_sr(0xFC);
    m.script_read_sr(0x00);
    m.script_read_sr(0x20);
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    t.set_write_phase();
    let auth = WriteAuth::new();
    t.sr_unprotect(&auth, 0x20).unwrap();
    t.sr_reprotect(&auth, (0x00, 0x00, 0x20)).unwrap();
    let w = m.writes();
    // 0x62 = 0x06 emitted first, before WRSR 0x01
    let pos62 = w.iter().position(|x| x[8] == 0x62 && x[9] == 0x06).unwrap();
    let pos01 = w.iter().position(|x| x[8] == 0x61 && x[9] == 0x01).unwrap();
    assert!(pos62 < pos01);
    // SR1 reprotect explicitly writes 0xFC (not 0x00)
    assert!(w.iter().any(|x| x[8] == 0x64 && x[9] == 0xFC));
}

#[test]
fn wp_restore_drives_223b_before_109b() {
    let m = MockHid::new();
    m.script_rmw_scaler(true, 0x01); // 0x223B (page 0x22)
    m.script_rmw_scaler(true, 0x01); // 0x109B (page 0x10)
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    t.set_write_phase();
    let auth = WriteAuth::new();
    t.wp_restore(&auth, (0x00, 0x00)).unwrap();
    let pages: Vec<u8> = m
        .writes()
        .into_iter()
        .filter(|w| w[8] == 0xF5 && w[4] == 2)
        .map(|w| w[9])
        .collect();
    // First page select is 0x22, then 0x223B write; then page 0x10, then 0x109B write
    assert_eq!(pages[0], 0x22);
    assert_eq!(pages[2], 0x10);
}

#[test]
fn reset_tolerates_usb_disconnect() {
    let m = MockHid::new();
    m.mread(&[0x00]); // read 0xEE
    m.set_write_err_after(io::ErrorKind::BrokenPipe, 2); // fail only the reset trigger write
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    t.set_write_phase();
    let auth = WriteAuth::new();
    assert!(t.reset_mcu(&auth).is_ok());
}

#[test]
fn wrsr_opcode_rejected() {
    let m = MockHid::new();
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    t.set_write_phase();
    let auth = WriteAuth::new();
    assert!(t.read_sr(&auth, 0x9F).is_err());
    assert_eq!(m.write_count(), 0);
}

#[test]
fn dual_slot_query_restores_port_on_shifted_reply_and_reports_hex() {
    let m = MockHid::new();
    // control_wake
    m.ack(0x6E);
    m.ack(0x6A);
    m.read_resp(0x6B, &[0x00]);
    // CA 01 returns shifted bytes [0x00, 0xCA]
    m.ack(0x6A);
    m.ack(0x6A);
    m.read_resp(0x6B, &[0x00, 0xCA]);
    // control_restore must still run
    m.ack(0x6A);
    m.ack(0x6E);
    m.read_resp(0x6F, &[0x01]);
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    let e = t.dual_slot_query().unwrap_err();
    assert!(e.to_string().contains("CA 01 reply [00ca]"));
    assert!(e.to_string().contains("power-cycle the monitor"));
    assert!(m.writes().iter().any(|w| w[3] == 0x6A && w[8..10] == [0x71, 0x01]));
}

#[test]
fn control_wake_nack_suggests_power_cycle() {
    let m = MockHid::new();
    m.nack(0x6E);
    let mut io = m.clone();
    let mut t = Tunnel::new(&mut io);
    let e = t.control_wake().unwrap_err();
    assert!(e.to_string().contains("slave 0x6e"));
    assert!(e.to_string().contains("power-cycle the monitor"));
    assert_eq!(m.write_count(), 1, "must stop immediately on NACK");
}
