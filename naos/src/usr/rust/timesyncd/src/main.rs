//! `/bin/sys/timesyncd` (daemon & `--once` one-shot SNTP sync utility).

#![allow(unexpected_cfgs)]

use std::process::ExitCode;

#[cfg(target_os = "naos")]
#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(|s| s.as_str()) == Some("--once") {
        if let Err(e) = naos_runtime::init_cli() {
            eprintln!("timesyncd: init_cli failed: {e}");
            return ExitCode::from(1);
        }
        let mut sdir = naos_sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            sdir = boot.service_directory().raw();
        });
        let server = args
            .get(1)
            .cloned()
            .unwrap_or_else(|| timesyncd::DEFAULT_NTP_SERVER.to_string());
        match sync_once_naos(sdir, &server).await {
            Ok(sample) => {
                println!(
                    "timesyncd: synced {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC (offset={}us rtt={}us)",
                    sample.utc.year,
                    sample.utc.month,
                    sample.utc.day,
                    sample.utc.hour,
                    sample.utc.minute,
                    sample.utc.second,
                    sample.offset_us,
                    sample.roundtrip_us
                );
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("timesyncd: {e}");
                return ExitCode::from(1);
            }
        }
    }

    let status = servicekit::run("timesyncd", run_daemon_naos).await;
    ExitCode::from(status as u8)
}

#[cfg(target_os = "naos")]
async fn sync_once_naos(
    sdir: naos_sys::Handle,
    server: &str,
) -> Result<timesyncd::SntpSample, timesyncd::TimeSyncError> {
    use naos_idl::{ResourceTransferBuilder, rtc_clock};
    use std::time::Duration;

    let server_owned = server.to_string();
    let sample = tokio::task::spawn_blocking(move || {
        timesyncd::query_sntp_server(&server_owned, Duration::from_secs(5))
    })
    .await
    .map_err(|e| timesyncd::TimeSyncError::Ntp(format!("join error: {e}")))??;

    let rtc_ep = servicekit::connect_until(
        sdir,
        "naos://system/dev/rtc",
        rtc_clock::PROTOCOL_UUID,
        rtc_clock::PROTOCOL_RIGHTS,
        rtc_clock::PROTOCOL_REVISION,
        rtc_clock::PROTOCOL_FEATURES,
        Duration::from_secs(3),
    )
    .await
    .map_err(|e| timesyncd::TimeSyncError::Rtc(format!("connect rtc: {e:?}")))?;

    let mut req_wire = [0u8; 64];
    let mut call = rtc_clock::submit_set_time(
        &rtc_ep,
        &rtc_clock::set_time_request {
            time: rtc_clock::RtcTime {
                year: sample.utc.year,
                month: sample.utc.month,
                day: sample.utc.day,
                hour: sample.utc.hour,
                minute: sample.utc.minute,
                second: sample.utc.second,
                weekday: sample.utc.weekday,
            },
        },
        ResourceTransferBuilder::new(),
        &mut req_wire,
        0,
    )
    .map_err(|e| timesyncd::TimeSyncError::Rtc(format!("set_time submit: {e:?}")))?;

    servicekit::wait_ready_async(&[call.get()], None)
        .await
        .map_err(|e| timesyncd::TimeSyncError::Rtc(format!("set_time wait: {e}")))?;

    let mut resp_wire = [0u8; 64];
    rtc_clock::take_set_time(&mut call, &mut resp_wire)
        .map_err(|e| timesyncd::TimeSyncError::Rtc(format!("set_time reply: {e:?}")))?;

    Ok(sample)
}

#[cfg(target_os = "naos")]
async fn run_daemon_naos(context: servicekit::Context) -> i64 {
    let sdir = context.service_directory_handle();
    if let Err(err) = std::os::naos::init_service_directory(sdir) {
        log::warn!("timesyncd: init_service_directory failed: {err}");
    }
    if let Some((root_raw, cwd_raw)) = servicekit::take_root_and_current() {
        let _ = std::os::naos::init_fs(root_raw, cwd_raw);
    }

    let cfg = std::fs::read_to_string(timesyncd::DEFAULT_CONFIG_PATH)
        .map(|s| timesyncd::TimeSyncConfig::parse_conf(&s))
        .unwrap_or_default();

    log::info!(
        "timesyncd started servers={:?} interval={}s",
        cfg.servers,
        cfg.poll_interval.as_secs()
    );

    // Wait briefly for network DHCP/DNS readiness on initial boot
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

    loop {
        let mut synced = false;
        for srv in &cfg.servers {
            match sync_once_naos(sdir, srv).await {
                Ok(sample) => {
                    log::info!(
                        "timesyncd: synced from {srv} -> {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                        sample.utc.year,
                        sample.utc.month,
                        sample.utc.day,
                        sample.utc.hour,
                        sample.utc.minute,
                        sample.utc.second
                    );
                    synced = true;
                    break;
                }
                Err(e) => {
                    log::warn!("timesyncd: sync from {srv} failed: {e}");
                }
            }
        }
        let sleep_dur = if synced {
            cfg.poll_interval
        } else {
            std::time::Duration::from_secs(60)
        };
        tokio::time::sleep(sleep_dur).await;
    }
}

#[cfg(not(target_os = "naos"))]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(|s| s.as_str()) == Some("--once") {
        let server = args
            .get(1)
            .cloned()
            .unwrap_or_else(|| timesyncd::DEFAULT_NTP_SERVER.to_string());
        match timesyncd::query_sntp_server(&server, std::time::Duration::from_secs(5)) {
            Ok(s) => {
                println!(
                    "timesyncd: {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC (offset={}us rtt={}us)",
                    s.utc.year,
                    s.utc.month,
                    s.utc.day,
                    s.utc.hour,
                    s.utc.minute,
                    s.utc.second,
                    s.offset_us,
                    s.roundtrip_us
                );
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("timesyncd: {e}");
                return ExitCode::from(1);
            }
        }
    }
    println!("timesyncd: host build OK (use --once <server:port> or cargo test -p timesyncd)");
    ExitCode::SUCCESS
}
