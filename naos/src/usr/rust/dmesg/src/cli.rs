#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColorMode {
    Auto,
    Always,
    Never,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[repr(u8)]
pub enum LogLevel {
    Trace = 0,
    Debug = 1,
    Info = 2,
    Warning = 3,
    Error = 4,
    Panic = 5,
}

impl LogLevel {
    pub fn parse(input: &str) -> Result<Self, String> {
        match input.to_ascii_lowercase().as_str() {
            "trace" => Ok(Self::Trace),
            "debug" => Ok(Self::Debug),
            "info" => Ok(Self::Info),
            "warn" | "warning" => Ok(Self::Warning),
            "error" | "err" => Ok(Self::Error),
            "panic" => Ok(Self::Panic),
            _ => Err(format!(
                "invalid log level '{input}' (expected trace, debug, info, warn, warning, error, or panic)"
            )),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CliOptions {
    pub follow: bool,
    pub color: ColorMode,
    pub min_level: LogLevel,
    pub lines: Option<usize>,
    pub info: bool,
    pub file: Option<String>,
    pub help: bool,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            follow: false,
            color: ColorMode::Auto,
            min_level: LogLevel::Trace,
            lines: None,
            info: false,
            file: None,
            help: false,
        }
    }
}

fn parse_color_mode(value: &str) -> Result<ColorMode, String> {
    match value {
        "auto" => Ok(ColorMode::Auto),
        "always" => Ok(ColorMode::Always),
        "never" => Ok(ColorMode::Never),
        _ => Err(format!(
            "invalid --color value '{value}' (expected auto, always, or never)"
        )),
    }
}

fn parse_lines(value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .map_err(|_| format!("invalid line count '{value}'"))
}

pub fn parse_args<I, S>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut opts = CliOptions::default();
    let mut iter = args.into_iter().map(|s| s.as_ref().to_string());

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                opts.help = true;
                return Ok(opts);
            }
            "-w" | "--follow" => {
                opts.follow = true;
            }
            "--info" => {
                opts.info = true;
            }
            "--color" => {
                opts.color = ColorMode::Always;
            }
            "-l" | "--level" => {
                let value = iter
                    .next()
                    .ok_or_else(|| format!("missing argument for '{arg}'"))?;
                opts.min_level = LogLevel::parse(&value)?;
            }
            "-n" | "--lines" => {
                let value = iter
                    .next()
                    .ok_or_else(|| format!("missing argument for '{arg}'"))?;
                opts.lines = Some(parse_lines(&value)?);
            }
            "-F" | "--file" => {
                let value = iter
                    .next()
                    .ok_or_else(|| format!("missing argument for '{arg}'"))?;
                if value.is_empty() {
                    return Err(format!("empty file path for '{arg}'"));
                }
                opts.file = Some(value);
            }
            other => {
                if let Some(value) = other.strip_prefix("--color=") {
                    opts.color = parse_color_mode(value)?;
                } else if let Some(value) = other.strip_prefix("--level=") {
                    opts.min_level = LogLevel::parse(value)?;
                } else if let Some(value) = other.strip_prefix("--lines=") {
                    opts.lines = Some(parse_lines(value)?);
                } else if let Some(value) = other.strip_prefix("--file=") {
                    if value.is_empty() {
                        return Err(String::from("empty file path for '--file'"));
                    }
                    opts.file = Some(value.to_string());
                } else {
                    return Err(format!("unknown option '{other}'"));
                }
            }
        }
    }

    if opts.info && opts.file.is_some() {
        return Err(String::from("--info cannot be combined with -F/--file"));
    }

    Ok(opts)
}

pub fn usage() -> &'static str {
    "Usage: dmesg [OPTIONS]\n\
\n\
Read and display the NaOS kernel log buffer.\n\
\n\
Options:\n\
  -w, --follow                   Wait for new kernel log messages\n\
      --color[=WHEN]             Colorize headers: auto, always, or never (default: auto)\n\
  -l, --level <LEVEL>            Minimum level: trace|debug|info|warn|warning|error|panic\n\
  -n, --lines <N>                Print only the last N lines\n\
      --info                     Show kernel log ring bounds and drop counters\n\
  -F, --file <PATH>              Read log output from a file instead of the kernel ring\n\
  -h, --help                     Display this help message\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_expected() {
        let opts = parse_args::<[&str; 0], &str>([]).unwrap();
        assert!(!opts.follow);
        assert_eq!(opts.color, ColorMode::Auto);
        assert_eq!(opts.min_level, LogLevel::Trace);
        assert_eq!(opts.lines, None);
        assert!(!opts.info);
        assert_eq!(opts.file, None);
        assert!(!opts.help);
    }

    #[test]
    fn parses_valid_combinations() {
        let opts = parse_args([
            "-w",
            "--color=always",
            "-l",
            "warn",
            "-n",
            "25",
            "-F",
            "/var/log/dmesg",
        ])
        .unwrap();
        assert!(opts.follow);
        assert_eq!(opts.color, ColorMode::Always);
        assert_eq!(opts.min_level, LogLevel::Warning);
        assert_eq!(opts.lines, Some(25));
        assert_eq!(opts.file.as_deref(), Some("/var/log/dmesg"));
    }

    #[test]
    fn parses_equals_forms_and_bare_color() {
        let opts = parse_args(["--color", "--level=ERROR", "--lines=0"]).unwrap();
        assert_eq!(opts.color, ColorMode::Always);
        assert_eq!(opts.min_level, LogLevel::Error);
        assert_eq!(opts.lines, Some(0));
    }

    #[test]
    fn rejects_invalid_level_and_missing_values() {
        assert!(parse_args(["-l", "verbose"]).is_err());
        assert!(parse_args(["-l"]).is_err());
        assert!(parse_args(["-n"]).is_err());
        assert!(parse_args(["-n", "abc"]).is_err());
        assert!(parse_args(["-F"]).is_err());
        assert!(parse_args(["--color=bogus"]).is_err());
        assert!(parse_args(["--info", "-F", "/var/log/dmesg"]).is_err());
        assert!(parse_args(["--unknown"]).is_err());
    }
}
