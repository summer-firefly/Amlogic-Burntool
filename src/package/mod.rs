//! Amlogic AMLIMG v2 package parser.
//!
//! Layout (verified against `aml_upgrade_package_ab_dr.img`):
//! - 0x40-byte global header: crc32, version, magic 0x27B51956,
//!   u64 total size, u32 kind, u32 item count.
//! - from 0x40: `item_count` records of 0x240 bytes:
//!   u32 id, u32 flags, u64 reserved, u64 offset, u64 size,
//!   char maintype[0x100], char name[0x100].
//! - payloads follow the item table, 4-byte aligned.
//!
//! `VERIFY/<partition>` items contain the ASCII command
//! `sha1sum <40 lowercase hex>`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha1::{Digest, Sha1};

pub const AML_MAGIC: u32 = 0x27B5_1956;
pub const HEADER_SIZE: usize = 0x40;
pub const ITEM_SIZE: usize = 0x240;
pub const SPARSE_FLAG: u32 = 0xFE;

#[derive(Debug, Clone)]
pub struct ImageHeader {
    pub crc: u32,
    pub version: u32,
    pub magic: u32,
    pub total_size: u64,
    pub kind: u32,
    pub item_count: u32,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub id: u32,
    pub flags: u32,
    pub offset: u64,
    pub size: u64,
    pub maintype: String,
    pub name: String,
}

impl Item {
    pub fn key(&self) -> (&str, &str) {
        (&self.maintype, &self.name)
    }

    pub fn is_sparse(&self) -> bool {
        // 0xFE = Android sparse; 0x1FE/0x2FE are UBI/UBIFS, not sparse.
        self.flags == SPARSE_FLAG
    }
}

#[derive(Debug, Clone, Default)]
pub struct PlatformConf {
    pub platform: Option<u32>,
    pub soctype: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Partition {
    pub name: String,
    pub offset: u64,
    pub size: u64,
    pub sparse: bool,
    /// Full command text from the matching VERIFY item, e.g. `sha1sum abc...`.
    pub verify_cmd: Option<String>,
    /// Parsed 40-char SHA1, if present.
    pub sha1: Option<String>,
}

pub struct AmlImage {
    pub path: PathBuf,
    pub file: File,
    pub header: ImageHeader,
    pub items: Vec<Item>,
    pub partitions: Vec<Partition>,
    pub platform: PlatformConf,
}

impl AmlImage {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut file =
            File::open(&path).with_context(|| format!("open package {}", path.display()))?;
        let file_len = file.metadata()?.len();

        let mut header_buf = [0u8; HEADER_SIZE];
        file.read_exact(&mut header_buf)
            .with_context(|| format!("read header {}", path.display()))?;

        let crc = u32::from_le_bytes(header_buf[0x00..0x04].try_into().unwrap());
        let version = u32::from_le_bytes(header_buf[0x04..0x08].try_into().unwrap());
        let magic = u32::from_le_bytes(header_buf[0x08..0x0C].try_into().unwrap());
        let total_size = u64::from_le_bytes(header_buf[0x0C..0x14].try_into().unwrap());
        let kind = u32::from_le_bytes(header_buf[0x14..0x18].try_into().unwrap());
        let item_count = u32::from_le_bytes(header_buf[0x18..0x1C].try_into().unwrap());

        if magic != AML_MAGIC {
            bail!(
                "invalid AML package magic 0x{:08x} (expected 0x{:08x})",
                magic,
                AML_MAGIC
            );
        }
        if version != 2 {
            bail!("unsupported AML package version {version} (expected 2)");
        }
        if total_size != file_len {
            bail!(
                "package size mismatch: header says {} bytes, file is {} bytes",
                total_size,
                file_len
            );
        }
        if item_count == 0 || item_count > 4096 {
            bail!("suspicious item count {item_count}");
        }

        let table_end = HEADER_SIZE as u64 + item_count as u64 * ITEM_SIZE as u64;
        if table_end > file_len {
            bail!("item table (ends at 0x{table_end:x}) exceeds file size");
        }

