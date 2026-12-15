//! Safe `!Send + !Sync` RAII input encoders backed by `libghostty-vt` v1.1.0:
//! - [`KeyEncoder`] (Kitty keyboard protocol, xterm legacy, `modifyOtherKeys` state 2)
//! - [`MouseEncoder`] (X10, UTF-8, SGR, URxvt, SGR-Pixels, motion cell dedup, wheel)
//! - [`encode_paste`] / [`paste_is_safe`] (DEC `?2004h` bracketed paste & control stripping)
//! - [`encode_focus`] (DEC `?1004h` `CSI I` / `CSI O`)
//! - [`encode_size_report`] (`CSI 14/16/18/19 t` and DEC `?2048h`)

use std::ffi::{c_char, c_int, c_void};
use std::marker::PhantomData;
use std::ptr;

use crate::sys;
use crate::terminal::GhosttyTerminal;
use crate::{check_result, VtError};

/// Physical key code matching W3C UI Events `KeyboardEvent.code` values in `<ghostty/vt/key/event.h>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum KeyCode {
    Unidentified = 0,
    Backquote = 1,
    Backslash = 2,
    BracketLeft = 3,
    BracketRight = 4,
    Comma = 5,
    Digit0 = 6,
    Digit1 = 7,
    Digit2 = 8,
    Digit3 = 9,
    Digit4 = 10,
    Digit5 = 11,
    Digit6 = 12,
    Digit7 = 13,
    Digit8 = 14,
    Digit9 = 15,
    Equal = 16,
    KeyA = 20,
    KeyB = 21,
    KeyC = 22,
    KeyD = 23,
    KeyE = 24,
    KeyF = 25,
    KeyG = 26,
    KeyH = 27,
    KeyI = 28,
    KeyJ = 29,
    KeyK = 30,
    KeyL = 31,
    KeyM = 32,
    KeyN = 33,
    KeyO = 34,
    KeyP = 35,
    KeyQ = 36,
    KeyR = 37,
    KeyS = 38,
    KeyT = 39,
    KeyU = 40,
    KeyV = 41,
    KeyW = 42,
    KeyX = 43,
    KeyY = 44,
    KeyZ = 45,
    Minus = 46,
    Period = 47,
    Quote = 48,
    Semicolon = 49,
    Slash = 50,
    AltLeft = 51,
    AltRight = 52,
    Backspace = 53,
    CapsLock = 54,
    ContextMenu = 55,
    ControlLeft = 56,
    ControlRight = 57,
    Enter = 58,
    MetaLeft = 59,
    MetaRight = 60,
    ShiftLeft = 61,
    ShiftRight = 62,
    Space = 63,
    Tab = 64,
    Delete = 68,
    End = 69,
    Help = 70,
    Home = 71,
    Insert = 72,
    PageDown = 73,
    PageUp = 74,
    ArrowDown = 75,
    ArrowLeft = 76,
    ArrowRight = 77,
    ArrowUp = 78,
    Numpad0 = 80,
    Numpad1 = 81,
    Numpad2 = 82,
    Numpad3 = 83,
    Numpad4 = 84,
    Numpad5 = 85,
    Numpad6 = 86,
    Numpad7 = 87,
    Numpad8 = 88,
    Numpad9 = 89,
    NumpadEnter = 97,
    Escape = 120,
    F1 = 121,
    F2 = 122,
    F3 = 123,
    F4 = 124,
    F5 = 125,
    F6 = 126,
    F7 = 127,
    F8 = 128,
    F9 = 129,
    F10 = 130,
    F11 = 131,
    F12 = 132,
}

/// Key event action (press, repeat, release).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyAction {
    Release,
    Press,
    Repeat,
}

impl KeyAction {
    const fn to_raw(self) -> sys::GhosttyKeyAction {
        match self {
            Self::Release => sys::GHOSTTY_KEY_ACTION_RELEASE,
            Self::Press => sys::GHOSTTY_KEY_ACTION_PRESS,
            Self::Repeat => sys::GHOSTTY_KEY_ACTION_REPEAT,
        }
    }
}

