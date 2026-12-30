//! `/bin/curl`: native NaOS HTTP/HTTPS client.

#![allow(unexpected_cfgs)]

use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(target_os = "naos")]
    if let Err(e) = naos_runtime::init_cli() {
        eprintln!("curl: init_cli failed: {e}");
        return ExitCode::from(1);
    }

    let opts = match naos_curl::parse_curl_args(std::env::args().skip(1)) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };

    match naos_curl::perform_request(&opts).and_then(|resp| naos_curl::write_response(&opts, &resp)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("curl: {e}");
            ExitCode::from(1)
        }
    }
}
