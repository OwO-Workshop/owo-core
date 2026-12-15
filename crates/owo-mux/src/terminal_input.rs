//! Ghostty/iTerm2-compatible terminal keyboard, mouse, and focus sequence encoder.
//!
//! Delegates key, mouse, and focus encoding to static `libghostty-vt` v1.1.0 (`KeyEncoder`,
//! `MouseEncoder`, `encode_focus`) via reusable thread-local encoders while preserving OwO's
//! macOS/agent legacy key conventions (`Shift+Enter`/`Alt+Enter` -> `ESC CR`).

use std::cell::RefCell;

use owo_ghostty_vt::{
    encode_focus, KeyAction, KeyCode, KeyEncoder, KeyEventInput, KeyMods, KittyKeyFlags,
    MouseAction, MouseButton, MouseEncoder, MouseEncoderSize, MouseEventInput, MouseFormat,
    MouseTrackingMode, OptionAsAlt,
};

use crate::terminal_vt::TermModes;

thread_local! {
    static KEY_ENCODER: RefCell<Option<KeyEncoder>> = RefCell::new(KeyEncoder::new().ok());
    static MOUSE_ENCODER: RefCell<Option<MouseEncoder>> = RefCell::new(MouseEncoder::new().ok());
}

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

    const fn to_ghostty_mods(self) -> KeyMods {
        let mut bits = KeyMods::NONE;
        if self.shift {
            bits = bits.union(KeyMods::SHIFT);
        }
        if self.alt {
            bits = bits.union(KeyMods::ALT);
        }
        if self.ctrl {
            bits = bits.union(KeyMods::CTRL);
        }
        if self.super_key {
            bits = bits.union(KeyMods::SUPER);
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

impl TerminalKeyEventKind {
    const fn to_ghostty_action(self) -> KeyAction {
        match self {
            Self::Press => KeyAction::Press,
            Self::Repeat => KeyAction::Repeat,
            Self::Release => KeyAction::Release,
        }
    }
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

const fn kitty_flags_from_modes(mode: TermModes) -> KittyKeyFlags {
    let mut flags = KittyKeyFlags::DISABLED;
    if mode.contains(TermModes::DISAMBIGUATE_ESC_CODES) {
        flags = flags.union(KittyKeyFlags::DISAMBIGUATE);
    }
    if mode.contains(TermModes::REPORT_EVENT_TYPES) {
        flags = flags.union(KittyKeyFlags::REPORT_EVENTS);
    }
    if mode.contains(TermModes::REPORT_ALTERNATE_KEYS) {
        flags = flags.union(KittyKeyFlags::REPORT_ALTERNATES);
    }
    if mode.contains(TermModes::REPORT_ALL_KEYS_AS_ESC) {
        flags = flags.union(KittyKeyFlags::REPORT_ALL);
    }
    if mode.contains(TermModes::REPORT_ASSOCIATED_TEXT) {
        flags = flags.union(KittyKeyFlags::REPORT_ASSOCIATED);
    }
    flags
}

const fn char_to_ghostty_keycode(ch: char) -> KeyCode {
    match ch.to_ascii_lowercase() {
        'a' => KeyCode::KeyA,
        'b' => KeyCode::KeyB,
        'c' => KeyCode::KeyC,
        'd' => KeyCode::KeyD,
        'e' => KeyCode::KeyE,
        'f' => KeyCode::KeyF,
        'g' => KeyCode::KeyG,
        'h' => KeyCode::KeyH,
        'i' => KeyCode::KeyI,
        'j' => KeyCode::KeyJ,
        'k' => KeyCode::KeyK,
        'l' => KeyCode::KeyL,
        'm' => KeyCode::KeyM,
        'n' => KeyCode::KeyN,
        'o' => KeyCode::KeyO,
        'p' => KeyCode::KeyP,
        'q' => KeyCode::KeyQ,
        'r' => KeyCode::KeyR,
        's' => KeyCode::KeyS,
        't' => KeyCode::KeyT,
        'u' => KeyCode::KeyU,
        'v' => KeyCode::KeyV,
        'w' => KeyCode::KeyW,
        'x' => KeyCode::KeyX,
        'y' => KeyCode::KeyY,
        'z' => KeyCode::KeyZ,
        '0' => KeyCode::Digit0,
        '1' => KeyCode::Digit1,
        '2' => KeyCode::Digit2,
        '3' => KeyCode::Digit3,
        '4' => KeyCode::Digit4,
        '5' => KeyCode::Digit5,
        '6' => KeyCode::Digit6,
        '7' => KeyCode::Digit7,
        '8' => KeyCode::Digit8,
        '9' => KeyCode::Digit9,
        ' ' => KeyCode::Space,
        '-' | '_' => KeyCode::Minus,
        '=' | '+' => KeyCode::Equal,
        '[' | '{' => KeyCode::BracketLeft,
        ']' | '}' => KeyCode::BracketRight,
        '\\' | '|' => KeyCode::Backslash,
        ';' | ':' => KeyCode::Semicolon,
        '\'' | '"' => KeyCode::Quote,
        '`' | '~' => KeyCode::Backquote,
        ',' | '<' => KeyCode::Comma,
        '.' | '>' => KeyCode::Period,
        '/' | '?' => KeyCode::Slash,
        '^' => KeyCode::Digit6,
        '@' => KeyCode::Digit2,
        _ => KeyCode::Unidentified,
    }
}

/// Encodes a logical key event into PTY bytes via `libghostty-vt`'s [`KeyEncoder`], respecting
/// `TermModes` (Kitty keyboard protocol, `DECCKM` `?1h`, and OwO macOS/agent legacy conventions).
#[must_use]
pub fn encode_key_event(
    key: TerminalKey,
    mods: TerminalModifiers,
    kind: TerminalKeyEventKind,
    mode: TermModes,
) -> Option<Vec<u8>> {
    let kitty_disambiguate = mode.contains(TermModes::DISAMBIGUATE_ESC_CODES);
    let kitty_events = mode.contains(TermModes::REPORT_EVENT_TYPES);
    let kitty_all = mode.contains(TermModes::REPORT_ALL_KEYS_AS_ESC);

    if kind == TerminalKeyEventKind::Release {
        if !kitty_events {
            return None;
        }
        // Under Kitty CSI > 3 u (DISAMBIGUATE | REPORT_EVENTS without REPORT_ALL),
        // plain/shifted text keys and unmodified Enter/Tab/Backspace never emit :3 releases (#340).
        if !kitty_all {
            let disambiguated_release = match key {
                TerminalKey::Char { .. } => {
                    kitty_disambiguate && (mods.ctrl || mods.alt || mods.super_key)
                }
                TerminalKey::Enter | TerminalKey::Tab | TerminalKey::Backspace => {
                    kitty_disambiguate && mods.any()
                }
                TerminalKey::Escape => kitty_disambiguate,
                _ => true,
            };
            if !disambiguated_release {
                return None;
            }
        }
    }

    // OwO legacy overrides when Kitty disambiguation / report-all are inactive:
    // - Shift+Enter and Alt/Option+Enter emit ESC+CR so Claude Code, Codex, and agy insert a newline.
    // - Ctrl+Enter and Ctrl+Tab emit CSI-u so TUIs distinguish them from plain Enter/Tab.
    // - Legacy Ctrl+<ASCII> emits standard C0 control bytes (e.g. Ctrl+[ -> 0x1b for vim/tmux).
    if !kitty_disambiguate && !kitty_all {
        if kind == TerminalKeyEventKind::Release {
            return None;
        }
        match key {
            TerminalKey::Enter if mods.any() => {
                return if mods.ctrl {
                    Some(format!("\x1b[13;{}u", mods.csi_param()).into_bytes())
                } else {
                    Some(b"\x1b\r".to_vec())
                };
            }
            TerminalKey::Tab if mods.ctrl => {
                return Some(format!("\x1b[9;{}u", mods.csi_param()).into_bytes());
            }
            TerminalKey::Char { base, .. } if mods.ctrl => {
                let ctrl_byte = match base {
                    ' ' | '@' | '2' => Some(0x00u8),
                    'a'..='z' => Some((base as u8) - b'a' + 1),
                    'A'..='Z' => Some((base as u8) - b'A' + 1),
                    '[' | '3' => Some(0x1b),
                    '\\' | '4' => Some(0x1c),
                    ']' | '5' => Some(0x1d),
                    '^' | '6' => Some(0x1e),
                    '_' | '/' | '7' => Some(0x1f),
                    '?' | '8' => Some(0x7f),
                    _ => None,
                }?;
                return Some(if mods.alt {
                    vec![0x1b, ctrl_byte]
                } else {
                    vec![ctrl_byte]
                });
            }
            _ => {}
        }
    }

    let mut utf8_buf = [0u8; 4];
    let (key_code, utf8_str, unshifted_cp, ghostty_mods, consumed_mods): (
        KeyCode,
        &str,
        u32,
        KeyMods,
        KeyMods,
    ) = match key {
        TerminalKey::Enter => (KeyCode::Enter, "", 0, mods.to_ghostty_mods(), KeyMods::NONE),
        TerminalKey::Tab => (KeyCode::Tab, "", 0, mods.to_ghostty_mods(), KeyMods::NONE),
        TerminalKey::Backspace => (
            KeyCode::Backspace,
            "",
            0,
            mods.to_ghostty_mods(),
            KeyMods::NONE,
        ),
        TerminalKey::Escape => (
            KeyCode::Escape,
            "",
            0,
            mods.to_ghostty_mods(),
            KeyMods::NONE,
        ),
        TerminalKey::Insert => (KeyCode::Insert, "", 0, mods.to_ghostty_mods(), KeyMods::NONE),
        TerminalKey::Delete => (KeyCode::Delete, "", 0, mods.to_ghostty_mods(), KeyMods::NONE),
        TerminalKey::Home => (KeyCode::Home, "", 0, mods.to_ghostty_mods(), KeyMods::NONE),
        TerminalKey::End => (KeyCode::End, "", 0, mods.to_ghostty_mods(), KeyMods::NONE),
        TerminalKey::PageUp => (KeyCode::PageUp, "", 0, mods.to_ghostty_mods(), KeyMods::NONE),
        TerminalKey::PageDown => (
            KeyCode::PageDown,
            "",
            0,
            mods.to_ghostty_mods(),
            KeyMods::NONE,
        ),
        TerminalKey::ArrowUp => (
            KeyCode::ArrowUp,
            "",
            0,
            mods.to_ghostty_mods(),
            KeyMods::NONE,
        ),
        TerminalKey::ArrowDown => (
            KeyCode::ArrowDown,
            "",
            0,
            mods.to_ghostty_mods(),
            KeyMods::NONE,
        ),
        TerminalKey::ArrowLeft => (
            KeyCode::ArrowLeft,
            "",
            0,
            mods.to_ghostty_mods(),
            KeyMods::NONE,
        ),
        TerminalKey::ArrowRight => (
            KeyCode::ArrowRight,
            "",
            0,
            mods.to_ghostty_mods(),
            KeyMods::NONE,
        ),
        TerminalKey::F(n) => {
            let code = match n {
                1 => KeyCode::F1,
                2 => KeyCode::F2,
                3 => KeyCode::F3,
                4 => KeyCode::F4,
                5 => KeyCode::F5,
                6 => KeyCode::F6,
                7 => KeyCode::F7,
                8 => KeyCode::F8,
                9 => KeyCode::F9,
                10 => KeyCode::F10,
                11 => KeyCode::F11,
                12 => KeyCode::F12,
                _ => return None,
            };
            (code, "", 0, mods.to_ghostty_mods(), KeyMods::NONE)
        }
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
            let gmods = mods.to_ghostty_mods();
            let consumed = if mods.shift && !mods.ctrl && !mods.alt && !mods.super_key {
                KeyMods::SHIFT
            } else {
                KeyMods::NONE
            };
            let utf8 = if effective.is_control() {
                ""
            } else {
                effective.encode_utf8(&mut utf8_buf)
            };
            (
                char_to_ghostty_keycode(base),
                utf8,
                u32::from(base),
                gmods,
                consumed,
            )
        }
    };

    let input = KeyEventInput {
        action: kind.to_ghostty_action(),
        key: key_code,
        mods: ghostty_mods,
        consumed_mods,
        composing: false,
        utf8: utf8_str,
        unshifted_codepoint: unshifted_cp,
    };

    let mut kitty_flags = kitty_flags_from_modes(mode);
    // Under CSI > 3 u (DISAMBIGUATE | REPORT_EVENTS), modified Enter/Tab/Backspace are
    // disambiguated CSI-u sequences on press and should also emit :3 release via Ghostty's encoder (#340).
    if kind == TerminalKeyEventKind::Release
        && kitty_disambiguate
        && kitty_events
        && !kitty_all
        && mods.any()
        && matches!(
            key,
            TerminalKey::Enter | TerminalKey::Tab | TerminalKey::Backspace
        )
    {
        kitty_flags = kitty_flags.union(KittyKeyFlags::REPORT_ALL);
    }

    KEY_ENCODER.with(|cell| {
        let mut slot = cell.borrow_mut();
        let encoder = slot.as_mut()?;
        encoder
            .set_cursor_key_application(mode.contains(TermModes::APP_CURSOR))
            .ok()?;
        encoder
            .set_keypad_key_application(mode.contains(TermModes::APP_KEYPAD))
            .ok()?;
        encoder.set_kitty_flags(kitty_flags).ok()?;
        encoder.set_modify_other_keys_state_2(false).ok()?;
        encoder.set_alt_esc_prefix(true).ok()?;
        encoder.set_macos_option_as_alt(OptionAsAlt::True).ok()?;
        let bytes = encoder.encode(&input).ok()?;
        (!bytes.is_empty()).then_some(bytes)
    })
}

/// Encodes terminal window focus gain/loss (`?1004h` `TermModes::FOCUS_IN_OUT`) via `libghostty-vt`.
#[must_use]
pub fn encode_focus_event(focused: bool, mode: TermModes) -> Option<&'static [u8]> {
    if !mode.contains(TermModes::FOCUS_IN_OUT) {
        return None;
    }
    let encoded = encode_focus(focused).ok()?;
    match encoded.as_slice() {
        b"\x1b[I" => Some(b"\x1b[I"),
        b"\x1b[O" => Some(b"\x1b[O"),
        _ => None,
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
    WheelLeft,
    WheelRight,
    /// Hover motion with no mouse button pressed (`?1003h` `MOUSE_MOTION`).
    None,
}

impl TerminalMouseButton {
    const fn to_ghostty_button(self) -> Option<MouseButton> {
        match self {
            Self::Left => Some(MouseButton::Left),
            Self::Middle => Some(MouseButton::Middle),
            Self::Right => Some(MouseButton::Right),
            Self::WheelUp => Some(MouseButton::WheelUp),
            Self::WheelDown => Some(MouseButton::WheelDown),
            Self::WheelLeft => Some(MouseButton::WheelLeft),
            Self::WheelRight => Some(MouseButton::WheelRight),
            Self::None => None,
        }
    }
}

/// Mouse press/release/motion transitions encoded into VT100 mouse reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalMouseAction {
    Press,
    Release,
    Move,
}

impl TerminalMouseAction {
    const fn to_ghostty_action(self) -> MouseAction {
        match self {
            Self::Press => MouseAction::Press,
            Self::Release => MouseAction::Release,
            Self::Move => MouseAction::Motion,
        }
    }
}

/// Encodes a mouse press, release, drag, hover, or wheel event at 0-based grid `(col_0, row_0)`
/// via `libghostty-vt`'s [`MouseEncoder`], respecting `TermModes` (`?1000`, `?1002`, `?1003`, `?1006`).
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
    mode: TermModes,
) -> Option<Vec<u8>> {
    if !mode.intersects(TermModes::MOUSE_MODE) || cols == 0 || rows == 0 {
        return None;
    }
    if matches!(
        action,
        TerminalMouseAction::Press | TerminalMouseAction::Release
    ) && matches!(button, TerminalMouseButton::None)
    {
        return None;
    }
    if action == TerminalMouseAction::Move
        && matches!(
            button,
            TerminalMouseButton::WheelUp
                | TerminalMouseButton::WheelDown
                | TerminalMouseButton::WheelLeft
                | TerminalMouseButton::WheelRight
        )
    {
        return None;
    }

    let tracking = if mode.contains(TermModes::MOUSE_MOTION) {
        MouseTrackingMode::Any
    } else if mode.contains(TermModes::MOUSE_DRAG) {
        MouseTrackingMode::Button
    } else {
        MouseTrackingMode::Normal
    };
    let format = if mode.contains(TermModes::SGR_MOUSE) {
        MouseFormat::Sgr
    } else {
        MouseFormat::X10
    };

    let clamped_col = col_0.min(cols.saturating_sub(1));
    let clamped_row = row_0.min(rows.saturating_sub(1));
    let any_pressed = action == TerminalMouseAction::Move
        && matches!(
            button,
            TerminalMouseButton::Left | TerminalMouseButton::Middle | TerminalMouseButton::Right
        );

    MOUSE_ENCODER.with(|cell| {
        let mut slot = cell.borrow_mut();
        let encoder = slot.as_mut()?;
        encoder.reset().ok()?;
        encoder.set_tracking(tracking).ok()?;
        encoder.set_format(format).ok()?;
        encoder.set_track_last_cell(false).ok()?;
        encoder.set_any_button_pressed(any_pressed).ok()?;
        encoder
            .set_size(MouseEncoderSize {
                screen_width: u32::from(cols),
                screen_height: u32::from(rows),
                cell_width: 1,
                cell_height: 1,
                padding_top: 0,
                padding_bottom: 0,
                padding_right: 0,
                padding_left: 0,
            })
            .ok()?;
        let bytes = encoder
            .encode(MouseEventInput {
                action: action.to_ghostty_action(),
                button: button.to_ghostty_button(),
                mods: mods.to_ghostty_mods(),
                x: f32::from(clamped_col),
                y: f32::from(clamped_row),
            })
            .ok()?;
        (!bytes.is_empty()).then_some(bytes)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_keys_shift_enter_shift_tab_ctrl_alt_fkeys_and_decckm() {
        let legacy = TermModes::default();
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
        let app_cursor = legacy | TermModes::APP_CURSOR;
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
        let disambig = TermModes::DISAMBIGUATE_ESC_CODES;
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

        let full_kitty = TermModes::DISAMBIGUATE_ESC_CODES
            | TermModes::REPORT_EVENT_TYPES
            | TermModes::REPORT_ALTERNATE_KEYS
            | TermModes::REPORT_ALL_KEYS_AS_ESC
            | TermModes::REPORT_ASSOCIATED_TEXT;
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
        let csi_3u = TermModes::DISAMBIGUATE_ESC_CODES | TermModes::REPORT_EVENT_TYPES;
        let csi_11u = csi_3u | TermModes::REPORT_ALL_KEYS_AS_ESC;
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
            encode_key_event(TerminalKey::Backspace, none, TerminalKeyEventKind::Release, csi_3u),
            None
        );
        assert_eq!(
            encode_key_event(TerminalKey::Backspace, none, TerminalKeyEventKind::Repeat, csi_3u),
            Some(vec![0x7f])
        );

        assert_eq!(
            encode_key_event(h_key, ctrl, TerminalKeyEventKind::Release, csi_3u),
            Some(b"\x1b[104;5:3u".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Enter, shift, TerminalKeyEventKind::Release, csi_3u),
            Some(b"\x1b[13;2:3u".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Tab, shift, TerminalKeyEventKind::Press, csi_3u),
            Some(b"\x1b[9;2u".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::Tab, shift, TerminalKeyEventKind::Release, csi_3u),
            Some(b"\x1b[9;2:3u".to_vec())
        );
        assert_eq!(
            encode_key_event(
                TerminalKey::Tab,
                shift,
                TerminalKeyEventKind::Release,
                TermModes::REPORT_EVENT_TYPES
            ),
            None
        );
        assert_eq!(
            encode_key_event(TerminalKey::Escape, none, TerminalKeyEventKind::Release, csi_3u),
            Some(b"\x1b[27;1:3u".to_vec())
        );
        assert_eq!(
            encode_key_event(TerminalKey::ArrowUp, none, TerminalKeyEventKind::Release, csi_3u),
            Some(b"\x1b[1;1:3A".to_vec())
        );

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
        assert_eq!(encode_focus_event(true, TermModes::default()), None);
        assert_eq!(
            encode_focus_event(true, TermModes::FOCUS_IN_OUT),
            Some(b"\x1b[I".as_slice())
        );
        assert_eq!(
            encode_focus_event(false, TermModes::FOCUS_IN_OUT),
            Some(b"\x1b[O".as_slice())
        );

        let drag_sgr = TermModes::MOUSE_DRAG | TermModes::SGR_MOUSE;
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

        let hover_sgr = TermModes::MOUSE_MOTION | TermModes::SGR_MOUSE;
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