/// Keyboard modifier bitmask matching `GHOSTTY_MODS_*`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct KeyMods(pub u16);

impl KeyMods {
    pub const NONE: Self = Self(0);
    pub const SHIFT: Self = Self(sys::GHOSTTY_MODS_SHIFT);
    pub const CTRL: Self = Self(sys::GHOSTTY_MODS_CTRL);
    pub const ALT: Self = Self(sys::GHOSTTY_MODS_ALT);
    pub const SUPER: Self = Self(sys::GHOSTTY_MODS_SUPER);
    pub const CAPS_LOCK: Self = Self(sys::GHOSTTY_MODS_CAPS_LOCK);
    pub const NUM_LOCK: Self = Self(sys::GHOSTTY_MODS_NUM_LOCK);

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

/// macOS Option-as-Alt behavior for [`KeyEncoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OptionAsAlt {
    False,
    True,
    Left,
    Right,
}

impl OptionAsAlt {
    const fn to_raw(self) -> sys::GhosttyOptionAsAlt {
        match self {
            Self::False => sys::GHOSTTY_OPTION_AS_ALT_FALSE,
            Self::True => sys::GHOSTTY_OPTION_AS_ALT_TRUE,
            Self::Left => sys::GHOSTTY_OPTION_AS_ALT_LEFT,
            Self::Right => sys::GHOSTTY_OPTION_AS_ALT_RIGHT,
        }
    }
}

/// Kitty keyboard protocol flags bitmask (`GHOSTTY_KITTY_KEY_*`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct KittyKeyFlags(pub u8);

impl KittyKeyFlags {
    pub const DISABLED: Self = Self(sys::GHOSTTY_KITTY_KEY_DISABLED);
    pub const DISAMBIGUATE: Self = Self(sys::GHOSTTY_KITTY_KEY_DISAMBIGUATE);
    pub const REPORT_EVENTS: Self = Self(sys::GHOSTTY_KITTY_KEY_REPORT_EVENTS);
    pub const REPORT_ALTERNATES: Self = Self(sys::GHOSTTY_KITTY_KEY_REPORT_ALTERNATES);
    pub const REPORT_ALL: Self = Self(sys::GHOSTTY_KITTY_KEY_REPORT_ALL);
    pub const REPORT_ASSOCIATED: Self = Self(sys::GHOSTTY_KITTY_KEY_REPORT_ASSOCIATED);

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// Safe descriptor of a single key event to encode via [`KeyEncoder::encode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEventInput<'a> {
    pub action: KeyAction,
    pub key: KeyCode,
    pub mods: KeyMods,
    pub consumed_mods: KeyMods,
    pub composing: bool,
    /// Unmodified UTF-8 text generated by the layout (must exclude C0 control bytes).
    pub utf8: &'a str,
    pub unshifted_codepoint: u32,
}

impl<'a> KeyEventInput<'a> {
    #[must_use]
    pub const fn press(key: KeyCode) -> Self {
        Self {
            action: KeyAction::Press,
            key,
            mods: KeyMods::NONE,
            consumed_mods: KeyMods::NONE,
            composing: false,
            utf8: "",
            unshifted_codepoint: 0,
        }
    }
}

/// Safe `!Send + !Sync` RAII wrapper over `GhosttyKeyEncoder` + reusable `GhosttyKeyEvent`.
pub struct KeyEncoder {
    encoder: sys::GhosttyKeyEncoder,
    event: sys::GhosttyKeyEvent,
    _not_send_sync: PhantomData<*mut ()>,
}

