//! `/bin/sftp`: native NaOS SFTP client.

#![allow(unexpected_cfgs)]

use std::process::ExitCode;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> ExitCode {
    #[cfg(target_os = "naos")]
    if let Err(e) = naos_runtime::init_cli() {
        eprintln!("sftp: init_cli failed: {e}");
        return ExitCode::from(1);
    }

    let args = match ssh_tools::sftp::parse_sftp_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };

    match ssh_tools::sftp::run_sftp_cli(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sftp: {e}");
            ExitCode::from(1)
        }
    }
}
