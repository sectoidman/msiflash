use super::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

struct EchoState {
    writes: Vec<Vec<u8>>,
    resp_data: Vec<u8>,
    /// Optional per-command scripted response payloads (overrides resp_data).
    queue: VecDeque<io::Result<Vec<u8>>>,
    corrupt_checksum: bool,
    exchanges: usize,
    /// Optional single-shot fault injected on read #`step` (0-based).
    fail_at: Option<(usize, io::ErrorKind)>,
    read_step: usize,
    in_ldrom: bool,
}

#[derive(Clone)]
struct LdromEcho(Rc<RefCell<EchoState>>);

impl LdromEcho {
    fn new(resp_data: &[u8]) -> Self {
        Self(Rc::new(RefCell::new(EchoState {
            writes: Vec::new(),
            resp_data: resp_data.to_vec(),
            queue: VecDeque::new(),
            corrupt_checksum: false,
            exchanges: 0,
            fail_at: None,
            read_step: 0,
            in_ldrom: true,
        })))
    }
    fn fail_at(&self, step: usize, kind: io::ErrorKind) {
        self.0.borrow_mut().fail_at = Some((step, kind));
    }
    fn in_ldrom(&self) -> bool {
        self.0.borrow().in_ldrom
    }
    fn read_steps(&self) -> usize {
        self.0.borrow().read_step
    }
    fn push_resp(&self, r: io::Result<Vec<u8>>) {
        self.0.borrow_mut().queue.push_back(r);
    }
    fn writes(&self) -> Vec<Vec<u8>> {
        self.0.borrow().writes.clone()
    }
    fn cmds(&self) -> Vec<u32> {
        self.0
            .borrow()
            .writes
            .iter()
            .map(|w| le32(&w[1..5]))
            .collect()
    }
    fn set_resp_data(&self, d: &[u8]) {
        self.0.borrow_mut().resp_data = d.to_vec();
    }
    fn corrupt(&self) {
        self.0.borrow_mut().corrupt_checksum = true;
    }
    fn exchanges(&self) -> usize {
        self.0.borrow().exchanges
    }
}

impl HidIo for LdromEcho {
    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        let mut s = self.0.borrow_mut();
        if buf.len() >= 5 && le32(&buf[1..5]) == 0x000000AB {
            s.in_ldrom = false;
        }
        s.writes.push(buf.to_vec());
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8], _t: Duration) -> io::Result<usize> {
        let mut s = self.0.borrow_mut();
        let step = s.read_step;
        s.read_step += 1;
        if let Some((at, kind)) = s.fail_at {
            if step == at {
                s.fail_at = None;
                return Err(io::Error::new(kind, "injected LDROM read fault"));
            }
        }
        let w = s.writes.last().unwrap().clone();
        assert_eq!(w.len(), 65, "LDROM writes must be 65 bytes (0x00 report ID + 64)");
        assert_eq!(w[0], 0x00);
        let payload = match s.queue.pop_front() {
            Some(Ok(d)) => d,
            Some(Err(e)) => return Err(e),
            None => s.resp_data.clone(),
        };
        let pkt: [u8; 64] = w[1..].try_into().unwrap();
        let mut r = [0u8; 64];
        let mut ck = packet_checksum(&pkt);
        if s.corrupt_checksum {
            ck ^= 1;
        }
        r[0..2].copy_from_slice(&ck.to_le_bytes());
        r[4..8].copy_from_slice(&(le32(&pkt[4..8]) + 1).to_le_bytes());
        let n = payload.len().min(56);
        r[8..8 + n].copy_from_slice(&payload[..n]);
        s.exchanges += 1;
        buf[..64].copy_from_slice(&r);
        Ok(64)
    }
}