        let mut items = Vec::with_capacity(item_count as usize);
        let mut rec = [0u8; ITEM_SIZE];
        for idx in 0..item_count {
            file.read_exact(&mut rec)
                .with_context(|| format!("read item record {idx}"))?;
            let id = u32::from_le_bytes(rec[0x00..0x04].try_into().unwrap());
            let flags = u32::from_le_bytes(rec[0x04..0x08].try_into().unwrap());
            let offset = u64::from_le_bytes(rec[0x10..0x18].try_into().unwrap());
            let size = u64::from_le_bytes(rec[0x18..0x20].try_into().unwrap());
            let maintype = cstr(&rec[0x20..0x120]);
            let name = cstr(&rec[0x120..0x220]);

            if offset > file_len || size > file_len || offset.checked_add(size).is_none() {
                bail!(
                    "item {idx} ({maintype}/{name}) has invalid range offset=0x{offset:x} size=0x{size:x}"
                );
            }
            if offset + size > file_len {
                bail!(
                    "item {idx} ({maintype}/{name}) exceeds package: offset=0x{offset:x} size=0x{size:x} file=0x{file_len:x}"
                );
            }
            items.push(Item {
                id,
                flags,
                offset,
                size,
                maintype,
                name,
            });
        }

        let platform = read_platform_conf(&mut file, &items).unwrap_or_default();

        let mut partitions = Vec::new();
        for item in &items {
            if item.maintype != "PARTITION" {
                continue;
            }
            let verify_item = items
                .iter()
                .find(|v| v.maintype == "VERIFY" && v.name == item.name);
            let mut verify_cmd = None;
            let mut sha1 = None;
            if let Some(v) = verify_item {
                let mut buf = vec![0u8; v.size as usize];
                file.seek(SeekFrom::Start(v.offset))?;
                file.read_exact(&mut buf)?;
                let text = String::from_utf8_lossy(&buf).trim().to_string();
                if let Some(rest) = text.strip_prefix("sha1sum ") {
                    let h = rest
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if h.len() == 40 && h.chars().all(|c| c.is_ascii_hexdigit()) {
                        sha1 = Some(h);
                    }
                }
                verify_cmd = Some(text);
            }
            partitions.push(Partition {
                name: item.name.clone(),
                offset: item.offset,
                size: item.size,
                sparse: item.is_sparse(),
                verify_cmd,
                sha1,
            });
        }

        Ok(Self {
            path,
            file,
            header: ImageHeader {
                crc,
                version,
                magic,
                total_size,
                kind,
                item_count,
            },
            items,
            partitions,
            platform,
        })
    }

    pub fn item(&self, maintype: &str, name: &str) -> Option<&Item> {
        self.items
            .iter()
            .find(|i| i.maintype == maintype && i.name == name)
    }

    pub fn item_required(&self, maintype: &str, name: &str) -> Result<&Item> {
        self.item(maintype, name)
            .ok_or_else(|| anyhow::anyhow!("package has no item {maintype}/{name}"))
    }

    pub fn partition(&self, name: &str) -> Option<&Partition> {
        self.partitions.iter().find(|p| p.name == name)
    }

    /// Sum of all PARTITION payload sizes, including A/B duplicates.
    /// A/B duplicates are counted because both slots are written.
    pub fn total_partition_bytes(&self) -> u64 {
        self.partitions.iter().map(|p| p.size).sum()
    }

