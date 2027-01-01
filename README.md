# msiflash

Cross-platform (Linux & macOS) firmware tool for **MSI MPG QD-OLED** monitors (single static binary on Linux; native IOKit binary on macOS).

- **MSI MPG 272URX QD-OLED** (`mpg272urx`) — live-verified end-to-end across all three subsystems.
- **MSI MPG 322URX QD-OLED** (`mpg322urx`) — **EXPERIMENTAL** for `scaler` and `mcu` writes - untested but ~95% confidence level that it is the same as the 272. All else verified end-to-end. (I don't own that monitor to confirm myself, credit to GeorgePDrizex8 for running tests).

Requires the monitor's USB upstream cable connected to your host (USB 3.0 or USB 2.0, including single-cable USB-C DP Alt Mode). Connected monitors are auto-detected non-intrusively (if multiple supported monitors are attached, `msiflash` shows each unit's model, serial number, and USB port and prompts you to choose, or pass `--serial <sn>`). Operations are read-only by default; every flash command requires explicit confirmation (`FLASH` or `--yes`), and cross-model images are always refused.

## Supported subsystems

| Subsystem | What it flashes | Backup & recovery |
|---|---|---|
| RTD2739 scaler | Inactive A/B firmware slot (56 banks, 3.5 MiB) | Active-slot or full 8 MiB backup; A/B rollback |
| VL817 + VL103R USB-C hub/PD | VL103R primary USB-C PD slot only (hub firmware & Copy B fallback untouched) | Mandatory 256 KiB full-chip backup; rollback from backup |
| NUC1261SE4AE control/lighting MCU | APROM only (LDROM bootloader & CONFIG untouched) | One-way (no APROM read-back); auto-recovers LDROM mode |

## Install

Requires Rust/Cargo and `make`. On Linux, building the static binary also requires static libc (`libc.a`, included in `glibc` on Arch; install `glibc-static` or `libc6-dev` on distros that package it separately). On macOS (Apple Silicon & Intel), `make` builds a native binary against Apple's IOKit frameworks with no extra dependencies.

```sh
make                   # builds binary + bash/zsh/fish completions in target/completions/
make test              # offline spec-vector + engine tests + clippy
sudo make install      # installs binary, shell completions (+ udev rules on Linux)
sudo make uninstall    # removes binary, shell completions (+ udev rules on Linux)
```

On Arch, a `PKGBUILD` is provided (`makepkg -si`). Packagers can override `PREFIX`, `UDEVDIR`, and `DESTDIR` (udev reload is skipped when `DESTDIR` is set). To preview the terminal UI offline without touching hardware, run `make preview`. See [CHANGELOG.md](CHANGELOG.md) for release history.

### Unprivileged access (Linux udev)

On Linux, `sudo make install` and `makepkg -si` install `udev/72-msi-mpg272ux.rules` automatically (no udev setup is needed on macOS). If running the Linux binary without installing, install the rules manually:

```sh
sudo cp udev/72-msi-mpg272ux.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules && sudo udevadm trigger
```

This grants the active seat user (`uaccess`) access to the monitor's HID bridge (`1462:3fa4`, `0416:3f00`) and VL817 hub (`2109:0817`, `2109:2817`). Because those VIA hub IDs are generic, `msiflash` verifies the VL817 chip ID and downstream monitor topology before any Share-SPI access.

## Before you flash

