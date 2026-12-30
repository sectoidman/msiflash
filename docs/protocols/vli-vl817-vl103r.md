# MSI MPG 272UX — clean-room USB-C hub and PD protocol guide

**Audience:** an implementation team working only from this protocol guide,
public USB/SPI specifications, open-source LGPL USB hub protocol documentation,
and measurements from its own monitor.
**Purpose:** describe the externally visible USB control-transfer protocol,
shared SPI flash geometry, binary headers, checksums, and safety rules for the
monitor's VIA Labs VL817 USB hub and VL103R USB-C Power Delivery controller.
**Status:** live USB enumeration, SPI status read, full 256 KiB Share-SPI
backup, and end-to-end VL103R primary-slot (`0x20000–0x27FFF`) update +
AC power-cycle reload (`0x0A970621` -> `0x0A970721` / `10.151.7.33`, USB-C PD
charging verified) confirmed on hardware; VL817 hub writes (`0x00000–0x1FFFF`)
remain hard-blocked.

> **Clean-room distribution rule**
>
> This document is self-contained and limited to externally visible USB
> descriptors, control transfers, SPI flash layouts, public binary formats,
> live verification results, and safety requirements. Do not supplement it with
> details or references tied to proprietary implementations.

## 1. Evidence and safety boundaries

| Label | Meaning |
|---|---|
| CONFIRMED | Observed directly on the target hardware or computed from live dumps and public firmware binaries. |
| PROVISIONAL | Wire protocol derived from public open-source LGPL hub/PD tooling; not yet live-executed for writes on this unit. |
| OPEN | Missing information; refuse rather than guess. |

### Critical topology risk

On the MSI MPG 272UX OLED, the monitor's USB-HID scaler ISP bridge
(`1462:3FA4`) and the USB-C Billboard device (`2109:8817`) sit **downstream**
of the VL817 USB 2.0 hub (`2109:2817`, Ports 4 and 5). A corrupted VL817 hub
image would disable downstream USB ports and sever USB access to `1462:3FA4`.

Non-negotiable rules:
1. Back up the complete 256 KiB Share-SPI flash (`0x00000–0x3FFFF`) and verify
   both hub copies and both PD copies before authorizing any write.
2. Never erase or overwrite the VL817 hub regions (`0x00000–0x1FFFF`) when only
   updating the VL103R PD firmware (`0x20000–0x27FFF`).
3. Verify the target is specifically a VL817 (`0x3538`) carrying the expected
   downstream monitor topology before applying any generic `2109:0817`/`2817`
   rules; those VID:PIDs are shared by unrelated third-party VIA hubs.

## 2. Hardware identity and USB topology (CONFIRMED)

Live USB devices exposed by the monitor:

| VID:PID | Speed | `bcdDevice` | Role |
|---|---|---|---|
| `2109:0817` | USB 3.2 SuperSpeed | `8.33` | VIA Labs VL817 USB 3.0 Hub (preferred SPI access endpoint) |
| `2109:2817` | USB 2.0 High Speed | `8.33` | VIA Labs VL817 USB 2.0 Hub (Port 4 -> `1462:3FA4`, Port 5 -> `2109:8817`) |
| `2109:8817` | USB 2.0 High Speed | `0.01` | VIA Labs USB Billboard Device (VL103R PD controller; serial `0000000000000001`) |

On Linux xHCI hosts, the USB 2.0 (`2109:2817`) and USB 3.0 (`2109:0817`)
companion hubs sit on different root hubs whose root port numbers commonly
differ (so their `devpath` strings do not match). Pair `2109:2817` to its exact
physical `2109:0817` companion via the Linux kernel sysfs peer symlink
`/sys/bus/usb/devices/<hub2>/port/peer/device`.

- Shared SPI flash: GigaDevice 2 Mbit / 256 KiB SPI NOR (`GD25Q20C`, JEDEC
  prefix `C8 40`, 4 KiB sector erase `0x20`, chip erase `0xC7`, page size 256 B).
