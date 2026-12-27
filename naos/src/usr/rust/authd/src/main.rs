#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    #[cfg(target_os = "naos")]
    {
        let status = servicekit::run("authd", authd::service::run).await;
        return std::process::ExitCode::from(status as u8);
    }
    #[cfg(not(target_os = "naos"))]
    {
        let store = authd::store::AuthStore::with_defaults();
        println!(
            "authd host check: {} default users loaded",
            store.list_users(0, 64).len()
        );
        std::process::ExitCode::SUCCESS
    }
}