impl KeyEncoder {
    pub fn new() -> Result<Self, VtError> {
        let mut encoder: sys::GhosttyKeyEncoder = ptr::null_mut();
        // SAFETY: Passing NULL allocator uses Ghostty's default allocator; out-pointer is valid.
        check_result(unsafe { sys::ghostty_key_encoder_new(ptr::null(), &mut encoder) })?;

        let mut event: sys::GhosttyKeyEvent = ptr::null_mut();
        // SAFETY: Passing NULL allocator uses Ghostty's default allocator; out-pointer is valid.
        if let Err(err) = check_result(unsafe { sys::ghostty_key_event_new(ptr::null(), &mut event) })
        {
            // SAFETY: `encoder` was allocated by `ghostty_key_encoder_new`.
            unsafe { sys::ghostty_key_encoder_free(encoder) };
            return Err(err);
        }

        Ok(Self {
            encoder,
            event,
            _not_send_sync: PhantomData,
        })
    }

    /// Synchronizes all terminal-derived encoding options (DECCKM, keypad, modifyOtherKeys,
    /// Kitty keyboard flags, backarrow, alt-esc-prefix) from `terminal`.
    pub fn sync_from_terminal(&mut self, terminal: &GhosttyTerminal) -> Result<(), VtError> {
        // SAFETY: Both handles are live and owned on the current thread (`!Send + !Sync`).
        check_result(unsafe {
            sys::ghostty_key_encoder_set_from_terminal(self.encoder, terminal.raw())
        })
    }

    pub fn set_kitty_flags(&mut self, flags: KittyKeyFlags) -> Result<(), VtError> {
        let val = flags.0;
        // SAFETY: `GHOSTTY_KEY_ENCODER_OPT_KITTY_FLAGS` expects `*const u8`.
        check_result(unsafe {
            sys::ghostty_key_encoder_set(
                self.encoder,
                sys::GHOSTTY_KEY_ENCODER_OPT_KITTY_FLAGS,
                (&raw const val).cast::<c_void>(),
            )
        })
    }

    pub fn set_cursor_key_application(&mut self, enabled: bool) -> Result<(), VtError> {
        // SAFETY: Option expects `*const bool`.
        check_result(unsafe {
            sys::ghostty_key_encoder_set(
                self.encoder,
                sys::GHOSTTY_KEY_ENCODER_OPT_CURSOR_KEY_APPLICATION,
                (&raw const enabled).cast::<c_void>(),
            )
        })
    }

    pub fn set_keypad_application(&mut self, enabled: bool) -> Result<(), VtError> {
        // SAFETY: Option expects `*const bool`.
        check_result(unsafe {
            sys::ghostty_key_encoder_set(
                self.encoder,
                sys::GHOSTTY_KEY_ENCODER_OPT_KEYPAD_KEY_APPLICATION,
                (&raw const enabled).cast::<c_void>(),
            )
        })
    }

    pub fn set_modify_other_keys_state_2(&mut self, enabled: bool) -> Result<(), VtError> {
        // SAFETY: Option expects `*const bool`.
        check_result(unsafe {
            sys::ghostty_key_encoder_set(
                self.encoder,
                sys::GHOSTTY_KEY_ENCODER_OPT_MODIFY_OTHER_KEYS_STATE_2,
                (&raw const enabled).cast::<c_void>(),
            )
        })
    }

    pub fn set_alt_esc_prefix(&mut self, enabled: bool) -> Result<(), VtError> {
        // SAFETY: Option expects `*const bool`.
        check_result(unsafe {
            sys::ghostty_key_encoder_set(
                self.encoder,
                sys::GHOSTTY_KEY_ENCODER_OPT_ALT_ESC_PREFIX,
                (&raw const enabled).cast::<c_void>(),
            )
        })
    }

    pub fn set_macos_option_as_alt(&mut self, mode: OptionAsAlt) -> Result<(), VtError> {
        let val: c_int = mode.to_raw();
        // SAFETY: Option expects `*const GhosttyOptionAsAlt` (`*const c_int`).
        check_result(unsafe {
            sys::ghostty_key_encoder_set(
                self.encoder,
                sys::GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT,
                (&raw const val).cast::<c_void>(),
            )
        })
    }

