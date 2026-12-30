//! Command-line argument parser for `/bin/logctl`.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColorMode {
    Auto,
    Always,
    Never,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum LogLevel {
    Trace = 0,
    Debug = 1,
    Info = 2,
    Warn = 3,
    Error = 4,
    Panic = 5,
}

impl LogLevel {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "trace" | "0" => Ok(Self::Trace),
            "debug" | "1" => Ok(Self::Debug),
            "info" | "2" => Ok(Self::Info),
            "warn" | "warning" | "3" => Ok(Self::Warn),
            "error" | "err" | "4" => Ok(Self::Error),
            "panic" | "fatal" | "5" => Ok(Self::Panic),
            _ => Err(format!("invalid log level '{s}'")),
        }
    }

    pub fn name(level: u8) -> &'static str {
        match level {
            0 => "trace",
            1 => "debug",
            2 => "info",
            3 => "warn",
            4 => "error",
            _ => "panic",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum RotateTarget {
    All = 0,
    Dmesg = 1,
    System = 2,
}

impl RotateTarget {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "all" => Ok(Self::All),
            "dmesg" | "kernel" => Ok(Self::Dmesg),
            "system" => Ok(Self::System),
            _ => Err(format!("invalid rotate target '{s}' (expected all|dmesg|system)")),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    Query,
    ListUnits,
    Stats,
    Rotate(RotateTarget),
    Flush,
    SetLevel {
        level: LogLevel,
        unit: Option<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CliOptions {
    pub help: bool,
    pub command: Command,
    pub unit: Option<String>,
    pub kernel_only: bool,
    pub min_level: LogLevel,
    pub follow: bool,
    pub lines: Option<usize>,
    pub color: ColorMode,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            help: false,
            command: Command::Query,
            unit: None,
            kernel_only: false,
            min_level: LogLevel::Trace,
            follow: false,
            lines: None,
            color: ColorMode::Auto,
        }
    }
}

pub fn usage() -> &'static str {
    "\
Usage: logctl [OPTIONS]

Query and administer the NaOS unified logging service (logd).

Query options:
  -u, --unit <name>          Show logs only for the specified service unit
  -k, --kernel               Show kernel logs only
  -l, --level <lvl>          Minimum level (trace|debug|info|warn|error|panic)
  -f, --follow               Follow new log records (Ctrl-C to exit)
  -n, --lines <N>            Show only the last N lines
      --color[=WHEN]         Colorize output: auto, always, never (default: auto)

Inspection & admin commands:
      --units                List known units and their record/drop counters
      --stats                Show logd memory ring and disk persistence status
      --rotate [TARGET]      Force log rotation (all|dmesg|system, default: all)
      --flush                Flush buffered log writes to disk immediately
      --set-level <LVL> [U]  Set minimum retained level globally or for unit U
  -h, --help                 Display this help and exit
"
}

fn parse_color(val: &str) -> Result<ColorMode, String> {
    match val.to_ascii_lowercase().as_str() {
        "auto" => Ok(ColorMode::Auto),
        "always" => Ok(ColorMode::Always),
        "never" => Ok(ColorMode::Never),
        _ => Err(format!("invalid --color value '{val}'")),
    }
}

pub fn parse_args<I, S>(iter: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = iter.into_iter().map(|s| s.as_ref().to_string()).collect();
    let mut opts = CliOptions::default();
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => {
                opts.help = true;
                return Ok(opts);
            }
            "-k" | "--kernel" => {
                opts.kernel_only = true;
            }
            "-f" | "--follow" => {
                opts.follow = true;
            }
            "-u" | "--unit" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| format!("missing argument for '{arg}'"))?;
                if val.len() > 32 {
                    return Err(format!("unit name '{val}' exceeds 32 bytes"));
                }
                opts.unit = Some(val.clone());
            }
            "-l" | "--level" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| format!("missing argument for '{arg}'"))?;
                opts.min_level = LogLevel::parse(val)?;
            }
            "-n" | "--lines" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| format!("missing argument for '{arg}'"))?;
                let n = val
                    .parse::<usize>()
                    .map_err(|_| format!("invalid line count '{val}'"))?;
                opts.lines = Some(n);
            }
            "--color" => {
                opts.color = ColorMode::Always;
            }
            "--units" => {
                opts.command = Command::ListUnits;
            }
            "--stats" => {
                opts.command = Command::Stats;
            }
            "--flush" => {
                opts.command = Command::Flush;
            }
            "--rotate" => {
                let target = if let Some(next) = args.get(i + 1) {
                    if !next.starts_with('-') {
                        i += 1;
                        RotateTarget::parse(next)?
                    } else {
                        RotateTarget::All
                    }
                } else {
                    RotateTarget::All
                };
                opts.command = Command::Rotate(target);
            }
            "--set-level" => {
                i += 1;
                let lvl_str = args
                    .get(i)
                    .ok_or_else(|| String::from("missing level for '--set-level'"))?;
                let level = LogLevel::parse(lvl_str)?;
                let unit = if let Some(next) = args.get(i + 1) {
                    if !next.starts_with('-') {
                        i += 1;
                        if next.len() > 32 {
                            return Err(format!("unit name '{next}' exceeds 32 bytes"));
                        }
                        Some(next.clone())
                    } else {
                        None
                    }
                } else {
                    None
                };
                opts.command = Command::SetLevel { level, unit };
            }
            _ if arg.starts_with("--color=") => {
                opts.color = parse_color(&arg["--color=".len()..])?;
            }
            _ if arg.starts_with("--unit=") => {
                let val = &arg["--unit=".len()..];
                if val.len() > 32 {
                    return Err(format!("unit name '{val}' exceeds 32 bytes"));
                }
                opts.unit = Some(val.to_string());
            }
            _ if arg.starts_with("--level=") => {
                opts.min_level = LogLevel::parse(&arg["--level=".len()..])?;
            }
            _ if arg.starts_with("--lines=") => {
                let val = &arg["--lines=".len()..];
                let n = val
                    .parse::<usize>()
                    .map_err(|_| format!("invalid line count '{val}'"))?;
                opts.lines = Some(n);
            }
            _ => {
                return Err(format!("unrecognized argument '{arg}'"));
            }
        }
        i += 1;
    }

    Ok(opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_query_flags() {
        let opts = parse_args(["-u", "sshd", "-l", "warn", "-n", "20", "-f", "--color=never"])
            .unwrap();
        assert_eq!(opts.command, Command::Query);
        assert_eq!(opts.unit.as_deref(), Some("sshd"));
        assert_eq!(opts.min_level, LogLevel::Warn);
        assert_eq!(opts.lines, Some(20));
        assert!(opts.follow);
        assert_eq!(opts.color, ColorMode::Never);
    }

    #[test]
    fn parse_admin_commands() {
        assert_eq!(
            parse_args(["--units"]).unwrap().command,
            Command::ListUnits
        );
        assert_eq!(parse_args(["--stats"]).unwrap().command, Command::Stats);
        assert_eq!(
            parse_args(["--rotate"]).unwrap().command,
            Command::Rotate(RotateTarget::All)
        );
        assert_eq!(
            parse_args(["--rotate", "dmesg"]).unwrap().command,
            Command::Rotate(RotateTarget::Dmesg)
        );
        assert_eq!(
            parse_args(["--set-level", "error", "netd"]).unwrap().command,
            Command::SetLevel {
                level: LogLevel::Error,
                unit: Some(String::from("netd")),
            }
        );
        assert_eq!(
            parse_args(["--set-level", "info"]).unwrap().command,
            Command::SetLevel {
                level: LogLevel::Info,
                unit: None,
            }
        );
    }
}
