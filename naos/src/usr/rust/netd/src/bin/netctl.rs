//! Native `/bin/netctl` management CLI using NaOS `NetAdmin` and `NetStack`.

#[cfg(target_os = "naos")]
mod app {
    use naos_idl::{
        OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, net_admin, net_firewall,
        net_stack, tcp_listener, tcp_stream, udp_socket,
    };
    use naos_sys as sys;
    use netd::fib::RouteSource;
    use netd::firewall::{Chain, FirewallEngine, FwAction, NatKind};
    use netd::types::{
        FAMILY_IPV4, FAMILY_UNSPEC, FLAG_NONBLOCK, IFF_DHCP_ENABLED, IFF_LOOPBACK, IFF_RUNNING,
        IFF_UP, IpAddrRepr, PROTO_TCP, SHUTDOWN_WR, SOCK_STATE_CLOSE_WAIT, SOCK_STATE_CLOSED,
        SOCK_STATE_ESTABLISHED, SOCK_STATE_FIN_WAIT, SOCK_STATE_LISTEN, SOCK_STATE_SYN_SENT,
        SOCK_STATE_TIME_WAIT, SocketAddrRepr, copy_name_fixed, parse_ip_str, parse_ipv4_str,
    };
    use servicekit::memory::MemoryObject;
    use std::env;
    use std::process;
    use std::time::Duration;

    const NET_STACK_URI: &str = "naos://system/net";
    const NET_ADMIN_URI: &str = "naos://system/net/admin";
    const NET_FIREWALL_URI: &str = "naos://system/net/firewall";

    async fn wait_readable(handle: sys::Handle) -> bool {
        servicekit::wait_ready_async(&[handle], None)
            .await
            .map(|e| e.readable)
            .unwrap_or(false)
    }

    async fn connect_admin(sd: sys::Handle) -> Result<ProtocolClientEndpoint, String> {
        servicekit::connect_until(
            sd,
            NET_ADMIN_URI,
            net_admin::PROTOCOL_UUID,
            net_admin::PROTOCOL_RIGHTS,
            net_admin::PROTOCOL_REVISION,
            net_admin::PROTOCOL_FEATURES,
            Duration::from_secs(3),
        )
        .await
        .map_err(|e| format!("cannot connect to {NET_ADMIN_URI}: {e:?}"))
    }

    async fn connect_stack(sd: sys::Handle) -> Result<ProtocolClientEndpoint, String> {
        servicekit::connect_until(
            sd,
            NET_STACK_URI,
            net_stack::PROTOCOL_UUID,
            net_stack::PROTOCOL_RIGHTS,
            net_stack::PROTOCOL_REVISION,
            net_stack::PROTOCOL_FEATURES,
            Duration::from_secs(3),
        )
        .await
        .map_err(|e| format!("cannot connect to {NET_STACK_URI}: {e:?}"))
    }

    fn format_flags(flags: u32) -> String {
        let mut parts = Vec::new();
        if flags & IFF_UP != 0 {
            parts.push("UP");
        }
        if flags & IFF_RUNNING != 0 {
            parts.push("RUNNING");
        }
        if flags & IFF_LOOPBACK != 0 {
            parts.push("LOOPBACK");
        }
        if flags & IFF_DHCP_ENABLED != 0 {
            parts.push("DHCP");
        }
        parts.join(",")
    }

