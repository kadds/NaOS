use netd::core::{NetCore, NoopReadiness, ReadinessSink};
use netd::hosts::{DnsCache, HostsTable, format_resolv_conf, parse_resolv_conf};
use netd::types::{
    EAFNOSUPPORT, EINPROGRESS, ENETUNREACH, ETIMEDOUT, FAMILY_IPV4, FAMILY_IPV6, FAMILY_UNSPEC,
    FLAG_NONBLOCK, FLAG_PEEK, IFF_LOOPBACK, IFF_RUNNING, IFF_UP, IpAddrRepr, SHUTDOWN_WR,
    SocketAddrRepr,
};
use smoltcp::wire::{Ipv4Address, Ipv6Address};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::oneshot;

#[derive(Clone, Default)]
struct TrackedReadiness {
    rx: Arc<AtomicBool>,
    tx: Arc<AtomicBool>,
}

impl ReadinessSink for TrackedReadiness {
    fn set_rx(&mut self, ready: bool) {
        self.rx.store(ready, Ordering::SeqCst);
    }

    fn set_tx(&mut self, ready: bool) {
        self.tx.store(ready, Ordering::SeqCst);
    }
}

#[test]
fn hosts_and_resolv_conf_parsing() {
    let hosts = HostsTable::parse(
        "
        # comment line
        127.0.0.1   localhost local.test
        ::1         localhost ip6-localhost
        10.0.2.2    gateway GW # inline comment
        invalid_ip  ignored
        ",
    );
    assert_eq!(
        hosts.lookup("LOCALHOST", FAMILY_IPV4),
        Some(vec![IpAddrRepr::from_ipv4(Ipv4Address::new(127, 0, 0, 1))])
    );
    assert_eq!(
        hosts.lookup("LOCALHOST", FAMILY_IPV6),
        Some(vec![IpAddrRepr::from_ipv6(Ipv6Address::LOCALHOST)])
    );
    assert_eq!(
        hosts.lookup("local.test.", FAMILY_UNSPEC),
        Some(vec![IpAddrRepr::from_ipv4(Ipv4Address::new(127, 0, 0, 1))])
    );
    assert_eq!(
        hosts.lookup("gw", FAMILY_IPV4),
        Some(vec![IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 2))])
    );
    assert_eq!(hosts.lookup("unknown.host", FAMILY_UNSPEC), None);

    let servers = parse_resolv_conf(
        "
        # DNS config
        nameserver 10.0.2.3
        nameserver 1.1.1.1 ; secondary
        nameserver 10.0.2.3
        ",
    );
    assert_eq!(
        servers,
        vec![Ipv4Address::new(10, 0, 2, 3), Ipv4Address::new(1, 1, 1, 1)]
    );
    let formatted = format_resolv_conf(&servers);
    assert!(formatted.contains("nameserver 10.0.2.3\n"));
    assert!(formatted.contains("nameserver 1.1.1.1\n"));
}

#[test]
fn dns_cache_ttl_and_expiry() {
    let mut cache = DnsCache::default();
    let v4 = IpAddrRepr::from_ipv4(Ipv4Address::new(93, 184, 216, 34));
    let v6 = IpAddrRepr::from_ipv6(Ipv6Address::new(0x2606, 0x2800, 0x220, 1, 0x248, 0x1893, 0x25c8, 0x1946));
    cache.insert("Example.COM", FAMILY_IPV4, vec![v4], 10, 1000);
    cache.insert("Example.COM", FAMILY_IPV6, vec![v6], 20, 1000);
    let (addrs, ttl) = cache.lookup("example.com.", FAMILY_IPV4, 5000).expect("v4 cache hit");
    assert_eq!(addrs, vec![v4]);
    assert_eq!(ttl, 6);
    assert!(cache.lookup("example.com", FAMILY_IPV4, 11_000).is_none());
    let (addrs6, ttl6) = cache.lookup("example.com", FAMILY_IPV6, 11_000).expect("v6 cache hit");
    assert_eq!(addrs6, vec![v6]);
    assert_eq!(ttl6, 10);
}

