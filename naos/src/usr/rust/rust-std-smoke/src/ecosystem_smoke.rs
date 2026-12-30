use crate::native_smoke;
use std::env;
use std::fs::{self, File, FileTimes, OpenOptions, TryLockError};
use std::io::{ErrorKind, IoSlice, IoSliceMut, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, TcpListener};
use std::os::naos::fs::{FileExt, OpenOptionsExt, symlink as naos_symlink};
use std::os::naos::io::{AsFd, AsRawFd, raw_handle_of_fd};
use std::os::naos::net::{SocketAddr as UnixSocketAddr, UnixListener, UnixStream};
use std::os::naos::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

fn marker(message: &'static [u8]) {
    native_smoke::log(message);
}

pub fn run_all() {
    run_phase1_env_and_paths();
    run_phase1_thread();
    run_phase1_time();
    run_phase1_fs();
    run_phase2_os_naos_fs_and_io();
    run_phase2_uds();
    run_phase2_process_and_net();
    run_phase3_unwind_and_backtrace();
    marker(b"rust-smoke-suite: ecosystem prd all passed\0");
}

fn run_phase1_env_and_paths() {
    assert_eq!(env::consts::OS, "naos");
    assert_eq!(env::consts::FAMILY, "");
    assert_eq!(env::consts::DLL_PREFIX, "lib");
    assert_eq!(env::consts::DLL_SUFFIX, ".so");
    assert_eq!(env::consts::DLL_EXTENSION, "so");
    assert_eq!(env::consts::EXE_SUFFIX, "");
    assert_eq!(env::consts::EXE_EXTENSION, "");
    marker(b"rust-smoke-suite: p0 env::consts ok\0");

    let saved_home = env::var_os("HOME");
    unsafe { env::set_var("HOME", "/root") };
    assert_eq!(env::home_dir(), Some(std::path::PathBuf::from("/root")));
    unsafe { env::remove_var("HOME") };
    assert_eq!(env::home_dir(), None);
    if let Some(prev) = saved_home {
        unsafe { env::set_var("HOME", prev) };
    }
    marker(b"rust-smoke-suite: p0 home_dir ok\0");

    let exe = env::current_exe().expect("env::current_exe");
    assert!(exe.is_absolute(), "current_exe must be absolute: {exe:?}");
    assert!(
        exe.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.contains("rust-smoke-suite")),
        "unexpected current_exe: {exe:?}"
    );
    marker(b"rust-smoke-suite: p0 current_exe ok\0");

    let host = std::net::hostname().expect("std::net::hostname");
    assert!(!host.is_empty(), "hostname must be non-empty");
    marker(b"rust-smoke-suite: p0 hostname ok\0");
}

fn run_phase1_thread() {
    let cpus = thread::available_parallelism().expect("available_parallelism");
    assert!(cpus.get() >= 1, "expected at least 1 CPU, got {}", cpus.get());
    marker(b"rust-smoke-suite: p0 available_parallelism ok\0");

    let handle = thread::Builder::new()
        .name("naos-eco-256k".to_owned())
        .stack_size(256 * 1024)
        .spawn(|| {
            // Exercise >64 KiB of stack frame on the custom 256 KiB stack.
            let mut large = [0u8; 96 * 1024];
            large[0] = 0x5a;
            large[large.len() - 1] = 0xa5;
            core::hint::black_box(&large);
            assert_eq!(large[0], 0x5a);
            assert_eq!(large[large.len() - 1], 0xa5);
            42usize
        })
        .expect("spawn with custom 256 KiB stack");
    assert_eq!(handle.join().expect("join custom stack thread"), 42);
    marker(b"rust-smoke-suite: p0 custom stack_size & set_name ok\0");
}

fn run_phase1_time() {
    let one_day = Duration::from_secs(86_400);
    let pre_epoch = UNIX_EPOCH
        .checked_sub(one_day)
        .expect("UNIX_EPOCH - 1 day must succeed");
    assert_eq!(UNIX_EPOCH.duration_since(pre_epoch).unwrap(), one_day);
    assert_eq!(
        pre_epoch.duration_since(UNIX_EPOCH).unwrap_err().duration(),
        one_day
    );
    assert_eq!(pre_epoch.checked_add(one_day).unwrap(), UNIX_EPOCH);

    // Round-trip a 1969 timestamp through File::set_times + metadata().modified().
    let path = Path::new("/tmp/naos-eco-pre-epoch.txt");
    let _ = fs::remove_file(path);
    let file = File::create(path).expect("create pre-epoch test file");
    let target = UNIX_EPOCH - Duration::new(86_400, 123_456_000);
    let times = FileTimes::new().set_modified(target).set_accessed(target);
    file.set_times(times).expect("set_times pre-epoch");
    drop(file);
    let meta = fs::metadata(path).expect("metadata pre-epoch");
    let modified = meta.modified().expect("modified pre-epoch");
    let delta = match modified.duration_since(target) {
        Ok(d) => d,
        Err(e) => e.duration(),
    };
    assert!(
        delta < Duration::from_secs(2),
        "pre-epoch mtime mismatch: got {modified:?}, expected {target:?}"
    );
    let _ = fs::remove_file(path);
    marker(b"rust-smoke-suite: p0 negative SystemTime ok\0");
}

