//! Pure-ANSI `ratatui::backend::Backend` over any `std::io::Write`.

use std::io::{self, Write};

use ratatui::backend::{Backend, ClearType, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalCapabilities {
    pub unicode_box_drawing: bool,
}

impl TerminalCapabilities {
    pub fn detect() -> Self {
        if let Ok(val) = std::env::var("NAOS_TUI_UNICODE") {
            let v = val.trim().to_ascii_lowercase();
            if matches!(v.as_str(), "1" | "true" | "yes" | "on") {
                return Self {
                    unicode_box_drawing: true,
                };
            }
            if matches!(v.as_str(), "0" | "false" | "no" | "off") {
                return Self {
                    unicode_box_drawing: false,
                };
            }
        }
        let term = std::env::var("TERM").unwrap_or_default().to_ascii_lowercase();
        if term.is_empty()
            || matches!(
                term.as_str(),
                "dumb" | "vt100" | "vt102" | "ansi" | "naos" | "naos-console"
            )
        {
            return Self {
                unicode_box_drawing: false,
            };
        }
        let locale = std::env::var("LC_ALL")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("LC_CTYPE").ok().filter(|s| !s.is_empty()))
            .or_else(|| std::env::var("LANG").ok().filter(|s| !s.is_empty()))
            .unwrap_or_default()
            .to_ascii_lowercase();
        Self {
            unicode_box_drawing: locale.contains("utf-8") || locale.contains("utf8"),
        }
    }
}

pub struct AnsiBackend<W: Write> {
    writer: W,
    size: Size,
    cursor: Position,
    caps: TerminalCapabilities,
}

impl<W: Write> AnsiBackend<W> {
    pub fn new(writer: W, width: u16, height: u16) -> Self {
        Self::with_capabilities(writer, width, height, TerminalCapabilities::detect())
    }

    pub fn with_capabilities(
        writer: W,
        width: u16,
        height: u16,
        caps: TerminalCapabilities,
    ) -> Self {
        Self {
            writer,
            size: Size::new(width.max(1), height.max(1)),
            cursor: Position::new(0, 0),
            caps,
        }
    }

    pub fn capabilities(&self) -> TerminalCapabilities {
        self.caps
    }

    pub fn set_size(&mut self, width: u16, height: u16) {
        self.size = Size::new(width.max(1), height.max(1));
    }

    pub fn writer(&self) -> &W {
        &self.writer
    }

    pub fn writer_mut(&mut self) -> &mut W {
        &mut self.writer
    }

    pub fn into_inner(self) -> W {
        self.writer
    }
}