#[test]
fn loopback_works_without_eth0() {
    let mut core = NetCore::new(42);
    let ifaces = core.list_interfaces();
    assert_eq!(ifaces.len(), 1);
    assert_eq!(ifaces[0].name, "lo");
    assert_eq!(ifaces[0].flags, IFF_UP | IFF_RUNNING | IFF_LOOPBACK);
    assert_eq!(ifaces[0].ipv6_addr, IpAddrRepr::from_ipv6(Ipv6Address::LOCALHOST));
    assert_eq!(ifaces[0].ipv6_prefix_len, 128);

    let (tx, rx) = oneshot::channel();
    core.start_resolve_host("localhost", FAMILY_IPV4, 1000, 0, tx);
    let res = rx.blocking_recv().unwrap().unwrap();
    assert_eq!(res.addrs, vec![IpAddrRepr::from_ipv4(Ipv4Address::new(127, 0, 0, 1))]);

    let (tx, rx) = oneshot::channel();
    core.start_resolve_host("10.0.2.2", FAMILY_IPV4, 1000, 0, tx);
    let res = rx.blocking_recv().unwrap().unwrap();
    assert_eq!(res.addrs, vec![IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 2))]);

    let (tx, rx) = oneshot::channel();
    core.start_resolve_host("localhost", FAMILY_IPV6, 1000, 0, tx);
    let res = rx.blocking_recv().unwrap().unwrap();
    assert_eq!(res.addrs, vec![IpAddrRepr::from_ipv6(Ipv6Address::LOCALHOST)]);

    let (tx, rx) = oneshot::channel();
    core.start_resolve_host("10.0.2.2", FAMILY_IPV6, 1000, 0, tx);
    assert_eq!(rx.blocking_recv().unwrap().unwrap_err(), EAFNOSUPPORT);

    let (tx, rx) = oneshot::channel();
    core.start_ping(
        IpAddrRepr::from_ipv4(Ipv4Address::new(127, 0, 0, 1)),
        1,
        1000,
        32,
        0,
        tx,
    );
    let pong = rx.blocking_recv().unwrap().unwrap();
    assert_eq!(pong.reply_bytes, 40);

    let (tx, rx) = oneshot::channel();
    core.start_ping(
        IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 2)),
        2,
        1000,
        32,
        0,
        tx,
    );
    assert_eq!(rx.blocking_recv().unwrap().unwrap_err(), ENETUNREACH);
}

#[test]
fn virtual_l2_switch_arp_and_icmp_ping() {
    let mut node_a = NetCore::new(100);
    let mut node_b = NetCore::new(200);

    node_a.attach_eth0([0x52, 0x54, 0x00, 0x12, 0x34, 0x01], 1500, true, 0);
    node_b.attach_eth0([0x52, 0x54, 0x00, 0x12, 0x34, 0x02], 1500, true, 0);

    node_a
        .set_ip_static(
            "eth0",
            IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 15)),
            24,
            IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 2)),
        )
        .unwrap();
    node_b
        .set_ip_static(
            "eth0",
            IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 2)),
            24,
            IpAddrRepr::unspecified(),
        )
        .unwrap();

    let (tx, mut rx) = oneshot::channel();
    node_a.start_ping(
        IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 2)),
        7,
        2000,
        24,
        10,
        tx,
    );

    let mut now = 10i64;
    for _ in 0..20 {
        node_a.poll(now);
        node_b.poll(now);
        while let Some(frame) = node_a.pop_eth_tx() {
            node_b.push_eth_rx(frame);
        }
        while let Some(frame) = node_b.pop_eth_tx() {
            node_a.push_eth_rx(frame);
        }
        now += 5;
        if let Ok(result) = rx.try_recv() {
            let pong = result.expect("ICMP echo reply should succeed");
            assert_eq!(
                pong.responder,
                IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 2))
            );
            assert_eq!(pong.reply_bytes, 32);
            let metrics = node_a.get_metrics();
            assert!(metrics.tx_packets >= 2);
            assert!(metrics.rx_packets >= 2);
            return;
        }
    }
    panic!("did not receive ICMP echo reply over virtual L2 switch");
}

