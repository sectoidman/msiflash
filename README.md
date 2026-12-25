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
| VL817 + VL103R Share-SPI (256 KiB) | `hub backup`, `hub info`, `hub check-image`, `hub flash` | Full 256 KiB backup + gated VL103R primary-slot update (`0x20000–0x27FFF` only). VL817 hub (`0x00000–0x1FFFF`), Copy B fallback (`0x28000–0x2FFFF`), chip erase (`0xC7`), and soft replug (`0xF6`) are hard-blocked. |
| NUC1261SE4AE control/ALED/UART MCU | `mcu info`, `mcu ldrom-info`, `mcu flash` | APROM-only updates; LDROM and CONFIG0/CONFIG1 are never modified |

Out of scope (per handoff): Mystic Light RGB (upstream OpenRGB), ordinary
OSD/DDC-CI controls (ddcutil), back-panel joystick MCU.

## Build

```sh
cargo test                                    # offline spec-vector + engine tests
cargo run --example ui_preview                # offline UI preview (not built into release binary)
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
systemd-inhibit --what=sleep:idle msiflash scaler backup [scaler.bin]
                                      # 8 MiB dump + .json + .edid (default: scaler_backup_<UTC>.bin; ~18 min)
msiflash scaler inspect               # live running FW & dual-slot status (non-intrusive; no screen reset)
msiflash scaler inspect --isp         # also enter ISP to read bank-0 table, flags & both Slot A/B FW (briefly resets screen)
systemd-inhibit --what=sleep:idle msiflash scaler flash FW.021.bin
                                      # gated: auto-saves verified 8 MiB backup first (~30 min), or pass --backup <existing> (~11-12 min)

msiflash hub backup [hub.bin]         # full 256 KiB Share-SPI dump (default: vl103r_backup_<UTC>.bin)
msiflash hub info                     # chip ID, RDSR, headers, primary (0x20000) & fallback (0x28000) PD versions
msiflash hub check-image pd_0721.bin  # offline validation (32 KiB PD slot, MSI 256 KiB image, or hub backup)
msiflash hub flash pd_0721.bin        # gated: auto-saves verified 256 KiB backup, flashes primary PD only; AC cycle after
msiflash hub flash hub.bin --backup hub.bin
                                      # roll back primary PD from a pre-update backup (or reuse existing backup)

msiflash mcu info                     # APROM/LDROM versions, checksum, PDID
msiflash mcu ldrom-info               # read-only LDROM round-trip (type BOOT or --yes; reboots MCU, no flash writes)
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
  offline `+0x00F800` payload header check (`MPG272UX OLED`,
  `SDC QMC265AA01-D01`, optional model index `0xAF`); verified 8 MiB backup +
  baseline EDID (hash-checked sidecar); live `CA 02` / `CA 04` must match the
  inactive slot in bank 0's partition table; hard address blocklists (bank 0,
  active slot, banks 123/125/127); descending 56-bank erase/program with
  hardware range CRC **and** full 64 KiB byte-for-byte read-back per bank;
  5-byte flag commit only after all banks pass; `#WP` and status-register
  save/restore on success **and** error paths; post-reset boot-switch, running
  FW, and EDID verification. No automatic retries on erase/program. Even though
  A/B dual-slot protects against a mid-flash power loss, `scaler flash` requires
  a verified 8 MiB `--backup` once per monitor (reusable across future updates)
  to preserve unarchived factory firmware, unit-specific bank-0/NVRAM/EDID
  data, and a full external-programmer rollback image per spec §11.
- **mcu flash**: offline image validation (size ≤ 129,024 B, Cortex-M0
  SP/Reset vectors, `"Inde"`+`0xAF` model marker, `1462:3FA4` descriptor);
  PDID `0x01205206` in both APROM and LDROM; CONFIG0 LDROM-boot + data-flash
  layout checks; per-packet 16-bit checksum and packet-number verification;
  device-reported sum16 cross-check; post-boot version/checksum/PDID and
  scaler-bridge verification. **One-way**: LDROM cannot read back APROM —
  archive the previous version's bin before upgrading.
- **hub flash**: explicit operator confirmation (`FLASH` or `--yes`);
  verified 256 KiB Share-SPI backup (hash-checked validated sidecar);
  xHCI peer-symlink topology + VL817 chip ID (`0x38`/`0x35`) + GD25Q20C JEDEC
  (`C8 40`); live Copy B fallback (`0x28000–0x2FFFF`) CRC-16 + board-tag
  verification before any erase; hard transport fence restricting all erases
  and writes strictly to `0x20000–0x27FFF` (VL817 hub `0x00000–0x1FFFF`,
  fallback `0x28000–0x2FFFF`, chip erase `0xC7`, and soft replug `0xF6` are
  unaddressable/absent); 4 KiB sector erase + all-`0xFF` read-back; 64 B chunk
  programming with chunks `1..511` first and chunk `0` last + per-chunk
  read-back; full post-write byte verification confirming primary PD matches
  and both VL817 hub and Copy B fallback have 0 byte differences (followed by
  a full AC power cycle so VL103R reloads from `0x20000`).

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
3. **Gated writes** — implemented (`scaler flash`, `hub flash`, `mcu flash`); pending
   operator-confirmed live runs. The handoff records these sequences as
   live-confirmed by the RE team; this implementation has not yet been
   exercised on hardware.

Live runs that enter ISP change runtime controller state even when read-only
(`scaler inspect` uses a non-intrusive live query by default; `scaler inspect --isp`
reads 146 B in ISP and may briefly reset the screen, while `scaler backup`
holds ISP mode for ~18 min); run ISP operations deliberately, on a clean
power-cycled target, and power-cycle after long ISP sessions per spec §13.