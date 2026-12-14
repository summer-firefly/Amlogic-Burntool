//! High-level DNL burn flow.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use nusb::DeviceInfo;

use crate::cli::BurnArgs;
use crate::package::{AmlImage, Item, Partition};
use crate::progress::{Event, PartState, Reporter, SessionInfo, StageState};
use crate::protocol::{Fastboot, Identify, Stage};
use crate::usb::{self, AmlUsbDevice};

const TPL_DOWN_DTB: u8 = 0x30;
const TPL_DISK_INIT: u8 = 0x31;
const TPL_DOWN_PART: u8 = 0x32;

pub fn run(args: BurnArgs, package: &Path) -> Result<()> {
    let mut reporter = crate::progress::PlainReporter::new(args.verbose);
    run_with(args, package, &mut reporter)
}

pub fn run_with(args: BurnArgs, package: &Path, reporter: &mut dyn Reporter) -> Result<()> {
    let started = Instant::now();
    let mut img = AmlImage::open(package)?;
    validate_package(&img)?;
    let mode = if args.dry_run {
        "dry-run".to_string()
    } else if !args.only.is_empty() {
        format!("only: {}", args.only.join(","))
    } else {
        "full".to_string()
    };
    reporter.report(Event::Session(SessionInfo {
        package: package.display().to_string(),
        package_size: img.header.total_size,
        soc: img
            .platform
            .soctype
            .clone()
            .unwrap_or_else(|| "unknown".to_string()),
        platform: img.platform.platform,
        partition_count: img.partitions.len(),
        partition_bytes: img.total_partition_bytes(),
        erase_flash: args.erase_flash == 1,
        erase_bootloader: args.erase_bootloader == 1,
        reboot: args.reboot == 1,
        mode,
    }));
    let parse_stage = "Parse package".to_string();
    reporter.report(Event::Stage {
        name: parse_stage.clone(),
        state: StageState::Start,
    });
    reporter.report(Event::Stage {
        name: parse_stage,
        state: StageState::Done,
    });

    if !args.no_precheck {
        reporter.report(Event::Stage {
            name: "Local SHA1 check".into(),
            state: StageState::Start,
        });
        img.verify_partitions(|done, total| {
            reporter.report(Event::Precheck { done, total });
        })?;
        reporter.report(Event::Stage {
            name: "Local SHA1 check".into(),
            state: StageState::Done,
        });
    }

    if let Some(key) = &args.password_key {
        reporter.report(Event::Warn(format!(
            "Ignoring password file {}: encrypted/password packages are not supported in v1",
            key.display()
        )));
    }

    reporter.report(Event::Stage {
        name: "Waiting for device".into(),
        state: StageState::Start,
    });
    let wait_timeout = Duration::from_secs(args.wait.max(1));
    let (mut dev, ident) = wait_initial(args.serial.as_deref(), wait_timeout)?;
    let serial = args.serial.clone().or_else(|| dev.info.serial.clone());
    reporter.report(Event::Device(dev.info.summary()));
    reporter.report(Event::Stage {
        name: "Waiting for device".into(),
        state: StageState::Done,
    });

    if ident.need_password && !ident.password_ok {
        bail!(
            "device requires a USB password (setkey) and encrypted packages are not supported in v1"
        );
    }

    let only_mode = !args.only.is_empty();
    let dry_run = args.dry_run;
    let mut stage = ident.stage;

    // If we start in U-Boot fastboot (tpl) and the user asked for a full
    // bootloader erase, the flow first sends `reboot-romusb` and
    // continues from the ROM USB stage.
    if stage == Stage::Tpl && args.erase_bootloader == 1 && !only_mode {
        reporter.report(Event::Stage {
            name: "Reboot to ROM USB".into(),
            state: StageState::Start,
        });
        let mut fb = Fastboot::new(dev);
        fb.reboot_romusb().context("request reboot to ROM USB")?;
        drop(fb);
        std::thread::sleep(Duration::from_millis(500));
        let (d, i) = wait_for_stage(serial.as_deref(), &[Stage::RomBoot], wait_timeout, reporter)?;
        dev = d;
        stage = i.stage;
        reporter.report(Event::Stage {
            name: "Reboot to ROM USB".into(),
            state: StageState::Done,
        });
    }

    if dry_run && stage == Stage::Tpl {
        reporter.report(Event::Warn(
            "dry-run: device is already in U-Boot fastboot; no erase or write performed".into(),
        ));
        reporter.report(Event::Success {
            elapsed: started.elapsed(),
        });
        return Ok(());
    }

    // ROM stage: download BL2 (first downloadsize bytes of USB/DDR or DDR_ENC).
    if stage == Stage::RomBoot {
        let mut fb = Fastboot::new(dev);
        download_bl2(&mut fb, &mut img, reporter)?;
        drop(fb);
        let (d, i) = wait_for_stage(
            serial.as_deref(),
            &[Stage::Spl, Stage::Bl2e, Stage::Tpl],
            wait_timeout,
            reporter,
        )?;
        dev = d;
        stage = i.stage;
    }

    // BL2 / BL2E stage: CBW loop(s).
    if stage == Stage::Spl || stage == Stage::Bl2e {
        loop {
            let current = stage;
            let mut fb = Fastboot::new(dev);
            run_bl2_boot(&mut fb, &mut img, current, args.verbose, reporter)?;
            drop(fb);

            if current == Stage::Spl {
                let (d, i) = wait_for_stage(
                    serial.as_deref(),
                    &[Stage::Bl2e, Stage::Tpl],
                    wait_timeout,
                    reporter,
                )?;
                dev = d;
                stage = i.stage;
                if stage == Stage::Tpl {
                    break;
                }
                // protocol 6: continue with the BL2E CBW loop
                continue;
            }
            let (d, i) = wait_for_stage(serial.as_deref(), &[Stage::Tpl], wait_timeout, reporter)?;
            dev = d;
            stage = i.stage;
            break;
        }
    }

    if stage != Stage::Tpl {
        bail!(
            "device did not reach U-Boot fastboot (tpl), current stage is {}",
            stage.name()
        );
    }

    if dry_run {
        reporter.report(Event::Warn(
            "dry-run: reached U-Boot fastboot; no erase or write performed; device left in fastboot".into(),
        ));
        reporter.report(Event::Success {
            elapsed: started.elapsed(),
        });
        return Ok(());
    }

    let mut fb = Fastboot::new(dev).with_timeout(Duration::from_secs(120));
    tpl_burn(&mut fb, &mut img, &args, reporter)?;
    reporter.report(Event::Success {
        elapsed: started.elapsed(),
    });
    Ok(())
}

