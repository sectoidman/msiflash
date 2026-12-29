# MSI MPG 272UX — clean-room control / ALED / UART MCU protocol guide

**Audience:** an implementation team working only from this protocol guide,
public microcontroller documentation, public firmware images, and measurements
from its own monitor.
**Purpose:** describe the externally visible USB-HID control queries,
bootloader entry, image validation, and Nuvoton NuMicro USB-HID ISP protocol
for the monitor's NUC1261 ARM Cortex-M0 control / ALED / UART bridge MCU
(`1462:3FA4`).
**Status:** binary format, live APROM queries (`0xB0`, `0xB2`), live LDROM
round-trip (`0xA0` -> `0416:3F00` -> `CONFIG0`/`CONFIG1`), and full end-to-end
APROM-only update (`V6.0` `0x60` -> `V6.1` `0x61`, 63,928 B / 1,142 packets in
4.9 s, checksum `0x4C4A`) all confirmed live on hardware.

> **Clean-room distribution rule**
>
> This document is self-contained and limited to externally visible USB-HID
> packets, binary image formats, public Nuvoton NuMicro ISP wire framing, and
> safety requirements. Do not supplement it with details or references tied to
> proprietary implementations.

## 1. Architecture and critical safety boundary

The public firmware package named `MPG272URX_UART_ALED_M22_V6_1.bin`
(63,928 bytes) is **not** a separate panel-side UART-only chip; it is the
**APROM application firmware of the monitor's main Nuvoton NUC1261 USB-HID
MCU (`1462:3FA4`)**. That single Cortex-M0 microcontroller provides:

- USB Interface 0 (HID, 64-byte IN/OUT):
  - Report ID `0x01`: MCU status/version queries, lighting/ALED control, and
    bootloader entry;
  - Report ID `0x05`: I²C-over-HID tunnel to the RTD2739 scaler (see
    `docs/protocols/rtd2739-isp.md`);
  - Feature reports `0x11` (256 B), `0x72` (167 B), `0x30` (263 B).
- USB Interface 1 (Mass Storage, class `08:06:50`): read-only virtual FAT12
  volume (`Autorun.inf`, `MSI Gaming Intelligence.url`, `Readme.txt`).
- USB Interface 2 (HID, 8-byte IN): auxiliary control function.
- Internal UART link to the RTD2739 scaler (OLED Care / OSD events) and ARGB
  LED (`ALED`) lighting control.

### Critical risk

Because this MCU **is** `1462:3FA4`, a corrupted APROM flash disables normal
USB access to the RTD2739 scaler ISP tunnel as well as lighting/OSD control.
Recovery depends on the Nuvoton NUC1261's separate, immutable 4 KiB **LDROM
USB-HID bootloader** (`0416:3F00`).

Non-negotiable rules:
1. Never erase or modify **LDROM** or flash configuration words (`CONFIG0`,
   `CONFIG1`) during a consumer APROM update.
2. Validate the APROM binary header, model marker, ARM Cortex-M0 vector table,
   and size (`<= 129,024` bytes = `0x1F800`, below the live `CONFIG1` Data
   Flash base on `NUC1261SE4AE`) before sending bootloader entry.
3. Confirm the read-only APROM queries (`0xB0`, `0xB2`) live on hardware before
   building or authorizing any write workflow.

## 2. APROM image format (CONFIRMED from public V6.1 image)

Properties observed in `MPG272URX_UART_ALED_M22_V6_1.bin` (`63,928` bytes =
`0xF9B8`, fits inside the `NUC1261SE4AE` 128 KiB APROM; 20 KiB SRAM
`0x20000000–0x20005000`, 4 KiB LDROM):

