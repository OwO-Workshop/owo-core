//! Tiered zero-RCE `MiniGame` trait seam, built-in `CrabbyJump`, and hybrid `shm` / `DrawCmd`
//! frame encoding (`CHARTER.md` §5, `v2-master.md` §4.4).

use owo_ctl::DrawCmd;
use serde::{Deserialize, Serialize};

use crate::error::BuddyError;
use crate::hash::rgb8_to_rgb565;

/// Canonical identifier for the built-in first-party mini-game.
pub const CRABBY_JUMP_ID: &str = "crabby-jump";

/// Low-latency player input dispatched via `service.call("buddy", "minigame_input")`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MiniGameInput {
    Jump,
    Left,
    Right,
    Action,
    Pause,
    Quit,
}

impl MiniGameInput {
    pub fn parse(raw: &str) -> Result<Self, BuddyError> {
        match raw {
            "jump" | "up" | "k1" => Ok(Self::Jump),
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "action" | "k2" => Ok(Self::Action),
            "pause" => Ok(Self::Pause),
            "quit" | "k3" => Ok(Self::Quit),
            other => Err(BuddyError::InvalidParams(format!(
                "unknown minigame input '{other}'"
            ))),
        }
    }
}

/// Active obstacle rendered in a mini-game frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MiniGameObstacle {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    #[serde(default)]
    pub scored: bool,
}

/// Compact interactive frame streamed at 30–60 Hz over `stream.open` `shm` (seqlock) and
/// convertible into `< 2 KB` COBS `DrawCmd` batches for `OwO Terminal` Tier 2 `interactive`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MiniGameFrame {
    pub game_id: String,
    pub tick: u64,
    pub running: bool,
    pub game_over: bool,
    pub score: u64,
    pub player_x: i16,
    pub player_y: i16,
    pub player_vy: i16,
    pub jumping: bool,
    pub obstacles: Vec<MiniGameObstacle>,
}

impl MiniGameFrame {
    /// Serializes this frame for `owo_ctl::ShmRegion::write_slot`.
    pub fn encode_shm_bytes(&self) -> Result<Vec<u8>, BuddyError> {
        serde_json::to_vec(self).map_err(|err| BuddyError::json("encode minigame shm frame", err))
    }

    /// Converts this frame into a compact (`< 2 KB` COBS) `600x450` RGB565 `DrawCmd` batch.
    #[must_use]
    pub fn to_hw_draw_cmds(&self) -> Vec<DrawCmd> {
        self.to_hw_draw_cmds_with_sprite(None)
    }

