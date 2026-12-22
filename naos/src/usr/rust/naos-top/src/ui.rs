//! Interactive Ratatui multi-view TUI for `top`.

use std::io;
use std::time::{Duration, Instant};

use naos_obs::{ComputedFrame, DeltaEngine, ProcessControl, SortKey, TelemetrySource, delta};
use naos_tui::{AnsiBackend, KeyEvent, TerminalCapabilities, TerminalGuard};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Gauge, Paragraph, Row, Sparkline, Table, TableState, Tabs,
};
use ratatui::{Frame, Terminal};

const ASCII_BORDERS: symbols::border::Set = symbols::border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

const ASCII_BARS: symbols::bar::Set = symbols::bar::Set {
    full: "#",
    seven_eighths: "#",
    three_quarters: "=",
    five_eighths: "=",
    half: "-",
    three_eighths: "-",
    one_quarter: ".",
    one_eighth: ".",
    empty: " ",
};

use crate::format::{fmt_affinity, fmt_bytes, fmt_mac, fmt_rate_bps, fmt_time_us, fmt_uptime_ns};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveTab {
    Processes,
    Services,
    Memory,
    IoDevices,
    Hotspots,
}

impl ActiveTab {
    pub const ALL: [ActiveTab; 5] = [
        ActiveTab::Processes,
        ActiveTab::Services,
        ActiveTab::Memory,
        ActiveTab::IoDevices,
        ActiveTab::Hotspots,
    ];

    pub fn index(self) -> usize {
        match self {
            Self::Processes => 0,
            Self::Services => 1,
            Self::Memory => 2,
            Self::IoDevices => 3,
            Self::Hotspots => 4,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Processes => "Processes",
            Self::Services => "Services",
            Self::Memory => "Memory/Slab",
            Self::IoDevices => "I/O & Devices",
            Self::Hotspots => "Hotspots",
        }
    }

    pub fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptMode {
    Filter,
    Kill { pid: u64 },
    Renice { pid: u64 },
    Affinity { pid: u64 },
}

pub struct AppState {
    pub tab: ActiveTab,
    pub sort_key: SortKey,
    pub thread_mode: bool,
    pub show_per_cpu: bool,
    pub full_cmdline: bool,
    pub unicode: bool,
    pub pid_filter: Option<u64>,
    pub keyword_filter: String,
    pub selected_row: usize,
    pub cpu_history: Vec<u64>,
    pub prompt: Option<PromptMode>,
    pub prompt_input: String,
    pub status_message: String,
    pub profiled_pid: Option<u64>,
    pub should_quit: bool,
}

impl AppState {
    pub fn new(pid_filter: Option<u64>, thread_mode: bool) -> Self {
        Self {
            tab: ActiveTab::Processes,
            sort_key: SortKey::Cpu,
            thread_mode,
            show_per_cpu: false,
            full_cmdline: false,
            unicode: TerminalCapabilities::detect().unicode_box_drawing,
            pid_filter,
            keyword_filter: String::new(),
            selected_row: 0,
            cpu_history: Vec::with_capacity(64),
            prompt: None,
            prompt_input: String::new(),
            status_message: String::new(),
            profiled_pid: None,
            should_quit: false,
        }
    }

    pub fn push_cpu_history(&mut self, busy_pct: f64) {
        let v = busy_pct.clamp(0.0, 100.0).round() as u64;
        self.cpu_history.push(v);
        if self.cpu_history.len() > 60 {
            self.cpu_history.remove(0);
        }
    }

    pub fn selected_pid(&self, frame: &ComputedFrame) -> Option<u64> {
        let filtered = delta::filter_processes(&frame.processes, self.pid_filter, &self.keyword_filter);
        filtered.get(self.selected_row).map(|p| p.pid)
    }

