//! Ghostty/iTerm2-compatible terminal keyboard, mouse, and focus sequence encoder.
//!
//! Translates logical key, focus, and pointer events into VT/xterm/Kitty escape sequences
//! based on the active `alacritty_terminal::term::TermMode` flags.

use alacritty_terminal::term::TermMode;

/// Modifier bitmask carried by keyboard and mouse events routed to a PTY.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TerminalModifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    pub super_key: bool,
}

impl TerminalModifiers {
    /// Parses canonical lowercase modifier names (`"shift"`, `"alt"`, `"ctrl"`, `"cmd"`).
    #[must_use]
    pub fn from_names(mods: &[String]) -> Self {
        let mut out = Self::default();
        for m in mods {
            match m.to_ascii_lowercase().as_str() {
                "shift" => out.shift = true,
                "alt" | "opt" | "option" | "meta" => out.alt = true,
                "ctrl" | "control" => out.ctrl = true,
                "cmd" | "super" | "command" | "meta_super" => out.super_key = true,
                _ => {}
            }
        }
        out
    }

    #[must_use]
    pub const fn any(self) -> bool {
        self.shift || self.alt || self.ctrl || self.super_key
    }

    /// Kitty / xterm CSI modifier parameter (`1 + bitmask`, where `1` = unmodified).
    #[must_use]
    pub const fn csi_param(self) -> u8 {
        let bits = (self.shift as u8)
            | ((self.alt as u8) << 1)
            | ((self.ctrl as u8) << 2)
            | ((self.super_key as u8) << 3);
        1 + bits
    }

    /// Xterm mouse protocol modifier bits (`Shift = 4`, `Alt/Meta = 8`, `Ctrl = 16`).
    #[must_use]
    pub const fn mouse_bits(self) -> u8 {
        let mut bits = 0u8;
        if self.shift {
            bits |= 4;
        }
        if self.alt {
            bits |= 8;
        }
        if self.ctrl {
            bits |= 16;
        }
        bits
    }
}

/// Key event lifecycle kind for Kitty keyboard protocol `REPORT_EVENT_TYPES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TerminalKeyEventKind {
    #[default]
    Press,
    Repeat,
    Release,
}

/// Canonical terminal key identity independent of OS key codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalKey {
    Enter,
    Tab,
    Backspace,
    Escape,
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    /// Function key `F1`..=`F12`.
    F(u8),
    /// Character key with unshifted base scalar, optional shifted variant, and optional emitted text.
    Char {
        base: char,
        shifted: Option<char>,
        text: Option<char>,
    },
}

impl TerminalKey {
    /// Parses a normalized key name (as carried by `InjectEvent::KeyTap`/`KeyDown`/`KeyUp`)
    /// into a [`TerminalKey`].
    #[must_use]
    pub fn from_name(name: &str, shift: bool) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "enter" | "return" => Some(Self::Enter),
            "tab" => Some(Self::Tab),
            "backspace" => Some(Self::Backspace),
            "escape" | "esc" => Some(Self::Escape),
            "insert" | "help" => Some(Self::Insert),
            "delete" | "forwarddelete" => Some(Self::Delete),
            "home" => Some(Self::Home),
            "end" => Some(Self::End),
            "pageup" => Some(Self::PageUp),
            "pagedown" => Some(Self::PageDown),
            "arrowup" | "up" => Some(Self::ArrowUp),
            "arrowdown" | "down" => Some(Self::ArrowDown),
            "arrowleft" | "left" => Some(Self::ArrowLeft),
            "arrowright" | "right" => Some(Self::ArrowRight),
            "space" => Some(Self::Char {
                base: ' ',
                shifted: None,
                text: Some(' '),
            }),
            "f1" => Some(Self::F(1)),
            "f2" => Some(Self::F(2)),
            "f3" => Some(Self::F(3)),
            "f4" => Some(Self::F(4)),
            "f5" => Some(Self::F(5)),
            "f6" => Some(Self::F(6)),
            "f7" => Some(Self::F(7)),
            "f8" => Some(Self::F(8)),
            "f9" => Some(Self::F(9)),
            "f10" => Some(Self::F(10)),
            "f11" => Some(Self::F(11)),
            "f12" => Some(Self::F(12)),
            _ => {
                let mut chars = name.chars();
                let ch = chars.next()?;
                if chars.next().is_some() || is_appkit_function_pua(ch) {
                    return None;
                }
                let base = if ch.is_ascii_uppercase() {
                    ch.to_ascii_lowercase()
                } else {
                    ch
                };
                let shifted = if base.is_ascii_lowercase() {
                    Some(base.to_ascii_uppercase())
                } else if ch != base {
                    Some(ch)
                } else {
                    None
                };
                let text = if shift {
                    shifted.or(Some(ch))
                } else {
                    Some(ch)
                };
                Some(Self::Char {
                    base,
                    shifted,
                    text,
                })
            }
        }
    }
}

