# Clean-Room Review Feedback — `msiflash` (v0.1.0)

## Overall assessment

Strong foundation: clean separation between transport (`HidIo`) and protocol
engines, positive phase-keyed register/slave whitelisting, `WriteAuth` gating,
atomic no-overwrite backup outputs with SHA-256 and EDID sidecars, zero `clippy`
warnings, and full coverage of `docs/test-vectors.json` (37/37 passing).

Before running against live hardware, please address the three blocking defects
below (including one spec erratum fixed in this updated handoff), four
safety/recovery bugs, and the Linux transport and performance items.

## 1. Blocking defects (will fail on target hardware)

### 1.1 Missing `sr_unprotect()` call in `scaler_ops::flash` (`src/scaler_ops.rs:252–256`)

- `Tunnel::sr_unprotect()` is implemented in `src/scaler.rs:881`, but never
  called in `src/scaler_ops.rs` (it escaped `dead_code` warnings only because
  it is `pub`).
- On target hardware, GD25Q64C ships with `SR1 = 0xFC` (`SRP0` and all `BP`
  bits set). Even after `wp_release()` drives `#WP` high, WRSR unprotect must
  run before any `0x20`/`0xD8` erase or page program; otherwise the flash
  silently ignores every erase and `flash_body()` fails on the first erase CRC
  check (`!= 0x09` / `!= 0xDE`).
- Also verify/set MCU register `0x62 = 0x06` (WREN opcode,
  `docs/scaler/protocol.md` §11.1 step 4) before WRSR/erase/program; `0x62` is
  not currently in `mcu_read_allowed` or `mcu_write_allowed`.

### 1.2 Spec erratum + code fix: `1462:3FA4` HID interface matching (`src/scaler.rs:21`, `src/hidraw.rs:68–82`)

- **Spec erratum (fixed in `docs/scaler/protocol.md` §2.1):** the earlier
  handoff erroneously stated that Interface 0's report descriptor begins with
  `06 E0 FF 09 01 A1 01 85 05`.
- On live hardware (`1462:3FA4`, USB Interface 0), the actual 150-byte HID
  report descriptor begins `05 01 09 00 A1 01 85 01 ...` (declaring Report IDs
  `0x01`, `0x02`, `0x04`, `0x05`, `0x11`, then `06 00 FF 09 01 A1 01 85 72 ...
  85 30`). The bytes `06 E0 FF` do not appear anywhere in it, so
  `hidraw::find(..., Some(DESC_PREFIX))` returns `NotFound` for every `scaler`
  and `mcu` command.
- **Fix:** select `1462:3FA4` by USB `bInterfaceNumber == 0` (readable from
  sysfs `/sys/class/hidraw/<name>/device/../bInterfaceNumber`) and optionally
  verify the report descriptor declares Report IDs `0x01` and `0x05`.

### 1.3 Hub USB2/USB3 companion topology check breaks on xHCI (`src/hub.rs:248–251`)

- `hub::verify_topology()` requires `hub3.devpath == hub2.devpath`.
- On Linux xHCI hosts, USB 2.0 and USB 3.0 companion ports belong to different
  root hubs whose root port numbers commonly differ (e.g., `2109:2817` on bus 1
  at `1-2.1` with `devpath = "2.1"` paired with `2109:0817` on bus 2 at `2-9.1`
  with `devpath = "9.1"`), causing valid hardware to fail with `"no 2109:0817
  USB3 companion at the same port path"`.
- **Fix:** follow the Linux kernel USB peer symlink in sysfs:
  `/sys/bus/usb/devices/<hub2_sysname>/port/peer/device`, which resolves
  directly to the paired USB 3.0 hub sysfs device (`2109:0817`) on the same
  physical port regardless of root-hub numbering (documented in updated
  `docs/usb-c-hub/protocol.md` §2).

## 2. Serious safety and recovery bugs

### 2.1 `program_init()` called after flag-sector preservation writes (`src/scaler_ops.rs:317–331`)

- If the 4 KiB flag sector contains preserved bytes (`has_preserved == true`),
  lines 318–323 call `t.program_page()` before `t.program_init(auth)`
  (`write_mcu(0x6D, 0x02)`) is called at line 331.
- Move `t.program_init(auth)?` before the flag-sector preservation loop.

### 2.2 Scaler error-path recovery and `#WP`/SR restore details (`src/scaler_ops.rs:256–263`, `src/scaler.rs:876–903`)

- If `flash_body()` fails before committing the flag, `scaler_ops::flash()`
  restores SR and `#WP` but never calls `t.exit_isp_nonreset()`, leaving the
  scaler halted in ISP mode (OSD unresponsive) until an AC power cycle. Call
  `exit_isp_nonreset()` on the non-reset error path after restoring SR/`#WP`.
- In `Tunnel::wp_restore()` (`src/scaler.rs:876–879`), restore `0x223B` (`#WP`
  low) **before** `0x109B` (reverse of release order, per
  `docs/scaler/protocol.md` §11.1 step 8).
- In `Tunnel::sr_reprotect()` (`src/scaler.rs:893–903`), verify `SR2` and `SR3`
  read-back in addition to `(SR1 & 0xFC)`, and re-protect `SR1` explicitly to
  `0xFC` (or require protected `SR1` on entry) rather than blindly restoring an
  unprotected `SR1` left by an interrupted session.