- Live SPI status register (`RDSR` opcode `0x05`): `0x00` (unprotected).
- Board configuration: VL103R shares the hub's SPI flash; no GPIO-B PD reset,
  no GPIO6/OC0 hardware write protect, and no software write protect.

## 3. 256 KiB Share-SPI flash map (CONFIRMED)

Observed from the full 256 KiB live backup (`SHA-256`
`f4140bb76f53e35664a5d8e9716ea0e59b8e1481ff831c2f9d6e0b6c439979f7`):

| Address range | Size | Role | Live target state |
|---|---:|---|---|
| `0x00000–0x0001F` | 32 B | VL817 Header 1 (`HD1`, factory pointer) | Dev ID `0x0538`, points to `0x02000`, `next_ptr = 0x80` (`HD2`), CRC-8 `0xEF` |
| `0x01000–0x0101F` | 32 B | VL817 Header 2 (`HD2`, update pointer) | Dev ID `0x0538`, points to `0x10000`, `prev_ptr = 0x00` (`HD1`), CRC-8 `0xA6` |
| `0x02000–0x098F7` | 30,968 B | VL817 hub firmware Copy A | Version `8.33`, identical to public R0833 image |
| `0x10000–0x178F7` | 30,968 B | VL817 hub firmware Copy B | Byte-identical to Copy A |
| `0x20000–0x27FFF` | 32 KiB | VL103R PD firmware Copy A (primary) | Version `0x0A970621` (`10.151.6.33`), CRC-16/USB `0x6446` |
| `0x28000–0x2FFFF` | 32 KiB | VL103R PD firmware Copy B (fallback) | Byte-identical to Copy A (`0x0A970621`, CRC-16/USB `0x6446`) |
| `0x30000–0x3FFFF` | 64 KiB | Unused | All `0xFF` (no per-unit serial or calibration data) |

The public 256 KiB combined update image uses this exact layout, differing from
the live flash only in the two 32 KiB VL103R PD slots (`0x0A970621` live vs
`0x0A970721` / `10.151.7.33` update, CRC-16/USB `0x3211`). Both VL817 hub
regions and `0x30000–0x3FFFF` have zero byte differences.

## 4. Binary header formats and checksums (CONFIRMED)

### 4.1 VL817 32-byte hub header (`HD1` @ `0x00000`, `HD2` @ `0x01000`)

| Offset | Type | Field | Live `HD1` | Live `HD2` |
|---:|---|---|---|---|
| `0x00` | `u16be` | `dev_id` (`0x0538` = VL817) | `05 38` | `05 38` |
| `0x02` | `u8` | `strapping1` (bits 6–4 feed low version nibble) | `30` | `30` |
| `0x03` | `u8` | `strapping2` | `00` | `00` |
| `0x04` | `u16be` | `usb3_fw_addr` (low 16 bits) | `20 00` | `00 00` |
| `0x06` | `u16be` | `usb3_fw_sz` (low 16 bits) | `78 EC` | `78 EC` |
| `0x08` | `u16be` | `usb2_fw_addr` | `00 00` | `00 00` |
| `0x0A` | `u16be` | `usb2_fw_sz` | `00 00` | `00 00` |
| `0x0C` | `u8` | `usb3_fw_addr_high` (bits 23–16) | `00` | `01` |
| `0x0D` | `u8` | `usb3_fw_sz_high` | `00` | `00` |
| `0x1C` | `u8` | `prev_ptr` (`addr / 0x20`; `0xFF` = root) | `FF` | `00` |
| `0x1D` | `u8` | `next_ptr` (`addr / 0x20`; `0x80` = `0x1000`, `0xFF` = none) | `80` | `FF` |
| `0x1E` | `u8` | `variant` | `02` | `02` |
| `0x1F` | `u8` | `checksum` — CRC-8 (poly `0x07`, init `0`, no ref/xor) over bytes `0x00..0x1E` | `EF` | `A6` |