    pub fn set_backarrow_key_mode(&mut self, enabled: bool) -> Result<(), VtError> {
        // SAFETY: Option expects `*const bool`.
        check_result(unsafe {
            sys::ghostty_key_encoder_set(
                self.encoder,
                sys::GHOSTTY_KEY_ENCODER_OPT_BACKARROW_KEY_MODE,
                (&raw const enabled).cast::<c_void>(),
            )
        })
    }

    /// Encodes `input` into terminal escape bytes (empty `Vec` when the event produces no output).
    pub fn encode(&mut self, input: &KeyEventInput<'_>) -> Result<Vec<u8>, VtError> {
        // SAFETY: `self.event` is owned exclusively by `&mut self`. We clear the borrowed
        // `utf8` pointer immediately after encoding so no dangling pointer can survive this call.
        unsafe {
            check_result(sys::ghostty_key_event_set_action(
                self.event,
                input.action.to_raw(),
            ))?;
            check_result(sys::ghostty_key_event_set_key(self.event, input.key as c_int))?;
            check_result(sys::ghostty_key_event_set_mods(self.event, input.mods.0))?;
            check_result(sys::ghostty_key_event_set_consumed_mods(
                self.event,
                input.consumed_mods.0,
            ))?;
            check_result(sys::ghostty_key_event_set_composing(
                self.event,
                input.composing,
            ))?;
            check_result(sys::ghostty_key_event_set_unshifted_codepoint(
                self.event,
                input.unshifted_codepoint,
            ))?;
            let utf8 = if input.utf8.is_empty() {
                sys::GhosttyString::default()
            } else {
                sys::GhosttyString {
                    ptr: input.utf8.as_ptr(),
                    len: input.utf8.len(),
                }
            };
            check_result(sys::ghostty_key_event_set_utf8(self.event, utf8))?;
        }

        let encode_result = self.encode_prepared_event();

        // Clear borrowed UTF-8 pointer before returning so `self.event` never retains dangling refs.
        // SAFETY: Setting an empty `GhosttyString` clears the non-owning slice pointer.
        let _ = unsafe {
            sys::ghostty_key_event_set_utf8(self.event, sys::GhosttyString::default())
        };

        encode_result
    }

    fn encode_prepared_event(&self) -> Result<Vec<u8>, VtError> {
        let mut stack = [0u8; 128];
        let mut written = 0usize;
        // SAFETY: `stack` is valid writable storage of `stack.len()` bytes.
        let rc = unsafe {
            sys::ghostty_key_encoder_encode(
                self.encoder,
                self.event,
                stack.as_mut_ptr(),
                stack.len(),
                &mut written,
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            return Ok(stack[..written.min(stack.len())].to_vec());
        }
        if rc == sys::GHOSTTY_OUT_OF_SPACE {
            let mut buf = vec![0u8; written];
            let mut written2 = 0usize;
            // SAFETY: `buf` has exact `written` capacity requested by Ghostty.
            check_result(unsafe {
                sys::ghostty_key_encoder_encode(
                    self.encoder,
                    self.event,
                    buf.as_mut_ptr(),
                    buf.len(),
                    &mut written2,
                )
            })?;
            buf.truncate(written2);
            return Ok(buf);
        }
        Err(VtError::from_code(rc))
    }
}

impl Drop for KeyEncoder {
    fn drop(&mut self) {
        // SAFETY: Both handles were created in `KeyEncoder::new` and are freed exactly once.
        unsafe {
            sys::ghostty_key_event_free(self.event);
            sys::ghostty_key_encoder_free(self.encoder);
        }
    }
}

/// Mouse tracking mode (`GHOSTTY_MOUSE_TRACKING_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseTrackingMode {
    None,
    X10,
    Normal,
    Button,
    Any,
}