| Offset | Content | Verification rule |
|---:|---|---|
| `0x0000` | `0x20001D80` (`u32le`) | Initial Cortex-M0 stack pointer (must lie in SRAM `0x20000000–0x20005000`) |
| `0x0004` | `0x000000E1` (`u32le`) | Thumb Reset_Handler (bit 0 set, address within APROM) |
| `0x0008–0x003F` | Cortex-M0 exception vectors | Thumb addresses (bit 0 set when non-zero) |
| `0x00C0` | `49 6E 64 65 AF 00 00 00 61 00 00 00` | ASCII `"Inde"` + 1-byte model index (`0xAF`) + `0x00 00 00` + version byte (`0x61` = V6.1) |
| `0x8590` | 134-byte HID Report Descriptor | Matches Interface 0 report IDs `0x01, 0x02, 0x04, 0x05, 0x11, 0x72, 0x30` |
| `0x89DB` | 18-byte USB Device Descriptor | `VID = 0x1462`, `PID = 0x3FA4`, `bcdDevice = 0x0002` |
| `0x89FF` | UTF-16LE product string | `"MSI Monitor MPG 272URX QD-OLED"` |
| `0x8A41` | UTF-16LE serial string | `"A02025091502"` (running unit reports `"A02024112201"`) |
| `0xF984` | Tail identity strings | `"MSI\0"`, `"Optix Driver\0"`, `"1.00"` |

Model-index validation scans the binary for the 4-byte ASCII signature `"Inde"`
(`0x49 0x6E 0x64 0x65`) and requires the immediately following byte to match
the target monitor's model index (`0xAF` for MPG 272UX / 272URX OLED).

## 3. APROM-mode HID protocol (`1462:3FA4`, Interface 0, Report ID `0x01`)

All commands in APROM mode use **64-byte HID interrupt OUT/IN reports** on
Interface 0 with **byte 0 = Report ID `0x01`** and a 63-byte payload in bytes
`1..63` (timeout 1000 ms).

### 3.1 Read-only queries (CONFIRMED live on hardware)

| Query | 64-byte OUT report (`byte[0..63]`) | Response fields in 64-byte IN report (`r[0] == 0x01`, `r[1] == 0x5A`) | Observed on target |
|---|---|---|---|
| APROM/LDROM version & APROM checksum | `01 B0 FF FF ... FF` (62 × `0xFF`) | `r[2]` = APROM version (`u8`); `r[3]` = board tag (`0x22` = M22); `r[4]` = LDROM version (`u8`); `r[9..12]` = APROM checksum (`u32be`) | `01 5A 60 22 15 00 00 D9 26 00 00 05 94 01 02 ...` (APROM `0x60` = V6.0, LDROM `0x15`, checksum `0x00000594`) |
| MCU Part Number (PDID) | `01 B2 FF FF ... FF` (62 × `0xFF`) | `r[2..5]` = MCU Part Number / PDID (`u32be`) | `01 5A 01 20 52 06 FF ...` (PDID `0x01205206` = `NUC1261SE4AE`) |

Running unit reports APROM `0x60` (V6.0, serial `A02024112201`), one minor
revision behind the public V6.1 image (`0x61`, serial `A02025091502`). Live
EDID remained byte-unchanged before and after both queries.

### 3.2 Enter LDROM bootloader (CONFIRMED live on hardware)

| Action | 64-byte OUT report (`byte[0..63]`) | Observed behavior |
|---|---|---|
| Reboot to LDROM ISP | `01 A0 00 00 ... 00` (62 × `0x00`) | Wait ~1.5–2.0 s; `1462:3FA4` disconnects and re-enumerates as `0416:3F00` (`hidraw`, Interface 0) with DisplayPort video unaffected |

Do not send `0xA0` unless `0416:3F00` device access permissions (`udev`) are
configured.

## 4. LDROM bootloader protocol (`0416:3F00`, Nuvoton NuMicro USB-HID ISP)

In LDROM bootloader mode the MCU enumerates as standard Nuvoton USB-HID ISP
(`VID 0x0416`, `PID 0x3F00`, unnumbered 64-byte interrupt IN/OUT reports,
Report ID `0x00`). On Linux `hidraw`, prepend one `0x00` Report ID byte (write
65 bytes: `[0x00] + pkt64`); `read()` returns the 64-byte device reply without
a leading `0x00` (**CONFIRMED LIVE**).

### 4.1 Packet framing

Every host-to-device packet is 64 bytes (prefixed with Report ID `0x00` where
required by the OS HID API):

```text
bytes 0..3:  command_id   (u32le)
bytes 4..7:  packet_num   (u32le; starts at 1, increments by 2 per exchange)
bytes 8..63: payload      (up to 56 bytes, zero-padded)
```

