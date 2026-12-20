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

/// Cooldown window after recent active-terminal PTY output during which the cursor is treated
/// as actively streaming (`Q8`: Buddy stays strictly clear of the bottom 3 cursor lines).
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
    pub const fn is_active(&self) -> bool {
        !matches!(self.phase, RoamPhase::Dormant)
    }

    /// Single source of truth for mutual exclusion between habitat Buddy and canvas Buddy:
    /// returns `true` iff Buddy is drawn on the roaming overlay (and hidden inside habitat).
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
    /// opening a habitat SHM minigame, or enabling macOS `Reduce Motion`).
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
                    self.behavior_seq = 0;
                    self.behavior_started_ms = now_ms.saturating_add(dur);
                    self.behavior_until_ms = self
                        .behavior_started_ms
                        .saturating_add(behavior_duration_ms(anim_seed, 0));
                    self.hop_arc = None;
                    self.pos = origin;
                    self.hop_y = 0.0;
                    self.facing_right = landing.0 >= origin.0;
                    self.pose = BuddyPose::Waving;
                    self.badge = BuddyBadge::Star;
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
                        let next =
                            self.pick_behavior(self.behavior_seq, anim_seed, layout, self.pos);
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
                // Q8 guardrail across ALL behaviors: if PTY streaming is active and Buddy is
                // standing in (or hopping toward) the forbidden bottom-3-line cursor zone,
                // immediately relocate to a safe perch/ledge without resetting an already-safe
                // in-flight escape hop.
                let hop_dest_safe = self
                    .hop_arc
                    .is_some_and(|arc| is_point_clear_of_streaming_cursor(arc.to, layout));
                let streaming_unsafe = if !layout.terminal_streaming_active || hop_dest_safe {
                    false
                } else {
                    let behavior_unsafe = match self.behavior {
                        Some(RoamBehavior::InspectCursor {
                            target_x,
                            target_y,
                            safe_streaming_perch,
                            ..
                        }) => {
                            !safe_streaming_perch
                                || !is_point_clear_of_streaming_cursor((target_x, target_y), layout)
                        }
                        Some(RoamBehavior::WalkLedge {
                            start_x, end_x, y, ..
                        }) => {
                            !is_point_clear_of_streaming_cursor((start_x, y), layout)
                                || !is_point_clear_of_streaming_cursor((end_x, y), layout)
                        }
                        Some(RoamBehavior::IdleAntic {
                            anchor_x, anchor_y, ..
                        }) => !is_point_clear_of_streaming_cursor((anchor_x, anchor_y), layout),
                        _ => false,
                    };
                    let pos_unsafe = self.hop_arc.is_none()
                        && !is_point_clear_of_streaming_cursor(
                            (self.pos.0, self.pos.1 + self.hop_y),
                            layout,
                        );
                    behavior_unsafe || pos_unsafe
                };

                if self.behavior.is_none() || now_ms >= self.behavior_until_ms || streaming_unsafe {
                    let next_seq = self.behavior_seq.saturating_add(1);
                    let next = if streaming_unsafe
                        && matches!(self.behavior, Some(RoamBehavior::InspectCursor { .. }))
                    {
                        build_inspect_cursor_behavior(layout).unwrap_or_else(|| {
                            self.pick_behavior(next_seq, anim_seed, layout, self.pos)
                        })
                    } else {
                        self.pick_behavior(next_seq, anim_seed, layout, self.pos)
                    };
                    let entry = clamp_buddy_pos(behavior_entry_pos(&next), layout);
                    let dist = (entry.0 - self.pos.0).hypot(entry.1 - self.pos.1);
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
        if let Some(card_beh) = build_perch_session_behavior(seq, anim_seed, layout) {
            candidates.push(card_beh);
        }
        if let Some(peek_beh) = build_peek_right_panel_behavior(seq, anim_seed, layout) {
            candidates.push(peek_beh);
        }
        candidates.push(build_idle_antic_behavior(
            seq,
            anim_seed,
            layout,
            current_pos,
        ));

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
                if self.hides_habitat_buddy(params.now_ms) {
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
                if self.hides_habitat_buddy(params.now_ms) {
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
        if matches!(self.phase, RoamPhase::Roaming) && self.hop_arc.is_none() {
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

fn finite_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        fallback
    }
}

fn safe_clamp(value: f64, lo: f64, hi: f64) -> f64 {
    let lo = finite_or(lo, 0.0);
    let hi = finite_or(hi, lo).max(lo);
    finite_or(value, lo).clamp(lo, hi)
}

fn sanitize_rect(r: Rect) -> Option<Rect> {
    if r.x.is_finite()
        && r.y.is_finite()
        && r.width.is_finite()
        && r.height.is_finite()
        && r.width >= 0.0
        && r.height >= 0.0
    {
        Some(r)
    } else {
        None
    }
}

fn safe_viewport(layout: &RoamLayoutSnapshot) -> (f64, f64) {
    (
        finite_or(layout.viewport_w, 1_440.0).max(ROAM_BUDDY_SIZE),
        finite_or(layout.viewport_h, 900.0).max(ROAM_BUDDY_SIZE),
    )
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

fn ledge_is_safe_for_streaming(ledge: RoamLedge, layout: &RoamLayoutSnapshot) -> bool {
    if !ledge.x_min.is_finite() || !ledge.x_max.is_finite() || !ledge.surface_y.is_finite() {
        return false;
    }
    if !layout.terminal_streaming_active {
        return true;
    }
    let (_, vh) = safe_viewport(layout);
    let y = safe_clamp(
        ledge.surface_y - ROAM_BUDDY_SIZE + 4.0,
        4.0,
        (vh - ROAM_BUDDY_SIZE - 4.0).max(4.0),
    );
    let mid_x = (ledge.x_min + ledge.x_max) * 0.5;
    is_point_clear_of_streaming_cursor((ledge.x_min, y), layout)
        && is_point_clear_of_streaming_cursor((mid_x, y), layout)
        && is_point_clear_of_streaming_cursor((ledge.x_max - ROAM_BUDDY_SIZE, y), layout)
}

fn pick_safe_ledge(seq: u64, hash: u64, layout: &RoamLayoutSnapshot) -> RoamLedge {
    let (vw, _) = safe_viewport(layout);
    let fallback = RoamLedge {
        kind: RoamLedgeKind::TopBar,
        x_min: 20.0,
        x_max: (vw - ROAM_BUDDY_SIZE - 20.0).max(20.0),
        surface_y: 44.0,
    };
    let safe_ledges: Vec<RoamLedge> = layout
        .ledges
        .iter()
        .copied()
        .filter(|&l| ledge_is_safe_for_streaming(l, layout))
        .collect();
    if safe_ledges.is_empty() {
        return fallback;
    }
    let idx = ((hash.wrapping_add(seq.wrapping_mul(3))) as usize) % safe_ledges.len();
    safe_ledges[idx]
}

fn build_walk_ledge_behavior(
    seq: u64,
    anim_seed: u64,
    layout: &RoamLayoutSnapshot,
) -> RoamBehavior {
    let h = splitmix64(anim_seed ^ seq.wrapping_mul(0x517C_C1B7_2722_0A95));
    let ledge = pick_safe_ledge(seq, h >> 16, layout);
    let (_, vh) = safe_viewport(layout);
    let x_min = finite_or(ledge.x_min, 20.0);
    let x_max = finite_or(ledge.x_max, x_min + ROAM_BUDDY_SIZE).max(x_min);
    let max_x = (x_max - ROAM_BUDDY_SIZE).max(x_min);
    let span = (max_x - x_min).max(0.0);
    let walk_len = span.min(180.0 + (h & 0x7F) as f64);
    let offset = if span > walk_len {
        ((h >> 8) & 0xFF) as f64 / 255.0 * (span - walk_len)
    } else {
        0.0
    };
    let left_x = x_min + offset;
    let right_x = (left_x + walk_len).min(max_x);
    let (start_x, end_x) = if (h & 1) == 0 {
        (left_x, right_x)
    } else {
        (right_x, left_x)
    };
    let y = safe_clamp(
        ledge.surface_y - ROAM_BUDDY_SIZE + 4.0,
        4.0,
        (vh - ROAM_BUDDY_SIZE - 4.0).max(4.0),
    );
    RoamBehavior::WalkLedge {
        ledge_kind: ledge.kind,
        start_x,
        end_x,
        y,
    }
}

fn build_inspect_cursor_behavior(layout: &RoamLayoutSnapshot) -> Option<RoamBehavior> {
    let cursor = sanitize_rect(layout.terminal_cursor?)?;
    let vp = sanitize_rect(layout.terminal_viewport?)?;
    let line_h = finite_or(layout.terminal_line_height, 18.0).max(12.0);
    if layout.terminal_streaming_active {
        // Q8: stay strictly clear of the bottom 3 lines around an actively streaming cursor.
        let clear_px = line_h * STREAMING_CURSOR_CLEAR_LINES;
        let max_safe_bottom = (cursor.y - clear_px).min(vp.bottom() - clear_px);
        let safe_y = max_safe_bottom - ROAM_BUDDY_SIZE;
        if !safe_y.is_finite() || safe_y < vp.y {
            return None;
        }
        let target_x = safe_clamp(
            cursor.x - ROAM_BUDDY_SIZE * 0.5,
            vp.x + 8.0,
            (vp.right() - ROAM_BUDDY_SIZE - 8.0).max(vp.x + 8.0),
        );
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
    let target_y = safe_clamp(
        cursor.bottom() - ROAM_BUDDY_SIZE + 4.0,
        vp.y + 4.0,
        (vp.bottom() - ROAM_BUDDY_SIZE - 4.0).max(vp.y + 4.0),
    );
    Some(RoamBehavior::InspectCursor {
        target_x,
        target_y,
        face_right,
        safe_streaming_perch: false,
    })
}

fn build_perch_session_behavior(
    seq: u64,
    anim_seed: u64,
    layout: &RoamLayoutSnapshot,
) -> Option<RoamBehavior> {
    if layout.busy_alert_cards.is_empty() {
        return None;
    }
    let h = splitmix64(anim_seed ^ seq.wrapping_mul(0x632B_E59B_D9B4_E019));
    let anchor = layout
        .busy_alert_cards
        .iter()
        .find(|c| c.is_alert && sanitize_rect(c.rect).is_some())
        .copied()
        .or_else(|| {
            let valid: Vec<SessionCardAnchor> = layout
                .busy_alert_cards
                .iter()
                .copied()
                .filter(|c| sanitize_rect(c.rect).is_some())
                .collect();
            (!valid.is_empty()).then(|| valid[(h as usize) % valid.len()])
        })?;
    let r = sanitize_rect(anchor.rect)?;
    let target_x = (r.right() - ROAM_BUDDY_SIZE - 8.0).max(r.x + 4.0);
    let target_y = (r.y - ROAM_BUDDY_SIZE + 6.0).max(4.0);
    Some(RoamBehavior::PerchSessionCard {
        target_x,
        target_y,
        is_alert: anchor.is_alert,
    })
}

fn build_peek_right_panel_behavior(
    seq: u64,
    anim_seed: u64,
    layout: &RoamLayoutSnapshot,
) -> Option<RoamBehavior> {
    let valid: Vec<Rect> = layout
        .right_panel_cards
        .iter()
        .copied()
        .filter_map(sanitize_rect)
        .collect();
    if valid.is_empty() {
        return None;
    }
    let (_, vh) = safe_viewport(layout);
    let h = splitmix64(anim_seed ^ seq.wrapping_mul(0x94D0_49BB_1331_11EB));
    let card = valid[(h as usize) % valid.len()];
    let target_x = (card.x - ROAM_BUDDY_SIZE * 0.65).max(4.0);
    let target_y = safe_clamp(
        card.y + (card.height - ROAM_BUDDY_SIZE) * 0.5,
        4.0,
        (vh - ROAM_BUDDY_SIZE - 4.0).max(4.0),
    );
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
    let (_, vh) = safe_viewport(layout);
    let ledge = pick_safe_ledge(seq, h >> 12, layout);
    let x_min = finite_or(ledge.x_min, 20.0);
    let x_max = finite_or(ledge.x_max, x_min + ROAM_BUDDY_SIZE).max(x_min);
    let anchor_x = safe_clamp(
        (x_min + x_max - ROAM_BUDDY_SIZE) * 0.5,
        x_min,
        (x_max - ROAM_BUDDY_SIZE).max(x_min),
    );
    let anchor_y = safe_clamp(
        ledge.surface_y - ROAM_BUDDY_SIZE + 4.0,
        4.0,
        (vh - ROAM_BUDDY_SIZE - 4.0).max(4.0),
    );
    let (anchor_x, anchor_y) = if is_point_clear_of_streaming_cursor((anchor_x, anchor_y), layout) {
        (anchor_x, anchor_y)
    } else {
        clamp_buddy_pos(current_pos, layout)
    };
    RoamBehavior::IdleAntic {
        kind,
        anchor_x,
        anchor_y,
    }
}

fn parabolic_arc(from: (f64, f64), to: (f64, f64), t: f64) -> (f64, f64) {
    let t = safe_clamp(t, 0.0, 1.0);
    let fx = finite_or(from.0, 0.0);
    let fy = finite_or(from.1, 0.0);
    let tx = finite_or(to.0, fx);
    let ty = finite_or(to.1, fy);
    let x = fx + (tx - fx) * t;
    let base_y = fy + (ty - fy) * t;
    let dist = (tx - fx).hypot(ty - fy);
    let peak = safe_clamp(dist * 0.22, 18.0, 72.0);
    let lift = (t * PI).sin() * peak;
    (x, base_y - lift)
}

fn clamp_buddy_pos(pos: (f64, f64), layout: &RoamLayoutSnapshot) -> (f64, f64) {
    let (vw, vh) = safe_viewport(layout);
    let max_x = (vw - ROAM_BUDDY_SIZE).max(0.0);
    let max_y = (vh - ROAM_BUDDY_SIZE).max(0.0);
    (
        safe_clamp(pos.0, 0.0, max_x),
        safe_clamp(pos.1, 0.0, max_y),
    )
}

fn is_point_clear_of_streaming_cursor(pos: (f64, f64), layout: &RoamLayoutSnapshot) -> bool {
    if !layout.terminal_streaming_active {
        return true;
    }
    if !pos.0.is_finite() || !pos.1.is_finite() {
        return false;
    }
    let Some(cursor) = layout.terminal_cursor.and_then(sanitize_rect) else {
        return true;
    };
    let vp = layout.terminal_viewport.and_then(sanitize_rect);
    let overlaps_x = vp.is_none_or(|v| pos.0 + ROAM_BUDDY_SIZE > v.x && pos.0 < v.right());
    if !overlaps_x {
        return true;
    }
    let line_h = finite_or(layout.terminal_line_height, 18.0).max(12.0);
    let clear_px = line_h * STREAMING_CURSOR_CLEAR_LINES;
    let forbidden_top = (cursor.y - clear_px).max(0.0);
    let forbidden_bottom = vp.map_or(cursor.bottom() + clear_px, |v| v.bottom());
    let buddy_bottom = pos.1 + ROAM_BUDDY_SIZE;
    !(buddy_bottom > forbidden_top && pos.1 < forbidden_bottom)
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
                    surface_y: 848.0,
                },
                RoamLedge {
                    kind: RoamLedgeKind::SessionCard,
                    x_min: 18.0,
                    x_max: 246.0,
                    surface_y: 332.0,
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

        assert!(roam.sync_phase(
            ScreensaverPhase::Active,
            320,
            ctx(true, false, 1_000, 42, &layout)
        ));
        assert!(matches!(roam.phase(), RoamPhase::EntryPoof { .. }));
        assert_eq!(roam.pacing_state(1_050), Some(FunAmbientState::ScreensaverBurst));
        assert!(!roam.hides_habitat_buddy(1_050));
        assert!(roam.hides_habitat_buddy(1_120));

        assert!(roam.tick(ctx(true, false, 1_320, 42, &layout)));
        assert_eq!(roam.phase(), RoamPhase::Roaming);
        assert!(roam.hides_habitat_buddy(1_320));
        assert_eq!(roam.pacing_state(1_320), Some(FunAmbientState::ScreensaverRoam));

        assert!(roam.sync_phase(
            ScreensaverPhase::Inactive,
            320,
            ctx(true, false, 2_000, 42, &layout)
        ));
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

        assert!(!roam.sync_phase(
            ScreensaverPhase::Active,
            320,
            ctx(false, false, 1_000, 7, &layout)
        ));
        assert_eq!(roam.phase(), RoamPhase::Dormant);

        assert!(!roam.sync_phase(
            ScreensaverPhase::Active,
            320,
            ctx(true, true, 1_000, 7, &layout)
        ));
        assert_eq!(roam.phase(), RoamPhase::Dormant);
    }

    #[test]
    fn quiet_to_streaming_evacuates_within_hop_duration_without_60hz_livelock() {
        let mut roam = ScreensaverRoamState::new();
        let quiet = rich_layout(false);
        let streaming = rich_layout(true);

        roam.sync_phase(ScreensaverPhase::Active, 300, ctx(true, false, 0, 11, &quiet));
        roam.tick(ctx(true, false, 300, 11, &quiet));
        // Advance one behavior cycle so Buddy lands in InspectCursor { safe_streaming_perch: false }.
        let mut t = 300u64;
        for _ in 0..6 {
            if matches!(
                roam.behavior(),
                Some(RoamBehavior::InspectCursor {
                    safe_streaming_perch: false,
                    ..
                })
            ) {
                break;
            }
            t += 6_000;
            roam.tick(ctx(true, false, t, 11, &quiet));
        }
        // Let the arrival hop finish so Buddy is standing directly beside the cursor.
        t += HOP_DURATION_MS + 16;
        roam.tick(ctx(true, false, t, 11, &quiet));
        assert!(matches!(
            roam.behavior(),
            Some(RoamBehavior::InspectCursor {
                safe_streaming_perch: false,
                ..
            })
        ));
        assert!(!is_point_clear_of_streaming_cursor(roam.pos, &streaming));

        // Now flip streaming active and step in 16ms increments for 400ms (must evacuate, no livelock!).
        for _ in 0..25 {
            t += 16;
            roam.tick(ctx(true, false, t, 11, &streaming));
        }
        assert!(
            is_point_clear_of_streaming_cursor((roam.pos.0, roam.pos.1 + roam.hop_y), &streaming),
            "Buddy must finish relocating clear of streaming cursor within HOP_DURATION_MS"
        );
        assert_eq!(
            roam.pacing_state(t),
            Some(FunAmbientState::ScreensaverRoam),
            "After evacuation hop completes, pacing must return to calm 20 Hz ScreensaverRoam"
        );
    }

    #[test]
    fn all_behaviors_and_ledges_stay_clear_of_streaming_cursor_and_avoid_modulo_aliasing() {
        let mut roam = ScreensaverRoamState::new();
        let quiet = rich_layout(false);
        roam.sync_phase(ScreensaverPhase::Active, 300, ctx(true, false, 0, 99, &quiet));
        roam.tick(ctx(true, false, 300, 99, &quiet));

        let mut saw_walk = false;
        let mut saw_cursor = false;
        let mut saw_card = false;
        let mut saw_right = false;
        let mut saw_antic = false;
        let mut ledge_kinds = Vec::new();

        let mut t = 300u64;
        for _ in 0..20 {
            match roam.behavior() {
                Some(RoamBehavior::WalkLedge { ledge_kind, .. }) => {
                    saw_walk = true;
                    if !ledge_kinds.contains(&ledge_kind) {
                        ledge_kinds.push(ledge_kind);
                    }
                }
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
        assert!(
            ledge_kinds.len() >= 2,
            "WalkLedge must visit multiple distinct ledge kinds even when ledges.len() == candidates.len()"
        );

        // Sweep full behavior cycle under active streaming: NO behavior (including BottomBar) may overlap.
        let streaming = rich_layout(true);
        let mut stream_roam = ScreensaverRoamState::new();
        stream_roam.sync_phase(
            ScreensaverPhase::Active,
            300,
            ctx(true, false, 0, 99, &streaming),
        );
        stream_roam.tick(ctx(true, false, 300, 99, &streaming));
        let mut st = 300u64;
        for _ in 0..15 {
            st += HOP_DURATION_MS + 16;
            stream_roam.tick(ctx(true, false, st, 99, &streaming));
            assert!(
                is_point_clear_of_streaming_cursor(
                    (stream_roam.pos.0, stream_roam.pos.1 + stream_roam.hop_y),
                    &streaming
                ),
                "Behavior {:?} overlapped streaming cursor zone at pos {:?}",
                stream_roam.behavior(),
                stream_roam.pos
            );
            st += 5_500;
            stream_roam.tick(ctx(true, false, st, 99, &streaming));
        }
    }

    #[test]
    fn non_finite_layout_values_never_panic_or_poison_position() {
        let mut roam = ScreensaverRoamState::new();
        let hostile = RoamLayoutSnapshot {
            viewport_w: f64::NAN,
            viewport_h: f64::INFINITY,
            habitat_buddy_pos: (f64::NAN, f64::NEG_INFINITY),
            ledges: vec![RoamLedge {
                kind: RoamLedgeKind::TopBar,
                x_min: f64::NAN,
                x_max: f64::INFINITY,
                surface_y: f64::NAN,
            }],
            busy_alert_cards: vec![SessionCardAnchor {
                rect: Rect::new(f64::NAN, 10.0, 100.0, 62.0),
                is_alert: true,
            }],
            terminal_viewport: Some(Rect::new(f64::NAN, f64::NAN, 400.0, 300.0)),
            terminal_cursor: Some(Rect::new(f64::INFINITY, f64::NAN, 9.0, 18.0)),
            terminal_line_height: f64::NAN,
            terminal_streaming_active: true,
            right_panel_cards: vec![Rect::new(f64::NAN, 50.0, 200.0, 80.0)],
        };
        assert!(roam.sync_phase(
            ScreensaverPhase::Active,
            320,
            ctx(true, false, 0, 1, &hostile)
        ));
        for ms in [100, 320, 4_000, 9_000] {
            roam.tick(ctx(true, false, ms, 1, &hostile));
            assert!(roam.pos.0.is_finite() && roam.pos.1.is_finite() && roam.hop_y.is_finite());
        }
    }
}