impl MouseTrackingMode {
    const fn to_raw(self) -> sys::GhosttyMouseTrackingMode {
        match self {
            Self::None => sys::GHOSTTY_MOUSE_TRACKING_NONE,
            Self::X10 => sys::GHOSTTY_MOUSE_TRACKING_X10,
            Self::Normal => sys::GHOSTTY_MOUSE_TRACKING_NORMAL,
            Self::Button => sys::GHOSTTY_MOUSE_TRACKING_BUTTON,
            Self::Any => sys::GHOSTTY_MOUSE_TRACKING_ANY,
        }
    }
}

/// Mouse wire format (`GHOSTTY_MOUSE_FORMAT_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseFormat {
    X10,
    Utf8,
    Sgr,
    Urxvt,
    SgrPixels,
}

impl MouseFormat {
    const fn to_raw(self) -> sys::GhosttyMouseFormat {
        match self {
            Self::X10 => sys::GHOSTTY_MOUSE_FORMAT_X10,
            Self::Utf8 => sys::GHOSTTY_MOUSE_FORMAT_UTF8,
            Self::Sgr => sys::GHOSTTY_MOUSE_FORMAT_SGR,
            Self::Urxvt => sys::GHOSTTY_MOUSE_FORMAT_URXVT,
            Self::SgrPixels => sys::GHOSTTY_MOUSE_FORMAT_SGR_PIXELS,
        }
    }
}

/// Surface geometry used by [`MouseEncoder`] to map pixel coordinates into cell coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEncoderSize {
    pub screen_width: u32,
    pub screen_height: u32,
    pub cell_width: u32,
    pub cell_height: u32,
    pub padding_top: u32,
    pub padding_bottom: u32,
    pub padding_right: u32,
    pub padding_left: u32,
}

/// Mouse action (`Press`, `Release`, `Motion`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

impl MouseAction {
    const fn to_raw(self) -> sys::GhosttyMouseAction {
        match self {
            Self::Press => sys::GHOSTTY_MOUSE_ACTION_PRESS,
            Self::Release => sys::GHOSTTY_MOUSE_ACTION_RELEASE,
            Self::Motion => sys::GHOSTTY_MOUSE_ACTION_MOTION,
        }
    }
}

/// Mouse button identity (including wheel up/down via `WheelUp` = button 4, `WheelDown` = button 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    /// Mouse wheel up (`GHOSTTY_MOUSE_BUTTON_FOUR`).
    WheelUp,
    /// Mouse wheel down (`GHOSTTY_MOUSE_BUTTON_FIVE`).
    WheelDown,
    /// Mouse wheel left (`GHOSTTY_MOUSE_BUTTON_SIX`).
    WheelLeft,
    /// Mouse wheel right (`GHOSTTY_MOUSE_BUTTON_SEVEN`).
    WheelRight,
}

impl MouseButton {
    const fn to_raw(self) -> sys::GhosttyMouseButton {
        match self {
            Self::Left => sys::GHOSTTY_MOUSE_BUTTON_LEFT,
            Self::Right => sys::GHOSTTY_MOUSE_BUTTON_RIGHT,
            Self::Middle => sys::GHOSTTY_MOUSE_BUTTON_MIDDLE,
            Self::WheelUp => sys::GHOSTTY_MOUSE_BUTTON_FOUR,
            Self::WheelDown => sys::GHOSTTY_MOUSE_BUTTON_FIVE,
            Self::WheelLeft => sys::GHOSTTY_MOUSE_BUTTON_SIX,
            Self::WheelRight => sys::GHOSTTY_MOUSE_BUTTON_SEVEN,
        }
    }
}

/// Safe descriptor of a mouse event to encode via [`MouseEncoder::encode`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MouseEventInput {
    pub action: MouseAction,
    pub button: Option<MouseButton>,
    pub mods: KeyMods,
    pub x: f32,
    pub y: f32,
}

