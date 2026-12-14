use owo_ctl::UptimeClock;
use owo_mux::{
    audio_queue::MockAudioBackend, raster::SceneRasterTarget, runtime_bridge::MuxRuntime,
};
use serde_json::json;
use std::os::unix::net::UnixStream;

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
#[test]
fn boot_selection_is_once_and_refresh_never_replays_it() -> Result {
    let mut rt = MuxRuntime::new_live(
        UptimeClock::new(),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
        false,
        None,
    )?;
    let mut config = rt.persisted_workspace_state();
    config.active_session_id = Some("b".to_owned());
    let map = json!({"mux.workspace":config});
    let cfg = map.as_object().ok_or("cfg")?;
    let sessions =
        json!({"sessions":[{"session_id":"a","live":true},{"session_id":"b","live":true}]});
    let list = sessions.as_object().ok_or("sessions")?;
    rt.apply_config_map(cfg)?;
    assert!(rt.apply_live_ptyd_sessions(list));
    assert_eq!(rt.shell().terminal().session_id(), "b");
    let (a, _peer_a) = UnixStream::pair()?;
    let (b, _peer_b) = UnixStream::pair()?;
    rt.attach_live_pty_for_session("a", "a".into(), a)?;
    rt.attach_live_pty_for_session("b", "b".into(), b)?;
    assert_eq!(rt.cycle_session(1).as_deref(), Some("a"));
    for _ in 0..1000 {
        rt.apply_config_map(cfg)?;
        rt.apply_live_ptyd_sessions(list);
        assert_eq!(rt.shell().left_rail().active_session_id(), "a");
        assert_eq!(rt.shell().terminal().session_id(), "a");
        assert_eq!(rt.status()["active_session_id"], "a");
        assert_eq!(rt.status()["pty_session_id"], "a");
    }
    assert!(!rt.apply_live_ptyd_sessions(&Default::default()));
    assert_eq!(rt.status()["active_session_id"], "a");
    let removed = json!({"sessions":[{"session_id":"b","live":true}]});
    rt.apply_live_ptyd_sessions(removed.as_object().ok_or("removed")?);
    assert_eq!(rt.status()["active_session_id"], "b");
    Ok(())
}

#[test]
fn empty_boot_can_restore_but_late_config_cannot_move_an_active_session() -> Result {
    for empty in [true, false] {
        let mut rt = MuxRuntime::new_live(
            UptimeClock::new(),
            SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            None,
        )?;
        let mut config = rt.persisted_workspace_state();
        config.active_session_id = Some("b".into());
        let sessions =
            json!({"sessions":[{"session_id":"a","live":true},{"session_id":"b","live":true}]});
        let list = sessions.as_object().ok_or("sessions")?;
        if empty {
            rt.apply_live_ptyd_sessions(json!({"sessions":[]}).as_object().ok_or("empty")?);
        } else {
            rt.apply_live_ptyd_sessions(list);
        }
        rt.apply_config_map(
            json!({"mux.workspace":config})
                .as_object()
                .ok_or("config")?,
        )?;
        rt.apply_live_ptyd_sessions(list);
        assert_eq!(
            rt.status()["active_session_id"],
            if empty { "b" } else { "a" }
        );
    }
    Ok(())
}
