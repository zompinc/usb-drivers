//! A USB host as logic over registers and DMA memory: an EHCI, OHCI or
//! xHCI controller, the hubs behind it, and the keyboards, mice and disks behind
//! those.
//!
//! In ferrix, where this crate came from, `usbhid` runs it in a ring-3
//! process under devmgr, for the STM32MP15 DK boards' USB host (`docs/INPUT.md` §7) and for a PC's xHCI
//! controllers (`docs/XHCI.md`). The process holds an
//! `IoMapping` of the controller's registers, its interrupt, a VMO pinned
//! with `PIN_COHERENT` for the memory the controller walks, and one control
//! channel to the kernel's input core per keyboard or mouse. None of those
//! exist in a unit test, so everything that decides a register value, a
//! descriptor or an event is here, written against [`Registers`], [`Dma`]
//! and [`Clock`], and tested against a model of each controller and of the
//! devices a DK board has on its bus:
//!
//! * [`aoa`]: Android Open Accessory, which asks an Android device to
//!   become an accessory's peer;
//! * [`host`]: what the bus asks of a controller, whichever it is;
//! * `ehci` (feature `ehci`): that controller -- its reset, its two
//!   schedules, control transfers, interrupt pipes polled every frame, and
//!   high-speed isochronous endpoints, for audio devices such as USB
//!   earphones;
//! * `ohci` (feature `ohci`): the full- and low-speed controller beside an
//!   EHCI -- control transfers, interrupt pipes and isochronous endpoints,
//!   polled, as a full-speed headset on the Orange Pi's host port needs;
//! * [`xhci`]: that one -- the hand-over from firmware, its rings, device
//!   slots, and control, interrupt, bulk and isochronous transfers;
//! * `dwc2` (feature `dwc2`): Synopsys's USB 2.0 OTG controller as a host,
//!   in its descriptor DMA mode -- control transfers, interrupt pipes and
//!   isochronous endpoints of up to three transactions a microframe, with
//!   buffers the processor may cache;
//! * `storage` (feature `storage`): a disk over the bulk-only transport;
//! * [`uac`]: USB Audio Class 2.0 headsets -- their streams, read from
//!   the configuration, the requests that set them going, and
//!   [`uac::Earphones`], which does it all over any [`Host`](host::Host);
//! * [`uvc`]: USB Video Class cameras -- their formats and frame sizes,
//!   the probe and commit that agree on one, the payload headers frames
//!   come in, and [`uvc::Webcam`], which streams one over any host;
//! * [`usb`]: the standard requests and descriptors;
//! * [`hub`]: the hub class's requests and port status;
//! * `hid` (feature `hid`): the boot protocol's reports, and the events
//!   and HELLO they make;
//! * `bus` (feature `bus`): enumeration, hot plugging, what the driver
//!   hands the core, and the interfaces it exports to class drivers of
//!   their own;
//! * `watch` (feature `hid`): which functions' raw reports the driver
//!   says, when asked.
//!
//! # What is not here
//!
//! Only the boot protocol: a keyboard's or mouse's boot interface, whose
//! report layout the HID specification fixes, so no report descriptor is
//! parsed. Isochronous transfers on EHCI, bulk transfers behind EHCI, a
//! full- or low-speed device on an EHCI root port -- which EHCI hands to a
//! companion controller -- and `SuperSpeed` hubs are not driven.
//!
//! # Waiting
//!
//! A control transfer takes a few frames, and a port reset fifty
//! milliseconds; enumeration waits for both in place, through
//! [`Clock::sleep_nanos`]. Interrupt pipes never wait: the controller
//! completes them in memory, and `bus::Bus::on_interrupt` reads what it
//! wrote.

#![no_std]
#![forbid(unsafe_code)]

pub mod aoa;
#[cfg(feature = "bus")]
pub mod bus;
#[cfg(feature = "dwc2")]
pub mod dwc2;
#[cfg(feature = "ehci")]
pub mod ehci;
#[cfg(feature = "hid")]
pub mod hid;
pub mod host;
pub mod hub;
mod iso;
#[cfg(feature = "ohci")]
pub mod ohci;
pub mod report;
#[cfg(feature = "storage")]
pub mod storage;
pub mod uac;
pub mod usb;
pub mod uvc;
#[cfg(feature = "hid")]
pub mod watch;
pub mod xhci;

#[cfg(test)]
extern crate std;

#[cfg(test)]
mod tests;

/// A window of 32-bit device registers, by byte offset.
pub trait Registers {
    /// Read the register at `offset`.
    fn read32(&self, offset: u32) -> u32;
    /// Write the register at `offset`.
    fn write32(&mut self, offset: u32, value: u32);
}

