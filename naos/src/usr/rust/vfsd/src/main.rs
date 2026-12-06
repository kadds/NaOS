//! `vfsd`: the NaOS early-system file service entry point
//! (USERSPACE_FILESYSTEM_ADR §5.1-§5.5).
//!
//! Startup sequence:
//! 1. Validate the early-service bootstrap (ServiceDirectory + stdio; no
//!    root/cwd or service-specific resource capability on this path).
//! 2. Publish the mount authority on the kernel ServiceDirectory.
//! 3. Validate the configset and start the admitted early roles.
//! 4. Publish the committed root, seal system images, and commit the
//!    launch policies for the deferred `/bin/sys/initd` process.
//! 5. Start initd with the mounted root, scoped ServiceDirectory, and stdio.
//! 6. Serve Files, Directories, mount control, and managed launch requests
//!    through Tokio while monitoring the boot processes.

mod service;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(servicekit::run("vfsd", service::run).await as u8)
}
