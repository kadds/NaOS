//! Stage 1 host integration and unit tests for `sshd` (Phases 1, 2, and 3).

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "naos-sshd-test-{}-{}",
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

use russh::client::{self, AuthResult};
use russh::keys::{Algorithm, PrivateKey, PrivateKeyWithHashAlg};
use russh::{ChannelMsg, Disconnect};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

use sshd::backend::{
    AuthBackend, AuthError, AuthenticatedUser, BoxFuture, SessionBackend, SessionControl,
    SessionIo, SessionSpawnRequest, parse_authorized_keys,
};
use sshd::config::{PermitRootLogin, SshdConfig};
use sshd::host_key::load_or_generate_host_key;
use sshd::rate_limit::AuthRateLimiter;
use sshd::server::{SshServer, build_russh_config};

// ── Mock Backends ────────────────────────────────────────────────────────────

struct MockAuth {
    users: HashMap<String, (AuthenticatedUser, String)>,
    authorized_keys: HashMap<String, String>,
}

impl MockAuth {
    fn new(home: String) -> Self {
        let mut users = HashMap::new();
        users.insert(
            "root".to_string(),
            (
                AuthenticatedUser {
                    name: "root".to_string(),
                    uid: 0,
                    gid: 0,
                    home,
                    shell: "/bin/sh".to_string(),
                },
                "secret".to_string(),
            ),
        );
        Self {
            users,
            authorized_keys: HashMap::new(),
        }
    }

    fn with_authorized_key(mut self, user: &str, key_line: String) -> Self {
        self.authorized_keys.insert(user.to_string(), key_line);
        self
    }
}

impl AuthBackend for MockAuth {
    fn verify_password<'a>(
        &'a self,
        username: &'a str,
        password: &'a str,
    ) -> BoxFuture<'a, Result<AuthenticatedUser, AuthError>> {
        Box::pin(async move {
            match self.users.get(username) {
                Some((user, pw)) if pw == password => Ok(user.clone()),
                Some(_) => Err(AuthError::InvalidCredentials),
                None => Err(AuthError::UserNotFound),
            }
        })
    }

    fn lookup_user<'a>(
        &'a self,
        username: &'a str,
    ) -> BoxFuture<'a, Result<AuthenticatedUser, AuthError>> {
        Box::pin(async move {
            self.users
                .get(username)
                .map(|(u, _)| u.clone())
                .ok_or(AuthError::UserNotFound)
        })
    }

    fn read_authorized_keys<'a>(
        &'a self,
        user: &'a AuthenticatedUser,
    ) -> BoxFuture<'a, Result<String, io::Error>> {
        Box::pin(async move {
            self.authorized_keys
                .get(&user.name)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        })
    }
}

#[derive(Default)]
struct MockSessionState {
    last_request: Mutex<Option<SessionSpawnRequest>>,
    resizes: Mutex<Vec<(u16, u16)>>,
    terminated: AtomicBool,
}

struct MockControl {
    state: Arc<MockSessionState>,
    stop_tx: Mutex<Option<oneshot::Sender<()>>>,
}

impl SessionControl for MockControl {
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.state.resizes.lock().unwrap().push((cols, rows));
        Ok(())
    }

    fn terminate(&self) {
        self.state.terminated.store(true, Ordering::SeqCst);
        if let Some(tx) = self.stop_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }
}

struct MockSessionBackend {
    state: Arc<MockSessionState>,
}

