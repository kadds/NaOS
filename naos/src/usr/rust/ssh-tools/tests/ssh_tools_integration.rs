//! Host integration tests for `sftp` and `scp` against an in-process `sshd` server.

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use russh::keys::{Algorithm, PrivateKey, PublicKey};
use sshd::backend::{
    AuthBackend, AuthError, AuthenticatedUser, BoxFuture, SessionBackend, SessionIo,
    SessionSpawnRequest,
};
use sshd::config::{PermitRootLogin, SshdConfig};
use sshd::host_key::load_or_generate_host_key;
use sshd::server::{SshServer, build_russh_config};
use tokio::net::TcpListener;
use zeroize::Zeroizing;

use ssh_tools::common::{SshConnectConfig, StrictHostKeyChecking, connect_sftp};
use ssh_tools::scp::{scp_download, scp_upload};
use ssh_tools::sftp::SftpRunner;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "naos-ssh-tools-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct MockAuth {
    user: String,
    password: String,
    home: PathBuf,
}

impl AuthBackend for MockAuth {
    fn verify_password<'a>(
        &'a self,
        username: &'a str,
        password: &'a str,
    ) -> BoxFuture<'a, Result<AuthenticatedUser, AuthError>> {
        Box::pin(async move {
            if username == self.user && password == self.password {
                Ok(AuthenticatedUser {
                    name: self.user.clone(),
                    uid: 1000,
                    gid: 1000,
                    home: self.home.to_string_lossy().into_owned(),
                    shell: "/bin/sh".into(),
                })
            } else {
                Err(AuthError::InvalidCredentials)
            }
        })
    }

    fn lookup_user<'a>(
        &'a self,
        username: &'a str,
    ) -> BoxFuture<'a, Result<AuthenticatedUser, AuthError>> {
        Box::pin(async move {
            if username == self.user {
                Ok(AuthenticatedUser {
                    name: self.user.clone(),
                    uid: 1000,
                    gid: 1000,
                    home: self.home.to_string_lossy().into_owned(),
                    shell: "/bin/sh".into(),
                })
            } else {
                Err(AuthError::UserNotFound)
            }
        })
    }
}

struct DummySessionBackend;

impl SessionBackend for DummySessionBackend {
    fn spawn<'a>(
        &'a self,
        _req: SessionSpawnRequest,
    ) -> BoxFuture<'a, std::io::Result<SessionIo>> {
        Box::pin(async {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "shell not used in SFTP tests",
            ))
        })
    }
}

