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
        let bg = rgb8_to_rgb565(16, 22, 34);
        let ground = rgb8_to_rgb565(46, 60, 82);
        let crab = rgb8_to_rgb565(255, 106, 92);
        let coral = rgb8_to_rgb565(94, 234, 212);
        let text = rgb8_to_rgb565(241, 245, 249);

        let mut cmds = Vec::with_capacity(6 + self.obstacles.len());
        cmds.push(DrawCmd::Clear { color_rgb565: bg });
        cmds.push(DrawCmd::FillRect {
            x: 0,
            y: 360,
            width: 600,
            height: 90,
            color_rgb565: ground,
        });
        cmds.push(DrawCmd::FillRect {
            x: self.player_x.clamp(0, 560),
            y: self.player_y.clamp(40, 328),
            width: 32,
            height: 32,
            color_rgb565: crab,
        });
        for obs in self.obstacles.iter().take(4) {
            if obs.x >= 0 && obs.x < 600 {
                cmds.push(DrawCmd::FillRect {
                    x: obs.x,
                    y: obs.y,
                    width: obs.width,
                    height: obs.height,
                    color_rgb565: coral,
                });
            }
        }
        cmds.push(DrawCmd::DrawText {
            x: 20,
            y: 20,
            text: format!(
                "{} SCORE {} {}",
                self.game_id.to_ascii_uppercase(),
                self.score,
                if self.game_over { "OVER" } else { "LIVE" }
            ),
            color_rgb565: text,
            scale: Some(2),
        });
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