    pub fn handle_key<C: ProcessControl>(&mut self, key: KeyEvent, frame: &ComputedFrame, ctrl: &mut C) {
        if let Some(mode) = self.prompt.clone() {
            match key {
                KeyEvent::Esc | KeyEvent::CtrlC => {
                    self.prompt = None;
                    self.prompt_input.clear();
                }
                KeyEvent::Backspace => {
                    self.prompt_input.pop();
                }
                KeyEvent::Enter => {
                    let input = self.prompt_input.trim().to_string();
                    self.prompt = None;
                    self.prompt_input.clear();
                    match mode {
                        PromptMode::Filter => {
                            self.keyword_filter = input;
                            self.selected_row = 0;
                        }
                        PromptMode::Kill { pid } => {
                            let force = input.eq_ignore_ascii_case("9")
                                || input.eq_ignore_ascii_case("kill")
                                || input.eq_ignore_ascii_case("sigkill");
                            match ctrl.terminate_process(pid, force) {
                                Ok(()) => {
                                    self.status_message = format!(
                                        "Sent {} to PID {pid}",
                                        if force { "SIGKILL" } else { "SIGTERM" }
                                    );
                                }
                                Err(e) => {
                                    self.status_message = format!("Kill PID {pid} failed: {e}");
                                }
                            }
                        }
                        PromptMode::Renice { pid } => match input.parse::<i32>() {
                            Ok(nice) => match ctrl.set_process_nice(pid, nice) {
                                Ok(eff) => {
                                    self.status_message = format!("PID {pid} nice set to {eff}");
                                }
                                Err(e) => {
                                    self.status_message = format!("Renice PID {pid} failed: {e}");
                                }
                            },
                            Err(_) => {
                                self.status_message = "Invalid nice value (use -20..19)".into();
                            }
                        },
                        PromptMode::Affinity { pid } => {
                            let parsed = if let Some(hex) = input
                                .strip_prefix("0x")
                                .or_else(|| input.strip_prefix("0X"))
                            {
                                u64::from_str_radix(hex, 16)
                            } else {
                                u64::from_str_radix(&input, 16)
                            };
                            match parsed {
                                Ok(mask) => match ctrl.set_process_affinity(pid, mask) {
                                    Ok(eff) => {
                                        self.status_message =
                                            format!("PID {pid} affinity set to {eff:#x}");
                                    }
                                    Err(e) => {
                                        self.status_message =
                                            format!("Affinity PID {pid} failed: {e}");
                                    }
                                },
                                Err(_) => {
                                    self.status_message =
                                        "Invalid hex CPU mask (e.g. 0x1 or 0xf)".into();
                                }
                            }
                        }
                    }
                }
                KeyEvent::Char(c) => {
                    self.prompt_input.push(c);
                }
                _ => {}
            }
            return;
        }

        match key {
            KeyEvent::Char('q') | KeyEvent::CtrlC => self.should_quit = true,
            KeyEvent::Tab | KeyEvent::Right => {
                self.tab = self.tab.next();
                self.selected_row = 0;
            }
            KeyEvent::BackTab | KeyEvent::Left => {
                self.tab = self.tab.prev();
                self.selected_row = 0;
            }
            KeyEvent::Up | KeyEvent::Char('j') if matches!(key, KeyEvent::Up) => {
                self.selected_row = self.selected_row.saturating_sub(1);
            }
            KeyEvent::Down => {
                self.selected_row = self.selected_row.saturating_add(1);
            }
            KeyEvent::Char('1') => self.show_per_cpu = !self.show_per_cpu,
            KeyEvent::Char('H') => self.thread_mode = !self.thread_mode,
            KeyEvent::Char('c') => self.full_cmdline = !self.full_cmdline,
            KeyEvent::Char('P') => self.sort_key = SortKey::Cpu,
            KeyEvent::Char('M') => self.sort_key = SortKey::Mem,
            KeyEvent::Char('I') => self.sort_key = SortKey::Ipc,
            KeyEvent::Char('D') => self.sort_key = SortKey::DiskIo,
            KeyEvent::Char('T') => self.sort_key = SortKey::Time,
            KeyEvent::Char('/') => {
                self.prompt = Some(PromptMode::Filter);
                self.prompt_input = self.keyword_filter.clone();
            }
            KeyEvent::Char('k') => {
                if let Some(pid) = self.selected_pid(frame) {
                    self.prompt = Some(PromptMode::Kill { pid });
                    self.prompt_input = "15".into();
                }
            }
            KeyEvent::Char('r') => {
                if let Some(pid) = self.selected_pid(frame) {
                    self.prompt = Some(PromptMode::Renice { pid });
                    self.prompt_input.clear();
                }
            }
            KeyEvent::Char('a') => {
                if let Some(pid) = self.selected_pid(frame) {
                    self.prompt = Some(PromptMode::Affinity { pid });
                    self.prompt_input.clear();
                }
            }
            KeyEvent::Char('f') => {
                if self.profiled_pid.is_some() {
                    ctrl.stop_profile();
                    self.profiled_pid = None;
                    self.status_message = "Stopped profiling".into();
                } else if let Some(pid) = self.selected_pid(frame) {
                    match ctrl.start_profile(pid) {
                        Ok(()) => {
                            self.profiled_pid = Some(pid);
                            self.tab = ActiveTab::Hotspots;
                            self.status_message = format!("Profiling PID {pid}");
                        }
                        Err(e) => {
                            self.status_message = format!("Profile PID {pid} failed: {e}");
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

pub fn run_tui<S: TelemetrySource + ProcessControl>(
    source: &mut S,
    interval: Duration,
    max_count: Option<u64>,
    pid_filter: Option<u64>,
    thread_mode: bool,
) -> Result<(), String> {
    let mut guard = TerminalGuard::enter().map_err(|e| format!("enter raw terminal: {e}"))?;
    let (w, h) = guard.size();
    let backend = AnsiBackend::new(io::stdout(), w, h);
    let mut terminal = Terminal::new(backend).map_err(|e| format!("init ratatui: {e}"))?;
    let mut engine = DeltaEngine::new();
    let mut app = AppState::new(pid_filter, thread_mode);

    let mut iterations = 0u64;
    let mut current_frame = ComputedFrame::default();
    let mut next_sample = Instant::now();

    while !app.should_quit {
        let now = Instant::now();
        if now >= next_sample {
            iterations += 1;
            let snap = source
                .sample(app.thread_mode)
                .map_err(|e| format!("sample failed: {e}"))?;
            let mut computed = engine.push(snap);
            delta::sort_processes(&mut computed.processes, app.sort_key);
            let busy = 100.0 - computed.cpu_aggregate.id_pct;
            app.push_cpu_history(busy);
            current_frame = computed;
            next_sample = Instant::now() + interval;

            let (cw, ch) = guard.size();
            terminal.backend_mut().set_size(cw, ch);
            terminal
                .draw(|f| render(f, &current_frame, &mut app))
                .map_err(|e| format!("draw failed: {e}"))?;

            if let Some(limit) = max_count {
                if iterations >= limit {
                    break;
                }
            }
        }

        let remaining = next_sample.saturating_duration_since(Instant::now());
        let poll_wait = remaining.min(Duration::from_millis(100));
        let keys = guard.poll_keys(poll_wait);
        if !keys.is_empty() {
            for k in keys {
                app.handle_key(k, &current_frame, source);
                if app.should_quit {
                    break;
                }
            }
            if !app.should_quit {
                let (cw, ch) = guard.size();
                terminal.backend_mut().set_size(cw, ch);
                terminal
                    .draw(|f| render(f, &current_frame, &mut app))
                    .map_err(|e| format!("draw failed: {e}"))?;
            }
        }
    }

    source.stop_profile();
    drop(guard);
    Ok(())
}

pub fn render(f: &mut Frame<'_>, frame: &ComputedFrame, app: &mut AppState) {
    let area = f.area();
    let cpu_rows = if app.show_per_cpu {
        (frame.cpu_per_core.len() as u16).min(8) + 2
    } else {
        4
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(cpu_rows),
            Constraint::Length(2),
            Constraint::Min(6),
            Constraint::Length(1),
        ])
        .split(area);

    render_header(f, chunks[0], frame, app);
    render_tabs(f, chunks[1], app);

    match app.tab {
        ActiveTab::Processes => render_processes_tab(f, chunks[2], frame, app),
        ActiveTab::Services => render_services_tab(f, chunks[2], frame, app),
        ActiveTab::Memory => render_memory_tab(f, chunks[2], frame),
        ActiveTab::IoDevices => render_io_tab(f, chunks[2], frame),
        ActiveTab::Hotspots => render_hotspots_tab(f, chunks[2], frame, app),
    }

    render_footer(f, chunks[3], app);

    if let Some(mode) = &app.prompt {
        render_prompt(f, area, mode, &app.prompt_input);
    }
}

fn render_header(f: &mut Frame<'_>, area: Rect, frame: &ComputedFrame, app: &AppState) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);

    let left_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(cols[0]);

    let summary_line = Line::from(vec![
        Span::styled("NaOS top ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::raw(format!(
            "up {} ld:{:.2},{:.2},{:.2} T:{}({}R/{}S/{}Z)",
            fmt_uptime_ns(frame.uptime_ns),
            frame.load_avg[0],
            frame.load_avg[1],
            frame.load_avg[2],
            frame.tasks_total,
            frame.tasks_running,
            frame.tasks_sleeping,
            frame.tasks_zombie
        )),
    ]);
    f.render_widget(Paragraph::new(summary_line), left_rows[0]);

    if app.show_per_cpu && !frame.cpu_per_core.is_empty() {
        let lines: Vec<Line<'_>> = frame
            .cpu_per_core
            .iter()
            .take(left_rows[1].height as usize)
            .map(|c| {
                let busy = (100.0 - c.id_pct).clamp(0.0, 100.0);
                Line::from(format!(
                    "CPU{:02} {:5.1}% (us:{:4.1} sy:{:4.1} ir:{:4.1} sc:{:4.1} rq:{})",
                    c.cpu_id, busy, c.us_pct, c.sy_pct, c.ir_pct, c.sc_pct, c.runqueue_length
                ))
            })
            .collect();
        f.render_widget(Paragraph::new(lines), left_rows[1]);
    } else {
        let c = &frame.cpu_aggregate;
        let busy = (100.0 - c.id_pct).clamp(0.0, 100.0);
        let cpu_split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(1)])
            .split(left_rows[1]);
        let gauge = Gauge::default()
            .use_unicode(app.unicode)
            .gauge_style(Style::default().fg(Color::Green))
            .percent(busy.round() as u16)
            .label(format!(
                "CPU {:4.1}% | us:{:.1} sy:{:.1} ir:{:.1} sc:{:.1} id:{:.1}",
                busy, c.us_pct, c.sy_pct, c.ir_pct, c.sc_pct, c.id_pct
            ));
        f.render_widget(gauge, cpu_split[0]);
        let mut spark = Sparkline::default()
            .data(&app.cpu_history)
            .max(100)
            .style(Style::default().fg(Color::Yellow));
        if !app.unicode {
            spark = spark.bar_set(ASCII_BARS);
        }
        f.render_widget(spark, cpu_split[1]);
    }

    let m = &frame.memory;
    let used_pct = if m.total_bytes > 0 {
        ((m.used_bytes as f64 / m.total_bytes as f64) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    let right_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1), Constraint::Min(1)])
        .split(cols[1]);
    let mem_gauge = Gauge::default()
        .use_unicode(app.unicode)
        .gauge_style(Style::default().fg(Color::Blue))
        .percent(used_pct.round() as u16)
        .label(format!(
            "Mem {} / {} ({:.1}%)",
            fmt_bytes(m.used_bytes),
            fmt_bytes(m.total_bytes),
            used_pct
        ));
    f.render_widget(mem_gauge, right_rows[0]);
    f.render_widget(
        Paragraph::new(format!(
            "Free:{} Avail:{} Shr:{} Kern:{} DMA:{}",
            fmt_bytes(m.free_bytes),
            fmt_bytes(m.available_bytes),
            fmt_bytes(m.shared_bytes),
            fmt_bytes(m.kernel_bytes),
            fmt_bytes(m.dma_pinned_bytes)
        )),
        right_rows[1],
    );
    f.render_widget(
        Paragraph::new(format!(
            "IPC:{:.0}/s Flt:{:.0}/s COW:{:.0}/s TLB:{:.0}/s",
            frame.vm_rates.ipc_calls_per_sec,
            frame.vm_rates.page_faults_per_sec,
            frame.vm_rates.cow_faults_per_sec,
            frame.vm_rates.tlb_shootdowns_per_sec
        )),
        right_rows[2],
    );
}

fn render_tabs(f: &mut Frame<'_>, area: Rect, app: &AppState) {
    let titles: Vec<Line<'_>> = ActiveTab::ALL
        .iter()
        .map(|t| Line::from(format!(" {} ", t.title())))
        .collect();
    let tab_block = if app.unicode {
        Block::default().borders(Borders::BOTTOM)
    } else {
        Block::default()
            .borders(Borders::BOTTOM)
            .border_set(ASCII_BORDERS)
    };
    let tabs = Tabs::new(titles)
        .select(app.tab.index())
        .divider(if app.unicode { "│" } else { "|" })
        .style(Style::default().fg(Color::Gray))
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        )
        .block(tab_block);
    f.render_widget(tabs, area);
}

fn render_processes_tab(f: &mut Frame<'_>, area: Rect, frame: &ComputedFrame, app: &mut AppState) {
    if app.thread_mode {
        let header = Row::new([
            "PID", "TID", "S", "CPU", "NI", "AFF", "%CPU", "IPC/s", "TIME+", "WAIT", "NAME",
        ])
        .style(Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD));

        let rows: Vec<Row<'_>> = frame
            .threads
            .iter()
            .filter(|t| app.pid_filter.map(|pf| t.pid == pf).unwrap_or(true))
            .map(|t| {
                Row::new([
                    Cell::from(t.pid.to_string()),
                    Cell::from(t.tid.to_string()),
                    Cell::from(t.state.as_char().to_string()),
                    Cell::from(t.cpu_id.to_string()),
                    Cell::from(t.ni.to_string()),
                    Cell::from(fmt_affinity(t.affinity_mask)),
                    Cell::from(format!("{:5.1}", t.cpu_pct)),
                    Cell::from(format!("{:6.0}", t.ipc_per_sec)),
                    Cell::from(fmt_time_us(t.total_time_us)),
                    Cell::from(t.wait_reason.as_str()),
                    Cell::from(t.name.as_str()),
                ])
            })
            .collect();
        let widths = [
            Constraint::Length(6),
            Constraint::Length(6),
            Constraint::Length(2),
            Constraint::Length(4),
            Constraint::Length(4),
            Constraint::Length(6),
            Constraint::Length(6),
            Constraint::Length(7),
            Constraint::Length(9),
            Constraint::Length(10),
            Constraint::Min(12),
        ];
        let table = Table::new(rows, widths).header(header);
        f.render_widget(table, area);
        return;
    }