/// Safe `!Send + !Sync` RAII wrapper over `GhosttyMouseEncoder` + reusable `GhosttyMouseEvent`.
pub struct MouseEncoder {
    encoder: sys::GhosttyMouseEncoder,
    event: sys::GhosttyMouseEvent,
    _not_send_sync: PhantomData<*mut ()>,
}

impl MouseEncoder {
    pub fn new() -> Result<Self, VtError> {
        let mut encoder: sys::GhosttyMouseEncoder = ptr::null_mut();
        // SAFETY: NULL allocator selects Ghostty's default allocator; out-pointer is valid.
        check_result(unsafe { sys::ghostty_mouse_encoder_new(ptr::null(), &mut encoder) })?;

        let mut event: sys::GhosttyMouseEvent = ptr::null_mut();
        // SAFETY: NULL allocator selects Ghostty's default allocator; out-pointer is valid.
        if let Err(err) =
            check_result(unsafe { sys::ghostty_mouse_event_new(ptr::null(), &mut event) })
        {
            // SAFETY: `encoder` was allocated by `ghostty_mouse_encoder_new`.
            unsafe { sys::ghostty_mouse_encoder_free(encoder) };
            return Err(err);
        }

        Ok(Self {
            encoder,
            event,
            _not_send_sync: PhantomData,
        })
    }

    pub fn sync_from_terminal(&mut self, terminal: &GhosttyTerminal) -> Result<(), VtError> {
        // SAFETY: Both handles are live and owned on the current thread (`!Send + !Sync`).
        check_result(unsafe {
            sys::ghostty_mouse_encoder_set_from_terminal(self.encoder, terminal.raw())
        })
    }

    pub fn set_tracking(&mut self, mode: MouseTrackingMode) -> Result<(), VtError> {
        let raw = mode.to_raw();
        // SAFETY: Option expects `*const GhosttyMouseTrackingMode`.
        check_result(unsafe {
            sys::ghostty_mouse_encoder_set(
                self.encoder,
                sys::GHOSTTY_MOUSE_ENCODER_OPT_EVENT,
                (&raw const raw).cast::<c_void>(),
            )
        })
    }

    pub fn set_format(&mut self, format: MouseFormat) -> Result<(), VtError> {
        let raw = format.to_raw();
        // SAFETY: Option expects `*const GhosttyMouseFormat`.
        check_result(unsafe {
            sys::ghostty_mouse_encoder_set(
                self.encoder,
                sys::GHOSTTY_MOUSE_ENCODER_OPT_FORMAT,
                (&raw const raw).cast::<c_void>(),
            )
        })
    }

    pub fn set_size(&mut self, size: MouseEncoderSize) -> Result<(), VtError> {
        let raw = sys::GhosttyMouseEncoderSize {
            size: std::mem::size_of::<sys::GhosttyMouseEncoderSize>(),
            screen_width: size.screen_width,
            screen_height: size.screen_height,
            cell_width: size.cell_width,
            cell_height: size.cell_height,
            padding_top: size.padding_top,
            padding_bottom: size.padding_bottom,
            padding_right: size.padding_right,
            padding_left: size.padding_left,
        };
        // SAFETY: Sized struct initialized with exact `size_of::<GhosttyMouseEncoderSize>()`.
        check_result(unsafe {
            sys::ghostty_mouse_encoder_set(
                self.encoder,
                sys::GHOSTTY_MOUSE_ENCODER_OPT_SIZE,
                (&raw const raw).cast::<c_void>(),
            )
        })
    }

    pub fn set_any_button_pressed(&mut self, pressed: bool) -> Result<(), VtError> {
        // SAFETY: Option expects `*const bool`.
        check_result(unsafe {
            sys::ghostty_mouse_encoder_set(
                self.encoder,
                sys::GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED,
                (&raw const pressed).cast::<c_void>(),
            )
        })
    }

