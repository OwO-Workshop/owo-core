use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::{
    clock::ManualClock,
    headless::DOUBLE_TAP_WINDOW_MS as WINDOW,
    shell::{BoringShell, CustomSessionPreset, PtyShellAction, SessionWorkspaceMode},
};
type Result = std::result::Result<(), Box<dyn std::error::Error>>;

fn key(s: &str) -> InjectEvent {
    InjectEvent::KeyTap {
        key: s.into(),
        modifiers: vec!["cmd".into()],
        count: 1,
    }
}
fn click(s: &str) -> InjectEvent {
    InjectEvent::PointerClick {
        x: 0.,
        y: 0.,
        button: Some("left".into()),
        count: 1,
        target_id: Some(s.into()),
                meta: false,
    }
}
fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events,
        extra: Default::default(),
    }
}

#[test]
fn pending_shortcut_is_cancelled_on_blur() -> Result {
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let clock = ManualClock::new(10);
    shell.inject_batch(&batch(vec![key("n")]), &clock)?;
    shell.on_window_blur();
    assert!(!shell.poll_pending_chords(10 + WINDOW));
    assert!(shell.take_pty_actions().is_empty());
    Ok(())
}
#[test]
fn shortcut_window_has_one_unambiguous_deadline() -> Result {
    for delay in 0..=WINDOW + 2 {
        let mut shell = BoringShell::with_v16_live_workspace(None, None);
        let clock = ManualClock::new(10);
        shell.inject_batch(&batch(vec![key("n")]), &clock)?;
        clock.advance_ms(delay);
        let report = shell.inject_batch(&batch(vec![key("n")]), &clock)?;
        assert_eq!(report.session_picker_open, delay < WINDOW, "delay {delay}");
        shell.poll_pending_chords(10 + delay + WINDOW);
        let actions = shell.take_pty_actions();
        assert_eq!(
            actions.len(),
            if delay < WINDOW { 0 } else { 2 },
            "delay {delay}"
        );
        assert!(actions.iter().all(|a| matches!(a,PtyShellAction::CreateSession{agent:Some(name),preset_id:None,..} if name=="shell")));
    }
    Ok(())
}
#[test]
fn editing_tile_retains_identity_workspace_and_command_boundaries() -> Result {
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let clock = ManualClock::new(10);
    let mut tile = CustomSessionPreset {
        id: "stable".into(),
        name: "Before".into(),
        agent_kind: "codex".into(),
        icon: Some("helper".into()),
        command: "my wrapper".into(),
        args: vec!["".into(), "we're here".into(), "a\\b".into()],
        workspace_mode: SessionWorkspaceMode::NewFolder {
            parent_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            prefix: "demo".into(),
        },
        setup_commands: vec!["echo done".into()],
        auth_providers: vec!["anthropic".into(), "openai".into()],
    };
    shell.upsert_custom_session_preset(tile.clone(), true, 10)?;
    let edit = "session_picker_edit_stable";
    shell.inject_batch(&batch(vec![key("n"), key("n"), click(edit)]), &clock)?;
    assert!(shell.session_picker_creating_preset());
    shell.inject_batch(
        &batch(vec![
            key("a"),
            InjectEvent::Text {
                text: "After".into(),
            },
            click("session_picker_preset_save"),
        ]),
        &clock,
    )?;
    tile.name = "After".into();
    assert_eq!(shell.custom_session_presets(), &[tile]);
    assert_eq!(shell.default_session_preset(), Some("stable"));
    assert!(shell.take_pty_actions().is_empty());
    Ok(())
}
#[test]
fn compact_picker_has_distinct_targets_and_keyboard_edit_cancels_cleanly() -> Result {
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let clock = ManualClock::new(10);
    let tile = CustomSessionPreset {
        id: "saved".into(),
        name: "Workspace with a very long saved session title".into(),
        agent_kind: "shell".into(),
        icon: Some("folder".into()),
        command: "zsh".into(),
        args: vec!["-l".into()],
        workspace_mode: SessionWorkspaceMode::Current,
        setup_commands: Vec::new(),
        auth_providers: Vec::new(),
    };
    shell.upsert_custom_session_preset(tile.clone(), true, 10)?;
    shell.inject_batch(&batch(vec![key("n"), key("n")]), &clock)?;
    for width in [320, 480, 1024] {
        let (scene, rects) = shell.build_scene(width, 768, 1.0, 10)?;
        let rect = |id: &str| {
            rects
                .iter()
                .find(|r| r.id == id)
                .ok_or("missing tile target")
        };
        assert!(
            !rects
                .iter()
                .any(|r| r.id.starts_with("session_picker_agent_")),
            "live Cmd+N x2 picker must not render the legacy 9-model AGENT pill bar"
        );
        assert!(
            !scene.texts.iter().any(|t| t.id == "session_picker_agent_lbl"),
            "live Cmd+N x2 picker must not render AGENT label"
        );
        let icon_top_y = scene
            .sprites
            .iter()
            .find(|s| s.id == "session_picker_custom_saved_icon")
            .map(|s| s.y)
            .or_else(|| {
                scene
                    .quads
                    .iter()
                    .filter(|q| q.id.starts_with("session_picker_custom_saved_icon_px_"))
                    .map(|q| q.y)
                    .reduce(f64::min)
            })
            .ok_or("custom tile card must visibly render its PxIcon alongside ★, Edit, and ×")?;
        let star = rect("session_picker_custom_default_saved")?;
        let edit = rect("session_picker_edit_saved")?;
        let delete = rect("session_picker_custom_del_saved")?;
        assert!(star.x + star.width <= edit.x && edit.x + edit.width <= delete.x);
        assert!(
            star.y + star.height <= icon_top_y
                && edit.y + edit.height <= icon_top_y
                && delete.y + delete.height <= icon_top_y,
            "tile icon must sit cleanly below top action controls without overlap"
        );
        let label = scene
            .texts
            .iter()
            .find(|t| t.id == "session_picker_custom_saved_name")
            .ok_or("missing tile name")?;
        assert!(label.text.ends_with("..."));
    }
    shell.inject_batch(&batch(vec![key("enter")]), &clock)?;
    assert!(shell.session_picker_creating_preset());
    shell.inject_batch(
        &batch(vec![
            InjectEvent::Text {
                text: "Discard me".into(),
            },
            click("session_picker_preset_cancel"),
        ]),
        &clock,
    )?;
    assert!(!shell.session_picker_creating_preset());
    assert!(!shell.poll_pending_chords(10 + WINDOW));
    assert_eq!(shell.custom_session_presets(), &[tile]);
    assert!(shell.take_pty_actions().is_empty());
    Ok(())
}