    async fn cmd_status(sd: sys::Handle) -> i32 {
        let admin = match connect_admin(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };

        let mut req_wire = [0u8; 64];
        let mut call = match net_admin::submit_list_interfaces(
            &admin,
            &net_admin::list_interfaces_request {},
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("netctl: list_interfaces failed: {e:?}");
                return 1;
            }
        };
        if !wait_readable(call.get()).await {
            eprintln!("netctl: list_interfaces wait failed");
            return 1;
        }
        let mut resp_wire = [0u8; 2048];
        let resp = match net_admin::take_list_interfaces(&mut call, &mut resp_wire) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("netctl: list_interfaces take failed: {e:?}");
                return 1;
            }
        };

        for info in resp.interfaces.iter().take(resp.count as usize) {
            let name_len = (info.name_len as usize).min(info.name.len());
            let name = core::str::from_utf8(&info.name[..name_len]).unwrap_or("?");
            let ip = IpAddrRepr::from(info.ipv4_addr);
            let gw = IpAddrRepr::from(info.ipv4_gateway);
            let ip6 = IpAddrRepr::from(info.ipv6_addr);
            println!(
                "{}: {} <{}> mtu {} mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                info.index,
                name,
                format_flags(info.flags),
                info.mtu,
                info.mac[0],
                info.mac[1],
                info.mac[2],
                info.mac[3],
                info.mac[4],
                info.mac[5],
            );
            if ip.family != 0 {
                if gw.family != 0 {
                    println!(
                        "    inet {}/{} gw {}",
                        ip.format_string(),
                        info.ipv4_prefix_len,
                        gw.format_string()
                    );
                } else {
                    println!("    inet {}/{}", ip.format_string(), info.ipv4_prefix_len);
                }
            } else {
                println!("    inet (unconfigured)");
            }
            if ip6.family != 0 {
                println!("    inet6 {}/{}", ip6.format_string(), info.ipv6_prefix_len);
            }
        }

        // DNS servers
        let mut dns_req = [0u8; 64];
        if let Ok(mut call) = net_admin::submit_get_dns_servers(
            &admin,
            &net_admin::get_dns_servers_request {},
            ResourceTransferBuilder::new(),
            &mut dns_req,
            0,
        ) {
            if wait_readable(call.get()).await {
                let mut dns_resp = [0u8; 512];
                if let Ok(dns) = net_admin::take_get_dns_servers(&mut call, &mut dns_resp) {
                    let list: Vec<String> = dns.servers[..dns.count as usize]
                        .iter()
                        .map(|a| IpAddrRepr::from(*a).format_string())
                        .collect();
                    let mode = if dns.is_static_override != 0 {
                        "static"
                    } else {
                        "dhcp"
                    };
                    println!(
                        "dns ({mode}): {}",
                        if list.is_empty() {
                            String::from("(none)")
                        } else {
                            list.join(", ")
                        }
                    );
                }
            }
        }

        // Metrics
        let mut m_req = [0u8; 64];
        if let Ok(mut call) = net_admin::submit_get_metrics(
            &admin,
            &net_admin::get_metrics_request {},
            ResourceTransferBuilder::new(),
            &mut m_req,
            0,
        ) {
            if wait_readable(call.get()).await {
                let mut m_resp = [0u8; 256];
                if let Ok(m) = net_admin::take_get_metrics(&mut call, &mut m_resp) {
                    let v = m.value;
                    println!(
                        "metrics: rx={} pkts ({} B, {} drops) tx={} pkts ({} B, {} drops) dns_cache={}/{} timeouts={}",
                        v.rx_packets,
                        v.rx_bytes,
                        v.rx_drops,
                        v.tx_packets,
                        v.tx_bytes,
                        v.tx_drops,
                        v.dns_cache_hits,
                        v.dns_cache_misses,
                        v.dns_timeouts
                    );
                }
            }
        }
        0
    }

    async fn cmd_resolve(sd: sys::Handle, host: &str) -> i32 {
        let stack = match connect_stack(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };
        let mut req_wire = [0u8; 512];
        let mut call = match net_stack::submit_resolve_host(
            &stack,
            &net_stack::resolve_host_request {
                hostname: host.as_bytes(),
                family_hint: FAMILY_UNSPEC,
                timeout_ms: 3000,
            },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("netctl: resolve failed: {e:?}");
                return 1;
            }
        };
        if !wait_readable(call.get()).await {
            eprintln!("netctl: resolve wait failed");
            return 1;
        }
        let mut resp_wire = [0u8; 512];
        match net_stack::take_resolve_host(&mut call, &mut resp_wire) {
            Ok(resp) => {
                for addr in resp.addrs.iter().take(resp.count as usize) {
                    println!("{} (ttl={}s)", IpAddrRepr::from(*addr).format_string(), resp.ttl_secs);
                }
                0
            }
            Err(e) => {
                eprintln!("netctl: cannot resolve {host}: {e:?}");
                1
            }
        }
    }

    async fn cmd_set_ip(sd: sys::Handle, iface: &str, cidr: &str, gw_opt: Option<&str>) -> i32 {
        let Some((ip_s, pfx_s)) = cidr.split_once('/') else {
            eprintln!("netctl: expected <ip>/<prefix>, e.g. 10.0.2.15/24 or fd00::1/64");
            return 2;
        };
        let Some(ip) = parse_ip_str(ip_s) else {
            eprintln!("netctl: invalid IP address: {ip_s}");
            return 2;
        };
        let Ok(prefix_len) = pfx_s.parse::<u32>() else {
            eprintln!("netctl: invalid prefix length: {pfx_s}");
            return 2;
        };
        let gateway = match gw_opt {
            Some(gw_s) => match parse_ip_str(gw_s) {
                Some(g) => g,
                None => {
                    eprintln!("netctl: invalid gateway IP: {gw_s}");
                    return 2;
                }
            },
            None => IpAddrRepr::unspecified(),
        };
        let admin = match connect_admin(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };
        let mut req_wire = [0u8; 256];
        let mut call = match net_admin::submit_set_ip_static(
            &admin,
            &net_admin::set_ip_static_request {
                iface_name: iface.as_bytes(),
                addr: ip.into(),
                prefix_len,
                gateway: gateway.into(),
            },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("netctl: set_ip_static submit failed: {e:?}");
                return 1;
            }
        };
        if !wait_readable(call.get()).await {
            eprintln!("netctl: set_ip_static wait failed");
            return 1;
        }
        let mut resp_wire = [0u8; 64];
        match net_admin::take_set_ip_static(&mut call, &mut resp_wire) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("netctl: set_ip_static failed: {e:?}");
                1
            }
        }
    }

    async fn cmd_dhcp(sd: sys::Handle, iface: &str, enabled: bool) -> i32 {
        let admin = match connect_admin(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };
        let mut req_wire = [0u8; 128];
        let mut call = match net_admin::submit_set_dhcp(
            &admin,
            &net_admin::set_dhcp_request {
                iface_name: iface.as_bytes(),
                enabled: u32::from(enabled),
            },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("netctl: set_dhcp submit failed: {e:?}");
                return 1;
            }
        };
        if !wait_readable(call.get()).await {
            eprintln!("netctl: set_dhcp wait failed");
            return 1;
        }
        let mut resp_wire = [0u8; 64];
        match net_admin::take_set_dhcp(&mut call, &mut resp_wire) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("netctl: set_dhcp failed: {e:?}");
                1
            }
        }
    }

    async fn cmd_set_dns(sd: sys::Handle, ips: &[String]) -> i32 {
        let mut servers = [net_admin::NetIpAddr::default(); 4];
        let mut count = 0usize;
        for s in ips.iter().take(4) {
            let Some(ip) = parse_ipv4_str(s) else {
                eprintln!("netctl: invalid DNS IPv4: {s}");
                return 2;
            };
            servers[count] = IpAddrRepr::from_ipv4(ip).into();
            count += 1;
        }
        let admin = match connect_admin(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };
        let mut req_wire = [0u8; 256];
        let mut call = match net_admin::submit_set_dns_servers(
            &admin,
            &net_admin::set_dns_servers_request {
                count: count as u32,
                servers,
            },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("netctl: set_dns_servers submit failed: {e:?}");
                return 1;
            }
        };
        if !wait_readable(call.get()).await {
            eprintln!("netctl: set_dns_servers wait failed");
            return 1;
        }
        let mut resp_wire = [0u8; 64];
        match net_admin::take_set_dns_servers(&mut call, &mut resp_wire) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("netctl: set_dns_servers failed: {e:?}");
                1
            }
        }
    }

    fn format_sock_state(state: u32) -> &'static str {
        match state {
            SOCK_STATE_LISTEN => "LISTEN",
            SOCK_STATE_SYN_SENT => "SYN_SENT",
            SOCK_STATE_ESTABLISHED => "ESTABLISHED",
            SOCK_STATE_CLOSE_WAIT => "CLOSE_WAIT",
            SOCK_STATE_FIN_WAIT => "FIN_WAIT",
            SOCK_STATE_TIME_WAIT => "TIME_WAIT",
            SOCK_STATE_CLOSED => "CLOSED",
            _ => "UNKNOWN",
        }
    }

    async fn cmd_sockets(sd: sys::Handle) -> i32 {
        let admin = match connect_admin(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };
        println!("{:<6} {:<5} {:<12} {:<22} {:<22} {:<8} {:<8}", "ID", "PROTO", "STATE", "LOCAL", "REMOTE", "RX_Q", "TX_Q");
        let mut cursor = 0u32;
        loop {
            let mut req_wire = [0u8; 64];
            let mut call = match net_admin::submit_list_sockets(
                &admin,
                &net_admin::list_sockets_request { cursor },
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            ) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("netctl: list_sockets failed: {e:?}");
                    return 1;
                }
            };
            if !wait_readable(call.get()).await {
                eprintln!("netctl: list_sockets wait failed");
                return 1;
            }
            let mut resp_wire = [0u8; 4096];
            let resp = match net_admin::take_list_sockets(&mut call, &mut resp_wire) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("netctl: list_sockets take failed: {e:?}");
                    return 1;
                }
            };
            for s in resp.sockets.iter().take(resp.count as usize) {
                let proto = if s.proto == PROTO_TCP { "tcp" } else { "udp" };
                let local = SocketAddrRepr::from(s.local_addr).format_string();
                let remote = SocketAddrRepr::from(s.remote_addr).format_string();
                println!(
                    "{:<6} {:<5} {:<12} {:<22} {:<22} {:<8} {:<8}",
                    s.socket_id,
                    proto,
                    format_sock_state(s.state),
                    local,
                    remote,
                    s.rx_queued_bytes,
                    s.tx_queued_bytes
                );
            }
            if resp.next_cursor == 0 {
                break;
            }
            cursor = resp.next_cursor;
        }
        0
    }

    async fn cmd_http_get(sd: sys::Handle, host: &str, port: u16, path: &str) -> i32 {
        let stack = match connect_stack(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };
        let mut req_wire = [0u8; 512];
        let mut call = match net_stack::submit_resolve_host(
            &stack,
            &net_stack::resolve_host_request {
                hostname: host.as_bytes(),
                family_hint: FAMILY_UNSPEC,
                timeout_ms: 3000,
            },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("netctl: resolve submit failed: {e:?}");
                return 1;
            }
        };
        if !wait_readable(call.get()).await {
            eprintln!("netctl: resolve wait failed");
            return 1;
        }
        let mut resp_wire = [0u8; 512];
        let resp = match net_stack::take_resolve_host(&mut call, &mut resp_wire) {
            Ok(r) if r.count > 0 => r,
            Ok(_) => {
                eprintln!("netctl: no address for {host}");
                return 1;
            }
            Err(e) => {
                eprintln!("netctl: resolve failed: {e:?}");
                return 1;
            }
        };
        let ip = IpAddrRepr::from(resp.addrs[0]);

        // Open TcpStream
        let mut open_req = [0u8; 64];
        let mut open_call = match net_stack::submit_open_tcp_stream(
            &stack,
            &net_stack::open_tcp_stream_request {
                family: if ip.family == 6 { 6 } else { FAMILY_IPV4 },
            },
            ResourceTransferBuilder::new(),
            &mut open_req,
            0,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("netctl: open_tcp_stream failed: {e:?}");
                return 1;
            }
        };
        if !wait_readable(open_call.get()).await {
            return 1;
        }
        let mut open_resp_wire = [0u8; 128];
        let (open_resp, mut open_res) =
            match net_stack::take_open_tcp_stream(&mut open_call, &mut open_resp_wire) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("netctl: open_tcp_stream take failed: {e:?}");
                    return 1;
                }
            };
        let stream_raw = open_res.take(open_resp.stream).unwrap().into_raw();
        let stream = unsafe { ProtocolClientEndpoint::from_raw(stream_raw) };
        let _rx_ev: OwnedHandle = open_res.take(open_resp.rx_event).unwrap();
        let _tx_ev: OwnedHandle = open_res.take(open_resp.tx_event).unwrap();

        // Connect
        let remote = SocketAddrRepr {
            ip,
            port,
            scope_id: 0,
        };
        let mut conn_req = [0u8; 128];
        let mut conn_call = match tcp_stream::submit_connect(
            &stream,
            &tcp_stream::connect_request {
                remote_addr: remote.into(),
                flags: 0,
            },
            ResourceTransferBuilder::new(),
            &mut conn_req,
            0,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("netctl: connect submit failed: {e:?}");
                return 1;
            }
        };
        if !wait_readable(conn_call.get()).await {
            return 1;
        }
        let mut conn_resp_wire = [0u8; 128];
        if let Err(e) = tcp_stream::take_connect(&mut conn_call, &mut conn_resp_wire) {
            eprintln!("netctl: connect failed: {e:?}");
            return 1;
        }

        // Write HTTP/1.0 GET
        let http_req = format!("GET {path} HTTP/1.0\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        let buf = MemoryObject::new(4096).expect("memobj");
        let mut map = buf
            .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
            .expect("map");
        let req_bytes = http_req.as_bytes();
        map.as_mut_slice()[..req_bytes.len()].copy_from_slice(req_bytes);

        let mut res_b = ResourceTransferBuilder::new();
        let slot = res_b.push_duplicate(buf.as_handle()).unwrap();
        let mut w_req = [0u8; 128];
        let mut w_call = tcp_stream::submit_write(
            &stream,
            &tcp_stream::write_request {
                size: req_bytes.len() as u64,
                flags: 0,
                buffer: slot,
            },
            res_b,
            &mut w_req,
            0,
        )
        .expect("write submit");
        if !wait_readable(w_call.get()).await {
            return 1;
        }
        let mut w_resp_wire = [0u8; 64];
        if let Err(e) = tcp_stream::take_write(&mut w_call, &mut w_resp_wire) {
            eprintln!("netctl: write failed: {e:?}");
            return 1;
        }

        // Read until EOF
        let mut total = Vec::new();
        loop {
            let mut res_b = ResourceTransferBuilder::new();
            let slot = res_b.push_duplicate(buf.as_handle()).unwrap();
            let mut r_req = [0u8; 128];
            let mut r_call = tcp_stream::submit_read(
                &stream,
                &tcp_stream::read_request {
                    size: 4096,
                    flags: 0,
                    buffer: slot,
                },
                res_b,
                &mut r_req,
                0,
            )
            .expect("read submit");
            if !wait_readable(r_call.get()).await {
                break;
            }
            let mut r_resp_wire = [0u8; 64];
            match tcp_stream::take_read(&mut r_call, &mut r_resp_wire) {
                Ok(r) if r.count == 0 => break,
                Ok(r) => {
                    let n = (r.count as usize).min(4096);
                    total.extend_from_slice(&map.as_slice()[..n]);
                }
                Err(e) => {
                    eprintln!("netctl: read error: {e:?}");
                    return 1;
                }
            }
        }
        print!("{}", String::from_utf8_lossy(&total));
        0
    }

    async fn cmd_tcp_smoke(sd: sys::Handle) -> i32 {
        let stack = match connect_stack(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("tcp-smoke: {e}");
                return 1;
            }
        };

        // 1. Open TcpListener + bind 127.0.0.1:0 + listen
        let mut req_w = [0u8; 64];
        let mut call = net_stack::submit_open_tcp_listener(
            &stack,
            &net_stack::open_tcp_listener_request { family: FAMILY_IPV4 },
            ResourceTransferBuilder::new(),
            &mut req_w,
            0,
        )
        .unwrap();
        assert!(wait_readable(call.get()).await);
        let (l_resp, mut l_res) =
            net_stack::take_open_tcp_listener(&mut call, &mut [0u8; 128]).unwrap();
        let listener = unsafe {
            ProtocolClientEndpoint::from_raw(l_res.take(l_resp.listener).unwrap().into_raw())
        };
        let listener_rx_ev = l_res.take(l_resp.rx_event).unwrap();

        let lo_addr = SocketAddrRepr::from_ipv4(smoltcp::wire::Ipv4Address::new(127, 0, 0, 1), 0);
        let mut bind_call = tcp_listener::submit_bind(
            &listener,
            &tcp_listener::bind_request {
                addr: lo_addr.into(),
            },
            ResourceTransferBuilder::new(),
            &mut [0u8; 128],
            0,
        )
        .unwrap();
        assert!(wait_readable(bind_call.get()).await);
        let bind_resp = tcp_listener::take_bind(&mut bind_call, &mut [0u8; 128]).unwrap();
        let bound_port = bind_resp.bound_addr.port;

        let mut listen_call = tcp_listener::submit_listen(
            &listener,
            &tcp_listener::listen_request { backlog: 8 },
            ResourceTransferBuilder::new(),
            &mut [0u8; 64],
            0,
        )
        .unwrap();
        assert!(wait_readable(listen_call.get()).await);
        tcp_listener::take_listen(&mut listen_call, &mut [0u8; 64]).unwrap();

        // 2. Open client TcpStream + connect to 127.0.0.1:bound_port
        let mut open_c = net_stack::submit_open_tcp_stream(
            &stack,
            &net_stack::open_tcp_stream_request { family: FAMILY_IPV4 },
            ResourceTransferBuilder::new(),
            &mut [0u8; 64],
            0,
        )
        .unwrap();
        assert!(wait_readable(open_c.get()).await);
        let (c_resp, mut c_res) =
            net_stack::take_open_tcp_stream(&mut open_c, &mut [0u8; 128]).unwrap();
        let client = unsafe {
            ProtocolClientEndpoint::from_raw(c_res.take(c_resp.stream).unwrap().into_raw())
        };
        let client_rx_ev = c_res.take(c_resp.rx_event).unwrap();
        let client_tx_ev = c_res.take(c_resp.tx_event).unwrap();

        // Nonblocking connect -> EINPROGRESS, then wait on tx_ev via kernel epoll!
        let target = SocketAddrRepr::from_ipv4(
            smoltcp::wire::Ipv4Address::new(127, 0, 0, 1),
            bound_port,
        );
        let mut conn_c = tcp_stream::submit_connect(
            &client,
            &tcp_stream::connect_request {
                remote_addr: target.into(),
                flags: FLAG_NONBLOCK,
            },
            ResourceTransferBuilder::new(),
            &mut [0u8; 128],
            0,
        )
        .unwrap();
        assert!(wait_readable(conn_c.get()).await);
        let _ = tcp_stream::take_connect(&mut conn_c, &mut [0u8; 128]);

        // Wait for BOTH client_tx_ev (connect ready) and listener_rx_ev (accept ready) via epoll!
        assert!(wait_readable(client_tx_ev.get()).await);
        assert!(wait_readable(listener_rx_ev.get()).await);

        let mut acc_c = tcp_listener::submit_accept(
            &listener,
            &tcp_listener::accept_request {
                flags: FLAG_NONBLOCK,
            },
            ResourceTransferBuilder::new(),
            &mut [0u8; 64],
            0,
        )
        .unwrap();
        assert!(wait_readable(acc_c.get()).await);
        let (acc_resp, mut acc_res) =
            tcp_listener::take_accept(&mut acc_c, &mut [0u8; 128]).unwrap();
        let server_stream = unsafe {
            ProtocolClientEndpoint::from_raw(acc_res.take(acc_resp.stream).unwrap().into_raw())
        };
        let server_rx_ev = acc_res.take(acc_resp.rx_event).unwrap();
        let _server_tx_ev = acc_res.take(acc_resp.tx_event).unwrap();

        // 3. Client writes "hello naos tcp", server waits on epoll rx_ev and echoes back
        let mem = MemoryObject::new(4096).unwrap();
        let mut map = mem
            .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
            .unwrap();
        let msg = b"hello naos tcp";
        map.as_mut_slice()[..msg.len()].copy_from_slice(msg);

        let mut rb = ResourceTransferBuilder::new();
        let slot = rb.push_duplicate(mem.as_handle()).unwrap();
        let mut w_c = tcp_stream::submit_write(
            &client,
            &tcp_stream::write_request {
                size: msg.len() as u64,
                flags: 0,
                buffer: slot,
            },
            rb,
            &mut [0u8; 128],
            0,
        )
        .unwrap();
        assert!(wait_readable(w_c.get()).await);
        let w_r = tcp_stream::take_write(&mut w_c, &mut [0u8; 64]).unwrap();
        assert_eq!(w_r.count as usize, msg.len());

        // Server epoll rx_ev fires!
        assert!(wait_readable(server_rx_ev.get()).await);
        let mut rb = ResourceTransferBuilder::new();
        let slot = rb.push_duplicate(mem.as_handle()).unwrap();
        let mut r_c = tcp_stream::submit_read(
            &server_stream,
            &tcp_stream::read_request {
                size: 64,
                flags: FLAG_NONBLOCK,
                buffer: slot,
            },
            rb,
            &mut [0u8; 128],
            0,
        )
        .unwrap();
        assert!(wait_readable(r_c.get()).await);
        let r_r = tcp_stream::take_read(&mut r_c, &mut [0u8; 64]).unwrap();
        assert_eq!(&map.as_slice()[..r_r.count as usize], msg);

        // Server shuts down WR -> client sees EOF (0 bytes) via client_rx_ev
        let mut sh_c = tcp_stream::submit_shutdown(
            &server_stream,
            &tcp_stream::shutdown_request { how: SHUTDOWN_WR },
            ResourceTransferBuilder::new(),
            &mut [0u8; 64],
            0,
        )
        .unwrap();
        assert!(wait_readable(sh_c.get()).await);
        tcp_stream::take_shutdown(&mut sh_c, &mut [0u8; 64]).unwrap();

        assert!(wait_readable(client_rx_ev.get()).await);
        let mut rb = ResourceTransferBuilder::new();
        let slot = rb.push_duplicate(mem.as_handle()).unwrap();
        let mut r_eof = tcp_stream::submit_read(
            &client,
            &tcp_stream::read_request {
                size: 64,
                flags: 0,
                buffer: slot,
            },
            rb,
            &mut [0u8; 128],
            0,
        )
        .unwrap();
        assert!(wait_readable(r_eof.get()).await);
        let eof_r = tcp_stream::take_read(&mut r_eof, &mut [0u8; 64]).unwrap();
        assert_eq!(eof_r.count, 0);

        // 4. UDP loopback echo
        let mut u1_c = net_stack::submit_open_udp_socket(
            &stack,
            &net_stack::open_udp_socket_request { family: FAMILY_IPV4 },
            ResourceTransferBuilder::new(),
            &mut [0u8; 64],
            0,
        )
        .unwrap();
        assert!(wait_readable(u1_c.get()).await);
        let (u1_r, mut u1_res) =
            net_stack::take_open_udp_socket(&mut u1_c, &mut [0u8; 128]).unwrap();
        let udp_srv = unsafe {
            ProtocolClientEndpoint::from_raw(u1_res.take(u1_r.socket).unwrap().into_raw())
        };
        let udp_srv_rx = u1_res.take(u1_r.rx_event).unwrap();
        let _udp_srv_tx = u1_res.take(u1_r.tx_event).unwrap();

        let mut ub_c = udp_socket::submit_bind(
            &udp_srv,
            &udp_socket::bind_request {
                addr: lo_addr.into(),
            },
            ResourceTransferBuilder::new(),
            &mut [0u8; 128],
            0,
        )
        .unwrap();
        assert!(wait_readable(ub_c.get()).await);
        let ub_r = udp_socket::take_bind(&mut ub_c, &mut [0u8; 128]).unwrap();
        let udp_port = ub_r.bound_addr.port;

        let mut u2_c = net_stack::submit_open_udp_socket(
            &stack,
            &net_stack::open_udp_socket_request { family: FAMILY_IPV4 },
            ResourceTransferBuilder::new(),
            &mut [0u8; 64],
            0,
        )
        .unwrap();
        assert!(wait_readable(u2_c.get()).await);
        let (u2_r, mut u2_res) =
            net_stack::take_open_udp_socket(&mut u2_c, &mut [0u8; 128]).unwrap();
        let udp_cli = unsafe {
            ProtocolClientEndpoint::from_raw(u2_res.take(u2_r.socket).unwrap().into_raw())
        };
        let _u2_rx = u2_res.take(u2_r.rx_event).unwrap();
        let _u2_tx = u2_res.take(u2_r.tx_event).unwrap();

        let umsg = b"hello naos udp";
        map.as_mut_slice()[..umsg.len()].copy_from_slice(umsg);
        let mut rb = ResourceTransferBuilder::new();
        let slot = rb.push_duplicate(mem.as_handle()).unwrap();
        let mut us_c = udp_socket::submit_send_to(
            &udp_cli,
            &udp_socket::send_to_request {
                remote_addr: SocketAddrRepr::from_ipv4(
                    smoltcp::wire::Ipv4Address::new(127, 0, 0, 1),
                    udp_port,
                )
                .into(),
                size: umsg.len() as u64,
                flags: 0,
                buffer: slot,
            },
            rb,
            &mut [0u8; 128],
            0,
        )
        .unwrap();
        assert!(wait_readable(us_c.get()).await);
        udp_socket::take_send_to(&mut us_c, &mut [0u8; 64]).unwrap();

        assert!(wait_readable(udp_srv_rx.get()).await);
        let mut rb = ResourceTransferBuilder::new();
        let slot = rb.push_duplicate(mem.as_handle()).unwrap();
        let mut ur_c = udp_socket::submit_recv_from(
            &udp_srv,
            &udp_socket::recv_from_request {
                size: 64,
                flags: FLAG_NONBLOCK,
                buffer: slot,
            },
            rb,
            &mut [0u8; 128],
            0,
        )
        .unwrap();
        assert!(wait_readable(ur_c.get()).await);
        let ur_r = udp_socket::take_recv_from(&mut ur_c, &mut [0u8; 128]).unwrap();
        assert_eq!(&map.as_slice()[..ur_r.count as usize], umsg);

        println!("tcp-smoke: PASS (tcp+epoll+eof+udp on 127.0.0.1:{bound_port}/{udp_port})");
        0
    }

    fn cmd_std_net_smoke() -> i32 {
        use std::io::{Read, Write};
        use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};

        // 1. ToSocketAddrs ("localhost:0") -> NetStack.resolve_host
        let addrs: Vec<_> = match "localhost:0".to_socket_addrs() {
            Ok(it) => it.collect(),
            Err(e) => {
                eprintln!("std-net-smoke: to_socket_addrs failed: {e}");
                return 1;
            }
        };
        if addrs.is_empty() {
            eprintln!("std-net-smoke: no addrs for localhost");
            return 1;
        }

        // 2. std::net::TcpListener + std::net::TcpStream
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) => {
                eprintln!("std-net-smoke: TcpListener::bind failed: {e}");
                return 1;
            }
        };
        let bound = match listener.local_addr() {
            Ok(a) => a,
            Err(e) => {
                eprintln!("std-net-smoke: local_addr failed: {e}");
                return 1;
            }
        };
        let srv_thread = std::thread::spawn(move || -> std::io::Result<()> {
            let (mut s, _peer) = listener.accept()?;
            let mut buf = [0u8; 64];
            let n = s.read(&mut buf)?;
            s.write_all(&buf[..n])?;
            s.shutdown(Shutdown::Write)?;
            Ok(())
        });

        let mut client = match TcpStream::connect(bound) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("std-net-smoke: TcpStream::connect failed: {e}");
                return 1;
            }
        };
        if let Err(e) = client.write_all(b"rust-std-net-ok") {
            eprintln!("std-net-smoke: write_all failed: {e}");
            return 1;
        }
        let mut resp = Vec::new();
        if let Err(e) = client.read_to_end(&mut resp) {
            eprintln!("std-net-smoke: read_to_end failed: {e}");
            return 1;
        }
        if resp != b"rust-std-net-ok" {
            eprintln!("std-net-smoke: echo mismatch: {resp:?}");
            return 1;
        }
        if let Err(e) = srv_thread.join().expect("server thread") {
            eprintln!("std-net-smoke: server thread error: {e}");
            return 1;
        }

        // 3. std::net::UdpSocket
        let u1 = match UdpSocket::bind("127.0.0.1:0") {
            Ok(u) => u,
            Err(e) => {
                eprintln!("std-net-smoke: UdpSocket::bind u1 failed: {e}");
                return 1;
            }
        };
        let u1_addr = u1.local_addr().unwrap();
        let u2 = match UdpSocket::bind("127.0.0.1:0") {
            Ok(u) => u,
            Err(e) => {
                eprintln!("std-net-smoke: UdpSocket::bind u2 failed: {e}");
                return 1;
            }
        };
        if let Err(e) = u2.send_to(b"rust-std-udp-ok", u1_addr) {
            eprintln!("std-net-smoke: send_to failed: {e}");
            return 1;
        }
        let mut ubuf = [0u8; 32];
        match u1.recv_from(&mut ubuf) {
            Ok((n, _)) if &ubuf[..n] == b"rust-std-udp-ok" => {}
            other => {
                eprintln!("std-net-smoke: recv_from mismatch: {other:?}");
                return 1;
            }
        }

        // 4. IPv6 std::net::TcpListener + TcpStream + UdpSocket on [::1]
        let l6 = match TcpListener::bind("[::1]:0") {
            Ok(l) => l,
            Err(e) => {
                eprintln!("std-net-smoke: IPv6 TcpListener::bind failed: {e}");
                return 1;
            }
        };
        let bound6 = l6.local_addr().unwrap();
        let srv6 = std::thread::spawn(move || -> std::io::Result<()> {
            let (mut s, _) = l6.accept()?;
            let mut buf = [0u8; 64];
            let n = s.read(&mut buf)?;
            s.write_all(&buf[..n])?;
            s.shutdown(Shutdown::Write)?;
            Ok(())
        });
        let mut cli6 = match TcpStream::connect(bound6) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("std-net-smoke: IPv6 TcpStream::connect failed: {e}");
                return 1;
            }
        };
        cli6.write_all(b"rust-v6-ok").unwrap();
        let mut resp6 = Vec::new();
        cli6.read_to_end(&mut resp6).unwrap();
        if resp6 != b"rust-v6-ok" {
            eprintln!("std-net-smoke: IPv6 echo mismatch: {resp6:?}");
            return 1;
        }
        if let Err(e) = srv6.join().expect("v6 server thread") {
            eprintln!("std-net-smoke: IPv6 server error: {e}");
            return 1;
        }

        let u6a = UdpSocket::bind("[::1]:0").expect("v6 udp bind a");
        let u6a_addr = u6a.local_addr().unwrap();
        let u6b = UdpSocket::bind("[::1]:0").expect("v6 udp bind b");
        u6b.send_to(b"rust-v6-udp", u6a_addr).unwrap();
        let mut ubuf6 = [0u8; 32];
        match u6a.recv_from(&mut ubuf6) {
            Ok((n, _)) if &ubuf6[..n] == b"rust-v6-udp" => {}
            other => {
                eprintln!("std-net-smoke: IPv6 recv_from mismatch: {other:?}");
                return 1;
            }
        }

        println!("std-net-smoke: PASS (std::net IPv4+IPv6 ToSocketAddrs+TcpListener+TcpStream+UdpSocket on {bound} & {bound6})");
        0
    }

    async fn connect_firewall(sd: sys::Handle) -> Result<ProtocolClientEndpoint, String> {
        servicekit::connect_until(
            sd,
            NET_FIREWALL_URI,
            net_firewall::PROTOCOL_UUID,
            net_firewall::PROTOCOL_RIGHTS,
            net_firewall::PROTOCOL_REVISION,
            net_firewall::PROTOCOL_FEATURES,
            Duration::from_secs(3),
        )
        .await
        .map_err(|e| format!("cannot connect to {NET_FIREWALL_URI}: {e:?}"))
    }

    async fn cmd_iface(sd: sys::Handle, args: &[String]) -> i32 {
        if args.len() < 2 {
            eprintln!("usage: netctl iface <up|down|mtu> <ifname> [mtu]");
            return 2;
        }
        let (up, iface, mtu) = match args[0].as_str() {
            "up" => (1u32, args[1].as_str(), 0u32),
            "down" => (0u32, args[1].as_str(), 0u32),
            "mtu" if args.len() == 3 => {
                let Ok(m) = args[2].parse::<u32>() else {
                    eprintln!("netctl: invalid mtu: {}", args[2]);
                    return 2;
                };
                (2u32, args[1].as_str(), m)
            }
            _ => {
                eprintln!("usage: netctl iface <up|down|mtu> <ifname> [mtu]");
                return 2;
            }
        };
        let admin = match connect_admin(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };
        let mut req_wire = [0u8; 128];
        let mut call = match net_admin::submit_set_iface_state(
            &admin,
            &net_admin::set_iface_state_request {
                iface_name: iface.as_bytes(),
                up,
                mtu,
            },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("netctl: set_iface_state submit failed: {e:?}");
                return 1;
            }
        };
        if !wait_readable(call.get()).await {
            return 1;
        }
        match net_admin::take_set_iface_state(&mut call, &mut [0u8; 64]) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("netctl: set_iface_state failed: {e:?}");
                1
            }
        }
    }

    async fn cmd_ipv6(sd: sys::Handle, args: &[String]) -> i32 {
        if args.len() < 3 || args[0] != "autoconf" {
            eprintln!("usage: netctl ipv6 autoconf <ifname> <on|off>");
            return 2;
        }
        let iface = args[1].as_str();
        let on = u32::from(matches!(args[2].as_str(), "on" | "1" | "true"));
        let admin = match connect_admin(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };
        let mut req_wire = [0u8; 128];
        let mut call = match net_admin::submit_set_ipv6_autoconf(
            &admin,
            &net_admin::set_ipv6_autoconf_request {
                iface_name: iface.as_bytes(),
                slaac_enabled: on,
                dhcpv6_enabled: on,
            },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("netctl: set_ipv6_autoconf submit failed: {e:?}");
                return 1;
            }
        };
        if !wait_readable(call.get()).await {
            return 1;
        }
        match net_admin::take_set_ipv6_autoconf(&mut call, &mut [0u8; 64]) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("netctl: set_ipv6_autoconf failed: {e:?}");
                1
            }
        }
    }

    async fn cmd_route(sd: sys::Handle, args: &[String]) -> i32 {
        let admin = match connect_admin(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };
        match args.first().map(|s| s.as_str()) {
            None | Some("list") => {
                let mut cursor = 0u32;
                println!("{:<28} {:<24} {:<8} {:<8} {}", "PREFIX", "NEXT_HOP", "DEV", "METRIC", "SRC");
                loop {
                    let mut req_wire = [0u8; 64];
                    let mut call = match net_admin::submit_list_routes(
                        &admin,
                        &net_admin::list_routes_request { cursor },
                        ResourceTransferBuilder::new(),
                        &mut req_wire,
                        0,
                    ) {
                        Ok(c) => c,
                        Err(e) => {
                            eprintln!("netctl: list_routes failed: {e:?}");
                            return 1;
                        }
                    };
                    if !wait_readable(call.get()).await {
                        return 1;
                    }
                    let mut resp_wire = [0u8; 4096];
                    let resp = match net_admin::take_list_routes(&mut call, &mut resp_wire) {
                        Ok(r) => r,
                        Err(e) => {
                            eprintln!("netctl: list_routes take failed: {e:?}");
                            return 1;
                        }
                    };
                    for r in resp.routes.iter().take(resp.count as usize) {
                        let pfx = format!(
                            "{}/{}",
                            IpAddrRepr::from(r.prefix).format_string(),
                            r.prefix_len
                        );
                        let nh_repr = IpAddrRepr::from(r.next_hop);
                        let nh = if nh_repr.family == 0 {
                            String::from("direct")
                        } else {
                            nh_repr.format_string()
                        };
                        let nlen = (r.iface_name_len as usize).min(r.iface_name.len());
                        let dev = core::str::from_utf8(&r.iface_name[..nlen]).unwrap_or("?");
                        let src = RouteSource::from_u32(r.source)
                            .map(|s| s.label())
                            .unwrap_or("?");
                        println!("{pfx:<28} {nh:<24} {dev:<8} {:<8} {src}", r.metric);
                    }
                    if resp.next_cursor == 0 {
                        break;
                    }
                    cursor = resp.next_cursor;
                }
                0
            }
            Some("add") if args.len() >= 4 => {
                // netctl route add <prefix/len> [via <gw>] dev <ifname> [metric <m>]
                let Some((ip_s, pfx_s)) = args[1].split_once('/') else {
                    eprintln!("netctl: expected <ip>/<prefix>");
                    return 2;
                };
                let Some(prefix) = parse_ip_str(ip_s) else {
                    eprintln!("netctl: invalid prefix IP: {ip_s}");
                    return 2;
                };
                let Ok(prefix_len) = pfx_s.parse::<u32>() else {
                    eprintln!("netctl: invalid prefix len");
                    return 2;
                };
                let mut next_hop = IpAddrRepr::unspecified();
                let mut dev = String::from("eth0");
                let mut metric = 100u32;
                let mut i = 2;
                while i + 1 < args.len() {
                    match args[i].as_str() {
                        "via" => {
                            let Some(g) = parse_ip_str(&args[i + 1]) else {
                                eprintln!("netctl: invalid gateway: {}", args[i + 1]);
                                return 2;
                            };
                            next_hop = g;
                        }
                        "dev" => dev = args[i + 1].clone(),
                        "metric" => metric = args[i + 1].parse().unwrap_or(100),
                        _ => {}
                    }
                    i += 2;
                }
                let mut req_wire = [0u8; 256];
                let mut call = match net_admin::submit_add_route(
                    &admin,
                    &net_admin::add_route_request {
                        prefix: prefix.into(),
                        prefix_len,
                        next_hop: next_hop.into(),
                        iface_name: dev.as_bytes(),
                        metric,
                    },
                    ResourceTransferBuilder::new(),
                    &mut req_wire,
                    0,
                ) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("netctl: add_route failed: {e:?}");
                        return 1;
                    }
                };
                if !wait_readable(call.get()).await {
                    return 1;
                }
                match net_admin::take_add_route(&mut call, &mut [0u8; 64]) {
                    Ok(_) => 0,
                    Err(e) => {
                        eprintln!("netctl: add_route error: {e:?}");
                        1
                    }
                }
            }
            Some("del") if args.len() >= 2 => {
                let Some((ip_s, pfx_s)) = args[1].split_once('/') else {
                    eprintln!("netctl: expected <ip>/<prefix>");
                    return 2;
                };
                let Some(prefix) = parse_ip_str(ip_s) else {
                    eprintln!("netctl: invalid prefix IP: {ip_s}");
                    return 2;
                };
                let Ok(prefix_len) = pfx_s.parse::<u32>() else {
                    return 2;
                };
                let mut dev = String::new();
                let mut metric = 0u32;
                let mut i = 2;
                while i + 1 < args.len() {
                    match args[i].as_str() {
                        "dev" => dev = args[i + 1].clone(),
                        "metric" => metric = args[i + 1].parse().unwrap_or(0),
                        _ => {}
                    }
                    i += 2;
                }
                let mut req_wire = [0u8; 256];
                let mut call = match net_admin::submit_del_route(
                    &admin,
                    &net_admin::del_route_request {
                        prefix: prefix.into(),
                        prefix_len,
                        iface_name: dev.as_bytes(),
                        metric,
                    },
                    ResourceTransferBuilder::new(),
                    &mut req_wire,
                    0,
                ) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("netctl: del_route failed: {e:?}");
                        return 1;
                    }
                };
                if !wait_readable(call.get()).await {
                    return 1;
                }
                match net_admin::take_del_route(&mut call, &mut [0u8; 64]) {
                    Ok(_) => 0,
                    Err(e) => {
                        eprintln!("netctl: del_route error: {e:?}");
                        1
                    }
                }
            }
            _ => {
                eprintln!("usage: netctl route <list|add <cidr> [via <gw>] dev <if> [metric <n>]|del <cidr> [dev <if>]>");
                2
            }
        }
    }

    async fn cmd_forward(sd: sys::Handle, args: &[String]) -> i32 {
        let admin = match connect_admin(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };
        let mut req_wire = [0u8; 64];
        let mut get_call = match net_admin::submit_get_forwarding(
            &admin,
            &net_admin::get_forwarding_request {},
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("netctl: get_forwarding failed: {e:?}");
                return 1;
            }
        };
        if !wait_readable(get_call.get()).await {
            return 1;
        }
        let cur = match net_admin::take_get_forwarding(&mut get_call, &mut [0u8; 64]) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("netctl: get_forwarding take failed: {e:?}");
                return 1;
            }
        };
        if args.is_empty() {
            println!(
                "ipv4_forwarding={} ipv6_forwarding={}",
                cur.ipv4_forwarding, cur.ipv6_forwarding
            );
            return 0;
        }
        if args.len() != 2 {
            eprintln!("usage: netctl forward [ipv4|ipv6 <on|off>]");
            return 2;
        }
        let on = u32::from(matches!(args[1].as_str(), "on" | "1" | "true"));
        let (v4, v6) = match args[0].as_str() {
            "ipv4" => (on, cur.ipv6_forwarding),
            "ipv6" => (cur.ipv4_forwarding, on),
            _ => {
                eprintln!("usage: netctl forward [ipv4|ipv6 <on|off>]");
                return 2;
            }
        };
        let mut set_wire = [0u8; 64];
        let mut set_call = match net_admin::submit_set_forwarding(
            &admin,
            &net_admin::set_forwarding_request {
                ipv4_forwarding: v4,
                ipv6_forwarding: v6,
            },
            ResourceTransferBuilder::new(),
            &mut set_wire,
            0,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("netctl: set_forwarding failed: {e:?}");
                return 1;
            }
        };
        if !wait_readable(set_call.get()).await {
            return 1;
        }
        match net_admin::take_set_forwarding(&mut set_call, &mut [0u8; 64]) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("netctl: set_forwarding error: {e:?}");
                1
            }
        }
    }

    async fn cmd_fw(sd: sys::Handle, args: &[String]) -> i32 {
        let fw = match connect_firewall(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };
        match args.first().map(|s| s.as_str()) {
            None | Some("list") => {
                let mut pol_wire = [0u8; 64];
                if let Ok(mut c) = net_firewall::submit_get_chain_policies(
                    &fw,
                    &net_firewall::get_chain_policies_request {},
                    ResourceTransferBuilder::new(),
                    &mut pol_wire,
                    0,
                ) {
                    if wait_readable(c.get()).await {
                        if let Ok(p) = net_firewall::take_get_chain_policies(&mut c, &mut [0u8; 64]) {
                            let pol = p.policies;
                            println!(
                                "policies: INPUT={} FORWARD={} OUTPUT={}",
                                FwAction::from_u32(pol.input_policy).map_or("?", |a| a.label()),
                                FwAction::from_u32(pol.forward_policy).map_or("?", |a| a.label()),
                                FwAction::from_u32(pol.output_policy).map_or("?", |a| a.label()),
                            );
                        }
                    }
                }
                let mut cursor = 0u32;
                println!("{:<4} {:<10} {:<6} {:<6} {:<8} {:<10} {}", "ID", "CHAIN", "PRIO", "PROTO", "ACTION", "PKTS", "BYTES");
                loop {
                    let mut req_wire = [0u8; 64];
                    let Ok(mut call) = net_firewall::submit_list_fw_rules(
                        &fw,
                        &net_firewall::list_fw_rules_request { cursor },
                        ResourceTransferBuilder::new(),
                        &mut req_wire,
                        0,
                    ) else {
                        return 1;
                    };
                    if !wait_readable(call.get()).await {
                        return 1;
                    }
                    let mut resp_wire = [0u8; 4096];
                    let Ok(resp) = net_firewall::take_list_fw_rules(&mut call, &mut resp_wire) else {
                        return 1;
                    };
                    for r in resp.rules.iter().take(resp.count as usize) {
                        let chain = Chain::from_u32(r.chain).map_or("?", |c| c.label());
                        let action = FwAction::from_u32(r.action).map_or("?", |a| a.label());
                        println!(
                            "{:<4} {:<10} {:<6} {:<6} {:<8} {:<10} {}",
                            r.id, chain, r.priority, r.proto, action, r.hit_packets, r.hit_bytes
                        );
                    }
                    if resp.next_cursor == 0 {
                        break;
                    }
                    cursor = resp.next_cursor;
                }
                0
            }
            Some("policy") if args.len() == 3 => {
                let Some(c) = Chain::from_str_name(&args[1]) else {
                    eprintln!("netctl: invalid chain: {}", args[1]);
                    return 2;
                };
                let Some(a) = FwAction::from_str_name(&args[2]) else {
                    eprintln!("netctl: invalid action: {}", args[2]);
                    return 2;
                };
                let mut req_wire = [0u8; 64];
                let Ok(mut call) = net_firewall::submit_set_chain_policy(
                    &fw,
                    &net_firewall::set_chain_policy_request {
                        chain: c as u32,
                        action: a as u32,
                    },
                    ResourceTransferBuilder::new(),
                    &mut req_wire,
                    0,
                ) else {
                    return 1;
                };
                if !wait_readable(call.get()).await {
                    return 1;
                }
                match net_firewall::take_set_chain_policy(&mut call, &mut [0u8; 64]) {
                    Ok(_) => 0,
                    Err(e) => {
                        eprintln!("netctl: set_chain_policy failed: {e:?}");
                        1
                    }
                }
            }
            Some("add") if args.len() >= 3 => {
                // netctl fw add <CHAIN> <ACTION> [proto tcp|udp|icmp] [dport <p>] [in <if>] [out <if>] [prio <n>]
                let Some(c) = Chain::from_str_name(&args[1]) else {
                    eprintln!("netctl: invalid chain: {}", args[1]);
                    return 2;
                };
                let Some(a) = FwAction::from_str_name(&args[2]) else {
                    eprintln!("netctl: invalid action: {}", args[2]);
                    return 2;
                };
                let mut rule = net_firewall::NetFwRule {
                    chain: c as u32,
                    action: a as u32,
                    priority: 100,
                    ..Default::default()
                };
                let mut i = 3;
                while i + 1 < args.len() {
                    match args[i].as_str() {
                        "proto" => {
                            rule.proto = match args[i + 1].to_ascii_lowercase().as_str() {
                                "tcp" => 6,
                                "udp" => 17,
                                "icmp" => 1,
                                "icmpv6" => 58,
                                other => other.parse().unwrap_or(0),
                            };
                        }
                        "dport" => {
                            let p = args[i + 1].parse().unwrap_or(0);
                            rule.dst_port_min = p;
                            rule.dst_port_max = p;
                        }
                        "sport" => {
                            let p = args[i + 1].parse().unwrap_or(0);
                            rule.src_port_min = p;
                            rule.src_port_max = p;
                        }
                        "in" => {
                            let (buf, len) = copy_name_fixed(&args[i + 1]);
                            rule.in_iface = buf;
                            rule.in_iface_len = len;
                        }
                        "out" => {
                            let (buf, len) = copy_name_fixed(&args[i + 1]);
                            rule.out_iface = buf;
                            rule.out_iface_len = len;
                        }
                        "prio" => rule.priority = args[i + 1].parse().unwrap_or(100),
                        _ => {}
                    }
                    i += 2;
                }
                let mut req_wire = [0u8; 512];
                let Ok(mut call) = net_firewall::submit_add_fw_rule(
                    &fw,
                    &net_firewall::add_fw_rule_request { rule },
                    ResourceTransferBuilder::new(),
                    &mut req_wire,
                    0,
                ) else {
                    return 1;
                };
                if !wait_readable(call.get()).await {
                    return 1;
                }
                match net_firewall::take_add_fw_rule(&mut call, &mut [0u8; 64]) {
                    Ok(r) => {
                        println!("added rule id={}", r.id);
                        0
                    }
                    Err(e) => {
                        eprintln!("netctl: add_fw_rule failed: {e:?}");
                        1
                    }
                }
            }
            Some("del") if args.len() == 2 => {
                let Ok(id) = args[1].parse::<u32>() else {
                    return 2;
                };
                let mut req_wire = [0u8; 64];
                let Ok(mut call) = net_firewall::submit_del_fw_rule(
                    &fw,
                    &net_firewall::del_fw_rule_request { id },
                    ResourceTransferBuilder::new(),
                    &mut req_wire,
                    0,
                ) else {
                    return 1;
                };
                if !wait_readable(call.get()).await {
                    return 1;
                }
                match net_firewall::take_del_fw_rule(&mut call, &mut [0u8; 64]) {
                    Ok(_) => 0,
                    Err(e) => {
                        eprintln!("netctl: del_fw_rule failed: {e:?}");
                        1
                    }
                }
            }
            Some("flush") => {
                let chain = args
                    .get(1)
                    .and_then(|s| Chain::from_str_name(s))
                    .map_or(0, |c| c as u32);
                let mut req_wire = [0u8; 64];
                let Ok(mut call) = net_firewall::submit_flush_fw_rules(
                    &fw,
                    &net_firewall::flush_fw_rules_request { chain },
                    ResourceTransferBuilder::new(),
                    &mut req_wire,
                    0,
                ) else {
                    return 1;
                };
                if !wait_readable(call.get()).await {
                    return 1;
                }
                match net_firewall::take_flush_fw_rules(&mut call, &mut [0u8; 64]) {
                    Ok(_) => 0,
                    Err(e) => {
                        eprintln!("netctl: flush_fw_rules failed: {e:?}");
                        1
                    }
                }
            }
            Some("apply") => {
                let path = args
                    .get(1)
                    .map(|s| s.as_str())
                    .unwrap_or("/etc/netd/firewall.toml");
                let content = match std::fs::read_to_string(path) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("netctl: cannot read {path}: {e}");
                        return 1;
                    }
                };
                let mut parsed = FirewallEngine::new();
                if let Err(e) = parsed.apply_toml(&content) {
                    eprintln!("netctl: {e}");
                    return 1;
                }
                // Apply default policies
                for (chain, action) in [
                    (Chain::Input as u32, parsed.policies.input as u32),
                    (Chain::Forward as u32, parsed.policies.forward as u32),
                    (Chain::Output as u32, parsed.policies.output as u32),
                ] {
                    let mut req_wire = [0u8; 64];
                    if let Ok(mut c) = net_firewall::submit_set_chain_policy(
                        &fw,
                        &net_firewall::set_chain_policy_request { chain, action },
                        ResourceTransferBuilder::new(),
                        &mut req_wire,
                        0,
                    ) {
                        if wait_readable(c.get()).await {
                            let _ = net_firewall::take_set_chain_policy(&mut c, &mut [0u8; 64]);
                        }
                    }
                }
                // Flush existing FW rules and push parsed FW rules
                let mut flush_wire = [0u8; 64];
                if let Ok(mut c) = net_firewall::submit_flush_fw_rules(
                    &fw,
                    &net_firewall::flush_fw_rules_request { chain: 0 },
                    ResourceTransferBuilder::new(),
                    &mut flush_wire,
                    0,
                ) {
                    if wait_readable(c.get()).await {
                        let _ = net_firewall::take_flush_fw_rules(&mut c, &mut [0u8; 64]);
                    }
                }
                for r in &parsed.fw_rules {
                    let (in_iface, in_iface_len) =
                        copy_name_fixed(r.in_iface.as_deref().unwrap_or(""));
                    let (out_iface, out_iface_len) =
                        copy_name_fixed(r.out_iface.as_deref().unwrap_or(""));
                    let (src_addr, src_prefix_len) = match r.src_cidr {
                        Some(p) => (
                            match p.addr() {
                                std::net::IpAddr::V4(v4) => IpAddrRepr::from_ipv4(v4).into(),
                                std::net::IpAddr::V6(v6) => IpAddrRepr::from_ipv6(v6).into(),
                            },
                            u32::from(p.prefix_len()),
                        ),
                        None => (IpAddrRepr::unspecified().into(), 0),
                    };
                    let (dst_addr, dst_prefix_len) = match r.dst_cidr {
                        Some(p) => (
                            match p.addr() {
                                std::net::IpAddr::V4(v4) => IpAddrRepr::from_ipv4(v4).into(),
                                std::net::IpAddr::V6(v6) => IpAddrRepr::from_ipv6(v6).into(),
                            },
                            u32::from(p.prefix_len()),
                        ),
                        None => (IpAddrRepr::unspecified().into(), 0),
                    };
                    let rule = net_firewall::NetFwRule {
                        id: 0,
                        chain: r.chain as u32,
                        priority: r.priority,
                        in_iface,
                        in_iface_len,
                        out_iface,
                        out_iface_len,
                        family: r.family,
                        proto: u32::from(r.proto),
                        src_addr,
                        src_prefix_len,
                        dst_addr,
                        dst_prefix_len,
                        src_port_min: r.src_port_range.map_or(0, |p| p.0),
                        src_port_max: r.src_port_range.map_or(0, |p| p.1),
                        dst_port_min: r.dst_port_range.map_or(0, |p| p.0),
                        dst_port_max: r.dst_port_range.map_or(0, |p| p.1),
                        ct_state_mask: r.ct_state_mask,
                        action: r.action as u32,
                        hit_packets: 0,
                        hit_bytes: 0,
                    };
                    let mut req_wire = [0u8; 512];
                    if let Ok(mut c) = net_firewall::submit_add_fw_rule(
                        &fw,
                        &net_firewall::add_fw_rule_request { rule },
                        ResourceTransferBuilder::new(),
                        &mut req_wire,
                        0,
                    ) {
                        if wait_readable(c.get()).await {
                            let _ = net_firewall::take_add_fw_rule(&mut c, &mut [0u8; 64]);
                        }
                    }
                }
                for n in &parsed.nat_rules {
                    let (in_iface, in_iface_len) =
                        copy_name_fixed(n.in_iface.as_deref().unwrap_or(""));
                    let (out_iface, out_iface_len) =
                        copy_name_fixed(n.out_iface.as_deref().unwrap_or(""));
                    let translate_ip = match n.translate_ip {
                        Some(std::net::IpAddr::V4(v4)) => IpAddrRepr::from_ipv4(v4).into(),
                        Some(std::net::IpAddr::V6(v6)) => IpAddrRepr::from_ipv6(v6).into(),
                        None => IpAddrRepr::unspecified().into(),
                    };
                    let (match_src_addr, match_src_prefix_len) = match n.match_src_cidr {
                        Some(p) => (
                            match p.addr() {
                                std::net::IpAddr::V4(v4) => IpAddrRepr::from_ipv4(v4).into(),
                                std::net::IpAddr::V6(v6) => IpAddrRepr::from_ipv6(v6).into(),
                            },
                            u32::from(p.prefix_len()),
                        ),
                        None => (IpAddrRepr::unspecified().into(), 0),
                    };
                    let (match_dst_addr, match_dst_prefix_len) = match n.match_dst_cidr {
                        Some(p) => (
                            match p.addr() {
                                std::net::IpAddr::V4(v4) => IpAddrRepr::from_ipv4(v4).into(),
                                std::net::IpAddr::V6(v6) => IpAddrRepr::from_ipv6(v6).into(),
                            },
                            u32::from(p.prefix_len()),
                        ),
                        None => (IpAddrRepr::unspecified().into(), 0),
                    };
                    let rule = net_firewall::NetNatRule {
                        id: 0,
                        chain: n.chain as u32,
                        in_iface,
                        in_iface_len,
                        out_iface,
                        out_iface_len,
                        proto: u32::from(n.proto),
                        match_src_addr,
                        match_src_prefix_len,
                        match_dst_addr,
                        match_dst_prefix_len,
                        match_dst_port: n.match_dst_port.unwrap_or(0),
                        kind: n.kind as u32,
                        translate_ip,
                        translate_port_min: n.translate_port_range.map_or(0, |p| p.0),
                        translate_port_max: n.translate_port_range.map_or(0, |p| p.1),
                        hit_packets: 0,
                    };
                    let mut req_wire = [0u8; 512];
                    if let Ok(mut c) = net_firewall::submit_add_nat_rule(
                        &fw,
                        &net_firewall::add_nat_rule_request { rule },
                        ResourceTransferBuilder::new(),
                        &mut req_wire,
                        0,
                    ) {
                        if wait_readable(c.get()).await {
                            let _ = net_firewall::take_add_nat_rule(&mut c, &mut [0u8; 64]);
                        }
                    }
                }
                println!(
                    "applied {path} ({} fw rules, {} nat rules)",
                    parsed.fw_rules.len(),
                    parsed.nat_rules.len()
                );
                0
            }
            _ => {
                eprintln!("usage: netctl fw <list|policy <chain> <action>|add <chain> <action> ...|del <id>|flush [chain]|apply [path]>");
                2
            }
        }
    }

    async fn cmd_nat(sd: sys::Handle, args: &[String]) -> i32 {
        let fw = match connect_firewall(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };
        match args.first().map(|s| s.as_str()) {
            None | Some("list") => {
                let mut cursor = 0u32;
                println!("{:<4} {:<12} {:<12} {:<6} {}", "ID", "CHAIN", "KIND", "PROTO", "PKTS");
                loop {
                    let mut req_wire = [0u8; 64];
                    let Ok(mut call) = net_firewall::submit_list_nat_rules(
                        &fw,
                        &net_firewall::list_nat_rules_request { cursor },
                        ResourceTransferBuilder::new(),
                        &mut req_wire,
                        0,
                    ) else {
                        return 1;
                    };
                    if !wait_readable(call.get()).await {
                        return 1;
                    }
                    let mut resp_wire = [0u8; 4096];
                    let Ok(resp) = net_firewall::take_list_nat_rules(&mut call, &mut resp_wire)
                    else {
                        return 1;
                    };
                    for r in resp.rules.iter().take(resp.count as usize) {
                        let chain = Chain::from_u32(r.chain).map_or("?", |c| c.label());
                        let kind = NatKind::from_u32(r.kind).map_or("?", |k| k.label());
                        println!("{:<4} {:<12} {:<12} {:<6} {}", r.id, chain, kind, r.proto, r.hit_packets);
                    }
                    if resp.next_cursor == 0 {
                        break;
                    }
                    cursor = resp.next_cursor;
                }
                0
            }
            Some("add") if args.len() >= 3 => {
                // netctl nat add <POSTROUTING|PREROUTING> <MASQUERADE|SNAT|DNAT> [out <if>] [in <if>] [to <ip>] [dport <p>] [toport <p>]
                let Some(c) = Chain::from_str_name(&args[1]) else {
                    return 2;
                };
                let Some(k) = NatKind::from_str_name(&args[2]) else {
                    return 2;
                };
                let mut rule = net_firewall::NetNatRule {
                    chain: c as u32,
                    kind: k as u32,
                    ..Default::default()
                };
                let mut i = 3;
                while i + 1 < args.len() {
                    match args[i].as_str() {
                        "out" => {
                            let (buf, len) = copy_name_fixed(&args[i + 1]);
                            rule.out_iface = buf;
                            rule.out_iface_len = len;
                        }
                        "in" => {
                            let (buf, len) = copy_name_fixed(&args[i + 1]);
                            rule.in_iface = buf;
                            rule.in_iface_len = len;
                        }
                        "to" => {
                            if let Some(ip) = parse_ip_str(&args[i + 1]) {
                                rule.translate_ip = ip.into();
                            }
                        }
                        "dport" => rule.match_dst_port = args[i + 1].parse().unwrap_or(0),
                        "toport" => {
                            let p = args[i + 1].parse().unwrap_or(0);
                            rule.translate_port_min = p;
                            rule.translate_port_max = p;
                        }
                        _ => {}
                    }
                    i += 2;
                }
                let mut req_wire = [0u8; 512];
                let Ok(mut call) = net_firewall::submit_add_nat_rule(
                    &fw,
                    &net_firewall::add_nat_rule_request { rule },
                    ResourceTransferBuilder::new(),
                    &mut req_wire,
                    0,
                ) else {
                    return 1;
                };
                if !wait_readable(call.get()).await {
                    return 1;
                }
                match net_firewall::take_add_nat_rule(&mut call, &mut [0u8; 64]) {
                    Ok(r) => {
                        println!("added nat rule id={}", r.id);
                        0
                    }
                    Err(e) => {
                        eprintln!("netctl: add_nat_rule failed: {e:?}");
                        1
                    }
                }
            }
            Some("del") if args.len() == 2 => {
                let Ok(id) = args[1].parse::<u32>() else {
                    return 2;
                };
                let mut req_wire = [0u8; 64];
                let Ok(mut call) = net_firewall::submit_del_nat_rule(
                    &fw,
                    &net_firewall::del_nat_rule_request { id },
                    ResourceTransferBuilder::new(),
                    &mut req_wire,
                    0,
                ) else {
                    return 1;
                };
                if !wait_readable(call.get()).await {
                    return 1;
                }
                match net_firewall::take_del_nat_rule(&mut call, &mut [0u8; 64]) {
                    Ok(_) => 0,
                    Err(e) => {
                        eprintln!("netctl: del_nat_rule failed: {e:?}");
                        1
                    }
                }
            }
            _ => {
                eprintln!("usage: netctl nat <list|add <chain> <kind> ...|del <id>>");
                2
            }
        }
    }

    async fn cmd_conntrack(sd: sys::Handle, args: &[String]) -> i32 {
        let fw = match connect_firewall(sd).await {
            Ok(ep) => ep,
            Err(e) => {
                eprintln!("netctl: {e}");
                return 1;
            }
        };
        match args.first().map(|s| s.as_str()) {
            None | Some("list") => {
                let mut cursor = 0u32;
                println!("{:<6} {:<6} {:<24} {:<24} {:<8} {}", "PROTO", "STATE", "ORIG_SRC", "ORIG_DST", "PKTS", "TTL");
                loop {
                    let mut req_wire = [0u8; 64];
                    let Ok(mut call) = net_firewall::submit_list_conntrack(
                        &fw,
                        &net_firewall::list_conntrack_request { cursor },
                        ResourceTransferBuilder::new(),
                        &mut req_wire,
                        0,
                    ) else {
                        return 1;
                    };
                    if !wait_readable(call.get()).await {
                        return 1;
                    }
                    let mut resp_wire = [0u8; 4096];
                    let Ok(resp) = net_firewall::take_list_conntrack(&mut call, &mut resp_wire)
                    else {
                        return 1;
                    };
                    for e in resp.entries.iter().take(resp.count as usize) {
                        let s = format!(
                            "{}:{}",
                            IpAddrRepr::from(e.orig_src).format_string(),
                            e.orig_src_port
                        );
                        let d = format!(
                            "{}:{}",
                            IpAddrRepr::from(e.orig_dst).format_string(),
                            e.orig_dst_port
                        );
                        println!(
                            "{:<6} {:<6} {:<24} {:<24} {:<8} {}s",
                            e.proto, e.state, s, d, e.packets, e.ttl_remaining_secs
                        );
                    }
                    if resp.next_cursor == 0 {
                        break;
                    }
                    cursor = resp.next_cursor;
                }
                0
            }
            Some("flush") => {
                let mut req_wire = [0u8; 64];
                let Ok(mut call) = net_firewall::submit_flush_conntrack(
                    &fw,
                    &net_firewall::flush_conntrack_request {},
                    ResourceTransferBuilder::new(),
                    &mut req_wire,
                    0,
                ) else {
                    return 1;
                };
                if !wait_readable(call.get()).await {
                    return 1;
                }
                match net_firewall::take_flush_conntrack(&mut call, &mut [0u8; 64]) {
                    Ok(_) => 0,
                    Err(e) => {
                        eprintln!("netctl: flush_conntrack failed: {e:?}");
                        1
                    }
                }
            }
            _ => {
                eprintln!("usage: netctl conntrack <list|flush>");
                2
            }
        }
    }

    pub async fn run() -> i32 {
        if let Err(err) = naos_runtime::init_cli() {
            eprintln!("netctl: init_cli failed: {err}");
            return 2;
        }
        let mut sd = sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            sd = boot.service_directory().raw();
        });
        if sd == sys::HANDLE_INVALID {
            eprintln!("netctl: service directory unavailable");
            return 2;
        }
        let args: Vec<String> = env::args().skip(1).collect();
        match args.first().map(|s| s.as_str()) {
            None | Some("status") | Some("addr") => cmd_status(sd).await,
            Some("sockets") => cmd_sockets(sd).await,
            Some("resolve") if args.len() == 2 => cmd_resolve(sd, &args[1]).await,
            Some("http-get") if args.len() == 3 || args.len() == 4 => {
                let Ok(port) = args[2].parse::<u16>() else {
                    eprintln!("netctl: invalid port");
                    return 2;
                };
                let path = args.get(3).map(|s| s.as_str()).unwrap_or("/");
                cmd_http_get(sd, &args[1], port, path).await
            }
            Some("tcp-smoke") => cmd_tcp_smoke(sd).await,
            Some("std-net-smoke") => cmd_std_net_smoke(),
            Some("set-ip") if args.len() == 3 || args.len() == 4 => {
                cmd_set_ip(sd, &args[1], &args[2], args.get(3).map(|s| s.as_str())).await
            }
            Some("dhcp") if args.len() == 3 => {
                let on = matches!(args[2].as_str(), "on" | "1" | "true");
                cmd_dhcp(sd, &args[1], on).await
            }
            Some("set-dns") => cmd_set_dns(sd, &args[1..]).await,
            Some("iface") => cmd_iface(sd, &args[1..]).await,
            Some("ipv6") => cmd_ipv6(sd, &args[1..]).await,
            Some("route") => cmd_route(sd, &args[1..]).await,
            Some("forward") => cmd_forward(sd, &args[1..]).await,
            Some("fw") => cmd_fw(sd, &args[1..]).await,
            Some("nat") => cmd_nat(sd, &args[1..]).await,
            Some("conntrack") => cmd_conntrack(sd, &args[1..]).await,
            _ => {
                eprintln!("usage: netctl <status|addr|sockets|resolve <host>|http-get <host> <port> [path]|tcp-smoke|std-net-smoke|set-ip <iface> <ip/prefix> [gw]|dhcp <iface> <on|off>|set-dns [ip...]|iface|ipv6|route|forward|fw|nat|conntrack>");
                2
            }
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
        eprintln!("netctl is a NaOS native command");
        std::process::exit(1);
    }
}
