#![allow(unexpected_cfgs)]

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    #[cfg(target_os = "naos")]
    {
        let status = servicekit::run("logd", logd::service::run).await;
        return std::process::ExitCode::from(status as u8);
    }
    #[cfg(not(target_os = "naos"))]
    {
        let mut ring = logd::ring::RingStore::new(logd::ring::DEFAULT_MAX_BYTES);
        ring.push(logd::ring::NewRecord {
            timestamp_us: 0,
            pid: 0,
            level: logd::parser::LEVEL_INFO,
            source: logd::parser::SOURCE_USER_STRUCTURED,
            unit: String::from("logd"),
            message: String::from("host check ok"),
        });
        println!("logd host check: {} record(s)", ring.stats().retained_records);
        std::process::ExitCode::SUCCESS
    }
}
