# msiflash

Clean-room Linux firmware tool for the **MSI MPG 272UX OLED** monitor.
Single static Rust binary.

Implemented using clean-room methods, with the data provided
in `docs/` (HANDOFF.md, the three in-scope protocol guides, and
test-vectors.json). No vendor packages, extracted binaries, dumps, or
proprietary implementation artifacts were consulted or imported.

## Subsystems

| Subsystem | Commands | Notes |
|---|---|---|
| RTD2739 scaler (8 MiB GD25Q64C, dual-slot A/B) | `scaler info`, `scaler backup`, `scaler check-image`, `scaler verify`, `scaler flash` | Active-slot (56-bank) or `--full` (8 MiB) backup; fast CRC / `--full` verify; A/B flash & rollback |
| VL817 + VL103R Share-SPI (256 KiB) | `hub info`, `hub backup`, `hub check-image`, `hub flash` | Full 256 KiB backup + VL103R primary-slot update (`0x20000–0x27FFF` only). VL817 hub (`0x00000–0x1FFFF`), Copy B fallback (`0x28000–0x2FFFF`), chip erase (`0xC7`), and soft replug (`0xF6`) are not touched. |
| NUC1261SE4AE control/ALED/UART MCU | `mcu info`, `mcu ldrom-info`, `mcu check-image`, `mcu flash` | APROM-only updates; LDROM and CONFIG0/CONFIG1 are not touched. |

## Build & Install

```sh
make                                          # static release binary (target/x86_64-unknown-linux-gnu/release/msiflash)
make test                                     # offline spec-vector + engine tests + clippy
make preview                                  # offline UI preview
sudo make install                             # installs /usr/local/bin/msiflash + /etc/udev/rules.d/72-msi-mpg272ux.rules
sudo make uninstall
```

