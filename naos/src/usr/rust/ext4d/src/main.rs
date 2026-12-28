//! `ext4d`: an independent ext2/ext3/ext4 filesystem worker process.

mod service;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(servicekit::run("ext4d", service::run).await as u8)
}