/// The memory the controller walks: `ehci::AREA_BYTES` or `ohci::AREA_BYTES`
/// bytes, or what
/// [`xhci::area_bytes`] says, that the program and the controller see alike,
/// a page at a time wherever each page is.
pub trait Dma {
    /// How many bytes there are.
    fn len(&self) -> usize;
    /// Whether there are none.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Read the aligned word at `offset`.
    fn read32(&self, offset: usize) -> u32;
    /// Write the aligned word at `offset`.
    fn write32(&mut self, offset: usize, value: u32);
    /// Read the byte at `offset`.
    fn read8(&self, offset: usize) -> u8;
    /// Write the byte at `offset`.
    fn write8(&mut self, offset: usize, value: u8);
    /// Read `bytes.len()` bytes from `offset`: by aligned words between
    /// the ends, as an uncached window reads a word as fast as a byte. A
    /// window with a faster copy says so here.
    fn read_bytes(&self, offset: usize, bytes: &mut [u8]) {
        let (head, words) = split(offset, bytes.len());
        let (first, rest) = bytes.split_at_mut(head);
        for (at, byte) in first.iter_mut().enumerate() {
            *byte = self.read8(offset + at);
        }
        let (middle, last) = rest.split_at_mut(words * 4);
        for (n, word) in middle.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *word = self.read32(offset + head + n * 4).to_le_bytes();
        }
        for (at, byte) in last.iter_mut().enumerate() {
            *byte = self.read8(offset + head + words * 4 + at);
        }
    }
    /// Write `bytes` at `offset`, by aligned words between the ends.
    fn write_bytes(&mut self, offset: usize, bytes: &[u8]) {
        let (head, words) = split(offset, bytes.len());
        let (first, rest) = bytes.split_at(head);
        for (at, &byte) in first.iter().enumerate() {
            self.write8(offset + at, byte);
        }
        let (middle, last) = rest.split_at(words * 4);
        for (n, word) in middle.as_chunks::<4>().0.iter().enumerate() {
            self.write32(offset + head + n * 4, u32::from_le_bytes(*word));
        }
        for (at, &byte) in last.iter().enumerate() {
            self.write8(offset + head + words * 4 + at, byte);
        }
    }
    /// The address the controller reaches the byte at `offset` by, if it
    /// has one below 4 GiB: EHCI's pointers are 32 bits.
    fn device_address(&self, offset: usize) -> Option<u32>;
    /// The address the controller reaches the byte at `offset` by, however
    /// high: for a controller whose pointers are 64 bits.
    fn wide_address(&self, offset: usize) -> Option<u64> {
        self.device_address(offset).map(u64::from)
    }
    /// Make what the program wrote to the `len` bytes at `offset` visible
    /// to the controller: where the processor caches the window, write the
    /// cache lines over them back to memory. A window the controller sees
    /// as the program does needs nothing, and nothing is the default.
    ///
    /// A driver that calls this (`dwc2`) flushes every write to a buffer
    /// before the controller may read it, so no cache line is ever left
    /// dirty for [`Dma::invalidate`] to drop; and keeps what both sides
    /// write while running, its descriptors, in the part of the window it
    /// says must not be cached.
    fn flush(&self, offset: usize, len: usize) {
        let _ = (offset, len);
    }
    /// Make what the controller wrote to the `len` bytes at `offset`
    /// visible to the program: where the processor caches the window, drop
    /// the cache lines over them, so the next read goes to memory. Called
    /// after the controller says it wrote them, before they are read.
    fn invalidate(&self, offset: usize, len: usize) {
        let _ = (offset, len);
    }
    /// Order the accesses on either side of this. Every write before it
    /// reaches the controller before any write after it, to memory or to a
    /// register; and no read after it sees memory older than a read before
    /// it did, so what a status word says is done is read whole. ARM's
    /// `dsb sy` does both.
    fn barrier(&self);
}

/// `len` bytes at `offset`, as the bytes before the first aligned word
/// and the whole words after them; the rest follow.
fn split(offset: usize, len: usize) -> (usize, usize) {
    let head = ((4 - offset % 4) % 4).min(len);
    (head, (len - head) / 4)
}

/// The first `len` of `bytes`, or all of them if there are fewer.
pub(crate) fn head_mut(bytes: &mut [u8], len: usize) -> &mut [u8] {
    let len = len.min(bytes.len());
    bytes.split_at_mut(len).0
}

/// Time, for the waits a bus needs.
pub trait Clock {
    /// Monotonic nanoseconds.
    fn now_nanos(&self) -> u64;
    /// Wait at least `nanos`.
    fn sleep_nanos(&mut self, nanos: u64);
}

/// What the driver is built from.
#[derive(Debug)]
pub struct Parts<R, D, C> {
    /// The controller's registers.
    pub registers: R,
    /// The memory it walks.
    pub memory: D,
    /// The time.
    pub clock: C,
}

/// A millisecond, in [`Clock`]'s units.
pub const MILLISECOND: u64 = 1_000_000;

/// Wait until `condition` holds, looking every `step` nanoseconds for at
/// most `limit`: whether it held.
fn wait_for<C: Clock>(
    clock: &mut C,
    limit: u64,
    step: u64,
    mut condition: impl FnMut() -> bool,
) -> bool {
    let until = clock.now_nanos().saturating_add(limit);
    loop {
        if condition() {
            return true;
        }
        if clock.now_nanos() >= until {
            return condition();
        }
        clock.sleep_nanos(step);
    }
}
