//! `/bin/logctl`: NaOS unified log query and administration CLI.

#![allow(unexpected_cfgs)]

mod cli;
mod client;
mod format;

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use cli::{Command, parse_args};
#[cfg(target_os = "naos")]
use client::{LogServiceClient, pump_query};
#[cfg(target_os = "naos")]
use format::{format_stats, format_units_table};
use format::resolve_color;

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

    #[cfg(target_os = "naos")]
    {
        let mut sdir = naos_sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            sdir = boot.service_directory().raw();
        });

        match opts.command {
            Command::Query => {
                let mut client = client::naos_client::NaosLogClient::connect(sdir, opts.follow)?;
                let mut stdout = io::stdout().lock();
                let mut stderr = io::stderr().lock();
                pump_query(&mut client, &opts, use_color, &mut stdout, &mut stderr)
            }
            Command::ListUnits => {
                let mut client = client::naos_client::NaosLogClient::connect(sdir, false)?;
                let units = client.list_units()?;
                print!("{}", format_units_table(&units));
                Ok(())
            }
            Command::Stats => {
                let mut client = client::naos_client::NaosLogClient::connect(sdir, false)?;
                let stats = client.get_stats()?;
                print!("{}", format_stats(&stats));
                Ok(())
            }
            Command::Rotate(target) => {
                let mut admin = client::naos_client::NaosAdminClient::connect(sdir)?;
                admin.rotate(target as u8)
            }
            Command::Flush => {
                let mut admin = client::naos_client::NaosAdminClient::connect(sdir)?;
                admin.flush()
            }
            Command::SetLevel { level, ref unit } => {
                let mut admin = client::naos_client::NaosAdminClient::connect(sdir)?;
                admin.set_level(level as u8, unit.as_deref())
            }
        }
    }

    #[cfg(not(target_os = "naos"))]
    {
        let _ = (use_color, opts);
        Err(String::from(
            "logctl requires target_os = \"naos\" to connect to naos://system/log",
        ))
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("logctl: {err}");
            ExitCode::FAILURE
        }
    }
}
