//! NaOS `AuthBackend` backed by `naos://system/auth` (`authd`) and
//! `naos://system/user-dir` (`UserDirectory`).

use naos_idl::{
    CallError, ProtocolClientEndpoint, ResourceTransferBuilder, auth_service, user_directory,
};
use naos_sys as sys;

use crate::backend::{AuthBackend, AuthError, AuthenticatedUser, BoxFuture};

const AUTH_SERVICE_URI: &str = "naos://system/auth";
const USER_DIRECTORY_URI: &str = "naos://system/user-dir";

const USER_FLAG_LOCKED: u32 = 1 << 0;
const USER_FLAG_NO_LOGIN: u32 = 1 << 1;

const SECRET_KIND_PASSWORD: u32 = 1;

pub struct NaosAuthBackend {
    service_dir: sys::Handle,
}

// SAFETY: NaOS capability handles are process-global numeric IDs.
unsafe impl Send for NaosAuthBackend {}
unsafe impl Sync for NaosAuthBackend {}

impl NaosAuthBackend {
    pub fn new(service_dir: sys::Handle) -> Self {
        Self { service_dir }
    }

    async fn wait_inv(handle: sys::Handle) -> Result<(), AuthError> {
        servicekit::wait_ready_async(&[handle], None)
            .await
            .map(|_| ())
            .map_err(|st| AuthError::Backend(format!("wait_ready failed: {st}")))
    }

    async fn connect_auth(&self) -> Result<ProtocolClientEndpoint, AuthError> {
        let desc = auth_service::protocol_descriptor();
        servicekit::connect_until(
            self.service_dir,
            AUTH_SERVICE_URI,
            desc.uuid.bytes,
            sys::PROTOCOL_RIGHT_INVOKE,
            desc.revision,
            desc.features,
            std::time::Duration::from_secs(5),
        )
        .await
        .map_err(|e| AuthError::Backend(format!("connect authd failed: {e:?}")))
    }

    async fn connect_user_dir(&self) -> Result<ProtocolClientEndpoint, AuthError> {
        let desc = user_directory::protocol_descriptor();
        servicekit::connect_until(
            self.service_dir,
            USER_DIRECTORY_URI,
            desc.uuid.bytes,
            sys::PROTOCOL_RIGHT_INVOKE,
            desc.revision,
            desc.features,
            std::time::Duration::from_secs(5),
        )
        .await
        .map_err(|e| AuthError::Backend(format!("connect user-dir failed: {e:?}")))
    }

    async fn lookup_user_inner(&self, username: &str) -> Result<AuthenticatedUser, AuthError> {
        let name_bytes = username.as_bytes();
        if name_bytes.is_empty() || name_bytes.len() > 64 {
            return Err(AuthError::UserNotFound);
        }
        let mut name_arr = [0u8; 64];
        name_arr[..name_bytes.len()].copy_from_slice(name_bytes);

        let ep = self.connect_user_dir().await?;
        let mut req_wire = [0u8; 128];
        let mut inv = user_directory::submit_lookup_user_by_name(
            &ep,
            &user_directory::lookup_user_by_name_request {
                name_len: name_bytes.len() as u32,
                name: name_arr,
            },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        )
        .map_err(|e| AuthError::Backend(format!("lookup_user submit failed: {e:?}")))?;
        Self::wait_inv(inv.get()).await?;

        let mut resp_wire = [0u8; 1024];
        let resp = user_directory::take_lookup_user_by_name(&mut inv, &mut resp_wire).map_err(
            |err| match err {
                CallError::Outcome { protocol_error, .. } if protocol_error.abs() == 2 => {
                    AuthError::UserNotFound
                }
                other => AuthError::Backend(format!("lookup_user reply failed: {other:?}")),
            },
        )?;

        let u = resp.user;
        if (u.flags & (USER_FLAG_LOCKED | USER_FLAG_NO_LOGIN)) != 0 {
            return Err(AuthError::AccountLocked);
        }

        let name = str_from_fixed(&u.name, u.name_len).unwrap_or_else(|| username.to_string());
        let home = str_from_fixed(&u.home, u.home_len).unwrap_or_else(|| "/".to_string());
        let shell = str_from_fixed(&u.shell, u.shell_len).unwrap_or_else(|| "/bin/sh".to_string());

        Ok(AuthenticatedUser {
            name,
            uid: u.uid,
            gid: u.primary_gid,
            home,
            shell,
        })
    }
}

fn str_from_fixed(buf: &[u8], len: u32) -> Option<String> {
    let n = (len as usize).min(buf.len());
    core::str::from_utf8(&buf[..n]).ok().map(str::to_owned)
}

impl AuthBackend for NaosAuthBackend {
    fn verify_password<'a>(
        &'a self,
        username: &'a str,
        password: &'a str,
    ) -> BoxFuture<'a, Result<AuthenticatedUser, AuthError>> {
        Box::pin(async move {
            let name_bytes = username.as_bytes();
            let pw_bytes = password.as_bytes();
            if name_bytes.is_empty() || name_bytes.len() > 64 || pw_bytes.len() > 256 {
                return Err(AuthError::InvalidCredentials);
            }
            let mut name_arr = [0u8; 64];
            name_arr[..name_bytes.len()].copy_from_slice(name_bytes);

            let ep = self.connect_auth().await?;
            let mut req_wire = [0u8; 512];
            let mut inv = auth_service::submit_verify_credentials(
                &ep,
                &auth_service::verify_credentials_request {
                    name_len: name_bytes.len() as u32,
                    name: name_arr,
                    secret_kind: SECRET_KIND_PASSWORD,
                    secret_len: pw_bytes.len() as u32,
                    secret: pw_bytes,
                },
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            )
            .map_err(|e| AuthError::Backend(format!("verify_credentials submit failed: {e:?}")))?;
            Self::wait_inv(inv.get()).await?;

            let mut resp_wire = [0u8; 64];
            auth_service::take_verify_credentials(&mut inv, &mut resp_wire).map_err(|err| {
                match err {
                    CallError::Outcome { protocol_error, .. } if protocol_error.abs() == 2 => {
                        AuthError::UserNotFound
                    }
                    CallError::Outcome { protocol_error, .. }
                        if protocol_error.abs() == 13 || protocol_error.abs() == 1 =>
                    {
                        AuthError::InvalidCredentials
                    }
                    other => {
                        AuthError::Backend(format!("verify_credentials reply failed: {other:?}"))
                    }
                }
            })?;

            self.lookup_user_inner(username).await
        })
    }

    fn lookup_user<'a>(
        &'a self,
        username: &'a str,
    ) -> BoxFuture<'a, Result<AuthenticatedUser, AuthError>> {
        Box::pin(async move { self.lookup_user_inner(username).await })
    }
}
