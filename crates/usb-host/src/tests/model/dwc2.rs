//! A model of a DWC2 core as a host, in descriptor DMA mode or buffer DMA
//! mode, over the same devices as the EHCI model's, on its one root port.
//! Its identity and build registers are an ESP32-P4's high-speed core's, as
//! read on a board.
//!
//! Time runs in microframes. A control or bulk channel runs its descriptor
//! list in the microframe after it is enabled; a periodic channel runs one
//! transaction in each frame whose frame list entry has its bit -- for a
//! high-speed device, in each microframe its scheduling bits name -- and a
//! device with nothing to say NAKs, leaving the descriptor active. A
//! channel halts after the descriptor that ends its list, or on an error.
//! An isochronous channel takes, in each of those (micro)frames, the
//! descriptor the (micro)frame number picks from its list, and passes over
//! one not active; it never halts on its own.
//!
//! In buffer DMA mode a channel runs its one transfer and halts: a control
//! one in the microframe after it is enabled, an interrupt one in the next
//! (micro)frame of the parity `HCCHAR` asks for. A device behind a
//! high-speed hub is reached through the hub's transaction translator: a
//! start-split hands it the transaction, which the device answers at once,
//! and halts with an ACK; a complete-split collects the answer from the
//! next microframe on (an interrupt one's from the second, as a
//! translator's budget has it, and [`Dwc2::translator_delay`] later), and
//! halts with NYET before then. An interrupt answer not collected in its
//! frame is dropped, as a translator drops it, with the report in it; the
//! device, which the translator acknowledged, has moved its toggle on, so
//! its next report comes at a toggle the host does not expect and is
//! thrown away, which brings the two back in step.
//!
//! What it checks as it goes, and records in [`Dwc2::violations`], is what
//! a real core would silently get wrong:
//!
//! * a channel enabled before the core is in host mode, with DMA off, or
//!   while it runs; in descriptor DMA mode with a split, or a list not
//!   512-byte aligned or outside the uncached part; in buffer DMA mode on a
//!   buffer not word-aligned;
//! * a split to the wrong hub or port, or of part of a payload, a split
//!   asking for more than a packet, an interrupt start-split past
//!   microframe 4 (its complete-splits would fall in the next frame), and
//!   a complete-split with no start-split before it, and `HCSPLT` set
//!   without its enable;
//! * `HPRT0` written with its enable set, which turns the port off;
//! * a root port reset held less than 10 ms;
//! * a SETUP that is not eight bytes, an IN descriptor that is not whole
//!   packets, a status stage the wrong way, and a data toggle the device
//!   does not expect;
//! * a full- or low-speed device reached through a hub without a split, or
//!   a high-speed one with one;
//! * an isochronous list not of 256 descriptors (64 at full speed), a
//!   high-speed one not 2048-byte aligned, a descriptor made active less
//!   than two microframes (a frame at full speed) before its own, and one
//!   asking for more than the endpoint's interval carries;
//! * the FIFOs set larger than the core's;
//! * and the cache: the buffers past `DESCRIPTOR_BYTES` are cached in 64-byte
//!   lines, so the controller reading a line the driver wrote and did not
//!   flush, the driver reading a line the controller wrote and it did not
//!   invalidate, or an invalidate dropping a line not flushed, is a
//!   violation; as is flushing or invalidating the uncached descriptors.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::format;
use std::rc::Rc;
use std::string::String;
use std::vec::Vec;

use super::area::{Area, Transfer, Walked};
pub(in crate::tests) use super::area::{Memory, Regs, Time};
use super::{Device, IsoTraffic, Model};
use crate::MILLISECOND;
use crate::dwc2::{AREA_BYTES, DESCRIPTOR_BYTES};
use crate::usb::Speed;

const PAGES: usize = AREA_BYTES / 4096;
const MICROFRAME: u64 = MILLISECOND / 8;
/// How long the core takes to come up in host mode once forced.
const MODE_SWITCH: u64 = 20 * MILLISECOND;
const CHANNELS: usize = 16;

/// The ESP32-P4's high-speed core, as read on the board.
pub(in crate::tests) const SNPSID: u32 = 0x4F54_430A;
pub(in crate::tests) const HWCFG2: u32 = 0x239F_FED2;
const HWCFG3: u32 = 0x0380_46E8;
pub(in crate::tests) const HWCFG4: u32 = 0xDE11_AA30;
const FIFO_DEPTH: u32 = 0x380;

const INT_HALTED: u32 = 1 << 1;
const INT_STALL: u32 = 1 << 3;
const INT_BABBLE: u32 = 1 << 8;
const INT_TRANSACTION: u32 = 1 << 7;
const INT_COMPLETE: u32 = 1 << 0;
const INT_NAK: u32 = 1 << 4;
const INT_ACK: u32 = 1 << 5;
const INT_NYET: u32 = 1 << 6;
const INT_TOGGLE: u32 = 1 << 10;
const INT_NO_DESCRIPTOR: u32 = 1 << 11;

const DESC_ACTIVE: u32 = 1 << 31;
const DESC_ERROR: u32 = 1 << 28;
const DESC_LAST: u32 = 1 << 26;
const DESC_SETUP: u32 = 1 << 24;
const DESC_BYTES: u32 = 0x1_FFFF;

const PID_DATA0: u32 = 0;
const PID_DATA1: u32 = 2;
const PID_SETUP: u32 = 3;

/// One host channel's registers and progress.
#[derive(Clone, Copy, Debug, Default)]
struct Channel {
    character: u32,
    split: u32,
    interrupts: u32,
    mask: u32,
    size: u32,
    dma: u32,
    running: bool,
    /// The descriptor it is at.
    index: u32,
    /// Asked to halt, which it does at the end of the microframe.
    halting: bool,
}

/// What a device said to a transfer, in buffer DMA mode.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Answer {
    /// It sent these bytes.
    In(Vec<u8>),
    /// It took what was sent.
    Out,
    Nak,
    Stall,
    /// It did not answer.
    Error,
    /// It sent a packet at a toggle the host does not expect, which the
    /// host throws away.
    Mismatch,
}

/// A start-split a translator holds: when it came, the device and
/// endpoint it went to, and the answer.
#[derive(Clone, Debug)]
struct Pending {
    at: u64,
    device: usize,
    endpoint: u8,
    answer: Answer,
}

/// The root port.
#[derive(Clone, Copy, Debug, Default)]
struct Port {
    child: Option<usize>,
    power: bool,
    enabled: bool,
    connect_change: bool,
    enable_change: bool,
    reset_since: Option<u64>,
}

