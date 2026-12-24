//! TDD test suite for `owo-ctl` v2 data models, validators, DTOs, un-gated `Clock`/`UptimeClock`,
//! and Wave 1 crate-root re-exports (Refs #17).

use std::path::Path;
use std::time::Duration;

use owo_ctl::{
    APP_NAP_PING_INTERVAL_MS, AbilityManifest, ArtifactKind, ArtifactRef,
    AudioCmd, CaptureRequest, CaptureResult, Clock, CommandSpec, ConfigChangedParams,
    ConfigSetEntry, ConfigSetParams, ConfigSetResult, CtlError, DrawCmd, ErrorCode, ErrorObject,
    EventEmitParams, EventSpec, EventSubscribeParams, EventSubscribeResult, HelloResult,
    HelloSnapshot, HubDrainingParams, HubDrainingReason, HubHandoffMode, InjectBatchParams,
    InjectEvent, LayoutRect, MacroLayerSpec, MacroLayerTrigger, PROTOCOL_NAME, PROTOCOL_VERSION,
    RegisterParams, Reversibility, RiskTier, RpcCancelParams, RpcCancelResult,
    StateDeltaParams, StateWatchParams, StateWatchResult, StreamFdKind, StreamOpenNotify,
    StreamOpenParams, StreamOpenResult, StreamTransport, SummaryState, SurfaceSpec, ThemePreset,
    UptimeClock, WAKE_JITTER_MAX_MS, WAKE_JITTER_MIN_MS, is_reserved_host_id, is_reserved_owo_service_id,
    is_security_error, is_valid_command_name, is_valid_config_key, is_valid_host_id,
    is_valid_owo_prefixed_name, is_valid_remote_host_id, is_valid_service_id,
    is_valid_third_party_service_id, resolve_socket_path_with_home, strip_ansi, validate_host_id,
    validate_third_party_service_id,
};
use serde_json::{Map, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn ability_manifest_v2_roundtrip_extra_macro_layers_reversibility_and_open_enums() -> TestResult {
    let raw = json!({
        "commands": [
            {
                "name": "synth-pro.set_voice_count",
                "description": "Update active polyphony voices.",
                "input_schema": { "type": "object" },
                "output_schema": { "type": "object" },
                "risk_tier": "quantum_write",
                "requires_approval": false,
                "idempotent": true,
                "reversibility": "compensatable",
                "x-owo-scope": "product"
            },
            {
                "name": "synth-pro.purge_bank",
                "description": "Erase local patch bank.",
                "input_schema": { "type": "object" },
                "output_schema": { "type": "object" },
                "risk_tier": "write",
                "requires_approval": true,
                "reversibility": "future_undo_mode"
            }
        ],
        "events": [
            {
                "topic": "synth.state.changed",
                "description": "State updated.",
                "future_event_hint": 42
            }
        ],
        "surfaces": [
            {
                "surface": "synth",
                "path": "patch-bay",
                "title": "OwO Synth",
                "description": "Synthesizer UI surface.",
                "supports_capture": true,
                "supports_inject": true,
                "future_surface_flag": "enabled"
            }
        ],
        "macro_layers": [
            {
                "layer_id": "synth.perform",
                "when_state": {
                    "service_id": "synth-pro",
                    "key": "status",
                    "summary_state": "working",
                    "future_trigger_hint": true
                },
                "ttl_ms": 5000,
                "priority": 2,
                "future_layer_meta": "chord"
            }
        ],
        "future_manifest_field": { "schema": 2 }
    });

    let manifest: AbilityManifest = serde_json::from_value(raw)?;
    manifest.validate()?;

    assert_eq!(manifest.commands.len(), 2);
    assert_eq!(
        manifest.commands[0].risk_tier,
        RiskTier::Unknown("quantum_write".into())
    );
    assert_eq!(
        manifest.commands[0].reversibility,
        Some(Reversibility::Compensatable)
    );
    assert_eq!(
        manifest.commands[0].extra.get("x-owo-scope"),
        Some(&json!("product"))
    );
    assert_eq!(
        manifest.commands[1].reversibility,
        Some(Reversibility::Unknown("future_undo_mode".into()))
    );
    assert_eq!(manifest.macro_layers.len(), 1);
    assert_eq!(manifest.macro_layers[0].layer_id, "synth.perform");
    assert_eq!(manifest.macro_layers[0].ttl_ms, Some(5_000));
    assert_eq!(
        manifest.surfaces[0].extra.get("future_surface_flag"),
        Some(&json!("enabled"))
    );
    assert!(manifest.surfaces[0].supports_capture);
    assert!(manifest.surfaces[0].supports_inject);
    assert_eq!(
        manifest.extra.get("future_manifest_field"),
        Some(&json!({ "schema": 2 }))
    );

    let reencoded = serde_json::to_value(&manifest)?;
    let roundtrip: AbilityManifest = serde_json::from_value(reencoded)?;
    assert_eq!(roundtrip, manifest);

    // Non-string, empty, oversized, or control-byte open enum payloads must fail closed.
    assert!(serde_json::from_value::<RiskTier>(json!(123)).is_err());
    assert!(serde_json::from_value::<Reversibility>(json!(true)).is_err());
    assert!(serde_json::from_value::<RiskTier>(json!("")).is_err());
    assert!(serde_json::from_value::<RiskTier>(json!("x".repeat(65))).is_err());
    assert!(serde_json::from_value::<Reversibility>(json!("bad\x1b[31m")).is_err());
    assert!(serde_json::from_value::<ArtifactKind>(json!("")).is_err());
    assert!(RiskTier::Unknown(String::new()).validate().is_err());

    // Macro layer validation boundaries: ttl_ms == 0, invalid service_id with '_', > 32 layers.
    let mut zero_ttl = manifest.clone();
    zero_ttl.macro_layers[0].ttl_ms = Some(0);
    assert!(zero_ttl.validate().is_err());

    let mut bad_svc = manifest.clone();
    bad_svc.macro_layers[0].when_state.service_id = "bad_svc".into();
    assert!(bad_svc.validate().is_err());

    let mut too_many = manifest;
    too_many.macro_layers = (0..33)
        .map(|i| MacroLayerSpec {
            layer_id: format!("layer-{i}"),
            when_state: MacroLayerTrigger {
                service_id: "synth".into(),
                key: "status".into(),
                summary_state: Some(SummaryState::Working),
                equals: None,
                extra: Map::new(),
            },
            ttl_ms: Some(1_000),
            priority: None,
            extra: Map::new(),
        })
        .collect();
    assert!(too_many.validate().is_err());

    Ok(())
}

#[test]
fn validators_ban_underscore_and_enforce_reserved_host_id_and_owo_prefix() -> TestResult {
    // service_id bans '_'
    for good in ["mux", "hw", "buddy", "synth-pro", "0svc", &"a".repeat(32)] {
        assert!(is_valid_service_id(good), "expected valid service_id '{good}'");
    }
    for bad in [
        "",
        "my_service",
        "owo_mux",
        "a_b",
        "_lead",
        "-lead",
        "Upper",
        "../etc",
        &"a".repeat(33),
    ] {
        assert!(!is_valid_service_id(bad), "expected invalid service_id '{bad}'");
    }

    // command_name rejects '_' in service_id segment while permitting '_' in action segment.
    assert!(is_valid_command_name("synth-pro.set_voice_count"));
    assert!(!is_valid_command_name("synth_pro.set_voice_count"));

    // host_id syntax and reserved ("local", "all") rules.
    assert!(is_valid_host_id("local"));
    assert!(is_valid_host_id("all"));
    assert!(is_valid_host_id("mac-studio-01"));
    assert!(!is_valid_host_id("mac_studio"));
    assert!(!is_valid_host_id("Local"));
    assert!(!is_valid_host_id(""));

    assert!(is_reserved_host_id("local"));
    assert!(is_reserved_host_id("all"));
    assert!(!is_reserved_host_id("mac-studio-01"));

    assert!(!is_valid_remote_host_id("local"));
    assert!(!is_valid_remote_host_id("all"));
    assert!(is_valid_remote_host_id("mac-studio-01"));
    assert!(!is_valid_remote_host_id("bad_host"));

    validate_host_id("local", true)?;
    validate_host_id("all", true)?;
    assert!(validate_host_id("local", false).is_err());
    assert!(validate_host_id("all", false).is_err());
    validate_host_id("build-box-1", false)?;
    assert!(validate_host_id("bad_box", true).is_err());

    // owo-* reservation and prefix validators.
    assert!(is_reserved_owo_service_id("owo"));
    assert!(is_reserved_owo_service_id("owod"));
    assert!(is_reserved_owo_service_id("owo-mux"));
    assert!(is_reserved_owo_service_id("owo-ptyd"));
    assert!(!is_reserved_owo_service_id("synth"));
    assert!(!is_reserved_owo_service_id("owospace"));

    assert!(is_valid_owo_prefixed_name("owo-mux"));
    assert!(is_valid_owo_prefixed_name("owo-hw-broker"));
    assert!(is_valid_owo_prefixed_name("owo-0test"));
    assert!(!is_valid_owo_prefixed_name("owo-"));
    assert!(!is_valid_owo_prefixed_name("owo--bad"));
    assert!(!is_valid_owo_prefixed_name("owo_mux"));
    assert!(!is_valid_owo_prefixed_name("synth"));
    assert!(!is_valid_owo_prefixed_name(&format!("owo-{}", "a".repeat(29))));

    assert!(is_valid_third_party_service_id("synth"));
    assert!(is_valid_third_party_service_id("acme-cad"));
    assert!(!is_valid_third_party_service_id("owo"));
    assert!(!is_valid_third_party_service_id("owod"));
    assert!(!is_valid_third_party_service_id("owo-fake"));
    assert!(!is_valid_third_party_service_id("acme_cad"));

    validate_third_party_service_id("acme-cad")?;
    assert!(validate_third_party_service_id("owo-fake").is_err());
    assert!(validate_third_party_service_id("acme_cad").is_err());

    Ok(())
}

#[test]
fn hello_ping_interval_zero_app_nap_and_register_forbids_direct_socket_path() -> TestResult {
    assert_eq!(APP_NAP_PING_INTERVAL_MS, 0);

    let mut res = HelloResult {
        protocol: PROTOCOL_NAME.into(),
        negotiated_protocol_version: PROTOCOL_VERSION,
        server_protocol_version: PROTOCOL_VERSION,
        server_min_protocol_version: PROTOCOL_VERSION,
        protocol_compat: None,
        daemon_version: "2.0.0".into(),
        session_id: "ses_0123456789abcdef".into(),
        max_frame_bytes: 262_144,
        ping_interval_ms: 0,
        idle_timeout_ms: 45_000,
        capabilities: vec!["registry".into()],
        snapshot: HelloSnapshot {
            theme_preset: Some(ThemePreset::OwoBrass),
            config_rev: 1,
        },
        features: Vec::new(),
        client_id: None,
        hub_epoch: None,
    };
    res.validate()?;

    res.ping_interval_ms = 1_000;
    res.validate()?;

    res.ping_interval_ms = 999;
    assert!(res.validate().is_err());

    res.ping_interval_ms = 60_001;
    assert!(res.validate().is_err());

    // RegisterParams has no direct_socket_path field and rejects smuggled direct_socket_path / unix_path.
    let valid_reg = RegisterParams {
        service_id: "synth".into(),
        version: "2.0.0".into(),
        pid: 4242,
        host_id: Some("local".into()),
        capabilities: vec!["commands".into()],
        abilities: AbilityManifest::default(),
        extra: Map::new(),
    };
    valid_reg.validate()?;
    let mut wildcard_reg = valid_reg.clone();
    wildcard_reg.host_id = Some("all".into());
    assert!(wildcard_reg.validate().is_err());
    let reg_json = serde_json::to_value(&valid_reg)?;
    assert!(reg_json.get("direct_socket_path").is_none());

    let smuggled_direct: RegisterParams = serde_json::from_value(json!({
        "service_id": "synth",
        "version": "2.0.0",
        "pid": 4242,
        "direct_socket_path": "/tmp/side.sock",
        "capabilities": [],
        "abilities": { "commands": [], "events": [], "surfaces": [] }
    }))?;
    assert!(smuggled_direct.validate().is_err());

    let smuggled_unix: RegisterParams = serde_json::from_value(json!({
        "service_id": "synth",
        "version": "2.0.0",
        "pid": 4242,
        "unix_path": "/tmp/side.sock",
        "capabilities": [],
        "abilities": { "commands": [], "events": [], "surfaces": [] }
    }))?;
    assert!(smuggled_unix.validate().is_err());

    // Benign future field on RegisterParams is preserved.
    let future_reg: RegisterParams = serde_json::from_value(json!({
        "service_id": "synth",
        "version": "2.0.0",
        "pid": 4242,
        "capabilities": [],
        "abilities": { "commands": [], "events": [], "surfaces": [] },
        "future_field": "ok"
    }))?;
    future_reg.validate()?;
    assert_eq!(future_reg.extra.get("future_field"), Some(&json!("ok")));

    Ok(())
}

#[test]
fn error_object_and_unified_artifact_ref_preserve_extra_and_validate() -> TestResult {
    let err: ErrorObject = serde_json::from_value(json!({
        "code": "CONFLICT",
        "message": "expected_rev mismatch",
        "retryable": true,
        "future_hint": "reload config"
    }))?;
    err.validate()?;
    assert_eq!(err.code, ErrorCode::Conflict);
    assert_eq!(err.extra.get("future_hint"), Some(&json!("reload config")));
    let roundtrip: ErrorObject = serde_json::from_value(serde_json::to_value(&err)?)?;
    assert_eq!(roundtrip, err);

    let art: ArtifactRef = serde_json::from_value(json!({
        "artifact_id": "art_0123456789abcdef",
        "path": "/var/owo/captures/mux-01.png",
        "mime_type": "image/png",
        "byte_len": 4096,
        "sha256": "a".repeat(64),
        "host_id": "local",
        "kind": "point_cloud",
        "future_tag": "ci"
    }))?;
    art.validate()?;
    assert_eq!(art.host_id.as_deref(), Some("local"));
    assert_eq!(art.kind, Some(ArtifactKind::Unknown("point_cloud".into())));
    assert_eq!(art.extra.get("future_tag"), Some(&json!("ci")));

    let mut bad_host = art.clone();
    bad_host.host_id = Some("bad_host".into());
    assert!(bad_host.validate().is_err());

    // Concrete single-host DTOs must reject wildcard host_id = "all" (only query filters allow it).
    let mut wildcard_art = art.clone();
    wildcard_art.host_id = Some("all".into());
    assert!(wildcard_art.validate().is_err());

    // Trailing slash / "//" artifact paths must fail closed.
    assert!(owo_ctl::validate_artifact_path("//").is_err());
    assert!(owo_ctl::validate_artifact_path("/var/owo/captures/").is_err());

    Ok(())
}

#[test]
fn shared_dtos_capture_inject_draw_audio_validate_and_roundtrip() -> TestResult {
    // CaptureRequest & CaptureResult
    let cap_req = CaptureRequest {
        surface: Some("mux".into()),
        out_path: Some("/var/owo/captures/mux.png".into()),
        width: Some(1440),
        height: Some(900),
        scale: Some(2.0),
        include_layout_rects: true,
        host_id: Some("local".into()),
        extra: Map::new(),
    };
    cap_req.validate()?;
    assert_eq!(
        serde_json::from_value::<CaptureRequest>(serde_json::to_value(&cap_req)?)?,
        cap_req
    );

    let mut bad_cap_req = cap_req.clone();
    bad_cap_req.out_path = Some("/var/owo/../etc/passwd".into());
    assert!(bad_cap_req.validate().is_err());

    let mut bad_scale = cap_req;
    bad_scale.scale = Some(0.0);
    assert!(bad_scale.validate().is_err());

    let wildcard_cap = CaptureRequest {
        host_id: Some("all".into()),
        ..CaptureRequest::default()
    };
    assert!(wildcard_cap.validate().is_err());

    let cap_res = CaptureResult {
        png_path: "/var/owo/captures/mux.png".into(),
        width: 1440,
        height: 900,
        scale: 2.0,
        sha256: "b".repeat(64),
        skin: "clean-studio".into(),
        display_mode: "boring".into(),
        render_ms: 4,
        layout_rects: Some(vec![LayoutRect {
            id: "pill-1".into(),
            x: 12.0,
            y: 8.0,
            width: 120.0,
            height: 26.0,
            kind: Some("pill".into()),
            extra: Map::new(),
        }]),
        artifact: None,
        extra: Map::new(),
    };
    cap_res.validate()?;
    assert_eq!(
        serde_json::from_value::<CaptureResult>(serde_json::to_value(&cap_res)?)?,
        cap_res
    );
    let mut bad_png = cap_res.clone();
    bad_png.png_path = "/var/owo/../bad.png".into();
    assert!(bad_png.validate().is_err());

    let bad_rect = LayoutRect {
        id: "pill-1".into(),
        x: 0.0,
        y: 0.0,
        width: -1.0,
        height: 26.0,
        kind: None,
        extra: Map::new(),
    };
    assert!(bad_rect.validate().is_err());
    let bad_rect_kind = LayoutRect {
        id: "pill-1".into(),
        x: 0.0,
        y: 0.0,
        width: 10.0,
        height: 26.0,
        kind: Some(String::new()),
        extra: Map::new(),
    };
    assert!(bad_rect_kind.validate().is_err());

    // InjectEvent & InjectBatchParams
    let batch = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            },
            InjectEvent::KeyHold {
                key: "Escape".into(),
                modifiers: Vec::new(),
                duration_ms: 1_600,
            },
            InjectEvent::Text {
                text: "hello 🐱".into(),
            },
            InjectEvent::PointerClick {
                x: 100.0,
                y: 200.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("tile-0".into()),
                meta: false,
            },
            InjectEvent::Scroll {
                x: 100.0,
                y: 200.0,
                dx: 0.0,
                dy: -24.0,
            },
            InjectEvent::DropFiles {
                x: 200.0,
                y: 300.0,
                paths: vec!["/var/owo/tmp/sample.png".into()],
                target_id: None,
            },
            InjectEvent::AudioFixture {
                path: "/var/owo/fixtures/wake.wav".into(),
            },
            InjectEvent::HardwareKey {
                key_id: "k1".into(),
                pressed: true,
            },
            InjectEvent::AdvanceMs { ms: 300 },
        ],
        extra: Map::new(),
    };
    batch.validate()?;
    assert_eq!(
        serde_json::from_value::<InjectBatchParams>(serde_json::to_value(&batch)?)?,
        batch
    );

    let bad_drop = InjectEvent::DropFiles {
        x: 10.0,
        y: 10.0,
        paths: vec!["/var/owo/../../etc/passwd".into()],
        target_id: None,
    };
    assert!(bad_drop.validate().is_err());

    let bad_nan = InjectEvent::PointerMove {
        x: f64::NAN,
        y: 0.0,
    };
    assert!(bad_nan.validate().is_err());
    assert!(
        InjectEvent::PointerClick {
            x: 10.0,
            y: 10.0,
            button: Some("bogus".into()),
            count: 1,
            target_id: None,
                meta: false,
        }
        .validate()
        .is_err()
    );
    assert!(
        InjectEvent::PointerClick {
            x: 10.0,
            y: 10.0,
            button: Some("left".into()),
            count: 1,
            target_id: Some(String::new()),
                meta: false,
        }
        .validate()
        .is_err()
    );
    assert!(InjectEvent::AdvanceMs { ms: 0 }.validate().is_err());
    assert!(InjectEvent::AdvanceMs { ms: u64::MAX }.validate().is_err());
    assert!(
        InjectEvent::AudioFixture {
            path: "/var/owo/../secret.wav".into(),
        }
        .validate()
        .is_err()
    );
    assert!(
        InjectEvent::KeyDown {
            key: "a\0b".into(),
            modifiers: Vec::new(),
        }
        .validate()
        .is_err()
    );
    assert!(
        InjectBatchParams {
            surface: Some("mux".into()),
            events: Vec::new(),
            extra: Map::new(),
        }
        .validate()
        .is_err()
    );

    // DrawCmd
    let draw_cmds = vec![
        DrawCmd::Clear { color_rgb565: 0x0000 },
        DrawCmd::FillRect {
            x: 0,
            y: 0,
            width: 600,
            height: 450,
            color_rgb565: 0xFFFF,
        },
        DrawCmd::DrawRect {
            x: 10,
            y: 10,
            width: 100,
            height: 40,
            color_rgb565: 0x07E0,
            stroke_px: 2,
        },
        DrawCmd::BlitAsset {
            asset_blake3: "c".repeat(64),
            x: 24,
            y: 24,
            src_x: Some(0),
            src_y: Some(0),
            width: Some(64),
            height: Some(64),
        },
        DrawCmd::DrawText {
            x: 12,
            y: 12,
            text: "OwO".into(),
            color_rgb565: 0xFFFF,
            scale: Some(2),
        },
        DrawCmd::SetBrightness { level: 200 },
        DrawCmd::Present,
    ];
    for cmd in &draw_cmds {
        cmd.validate()?;
        let rt: DrawCmd = serde_json::from_value(serde_json::to_value(cmd)?)?;
        assert_eq!(&rt, cmd);
    }
    assert!(
        DrawCmd::BlitAsset {
            asset_blake3: "not-hex".into(),
            x: 0,
            y: 0,
            src_x: None,
            src_y: None,
            width: None,
            height: None,
        }
        .validate()
        .is_err()
    );
    assert!(
        DrawCmd::DrawRect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
            color_rgb565: 0,
            stroke_px: 0,
        }
        .validate()
        .is_err()
    );
    assert!(
        DrawCmd::DrawText {
            x: 0,
            y: 0,
            text: "hi".into(),
            color_rgb565: 0,
            scale: Some(0),
        }
        .validate()
        .is_err()
    );

    // AudioCmd (including underscore pack_id matching spec/schemas/v2/audio-pack.schema.json)
    let audio_cmds = vec![
        AudioCmd::PlayCue {
            cue_id: "chime.confirm".into(),
            gain: Some(0.8),
            pack_id: Some("temple_v2".into()),
        },
        AudioCmd::PlayTone {
            freq_hz: 440,
            duration_ms: 120,
            gain: Some(0.5),
        },
        AudioCmd::Stop {
            cue_id: Some("chime.confirm".into()),
        },
        AudioCmd::SetMute {
            muted: true,
            reason: Some("speak.listening".into()),
        },
        AudioCmd::SetVolume { volume: 0.75 },
    ];
    for cmd in &audio_cmds {
        cmd.validate()?;
        let rt: AudioCmd = serde_json::from_value(serde_json::to_value(cmd)?)?;
        assert_eq!(&rt, cmd);
    }
    assert!(
        AudioCmd::PlayCue {
            cue_id: "chime.confirm".into(),
            gain: None,
            pack_id: Some("a".into()), // audio-pack.schema.json requires min len 2
        }
        .validate()
        .is_err()
    );
    assert!(AudioCmd::SetVolume { volume: 1.5 }.validate().is_err());
    assert!(
        AudioCmd::PlayTone {
            freq_hz: 10,
            duration_ms: 100,
            gain: None,
        }
        .validate()
        .is_err()
    );

    Ok(())
}

