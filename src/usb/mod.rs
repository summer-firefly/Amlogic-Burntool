//! USB transport for Amlogic DNL/fastboot devices.

use std::fmt;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use nusb::transfer::{Buffer, Bulk, In, Out};
use nusb::{Device, DeviceInfo, Interface, MaybeFuture};

pub const AML_VID: u16 = 0x1b8e;
pub const FASTBOOT_CLASS: u8 = 0xff;
pub const FASTBOOT_SUBCLASS: u8 = 0x42;
pub const FASTBOOT_PROTOCOL: u8 = 0x03;

/// Small read size used by the fastboot flow.
pub const CMD_BUF_SIZE: usize = 128;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct AmlDeviceInfo {
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial: Option<String>,
    pub product: Option<String>,
    pub manufacturer: Option<String>,
    pub bus_id: String,
    pub address: u8,
    pub interface_number: u8,
    pub fastboot_interface: bool,
}

impl AmlDeviceInfo {
    pub fn display_name(&self) -> String {
        self.product
            .clone()
            .unwrap_or_else(|| format!("{:04x}:{:04x}", self.vendor_id, self.product_id))
    }

    pub fn summary(&self) -> String {
        format!(
            "{:04x}:{:04x} {} serial={} ({})",
            self.vendor_id,
            self.product_id,
            self.display_name(),
            self.serial.as_deref().unwrap_or("-"),
            if self.fastboot_interface {
                "fastboot"
            } else {
                "vendor"
            }
        )
    }
}

impl fmt::Display for AmlDeviceInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04x}:{:04x} {} serial={} bus={} addr={} interface={}{}",
            self.vendor_id,
            self.product_id,
            self.display_name(),
            self.serial.as_deref().unwrap_or("<none>"),
            self.bus_id,
            self.address,
            self.interface_number,
            if self.fastboot_interface {
                " (fastboot)"
            } else {
                ""
            }
        )
    }
}

fn is_amlogic(info: &DeviceInfo) -> bool {
    if info.vendor_id() == AML_VID {
        return true;
    }
    if info
        .product_string()
        .map(|s| s.eq_ignore_ascii_case("dnl") || s.to_ascii_lowercase().contains("amlogic"))
        .unwrap_or(false)
    {
        return true;
    }
    info.manufacturer_string()
        .map(|s| s.to_ascii_lowercase().contains("amlogic"))
        .unwrap_or(false)
}

fn select_interface(info: &DeviceInfo) -> (u8, bool) {
    if let Some(i) = info.interfaces().find(|i| {
        i.class() == FASTBOOT_CLASS
            && i.subclass() == FASTBOOT_SUBCLASS
            && i.protocol() == FASTBOOT_PROTOCOL
    }) {
        return (i.interface_number(), true);
    }
    (0, false)
}

fn to_info(info: &DeviceInfo) -> AmlDeviceInfo {
    let (interface_number, fastboot_interface) = select_interface(info);
    AmlDeviceInfo {
        vendor_id: info.vendor_id(),
        product_id: info.product_id(),
        serial: info.serial_number().map(str::to_string),
        product: info.product_string().map(str::to_string),
        manufacturer: info.manufacturer_string().map(str::to_string),
        bus_id: info.bus_id().to_string(),
        address: info.device_address(),
        interface_number,
        fastboot_interface,
    }
}

/// List all currently attached Amlogic USB devices.
pub fn list_aml_devices() -> Result<Vec<AmlDeviceInfo>> {
    let devices = nusb::list_devices()
        .wait()
        .context("enumerate USB devices")?;
    let mut out = Vec::new();
    for d in devices {
        if is_amlogic(&d) {
            out.push(to_info(&d));
        }
    }
    out.sort_by(|a, b| {
        (a.bus_id.as_str(), a.address, a.product_id).cmp(&(
            b.bus_id.as_str(),
            b.address,
            b.product_id,
        ))
    });
    Ok(out)
}

