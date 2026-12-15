//! Differential equivalence tests comparing `GhosttyTerminal` (`libghostty-vt` v1.1.0)
//! directly against `alacritty_terminal::term::Term` (`#349` acceptance criteria).

use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event as AlacEvent, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags as AlacFlags;
use alacritty_terminal::term::{Config as AlacConfig, Osc52, Term, TermMode as AlacMode};
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};

use owo_ghostty_vt::{FeedMode, GhosttyTerminal, TermModes, VtEvent};

#[derive(Clone, Copy)]
struct Dims {
    cols: usize,
    rows: usize,
}

impl Dimensions for Dims {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

#[derive(Clone, Default)]
struct CaptureListener {
    events: Arc<Mutex<Vec<AlacEvent>>>,
}

impl EventListener for CaptureListener {
    fn send_event(&self, event: AlacEvent) {
        if let Ok(mut g) = self.events.lock() {
            g.push(event);
        }
    }
}

struct DifferentialHarness {
    ghostty: GhosttyTerminal,
    alac: Term<CaptureListener>,
    alac_proc: Processor<StdSyncHandler>,
    alac_events: Arc<Mutex<Vec<AlacEvent>>>,
    cols: u16,
    rows: u16,
}

impl DifferentialHarness {
    fn new(cols: u16, rows: u16) -> Result<Self, Box<dyn std::error::Error>> {
        let ghostty = GhosttyTerminal::new(cols, rows)?;
        let listener = CaptureListener::default();
        let alac_events = Arc::clone(&listener.events);
        let cfg = AlacConfig {
            kitty_keyboard: true,
            osc52: Osc52::OnlyCopy,
            ..AlacConfig::default()
        };
        let alac = Term::new(
            cfg,
            &Dims {
                cols: usize::from(cols),
                rows: usize::from(rows),
            },
            listener,
        );
        Ok(Self {
            ghostty,
            alac,
            alac_proc: Processor::new(),
            alac_events,
            cols,
            rows,
        })
    }

    fn feed(&mut self, bytes: &[u8]) -> (Vec<VtEvent>, Vec<AlacEvent>) {
        let mut g_events = Vec::new();
        self.ghostty
            .feed_bytes(bytes, FeedMode::Live, &mut g_events);
        self.alac_proc.advance(&mut self.alac, bytes);
        let a_events = self
            .alac_events
            .lock()
            .map(|mut g| g.drain(..).collect())
            .unwrap_or_default();
        (g_events, a_events)
    }

    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), Box<dyn std::error::Error>> {
        self.cols = cols;
        self.rows = rows;
        self.ghostty.resize(cols, rows)?;
        self.alac.resize(Dims {
            cols: usize::from(cols),
            rows: usize::from(rows),
        });
        Ok(())
    }

    fn alac_visible_lines(&self) -> Vec<String> {
        let grid = self.alac.grid();
        let cursor_row = grid.cursor.point.line.0;
        let cursor_col = grid.cursor.point.column.0;
        (0..usize::from(self.rows))
            .map(|r| {
                let row = &grid[Line(r as i32)];
                let mut s = String::new();
                for c in 0..usize::from(self.cols).min(row.len()) {
                    let cell = &row[Column(c)];
                    if cell.flags.intersects(
                        AlacFlags::WIDE_CHAR_SPACER | AlacFlags::LEADING_WIDE_CHAR_SPACER,
                    ) {
                        continue;
                    }
                    s.push(cell.c);
                    if let Some(zw) = cell.zerowidth() {
                        for &z in zw {
                            s.push(z);
                        }
                    }
                }
                let trimmed = s.trim_end();
                if r as i32 == cursor_row && cursor_col > trimmed.chars().count() {
                    let target = cursor_col.min(usize::from(self.cols));
                    s.chars().take(target).collect()
                } else {
                    trimmed.to_owned()
                }
            })
            .collect()
    }

    fn assert_screen_and_cursor_equal(&self, label: &str) {
        assert_eq!(
            self.ghostty.visible_lines(),
            self.alac_visible_lines(),
            "visible lines diverged at step '{label}'"
        );
        let g_cur = self.ghostty.cursor();
        let a_pt = self.alac.grid().cursor.point;
        assert_eq!(
            (g_cur.col, g_cur.row),
            (a_pt.column.0 as u16, a_pt.line.0.max(0) as u16),
            "cursor position diverged at step '{label}'"
        );
    }
}

