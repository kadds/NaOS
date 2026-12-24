//! Native `/bin/netctl` management CLI using NaOS `NetAdmin` and `NetStack`.

#[cfg(target_os = "naos")]
mod app {
    use naos_idl::{
        OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, net_admin, net_stack,
        tcp_listener, tcp_stream, udp_socket,
    };
    use naos_sys as sys;
    use netd::types::{
        FAMILY_IPV4, FAMILY_UNSPEC, FLAG_NONBLOCK, IFF_DHCP_ENABLED, IFF_LOOPBACK, IFF_RUNNING,
        IFF_UP, IpAddrRepr, PROTO_TCP, SHUTDOWN_WR, SOCK_STATE_CLOSE_WAIT, SOCK_STATE_CLOSED,
        SOCK_STATE_ESTABLISHED, SOCK_STATE_FIN_WAIT, SOCK_STATE_LISTEN, SOCK_STATE_SYN_SENT,
        SOCK_STATE_TIME_WAIT, SocketAddrRepr, parse_ip_str, parse_ipv4_str,
    };
    use servicekit::memory::MemoryObject;
    use std::env;
    use std::process;
    use std::time::Duration;

    const NET_STACK_URI: &str = "naos://system/net";
    const NET_ADMIN_URI: &str = "naos://system/net/admin";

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
            _ => {
                eprintln!("usage: netctl <status|addr|sockets|resolve <host>|http-get <host> <port> [path]|tcp-smoke|std-net-smoke|set-ip <iface> <ip/prefix> [gw]|dhcp <iface> <on|off>|set-dns [ip...]>");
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