#[test]
fn stream_open_allows_only_fd_shm_inband_and_rejects_unknown_transports() -> TestResult {
    let req = StreamOpenParams {
        service_id: "ptyd".into(),
        purpose: "pty.io".into(),
        transports: vec![
            StreamTransport::Fd,
            StreamTransport::Shm,
            StreamTransport::Inband,
        ],
        fd_kind: Some(StreamFdKind::Socket),
        max_bytes: Some(1_048_576),
        host_id: Some("local".into()),
        extra: Map::new(),
    };
    req.validate()?;
    assert_eq!(
        serde_json::from_value::<StreamOpenParams>(serde_json::to_value(&req)?)?,
        req
    );

    // Reject legacy side-socket transport modes cleanly at deserialization.
    for bad in ["unix_path", "direct_socket_path"] {
        let parsed = serde_json::from_value::<StreamOpenParams>(json!({
            "service_id": "ptyd",
            "purpose": "pty.io",
            "transports": [bad]
        }));
        assert!(
            parsed.is_err(),
            "StreamOpenParams must reject legacy transport '{bad}'"
        );

        let parsed_res = serde_json::from_value::<StreamOpenResult>(json!({
            "stream_id": 1,
            "transport": bad
        }));
        assert!(
            parsed_res.is_err(),
            "StreamOpenResult must reject legacy transport '{bad}'"
        );
    }

    // Reserved/future transports deserialize forward-tolerantly in StreamOpenParams and fail
    // closed with UnsupportedTransport on StreamOpenResult::validate().
    for future in ["shm_ring", "mach_port", "tcp", "http", "unknown"] {
        let parsed: StreamOpenParams = serde_json::from_value(json!({
            "service_id": "ptyd",
            "purpose": "pty.io",
            "transports": [future]
        }))?;
        parsed.validate()?;
        assert_eq!(parsed.transports[0].as_str(), future);

        let parsed_res: StreamOpenResult = serde_json::from_value(json!({
            "stream_id": 1,
            "transport": future
        }))?;
        assert_eq!(
            parsed_res.validate().err().map(|e| e.error_code()),
            Some(ErrorCode::UnsupportedTransport)
        );
    }

    // Manually constructed legacy StreamTransport::Unknown fails closed with UnsupportedTransport.
    for legacy in ["unix_path", "direct_socket_path"] {
        let legacy_req = StreamOpenParams {
            service_id: "ptyd".into(),
            purpose: "pty.io".into(),
            transports: vec![StreamTransport::Unknown(legacy.into())],
            fd_kind: None,
            max_bytes: None,
            host_id: None,
            extra: Map::new(),
        };
        assert_eq!(
            legacy_req.validate().err().map(|e| e.error_code()),
            Some(ErrorCode::UnsupportedTransport)
        );
    }

    // Reject smuggled unix_path/direct_socket_path in extra with UnsupportedTransport.
    let smuggled: StreamOpenParams = serde_json::from_value(json!({
        "service_id": "ptyd",
        "purpose": "pty.io",
        "transports": ["fd"],
        "unix_path": "/tmp/evil.sock"
    }))?;
    match smuggled.validate() {
        Err(err) => assert_eq!(err.error_code(), ErrorCode::UnsupportedTransport),
        Ok(()) => return Err("StreamOpenParams with smuggled unix_path must fail".into()),
    }

    // Inband result cannot declare fd_kind or shm_bytes; Shm requires shm_bytes > SHM_HEADER_BYTES.
    let bad_inband = StreamOpenResult {
        stream_id: 7,
        transport: StreamTransport::Inband,
        fd_kind: Some(StreamFdKind::Socket),
        shm_bytes: None,
        extra: Map::new(),
    };
    assert!(bad_inband.validate().is_err());

    let bad_inband_shm = StreamOpenResult {
        stream_id: 7,
        transport: StreamTransport::Inband,
        fd_kind: None,
        shm_bytes: Some(4096),
        extra: Map::new(),
    };
    assert!(bad_inband_shm.validate().is_err());

    let bad_shm_too_small = StreamOpenResult {
        stream_id: 7,
        transport: StreamTransport::Shm,
        fd_kind: Some(StreamFdKind::Shm),
        shm_bytes: Some(16),
        extra: Map::new(),
    };
    assert!(bad_shm_too_small.validate().is_err());

    let bad_shm_kind = StreamOpenResult {
        stream_id: 7,
        transport: StreamTransport::Shm,
        fd_kind: Some(StreamFdKind::Socket),
        shm_bytes: Some(4096),
        extra: Map::new(),
    };
    assert!(bad_shm_kind.validate().is_err());

    let bad_zero_id = StreamOpenResult {
        stream_id: 0,
        transport: StreamTransport::Inband,
        fd_kind: None,
        shm_bytes: None,
        extra: Map::new(),
    };
    assert!(bad_zero_id.validate().is_err());

    let smuggled_res: StreamOpenResult = serde_json::from_value(json!({
        "stream_id": 7,
        "transport": "fd",
        "direct_socket_path": "/tmp/evil.sock"
    }))?;
    match smuggled_res.validate() {
        Err(err) => assert_eq!(err.error_code(), ErrorCode::UnsupportedTransport),
        Ok(()) => return Err("StreamOpenResult with smuggled direct_socket_path must fail".into()),
    }

    // StreamOpenParams negative checks: duplicate transports, max_bytes == 0, fd_kind on inband-only, wildcard host_id.
    assert!(
        StreamOpenParams {
            service_id: "ptyd".into(),
            purpose: "pty.io".into(),
            transports: vec![StreamTransport::Fd, StreamTransport::Fd],
            fd_kind: None,
            max_bytes: None,
            host_id: None,
            extra: Map::new(),
        }
        .validate()
        .is_err()
    );
    assert!(
        StreamOpenParams {
            service_id: "ptyd".into(),
            purpose: "pty.io".into(),
            transports: vec![StreamTransport::Inband],
            fd_kind: Some(StreamFdKind::Socket),
            max_bytes: None,
            host_id: None,
            extra: Map::new(),
        }
        .validate()
        .is_err()
    );
    assert!(
        StreamOpenParams {
            service_id: "ptyd".into(),
            purpose: "pty.io".into(),
            transports: vec![StreamTransport::Shm],
            fd_kind: Some(StreamFdKind::Shm),
            max_bytes: Some(0),
            host_id: None,
            extra: Map::new(),
        }
        .validate()
        .is_err()
    );
    assert!(
        StreamOpenParams {
            service_id: "ptyd".into(),
            purpose: "pty.io".into(),
            transports: vec![StreamTransport::Fd],
            fd_kind: None,
            max_bytes: None,
            host_id: Some("all".into()),
            extra: Map::new(),
        }
        .validate()
        .is_err()
    );

    let ok_res = StreamOpenResult {
        stream_id: 7,
        transport: StreamTransport::Inband,
        fd_kind: None,
        shm_bytes: None,
        extra: Map::new(),
    };
    ok_res.validate()?;

    Ok(())
}