/// Returns `true` when `ch` lies in Apple AppKit's Private Use Area range for function keys
/// (`U+F700..=U+F8FF`), which MUST NEVER be forwarded as raw UTF-8 text to a PTY.
#[must_use]
pub const fn is_appkit_function_pua(ch: char) -> bool {
    let cp = ch as u32;
    cp >= 0xF700 && cp <= 0xF8FF
}

fn format_csi_u(
    codepoint: u32,
    shifted_cp: Option<u32>,
    mods: TerminalModifiers,
    kind: TerminalKeyEventKind,
    text_cp: Option<u32>,
    mode: TermMode,
) -> Vec<u8> {
    let kitty_events = mode.contains(TermMode::REPORT_EVENT_TYPES);
    let kitty_alternates = mode.contains(TermMode::REPORT_ALTERNATE_KEYS);
    let kitty_text = mode.contains(TermMode::REPORT_ASSOCIATED_TEXT);

    let mut out = format!("\x1b[{codepoint}");
    if kitty_alternates && mods.shift {
        if let Some(s) = shifted_cp.filter(|&s| s != codepoint) {
            out.push(':');
            out.push_str(&s.to_string());
        }
    }

    let mod_param = mods.csi_param();
    let event_suffix = if kitty_events && kind != TerminalKeyEventKind::Press {
        Some(match kind {
            TerminalKeyEventKind::Press => 1u8,
            TerminalKeyEventKind::Repeat => 2u8,
            TerminalKeyEventKind::Release => 3u8,
        })
    } else {
        None
    };
    let assoc_text = if kitty_text && kind != TerminalKeyEventKind::Release {
        text_cp.filter(|&cp| cp >= 0x20)
    } else {
        None
    };

    if mod_param > 1 || event_suffix.is_some() || assoc_text.is_some() {
        out.push(';');
        out.push_str(&mod_param.to_string());
        if let Some(ev) = event_suffix {
            out.push(':');
            out.push_str(&ev.to_string());
        }
        if let Some(cp) = assoc_text {
            out.push(';');
            out.push_str(&cp.to_string());
        }
    }
    out.push('u');
    out.into_bytes()
}

fn format_csi_tilde(
    num: u8,
    mods: TerminalModifiers,
    kind: TerminalKeyEventKind,
    mode: TermMode,
) -> Vec<u8> {
    let kitty_events = mode.contains(TermMode::REPORT_EVENT_TYPES);
    let mod_param = mods.csi_param();
    let event_suffix = if kitty_events && kind != TerminalKeyEventKind::Press {
        Some(match kind {
            TerminalKeyEventKind::Press => 1u8,
            TerminalKeyEventKind::Repeat => 2u8,
            TerminalKeyEventKind::Release => 3u8,
        })
    } else {
        None
    };
    if let Some(ev) = event_suffix {
        format!("\x1b[{num};{mod_param}:{ev}~").into_bytes()
    } else if mod_param > 1 {
        format!("\x1b[{num};{mod_param}~").into_bytes()
    } else {
        format!("\x1b[{num}~").into_bytes()
    }
}

