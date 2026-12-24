//! Opt-in cross-surface [`AudioCmd`] controller with fail-closed `OwO Speak` `Listening`
//! hard-mute and inactive-habitat zero-CPU queue disposal (`CHARTER.md` §5, `v2-master.md` §4.4).

use owo_ctl::AudioCmd;
use serde::{Deserialize, Serialize};

/// Snapshot of audio gating state exposed in `buddy.status` and `StateTable`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioStatus {
    pub display_audio_enabled: bool,
    pub speak_listening: bool,
    pub hw_overlay_muted: bool,
    pub disposed: bool,
    pub effectively_muted: bool,
    pub emitted_cmds: u64,
    pub suppressed_cmds: u64,
}

/// Fail-closed controller governing all opt-in `AudioCmd` emissions from `owo-buddyd`.
///
/// Defaults strictly to `display_audio_enabled = false` (opt-in only).
#[derive(Debug, Clone)]
pub struct AudioController {
    display_audio_enabled: bool,
    speak_listening: bool,
    speak_mute_sent: bool,
    hw_overlay_muted: bool,
    disposed: bool,
    emitted_cmds: u64,
    suppressed_cmds: u64,
}

impl Default for AudioController {
    fn default() -> Self {
        Self {
            display_audio_enabled: false,
            speak_listening: false,
            speak_mute_sent: false,
            hw_overlay_muted: false,
            disposed: true,
            emitted_cmds: 0,
            suppressed_cmds: 0,
        }
    }
}

impl AudioController {
    /// Returns `true` whenever audio output must fail closed (`!display.audio`, `Speak Listening`,
    /// Tier 3 HW overlay mute, or inactive-habitat / shutdown disposed).
    #[must_use]
    pub const fn is_effectively_muted(&self) -> bool {
        !self.display_audio_enabled
            || self.speak_listening
            || self.hw_overlay_muted
            || self.disposed
    }

    #[must_use]
    pub const fn status(&self) -> AudioStatus {
        AudioStatus {
            display_audio_enabled: self.display_audio_enabled,
            speak_listening: self.speak_listening,
            hw_overlay_muted: self.hw_overlay_muted,
            disposed: self.disposed,
            effectively_muted: self.is_effectively_muted(),
            emitted_cmds: self.emitted_cmds,
            suppressed_cmds: self.suppressed_cmds,
        }
    }

    /// Updates `display.audio` opt-in setting gated on whether the visual habitat is active.
    /// When `habitat_active` is `false`, `display_audio_enabled` is recorded without un-disposing
    /// the queue so hidden/minimal biomes emit zero audio.
    pub fn set_display_audio_enabled(&mut self, enabled: bool, habitat_active: bool) -> Vec<AudioCmd> {
        if enabled && habitat_active {
            self.display_audio_enabled = true;
            self.disposed = false;
            if self.speak_mute_sent && !self.is_effectively_muted() {
                self.speak_mute_sent = false;
                self.emitted_cmds = self.emitted_cmds.saturating_add(1);
                return vec![AudioCmd::SetMute {
                    muted: false,
                    reason: Some("speak_idle".to_owned()),
                }];
            }
            Vec::new()
        } else {
            let cmds = self.dispose();
            self.display_audio_enabled = enabled;
            cmds
        }
    }

    /// Re-arms or disposes Buddy audio when `habitat_active()` transitions.
    pub fn set_habitat_active(&mut self, active: bool) -> Vec<AudioCmd> {
        self.set_display_audio_enabled(self.display_audio_enabled, active)
    }

    /// Updates `OwO Speak` `Listening` hard-mute state. Entering `Listening` immediately hard-mutes
    /// and stops active cues across surfaces (emitting zero commands when Buddy audio is disposed).
    pub fn set_speak_listening(&mut self, listening: bool) -> Vec<AudioCmd> {
        if self.speak_listening == listening {
            return Vec::new();
        }
        self.speak_listening = listening;
        if listening {
            if !self.disposed && self.display_audio_enabled {
                self.speak_mute_sent = true;
                self.emitted_cmds = self.emitted_cmds.saturating_add(2);
                vec![
                    AudioCmd::SetMute {
                        muted: true,
                        reason: Some("speak_listening".to_owned()),
                    },
                    AudioCmd::Stop { cue_id: None },
                ]
            } else {
                Vec::new()
            }
        } else if self.speak_mute_sent && !self.is_effectively_muted() {
            self.speak_mute_sent = false;
            self.emitted_cmds = self.emitted_cmds.saturating_add(1);
            vec![AudioCmd::SetMute {
                muted: false,
                reason: Some("speak_idle".to_owned()),
            }]
        } else {
            Vec::new()
        }
    }

    /// Updates Tier 3 hardware overlay mute flag observed from `hw.display_active`.
    pub fn set_hw_overlay_muted(&mut self, muted: bool) {
        self.hw_overlay_muted = muted;
    }

    /// Disposes the audio engine completely (used when the visual habitat is inactive or on clean
    /// daemon shutdown for `0%` idle CPU).
    pub fn dispose(&mut self) -> Vec<AudioCmd> {
        let was_active = !self.disposed && self.display_audio_enabled;
        self.disposed = true;
        if was_active {
            self.emitted_cmds = self.emitted_cmds.saturating_add(1);
            vec![AudioCmd::Stop { cue_id: None }]
        } else {
            Vec::new()
        }
    }

    /// Emits a validated `AudioCmd::PlayCue` iff audio is opted-in and not muted.
    pub fn play_cue(
        &mut self,
        cue_id: impl Into<String>,
        gain: Option<f32>,
        pack_id: Option<String>,
    ) -> Option<AudioCmd> {
        if self.is_effectively_muted() {
            self.suppressed_cmds = self.suppressed_cmds.saturating_add(1);
            return None;
        }
        let cmd = AudioCmd::PlayCue {
            cue_id: cue_id.into(),
            gain: gain.map(|g| g.clamp(0.0, 1.0)),
            pack_id,
        };
        if cmd.validate().is_err() {
            self.suppressed_cmds = self.suppressed_cmds.saturating_add(1);
            return None;
        }
        self.emitted_cmds = self.emitted_cmds.saturating_add(1);
        Some(cmd)
    }
}
