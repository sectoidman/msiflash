# Supported MSI QD-OLED Models & Hardware Matrix

Each monitor model directory below references the chip-family wire protocols it
uses under `docs/protocols/` (`rtd2739-isp.md`, `vli-vl817-vl103r.md`,
`nuc1261-isp.md`, and reference-only `mystic-light-rid72.md`). Model-specific
constants (EDID product codes, `+0x00F800` identity strings, MCU model indices,
flash geometry, board tags, and live validation status) live in per-model
subdirectories.

## Model comparison matrix

| Field | `mpg272urx` ([profile](mpg272urx/profile.md)) | `mpg322urx` ([profile](mpg322urx/profile.md)) |
|---|---|---|
| Retail name | MSI MPG 272URX QD-OLED | MSI MPG 322URX QD-OLED |
| EDID mfg / product / name | `0x6936` / `0x4CD7` / `MPG272UX OLED` | `0x6936` / `0x4DD2` / `MPG322UX OLED` |
| Panel (`+0x00F800` & `58001?0`) | `SDC QMC265AA01-D01` | `SDC QMC315AA01-D01` |
| Model index (`5800140` / `+0xF827` / MCU `'Inde'+4`) | `0xAF` | `0xAE` |
| Scaler silicon | `RTD2739-YUF-CG` | `RTD2739-YUF-CG` |
| Scaler payload size | `0x380000` (56 banks, 3,670,016 B) | `0x380000` (56 banks, 3,670,016 B) |
| Scaler flash & Bank-0 table | `GD25Q64C` (8 MiB), `0x00A62C`/`0x00A640`, slots `2..57`/`58..113` (**LIVE**) | **Unverified live** |
| USB-C Hub / PD (`VL817 + VL103R`) | Shared 256 KiB package (`idh3552_A0______idc0097_ids0021_`) (**LIVE**) | **Identical 256 KiB package** (`d3b4276d...`); **live topology unverified** |
| NUC1261 MCU (`1462:3FA4` -> `0416:3F00`) | 63,928 B, 150 B HID desc, `CONFIG0=0xFFFFFB7E`, `CONFIG1=0x0001F800` (**LIVE**) | 63,928 B, identical 150 B HID desc, V6.0 `0x4B08`; **live LDROM unverified** |
| Test vectors | `docs/mpg272urx/test-vectors.json` | `docs/mpg322urx/test-vectors.json` |

## Hardware validation status by subsystem

| Model | Scaler (`rtd2739-isp`) | USB-C Hub / PD (`vli-vl817-vl103r`) | Control MCU (`nuc1261-isp`) |
|---|---|---|---|
| `mpg272urx` | **Live-validated end-to-end** (`FW.010` -> `FW.021`) | **Live-validated end-to-end** (`10.151.6.33` -> `10.151.7.33`) | **Live-validated end-to-end** (`V6.0` -> `V6.1`) |
| `mpg322urx` | Static packages validated (`V011`, `V024`); live flash/table/`#WP` unverified | Shared 256 KiB package bit-identical; live topology/JEDEC unverified | Static package validated (`V6.0`); live `PDID`/`CONFIG0`/`CONFIG1` unverified |

## Hardware identity invariants

- Zero-ISP runtime identity on `1462:3FA4` IF0 Report ID `0x01`: `5800140`
  (`model_index`), `58001?0` (`panel`), and DRM EDID product code (`0x4CD7` vs
  `0x4DD2`) distinguish `mpg272urx` from `mpg322urx` without entering ISP.
- Firmware image identifiers: scaler payloads carry model, panel, and optional
  `model_index` at `+0x00F800`; VL103R PD payloads carry the 32-byte `idh...`
  board tag; NUC1261 APROM payloads carry `"Inde"` + `model_index` at `0x00C0`.
  Scaler and MCU images are **not** interchangeable between `mpg272urx` and
  `mpg322urx`; the 256 KiB VL817+VL103R Share-SPI image is bit-identical across
  both models.