fn format_csi_letter(
    letter: char,
    ss3_when_plain: bool,
    mods: TerminalModifiers,
    kind: TerminalKeyEventKind,
    mode: TermMode,
) -> Vec<u8> {
    let kitty_events = mode.contains(TermMode::REPORT_EVENT_TYPES);
    let mod_param = mods.csi_param();
    let event_suffix = if kitty_events && kind != TerminalKeyEventKind::Press {
        Some(match kind {
            TerminalKeyEventKind::Press => 1u8,
            TerminalKeyEventKind::Repeat => 2u8,
            TerminalKeyEventKind::Release => 3u8,
        })
    } else {
        None
    };
    if let Some(ev) = event_suffix {
        format!("\x1b[1;{mod_param}:{ev}{letter}").into_bytes()
    } else if mod_param > 1 {
        format!("\x1b[1;{mod_param}{letter}").into_bytes()
    } else if ss3_when_plain {
        format!("\x1bO{letter}").into_bytes()
    } else {
        format!("\x1b[{letter}").into_bytes()
    }
}

/// Maps a base ASCII character to its legacy `Ctrl+<char>` control byte (`0x00..=0x1f`, `0x7f`).
#[must_use]
fn legacy_ctrl_byte(base: char) -> Option<u8> {
    match base {
        ' ' | '@' | '2' => Some(0x00),
        'a'..='z' => Some((base as u8) - b'a' + 1),
        'A'..='Z' => Some((base as u8) - b'A' + 1),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '/' | '7' => Some(0x1f),
        '?' | '8' => Some(0x7f),
        _ => None,
    }
}