fn run_phase1_fs() {
    let base = Path::new("/tmp/naos-eco-fs");
    let _ = fs::remove_dir_all(base);
    fs::create_dir_all(base.join("sub/dir")).expect("create_dir_all");
    let real_file = base.join("sub/dir/target.txt");
    fs::write(&real_file, b"canonical-ok").expect("write target");

    // 1. fs::canonicalize: relative, ., .., //, symlinks, ELOOP, ENOENT
    let dotted = base.join("sub//./dir/../dir/./target.txt");
    assert_eq!(fs::canonicalize(&dotted).expect("canonicalize dotted"), real_file);

    let prev_cwd = env::current_dir().expect("current_dir");
    env::set_current_dir(base.join("sub")).expect("chdir sub");
    assert_eq!(
        fs::canonicalize("dir/./target.txt").expect("canonicalize relative"),
        real_file
    );
    env::set_current_dir(prev_cwd).expect("restore cwd");

    let link_rel = base.join("link_rel");
    let link_abs = base.join("link_abs");
    naos_symlink("sub/dir/target.txt", &link_rel).expect("symlink rel");
    naos_symlink(&link_rel, &link_abs).expect("symlink chained");
    assert_eq!(fs::canonicalize(&link_abs).expect("canonicalize chained"), real_file);

    let loop_a = base.join("loop_a");
    let loop_b = base.join("loop_b");
    naos_symlink(&loop_b, &loop_a).expect("symlink loop_a");
    naos_symlink(&loop_a, &loop_b).expect("symlink loop_b");
    let loop_err = fs::canonicalize(&loop_a).expect_err("canonicalize loop must fail");
    assert_eq!(
        loop_err.raw_os_error(),
        Some(-40),
        "expected ELOOP (-40), got {loop_err:?}"
    );
    assert_eq!(
        fs::canonicalize(base.join("does-not-exist"))
            .expect_err("missing must fail")
            .kind(),
        ErrorKind::NotFound
    );
    marker(b"rust-smoke-suite: p0 fs::canonicalize ok\0");

    // 2. File::lock / try_lock / unlock across two independent handles
    let lock_path = base.join("lock.dat");
    let f1 = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&lock_path)
        .expect("open lock f1");
    let f2 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("open lock f2");
    f1.lock().expect("f1.lock()");
    match f2.try_lock() {
        Err(TryLockError::WouldBlock) => {}
        other => panic!("expected TryLockError::WouldBlock on f2, got {other:?}"),
    }
    f1.unlock().expect("f1.unlock()");
    f2.try_lock().expect("f2.try_lock() after f1.unlock()");
    f2.unlock().expect("f2.unlock()");
    drop(f2);
    drop(f1);
    marker(b"rust-smoke-suite: p0 File::flock ok\0");

    // 3. read_vectored / write_vectored
    let vec_path = base.join("vectored.dat");
    let mut vf = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&vec_path)
        .expect("open vectored");
    assert!(vf.is_read_vectored());
    assert!(vf.is_write_vectored());
    let w = vf
        .write_vectored(&[IoSlice::new(b"hello "), IoSlice::new(b"vectored "), IoSlice::new(b"naos")])
        .expect("write_vectored");
    assert_eq!(w, 19);
    vf.seek(SeekFrom::Start(0)).expect("seek 0");
    let mut b1 = [0u8; 6];
    let mut b2 = [0u8; 9];
    let mut b3 = [0u8; 4];
    let r = vf
        .read_vectored(&mut [
            IoSliceMut::new(&mut b1),
            IoSliceMut::new(&mut b2),
            IoSliceMut::new(&mut b3),
        ])
        .expect("read_vectored");
    assert_eq!(r, 19);
    assert_eq!(&b1, b"hello ");
    assert_eq!(&b2, b"vectored ");
    assert_eq!(&b3, b"naos");
    drop(vf);
    let _ = fs::remove_dir_all(base);
    marker(b"rust-smoke-suite: p0 readv/writev ok\0");
}

fn run_phase2_os_naos_fs_and_io() {
    let path = Path::new("/tmp/naos-eco-fileext.dat");
    let _ = fs::remove_file(path);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o640)
        .open(path)
        .expect("open with OpenOptionsExt::mode");
    file.write_all(b"0123456789").expect("write_all");
    file.seek(SeekFrom::Start(2)).expect("seek 2");

    // write_at / read_at must NOT move the file cursor.
    assert_eq!(file.write_at(b"ABCD", 4).expect("write_at"), 4);
    assert_eq!(file.stream_position().expect("pos after write_at"), 2);
    let mut buf = [0u8; 6];
    assert_eq!(file.read_at(&mut buf, 3).expect("read_at"), 6);
    assert_eq!(&buf, b"3ABCD8");
    assert_eq!(file.stream_position().expect("pos after read_at"), 2);

    // AsRawFd / AsFd / raw_handle_of_fd
    let fd = file.as_raw_fd();
    assert!(fd >= 0);
    let handle = raw_handle_of_fd(fd).expect("raw_handle_of_fd");
    assert_ne!(handle, 0);
    let owned = file.as_fd().try_clone_to_owned().expect("try_clone_to_owned");
    assert!(owned.as_raw_fd() >= 0);
    drop(owned);
    drop(file);
    let _ = fs::remove_file(path);
    marker(b"rust-smoke-suite: p1 os::naos::{fs,io} ok\0");
}