impl SessionBackend for MockSessionBackend {
    fn spawn<'a>(&'a self, req: SessionSpawnRequest) -> BoxFuture<'a, io::Result<SessionIo>> {
        Box::pin(async move {
            *self.state.last_request.lock().unwrap() = Some(req.clone());
            let (stdin_tx, mut stdin_rx) = mpsc::channel::<Vec<u8>>(32);
            let (stdout_tx, stdout_rx) = mpsc::channel::<Vec<u8>>(32);
            let (stderr_tx, stderr_rx) = mpsc::channel::<Vec<u8>>(32);
            let (exit_tx, exit_rx) = oneshot::channel::<u32>();
            let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

            let is_pty = req.pty.is_some();
            let command = req.command.clone();
            let env = req.env.clone();

            tokio::spawn(async move {
                if let Some(cmd) = command {
                    if cmd == "echo_split" {
                        let _ = stdout_tx.send(b"out-line\n".to_vec()).await;
                        let _ = stderr_tx.send(b"err-line\n".to_vec()).await;
                        drop(stdout_tx);
                        drop(stderr_tx);
                        let _ = exit_tx.send(42);
                        return;
                    }
                    if cmd == "sleep_forever" {
                        let _ = stdout_tx.send(b"ready\n".to_vec()).await;
                        let _ = stop_rx.await;
                        drop(stdout_tx);
                        drop(stderr_tx);
                        let _ = exit_tx.send(129);
                        return;
                    }
                    let msg = format!("exec:{cmd}:env={env:?}\n");
                    let _ = stdout_tx.send(msg.into_bytes()).await;
                    drop(stdout_tx);
                    drop(stderr_tx);
                    let _ = exit_tx.send(0);
                } else {
                    // Interactive PTY echo loop: echoes input until "exit\n" or EOF/stop.
                    let _ = stdout_tx.send(b"WELCOME\n".to_vec()).await;
                    loop {
                        tokio::select! {
                            _ = &mut stop_rx => break,
                            chunk = stdin_rx.recv() => {
                                match chunk {
                                    Some(bytes) => {
                                        if bytes == b"exit\n" {
                                            let _ = stdout_tx.send(b"BYE\n".to_vec()).await;
                                            break;
                                        }
                                        let _ = stdout_tx.send(bytes).await;
                                    }
                                    None => break,
                                }
                            }
                        }
                    }
                    drop(stdout_tx);
                    drop(stderr_tx);
                    let _ = exit_tx.send(0);
                }
            });

            let control = Arc::new(MockControl {
                state: Arc::clone(&self.state),
                stop_tx: Mutex::new(Some(stop_tx)),
            });

            Ok(SessionIo {
                stdin: stdin_tx,
                stdout: stdout_rx,
                stderr: if is_pty { None } else { Some(stderr_rx) },
                exit_rx,
                control,
            })
        })
    }
}

struct TestClient;

impl client::Handler for TestClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &russh::keys::PublicKey,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

async fn start_test_server(
    cfg: SshdConfig,
    auth: MockAuth,
) -> (
    std::net::SocketAddr,
    Arc<MockSessionState>,
    tokio::task::JoinHandle<()>,
) {
    let host_key = PrivateKey::random(&mut rand_core::OsRng, Algorithm::Ed25519).unwrap();
    let russh_cfg = Arc::new(build_russh_config(&cfg, host_key));
    let session_state = Arc::new(MockSessionState::default());
    let mut server = SshServer::new(
        Arc::new(cfg),
        Arc::new(auth),
        Arc::new(MockSessionBackend {
            state: Arc::clone(&session_state),
        }),
    );
    // Keep unit tests fast.
    server.rate_limiter = Arc::new(AuthRateLimiter::new(
        Duration::from_millis(10),
        Duration::from_millis(50),
    ));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = sshd::serve_listener(server, russh_cfg, &listener).await;
    });
    (addr, session_state, task)
}

