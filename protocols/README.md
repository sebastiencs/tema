# Vendored protocol XML

Inputs for `gen()` in `src/protocol.rs`, which writes `src/protocol_generated.rs`
(`cargo test regenerate_protocol_generated -- --ignored`). Only the files listed in
`gen()` are vendored; upstream directory layouts are kept so paths match upstream.

| Directory             | Upstream                                                   | Version          |
|-----------------------|------------------------------------------------------------|------------------|
| `wayland/`            | https://gitlab.freedesktop.org/wayland/wayland             | 1.26.0           |
| `wayland-protocols/`  | https://gitlab.freedesktop.org/wayland/wayland-protocols   | 1.50             |
| `wlr-protocols/`      | https://gitlab.freedesktop.org/wlroots/wlr-protocols       | Fedora package 1.0 |
| `hyprland-protocols/` | https://github.com/hyprwm/hyprland-protocols               | 1cb6db5 (v0.7.0-4) |
| `misc/`               | input-method-unstable-v2 and virtual-keyboard-unstable-v1, as shipped in wlroots `protocol/` | |

To update a protocol, copy the new XML over the vendored file (e.g. from
`/usr/share/wayland-protocols/...`), update the version above, regenerate, run
`rustfmt src/protocol_generated.rs` (the committed file is formatted), and review
the diff of both the XML and `src/protocol_generated.rs`.