Every device-to-host response is 64 bytes:

```text
bytes 0..1:  checksum     (u16le = sum(host_packet[0..63]) & 0xFFFF)
bytes 2..3:  reserved     (0x0000)
bytes 4..7:  packet_num   (u32le == host packet_num + 1)
bytes 8..63: response data
```

Verify both the 16-bit additive byte-sum checksum and `resp.packet_num == req.packet_num + 1`
on every exchange. On mismatch, issue `CMD_RESEND_PACKET` (`0xFF`) or abort.

Worked framing self-test examples:
- `CMD_CONNECT` (`cmd = 0x000000AE`, `packet_num = 1`, 56 zero payload bytes):
  `AE 00 00 00  01 00 00 00  00 00 ... 00` (64 bytes).
  Expected response bytes `0..1` = `AF 00` (`u16le 0x00AF = 0xAE + 0x01`),
  bytes `4..7` = `02 00 00 00` (`packet_num = 2`).
- `CMD_SYNC_PACKNO` (`cmd = 0x000000A4`, `packet_num = 3`, payload `u32le 3` + 52 zeros):
  `A4 00 00 00  03 00 00 00  03 00 00 00  00 ... 00` (64 bytes).
  Expected response bytes `0..1` = `AA 00` (`u16le 0x00AA = 0xA4 + 3 + 3`),
  bytes `4..7` = `04 00 00 00` (`packet_num = 4`).

### 4.2 Command opcodes (standard NuMicro ISP)

| Opcode (`u32le`) | Name | Request payload (`bytes 8..63`) | Response (`bytes 8..`) |
|---:|---|---|---|
| `0x000000AE` | `CMD_CONNECT` | empty | Handshake ACK (syncs session) |
| `0x000000A4` | `CMD_SYNC_PACKNO` | `u32le packet_num` | Echoed sync |
| `0x000000A6` | `CMD_GET_FWVER` | empty | `u8` LDROM ISP firmware version at byte 8 |
| `0x000000B1` | `CMD_GET_DEVICEID` | empty | `u32le` NUC1261 PDID at bytes 8..11 |
| `0x000000A2` | `CMD_READ_CONFIG` | empty | `u32le CONFIG0` (bytes 8..11), `u32le CONFIG1` (bytes 12..15) |
| `0x000000A3` | `CMD_ERASE_ALL` | empty | Erase status (optional; `CMD_UPDATE_APROM` erases target pages) |
| `0x000000A0` | `CMD_UPDATE_APROM` | `u32le start_addr (0)`, `u32le total_len`, first 48 B of APROM | ACK after erase + first 48 B written |
| `0x00000000` | Continuation packet | next up to 56 B of APROM | ACK per packet |
| `0x000000AB` | `CMD_RUN_APROM` | empty | Reboots MCU into APROM (`1462:3FA4`); no response expected |
| `0x000000AD` | `CMD_RUN_LDROM` | empty | Reboots MCU into LDROM (`0416:3F00`) |
| `0x000000AF` | `CMD_DISCONNECT` | empty | Cleanly closes ISP session |
| `0x000000FF` | `CMD_RESEND_PACKET` | empty | Requests retry of previous packet |

### 4.2a Live read-only LDROM round-trip results (CONFIRMED on target)

Executed on `1462:3FA4` -> `0416:3F00` -> `1462:3FA4` (`2026-12-24`, zero flash
writes, EDID unchanged, DisplayPort unaffected):
- `CMD_CONNECT (0xAE, packno=1)` -> checksum `0x00AF` matched, `packno=2`.
- `CMD_SYNC_PACKNO (0xA4, packno=3)` -> checksum `0x00AA` matched, `packno=4`.
- `CMD_GET_FWVER (0xA6, packno=5)` -> `0x15` (matches APROM `0xB0` byte 4).
- `CMD_GET_DEVICEID (0xB1, packno=7)` -> `0x01205206` (`NUC1261SE4AE`).
- `CMD_READ_CONFIG (0xA2, packno=9)` -> **`CONFIG0 = 0xFFFFFB7E`**,
  **`CONFIG1 = 0x0001F800`**:
  - `CONFIG0` bits `7:6` (`CBS[1:0]`) = `01` (**Boot from LDROM** — confirms
    cold-boot LDROM recovery is hardware-enabled on AC power cycle);
  - `CONFIG0` bit `0` (`DFEN`) = `0` (Data Flash enabled at `CONFIG1 =
    0x0001F800`, leaving `0x00000–0x1F7FF` = 126 KiB / 129,024 B for APROM);
  - `CONFIG0` bit `1` (`LOCK`) = `1` (unlocked).