/// Encodes a logical key event into PTY bytes respecting `TermMode` (Kitty keyboard protocol,
/// `DECCKM` application cursor mode `?1h`, and Ghostty/iTerm2-compatible legacy xterm sequences).
#[must_use]
pub fn encode_key_event(
    key: TerminalKey,
    mods: TerminalModifiers,
    kind: TerminalKeyEventKind,
    mode: TermMode,
) -> Option<Vec<u8>> {
    let kitty_disambiguate = mode.contains(TermMode::DISAMBIGUATE_ESC_CODES);
    let kitty_events = mode.contains(TermMode::REPORT_EVENT_TYPES);
    let kitty_all = mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);

    if kind == TerminalKeyEventKind::Release && !kitty_events {
        return None;
    }

    match key {
        TerminalKey::Enter => {
            if !mods.any() {
                if kitty_all {
                    Some(format_csi_u(13, None, mods, kind, None, mode))
                } else if kind == TerminalKeyEventKind::Release {
                    None
                } else {
                    Some(b"\r".to_vec())
                }
            } else if kitty_disambiguate || kitty_all {
                Some(format_csi_u(13, None, mods, kind, None, mode))
            } else if kind == TerminalKeyEventKind::Release {
                None
            } else if mods.ctrl {
                Some(format_csi_u(
                    13,
                    None,
                    mods,
                    TerminalKeyEventKind::Press,
                    None,
                    TermMode::empty(),
                ))
            } else {
                // Shift+Enter and Alt/Option+Enter send ESC+CR in legacy mode so Claude Code,
                // Codex, and agy insert a newline instead of submitting.
                Some(b"\x1b\r".to_vec())
            }
        }
        TerminalKey::Tab => {
            if !mods.any() {
                if kitty_all {
                    Some(format_csi_u(9, None, mods, kind, None, mode))
                } else if kind == TerminalKeyEventKind::Release {
                    None
                } else {
                    Some(b"\t".to_vec())
                }
            } else if mods.shift && !mods.alt && !mods.ctrl && !mods.super_key {
                if kitty_all {
                    Some(format_csi_u(9, None, mods, kind, None, mode))
                } else if kind == TerminalKeyEventKind::Release {
                    None
                } else {
                    Some(b"\x1b[Z".to_vec())
                }
            } else if kitty_disambiguate || kitty_all {
                Some(format_csi_u(9, None, mods, kind, None, mode))
            } else if kind == TerminalKeyEventKind::Release {
                None
            } else if mods.ctrl {
                Some(format_csi_u(
                    9,
                    None,
                    mods,
                    TerminalKeyEventKind::Press,
                    None,
                    TermMode::empty(),
                ))
            } else {
                Some(b"\x1b\t".to_vec())
            }
        }
        TerminalKey::Backspace => {
            if !mods.any() {
                if kitty_all {
                    Some(format_csi_u(127, None, mods, kind, None, mode))
                } else if kind == TerminalKeyEventKind::Release {
                    None
                } else {
                    Some(vec![0x7f])
                }
            } else if kitty_disambiguate || kitty_all {
                Some(format_csi_u(127, None, mods, kind, None, mode))
            } else if kind == TerminalKeyEventKind::Release {
                None
            } else if mods.alt && mods.ctrl {
                Some(vec![0x1b, 0x08])
            } else if mods.alt {
                Some(vec![0x1b, 0x7f])
            } else if mods.ctrl {
                Some(vec![0x08])
            } else {
                Some(vec![0x7f])
            }
        }
        TerminalKey::Escape => {
            if kitty_disambiguate || kitty_all {
                Some(format_csi_u(27, None, mods, kind, None, mode))
            } else if kind == TerminalKeyEventKind::Release {
                None
            } else if mods.alt {
                Some(vec![0x1b, 0x1b])
            } else {
                Some(vec![0x1b])
            }
        }
        TerminalKey::ArrowUp => Some(format_csi_letter(
            'A',
            mode.contains(TermMode::APP_CURSOR),
            mods,
            kind,
            mode,
        )),
        TerminalKey::ArrowDown => Some(format_csi_letter(
            'B',
            mode.contains(TermMode::APP_CURSOR),
            mods,
            kind,
            mode,
        )),
        TerminalKey::ArrowRight => Some(format_csi_letter(
            'C',
            mode.contains(TermMode::APP_CURSOR),
            mods,
            kind,
            mode,
        )),
        TerminalKey::ArrowLeft => Some(format_csi_letter(
            'D',
            mode.contains(TermMode::APP_CURSOR),
            mods,
            kind,
            mode,
        )),
        TerminalKey::Home => Some(format_csi_letter(
            'H',
            mode.contains(TermMode::APP_CURSOR),
            mods,
            kind,
            mode,
        )),
        TerminalKey::End => Some(format_csi_letter(
            'F',
            mode.contains(TermMode::APP_CURSOR),
            mods,
            kind,
            mode,
        )),
        TerminalKey::Insert => Some(format_csi_tilde(2, mods, kind, mode)),
        TerminalKey::Delete => Some(format_csi_tilde(3, mods, kind, mode)),
        TerminalKey::PageUp => Some(format_csi_tilde(5, mods, kind, mode)),
        TerminalKey::PageDown => Some(format_csi_tilde(6, mods, kind, mode)),
        TerminalKey::F(n) => match n {
            1 => Some(format_csi_letter('P', true, mods, kind, mode)),
            2 => Some(format_csi_letter('Q', true, mods, kind, mode)),
            3 => Some(format_csi_letter('R', true, mods, kind, mode)),
            4 => Some(format_csi_letter('S', true, mods, kind, mode)),
            5 => Some(format_csi_tilde(15, mods, kind, mode)),
            6 => Some(format_csi_tilde(17, mods, kind, mode)),
            7 => Some(format_csi_tilde(18, mods, kind, mode)),
            8 => Some(format_csi_tilde(19, mods, kind, mode)),
            9 => Some(format_csi_tilde(20, mods, kind, mode)),
            10 => Some(format_csi_tilde(21, mods, kind, mode)),
            11 => Some(format_csi_tilde(23, mods, kind, mode)),
            12 => Some(format_csi_tilde(24, mods, kind, mode)),
            _ => None,
        },
        TerminalKey::Char {
            base,
            shifted,
            text,
        } => {
            if is_appkit_function_pua(base) {
                return None;
            }
            let effective = text.unwrap_or_else(|| {
                if mods.shift {
                    shifted.unwrap_or_else(|| base.to_ascii_uppercase())
                } else {
                    base
                }
            });
            let use_kitty = kitty_all
                || (kitty_disambiguate && (mods.ctrl || mods.alt || mods.super_key));
            if use_kitty {
                return Some(format_csi_u(
                    u32::from(base),
                    shifted.map(u32::from),
                    mods,
                    kind,
                    Some(u32::from(effective)),
                    mode,
                ));
            }
            if kind == TerminalKeyEventKind::Release {
                return None;
            }
            if mods.ctrl {
                let ctrl_byte = legacy_ctrl_byte(base)?;
                let mut out = Vec::with_capacity(2);
                if mods.alt {
                    out.push(0x1b);
                }
                out.push(ctrl_byte);
                return Some(out);
            }
            if mods.alt {
                let mut buf = [0u8; 4];
                let s = effective.encode_utf8(&mut buf);
                let mut out = Vec::with_capacity(1 + s.len());
                out.push(0x1b);
                out.extend_from_slice(s.as_bytes());
                return Some(out);
            }
            let mut buf = [0u8; 4];
            Some(effective.encode_utf8(&mut buf).as_bytes().to_vec())
        }
    }
}

