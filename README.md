# msiflash

Clean-room Linux firmware tool for the **MSI MPG 272UX OLED** monitor.
Single static Rust binary, read-only by default, every write path gated.

Implemented **solely** from the reverse-engineering team's sanitized handoff
in `docs/` (HANDOFF.md, the three in-scope protocol guides, and
test-vectors.json). No vendor packages, extracted binaries, dumps, or
proprietary implementation artifacts were consulted or imported. Details
marked OPEN in the spec are refused, never guessed.

## Subsystems

| Subsystem | Commands | Notes |
|---|---|---|
| RTD2739 scaler (8 MiB GD25Q64C, dual-slot A/B) | `scaler backup`, `scaler inspect`, `scaler flash` | Full §8-validated backup; gated inactive-slot A/B update per spec §11 |
| VL817 + VL103R Share-SPI (256 KiB) | `hub backup`, `hub info`, `hub check-image` | **Read-only.** VL103R PD updates are delegated to **fwupd** (VIA Labs plugin); this tool provides the verified backup and image pre-validation that must precede any fwupd write. The VL817 hub region `0x00000–0x1FFFF` is never written. |
| NUC1261SE4AE control/ALED/UART MCU | `mcu info`, `mcu ldrom-info`, `mcu flash` | APROM-only updates; LDROM and CONFIG0/CONFIG1 are never modified |

Out of scope (per handoff): Mystic Light RGB (upstream OpenRGB), ordinary
OSD/DDC-CI controls (ddcutil), back-panel joystick MCU.

## Build

```sh
cargo test                                    # offline spec-vector + engine tests
RUSTFLAGS="-C target-feature=+crt-static" \
  cargo build --release --target x86_64-unknown-linux-gnu
# binary: target/x86_64-unknown-linux-gnu/release/msiflash (statically linked)
```

Dependencies: `nusb` (pure-Rust USB control transfers), `clap`, `sha2`, `crc`,
`serde_json`, `libc`, `indicatif`, `console`. The hidraw transport is
hand-rolled over libc (open/poll/read/write + sysfs enumeration) for exact spec
timeout semantics.

## Unprivileged access (udev)

```sh
sudo cp udev/72-msi-mpg272ux.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules && sudo udevadm trigger
```

Grants the active seat user access to the NUC1261 HID bridge (`1462:3fa4`,
`0416:3f00`) and the VL817 hub control endpoints (`2109:0817`/`2109:2817`).
Because those VIA VID:PIDs are generic, msiflash additionally verifies the
VL817 chip registers (`0xF88E==0x38`, `0xF88F==0x35`) and the downstream
topology (`1462:3FA4` on `2109:2817` Port 4) before any Share-SPI access.

## Usage

```sh
systemd-inhibit --what=sleep:idle msiflash scaler backup scaler.bin
                                      # 8 MiB dump + scaler.bin.json + scaler.bin.edid (~18 min)
msiflash scaler inspect               # live CA query, bank-0 A/B table, slot flags (enters ISP; may briefly reset display)
systemd-inhibit --what=sleep:idle msiflash scaler flash FW.021.bin --backup scaler.bin
                                      # gated: type FLASH at the prompt (or --yes); ~11-12 min

msiflash hub backup hub.bin           # 256 KiB dump + hub.bin.json sidecar
msiflash hub info                     # chip ID, RDSR, headers, PD versions/CRCs
msiflash hub check-image pd_0721.bin  # offline VL103R image validation for fwupd

msiflash mcu info                     # APROM/LDROM versions, checksum, PDID
msiflash mcu ldrom-info               # read-only LDROM round-trip (reboots MCU, no flash writes)
msiflash mcu flash MPG272URX_UART_ALED_M22_V6_1.bin
                                      # also auto-recovers if already in LDROM (0416:3f00)
```

Backups refuse to overwrite existing files. Every dump gets a SHA-256 and a
machine-readable JSON sidecar (`<dump>.json`) recording each validation check;
a dump is only labelled a validated rollback image when every spec check
passes. All `1462:3FA4` operations take an advisory `flock`
(`$XDG_RUNTIME_DIR/msiflash-1462-3fa4.lock`, fallback
`/tmp/msiflash-<uid>-1462-3fa4.lock`, mode `0600`) so only one session drives
the monitor. Run long scaler backups/flashes under `systemd-inhibit
--what=sleep:idle` so the host does not suspend mid-operation.

### Write gates

- **scaler flash**: explicit operator confirmation for the exact image;
  verified 8 MiB backup + baseline EDID (hash-checked sidecar); live `CA 02` /
  `CA 04` must match the inactive slot in bank 0's partition table; hard
  address blocklists (bank 0, active slot, banks 123/125/127); descending
  56-bank erase/program with hardware range CRC **and** full 64 KiB
  byte-for-byte read-back per bank; 5-byte flag commit only after all banks
  pass; `#WP` and status-register save/restore on success **and** error
  paths; post-reset boot-switch and EDID verification. No automatic retries
  on erase/program.
- **mcu flash**: offline image validation (size ≤ 129,024 B, Cortex-M0
  SP/Reset vectors, `"Inde"`+`0xAF` model marker, `1462:3FA4` descriptor);
  PDID `0x01205206` in both APROM and LDROM; CONFIG0 LDROM-boot + data-flash
  layout checks; per-packet 16-bit checksum and packet-number verification;
  device-reported sum16 cross-check; post-boot version/checksum/PDID and
  scaler-bridge verification. **One-way**: LDROM cannot read back APROM —
  archive the previous version's bin before upgrading.
- **hub**: no write path exists in this tool. Use fwupd for VL103R updates,
  after `hub backup` (both hub copies and both PD copies verified) and
  `hub check-image`. Never erase `0x00000–0x1FFFF`; a valid fallback at
  `0x28000–0x2FFFF` must be confirmed first. After a PD update, perform a
  full AC power cycle (hub soft replug does not reset the VL103R).

## Bring-up status (handoff §4 stages)

1. **Offline unit tests** — implemented and passing (`cargo test`): every
   computable vector in `docs/test-vectors.json` (CRC-8, CRC-16/USB, DDC/CI
   checksum, bank-0 A/B table, CA replies, 5-report `0x70` headers, SPI
   address encoding, LDROM framing/checksums, APROM query parsing), plus
   framing edge cases, NACK/timeout/malformed injection, whitelist refusal
   proofs, backup-mode no-write proof, address guards, and gated write
   flows against a scripted mock HID. Vectors that require the live flash
   contents (e.g. the 32 KiB PD image CRCs `0x6446`/`0x3211`) are checked at
   runtime against the real device, not offline.
2. **Read-only hardware verification** — implemented (`scaler backup`,
   `hub backup`, `mcu info` / `mcu ldrom-info`); pending operator-confirmed
   live runs on the target.
3. **Gated writes** — implemented (`scaler flash`, `mcu flash`); pending
   operator-confirmed live runs. The handoff records these sequences as
   live-confirmed by the RE team; this implementation has not yet been
   exercised on hardware.

Live runs change runtime controller state even when read-only (`scaler inspect`
and `scaler backup` briefly halt the RTD2739 scaler MCU in ISP mode, which may
cause the monitor to briefly blank or reset); run them deliberately, on a clean
power-cycled target, and power-cycle after ISP sessions per spec §13.