/// Find a single Amlogic device, optionally matching the DNL serial number.
pub fn find_aml_device(serial: Option<&str>) -> Result<DeviceInfo> {
    let devices = nusb::list_devices()
        .wait()
        .context("enumerate USB devices")?;
    let mut matches: Vec<DeviceInfo> = devices
        .filter(is_amlogic)
        .filter(|d| match serial {
            Some(want) => d.serial_number().map(|s| s == want).unwrap_or(false),
            None => true,
        })
        .collect();

    match matches.len() {
        0 => match serial {
            Some(s) => bail!("No Amlogic device with serial {s} found."),
            None => bail!("No Amlogic DNL device found. Check the USB cable and DNL mode."),
        },
        1 => Ok(matches.remove(0)),
        n => {
            let list = matches
                .iter()
                .map(|d| {
                    format!(
                        "  {:04x}:{:04x} serial={} bus={} addr={}",
                        d.vendor_id(),
                        d.product_id(),
                        d.serial_number().unwrap_or("<none>"),
                        d.bus_id(),
                        d.device_address()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            bail!("{n} Amlogic devices found; use -s <serial> to select one:\n{list}")
        }
    }
}

/// Poll until an Amlogic device appears, optionally matching the serial.
pub fn wait_for_aml_device(
    serial: Option<&str>,
    timeout: Duration,
    mut on_wait: impl FnMut(),
) -> Result<DeviceInfo> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match find_aml_device(serial) {
            Ok(d) => return Ok(d),
            Err(e) => {
                if std::time::Instant::now() >= deadline {
                    return Err(e.context("timed out waiting for Amlogic device"));
                }
                on_wait();
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// Transport abstraction so the protocol can run against a recorded trace.
pub trait Transport {
    fn bulk_out(&mut self, data: &[u8], timeout: Duration) -> Result<()>;
    fn bulk_in(&mut self, max_len: usize, timeout: Duration) -> Result<Vec<u8>>;
}

impl<T: Transport + ?Sized> Transport for &mut T {
    fn bulk_out(&mut self, data: &[u8], timeout: Duration) -> Result<()> {
        (**self).bulk_out(data, timeout)
    }

    fn bulk_in(&mut self, max_len: usize, timeout: Duration) -> Result<Vec<u8>> {
        (**self).bulk_in(max_len, timeout)
    }
}

/// An opened Amlogic device with the fastboot interface claimed.
pub struct AmlUsbDevice {
    pub info: AmlDeviceInfo,
    pub interface_number: u8,
    pub ep_out_addr: u8,
    pub ep_in_addr: u8,
    pub max_packet_out: usize,
    pub max_packet_in: usize,
    // Drop endpoints before the interface and the device.
    ep_out: nusb::Endpoint<Bulk, Out>,
    ep_in: nusb::Endpoint<Bulk, In>,
    _interface: Interface,
    _device: Device,
}

impl AmlUsbDevice {
    pub fn open(info: &DeviceInfo) -> Result<Self> {
        let dev_info = to_info(info);
        let device = info.open().wait().context("open USB device")?;

        // macOS usually has the device configured already. Ignore "already configured".
        let _ = device.set_configuration(1).wait();

        let interface = device
            .claim_interface(dev_info.interface_number)
            .wait()
            .with_context(|| {
                format!(
                    "claim interface {} on {:04x}:{:04x}",
                    dev_info.interface_number, dev_info.vendor_id, dev_info.product_id
                )
            })?;

        let desc = interface
            .descriptor()
            .ok_or_else(|| anyhow!("interface {} has no descriptor", dev_info.interface_number))?;

        let mut ep_out_addr = None;
        let mut ep_in_addr = None;
        for ep in desc.endpoints() {
            if ep.transfer_type() != nusb::descriptors::TransferType::Bulk {
                continue;
            }
            let is_in = ep.address() & 0x80 != 0;
            if is_in && ep_in_addr.is_none() {
                ep_in_addr = Some(ep.address());
            } else if !is_in && ep_out_addr.is_none() {
                ep_out_addr = Some(ep.address());
            }
        }

        let ep_out_addr = ep_out_addr.ok_or_else(|| anyhow!("no bulk OUT endpoint found"))?;
        let ep_in_addr = ep_in_addr.ok_or_else(|| anyhow!("no bulk IN endpoint found"))?;

        let ep_out = interface
            .endpoint::<Bulk, Out>(ep_out_addr)
            .with_context(|| format!("open bulk OUT endpoint 0x{ep_out_addr:02x}"))?;
        let ep_in = interface
            .endpoint::<Bulk, In>(ep_in_addr)
            .with_context(|| format!("open bulk IN endpoint 0x{ep_in_addr:02x}"))?;

        let max_packet_out = ep_out.max_packet_size();
        let max_packet_in = ep_in.max_packet_size();

        Ok(Self {
            info: dev_info,
            interface_number: interface.interface_number(),
            ep_out_addr,
            ep_in_addr,
            max_packet_out,
            max_packet_in,
            _device: device,
            _interface: interface,
            ep_out,
            ep_in,
        })
    }

    fn out_buffer(&mut self, data: &[u8], timeout: Duration) -> Result<()> {
        crate::trace::out(data);
        let completion = self.ep_out.transfer_blocking(Buffer::from(data), timeout);
        completion
            .status
            .map_err(|e| anyhow!("bulk OUT failed: {e}"))?;
        if completion.actual_len != data.len() {
            bail!(
                "bulk OUT short transfer: sent {} of {} bytes",
                completion.actual_len,
                data.len()
            );
        }
        Ok(())
    }

    fn in_buffer(&mut self, max_len: usize, timeout: Duration) -> Result<Vec<u8>> {
        let packet = self.max_packet_in.max(1);
        let want = std::cmp::max(max_len, packet).div_ceil(packet) * packet;
        let completion = self.ep_in.transfer_blocking(Buffer::new(want), timeout);
        completion
            .status
            .map_err(|e| anyhow!("bulk IN failed: {e}"))?;
        let data = completion.buffer[..completion.actual_len].to_vec();
        crate::trace::input(&data);
        Ok(data)
    }
}

impl Transport for AmlUsbDevice {
    fn bulk_out(&mut self, data: &[u8], timeout: Duration) -> Result<()> {
        self.out_buffer(data, timeout)
    }

    fn bulk_in(&mut self, max_len: usize, timeout: Duration) -> Result<Vec<u8>> {
        self.in_buffer(max_len, timeout)
    }
}