- **Connect the USB upstream cable** to your host (DisplayPort/HDMI alone is not sufficient; USB 3.0 and USB 2.0, including single-cable USB-C DP Alt Mode, are both supported).
- **Prevent host suspend during scaler operations**: run `scaler backup`, `scaler verify --full`, and `scaler flash` under `systemd-inhibit --what=sleep:idle` (Linux) or `caffeinate -i` (macOS).
- **Live EDID verification**: on Linux EDID is read from `/sys/class/drm/*/edid`; on macOS it is queried via `ioreg`. If your OS/adapter does not expose raw EDID, `scaler backup` and `scaler flash` warn clearly and let you proceed at-risk on hardware bank CRCs and HID identity.
- **Expect brief screen blanking during scaler ISP operations**: `scaler info --isp`, `scaler verify`, `scaler backup`, and `scaler flash` enter ISP mode and briefly blank/reset the display. Start from a clean power-cycled monitor and power-cycle afterwards (also reset OSD settings after `scaler flash`).
- **Take one full 8 MiB scaler backup** (`scaler backup --full`, ~18 min) per monitor to archive bank 0, NVRAM/EDID, and factory firmware for worst-case external SPI programmer recovery.
- **Full AC power cycle after `hub flash`**: remove and restore AC power after a USB-C PD update so the VL103R reloads from the updated primary slot.
- **`mcu flash` is one-way**: the NuMicro LDROM bootloader cannot read back existing APROM. Archive a known-good APROM `.bin` before upgrading.

## Usage

Pass `.bin` firmware images extracted from MSI's updater packages or prior `msiflash` backups. Run `msiflash <subsystem> <command> --help` for all flags and accepted image formats.

```sh
# Inspect running firmware (read-only; no screen blanking)
msiflash scaler info
msiflash hub info
msiflash mcu info

# Validate firmware images offline before touching the monitor
msiflash scaler check-image FW.021.bin
msiflash hub check-image pd_0721.bin
msiflash mcu check-image MPG272URX_UART_ALED_M22_V6_1.bin

# Scaler: full archival backup (~18 min), A/B flash (~19 min with auto-backup, ~11-12 min with --backup), and rollback
systemd-inhibit --what=sleep:idle msiflash scaler backup --full
systemd-inhibit --what=sleep:idle msiflash scaler flash FW.021.bin
systemd-inhibit --what=sleep:idle msiflash scaler flash scaler_backup.bin --backup scaler_backup.bin

# USB-C PD: flash primary slot (auto-saves 256 KiB backup; full AC cycle after) and rollback
msiflash hub flash pd_0721.bin
msiflash hub flash hub_backup.bin --backup hub_backup.bin

# Control/lighting MCU: APROM-only update (one-way; auto-recovers LDROM 0416:3F00)
msiflash mcu flash MPG272URX_UART_ALED_M22_V6_1.bin
```

Additional read-only commands: `scaler info --isp` (both A/B slots, live protection/SR & `#WP` registers), `scaler verify <image> [--full]` (fast hardware CRC ~2–5 s or byte-for-byte), `hub backup`, and `mcu ldrom-info` (gated read-only LDROM probe; reboots MCU briefly, no flash writes). Pass `--serial <sn>` (shown by `scaler info`) to any online command to target a specific unit non-interactively when multiple monitors are attached. For `scaler flash`, pass `--from-slot a|b` when rolling back from an 8 MiB dump, or `--no-backup` to skip the pre-flash backup and rely on A/B redundancy (still verifies the live bank-0 partition table and EDID).

<details>
<summary>Example flash output (scaler, USB-C PD, and MCU)</summary>