#[test]
fn cmd_n_x2_has_single_builtin_shell_tile_and_default_picker_controls_cmd_n() -> Result {
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let clock = ManualClock::new(100);

    // 1. Open Cmd+N x2 launcher: exactly 1 built-in tile (shell) and no extra built-in agent tiles.
    let res = shell.inject_batch(&batch(vec![key("n"), key("n")]), &clock)?;
    assert!(res.session_picker_open);
    let (_scene, rects) = shell.build_scene(1024, 768, 1.0, 100)?;
    let core_tiles: Vec<&str> = rects
        .iter()
        .filter(|r| r.id.starts_with("session_picker_core_"))
        .map(|r| r.id.as_str())
        .collect();
    assert_eq!(core_tiles, vec!["session_picker_core_live-local-cwd"]);
    assert!(rects.iter().any(|r| r.id == "session_picker_default_shell"));
    assert_eq!(shell.effective_default_session_preset(), "shell");

    // 2. Add a custom preset, mark it as default via the launcher's star button, and verify single Cmd+N spawns it.
    let custom = CustomSessionPreset {
        id: "dev-claude".into(),
        name: "Dev Claude".into(),
        agent_kind: "claude".into(),
        icon: Some("helper".into()),
        command: "claude".into(),
        args: vec!["--continue".into()],
        workspace_mode: SessionWorkspaceMode::Current,
        setup_commands: Vec::new(),
        auth_providers: Vec::new(),
    };
    shell.upsert_custom_session_preset(custom, false, 110)?;
    shell.inject_batch(&batch(vec![click("session_picker_custom_default_dev-claude")]), &clock)?;
    assert_eq!(shell.effective_default_session_preset(), "dev-claude");

    // Close picker and trigger single Cmd+N -> spawns custom preset.
    shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "Escape".into(),
            modifiers: Vec::new(),
            count: 1,
        }]),
        &clock,
    )?;
    let _ = shell.take_pty_actions();
    clock.advance_ms(100);
    shell.inject_batch(&batch(vec![key("n")]), &clock)?;
    assert!(shell.poll_pending_chords(200 + WINDOW));
    let actions = shell.take_pty_actions();
    assert!(
        actions.iter().any(|a| matches!(
            a,
            PtyShellAction::CreateSession {
                preset_id: Some(pid),
                agent: Some(ag),
                ..
            } if pid == "dev-claude" && ag == "claude"
        )),
        "expected single Cmd+N to spawn dev-claude preset, got {actions:?}"
    );

    // 3. Reopen Cmd+N x2 and click the shell tile's star button to switch default back to shell.
    clock.advance_ms(400);
    shell.inject_batch(&batch(vec![key("n"), key("n")]), &clock)?;
    clock.advance_ms(10);
    shell.inject_batch(&batch(vec![click("session_picker_default_shell")]), &clock)?;
    assert_eq!(shell.effective_default_session_preset(), "shell");
    clock.advance_ms(10);
    shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "Escape".into(),
            modifiers: Vec::new(),
            count: 1,
        }]),
        &clock,
    )?;
    let _ = shell.take_pty_actions();
    clock.advance_ms(80);
    shell.inject_batch(&batch(vec![key("n")]), &clock)?;
    assert!(shell.poll_pending_chords(700 + WINDOW));
    let actions = shell.take_pty_actions();
    assert!(
        actions.iter().any(|a| matches!(
            a,
            PtyShellAction::CreateSession {
                preset_id: None,
                agent: Some(ag),
                ..
            } if ag == "shell"
        )),
        "expected single Cmd+N to spawn shell after switching default back, got {actions:?}"
    );
    Ok(())
}

