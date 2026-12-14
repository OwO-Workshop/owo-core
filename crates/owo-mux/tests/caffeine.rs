use owo_mux::settings_view::SettingsViewState;
#[test]
fn fresh_install_defaults_to_always_and_cycles_modes() {
    let mut view = SettingsViewState::with_core_defaults();
    for mode in ["Always", "AC only", "Battery only", "Off", "Always"] {
        assert!(view
            .entries()
            .iter()
            .any(|entry| entry.key == "mux.caffeine" && entry.current_value == mode));
        assert!(view.apply_click("settings_select_mux.caffeine", 50));
    }
}