    pub fn set_track_last_cell(&mut self, enabled: bool) -> Result<(), VtError> {
        // SAFETY: Option expects `*const bool`.
        check_result(unsafe {
            sys::ghostty_mouse_encoder_set(
                self.encoder,
                sys::GHOSTTY_MOUSE_ENCODER_OPT_TRACK_LAST_CELL,
                (&raw const enabled).cast::<c_void>(),
            )
        })
    }

    pub fn reset(&mut self) -> Result<(), VtError> {
        // SAFETY: `self.encoder` is live.
        check_result(unsafe { sys::ghostty_mouse_encoder_reset(self.encoder) })
    }

    pub fn encode(&mut self, input: MouseEventInput) -> Result<Vec<u8>, VtError> {
        // SAFETY: `self.event` is owned exclusively by `&mut self`.
        unsafe {
            check_result(sys::ghostty_mouse_event_set_action(
                self.event,
                input.action.to_raw(),
            ))?;
            match input.button {
                Some(btn) => check_result(sys::ghostty_mouse_event_set_button(
                    self.event,
                    btn.to_raw(),
                ))?,
                None => check_result(sys::ghostty_mouse_event_clear_button(self.event))?,
            }
            check_result(sys::ghostty_mouse_event_set_mods(self.event, input.mods.0))?;
            check_result(sys::ghostty_mouse_event_set_position(
                self.event,
                sys::GhosttyMousePosition {
                    x: input.x,
                    y: input.y,
                },
            ))?;
        }

        let mut stack = [0u8; 128];
        let mut written = 0usize;
        // SAFETY: `stack` is valid writable storage of `stack.len()` bytes.
        let rc = unsafe {
            sys::ghostty_mouse_encoder_encode(
                self.encoder,
                self.event,
                stack.as_mut_ptr(),
                stack.len(),
                &mut written,
            )
        };
        if rc == sys::GHOSTTY_SUCCESS {
            return Ok(stack[..written.min(stack.len())].to_vec());
        }
        if rc == sys::GHOSTTY_OUT_OF_SPACE {
            let mut buf = vec![0u8; written];
            let mut written2 = 0usize;
            // SAFETY: `buf` has exact `written` capacity requested by Ghostty.
            check_result(unsafe {
                sys::ghostty_mouse_encoder_encode(
                    self.encoder,
                    self.event,
                    buf.as_mut_ptr(),
                    buf.len(),
                    &mut written2,
                )
            })?;
            buf.truncate(written2);
            return Ok(buf);
        }
        Err(VtError::from_code(rc))
    }
}

impl Drop for MouseEncoder {
    fn drop(&mut self) {
        // SAFETY: Both handles were created in `MouseEncoder::new` and are freed exactly once.
        unsafe {
            sys::ghostty_mouse_event_free(self.event);
            sys::ghostty_mouse_encoder_free(self.encoder);
        }
    }
}

/// Returns `true` if `data` contains no command-injection hazards (newlines, CR, or `\x1b[201~`).
#[must_use]
pub fn paste_is_safe(data: &str) -> bool {
    // SAFETY: `data.as_ptr()` is valid for `data.len()` bytes; Ghostty handles len == 0 safely.
    unsafe { sys::ghostty_paste_is_safe(data.as_ptr().cast::<c_char>(), data.len()) }
}