VL817 BCD version lookup: read `adr_ofs = u16be(image, 0x8000)` (`0x585E`),
then `version = u16le(image, adr_ofs + 0x2004) | ((strapping1 >> 4) & 0x07)`
-> `0x0833` (`8.33`).

### 4.2 VL103R 32 KiB PD image (`0x20000` primary, `0x28000` fallback)

| Offset within 32 KiB slot | Type | Field | Live (`06.21`) | Update (`07.21`) |
|---:|---|---|---|---|
| `0x1003` | `u32be` | `fwver` (quad version; byte 0 `0x09`/`0x0A` = VL103) | `0A 97 06 21` | `0A 97 07 21` |
| `0x1007` | `u16le` | `vid` | `09 21` (`0x2109`) | `09 21` (`0x2109`) |
| `0x1009` | `u16le` | `pid` | `03 01` (`0x0103`) | `03 01` (`0x0103`) |
| `0x7FFE` | `u16le` | CRC-16/USB (reflected poly `0xA001`, init `0xFFFF`, xorout `0xFFFF`) over `0x0000..0x7FFD` | `46 64` (`0x6446`) | `11 32` (`0x3211`) |

Verify the board identity tag (`idh3552_A0______idc0097_ids0021_`) and exact
CRC-16/USB match before accepting any VL103R image.

## 5. USB vendor control-transfer protocol

All transfers target the VL817 USB 3.0 Hub device (`2109:0817`, control pipe 0,
recipient = device, timeout >= 1000 ms), or the monitor's own VL817 USB 2.0 Hub
device (`2109:2817`, same vendor control protocol) when the monitor is linked at
USB 2.0 only (e.g. single-cable USB-C 4-lane DP Alt Mode with no SuperSpeed
companion). Live verification on `mpg272urx` confirmed byte-for-byte identical
256 KiB reads and primary-PD (`0x20000–0x27FFF`) erase/program/verify writes
over `2109:2817` (0 diffs across all 256 KiB on both `2109:2817` and `2109:0817`),
and live read-only inspection over `2109:2817` succeeded on `mpg322urx`. Address encoding for 24-bit SPI
address `A` and 8-bit SPI opcode `OP`:

```text
wValue = ((A >> 8) & 0xFF00) | OP
wIndex = ((A << 8) & 0xFF00) | ((A >> 8) & 0x00FF)
```

### 5.1 Read-only operations (CONFIRMED)

| Operation | `bmRequestType` | `bRequest` | `wValue` | `wIndex` | `wLength` | Notes |
|---|---:|---:|---|---|---:|---|
| Read hub register `R` | `0xC0` | `R >> 8` | `R & 0xFF` | `0x0000` | `1` | VL817 chip ID: `0xF88E == 0x38` and `0xF88F == 0x35` |
| SPI Read Status (`RDSR`) | `0xC0` | `0xC1` | `0x0005` | `0x0000` | `1` | Bit 0 = WIP, Bit 1 = WEL; idle when `(status & 0x03) == 0` |
| SPI Read Flash ID (`RDID`, `0x9F`) | `0xC0` | `0xC4` | `0x009F` | `0x0000` | `4` | Per public LGPL `fwupd` `plugins/vli/fu-vli-device.c` (`0xC0 \| (read_id_sz * 2)`, `read_id_sz = 2`); `GD25Q20C` prefix `C8 40` |
| SPI Read Data (`0x03`) | `0xC0` | `0xC4` | `((A>>8)&0xFF00)\|0x03` | `((A<<8)&0xFF00)\|((A>>8)&0xFF)` | `1..64` | Read in 64-byte chunks across `0x00000..0x3FFFF` |

### 5.2 Write operations (CONFIRMED LIVE on `0x20000–0x27FFF` VL103R primary slot)

