//! Host-side build helpers, run through cargo aliases (`.cargo/config.toml`).
//!
//! `cargo dist`: build the release firmware, then write `.bin` and `.hex`
//! next to the ELF with the `rust-objcopy` that ships with the Rust
//! toolchain (no extra installs).

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const FIRMWARE: &str = "stm32-ssh-terminal";
const TARGET: &str = "thumbv7em-none-eabihf";
/// Start of flash, where the .bin goes.
const FLASH_START: u32 = 0x0800_0000;
/// Program region (memory.x): the configuration sectors follow it.
const FLASH_PROGRAM: u32 = 1792 * 1024;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("dist") => dist(),
        _ => Err("usage: cargo dist".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn dist() -> Result<(), String> {
    let root = workspace_root();
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    // The default target in .cargo/config.toml is the MCU.
    run(Command::new(&cargo).current_dir(&root).args(["build", "--release", "-p", FIRMWARE]))?;

    let target_dir = env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| root.join("target"));
    let elf = target_dir.join(TARGET).join("release").join(FIRMWARE);
    if !elf.is_file() {
        return Err(format!("{} not found", elf.display()));
    }
    let objcopy = objcopy()?;
    let bin = elf.with_extension("bin");
    let hex = elf.with_extension("hex");
    run(Command::new(&objcopy).args([OsStr::new("-O"), OsStr::new("binary"), elf.as_os_str(), bin.as_os_str()]))?;
    run(Command::new(&objcopy).args([OsStr::new("-O"), OsStr::new("ihex"), elf.as_os_str(), hex.as_os_str()]))?;

    // The .bin runs from the lowest to the highest loaded address: it must
    // fit the program region and not reach the configuration sectors.
    let size = fs::metadata(&bin).map_err(|e| format!("{}: {e}", bin.display()))?.len();
    if size == 0 || size > u64::from(FLASH_PROGRAM) {
        return Err(format!("{}: {size} bytes, expected 1..={FLASH_PROGRAM}", bin.display()));
    }
    println!();
    println!("{}  ({size} bytes, write at {FLASH_START:#010x})", bin.display());
    println!("{}", hex.display());
    println!(
        "flash used: {:#010x}..{:#010x} ({}% of the program region)",
        FLASH_START,
        FLASH_START + size as u32,
        size * 100 / u64::from(FLASH_PROGRAM)
    );
    Ok(())
}

fn workspace_root() -> PathBuf {
    // xtask/ is directly below the workspace root.
    let manifest = env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("xtask"));
    manifest.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."))
}

/// `rust-objcopy` from the active toolchain:
/// `<sysroot>/lib/rustlib/<host>/bin/rust-objcopy`.
fn objcopy() -> Result<PathBuf, String> {
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let sysroot = output(Command::new(&rustc).args(["--print", "sysroot"]))?;
    let version = output(Command::new(&rustc).arg("-vV"))?;
    let host = version
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .ok_or("could not find the host triple in `rustc -vV`")?;
    let path = Path::new(sysroot.trim())
        .join("lib/rustlib")
        .join(host)
        .join("bin")
        .join(format!("rust-objcopy{}", env::consts::EXE_SUFFIX));
    if path.is_file() {
        Ok(path)
    } else {
        Err(format!("{} not found (install it with: rustup component add llvm-tools)", path.display()))
    }
}

fn run(cmd: &mut Command) -> Result<(), String> {
    let status = cmd.status().map_err(|e| format!("{cmd:?}: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("{cmd:?} failed ({status})")) }
}

fn output(cmd: &mut Command) -> Result<String, String> {
    let out = cmd.output().map_err(|e| format!("{cmd:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!("{cmd:?} failed ({})", out.status));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("{cmd:?}: {e}"))
}