    /// Converts this frame into a crisp `600x450` RGB565 `DrawCmd` batch, optionally blitting an
    /// uploaded `64x64` buddy sprite via `DrawCmd::BlitAsset` instead of the silhouette.
    #[must_use]
    pub fn to_hw_draw_cmds_with_sprite(&self, sprite_blake3: Option<&str>) -> Vec<DrawCmd> {
        let bg = rgb8_to_rgb565(16, 22, 34);
        let panel = rgb8_to_rgb565(26, 32, 48);
        let ground = rgb8_to_rgb565(34, 46, 68);
        let ground_trim = rgb8_to_rgb565(56, 74, 106);
        let horizon = rgb8_to_rgb565(94, 234, 212);
        let crab = rgb8_to_rgb565(255, 106, 92);
        let crab_dark = rgb8_to_rgb565(214, 72, 62);
        let eye_white = rgb8_to_rgb565(248, 250, 252);
        let coral = rgb8_to_rgb565(94, 234, 212);
        let coral_dark = rgb8_to_rgb565(45, 178, 160);
        let amber = rgb8_to_rgb565(251, 191, 36);
        let text = rgb8_to_rgb565(241, 245, 249);

        let mut cmds = Vec::with_capacity(22 + self.obstacles.len() * 3);
        cmds.push(DrawCmd::Clear { color_rgb565: bg });

        // Score HUD bar at top.
        cmds.push(DrawCmd::FillRect {
            x: 16,
            y: 12,
            width: 568,
            height: 44,
            color_rgb565: panel,
        });
        cmds.push(DrawCmd::DrawRect {
            x: 16,
            y: 12,
            width: 568,
            height: 44,
            color_rgb565: if self.game_over { crab } else { horizon },
            stroke_px: 2,
        });
        cmds.push(DrawCmd::DrawText {
            x: 30,
            y: 26,
            text: format!(
                "{}  SCORE {:05}",
                self.game_id.to_ascii_uppercase(),
                self.score
            ),
            color_rgb565: text,
            scale: Some(2),
        });
        cmds.push(DrawCmd::DrawText {
            x: 468,
            y: 26,
            text: if self.game_over {
                "GAME OVER".to_owned()
            } else if !self.running {
                "PAUSED".to_owned()
            } else {
                "LIVE".to_owned()
            },
            color_rgb565: if self.game_over { crab } else { amber },
            scale: Some(2),
        });

        // Sky-ground horizon line & layered seabed ground.
        cmds.push(DrawCmd::FillRect {
            x: 0,
            y: 358,
            width: 600,
            height: 2,
            color_rgb565: horizon,
        });
        cmds.push(DrawCmd::FillRect {
            x: 0,
            y: 360,
            width: 600,
            height: 90,
            color_rgb565: ground,
        });
        cmds.push(DrawCmd::FillRect {
            x: 0,
            y: 372,
            width: 600,
            height: 2,
            color_rgb565: ground_trim,
        });

        // Player crab: real BlitAsset 64x64 sprite clamped cleanly above y = 358 horizon line,
        // else pixel-detailed silhouette.
        let px = self.player_x.clamp(0, 560);
        let py = self.player_y.clamp(60, 328);
        if let Some(hash) = sprite_blake3 {
            cmds.push(DrawCmd::BlitAsset {
                asset_blake3: hash.to_owned(),
                x: px.saturating_sub(16).clamp(0, 536),
                y: py.saturating_sub(34).clamp(60, 294),
                src_x: None,
                src_y: None,
                width: None,
                height: None,
            });
        } else {
            // Crab claws, shell, eyes, and legs.
            cmds.push(DrawCmd::FillRect {
                x: px + 4,
                y: py + 10,
                width: 24,
                height: 14,
                color_rgb565: crab,
            });
            cmds.push(DrawCmd::FillRect {
                x: px,
                y: py + 2,
                width: 8,
                height: 10,
                color_rgb565: crab_dark,
            });
            cmds.push(DrawCmd::FillRect {
                x: px + 24,
                y: py + 2,
                width: 8,
                height: 10,
                color_rgb565: crab_dark,
            });
            cmds.push(DrawCmd::FillRect {
                x: px + 9,
                y: py + 6,
                width: 4,
                height: 5,
                color_rgb565: eye_white,
            });
            cmds.push(DrawCmd::FillRect {
                x: px + 19,
                y: py + 6,
                width: 4,
                height: 5,
                color_rgb565: eye_white,
            });
            cmds.push(DrawCmd::FillRect {
                x: px + 4,
                y: py + 24,
                width: 6,
                height: 8,
                color_rgb565: crab_dark,
            });
            cmds.push(DrawCmd::FillRect {
                x: px + 22,
                y: py + 24,
                width: 6,
                height: 8,
                color_rgb565: crab_dark,
            });
        }

        // Pixel-detailed coral obstacles (bounded to 4 active obstacles).
        for obs in self.obstacles.iter().take(4) {
            if obs.x >= 0 && obs.x < 600 {
                let stalk_w = obs.width.max(8);
                let branch_offset = i16::try_from(obs.height / 3).unwrap_or(i16::MAX);
                let branch_y = obs.y.saturating_add(branch_offset);
                let right_branch_x = obs
                    .x
                    .saturating_add(i16::try_from(stalk_w).unwrap_or(i16::MAX))
                    .saturating_sub(2);
                cmds.push(DrawCmd::FillRect {
                    x: obs.x,
                    y: obs.y,
                    width: stalk_w,
                    height: obs.height,
                    color_rgb565: coral,
                });
                cmds.push(DrawCmd::FillRect {
                    x: obs.x.saturating_sub(4).max(0),
                    y: branch_y,
                    width: 6,
                    height: 6,
                    color_rgb565: coral_dark,
                });
                cmds.push(DrawCmd::FillRect {
                    x: right_branch_x,
                    y: branch_y.saturating_sub(4),
                    width: 6,
                    height: 6,
                    color_rgb565: coral_dark,
                });
            }
        }
        if self.game_over {
            cmds.push(DrawCmd::FillRect {
                x: 40,
                y: 148,
                width: 520,
                height: 80,
                color_rgb565: panel,
            });
            cmds.push(DrawCmd::DrawRect {
                x: 40,
                y: 148,
                width: 520,
                height: 80,
                color_rgb565: crab,
                stroke_px: 2,
            });
            cmds.push(DrawCmd::DrawText {
                x: 56,
                y: 182,
                text: format!("GAME OVER  SCORE {}  [K1/K2 RETRY  K3 EXIT]", self.score),
                color_rgb565: text,
                scale: Some(1),
            });
        }
        cmds.push(DrawCmd::Present);
        cmds
    }
}

