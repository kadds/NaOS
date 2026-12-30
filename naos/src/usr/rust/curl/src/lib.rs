//! Native NaOS HTTP/1.1 & HTTPS client built on `std::net` + `naos-tls`.

use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

use naos_tls::{ClientTlsOptions, build_client_config, connect_sync};

const MAX_REDIRECTS: usize = 10;

/// Errors returned by `naos-curl`.
#[derive(Debug)]
pub enum CurlError {
    Usage(String),
    InvalidUrl(String),
    Io(io::Error),
    Tls(naos_tls::TlsError),
    Protocol(String),
    TooManyRedirects,
}

impl fmt::Display for CurlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(m) => write!(f, "{m}"),
            Self::InvalidUrl(u) => write!(f, "invalid URL: {u}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Tls(e) => write!(f, "{e}"),
            Self::Protocol(m) => write!(f, "HTTP protocol error: {m}"),
            Self::TooManyRedirects => write!(f, "too many redirects (max {MAX_REDIRECTS})"),
        }
    }
}

impl std::error::Error for CurlError {}

impl From<io::Error> for CurlError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<naos_tls::TlsError> for CurlError {
    fn from(e: naos_tls::TlsError) -> Self {
        Self::Tls(e)
    }
}

/// Parsed URL components.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

impl ParsedUrl {
    pub fn parse(raw: &str) -> Result<Self, CurlError> {
        let (https, rest) = if let Some(r) = raw.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = raw.strip_prefix("http://") {
            (false, r)
        } else {
            (false, raw)
        };

        let (authority, path_and_query) = match rest.find('/') {
            Some(idx) => (&rest[..idx], rest[idx..].to_string()),
            None => (rest, "/".to_string()),
        };

        let default_port = if https { 443 } else { 80 };
        let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
            let Some(close) = after_open.find(']') else {
                return Err(CurlError::InvalidUrl(raw.to_string()));
            };
            let h = after_open[..close].to_string();
            let tail = &after_open[close + 1..];
            let p = if let Some(port_s) = tail.strip_prefix(':') {
                port_s
                    .parse::<u16>()
                    .map_err(|_| CurlError::InvalidUrl(raw.to_string()))?
            } else {
                default_port
            };
            (h, p)
        } else if let Some((h, port_s)) = authority.rsplit_once(':') {
            let p = port_s
                .parse::<u16>()
                .map_err(|_| CurlError::InvalidUrl(raw.to_string()))?;
            (h.to_string(), p)
        } else {
            (authority.to_string(), default_port)
        };

        if host.is_empty() {
            return Err(CurlError::InvalidUrl(raw.to_string()));
        }

        Ok(Self {
            https,
            host,
            port,
            path_and_query,
        })
    }

    pub fn host_header(&self) -> String {
        let default_port = if self.https { 443 } else { 80 };
        let host_fmt = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == default_port {
            host_fmt
        } else {
            format!("{host_fmt}:{}", self.port)
        }
    }

    pub fn resolve_location(&self, location: &str) -> Result<Self, CurlError> {
        if location.starts_with("http://") || location.starts_with("https://") {
            return Self::parse(location);
        }
        let scheme = if self.https { "https" } else { "http" };
        let path = if location.starts_with('/') {
            location.to_string()
        } else {
            format!("/{location}")
        };
        Self::parse(&format!("{scheme}://{}{path}", self.host_header()))
    }
}

/// Request options parsed from `curl` CLI arguments.
#[derive(Clone, Debug)]
pub struct CurlOptions {
    pub url: String,
    pub method: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub output_file: Option<PathBuf>,
    pub remote_name: bool,
    pub follow_redirects: bool,
    pub include_headers: bool,
    pub head_only: bool,
    pub insecure: bool,
    pub cacert: Option<PathBuf>,
    pub connect_timeout: Duration,
}

impl Default for CurlOptions {
    fn default() -> Self {
        Self {
            url: String::new(),
            method: None,
            headers: Vec::new(),
            body: None,
            output_file: None,
            remote_name: false,
            follow_redirects: false,
            include_headers: false,
            head_only: false,
            insecure: false,
            cacert: None,
            connect_timeout: Duration::from_secs(30),
        }
    }
}

