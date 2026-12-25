# MSI MPG 272UX — clean-room Mystic Light RGB control protocol guide

**Audience:** an implementation team working only from this protocol guide,
public USB HID specifications, open-source GPL OpenRGB documentation, and
measurements from its own monitor.
**Purpose:** describe the externally visible USB-HID feature-report protocol
for reading and controlling the rear ARGB LED lighting on the MSI MPG 272UX
OLED (`1462:3FA4`).
**Status:** layout version `34` (`0x22`) and 168-byte `GET_FEATURE 0x72` read
confirmed live on hardware (exact 9-LED Array B layout verified); `SET_FEATURE`
writes remain gated.

> **Clean-room distribution rule**
>
> This document is self-contained and limited to externally visible USB-HID
> packets, open-source protocol documentation, live verification results, and
> safety requirements. Do not supplement it with details or references tied to
> proprietary implementations.

## 1. Existing open-source support and scope

Upstream **OpenRGB** (`Controllers/MSIMonitorController/RGBController_MSIMonitor72.cpp`,
added July 2026, GPL-2.0-or-later) already implements this exact protocol for
`1462:3FA4` layout version `34` (`0x22`, 9 rear LEDs, Left-to-Right). Note that
older packaged builds prior to July 2026 (such as OpenRGB 1.1) fall back to the
legacy 78-byte Report ID `0x71` protocol instead of 168-byte `0x72`.

This protocol controls **runtime RGB lighting only** — it does not enter any
bootloader or modify APROM/LDROM/scaler firmware.

## 2. Device identification and capability queries

Target device: `VID 0x1462`, `PID 0x3FA4`, USB Interface 0 (HID, Usage Page
`0x0001`, Usage `0x0000`).

Coordinate concurrent host access with an advisory lock (e.g. `flock`) so
lighting traffic never collides with scaler ISP tunnel traffic on the same HID
interface.

### 2.1 Layout version query (CONFIRMED live on hardware)

Send 64-byte interrupt OUT report on Report ID `0x01`:
- Request: `01 B0 FF FF ... FF` (or zero-padded after `B0`)
- Response: `01 5A <aprom_ver> <layout_ver> <ldrom_ver> ...`
- Target observed (`2026-12-23`): `01 5A 60 22 15 ...` -> **`layout_ver = 0x22` (34)**.

Layout version `34` specifies:
- Protocol: 168-byte HID Feature Report ID `0x72`
- Physical LEDs: **9 rear ARGB LEDs** (`LED 0..8`), ordered **Left-to-Right**
- Control blocks: single operative block (`dual_block = false`; control block B
  at offset 12 and color array B at offset 95 drive the strip; block A at offset
  1 mirrors block B).

### 2.2 Opcode `0xB8` LED count query (CONFIRMED unimplemented on target)

Sending `01 B8 FF ... FF` on Report ID `0x01` produces no reply (timeout after
1.0 s) on this unit's APROM V6.0 firmware. Determine LED count (`9`) and fill
direction (`Left-to-Right`) from the `0xB0` layout version (`0x22` = 34) and
corroborate via `GET_FEATURE 0x72` (§3.4).

## 3. Feature Report `0x72` wire layout (168 bytes total)

Transfer method: USB HID `GET_FEATURE` (read current state) and `SET_FEATURE`
(apply state) on Report ID `0x72`, length **168 bytes** (byte 0 = `0x72`,
167 payload bytes `1..167`).

On Linux `hidraw`, compute `HIDIOCGFEATURE(168)` / `HIDIOCSFEATURE(168)` using
direction bits `_IOC_READ | _IOC_WRITE` (`3`), not read-only or write-only:
- `HIDIOCSFEATURE(168) = (3 << 30) | (ord('H') << 8) | 0x06 | (168 << 16)`
- `HIDIOCGFEATURE(168) = (3 << 30) | (ord('H') << 8) | 0x07 | (168 << 16)`

Wait at least **5 ms** after each `SET_FEATURE` call so the MCU's shared USB
control pipe is not starved while the frame is applied.

### 3.1 Top-level packet map

| Byte offset | Size | Field | Notes |
|---:|---:|---|---|
| `0` | 1 B | Report ID | Always `0x72` |
| `1..11` | 11 B | Control Block A | Written identically to Control Block B |
| `12..22` | 11 B | Control Block B | **Operative** control block on layout 34 |
| `23..94` | 72 B | Inline Color Array A | 24 RGB triplets (inert on layout 34; zeroed unless dual-block) |
| `95..166` | 72 B | Inline Color Array B | **Operative** 24 RGB triplets (`LED 0..8` at offsets `95..121`, 3 B RGB each) |
| `167` | 1 B | `store_to_flash` | `0x00` = volatile RAM apply (recommended); `0x01` = persist to MCU Data Flash |

### 3.2 11-byte control block layout (offsets `1..11` and `12..22`)

| Relative offset | Field | Values |
|---:|---|---|
| `+0` | `mode` | Effect ID from §4 (`0` = Off, `1` = Static / Direct, ...) |
| `+1` | `color1_r` | Primary color Red (`0..255`) |
| `+2` | `color1_g` | Primary color Green (`0..255`) |
| `+3` | `color1_b` | Primary color Blue (`0..255`) |
| `+4` | `speed` | `0` = Low, `1` = Medium, `2` = High |
| `+5` | `brightness` | `0..100` (`0x00..0x64`) |
| `+6` | `color2_r` | Secondary color Red (`0..255`; used by 2-color modes) |
| `+7` | `color2_g` | Secondary color Green (`0..255`) |
| `+8` | `color2_b` | Secondary color Blue (`0..255`) |
| `+9` | `flags` | `0x80` = use inline user color array (`user_palette`); `0x00` = built-in effect palette |
| `+10` | `reserved` | `0x00` |