- `CMD_RUN_APROM (0xAB, packno=11)` -> cleanly re-enumerated `1462:3FA4`;
  `0xB0`/`0xB2` and scaler `0x6E` ACK (`1`) verified immediately after return.

### 4.3 APROM-only update flow (CONFIRMED LIVE on target)

Live validation (`2026-12-24`, `V6.0` `0x60` -> `V6.1` `0x61`) streamed all
63,928 bytes of `MPG272URX_UART_ALED_M22_V6_1.bin` across 1,142 packets in
4.9 s (with `timeout_s = 25 s` on packet 0 while LDROM erases APROM). The final
LDROM reply carries `sum(aprom_bytes) & 0xFFFF` as `u16le` at bytes `8..9`
(`4A 4C` -> `0x4C4A`), matching the post-boot `0xB0` APROM checksum
(`0x00004C4A`), version (`0x61`), USB serial (`A02025091502`), intact scaler
`0x6E` ACK (`1`), intact lighting Report `0x72`, and unchanged DisplayPort EDID.

1. Run read-only APROM queries (`0xB0`, `0xB2`) on `1462:3FA4` and record the
   current APROM version, LDROM version, APROM checksum, and PDID.
2. Validate the candidate APROM image offline (§2: size `<= 129,024` bytes /
   `0x1F800`, valid Cortex-M0 SP/Reset vectors, `"Inde"` + `0xAF`, `1462:3FA4`
   descriptor).
3. Send `[0x01, 0xA0, 0x00...]` to `1462:3FA4`, sleep 2000 ms, and wait for
   `0416:3F00` to enumerate.
4. Connect to `0416:3F00`: send `CMD_CONNECT (0xAE)`, `CMD_SYNC_PACKNO (0xA4)`,
   `CMD_GET_DEVICEID (0xB1)` (require NUC1261 PDID match), and
   `CMD_READ_CONFIG (0xA2)` (record `CONFIG0`/`CONFIG1`; **do not write**
   `CONFIG` or LDROM).
5. Stream the APROM binary using `CMD_UPDATE_APROM (0xA0)` (`start_addr = 0`,
   `total_len = len(image)`, first 48 bytes) followed by `0x00` continuation
   packets (56 bytes each), verifying the 16-bit checksum and packet number on
   every response.
6. Send `CMD_RUN_APROM (0xAB)`, wait for `1462:3FA4` to re-enumerate, and
   re-run `0xB0`/`0xB2` plus a scaler `0x6E` control probe to verify both the
   new APROM version and intact scaler I²C bridging.

## 5. Remaining operational notes

1. Standard NuMicro LDROM does not expose APROM flash read-out, so a verified
   local copy of a known-good APROM image is required before flashing (upgrading
   is one-way unless you have an archive of the previous version).
2. Always keep `CMD_UPDATE_APROM` gated behind offline image validation (§2),
   `PDID == 0x01205206`, `CONFIG0` LDROM-boot check, and explicit operator
   confirmation; never touch LDROM or `CONFIG0`/`CONFIG1`.

## 6. Public references

- Nuvoton NUC1261 Series Technical Reference Manual & Datasheet (`NUC1261SE4AE`:
  PDID `0x01205206`, 128 KiB APROM, 4 KiB LDROM, 20 KiB SRAM, USB 2.0 FS HID,
  `CONFIG0`/`CONFIG1` flash config).
- OpenNuvoton NuMicro USB-HID ISP Protocol (`ISPTool` / `NuMicro_ISP_Programming_Tool`):
  https://github.com/OpenNuvoton/ISPTool