pub fn curl_usage() -> &'static str {
    "Usage: curl [-X method] [-H 'Header: value'] [-d data] [-o file | -O] [-L] [-i] [-I] [-k] [--cacert file] [--connect-timeout secs] <url>"
}

pub fn parse_curl_args<I: IntoIterator<Item = String>>(args: I) -> Result<CurlOptions, CurlError> {
    let mut opts = CurlOptions::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-X" | "--request" => {
                opts.method = Some(
                    it.next()
                        .ok_or_else(|| CurlError::Usage("curl: -X requires a method".into()))?,
                );
            }
            "-H" | "--header" => {
                let h = it
                    .next()
                    .ok_or_else(|| CurlError::Usage("curl: -H requires a header".into()))?;
                let Some((k, v)) = h.split_once(':') else {
                    return Err(CurlError::Usage(format!("curl: invalid header: {h}")));
                };
                opts.headers
                    .push((k.trim().to_string(), v.trim().to_string()));
            }
            "-d" | "--data" | "--data-raw" => {
                let d = it
                    .next()
                    .ok_or_else(|| CurlError::Usage("curl: -d requires data".into()))?;
                opts.body = Some(d.into_bytes());
            }
            "-o" | "--output" => {
                let p = it
                    .next()
                    .ok_or_else(|| CurlError::Usage("curl: -o requires a path".into()))?;
                opts.output_file = Some(PathBuf::from(p));
            }
            "-O" | "--remote-name" => opts.remote_name = true,
            "-L" | "--location" => opts.follow_redirects = true,
            "-i" | "--include" => opts.include_headers = true,
            "-I" | "--head" => {
                opts.head_only = true;
                opts.include_headers = true;
            }
            "-k" | "--insecure" => opts.insecure = true,
            "-s" | "--silent" | "-S" | "--show-error" => {}
            "--cacert" => {
                let p = it
                    .next()
                    .ok_or_else(|| CurlError::Usage("curl: --cacert requires a path".into()))?;
                opts.cacert = Some(PathBuf::from(p));
            }
            "--connect-timeout" => {
                let v = it.next().ok_or_else(|| {
                    CurlError::Usage("curl: --connect-timeout requires seconds".into())
                })?;
                let secs: f64 = v
                    .parse()
                    .map_err(|_| CurlError::Usage(format!("curl: invalid timeout: {v}")))?;
                opts.connect_timeout = Duration::from_secs_f64(secs.max(0.1));
            }
            "-h" | "--help" => return Err(CurlError::Usage(curl_usage().to_string())),
            s if s.starts_with('-') => {
                return Err(CurlError::Usage(format!("curl: unknown option: {s}")));
            }
            _ => {
                if !opts.url.is_empty() {
                    return Err(CurlError::Usage(
                        "curl: only one URL argument is supported".into(),
                    ));
                }
                opts.url = arg;
            }
        }
    }

    if opts.url.is_empty() {
        return Err(CurlError::Usage(curl_usage().to_string()));
    }
    Ok(opts)
}

/// HTTP response returned by `perform_request`.
#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status_code: u16,
    pub status_line: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

enum TransportStream {
    Plain(TcpStream),
    Tls(naos_tls::rustls::StreamOwned<naos_tls::rustls::ClientConnection, TcpStream>),
}

impl Read for TransportStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for TransportStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

/// Execute an HTTP/HTTPS request (following redirects if `-L` is enabled).
pub fn perform_request(opts: &CurlOptions) -> Result<HttpResponse, CurlError> {
    let mut url = ParsedUrl::parse(&opts.url)?;
    let mut method = if opts.head_only {
        "HEAD".to_string()
    } else if let Some(m) = &opts.method {
        m.clone()
    } else if opts.body.is_some() {
        "POST".to_string()
    } else {
        "GET".to_string()
    };
    let mut body = opts.body.clone();

    for hop in 0..=MAX_REDIRECTS {
        let resp = perform_single(&url, &method, &opts.headers, body.as_deref(), opts)?;
        let is_redirect = matches!(resp.status_code, 301 | 302 | 303 | 307 | 308);
        if opts.follow_redirects && is_redirect {
            if hop == MAX_REDIRECTS {
                return Err(CurlError::TooManyRedirects);
            }
            if let Some(loc) = resp.header("location") {
                url = url.resolve_location(loc)?;
                if resp.status_code == 303 || ((resp.status_code == 301 || resp.status_code == 302) && method == "POST") {
                    method = "GET".to_string();
                    body = None;
                }
                continue;
            }
        }
        return Ok(resp);
    }
    Err(CurlError::TooManyRedirects)
}