#[test]
fn ping_timeout_and_eth0_detach_recovery() {
    let mut core = NetCore::new(300);
    core.attach_eth0([0x52, 0x54, 0x00, 0x12, 0x34, 0x03], 1500, true, 0);
    core.set_ip_static(
        "eth0",
        IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 15)),
        24,
        IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 2)),
    )
    .unwrap();

    let (tx, rx) = oneshot::channel();
    core.start_ping(
        IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 99)),
        1,
        500,
        16,
        100,
        tx,
    );
    core.poll(100);
    core.poll(650);
    assert_eq!(rx.blocking_recv().unwrap().unwrap_err(), ETIMEDOUT);

    let (tx, rx) = oneshot::channel();
    core.start_ping(
        IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 99)),
        2,
        2000,
        16,
        700,
        tx,
    );
    core.detach_eth0();
    assert_eq!(rx.blocking_recv().unwrap().unwrap_err(), ENETUNREACH);
    assert_eq!(core.list_interfaces().len(), 1);
}

#[test]
fn loopback_tcp_multi_client_epoll_and_half_close() {
    let mut core = NetCore::new(500);
    let l_ready = TrackedReadiness::default();
    let lid = core
        .open_tcp_listener(FAMILY_IPV4, Box::new(l_ready.clone()))
        .unwrap();
    let bound = core
        .tcp_listener_bind(
            lid,
            SocketAddrRepr::from_ipv4(Ipv4Address::new(127, 0, 0, 1), 0),
        )
        .unwrap();
    core.tcp_listener_listen(lid, 4).unwrap();
    assert!(!l_ready.rx.load(Ordering::SeqCst));

    // Open TWO concurrent clients (tests Guardrail #2 listen slot pool!)
    let c1_ready = TrackedReadiness::default();
    let c1 = core
        .open_tcp_stream(FAMILY_IPV4, Box::new(c1_ready.clone()))
        .unwrap();
    let c2_ready = TrackedReadiness::default();
    let c2 = core
        .open_tcp_stream(FAMILY_IPV4, Box::new(c2_ready.clone()))
        .unwrap();

    // Nonblocking connect returns EINPROGRESS and tx_ready starts false
    let (tx1, rx1) = oneshot::channel();
    core.tcp_connect(c1, bound, FLAG_NONBLOCK, 10, tx1);
    assert_eq!(rx1.blocking_recv().unwrap().unwrap_err(), EINPROGRESS);
    assert!(!c1_ready.tx.load(Ordering::SeqCst));

    let (tx2, rx2) = oneshot::channel();
    core.tcp_connect(c2, bound, FLAG_NONBLOCK, 10, tx2);
    assert_eq!(rx2.blocking_recv().unwrap().unwrap_err(), EINPROGRESS);

    // Pump loopback until both handshakes complete
    for t in (15..100).step_by(5) {
        core.poll(t);
    }
    assert!(c1_ready.tx.load(Ordering::SeqCst));
    assert!(c2_ready.tx.load(Ordering::SeqCst));
    assert!(l_ready.rx.load(Ordering::SeqCst));
    assert_eq!(core.tcp_get_error(c1), 0);

    // Accept both connections
    let s1_ready = TrackedReadiness::default();
    let (atx1, arx1) = oneshot::channel();
    core.tcp_listener_accept(lid, FLAG_NONBLOCK, Box::new(s1_ready.clone()), atx1);
    let acc1 = arx1.blocking_recv().unwrap().unwrap();
    assert!(l_ready.rx.load(Ordering::SeqCst)); // second connection still queued

    let s2_ready = TrackedReadiness::default();
    let (atx2, arx2) = oneshot::channel();
    core.tcp_listener_accept(lid, FLAG_NONBLOCK, Box::new(s2_ready.clone()), atx2);
    let acc2 = arx2.blocking_recv().unwrap().unwrap();
    assert!(!l_ready.rx.load(Ordering::SeqCst)); // queue now empty

    // List sockets shows listener + 4 TCP streams
    let (socks, next) = core.list_sockets(0);
    assert_eq!(next, 0);
    assert_eq!(socks.len(), 5);

    // Client 1 writes, Server 1 peeks then reads, then shuts down WR -> Client 1 gets EOF
    let (wtx, wrx) = oneshot::channel();
    core.tcp_write(c1, b"naos-tcp-data".to_vec(), 0, 110, wtx);
    assert_eq!(wrx.blocking_recv().unwrap().unwrap().count, 13);
    core.poll(115);
    assert!(s1_ready.rx.load(Ordering::SeqCst));

    let (ptx, prx) = oneshot::channel();
    core.tcp_read(acc1.stream_id, 64, FLAG_NONBLOCK | FLAG_PEEK, 120, ptx);
    assert_eq!(prx.blocking_recv().unwrap().unwrap().data, b"naos-tcp-data");

    let (rtx, rrx) = oneshot::channel();
    core.tcp_read(acc1.stream_id, 64, FLAG_NONBLOCK, 125, rtx);
    assert_eq!(rrx.blocking_recv().unwrap().unwrap().data, b"naos-tcp-data");

    // Half-close from server -> client receives 0-byte EOF
    core.tcp_shutdown(acc1.stream_id, SHUTDOWN_WR).unwrap();
    core.poll(130);
    assert!(c1_ready.rx.load(Ordering::SeqCst));
    let (etx, erx) = oneshot::channel();
    core.tcp_read(c1, 64, FLAG_NONBLOCK, 135, etx);
    assert!(erx.blocking_recv().unwrap().unwrap().data.is_empty());

    // Close all streams & listener; verify orphan reap after poll
    core.close_tcp_stream(c1, 140);
    core.close_tcp_stream(acc1.stream_id, 140);
    core.close_tcp_stream(c2, 140);
    core.close_tcp_stream(acc2.stream_id, 140);
    core.close_tcp_listener(lid);
    core.poll(150);
    core.poll(11_000);
    assert_eq!(core.list_sockets(0).0.len(), 0);
}

