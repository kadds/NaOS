//! Opt-in checks for the restricted ServiceDirectory handed to session hooks.

use std::ffi::CString;
use std::time::Duration;

use naos_idl::{
    CallError, OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, terminal_manager,
};
use naos_sys as sys;
use servicekit::{Context, managed_boot};
use tokio::time::Instant;

const CONSOLE_URI: &str = "naos://system/console";
const TERMINAL_URI: &str = "naos://system/terminal";

fn endpoint(handle: OwnedHandle) -> ProtocolClientEndpoint {
    unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) }
}

fn expect_access_denied<T>(result: Result<T, CallError>, operation: &str) -> Result<(), String> {
    match result {
        Err(CallError::Status(sys::STATUS_ACCESS_DENIED)) => Ok(()),
        Err(CallError::Outcome {
            protocol_error: -13,
            ..
        }) => Ok(()),
        Err(error) => Err(format!("{operation} expected EACCES, got {error:?}")),
        Ok(_) => Err(format!("{operation} unexpectedly succeeded")),
    }
}

fn log(message: &str) {
    let message = CString::new(format!("rust-smoke-suite: initd directory {message}"))
        .expect("directory smoke diagnostic contains no NUL");
    super::native_smoke::log(message.as_bytes_with_nul());
}

async fn run_checks(context: Context) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let directory = endpoint(
        managed_boot::duplicate(context.service_directory_handle())
            .map_err(|error| format!("duplicate hook ServiceDirectory: {error:?}"))?,
    );

    for uri in [
        servicekit::uri::BOOT_CONFIGSET,
        "naos://service/boot/launch-control",
    ] {
        expect_access_denied(
            managed_boot::resolve(&directory, uri, deadline).await,
            "restricted resolve",
        )?;
    }
    log("boot config and launch control resolve denied");

    expect_access_denied(
        managed_boot::derive_view(&directory, &[], deadline).await,
        "derive_view without CREATE_VIEW",
    )?;
    log("derive_view denied");

    expect_access_denied(
        managed_boot::inspect(&directory, CONSOLE_URI, deadline).await,
        "inspect without observe grant",
    )?;

    let watch = tokio::time::timeout(
        Duration::from_secs(5),
        managed_boot::watch(&directory, CONSOLE_URI, 0),
    )
    .await
    .map_err(|_| "watch without observe grant did not finish".to_string())?;
    expect_access_denied(watch, "watch without observe grant")?;
    log("publication inspect and watch denied without observe grant");

    let terminal_protocol = terminal_manager::protocol_descriptor();
    let terminal = managed_boot::connect(
        &directory,
        TERMINAL_URI,
        &terminal_protocol,
        sys::PROTOCOL_RIGHT_INVOKE,
        deadline,
    )
    .await
    .map_err(|error| format!("connect TerminalManager: {error:?}"))?;
    let stale = managed_boot::connect_expected(
        &directory,
        &managed_boot::Dependency {
            uri: TERMINAL_URI.into(),
            publication_id: u64::MAX,
        },
        &terminal_protocol,
        sys::PROTOCOL_RIGHT_INVOKE,
        deadline,
    )
    .await;
    match stale {
        Err(CallError::Outcome {
            protocol_error: -116,
            ..
        }) => {}
        Err(error) => {
            return Err(format!(
                "stale terminal publication expected ESTALE, got {error:?}"
            ));
        }
        Ok(_) => return Err("stale terminal publication was accepted".into()),
    }
    log("stale expected connection rejected with ESTALE");

    let mut request_wire = [0; terminal_manager::OPEN_CONSOLE_MASTER_REQUEST_HEADER_BYTES];
    let result = match terminal_manager::submit_open_console_master(
        &terminal,
        &terminal_manager::open_console_master_request {
            mode: 3,
        },
        ResourceTransferBuilder::new(),
        &mut request_wire,
        managed_boot::budget(deadline)
            .map_err(|error| format!("terminal master budget: {error:?}"))?,
    ) {
        Ok(mut invocation) => {
            let ready = servicekit::wait_ready_async(
                &[invocation.get()],
                Some(
                    managed_boot::budget(deadline)
                        .map_err(|error| format!("terminal master wait budget: {error:?}"))?,
                ),
            )
            .await;
            match ready {
                Ok(event) if event.readable => {
                    let mut response_wire =
                        [0; terminal_manager::OPEN_CONSOLE_MASTER_RESPONSE_HEADER_BYTES];
                    terminal_manager::take_open_console_master(&mut invocation, &mut response_wire)
                        .map(|_| ())
                }
                Ok(_) => Err(CallError::InvalidInvocation),
                Err(status) => Err(CallError::Status(status)),
            }
        }
        Err(error) => Err(error),
    };
    expect_access_denied(result, "ordinary terminal open_console_master")?;
    log("ordinary terminal client denied console master");
    Ok(())
}

pub async fn run(context: Context) -> i64 {
    match run_checks(context).await {
        Ok(()) => {
            log("passed");
            0
        }
        Err(error) => {
            log(&format!("failed: {error}"));
            1
        }
    }
}