| Operation | `bmRequestType` | `bRequest` | `wValue` | `wIndex` | Data / Delay |
|---|---:|---:|---|---|---|
| SPI Write Enable (`WREN`) | `0x40` | `0xD1` | `0x0006` | `0x0000` | 0 B |
| SPI Write Status (`WRSR`) | `0x40` | `0xD1` | `0x0001` | `0x0000` | 1 B (`0x00`), sleep 100 ms |
| SPI 4 KiB Sector Erase (`0x20`) | `0x40` | `0xD4` | `((A>>8)&0xFF00)\|0x20` | addr-encoded | 0 B; poll `(RDSR & 0x03) == 0` twice consecutively (500 ms) |
| SPI Page Program (`0x02`) | `0x40` | `0xD4` | `((A>>8)&0xFF00)\|0x02` | addr-encoded | 1..64 B; sleep 1 ms, read back and byte-compare |
| Hub USB soft replug | `0x40` | `0xF6` | `0x0040` | `0x0002` | 0 B (resets VL817 hub only — does NOT reset VL103R) |

### 5.3 Safe VL103R PD update order (CONFIRMED LIVE)

Live validation (`2026-12-23`, `0x0A970621` -> `0x0A970721`) confirmed that
erasing and programming `0x20000–0x27FFF` with `attach-with-power` (omitting
`0xF6`) produces 0 byte differences against the target image (`CRC-16/USB
0x3211`) while leaving `0x00000–0x1FFFF` (both VL817 copies), `0x28000–0x2FFFF`
(fallback `0x0A970621`, `CRC-16/USB 0x6446`), and `0x30000–0x3FFFF` with 0 byte
differences and no USB hub disconnect or display blanking during the write.
Following one manual AC power cycle, the device reported `10.151.7.33` live,
`2109:8817` Billboard re-enumerated cleanly, and live USB-C PD charging of an
attached laptop succeeded.

1. Confirm VL817 chip ID (`0xF88E == 0x38`, `0xF88F == 0x35`), SPI flash
   `GD25Q20C` (`C8 40`), and full 256 KiB read-only backup saved.
2. Confirm Copy B (`0x28000–0x2FFFF`) holds a valid, CRC-16-verified PD image
   so power loss during primary-slot update falls back cleanly.
3. Validate the new 32 KiB PD image: exact length `0x8000`, `vid == 0x2109`,
   `pid == 0x0103`, VL103 version prefix (`0x09`/`0x0A`), and valid CRC-16/USB.
4. Erase `0x20000–0x27FFF` (eight 4 KiB sectors): for each sector send `WREN`,
   `WRSR(0x00)`, `WREN`, `SE(0x20)`, poll idle twice, and read back all 4 KiB
   confirming every byte is `0xFF`.
5. Program `0x20000–0x27FFF` in 64-byte chunks: write chunks `1..511` first and
   write chunk `0` (`0x20000–0x2003F`) **last**, reading back and verifying
   every 64-byte block immediately after writing.
6. Perform a **full AC power cycle** of the monitor so the VL103R MCU reloads
   from `0x20000` (do not rely on hub USB soft replug `0xF6`).
7. Re-read `0x20000–0x27FFF` and confirm the new version and CRC-16/USB, plus
   confirm `0x00000–0x1FFFF` (VL817 hub) and `0x28000–0x2FFFF` (fallback PD)
   are byte-unchanged.

## 6. Public references

- Open-source LGPL `fwupd` VIA Labs plugin (`plugins/vli/`):
  https://github.com/fwupd/fwupd/tree/main/plugins/vli
- GigaDevice GD25Q20C 2 Mbit SPI NOR Flash datasheet (standard JEDEC opcodes
  `0x9F`, `0x05`, `0x01`, `0x06`, `0x03`, `0x02`, `0x20`, `0xC7`).
- USB 2.0 / 3.2 and USB Billboard Device Class specifications.
