<img src="assets/icon.svg" width="64" height="64" alt="">

# MultiCoder

Created in [T3 Code](https://t3.codes).

## Running

A minimal desktop app built with [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui), Zed's GPU-accelerated UI framework.

```sh
cargo run
```

`gpui_platform` is built with `runtime_shaders` so macOS builds don't need the Xcode Metal Toolchain, and with `font-kit` for native text rendering.