#[test]
fn ldrom_session_sequence_and_framing() {
    let m = LdromEcho::new(&[0x15]);
    let mut io = m.clone();
    let mut ld = Ldrom::new(&mut io);
    ld.connect().unwrap();
    ld.sync().unwrap();
    assert_eq!(ld.fwver().unwrap(), 0x15);
    let w = m.writes();
    for (i, x) in w.iter().enumerate() {
        let pkt = &x[1..];
        assert_eq!(le32(&pkt[4..8]), (1 + 2 * i) as u32);
    }
    assert_eq!(le32(&w[0][1..5]), 0xAE);
    assert_eq!(le32(&w[1][1..5]), 0xA4);
    assert_eq!(le32(&w[1][9..13]), 3); // sync payload echoes packno
    assert_eq!(le32(&w[2][1..5]), 0xA6);
}

#[test]
fn ldrom_connect_retries_on_timeout() {
    let m = LdromEcho::new(&[]);
    m.push_resp(Err(io::Error::new(io::ErrorKind::TimedOut, "settling")));
    m.push_resp(Err(io::Error::new(io::ErrorKind::TimedOut, "settling")));
    m.push_resp(Ok(vec![]));
    let mut io = m.clone();
    let mut ld = Ldrom::new(&mut io);
    ld.connect().unwrap();
    let w = m.writes();
    assert_eq!(w.len(), 3);
    // packno stays 1 across retries
    assert!(w.iter().all(|p| le32(&p[1..5]) == 0xAE && le32(&p[5..9]) == 1));
}

#[test]
fn ldrom_checksum_mismatch_aborts() {
    let m = LdromEcho::new(&[]);
    m.corrupt();
    let mut io = m.clone();
    let mut ld = Ldrom::new(&mut io);
    assert!(ld.connect().is_err());
    assert_eq!(m.writes().len(), 1, "no resend guessing after checksum mismatch");
}

#[test]
fn ldrom_devid_config_parse() {
    let mut data = vec![0u8; 8];
    data[0..4].copy_from_slice(&PDID_NUC1261SE4AE.to_le_bytes());
    let m = LdromEcho::new(&data);
    let mut io = m.clone();
    let mut ld = Ldrom::new(&mut io);
    assert_eq!(ld.devid().unwrap(), PDID_NUC1261SE4AE);
    let mut cfg = vec![0u8; 8];
    cfg[0..4].copy_from_slice(&0xFFFFFB7Eu32.to_le_bytes());
    cfg[4..8].copy_from_slice(&0x0001F800u32.to_le_bytes());
    m.set_resp_data(&cfg);
    let (c0, c1) = ld.config().unwrap();
    assert_eq!(c0, 0xFFFFFB7E);
    assert_eq!(c1, 0x0001F800);
    assert_eq!((c0 >> 6) & 3, 1); // CBS: LDROM boot
    assert_eq!(c0 & 1, 0); // DFEN: data flash enabled
    assert_eq!(c1 as usize, MAX_APROM);
}

#[test]
fn update_aprom_packet_stream_and_sum16() {
    // 48 + 56*2 + 10 = 170 bytes -> 1 UPDATE + 3 continuation packets
    let img: Vec<u8> = (0..170u32).map(|i| (i % 256) as u8).collect();
    let sum = aprom_sum16(&img);
    let m = LdromEcho::new(&sum.to_le_bytes());
    let mut io = m.clone();
    let mut ld = Ldrom::new(&mut io);
    assert_eq!(ld.update_aprom(&img).unwrap(), sum);
    let w = m.writes();
    assert_eq!(w.len(), 4);
    let p0 = &w[0][1..];
    assert_eq!(le32(&p0[0..4]), 0xA0);
    assert_eq!(le32(&p0[8..12]), 0);
    assert_eq!(le32(&p0[12..16]), 170);
    assert_eq!(&p0[16..64], &img[..48]);
    let p1 = &w[1][1..];
    assert_eq!(le32(&p1[0..4]), 0);
    assert_eq!(&p1[8..64], &img[48..104]);
    let p3 = &w[3][1..];
    assert_eq!(&p3[8..18], &img[160..170]);
    assert!(p3[18..].iter().all(|&b| b == 0));
}

#[test]
fn update_aprom_sum16_mismatch_is_fatal() {
    let img = vec![0x42u8; 170];
    let m = LdromEcho::new(&0xBEEFu16.to_le_bytes()); // wrong device sum
    let mut io = m.clone();
    let mut ld = Ldrom::new(&mut io);
    assert!(ld.update_aprom(&img).is_err());
}

