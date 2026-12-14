//! Running other programs, one function per concern.
//!
//! Everything this tool does that is not file copying is "run cargo somewhere with these arguments",
//! and the two places that matters are `cargo` for the workspace's own builds and `zip` writing for
//! the artifacts.

use std::path::Path;
use std::process::Command;

use crate::{Error, Result};

/// The host triple for native builds (tools, editor packaging).
#[cfg(target_os = "windows")]
pub const HOST_TARGET: &str = "x86_64-pc-windows-msvc";
#[cfg(target_os = "linux")]
pub const HOST_TARGET: &str = "x86_64-unknown-linux-gnu";

/// Runs cargo in `dir` with `args`, inheriting the console so the build's own output is the log.
///
/// `dir` is load-bearing rather than cosmetic: cargo resolves `.cargo/config.toml` from the working
/// directory's ancestors, so where the command runs is what decides which target triple a build
/// uses. Each call site says which directory it needs and why.
pub fn cargo(dir: &Path, args: &[&str]) -> Result<()> {
    run(dir, "cargo", args)
}

/// Runs a cargo command that targets Windows. On a Windows host that is the native cargo/MSVC
/// linker; on Linux it goes through `cargo-xwin` with the x86 CRT/SDK (`--xwin-arch x86`, which
/// cargo-xwin does not enable by default) and clang-cl/lld-link.
pub fn cargo_windows(dir: &Path, args: &[&str]) -> Result<()> {
    if cfg!(target_os = "windows") {
        return cargo(dir, args);
    }

    println!("    ({}) cargo xwin {}", dir.display(), args.join(" "));

    let mut command = Command::new("cargo");
    command.current_dir(dir).arg("xwin");
    // `cargo xwin build --xwin-arch x86 <args after subcommand>` — keep the flag right after the
    // cargo subcommand, the position cargo-xwin itself documents.
    if let Some((subcommand, rest)) = args.split_first() {
        command
            .arg(subcommand)
            .args(["--xwin-arch", "x86"])
            .args(rest);
    }

    let status = command
        .status()
        .map_err(|error| Error::new(format!("cannot run cargo xwin: {error}")))?;

    if status.success() {
        return Ok(());
    }

    Err(Error::new(format!(
        "`cargo xwin {}` failed ({status}) in {}",
        args.join(" "),
        dir.display()
    )))
}

/// Runs a program in `dir`, failing with the exit status when it does not succeed.
pub fn run(dir: &Path, program: &str, args: &[&str]) -> Result<()> {
    println!("    ({}) {} {}", dir.display(), program, args.join(" "));

    let status = Command::new(program)
        .args(args)
        .current_dir(dir)
        .status()
        .map_err(|error| Error::new(format!("cannot run {program}: {error}")))?;

    if status.success() {
        return Ok(());
    }

    Err(Error::new(format!(
        "`{program} {}` failed ({status}) in {}",
        args.join(" "),
        dir.display()
    )))
}

/// Runs cargo in `dir` with `args` while `env` is set to `value`, then removes it again.
///
/// The editor's packaging needs exactly one variable (`TAS_EDITOR_SKIP_MOD_BUILD`) set for exactly
/// one invocation, and setting it in the parent process — the way the PowerShell script did — leaks
/// it into everything this tool runs afterwards. Here it is set on the child only.
pub fn cargo_with_env(dir: &Path, args: &[&str], env: &str, value: &str) -> Result<()> {
    println!(
        "    ({}) {env}={value} cargo {}",
        dir.display(),
        args.join(" ")
    );

    let status = Command::new("cargo")
        .args(args)
        .current_dir(dir)
        .env(env, value)
        .status()
        .map_err(|error| Error::new(format!("cannot run cargo: {error}")))?;

    if status.success() {
        return Ok(());
    }

    Err(Error::new(format!(
        "`cargo {}` failed ({status}) in {}",
        args.join(" "),
        dir.display()
    )))
}
