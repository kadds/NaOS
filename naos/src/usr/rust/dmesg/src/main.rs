//! `/bin/dmesg`: NaOS kernel log reader over `KernelLog` (`naos://kernel/log`)
//! and archived log files (`-F/--file`).

#![allow(unexpected_cfgs)]

mod cli;
mod format;
mod source;

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use cli::parse_args;
#[cfg(target_os = "naos")]
use format::format_ring_info;
use format::resolve_color;
#[cfg(target_os = "naos")]
use source::LogSource;
use source::{FileLogSource, pump_logs};

fn run() -> Result<(), String> {
    let opts = parse_args(std::env::args().skip(1))?;
    if opts.help {
        print!("{}", cli::usage());
        return Ok(());
    }

    #[cfg(target_os = "naos")]
    naos_runtime::init_cli().map_err(|e| format!("init_cli failed: {e}"))?;

    let is_tty = io::stdout().is_terminal();
    let use_color = resolve_color(opts.color, is_tty);

    if let Some(ref path) = opts.file {
        let mut src = FileLogSource::open(path)?;
        let mut stdout = io::stdout().lock();
        let mut stderr = io::stderr().lock();
        return pump_logs(&mut src, &opts, use_color, &mut stdout, &mut stderr);
    }

    #[cfg(target_os = "naos")]
    {
        let mut sdir = naos_sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            sdir = boot.service_directory().raw();
        });
        let mut src = source::naos_kernel::KernelLogSource::connect(sdir, opts.follow)?;
        if opts.info {
            let info = src.get_info()?;
            print!("{}", format_ring_info(&info));
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        let mut stderr = io::stderr().lock();
        pump_logs(&mut src, &opts, use_color, &mut stdout, &mut stderr)
    }

    #[cfg(not(target_os = "naos"))]
    {
        let _ = use_color;
        Err(String::from(
            "reading the NaOS kernel log ring requires target_os = \"naos\" (use -F/--file on host)",
        ))
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("dmesg: {err}");
            ExitCode::FAILURE
        }
    }
}