#[test]
fn run_aprom_no_response_expected() {
    let m = LdromEcho::new(&[]);
    let mut io = m.clone();
    let mut ld = Ldrom::new(&mut io);
    ld.run_aprom().unwrap();
    let w = m.writes();
    assert_eq!(w.len(), 1);
    assert_eq!(le32(&w[0][1..5]), 0xAB);
    assert_eq!(m.exchanges(), 0, "must not wait for a response");
}

fn cfg_bytes(c0: u32, c1: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(8);
    b.extend_from_slice(&c0.to_le_bytes());
    b.extend_from_slice(&c1.to_le_bytes());
    b
}

#[test]
fn ldrom_query_and_return_error_still_runs_aprom() {
    let m = LdromEcho::new(&[]);
    m.push_resp(Ok(vec![])); // connect
    m.push_resp(Ok(vec![])); // sync
    m.push_resp(Ok(vec![0x15])); // fwver
    m.push_resp(Ok(0xDEADBEEFu32.to_le_bytes().to_vec())); // wrong PDID
    let mut io = m.clone();
    assert!(ldrom_query_and_return(&mut io).is_err());
    assert_eq!(m.cmds().last(), Some(&0xAB), "must emit CMD_RUN_APROM on error so MCU is not stranded");
}

#[test]
fn ldrom_flash_and_return_happy_path() {
    let img: Vec<u8> = (0..170u32).map(|i| (i % 256) as u8).collect();
    let sum = aprom_sum16(&img);
    let m = LdromEcho::new(&sum.to_le_bytes());
    m.push_resp(Ok(vec![])); // connect
    m.push_resp(Ok(vec![])); // sync
    m.push_resp(Ok(PDID_NUC1261SE4AE.to_le_bytes().to_vec())); // devid
    m.push_resp(Ok(cfg_bytes(0xFFFFFB7E, 0x0001F800))); // config
    let mut io = m.clone();
    assert_eq!(ldrom_flash_and_return(&mut io, &img, false).unwrap(), sum);
    assert_eq!(m.cmds(), vec![0xAE, 0xA4, 0xB1, 0xA2, 0xA0, 0, 0, 0, 0xAB]);
}

#[test]
fn ldrom_flash_prewrite_failure_returns_to_aprom_only_in_normal_mode() {
    let img = vec![0x42u8; 170];
    // Normal mode: bad CBS -> must emit CMD_RUN_APROM and never CMD_UPDATE_APROM
    let m = LdromEcho::new(&[]);
    m.push_resp(Ok(vec![])); // connect
    m.push_resp(Ok(vec![])); // sync
    m.push_resp(Ok(PDID_NUC1261SE4AE.to_le_bytes().to_vec()));
    m.push_resp(Ok(cfg_bytes(0xFFFFFFFE, 0x0001F800))); // CBS != 01
    let mut io = m.clone();
    assert!(ldrom_flash_and_return(&mut io, &img, false).is_err());
    assert_eq!(m.cmds(), vec![0xAE, 0xA4, 0xB1, 0xA2, 0xAB]);

    // Recovery mode: same failure leaves MCU in LDROM (no CMD_RUN_APROM)
    let m2 = LdromEcho::new(&[]);
    m2.push_resp(Ok(vec![]));
    m2.push_resp(Ok(vec![]));
    m2.push_resp(Ok(PDID_NUC1261SE4AE.to_le_bytes().to_vec()));
    m2.push_resp(Ok(cfg_bytes(0xFFFFFFFE, 0x0001F800)));
    let mut io2 = m2.clone();
    assert!(ldrom_flash_and_return(&mut io2, &img, true).is_err());
    assert_eq!(m2.cmds(), vec![0xAE, 0xA4, 0xB1, 0xA2]);
}