/// The core and its bus.
#[derive(Debug)]
pub(in crate::tests) struct Dwc2 {
    /// The devices, and the requests they answer.
    pub(in crate::tests) world: Model,
    pub(in crate::tests) area: Area,
    pub(in crate::tests) snpsid: u32,
    pub(in crate::tests) hwcfg2: u32,
    pub(in crate::tests) hwcfg4: u32,
    ahb: u32,
    usb: u32,
    host_since: Option<u64>,
    reset_done: bool,
    interrupt_mask: u32,
    /// `GRXFSIZ`, `GNPTXFSIZ`, `HPTXFSIZ`.
    pub(in crate::tests) fifos: [u32; 3],
    fifo_config: u32,
    pub(in crate::tests) hcfg: u32,
    pub(in crate::tests) hfir: u32,
    channel_mask: u32,
    frame_list: u32,
    port: Port,
    channels: [Channel; CHANNELS],
    pub(in crate::tests) microframes: u64,
    transfer: Option<Transfer>,
    pub(in crate::tests) violations: Vec<String>,
    /// The data toggle each device's IN endpoint sends next.
    toggles: BTreeMap<(usize, u8), u32>,
    /// Control transfers run.
    pub(in crate::tests) transfers: u32,
    /// Stall this many of the next interrupt transactions.
    pub(in crate::tests) stall_next: u32,
    /// A wedged core: its channels neither move nor halt.
    pub(in crate::tests) wedged: bool,
    /// Isochronous packets moved, by device and endpoint address.
    pub(in crate::tests) iso: BTreeMap<(usize, u8), IsoTraffic>,
    /// Bytes each isochronous IN packet comes short by.
    pub(in crate::tests) iso_short: usize,
    /// `HFNUM` reads that come out ahead, at most one a microframe and only
    /// in microframes 0 and 4 of a frame, as the ESP32-P4's core does now
    /// and then: by three, two past the descriptor the core is at, which
    /// here (where a microframe's descriptor moves as it starts) is the
    /// next one. And the microframe of the last.
    pub(in crate::tests) hfnum_jumps: core::cell::Cell<usize>,
    jumped_at: core::cell::Cell<u64>,
    /// Halt on this many of the next active isochronous descriptors with
    /// babble, leaving them active, as a core does for a device that sends
    /// past its packet.
    pub(in crate::tests) iso_babble: usize,
    /// Pass over this many of the next active isochronous descriptors, as a
    /// core too busy for them: they stay active.
    pub(in crate::tests) iso_skip: usize,
    /// Each channel's start-split a translator holds.
    splits: BTreeMap<usize, Pending>,
    /// Microframes a translator takes past its least before a
    /// complete-split finds its answer.
    pub(in crate::tests) translator_delay: u64,
    /// In buffer DMA mode, the toggle a control transfer's next data packet
    /// must have, the IN data stage the device has yet to send, and the OUT
    /// one it has taken.
    control_pid: u32,
    staged: Vec<u8>,
    taken: Vec<u8>,
    /// Start-splits run.
    pub(in crate::tests) start_splits: u32,
    /// Isochronous OUT parts a translator holds, by channel: the
    /// microframe of the last, and the bytes so far.
    parts: BTreeMap<usize, (u64, Vec<u8>)>,
    /// Isochronous OUT packets a translator got only part of, which it
    /// sends on garbled.
    pub(in crate::tests) garbled: u32,
    /// Leave isochronous start-splits unanswered, the channel running,
    /// until it is disabled.
    pub(in crate::tests) iso_silent: bool,
    /// The microframes of the last isochronous and interrupt start-splits:
    /// a translator that takes both in one garbles the isochronous packet.
    iso_started: Option<u64>,
    interrupt_started: Option<u64>,
    /// Halt this many of the next interrupt transactions with NYET, as no
    /// device should.
    pub(in crate::tests) nyet_next: u32,
    /// Interrupt endpoints whose report a translator dropped: each has
    /// moved its toggle on, and its next report is one the host does not
    /// expect.
    out_of_step: std::collections::BTreeSet<(usize, u8)>,
}

pub(in crate::tests) type Shared = Rc<RefCell<Dwc2>>;

impl Dwc2 {
    pub(in crate::tests) fn new() -> Shared {
        let world = Rc::try_unwrap(Model::new())
            .expect("the only reference")
            .into_inner();
        let pages = Area::scattered(0x4800_0000, PAGES, 7, 1);
        Rc::new(RefCell::new(Dwc2 {
            world,
            area: Area::new(AREA_BYTES, pages, DESCRIPTOR_BYTES),
            snpsid: SNPSID,
            hwcfg2: HWCFG2,
            hwcfg4: HWCFG4,
            ahb: 0,
            // A 16-bit UTMI+ PHY, as the board's.
            usb: 0x1400_1408,
            host_since: None,
            reset_done: false,
            interrupt_mask: 0,
            fifos: [0x400, 0x0400_0400, 0x0400_0800],
            fifo_config: 0x0380_0400,
            hcfg: 0x200,
            hfir: 0,
            channel_mask: 0,
            frame_list: 0,
            port: Port::default(),
            channels: [Channel::default(); CHANNELS],
            microframes: 0,
            transfer: None,
            violations: Vec::new(),
            toggles: BTreeMap::new(),
            transfers: 0,
            stall_next: 0,
            wedged: false,
            iso: BTreeMap::new(),
            iso_short: 0,
            iso_babble: 0,
            hfnum_jumps: core::cell::Cell::new(0),
            jumped_at: core::cell::Cell::new(u64::MAX),
            iso_skip: 0,
            splits: BTreeMap::new(),
            translator_delay: 0,
            control_pid: PID_DATA1,
            staged: Vec::new(),
            taken: Vec::new(),
            start_splits: 0,
            parts: BTreeMap::new(),
            garbled: 0,
            iso_silent: false,
            iso_started: None,
            interrupt_started: None,
            nyet_next: 0,
            out_of_step: std::collections::BTreeSet::new(),
        }))
    }

    pub(in crate::tests) fn add(&mut self, device: Device) -> usize {
        self.world.add(device)
    }

    pub(in crate::tests) fn plug(&mut self, device: usize) {
        self.world.devices[device].address = 0;
        self.world.devices[device].configured = 0;
        self.port.child = Some(device);
        self.port.connect_change = true;
        self.sync_root();
    }

    pub(in crate::tests) fn unplug(&mut self) {
        self.port.child = None;
        if self.port.enabled {
            self.port.enable_change = true;
        }
        self.port.enabled = false;
        self.port.connect_change = true;
        self.sync_root();
    }

