#[tokio::main]
async fn main() -> std::process::ExitCode {
    #[cfg(target_os = "naos")]
    {
        let status = servicekit::run("shmd", shmd::run).await;
        return std::process::ExitCode::from(status as u8);
    }
    #[cfg(not(target_os = "naos"))]
    {
        eprintln!("shmd is a NaOS system service");
        std::process::ExitCode::from(1)
    }
}
