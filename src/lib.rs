use std::path::Path;

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser};

pub mod burn;
pub mod cli;
pub mod package;
pub mod progress;
pub mod protocol;
pub mod trace;
pub mod ui;
pub mod usb;

use cli::{BurnArgs, Cli, Command, InfoArgs, RebootArgs};
use package::AmlImage;

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Info(args)) => cmd_info(args),
        Some(Command::Devices) => cmd_devices(),
        Some(Command::Burn(args)) => cmd_burn(args),
        Some(Command::Reboot(args)) => cmd_reboot(args),
        None => {
            if cli.burn.package.is_some() {
                cmd_burn(cli.burn)
            } else {
                let mut cmd = Cli::command();
                cmd.print_help()?;
                println!();
                Ok(())
            }
        }
    }
}

fn cmd_burn(args: BurnArgs) -> Result<()> {
    args.validate()?;
    let package = args.package.clone().unwrap();
    burn::run(args, &package)
}

fn cmd_reboot(args: RebootArgs) -> Result<()> {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(args.wait.max(1));
    loop {
        match usb::find_aml_device(args.serial.as_deref()) {
            Ok(info) => {
                let display = format!(
                    "{:04x}:{:04x} serial={}",
                    info.vendor_id(),
                    info.product_id(),
                    info.serial_number().unwrap_or("-")
                );
                match usb::AmlUsbDevice::open(&info) {
                    Ok(dev) => {
                        let mut fb = protocol::Fastboot::new(dev);
                        match fb.identify() {
                            Ok(id) if id.stage == protocol::Stage::Tpl => {
                                fb.reboot().context("send reboot command")?;
                                println!("reboot command sent to {display}");
                                return Ok(());
                            }
                            Ok(id) => anyhow::bail!(
                                "device {display} is in {} mode, not U-Boot fastboot",
                                id.stage.name()
                            ),
                            Err(e) => {
                                if Instant::now() >= deadline {
                                    return Err(e.context("timed out identifying device"));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        if Instant::now() >= deadline {
                            return Err(e.context("timed out opening device"));
                        }
                    }
                }
            }
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(e.context("timed out waiting for an Amlogic device"));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn cmd_info(args: InfoArgs) -> Result<()> {
    let mut img = AmlImage::open(&args.package)?;

    println!("Package : {}", args.package.display());
    println!(
        "Format  : AMLIMG v{} (kind {}, magic 0x{:08x}, crc 0x{:08x})",
        img.header.version, img.header.kind, img.header.magic, img.header.crc
    );
    println!(
        "Size    : {} ({} bytes)",
        format_bytes(img.header.total_size),
        img.header.total_size
    );
    if let Some(soc) = &img.platform.soctype {
        let platform = img
            .platform
            .platform
            .map(|p| format!(", platform 0x{p:04x}"))
            .unwrap_or_default();
        println!("SoC     : {soc}{platform}");
    }
    println!(
        "Items   : {} ({} partitions, {} total partition bytes)",
        img.items.len(),
        img.partitions.len(),
        format_bytes(img.total_partition_bytes())
    );

    println!();
    println!("{:<16} {:>12} {:<8} SHA1", "PARTITION", "SIZE", "FORMAT");
    for p in &img.partitions {
        println!(
            "{:<16} {:>12} {:<8} {}",
            p.name,
            format_bytes(p.size),
            if p.sparse { "sparse" } else { "normal" },
            p.sha1.as_deref().unwrap_or("-")
        );
    }

    println!();
    println!(
        "{:<12} {:<18} {:>12} {:<10}",
        "TYPE", "NAME", "SIZE", "OFFSET"
    );
    for item in &img.items {
        if item.maintype == "PARTITION" || item.maintype == "VERIFY" {
            continue;
        }
        println!(
            "{:<12} {:<18} {:>12} 0x{:08x}",
            item.maintype,
            item.name,
            format_bytes(item.size),
            item.offset
        );
    }

    if args.verify {
        println!();
        println!("Verifying partition SHA1 values...");
        let mut last_pct = 0u64;
        img.verify_partitions(|done, total| {
            let pct = done
                .checked_mul(100)
                .and_then(|v| v.checked_div(total))
                .unwrap_or(100);
            if pct / 5 != last_pct / 5 || pct == 100 {
                eprint!(
                    "\r  {pct:3}%  {}/{}",
                    format_bytes(done),
                    format_bytes(total)
                );
                last_pct = pct;
            }
        })?;
        eprintln!();
        println!("All partition SHA1 checks passed.");
    }

    Ok(())
}

fn cmd_devices() -> Result<()> {
    let devices = usb::list_aml_devices()?;
    if devices.is_empty() {
        println!("No Amlogic USB devices found.");
        return Ok(());
    }
    println!(
        "{:<10} {:<10} {:<16} {:<24} {:<8} {:<5} MODE",
        "VID:PID", "PRODUCT", "SERIAL", "BUS", "ADDR", "IFACE"
    );
    for d in devices {
        let vidpid = format!("{:04x}:{:04x}", d.vendor_id, d.product_id);
        println!(
            "{:<10} {:<10} {:<16} {:<24} {:<8} {:<5} {}",
            vidpid,
            d.display_name(),
            d.serial.as_deref().unwrap_or("-"),
            d.bus_id,
            d.address,
            d.interface_number,
            if d.fastboot_interface {
                "fastboot"
            } else {
                "vendor"
            }
        );
    }
    Ok(())
}

pub fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.2} {}", UNITS[u])
    }
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}