### 3.3 Direct per-LED vs uniform color modes

- **Direct per-LED mode:** set `mode = 1` (Static), `flags = 0x80`, write each
  LED's `(R, G, B)` into Inline Color Array B starting at byte `95 + led * 3`
  for `led = 0..8`, mirror LED 0 into `color1`, and set `store_to_flash = 0x00`.
- **Uniform single-color mode (Static, Breathing, etc.):** set `flags = 0x80`,
  set `color1` (and `color2` for 2-color modes), and fill all 9 slots of Array
  B (`95..121`) with `color1` (on layout 34 the firmware renders from Array B;
  leaving Array B zeroed causes Static mode to render black).
- **Built-in rainbow / multi-color effects:** set `flags = 0x00` and leave
  Array A and Array B zeroed so the firmware's built-in palette is not
  overridden.

### 3.4 Live `GET_FEATURE 0x72` snapshot (CONFIRMED on target)

Read on `1462:3FA4` Interface 0 (`2026-12-23`, EDID unchanged):
- Control Block A (`1..11`) and Control Block B (`12..22`): identical
  `21 FF 00 00 00 28 00 FF 00 80 00` — `mode = 33` (Rainbow Line),
  `color1 = (255, 0, 0)`, `speed = 0`, `brightness = 40`, `color2 = (0, 255, 0)`,
  `flags = 0x80`, `reserved = 0x00`.
- Inline Color Array A (`23..94`): slot 0 = `(255, 0, 0)`, slots `1..23` = `(0, 0, 0)`.
- Inline Color Array B (`95..166`): slots **`0..8` (exactly 9 LEDs)** = `(255, 0, 0)`,
  slots `9..23` = `(0, 0, 0)` — directly confirming the 9-LED strip layout at
  offsets `95..121`.
- Byte `167` (`store_to_flash`): `0x00`.

## 4. Effect mode values (layout 34)

| Value | Effect | Colors | Speed | Notes |
|---:|---|---|---:|---|
| `0` | Off | None | No | Turns rear LEDs off |
| `1` | Static / Direct | 1 or per-LED | No | Set `flags = 0x80`, fill Array B (`95..121`) |
| `2` | Breathing | 1 or built-in | `0..2` | |
| `3` | Flashing | 2 or built-in | `0..2` | |
| `4` | Double Flashing | 2 or built-in | `0..2` | |
| `5` | Lightning | 1 or built-in | `0..2` | |
| `6` | Scanner | 1 or built-in | `0..2` | |
| `7` | Meteor | 1 or built-in | `0..2` | |
| `8` | Water Drop | 1 or built-in | `0..2` | |
| `9` | MSI Rainbow | Built-in | `0..2` | `flags = 0x00` |
| `15` | Color Ring | 1 or built-in | `0..2` | |
| `16` | Planetary | 1 or built-in | `0..2` | |
| `17` | Double Meteor | 1 or built-in | `0..2` | |
| `18` | Energy | 1 or built-in | `0..2` | |
| `19` | Blink | 1 or built-in | `0..2` | |
| `20` | Clock | 1 or built-in | `0..2` | |
| `21` | Color Pulse | 1 or built-in | `0..2` | |
| `22` | Color Shift | 1 or built-in | `0..2` | |
| `23` | Color Wave | 1 or built-in | `0..2` | |
| `24` | Marquee | 1 or built-in | `0..2` | |
| `25` | Rainbow | Built-in | `0..2` | `flags = 0x00` |
| `26` | Rainbow Wave | Built-in | `0..2` | `flags = 0x00` |
| `27` | Visor | 1 or built-in | `0..2` | |
| `28` | JRainbow | Built-in | `0..2` | `flags = 0x00` |
| `29` | Rainbow Flashing | Built-in | `0..2` | `flags = 0x00` |
| `30` | Rainbow Double Flashing | Built-in | `0..2` | `flags = 0x00` |
| `33` | Rainbow Line | Built-in | `0..2` | `flags = 0x00` |

Values `10–14` and `32` are audio-reactive modes driven by periodic host volume
reports on Report ID `0x01` (opcode `0xC2`).

## 5. Safety and flash-wear guidance

1. Always default `byte[167]` (`store_to_flash`) to **`0x00`** for live edits,
   testing, and streaming. Writing `0x01` repeatedly burns NUC1261 Data Flash
   erase/write cycles and causes visible flicker.
2. Read and save the current 168-byte Report `0x72` via `GET_FEATURE` before
   any live `SET_FEATURE` test so the user's prior lighting state can be
   restored verbatim.
3. If the rear LEDs remain dark after a valid `SET_FEATURE`, check the monitor
   OSD Mystic Light enable setting (also exposed on Feature Report `0x11`).

## 6. Public references

- OpenRGB `MSIMonitorController` (`MSIMonitorController.h`,
  `MSIMonitorController.cpp`, `MSIMonitorControllerDetect.cpp`,
  `RGBController_MSIMonitor72.cpp`, GPL-2.0-or-later):
  https://github.com/CalcProgrammer1/OpenRGB/tree/master/Controllers/MSIMonitorController
- USB HID 1.11 Specification (`GET_REPORT` / `SET_REPORT` Feature reports) and
  Linux `hidraw` `HIDIOCGFEATURE` / `HIDIOCSFEATURE` ioctl API.