#[test]
fn cmd_n_x2_icon_picker_create_edit_and_keyboard_default_toggle() -> Result {
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    let clock = ManualClock::new(500);

    // 1. Open Cmd+N x2, create a custom tile with explicit icon `helper`.
    shell.inject_batch(
        &batch(vec![
            key("n"),
            key("n"),
            click("session_picker_new_preset"),
            InjectEvent::Text {
                text: "Bot Runner".into(),
            },
            click("session_picker_preset_icon_helper"),
            click("session_picker_preset_save"),
        ]),
        &clock,
    )?;
    assert_eq!(shell.custom_session_presets().len(), 1);
    assert_eq!(shell.custom_session_presets()[0].id, "bot-runner");
    assert_eq!(
        shell.custom_session_presets()[0].icon.as_deref(),
        Some("helper")
    );
    assert_eq!(shell.effective_default_session_preset(), "shell");

    // 2. Edit the tile and switch its icon to `folder`.
    shell.inject_batch(
        &batch(vec![
            click("session_picker_edit_bot-runner"),
            click("session_picker_preset_icon_folder"),
            click("session_picker_preset_save"),
        ]),
        &clock,
    )?;
    assert_eq!(
        shell.custom_session_presets()[0].icon.as_deref(),
        Some("folder")
    );

    // 3. Unmodified `d` KeyTap MUST NOT toggle default or emit chord:cmd+d.
    let plain_d = shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "d".into(),
            modifiers: Vec::new(),
            count: 1,
        }]),
        &clock,
    )?;
    assert_eq!(shell.effective_default_session_preset(), "shell");
    assert!(
        !plain_d
            .dispatched
            .iter()
            .any(|d| d.action.contains("chord:cmd+d")),
        "unmodified 'd' must never emit chord:cmd+d: {:?}",
        plain_d.dispatched
    );

    // 4. Keyboard Cmd+Shift+Enter (AppKit-intercepted) and Cmd+D toggle selected tile default.
    shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "enter".into(),
            modifiers: vec!["cmd".into(), "shift".into()],
            count: 1,
        }]),
        &clock,
    )?;
    assert_eq!(shell.effective_default_session_preset(), "bot-runner");
    shell.inject_batch(&batch(vec![key("d")]), &clock)?;
    assert_eq!(shell.effective_default_session_preset(), "shell");

    // 5. Legacy built-in agent default (e.g. `"claude"` from an older owo.db) normalizes to `"shell"`.
    assert!(shell.set_default_session_preset(Some("bot-runner"), 510));
    assert_eq!(shell.effective_default_session_preset(), "bot-runner");
    assert!(shell.set_default_session_preset(Some("claude"), 520));
    assert_eq!(shell.effective_default_session_preset(), "shell");
    assert_eq!(shell.default_session_preset(), None);

    // 6. Live empty-rail context menu omits legacy 8-model list and offers saved custom tiles.
    shell.inject_batch(
        &batch(vec![InjectEvent::KeyTap {
            key: "Escape".into(),
            modifiers: Vec::new(),
            count: 1,
        }]),
        &clock,
    )?;
    let (_scene, base_rects) = shell.build_scene(1024, 768, 1.0, 530)?;
    let rail = base_rects
        .iter()
        .find(|r| r.id == "left_rail")
        .ok_or("missing left_rail")?;
    shell.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: rail.x + 20.0,
            y: rail.y + rail.height - 80.0,
            button: Some("right".into()),
            count: 1,
            target_id: None,
            meta: false,
        }]),
        &clock,
    )?;
    let (_ctx_scene, ctx_rects) = shell.build_scene(1024, 768, 1.0, 540)?;
    assert!(
        !ctx_rects
            .iter()
            .any(|r| r.id.starts_with("ctx_menu_studio_live-agent-")),
        "live empty-rail menu must not list legacy hardcoded models"
    );
    assert!(
        ctx_rects
            .iter()
            .any(|r| r.id == "ctx_menu_studio_custom-bot-runner"),
        "live empty-rail menu should expose saved custom tile"
    );
    Ok(())
}

