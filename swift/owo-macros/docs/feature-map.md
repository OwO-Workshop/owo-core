# Macros Studio appearance

Control owns the shared `display.biome` setting. Studio projects this value from the daemon on launch, config changes, and reconnect. Standalone launches use the last saved `display.biome` (with one-way legacy fallback if an older config file only recorded a palette).

| Surface | Visible result |
| --- | --- |
| Window, rail, header | Styling comes directly from the resolved `display.biome` pack. Clean minimal packs (`slate-dark`, `graphite`, `paper-light`, `nord-clean`, `high-contrast`) use rounded controls and system typography; the 10 pixel biomes use crisp pixel corners and monospaced labels. Paper Light uses Aqua; dark packs use Dark Aqua. |
| Macros | Trigger badges, gesture and action menus, editable fields and buttons inherit the palette. When Accessibility or Input Monitoring is missing (or Input Monitoring needs an app restart), a themed banner appears at the top with `Allow` / `Relaunch` and `Settings` actions routed through `macros.request_permission` and `macros.relaunch`. |
| Keypad | Device state, preset and access indicators use the selected colors. Reset UwU Defaults calls `macros.reset_wooting` to restore Speak, Tab and Enter while preserving other macro IDs. Permission rows expose `Allow` / `Relaunch` / `Settings` (with a one-click `Relaunch` action when macOS 15 caches Input Monitoring denial) routed through `macros.request_permission` and `macros.relaunch`, and live auto-rearm updates the status without restarting. |
| Settings | Theme label and pack ID identify the shared `display.biome` selection (`Theme: <Label> (<id>)`). Timing sliders and Exclusive Seize route through `MacrosStudioBackend` (`owod` `config.set` when connected, local owner when standalone), surfacing saved vs applied config revision and rejecting errors without premature local mutation. |

Missing or unknown `display.biome` IDs fall back to `slate-dark`. These visual changes add no macro action or theme setter. Regression tests: `swift test --filter BiomeSkinsAndShellEditorTests` and `swift test --filter MacrosStudioArchitectureTests`.
