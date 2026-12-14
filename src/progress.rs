use std::io::IsTerminal;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::format_bytes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageState {
    Start,
    Done,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartState {
    Start,
    Done,
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub package: String,
    pub package_size: u64,
    pub soc: String,
    pub platform: Option<u32>,
    pub partition_count: usize,
    pub partition_bytes: u64,
    pub erase_flash: bool,
    pub erase_bootloader: bool,
    pub reboot: bool,
    pub mode: String,
}

#[derive(Debug, Clone)]
pub enum Event {
    Session(SessionInfo),
    Stage {
        name: String,
        state: StageState,
    },
    Device(String),
    Precheck {
        done: u64,
        total: u64,
    },
    Partition {
        name: String,
        size: u64,
        sparse: bool,
        index: usize,
        total: usize,
        state: PartState,
    },
    PartitionProgress {
        name: String,
        written: u64,
        size: u64,
    },
    Progress {
        label: String,
        done: u64,
        total: u64,
    },
    Overall {
        done: u64,
        total: u64,
    },
    Log(String),
    Warn(String),
    Success {
        elapsed: Duration,
    },
    Failure {
        message: String,
    },
}

pub trait Reporter {
    fn report(&mut self, event: Event);
}

const STAGE_WIDTH: usize = 24;
const PART_WIDTH: usize = 16;
const BAR_WIDTH: usize = 20;

/// Streaming terminal output (the default).  Dynamic progress uses `\r` when
/// stderr is a TTY and falls back to periodic lines when redirected.
pub struct PlainReporter {
    pub verbose: bool,
    tty: bool,
    started: Instant,
    line_open: bool,
    stage_started: Instant,
    waiting_announced: bool,
    last_precheck_pct: i64,
    last_part_pct: i64,
    last_progress_pct: i64,
    last_unknown_step: u64,
    part_started: Instant,
    progress_label: String,
    progress_started: Instant,
    current_part: Option<(String, u64)>,
    partitions_done: usize,
    total_done: u64,
    total_all: u64,
}

impl PlainReporter {
    pub fn new(verbose: bool) -> Self {
        Self {
            verbose,
            tty: std::io::stderr().is_terminal(),
            started: Instant::now(),
            line_open: false,
            stage_started: Instant::now(),
            waiting_announced: false,
            last_precheck_pct: -1,
            last_part_pct: -1,
            last_progress_pct: -1,
            last_unknown_step: u64::MAX,
            part_started: Instant::now(),
            progress_label: String::new(),
            progress_started: Instant::now(),
            current_part: None,
            partitions_done: 0,
            total_done: 0,
            total_all: 0,
        }
    }

    fn elapsed(&self) -> String {
        fmt_duration(self.started.elapsed())
    }

    fn finish_line(&mut self) {
        if self.line_open {
            eprintln!();
            self.line_open = false;
        }
    }

    fn finish_progress_line(&mut self, text: &str) {
        if self.tty {
            eprint!("\r\x1b[2K{text}\n");
            self.line_open = false;
        } else {
            println!("{text}");
        }
    }

    fn progress_line(&mut self, text: &str) {
        if self.tty {
            eprint!("\r\x1b[2K{text}");
            self.line_open = true;
        } else {
            println!("{text}");
        }
    }

    fn speed_eta(&self, done: u64, total: u64, since: Instant) -> (f64, Option<u64>) {
        let secs = since.elapsed().as_secs_f64().max(0.001);
        let speed = done as f64 / secs;
        let eta = if speed > 1.0 && total >= done {
            Some(((total - done) as f64 / speed) as u64)
        } else {
            None
        };
        (speed, eta)
    }

    fn print_overall(&mut self) {
        if self.total_all == 0 {
            return;
        }
        let pct = percent(self.total_done, self.total_all);
        println!(
            "[{}] Overall  [{}] {:5.1}%  {:>10} / {:>10}",
            self.elapsed(),
            progress_bar(pct as f64),
            pct as f64,
            format_bytes(self.total_done),
            format_bytes(self.total_all)
        );
    }
}

impl Drop for PlainReporter {
    fn drop(&mut self) {
        self.finish_line();
    }
}

impl Reporter for PlainReporter {
    fn report(&mut self, event: Event) {
        match event {
            Event::Session(info) => {
                let path = Path::new(&info.package);
                let file = path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| info.package.clone());
                println!("amlburn v{} - Amlogic DNL", env!("CARGO_PKG_VERSION"));
                println!("Package : {file}");
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    println!("          {}", parent.display());
                }
                println!(
                    "          AMLIMG v2  |  {}  |  {}{}  |  {} partitions  |  {} to write",
                    format_bytes(info.package_size),
                    info.soc,
                    info.platform
                        .map(|p| format!(" (0x{p:04x})"))
                        .unwrap_or_default(),
                    info.partition_count,
                    format_bytes(info.partition_bytes)
                );
                println!(
                    "Options : erase flash={}  |  erase bootloader={}  |  reboot={}  |  mode={}",
                    yes_no(info.erase_flash),
                    yes_no(info.erase_bootloader),
                    yes_no(info.reboot),
                    info.mode
                );
                println!();
            }
            Event::Stage { name, state } => match state {
                StageState::Start => {
                    self.finish_line();
                    self.stage_started = Instant::now();
                    self.waiting_announced = name == "Waiting for device";
                    if self.waiting_announced {
                        println!("[{}] {:<STAGE_WIDTH$} ...", self.elapsed(), name);
                    }
                }
                StageState::Done => {
                    if name == "Waiting for device" && self.waiting_announced {
                        // The Device line already announced the transition.
                        self.waiting_announced = false;
                        return;
                    }
                    self.finish_line();
                    let secs = self.stage_started.elapsed().as_secs_f64();
                    println!(
                        "[{}] {:<STAGE_WIDTH$} OK  {:.1}s",
                        self.elapsed(),
                        name,
                        secs
                    );
                }
                StageState::Skip => {
                    self.finish_line();
                    println!("[{}] {:<STAGE_WIDTH$} SKIP", self.elapsed(), name);
                }
            },
            Event::Device(d) => {
                self.finish_line();
                println!("[{}] Device: {d}", self.elapsed());
            }
            Event::Precheck { done, total } => {
                let pct = percent(done, total);
                let pct_i = pct as i64;
                if pct_i == self.last_precheck_pct {
                    return;
                }
                let step = if self.tty { 5 } else { 20 };
                if pct_i / step != self.last_precheck_pct / step {
                    let text = format!(
                        "[{}] {:<STAGE_WIDTH$} [{}] {:5.1}%  {:>10} / {:>10}",
                        self.elapsed(),
                        "SHA1 check",
                        progress_bar(pct as f64),
                        pct as f64,
                        format_bytes(done),
                        format_bytes(total)
                    );
                    self.progress_line(&text);
                    self.last_precheck_pct = pct_i;
                }
            }
            Event::Partition {
                name,
                size,
                sparse,
                index,
                total,
                state,
            } => match state {
                PartState::Start => {
                    self.finish_line();
                    self.last_part_pct = -1;
                    self.part_started = Instant::now();
                    self.current_part = Some((name.clone(), size));
                    println!(
                        "[{}] [{index:>2}/{total}] {:<PART_WIDTH$} {:>10}  {}",
                        self.elapsed(),
                        name,
                        format_bytes(size),
                        if sparse { "sparse" } else { "normal" }
                    );
                }
                PartState::Done => {
                    let secs = self.part_started.elapsed().as_secs_f64();
                    let text = format!(
                        "[{}]         {:<PART_WIDTH$} [{}] {:5.1}%  {:>10} / {:>10}   OK  {:.1}s",
                        self.elapsed(),
                        name,
                        progress_bar(100.0),
                        100.0,
                        format_bytes(size),
                        format_bytes(size),
                        secs
                    );
                    self.finish_progress_line(&text);
                    self.partitions_done += 1;
                    self.current_part = None;
                    self.last_part_pct = -1;
                    self.print_overall();
                }
            },
            Event::PartitionProgress {
                name,
                written,
                size,
            } => {
                let pct = percent(written, size);
                let pct_i = pct as i64;
                if pct_i >= 100 || pct_i == self.last_part_pct {
                    return;
                }
                let step = if self.tty { 5 } else { 10 };
                if pct_i / step != self.last_part_pct / step {
                    let (speed, eta) = self.speed_eta(written, size, self.part_started);
                    let text = format!(
                        "[{}]         {:<PART_WIDTH$} [{}] {:5.1}%  {:>10} / {:>10}  {:5.1} MiB/s  ETA {}",
                        self.elapsed(),
                        name,
                        progress_bar(pct as f64),
                        pct as f64,
                        format_bytes(written),
                        format_bytes(size),
                        speed / 1024.0 / 1024.0,
                        fmt_eta(eta)
                    );
                    self.progress_line(&text);
                    self.last_part_pct = pct_i;
                }
            }
            Event::Progress { label, done, total } => {
                if label != self.progress_label {
                    self.progress_label = label.clone();
                    self.progress_started = Instant::now();
                    self.last_progress_pct = -1;
                }
                if total == 0 {
                    let step = done / (256 * 1024);
                    if step != self.last_unknown_step {
                        let text = format!(
                            "[{}] {:<PART_WIDTH$} {:>10} sent",
                            self.elapsed(),
                            label,
                            format_bytes(done)
                        );
                        self.progress_line(&text);
                        self.last_unknown_step = step;
                    }
                    return;
                }
                let pct = percent(done, total);
                let pct_i = pct as i64;
                if pct_i >= 100 || pct_i == self.last_progress_pct {
                    return;
                }
                let step = if self.tty { 10 } else { 20 };
                if pct_i / step != self.last_progress_pct / step {
                    let (speed, eta) = self.speed_eta(done, total, self.progress_started);
                    let text = format!(
                        "[{}] {:<PART_WIDTH$} [{}] {:5.1}%  {:>10} / {:>10}  {:5.1} MiB/s  ETA {}",
                        self.elapsed(),
                        label,
                        progress_bar(pct as f64),
                        pct as f64,
                        format_bytes(done),
                        format_bytes(total),
                        speed / 1024.0 / 1024.0,
                        fmt_eta(eta)
                    );
                    self.progress_line(&text);
                    self.last_progress_pct = pct_i;
                }
            }
            Event::Overall { done, total } => {
                self.total_done = done;
                self.total_all = total;
            }
            Event::Log(msg) => {
                if self.verbose {
                    self.finish_line();
                    println!("[{}] {msg}", self.elapsed());
                }
            }
            Event::Warn(msg) => {
                self.finish_line();
                println!("[{}] Warning: {msg}", self.elapsed());
            }
            Event::Success { elapsed } => {
                self.finish_line();
                println!();
                let avg = if self.total_done > 0 {
                    self.total_done as f64 / elapsed.as_secs_f64().max(0.001)
                } else {
                    0.0
                };
                if self.partitions_done > 0 {
                    let noun = if self.partitions_done == 1 {
                        "partition"
                    } else {
                        "partitions"
                    };
                    println!(
                        "[{}] Burn completed: {} {}, {} in {} ({:.1} MiB/s)",
                        self.elapsed(),
                        self.partitions_done,
                        noun,
                        format_bytes(self.total_done),
                        fmt_duration(elapsed),
                        avg / 1024.0 / 1024.0
                    );
                } else {
                    println!(
                        "[{}] Completed in {}",
                        self.elapsed(),
                        fmt_duration(elapsed)
                    );
                }
            }
            Event::Failure { message } => {
                self.finish_line();
                println!();
                println!("[{}] Error: {message}", self.elapsed());
            }
        }
    }
}