#[test]
fn virtual_l2_switch_tcp_and_udp_echo() {
    let mut srv = NetCore::new(600);
    let mut cli = NetCore::new(700);

    srv.attach_eth0([0x52, 0x54, 0x00, 0xaa, 0xbb, 0x01], 1500, true, 0);
    cli.attach_eth0([0x52, 0x54, 0x00, 0xaa, 0xbb, 0x02], 1500, true, 0);
    srv.set_ip_static(
        "eth0",
        IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 2)),
        24,
        IpAddrRepr::unspecified(),
    )
    .unwrap();
    cli.set_ip_static(
        "eth0",
        IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 15)),
        24,
        IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 2)),
    )
    .unwrap();

    let pump = |srv: &mut NetCore, cli: &mut NetCore, now: &mut i64| {
        for _ in 0..16 {
            srv.poll(*now);
            cli.poll(*now);
            while let Some(f) = srv.pop_eth_tx() {
                cli.push_eth_rx(f);
            }
            while let Some(f) = cli.pop_eth_tx() {
                srv.push_eth_rx(f);
            }
            *now += 5;
        }
    };

    let mut now = 10i64;

    // 1. TCP across virtual L2 switch
    let lid = srv
        .open_tcp_listener(FAMILY_IPV4, Box::new(NoopReadiness))
        .unwrap();
    srv.tcp_listener_bind(
        lid,
        SocketAddrRepr::from_ipv4(Ipv4Address::UNSPECIFIED, 8080),
    )
    .unwrap();
    srv.tcp_listener_listen(lid, 4).unwrap();

    let cid = cli
        .open_tcp_stream(FAMILY_IPV4, Box::new(NoopReadiness))
        .unwrap();
    let (ctx, mut crx) = oneshot::channel();
    cli.tcp_connect(
        cid,
        SocketAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 2), 8080),
        0,
        now,
        ctx,
    );
    pump(&mut srv, &mut cli, &mut now);
    crx.try_recv().unwrap().expect("TCP connect over L2 switch");

    let (atx, arx) = oneshot::channel();
    srv.tcp_listener_accept(lid, FLAG_NONBLOCK, Box::new(NoopReadiness), atx);
    let sid = arx.blocking_recv().unwrap().unwrap().stream_id;

    let (wtx, wrx) = oneshot::channel();
    cli.tcp_write(cid, b"GET / HTTP/1.0\r\n\r\n".to_vec(), 0, now, wtx);
    wrx.blocking_recv().unwrap().unwrap();
    pump(&mut srv, &mut cli, &mut now);

    let (rtx, rrx) = oneshot::channel();
    srv.tcp_read(sid, 128, FLAG_NONBLOCK, now, rtx);
    assert_eq!(rrx.blocking_recv().unwrap().unwrap().data, b"GET / HTTP/1.0\r\n\r\n");

    // 2. UDP across virtual L2 switch
    let usrv = srv
        .open_udp_socket(FAMILY_IPV4, Box::new(NoopReadiness))
        .unwrap();
    srv.udp_bind(
        usrv,
        SocketAddrRepr::from_ipv4(Ipv4Address::UNSPECIFIED, 5353),
    )
    .unwrap();
    let ucli = cli
        .open_udp_socket(FAMILY_IPV4, Box::new(NoopReadiness))
        .unwrap();
    cli.udp_send_to(
        ucli,
        SocketAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 2), 5353),
        b"ping-udp",
    )
    .unwrap();
    pump(&mut srv, &mut cli, &mut now);

    let (urtx, urrx) = oneshot::channel();
    srv.udp_recv_from(usrv, 64, FLAG_NONBLOCK, now, urtx);
    let recvd = urrx.blocking_recv().unwrap().unwrap();
    assert_eq!(recvd.data, b"ping-udp");
    assert_eq!(
        recvd.peer_addr.ip,
        IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 15))
    );
}