fn perform_single(
    url: &ParsedUrl,
    method: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    opts: &CurlOptions,
) -> Result<HttpResponse, CurlError> {
    let addr_str = if url.host.contains(':') {
        format!("[{}]:{}", url.host, url.port)
    } else {
        format!("{}:{}", url.host, url.port)
    };
    let mut addrs = addr_str.to_socket_addrs()?;
    let sock_addr = addrs
        .next()
        .ok_or_else(|| CurlError::Protocol(format!("cannot resolve {addr_str}")))?;

    let tcp = TcpStream::connect_timeout(&sock_addr, opts.connect_timeout)?;
    let _ = tcp.set_read_timeout(Some(opts.connect_timeout));
    let _ = tcp.set_write_timeout(Some(opts.connect_timeout));

    let mut stream = if url.https {
        let tls_opts = ClientTlsOptions {
            cacert: opts.cacert.clone(),
            insecure_skip_verify: opts.insecure,
            alpn_protocols: vec![b"http/1.1".to_vec()],
        };
        let (cfg, _) = build_client_config(&tls_opts)?;
        let tls = connect_sync(tcp, &url.host, cfg)?;
        TransportStream::Tls(tls)
    } else {
        TransportStream::Plain(tcp)
    };

    // Build HTTP/1.1 request
    let mut req = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: naos-curl/0.1\r\nAccept: */*\r\nConnection: close\r\n",
        url.path_and_query,
        url.host_header()
    );
    let mut has_content_type = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-type") {
            has_content_type = true;
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        if !has_content_type {
            req.push_str("Content-Type: application/x-www-form-urlencoded\r\n");
        }
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");

    let mut wire = req.into_bytes();
    if let Some(b) = body {
        wire.extend_from_slice(b);
    }
    stream.write_all(&wire)?;
    stream.flush()?;

    // Read status line + headers
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line)?;
    if n == 0 {
        return Err(CurlError::Protocol("empty response from server".into()));
    }
    let status_trimmed = status_line.trim_end_matches(['\r', '\n']).to_string();
    let status_code = status_trimmed
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| CurlError::Protocol(format!("malformed status line: {status_trimmed}")))?;

    let mut resp_headers = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some((k, v)) = trimmed.split_once(':') {
            resp_headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    // Read body (skip for HEAD / 204 / 304)
    let mut resp_body = Vec::new();
    if method != "HEAD" && status_code != 204 && status_code != 304 {
        let is_chunked = resp_headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        });
        let content_len = resp_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.parse::<usize>().ok());

        if is_chunked {
            read_chunked_body(&mut reader, &mut resp_body)?;
        } else if let Some(len) = content_len {
            resp_body.resize(len, 0);
            reader.read_exact(&mut resp_body)?;
        } else {
            let _ = reader.read_to_end(&mut resp_body);
        }
    }

    Ok(HttpResponse {
        status_code,
        status_line: status_trimmed,
        headers: resp_headers,
        body: resp_body,
    })
}

fn read_chunked_body<R: BufRead>(reader: &mut R, out: &mut Vec<u8>) -> Result<(), CurlError> {
    loop {
        let mut size_line = String::new();
        let n = reader.read_line(&mut size_line)?;
        if n == 0 {
            break;
        }
        let hex = size_line
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_len = usize::from_str_radix(hex, 16)
            .map_err(|_| CurlError::Protocol(format!("invalid chunk size: {hex}")))?;
        if chunk_len == 0 {
            // Drain trailing CRLF / trailers
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer);
            break;
        }
        let start = out.len();
        out.resize(start + chunk_len, 0);
        reader.read_exact(&mut out[start..])?;
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf);
    }
    Ok(())
}

/// Write response to stdout or the requested `-o` / `-O` output file.
pub fn write_response(opts: &CurlOptions, resp: &HttpResponse) -> Result<(), CurlError> {
    let mut header_bytes = Vec::new();
    if opts.include_headers {
        let _ = writeln!(header_bytes, "{}", resp.status_line);
        for (k, v) in &resp.headers {
            let _ = writeln!(header_bytes, "{k}: {v}");
        }
        let _ = writeln!(header_bytes);
    }

    let out_path = if let Some(p) = &opts.output_file {
        Some(p.clone())
    } else if opts.remote_name {
        let parsed = ParsedUrl::parse(&opts.url)?;
        let path_only = parsed
            .path_and_query
            .split('?')
            .next()
            .unwrap_or("/");
        let name = path_only
            .rsplit('/')
            .find(|s| !s.is_empty())
            .unwrap_or("index.html");
        Some(PathBuf::from(name))
    } else {
        None
    };

    if let Some(path) = out_path {
        let mut file = File::create(path)?;
        if !header_bytes.is_empty() {
            file.write_all(&header_bytes)?;
        }
        file.write_all(&resp.body)?;
        file.flush()?;
    } else {
        let mut stdout = io::stdout().lock();
        if !header_bytes.is_empty() {
            stdout.write_all(&header_bytes)?;
        }
        stdout.write_all(&resp.body)?;
        stdout.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use naos_tls::build_server_config;
    use naos_tls::rustls::{ServerConnection, StreamOwned};
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
    use std::net::TcpListener;
    use std::thread;
    use time::{Duration as TimeDuration, OffsetDateTime};

    #[test]
    fn http_get_post_redirect_and_chunked() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = thread::spawn(move || {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /redirect ") {
                    let resp = "HTTP/1.1 302 Found\r\nLocation: /chunked\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    sock.write_all(resp.as_bytes()).unwrap();
                } else if req.starts_with("GET /chunked ") {
                    let resp = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
                    sock.write_all(resp.as_bytes()).unwrap();
                } else if req.starts_with("POST /echo ") {
                    assert!(req.contains("X-Naos: 1"));
                    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    sock.write_all(resp.as_bytes()).unwrap();
                }
            }
        });

        let mut opts = CurlOptions::default();
        opts.url = format!("http://{addr}/redirect");
        opts.follow_redirects = true;
        let resp = perform_request(&opts).expect("redirect + chunked");
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.body, b"hello world");

        let mut post_opts = CurlOptions::default();
        post_opts.url = format!("http://{addr}/echo");
        post_opts.headers.push(("X-Naos".into(), "1".into()));
        post_opts.body = Some(b"payload=ok".to_vec());
        let post_resp = perform_request(&post_opts).expect("post");
        assert_eq!(post_resp.status_code, 200);
        assert_eq!(post_resp.body, b"payload=ok");

        let _ = srv.join();
    }

    #[test]
    fn https_cacert_and_insecure_verification() {
        let now = OffsetDateTime::now_utc();
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "NaOS Curl Test CA");
        let ca_key = KeyPair::generate().unwrap();
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();

        let mut leaf_params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        leaf_params.not_before = now - TimeDuration::hours(1);
        leaf_params.not_after = now + TimeDuration::hours(24);
        let leaf_key = KeyPair::generate().unwrap();
        let leaf_cert = leaf_params
            .signed_by(&leaf_key, &ca_cert, &ca_key)
            .unwrap();

        let ca_path = std::env::temp_dir().join(format!("naos-curl-ca-{}.pem", std::process::id()));
        std::fs::write(&ca_path, ca_cert.pem()).unwrap();

        let server_cfg = build_server_config(
            leaf_cert.pem().as_bytes(),
            leaf_key.serialize_pem().as_bytes(),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((sock, _)) = listener.accept() {
                    let conn = ServerConnection::new(server_cfg.clone()).unwrap();
                    let mut tls = StreamOwned::new(conn, sock);
                    let mut buf = [0u8; 1024];
                    if tls.read(&mut buf).is_ok() {
                        let _ = tls.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nhttps-ok",
                        );
                        let _ = tls.flush();
                    }
                }
            }
        });

        let mut opts = CurlOptions::default();
        opts.url = format!("https://localhost:{port}/");
        opts.cacert = Some(ca_path.clone());
        let resp = perform_request(&opts).expect("https with --cacert");
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.body, b"https-ok");

        let mut insecure_opts = CurlOptions::default();
        insecure_opts.url = format!("https://localhost:{port}/");
        insecure_opts.insecure = true;
        let resp2 = perform_request(&insecure_opts).expect("https with -k");
        assert_eq!(resp2.body, b"https-ok");

        let _ = srv.join();
        let _ = std::fs::remove_file(&ca_path);
    }
}