/// Outcome of a single mini-game input or simulation tick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MiniGameStepOutcome {
    pub frame: MiniGameFrame,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_cue: Option<String>,
    pub ended: bool,
    pub xp_awarded: u64,
}

/// Tier 2 compiled Rust `MiniGame` trait seam (`CHARTER.md` §5, zero Lua/JS).
pub trait MiniGame: Send + Sync {
    fn id(&self) -> &'static str;
    fn reset(&mut self, seed: u64);
    fn on_input(&mut self, input: MiniGameInput, now_ms: u64) -> MiniGameStepOutcome;
    fn tick(&mut self, dt_ms: u64, now_ms: u64) -> MiniGameStepOutcome;
    fn render_frame(&self) -> MiniGameFrame;
    fn is_running(&self) -> bool;
    fn score(&self) -> u64;
}

const GROUND_Y: i16 = 328;
const PLAYER_X: i16 = 96;
const JUMP_IMPULSE: i16 = -22;
const GRAVITY: i16 = 3;
const OBSTACLE_SPEED_PX: i16 = 12;

/// First-party deterministic side-scrolling jump mini-game (`crabby-jump`).
#[derive(Debug, Clone)]
pub struct CrabbyJump {
    tick: u64,
    running: bool,
    game_over: bool,
    score: u64,
    player_x: i16,
    player_y: i16,
    player_vy: i16,
    obstacles: Vec<MiniGameObstacle>,
    spawn_counter: u64,
    rng_state: u64,
}

impl Default for CrabbyJump {
    fn default() -> Self {
        let mut game = Self {
            tick: 0,
            running: true,
            game_over: false,
            score: 0,
            player_x: PLAYER_X,
            player_y: GROUND_Y,
            player_vy: 0,
            obstacles: Vec::new(),
            spawn_counter: 0,
            rng_state: 0xC0AB_0001,
        };
        game.reset(0xC0AB_0001);
        game
    }
}

impl CrabbyJump {
    fn next_rand(&mut self) -> u64 {
        // Simple deterministic xorshift64 (no external RNG crate, 100% replayable).
        let mut x = self.rng_state.max(1);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        x
    }

    fn is_jumping(&self) -> bool {
        self.player_y < GROUND_Y || self.player_vy != 0
    }

