# Super Simple RandR

A native Wayland display-settings app in Rust and [Rune](https://github.com/anomalyco/rune), following [Super Simple Defaults](https://github.com/MiPSR/super-simple-defaults): Rune's default appearance with a teal accent.

Displays appear beneath the app name at their logical positions, accounting for scale and rotation. Click to select; drag to reposition with edge snapping. Every connected display — on or off — is a single entry in the wide dropdown under the header.

Settings cover enabling/disabling, resolution and refresh rate, preferred/custom modes, all eight transforms, preset/custom scales, adaptive sync (when reported), and exact X/Y coordinates. Editing only **stages a draft**: nothing reaches the compositor until **OK** or **Apply** runs every staged change as one `wlr-randr` invocation, so all displays land as a single configuration. **OK** applies and closes, **Apply** applies and stays open, **Cancel** closes without applying, and the header's **Revert** discards the drafts. **Nothing is saved**. Turning off the last lit display is confirmed at Apply time, when the screen would actually go dark.

A successful apply then opens a ten-second countdown: **Keep** accepts the new settings, and letting the countdown run out — or pressing **Revert now**, or dismissing the dialog with Escape — restores the configuration read before the apply.

Minimum window width: **640 pixels**, with no maximum. Text comes from the system's own fonts, named only by type (`sans-serif`, `monospace`); no font is bundled.

![Super Simple RandR at 640 pixels wide](screenshot.png)

## NixOS

Requires a running Wayland compositor implementing `wlr-output-management-unstable-v1` (for example Sway or labwc). GNOME, KDE, and other compositors without this protocol are not supported. `wlr-randr` is bundled in the package's runtime PATH.

```sh
nix run github:MiPSR/super-simple-wlr-randr-gui
```

Add a flake input:

```nix
inputs.super-simple-randr.url = "github:MiPSR/super-simple-wlr-randr-gui";
```

Then, in a NixOS module receiving `inputs` through `specialArgs`:

```nix
environment.systemPackages = [
  inputs.super-simple-randr.packages.x86_64-linux.default
];
```

The package installs `ssrr`, the alias `super-simple-wlr-randr-gui`, and a desktop entry.

Persistence belongs to your compositor's Sway/labwc or Home Manager configuration. This app does not edit Nix files, generate startup scripts, or save profiles. A compositor restart generally restores its configured layout.

## Development

```sh
nix develop
cargo run
cargo test -- --test-threads=1
nix build -L --cores 2
```

Rune's built-in headless fixture scenes can be inspected without a Wayland session:

```sh
cargo run -- --scene fixture --at 0.5 --snap /tmp/opencode/randr.png
cargo run -- --scene fixture-pending --snap /tmp/opencode/randr-pending.png
cargo run -- --scene fixture-keep --snap /tmp/opencode/randr-keep.png
```

`fixture-pending` shows staged edits, `fixture-keep` the post-apply countdown. Fixture mode never applies real display changes. Live queries and changes run off the UI thread, with timeouts; the app periodically refreshes external changes, but pauses while edits are staged.

### Limitations

- `wlr-randr` does not print custom-mode dimensions in its text output. Such displays use a labelled placeholder size in the map until a listed mode is selected, and reverting such a mode goes back to the compositor's preferred mode.
- A successful compositor request is not a guarantee that the resulting display is usable. The countdown is the safety net, but Rune offers no window-close hook: closing the window during the ten seconds keeps the new settings, because nothing is left to run the restore.
- The current flake targets `x86_64-linux`, like the reference app.

## License and credits

AGPL-3.0; see [LICENSE](LICENSE). Rune integration, theming, and portal appearance handling are adapted from Super Simple Defaults. Developed with OpenCode and OpenAI GPT-6.1 Sol.