#[test]
fn loopback_ipv6_ping_tcp_and_udp() {
    let mut core = NetCore::new(800);

    // ICMPv6 loopback ping
    let (tx, rx) = oneshot::channel();
    core.start_ping(
        IpAddrRepr::from_ipv6(Ipv6Address::LOCALHOST),
        1,
        1000,
        24,
        0,
        tx,
    );
    let pong = rx.blocking_recv().unwrap().unwrap();
    assert_eq!(pong.responder, IpAddrRepr::from_ipv6(Ipv6Address::LOCALHOST));
    assert_eq!(pong.reply_bytes, 32);

    // TCP over [::1]
    let lid = core
        .open_tcp_listener(FAMILY_IPV6, Box::new(NoopReadiness))
        .unwrap();
    let bound = core
        .tcp_listener_bind(lid, SocketAddrRepr::from_ipv6(Ipv6Address::LOCALHOST, 0))
        .unwrap();
    core.tcp_listener_listen(lid, 4).unwrap();

    let cid = core
        .open_tcp_stream(FAMILY_IPV6, Box::new(NoopReadiness))
        .unwrap();
    let (ctx, mut crx) = oneshot::channel();
    core.tcp_connect(cid, bound, 0, 10, ctx);
    for t in (15..80).step_by(5) {
        core.poll(t);
    }
    crx.try_recv().unwrap().expect("IPv6 loopback TCP connect");

    let (atx, arx) = oneshot::channel();
    core.tcp_listener_accept(lid, FLAG_NONBLOCK, Box::new(NoopReadiness), atx);
    let sid = arx.blocking_recv().unwrap().unwrap().stream_id;

    let (wtx, wrx) = oneshot::channel();
    core.tcp_write(cid, b"hello-v6".to_vec(), 0, 85, wtx);
    assert_eq!(wrx.blocking_recv().unwrap().unwrap().count, 8);
    core.poll(90);

    let (rtx, rrx) = oneshot::channel();
    core.tcp_read(sid, 64, FLAG_NONBLOCK, 95, rtx);
    assert_eq!(rrx.blocking_recv().unwrap().unwrap().data, b"hello-v6");

    // UDP over [::1]
    let u1 = core
        .open_udp_socket(FAMILY_IPV6, Box::new(NoopReadiness))
        .unwrap();
    let ubound = core
        .udp_bind(u1, SocketAddrRepr::from_ipv6(Ipv6Address::LOCALHOST, 0))
        .unwrap();
    let u2 = core
        .open_udp_socket(FAMILY_IPV6, Box::new(NoopReadiness))
        .unwrap();
    core.udp_send_to(u2, ubound, b"udp-v6").unwrap();
    core.poll(100);

    let (utx, urx) = oneshot::channel();
    core.udp_recv_from(u1, 64, FLAG_NONBLOCK, 105, utx);
    let recvd = urx.blocking_recv().unwrap().unwrap();
    assert_eq!(recvd.data, b"udp-v6");
    assert_eq!(recvd.peer_addr.ip, IpAddrRepr::from_ipv6(Ipv6Address::LOCALHOST));
}

