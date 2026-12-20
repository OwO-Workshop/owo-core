//! Pure deterministic Fun-mode Screensaver Buddy window roaming, 5 dynamic layout-aware
//! read-only interactions, and biome-dictated entry/exit poof transitions (`#404`).
//!
//! Driven strictly by `#403`'s [`ScreensaverPhase`] transitions and monotonic `now_ms`
//! (`InjectEvent::AdvanceMs` testable). Emits zero `hit_rects`, never mutates terminal or
//! session state, never duplicates Buddy across habitat + canvas, and drops cleanly to
//! `Dormant` (`0 fps`) in Boring mode or under macOS `Reduce Motion`.

use std::f64::consts::PI;

use crate::anim::splitmix64;
use crate::atlas_cache::{BuddyBadge, BuddyCatalog, BuddyPose, BuddyStyle};
use crate::biome_art;
use crate::frame_pacing::FunAmbientState;
use crate::px_icon::{BuddyAccessory, BuddyHat};
use crate::render_target::{ColorRgba, Rect, RenderScene, SceneQuad};
use crate::screensaver::ScreensaverPhase;
use crate::DisplayMode;

/// Non-interactive visual overlay layer (`CHARTER.md` §5: above panels/ornaments, below popovers/modals).
pub const Z_SCREENSAVER_OVERLAY: u8 = 25;

/// Canonical roaming Buddy draw size in logical points (matches habitat diorama `40x40`).
pub const ROAM_BUDDY_SIZE: f64 = 40.0;

/// Duration of parabolic ledge-to-ledge hop transitions (`~320ms`, brief 60 Hz burst).
pub const HOP_DURATION_MS: u64 = 320;

/// Cooldown window after recent PTY output during which the terminal cursor is treated as
/// actively streaming (`Q8`: Buddy stays strictly clear of the bottom 3 cursor lines).
pub const STREAMING_OUTPUT_COOLDOWN_MS: u64 = 2_500;

/// Minimum vertical clearance in terminal lines above an actively streaming cursor (`Q8`).
pub const STREAMING_CURSOR_CLEAR_LINES: f64 = 3.0;

const MIN_BEHAVIOR_MS: u64 = 3_200;
const MAX_BEHAVIOR_SPAN_MS: u64 = 2_000;
const HOP_THRESHOLD_PX: f64 = 28.0;

/// Live Mux ledge kinds extracted from current layout rects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoamLedgeKind {
    TopBar,
    SessionCard,
    PanelDivider,
    BottomBar,
}

/// Walkable horizontal ledge in logical Mux window coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoamLedge {
    pub kind: RoamLedgeKind,
    pub x_min: f64,
    pub x_max: f64,
    /// Top surface Y where Buddy's feet rest (`buddy.y = surface_y - ROAM_BUDDY_SIZE`).
    pub surface_y: f64,
}

/// Live busy/alert session card anchor in the left rail.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionCardAnchor {
    pub rect: Rect,
    pub is_alert: bool,
}

/// Pure read-only snapshot of live Mux layout rects used by the roaming state machine.
#[derive(Debug, Clone, PartialEq)]
pub struct RoamLayoutSnapshot {
    pub viewport_w: f64,
    pub viewport_h: f64,
    /// Top-left logical coordinate of Buddy inside the left-rail habitat diorama.
    pub habitat_buddy_pos: (f64, f64),
    pub ledges: Vec<RoamLedge>,
    pub busy_alert_cards: Vec<SessionCardAnchor>,
    pub terminal_viewport: Option<Rect>,
    pub terminal_cursor: Option<Rect>,
    pub terminal_line_height: f64,
    pub terminal_streaming_active: bool,
    pub right_panel_cards: Vec<Rect>,
}

impl Default for RoamLayoutSnapshot {
    fn default() -> Self {
        Self {
            viewport_w: 1_440.0,
            viewport_h: 900.0,
            habitat_buddy_pos: (100.0, 96.0),
            ledges: vec![RoamLedge {
                kind: RoamLedgeKind::TopBar,
                x_min: 20.0,
                x_max: 1_380.0,
                surface_y: 44.0,
            }],
            busy_alert_cards: Vec::new(),
            terminal_viewport: None,
            terminal_cursor: None,
            terminal_line_height: 18.0,
            terminal_streaming_active: false,
            right_panel_cards: Vec::new(),
        }
    }
}

/// High-level Screensaver roaming lifecycle phase.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RoamPhase {
    Dormant,
    EntryPoof {
        started_ms: u64,
        duration_ms: u64,
        origin_pos: (f64, f64),
        landing_pos: (f64, f64),
    },
    Roaming,
    ExitPoof {
        started_ms: u64,
        duration_ms: u64,
        roam_pos: (f64, f64),
        habitat_pos: (f64, f64),
    },
}

/// Sub-antics for [`RoamBehavior::IdleAntic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleAnticKind {
    Stretch,
    Hop,
    MiniNap,
}

/// Five read-only dynamic layout-aware behaviors (`#404` Q6).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RoamBehavior {
    /// 1. Walk & hop across live ledges (top bar, session card tops, dividers, bottom telemetry bar).
    WalkLedge {
        ledge_kind: RoamLedgeKind,
        start_x: f64,
        end_x: f64,
        y: f64,
    },
    /// 2. Inspect / poke near the active terminal cursor (staying clear of streaming bottom lines).
    InspectCursor {
        target_x: f64,
        target_y: f64,
        face_right: bool,
        safe_streaming_perch: bool,
    },
    /// 3. Perch on a busy or alert session card in the left rail.
    PerchSessionCard {
        target_x: f64,
        target_y: f64,
        is_alert: bool,
    },
    /// 4. Peek beside an open right-panel ticket or artifact card.
    PeekRightPanel { target_x: f64, target_y: f64 },
    /// 5. Idle antics (stretch, hop, mini-nap on a ledge).
    IdleAntic {
        kind: IdleAnticKind,
        anchor_x: f64,
        anchor_y: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct HopArc {
    started_ms: u64,
    duration_ms: u64,
    from: (f64, f64),
    to: (f64, f64),
}

/// Frame evaluation context passed to [`ScreensaverRoamState::sync_phase`] and [`ScreensaverRoamState::tick`].
#[derive(Debug, Clone, Copy)]
pub struct RoamTickCtx<'a> {
    pub is_fun: bool,
    pub buddy_enabled: bool,
    pub reduce_motion: bool,
    pub now_ms: u64,
    pub anim_seed: u64,
    pub layout: &'a RoamLayoutSnapshot,
}