Packagers can override `PREFIX=/usr UDEVDIR=/usr/lib/udev/rules.d DESTDIR=<stage>` (udev reload is skipped when `DESTDIR` is set). On Arch, a `PKGBUILD` is also provided (`makepkg -si`, which installs `/usr/bin/msiflash` and `/usr/lib/udev/rules.d/72-msi-mpg272ux.rules` with pacman's udev reload hook).

Dependencies: `nusb` (pure-Rust USB control transfers), `clap`, `sha2`, `crc`,
`serde_json`, `libc`, `indicatif`, `console`. The hidraw transport is
hand-rolled using libc (open/poll/read/write + sysfs enumeration) to match the documented
timeout semantics exactly.

## Unprivileged access (udev)

`sudo make install` installs `udev/72-msi-mpg272ux.rules` automatically, or install it standalone:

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
msiflash scaler info                  # live running FW & dual-slot status (non-intrusive; no screen blank/reset)
msiflash scaler info --isp            # also enter ISP to read bank-0 table, flags & both Slot A/B FW (briefly blanks screen)
systemd-inhibit --what=sleep:idle msiflash scaler backup [scaler.bin] [--full]
                                      # active-slot 56-bank backup (~7.5 min, manufacturer format) or --full 8 MiB (~18 min)
msiflash scaler check-image FW.021.bin # offline validation of a 56-bank image or 8 MiB backup dump
msiflash scaler verify FW.021.bin [--full] [--slot a|b]
                                      # verify live flash against image (fast hardware CRCs ~2-5 s, or --full byte-for-byte; briefly blanks screen)
systemd-inhibit --what=sleep:idle msiflash scaler flash FW.021.bin
                                      # gated: auto-saves active-slot backup first (~19 min); pass --backup <existing> or --no-backup (~11-12 min)
systemd-inhibit --what=sleep:idle msiflash scaler flash scaler.bin --backup scaler.bin [--from-slot a|b]
                                      # roll back from a 56-bank active-slot backup or 8 MiB dump

msiflash hub info                     # chip ID, RDSR, headers, primary (0x20000) & fallback (0x28000) PD versions
msiflash hub backup [hub.bin]         # full 256 KiB Share-SPI dump (default: ./vl103r_backup_<UTC>.bin)
msiflash hub check-image pd_0721.bin  # offline validation (32 KiB PD slot, MSI 256 KiB combined image, or hub backup)
msiflash hub flash pd_0721.bin        # gated: auto-saves verified 256 KiB backup, flashes primary PD only; AC cycle after
msiflash hub flash hub.bin --backup hub.bin
                                      # roll back primary PD from a pre-update backup (or reuse existing backup)

msiflash mcu info                     # APROM/LDROM version, board tag, APROM checksum, and PDID
msiflash mcu ldrom-info               # gated read-only LDROM probe (type BOOT or --yes; reboots MCU, no flash writes)
msiflash mcu check-image MPG272URX_UART_ALED_M22_V6_1.bin
                                      # offline validation of an APROM image (size, vectors, model marker, USB descriptor)
msiflash mcu flash MPG272URX_UART_ALED_M22_V6_1.bin
                                      # gated APROM-only update (one-way; auto-recovers if already in LDROM 0416:3F00)
```

Backups refuse to overwrite existing files. Every dump gets a
machine-readable JSON sidecar (`<dump>.json`) recording each validation check;
a dump is only labelled a validated rollback image when every integrity check
passes. All `1462:3FA4` operations take an advisory `flock`
(`$XDG_RUNTIME_DIR/msiflash-1462-3fa4.lock`, fallback
`/tmp/msiflash-<uid>-1462-3fa4.lock`, mode `0600`) so only one session drives
the monitor. Run long scaler backups/verifies/flashes under `systemd-inhibit
--what=sleep:idle` so the host does not suspend mid-operation.

### Write gates

- **scaler flash**: explicit operator confirmation (`FLASH` or `--yes`);
  offline `+0x00F800` payload header check (`MPG272UX OLED`,
  `SDC QMC265AA01-D01`, optional model index `0xAF`); auto-saves a verified
  active-slot 56-bank backup + live EDID by default (or accepts an existing
  verified 56-bank or 8 MiB `--backup`; `--no-backup` skips backup and relies
  on A/B redundancy while still checking live bank-0 table & EDID); live
  `CA 02` / `CA 04` must match the inactive slot in bank 0's partition table;
  hard address blocklists (bank 0, active slot, banks 123/125/127); descending
  56-bank erase/program with hardware range CRC **and** full 64 KiB
  byte-for-byte read-back per bank; 5-byte flag commit only after all banks
  pass; `#WP` and status-register save/restore on success **and** error paths;
  post-reset boot-switch, running FW, and EDID verification. No automatic
  retries on erase/program. Taking at least one full `--full` 8 MiB backup per
  monitor is still recommended to archive bank 0, NVRAM/EDID, and factory
  firmware for external SPI programmer recovery.
- **hub flash**: explicit operator confirmation (`FLASH` or `--yes`);
  auto-saves a verified 256 KiB Share-SPI backup by default (or reuses an
  existing verified `--backup`); xHCI peer-symlink topology + VL817 chip ID
  (`0x38`/`0x35`) + GD25Q20C JEDEC (`C8 40`); live Copy B fallback
  (`0x28000–0x2FFFF`) CRC-16 + board-tag verification before any erase; hard
  transport fence restricting all erases and writes strictly to
  `0x20000–0x27FFF` (VL817 hub `0x00000–0x1FFFF`, fallback `0x28000–0x2FFFF`,
  chip erase `0xC7`, and soft replug `0xF6` are unaddressable/absent); 4 KiB
  sector erase + all-`0xFF` read-back; 64 B chunk programming with chunks
  `1..511` first and chunk `0` last + per-chunk read-back; full post-write
  byte verification confirming primary PD matches and both VL817 hub and
  Copy B fallback have 0 byte differences (followed by a full AC power cycle
  so VL103R reloads from `0x20000`).
- **mcu flash**: explicit operator confirmation (`FLASH` or `--yes`); offline
  image validation (size ≤ 129,024 B, Cortex-M0 SP/Reset vectors,
  `"Inde"`+`0xAF` model marker, `1462:3FA4` descriptor); PDID `0x01205206` in
  both APROM and LDROM; CONFIG0 LDROM-boot + data-flash layout checks;
  per-packet 16-bit checksum and packet-number verification; device-reported
  sum16 cross-check; post-boot version/checksum/PDID and scaler-bridge
  verification. **One-way**: LDROM cannot read back APROM — archive a
  known-good APROM binary before upgrading.

Live runs that enter ISP change runtime controller state even when read-only
(`scaler info` uses a non-intrusive live query by default with no screen
blanking; `scaler info --isp`, `scaler verify`, and `scaler backup` enter ISP
mode and briefly blank/reset the screen — ~146 B for `info --isp`, ~2–5 s for
fast `verify`, ~7.5 min for active-slot `backup`/`verify --full`, or ~18 min
for full 8 MiB `backup --full`/`verify --full`). Run ISP operations on a clean
power-cycled target, and power-cycle after long ISP sessions.

## Development & AI Disclosure

- **Author & Maintainer**: Joseph Woodruff `<sectoidman@a7m2.me>`
- **Clean-room implementation**: developed with AI assistance (**Qwen4-Max**
  and **Gemini Neon**) strictly from the sanitized protocol specifications and
  test vectors in `docs/`, with no vendor binaries, dumps, or reverse-engineered
  code exposed to the implementation agents.
- **Protocol documentation**: AI models were also extensively used by the
  reverse-engineering team during protocol analysis and documentation to
  produce `docs/`.
- **Review & verification**: the maintainer directs architecture, safety gates,
  code review, and hardware testing on the target monitor.

## License

Copyright © 2026 Joseph Woodruff `<sectoidman@a7m2.me>`.

Licensed under the **GNU General Public License v3.0 or later**
(`GPL-3.0-or-later`). See [LICENSE](LICENSE) for the full text.