/// Encodes `data` for pasting into a terminal PTY (sanitizing unsafe control bytes, converting
/// newlines when unbracketed, and framing with `\x1b[200~` / `\x1b[201~` when `bracketed` is true).
pub fn encode_paste(data: &str, bracketed: bool) -> Result<Vec<u8>, VtError> {
    let mut scratch = data.as_bytes().to_vec();
    let mut needed = 0usize;
    // SAFETY: `ghostty_paste_encode` mutates `scratch` in place and writes required size into `needed`.
    let rc = unsafe {
        sys::ghostty_paste_encode(
            scratch.as_mut_ptr().cast::<c_char>(),
            scratch.len(),
            bracketed,
            ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    if rc == sys::GHOSTTY_SUCCESS && needed == 0 {
        return Ok(Vec::new());
    }
    if rc != sys::GHOSTTY_OUT_OF_SPACE {
        return Err(VtError::from_code(rc));
    }

    let mut out = vec![0u8; needed];
    let mut written = 0usize;
    // SAFETY: `out` has capacity `needed`; retrying with mutated `scratch` is documented idempotent.
    check_result(unsafe {
        sys::ghostty_paste_encode(
            scratch.as_mut_ptr().cast::<c_char>(),
            scratch.len(),
            bracketed,
            out.as_mut_ptr(),
            out.len(),
            &mut written,
        )
    })?;
    out.truncate(written);
    Ok(out)
}

/// Encodes a DEC `?1004h` focus event (`\x1b[I` when focused, `\x1b[O` when unfocused).
pub fn encode_focus(focused: bool) -> Result<Vec<u8>, VtError> {
    let ev = if focused {
        sys::GHOSTTY_FOCUS_GAINED
    } else {
        sys::GHOSTTY_FOCUS_LOST
    };
    let mut buf = [0u8; 16];
    let mut written = 0usize;
    // SAFETY: `buf` is 16 bytes (focus sequences are 3 bytes).
    check_result(unsafe { sys::ghostty_focus_encode(ev, buf.as_mut_ptr(), buf.len(), &mut written) })?;
    Ok(buf[..written.min(buf.len())].to_vec())
}

/// Format style for [`encode_size_report`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SizeReportStyle {
    Mode2048,
    Csi14t,
    Csi16t,
    Csi18t,
    Csi19t,
}

impl SizeReportStyle {
    const fn to_raw(self) -> sys::GhosttySizeReportStyle {
        match self {
            Self::Mode2048 => sys::GHOSTTY_SIZE_REPORT_MODE_2048,
            Self::Csi14t => sys::GHOSTTY_SIZE_REPORT_CSI_14_T,
            Self::Csi16t => sys::GHOSTTY_SIZE_REPORT_CSI_16_T,
            Self::Csi18t => sys::GHOSTTY_SIZE_REPORT_CSI_18_T,
            Self::Csi19t => sys::GHOSTTY_SIZE_REPORT_CSI_19_T,
        }
    }
}

/// Geometry input for [`encode_size_report`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeReportSize {
    pub rows: u16,
    pub columns: u16,
    pub cell_width: u32,
    pub cell_height: u32,
}

/// Encodes an XTWINOPS or DEC `?2048h` size report sequence.
pub fn encode_size_report(style: SizeReportStyle, size: SizeReportSize) -> Result<Vec<u8>, VtError> {
    let raw = sys::GhosttySizeReportSize {
        rows: size.rows,
        columns: size.columns,
        cell_width: size.cell_width,
        cell_height: size.cell_height,
    };
    let mut buf = [0u8; 64];
    let mut written = 0usize;
    // SAFETY: `raw` is valid for the call; `buf` holds 64 bytes (sufficient for any size report).
    let rc = unsafe {
        sys::ghostty_size_report_encode(style.to_raw(), &raw, buf.as_mut_ptr(), buf.len(), &mut written)
    };
    if rc == sys::GHOSTTY_SUCCESS {
        return Ok(buf[..written.min(buf.len())].to_vec());
    }
    if rc == sys::GHOSTTY_OUT_OF_SPACE {
        let mut heap = vec![0u8; written];
        let mut written2 = 0usize;
        // SAFETY: `heap` has exact `written` capacity.
        check_result(unsafe {
            sys::ghostty_size_report_encode(
                style.to_raw(),
                &raw,
                heap.as_mut_ptr(),
                heap.len(),
                &mut written2,
            )
        })?;
        heap.truncate(written2);
        return Ok(heap);
    }
    Err(VtError::from_code(rc))
}
