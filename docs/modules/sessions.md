# Sessions

The visible terminals agents run in, where they open, and how an agent CLI is
launched in them.

## Files

- `src/session.rs`: `Kind` (cmux/tmux/herdr/bulb), `Backend`, `Target`;
  focus/caller detection, notify (`session/notify.rs`: daemon
  `notify_trigger`/`notify_delivery`), liveness, `send_line`, `kill`.
- `src/session/herdr.rs`: herdr socket adapter. `session/bulb.rs`: Bulb daemon
  adapter (`open`/`session.*`/`notify` over `session/ws.rs`, a minimal std-only
  WebSocket client); starts the daemon headless; pure `opening` maps placement
  to `open` relations. Bulb sessions record the Bulb project as `handle`,
  the app as `socket` and the Bulb session id as `pane`; every call names that
  app in `hello` (`session::bulb_app` picks it at launch). `session/workspace.rs`: per-project
  workspaces (`<project>-orchestrator`). `session/split.rs`: split direction/size/
  `from`. `session/moves.rs`: `tome session move`.
- `src/placement.rs`: pure placement rules: `Layout`, `Settings` (layout, split, from ...),
  `Spec`, built-in presets, and how each setting resolves from CLI flag →
  workflow → config levels (`resolve`, `moved`). `parse_settings` / `parse_value`
  read it from YAML or RPC params. Returns its own errors (`FlagError`,
  `PlacementError`); no `output` or `config` imports.
- `src/placementcmd.rs`: the CLI side: loads presets and the config `layout`
  (`presets`, `resolve`, `moved`, `check_flag_preset`, `check_presets`,
  `undefined_presets`), `tome layout presets`, and `From` conversions of
  placement errors to `CliError` (hints included).
- `src/harness.rs`: harness adapter: command templates for launching an agent CLI;
  built-in presets plus user-defined (`config.yaml`). Does not know plugins;
  `resolve`/`candidates` (which add the plugins' harnesses) live in
  `src/features/plugins/harnesses.rs`.
- `src/harnesscmd.rs`: `tome harness ls|validate`.

## Notes

- `session` depends on `placement` (settings, and `Layout`, which is defined in
  `placement.rs` and re-exported from `session`), never the other way round.
  Keep placement free of `session` imports.
- Backends are `Backend::{Tmux, Cmux, Herdr, Bulb}`; `TOME_BACKEND` selects one, unset
  means auto. Workspaces are cmux workspaces or tmux sessions
  (`session/workspace.rs`); cmux and herdr sessions open as tabs.

## Tests

- Unit: `cargo test --bin tome placement::` (also `session::`, `harness::`)
- Bulb e2e (ignored): `TOME_BULB_E2E=<bulb checkout> cargo test --bin tome session::bulb::e2e -- --ignored`
- Integration: `bulb` (a stand-in Bulb daemon with two apps), `layout` (tmux), `cmux` (needs cmux; skip with `TOME_SKIP_CMUX`)

## User docs

`docs/src/concepts/backends.md`, `docs/src/guides/sessions.md`
