# amlburn

A from-scratch Rust implementation of the Amlogic DNL USB burn flow. It uses a
live full-screen TUI by default to show stage, partition and byte-level
progress; a plain streaming mode is available with `--plain`. The result is a
single binary with no external runtime dependencies.

> Status: v0.1, macOS primary. DNL only. Hardware validated on SC2 with
> `aml_upgrade_package_ab_dr.img`: dry-run through ROM/BL2/BL2E, single-partition
> write+verify, and a full 1.02 GiB burn (all 11 partitions verified,
> `save_setting` included). See "Status" below for limitations.

## Why

Most burn tools output raw debug logs. `amlburn` implements the flow directly
and provides a live TUI with a stage grid, overall gauge, partition table,
per-partition progress, speed/ETA and a summary. For scripts, serial consoles
and embedded terminals, `--plain` switches to compact ASCII output with `#` /
`-` progress bars.

## Build

```bash
cargo build --release
install -m 755 target/release/amlburn ~/.local/bin/amlburn
```

Requirements: Rust 1.85+ (edition 2024). USB is handled by `nusb` (pure Rust,
IOKit on macOS); no libusb or Homebrew dependency.

## Usage

```bash
# Package inspection (no device)
amlburn info -p aml_upgrade_package.img
amlburn info -p aml_upgrade_package.img --verify

# List attached Amlogic devices and their interface mode
amlburn devices

# Ask a device in U-Boot fastboot to reboot
amlburn reboot

# Burn (defaults: erase flash, erase bootloader, no reboot)
# Uses the live TUI when stdout is a terminal.
amlburn burn -p aml_upgrade_package.img

# Plain ASCII output instead of the TUI (scripts, serial consoles)
amlburn burn -p aml_upgrade_package.img --plain

# Explicit TUI (default when stdout is a TTY)
amlburn burn -p aml_upgrade_package.img --tui

# Start the tool first, then plug in the device
amlburn burn -p aml_upgrade_package.img --wait-device

# Compatibility: the subcommand is optional
amlburn -p aml_upgrade_package.img -r 1

# Development / recovery-friendly modes
amlburn burn -p aml_upgrade_package.img --dry-run
amlburn burn -p aml_upgrade_package.img --only logo
amlburn burn -p aml_upgrade_package.img --trace /tmp/amlburn.jsonl
```

Options:

| Option | Meaning |
|---|---|
| `-p, --package <PATH>` | Amlogic AMLIMG v2 package (required) |
| `-s, --serial <SN>` | Select one device when several are attached |
| `-r, --reboot <0\|1>` | Reboot after success (default 0) |
| `-e, --erase-flash <0\|1>` | `oem disk_initial 1` / whole-flash erase (default 1) |
| `-b, --erase-bootloader <0\|1>` | Restart through ROM USB before writing (default 1) |
| `-k, --password-key <PATH>` | Reserved; v1 rejects encrypted/password packages |
| `--plain` | Use plain streaming ASCII output instead of the TUI |
| `--tui` | Use the full-screen TUI (default when stdout is a TTY) |
| `--verbose` | Protocol-level messages |
| `--trace <PATH>` | JSONL USB trace (length + SHA1 + head/tail) |
| `--dry-run` | Run ROM/BL2/BL2E handshake, stop before erase/write |
| `--only <PART>` | Write only named partition(s); skips erase/bootloader |
| `--no-precheck` | Skip local SHA1 verification |
| `--wait <SECS>` | Device re-enumeration timeout (default 60) |
| `--wait-device` | Wait for a device instead of exiting when none is attached |

By default `amlburn burn` exits immediately if no Amlogic device is attached.
Use `--wait-device` when you want to start the tool first and plug the device
in afterwards. Ctrl-C exits immediately while waiting for a device or during
the ROM/BL2 handshake; during actual partition writes it requires a second
Ctrl-C.

## Output

On a terminal, `amlburn burn` uses the full-screen TUI. It shows:

- a stage grid with pending/running/completed stages
- an overall progress gauge
- current partition progress, speed and ETA
- a partition table with format and status
- a recent-log panel

Use `--plain` to disable the TUI and get compact ASCII output. Output is
automatically plain when stdout is not a terminal (for example when piping to a
file or running under a service manager).

## Burn flow

With the defaults, the device is expected to be in U-Boot fastboot (`tpl`) or
DNL/ROM USB (`romboot`). The tool:

1. Parses and locally SHA1-verifies the package.
2. Waits for an Amlogic USB device (`VID 0x1b8e`, product `DNL`).
3. If starting in `tpl` and `-b 1`: sends `reboot-romusb`, waits for `romboot`.
4. Downloads BL2 (`getvar:downloadsize` bytes of `USB/DDR`) and sends `boot`.
5. Runs the BL2/BL2E `getvar:cbw` loops using `USB/UBOOT` slices and
   `setvar:checksum`.
6. Waits for `tpl`, writes the DTB to memory, runs `disk_initial`.
7. Writes partitions with `oem mwrite`, verifies each with
   `oem verify sha1sum ...`, and writes `bootloader` last.
8. `oem save_setting`, then `reboot` if `-r 1`.

## Safety / recovery

- Defaults erase the flash and bootloader. There is no confirmation prompt.
- `--dry-run` never erases or writes; it stops in U-Boot fastboot.
- `--only` skips erase and bootloader; it is intended for development.
- If a burn is interrupted, re-enter DNL mode and rerun the tool.
- Keep a known-good recovery image and recovery procedure available.
- Hardware results on the test SC2 device:
  - `--dry-run` reached U-Boot fastboot through ROM USB/BL2/BL2E.
  - `--only logo` wrote and verified the logo partition (no erase).
  - Full defaults burned 1.02 GiB / 11 partitions in ~120 s; every
    `oem verify sha1sum` passed and `save_setting` succeeded.
  - After `amlburn reboot`, the device booted normally into Linux.

## Status / limitations

- DNL only. worldcup is not implemented.
- Tested target: SC2 / `aml_upgrade_package_ab_dr.img` (AMLIMG v2, 29 items,
  11 partitions). Other DNL flow versions may differ; v1 refuses packages
  without the expected `USB/DDR`, `USB/UBOOT` and `dtb/meson1` items.
- Unencrypted packages only. `-k` is accepted but encrypted/password packages
  are rejected.
- macOS is the primary platform; the USB layer is pure Rust and should port.

## Development

```bash
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
```