#[test]
fn rpc_cancel_epoch_seq_config_set_multikey_and_async_op() -> TestResult {
    // RpcCancel
    let cancel = RpcCancelParams {
        target_id: 41,
        reason: Some("user cancelled".into()),
        extra: Map::new(),
    };
    cancel.validate()?;
    let cancel_res = RpcCancelResult {
        target_id: 41,
        cancelled: true,
        already_completed: false,
        extra: Map::new(),
    };
    cancel_res.validate()?;
    assert!(
        RpcCancelParams {
            target_id: 0,
            reason: None,
            extra: Map::new(),
        }
        .validate()
        .is_err()
    );

    let sub = EventSubscribeParams {
        topics: vec!["synth.*".into()],
        hub_epoch: Some(3),
        since_seq: Some(100),
        extra: Map::new(),
    };
    sub.validate()?;
    let sub_res = EventSubscribeResult {
        subscribed: vec!["synth.*".into()],
        hub_epoch: Some(3),
        seq: Some(105),
    };
    sub_res.validate()?;

    let emit = EventEmitParams {
        topic: "synth.state.changed".into(),
        source_service: "synth".into(),
        payload: Map::new(),
        hub_epoch: Some(3),
        seq: Some(106),
        origin_host: None,
        hop_count: None,
    };
    emit.validate()?;

    let watch = StateWatchParams {
        service_id: Some("synth".into()),
        key: None,
        host_id: Some("all".into()), // query/watch filters permit wildcard "all"
        hub_epoch: Some(3),
        since_seq: Some(100),
    };
    watch.validate()?;
    let mut bad_epoch_watch = watch;
    bad_epoch_watch.hub_epoch = Some(0);
    assert!(bad_epoch_watch.validate().is_err());
    let watch_res = StateWatchResult {
        subscribed: true,
        snapshot: Vec::new(),
        hub_epoch: Some(3),
        seq: Some(107),
    };
    watch_res.validate()?;

    let delta = StateDeltaParams {
        service_id: "synth".into(),
        key: "status".into(),
        removed: false,
        summary_state: Some(SummaryState::Working),
        payload: Some(Map::new()),
        updated_at_unix_ms: 1_765_000_000_000,
        host_id: Some("local".into()),
        hub_epoch: Some(3),
        seq: Some(108),
        origin_client_id: None,
        origin_host: None,
        hop_count: None,
    };
    delta.validate()?;

    let drain = HubDrainingParams {
        target_version: "2.1.0".into(),
        reason: HubDrainingReason::SelfUpdate,
        deadline_ms: 5_000,
        reconnect_after_ms: 250,
        handoff_mode: HubHandoffMode::LaunchdFd,
        hub_epoch: Some(3),
        seq: Some(109),
    };
    drain.validate()?;

    // Echo-free multi-key ConfigSet
    assert!(is_valid_config_key("display.mode"));
    assert!(is_valid_config_key("synth.voice_count"));
    assert!(!is_valid_config_key("display..mode"));
    assert!(!is_valid_config_key(".leading"));

    let cfg_set = ConfigSetParams {
        file: None,
        patch: None,
        config: None,
        entries: vec![
            ConfigSetEntry {
                key: "display.mode".into(),
                value: json!("boring"),
                extra: Map::new(),
            },
            ConfigSetEntry {
                key: "display.audio".into(),
                value: json!(false),
                extra: Map::new(),
            },
        ],
        client_id: Some("cli-session-42".into()),
        expected_rev: Some(12),
        batch_id: Some("bat_0123456789abcdef".into()),
        dry_run: false,
        approval_token: None,
        extra: Map::new(),
    };
    cfg_set.validate()?;
    assert_eq!(
        serde_json::from_value::<ConfigSetParams>(serde_json::to_value(&cfg_set)?)?,
        cfg_set
    );

    // Duplicate keys in multi-key ConfigSet must fail closed.
    let mut dup_cfg = cfg_set.clone();
    dup_cfg.entries.push(ConfigSetEntry {
        key: "display.mode".into(),
        value: json!("fun"),
        extra: Map::new(),
    });
    assert!(dup_cfg.validate().is_err());

    // Mixing entries with patch must fail closed.
    let mut mixed_cfg = cfg_set.clone();
    mixed_cfg.patch = Some(Map::new());
    assert!(mixed_cfg.validate().is_err());

    // Invalid client_id (empty, > 128, control bytes) and missing file with patch must fail closed.
    for bad_cid in [String::new(), "c".repeat(129), "bad\0id".into(), "bad\nid".into()] {
        let mut bad = cfg_set.clone();
        bad.client_id = Some(bad_cid);
        assert!(bad.validate().is_err());
    }
    assert!(
        ConfigSetParams {
            file: None,
            patch: Some(Map::new()),
            ..ConfigSetParams::default()
        }
        .validate()
        .is_err()
    );
    let mut too_many_entries = cfg_set;
    too_many_entries.entries = (0..129)
        .map(|i| ConfigSetEntry {
            key: format!("k.n{i}"),
            value: json!(i),
            extra: Map::new(),
        })
        .collect();
    assert!(too_many_entries.validate().is_err());

    let cfg_res = ConfigSetResult {
        file: "owo.toml".into(),
        generation: 13,
        blake3: "d".repeat(64),
        changed_keys: vec!["display.mode".into(), "display.audio".into()],
        dry_run: false,
        notified_services: vec!["mux".into()],
        config_rev: Some(13),
        batch_id: Some("bat_0123456789abcdef".into()),
        origin_client_id: Some("cli-session-42".into()),
        extra: Map::new(),
    };
    cfg_res.validate()?;

    let cfg_changed = ConfigChangedParams {
        file: "owo.toml".into(),
        generation: 13,
        blake3: "d".repeat(64),
        changed_keys: vec!["display.mode".into()],
        config_rev: Some(13),
        origin_client_id: Some("cli-session-42".into()),
        batch_id: Some("bat_0123456789abcdef".into()),
        hub_epoch: Some(3),
        seq: Some(110),
        origin_host: None,
        hop_count: None,
    };
    cfg_changed.validate()?;

    Ok(())
}