    pub fn read_item(&mut self, item: &Item) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; item.size as usize];
        self.read_item_range(item, 0, &mut buf)?;
        Ok(buf)
    }

    pub fn read_item_range(&mut self, item: &Item, offset: u64, buf: &mut [u8]) -> Result<()> {
        if offset + buf.len() as u64 > item.size {
            bail!(
                "read {}/{} out of item {}/{} (size 0x{:x})",
                offset,
                buf.len(),
                item.maintype,
                item.name,
                item.size
            );
        }
        self.file.seek(SeekFrom::Start(item.offset + offset))?;
        self.file.read_exact(buf)?;
        Ok(())
    }

    /// Verify each partition payload locally against its VERIFY item.
    /// Duplicate payload offsets are hashed once.
    pub fn verify_partitions<F>(&mut self, mut progress: F) -> Result<()>
    where
        F: FnMut(u64, u64),
    {
        use std::collections::HashMap;
        let total = self.total_partition_bytes();
        let mut done = 0u64;
        let mut cache: HashMap<(u64, u64), String> = HashMap::new();
        let mut buf = vec![0u8; 1 << 20];

        for p in &self.partitions {
            let Some(expected) = p.sha1.clone() else {
                done += p.size;
                progress(done, total);
                continue;
            };
            let key = (p.offset, p.size);
            let actual = if let Some(v) = cache.get(&key) {
                v.clone()
            } else {
                let mut hasher = Sha1::new();
                let mut left = p.size;
                let mut off = 0u64;
                while left > 0 {
                    let n = std::cmp::min(left as usize, buf.len());
                    self.file.seek(SeekFrom::Start(p.offset + off))?;
                    self.file.read_exact(&mut buf[..n])?;
                    hasher.update(&buf[..n]);
                    off += n as u64;
                    left -= n as u64;
                }
                let digest = hex::encode(hasher.finalize());
                cache.insert(key, digest.clone());
                digest
            };
            if actual != expected {
                bail!(
                    "local SHA1 check failed for partition {}: package has {}, computed {}",
                    p.name,
                    expected,
                    actual
                );
            }
            done += p.size;
            progress(done, total);
        }
        Ok(())
    }
}

fn cstr(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

fn read_platform_conf(file: &mut File, items: &[Item]) -> Result<PlatformConf> {
    let Some(item) = items
        .iter()
        .find(|i| i.maintype == "conf" && i.name == "platform")
    else {
        return Ok(PlatformConf::default());
    };
    let mut buf = vec![0u8; item.size as usize];
    file.seek(SeekFrom::Start(item.offset))?;
    file.read_exact(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut conf = PlatformConf::default();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("Platform:") {
            let v = v.trim();
            let v = v
                .strip_prefix("0x")
                .or_else(|| v.strip_prefix("0X"))
                .unwrap_or(v);
            conf.platform = u32::from_str_radix(v, 16).ok();
        } else if let Some(v) = line.strip_prefix("soctype:") {
            conf.soctype = Some(v.trim().to_string());
        }
    }
    Ok(conf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cstr_handles_nul_padding() {
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(b"USB\0");
        assert_eq!(cstr(&b), "USB");
    }

    #[test]
    fn item_sparse_flag() {
        let mut item = Item {
            id: 0,
            flags: SPARSE_FLAG,
            offset: 0,
            size: 0,
            maintype: "PARTITION".into(),
            name: "persist".into(),
        };
        assert!(item.is_sparse());
        item.flags = 0;
        assert!(!item.is_sparse());
    }

    #[test]
    fn parse_real_package_if_available() {
        let p = std::env::var("AML_TEST_PACKAGE").unwrap_or_else(|_| {
            format!(
                "{}/Desktop/BurnMaterial/img/aml_upgrade_package_ab_dr.img",
                std::env::var("HOME").unwrap_or_default()
            )
        });
        if !Path::new(&p).exists() {
            eprintln!("skip: test package not found at {p}");
            return;
        }
        let img = AmlImage::open(&p).unwrap();
        assert_eq!(img.header.version, 2);
        assert_eq!(img.header.magic, AML_MAGIC);
        assert_eq!(img.header.item_count, 29);
        assert_eq!(img.items.len(), 29);
        assert_eq!(img.platform.soctype.as_deref(), Some("SC2"));
        assert_eq!(img.platform.platform, Some(0x0812));
        assert_eq!(img.partitions.len(), 11);
        assert_eq!(img.total_partition_bytes(), 1_095_596_472);
        let boot = img.partition("boot_a").unwrap();
        assert_eq!(boot.size, 33_554_432);
        let sha1 = boot.sha1.as_deref().expect("boot_a VERIFY item");
        assert_eq!(sha1.len(), 40);
        assert!(sha1.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(img.partition("persist").unwrap().sparse);
        assert!(!img.partition("boot_a").unwrap().sparse);
        assert!(img.item("USB", "UBOOT").is_some());
        assert!(img.item("aml", "usb_flow").is_some());
    }
}
