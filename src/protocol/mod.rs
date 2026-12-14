//! Fastboot/DNL wire protocol.

use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::usb::{CMD_BUF_SIZE, DEFAULT_TIMEOUT, Transport};

pub mod dnl;

pub const CMD_MAX: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    RomBoot,
    Spl,
    Bl2e,
    Tpl,
    Unknown,
}

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Stage::RomBoot => "romboot",
            Stage::Spl => "spl",
            Stage::Bl2e => "bl2e",
            Stage::Tpl => "tpl",
            Stage::Unknown => "unknown",
        }
    }
}

impl From<u8> for Stage {
    fn from(v: u8) -> Self {
        match v {
            0 => Stage::RomBoot,
            8 => Stage::Spl,
            12 => Stage::Bl2e,
            16 => Stage::Tpl,
            _ => Stage::Unknown,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Identify {
    pub protocol: u8,
    pub minor: u8,
    pub mode_raw: u8,
    pub stage: Stage,
    pub need_password: bool,
    pub password_ok: bool,
    pub pages_map: u8,
    pub raw: Vec<u8>,
}

impl Identify {
    pub fn parse(raw: &[u8]) -> Result<Self> {
        if raw.len() < 4 {
            bail!("identify response too short ({} bytes)", raw.len());
        }
        Ok(Self {
            protocol: raw[0],
            minor: raw[1],
            mode_raw: raw[3],
            stage: Stage::from(raw[3]),
            need_password: raw.get(4).copied().unwrap_or(0) == 1,
            password_ok: raw.get(5).copied().unwrap_or(0) == 1,
            pages_map: raw.get(7).copied().unwrap_or(0),
            raw: raw.to_vec(),
        })
    }

    pub fn bytes_string(&self) -> String {
        self.raw
            .iter()
            .take(8)
            .map(|b| b.to_string())
            .collect::<Vec<_>>()
            .join("-")
    }
}

#[derive(Debug, Clone, Default)]
pub struct Cbw {
    pub sequence: u32,
    pub transfer_size: u32,
    pub start_offset: u32,
    pub need_checksum: bool,
    pub upload: bool,
    pub wait_continue: bool,
    pub end: bool,
    pub error_code: u8,
}

impl Cbw {
    pub fn parse(raw: &[u8]) -> Result<Self> {
        if raw.len() < 18 {
            bail!("CBW too short ({} bytes)", raw.len());
        }
        if &raw[0..4] != b"AMLC" {
            bail!("bad CBW magic {:02x?}", &raw[0..4]);
        }
        let flags = raw[16];
        let request_type = raw[17];
        if request_type == 0xFF {
            return Ok(Self {
                wait_continue: true,
                ..Default::default()
            });
        }
        if request_type > 1 {
            return Ok(Self {
                error_code: request_type,
                ..Default::default()
            });
        }
        Ok(Self {
            sequence: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
            transfer_size: u32::from_le_bytes(raw[8..12].try_into().unwrap()),
            start_offset: u32::from_le_bytes(raw[12..16].try_into().unwrap()),
            need_checksum: flags & 1 == 0,
            upload: flags & 0x80 != 0,
            wait_continue: false,
            end: request_type > 0,
            error_code: 0,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AckKind {
    Okay,
    Fail,
    Data {
        data_size: Option<u64>,
        file_offset: Option<u64>,
        upload: bool,
    },
}

#[derive(Debug, Clone)]
pub struct Ack {
    pub kind: AckKind,
    pub info: Vec<Vec<u8>>,
}

impl Ack {
    pub fn is_okay(&self) -> bool {
        matches!(self.kind, AckKind::Okay)
    }

    pub fn is_fail(&self) -> bool {
        matches!(self.kind, AckKind::Fail)
    }

    pub fn is_data(&self) -> bool {
        matches!(self.kind, AckKind::Data { .. })
    }

    pub fn data_parts(&self) -> Option<(Option<u64>, Option<u64>, bool)> {
        match self.kind {
            AckKind::Data {
                data_size,
                file_offset,
                upload,
            } => Some((data_size, file_offset, upload)),
            _ => None,
        }
    }

    pub fn first_info(&self) -> Option<&[u8]> {
        self.info.first().map(Vec::as_slice)
    }

    pub fn last_text(&self) -> Option<String> {
        self.info
            .last()
            .map(|v| String::from_utf8_lossy(v).trim().to_string())
    }

    pub fn fail_text(&self) -> String {
        self.last_text()
            .unwrap_or_else(|| "remote failure".to_string())
    }
}

/// Parse `DATA...` payload. U-Boot normally sends `DATA%08x`; the
/// `DATAOUT<size><offset>` / `DATAIN<size>` forms are also accepted.
fn parse_data_info(info: &[u8]) -> (Option<u64>, Option<u64>, bool) {
    let text = String::from_utf8_lossy(info);
    let text = text.trim();
    let mut rest = text;
    let mut upload = false;
    if let Some(r) = rest.strip_prefix("OUT") {
        rest = r;
    } else if let Some(r) = rest.strip_prefix("IN") {
        upload = true;
        rest = r;
    }

    let rest = rest.trim();
    let mut nums = Vec::new();

    // U-Boot commonly replies `DATA%08x` (one value). If `DATAOUT<size><offset>`
    // packs the fields without separators, split them into 8-hex-digit groups.
    if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_hexdigit()) && rest.len() >= 8 {
        let t = rest.trim_start_matches("0x").trim_start_matches("0X");
        let mut pos = 0;
        while pos + 8 <= t.len() {
            if let Ok(v) = u64::from_str_radix(&t[pos..pos + 8], 16) {
                nums.push(v);
            }
            pos += 8;
        }
        if pos < t.len()
            && let Ok(v) = u64::from_str_radix(&t[pos..], 16)
        {
            nums.push(v);
        }
    } else {
        let mut token = String::new();
        for ch in rest.chars().chain(std::iter::once(' ')) {
            if ch.is_ascii_alphanumeric() {
                token.push(ch);
            } else if !token.is_empty() {
                let t = token
                    .trim_start_matches("0x")
                    .trim_start_matches("0X")
                    .to_string();
                if let Ok(v) = u64::from_str_radix(&t, 16) {
                    nums.push(v);
                }
                token.clear();
            }
        }
    }

    let data_size = nums.first().copied();
    let file_offset = nums.get(1).copied();
    (data_size, file_offset, upload)
}

pub struct Fastboot<T: Transport> {
    pub transport: T,
    pub timeout: Duration,
}

impl<T: Transport> Fastboot<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn send_command(&mut self, cmd: &str) -> Result<()> {
        if cmd.len() > CMD_MAX {
            bail!("fastboot command too long ({} bytes): {cmd}", cmd.len());
        }
        self.transport
            .bulk_out(cmd.as_bytes(), self.timeout)
            .with_context(|| format!("send fastboot command {cmd:?}"))
    }

    /// Read one status line, handling INFO continuation.
    pub fn read_ack(&mut self) -> Result<Ack> {
        let mut infos = Vec::new();
        for _ in 0..100 {
            let buf = self
                .transport
                .bulk_in(CMD_BUF_SIZE, self.timeout)
                .context("read fastboot status")?;
            if buf.len() < 4 {
                bail!(
                    "short fastboot status ({} bytes): {:?}",
                    buf.len(),
                    String::from_utf8_lossy(&buf)
                );
            }
            let tag = &buf[0..4];
            let info = &buf[4..];
            match tag {
                b"INFO" => {
                    infos.push(info.to_vec());
                    continue;
                }
                b"OKAY" => {
                    if !info.is_empty() {
                        infos.push(info.to_vec());
                    }
                    return Ok(Ack {
                        kind: AckKind::Okay,
                        info: infos,
                    });
                }
                b"FAIL" => {
                    if !info.is_empty() {
                        infos.push(info.to_vec());
                    }
                    return Ok(Ack {
                        kind: AckKind::Fail,
                        info: infos,
                    });
                }
                b"DATA" => {
                    let (data_size, file_offset, upload) = parse_data_info(info);
                    if !info.is_empty() {
                        infos.push(info.to_vec());
                    }
                    return Ok(Ack {
                        kind: AckKind::Data {
                            data_size,
                            file_offset,
                            upload,
                        },
                        info: infos,
                    });
                }
                _ => {
                    bail!(
                        "invalid fastboot status tag {:?}",
                        String::from_utf8_lossy(tag)
                    );
                }
            }
        }
        bail!("too many INFO lines from device");
    }

    pub fn command(&mut self, cmd: &str) -> Result<Ack> {
        self.send_command(cmd)?;
        self.read_ack()
            .with_context(|| format!("read response to {cmd:?}"))
    }

    pub fn command_okay(&mut self, cmd: &str) -> Result<Ack> {
        let ack = self.command(cmd)?;
        if ack.is_fail() {
            bail!("device rejected {cmd:?}: {}", ack.fail_text());
        }
        if !ack.is_okay() {
            bail!("unexpected DATA response to {cmd:?}");
        }
        Ok(ack)
    }

    pub fn getvar(&mut self, name: &str) -> Result<Vec<u8>> {
        let cmd = format!("getvar:{name}");
        let ack = self.command(&cmd)?;
        if ack.is_fail() {
            bail!("getvar:{name} failed: {}", ack.fail_text());
        }
        if !ack.is_okay() {
            bail!("getvar:{name} returned DATA");
        }
        Ok(ack.first_info().unwrap_or_default().to_vec())
    }

    pub fn getvar_text(&mut self, name: &str) -> Result<String> {
        let raw = self.getvar(name)?;
        let text = String::from_utf8_lossy(&raw);
        Ok(text.split('\0').next().unwrap_or("").trim().to_string())
    }

    pub fn identify(&mut self) -> Result<Identify> {
        let raw = self.getvar("identify")?;
        Identify::parse(&raw).with_context(|| format!("identify raw={raw:02x?}"))
    }

    pub fn oem(&mut self, cmd: &str) -> Result<Ack> {
        let full = format!("oem {cmd}");
        let ack = self.command(&full)?;
        if ack.is_fail() {
            bail!("device rejected {full:?}: {}", ack.fail_text());
        }
        if !ack.is_okay() {
            bail!("unexpected DATA response to {full:?}");
        }
        Ok(ack)
    }

    pub fn set_var(&mut self, name: &str, value: u32) -> Result<()> {
        let cmd = format!("setvar:{name}");
        let ack = self.command(&cmd)?;
        let (size, _, upload) = ack
            .data_parts()
            .ok_or_else(|| anyhow!("setvar:{name}: expected DATA, got {ack:?}"))?;
        if upload {
            bail!("setvar:{name}: device requested upload");
        }
        if size != Some(4) {
            bail!("setvar:{name}: expected 4-byte data phase, got {size:?}");
        }
        self.transport
            .bulk_out(&value.to_le_bytes(), self.timeout)
            .context("send setvar payload")?;
        let ack = self.read_ack()?;
        if ack.is_fail() {
            bail!("setvar:{name} failed: {}", ack.fail_text());
        }
        if !ack.is_okay() {
            bail!("setvar:{name}: expected OKAY after payload");
        }
        Ok(())
    }

    pub fn download(&mut self, size: u64, data: &[u8]) -> Result<()> {
        if data.len() as u64 != size {
            bail!("download size mismatch: {size} vs {} bytes", data.len());
        }
        let cmd = format!("download:{size:08x}");
        let ack = self.command(&cmd)?;
        let (want, _, upload) = ack
            .data_parts()
            .ok_or_else(|| anyhow!("download: expected DATA, got {ack:?}"))?;
        if upload {
            bail!("download: device requested upload");
        }
        if want != Some(size) {
            bail!("download: device wants {want:?}, host has {size}");
        }
        // The device treats this as one data phase; split only at the USB layer.
        for chunk in data.chunks(1 << 20) {
            self.transport
                .bulk_out(chunk, self.timeout)
                .context("send download payload")?;
        }
        let ack = self.read_ack()?;
        if ack.is_fail() {
            bail!("download failed: {}", ack.fail_text());
        }
        if !ack.is_okay() {
            bail!("download: expected OKAY after payload");
        }
        Ok(())
    }

    pub fn set_download_checksum(&mut self, sum: u32) -> Result<()> {
        self.set_var("checksum", sum)
    }

    pub fn get_download_size(&mut self) -> Result<u64> {
        let text = self.getvar_text("downloadsize")?;
        parse_hex_u64(&text).ok_or_else(|| anyhow!("cannot parse downloadsize response {text:?}"))
    }

    pub fn get_soc_family(&mut self) -> Result<u32> {
        let raw = self.chipinfo(1, 4, 0x5)?;
        Ok(u32::from_le_bytes(raw[..4].try_into().unwrap()))
    }

    pub fn chipinfo(&mut self, page: u8, bytes: usize, offset: usize) -> Result<Vec<u8>> {
        let name = format!("getchipinfo-{page}");
        let raw = self.getvar(&name)?;
        if raw.len() < offset - 1 + bytes {
            bail!(
                "getvar:{name}: response too short ({} bytes, need {})",
                raw.len(),
                offset - 1 + bytes
            );
        }
        Ok(raw[offset - 1..offset - 1 + bytes].to_vec())
    }

    pub fn secure_boot(&mut self, stage: Stage, soc_family: Option<u32>) -> Result<bool> {
        match stage {
            Stage::Tpl => {
                let raw = self.getvar("secureboot")?;
                if raw.len() < 4 {
                    bail!("getvar:secureboot response too short");
                }
                Ok(raw[0] == 1)
            }
            Stage::Spl => {
                // The query requires pagesMap & 0x31 == 0x31.
                let ident = self.identify().unwrap_or(Identify {
                    protocol: 0,
                    minor: 0,
                    mode_raw: 8,
                    stage: Stage::Spl,
                    need_password: false,
                    password_ok: false,
                    pages_map: 0,
                    raw: vec![],
                });
                if ident.pages_map & 0x31 != 0x31 {
                    return Ok(false);
                }
                let _package_id = self.chipinfo(5, 4, 5)?[0] & 0x07;
                let info4 = self.chipinfo(4, 16, 1)?;
                let reg0 = u32::from_le_bytes(info4[0..4].try_into().unwrap());
                Ok(reg0 & 0xC00 == 0xC00)
            }
            Stage::RomBoot => {
                let cfg10 = self.chipinfo(1, 4, 0x25)?;
                let family = soc_family
                    .map(Ok)
                    .unwrap_or_else(|| self.get_soc_family())?;
                if family == 0x34 || family == 0x35 {
                    Ok(cfg10[0] & (1 << 4) != 0)
                } else {
                    Ok(cfg10[0] & 0x3 == 0x3)
                }
            }
            _ => Ok(false),
        }
    }

    pub fn get_cbw(&mut self) -> Result<Cbw> {
        let raw = self.getvar("cbw")?;
        Cbw::parse(&raw)
    }

    pub fn set_tpl_burnstep(&mut self, part: u8) -> Result<()> {
        let steps = (0xc004u32 << 16) | (0x10 << 8) | part as u32;
        self.oem(&format!("setvar burnsteps 0x{steps:x}"))?;
        Ok(())
    }

    fn send_ignore_reply(&mut self, cmd: &str) -> Result<()> {
        let old = self.timeout;
        self.timeout = Duration::from_secs(3);
        let result = (|| {
            self.send_command(cmd)
                .with_context(|| format!("send {cmd}"))?;
            // The device may disconnect before answering.
            let _ = self.read_ack();
            Ok(())
        })();
        self.timeout = old;
        result
    }

    pub fn reboot_romusb(&mut self) -> Result<()> {
        self.send_ignore_reply("reboot-romusb")
    }

    pub fn boot(&mut self) -> Result<()> {
        self.send_ignore_reply("boot")
    }

    pub fn reboot(&mut self) -> Result<()> {
        self.send_ignore_reply("reboot")
    }

    /// Download one partition using the chunked `mwrite:` protocol.
    pub fn mwrite<F, P>(
        &mut self,
        item_size: u64,
        format: &str,
        media: &str,
        part_name: &str,
        mut read_range: F,
        mut progress: P,
    ) -> Result<()>
    where
        F: FnMut(u64, &mut [u8]) -> Result<()>,
        P: FnMut(u64),
    {
        let start_cmd = format!("mwrite 0x{item_size:x} {format} {media} {part_name}");
        self.oem(&start_cmd)
            .with_context(|| format!("start mwrite for {part_name}"))?;

        let mut chunk = vec![0u8; 16 * 1024];
        loop {
            let ack = self
                .command("mwrite:verify=addsum")
                .with_context(|| format!("mwrite status for {part_name}"))?;
            if ack.is_fail() {
                bail!("mwrite {part_name} failed: {}", ack.fail_text());
            }
            let Some((data_size, file_offset, upload)) = ack.data_parts() else {
                // OKAY without a data phase means this partition is finished.
                return Ok(());
            };
            if upload {
                bail!("mwrite {part_name}: device requested upload");
            }
            let Some(data_size) = data_size else {
                return Ok(());
            };
            let Some(file_offset) = file_offset else {
                // A missing fileOffset means this partition is finished.
                return Ok(());
            };
            if file_offset + data_size > item_size {
                bail!(
                    "mwrite {part_name}: device asked for offset 0x{file_offset:x} size 0x{data_size:x}, item is 0x{item_size:x}"
                );
            }

            let mut left = data_size;
            let mut off = file_offset;
            let mut sum = 0u32;
            while left > 0 {
                let n = std::cmp::min(left, chunk.len() as u64) as usize;
                read_range(off, &mut chunk[..n])
                    .with_context(|| format!("read {part_name} at 0x{off:x}"))?;
                sum = sum.wrapping_add(add_sum(&chunk[..n]));
                self.transport
                    .bulk_out(&chunk[..n], self.timeout)
                    .with_context(|| format!("send {part_name} data at 0x{off:x}"))?;
                off += n as u64;
                left -= n as u64;
                progress(n as u64);
            }

            self.transport
                .bulk_out(&sum.to_le_bytes(), self.timeout)
                .with_context(|| format!("send {part_name} checksum"))?;

            let ack = self.read_ack()?;
            if ack.is_fail() {
                bail!("mwrite {part_name} data failed: {}", ack.fail_text());
            }
            if !ack.is_okay() {
                bail!("mwrite {part_name}: expected OKAY after data");
            }
        }
    }

    pub fn verify(&mut self, verify_cmd: &str) -> Result<()> {
        // VERIFY items contain `sha1sum <hex>`; U-Boot expects `oem verify sha1sum <hex>`.
        self.oem(&format!("verify {verify_cmd}"))
            .with_context(|| format!("verify {verify_cmd}"))?;
        Ok(())
    }

    /// BL2/BL2E boot loop: the device hands out CBWs with slices of
    /// the `USB/UBOOT` item; each slice is followed by a checksum setvar.
    pub fn bl2_boot<F, P>(
        &mut self,
        item_size: u64,
        mut read_range: F,
        mut progress: P,
        verbose: bool,
    ) -> Result<()>
    where
        F: FnMut(u64, &mut [u8]) -> Result<()>,
        P: FnMut(u64),
    {
        let mut chunk = vec![0u8; 16 * 1024];
        loop {
            let cbw = self.get_cbw().context("getvar:cbw")?;
            if cbw.error_code != 0 {
                bail!("BL2 reported error code {}", cbw.error_code);
            }
            if cbw.wait_continue {
                if verbose {
                    eprintln!("[dnl] BL2 wants a short wait, re-identifying");
                }
                sleep(Duration::from_millis(500));
                let ident = self.identify().context("identify after CBW wait")?;
                if ident.stage != Stage::Spl {
                    bail!("expected spl after CBW wait, got {}", ident.stage.name());
                }
                continue;
            }
            if cbw.end {
                return Ok(());
            }
            if cbw.upload {
                bail!("BL2 requested an unsupported upload");
            }
            if cbw.start_offset as u64 + cbw.transfer_size as u64 > item_size {
                bail!(
                    "CBW slice offset=0x{:x} size=0x{:x} exceeds item size 0x{item_size:x}",
                    cbw.start_offset,
                    cbw.transfer_size
                );
            }
            if verbose {
                eprintln!(
                    "[dnl] cbw seq={:02} size=0x{:x} offset=0x{:x} checksum={}",
                    cbw.sequence, cbw.transfer_size, cbw.start_offset, cbw.need_checksum
                );
            }

            let mut last_err = None;
            for attempt in 1..=3 {
                let result = (|| -> Result<u32> {
                    let mut left = cbw.transfer_size as u64;
                    let mut off = cbw.start_offset as u64;
                    let mut sum = 0u32;
                    while left > 0 {
                        let n = std::cmp::min(left, chunk.len() as u64) as usize;
                        read_range(off, &mut chunk[..n])
                            .with_context(|| format!("read UBOOT at 0x{off:x}"))?;
                        sum = sum.wrapping_add(add_sum(&chunk[..n]));
                        self.download(n as u64, &chunk[..n])
                            .with_context(|| format!("send UBOOT chunk at 0x{off:x}"))?;
                        off += n as u64;
                        left -= n as u64;
                        progress(n as u64);
                    }
                    Ok(sum)
                })();
                let sum = match result {
                    Ok(v) => v,
                    Err(e) => {
                        last_err = Some(e);
                        continue;
                    }
                };
                if !cbw.need_checksum {
                    last_err = None;
                    break;
                }
                match self.set_download_checksum(sum) {
                    Ok(()) => {
                        last_err = None;
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                        if attempt < 3 {
                            if verbose {
                                eprintln!("[dnl] checksum rejected, retrying ({attempt}/3)");
                            }
                            continue;
                        }
                    }
                }
            }
            if let Some(e) = last_err {
                return Err(e).context("BL2 slice transfer failed");
            }
        }
    }
}

pub fn add_sum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    let mut pos = 0;
    while pos + 4 <= data.len() {
        sum = sum.wrapping_add(u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()));
        pos += 4;
    }
    if pos < data.len() {
        let mut word = [0u8; 4];
        word[..data.len() - pos].copy_from_slice(&data[pos..]);
        sum = sum.wrapping_add(u32::from_le_bytes(word));
    }
    sum
}

fn parse_hex_u64(text: &str) -> Option<u64> {
    let t = text.trim();
    let t = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    u64::from_str_radix(t, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sum_is_word_additive() {
        assert_eq!(add_sum(&[]), 0);
        assert_eq!(add_sum(&[1]), 1);
        assert_eq!(add_sum(&[1, 0]), 1);
        assert_eq!(add_sum(&[0x01, 0x02, 0x03, 0x04]), 0x0403_0201);
        assert_eq!(add_sum(&[0xff, 0xff, 0xff, 0xff, 1]), 0);
        assert_eq!(add_sum(&[0x01, 0x02, 0x03]), 0x03_0201);
    }

    #[test]
    fn parse_data_plain() {
        assert_eq!(parse_data_info(b"00009600"), (Some(0x9600), None, false));
        assert_eq!(
            parse_data_info(b"OUT0000960000064000"),
            (Some(0x9600), Some(0x64000), false)
        );
        // Exact U-Boot v3 format: sprintf("DATAOUT0x%x:0x%llx", size, off)
        assert_eq!(
            parse_data_info(b"OUT0x4f0fc:0x0"),
            (Some(0x4f0fc), Some(0), false)
        );
        assert_eq!(parse_data_info(b"IN00000004"), (Some(4), None, true));
    }

    #[test]
    fn parse_cbw_fields() {
        let mut raw = vec![0u8; 18];
        raw[..4].copy_from_slice(b"AMLC");
        raw[4..8].copy_from_slice(&2u32.to_le_bytes());
        raw[8..12].copy_from_slice(&0x9600u32.to_le_bytes());
        raw[12..16].copy_from_slice(&0x64000u32.to_le_bytes());
        raw[16] = 0; // checksum needed, bulk OUT
        raw[17] = 0; // data
        let cbw = Cbw::parse(&raw).unwrap();
        assert_eq!(cbw.sequence, 2);
        assert_eq!(cbw.transfer_size, 0x9600);
        assert_eq!(cbw.start_offset, 0x64000);
        assert!(cbw.need_checksum);
        assert!(!cbw.end);

        raw[17] = 0xff;
        assert!(Cbw::parse(&raw).unwrap().wait_continue);
        raw[17] = 1;
        assert!(Cbw::parse(&raw).unwrap().end);
    }

    #[test]
    fn identify_stage() {
        let id = Identify::parse(&[6, 0, 0, 16, 0, 0, 0, 0]).unwrap();
        assert_eq!(id.stage, Stage::Tpl);
        assert_eq!(id.protocol, 6);
        assert_eq!(id.bytes_string(), "6-0-0-16-0-0-0-0");
    }

    struct MockTransport {
        out: Vec<Vec<u8>>,
        input: std::collections::VecDeque<Vec<u8>>,
    }

    impl MockTransport {
        fn new(reads: Vec<Vec<u8>>) -> Self {
            Self {
                out: Vec::new(),
                input: reads.into(),
            }
        }
    }

    impl Transport for MockTransport {
        fn bulk_out(&mut self, data: &[u8], _timeout: Duration) -> Result<()> {
            self.out.push(data.to_vec());
            Ok(())
        }

        fn bulk_in(&mut self, _max_len: usize, _timeout: Duration) -> Result<Vec<u8>> {
            self.input
                .pop_front()
                .ok_or_else(|| anyhow!("mock has no more reads"))
        }
    }

    #[test]
    fn mwrite_framing() {
        let mut mock = MockTransport::new(vec![
            b"OKAY".to_vec(),
            b"DATA0000000400000002".to_vec(),
            b"OKAY".to_vec(),
            b"OKAY".to_vec(),
        ]);
        let data = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let mut fb = Fastboot::new(&mut mock);
        let mut progressed = 0u64;
        fb.mwrite(
            8,
            "normal",
            "store",
            "boot_a",
            |off, buf| {
                let start = off as usize;
                buf.copy_from_slice(&data[start..start + buf.len()]);
                Ok(())
            },
            |n| progressed += n,
        )
        .unwrap();

        assert_eq!(progressed, 4);
        assert_eq!(mock.out[0], b"oem mwrite 0x8 normal store boot_a");
        assert_eq!(mock.out[1], b"mwrite:verify=addsum");
        assert_eq!(mock.out[2], &data[2..6]);
        assert_eq!(mock.out[3], add_sum(&data[2..6]).to_le_bytes().to_vec());
        assert_eq!(mock.out[4], b"mwrite:verify=addsum");
    }

    #[test]
    fn bl2_boot_framing() {
        let mut cbw = vec![0u8; 18];
        cbw[..4].copy_from_slice(b"AMLC");
        cbw[4..8].copy_from_slice(&0u32.to_le_bytes());
        cbw[8..12].copy_from_slice(&4u32.to_le_bytes());
        cbw[12..16].copy_from_slice(&0u32.to_le_bytes());
        cbw[16] = 0; // checksum needed
        cbw[17] = 0; // data

        let mut end = cbw.clone();
        end[17] = 1; // end

        let mut ok_cbw = b"OKAY".to_vec();
        ok_cbw.extend_from_slice(&cbw);
        let mut ok_end = b"OKAY".to_vec();
        ok_end.extend_from_slice(&end);

        let mut mock = MockTransport::new(vec![
            ok_cbw,
            // download:00000004 -> DATA -> payload -> OKAY
            b"DATA00000004".to_vec(),
            b"OKAY".to_vec(),
            // setvar:checksum -> DATA -> payload -> OKAY
            b"DATA00000004".to_vec(),
            b"OKAY".to_vec(),
            ok_end,
        ]);
        let data = [1u8, 2, 3, 4];
        let mut fb = Fastboot::new(&mut mock);
        let mut progressed = 0u64;
        fb.bl2_boot(
            4,
            |_off, buf| {
                buf.copy_from_slice(&data);
                Ok(())
            },
            |n| progressed += n,
            false,
        )
        .unwrap();

        assert_eq!(progressed, 4);
        assert_eq!(mock.out[0], b"getvar:cbw");
        assert_eq!(mock.out[1], b"download:00000004");
        assert_eq!(mock.out[2], &data);
        assert_eq!(mock.out[3], b"setvar:checksum");
        assert_eq!(mock.out[4], add_sum(&data).to_le_bytes().to_vec());
        assert_eq!(mock.out[5], b"getvar:cbw");
    }
}
