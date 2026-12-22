//! Lightweight incremental ANSI / CSI keyboard parser.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyEvent {
    Char(char),
    Up,
    Down,
    Left,
    Right,
    Tab,
    BackTab,
    Enter,
    Backspace,
    Esc,
    PageUp,
    PageDown,
    Home,
    End,
    CtrlC,
}

#[derive(Default)]
pub struct KeyParser {
    buf: Vec<u8>,
}

impl KeyParser {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<KeyEvent> {
        self.buf.extend_from_slice(bytes);
        let mut events = Vec::new();
        while !self.buf.is_empty() {
            match self.buf[0] {
                0x03 => {
                    self.buf.remove(0);
                    events.push(KeyEvent::CtrlC);
                }
                b'\r' | b'\n' => {
                    self.buf.remove(0);
                    events.push(KeyEvent::Enter);
                }
                b'\t' => {
                    self.buf.remove(0);
                    events.push(KeyEvent::Tab);
                }
                0x7f | 0x08 => {
                    self.buf.remove(0);
                    events.push(KeyEvent::Backspace);
                }
                0x1b => {
                    if self.buf.len() == 1 {
                        self.buf.remove(0);
                        events.push(KeyEvent::Esc);
                        break;
                    }
                    if self.buf[1] == b'[' {
                        if self.buf.len() < 3 {
                            break;
                        }
                        let consumed = match self.buf[2] {
                            b'A' => {
                                events.push(KeyEvent::Up);
                                3
                            }
                            b'B' => {
                                events.push(KeyEvent::Down);
                                3
                            }
                            b'C' => {
                                events.push(KeyEvent::Right);
                                3
                            }
                            b'D' => {
                                events.push(KeyEvent::Left);
                                3
                            }
                            b'H' => {
                                events.push(KeyEvent::Home);
                                3
                            }
                            b'F' => {
                                events.push(KeyEvent::End);
                                3
                            }
                            b'Z' => {
                                events.push(KeyEvent::BackTab);
                                3
                            }
                            b'5' | b'6' => {
                                if self.buf.len() < 4 {
                                    break;
                                }
                                if self.buf[3] == b'~' {
                                    events.push(if self.buf[2] == b'5' {
                                        KeyEvent::PageUp
                                    } else {
                                        KeyEvent::PageDown
                                    });
                                    4
                                } else {
                                    3
                                }
                            }
                            _ => 3,
                        };
                        self.buf.drain(..consumed);
                    } else {
                        self.buf.remove(0);
                        events.push(KeyEvent::Esc);
                    }
                }
                b if b >= 0x20 && b < 0x7f => {
                    self.buf.remove(0);
                    events.push(KeyEvent::Char(b as char));
                }
                _ => {
                    self.buf.remove(0);
                }
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_arrows_tab_and_chars() {
        let mut p = KeyParser::new();
        let evs = p.push_bytes(b"q\x1b[A\x1b[B\x1b[Z\x1b[5~\x03");
        assert_eq!(
            evs,
            vec![
                KeyEvent::Char('q'),
                KeyEvent::Up,
                KeyEvent::Down,
                KeyEvent::BackTab,
                KeyEvent::PageUp,
                KeyEvent::CtrlC,
            ]
        );
    }
}
