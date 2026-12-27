# usb-drivers

Bare-metal USB controller drivers in Rust, `no_std`, written as logic over register and DMA-memory traits:

- `dwc3-device` (`crates/dwc3-device`): the Synopsys DWC3 controller in device mode.
- `usb-function` (`crates/usb-function`): the device side of USB (chapter 9's standard requests, a CDC-ACM serial port, and `Endpoints`, the data side classes use), for any controller.
- `usb-function-embassy` (`crates/usb-function-embassy`): `usb-function`'s `Endpoints` and `Function` over any controller driver that implements `embassy-usb-driver`'s traits, such as the Synopsys DWC2 driver esp-hal, embassy-stm32 and embassy-rp use; polled, never waiting.
- `usb-mtp` (`crates/usb-mtp`): the responder side of MTP, so a PC or phone browses, reads, deletes and copies in a device's files, through a `Store` trait and over any controller's `Endpoints`.
- `usb-audio` (`crates/usb-audio`): a USB Audio Class 2.0 headset function, 48 kHz mono both ways with a feedback endpoint, as a part of a device's configuration, for any controller.
- `usb-hand-back` (`crates/usb-hand-back`): a vendor interface through which a PC sends a program back to its loader, with the Microsoft OS 2.0 descriptors that bind WinUSB to it on Windows (and MTP's compatible ID beside it), for any controller.
- `usb-host` (`crates/usb-host`): a USB host: xHCI, hubs, control, interrupt, bulk and isochronous transfers, USB Audio Class 2.0 headsets' streams and requests, and USB Video Class cameras' frames. Optional features add EHCI with isochronous endpoints for high-speed audio (`ehci`), OHCI with isochronous endpoints for full-speed audio (`ohci`), Synopsys's DWC2 OTG controller as a host, in descriptor DMA mode with isochronous endpoints up to a camera's three transactions a microframe, or in buffer DMA mode with split transactions to full- and low-speed devices behind a high-speed hub (control, interrupt, and isochronous OUT such as a sound card's playback), either with buffers the processor may cache (`dwc2`), bulk-only disks (`storage`), boot-protocol keyboards and mice as ferrix input events (`hid`), and ferrix's enumeration layer (`bus`).

The other crates came along because the optional features or the tests use them: ferrix's input, interface-export and system-call protocols, and its USB serial class drivers. The tests turn every feature on. Each driver is tested on the host against a model of its controller, so `cargo test` needs no hardware.

## Where the code came from

The crates were moved here, with their history, from [ferrix-os/ferrix](https://github.com/ferrix-os/ferrix) at commit [`3b5d64e0`](https://github.com/ferrix-os/ferrix/commit/3b5d64e0dcbdb27d2b7857854c96d62bea1669c0) (`develop`, 2026-12-13), using `git filter-repo`. The commits before this repository's own keep their original authors and messages; paths were rewritten from `src/lib/drivers/usb/<name>` and `src/lib/proto/<name>` (and earlier `libs/...`) to `crates/<name>`. The code is MIT licensed, as ferrix is.

`usb-mtp` came the same way from [zompinc/rockchip-hal](https://github.com/zompinc/rockchip-hal) at commit [`e926907`](https://github.com/zompinc/rockchip-hal/commit/e926907), from `src/mtp.rs` and `src/usb/mtp.rs`; its pull request references point there. rockchip-hal is MIT or Apache-2.0, so the code is MIT here. `usb-audio` came from its `src/usb/audio.rs` at commit [`e926907`](https://github.com/zompinc/rockchip-hal/commit/e926907) too, as a function rather than the whole device.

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