#[test]
fn ticket_479_dropping_pi_manifest_surfaces_in_picker_context_menu_default_and_preset_creator() -> Result {
    use owo_ctl::agent_registry::AgentRegistry;
    use owo_mux::left_rail::SessionKind;
    use std::os::unix::fs::DirBuilderExt;

    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let tmp = TempDirGuard(std::env::temp_dir().join(format!(
        "owo-mux-479-pi-drop-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    )));
    let agents_dir = tmp.0.join("agents");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&agents_dir)?;
    std::fs::write(
        agents_dir.join("pi.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": 1,
            "id": "pi",
            "name": "Pi Coding Agent",
            "short_label": "Pi",
            "monogram": "PI",
            "command": "pi",
            "process_aliases": ["pi", "pi-coding-agent"],
            "icon": "helper",
            "show_in_picker": true
        }))?,
    )?;
    // Detection-only manifest with `command: None` must NOT appear as a launchable picker tile.
    std::fs::write(
        agents_dir.join("detect_only.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": 1,
            "id": "detect_only",
            "name": "Detect Only",
            "monogram": "DET",
            "show_in_picker": true
        }))?,
    )?;

    let registry = AgentRegistry::load_from_owo_home(&tmp.0);
    let mut shell = BoringShell::with_v16_live_workspace(None, None);
    shell.set_agent_registry(registry);
    let clock = ManualClock::new(1000);

    // Legacy `session-presets.json` v1 payload (no `icon`/`auth_providers`) remains backward compatible.
    let legacy_presets = owo_mux::session_presets::parse_presets_json(&serde_json::json!([
        {
            "id": "legacy-zsh",
            "name": "Legacy Shell",
            "agent_kind": "shell",
            "workspace_mode": "current",
            "command": "zsh"
        }
    ]));
    assert_eq!(legacy_presets.len(), 1);
    assert_eq!(legacy_presets[0].id, "legacy-zsh");

    // 1. Settings `mux.default_session_preset` includes `"pi"` (and excludes `detect_only`).
    let default_entry = shell
        .settings()
        .entries()
        .iter()
        .find(|e| e.key == "mux.default_session_preset")
        .ok_or("missing mux.default_session_preset")?;
    assert_eq!(
        default_entry.options,
        vec!["shell".to_owned(), "pi".to_owned()]
    );
    assert_eq!(
        shell.settings().session_preset_display_name("pi"),
        "Pi Coding Agent"
    );

    // 2. Cmd+N x2 Picker surfaces `Pi` card and `★` default button inside modal bounds.
    shell.inject_batch(&batch(vec![key("n"), key("n")]), &clock)?;
    let (picker_scene, picker_rects) = shell.build_scene(1024, 768, 1.0, 1010)?;
    let modal = picker_rects
        .iter()
        .find(|r| r.id == "session_picker")
        .ok_or("missing session_picker")?;
    let pi_card = picker_rects
        .iter()
        .find(|r| r.id == "session_picker_agent_pi")
        .ok_or("missing session_picker_agent_pi")?;
    let pi_star = picker_rects
        .iter()
        .find(|r| r.id == "session_picker_default_agent_pi")
        .ok_or("missing session_picker_default_agent_pi")?;
    assert!(
        !picker_rects
            .iter()
            .any(|r| r.id == "session_picker_agent_detect_only"),
        "manifest with command: None must not appear as a launchable picker card"
    );
    assert!(
        pi_card.y + pi_card.height <= modal.y + modal.height + 0.5
            && pi_star.y + pi_star.height <= modal.y + modal.height + 0.5,
        "Pi picker card/star must fit inside modal bounds"
    );
    assert!(picker_scene
        .texts
        .iter()
        .any(|t| t.id == "session_picker_agent_pi_name" && t.text == "Pi"));

    // 3. PresetCreatorDraft infers `agent_kind = "pi"` from `AgentRegistry` and avoids colliding
    //    with registered agent slug `"pi"` when naming a custom preset `"Pi"`.
    shell.inject_batch(
        &batch(vec![
            click("session_picker_new_preset"),
            InjectEvent::Text { text: "Pi".into() },
            click("session_picker_preset_cmd"),
            key("a"),
            InjectEvent::Text {
                text: "pi --continue".into(),
            },
            click("session_picker_preset_save"),
        ]),
        &clock,
    )?;
    assert_eq!(shell.custom_session_presets().len(), 1);
    assert_eq!(shell.custom_session_presets()[0].id, "pi-2");
    assert_eq!(shell.custom_session_presets()[0].agent_kind, "pi");

    // 4. Starring `Pi` sets `mux.default_session_preset = "pi"` and single Cmd+N spawns Pi with `"PI"` monogram.
    shell.inject_batch(
        &batch(vec![
            click("session_picker_default_agent_pi"),
            InjectEvent::KeyTap {
                key: "Escape".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ]),
        &clock,
    )?;
    assert_eq!(shell.effective_default_session_preset(), "pi");
    let _ = shell.take_pty_actions();

    clock.advance_ms(100);
    shell.inject_batch(&batch(vec![key("n")]), &clock)?;
    assert!(shell.poll_pending_chords(1100 + WINDOW));
    let actions = shell.take_pty_actions();
    assert!(
        actions.iter().any(|a| matches!(
            a,
            PtyShellAction::CreateSession {
                preset_id: Some(pid),
                agent: Some(ag),
                ..
            } if pid == "pi" && ag == "pi"
        )),
        "expected Cmd+N to spawn Pi manifest preset"
    );
    let (pi_session_id, pi_session_kind) = {
        let pi_session = shell
            .left_rail()
            .sessions()
            .last()
            .ok_or("missing spawned Pi session")?;
        (pi_session.id.clone(), pi_session.kind.clone())
    };
    assert_eq!(pi_session_kind, SessionKind::agent("pi"));
    let (boring_scene, _) = shell.build_scene(1024, 768, 1.0, 1500)?;
    assert!(
        boring_scene
            .texts
            .iter()
            .any(|t| t.id == format!("session_mono_{pi_session_id}") && t.text == "PI"),
        "Pi tile must render \"PI\" monogram in Boring mode"
    );

    // 5. Empty-rail context menu exposes `Pi` (`ctx_menu_studio_agent-pi`) and clicking it spawns Pi.
    let (_scene, base_rects) = shell.build_scene(1024, 768, 1.0, 1510)?;
    let rail = base_rects
        .iter()
        .find(|r| r.id == "left_rail")
        .ok_or("missing left_rail")?;
    shell.inject_batch(
        &batch(vec![InjectEvent::PointerClick {
            x: rail.x + 20.0,
            y: rail.y + rail.height - 80.0,
            button: Some("right".into()),
            count: 1,
            target_id: None,
            meta: false,
        }]),
        &clock,
    )?;
    let (_ctx_scene, ctx_rects) = shell.build_scene(1024, 768, 1.0, 1520)?;
    assert!(ctx_rects.iter().any(|r| r.id == "ctx_menu_studio_agent-pi"));
    assert!(!ctx_rects
        .iter()
        .any(|r| r.id.starts_with("ctx_menu_studio_live-agent-")));
    let _ = shell.take_pty_actions();
    shell.inject_batch(&batch(vec![click("ctx_menu_studio_agent-pi")]), &clock)?;
    assert_eq!(shell.session_picker_agent_id(), "pi");
    assert!(
        shell.take_pty_actions().iter().any(|a| matches!(
            a,
            PtyShellAction::CreateSession {
                preset_id: Some(pid),
                agent: Some(ag),
                ..
            } if pid == "pi" && ag == "pi"
        )),
        "clicking ctx_menu_studio_agent-pi must spawn a Pi session"
    );

    Ok(())
}
