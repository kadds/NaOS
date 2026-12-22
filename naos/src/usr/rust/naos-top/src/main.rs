//! Multi-applet NaOS observability CLI & TUI (`top`, `mpstat`, `vmstat`, `slabtop`, `svcls`, `svctop`, `iostat`, `iotop`).

mod format;
mod stat;
mod ui;

use std::env;
use std::path::Path;
use std::process;
use std::time::Duration;

use naos_obs::{MockTelemetrySource, ProcessControl, SortKey, TelemetrySource};

use crate::stat::StatOptions;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Applet {
    Top,
    Mpstat,
    Vmstat,
    Slabtop,
    Svcls,
    Svctop,
    Iostat,
    Iotop,
}

impl Applet {
    fn from_name(name: &str) -> Self {
        match name {
            "mpstat" => Self::Mpstat,
            "vmstat" => Self::Vmstat,
            "slabtop" => Self::Slabtop,
            "svcls" => Self::Svcls,
            "svctop" => Self::Svctop,
            "iostat" => Self::Iostat,
            "iotop" => Self::Iotop,
            _ => Self::Top,
        }
    }
}

struct CliArgs {
    applet: Applet,
    batch: bool,
    json: bool,
    demo: bool,
    thread_mode: bool,
    pid_filter: Option<u64>,
    interval: Duration,
    count: Option<u64>,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut args = env::args();
    let argv0 = args.next().unwrap_or_else(|| "top".into());
    let base = Path::new(&argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("top");
    let mut applet = Applet::from_name(base);
    let mut batch = false;
    let mut json = false;
    let mut demo = false;
    let mut thread_mode = false;
    let mut pid_filter = None;
    let mut interval_secs = 1.0f64;
    let mut count: Option<u64> = None;
    let mut positional: Vec<String> = Vec::new();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                process::exit(0);
            }
            "-b" | "--batch" => batch = true,
            "--json" => json = true,
            "--demo" => demo = true,
            "-H" => thread_mode = true,
            "--applet" => {
                let name = args.next().ok_or("--applet requires a name")?;
                applet = Applet::from_name(&name);
            }
            "-d" => {
                let v = args.next().ok_or("-d requires seconds")?;
                interval_secs = v.parse::<f64>().map_err(|_| format!("invalid -d: {v}"))?;
            }
            "-n" => {
                let v = args.next().ok_or("-n requires count")?;
                count = Some(v.parse::<u64>().map_err(|_| format!("invalid -n: {v}"))?);
            }
            "-p" => {
                let v = args.next().ok_or("-p requires pid")?;
                pid_filter = Some(v.parse::<u64>().map_err(|_| format!("invalid -p: {v}"))?);
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option: {other}"));
            }
            other => positional.push(other.to_string()),
        }
    }

    // Classic Unix `stat [interval [count]]` positional arguments for non-top applets.
    if applet != Applet::Top {
        if let Some(first) = positional.first() {
            interval_secs = first
                .parse::<f64>()
                .map_err(|_| format!("invalid interval: {first}"))?;
        }
        if let Some(second) = positional.get(1) {
            count = Some(
                second
                    .parse::<u64>()
                    .map_err(|_| format!("invalid count: {second}"))?,
            );
        }
        if count.is_none() && positional.is_empty() && matches!(applet, Applet::Svcls | Applet::Vmstat | Applet::Mpstat | Applet::Iostat | Applet::Slabtop) {
            count = Some(1);
        }
    }

    let interval = Duration::from_secs_f64(interval_secs.clamp(0.1, 3600.0));
    Ok(CliArgs {
        applet,
        batch,
        json,
        demo,
        thread_mode,
        pid_filter,
        interval,
        count,
    })
}

fn print_help() {
    println!(
        "NaOS System Observability Suite (top / mpstat / vmstat / slabtop / svcls / svctop / iostat / iotop)\n\
         Usage:\n\
         \ttop [-b] [-n count] [-d sec] [-p pid] [-H] [--demo]\n\
         \tmpstat|vmstat|slabtop|svcls|svctop|iostat|iotop [interval [count]] [--json] [--demo]\n\
         \tnaos-top --applet <name> ..."
    );
}

fn dispatch<S: TelemetrySource + ProcessControl>(source: &mut S, cli: &CliArgs) -> Result<(), String> {
    let opts = StatOptions {
        interval: cli.interval,
        count: cli.count,
        json: cli.json,
        pid_filter: cli.pid_filter,
        thread_mode: cli.thread_mode,
        sort_key: SortKey::Cpu,
    };
    match cli.applet {
        Applet::Top => {
            if cli.batch {
                stat::run_top_batch(source, &opts)
            } else {
                ui::run_tui(source, cli.interval, cli.count, cli.pid_filter, cli.thread_mode)
            }
        }
        Applet::Mpstat => stat::run_mpstat(source, &opts),
        Applet::Vmstat => stat::run_vmstat(source, &opts),
        Applet::Slabtop => stat::run_slabtop(source, &opts),
        Applet::Svcls | Applet::Svctop => stat::run_svcls(source, &opts),
        Applet::Iostat => stat::run_iostat(source, &opts),
        Applet::Iotop => stat::run_iotop(source, &opts),
    }
}

fn main() {
    #[cfg(target_os = "naos")]
    let sd_raw = {
        // Capture the fd-0 TerminalSlave handle before init_cli() moves inherited_fds into std.
        let mut stdin_raw = naos_sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            stdin_raw = boot.inherited_fd_handle(0);
        });
        if stdin_raw != naos_sys::HANDLE_INVALID {
            naos_tui::terminal::register_naos_stdin_handle(stdin_raw);
        }
        if let Err(err) = naos_runtime::init_cli() {
            eprintln!("naos-top: init_cli failed: {err:?}");
            process::exit(1);
        }
        let mut sd = naos_sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            sd = boot.service_directory().raw();
        });
        sd
    };

    let cli = match parse_args() {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("error: {msg}");
            process::exit(2);
        }
    };

    let result = if cli.demo {
        let mut mock = MockTelemetrySource::new();
        dispatch(&mut mock, &cli)
    } else {
        #[cfg(target_os = "naos")]
        {
            match naos_obs::naos_live::NaosTelemetrySource::connect(sd_raw) {
                Ok(mut live) => dispatch(&mut live, &cli),
                Err(e) => Err(format!("connect NaOS telemetry: {e}")),
            }
        }
        #[cfg(not(target_os = "naos"))]
        {
            let mut mock = MockTelemetrySource::new();
            dispatch(&mut mock, &cli)
        }
    };

    if let Err(err) = result {
        eprintln!("naos-top: {err}");
        process::exit(1);
    }
}
