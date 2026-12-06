#[cfg(target_os = "naos")]
mod policy;
#[cfg(target_os = "naos")]
mod session;
#[cfg(target_os = "naos")]
mod supervisor;

#[cfg(target_os = "naos")]
#[tokio::main]
async fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(servicekit::run("initd", supervisor::run).await as u8)
}

#[cfg(not(target_os = "naos"))]
fn main() {}