/// Render context for [`ScreensaverRoamState::append_overlay_scene`].
pub struct RoamRenderParams<'a> {
    pub display_mode: DisplayMode,
    pub buddy_enabled: bool,
    pub reduce_motion: bool,
    pub now_ms: u64,
    pub biome_id: &'a str,
    pub buddy_id: &'a str,
    pub hat: BuddyHat,
    pub accessory: BuddyAccessory,
    pub fallback_poof_colors: [ColorRgba; 4],
    pub buddy_catalog: &'a BuddyCatalog,
}

/// Pure deterministic Screensaver Buddy roaming and poof state machine owned by `BoringShell`.
#[derive(Debug, Clone, PartialEq)]
pub struct ScreensaverRoamState {
    phase: RoamPhase,
    behavior: Option<RoamBehavior>,
    behavior_started_ms: u64,
    behavior_until_ms: u64,
    behavior_seq: u64,
    hop_arc: Option<HopArc>,
    pos: (f64, f64),
    hop_y: f64,
    facing_right: bool,
    pose: BuddyPose,
    badge: BuddyBadge,
    last_tick_ms: u64,
}

impl Default for ScreensaverRoamState {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreensaverRoamState {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            phase: RoamPhase::Dormant,
            behavior: None,
            behavior_started_ms: 0,
            behavior_until_ms: 0,
            behavior_seq: 0,
            hop_arc: None,
            pos: (100.0, 96.0),
            hop_y: 0.0,
            facing_right: true,
            pose: BuddyPose::Typing,
            badge: BuddyBadge::None,
            last_tick_ms: 0,
        }
    }

    #[must_use]
    pub const fn phase(&self) -> RoamPhase {
        self.phase
    }

    #[must_use]
    pub const fn behavior(&self) -> Option<RoamBehavior> {
        self.behavior
    }

    #[must_use]
    pub const fn position(&self) -> (f64, f64) {
        (self.pos.0, self.pos.1 + self.hop_y)
    }

    #[must_use]
    pub const fn facing_right(&self) -> bool {
        self.facing_right
    }

    #[must_use]
    pub const fn is_active(&self) -> bool {
        !matches!(self.phase, RoamPhase::Dormant)
    }

    /// Returns `true` when Buddy is currently outside the left-rail habitat diorama so the
    /// habitat renderer suppresses `habitat_buddy_sprite` (guaranteeing zero duplication).
    #[must_use]
    pub fn hides_habitat_buddy(&self, now_ms: u64) -> bool {
        match self.phase {
            RoamPhase::Dormant => false,
            RoamPhase::EntryPoof {
                started_ms,
                duration_ms,
                ..
            } => {
                let dur = duration_ms.max(1);
                let elapsed = now_ms.saturating_sub(started_ms);
                elapsed.saturating_mul(100) >= dur.saturating_mul(35)
            }
            RoamPhase::Roaming => true,
            RoamPhase::ExitPoof {
                started_ms,
                duration_ms,
                ..
            } => {
                let dur = duration_ms.max(1);
                let elapsed = now_ms.saturating_sub(started_ms);
                elapsed.saturating_mul(100) < dur.saturating_mul(45)
            }
        }
    }

    /// Returns the requested low-power Fun ambient pacing state (`20 Hz` calm roaming,
    /// `60 Hz` brief poof/hop bursts, or `None` when dormant).
    #[must_use]
    pub fn pacing_state(&self, now_ms: u64) -> Option<FunAmbientState> {
        match self.phase {
            RoamPhase::Dormant => None,
            RoamPhase::EntryPoof { .. } | RoamPhase::ExitPoof { .. } => {
                Some(FunAmbientState::ScreensaverBurst)
            }
            RoamPhase::Roaming => {
                if self.hop_arc.is_some() {
                    return Some(FunAmbientState::ScreensaverBurst);
                }
                if let Some(RoamBehavior::IdleAntic {
                    kind: IdleAnticKind::Hop,
                    ..
                }) = self.behavior
                {
                    let elapsed = now_ms.saturating_sub(self.behavior_started_ms);
                    if elapsed % 900 < HOP_DURATION_MS {
                        return Some(FunAmbientState::ScreensaverBurst);
                    }
                }
                Some(FunAmbientState::ScreensaverRoam)
            }
        }
    }

    /// Resets state cleanly to `Dormant` (used when entering Boring mode, disabling Buddy,
    /// or enabling macOS `Reduce Motion`).
    pub fn reset_dormant(&mut self) -> bool {
        let was_active = self.is_active();
        self.phase = RoamPhase::Dormant;
        self.behavior = None;
        self.hop_arc = None;
        self.hop_y = 0.0;
        self.badge = BuddyBadge::None;
        was_active
    }

    /// Reconciles Screensaver lifecycle phase (`Active` vs stopped) and starts biome-dictated
    /// entry/exit poof transitions immediately without blocking human input (`0ms`).
    pub fn sync_phase(
        &mut self,
        screensaver_phase: ScreensaverPhase,
        poof_duration_ms: u64,
        ctx: RoamTickCtx<'_>,
    ) -> bool {
        let RoamTickCtx {
            is_fun,
            buddy_enabled,
            reduce_motion,
            now_ms,
            anim_seed,
            layout,
        } = ctx;
        if !is_fun || !buddy_enabled || reduce_motion {
            return self.reset_dormant();
        }
        let dur = poof_duration_ms.clamp(160, 600);
        match screensaver_phase {
            ScreensaverPhase::Active => match self.phase {
                RoamPhase::Dormant | RoamPhase::ExitPoof { .. } => {
                    let origin = clamp_buddy_pos(layout.habitat_buddy_pos, layout);
                    let first = self.pick_behavior(0, anim_seed, layout, origin);
                    let landing = clamp_buddy_pos(behavior_entry_pos(&first), layout);
                    self.phase = RoamPhase::EntryPoof {
                        started_ms: now_ms,
                        duration_ms: dur,
                        origin_pos: origin,
                        landing_pos: landing,
                    };
                    self.behavior = Some(first);
                    self.behavior_seq = 1;
                    self.behavior_started_ms = now_ms.saturating_add(dur);
                    self.behavior_until_ms = self
                        .behavior_started_ms
                        .saturating_add(behavior_duration_ms(anim_seed, 1));
                    self.hop_arc = None;
                    self.pos = origin;
                    self.hop_y = 0.0;
                    self.facing_right = landing.0 >= origin.0;
                    self.pose = BuddyPose::Waving;
                    self.badge = BuddyBadge::Star;
                    self.last_tick_ms = now_ms;
                    true
                }
                RoamPhase::EntryPoof { .. } | RoamPhase::Roaming => false,
            },
            ScreensaverPhase::Inactive
            | ScreensaverPhase::AwakeCapReached
            | ScreensaverPhase::ScreenLocked => match self.phase {
                RoamPhase::EntryPoof { .. } | RoamPhase::Roaming => {
                    let roam_pos = clamp_buddy_pos((self.pos.0, self.pos.1 + self.hop_y), layout);
                    let habitat_pos = clamp_buddy_pos(layout.habitat_buddy_pos, layout);
                    self.phase = RoamPhase::ExitPoof {
                        started_ms: now_ms,
                        duration_ms: dur,
                        roam_pos,
                        habitat_pos,
                    };
                    self.behavior = None;
                    self.hop_arc = None;
                    self.hop_y = 0.0;
                    self.pos = roam_pos;
                    self.pose = BuddyPose::Waving;
                    self.badge = BuddyBadge::None;
                    self.last_tick_ms = now_ms;
                    true
                }
                RoamPhase::ExitPoof {
                    started_ms,
                    duration_ms,
                    ..
                } => {
                    if now_ms.saturating_sub(started_ms) >= duration_ms {
                        self.reset_dormant()
                    } else {
                        false
                    }
                }
                RoamPhase::Dormant => false,
            },
        }
    }

    /// Advances the roaming and poof state machine deterministically to `ctx.now_ms`.
    /// Returns `true` when visual state is actively animating.
    pub fn tick(&mut self, ctx: RoamTickCtx<'_>) -> bool {
        let RoamTickCtx {
            is_fun,
            buddy_enabled,
            reduce_motion,
            now_ms,
            anim_seed,
            layout,
        } = ctx;
        if !is_fun || !buddy_enabled || reduce_motion {
            return self.reset_dormant();
        }
        self.last_tick_ms = now_ms;

        match self.phase {
            RoamPhase::Dormant => false,
            RoamPhase::EntryPoof {
                started_ms,
                duration_ms,
                origin_pos,
                landing_pos,
            } => {
                let dur = duration_ms.max(1);
                let elapsed = now_ms.saturating_sub(started_ms);
                if elapsed >= dur {
                    self.phase = RoamPhase::Roaming;
                    self.pos = clamp_buddy_pos(landing_pos, layout);
                    self.hop_y = 0.0;
                    self.behavior_started_ms = now_ms;
                    self.behavior_until_ms =
                        now_ms.saturating_add(behavior_duration_ms(anim_seed, self.behavior_seq));
                    if self.behavior.is_none() {
                        let next = self.pick_behavior(self.behavior_seq, anim_seed, layout, self.pos);
                        self.behavior = Some(next);
                    }
                    self.apply_behavior_frame(now_ms, layout);
                    return true;
                }
                let t = (elapsed as f64) / (dur as f64);
                let hop_t = ((t - 0.35) / 0.65).clamp(0.0, 1.0);
                let (x, y) = parabolic_arc(origin_pos, landing_pos, hop_t);
                self.pos = clamp_buddy_pos((x, y), layout);
                self.hop_y = 0.0;
                self.facing_right = landing_pos.0 >= origin_pos.0;
                self.pose = BuddyPose::Waving;
                self.badge = BuddyBadge::Star;
                true
            }
            RoamPhase::ExitPoof {
                started_ms,
                duration_ms,
                roam_pos,
                habitat_pos,
            } => {
                let dur = duration_ms.max(1);
                let elapsed = now_ms.saturating_sub(started_ms);
                if elapsed >= dur {
                    self.reset_dormant();
                    return false;
                }
                let live_habitat = clamp_buddy_pos(layout.habitat_buddy_pos, layout);
                if live_habitat != habitat_pos {
                    self.phase = RoamPhase::ExitPoof {
                        started_ms,
                        duration_ms,
                        roam_pos,
                        habitat_pos: live_habitat,
                    };
                }
                self.pos = clamp_buddy_pos(roam_pos, layout);
                self.hop_y = 0.0;
                self.pose = BuddyPose::Waving;
                true
            }
            RoamPhase::Roaming => {
                // Q8 guardrail: if streaming output is active while Buddy is inspecting (or
                // hopping toward) the bottom 3 lines around the cursor, immediately relocate to
                // a safe high perch above the streaming zone (or another ledge if too tight).
                let cursor_unsafe = match self.behavior {
                    Some(RoamBehavior::InspectCursor {
                        target_y,
                        safe_streaming_perch,
                        ..
                    }) if layout.terminal_streaming_active => {
                        !safe_streaming_perch
                            || !self.is_position_clear_of_streaming_cursor(layout)
                            || !is_y_clear_of_streaming_cursor(target_y, layout)
                    }
                    _ => false,
                };

                if self.behavior.is_none() || now_ms >= self.behavior_until_ms || cursor_unsafe {
                    let next_seq = self.behavior_seq.saturating_add(1);
                    let next = if cursor_unsafe {
                        build_inspect_cursor_behavior(layout)
                            .unwrap_or_else(|| self.pick_behavior(next_seq, anim_seed, layout, self.pos))
                    } else {
                        self.pick_behavior(next_seq, anim_seed, layout, self.pos)
                    };
                    let entry = clamp_buddy_pos(behavior_entry_pos(&next), layout);
                    let dist = hypot(entry.0 - self.pos.0, entry.1 - self.pos.1);
                    if dist > HOP_THRESHOLD_PX {
                        self.hop_arc = Some(HopArc {
                            started_ms: now_ms,
                            duration_ms: HOP_DURATION_MS,
                            from: self.pos,
                            to: entry,
                        });
                    } else {
                        self.hop_arc = None;
                        self.pos = entry;
                    }
                    self.behavior = Some(next);
                    self.behavior_seq = next_seq;
                    self.behavior_started_ms = now_ms;
                    self.behavior_until_ms =
                        now_ms.saturating_add(behavior_duration_ms(anim_seed, next_seq));
                }

                if let Some(arc) = self.hop_arc {
                    let dur = arc.duration_ms.max(1);
                    let elapsed = now_ms.saturating_sub(arc.started_ms);
                    if elapsed >= dur {
                        self.pos = clamp_buddy_pos(arc.to, layout);
                        self.hop_y = 0.0;
                        self.hop_arc = None;
                    } else {
                        let t = (elapsed as f64) / (dur as f64);
                        let (x, y) = parabolic_arc(arc.from, arc.to, t);
                        self.pos = clamp_buddy_pos((x, y), layout);
                        self.hop_y = 0.0;
                        self.facing_right = arc.to.0 >= arc.from.0;
                        self.pose = BuddyPose::Waving;
                        self.badge = BuddyBadge::None;
                        return true;
                    }
                }

                self.apply_behavior_frame(now_ms, layout);
                true
            }
        }
    }

    fn is_position_clear_of_streaming_cursor(&self, layout: &RoamLayoutSnapshot) -> bool {
        if !layout.terminal_streaming_active {
            return true;
        }
        let overlaps_x = layout.terminal_viewport.is_none_or(|vp| {
            self.pos.0 + ROAM_BUDDY_SIZE > vp.x && self.pos.0 < vp.right()
        });
        if !overlaps_x {
            return true;
        }
        is_y_clear_of_streaming_cursor(self.pos.1 + self.hop_y, layout)
    }

    fn apply_behavior_frame(&mut self, now_ms: u64, layout: &RoamLayoutSnapshot) {
        let Some(behavior) = self.behavior else {
            return;
        };
        let elapsed = now_ms.saturating_sub(self.behavior_started_ms);
        let total = self
            .behavior_until_ms
            .saturating_sub(self.behavior_started_ms)
            .max(1);
        let frac = ((elapsed as f64) / (total as f64)).clamp(0.0, 1.0);

        match behavior {
            RoamBehavior::WalkLedge {
                start_x,
                end_x,
                y,
                ..
            } => {
                let x = start_x + (end_x - start_x) * frac;
                let step_hop = -((elapsed % 360) as f64 / 360.0 * PI).sin() * 4.0;
                self.pos = clamp_buddy_pos((x, y), layout);
                self.hop_y = step_hop.round();
                self.facing_right = end_x >= start_x;
                self.pose = BuddyPose::Typing;
                self.badge = BuddyBadge::None;
            }
            RoamBehavior::InspectCursor {
                target_x,
                target_y,
                face_right,
                safe_streaming_perch,
            } => {
                let poke_bob = if safe_streaming_perch {
                    0.0
                } else {
                    -((elapsed % 700) as f64 / 700.0 * PI).sin() * 3.0
                };
                self.pos = clamp_buddy_pos((target_x, target_y), layout);
                self.hop_y = poke_bob.round();
                self.facing_right = face_right;
                self.pose = if safe_streaming_perch {
                    BuddyPose::Typing
                } else {
                    BuddyPose::Waving
                };
                self.badge = BuddyBadge::ThinkingDots;
            }
            RoamBehavior::PerchSessionCard {
                target_x,
                target_y,
                is_alert,
            } => {
                let hop = if is_alert {
                    -((elapsed % 420) as f64 / 420.0 * PI).sin() * 5.0
                } else {
                    0.0
                };
                self.pos = clamp_buddy_pos((target_x, target_y), layout);
                self.hop_y = hop.round();
                self.facing_right = true;
                self.pose = if is_alert {
                    BuddyPose::Waving
                } else {
                    BuddyPose::Typing
                };
                self.badge = if is_alert {
                    BuddyBadge::AlertBang
                } else {
                    BuddyBadge::ThinkingDots
                };
            }
            RoamBehavior::PeekRightPanel { target_x, target_y } => {
                let peek_dx = ((elapsed as f64 / 480.0).sin() * 3.0).round();
                self.pos = clamp_buddy_pos((target_x + peek_dx, target_y), layout);
                self.hop_y = 0.0;
                self.facing_right = true;
                self.pose = BuddyPose::Waving;
                self.badge = BuddyBadge::ThinkingDots;
            }
            RoamBehavior::IdleAntic {
                kind,
                anchor_x,
                anchor_y,
            } => {
                self.pos = clamp_buddy_pos((anchor_x, anchor_y), layout);
                match kind {
                    IdleAnticKind::Stretch => {
                        let stretch = -((elapsed % 1_200) as f64 / 1_200.0 * PI).sin() * 3.0;
                        self.hop_y = stretch.round();
                        self.pose = BuddyPose::Waving;
                        self.badge = BuddyBadge::Star;
                    }
                    IdleAnticKind::Hop => {
                        let cycle = elapsed % 900;
                        let hop = if cycle < HOP_DURATION_MS {
                            -((cycle as f64 / HOP_DURATION_MS as f64) * PI).sin() * 14.0
                        } else {
                            0.0
                        };
                        self.hop_y = hop.round();
                        self.pose = BuddyPose::Waving;
                        self.badge = BuddyBadge::None;
                    }
                    IdleAnticKind::MiniNap => {
                        self.hop_y = 0.0;
                        self.pose = BuddyPose::Snoozing;
                        self.badge = BuddyBadge::SleepZz;
                    }
                }
            }
        }
    }

    fn pick_behavior(
        &self,
        seq: u64,
        anim_seed: u64,
        layout: &RoamLayoutSnapshot,
        current_pos: (f64, f64),
    ) -> RoamBehavior {
        let mut candidates: Vec<RoamBehavior> = Vec::with_capacity(5);
        candidates.push(build_walk_ledge_behavior(seq, anim_seed, layout));
        if let Some(cursor_beh) = build_inspect_cursor_behavior(layout) {
            candidates.push(cursor_beh);
        }
        if let Some(card_beh) = build_perch_session_behavior(seq, layout) {
            candidates.push(card_beh);
        }
        if let Some(peek_beh) = build_peek_right_panel_behavior(seq, layout) {
            candidates.push(peek_beh);
        }
        candidates.push(build_idle_antic_behavior(seq, anim_seed, layout, current_pos));

        let idx = (seq as usize) % candidates.len();
        candidates[idx]
    }

    /// Appends the strictly read-only Screensaver Buddy & biome-dictated poof overlay to `scene`
    /// at [`Z_SCREENSAVER_OVERLAY`] (`25`). Emits ZERO `hit_rects` and zero primitives in Boring
    /// mode or under `Reduce Motion`.
    pub fn append_overlay_scene(&self, scene: &mut RenderScene, params: &RoamRenderParams<'_>) {
        if params.display_mode != DisplayMode::Fun
            || !params.buddy_enabled
            || params.reduce_motion
        {
            return;
        }

        match self.phase {
            RoamPhase::Dormant => {}
            RoamPhase::EntryPoof {
                started_ms,
                duration_ms,
                origin_pos,
                landing_pos,
            } => {
                let dur = duration_ms.max(1) as f64;
                let progress =
                    ((params.now_ms.saturating_sub(started_ms) as f64) / dur).clamp(0.0, 1.0);
                biome_art::append_screensaver_poof_fx(
                    scene,
                    biome_art::PoofFxParams {
                        biome_id: params.biome_id,
                        id_prefix: "screensaver_poof_entry_habitat",
                        center: (
                            origin_pos.0 + ROAM_BUDDY_SIZE * 0.5,
                            origin_pos.1 + ROAM_BUDDY_SIZE * 0.5,
                        ),
                        progress,
                        fallback_colors: params.fallback_poof_colors,
                        z_layer: Z_SCREENSAVER_OVERLAY,
                    },
                );
                if progress >= 0.35 {
                    self.push_roaming_buddy(scene, params);
                }
                if progress >= 0.55 {
                    let land_p = ((progress - 0.55) / 0.45).clamp(0.0, 1.0);
                    biome_art::append_screensaver_poof_fx(
                        scene,
                        biome_art::PoofFxParams {
                            biome_id: params.biome_id,
                            id_prefix: "screensaver_poof_entry_land",
                            center: (
                                landing_pos.0 + ROAM_BUDDY_SIZE * 0.5,
                                landing_pos.1 + ROAM_BUDDY_SIZE * 0.5,
                            ),
                            progress: land_p,
                            fallback_colors: params.fallback_poof_colors,
                            z_layer: Z_SCREENSAVER_OVERLAY,
                        },
                    );
                }
            }
            RoamPhase::Roaming => {
                self.push_roaming_buddy(scene, params);
            }
            RoamPhase::ExitPoof {
                started_ms,
                duration_ms,
                roam_pos,
                habitat_pos,
            } => {
                let dur = duration_ms.max(1) as f64;
                let progress =
                    ((params.now_ms.saturating_sub(started_ms) as f64) / dur).clamp(0.0, 1.0);
                if progress < 0.45 {
                    self.push_roaming_buddy(scene, params);
                }
                biome_art::append_screensaver_poof_fx(
                    scene,
                    biome_art::PoofFxParams {
                        biome_id: params.biome_id,
                        id_prefix: "screensaver_poof_exit_roam",
                        center: (
                            roam_pos.0 + ROAM_BUDDY_SIZE * 0.5,
                            roam_pos.1 + ROAM_BUDDY_SIZE * 0.5,
                        ),
                        progress,
                        fallback_colors: params.fallback_poof_colors,
                        z_layer: Z_SCREENSAVER_OVERLAY,
                    },
                );
                biome_art::append_screensaver_poof_fx(
                    scene,
                    biome_art::PoofFxParams {
                        biome_id: params.biome_id,
                        id_prefix: "screensaver_poof_exit_habitat",
                        center: (
                            habitat_pos.0 + ROAM_BUDDY_SIZE * 0.5,
                            habitat_pos.1 + ROAM_BUDDY_SIZE * 0.5,
                        ),
                        progress,
                        fallback_colors: params.fallback_poof_colors,
                        z_layer: Z_SCREENSAVER_OVERLAY,
                    },
                );
            }
        }
    }

    fn push_roaming_buddy(&self, scene: &mut RenderScene, params: &RoamRenderParams<'_>) {
        let bx = self.pos.0.round();
        let by = (self.pos.1 + self.hop_y).round();
        if self.hop_arc.is_none() {
            scene.push_quad(
                SceneQuad::new(
                    "screensaver_buddy_ground_shadow",
                    "decoration",
                    bx + 9.0,
                    self.pos.1.round() + ROAM_BUDDY_SIZE - 3.0,
                    22.0,
                    3.0,
                    ColorRgba::rgba(0, 0, 0, 128),
                )
                .with_z_layer(Z_SCREENSAVER_OVERLAY),
            );
        }
        let col = self.pose.col_index(params.now_ms, false);
        let rect = Rect::new(bx, by, ROAM_BUDDY_SIZE, ROAM_BUDDY_SIZE);
        params.buddy_catalog.push_buddy_composite(
            scene,
            "screensaver_buddy_sprite",
            params.buddy_id,
            (self.pose, col),
            rect,
            BuddyStyle {
                flip_x: !self.facing_right,
                hat: params.hat,
                accessory: params.accessory,
                badge: self.badge,
                biome_id: params.biome_id,
                z_layer: Z_SCREENSAVER_OVERLAY,
            },
        );
    }
}

