#[tokio::main]
async fn main() -> std::process::ExitCode {
    #[cfg(target_os = "naos")]
    {
        let status = servicekit::run("fifod", fifod::run).await;
        return std::process::ExitCode::from(status as u8);
    }
    #[cfg(not(target_os = "naos"))]
    {
        eprintln!("fifod is a NaOS system service");
        std::process::ExitCode::from(1)
    }
}