#[test]
fn differential_ansi_vt100_scroll_region_insert_delete_and_reflow(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut h = DifferentialHarness::new(20, 6)?;

    let sequences: &[(&str, &[u8])] = &[
        ("plain_lines", b"hello world\r\nsecond line"),
        ("cup_overwrite", b"\x1b[1;7HOwO!!"),
        ("erase_to_eol", b"\x1b[2;7H\x1b[K"),
        ("insert_delete_chars", b"\x1b[1;1H\x1b[2@XX\x1b[1;5H\x1b[2P"),
        ("sgr_and_tabs", b"\r\n\x1b[1;31mRed\tTab\x1b[0m"),
        (
            "decstbm_scroll_region",
            b"\x1b[2;5r\x1b[5;1HL1\r\nL2\r\nL3\x1b[r",
        ),
        ("soft_wrap_line", b"\x1b[6;1H0123456789abcdefghijKLM"),
    ];

    for &(label, seq) in sequences {
        let _ = h.feed(seq);
        h.assert_screen_and_cursor_equal(label);
    }

    // Widen grid -> soft-wrapped line unwraps identically in both engines.
    h.resize(30, 6)?;
    h.assert_screen_and_cursor_equal("reflow_wider_30x6");

    // Narrow grid columns -> non-empty wrapped lines and cursor column match identically.
    h.resize(12, 6)?;
    let g_non_empty: Vec<String> = h
        .ghostty
        .visible_lines()
        .into_iter()
        .filter(|l| !l.is_empty())
        .collect();
    let a_non_empty: Vec<String> = h
        .alac_visible_lines()
        .into_iter()
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(g_non_empty, a_non_empty);
    assert_eq!(
        h.ghostty.cursor().col,
        h.alac.grid().cursor.point.column.0 as u16
    );
    Ok(())
}

#[test]
fn differential_modes_kitty_keyboard_mouse_alt_screen_and_osc52(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut h = DifferentialHarness::new(40, 10)?;

    let mode_seq = concat!(
        "\x1b[?1h",    // APP_CURSOR
        "\x1b[?2004h", // BRACKETED_PASTE
        "\x1b[?1004h", // FOCUS_IN_OUT
        "\x1b[?1002h", // MOUSE_DRAG
        "\x1b[?1006h", // SGR_MOUSE
        "\x1b[>5u",    // Kitty keyboard: DISAMBIGUATE | REPORT_ALTERNATES
        "\x1b]2;diff-title\x07",
        "\x1b]52;c;ZGlmZg==\x07", // base64("diff")
    );
    let (g_events, a_events) = h.feed(mode_seq.as_bytes());

    let gm = h.ghostty.modes();
    let am = *h.alac.mode();
    assert_eq!(
        gm.contains(TermModes::APP_CURSOR),
        am.contains(AlacMode::APP_CURSOR)
    );
    assert_eq!(
        gm.contains(TermModes::BRACKETED_PASTE),
        am.contains(AlacMode::BRACKETED_PASTE)
    );
    assert_eq!(
        gm.contains(TermModes::FOCUS_IN_OUT),
        am.contains(AlacMode::FOCUS_IN_OUT)
    );
    assert_eq!(
        gm.contains(TermModes::MOUSE_DRAG),
        am.contains(AlacMode::MOUSE_DRAG)
    );
    assert_eq!(
        gm.contains(TermModes::SGR_MOUSE),
        am.contains(AlacMode::SGR_MOUSE)
    );
    assert_eq!(
        gm.contains(TermModes::DISAMBIGUATE_ESC_CODES),
        am.contains(AlacMode::DISAMBIGUATE_ESC_CODES)
    );
    assert_eq!(
        gm.contains(TermModes::REPORT_ALTERNATE_KEYS),
        am.contains(AlacMode::REPORT_ALTERNATE_KEYS)
    );

    assert!(g_events
        .iter()
        .any(|e| matches!(e, VtEvent::TitleChanged(Some(t)) if t == "diff-title")));
    assert!(a_events
        .iter()
        .any(|e| matches!(e, AlacEvent::Title(t) if t == "diff-title")));

    assert!(g_events
        .iter()
        .any(|e| matches!(e, VtEvent::ClipboardStore(s) if s == "diff")));
    assert!(a_events
        .iter()
        .any(|e| matches!(e, AlacEvent::ClipboardStore(_, s) if s == "diff")));

    // Alternate screen round-trip matches identically.
    let _ = h.feed(b"primary\x1b[?1049h\x1b[Halternate");
    h.assert_screen_and_cursor_equal("alt_screen_active");
    let _ = h.feed(b"\x1b[?1049l");
    h.assert_screen_and_cursor_equal("alt_screen_restored");

    // Cursor-row trailing space preservation (matches AlacrittyVt contract in boring_shell).
    let _ = h.feed("\x1b[2J\x1b[H\u{2713} ".as_bytes());
    h.assert_screen_and_cursor_equal("cursor_row_trailing_space");
    assert_eq!(h.ghostty.visible_lines()[0], "\u{2713} ");
    Ok(())
}
