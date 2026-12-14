# usb-drivers

Bare-metal USB controller drivers in Rust, `no_std`, written as logic over register and DMA-memory traits:

- `dwc3-device` (`crates/dwc3-device`): the Synopsys DWC3 controller in device mode.
- `usb-function` (`crates/usb-function`): the device side of USB (chapter 9's standard requests, a CDC-ACM serial port), for any controller.
- `xhci-host` (`crates/xhci-host`): a USB host: xHCI and EHCI, hubs, control, bulk and interrupt transfers, HID keyboards and mice, bulk-only disks.

The rest are crates these depend on. Each driver is tested on the host against a model of its controller, so `cargo test` needs no hardware.

## Where the code came from

The crates were moved here, with their history, from [ferrix-os/ferrix](https://github.com/ferrix-os/ferrix) at commit [`3b5d64e0`](https://github.com/ferrix-os/ferrix/commit/3b5d64e0dcbdb27d2b7857854c96d62bea1669c0) (`develop`, 2026-12-13), using `git filter-repo`. The commits before this repository's own keep their original authors and messages; paths were rewritten from `src/lib/drivers/usb/<name>` and `src/lib/proto/<name>` (and earlier `libs/...`) to `crates/<name>`. The code is MIT licensed, as ferrix is.

## Build and test

The toolchain is pinned in `rust-toolchain.toml`; rustup installs it on first use.

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
cargo build --workspace --target aarch64-unknown-none-softfloat
```

## Using it

The crates are not on crates.io (`publish = false`). Depend on one by git revision:

```toml
dwc3-device = { git = "https://github.com/zompinc/usb-drivers", rev = "<commit>" }
```

## License

MIT; see [LICENSE](LICENSE).