#[test]
fn virtual_l2_switch_ipv6_ndp_icmpv6_tcp_udp() {
    let mut srv = NetCore::new(900);
    let mut cli = NetCore::new(901);

    srv.attach_eth0([0x52, 0x54, 0x00, 0x11, 0x22, 0x01], 1500, true, 0);
    cli.attach_eth0([0x52, 0x54, 0x00, 0x11, 0x22, 0x02], 1500, true, 0);

    let srv_v6 = Ipv6Address::new(0xfd00, 0, 0, 0, 0, 0, 0, 1);
    let cli_v6 = Ipv6Address::new(0xfd00, 0, 0, 0, 0, 0, 0, 2);
    srv.set_ip_static(
        "eth0",
        IpAddrRepr::from_ipv6(srv_v6),
        64,
        IpAddrRepr::unspecified(),
    )
    .unwrap();
    cli.set_ip_static(
        "eth0",
        IpAddrRepr::from_ipv6(cli_v6),
        64,
        IpAddrRepr::from_ipv6(srv_v6),
    )
    .unwrap();

    let pump = |srv: &mut NetCore, cli: &mut NetCore, now: &mut i64| {
        for _ in 0..20 {
            srv.poll(*now);
            cli.poll(*now);
            while let Some(f) = srv.pop_eth_tx() {
                cli.push_eth_rx(f);
            }
            while let Some(f) = cli.pop_eth_tx() {
                srv.push_eth_rx(f);
            }
            *now += 5;
        }
    };

    let mut now = 10i64;

    // 1. ICMPv6 ping over virtual L2 switch (exercises NDP Neighbor Solicitation/Advertisement)
    let (ptx, mut prx) = oneshot::channel();
    cli.start_ping(IpAddrRepr::from_ipv6(srv_v6), 9, 2000, 16, now, ptx);
    pump(&mut srv, &mut cli, &mut now);
    let pong = prx.try_recv().unwrap().expect("ICMPv6 ping over L2 switch");
    assert_eq!(pong.responder, IpAddrRepr::from_ipv6(srv_v6));
    assert_eq!(pong.reply_bytes, 24);

    // 2. IPv6 TCP over virtual L2 switch
    let lid = srv
        .open_tcp_listener(FAMILY_IPV6, Box::new(NoopReadiness))
        .unwrap();
    srv.tcp_listener_bind(lid, SocketAddrRepr::from_ipv6(Ipv6Address::UNSPECIFIED, 9090))
        .unwrap();
    srv.tcp_listener_listen(lid, 4).unwrap();

    let cid = cli
        .open_tcp_stream(FAMILY_IPV6, Box::new(NoopReadiness))
        .unwrap();
    let (ctx, mut crx) = oneshot::channel();
    cli.tcp_connect(cid, SocketAddrRepr::from_ipv6(srv_v6, 9090), 0, now, ctx);
    pump(&mut srv, &mut cli, &mut now);
    crx.try_recv().unwrap().expect("IPv6 TCP connect over L2 switch");

    let (atx, arx) = oneshot::channel();
    srv.tcp_listener_accept(lid, FLAG_NONBLOCK, Box::new(NoopReadiness), atx);
    let sid = arx.blocking_recv().unwrap().unwrap().stream_id;

    let (wtx, wrx) = oneshot::channel();
    cli.tcp_write(cid, b"ipv6-tcp-ok".to_vec(), 0, now, wtx);
    wrx.blocking_recv().unwrap().unwrap();
    pump(&mut srv, &mut cli, &mut now);

    let (rtx, rrx) = oneshot::channel();
    srv.tcp_read(sid, 64, FLAG_NONBLOCK, now, rtx);
    assert_eq!(rrx.blocking_recv().unwrap().unwrap().data, b"ipv6-tcp-ok");

    // 3. IPv6 UDP over virtual L2 switch
    let usrv = srv
        .open_udp_socket(FAMILY_IPV6, Box::new(NoopReadiness))
        .unwrap();
    srv.udp_bind(usrv, SocketAddrRepr::from_ipv6(Ipv6Address::UNSPECIFIED, 5354))
        .unwrap();
    let ucli = cli
        .open_udp_socket(FAMILY_IPV6, Box::new(NoopReadiness))
        .unwrap();
    cli.udp_send_to(ucli, SocketAddrRepr::from_ipv6(srv_v6, 5354), b"ipv6-udp-ok")
        .unwrap();
    pump(&mut srv, &mut cli, &mut now);

    let (urtx, urrx) = oneshot::channel();
    srv.udp_recv_from(usrv, 64, FLAG_NONBLOCK, now, urtx);
    let recvd = urrx.blocking_recv().unwrap().unwrap();
    assert_eq!(recvd.data, b"ipv6-udp-ok");
    assert_eq!(recvd.peer_addr.ip, IpAddrRepr::from_ipv6(cli_v6));
}

