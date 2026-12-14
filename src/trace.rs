//! Optional JSONL USB trace for debugging.
//!
//! Large payloads are summarized (length + SHA1 + head/tail) so a full burn
//! does not produce a gigabyte trace file.

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use sha1::{Digest, Sha1};

struct Trace {
    file: File,
}

static TRACE: OnceLock<Mutex<Trace>> = OnceLock::new();

pub fn init(path: &Path) -> Result<()> {
    let file =
        File::create(path).with_context(|| format!("create trace file {}", path.display()))?;
    let _ = TRACE.set(Mutex::new(Trace { file }));
    Ok(())
}

pub fn is_enabled() -> bool {
    TRACE.get().is_some()
}

pub fn out(data: &[u8]) {
    log("out", data);
}

pub fn input(data: &[u8]) {
    log("in", data);
}

fn log(dir: &str, data: &[u8]) {
    let Some(trace) = TRACE.get() else { return };
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let digest = hex::encode(Sha1::digest(data));
    let head_len = data.len().min(64);
    let tail_start = data.len().saturating_sub(64);
    let head = hex::encode(&data[..head_len]);
    let tail = hex::encode(&data[tail_start..]);
    let line = serde_json::json!({
        "ts_ms": ts,
        "dir": dir,
        "len": data.len(),
        "sha1": digest,
        "head": head,
        "tail": tail,
    });
    if let Ok(mut t) = trace.lock() {
        let _ = writeln!(t.file, "{line}");
        let _ = t.file.flush();
    }
}
