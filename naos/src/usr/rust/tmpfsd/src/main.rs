#[tokio::main]
async fn main() -> std::process::ExitCode {
    #[cfg(target_os = "naos")]
    {
        let status = servicekit::run("tmpfsd", tmpfsd::run).await;
        return std::process::ExitCode::from(status as u8);
    }
    #[cfg(not(target_os = "naos"))]
    {
        eprintln!("tmpfsd is a NaOS system service");
        std::process::ExitCode::from(1)
    }
}