```text
$ systemd-inhibit --what=sleep:idle msiflash scaler flash FW.021.bin

╭─ Gated Operation · RTD2739 Scaler A/B Flash ──────────────────────────────────────────────────────────────────────╮
│  Model        MSI MPG 272URX QD-OLED                                                                              │
│  Image        FW.021.bin  (56-bank update payload)                                                                │
│  Payload ID   FW.021  ·  MPG272UX OLED  ·  SDC QMC265AA01-D01                                                     │
│  SHA-256      4516c7a405c26d9ddde167672cf5fb593196ec39ec164e7911ff6d975e5e535b                                    │
│  Target       inactive slot (live CA; active slot & bank 0 locked)                                                │
│  Backup       ./scaler_backup_20261225_094500Z.bin  (will auto-save verified active-slot 56-bank backup first)    │
│  Runtime      ~19 min (~7.5 min active-slot backup + ~11–12 min flash) · use `systemd-inhibit --what=sleep:idle`  │
╰───────────────────────────────────────────────────────────────────────────────────────────────────────────────────╯
  Type FLASH to confirm: FLASH
  ▸ Target Slot B (banks 58..113, flag 0x01f304)  ·  saved SR fc/00/20

╭─ RTD2739 Scaler · A/B Update Complete ────────────────────────────╮
│  Model         MSI MPG 272URX QD-OLED                             │
│  Boot Switch   ✓ confirmed (next target: bank 2, flag 0x01e304)   │
│  Running FW    ✓ FW.021 confirmed live                            │
│  Live EDID     ✓ matches baseline                                 │
│  Backup        ./scaler_backup_20261225_094500Z.bin               │
│  Next Step     Reset OSD settings and AC power cycle the monitor  │
╰───────────────────────────────────────────────────────────────────╯
```

```text
$ msiflash hub flash pd_0721.bin

╭─ Gated Operation · VL103R USB-C PD Flash ─────────────────────────────────────────────────────────╮
│  Model        MSI MPG 272URX QD-OLED                                                              │
│  Image        pd_0721.bin  (32 KiB PD slice @0x20000 from 256 KiB image)                          │
│  Payload      10.151.7.33  ·  CRC 0x3211  ✓ valid                                                 │
│  SHA-256      9a1c3f88d2e1b4076e95b7a0c12d84f019a2e8c7f3b5a60d1e2f3a4b5c6d7e8f                    │
│  Target       0x20000..0x27FFF primary PD slot ONLY (VL817 hub & Copy B fallback untouched)       │
│  Backup       ./vl103r_backup_20261225_094500Z.bin  (will auto-save verified 256 KiB dump first)  │
│  Reload       Full AC power cycle required afterwards (no USB soft replug 0xF6)                   │
╰───────────────────────────────────────────────────────────────────────────────────────────────────╯
  Type FLASH to confirm: FLASH

╭─ VL103R · USB-C PD Flash Complete ──────────────────────────────────────────────────────────╮
│  Model         MSI MPG 272URX QD-OLED                                                       │
│  Topology      1462:3fa4 on 2109:2817 Port 4  ·  VL817 USB3 peer OK                         │
│  Primary PD    10.151.6.33  ->  10.151.7.33                                                 │
│  CRC-16/USB    0x3211  ✓ verified byte-for-byte                                             │
│  VL817 Hub     ✓ 0x00000..0x1FFFF unchanged (0 byte diffs)                                  │
│  Fallback PD   ✓ 0x28000..0x2FFFF unchanged (10.151.6.33)                                   │
│  Backup        ./vl103r_backup_20261225_094500Z.bin                                         │
│  Next Step     Perform a full AC power cycle of the monitor so VL103R reloads from 0x20000  │
╰─────────────────────────────────────────────────────────────────────────────────────────────╯
```

```text
$ msiflash mcu flash MPG272URX_UART_ALED_M22_V6_1.bin

╭─ Gated Operation · NUC1261 APROM Flash ────────────────────────────────────────────────╮
│  Model            MSI MPG 272URX QD-OLED                                               │
│  Image            MPG272URX_UART_ALED_M22_V6_1.bin  (63,928 bytes)                     │
│  SHA-256          7c4e91f0a8b3d25e1094c6f8a2b1d0e9f7c6a5b4d3e2f1a0b9c8d7e6f5a4b3c2     │
│  Version          V6.0 (0x60)  →  V6.1 (0x61)                                          │
│  Expected Sum16   0x4c4a                                                               │
│  Scope            APROM only · LDROM & CONFIG0/1 are never modified                    │
│  Warning          ! One-way — LDROM cannot read back APROM; archive current bin first  │
│  Permissions      Requires udev access for 0416:3f00 (udev/72-msi-mpg272ux.rules)      │
╰────────────────────────────────────────────────────────────────────────────────────────╯
  Type FLASH to confirm: FLASH

╭─ NUC1261SE4AE · APROM Update Complete ───────────────────╮
│  Model           MSI MPG 272URX QD-OLED                  │
│  APROM Version   V6.1 (0x61)                             │
│  Checksum        0x4c4a  ✓ matched                       │
│  PDID            0x01205206  ✓ NUC1261SE4AE              │
│  Scaler Bridge   ✓ 0x6E control ACK OK                   │
╰──────────────────────────────────────────────────────────╯
```