fn progress_bar(pct: f64) -> String {
    let pct = pct.clamp(0.0, 100.0);
    let filled = ((pct / 100.0) * BAR_WIDTH as f64).round() as usize;
    format!("{}{}", "#".repeat(filled), "-".repeat(BAR_WIDTH - filled))
}

fn percent(done: u64, total: u64) -> u64 {
    if total == 0 {
        100
    } else {
        done.saturating_mul(100).checked_div(total).unwrap_or(100)
    }
}

fn yes_no(v: bool) -> &'static str {
    if v { "yes" } else { "no" }
}

fn fmt_eta(eta: Option<u64>) -> String {
    eta.map(|secs| fmt_duration(Duration::from_secs(secs)))
        .unwrap_or_else(|| "--:--".to_string())
}

fn fmt_duration(d: Duration) -> String {
    let secs = d.as_secs();
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_output_preview() {
        if std::env::var_os("AML_OUTPUT_PREVIEW").is_none() {
            return;
        }
        let mut r = PlainReporter::new(false);
        r.report(Event::Session(SessionInfo {
            package: "/tmp/aml_upgrade_package.img".into(),
            package_size: 562_238_148,
            soc: "SC2".into(),
            platform: Some(0x0812),
            partition_count: 11,
            partition_bytes: 1_095_596_472,
            erase_flash: true,
            erase_bootloader: true,
            reboot: false,
            mode: "full".into(),
        }));
        r.report(Event::Stage {
            name: "Parse package".into(),
            state: StageState::Start,
        });
        r.report(Event::Stage {
            name: "Parse package".into(),
            state: StageState::Done,
        });
        r.report(Event::Stage {
            name: "Waiting for device".into(),
            state: StageState::Start,
        });
        r.report(Event::Device(
            "1b8e:c004 DNL serial=00964011c7811e1b00000000 (fastboot)".into(),
        ));
        r.report(Event::Stage {
            name: "Waiting for device".into(),
            state: StageState::Done,
        });
        r.report(Event::Stage {
            name: "Download SPL (CBW)".into(),
            state: StageState::Start,
        });
        r.report(Event::Progress {
            label: "SPL".into(),
            done: 512 * 1024,
            total: 0,
        });
        r.report(Event::Stage {
            name: "Download SPL (CBW)".into(),
            state: StageState::Done,
        });
        r.report(Event::Stage {
            name: "Write partitions".into(),
            state: StageState::Start,
        });
        r.report(Event::Overall {
            done: 0,
            total: 1_095_596_472,
        });
        r.report(Event::Partition {
            name: "system_a".into(),
            size: 464_564_224,
            sparse: false,
            index: 8,
            total: 11,
            state: PartState::Start,
        });
        r.report(Event::PartitionProgress {
            name: "system_a".into(),
            written: 241_360_000,
            size: 464_564_224,
        });
        r.report(Event::Overall {
            done: 241_360_000,
            total: 1_095_596_472,
        });
        r.report(Event::Partition {
            name: "system_a".into(),
            size: 464_564_224,
            sparse: false,
            index: 8,
            total: 11,
            state: PartState::Done,
        });
        r.report(Event::Stage {
            name: "Write partitions".into(),
            state: StageState::Done,
        });
        r.report(Event::Success {
            elapsed: Duration::from_secs(42),
        });
    }
}
