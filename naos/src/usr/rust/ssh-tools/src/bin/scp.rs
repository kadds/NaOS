//! `/bin/scp`: native NaOS SCP client (modern SFTP transport).

#![allow(unexpected_cfgs)]

use std::process::ExitCode;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> ExitCode {
    #[cfg(target_os = "naos")]
    if let Err(e) = naos_runtime::init_cli() {
        eprintln!("scp: init_cli failed: {e}");
        return ExitCode::from(1);
    }

    let args = match ssh_tools::scp::parse_scp_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };

    match ssh_tools::scp::run_scp_cli(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("scp: {e}");
            ExitCode::from(1)
        }
    }
}