    let filtered = delta::filter_processes(&frame.processes, app.pid_filter, &app.keyword_filter);
    if !filtered.is_empty() && app.selected_row >= filtered.len() {
        app.selected_row = filtered.len() - 1;
    }
    let header = Row::new([
        "PID", "PPID", "S", "CPU", "NI", "AFF", "%CPU", "%MEM", "RSS", "IPC/s", "IO R/W", "WAIT",
        "COMMAND",
    ])
    .style(Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD));

    let rows: Vec<Row<'_>> = filtered
        .iter()
        .map(|p| {
            let cmd = if app.full_cmdline {
                p.cmdline.as_str()
            } else {
                p.name.as_str()
            };
            Row::new([
                Cell::from(p.pid.to_string()),
                Cell::from(p.ppid.to_string()),
                Cell::from(p.state.as_char().to_string()),
                Cell::from(p.cpu_id.to_string()),
                Cell::from(p.ni.to_string()),
                Cell::from(fmt_affinity(p.affinity_mask)),
                Cell::from(format!("{:5.1}", p.cpu_pct)),
                Cell::from(format!("{:4.1}", p.mem_pct)),
                Cell::from(fmt_bytes(p.rss_bytes)),
                Cell::from(format!("{:6.0}", p.ipc_per_sec)),
                Cell::from(fmt_rate_bps(p.io_read_bps + p.io_write_bps)),
                Cell::from(p.wait_reason.as_str()),
                Cell::from(cmd),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(5),
        Constraint::Length(5),
        Constraint::Length(2),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(5),
        Constraint::Length(6),
        Constraint::Length(5),
        Constraint::Length(7),
        Constraint::Length(7),
        Constraint::Length(8),
        Constraint::Length(9),
        Constraint::Min(10),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    let mut state = TableState::default();
    if !filtered.is_empty() {
        state.select(Some(app.selected_row));
    }
    f.render_stateful_widget(table, area, &mut state);
}

fn render_services_tab(f: &mut Frame<'_>, area: Rect, frame: &ComputedFrame, app: &AppState) {
    let header = Row::new(["URI", "PROTOCOL", "REV", "PUBID", "PID", "OWNER", "%CPU", "RSS"])
        .style(Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD));
    let kw = app.keyword_filter.trim().to_ascii_lowercase();
    let rows: Vec<Row<'_>> = frame
        .services
        .iter()
        .filter(|s| {
            kw.is_empty()
                || s.uri.to_ascii_lowercase().contains(&kw)
                || s.protocol_name.to_ascii_lowercase().contains(&kw)
                || s.owner_name.to_ascii_lowercase().contains(&kw)
        })
        .map(|s| {
            Row::new([
                Cell::from(s.uri.as_str()),
                Cell::from(s.protocol_name.as_str()),
                Cell::from(s.revision.to_string()),
                Cell::from(s.publication_id.to_string()),
                Cell::from(s.owner_pid.to_string()),
                Cell::from(s.owner_name.as_str()),
                Cell::from(format!("{:5.1}", s.owner_cpu_pct)),
                Cell::from(fmt_bytes(s.owner_rss_bytes)),
            ])
        })
        .collect();
    let widths = [
        Constraint::Percentage(34),
        Constraint::Percentage(22),
        Constraint::Length(4),
        Constraint::Length(6),
        Constraint::Length(5),
        Constraint::Length(12),
        Constraint::Length(6),
        Constraint::Length(8),
    ];
    f.render_widget(Table::new(rows, widths).header(header), area);
}

fn render_memory_tab(f: &mut Frame<'_>, area: Rect, frame: &ComputedFrame) {
    let split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(area);

    let buddy_hdr = Row::new(["ORDER", "FREE", "ALLOCS", "FREES", "FAIL"])
        .style(Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD));
    let buddy_rows: Vec<Row<'_>> = frame
        .buddy
        .iter()
        .map(|b| {
            Row::new([
                Cell::from(format!("2^{}", b.order)),
                Cell::from(b.free_blocks.to_string()),
                Cell::from(b.allocations.to_string()),
                Cell::from(b.frees.to_string()),
                Cell::from(b.failures.to_string()),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            buddy_rows,
            [
                Constraint::Length(6),
                Constraint::Length(7),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(6),
            ],
        )
        .header(buddy_hdr)
        .block(Block::default().title("Buddy Allocator").borders(Borders::ALL)),
        split[0],
    );

    let mut slabs = frame.slab_caches.clone();
    slabs.sort_by(|a, b| (b.active_objects * b.object_size).cmp(&(a.active_objects * a.object_size)));
    let slab_hdr = Row::new(["CACHE", "OBJSZ", "ACT/TOT", "SIZE", "ALLOCS", "FAIL"])
        .style(Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD));
    let slab_rows: Vec<Row<'_>> = slabs
        .iter()
        .map(|s| {
            Row::new([
                Cell::from(s.name.as_str()),
                Cell::from(s.object_size.to_string()),
                Cell::from(format!("{}/{}", s.active_objects, s.total_objects)),
                Cell::from(fmt_bytes(s.active_objects.saturating_mul(s.object_size))),
                Cell::from(s.allocations.to_string()),
                Cell::from(s.allocation_failures.to_string()),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            slab_rows,
            [
                Constraint::Min(14),
                Constraint::Length(6),
                Constraint::Length(11),
                Constraint::Length(8),
                Constraint::Length(10),
                Constraint::Length(5),
            ],
        )
        .header(slab_hdr)
        .block(Block::default().title("Slab Caches").borders(Borders::ALL)),
        split[1],
    );
}

fn render_io_tab(f: &mut Frame<'_>, area: Rect, frame: &ComputedFrame) {
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(34),
            Constraint::Percentage(33),
            Constraint::Percentage(33),
        ])
        .split(area);

    let mount_hdr = Row::new(["MOUNT", "FS", "R ops/s", "R B/s", "W ops/s", "W B/s", "HIT%", "ERR"])
        .style(Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD));
    let mount_rows: Vec<Row<'_>> = frame
        .mounts
        .iter()
        .map(|m| {
            Row::new([
                Cell::from(m.path.as_str()),
                Cell::from(m.fs_type.as_str()),
                Cell::from(format!("{:.1}", m.read_ops_per_sec)),
                Cell::from(fmt_rate_bps(m.read_bps)),
                Cell::from(format!("{:.1}", m.write_ops_per_sec)),
                Cell::from(fmt_rate_bps(m.write_bps)),
                Cell::from(format!("{:.1}%", m.cache_hit_pct)),
                Cell::from(m.errors.to_string()),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            mount_rows,
            [
                Constraint::Min(12),
                Constraint::Length(10),
                Constraint::Length(8),
                Constraint::Length(9),
                Constraint::Length(8),
                Constraint::Length(9),
                Constraint::Length(6),
                Constraint::Length(5),
            ],
        )
        .header(mount_hdr)
        .block(Block::default().title("VFS Mounts").borders(Borders::ALL)),
        split[0],
    );

    let blk_hdr = Row::new(["BLOCK DEV", "r/s", "w/s", "rB/s", "wB/s", "r_ms", "w_ms", "QD", "BUSY%"])
        .style(Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD));
    let blk_rows: Vec<Row<'_>> = frame
        .block_devices
        .iter()
        .map(|b| {
            Row::new([
                Cell::from(b.name.as_str()),
                Cell::from(format!("{:.1}", b.read_iops)),
                Cell::from(format!("{:.1}", b.write_iops)),
                Cell::from(fmt_rate_bps(b.read_bps)),
                Cell::from(fmt_rate_bps(b.write_bps)),
                Cell::from(format!("{:.2}", b.avg_read_ms)),
                Cell::from(format!("{:.2}", b.avg_write_ms)),
                Cell::from(b.queue_depth.to_string()),
                Cell::from(format!("{:.1}%", b.busy_pct)),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            blk_rows,
            [
                Constraint::Min(12),
                Constraint::Length(7),
                Constraint::Length(7),
                Constraint::Length(9),
                Constraint::Length(9),
                Constraint::Length(7),
                Constraint::Length(7),
                Constraint::Length(4),
                Constraint::Length(6),
            ],
        )
        .header(blk_hdr)
        .block(Block::default().title("Block Devices").borders(Borders::ALL)),
        split[1],
    );

    let net_hdr = Row::new(["NET DEV", "MAC", "LINK", "RX p/s", "RX B/s", "TX p/s", "TX B/s", "DROP"])
        .style(Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD));
    let net_rows: Vec<Row<'_>> = frame
        .net_devices
        .iter()
        .map(|n| {
            Row::new([
                Cell::from(n.name.as_str()),
                Cell::from(fmt_mac(&n.mac)),
                Cell::from(if n.link_up { "UP" } else { "DOWN" }),
                Cell::from(format!("{:.1}", n.rx_pps)),
                Cell::from(fmt_rate_bps(n.rx_bps)),
                Cell::from(format!("{:.1}", n.tx_pps)),
                Cell::from(fmt_rate_bps(n.tx_bps)),
                Cell::from((n.rx_drops + n.tx_drops).to_string()),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            net_rows,
            [
                Constraint::Length(10),
                Constraint::Length(18),
                Constraint::Length(5),
                Constraint::Length(8),
                Constraint::Length(9),
                Constraint::Length(8),
                Constraint::Length(9),
                Constraint::Length(6),
            ],
        )
        .header(net_hdr)
        .block(Block::default().title("Network Devices").borders(Borders::ALL)),
        split[2],
    );
}

fn render_hotspots_tab(f: &mut Frame<'_>, area: Rect, frame: &ComputedFrame, app: &AppState) {
    let title = match app.profiled_pid {
        Some(pid) => format!("Hotspots (perf top) - Profiling PID {pid} [f: stop]"),
        None => "Hotspots (perf top) - Select a PID in Processes tab and press 'f' to profile".into(),
    };
    let hdr = Row::new(["%OVERHEAD", "SAMPLES", "MODULE", "ADDRESS", "SYMBOL"])
        .style(Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD));
    let rows: Vec<Row<'_>> = frame
        .hotspots
        .iter()
        .map(|h| {
            Row::new([
                Cell::from(format!("{:6.2}%", h.pct)),
                Cell::from(h.samples.to_string()),
                Cell::from(h.module.as_str()),
                Cell::from(format!("0x{:016x}", h.pc)),
                Cell::from(h.symbol.as_str()),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(10),
                Constraint::Length(8),
                Constraint::Length(14),
                Constraint::Length(18),
                Constraint::Min(20),
            ],
        )
        .header(hdr)
        .block(Block::default().title(title).borders(Borders::ALL)),
        area,
    );
}

fn render_footer(f: &mut Frame<'_>, area: Rect, app: &AppState) {
    let help = format!(
        "Tab:View 1:CPUs H:Threads c:Cmd P/M/I/D/T:Sort({}) /:Filter k:Kill r:Nice a:Aff f:Prof q:Quit",
        app.sort_key.label()
    );
    let text = if app.status_message.is_empty() {
        help
    } else {
        format!("{} | {}", app.status_message, help)
    };
    f.render_widget(
        Paragraph::new(text).style(Style::default().fg(Color::Black).bg(Color::Gray)),
        area,
    );
}

fn render_prompt(f: &mut Frame<'_>, area: Rect, mode: &PromptMode, input: &str) {
    let w = area.width.min(54);
    let h = 3u16;
    let popup = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    let title = match mode {
        PromptMode::Filter => "Filter keyword (Enter to apply, Esc to cancel)".into(),
        PromptMode::Kill { pid } => format!("Signal PID {pid} (15=TERM, 9=KILL)"),
        PromptMode::Renice { pid } => format!("Set nice for PID {pid} (-20..19)"),
        PromptMode::Affinity { pid } => format!("Set CPU affinity hex mask for PID {pid} (e.g. 0x1)"),
    };
    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(format!("> {input}_"))
            .block(Block::default().title(title).borders(Borders::ALL))
            .style(Style::default().fg(Color::Yellow)),
        popup,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use naos_obs::MockTelemetrySource;

    #[test]
    fn renders_all_five_tabs_without_panic() {
        let mut mock = MockTelemetrySource::new();
        let mut engine = DeltaEngine::new();
        let _ = engine.push(mock.sample(true).unwrap());
        let frame = engine.push(mock.sample(true).unwrap());

        let backend = AnsiBackend::new(Vec::<u8>::new(), 120, 32);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = AppState::new(None, false);
        app.push_cpu_history(28.0);

        for tab in ActiveTab::ALL {
            app.tab = tab;
            terminal.draw(|f| render(f, &frame, &mut app)).unwrap();
        }
        let output = String::from_utf8(terminal.backend().writer().clone()).unwrap();
        assert!(output.contains("NaOS top"));
        assert!(output.contains("vfsd"));
    }
}