    pub(in crate::tests) fn report(&mut self, device: usize, endpoint: u8, bytes: &[u8]) {
        self.world.report(device, endpoint, bytes);
    }

    pub(in crate::tests) fn powered(&self) -> bool {
        self.port.power
    }

    /// The frame list's entries, by frame.
    pub(in crate::tests) fn frame_list(&self) -> Vec<u32> {
        (0..64)
            .map(|frame| self.area.read32(self.frame_list + frame * 4))
            .collect()
    }

    /// Whether channel `channel` runs.
    pub(in crate::tests) fn running(&self, channel: usize) -> bool {
        self.channels[channel].running
    }

    /// Channel `channel`'s `HCINT`.
    pub(in crate::tests) fn interrupts(&self, channel: usize) -> u32 {
        self.channels[channel].interrupts
    }

    fn violation(&mut self, text: String) {
        self.violations.push(text);
    }

    /// The world's root port 0 follows this one, so it finds devices.
    fn sync_root(&mut self) {
        let root = &mut self.world.roots[0];
        root.child = self.port.child;
        root.enabled = self.port.enabled;
        root.owner = false;
    }

    fn host_mode(&self) -> bool {
        self.host_since
            .is_some_and(|since| self.world.now >= since + MODE_SWITCH)
    }

    fn high_speed(&self) -> bool {
        self.port
            .child
            .is_some_and(|child| self.world.devices[child].speed == Speed::High)
    }

    // -----------------------------------------------------------------------
    // Registers
    // -----------------------------------------------------------------------