#[test]
fn udp_wildcard_receives_both_loopback_and_eth0_and_cross_stack_send() {
    let mut node_a = NetCore::new(1001);
    let mut node_b = NetCore::new(1002);

    node_a.attach_eth0([0x52, 0x54, 0x00, 0xaa, 0xbb, 0x01], 1500, true, 0);
    node_b.attach_eth0([0x52, 0x54, 0x00, 0xaa, 0xbb, 0x02], 1500, true, 0);

    let ip_a = Ipv4Address::new(10, 0, 2, 10);
    let ip_b = Ipv4Address::new(10, 0, 2, 20);
    node_a
        .set_ip_static("eth0", IpAddrRepr::from_ipv4(ip_a), 24, IpAddrRepr::unspecified())
        .unwrap();
    node_b
        .set_ip_static("eth0", IpAddrRepr::from_ipv4(ip_b), 24, IpAddrRepr::unspecified())
        .unwrap();

    // Wildcard bind on node_a (eth0 is already attached) must receive both lo and eth0 packets.
    let srv_a = node_a
        .open_udp_socket(FAMILY_IPV4, Box::new(NoopReadiness))
        .unwrap();
    node_a
        .udp_bind(srv_a, SocketAddrRepr::from_ipv4(Ipv4Address::UNSPECIFIED, 7000))
        .unwrap();

    // Also bind a receiver on node_b to verify cross-stack send from an unbound socket.
    let srv_b = node_b
        .open_udp_socket(FAMILY_IPV4, Box::new(NoopReadiness))
        .unwrap();
    node_b
        .udp_bind(srv_b, SocketAddrRepr::from_ipv4(Ipv4Address::UNSPECIFIED, 7001))
        .unwrap();

    // Unbound sender on node_a sends first to 127.0.0.1:7000, then to 10.0.2.20:7001.
    let sender = node_a
        .open_udp_socket(FAMILY_IPV4, Box::new(NoopReadiness))
        .unwrap();
    node_a
        .udp_send_to(
            sender,
            SocketAddrRepr::from_ipv4(Ipv4Address::new(127, 0, 0, 1), 7000),
            b"via-lo",
        )
        .unwrap();
    node_a
        .udp_send_to(sender, SocketAddrRepr::from_ipv4(ip_b, 7001), b"via-eth0")
        .unwrap();

    let mut now = 10i64;
    for _ in 0..16 {
        node_a.poll(now);
        node_b.poll(now);
        while let Some(f) = node_a.pop_eth_tx() {
            node_b.push_eth_rx(f);
        }
        while let Some(f) = node_b.pop_eth_tx() {
            node_a.push_eth_rx(f);
        }
        now += 5;
    }

    let (tx1, rx1) = oneshot::channel();
    node_a.udp_recv_from(srv_a, 64, FLAG_NONBLOCK, now, tx1);
    let r1 = rx1.blocking_recv().unwrap().expect("wildcard UDP should receive loopback");
    assert_eq!(r1.data, b"via-lo");

    let (tx2, rx2) = oneshot::channel();
    node_b.udp_recv_from(srv_b, 64, FLAG_NONBLOCK, now, tx2);
    let r2 = rx2.blocking_recv().unwrap().expect("cross-stack UDP send should reach eth0 peer");
    assert_eq!(r2.data, b"via-eth0");
}

