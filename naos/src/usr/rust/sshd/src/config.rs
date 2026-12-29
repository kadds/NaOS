//! `/etc/ssh/sshd_config` configuration model and parser.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG_PATH: &str = "/etc/ssh/sshd_config";
pub const DEFAULT_HOST_KEY_PATH: &str = "/etc/ssh/ssh_host_ed25519_key";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PermitRootLogin {
    Yes,
    No,
    ProhibitPassword,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SshdConfig {
    pub listen_addr: IpAddr,
    pub port: u16,
    pub host_key_path: PathBuf,
    pub password_authentication: bool,
    pub pubkey_authentication: bool,
    pub permit_root_login: PermitRootLogin,
    pub allow_tcp_forwarding: bool,
    pub sftp_enabled: bool,
    pub max_auth_tries: u32,
    pub max_startups: usize,
    pub max_sessions: usize,
    pub login_grace_time_secs: u64,
    pub client_alive_interval_secs: u64,
    pub client_alive_count_max: usize,
    pub accept_env: Vec<String>,
}

impl Default for SshdConfig {
    fn default() -> Self {
        Self {
            listen_addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: 22,
            host_key_path: PathBuf::from(DEFAULT_HOST_KEY_PATH),
            password_authentication: true,
            pubkey_authentication: true,
            permit_root_login: PermitRootLogin::Yes,
            allow_tcp_forwarding: true,
            sftp_enabled: true,
            max_auth_tries: 3,
            max_startups: 16,
            max_sessions: 32,
            login_grace_time_secs: 30,
            client_alive_interval_secs: 60,
            client_alive_count_max: 3,
            accept_env: vec![
                "TERM".to_string(),
                "LANG".to_string(),
                "LC_*".to_string(),
                "COLORTERM".to_string(),
            ],
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sshd_config line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ConfigError {}

impl SshdConfig {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.listen_addr, self.port)
    }

    pub fn load_or_default(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match Self::parse(&text) {
                Ok(cfg) => cfg,
                Err(err) => {
                    log::warn!("sshd: failed to parse {}: {err}; using defaults", path.display());
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut cfg = Self::default();
        let mut custom_accept_env = false;

        for (idx, raw_line) in text.lines().enumerate() {
            let line_no = idx + 1;
            let line = strip_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let Some(key) = parts.next() else {
                continue;
            };
            let rest: Vec<&str> = parts.collect();
            if rest.is_empty() {
                return Err(ConfigError {
                    line: line_no,
                    message: format!("missing value for directive '{key}'"),
                });
            }
            let val = rest[0];
            match key.to_ascii_lowercase().as_str() {
                "port" => {
                    cfg.port = val.parse::<u16>().map_err(|_| ConfigError {
                        line: line_no,
                        message: format!("invalid Port '{val}'"),
                    })?;
                }
                "listenaddress" => {
                    if let Ok(sock) = val.parse::<SocketAddr>() {
                        cfg.listen_addr = sock.ip();
                        cfg.port = sock.port();
                    } else if let Ok(ip) = val.parse::<IpAddr>() {
                        cfg.listen_addr = ip;
                    } else {
                        return Err(ConfigError {
                            line: line_no,
                            message: format!("invalid ListenAddress '{val}'"),
                        });
                    }
                }
                "hostkey" => {
                    cfg.host_key_path = PathBuf::from(val);
                }
                "passwordauthentication" => {
                    cfg.password_authentication = parse_yes_no(val, line_no, key)?;
                }
                "pubkeyauthentication" => {
                    cfg.pubkey_authentication = parse_yes_no(val, line_no, key)?;
                }
                "permitrootlogin" => {
                    cfg.permit_root_login = match val.to_ascii_lowercase().as_str() {
                        "yes" => PermitRootLogin::Yes,
                        "no" => PermitRootLogin::No,
                        "prohibit-password" | "without-password" => {
                            PermitRootLogin::ProhibitPassword
                        }
                        _ => {
                            return Err(ConfigError {
                                line: line_no,
                                message: format!("invalid PermitRootLogin '{val}'"),
                            });
                        }
                    };
                }
                "allowtcpforwarding" => {
                    cfg.allow_tcp_forwarding = match val.to_ascii_lowercase().as_str() {
                        "yes" | "all" | "local" => true,
                        "no" => false,
                        _ => {
                            return Err(ConfigError {
                                line: line_no,
                                message: format!("invalid AllowTcpForwarding '{val}'"),
                            });
                        }
                    };
                }
                "maxauthtries" => {
                    let n = val.parse::<u32>().map_err(|_| ConfigError {
                        line: line_no,
                        message: format!("invalid MaxAuthTries '{val}'"),
                    })?;
                    cfg.max_auth_tries = n.max(1);
                }
                "maxstartups" => {
                    let first = val.split(':').next().unwrap_or(val);
                    let n = first.parse::<usize>().map_err(|_| ConfigError {
                        line: line_no,
                        message: format!("invalid MaxStartups '{val}'"),
                    })?;
                    cfg.max_startups = n.max(1);
                }
                "maxsessions" => {
                    let n = val.parse::<usize>().map_err(|_| ConfigError {
                        line: line_no,
                        message: format!("invalid MaxSessions '{val}'"),
                    })?;
                    cfg.max_sessions = n.max(1);
                }
                "logingracetime" => {
                    cfg.login_grace_time_secs = parse_duration_secs(val, line_no, key)?;
                }
                "clientaliveinterval" => {
                    cfg.client_alive_interval_secs = parse_duration_secs(val, line_no, key)?;
                }
                "clientalivecountmax" => {
                    cfg.client_alive_count_max = val.parse::<usize>().map_err(|_| ConfigError {
                        line: line_no,
                        message: format!("invalid ClientAliveCountMax '{val}'"),
                    })?;
                }
                "acceptenv" => {
                    if !custom_accept_env {
                        cfg.accept_env.clear();
                        custom_accept_env = true;
                    }
                    for pat in rest {
                        cfg.accept_env.push(pat.to_string());
                    }
                }
                "subsystem" if val.eq_ignore_ascii_case("sftp") => {
                    cfg.sftp_enabled = rest
                        .get(1)
                        .map(|s| !s.eq_ignore_ascii_case("none"))
                        .unwrap_or(true);
                }
                _ => {
                    // Ignore unknown OpenSSH directives for forward compatibility.
                }
            }
        }

        Ok(cfg)
    }

    pub fn is_env_accepted(&self, name: &str, value: &str) -> bool {
        if name.is_empty() || name.len() > 128 || value.len() > 4096 {
            return false;
        }
        if value.contains('\0') {
            return false;
        }
        let mut chars = name.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return false;
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return false;
        }
        self.accept_env.iter().any(|pat| wildcard_match(pat, name))
    }
}

fn strip_comment(line: &str) -> &str {
    match line.find('#') {
        Some(idx) => &line[..idx],
        None => line,
    }
}

fn parse_yes_no(val: &str, line: usize, key: &str) -> Result<bool, ConfigError> {
    match val.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" => Ok(true),
        "no" | "false" | "off" => Ok(false),
        _ => Err(ConfigError {
            line,
            message: format!("invalid boolean '{val}' for {key}"),
        }),
    }
}

fn parse_duration_secs(val: &str, line: usize, key: &str) -> Result<u64, ConfigError> {
    if let Some(num) = val.strip_suffix('s').or_else(|| val.strip_suffix('S')) {
        return num.parse::<u64>().map_err(|_| ConfigError {
            line,
            message: format!("invalid duration '{val}' for {key}"),
        });
    }
    if let Some(num) = val.strip_suffix('m').or_else(|| val.strip_suffix('M')) {
        let mins = num.parse::<u64>().map_err(|_| ConfigError {
            line,
            message: format!("invalid duration '{val}' for {key}"),
        })?;
        return Ok(mins.saturating_mul(60));
    }
    val.parse::<u64>().map_err(|_| ConfigError {
        line,
        message: format!("invalid duration '{val}' for {key}"),
    })
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        text.starts_with(prefix)
    } else {
        pattern == text
    }
}
