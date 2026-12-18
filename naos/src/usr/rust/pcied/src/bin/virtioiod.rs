#[cfg(target_os = "naos")]
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(
        servicekit::run("virtioiod", pcied::run_virtio_io_driver).await as u8,
    )
}

#[cfg(not(target_os = "naos"))]
fn main() {
    println!("virtioiod: Virtio PCI block access requires NaOS");
}