fn write_fg(out: &mut Vec<u8>, color: Color) {
    match color {
        Color::Reset => out.extend_from_slice(b";39"),
        Color::Black => out.extend_from_slice(b";30"),
        Color::Red => out.extend_from_slice(b";31"),
        Color::Green => out.extend_from_slice(b";32"),
        Color::Yellow => out.extend_from_slice(b";33"),
        Color::Blue => out.extend_from_slice(b";34"),
        Color::Magenta => out.extend_from_slice(b";35"),
        Color::Cyan => out.extend_from_slice(b";36"),
        Color::Gray => out.extend_from_slice(b";37"),
        Color::DarkGray => out.extend_from_slice(b";90"),
        Color::LightRed => out.extend_from_slice(b";91"),
        Color::LightGreen => out.extend_from_slice(b";92"),
        Color::LightYellow => out.extend_from_slice(b";93"),
        Color::LightBlue => out.extend_from_slice(b";94"),
        Color::LightMagenta => out.extend_from_slice(b";95"),
        Color::LightCyan => out.extend_from_slice(b";96"),
        Color::White => out.extend_from_slice(b";97"),
        Color::Indexed(i) => {
            let _ = write!(out, ";38;5;{i}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(out, ";38;2;{r};{g};{b}");
        }
    }
}

fn write_bg(out: &mut Vec<u8>, color: Color) {
    match color {
        Color::Reset => out.extend_from_slice(b";49"),
        Color::Black => out.extend_from_slice(b";40"),
        Color::Red => out.extend_from_slice(b";41"),
        Color::Green => out.extend_from_slice(b";42"),
        Color::Yellow => out.extend_from_slice(b";43"),
        Color::Blue => out.extend_from_slice(b";44"),
        Color::Magenta => out.extend_from_slice(b";45"),
        Color::Cyan => out.extend_from_slice(b";46"),
        Color::Gray => out.extend_from_slice(b";47"),
        Color::DarkGray => out.extend_from_slice(b";100"),
        Color::LightRed => out.extend_from_slice(b";101"),
        Color::LightGreen => out.extend_from_slice(b";102"),
        Color::LightYellow => out.extend_from_slice(b";103"),
        Color::LightBlue => out.extend_from_slice(b";104"),
        Color::LightMagenta => out.extend_from_slice(b";105"),
        Color::LightCyan => out.extend_from_slice(b";106"),
        Color::White => out.extend_from_slice(b";107"),
        Color::Indexed(i) => {
            let _ = write!(out, ";48;5;{i}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(out, ";48;2;{r};{g};{b}");
        }
    }
}

fn write_style(out: &mut Vec<u8>, fg: Color, bg: Color, modifier: Modifier) {
    out.extend_from_slice(b"\x1b[0");
    if modifier.contains(Modifier::BOLD) {
        out.extend_from_slice(b";1");
    }
    if modifier.contains(Modifier::DIM) {
        out.extend_from_slice(b";2");
    }
    if modifier.contains(Modifier::ITALIC) {
        out.extend_from_slice(b";3");
    }
    if modifier.contains(Modifier::UNDERLINED) {
        out.extend_from_slice(b";4");
    }
    if modifier.contains(Modifier::REVERSED) {
        out.extend_from_slice(b";7");
    }
    if fg != Color::Reset {
        write_fg(out, fg);
    }
    if bg != Color::Reset {
        write_bg(out, bg);
    }
    out.push(b'm');
}

fn normalize_symbol(sym: &str) -> &str {
    if sym.is_ascii() {
        return sym;
    }
    match sym {
        "─" | "━" | "═" => "-",
        "│" | "┃" | "║" => "|",
        "┌" | "┐" | "└" | "┘" | "├" | "┤" | "┬" | "┴" | "┼" | "╭" | "╮" | "╰" | "╯"
        | "┏" | "┓" | "┗" | "┛" | "╔" | "╗" | "╚" | "╝" => "+",
        "█" | "▉" | "▊" | "▋" | "▓" => "#",
        "▌" | "▍" | "▒" => "=",
        "▎" | "▏" | "░" => ".",
        "▇" | "▆" => "#",
        "▅" | "▄" => "=",
        "▃" | "▂" => "-",
        "▁" => ".",
        "•" | "·" => "*",
        "…" => ".",
        _ => "?",
    }
}

impl<W: Write> Backend for AnsiBackend<W> {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut buf = Vec::with_capacity(4096);
        let mut last_pos: Option<(u16, u16)> = None;
        let mut last_fg = Color::Reset;
        let mut last_bg = Color::Reset;
        let mut last_mod = Modifier::empty();
        let mut style_initialized = false;

        for (x, y, cell) in content {
            let need_move = match last_pos {
                Some((lx, ly)) => ly != y || lx.saturating_add(1) != x,
                None => true,
            };
            if need_move {
                let _ = write!(buf, "\x1b[{};{}H", y + 1, x + 1);
            }
            let (sym, fg, bg, modifier) = if self.caps.unicode_box_drawing {
                (cell.symbol(), cell.fg, cell.bg, cell.modifier)
            } else if cell.symbol() == "█" && cell.fg != Color::Reset {
                (" ", Color::Reset, cell.fg, cell.modifier)
            } else {
                (
                    normalize_symbol(cell.symbol()),
                    cell.fg,
                    cell.bg,
                    cell.modifier,
                )
            };
            if !style_initialized || fg != last_fg || bg != last_bg || modifier != last_mod {
                write_style(&mut buf, fg, bg, modifier);
                last_fg = fg;
                last_bg = bg;
                last_mod = modifier;
                style_initialized = true;
            }
            buf.extend_from_slice(sym.as_bytes());
            last_pos = Some((x, y));
        }

        if style_initialized {
            buf.extend_from_slice(b"\x1b[0m");
        }
        self.writer.write_all(&buf)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.writer.write_all(b"\x1b[?25l")
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.writer.write_all(b"\x1b[?25h")
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(self.cursor)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let pos = position.into();
        self.cursor = pos;
        write!(self.writer, "\x1b[{};{}H", pos.y + 1, pos.x + 1)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.writer.write_all(b"\x1b[2J\x1b[H")
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        match clear_type {
            ClearType::All => self.writer.write_all(b"\x1b[2J\x1b[H"),
            ClearType::AfterCursor => self.writer.write_all(b"\x1b[J"),
            ClearType::BeforeCursor => self.writer.write_all(b"\x1b[1J"),
            ClearType::CurrentLine => self.writer.write_all(b"\x1b[2K"),
            ClearType::UntilNewLine => self.writer.write_all(b"\x1b[K"),
        }
    }

    fn size(&self) -> io::Result<Size> {
        Ok(self.size)
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        Ok(WindowSize {
            columns_rows: self.size,
            pixels: Size::new(0, 0),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::widgets::{Block, Borders, Paragraph};

    #[test]
    fn ansi_backend_renders_ratatui_frame() {
        let backend = AnsiBackend::new(Vec::<u8>::new(), 40, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let p = Paragraph::new("NaOS Top").block(Block::default().borders(Borders::ALL));
                frame.render_widget(p, frame.area());
            })
            .unwrap();
        let output = String::from_utf8(terminal.backend().writer().clone()).unwrap();
        assert!(output.contains("NaOS"));
        assert!(output.contains("Top"));
        assert!(output.contains("\x1b["));
    }
}
