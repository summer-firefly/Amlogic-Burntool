use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "amlburn",
    version,
    about = "Amlogic DNL USB burning tool (from-scratch implementation)",
    long_about = None,
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Compatibility: `amlburn -p package.img ...` is treated as `burn`.
    #[command(flatten)]
    pub burn: BurnArgs,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show Amlogic package information
    Info(InfoArgs),
    /// List attached Amlogic USB devices
    Devices,
    /// Burn an Amlogic package over USB in DNL mode
    Burn(BurnArgs),
    /// Ask a device in U-Boot fastboot to reboot
    Reboot(RebootArgs),
}

#[derive(Debug, Args, Clone)]
pub struct RebootArgs {
    /// Select a specific DNL device by USB serial number
    #[arg(short = 's', long = "serial", value_name = "SERIAL")]
    pub serial: Option<String>,

    /// Seconds to wait for a device
    #[arg(long, value_name = "SECS", default_value_t = 10)]
    pub wait: u64,
}

#[derive(Debug, Args, Clone)]
pub struct InfoArgs {
    /// Path to the Amlogic upgrade package (.img)
    #[arg(short = 'p', long = "package", value_name = "PATH")]
    pub package: PathBuf,

    /// Verify every partition payload against its VERIFY item (SHA1)
    #[arg(long)]
    pub verify: bool,
}

#[derive(Debug, Args, Clone)]
pub struct BurnArgs {
    /// Path to the Amlogic upgrade package (.img)
    #[arg(short = 'p', long = "package", value_name = "PATH")]
    pub package: Option<PathBuf>,

    /// Select a specific DNL device by USB serial number
    #[arg(short = 's', long = "serial", value_name = "SERIAL")]
    pub serial: Option<String>,

    /// Reboot after a successful burn: 0 or 1 (default 0)
    #[arg(short = 'r', long = "reboot", value_name = "0|1", default_value_t = 0)]
    pub reboot: u8,

    /// Erase the whole flash before burning: 0 or 1 (default 1)
    #[arg(
        short = 'e',
        long = "erase-flash",
        value_name = "0|1",
        default_value_t = 1
    )]
    pub erase_flash: u8,

    /// Erase the bootloader before burning: 0 or 1 (default 1)
    #[arg(
        short = 'b',
        long = "erase-bootloader",
        value_name = "0|1",
        default_value_t = 1
    )]
    pub erase_bootloader: u8,

    /// USB password key file (reserved; encrypted packages are not supported yet)
    #[arg(short = 'k', long = "password-key", value_name = "PATH")]
    pub password_key: Option<PathBuf>,

    /// Streaming terminal output (default); kept for compatibility
    #[arg(long)]
    pub plain: bool,

    /// Use the full-screen TUI instead of streaming terminal output
    #[arg(long)]
    pub tui: bool,

    /// Show protocol-level messages
    #[arg(long)]
    pub verbose: bool,

    /// Write a machine-readable USB trace to this file
    #[arg(long, value_name = "PATH")]
    pub trace: Option<PathBuf>,

    /// Perform the ROM/BL2/BL2E handshake and stop before erasing or writing
    #[arg(long)]
    pub dry_run: bool,

    /// Write only the named partition(s); skips erase and bootloader
    #[arg(long, value_name = "PARTITION")]
    pub only: Vec<String>,

    /// Skip the local SHA1 pre-check
    #[arg(long)]
    pub no_precheck: bool,

    /// Seconds to wait for an Amlogic device at each re-enumeration
    #[arg(long, value_name = "SECS", default_value_t = 60)]
    pub wait: u64,

    /// Wait for a device instead of failing immediately when none is attached
    #[arg(long)]
    pub wait_device: bool,
}

impl BurnArgs {
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.reboot > 1 {
            anyhow::bail!("-r must be 0 or 1");
        }
        if self.erase_flash > 1 {
            anyhow::bail!("-e must be 0 or 1");
        }
        if self.erase_bootloader > 1 {
            anyhow::bail!("-b must be 0 or 1");
        }
        if self.package.is_none() {
            anyhow::bail!("aml package img path not specified (use -p <package>)");
        }
        Ok(())
    }
}