### 2.3 NUC1261 LDROM recovery mode unreachable and error paths strand MCU in LDROM (`src/mcu.rs:179–222`, `292–368`)

- `mcu::flash()` unconditionally opens `1462:3FA4` first (line 332). If an
  interrupted APROM write triggers hardware cold-boot recovery into `0416:3F00`
  (enabled by `CONFIG0 = 0xFFFFFB7E`), `msiflash mcu flash` cannot recover the
  device because `1462:3FA4` is absent. Detect an already-present `0416:3F00`
  (or add a `--recover` flag) and proceed directly to the LDROM handshake and
  APROM stream.
- In `mcu::ldrom_info()` (lines 294–302) and `mcu::flash()` (lines 353–368,
  before `update_aprom()` starts), validation failures return `Err` without
  calling `ld.run_aprom()`, leaving the MCU stranded in `0416:3F00` instead of
  returning cleanly to APROM.
- In `Ldrom::connect()` (line 179), retry `CMD_CONNECT` several times (~200 ms
  apart) on timeout to tolerate USB enumeration settle time, and increase the
  continuation packet timeout in `update_aprom()` (line 220) from 1 s to 5–10 s.

### 2.4 Linux `hidraw` udev race, `EINTR`/short-write handling, and `/tmp` lockfile (`src/hidraw.rs:85–207`)

- `wait_for()` returns as soon as `/sys/class/hidraw/hidrawN` appears, often
  50–300 ms before `systemd-udevd` applies `TAG+="uaccess"` permissions to
  `/dev/hidrawN`, causing `Hidraw::open()` to fail with `EACCES` after `0xA0` /
  `0xAB` / `0xEE` resets. Combine waiting and opening into a retry loop
  tolerating `PermissionDenied` and `NotFound` until timeout, and close the old
  disconnected `Hidraw` handle before waiting for re-enumeration.
- `Hidraw::poll()` / `read()` / `write()`: retry on `EINTR`
  (`ErrorKind::Interrupted`) and `WouldBlock` on `read` after `poll`. On
  `hidraw` `write()`, do **not** slice and loop on a short write (`buf[off..]`)
  — each `write()` transmits one discrete HID report, so a short write must be
  treated as an error rather than emitting a malformed second report.
- `session_lock()` (line 194): `/tmp/msiflash-1462-3fa4.lock` with mode `0o666`
  fails with `EACCES` on Linux hosts with `fs.protected_regular >= 1` if owned
  by another UID. Prefer `$XDG_RUNTIME_DIR/msiflash-1462-3fa4.lock` (falling
  back to `/tmp/msiflash-<uid>-1462-3fa4.lock` with mode `0o600`).

## 3. Performance, verification, and test gaps

### 3.1 Triple redundant read-back during scaler flash (`src/scaler.rs:982`, `src/scaler_ops.rs:341, 365`)

- `scaler_ops::flash()` currently performs: (a) a full 64 KiB read-back of
  every erased bank after hardware CRC `0xDE` already passed, (b) a 256-byte
  `read_range` (with full 6-register setup + prime) after every single one of
  ~7,807 programmed pages inside `program_page()`, and (c) another full 64 KiB
  read-back of every programmed bank.
- This triples flash time (~35+ min instead of ~11–12 min) and keeps the
  monitor in ISP mode much longer than necessary. Use hardware CRC `0xDE`
  (+ edge read-back) on erase, stream all non-`FF` pages in a bank without
  per-page read-back, then verify each bank with both hardware range CRC and
  full 64 KiB byte-for-byte read-back (keeping immediate small read-back for
  the 5-byte commit flag).

### 3.2 Verify `hub::Hub::jedec()` control transfer (`src/hub.rs:319`)

- Updated `docs/usb-c-hub/protocol.md` §5.1 now includes the SPI `RDID` (`0x9F`)
  row matching public LGPL `fwupd` (`plugins/vli/fu-vli-device.c`,
  `bRequest = 0xC4`, `wValue = 0x009F`, `wIndex = 0x0000`, `wLength = 4`).
  Align `wLength` to `4` (currently `3`) and verify `jedec()` returns `C8 40 ...`
  live once topology pairing (§1.3) is fixed.

### 3.3 Add offline orchestrator tests for `scaler_ops::flash()` and `mcu::flash()`

- All 37 current tests pass because `Tunnel` methods were unit-tested in
  isolation while `scaler_ops::flash()` and `mcu::flash()` were not exercised
  against `MockHid`, allowing the missing `sr_unprotect()` and out-of-order
  `program_init()` to slip through. Extracting the orchestration body over
  `&mut dyn HidIo` lets offline tests assert the complete sequence including
  error-path SR/`#WP` restore and ISP exit.

### 3.4 Minor operational polish

- Post-reset `live_edid()` check (`src/scaler_ops.rs:279`): DisplayPort link
  retraining can lag USB HID re-enumeration by a few seconds after `0xEE`
  reset; poll briefly before flagging an EDID mismatch.
- Sidecar naming (`src/scaler_ops.rs:30–31`): `Path::with_extension()` replaces
  the final dot segment on filenames without `.bin` (e.g. `dump.2026.12` ->
  `dump.2026.json`); appending `.json`/`.edid` to the filename is safer.
- Advise running long scaler backups/flashes under
  `systemd-inhibit --what=sleep:idle` (or acquire an inhibitor) so the host
  does not suspend mid-flash.