async fn start_test_sshd(
    dir: &Path,
    client_pubkey: PublicKey,
) -> (u16, tokio::task::JoinHandle<()>) {
    let host_key_path = dir.join("ssh_host_ed25519_key");
    let host_key = load_or_generate_host_key(&host_key_path).expect("host key");
    let home = dir.join("remote_home");
    let ssh_dir = home.join(".ssh");
    fs::create_dir_all(&ssh_dir).unwrap();
    fs::set_permissions(&ssh_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let ak_path = ssh_dir.join("authorized_keys");
    fs::write(&ak_path, format!("{}\n", client_pubkey.to_openssh().unwrap())).unwrap();
    fs::set_permissions(&ak_path, fs::Permissions::from_mode(0o600)).unwrap();

    let mut cfg = SshdConfig::default();
    cfg.permit_root_login = PermitRootLogin::Yes;
    cfg.password_authentication = true;
    cfg.pubkey_authentication = true;
    cfg.sftp_enabled = true;

    let auth = Arc::new(MockAuth {
        user: "tester".into(),
        password: "secret-password".into(),
        home,
    });
    let sessions = Arc::new(DummySessionBackend);
    let server = SshServer::new(Arc::new(cfg), auth, sessions);
    let russh_cfg = Arc::new(build_russh_config(&server.config, host_key.key));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let handle = tokio::spawn(async move {
        let _ = sshd::serve_listener(server, russh_cfg, &listener).await;
    });

    (port, handle)
}

#[tokio::test]
async fn sftp_batch_and_scp_transfers_and_known_hosts() {
    let dir = TempDir::new("full");
    let client_key = PrivateKey::random(&mut rand_core::OsRng, Algorithm::Ed25519).unwrap();
    let client_key_path = dir.path().join("id_ed25519");
    let openssh_pem = client_key
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .unwrap();
    fs::write(&client_key_path, openssh_pem.as_bytes()).unwrap();

    let (port, server_task) = start_test_sshd(dir.path(), client_key.public_key().clone()).await;
    let known_hosts = dir.path().join("known_hosts");

    // 1. StrictHostKeyChecking=yes must reject unknown host
    let mut strict_cfg = SshConnectConfig::new("127.0.0.1".into(), port, "tester".into());
    strict_cfg.identity_file = Some(client_key_path.clone());
    strict_cfg.strict_host_key_checking = StrictHostKeyChecking::Yes;
    strict_cfg.known_hosts_path = Some(known_hosts.clone());
    assert!(
        connect_sftp(&strict_cfg).await.is_err(),
        "StrictHostKeyChecking=yes must reject unknown host"
    );

    // 2. AcceptNew records the host key and authenticates via Ed25519 key
    let mut cfg = SshConnectConfig::new("127.0.0.1".into(), port, "tester".into());
    cfg.identity_file = Some(client_key_path.clone());
    cfg.strict_host_key_checking = StrictHostKeyChecking::AcceptNew;
    cfg.known_hosts_path = Some(known_hosts.clone());

    let conn = connect_sftp(&cfg).await.expect("connect with AcceptNew + ed25519");
    assert!(known_hosts.exists(), "known_hosts should be populated");

    // 3. Test SFTP batch commands (mkdir, put, ls, stat, rename, get, rm, rmdir)
    let local_src = dir.path().join("hello.txt");
    fs::write(&local_src, b"hello from naos sftp client\n").unwrap();
    let local_dl = dir.path().join("hello_dl.txt");

    let remote_home = dir.path().join("remote_home");
    let script = format!(
        "mkdir sub\ncd sub\nput {} uploaded.txt\nls\nrename uploaded.txt renamed.txt\nstat renamed.txt\nget renamed.txt {}\nrm renamed.txt\ncd ..\nrmdir sub\nquit\n",
        local_src.display(),
        local_dl.display()
    );
    let mut out = Vec::new();
    {
        let mut runner = SftpRunner::new(&conn.sftp, None).await.unwrap();
        runner
            .run_batch(Cursor::new(script.as_bytes()), &mut out)
            .await
            .expect("sftp batch should succeed");
    }
    assert_eq!(
        fs::read(&local_dl).unwrap(),
        b"hello from naos sftp client\n"
    );
    let out_str = String::from_utf8_lossy(&out);
    assert!(out_str.contains("uploaded.txt"));
    assert!(out_str.contains("renamed.txt"));

    // 4. Test SCP recursive upload & download + preserve permissions
    let tree_src = dir.path().join("tree_src");
    fs::create_dir_all(tree_src.join("nested")).unwrap();
    fs::write(tree_src.join("a.txt"), b"file-a").unwrap();
    fs::write(tree_src.join("nested/b.txt"), b"file-b").unwrap();
    fs::set_permissions(tree_src.join("a.txt"), fs::Permissions::from_mode(0o640)).unwrap();

    let remote_tree = remote_home.join("tree_remote");
    scp_upload(
        &conn.sftp,
        &tree_src,
        remote_tree.to_str().unwrap(),
        true,
        true,
    )
    .await
    .expect("scp recursive upload");
    assert_eq!(fs::read(remote_tree.join("nested/b.txt")).unwrap(), b"file-b");

    let tree_dst = dir.path().join("tree_dst");
    scp_download(
        &conn.sftp,
        remote_tree.to_str().unwrap(),
        &tree_dst,
        true,
        true,
    )
    .await
    .expect("scp recursive download");
    assert_eq!(fs::read(tree_dst.join("a.txt")).unwrap(), b"file-a");
    assert_eq!(fs::read(tree_dst.join("nested/b.txt")).unwrap(), b"file-b");

    // 5. Large multi-chunk streaming transfer (1.5 MiB)
    let big_src = dir.path().join("big.bin");
    let big_data: Vec<u8> = (0..(1536 * 1024)).map(|i| (i % 251) as u8).collect();
    fs::write(&big_src, &big_data).unwrap();
    let remote_big = remote_home.join("big_remote.bin");
    let up_bytes = scp_upload(
        &conn.sftp,
        &big_src,
        remote_big.to_str().unwrap(),
        false,
        false,
    )
    .await
    .expect("big upload");
    assert_eq!(up_bytes as usize, big_data.len());

    let big_dst = dir.path().join("big_dl.bin");
    let dn_bytes = scp_download(
        &conn.sftp,
        remote_big.to_str().unwrap(),
        &big_dst,
        false,
        false,
    )
    .await
    .expect("big download");
    assert_eq!(dn_bytes as usize, big_data.len());
    assert_eq!(fs::read(&big_dst).unwrap(), big_data);

    conn.close().await;

    // 6. Password authentication with StrictHostKeyChecking=yes now succeeds (host is in known_hosts)
    let mut pw_cfg = SshConnectConfig::new("127.0.0.1".into(), port, "tester".into());
    pw_cfg.password = Some(Zeroizing::new("secret-password".into()));
    pw_cfg.strict_host_key_checking = StrictHostKeyChecking::Yes;
    pw_cfg.known_hosts_path = Some(known_hosts.clone());
    let conn2 = connect_sftp(&pw_cfg)
        .await
        .expect("password auth with known host should succeed");
    conn2.close().await;

    // 7. Wrong password fails
    let mut bad_pw_cfg = pw_cfg.clone();
    bad_pw_cfg.password = Some(Zeroizing::new("wrong-password".into()));
    assert!(connect_sftp(&bad_pw_cfg).await.is_err());

    server_task.abort();
}