</details>

## Safety guarantees

Backups refuse to overwrite existing files, and all HID bridge operations take an advisory `flock` so only one session drives the monitor. Critical hardware sections lock out `SIGINT`/`SIGTERM` (Ctrl-C) so short operations (`info`, `hub flash`, `mcu` LDROM/flash, and scaler `0x6E`/`0x6A` port switches) always finish cleanly rather than stranding the monitor in ISP, LDROM, or debug mode; long read-only scaler operations (`backup`, `verify --full`) exit ISP cleanly on interrupt, and `scaler flash` pauses between banks to warn and ask for confirmation before restoring write-protection and aborting. Exact register maps, address tables, and test vectors live in `docs/`.

### Scaler (`scaler flash`)

- Validates the payload header for the detected monitor model/panel offline (refusing cross-model images) and cross-checks live inactive-slot metadata against bank 0's partition table.
- Auto-saves a verified active-slot backup and live EDID before erasing (or reuses a verified `--backup`; skippable with `--no-backup`).
- Hard-blocks writes to bank 0, the active slot, and reserved/NVRAM banks.
- Erases and programs with per-bank hardware CRC **and** full 64 KiB byte-for-byte read-back, with no automatic retries.
- Commits the A/B boot flag only after all 56 banks pass, and saves/restores flash write-protection on both success and error paths.

### USB-C hub/PD (`hub flash`)

- Confirms USB hub topology, VL817 chip identity, SPI flash JEDEC ID, and a valid live Copy B fallback before any erase.
- Requires a verified 256 KiB full-chip backup before erasing (auto-saved or reused via `--backup`).
- Restricts all erases and writes to the primary PD slot (`0x20000–0x27FFF`); VL817 hub firmware and Copy B fallback are unaddressable, and chip-erase/soft-replug commands are not used.
- Verifies erased sectors are blank, reads back every programmed chunk, and runs a full post-write comparison confirming primary PD matches and hub/fallback regions have zero byte differences.

### Control/lighting MCU (`mcu flash`)

- Validates image size, Cortex-M0 vectors, model marker, and USB descriptor offline before entering LDROM.
- Verifies device identity and LDROM-boot/data-flash configuration in hardware; never modifies LDROM or CONFIG words.
- Verifies per-packet and whole-image checksums, then checks post-boot firmware version, checksum, and scaler-bridge communication.

## Development & AI Disclosure

- **Author & Maintainer**: Joseph Woodruff `<sectoidman@a7m2.me>`
- **Clean-room implementation**: developed with AI assistance (**Qwen4-Max** and **Gemini Neon**) strictly from the sanitized protocol specifications and test vectors in `docs/`, with no vendor binaries, dumps, or reverse-engineered code exposed to the implementation agents.
- **Protocol documentation**: AI models were also extensively used by the reverse-engineering team during protocol analysis and documentation to produce `docs/`.
- **Review & verification**: the maintainer directs architecture, safety gates, code review, and hardware testing on the target monitor.

## License

Copyright © 2026 Joseph Woodruff `<sectoidman@a7m2.me>`.

Licensed under the **GNU General Public License v3.0 or later** (`GPL-3.0-or-later`). See [LICENSE](LICENSE) for the full text.
