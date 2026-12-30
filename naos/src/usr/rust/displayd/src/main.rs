#[tokio::main]
async fn main() -> std::process::ExitCode {
    #[cfg(target_os = "naos")]
    {
        let status = servicekit::run("displayd", |context| async move {
            match displayd::service::run(context).await {
                Ok(()) => 0,
                Err(error) => {
                    log::error!("displayd exited: {error}");
                    1
                }
            }
        })
        .await;
        return std::process::ExitCode::from(status as u8);
    }
    #[cfg(not(target_os = "naos"))]
    {
        eprintln!("displayd is a NaOS system service");
        std::process::ExitCode::from(1)
    }
}