fn validate_package(img: &AmlImage) -> Result<()> {
    img.item_required("USB", "DDR")
        .or_else(|_| img.item_required("USB", "DDR_ENC"))?;
    if img.item("USB", "UBOOT").is_none() && img.item("USB", "UBOOT_ENC").is_none() {
        bail!("package has neither USB/UBOOT nor USB/UBOOT_ENC");
    }
    if img.item("dtb", "meson1").is_none() && img.item("dtb", "meson1_ENC").is_none() {
        bail!("package has no dtb/meson1 item");
    }
    if img.partitions.is_empty() {
        bail!("package has no PARTITION items");
    }
    Ok(())
}

fn wait_initial(serial: Option<&str>, timeout: Duration) -> Result<(AmlUsbDevice, Identify)> {
    let deadline = Instant::now() + timeout;
    loop {
        let result = match usb::find_aml_device(serial) {
            Ok(info) => open_and_identify(info),
            Err(e) => Err(e),
        };
        match result {
            Ok(v) => return Ok(v),
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(e.context("timed out waiting for an Amlogic DNL device"));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn wait_for_stage(
    serial: Option<&str>,
    allowed: &[Stage],
    timeout: Duration,
    reporter: &mut dyn Reporter,
) -> Result<(AmlUsbDevice, Identify)> {
    let deadline = Instant::now() + timeout;
    let labels = allowed
        .iter()
        .map(|s| s.name())
        .collect::<Vec<_>>()
        .join("/");
    let mut last_msg: String;
    loop {
        last_msg = if let Ok(info) = usb::find_aml_device(serial) {
            match open_and_identify(info) {
                Ok((dev, ident)) => {
                    if allowed.contains(&ident.stage) {
                        reporter.report(Event::Log(format!(
                            "device reached stage {}",
                            ident.stage.name()
                        )));
                        return Ok((dev, ident));
                    }
                    format!("device is in {} (waiting for {labels})", ident.stage.name())
                }
                Err(e) => format!("identify failed: {e:#}"),
            }
        } else {
            "waiting for device re-enumeration".to_string()
        };
        if Instant::now() >= deadline {
            bail!("timed out waiting for stage {labels}: {last_msg}");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn open_and_identify(info: DeviceInfo) -> Result<(AmlUsbDevice, Identify)> {
    let dev = AmlUsbDevice::open(&info)?;
    let mut fb = Fastboot::new(dev);
    let ident = fb.identify()?;
    Ok((fb.transport, ident))
}

fn download_bl2(
    fb: &mut Fastboot<AmlUsbDevice>,
    img: &mut AmlImage,
    reporter: &mut dyn Reporter,
) -> Result<()> {
    reporter.report(Event::Stage {
        name: "Download BL2".into(),
        state: StageState::Start,
    });
    let size = fb.get_download_size().context("query BL2 downloadsize")?;
    if size == 0 {
        bail!("device reported downloadsize 0");
    }
    let item = if let Some(i) = img.item("USB", "DDR_ENC") {
        i.clone()
    } else {
        img.item_required("USB", "DDR")?.clone()
    };
    if size > item.size {
        bail!(
            "device wants 0x{size:x} bytes of BL2 but USB/DDR item is only 0x{:x}",
            item.size
        );
    }
    let mut buf = vec![0u8; size as usize];
    img.read_item_range(&item, 0, &mut buf)
        .context("read BL2 from package")?;
    fb.download(size, &buf).context("download BL2")?;
    reporter.report(Event::Progress {
        label: "BL2".into(),
        done: size,
        total: size,
    });
    fb.boot().context("boot BL2")?;
    reporter.report(Event::Stage {
        name: "Download BL2".into(),
        state: StageState::Done,
    });
    Ok(())
}

fn run_bl2_boot(
    fb: &mut Fastboot<AmlUsbDevice>,
    img: &mut AmlImage,
    stage: Stage,
    verbose: bool,
    reporter: &mut dyn Reporter,
) -> Result<()> {
    let secure = fb.secure_boot(stage, None).unwrap_or_else(|e| {
        reporter.report(Event::Warn(format!(
            "secure boot query failed: {e:#}; assuming non-secure"
        )));
        false
    });

    let item = if secure {
        img.item("USB", "UBOOT_ENC")
            .or_else(|| img.item("USB", "UBOOT"))
            .cloned()
            .ok_or_else(|| anyhow!("secure device but package has no USB/UBOOT_ENC"))?
    } else {
        img.item("USB", "UBOOT")
            .or_else(|| img.item("USB", "UBOOT_ENC"))
            .cloned()
            .ok_or_else(|| anyhow!("package has no USB/UBOOT item"))?
    };

    if secure && item.name != "UBOOT_ENC" {
        reporter.report(Event::Warn(
            "device is secure-boot enabled but package has no USB/UBOOT_ENC".into(),
        ));
    }

    reporter.report(Event::Stage {
        name: format!("Download {} (CBW)", stage.name().to_uppercase()),
        state: StageState::Start,
    });
    let mut done = 0u64;
    fb.bl2_boot(
        item.size,
        |off, buf| img.read_item_range(&item, off, buf),
        |n| {
            done += n;
            reporter.report(Event::Progress {
                label: stage.name().to_uppercase(),
                done,
                total: 0,
            });
        },
        verbose,
    )
    .with_context(|| format!("BL2 CBW loop ({})", stage.name()))?;
    reporter.report(Event::Stage {
        name: format!("Download {} (CBW)", stage.name().to_uppercase()),
        state: StageState::Done,
    });
    Ok(())
}

fn tpl_burn(
    fb: &mut Fastboot<AmlUsbDevice>,
    img: &mut AmlImage,
    args: &BurnArgs,
    reporter: &mut dyn Reporter,
) -> Result<()> {
    // Let U-Boot settle before starting the fastboot session.
    std::thread::sleep(Duration::from_secs(2));

    let only_mode = !args.only.is_empty();
    let erase_flash = if only_mode { 0 } else { args.erase_flash };

    // DTB to memory
    reporter.report(Event::Stage {
        name: "Download DTB".into(),
        state: StageState::Start,
    });
    fb.set_tpl_burnstep(TPL_DOWN_DTB)?;
    let dtb = if let Some(i) = img.item("dtb", "meson1_ENC") {
        i.clone()
    } else {
        img.item_required("dtb", "meson1")?.clone()
    };
    let mut written = 0u64;
    fb.mwrite(
        dtb.size,
        "normal",
        "mem",
        "dtb",
        |off, buf| img.read_item_range(&dtb, off, buf),
        |n| {
            written += n;
            reporter.report(Event::Progress {
                label: "DTB".into(),
                done: written,
                total: dtb.size,
            });
        },
    )
    .context("download dtb to memory")?;
    reporter.report(Event::Stage {
        name: "Download DTB".into(),
        state: StageState::Done,
    });

    // Disk init / optional full erase
    reporter.report(Event::Stage {
        name: "Initialize storage".into(),
        state: StageState::Start,
    });
    fb.set_tpl_burnstep(TPL_DISK_INIT)?;
    let old_timeout = fb.timeout;
    fb.timeout = Duration::from_secs(300);
    let ret = fb.oem(&format!("disk_initial {erase_flash}"));
    fb.timeout = old_timeout;
    ret.context("oem disk_initial")?;
    reporter.report(Event::Stage {
        name: "Initialize storage".into(),
        state: StageState::Done,
    });

    // Select partitions and append bootloader last.
    let mut parts: Vec<Partition> = img
        .partitions
        .iter()
        .filter(|p| {
            if only_mode {
                args.only.iter().any(|n| n == &p.name)
            } else {
                true
            }
        })
        .filter(|p| !(only_mode && p.name == "bootloader"))
        .cloned()
        .collect();
    if only_mode {
        if parts.is_empty() {
            bail!(
                "none of the requested partitions exist in the package: {}",
                args.only.join(", ")
            );
        }
        if args.only.iter().any(|n| n == "bootloader") {
            reporter.report(Event::Warn(
                "--only bootloader is ignored in v1 to avoid an accidental brick".into(),
            ));
        }
    } else {
        // Move bootloader to the end.
        if let Some(pos) = parts.iter().position(|p| p.name == "bootloader") {
            let b = parts.remove(pos);
            parts.push(b);
        }
    }
    if parts.is_empty() {
        bail!("package has no writable partitions");
    }

    let total: u64 = parts.iter().map(|p| p.size).sum();
    reporter.report(Event::Overall { done: 0, total });
    let mut overall = 0u64;
    let mut bootloader_written = false;

    fb.set_tpl_burnstep(TPL_DOWN_PART)?;
    reporter.report(Event::Stage {
        name: "Write partitions".into(),
        state: StageState::Start,
    });
    for (idx, part) in parts.iter().enumerate() {
        reporter.report(Event::Partition {
            name: part.name.clone(),
            size: part.size,
            sparse: part.sparse,
            index: idx + 1,
            total: parts.len(),
            state: PartState::Start,
        });

        let item: Item = img.item_required("PARTITION", &part.name)?.clone();
        let format = if part.sparse { "sparse" } else { "normal" };
        let mut part_written = 0u64;
        fb.mwrite(
            part.size,
            format,
            "store",
            &part.name,
            |off, buf| img.read_item_range(&item, off, buf),
            |n| {
                part_written += n;
                overall += n;
                reporter.report(Event::PartitionProgress {
                    name: part.name.clone(),
                    written: part_written,
                    size: part.size,
                });
                reporter.report(Event::Overall {
                    done: overall,
                    total,
                });
            },
        )
        .with_context(|| format!("write partition {}", part.name))?;

        if let Some(cmd) = &part.verify_cmd {
            let old = fb.timeout;
            fb.timeout = Duration::from_secs(300);
            let ret = fb.verify(cmd);
            fb.timeout = old;
            ret.with_context(|| format!("verify partition {}", part.name))?;
        }

        if part.name == "bootloader" {
            bootloader_written = true;
        }
        reporter.report(Event::Partition {
            name: part.name.clone(),
            size: part.size,
            sparse: part.sparse,
            index: idx + 1,
            total: parts.len(),
            state: PartState::Done,
        });
    }

    reporter.report(Event::Stage {
        name: "Write partitions".into(),
        state: StageState::Done,
    });

    if !only_mode && bootloader_written {
        reporter.report(Event::Stage {
            name: "Save settings".into(),
            state: StageState::Start,
        });
        fb.oem("save_setting").context("oem save_setting")?;
        reporter.report(Event::Stage {
            name: "Save settings".into(),
            state: StageState::Done,
        });
    }

    if args.reboot == 1 {
        reporter.report(Event::Log("rebooting device".into()));
        let _ = fb.reboot();
    }

    Ok(())
}