/// Encodes terminal window focus gain/loss (`?1004h` `TermMode::FOCUS_IN_OUT`).
#[must_use]
pub const fn encode_focus_event(focused: bool, mode: TermMode) -> Option<&'static [u8]> {
    if !mode.contains(TermMode::FOCUS_IN_OUT) {
        return None;
    }
    if focused {
        Some(b"\x1b[I")
    } else {
        Some(b"\x1b[O")
    }
}

/// Mouse button kinds encoded into VT100 (`?1000`/`?1002`/`?1003`/`?1006` SGR) mouse reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalMouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    /// Hover motion with no mouse button pressed (`?1003h` `MOUSE_MOTION`).
    None,
}

/// Mouse press/release/motion transitions encoded into VT100 mouse reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalMouseAction {
    Press,
    Release,
    Move,
}

/// Encodes a mouse press, release, drag, hover, or wheel event at 0-based grid `(col_0, row_0)`
/// respecting `TermMode` (`?1000`, `?1002`, `?1003`, `?1006`) and modifier bits (`Shift`/`Alt`/`Ctrl`).
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn encode_mouse_event(
    button: TerminalMouseButton,
    action: TerminalMouseAction,
    mods: TerminalModifiers,
    col_0: u16,
    row_0: u16,
    cols: u16,
    rows: u16,
    mode: TermMode,
) -> Option<Vec<u8>> {
    if !mode.intersects(TermMode::MOUSE_MODE) {
        return None;
    }
    match action {
        TerminalMouseAction::Move => match button {
            TerminalMouseButton::None => {
                if !mode.contains(TermMode::MOUSE_MOTION) {
                    return None;
                }
            }
            TerminalMouseButton::Left
            | TerminalMouseButton::Middle
            | TerminalMouseButton::Right => {
                if !mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) {
                    return None;
                }
            }
            TerminalMouseButton::WheelUp | TerminalMouseButton::WheelDown => return None,
        },
        TerminalMouseAction::Press | TerminalMouseAction::Release => {
            if matches!(button, TerminalMouseButton::None) {
                return None;
            }
        }
    }

    let col_1 = col_0.min(cols.saturating_sub(1)).saturating_add(1);
    let row_1 = row_0.min(rows.saturating_sub(1)).saturating_add(1);

    let base_code: u8 = match button {
        TerminalMouseButton::Left => 0,
        TerminalMouseButton::Middle => 1,
        TerminalMouseButton::Right => 2,
        TerminalMouseButton::None => 3,
        TerminalMouseButton::WheelUp => 64,
        TerminalMouseButton::WheelDown => 65,
    };
    let motion_bit = if action == TerminalMouseAction::Move {
        32u8
    } else {
        0u8
    };
    let mod_bits = mods.mouse_bits();

    if mode.contains(TermMode::SGR_MOUSE) {
        let cb = base_code | motion_bit | mod_bits;
        let suffix = match (button, action) {
            (TerminalMouseButton::WheelUp | TerminalMouseButton::WheelDown, _) => 'M',
            (_, TerminalMouseAction::Press | TerminalMouseAction::Move) => 'M',
            (_, TerminalMouseAction::Release) => 'm',
        };
        Some(format!("\x1b[<{cb};{col_1};{row_1}{suffix}").into_bytes())
    } else {
        if col_1 > 223 || row_1 > 223 {
            return None;
        }
        let cb = match (button, action) {
            (TerminalMouseButton::WheelUp | TerminalMouseButton::WheelDown, _) => {
                base_code | mod_bits
            }
            (_, TerminalMouseAction::Press) => base_code | mod_bits,
            (_, TerminalMouseAction::Move) => base_code | 32 | mod_bits,
            (_, TerminalMouseAction::Release) => 3 | mod_bits,
        };
        Some(vec![
            0x1b,
            b'[',
            b'M',
            cb.saturating_add(32),
            (col_1 as u8).saturating_add(32),
            (row_1 as u8).saturating_add(32),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_keys_shift_enter_shift_tab_ctrl_alt_fkeys_and_decckm() {
        let legacy = TermMode::default();
        let shift = TerminalModifiers {
            shift: true,
            ..Default::default()
        };
        let alt = TerminalModifiers {
            alt: true,
            ..Default::default()
        };
        let ctrl = TerminalModifiers {
            ctrl: true,
            ..Default::default()
        };

        assert_eq!(
            encode_key_event(TerminalKey::Enter, shift, TerminalKeyEventKind::Press, legacy),
            Some(b"\x1b\r".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Enter, alt, TerminalKeyEventKind::Press, legacy),
            Some(b"\x1b\r".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Tab, shift, TerminalKeyEventKind::Press, legacy),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Backspace, alt, TerminalKeyEventKind::Press, legacy),
            Some(b"\x1b\x7f".to_vec())
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::Char {
                    base: ' ',
                    shifted: None,
                    text: Some(' '),
                },
                ctrl,
                TerminalKeyEventKind::Press,
                legacy,
            ),
            Some(vec![0x00])
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::Char {
                    base: '[',
                    shifted: None,
                    text: Some('['),
                },
                ctrl,
                TerminalKeyEventKind::Press,
                legacy,
            ),
            Some(vec![0x1b])
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::Char {
                    base: '\\',
                    shifted: None,
                    text: Some('\\'),
                },
                ctrl,
                TerminalKeyEventKind::Press,
                legacy,
            ),
            Some(vec![0x1c])
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::Char {
                    base: ']',
                    shifted: None,
                    text: Some(']'),
                },
                ctrl,
                TerminalKeyEventKind::Press,
                legacy,
            ),
            Some(vec![0x1d])
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::Char {
                    base: '^',
                    shifted: None,
                    text: Some('^'),
                },
                ctrl,
                TerminalKeyEventKind::Press,
                legacy,
            ),
            Some(vec![0x1e])
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::Char {
                    base: '_',
                    shifted: None,
                    text: Some('_'),
                },
                ctrl,
                TerminalKeyEventKind::Press,
                legacy,
            ),
            Some(vec![0x1f])
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::Char {
                    base: 'b',
                    shifted: Some('B'),
                    text: Some('b'),
                },
                alt,
                TerminalKeyEventKind::Press,
                legacy,
            ),
            Some(b"\x1bb".to_vec())
        );

        // DECCKM (?1h) switches plain arrows and Home/End to SS3.
        let app_cursor = legacy | TermMode::APP_CURSOR;
        assert_eq!(
            encode_key_event(
                TerminalKey::ArrowUp,
                TerminalModifiers::default(),
                TerminalKeyEventKind::Press,
                app_cursor,
            ),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::Home,
                TerminalModifiers::default(),
                TerminalKeyEventKind::Press,
                app_cursor,
            ),
            Some(b"\x1bOH".to_vec())
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::End,
                TerminalModifiers::default(),
                TerminalKeyEventKind::Press,
                app_cursor,
            ),
            Some(b"\x1bOF".to_vec())
        );
        // Modified arrows always use CSI 1;mod X even when APP_CURSOR is active.
        assert_eq!(
            encode_key_event(
                TerminalKey::ArrowLeft,
                alt,
                TerminalKeyEventKind::Press,
                app_cursor,
            ),
            Some(b"\x1b[1;3D".to_vec())
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::ArrowRight,
                ctrl,
                TerminalKeyEventKind::Press,
                app_cursor,
            ),
            Some(b"\x1b[1;5C".to_vec())
        );

        // F1..F12 & Insert.
        assert_eq!(
            encode_key_event(
                TerminalKey::F(1),
                TerminalModifiers::default(),
                TerminalKeyEventKind::Press,
                legacy,
            ),
            Some(b"\x1bOP".to_vec())
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::F(5),
                TerminalModifiers::default(),
                TerminalKeyEventKind::Press,
                legacy,
            ),
            Some(b"\x1b[15~".to_vec())
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::F(12),
                TerminalModifiers::default(),
                TerminalKeyEventKind::Press,
                legacy,
            ),
            Some(b"\x1b[24~".to_vec())
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::Insert,
                TerminalModifiers::default(),
                TerminalKeyEventKind::Press,
                legacy,
            ),
            Some(b"\x1b[2~".to_vec())
        );
    }

    #[test]
    fn kitty_keyboard_protocol_modes() {
        let disambig = TermMode::DISAMBIGUATE_ESC_CODES;
        let shift = TerminalModifiers {
            shift: true,
            ..Default::default()
        };
        let alt = TerminalModifiers {
            alt: true,
            ..Default::default()
        };
        let ctrl = TerminalModifiers {
            ctrl: true,
            ..Default::default()
        };

        assert_eq!(
            encode_key_event(TerminalKey::Enter, shift, TerminalKeyEventKind::Press, disambig),
            Some(b"\x1b[13;2u".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Enter, alt, TerminalKeyEventKind::Press, disambig),
            Some(b"\x1b[13;3u".to_vec())
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::Escape,
                TerminalModifiers::default(),
                TerminalKeyEventKind::Press,
                disambig,
            ),
            Some(b"\x1b[27u".to_vec())
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::Char {
                    base: 'c',
                    shifted: Some('C'),
                    text: Some('c'),
                },
                ctrl,
                TerminalKeyEventKind::Press,
                disambig,
            ),
            Some(b"\x1b[99;5u".to_vec())
        );

        let full_kitty = TermMode::DISAMBIGUATE_ESC_CODES
            | TermMode::REPORT_EVENT_TYPES
            | TermMode::REPORT_ALTERNATE_KEYS
            | TermMode::REPORT_ALL_KEYS_AS_ESC
            | TermMode::REPORT_ASSOCIATED_TEXT;
        assert_eq!(
            encode_key_event(
                TerminalKey::Char {
                    base: 'a',
                    shifted: Some('A'),
                    text: Some('A'),
                },
                shift,
                TerminalKeyEventKind::Repeat,
                full_kitty,
            ),
            Some(b"\x1b[97:65;2:2;65u".to_vec())
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::Char {
                    base: 'a',
                    shifted: Some('A'),
                    text: Some('a'),
                },
                TerminalModifiers::default(),
                TerminalKeyEventKind::Release,
                full_kitty,
            ),
            Some(b"\x1b[97;1:3u".to_vec())
        );
    }

    #[test]
    fn kitty_csi_3u_suppresses_plain_text_and_unmodified_key_releases() {
        let csi_3u = TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_EVENT_TYPES;
        let csi_11u = csi_3u | TermMode::REPORT_ALL_KEYS_AS_ESC;
        let none = TerminalModifiers::default();
        let shift = TerminalModifiers {
            shift: true,
            ..Default::default()
        };
        let ctrl = TerminalModifiers {
            ctrl: true,
            ..Default::default()
        };
        let h_key = TerminalKey::Char {
            base: 'h',
            shifted: Some('H'),
            text: Some('h'),
        };
        let shift_a_key = TerminalKey::Char {
            base: 'a',
            shifted: Some('A'),
            text: Some('A'),
        };

        // Under CSI > 3 u (no REPORT_ALL_KEYS_AS_ESC), plain/shifted text and unmodified
        // Enter/Tab/Backspace emit legacy bytes on Press/Repeat and None on Release.
        assert_eq!(
            encode_key_event(h_key, none, TerminalKeyEventKind::Release, csi_3u),
            None
        );
        assert_eq!(
            encode_key_event(h_key, none, TerminalKeyEventKind::Repeat, csi_3u),
            Some(b"h".to_vec())
        );
        assert_eq!(
            encode_key_event(shift_a_key, shift, TerminalKeyEventKind::Release, csi_3u),
            None
        );
        assert_eq!(
            encode_key_event(TerminalKey::Enter, none, TerminalKeyEventKind::Release, csi_3u),
            None
        );
        assert_eq!(
            encode_key_event(TerminalKey::Enter, none, TerminalKeyEventKind::Repeat, csi_3u),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Tab, none, TerminalKeyEventKind::Release, csi_3u),
            None
        );
        assert_eq!(
            encode_key_event(TerminalKey::Tab, none, TerminalKeyEventKind::Repeat, csi_3u),
            Some(b"\t".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Tab, shift, TerminalKeyEventKind::Release, csi_3u),
            None
        );
        assert_eq!(
            encode_key_event(TerminalKey::Backspace, none, TerminalKeyEventKind::Release, csi_3u),
            None
        );
        assert_eq!(
            encode_key_event(TerminalKey::Backspace, none, TerminalKeyEventKind::Repeat, csi_3u),
            Some(vec![0x7f])
        );

        // Disambiguated modified keys, Escape, and functional keys DO emit :3 release under CSI > 3 u.
        assert_eq!(
            encode_key_event(h_key, ctrl, TerminalKeyEventKind::Release, csi_3u),
            Some(b"\x1b[104;5:3u".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Enter, shift, TerminalKeyEventKind::Release, csi_3u),
            Some(b"\x1b[13;2:3u".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Escape, none, TerminalKeyEventKind::Release, csi_3u),
            Some(b"\x1b[27;1:3u".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::ArrowUp, none, TerminalKeyEventKind::Release, csi_3u),
            Some(b"\x1b[1;1:3A".to_vec())
        );

        // With REPORT_ALL_KEYS_AS_ESC (CSI > 11 u), all of them emit :3 release CSI-u sequences.
        assert_eq!(
            encode_key_event(h_key, none, TerminalKeyEventKind::Release, csi_11u),
            Some(b"\x1b[104;1:3u".to_vec())
        );
        assert_eq!(
            encode_key_event(shift_a_key, shift, TerminalKeyEventKind::Release, csi_11u),
            Some(b"\x1b[97;2:3u".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Enter, none, TerminalKeyEventKind::Release, csi_11u),
            Some(b"\x1b[13;1:3u".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Tab, none, TerminalKeyEventKind::Release, csi_11u),
            Some(b"\x1b[9;1:3u".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Backspace, none, TerminalKeyEventKind::Release, csi_11u),
            Some(b"\x1b[127;1:3u".to_vec())
        );
    }

    #[test]
    fn focus_and_mouse_drag_hover_modifiers() {
        assert_eq!(encode_focus_event(true, TermMode::default()), None);
        assert_eq!(
            encode_focus_event(true, TermMode::FOCUS_IN_OUT),
            Some(b"\x1b[I".as_slice())
        );
        assert_eq!(
            encode_focus_event(false, TermMode::FOCUS_IN_OUT),
            Some(b"\x1b[O".as_slice())
        );

        let drag_sgr = TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE;
        let mods = TerminalModifiers {
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(
            encode_mouse_event(
                TerminalMouseButton::Left,
                TerminalMouseAction::Move,
                mods,
                4,
                2,
                80,
                24,
                drag_sgr,
            ),
            Some(b"\x1b[<48;5;3M".to_vec())
        );
        assert_eq!(
            encode_mouse_event(
                TerminalMouseButton::None,
                TerminalMouseAction::Move,
                TerminalModifiers::default(),
                4,
                2,
                80,
                24,
                drag_sgr,
            ),
            None
        );

        let hover_sgr = TermMode::MOUSE_MOTION | TermMode::SGR_MOUSE;
        assert_eq!(
            encode_mouse_event(
                TerminalMouseButton::None,
                TerminalMouseAction::Move,
                TerminalModifiers::default(),
                4,
                2,
                80,
                24,
                hover_sgr,
            ),
            Some(b"\x1b[<35;5;3M".to_vec())
        );
    }
}