    fn step_physics(&mut self) -> (Option<String>, bool, u64) {
        if !self.running || self.game_over {
            return (None, false, 0);
        }
        self.tick = self.tick.saturating_add(1);

        // Vertical jump physics.
        self.player_y = self.player_y.saturating_add(self.player_vy);
        if self.player_y < GROUND_Y {
            self.player_vy = self.player_vy.saturating_add(GRAVITY);
        } else {
            self.player_y = GROUND_Y;
            self.player_vy = 0;
        }

        // Advance obstacles and score each cleared obstacle strictly once.
        let mut passed = 0u64;
        for obs in &mut self.obstacles {
            obs.x = obs.x.saturating_sub(OBSTACLE_SPEED_PX);
            if !obs.scored && obs.x + (obs.width as i16) < self.player_x {
                obs.scored = true;
                passed = passed.saturating_add(1);
            }
        }
        self.obstacles.retain(|o| o.x + (o.width as i16) > 0);
        self.score = self.score.saturating_add(1 + passed.saturating_mul(10));

        // Deterministic obstacle spawn cadence (bounded to <= 4 active obstacles).
        self.spawn_counter = self.spawn_counter.saturating_add(1);
        if self.spawn_counter >= 28 && self.obstacles.len() < 4 {
            self.spawn_counter = 0;
            let height = 24 + ((self.next_rand() % 3) as u16) * 8;
            self.obstacles.push(MiniGameObstacle {
                x: 580,
                y: 360 - (height as i16),
                width: 22,
                height,
                scored: false,
            });
        }

        // AABB collision check against 32x32 crab hitbox.
        let collided = self.obstacles.iter().any(|obs| {
            let p_right = self.player_x + 32;
            let p_bottom = self.player_y + 32;
            let o_right = obs.x + (obs.width as i16);
            let o_bottom = obs.y + (obs.height as i16);
            self.player_x < o_right
                && p_right > obs.x
                && self.player_y < o_bottom
                && p_bottom > obs.y
        });

        if collided {
            self.game_over = true;
            self.running = false;
            let xp = (self.score / 5).max(1);
            return (Some("minigame.gameover".to_owned()), true, xp);
        }

        let cue = if passed > 0 {
            Some("minigame.score".to_owned())
        } else {
            None
        };
        (cue, false, 0)
    }
}

impl MiniGame for CrabbyJump {
    fn id(&self) -> &'static str {
        CRABBY_JUMP_ID
    }

    fn reset(&mut self, seed: u64) {
        self.tick = 0;
        self.running = true;
        self.game_over = false;
        self.score = 0;
        self.player_x = PLAYER_X;
        self.player_y = GROUND_Y;
        self.player_vy = 0;
        self.obstacles.clear();
        self.spawn_counter = 20;
        self.rng_state = seed.max(1);
    }

    fn on_input(&mut self, input: MiniGameInput, _now_ms: u64) -> MiniGameStepOutcome {
        let mut audio_cue = None;
        let mut ended = false;
        let mut xp_awarded = 0;

        let mut jumped = false;
        match input {
            MiniGameInput::Jump | MiniGameInput::Action => {
                if self.running && !self.game_over && self.player_y >= GROUND_Y {
                    self.player_vy = JUMP_IMPULSE;
                    audio_cue = Some("minigame.jump".to_owned());
                    jumped = true;
                }
            }
            MiniGameInput::Left => {
                if self.running && !self.game_over {
                    self.player_x = self.player_x.saturating_sub(16).max(24);
                }
            }
            MiniGameInput::Right => {
                if self.running && !self.game_over {
                    self.player_x = self.player_x.saturating_add(16).min(240);
                }
            }
            MiniGameInput::Pause => {
                if !self.game_over {
                    self.running = !self.running;
                }
            }
            MiniGameInput::Quit => {
                self.running = false;
                ended = true;
                xp_awarded = (self.score / 5).max(1);
            }
        }

        if jumped {
            let (step_cue, step_ended, step_xp) = self.step_physics();
            if audio_cue.is_none() {
                audio_cue = step_cue;
            }
            ended |= step_ended;
            xp_awarded = xp_awarded.saturating_add(step_xp);
        }

        MiniGameStepOutcome {
            frame: self.render_frame(),
            audio_cue,
            ended,
            xp_awarded,
        }
    }

    fn tick(&mut self, dt_ms: u64, _now_ms: u64) -> MiniGameStepOutcome {
        if dt_ms == 0 || !self.running || self.game_over {
            return MiniGameStepOutcome {
                frame: self.render_frame(),
                audio_cue: None,
                ended: false,
                xp_awarded: 0,
            };
        }
        // Fixed 33 ms step (~30 Hz), capped to <= 8 steps per call to keep simulation bounded.
        let steps = (dt_ms / 33).clamp(1, 8);
        let mut audio_cue = None;
        let mut ended = false;
        let mut xp_awarded = 0u64;

        for _ in 0..steps {
            let (cue, did_end, xp) = self.step_physics();
            if cue.is_some() {
                audio_cue = cue;
            }
            xp_awarded = xp_awarded.saturating_add(xp);
            if did_end {
                ended = true;
                break;
            }
        }

        MiniGameStepOutcome {
            frame: self.render_frame(),
            audio_cue,
            ended,
            xp_awarded,
        }
    }

    fn render_frame(&self) -> MiniGameFrame {
        MiniGameFrame {
            game_id: self.id().to_owned(),
            tick: self.tick,
            running: self.running,
            game_over: self.game_over,
            score: self.score,
            player_x: self.player_x,
            player_y: self.player_y,
            player_vy: self.player_vy,
            jumping: self.is_jumping(),
            obstacles: self.obstacles.clone(),
        }
    }

    fn is_running(&self) -> bool {
        self.running && !self.game_over
    }

    fn score(&self) -> u64 {
        self.score
    }
}

