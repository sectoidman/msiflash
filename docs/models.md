# Supported MSI QD-OLED Models & Verification Matrix

Each monitor model directory below references the chip-family wire protocols it
uses under `docs/protocols/` (`rtd2739-isp.md`, `vli-vl817-vl103r.md`,
`nuc1261-isp.md`, and reference-only `mystic-light-rid72.md`). Model-specific
constants (EDID product codes,
`+0x00F800` identity strings, MCU model indices, flash geometry, board tags,
and live validation status) live in per-model subdirectories.

## Model comparison matrix

| Field | `mpg272urx` ([profile](mpg272urx/profile.md)) | `mpg322urx` ([profile](mpg322urx/profile.md)) |
|---|---|---|
| Retail name | MSI MPG 272URX QD-OLED | MSI MPG 322URX QD-OLED |
| EDID mfg / product / name | `0x6936` / `0x4CD7` / `MPG272UX OLED` | `0x6936` / `0x4DD2` / `MPG322UX OLED` |
| Panel (`+0x00F800` & `58001?0`) | `SDC QMC265AA01-D01` | `SDC QMC315AA01-D01` |
| Model index (`5800140` / `+0xF827` / MCU `'Inde'+4`) | `0xAF` | `0xAE` |
| Scaler silicon | `RTD2739-YUF-CG` | `RTD2739-YUF-CG` |
| Scaler payload size | `0x380000` (56 banks, 3,670,016 B) | `0x380000` (56 banks, 3,670,016 B) |
| Scaler flash & Bank-0 table | `GD25Q64C` (8 MiB), `0x00A62C`/`0x00A640`, slots `2..57`/`58..113` (**LIVE**) | **PENDING LIVE PROBE** |
| USB-C Hub / PD (`VL817 + VL103R`) | Shared 256 KiB package (`idh3552_A0______idc0097_ids0021_`) (**LIVE**) | **Identical 256 KiB package** (`d3b4276d...`); **PENDING LIVE PROBE** |
| NUC1261 MCU (`1462:3FA4` -> `0416:3F00`) | 63,928 B, 150 B HID desc, `CONFIG0=0xFFFFFB7E`, `CONFIG1=0x0001F800` (**LIVE**) | 63,928 B, identical 150 B HID desc, V6.0 `0x4B08`; **PENDING LIVE PROBE** |
| Test vectors | `docs/mpg272urx/test-vectors.json` | `docs/mpg322urx/test-vectors.json` |

## Per-subsystem write gates

An implementation must maintain an explicit static model profile table and gate
every write path per-model and per-subsystem:

| Model | `scaler` read / inspect | `scaler` flash | `hub` read / info | `hub` PD flash | `mcu` info / ldrom-info | `mcu` flash |
|---|---|---|---|---|---|---|
| `mpg272urx` | **ENABLED (LIVE)** | **ENABLED (LIVE)** | **ENABLED (LIVE)** | **ENABLED (LIVE)** | **ENABLED (LIVE)** | **ENABLED (LIVE)** |
| `mpg322urx` | **Read-only / `probe`** | **BLOCKED** (pending live probe + Stage-A `#WP` check) | **Read-only / `probe`** | **BLOCKED** (pending live `hub info` confirmation) | **Read-only / `probe`** | **BLOCKED** (pending live `ldrom-info` `CONFIG0`/`CONFIG1` check) |

## Auto-detection and cross-model refusal rules

1. Identify the connected monitor without entering ISP by reading Report ID
   `0x01` `5800140` (`model_index`) and `58001?0` (`panel`), cross-checked
   against the connected MSI DRM EDID product code (`0x4CD7` vs `0x4DD2`).
2. Refuse any unknown, ambiguous, or mismatched monitor before entering ISP or
   opening Share-SPI write paths.
3. Refuse any candidate firmware image whose `+0x00F800` model/panel/index
   (scaler), `idh...` board tag (VL103R PD), or `'Inde'+4` model index (NUC1261
   APROM) does not match the detected connected monitor profile (e.g., an
   `mpg322urx` image must never be accepted on an `mpg272urx` monitor and vice
   versa).
4. Never relax hardcoded geometry, JEDEC ID, `#WP` GPIO, board-tag, or `CONFIG0`
   checks to generalize a write path; promote a model's subsystem from
   read-only to write-enabled only after live hardware verification of every
   pending field in its `profile.md`.
