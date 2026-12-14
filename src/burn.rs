use std::io::IsTerminal;
use std::path::Path;

use anyhow::{Context, Result};

use crate::cli::BurnArgs;

pub fn run(args: BurnArgs, package: &Path) -> Result<()> {
    let trace_path = args.trace.clone();
    if let Some(path) = &trace_path {
        crate::trace::init(path)?;
    }

    // Fail immediately when nothing is attached.  Without this, the TUI would
    // sit on "waiting for device" until the full timeout, which looks like a
    // hang.  `--wait-device` preserves the old "start tool, then plug device"
    // workflow.
    if !args.wait_device {
        let devices = crate::usb::list_aml_devices()
            .context("enumerate Amlogic USB devices before burning")?;
        if devices.is_empty() {
            anyhow::bail!(
                "No Amlogic burn device found (VID 0x1b8e / DNL).\n\
                 Connect the device and enter DNL/upgrade mode, then retry.\n\
                 To start the tool first and wait for a device, use --wait-device."
            );
        }
    }

    let result = if args.tui && !args.plain && std::io::stdout().is_terminal() {
        crate::ui::run_tui(args, package)
    } else {
        crate::protocol::dnl::run(args, package)
    };
    if result.is_err()
        && let Some(path) = &trace_path
    {
        eprintln!("USB trace written to {}", path.display());
    }
    result
}
