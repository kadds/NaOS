//! gettyd: HVC/serial byte-console to `ttyd` PTY bridge.
//!
//! The transport-independent controller owns the per-port lifecycle,
//! host-connection state, resize propagation, and restart-storm backoff.

pub const CONSOLE_URI: &str = "naos://system/pci/console";
pub const TERMINAL_URI: &str = "naos://system/terminal";

pub const PORT_FLAG_HOST_CONNECTED: u32 = 1 << 1;
pub const PORT_FLAG_CONSOLE_PORT: u32 = 1 << 2;
pub const PORT_FLAG_KERNEL_LOG: u32 = 1 << 3;

pub const BACKOFF_MS: [u64; 4] = [200, 500, 1000, 2000];
pub const STORM_WINDOW_MS: u64 = 1000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PortEvent {
    pub port_id: u32,
    pub flags: u32,
    pub cols: u16,
    pub rows: u16,
    pub seq: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PortResize {
    pub cols: u16,
    pub rows: u16,
}

/// Backend abstraction shared by VirtioConsole (hvc) and a future serial
/// service. Implementations own the transport bytes; `gettyd` owns policy.
pub trait ByteConsoleBackend {
    type Stream;

    fn open_stream(&mut self, port_id: u32) -> Result<Self::Stream, i64>;
    fn watch_resize(&mut self, port_id: u32) -> Result<Option<PortResize>, i64>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    OpenPort { port_id: u32 },
    CreatePty { port_id: u32, cols: u16, rows: u16 },
    SpawnShell { port_id: u32 },
    SetWinsize { port_id: u32, cols: u16, rows: u16 },
    CloseTerminalMaster { port_id: u32 },
    ReapChild { port_id: u32 },
    ClosePort { port_id: u32 },
    ScheduleRestart { port_id: u32, at_ms: u64, delay_ms: u64 },
    LogBackoff { port_id: u32, delay_ms: u64, failures: usize },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Idle,
    Active,
    Teardown,
}

#[derive(Clone, Debug)]
struct Port {
    state: State,
    host_connected: bool,
    cols: u16,
    rows: u16,
    active_since_ms: u64,
    last_exit_ms: u64,
    next_attempt_ms: u64,
    abnormal_exits: Vec<u64>,
    backoff_step: usize,
    storm_active: bool,
}

impl Port {
    fn new() -> Self {
        Self {
            state: State::Idle,
            host_connected: false,
            cols: 80,
            rows: 24,
            active_since_ms: 0,
            last_exit_ms: 0,
            next_attempt_ms: 0,
            abnormal_exits: Vec::new(),
            backoff_step: 0,
            storm_active: false,
        }
    }
}

#[derive(Default)]
pub struct GettyController {
    ports: std::collections::BTreeMap<u32, Port>,
}

impl GettyController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_active(&self, port_id: u32) -> bool {
        self.ports
            .get(&port_id)
            .is_some_and(|port| port.state == State::Active)
    }

    pub fn host_connected(&self, port_id: u32) -> bool {
        self.ports
            .get(&port_id)
            .is_some_and(|port| port.host_connected)
    }

    pub fn size(&self, port_id: u32) -> Option<(u16, u16)> {
        self.ports.get(&port_id).map(|port| (port.cols, port.rows))
    }

    /// Consume a VirtioConsole port snapshot and return ordered lifecycle
    /// actions. A newly observed tty port with `HOST_CONNECTED` starts a
    /// session; clearing the bit tears it down and closes the port.
    pub fn port_event(&mut self, event: PortEvent, now_ms: u64) -> Vec<Action> {
        if (event.flags & PORT_FLAG_KERNEL_LOG) != 0 {
            return Vec::new();
        }
        let connected = (event.flags & PORT_FLAG_HOST_CONNECTED) != 0;
        let actionable = (event.flags & PORT_FLAG_CONSOLE_PORT) != 0 || connected;
        let port = self.ports.entry(event.port_id).or_insert_with(Port::new);
        let mut actions = Vec::new();
        if !actionable {
            return actions;
        }
        let new_cols = if event.cols == 0 { 80 } else { event.cols };
        let new_rows = if event.rows == 0 { 24 } else { event.rows };
        let size_changed = new_cols != port.cols || new_rows != port.rows;
        port.cols = new_cols;
        port.rows = new_rows;
        if !connected {
            if port.host_connected {
                port.host_connected = false;
                if port.state == State::Active {
                    actions.extend(Self::teardown(port, event.port_id));
                }
                port.abnormal_exits.clear();
                port.backoff_step = 0;
                port.storm_active = false;
                port.next_attempt_ms = 0;
            }
            return actions;
        }
        port.host_connected = true;
        match port.state {
            State::Active => {
                if size_changed {
                    actions.push(Action::SetWinsize {
                        port_id: event.port_id,
                        cols: new_cols,
                        rows: new_rows,
                    });
                }
            }
            State::Teardown => {
                port.state = State::Idle;
            }
            State::Idle => {}
        }
        if port.state == State::Idle {
            if now_ms < port.next_attempt_ms {
                let delay = port.next_attempt_ms - now_ms;
                actions.push(Action::LogBackoff {
                    port_id: event.port_id,
                    delay_ms: delay,
                    failures: port.abnormal_exits.len(),
                });
                actions.push(Action::ScheduleRestart {
                    port_id: event.port_id,
                    at_ms: port.next_attempt_ms,
                    delay_ms: delay,
                });
                return actions;
            }
            actions.extend(Self::start(port, event.port_id, now_ms));
        }
        actions
    }

    /// A resize notification from the backend or `watch_port_events`.
    pub fn resize(&mut self, port_id: u32, cols: u16, rows: u16) -> Vec<Action> {
        let Some(port) = self.ports.get_mut(&port_id) else {
            return Vec::new();
        };
        if cols == 0 || rows == 0 || (port.cols == cols && port.rows == rows) {
            return Vec::new();
        }
        port.cols = cols;
        port.rows = rows;
        if port.state == State::Active {
            vec![Action::SetWinsize {
                port_id,
                cols,
                rows,
            }]
        } else {
            Vec::new()
        }
    }

    pub fn stream_eof(&mut self, port_id: u32) -> Vec<Action> {
        let Some(port) = self.ports.get_mut(&port_id) else {
            return Vec::new();
        };
        if port.state != State::Active {
            return Vec::new();
        }
        Self::teardown(port, port_id)
    }

    /// Shell process exit: always tear down the current terminal and, when
    /// the host is still connected, schedule a replacement session subject to
    /// the restart-storm backoff.
    pub fn shell_exited(&mut self, port_id: u32, now_ms: u64, success: bool) -> Vec<Action> {
        let Some(port) = self.ports.get_mut(&port_id) else {
            return Vec::new();
        };
        let mut actions = if port.state == State::Active {
            Self::teardown(port, port_id)
        } else {
            Vec::new()
        };
        let uptime = now_ms.saturating_sub(port.active_since_ms);
        if success || uptime >= 30_000 {
            port.abnormal_exits.clear();
            port.backoff_step = 0;
            port.storm_active = false;
            port.next_attempt_ms = 0;
        } else {
            port.abnormal_exits.push(now_ms);
            port.abnormal_exits
                .retain(|time| now_ms.saturating_sub(*time) <= STORM_WINDOW_MS);
            if port.abnormal_exits.len() > 3 || port.storm_active {
                if !port.storm_active {
                    port.storm_active = true;
                    port.backoff_step = 0;
                } else {
                    port.backoff_step = (port.backoff_step + 1).min(BACKOFF_MS.len() - 1);
                }
                let delay = BACKOFF_MS[port.backoff_step];
                port.next_attempt_ms = now_ms.saturating_add(delay);
                actions.push(Action::LogBackoff {
                    port_id,
                    delay_ms: delay,
                    failures: port.abnormal_exits.len(),
                });
                actions.push(Action::ScheduleRestart {
                    port_id,
                    at_ms: port.next_attempt_ms,
                    delay_ms: delay,
                });
            }
        }
        port.last_exit_ms = now_ms;
        if port.host_connected && port.next_attempt_ms <= now_ms {
            actions.extend(Self::start(port, port_id, now_ms));
        }
        actions
    }

    /// A waiting backoff timer fired.
    pub fn retry_timer(&mut self, port_id: u32, now_ms: u64) -> Vec<Action> {
        let Some(port) = self.ports.get_mut(&port_id) else {
            return Vec::new();
        };
        if !port.host_connected || port.state != State::Idle || now_ms < port.next_attempt_ms {
            return Vec::new();
        }
        Self::start(port, port_id, now_ms)
    }

    fn start(port: &mut Port, port_id: u32, now_ms: u64) -> Vec<Action> {
        port.state = State::Active;
        port.active_since_ms = now_ms;
        vec![
            Action::OpenPort { port_id },
            Action::CreatePty {
                port_id,
                cols: port.cols,
                rows: port.rows,
            },
            Action::SpawnShell { port_id },
        ]
    }

    fn teardown(port: &mut Port, port_id: u32) -> Vec<Action> {
        port.state = State::Teardown;
        let actions = vec![
            Action::CloseTerminalMaster { port_id },
            Action::ReapChild { port_id },
            Action::ClosePort { port_id },
        ];
        port.state = State::Idle;
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(port_id: u32, flags: u32, cols: u16, rows: u16, seq: u64) -> PortEvent {
        PortEvent {
            port_id,
            flags,
            cols,
            rows,
            seq,
        }
    }

    #[test]
    fn host_connect_starts_session_and_disconnect_tears_it_down() {
        let mut controller = GettyController::new();
        let actions = controller.port_event(
            event(0, PORT_FLAG_CONSOLE_PORT | PORT_FLAG_HOST_CONNECTED, 132, 43, 1),
            1000,
        );
        assert_eq!(
            actions,
            vec![
                Action::OpenPort { port_id: 0 },
                Action::CreatePty {
                    port_id: 0,
                    cols: 132,
                    rows: 43
                },
                Action::SpawnShell { port_id: 0 },
            ]
        );
        assert!(controller.is_active(0));

        let resize = controller.port_event(
            event(0, PORT_FLAG_CONSOLE_PORT | PORT_FLAG_HOST_CONNECTED, 80, 25, 2),
            1100,
        );
        assert_eq!(
            resize,
            vec![Action::SetWinsize {
                port_id: 0,
                cols: 80,
                rows: 25
            }]
        );

        let teardown = controller.port_event(event(0, PORT_FLAG_CONSOLE_PORT, 80, 25, 3), 1200);
        assert_eq!(
            teardown,
            vec![
                Action::CloseTerminalMaster { port_id: 0 },
                Action::ReapChild { port_id: 0 },
                Action::ClosePort { port_id: 0 },
            ]
        );
        assert!(!controller.is_active(0));
        assert!(!controller.host_connected(0));
    }

    #[test]
    fn stream_eof_tears_down_and_reconnect_starts_clean_session() {
        let mut controller = GettyController::new();
        controller.port_event(
            event(1, PORT_FLAG_CONSOLE_PORT | PORT_FLAG_HOST_CONNECTED, 80, 24, 1),
            100,
        );
        let actions = controller.stream_eof(1);
        assert_eq!(actions.len(), 3);
        assert!(actions.contains(&Action::CloseTerminalMaster { port_id: 1 }));
        let actions = controller.retry_timer(1, 200);
        assert_eq!(actions.len(), 3);
        assert_eq!(actions[0], Action::OpenPort { port_id: 1 });
    }

    #[test]
    fn restart_storm_applies_exponential_backoff_after_three_abnormal_exits() {
        let mut controller = GettyController::new();
        controller.port_event(
            event(0, PORT_FLAG_CONSOLE_PORT | PORT_FLAG_HOST_CONNECTED, 80, 24, 1),
            0,
        );
        // Three quick abnormal exits restart immediately without a storm delay.
        for tick in 0..3u64 {
            let actions = controller.shell_exited(0, 100 + tick, false);
            assert!(!actions
                .iter()
                .any(|action| matches!(action, Action::ScheduleRestart { .. })));
            assert!(actions.contains(&Action::OpenPort { port_id: 0 }));
            assert!(controller.is_active(0));
        }
        // Fourth abnormal exit within the window triggers 200ms.
        let actions = controller.shell_exited(0, 300, false);
        assert!(actions.iter().any(|action| matches!(
            action,
            Action::ScheduleRestart { delay_ms: 200, .. }
        )));
        // A port event during the delay must not reopen early.
        let during = controller.port_event(
            event(0, PORT_FLAG_CONSOLE_PORT | PORT_FLAG_HOST_CONNECTED, 80, 24, 2),
            350,
        );
        assert!(during
            .iter()
            .any(|action| matches!(action, Action::LogBackoff { delay_ms: 150, .. })));
        assert!(!controller.is_active(0));
        let retry = controller.retry_timer(0, 500);
        assert_eq!(retry[0], Action::OpenPort { port_id: 0 });

        // Next failures progress 500ms, 1s, 2s.
        let exits = [(600u64, 500u64), (1200, 1000), (2300, 2000)];
        for (now, expected) in exits {
            let actions = controller.shell_exited(0, now, false);
            assert!(actions.iter().any(|action| matches!(
                action,
                Action::ScheduleRestart { delay_ms, .. } if *delay_ms == expected
            )), "expected delay {expected} at {now}, got {actions:?}");
            let retry = controller.retry_timer(0, now + expected);
            assert_eq!(retry[0], Action::OpenPort { port_id: 0 });
            assert!(controller.is_active(0));
        }
    }

    #[test]
    fn clean_exit_or_stable_session_clears_storm_history() {
        let mut controller = GettyController::new();
        controller.port_event(
            event(0, PORT_FLAG_CONSOLE_PORT | PORT_FLAG_HOST_CONNECTED, 80, 24, 1),
            0,
        );
        for tick in 0..4u64 {
            controller.shell_exited(0, 100 + tick, false);
            controller.retry_timer(0, 1000 + tick * 1000);
            controller.port_event(
                event(0, PORT_FLAG_CONSOLE_PORT | PORT_FLAG_HOST_CONNECTED, 80, 24, 2),
                1000 + tick * 1000,
            );
        }
        let actions = controller.shell_exited(0, 5000, true);
        assert!(!actions
            .iter()
            .any(|action| matches!(action, Action::ScheduleRestart { .. })));
        // A subsequent abnormal exit does not inherit the old storm count.
        let actions = controller.shell_exited(0, 5100, false);
        assert!(!actions
            .iter()
            .any(|action| matches!(action, Action::ScheduleRestart { .. })));
    }

    #[test]
    fn kernel_log_ports_do_not_launch_shells() {
        let mut controller = GettyController::new();
        let actions = controller.port_event(
            event(
                1,
                PORT_FLAG_KERNEL_LOG | PORT_FLAG_HOST_CONNECTED | PORT_FLAG_CONSOLE_PORT,
                80,
                24,
                1,
            ),
            0,
        );
        assert!(actions.is_empty());
        assert!(!controller.is_active(1));
    }

    #[test]
    fn disconnect_during_backoff_cancels_recreation() {
        let mut controller = GettyController::new();
        controller.port_event(
            event(0, PORT_FLAG_CONSOLE_PORT | PORT_FLAG_HOST_CONNECTED, 80, 24, 1),
            0,
        );
        for tick in 0..4u64 {
            controller.shell_exited(0, 10 + tick, false);
            if tick < 3 {
                controller.retry_timer(0, 100 + tick);
                controller.port_event(
                    event(0, PORT_FLAG_CONSOLE_PORT | PORT_FLAG_HOST_CONNECTED, 80, 24, 2),
                    100 + tick,
                );
            }
        }
        controller.port_event(event(0, PORT_FLAG_CONSOLE_PORT, 80, 24, 3), 20);
        assert!(controller.retry_timer(0, 5000).is_empty());
        assert!(!controller.is_active(0));
    }
}

#[cfg(target_os = "naos")]
mod service;

#[cfg(target_os = "naos")]
pub async fn run(context: servicekit::Context) -> i64 {
    service::run(context).await
}
