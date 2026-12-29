# tiny-dfr
The most basic dynamic function row daemon possible

## This fork

Personal fork of [AsahiLinux/tiny-dfr](https://github.com/AsahiLinux/tiny-dfr)
adding macOS-style sliders to the touch bar.

### Sliders

Buttons accept a `Slider` field, `"volume"` or `"brightness"`:

```toml
MediaLayerKeys = [
    { Slider = "volume", Stretch = 3.4 },
    { Slider = "brightness", Stretch = 3.4 }
]
```

- **Collapsed** the button is a single icon (speaker / sun). Tap it to expand.
- **Expanded** it occupies `Stretch` button-widths and shows a track with a
  fill and knob, flanked by small/large glyphs and a circled ✕.
- **Drag along the track** to set the level, or **tap the track** to jump.
- **Tap the volume flanks** to mute/unmute (the fill dims while muted).
- **Tap the ✕** to collapse back to the icon.
- `Stretch` now accepts fractional values (e.g. `3.4`); integers still work.
- Volume is read and set through `wpctl` on the user's PipeWire session;
  brightness reads and writes the sysfs backlight directly. Both poll about
  every 700 ms so the bar follows changes made elsewhere.

> [!WARNING]
> Upstream drops privileges to `nobody` after startup. This fork keeps the
> daemon running as **root**, because `wpctl` needs access to the user's
> PipeWire socket in `XDG_RUNTIME_DIR` (`/run/user/1000`) which `nobody`
> cannot reach. The commented-out `PrivDrop` block in `src/main.rs` can be
> restored to re-harden the daemon, at the cost of a dead volume slider.

## Dependencies
cairo, libinput, freetype, fontconfig, librsvg 2.59 or later, uinput enabled in kernel config

## License

tiny-dfr is licensed under the MIT license, as included in the [LICENSE](LICENSE) file.

* Copyright The Asahi Linux Contributors

Please see the Git history for authorship information.

tiny-dfr embeds Google's [material-design-icons](https://github.com/google/material-design-icons)
which are licensed under [Apache License Version 2.0](LICENSE.material)
Some icons are derivatives of material-icons, with edits made by kekrby.