#[test]
fn ldrom_flash_midwrite_failure_stays_in_ldrom_for_recovery() {
    let img = vec![0x42u8; 170];
    let m = LdromEcho::new(&0xBEEFu16.to_le_bytes()); // wrong sum16
    m.push_resp(Ok(vec![]));
    m.push_resp(Ok(vec![]));
    m.push_resp(Ok(PDID_NUC1261SE4AE.to_le_bytes().to_vec()));
    m.push_resp(Ok(cfg_bytes(0xFFFFFB7E, 0x0001F800)));
    let mut io = m.clone();
    assert!(ldrom_flash_and_return(&mut io, &img, false).is_err());
    assert!(!m.cmds().contains(&0xAB), "must NOT reboot into corrupted APROM on mid-write failure");
}

#[test]
fn fault_injection_ldrom_query_and_flash_preserve_aprom_invariants() {
    let img: Vec<u8> = (0..170u32).map(|i| (i % 256) as u8).collect();
    let sum = aprom_sum16(&img);

    let mk_query = || {
        let m = LdromEcho::new(&[]);
        m.push_resp(Ok(vec![])); // connect
        m.push_resp(Ok(vec![])); // sync
        m.push_resp(Ok(vec![0x15])); // fwver
        m.push_resp(Ok(PDID_NUC1261SE4AE.to_le_bytes().to_vec())); // devid
        m.push_resp(Ok(cfg_bytes(0xFFFFFB7E, 0x0001F800))); // config
        m
    };
    let baseline = mk_query();
    ldrom_query_and_return(&mut baseline.clone()).unwrap();
    let q_steps = baseline.read_steps();
    assert!(q_steps >= 5);

    // 1) ldrom_query_and_return: fault at EVERY read step -> must ALWAYS emit CMD_RUN_APROM
    // (and never leave the MCU stranded in LDROM).
    for step in 0..q_steps {
        for kind in [io::ErrorKind::TimedOut, io::ErrorKind::BrokenPipe] {
            let m = mk_query();
            m.fail_at(step, kind);
            let res = ldrom_query_and_return(&mut m.clone());
            if step == 0 && kind == io::ErrorKind::TimedOut {
                // connect() intentionally retries TimedOut up to CONNECT_RETRIES times
                assert!(res.is_ok(), "single connect timeout should recover on retry");
            } else {
                assert!(res.is_err(), "query step {step} ({kind:?}) should fail");
            }
            assert!(!m.in_ldrom(), "MCU stranded in LDROM after query fault at step {step} ({kind:?})");
        }
    }

    let mk_flash = || {
        let m = LdromEcho::new(&sum.to_le_bytes());
        m.push_resp(Ok(vec![])); // connect
        m.push_resp(Ok(vec![])); // sync
        m.push_resp(Ok(PDID_NUC1261SE4AE.to_le_bytes().to_vec())); // devid
        m.push_resp(Ok(cfg_bytes(0xFFFFFB7E, 0x0001F800))); // config
        m
    };
    let f_base = mk_flash();
    ldrom_flash_and_return(&mut f_base.clone(), &img, false).unwrap();
    let f_steps = f_base.read_steps();
    assert!(f_steps >= 8);

    // 2) ldrom_flash_and_return (normal & recovery): fault at EVERY read step.
    for recovery in [false, true] {
        for step in 0..f_steps {
            for kind in [io::ErrorKind::TimedOut, io::ErrorKind::BrokenPipe] {
                let m = mk_flash();
                m.fail_at(step, kind);
                let res = ldrom_flash_and_return(&mut m.clone(), &img, recovery);
                if step == 0 && kind == io::ErrorKind::TimedOut {
                    assert!(res.is_ok(), "single connect timeout should recover on retry");
                    assert!(!m.in_ldrom());
                    continue;
                }
                assert!(res.is_err(), "flash step {step} ({kind:?}, recovery={recovery}) should fail");
                let wrote_aprom = m.cmds().contains(&0x000000A0);
                if recovery || wrote_aprom {
                    assert!(
                        m.in_ldrom(),
                        "must stay in LDROM for recovery after fault at step {step} (recovery={recovery}, wrote_aprom={wrote_aprom})"
                    );
                } else {
                    assert!(
                        !m.in_ldrom(),
                        "pre-write fault at step {step} in normal mode must return to APROM"
                    );
                }
            }
        }
    }
}
