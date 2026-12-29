//! Single SSH channel session lifecycle (PTY or Exec).

use std::sync::Arc;

use russh::ChannelId;
use tokio::sync::mpsc;

use crate::backend::{SessionControl, SessionIo};

/// Active session attached to an SSH channel.
pub struct ActiveSession {
    stdin: Option<mpsc::Sender<Vec<u8>>>,
    control: Arc<dyn SessionControl>,
}

impl ActiveSession {
    /// Spawns background tasks to pump stdout/stderr to the SSH channel and
    /// send exit-status + EOF + close once the child process finishes and all
    /// buffered output has been drained.
    pub fn start(
        channel_id: ChannelId,
        handle: russh::server::Handle,
        io: SessionIo,
    ) -> Self {
        let SessionIo {
            stdin,
            mut stdout,
            stderr,
            exit_rx,
            control,
        } = io;

        let out_handle = handle.clone();
        let stdout_task = tokio::spawn(async move {
            while let Some(chunk) = stdout.recv().await {
                if chunk.is_empty() {
                    continue;
                }
                if out_handle.data(channel_id, chunk.into()).await.is_err() {
                    break;
                }
            }
        });

        let stderr_task = stderr.map(|mut err_rx| {
            let err_handle = handle.clone();
            tokio::spawn(async move {
                while let Some(chunk) = err_rx.recv().await {
                    if chunk.is_empty() {
                        continue;
                    }
                    // SSH_EXTENDED_DATA_STDERR = 1
                    if err_handle
                        .extended_data(channel_id, 1, chunk.into())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            })
        });

        let exit_control = Arc::clone(&control);
        tokio::spawn(async move {
            let exit_code = exit_rx.await.unwrap_or(1);
            // Allow output pumps a brief grace window to drain any remaining bytes
            // before sending EOF; PTY masters on some platforms stay open after the
            // session leader exits until closed.
            let drain_timeout = std::time::Duration::from_millis(150);
            if tokio::time::timeout(drain_timeout, stdout_task).await.is_err() {
                exit_control.terminate();
            }
            if let Some(task) = stderr_task {
                let _ = tokio::time::timeout(drain_timeout, task).await;
            }
            let _ = handle.exit_status_request(channel_id, exit_code).await;
            let _ = handle.eof(channel_id).await;
            let _ = handle.close(channel_id).await;
        });

        Self {
            stdin: Some(stdin),
            control,
        }
    }

    pub async fn write_stdin(&self, data: &[u8]) {
        if let Some(tx) = &self.stdin {
            let _ = tx.send(data.to_vec()).await;
        }
    }

    pub fn close_stdin(&mut self) {
        self.stdin.take();
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self.control.resize(cols, rows);
    }

    pub fn terminate(&mut self) {
        self.stdin.take();
        self.control.terminate();
    }
}

impl Drop for ActiveSession {
    fn drop(&mut self) {
        self.terminate();
    }
}
