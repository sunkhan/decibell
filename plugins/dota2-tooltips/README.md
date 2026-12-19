# Dota 2 Tooltips (`org.decibell.dota2-tooltips`)

Official reference plugin for Decibell's sandboxed WebAssembly (`wasmi`) plugin
framework. Streams live **Player POV** and **Spectator** data from Valve's Game
State Integration (GSI) over Decibell's end-to-end encrypted stream sideband,
rendering native GPUI hover tooltips and a collapsible Hero Inspector drawer.

## Build `plugin.wasm`

```sh
rustup target add wasm32-unknown-unknown
cargo build --target wasm32-unknown-unknown --release
cp target/wasm32-unknown-unknown/release/dota2_tooltips.wasm plugin.wasm
```

## Package as `.dcplugin`

Zip `plugin.toml` and `plugin.wasm` at the archive root:

```sh
zip org.decibell.dota2-tooltips.dcplugin plugin.toml plugin.wasm
```

Then open **Settings → Plugins** in Decibell, install the archive (or this
folder directly during development), review the requested permissions, and click
**Install Dota 2 GSI config** (requires explicit approval showing the exact
Steam path and `.cfg` contents). Restart Dota 2 (or add `-gamestateintegration`
to Steam launch options) so Dota 2 starts sending updates to
`127.0.0.1:41970`.