    fn read(&self, offset: u32) -> u32 {
        match offset {
            0x008 => self.ahb,
            0x00C => self.usb,
            0x010 => (1 << 31) | (u32::from(self.reset_done) << 29),
            0x014 => self.global_status(),
            0x018 => self.interrupt_mask,
            0x024 => self.fifos[0],
            0x028 => self.fifos[1],
            0x040 => self.snpsid,
            0x048 => self.hwcfg2,
            0x04C => HWCFG3,
            0x050 => self.hwcfg4,
            0x05C => self.fifo_config,
            0x100 => self.fifos[2],
            0x400 => self.hcfg,
            0x404 => self.hfir,
            0x408 => self.frame_number(),
            0x414 => self.haint(),
            0x418 => self.channel_mask,
            0x41C => self.frame_list,
            0x440 => self.hprt0(),
            0x500..0x700 => {
                let channel = &self.channels[((offset - 0x500) / 0x20) as usize];
                match offset % 0x20 {
                    0x00 => channel.character | (u32::from(channel.running) << 31),
                    0x04 => channel.split,
                    0x08 => channel.interrupts,
                    0x0C => channel.mask,
                    0x10 => channel.size,
                    0x14 => channel.dma,
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    fn global_status(&self) -> u32 {
        let port = self.port.connect_change || self.port.enable_change;
        u32::from(self.host_mode()) | (u32::from(port) << 24) | (u32::from(self.haint() != 0) << 25)
    }

    fn haint(&self) -> u32 {
        self.channels
            .iter()
            .enumerate()
            .filter(|(_, c)| c.interrupts & c.mask != 0)
            .fold(0, |bits, (n, _)| bits | (1 << n))
    }

    fn frame_number(&self) -> u32 {
        let count = if self.high_speed() {
            self.microframes
        } else {
            self.microframes / 8
        };
        let jumps = self.hfnum_jumps.get();
        if self.high_speed()
            && jumps > 0
            && self.microframes.is_multiple_of(4)
            && self.jumped_at.get() != self.microframes
        {
            self.hfnum_jumps.set(jumps - 1);
            self.jumped_at.set(self.microframes);
            return ((count + 3) & 0x3FFF) as u32;
        }
        (count & 0x3FFF) as u32
    }

    fn hprt0(&self) -> u32 {
        let speed = match self.port.child.map(|child| self.world.devices[child].speed) {
            Some(Speed::Full) => 1,
            Some(Speed::Low) => 2,
            _ => 0,
        };
        u32::from(self.port.child.is_some())
            | (u32::from(self.port.connect_change) << 1)
            | (u32::from(self.port.enabled) << 2)
            | (u32::from(self.port.enable_change) << 3)
            | (u32::from(self.port.reset_since.is_some()) << 8)
            | (u32::from(self.port.power) << 12)
            | (speed << 17)
    }

    fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0x008 => self.ahb = value,
            0x00C => {
                if value & (1 << 29) != 0 && self.usb & (1 << 29) == 0 {
                    self.host_since = Some(self.world.now);
                }
                self.usb = value;
            }
            0x010 => self.write_reset(value),
            0x018 => self.interrupt_mask = value,
            0x024 => self.fifos[0] = value,
            0x028 => self.fifos[1] = value,
            0x05C => self.fifo_config = value,
            0x100 => self.fifos[2] = value,
            0x400 => self.write_hcfg(value),
            0x404 => self.hfir = value,
            0x418 => self.channel_mask = value,
            0x41C => self.frame_list = value,
            0x440 => self.write_port(value),
            0x500..0x700 => {
                let channel = ((offset - 0x500) / 0x20) as usize;
                self.write_channel(channel, offset % 0x20, value);
            }
            _ => {}
        }
    }

    fn write_reset(&mut self, value: u32) {
        if value & 1 != 0 {
            // A soft reset stops every channel; the mode the driver forced
            // stays.
            self.channels = [Channel::default(); CHANNELS];
            self.reset_done = true;
        }
        if value & (1 << 29) != 0 && value & 1 == 0 {
            self.reset_done = false;
        }
        if value & (3 << 4) != 0 && self.channels.iter().any(|c| c.running) {
            self.violation("a FIFO flushed while a channel runs".into());
        }
    }

    fn write_hcfg(&mut self, value: u32) {
        if (value ^ self.hcfg) & (1 << 23) != 0 && self.channels.iter().any(|c| c.running) {
            self.violation("descriptor DMA switched while a channel runs".into());
        }
        self.hcfg = value;
    }

    fn write_port(&mut self, value: u32) {
        let now = self.world.now;
        if value & (1 << 2) != 0 {
            self.violation(format!(
                "HPRT0 written as {value:#x}, its enable set: the port is off"
            ));
            if self.port.enabled {
                self.port.enable_change = true;
            }
            self.port.enabled = false;
        }
        if value & (1 << 1) != 0 {
            self.port.connect_change = false;
        }
        if value & (1 << 3) != 0 {
            self.port.enable_change = false;
        }
        self.port.power = value & (1 << 12) != 0;
        let reset = value & (1 << 8) != 0;
        match (reset, self.port.reset_since) {
            (true, None) => {
                if !self.port.power {
                    self.violation("the root port reset unpowered".into());
                }
                self.port.reset_since = Some(now);
                self.port.enabled = false;
            }
            (false, Some(since)) => {
                self.port.reset_since = None;
                if now - since < 10 * MILLISECOND {
                    self.violation(format!("a root port reset of {} ns", now - since));
                }
                if let Some(child) = self.port.child {
                    self.world.devices[child].address = 0;
                    self.port.enabled = true;
                    self.port.enable_change = true;
                    // The frame interval the core loads for the speed found,
                    // in UTMI PHY clocks: as the ESP32-P4's read for a
                    // low-speed device (60 MHz, 1 ms), and 30 MHz for 125 us
                    // at high speed.
                    self.hfir = if self.world.devices[child].speed == Speed::High {
                        3750
                    } else {
                        60_000
                    };
                }
            }
            _ => {}
        }
        self.sync_root();
    }

    fn write_channel(&mut self, n: usize, register: u32, value: u32) {
        let running = self.channels[n].running;
        match register {
            0x00 => self.write_character(n, value),
            0x04 => self.channels[n].split = value,
            0x08 => self.channels[n].interrupts &= !value,
            0x0C => self.channels[n].mask = value,
            0x10 | 0x14 if running => {
                self.violation(format!("channel {n}'s transfer rewritten while it runs"));
            }
            0x10 => self.channels[n].size = value,
            0x14 => self.channels[n].dma = value,
            _ => {}
        }
    }

    fn write_character(&mut self, n: usize, value: u32) {
        let enable = value & (1 << 31) != 0;
        let disable = value & (1 << 30) != 0;
        if self.channels[n].running {
            if enable && disable {
                self.channels[n].halting = true;
            } else if enable {
                self.violation(format!("channel {n} enabled while it runs"));
            }
            return;
        }
        self.channels[n].character = value & !(3 << 30);
        if enable {
            // What was put out while it was halted, before it runs again.
            self.check_deactivated();
            self.start(n);
        }
    }

    fn start(&mut self, n: usize) {
        let channel = self.channels[n];
        let list = channel.dma;
        let mut problems = Vec::new();
        if !self.host_mode() {
            problems.push("before the core is a host");
        }
        if self.ahb & (1 << 5) == 0 {
            problems.push("with DMA off");
        }
        if self.buffer_mode() {
            if list & 3 != 0 {
                problems.push("on a buffer not word-aligned");
            }
        } else {
            if channel.split != 0 {
                problems.push("with a split, which descriptor DMA cannot do");
            }
            if list & 0x1FF != 0 {
                problems.push("on a list not 512-byte aligned");
            }
            if self.area.offset(list) >= DESCRIPTOR_BYTES {
                problems.push("on a list in the cached part");
            }
        }
        if (channel.character >> 20) & 3 == 0 {
            problems.push("with no transactions a frame");
        }
        let [receive, non_periodic, periodic] = self.fifos;
        let total = receive + (non_periodic >> 16) + (periodic >> 16);
        if total > FIFO_DEPTH || self.fifo_config >> 16 != total {
            problems.push("with the FIFOs set past the core's");
        }
        for problem in problems {
            self.violation(format!("channel {n} enabled {problem}"));
        }
        let channel = &mut self.channels[n];
        channel.running = true;
        channel.index = 0;
        channel.halting = false;
    }

    // -----------------------------------------------------------------------
    // Time
    // -----------------------------------------------------------------------

    fn advance(&mut self, nanos: u64) {
        let until = self.world.now + nanos.max(1);
        while (self.microframes + 1) * MICROFRAME <= until {
            self.microframes += 1;
            self.world.now = self.microframes * MICROFRAME;
            self.area.now = self.microframes;
            self.run_microframe();
        }
        self.world.now = until;
    }

    fn run_microframe(&mut self) {
        self.check_deactivated();
        if self.wedged {
            return;
        }
        if self.buffer_mode() {
            self.run_buffered();
        } else {
            if self.port.enabled && self.hcfg & (1 << 26) != 0 {
                self.run_periodic();
            }
            for n in 0..CHANNELS {
                let channel = self.channels[n];
                let kind = (channel.character >> 18) & 3;
                if channel.running && !channel.halting && (kind == 0 || kind == 2) {
                    self.run_list(n);
                }
            }
        }
        for n in 0..CHANNELS {
            if self.channels[n].running && self.channels[n].halting {
                self.halt(n, 0);
            }
        }
        if self.microframes % 8 == 7 {
            // In buffer DMA mode a stream is a full-speed one, a packet a
            // frame through a translator.
            let last = if self.high_speed() && !self.buffer_mode() {
                self.microframes
            } else {
                self.microframes / 8
            };
            for traffic in self.iso.values_mut() {
                traffic.end(last);
            }
        }
    }

    fn run_periodic(&mut self) {
        let microframe = (self.microframes % 8) as u32;
        let high = self.high_speed();
        if !high && microframe != 0 {
            return;
        }
        let frame = (self.microframes / 8 % 64) as u32;
        let entry = self.area.read32(self.frame_list + frame * 4);
        for n in 0..CHANNELS {
            let channel = self.channels[n];
            let scheduled = !high || channel.size & (1 << microframe) != 0;
            if entry & (1 << n) == 0 || !channel.running || channel.halting || !scheduled {
                continue;
            }
            match (channel.character >> 18) & 3 {
                1 => self.run_iso(n),
                3 => self.run_interrupt(n),
                _ => {}
            }
        }
    }

    // -----------------------------------------------------------------------
    // Descriptors
    // -----------------------------------------------------------------------

    /// The channel's current descriptor: its address, and its status; a
    /// channel that finds it inactive halts with no descriptor.
    fn descriptor(&mut self, n: usize) -> Option<(u32, u32)> {
        let channel = self.channels[n];
        let count = ((channel.size >> 8) & 0xFF) + 1;
        if channel.index >= count {
            self.violation(format!("channel {n} past its {count} descriptors"));
            self.halt(n, INT_NO_DESCRIPTOR);
            return None;
        }
        let at = channel.dma + channel.index * 8;
        let status = self.area.read32(at);
        if status & DESC_ACTIVE == 0 {
            self.halt(n, INT_NO_DESCRIPTOR);
            return None;
        }
        Some((at, status))
    }

    /// Finish the descriptor at `at` with `left` bytes not moved, or in
    /// error; then go on, or halt after the list's last.
    fn retire(&mut self, n: usize, at: u32, status: u32, left: usize, error: bool) {
        let finished = (status & !(DESC_ACTIVE | DESC_BYTES | (3 << 28)))
            | if error { DESC_ERROR } else { 0 }
            | left as u32;
        self.area.write32(at, finished);
        self.area.finish(at);
        if status & DESC_LAST != 0 {
            self.halt(n, INT_COMPLETE);
        } else {
            self.channels[n].index += 1;
        }
    }

    /// The buffer of channel `n`'s isochronous descriptor at `at`, checked
    /// to start a 128-byte line: the largest a cache may have.
    fn iso_buffer(&mut self, n: usize, at: u32) -> u32 {
        let buffer = self.area.read32(at + 4);
        if !buffer.is_multiple_of(128) {
            self.violation(format!(
                "channel {n}: an isochronous buffer at {buffer:#x}, not on a 128-byte line"
            ));
        }
        buffer
    }

    /// The isochronous descriptors the driver put out since the last
    /// microframe: none the core may be reading then, in the (micro)frame
    /// it was in or the next.
    fn check_deactivated(&mut self) {
        let high = self.high_speed();
        for (offset, when) in core::mem::take(&mut self.area.deactivated) {
            for n in 0..CHANNELS {
                let channel = self.channels[n];
                if !channel.running || (channel.character >> 18) & 3 != 1 {
                    continue;
                }
                let list = u64::from((channel.size >> 8) & 0xFF) + 1;
                let start = self.area.offset(channel.dma);
                let Some(index) = offset.checked_sub(start).map(|at| at as u64 / 8) else {
                    continue;
                };
                if index >= list {
                    continue;
                }
                let count = if high { when } else { when / 8 };
                if index == count % list || index == (count + 1) % list {
                    self.violation(format!(
                        "channel {n}: descriptor {index} put out while the core may read it"
                    ));
                }
            }
        }
    }

    fn halt(&mut self, n: usize, why: u32) {
        let channel = &mut self.channels[n];
        channel.running = false;
        channel.halting = false;
        channel.interrupts |= why | INT_HALTED;
    }

    /// The device the channel's address reaches, checked for its speed.
    fn device_of(&mut self, n: usize) -> Option<usize> {
        let character = self.channels[n].character;
        let address = ((character >> 22) & 0x7F) as u8;
        let device = self.world.find(address)?;
        let speed = self.world.devices[device].speed;
        let low = character & (1 << 17) != 0;
        if low != (speed == Speed::Low) {
            self.violation(format!("channel {n} for a device of another speed"));
        }
        if speed != Speed::High && self.world.parent(device).is_some() {
            self.violation(format!("channel {n} to a {speed:?} device behind a hub"));
            return None;
        }
        Some(device)
    }

    /// The toggle channel `n`'s transfer starts at.
    fn pid(&self, n: usize) -> u32 {
        (self.channels[n].size >> 29) & 3
    }

    /// The bytes channel `n`'s transfer asks for, in buffer DMA mode.
    fn asked(&self, n: usize) -> usize {
        (self.channels[n].size & 0x7_FFFF) as usize
    }

    fn packet(&self, n: usize) -> usize {
        (self.channels[n].character & 0x7FF) as usize
    }

    fn inward(&self, n: usize) -> bool {
        self.channels[n].character & (1 << 15) != 0
    }

    /// An IN descriptor asks for whole packets, at least one.
    fn check_whole(&mut self, n: usize, asked: usize) {
        let packet = self.packet(n);
        if self.inward(n) && (asked == 0 || packet == 0 || !asked.is_multiple_of(packet)) {
            self.violation(format!(
                "channel {n}: an IN descriptor of {asked} bytes, packets of {packet}"
            ));
        }
    }

    /// Run a control or bulk channel's list until it halts.
    fn run_list(&mut self, n: usize) {
        for _ in 0..256 {
            if !self.channels[n].running {
                return;
            }
            let Some((at, status)) = self.descriptor(n) else {
                return;
            };
            let Some(device) = self.device_of(n) else {
                self.channels[n].interrupts |= INT_TRANSACTION;
                self.retire(n, at, status, (status & DESC_BYTES) as usize, true);
                self.halt(n, INT_TRANSACTION);
                return;
            };
            if (self.channels[n].character >> 18) & 3 == 0 {
                self.run_control(n, device, at, status);
            }
        }
    }

    /// A SETUP of `asked` bytes in `buffer` to `device` on channel `n`:
    /// whether the device took it rather than stalling.
    fn setup(&mut self, n: usize, device: usize, buffer: u32, asked: usize) -> bool {
        self.transfers += 1;
        if asked != 8 || self.inward(n) {
            self.violation(format!("a SETUP of {asked} bytes"));
        }
        let bytes = self.area.read_buffer(buffer, 8, &mut self.violations);
        let setup: [u8; 8] = bytes.try_into().expect("eight bytes");
        let packet = self.packet(n);
        self.transfer = self
            .world
            .begin_control(device, setup, packet, &mut self.violations);
        self.transfer.is_some()
    }

    fn run_control(&mut self, n: usize, device: usize, at: u32, status: u32) {
        let asked = (status & DESC_BYTES) as usize;
        let buffer = self.area.read32(at + 4);
        let pid = self.pid(n);
        let inward = self.inward(n);
        if status & DESC_SETUP != 0 {
            if pid != PID_SETUP {
                self.violation(format!("a SETUP at PID {pid}"));
            }
            let stalled = !self.setup(n, device, buffer, asked);
            self.retire(n, at, status, 0, stalled);
            if stalled {
                self.halt(n, INT_STALL);
            }
            return;
        }
        self.check_whole(n, asked);
        if pid != PID_DATA1 {
            self.violation(format!("a data or status stage at PID {pid}"));
        }
        if Transfer::data_stage(self.transfer) == Some(inward) {
            let left = if inward {
                let data = self.world.control_in(device, asked);
                self.area.write_buffer(buffer, &data, &mut self.violations);
                asked - data.len()
            } else {
                let bytes = self.area.read_buffer(buffer, asked, &mut self.violations);
                self.world.control_out(device, bytes);
                0
            };
            if let Some(transfer) = &mut self.transfer {
                transfer.data_done = true;
            }
            self.retire(n, at, status, left, false);
        } else {
            // An IN status stage asks for a packet, and the device sends
            // none of it.
            let moved = if inward { 0 } else { asked };
            let transfer = self.transfer.take();
            self.world
                .end_control(device, transfer, inward, moved, &mut self.violations);
            self.retire(n, at, status, asked, false);
        }
    }

    /// The transactions of an isochronous channel's (micro)frame, if its
    /// descriptor for it is active.
    fn run_iso(&mut self, n: usize) {
        let channel = self.channels[n];
        let high = self.high_speed();
        let list = u64::from((channel.size >> 8) & 0xFF) + 1;
        let wanted = if high { 256 } else { 64 };
        if list != wanted {
            self.violation(format!("channel {n}: an isochronous list of {list}"));
        }
        if high && channel.dma & 0x7FF != 0 {
            self.violation(format!("channel {n}: a list not 2048-byte aligned"));
        }
        let count = if high {
            self.microframes
        } else {
            self.microframes / 8
        };
        let at = channel.dma + (count % list) as u32 * 8;
        let status = self.area.read32(at);
        if status & DESC_ACTIVE == 0 {
            return;
        }
        if self.iso_skip > 0 {
            self.iso_skip -= 1;
            return;
        }
        if self.iso_babble > 0 {
            self.iso_babble -= 1;
            self.halt(n, INT_BABBLE);
            return;
        }
        let ahead = if high { 2 } else { 8 };
        let offset = self.area.offset(at);
        if !self.area.ordered(offset + 4, offset) {
            self.violation(format!(
                "channel {n}: a descriptor made active with no barrier after its address"
            ));
        }
        if let Some(&made) = self.area.activated.get(&offset)
            && made + ahead > self.microframes
        {
            self.violation(format!(
                "channel {n}: a descriptor made active in microframe {made} for {}",
                self.microframes
            ));
        }
        let asked = (status & 0xFFF) as usize;
        let buffer = self.iso_buffer(n, at);
        let packet = self.packet(n);
        let transactions = ((channel.character >> 20) & 3) as usize;
        let inward = self.inward(n);
        let endpoint = ((channel.character >> 11) & 0xF) as u8 | if inward { 0x80 } else { 0 };
        let Some(device) = self.device_of(n) else {
            self.area.write32(at, (status & !DESC_ACTIVE) | DESC_ERROR);
            self.area.finish(at);
            return;
        };
        let declared = self.world.iso_sizes(device, endpoint);
        if !declared
            .iter()
            .any(|&size| size & 0x7FF == packet && (size >> 11) + 1 == transactions)
        {
            self.violation(format!(
                "channel {n}: endpoint {endpoint:#x} as {packet} x {transactions}, declared {declared:?}"
            ));
        }
        if asked == 0 || asked > packet * transactions {
            self.violation(format!(
                "channel {n}: an isochronous descriptor of {asked} bytes"
            ));
        }
        let traffic = self.iso.entry((device, endpoint)).or_default();
        traffic.moved(count);
        let sent = traffic.sent;
        let left = if inward {
            traffic.sent += 1;
            let bytes = match self.world.devices[device].video.as_mut() {
                Some(video) => video.packet(asked),
                None => (0..asked).map(|i| ((sent + i) % 251) as u8).collect(),
            };
            let moved = bytes.len().min(asked.saturating_sub(self.iso_short));
            self.area
                .write_buffer(buffer, &bytes[..moved], &mut self.violations);
            asked - moved
        } else {
            let bytes = self.area.read_buffer(buffer, asked, &mut self.violations);
            self.iso
                .entry((device, endpoint))
                .or_default()
                .received
                .push(bytes);
            0
        };
        self.area.write32(
            at,
            (status & !(DESC_ACTIVE | 0xFFF | (3 << 28))) | left as u32,
        );
        self.area.finish(at);
    }

    /// One transaction of an interrupt channel's current descriptor.
    fn run_interrupt(&mut self, n: usize) {
        let Some((at, status)) = self.descriptor(n) else {
            return;
        };
        let asked = (status & DESC_BYTES) as usize;
        self.check_whole(n, asked);
        let answer = match self.device_of(n) {
            Some(device) => self.interrupt_answer(n, device),
            None => Answer::Error,
        };
        match answer {
            Answer::In(report) => {
                let size = &mut self.channels[n].size;
                *size = (*size & !(3 << 29)) | (toggled(*size >> 29 & 3) << 29);
                let buffer = self.area.read32(at + 4);
                let moved = report.len().min(asked);
                self.area
                    .write_buffer(buffer, &report[..moved], &mut self.violations);
                self.retire(n, at, status, asked - moved, false);
            }
            Answer::Stall => {
                self.retire(n, at, status, asked, true);
                self.halt(n, INT_STALL);
            }
            Answer::Error => {
                self.retire(n, at, status, asked, true);
                self.halt(n, INT_TRANSACTION);
            }
            Answer::Nak | Answer::Out | Answer::Mismatch => {}
        }
    }

    /// What `device` says to an IN on interrupt channel `n`, at the toggle
    /// the channel asks with.
    fn interrupt_answer(&mut self, n: usize, device: usize) -> Answer {
        if self.world.devices[device].configured == 0 {
            return Answer::Error;
        }
        let endpoint = ((self.channels[n].character >> 11) & 0xF) as u8;
        if self.stall_next > 0 || self.world.devices[device].stall_interrupts {
            self.stall_next = self.stall_next.saturating_sub(1);
            // The device's endpoint is halted; clearing it starts at DATA0.
            let _ = self.toggles.insert((device, endpoint), PID_DATA0);
            return Answer::Stall;
        }
        let Some(report) = self.world.next_report(device, endpoint) else {
            return Answer::Nak;
        };
        let pid = self.pid(n);
        let expected = *self.toggles.entry((device, endpoint)).or_insert(PID_DATA0);
        let _ = self.toggles.insert((device, endpoint), toggled(expected));
        if pid == expected {
            Answer::In(report)
        } else if self.out_of_step.remove(&(device, endpoint)) {
            Answer::Mismatch
        } else {
            self.violation(format!(
                "channel {n}: an IN at PID {pid}, the device sends {expected}"
            ));
            Answer::In(report)
        }
    }

    // -----------------------------------------------------------------------
    // Buffer DMA mode
    // -----------------------------------------------------------------------

    fn buffer_mode(&self) -> bool {
        self.hcfg & (1 << 23) == 0
    }

    /// Each running channel's transfer: a control one now, an interrupt one
    /// if this (micro)frame has the parity it asks for.
    fn run_buffered(&mut self) {
        let high = self.high_speed();
        let count = if high {
            self.microframes
        } else {
            self.microframes / 8
        };
        for n in 0..CHANNELS {
            let channel = self.channels[n];
            if !channel.running || channel.halting {
                continue;
            }
            let periodic = match (channel.character >> 18) & 3 {
                0 => false,
                1 | 3 => true,
                _ => continue,
            };
            if periodic {
                let odd = channel.character & (1 << 29) != 0;
                if !self.port.enabled
                    || (!high && !self.microframes.is_multiple_of(8))
                    || (count % 2 == 1) != odd
                {
                    continue;
                }
            }
            self.run_buffered_channel(n, periodic);
        }
    }

    fn run_buffered_channel(&mut self, n: usize, periodic: bool) {
        let split = self.channels[n].split;
        if split != 0 && split & (1 << 31) == 0 {
            self.violation(format!("channel {n}: HCSPLT {split:#x} without its enable"));
        }
        if (self.channels[n].character >> 18) & 3 == 1 {
            return self.iso_start_split(n);
        }
        if periodic && split == 0 && self.nyet_next > 0 {
            self.nyet_next -= 1;
            return self.halt(n, INT_NYET);
        }
        // A complete-split is the translator's to answer, from what it
        // holds: the device may answer to another address by now.
        if split & (1 << 31) != 0 && split & (1 << 16) != 0 {
            return self.complete_split(n, periodic);
        }
        let Some(device) = self.split_device(n) else {
            return self.halt(n, INT_TRANSACTION);
        };
        if split & (1 << 31) == 0 {
            let answer = self.answer(n, device, periodic);
            self.finish(n, answer);
        } else {
            self.start_split(n, device, periodic);
        }
    }

    /// The device channel `n` reaches, checked for its speed and for a
    /// split that goes through its hub's translator, or none.
    fn split_device(&mut self, n: usize) -> Option<usize> {
        let iso = (self.channels[n].character >> 18) & 3 == 1;
        let character = self.channels[n].character;
        let split = self.channels[n].split;
        let address = ((character >> 22) & 0x7F) as u8;
        let device = self.world.find(address)?;
        let speed = self.world.devices[device].speed;
        if (character & (1 << 17) != 0) != (speed == Speed::Low) {
            self.violation(format!("channel {n} for a device of another speed"));
        }
        let translator = if speed == Speed::High {
            None
        } else {
            self.world.translator(device)
        };
        match (translator, split & (1 << 31) != 0) {
            (None, false) => Some(device),
            (None, true) => {
                self.violation(format!("channel {n}: a split to a device that needs none"));
                None
            }
            (Some(_), false) => {
                self.violation(format!(
                    "channel {n} to a {speed:?} device behind a hub, with no split"
                ));
                None
            }
            (Some((hub, port)), true) => {
                let asked = (((split >> 7) & 0x7F) as u8, (split & 0x7F) as u8);
                if asked != (hub, port) {
                    self.violation(format!(
                        "channel {n}: a split to hub {} port {}, the device is behind {hub} port {port}",
                        asked.0, asked.1
                    ));
                }
                if !iso && (split >> 14) & 3 != 3 {
                    self.violation(format!("channel {n}: a split of part of a payload"));
                }
                Some(device)
            }
        }
    }

    /// What `device` says to channel `n`'s transfer.
    fn answer(&mut self, n: usize, device: usize, periodic: bool) -> Answer {
        let size = self.channels[n].size;
        let asked = self.asked(n);
        if (size >> 19) & 0x3FF == 0 {
            self.violation(format!("channel {n}: a transfer of no packets"));
        }
        if self.inward(n) {
            self.check_whole(n, asked);
        }
        if periodic {
            self.interrupt_answer(n, device)
        } else {
            self.control_answer(n, device, asked)
        }
    }

    /// What `device` says to a control transfer of `asked` bytes, a stage
    /// or a packet of one.
    fn control_answer(&mut self, n: usize, device: usize, asked: usize) -> Answer {
        let buffer = self.channels[n].dma;
        let packet = self.packet(n).max(1);
        let pid = self.pid(n);
        let inward = self.inward(n);
        if pid == PID_SETUP {
            self.control_pid = PID_DATA1;
            self.staged.clear();
            self.taken.clear();
            return if self.setup(n, device, buffer, asked) {
                Answer::Out
            } else {
                Answer::Stall
            };
        }
        let Some(transfer) = self.transfer else {
            self.violation(format!(
                "channel {n}: a control packet with no SETUP before it"
            ));
            return Answer::Error;
        };
        if transfer.length > 0 && inward == transfer.inward {
            if pid != self.control_pid {
                self.violation(format!(
                    "a data packet at PID {pid}, the device expects {}",
                    self.control_pid
                ));
            }
            let (answer, moved) = if inward {
                if !transfer.data_done {
                    self.staged = self.world.control_in(device, transfer.length);
                }
                let bytes: Vec<u8> = self.staged.drain(..asked.min(self.staged.len())).collect();
                let moved = bytes.len();
                (Answer::In(bytes), moved)
            } else {
                let bytes = self.area.read_buffer(buffer, asked, &mut self.violations);
                self.taken.extend(bytes);
                (Answer::Out, asked)
            };
            if let Some(transfer) = &mut self.transfer {
                transfer.data_done = true;
            }
            if moved.div_ceil(packet).max(1) % 2 == 1 {
                self.control_pid = toggled(self.control_pid);
            }
            return answer;
        }
        if pid != PID_DATA1 {
            self.violation(format!("a status stage at PID {pid}"));
        }
        if !self.taken.is_empty() {
            let bytes = core::mem::take(&mut self.taken);
            self.world.control_out(device, bytes);
        }
        let moved = if inward { 0 } else { asked };
        let transfer = self.transfer.take();
        self.world
            .end_control(device, transfer, inward, moved, &mut self.violations);
        if inward {
            Answer::In(Vec::new())
        } else {
            Answer::Out
        }
    }

    /// Halt channel `n` on `answer`, its buffer, bytes left and toggle as
    /// the core leaves them.
    fn finish(&mut self, n: usize, answer: Answer) {
        let size = self.channels[n].size;
        let asked = self.asked(n);
        let packet = self.packet(n).max(1);
        let moved = match answer {
            Answer::In(bytes) => {
                let moved = bytes.len().min(asked);
                if moved > 0 {
                    let buffer = self.channels[n].dma;
                    self.area
                        .write_buffer(buffer, &bytes[..moved], &mut self.violations);
                }
                moved
            }
            Answer::Out => asked,
            Answer::Nak => return self.halt(n, INT_NAK),
            Answer::Stall => return self.halt(n, INT_STALL),
            Answer::Error => return self.halt(n, INT_TRANSACTION),
            Answer::Mismatch => return self.halt(n, INT_TOGGLE),
        };
        let mut pid = self.pid(n);
        if moved.div_ceil(packet).max(1) % 2 == 1 {
            pid = toggled(pid);
        }
        self.channels[n].size =
            (size & !(0x7_FFFF | (3 << 29))) | (pid << 29) | (asked - moved) as u32;
        self.halt(n, INT_COMPLETE);
    }

    /// Drop the answer a translator holds for channel `n`: a report in it is
    /// lost, and the device's toggle has moved on.
    fn drop_split(&mut self, n: usize) {
        if let Some(pending) = self.splits.remove(&n)
            && matches!(pending.answer, Answer::In(_))
        {
            let _ = self.out_of_step.insert((pending.device, pending.endpoint));
        }
    }

    /// A start-split: the translator takes the transaction, which the
    /// device answers, and holds the answer; one it held for the channel
    /// from a frame before is dropped.
    fn start_split(&mut self, n: usize, device: usize, periodic: bool) {
        self.drop_split(n);
        self.start_splits += 1;
        let size = self.channels[n].size;
        let (asked, packets) = (self.asked(n), (size >> 19) & 0x3FF);
        if packets != 1 || asked > self.packet(n) {
            self.violation(format!(
                "channel {n}: a split of {asked} bytes in {packets} packets"
            ));
        }
        let microframe = self.microframes % 8;
        if periodic && microframe > 4 {
            self.violation(format!(
                "channel {n}: an interrupt start-split in microframe {microframe}"
            ));
        }
        if periodic {
            self.interrupt_started = Some(self.microframes);
            self.check_starts();
        }
        let answer = self.answer(n, device, periodic);
        let endpoint = ((self.channels[n].character >> 11) & 0xF) as u8;
        let _ = self.splits.insert(
            n,
            Pending {
                at: self.microframes,
                device,
                endpoint,
                answer,
            },
        );
        self.halt(n, INT_ACK);
    }

    /// An isochronous and an interrupt start-split in one microframe.
    fn check_starts(&mut self) {
        if let (Some(iso), Some(interrupt)) = (self.iso_started, self.interrupt_started)
            && iso == interrupt
        {
            self.violation(format!(
                "an isochronous and an interrupt start-split both in microframe {iso}"
            ));
        }
    }

    /// An isochronous OUT start-split: the translator takes its part of
    /// the packet, which must follow the part before it in the next
    /// microframe, and sends the packet on once it has the last.
    fn iso_start_split(&mut self, n: usize) {
        if self.iso_silent {
            return;
        }
        let split = self.channels[n].split;
        if split & (1 << 31) == 0 || split & (1 << 16) != 0 || self.inward(n) {
            self.violation(format!(
                "channel {n}: an isochronous transfer in buffer DMA mode with HCSPLT {split:#x}"
            ));
            return self.halt(n, INT_TRANSACTION);
        }
        let Some(device) = self.split_device(n) else {
            return self.halt(n, INT_TRANSACTION);
        };
        self.start_splits += 1;
        let asked = self.asked(n);
        let size = self.channels[n].size;
        if asked > 188 || (size >> 19) & 0x3FF != 1 {
            self.violation(format!(
                "channel {n}: an isochronous start-split of {asked} bytes"
            ));
        }
        let microframe = self.microframes % 8;
        if microframe > 5 {
            self.violation(format!(
                "channel {n}: an isochronous start-split in microframe {microframe}"
            ));
        }
        let buffer = self.channels[n].dma;
        let bytes = self.area.read_buffer(buffer, asked, &mut self.violations);
        let now = self.microframes;
        self.iso_started = Some(now);
        self.check_starts();
        let first = matches!((split >> 14) & 3, 2 | 3);
        if first && self.parts.remove(&n).is_some() {
            self.garbled += 1;
        }
        let mut whole = if first {
            Vec::new()
        } else {
            match self.parts.remove(&n) {
                Some((at, held)) if at + 1 == now => held,
                Some(_) => {
                    self.garbled += 1;
                    return self.halt(n, INT_ACK);
                }
                None => {
                    self.violation(format!("channel {n}: a part with no first part before it"));
                    return self.halt(n, INT_ACK);
                }
            }
        };
        whole.extend(bytes);
        if matches!((split >> 14) & 3, 1 | 3) {
            let endpoint = ((self.channels[n].character >> 11) & 0xF) as u8;
            let packet = self.packet(n);
            if whole.len() > packet {
                self.violation(format!(
                    "channel {n}: an isochronous packet of {} bytes, past {packet}",
                    whole.len()
                ));
            }
            let traffic = self.iso.entry((device, endpoint)).or_default();
            traffic.moved(now / 8);
            traffic.received.push(whole);
        } else {
            let _ = self.parts.insert(n, (now, whole));
        }
        self.halt(n, INT_ACK);
    }

    /// A complete-split: NYET until the translator has the answer, which an
    /// interrupt one keeps only until its frame ends.
    fn complete_split(&mut self, n: usize, periodic: bool) {
        let Some(pending) = self.splits.get(&n) else {
            self.violation(format!("channel {n}: a complete-split with no start-split"));
            return self.halt(n, INT_TRANSACTION);
        };
        let at = pending.at;
        if periodic && self.microframes / 8 != at / 8 {
            self.violation(format!(
                "channel {n}: an interrupt complete-split past its start-split's frame"
            ));
            self.drop_split(n);
            return self.halt(n, INT_NYET);
        }
        let least = if periodic { 2 } else { 1 };
        if self.microframes < at + least + self.translator_delay {
            return self.halt(n, INT_NYET);
        }
        let asked = self.asked(n);
        if !self.inward(n) && asked != 0 {
            self.violation(format!(
                "channel {n}: an OUT complete-split carrying {asked} bytes"
            ));
        }
        let answer = self.splits.remove(&n).map_or(Answer::Error, |p| p.answer);
        self.finish(n, answer);
    }
}

/// The data toggle after `pid`.
const fn toggled(pid: u32) -> u32 {
    if pid == PID_DATA0 {
        PID_DATA1
    } else {
        PID_DATA0
    }
}

impl Walked for Dwc2 {
    fn area(&self) -> &Area {
        &self.area
    }
    fn area_mut(&mut self) -> (&mut Area, &mut Vec<String>) {
        (&mut self.area, &mut self.violations)
    }
    fn read_register(&self, offset: u32) -> u32 {
        self.read(offset)
    }
    fn write_register(&mut self, offset: u32, value: u32) {
        self.write(offset, value);
    }
    fn now(&self) -> u64 {
        self.world.now
    }
    fn advance(&mut self, nanos: u64) {
        Dwc2::advance(self, nanos);
    }
}