#[test]
fn tcp_concurrent_pending_reads_and_family_mismatch() {
    let mut core = NetCore::new(1003);

    // 1. AF_INET stream must reject IPv6 connect with EAFNOSUPPORT.
    let v4_stream = core
        .open_tcp_stream(FAMILY_IPV4, Box::new(NoopReadiness))
        .unwrap();
    let (ftx, frx) = oneshot::channel();
    core.tcp_connect(
        v4_stream,
        SocketAddrRepr::from_ipv6(Ipv6Address::LOCALHOST, 8080),
        0,
        10,
        ftx,
    );
    assert_eq!(frx.blocking_recv().unwrap().unwrap_err(), netd::types::EAFNOSUPPORT);

    // 1b. STREAM_OPT_SNDTIMEO_MS overrides default connect timeout.
    let mut eth_core = NetCore::new(1004);
    eth_core.attach_eth0([0x52, 0x54, 0x00, 0x11, 0x22, 0x33], 1500, true, 0);
    eth_core
        .set_ip_static(
            "eth0",
            IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 15)),
            24,
            IpAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 2)),
        )
        .unwrap();
    let tstream = eth_core
        .open_tcp_stream(FAMILY_IPV4, Box::new(NoopReadiness))
        .unwrap();
    eth_core
        .tcp_set_option(tstream, netd::types::STREAM_OPT_SNDTIMEO_MS, 250)
        .unwrap();
    let (ttx, mut trx) = oneshot::channel();
    eth_core.tcp_connect(
        tstream,
        SocketAddrRepr::from_ipv4(Ipv4Address::new(10, 0, 2, 99), 80),
        0,
        100,
        ttx,
    );
    eth_core.poll(200);
    assert!(trx.try_recv().is_err());
    eth_core.poll(400);
    assert_eq!(trx.try_recv().unwrap().unwrap_err(), netd::types::ETIMEDOUT);

    // 2. Two concurrent blocking tcp_read calls must queue in FIFO order without EIO overwrite.
    let lid = core
        .open_tcp_listener(FAMILY_IPV4, Box::new(NoopReadiness))
        .unwrap();
    let bound = core
        .tcp_listener_bind(lid, SocketAddrRepr::from_ipv4(Ipv4Address::new(127, 0, 0, 1), 0))
        .unwrap();
    core.tcp_listener_listen(lid, 4).unwrap();

    let cid = core
        .open_tcp_stream(FAMILY_IPV4, Box::new(NoopReadiness))
        .unwrap();
    let (ctx, mut crx) = oneshot::channel();
    core.tcp_connect(cid, bound, 0, 20, ctx);
    core.poll(25);
    crx.try_recv().unwrap().unwrap();

    let (atx, arx) = oneshot::channel();
    core.tcp_listener_accept(lid, FLAG_NONBLOCK, Box::new(NoopReadiness), atx);
    let sid = arx.blocking_recv().unwrap().unwrap().stream_id;

    let (rtx1, mut rrx1) = oneshot::channel();
    let (rtx2, mut rrx2) = oneshot::channel();
    core.tcp_read(sid, 4, 0, 30, rtx1);
    core.tcp_read(sid, 4, 0, 30, rtx2);

    let (wtx, wrx) = oneshot::channel();
    core.tcp_write(cid, b"abcdefgh".to_vec(), 0, 35, wtx);
    wrx.blocking_recv().unwrap().unwrap();
    core.poll(40);

    let d1 = rrx1.try_recv().unwrap().expect("first queued read");
    let d2 = rrx2.try_recv().unwrap().expect("second queued read");
    assert_eq!(d1.data, b"abcd");
    assert_eq!(d2.data, b"efgh");
}

#[test]
fn dns_cache_expired_reinsert_does_not_evict_fresh_entry() {
    use netd::hosts::{DNS_CACHE_MAX_ENTRIES, DnsCache};

    let mut cache = DnsCache::default();
    let ip = IpAddrRepr::from_ipv4(Ipv4Address::new(1, 1, 1, 1));

    // Insert hot.test, let it expire, then reinsert it with a fresh TTL.
    cache.insert("hot.test", FAMILY_IPV4, vec![ip], 5, 0);
    assert!(cache.lookup("hot.test", FAMILY_IPV4, 6_000).is_none());
    cache.insert("hot.test", FAMILY_IPV4, vec![ip], 60, 6_000);

    // Fill the cache up to capacity with distinct entries; the stale generation of
    // hot.test in the FIFO queue must not evict the freshly reinserted entry.
    for i in 0..(DNS_CACHE_MAX_ENTRIES - 1) {
        cache.insert(&format!("host{i}.test"), FAMILY_IPV4, vec![ip], 60, 6_000);
    }
    assert!(
        cache.lookup("hot.test", FAMILY_IPV4, 6_500).is_some(),
        "freshly reinserted entry must not be evicted by stale queue entry"
    );
}