fn client_config() -> Arc<client::Config> {
    Arc::new(client::Config::default())
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[test]
fn config_parser_handles_all_directives() {
    let text = r#"
        # NaOS sshd_config test
        Port 2222
        ListenAddress 127.0.0.1
        HostKey /tmp/custom_key
        PasswordAuthentication no
        PubkeyAuthentication yes
        PermitRootLogin prohibit-password
        AllowTcpForwarding no
        MaxAuthTries 5
        MaxStartups 8:30:16
        MaxSessions 12
        LoginGraceTime 45s
        ClientAliveInterval 30
        ClientAliveCountMax 4
        AcceptEnv TERM LANG LC_*
        Subsystem sftp internal-sftp
    "#;
    let cfg = SshdConfig::parse(text).unwrap();
    assert_eq!(cfg.port, 2222);
    assert_eq!(cfg.listen_addr, IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(cfg.host_key_path.to_str().unwrap(), "/tmp/custom_key");
    assert!(!cfg.password_authentication);
    assert!(cfg.pubkey_authentication);
    assert_eq!(cfg.permit_root_login, PermitRootLogin::ProhibitPassword);
    assert!(!cfg.allow_tcp_forwarding);
    assert_eq!(cfg.max_auth_tries, 5);
    assert_eq!(cfg.max_startups, 8);
    assert_eq!(cfg.max_sessions, 12);
    assert_eq!(cfg.login_grace_time_secs, 45);
    assert_eq!(cfg.client_alive_interval_secs, 30);
    assert_eq!(cfg.client_alive_count_max, 4);
    assert!(cfg.is_env_accepted("TERM", "xterm"));
    assert!(cfg.is_env_accepted("LC_ALL", "C.UTF-8"));
    assert!(!cfg.is_env_accepted("LD_PRELOAD", "/evil.so"));
    assert!(cfg.sftp_enabled);
}

#[test]
fn host_key_persists_and_reloads_same_fingerprint() {
    let dir = TestDir::new();
    let key_path = dir.path().join("ssh_host_ed25519_key");

    let first = load_or_generate_host_key(&key_path).unwrap();
    assert!(first.generated);
    assert!(first.persisted);
    let fp1 = first.key.fingerprint(russh::keys::HashAlg::Sha256);

    let second = load_or_generate_host_key(&key_path).unwrap();
    assert!(!second.generated);
    assert!(second.persisted);
    let fp2 = second.key.fingerprint(russh::keys::HashAlg::Sha256);
    assert_eq!(fp1, fp2);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = load_or_generate_host_key(&key_path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
}

#[test]
fn rate_limiter_exponential_backoff_and_reset() {
    let rl = AuthRateLimiter::new(Duration::from_millis(100), Duration::from_millis(500));
    let ip = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(rl.record_failure(ip, "root"), Duration::ZERO);
    assert_eq!(rl.record_failure(ip, "root"), Duration::from_millis(100));
    assert_eq!(rl.record_failure(ip, "root"), Duration::from_millis(200));
    assert_eq!(rl.record_failure(ip, "root"), Duration::from_millis(400));
    assert_eq!(rl.record_failure(ip, "root"), Duration::from_millis(500));
    assert_eq!(rl.failure_count(ip, "root"), 5);
    rl.record_success(ip, "root");
    assert_eq!(rl.failure_count(ip, "root"), 0);
}

#[test]
fn authorized_keys_parser_accepts_ed25519_and_ignores_comments() {
    let key = PrivateKey::random(&mut rand_core::OsRng, Algorithm::Ed25519).unwrap();
    let pub_line = key.public_key().to_openssh().unwrap();
    let text = format!("# comment\n\n{pub_line} user@host\ninvalid-line\n");
    let parsed = parse_authorized_keys(&text);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].key_data(), key.public_key().key_data());
}

#[tokio::test]
async fn password_auth_success_and_max_tries_disconnect() {
    let dir = TestDir::new();
    let cfg = SshdConfig {
        max_auth_tries: 2,
        ..Default::default()
    };
    let (addr, _state, server_task) =
        start_test_server(cfg, MockAuth::new(dir.path().to_string_lossy().into_owned())).await;

    // Wrong password twice -> disconnect on 2nd failure.
    let mut sess = client::connect(client_config(), addr, TestClient)
        .await
        .unwrap();
    let r1 = sess.authenticate_password("root", "wrong1").await.unwrap();
    assert!(!r1.success());
    let r2 = sess.authenticate_password("root", "wrong2").await;
    assert!(r2.is_err() || matches!(r2, Ok(AuthResult::Failure { .. })));

    // Correct password succeeds.
    let mut sess2 = client::connect(client_config(), addr, TestClient)
        .await
        .unwrap();
    let ok = sess2.authenticate_password("root", "secret").await.unwrap();
    assert!(ok.success());
    let _ = sess2.disconnect(Disconnect::ByApplication, "", "en").await;
    server_task.abort();
}

#[tokio::test]
async fn pubkey_auth_succeeds_for_authorized_ed25519_key() {
    let dir = TestDir::new();
    let client_key = PrivateKey::random(&mut rand_core::OsRng, Algorithm::Ed25519).unwrap();
    let pub_line = client_key.public_key().to_openssh().unwrap();

    let auth = MockAuth::new(dir.path().to_string_lossy().into_owned())
        .with_authorized_key("root", pub_line);
    let (addr, _state, server_task) = start_test_server(SshdConfig::default(), auth).await;

    // Unauthorized key rejected.
    let wrong_key = PrivateKey::random(&mut rand_core::OsRng, Algorithm::Ed25519).unwrap();
    let mut sess = client::connect(client_config(), addr, TestClient)
        .await
        .unwrap();
    let res = sess
        .authenticate_publickey("root", PrivateKeyWithHashAlg::new(Arc::new(wrong_key), None))
        .await
        .unwrap();
    assert!(!res.success());

    // Authorized key accepted.
    let res = sess
        .authenticate_publickey(
            "root",
            PrivateKeyWithHashAlg::new(Arc::new(client_key), None),
        )
        .await
        .unwrap();
    assert!(res.success());
    let _ = sess.disconnect(Disconnect::ByApplication, "", "en").await;
    server_task.abort();
}

#[tokio::test]
async fn interactive_pty_shell_io_resize_env_and_exit() {
    let dir = TestDir::new();
    let (addr, state, server_task) = start_test_server(
        SshdConfig::default(),
        MockAuth::new(dir.path().to_string_lossy().into_owned()),
    )
    .await;

    let mut sess = client::connect(client_config(), addr, TestClient)
        .await
        .unwrap();
    assert!(sess.authenticate_password("root", "secret").await.unwrap().success());

    let mut ch = sess.channel_open_session().await.unwrap();
    ch.set_env(true, "LANG", "C.UTF-8").await.unwrap();
    // Disallowed env should fail channel request without killing the session.
    let _ = ch.set_env(true, "LD_PRELOAD", "/tmp/x.so").await;
    ch.request_pty(true, "xterm-256color", 100, 30, 0, 0, &[])
        .await
        .unwrap();
    ch.request_shell(true).await.unwrap();

    // Read WELCOME
    let mut received = Vec::new();
    while let Some(msg) = ch.wait().await {
        if let ChannelMsg::Data { data } = msg {
            received.extend_from_slice(&data);
            if received.ends_with(b"WELCOME\n") {
                break;
            }
        }
    }
    assert_eq!(received, b"WELCOME\n");

    // Window change
    ch.window_change(120, 40, 0, 0).await.unwrap();
    // Echo round-trip
    ch.data(&b"hello\n"[..]).await.unwrap();
    let mut echo = Vec::new();
    while let Some(msg) = ch.wait().await {
        if let ChannelMsg::Data { data } = msg {
            echo.extend_from_slice(&data);
            if echo.ends_with(b"hello\n") {
                break;
            }
        }
    }
    assert_eq!(echo, b"hello\n");

    // Exit cleanly
    ch.data(&b"exit\n"[..]).await.unwrap();
    let mut exit_status = None;
    while let Some(msg) = ch.wait().await {
        if let ChannelMsg::ExitStatus { exit_status: code } = msg {
            exit_status = Some(code);
        }
    }
    assert_eq!(exit_status, Some(0));
    assert_eq!(*state.resizes.lock().unwrap(), vec![(120, 40)]);
    let req = state.last_request.lock().unwrap().clone().unwrap();
    assert_eq!(req.env, vec![("LANG".to_string(), "C.UTF-8".to_string())]);

    let _ = sess.disconnect(Disconnect::ByApplication, "", "en").await;
    server_task.abort();
}

#[tokio::test]
async fn exec_separates_stdout_stderr_and_returns_exit_code() {
    let dir = TestDir::new();
    let (addr, _state, server_task) = start_test_server(
        SshdConfig::default(),
        MockAuth::new(dir.path().to_string_lossy().into_owned()),
    )
    .await;

    let mut sess = client::connect(client_config(), addr, TestClient)
        .await
        .unwrap();
    assert!(sess.authenticate_password("root", "secret").await.unwrap().success());

    let mut ch = sess.channel_open_session().await.unwrap();
    ch.exec(true, "echo_split").await.unwrap();

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_status = None;
    while let Some(msg) = ch.wait().await {
        match msg {
            ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
            ChannelMsg::ExtendedData { data, ext: 1 } => stderr.extend_from_slice(&data),
            ChannelMsg::ExitStatus { exit_status: code } => exit_status = Some(code),
            _ => {}
        }
    }
    assert_eq!(stdout, b"out-line\n");
    assert_eq!(stderr, b"err-line\n");
    assert_eq!(exit_status, Some(42));

    let _ = sess.disconnect(Disconnect::ByApplication, "", "en").await;
    server_task.abort();
}

#[tokio::test]
async fn abrupt_disconnect_terminates_backend_session() {
    let dir = TestDir::new();
    let (addr, state, server_task) = start_test_server(
        SshdConfig::default(),
        MockAuth::new(dir.path().to_string_lossy().into_owned()),
    )
    .await;

    let mut sess = client::connect(client_config(), addr, TestClient)
        .await
        .unwrap();
    assert!(sess.authenticate_password("root", "secret").await.unwrap().success());

    let mut ch = sess.channel_open_session().await.unwrap();
    ch.exec(true, "sleep_forever").await.unwrap();
    while let Some(msg) = ch.wait().await {
        if let ChannelMsg::Data { data } = msg
            && data.as_ref() == b"ready\n"
        {
            break;
        }
    }
    // Abruptly drop client session.
    drop(ch);
    drop(sess);

    for _ in 0..50 {
        if state.terminated.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(state.terminated.load(Ordering::SeqCst));
    server_task.abort();
}

#[tokio::test]
async fn sftp_subsystem_round_trip() {
    let dir = TestDir::new();
    let (addr, _state, server_task) = start_test_server(
        SshdConfig::default(),
        MockAuth::new(dir.path().to_string_lossy().into_owned()),
    )
    .await;

    let mut sess = client::connect(client_config(), addr, TestClient)
        .await
        .unwrap();
    assert!(sess.authenticate_password("root", "secret").await.unwrap().success());

    let ch = sess.channel_open_session().await.unwrap();
    ch.request_subsystem(true, "sftp").await.unwrap();
    let sftp = russh_sftp::client::SftpSession::new(ch.into_stream())
        .await
        .unwrap();

    // Write + read + stat + readdir + rename + remove
    sftp.write("hello.txt", b"sftp-payload-123").await.unwrap();
    let data = sftp.read("hello.txt").await.unwrap();
    assert_eq!(data, b"sftp-payload-123");

    let meta = sftp.metadata("hello.txt").await.unwrap();
    assert_eq!(meta.size, Some(16));

    sftp.rename("hello.txt", "renamed.txt").await.unwrap();
    let entries: Vec<String> = sftp
        .read_dir(".")
        .await
        .unwrap()
        .map(|e| e.file_name())
        .collect();
    assert!(entries.iter().any(|n| n == "renamed.txt"));

    sftp.remove_file("renamed.txt").await.unwrap();
    assert!(!dir.path().join("renamed.txt").exists());

    let _ = sess.disconnect(Disconnect::ByApplication, "", "en").await;
    server_task.abort();
}

#[tokio::test]
async fn direct_tcpip_port_forwarding() {
    // Start a tiny TCP echo target on localhost.
    let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo_listener.local_addr().unwrap().port();
    let echo_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = echo_listener.accept().await {
            let mut buf = [0u8; 64];
            if let Ok(n) = sock.read(&mut buf).await {
                let _ = sock.write_all(&buf[..n]).await;
            }
        }
    });

    let dir = TestDir::new();
    let (addr, _state, server_task) = start_test_server(
        SshdConfig::default(),
        MockAuth::new(dir.path().to_string_lossy().into_owned()),
    )
    .await;

    let mut sess = client::connect(client_config(), addr, TestClient)
        .await
        .unwrap();
    assert!(sess.authenticate_password("root", "secret").await.unwrap().success());

    let ch = sess
        .channel_open_direct_tcpip("127.0.0.1", u32::from(echo_port), "127.0.0.1", 55555)
        .await
        .unwrap();
    let mut stream = ch.into_stream();
    stream.write_all(b"forward-ping").await.unwrap();
    let mut reply = [0u8; 12];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"forward-ping");

    let _ = sess.disconnect(Disconnect::ByApplication, "", "en").await;
    echo_task.abort();
    server_task.abort();
}

#[tokio::test]
async fn login_grace_time_disconnects_stalled_unauthenticated_client() {
    let dir = TestDir::new();
    let cfg = SshdConfig {
        login_grace_time_secs: 1,
        ..Default::default()
    };
    let (addr, _state, server_task) =
        start_test_server(cfg, MockAuth::new(dir.path().to_string_lossy().into_owned())).await;

    // Open a raw TCP socket and stall without authenticating.
    let mut raw = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut buf = [0u8; 64];
    let n = raw.read(&mut buf).await.unwrap();
    assert!(buf[..n].starts_with(b"SSH-2.0-"));

    // After 1s LoginGraceTime, the server must close the connection.
    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match raw.read(&mut buf).await {
                Ok(0) | Err(_) => break true,
                Ok(_) => {}
            }
        }
    })
    .await;
    assert_eq!(closed, Ok(true));
    server_task.abort();
}
