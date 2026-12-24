//! Native `/bin/ping` utility using NaOS `NetStack` (`naos://system/net`).

#[cfg(target_os = "naos")]
mod app {
    use naos_idl::{ProtocolClientEndpoint, ResourceTransferBuilder, net_stack};
    use naos_sys as sys;
    use netd::types::{FAMILY_IPV4, FAMILY_IPV6, FAMILY_UNSPEC, IpAddrRepr};
    use std::env;
    use std::process;
    use std::time::Duration;

    const NET_STACK_URI: &str = "naos://system/net";

    struct Args {
        target: String,
        family_hint: u32,
        count: u32,
        interval_ms: u64,
        timeout_ms: u32,
        payload_len: u32,
    }

    fn parse_args() -> Result<Args, String> {
        let mut args = env::args().skip(1);
        let mut family_hint = FAMILY_UNSPEC;
        let mut count = 4u32;
        let mut interval_ms = 1000u64;
        let mut timeout_ms = 2000u32;
        let mut payload_len = 56u32;
        let mut target: Option<String> = None;

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "-4" => family_hint = FAMILY_IPV4,
                "-6" => family_hint = FAMILY_IPV6,
                "-c" => {
                    let v = args.next().ok_or("missing value for -c")?;
                    count = v.parse().map_err(|_| "invalid -c count")?;
                    if count == 0 {
                        return Err("count must be >= 1".into());
                    }
                }
                "-i" => {
                    let v = args.next().ok_or("missing value for -i")?;
                    interval_ms = v.parse().map_err(|_| "invalid -i interval_ms")?;
                }
                "-W" => {
                    let v = args.next().ok_or("missing value for -W")?;
                    timeout_ms = v.parse().map_err(|_| "invalid -W timeout_ms")?;
                }
                "-s" => {
                    let v = args.next().ok_or("missing value for -s")?;
                    payload_len = v.parse().map_err(|_| "invalid -s payload_len")?;
                    if payload_len > 128 {
                        return Err("payload_len must be <= 128".into());
                    }
                }
                "-h" | "--help" => {
                    return Err(
                        "usage: ping [-4|-6] [-c count] [-i interval_ms] [-W timeout_ms] [-s bytes] <host>"
                            .into(),
                    );
                }
                other if other.starts_with('-') => {
                    return Err(format!("unknown option: {other}"));
                }
                host => {
                    if target.is_some() {
                        return Err("unexpected extra argument".into());
                    }
                    target = Some(host.to_string());
                }
            }
        }
        let target = target.ok_or("usage: ping [-4|-6] [-c count] [-i interval_ms] [-W timeout_ms] <host>")?;
        if family_hint == FAMILY_UNSPEC && target.contains(':') {
            family_hint = FAMILY_IPV6;
        }
        Ok(Args {
            target,
            family_hint,
            count,
            interval_ms,
            timeout_ms,
            payload_len,
        })
    }

    async fn wait_readable(handle: sys::Handle) -> bool {
        servicekit::wait_ready_async(&[handle], None)
            .await
            .map(|e| e.readable)
            .unwrap_or(false)
    }

    async fn resolve_target(
        endpoint: &ProtocolClientEndpoint,
        host: &str,
        family_hint: u32,
        timeout_ms: u32,
    ) -> Result<IpAddrRepr, String> {
        let mut req_wire = [0u8; 512];
        let mut call = net_stack::submit_resolve_host(
            endpoint,
            &net_stack::resolve_host_request {
                hostname: host.as_bytes(),
                family_hint,
                timeout_ms,
            },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        )
        .map_err(|e| format!("resolve submit failed: {e:?}"))?;
        if !wait_readable(call.get()).await {
            return Err("resolve wait failed".into());
        }
        let mut resp_wire = [0u8; net_stack::RESOLVE_HOST_RESPONSE_HEADER_BYTES + 256];
        let resp = net_stack::take_resolve_host(&mut call, &mut resp_wire)
            .map_err(|e| format!("cannot resolve {host}: {e:?}"))?;
        if resp.count == 0 {
            return Err(format!("cannot resolve {host}: no addresses"));
        }
        Ok(resp.addrs[0].into())
    }

    pub async fn run() -> i32 {
        if let Err(err) = naos_runtime::init_cli() {
            eprintln!("ping: init_cli failed: {err}");
            return 2;
        }
        let args = match parse_args() {
            Ok(a) => a,
            Err(msg) => {
                eprintln!("{msg}");
                return 2;
            }
        };
        let mut sd = sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            sd = boot.service_directory().raw();
        });
        if sd == sys::HANDLE_INVALID {
            eprintln!("ping: service directory unavailable");
            return 2;
        }
        let endpoint = match servicekit::connect_until(
            sd,
            NET_STACK_URI,
            net_stack::PROTOCOL_UUID,
            net_stack::PROTOCOL_RIGHTS,
            net_stack::PROTOCOL_REVISION,
            net_stack::PROTOCOL_FEATURES,
            Duration::from_secs(3),
        )
        .await
        {
            Ok(ep) => ep,
            Err(err) => {
                eprintln!("ping: cannot connect to {NET_STACK_URI}: {err:?}");
                return 2;
            }
        };

        let target_ip = match resolve_target(&endpoint, &args.target, args.family_hint, args.timeout_ms).await {
            Ok(ip) => ip,
            Err(err) => {
                eprintln!("ping: {err}");
                return 2;
            }
        };
        let ip_str = target_ip.format_string();
        println!(
            "PING {} ({}): {} data bytes",
            args.target, ip_str, args.payload_len
        );

        let mut sent = 0u32;
        let mut received = 0u32;
        let mut min_us = u32::MAX;
        let mut max_us = 0u32;
        let mut sum_us = 0u64;

        for seq in 1..=args.count {
            sent += 1;
            let mut req_wire = [0u8; 256];
            let call = net_stack::submit_ping(
                &endpoint,
                &net_stack::ping_request {
                    target: target_ip.into(),
                    seq: seq as u16,
                    timeout_ms: args.timeout_ms,
                    payload_len: args.payload_len,
                },
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            );
            match call {
                Ok(mut inv) => {
                    if wait_readable(inv.get()).await {
                        let mut resp_wire = [0u8; net_stack::PING_RESPONSE_HEADER_BYTES + 64];
                        match net_stack::take_ping(&mut inv, &mut resp_wire) {
                            Ok(resp) => {
                                received += 1;
                                min_us = min_us.min(resp.rtt_us);
                                max_us = max_us.max(resp.rtt_us);
                                sum_us += u64::from(resp.rtt_us);
                                let from = IpAddrRepr::from(resp.responder).format_string();
                                println!(
                                    "{} bytes from {}: icmp_seq={} ttl={} time={}.{:03} ms",
                                    resp.reply_bytes,
                                    from,
                                    seq,
                                    resp.ttl,
                                    resp.rtt_us / 1000,
                                    resp.rtt_us % 1000
                                );
                            }
                            Err(err) => {
                                println!("Request timeout / error for icmp_seq={seq}: {err:?}");
                            }
                        }
                    } else {
                        println!("Request wait failed for icmp_seq={seq}");
                    }
                }
                Err(err) => {
                    println!("ping submit failed for icmp_seq={seq}: {err:?}");
                }
            }
            if seq < args.count && args.interval_ms > 0 {
                tokio::time::sleep(Duration::from_millis(args.interval_ms)).await;
            }
        }

        let loss = ((sent - received) * 100) / sent.max(1);
        println!("--- {} ping statistics ---", args.target);
        println!(
            "{} packets transmitted, {} received, {}% packet loss",
            sent, received, loss
        );
        if received > 0 {
            let avg_us = (sum_us / u64::from(received)) as u32;
            println!(
                "round-trip min/avg/max = {}.{:03}/{}.{:03}/{}.{:03} ms",
                min_us / 1000,
                min_us % 1000,
                avg_us / 1000,
                avg_us % 1000,
                max_us / 1000,
                max_us % 1000
            );
            0
        } else {
            1
        }
    }

    pub fn entry() -> ! {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let code = rt.block_on(run());
        process::exit(code);
    }
}

fn main() {
    #[cfg(target_os = "naos")]
    app::entry();
    #[cfg(not(target_os = "naos"))]
    {
        eprintln!("ping is a NaOS native command");
        std::process::exit(1);
    }
}