fn run_phase2_uds() {
    // 1. Pathname UDS loopback
    let sock_path = Path::new("/tmp/naos-eco-uds.sock");
    let listener = UnixListener::bind(sock_path).expect("UnixListener::bind path");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("uds accept path");
        let mut buf = [0u8; 16];
        let n = stream.read(&mut buf).expect("uds server read");
        assert_eq!(&buf[..n], b"ping-path");
        stream.write_all(b"pong-path").expect("uds server write");
    });
    let mut client = UnixStream::connect(sock_path).expect("UnixStream::connect path");
    client.write_all(b"ping-path").expect("uds client write");
    let mut reply = [0u8; 16];
    let n = client.read(&mut reply).expect("uds client read");
    assert_eq!(&reply[..n], b"pong-path");
    client.shutdown(Shutdown::Both).expect("uds shutdown");
    server.join().expect("uds path server join");

    // 2. Abstract namespace UDS loopback
    let abs_addr = UnixSocketAddr::from_abstract_name(b"naos-eco-abstract").expect("abstract addr");
    let listener = UnixListener::bind_addr(&abs_addr).expect("UnixListener::bind abstract");
    let abs_addr_client = abs_addr.clone();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("uds accept abstract");
        let mut buf = [0u8; 16];
        let n = stream.read(&mut buf).expect("uds abs server read");
        assert_eq!(&buf[..n], b"ping-abs");
        stream.write_all(b"pong-abs").expect("uds abs server write");
    });
    let mut client = UnixStream::connect_addr(&abs_addr_client).expect("UnixStream::connect abstract");
    client.write_all(b"ping-abs").expect("uds abs client write");
    let mut reply = [0u8; 16];
    let n = client.read(&mut reply).expect("uds abs client read");
    assert_eq!(&reply[..n], b"pong-abs");
    server.join().expect("uds abs server join");
    marker(b"rust-smoke-suite: p1 os::naos::net UDS ok\0");
}

fn run_phase2_process_and_net() {
    assert_eq!(ExitStatus::from_raw(9).signal(), Some(9));
    assert_eq!(ExitStatus::from_raw(15).signal(), Some(15));
    assert_eq!(ExitStatus::from_raw(0).signal(), None);

    let exe = env::current_exe().expect("current_exe for arg0 test");
    let out = Command::new(&exe)
        .arg0("naos-custom-arg0")
        .arg("--print-arg0")
        .output()
        .expect("CommandExt::arg0 output");
    assert!(out.status.success(), "arg0 child failed: {:?}", out.status);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("naos-custom-arg0"),
        "unexpected arg0 stdout: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );

    if Path::new("/bin/sh").exists() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 10")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        child.kill().expect("kill child");
        let status = child.wait().expect("wait killed child");
        assert_eq!(status.signal(), Some(9), "expected SIGKILL (9), got {status:?}");
    }

    if let Ok(listener) = TcpListener::bind("127.0.0.1:0") {
        assert_eq!(
            listener.set_ttl(64).expect_err("set_ttl must be Unsupported").kind(),
            ErrorKind::Unsupported
        );
    }
    marker(b"rust-smoke-suite: p1 os::naos::process & net options ok\0");
}

#[inline(never)]
fn backtrace_probe_frame() -> std::backtrace::Backtrace {
    std::backtrace::Backtrace::force_capture()
}

fn run_phase3_unwind_and_backtrace() {
    #[cfg(panic = "unwind")]
    {
        let res = std::panic::catch_unwind(|| {
            panic!("naos-catch-unwind-main");
        });
        assert!(res.is_err(), "catch_unwind must catch main-thread panic");

        let worker = thread::spawn(|| {
            let inner = std::panic::catch_unwind(|| {
                panic!("naos-catch-unwind-worker");
            });
            assert!(inner.is_err(), "catch_unwind must catch worker-thread panic");
            99u32
        });
        assert_eq!(worker.join().expect("worker join"), 99);
        marker(b"rust-smoke-suite: p1 catch_unwind ok\0");
    }

    let bt = backtrace_probe_frame();
    let rendered = format!("{bt}");
    assert!(
        bt.status() == std::backtrace::BacktraceStatus::Captured && !rendered.is_empty(),
        "expected captured backtrace, got status={:?} text={rendered:?}",
        bt.status()
    );
    marker(b"rust-smoke-suite: p1 backtrace ok\0");
}