/// Factory constructing a compiled Tier 2 [`MiniGame`] by ID.
pub fn create_minigame(game_id: &str) -> Result<Box<dyn MiniGame>, BuddyError> {
    match game_id {
        CRABBY_JUMP_ID | "jump" => Ok(Box::new(CrabbyJump::default())),
        other => Err(BuddyError::NotFound(format!(
            "unknown mini-game '{other}' (available: {CRABBY_JUMP_ID})"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crabby_jump_draw_cmds_include_hud_horizon_and_detailed_silhouettes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut game = CrabbyJump::default();
        game.reset(42);
        let _ = game.tick(1_000, 1_000);
        let frame = game.render_frame();

        let cmds = frame.to_hw_draw_cmds();
        for cmd in &cmds {
            cmd.validate()?;
        }
        let fill_count = cmds
            .iter()
            .filter(|c| matches!(c, DrawCmd::FillRect { .. }))
            .count();
        let rect_count = cmds
            .iter()
            .filter(|c| matches!(c, DrawCmd::DrawRect { .. }))
            .count();
        assert!(
            fill_count >= 6,
            "expected sky/horizon/ground + multi-part crab silhouette"
        );
        assert!(rect_count >= 1, "expected HUD card border");
        assert!(matches!(cmds.last(), Some(DrawCmd::Present)));

        let fake_hash = "a".repeat(64);
        let sprite_cmds = frame.to_hw_draw_cmds_with_sprite(Some(&fake_hash));
        for cmd in &sprite_cmds {
            cmd.validate()?;
        }
        assert!(sprite_cmds.iter().any(|c| matches!(
            c,
            DrawCmd::BlitAsset { asset_blake3, .. } if asset_blake3 == &fake_hash
        )));

        // Extreme obstacle dimensions must saturate cleanly without signed i16 overflow.
        let mut extreme = frame;
        extreme.obstacles.push(MiniGameObstacle {
            x: 590,
            y: 300,
            width: u16::MAX,
            height: u16::MAX,
            scored: false,
        });
        for cmd in extreme.to_hw_draw_cmds() {
            cmd.validate()?;
        }
        Ok(())
    }
}