#[test]
fn ungated_clock_uptime_clock_and_wave1_reexports_work_without_sim_feature() -> TestResult {
    // Clock & UptimeClock are usable without `--features sim`.
    let clock = UptimeClock::new();
    let t0 = UptimeClock::read_ms()?;
    let c0 = clock.now_ms();
    assert!(c0 >= t0);
    clock.sleep(Duration::from_millis(2));
    let t1 = clock.now_ms();
    assert!(t1 >= c0);

    // Wave 1 re-exports at crate root.
    let sock = resolve_socket_path_with_home(
        None,
        None,
        Some(Path::new("/tmp/owo-home")),
        None,
        None,
    )?;
    assert!(sock.ends_with("global/run/owod.sock"));

    assert!(is_security_error(&CtlError::PeerAuth("bad".into())));
    assert!(!is_security_error(&CtlError::Timeout("slow".into())));
    const { assert!(WAKE_JITTER_MIN_MS < WAKE_JITTER_MAX_MS) };
    assert_eq!(strip_ansi("\x1b[32mok\x1b[0m"), "ok");

    // Ensure CommandSpec and SurfaceSpec defaults / constructors compile cleanly.
    let _cmd = CommandSpec {
        name: "synth.ping".into(),
        description: "Ping synth.".into(),
        input_schema: Map::new(),
        output_schema: Map::new(),
        risk_tier: RiskTier::ReadOnly,
        requires_approval: false,
        async_job: false,
        idempotent: true,
        deprecated: false,
        since_version: None,
        reversibility: Some(Reversibility::Reversible),
        extra: Map::new(),
    };
    let _surf = SurfaceSpec {
        surface: "synth".into(),
        path: None,
        title: "Synth".into(),
        description: "Synth surface".into(),
        route_params: Vec::new(),
        supports_capture: true,
        supports_inject: false,
        extra: Map::new(),
    };
    let _ev = EventSpec {
        topic: "synth.ready".into(),
        description: "Ready.".into(),
        payload_schema: None,
        extra: Map::new(),
    };

    Ok(())
}