fn behavior_duration_ms(anim_seed: u64, seq: u64) -> u64 {
    let h = splitmix64(anim_seed ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    MIN_BEHAVIOR_MS + (h % MAX_BEHAVIOR_SPAN_MS)
}

fn behavior_entry_pos(behavior: &RoamBehavior) -> (f64, f64) {
    match *behavior {
        RoamBehavior::WalkLedge { start_x, y, .. } => (start_x, y),
        RoamBehavior::InspectCursor {
            target_x, target_y, ..
        }
        | RoamBehavior::PerchSessionCard {
            target_x, target_y, ..
        }
        | RoamBehavior::PeekRightPanel { target_x, target_y } => (target_x, target_y),
        RoamBehavior::IdleAntic {
            anchor_x, anchor_y, ..
        } => (anchor_x, anchor_y),
    }
}

fn build_walk_ledge_behavior(
    seq: u64,
    anim_seed: u64,
    layout: &RoamLayoutSnapshot,
) -> RoamBehavior {
    let fallback = RoamLedge {
        kind: RoamLedgeKind::TopBar,
        x_min: 20.0,
        x_max: (layout.viewport_w - ROAM_BUDDY_SIZE - 20.0).max(20.0),
        surface_y: 44.0,
    };
    let ledge = if layout.ledges.is_empty() {
        fallback
    } else {
        layout.ledges[(seq as usize) % layout.ledges.len()]
    };
    let max_x = (ledge.x_max - ROAM_BUDDY_SIZE).max(ledge.x_min);
    let span = (max_x - ledge.x_min).max(0.0);
    let h = splitmix64(anim_seed ^ seq.wrapping_mul(0x517C_C1B7_2722_0A95));
    let walk_len = span.min(180.0 + (h & 0x7F) as f64);
    let offset = if span > walk_len {
        ((h >> 8) & 0xFF) as f64 / 255.0 * (span - walk_len)
    } else {
        0.0
    };
    let left_x = ledge.x_min + offset;
    let right_x = (left_x + walk_len).min(max_x);
    let (start_x, end_x) = if (h & 1) == 0 {
        (left_x, right_x)
    } else {
        (right_x, left_x)
    };
    let y = (ledge.surface_y - ROAM_BUDDY_SIZE + 4.0)
        .clamp(4.0, (layout.viewport_h - ROAM_BUDDY_SIZE - 4.0).max(4.0));
    RoamBehavior::WalkLedge {
        ledge_kind: ledge.kind,
        start_x,
        end_x,
        y,
    }
}

fn build_inspect_cursor_behavior(layout: &RoamLayoutSnapshot) -> Option<RoamBehavior> {
    let cursor = layout.terminal_cursor?;
    let vp = layout.terminal_viewport?;
    let line_h = layout.terminal_line_height.max(12.0);
    if layout.terminal_streaming_active {
        // Q8: stay strictly clear of the bottom 3 lines around an actively streaming cursor.
        let clear_px = line_h * STREAMING_CURSOR_CLEAR_LINES;
        let max_safe_bottom = (cursor.y - clear_px).min(vp.bottom() - clear_px);
        let safe_y = max_safe_bottom - ROAM_BUDDY_SIZE;
        if safe_y < vp.y {
            return None;
        }
        let target_x = (cursor.x - ROAM_BUDDY_SIZE * 0.5)
            .clamp(vp.x + 8.0, (vp.right() - ROAM_BUDDY_SIZE - 8.0).max(vp.x + 8.0));
        return Some(RoamBehavior::InspectCursor {
            target_x,
            target_y: safe_y,
            face_right: cursor.x >= target_x + ROAM_BUDDY_SIZE * 0.5,
            safe_streaming_perch: true,
        });
    }

    let prefer_right_x = cursor.right() + 10.0;
    let (target_x, face_right) = if prefer_right_x + ROAM_BUDDY_SIZE + 8.0 <= vp.right() {
        (prefer_right_x, false)
    } else {
        ((cursor.x - ROAM_BUDDY_SIZE - 10.0).max(vp.x + 8.0), true)
    };
    let target_y = (cursor.bottom() - ROAM_BUDDY_SIZE + 4.0)
        .clamp(vp.y + 4.0, (vp.bottom() - ROAM_BUDDY_SIZE - 4.0).max(vp.y + 4.0));
    Some(RoamBehavior::InspectCursor {
        target_x,
        target_y,
        face_right,
        safe_streaming_perch: false,
    })
}

fn build_perch_session_behavior(seq: u64, layout: &RoamLayoutSnapshot) -> Option<RoamBehavior> {
    if layout.busy_alert_cards.is_empty() {
        return None;
    }
    let anchor = layout
        .busy_alert_cards
        .iter()
        .find(|c| c.is_alert)
        .copied()
        .unwrap_or_else(|| {
            layout.busy_alert_cards[(seq as usize) % layout.busy_alert_cards.len()]
        });
    let target_x = (anchor.rect.right() - ROAM_BUDDY_SIZE - 8.0).max(anchor.rect.x + 4.0);
    let target_y = (anchor.rect.y - ROAM_BUDDY_SIZE + 6.0).max(4.0);
    Some(RoamBehavior::PerchSessionCard {
        target_x,
        target_y,
        is_alert: anchor.is_alert,
    })
}

fn build_peek_right_panel_behavior(seq: u64, layout: &RoamLayoutSnapshot) -> Option<RoamBehavior> {
    if layout.right_panel_cards.is_empty() {
        return None;
    }
    let card = layout.right_panel_cards[(seq as usize) % layout.right_panel_cards.len()];
    let target_x = (card.x - ROAM_BUDDY_SIZE * 0.65).max(4.0);
    let target_y = (card.y + (card.height - ROAM_BUDDY_SIZE) * 0.5)
        .clamp(4.0, (layout.viewport_h - ROAM_BUDDY_SIZE - 4.0).max(4.0));
    Some(RoamBehavior::PeekRightPanel { target_x, target_y })
}

fn build_idle_antic_behavior(
    seq: u64,
    anim_seed: u64,
    layout: &RoamLayoutSnapshot,
    current_pos: (f64, f64),
) -> RoamBehavior {
    let kinds = [IdleAnticKind::Stretch, IdleAnticKind::Hop, IdleAnticKind::MiniNap];
    let h = splitmix64(anim_seed ^ seq.wrapping_mul(0x2545_F491_4F6C_DD1D));
    let kind = kinds[(h as usize) % kinds.len()];
    let (anchor_x, anchor_y) = if let Some(ledge) = layout.ledges.get((seq as usize) % layout.ledges.len().max(1)) {
        let cx = ((ledge.x_min + ledge.x_max - ROAM_BUDDY_SIZE) * 0.5)
            .clamp(ledge.x_min, (ledge.x_max - ROAM_BUDDY_SIZE).max(ledge.x_min));
        let cy = (ledge.surface_y - ROAM_BUDDY_SIZE + 4.0)
            .clamp(4.0, (layout.viewport_h - ROAM_BUDDY_SIZE - 4.0).max(4.0));
        (cx, cy)
    } else {
        current_pos
    };
    RoamBehavior::IdleAntic {
        kind,
        anchor_x,
        anchor_y,
    }
}

fn parabolic_arc(from: (f64, f64), to: (f64, f64), t: f64) -> (f64, f64) {
    let t = t.clamp(0.0, 1.0);
    let x = from.0 + (to.0 - from.0) * t;
    let base_y = from.1 + (to.1 - from.1) * t;
    let dist = hypot(to.0 - from.0, to.1 - from.1);
    let peak = (dist * 0.22).clamp(18.0, 72.0);
    let lift = (t * PI).sin() * peak;
    (x, base_y - lift)
}

fn clamp_buddy_pos(pos: (f64, f64), layout: &RoamLayoutSnapshot) -> (f64, f64) {
    let max_x = (layout.viewport_w - ROAM_BUDDY_SIZE).max(0.0);
    let max_y = (layout.viewport_h - ROAM_BUDDY_SIZE).max(0.0);
    (pos.0.clamp(0.0, max_x), pos.1.clamp(0.0, max_y))
}

fn is_y_clear_of_streaming_cursor(buddy_top: f64, layout: &RoamLayoutSnapshot) -> bool {
    let Some(cursor) = layout.terminal_cursor else {
        return true;
    };
    let line_h = layout.terminal_line_height.max(12.0);
    let clear_px = line_h * STREAMING_CURSOR_CLEAR_LINES;
    let forbidden_top = (cursor.y - clear_px).max(0.0);
    let forbidden_bottom = layout
        .terminal_viewport
        .map_or(cursor.bottom() + clear_px, |vp| vp.bottom());
    let buddy_bottom = buddy_top + ROAM_BUDDY_SIZE;
    !(buddy_bottom > forbidden_top && buddy_top < forbidden_bottom)
}

fn hypot(dx: f64, dy: f64) -> f64 {
    (dx * dx + dy * dy).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rich_layout(streaming: bool) -> RoamLayoutSnapshot {
        RoamLayoutSnapshot {
            viewport_w: 1_440.0,
            viewport_h: 900.0,
            habitat_buddy_pos: (102.0, 96.0),
            ledges: vec![
                RoamLedge {
                    kind: RoamLedgeKind::TopBar,
                    x_min: 12.0,
                    x_max: 1_428.0,
                    surface_y: 44.0,
                },
                RoamLedge {
                    kind: RoamLedgeKind::SessionCard,
                    x_min: 18.0,
                    x_max: 246.0,
                    surface_y: 260.0,
                },
                RoamLedge {
                    kind: RoamLedgeKind::PanelDivider,
                    x_min: 270.0,
                    x_max: 1_100.0,
                    surface_y: 52.0,
                },
                RoamLedge {
                    kind: RoamLedgeKind::BottomBar,
                    x_min: 270.0,
                    x_max: 1_100.0,
                    surface_y: 860.0,
                },
            ],
            busy_alert_cards: vec![SessionCardAnchor {
                rect: Rect::new(18.0, 260.0, 228.0, 62.0),
                is_alert: true,
            }],
            terminal_viewport: Some(Rect::new(274.0, 60.0, 820.0, 780.0)),
            terminal_cursor: Some(Rect::new(420.0, 780.0, 9.0, 18.0)),
            terminal_line_height: 18.0,
            terminal_streaming_active: streaming,
            right_panel_cards: vec![Rect::new(1_120.0, 180.0, 290.0, 76.0)],
        }
    }

    fn ctx<'a>(
        is_fun: bool,
        reduce_motion: bool,
        now_ms: u64,
        anim_seed: u64,
        layout: &'a RoamLayoutSnapshot,
    ) -> RoamTickCtx<'a> {
        RoamTickCtx {
            is_fun,
            buddy_enabled: true,
            reduce_motion,
            now_ms,
            anim_seed,
            layout,
        }
    }

    #[test]
    fn entry_roam_exit_poof_lifecycle_never_duplicates_buddy_and_paces_correctly() {
        let mut roam = ScreensaverRoamState::new();
        let layout = rich_layout(false);

        assert!(!roam.is_active());
        assert!(!roam.hides_habitat_buddy(1_000));
        assert_eq!(roam.pacing_state(1_000), None);

        // Enter Screensaver -> EntryPoof (60 Hz burst).
        assert!(roam.sync_phase(ScreensaverPhase::Active, 320, ctx(true, false, 1_000, 42, &layout)));
        assert!(matches!(roam.phase(), RoamPhase::EntryPoof { .. }));
        assert_eq!(roam.pacing_state(1_050), Some(FunAmbientState::ScreensaverBurst));
        // Before 35% of EntryPoof, Buddy is still in habitat; at 35%+, habitat buddy hides.
        assert!(!roam.hides_habitat_buddy(1_050));
        assert!(roam.hides_habitat_buddy(1_120));

        // After 320ms -> Roaming (20 Hz calm).
        assert!(roam.tick(ctx(true, false, 1_320, 42, &layout)));
        assert_eq!(roam.phase(), RoamPhase::Roaming);
        assert!(roam.hides_habitat_buddy(1_320));
        assert_eq!(roam.pacing_state(1_320), Some(FunAmbientState::ScreensaverRoam));

        // Stop Screensaver -> simultaneous ExitPoof (60 Hz burst), then Dormant after 320ms.
        assert!(roam.sync_phase(ScreensaverPhase::Inactive, 320, ctx(true, false, 2_000, 42, &layout)));
        assert!(matches!(roam.phase(), RoamPhase::ExitPoof { .. }));
        assert_eq!(roam.pacing_state(2_050), Some(FunAmbientState::ScreensaverBurst));
        assert!(roam.hides_habitat_buddy(2_050));
        assert!(!roam.hides_habitat_buddy(2_160));

        assert!(!roam.tick(ctx(true, false, 2_320, 42, &layout)));
        assert_eq!(roam.phase(), RoamPhase::Dormant);
        assert!(!roam.hides_habitat_buddy(2_320));
        assert_eq!(roam.pacing_state(2_320), None);
    }

    #[test]
    fn boring_mode_and_reduce_motion_suppress_roaming_completely() {
        let mut roam = ScreensaverRoamState::new();
        let layout = rich_layout(false);

        assert!(!roam.sync_phase(ScreensaverPhase::Active, 320, ctx(false, false, 1_000, 7, &layout)));
        assert_eq!(roam.phase(), RoamPhase::Dormant);

        assert!(!roam.sync_phase(ScreensaverPhase::Active, 320, ctx(true, true, 1_000, 7, &layout)));
        assert_eq!(roam.phase(), RoamPhase::Dormant);
    }

    #[test]
    fn cycles_all_five_dynamic_behaviors_and_keeps_streaming_cursor_clear() {
        let mut roam = ScreensaverRoamState::new();
        let quiet = rich_layout(false);
        roam.sync_phase(ScreensaverPhase::Active, 300, ctx(true, false, 0, 99, &quiet));
        roam.tick(ctx(true, false, 300, 99, &quiet));

        let mut saw_walk = false;
        let mut saw_cursor = false;
        let mut saw_card = false;
        let mut saw_right = false;
        let mut saw_antic = false;

        let mut t = 300u64;
        for _ in 0..8 {
            match roam.behavior() {
                Some(RoamBehavior::WalkLedge { .. }) => saw_walk = true,
                Some(RoamBehavior::InspectCursor { .. }) => saw_cursor = true,
                Some(RoamBehavior::PerchSessionCard { .. }) => saw_card = true,
                Some(RoamBehavior::PeekRightPanel { .. }) => saw_right = true,
                Some(RoamBehavior::IdleAntic { .. }) => saw_antic = true,
                None => {}
            }
            t += 6_000;
            roam.tick(ctx(true, false, t, 99, &quiet));
        }
        assert!(saw_walk && saw_cursor && saw_card && saw_right && saw_antic);

        // Q8: Active streaming cursor keeps Buddy strictly above bottom 3 cursor lines.
        let streaming = rich_layout(true);
        let cursor = streaming
            .terminal_cursor
            .unwrap_or_else(|| Rect::new(0.0, 0.0, 0.0, 0.0));
        assert!(streaming.terminal_cursor.is_some());
        let beh = build_inspect_cursor_behavior(&streaming);
        assert!(matches!(
            beh,
            Some(RoamBehavior::InspectCursor {
                safe_streaming_perch: true,
                ..
            })
        ));
        if let Some(RoamBehavior::InspectCursor { target_y, .. }) = beh {
            let buddy_bottom = target_y + ROAM_BUDDY_SIZE;
            assert!(
                buddy_bottom <= cursor.y - 3.0 * streaming.terminal_line_height + 0.01,
                "Buddy bottom {buddy_bottom} must stay >= 3 lines above streaming cursor y {}",
                cursor.y
            );
        }
    }
}