#[test]
fn ticket_147_capture_alias_hello_snapshot_and_open_stream_transport() -> TestResult {
    // 1. CaptureRequest accepts both `include_layout` alias and canonical `include_layout_rects`.
    let via_alias: CaptureRequest = serde_json::from_value(json!({
        "include_layout": true
    }))?;
    assert!(
        via_alias.include_layout_rects,
        "include_layout alias must set include_layout_rects = true"
    );
    assert!(
        via_alias.extra.is_empty(),
        "include_layout alias must not leak into extra"
    );
    let canonical_json = serde_json::to_value(&via_alias)?;
    assert_eq!(
        canonical_json.get("include_layout_rects"),
        Some(&json!(true))
    );
    assert!(canonical_json.get("include_layout").is_none());

    let via_canonical: CaptureRequest = serde_json::from_value(json!({
        "include_layout_rects": true
    }))?;
    assert!(via_canonical.include_layout_rects);

    // 2. HelloSnapshot deserializes without legacy theme_preset and with legacy theme_preset.
    let v2_snap: HelloSnapshot = serde_json::from_value(json!({ "config_rev": 7 }))?;
    assert_eq!(v2_snap.theme_preset, None);
    assert_eq!(v2_snap.config_rev, 7);
    let v2_wire = serde_json::to_value(&v2_snap)?;
    assert!(v2_wire.get("theme_preset").is_none());

    let legacy_snap: HelloSnapshot = serde_json::from_value(json!({
        "theme_preset": "owo_brass",
        "config_rev": 3
    }))?;
    assert_eq!(legacy_snap.theme_preset, Some(ThemePreset::OwoBrass));
    assert_eq!(legacy_snap.config_rev, 3);

    // 3. Reserved/future StreamTransport tokens deserialize forward-tolerantly without crashing framing.
    for token in ["shm_ring", "mach_port", "future_rdma"] {
        let parsed: StreamTransport = serde_json::from_str(&format!(r#""{token}""#))?;
        assert_eq!(parsed.as_str(), token);
    }

    Ok(())
}

#[test]
fn stream_open_notify_and_extra_validation_fail_closed() -> TestResult {
    // 1. Valid StreamOpenNotify round-trips across all 4 modes with flattened extra.device_id.
    let mut valid_extra = Map::new();
    valid_extra.insert("device_id".into(), json!("x1c-lab"));
    valid_extra.insert("quality".into(), json!("hd"));

    let modes = [
        StreamOpenNotify {
            stream_id: 1,
            purpose: "print_camera".into(),
            transport: Some(StreamTransport::Inband),
            fd_kind: None,
            extra: valid_extra.clone(),
        },
        StreamOpenNotify {
            stream_id: 2,
            purpose: "pty.s1".into(),
            transport: None,
            fd_kind: Some(StreamFdKind::Socket),
            extra: valid_extra.clone(),
        },
        StreamOpenNotify {
            stream_id: 3,
            purpose: "print_camera".into(),
            transport: None,
            fd_kind: Some(StreamFdKind::Shm),
            extra: valid_extra.clone(),
        },
        StreamOpenNotify {
            stream_id: 4,
            purpose: "artifact.upload".into(),
            transport: None,
            fd_kind: Some(StreamFdKind::Blob),
            extra: valid_extra,
        },
    ];
    for notify in &modes {
        notify.validate()?;
        let wire = notify.to_json_map()?;
        assert_eq!(wire.get("stream_id"), Some(&json!(notify.stream_id)));
        assert_eq!(wire.get("purpose"), Some(&json!(notify.purpose)));
        assert_eq!(wire.get("device_id"), Some(&json!("x1c-lab")));
        assert_eq!(wire.get("quality"), Some(&json!("hd")));
        let decoded: StreamOpenNotify = serde_json::from_value(serde_json::Value::Object(wire))?;
        decoded.validate()?;
        assert_eq!(&decoded, notify);
    }

    // 2. Legacy side-socket keys fail closed with UnsupportedTransport on both Params & Notify.
    for legacy in ["direct_socket_path", "unix_path"] {
        let mut extra = Map::new();
        extra.insert(legacy.into(), json!("/tmp/forbidden.sock"));
        let params = StreamOpenParams {
            service_id: "print".into(),
            purpose: "print_camera".into(),
            transports: vec![StreamTransport::Shm],
            fd_kind: Some(StreamFdKind::Shm),
            max_bytes: Some(4096),
            host_id: None,
            extra: extra.clone(),
        };
        assert_eq!(
            params.validate().err().map(|e| e.error_code()),
            Some(ErrorCode::UnsupportedTransport),
            "StreamOpenParams must reject legacy key '{legacy}' with UnsupportedTransport"
        );

        let notify = StreamOpenNotify {
            stream_id: 9,
            purpose: "print_camera".into(),
            transport: None,
            fd_kind: Some(StreamFdKind::Shm),
            extra,
        };
        assert_eq!(
            notify.validate().err().map(|e| e.error_code()),
            Some(ErrorCode::UnsupportedTransport),
            "StreamOpenNotify must reject legacy key '{legacy}' with UnsupportedTransport"
        );
        assert_eq!(
            notify.to_json_map().err().map(|e| e.error_code()),
            Some(ErrorCode::UnsupportedTransport),
        );
    }

    // 3. All 14 reserved exact keys plus caller_* / hub_* prefixes fail closed with InvalidParams.
    let reserved_keys = [
        "stream_id",
        "purpose",
        "transport",
        "transports",
        "fd_kind",
        "shm_bytes",
        "max_bytes",
        "service_id",
        "host_id",
        "origin_host",
        "hop_count",
        "owner_pid",
        "pidversion",
        "audit_token",
        "caller_",
        "caller_pid",
        "caller_uid",
        "hub_",
        "hub_epoch",
        "hub_host",
    ];
    for key in reserved_keys {
        let mut extra = Map::new();
        extra.insert(key.into(), json!("spoofed"));

        let params = StreamOpenParams {
            service_id: "print".into(),
            purpose: "print_camera".into(),
            transports: vec![StreamTransport::Inband],
            fd_kind: None,
            max_bytes: None,
            host_id: None,
            extra: extra.clone(),
        };
        assert_eq!(
            params.validate().err().map(|e| e.error_code()),
            Some(ErrorCode::InvalidParams),
            "StreamOpenParams must reject reserved extra key '{key}'"
        );

        let notify = StreamOpenNotify {
            stream_id: 10,
            purpose: "print_camera".into(),
            transport: Some(StreamTransport::Inband),
            fd_kind: None,
            extra,
        };
        assert_eq!(
            notify.validate().err().map(|e| e.error_code()),
            Some(ErrorCode::InvalidParams),
            "StreamOpenNotify must reject reserved extra key '{key}'"
        );
        assert_eq!(
            notify.to_json_map().err().map(|e| e.error_code()),
            Some(ErrorCode::InvalidParams),
        );
    }

    // 4. Deserialized wire smuggling (e.g. stream_id / caller_pid inside StreamOpenParams JSON).
    let wire_smuggled: StreamOpenParams = serde_json::from_value(json!({
        "service_id": "print",
        "purpose": "print_camera",
        "transports": ["inband"],
        "stream_id": 999
    }))?;
    assert_eq!(
        wire_smuggled.validate().err().map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );

    // 5. Key count cap: 16 keys passes, 17 keys fails with InvalidParams.
    let mut sixteen = Map::new();
    for i in 0..16 {
        sixteen.insert(format!("k{i}"), json!(i));
    }
    let ok_16 = StreamOpenNotify {
        stream_id: 11,
        purpose: "print_camera".into(),
        transport: Some(StreamTransport::Inband),
        fd_kind: None,
        extra: sixteen.clone(),
    };
    ok_16.validate()?;
    let mut seventeen = sixteen;
    seventeen.insert("k16".into(), json!(16));
    let bad_17 = StreamOpenNotify {
        stream_id: 11,
        purpose: "print_camera".into(),
        transport: Some(StreamTransport::Inband),
        fd_kind: None,
        extra: seventeen.clone(),
    };
    assert_eq!(
        bad_17.validate().err().map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    let bad_17_params = StreamOpenParams {
        service_id: "print".into(),
        purpose: "print_camera".into(),
        transports: vec![StreamTransport::Inband],
        fd_kind: None,
        max_bytes: None,
        host_id: None,
        extra: seventeen,
    };
    assert_eq!(
        bad_17_params.validate().err().map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );

    // 6. Key length (1..=64) & printable ASCII (0x20..=0x7E) enforcement.
    let mut ok_64_key = Map::new();
    ok_64_key.insert("a".repeat(64), json!(true));
    StreamOpenNotify {
        stream_id: 12,
        purpose: "print_camera".into(),
        transport: Some(StreamTransport::Inband),
        fd_kind: None,
        extra: ok_64_key,
    }
    .validate()?;

    for bad_key in [
        String::new(),
        "a".repeat(65),
        "bad\nkey".into(),
        "bad\0key".into(),
        "bad\x7fkey".into(),
        "café".into(),
    ] {
        let mut extra = Map::new();
        extra.insert(bad_key.clone(), json!(1));
        let bad_notify = StreamOpenNotify {
            stream_id: 13,
            purpose: "print_camera".into(),
            transport: Some(StreamTransport::Inband),
            fd_kind: None,
            extra: extra.clone(),
        };
        assert_eq!(
            bad_notify.validate().err().map(|e| e.error_code()),
            Some(ErrorCode::InvalidParams),
            "StreamOpenNotify must reject invalid extra key {bad_key:?}"
        );
        let bad_params = StreamOpenParams {
            service_id: "print".into(),
            purpose: "print_camera".into(),
            transports: vec![StreamTransport::Inband],
            fd_kind: None,
            max_bytes: None,
            host_id: None,
            extra,
        };
        assert_eq!(
            bad_params.validate().err().map(|e| e.error_code()),
            Some(ErrorCode::InvalidParams),
            "StreamOpenParams must reject invalid extra key {bad_key:?}"
        );
    }

    // 7. Serialized extra cap: exactly 2_048 B passes, 2_049 B fails with InvalidParams.
    // `{"d":"<N bytes>"}` has 8 bytes of JSON overhead (`{"d":""}` = 8 bytes).
    let mut exact_2048 = Map::new();
    exact_2048.insert("d".into(), json!("x".repeat(2_048 - 8)));
    assert_eq!(serde_json::to_vec(&exact_2048)?.len(), 2_048);
    StreamOpenNotify {
        stream_id: 14,
        purpose: "print_camera".into(),
        transport: Some(StreamTransport::Inband),
        fd_kind: None,
        extra: exact_2048,
    }
    .validate()?;

    let mut over_2048 = Map::new();
    over_2048.insert("d".into(), json!("x".repeat(2_049 - 8)));
    assert_eq!(serde_json::to_vec(&over_2048)?.len(), 2_049);
    assert_eq!(
        StreamOpenNotify {
            stream_id: 14,
            purpose: "print_camera".into(),
            transport: Some(StreamTransport::Inband),
            fd_kind: None,
            extra: over_2048.clone(),
        }
        .validate()
        .err()
        .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    assert_eq!(
        StreamOpenParams {
            service_id: "print".into(),
            purpose: "print_camera".into(),
            transports: vec![StreamTransport::Inband],
            fd_kind: None,
            max_bytes: None,
            host_id: None,
            extra: over_2048,
        }
        .validate()
        .err()
        .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );

    // 8. StreamOpenNotify structural invariants (stream_id, purpose, transport/fd_kind).
    assert_eq!(
        StreamOpenNotify {
            stream_id: 0,
            purpose: "print_camera".into(),
            transport: Some(StreamTransport::Inband),
            fd_kind: None,
            extra: Map::new(),
        }
        .validate()
        .err()
        .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    assert_eq!(
        StreamOpenNotify {
            stream_id: 1,
            purpose: "".into(),
            transport: Some(StreamTransport::Inband),
            fd_kind: None,
            extra: Map::new(),
        }
        .validate()
        .err()
        .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    assert_eq!(
        StreamOpenNotify {
            stream_id: 1,
            purpose: "print_camera".into(),
            transport: None,
            fd_kind: None,
            extra: Map::new(),
        }
        .validate()
        .err()
        .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    assert_eq!(
        StreamOpenNotify {
            stream_id: 1,
            purpose: "print_camera".into(),
            transport: Some(StreamTransport::Inband),
            fd_kind: Some(StreamFdKind::Socket),
            extra: Map::new(),
        }
        .validate()
        .err()
        .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    assert_eq!(
        StreamOpenNotify {
            stream_id: 1,
            purpose: "print_camera".into(),
            transport: Some(StreamTransport::Shm),
            fd_kind: Some(StreamFdKind::Socket),
            extra: Map::new(),
        }
        .validate()
        .err()
        .map(|e| e.error_code()),
        Some(ErrorCode::InvalidParams)
    );
    assert_eq!(
        StreamOpenNotify {
            stream_id: 1,
            purpose: "print_camera".into(),
            transport: Some(StreamTransport::ShmRing),
            fd_kind: None,
            extra: Map::new(),
        }
        .validate()
        .err()
        .map(|e| e.error_code()),
        Some(ErrorCode::UnsupportedTransport)
    );

    Ok(())
}
