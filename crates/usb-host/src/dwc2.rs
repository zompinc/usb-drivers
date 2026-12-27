//! Synopsys's `DesignWare` USB 2.0 OTG controller (DWC2) as a host: its
//! reset into host mode, its one root port, control transfers, interrupt IN
//! pipes, and isochronous endpoints (`isochronous`).
//!
//! It runs in one of two [`Mode`]s, chosen at [`Controller::start_in`] for
//! as long as it runs. In descriptor DMA mode ("scatter/gather"), the
//! default, the core walks lists of descriptors on its own; it cannot reach
//! a full- or low-speed device behind a high-speed hub. In buffer DMA mode
//! the driver starts every transaction itself (`buffered`), which reaches
//! such a device through the hub's transaction translator, at the cost of
//! the processor's time and of most isochronous endpoints: there only a
//! full-speed OUT endpoint through a translator, such as a sound card's
//! playback. An interrupt pipe or isochronous endpoint through a
//! translator needs [`Controller::service`] every microframe or two.
//!
//! # Channels and descriptors
//!
//! The controller has no schedule in memory for software to link into, as
//! EHCI has. It has host *channels*, up to sixteen, each set up for one
//! endpoint at a time through registers, and in descriptor DMA mode each
//! walks a list of descriptors in memory -- two words, a status and a
//! buffer address -- until one says it is the last. Control transfers use
//! channel 0, a stage at a time; each interrupt pipe keeps a channel of its
//! own. A periodic channel runs in the frames a 64-entry *frame list* marks
//! with its bit, and here every pipe's bit is in every entry: each pipe is
//! polled every frame, as on EHCI.
//!
//! An interrupt pipe's list is [`PIPE_DESCRIPTORS`] descriptors of one
//! packet each, the last ending the list. The controller fills them in
//! order, a report at a time, and halts the channel after the last; the
//! driver takes what each holds as it finishes, and starts the channel
//! again once it has halted. Between the halt and the start the device
//! holds its next report back, as it does while nobody asks.
//!
//! # What it does not do
//!
//! A split transaction -- a full- or low-speed device reached through a
//! high-speed hub's transaction translator -- is not possible in descriptor
//! DMA mode (Linux's `dwc2` driver says the same), so there [`Host::open`]
//! refuses such a device with [`Error::Unsupported`]. A full- or low-speed
//! device on the root port itself, and a high-speed device behind any
//! number of high-speed hubs, are driven in both modes. Buffer DMA mode has
//! no isochronous IN endpoint, nor one not reached through a translator,
//! and neither mode bulk transfers.
//!
//! The ESP32-P4's high-speed port fails a low-speed device's first
//! transaction, under ESP-IDF's driver as well
//! (espressif/esp-idf#19782); a full-speed one works.
//!
//! # The memory
//!
//! At least [`BASE_AREA_BYTES`], and [`AREA_BYTES`] for isochronous
//! endpoints of every size: the first [`DESCRIPTOR_BYTES`] the frame list
//! and the descriptor lists, which the controller writes back while it
//! runs, so they must not be cached; the rest buffers, which may be. The
//! driver
//! [flushes](Dma::flush) a buffer after it writes one and
//! [invalidates](Dma::invalidate) one before it reads what the controller
//! wrote, so a window that caches them is as good as one that does not.
//!
//! * page 0: the frame list, and channel 0's control descriptor;
//! * page 1: [`MAX_PIPES`] interrupt pipes' descriptor lists, 512 bytes
//!   apart, as a list's address must be;
//! * page 2: [`MAX_ISOS`] isochronous endpoints' lists, 2048 bytes each and
//!   as far apart;
//! * page 3: the SETUP packet and the control data stage;
//! * page 4: each pipe's buffers, a packet a descriptor;
//! * the pages past [`BASE_AREA_BYTES`]: a pool the isochronous endpoints
//!   take their buffers from, up to [`ISO_POOL_PAGES`] pages.

pub use crate::host::{
    CONTROL_BYTES, Data, Error, PIPE_BYTES, Packet, RootPort, RootReset, Target,
};
use crate::host::{Endpoint, Host, ISO_BYTES, Place, set_address};
use crate::iso::Buffers;
use crate::usb::{Setup, Speed};
use crate::{Clock, Dma, MILLISECOND, Parts, Registers, wait_for};

mod buffered;
mod isochronous;

pub use isochronous::{ISO_HELD, ISO_MAX_PAGES, ISO_POOL_PAGES, ISO_QUEUED, MAX_ISOS};

// ---------------------------------------------------------------------------
// Registers
// ---------------------------------------------------------------------------

const GAHBCFG: u32 = 0x008;
const GUSBCFG: u32 = 0x00C;
const GRSTCTL: u32 = 0x010;
const GINTSTS: u32 = 0x014;
const GINTMSK: u32 = 0x018;
const GRXFSIZ: u32 = 0x024;
const GNPTXFSIZ: u32 = 0x028;
const GSNPSID: u32 = 0x040;
const GHWCFG2: u32 = 0x048;
const GHWCFG3: u32 = 0x04C;
const GHWCFG4: u32 = 0x050;
const GDFIFOCFG: u32 = 0x05C;
const HPTXFSIZ: u32 = 0x100;
const HCFG: u32 = 0x400;
const HFIR: u32 = 0x404;
const HFNUM: u32 = 0x408;
const HAINTMSK: u32 = 0x418;
const HFLBADDR: u32 = 0x41C;
const HPRT0: u32 = 0x440;
const PCGCTL: u32 = 0xE00;

/// Channel `n`'s registers start here, 0x20 apart.
const CHANNELS: u32 = 0x500;
const HCCHAR: u32 = 0x00;
const HCSPLT: u32 = 0x04;
const HCINT: u32 = 0x08;
const HCINTMSK: u32 = 0x0C;
const HCTSIZ: u32 = 0x10;
const HCDMA: u32 = 0x14;

/// `GSNPSID`: who made the core in the top half -- `OT` for an OTG core,
/// `U1` or `U2` for Synopsys's full- and high-speed cores for small devices -- and its
/// release in the bottom half, as Linux reads it.
const ID_MASK: u32 = 0xFFFF_0000;
const IDS: [u32; 3] = [0x4F54_0000, 0x5531_0000, 0x5532_0000];
/// The release from which `GRSTCTL` says a soft reset is done with a bit of
/// its own, rather than by clearing the one that asked.
const RELEASE_4_20A: u32 = 0x420A;

/// `GHWCFG2`: what the core was built to be.
const MODE_MASK: u32 = 0x7;
/// Device-only modes: SRP-capable and not.
const DEVICE_ONLY: [u32; 2] = [3, 4];
const ARCHITECTURE_SHIFT: u32 = 3;
const INTERNAL_DMA: u32 = 2;
const CHANNELS_SHIFT: u32 = 14;
/// `GHWCFG3`: the data FIFO's depth in words.
const FIFO_DEPTH_SHIFT: u32 = 16;
/// `GHWCFG4`: descriptor DMA was built in.
const DESCRIPTOR_DMA_BUILT: u32 = 1 << 30;

const AHB_DMA: u32 = 1 << 5;
const AHB_INTERRUPTS: u32 = 1 << 0;

/// `GUSBCFG`: the full-speed PHY rather than the high-speed one.
const USB_PHY_SELECT: u32 = 1 << 6;
const USB_FORCE_HOST: u32 = 1 << 29;
const USB_FORCE_DEVICE: u32 = 1 << 30;

const RESET_CORE: u32 = 1 << 0;
const RESET_RX_FLUSH: u32 = 1 << 4;
const RESET_TX_FLUSH: u32 = 1 << 5;
/// `GRSTCTL`'s TX FIFO number for all of them.
const RESET_TX_ALL: u32 = 0x10 << 6;
const RESET_DONE: u32 = 1 << 29;
const RESET_AHB_IDLE: u32 = 1 << 31;

/// `GINTSTS`: the core is in host mode.
const INT_HOST_MODE: u32 = 1 << 0;
const INT_PORT: u32 = 1 << 24;
const INT_CHANNEL: u32 = 1 << 25;
/// `GINTSTS`'s write-one-to-clear bits.
const INT_ACKNOWLEDGE: u32 = 0xF030_FC0A;

/// `HFIR` for the full-speed PHY: 48 MHz clocks in a 1 ms frame, less one.
const FULL_SPEED_PHY_FRAME: u32 = 48_000 - 1;
/// `HCFG`: the full- and low-speed PHY clock is 48 MHz.
const HCFG_CLOCK_48: u32 = 1;
const HCFG_CLOCK_MASK: u32 = 3;
const HCFG_DESCRIPTOR_DMA: u32 = 1 << 23;
/// `HCFG`: a frame list of 64 entries.
const HCFG_LIST_64: u32 = 3 << 24;
const HCFG_PERIODIC: u32 = 1 << 26;

const PORT_CONNECTED: u32 = 1 << 0;
const PORT_CONNECT_CHANGE: u32 = 1 << 1;
/// `HPRT0`'s enable: writing one *disables* the port.
const PORT_ENABLED: u32 = 1 << 2;
const PORT_ENABLE_CHANGE: u32 = 1 << 3;
const PORT_OVER_CURRENT_CHANGE: u32 = 1 << 5;
const PORT_RESET: u32 = 1 << 8;
const PORT_POWER: u32 = 1 << 12;
const PORT_SPEED_SHIFT: u32 = 17;
/// `HPRT0`'s bits a write must leave zero unless it means them: the change
/// bits, which a one clears, and the enable, which a one turns off.
const PORT_WRITE_CLEARS: u32 =
    PORT_CONNECT_CHANGE | PORT_ENABLED | PORT_ENABLE_CHANGE | PORT_OVER_CURRENT_CHANGE;

const CHAR_PACKET_MASK: u32 = 0x7FF;
const CHAR_ENDPOINT_SHIFT: u32 = 11;
const CHAR_IN: u32 = 1 << 15;
const CHAR_LOW_SPEED: u32 = 1 << 17;
const CHAR_TYPE_SHIFT: u32 = 18;
const TYPE_CONTROL: u32 = 0;
const TYPE_ISOCHRONOUS: u32 = 1;
const TYPE_INTERRUPT: u32 = 3;
/// `HCCHAR`'s transactions a (micro)frame.
const CHAR_TRANSACTIONS_SHIFT: u32 = 20;
const CHAR_TRANSACTIONS_MASK: u32 = 3 << CHAR_TRANSACTIONS_SHIFT;
const CHAR_ONE_PER_FRAME: u32 = 1 << CHAR_TRANSACTIONS_SHIFT;
const CHAR_ADDRESS_SHIFT: u32 = 22;
const CHAR_DISABLE: u32 = 1 << 30;
const CHAR_ENABLE: u32 = 1 << 31;

const CH_HALTED: u32 = 1 << 1;
const CH_AHB_ERROR: u32 = 1 << 2;
const CH_STALL: u32 = 1 << 3;
const CH_TRANSACTION: u32 = 1 << 7;
const CH_BABBLE: u32 = 1 << 8;
const CH_ALL: u32 = 0x3FFF;

/// `HCTSIZ`'s PID: where a transfer's data toggle starts.
const PID_SHIFT: u32 = 29;
const PID_MASK: u32 = 3;
const PID_DATA0: u32 = 0;
const PID_DATA1: u32 = 2;
const PID_SETUP: u32 = 3;
/// `HCTSIZ`'s descriptors in the list, less one.
const NTD_SHIFT: u32 = 8;

/// `HFNUM` reads after the first, at most, waiting for two that agree.
const HFNUM_READS: usize = 4;
/// The bits of `HFNUM`'s (micro)frame number.
const COUNTER_BITS: u32 = 14;
const COUNTER_MASK: u32 = (1 << COUNTER_BITS) - 1;

// ---------------------------------------------------------------------------
// Descriptors
// ---------------------------------------------------------------------------

/// A descriptor's two words: its status, and its buffer's address.
const DESCRIPTOR: usize = 8;
const DESC_BUFFER: usize = 4;
const DESC_ACTIVE: u32 = 1 << 31;
/// The status a finished descriptor says: 0 done, 1 an error.
const DESC_STATUS_SHIFT: u32 = 28;
const DESC_STATUS_MASK: u32 = 3;
const DESC_LAST: u32 = 1 << 26;
const DESC_INTERRUPT: u32 = 1 << 25;
/// The descriptor holds a SETUP packet.
const DESC_SETUP: u32 = 1 << 24;
/// The bytes asked for, and once done the bytes not moved.
const DESC_BYTES_MASK: u32 = 0x1_FFFF;

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

const PAGE: usize = 4096;
/// The least memory the controller is given: enough for control
/// transfers and interrupt pipes, and for no isochronous endpoint.
pub const BASE_AREA_BYTES: usize = 5 * PAGE;
/// The memory for every isochronous endpoint at its largest: the base
/// and a pool of [`ISO_POOL_PAGES`]. Anything between the two is a
/// smaller pool.
pub const AREA_BYTES: usize = BASE_AREA_BYTES + ISO_POOL_PAGES * PAGE;
/// The part of it that must not be cached: the frame list and the
/// descriptor lists, whose status words the controller writes while the
/// program reads and writes their neighbours.
pub const DESCRIPTOR_BYTES: usize = 3 * PAGE;
/// The frame list's entries.
const FRAMES: usize = 64;
const FRAME_LIST: usize = 0;
/// A descriptor list's address must be a multiple of this.
const LIST_ALIGN: usize = 512;
const CONTROL_LIST: usize = LIST_ALIGN;
/// How many interrupt pipes there may be at once.
pub const MAX_PIPES: usize = 8;
/// Each pipe's descriptors: packets it holds between two starts.
pub const PIPE_DESCRIPTORS: usize = 4;
const FIRST_PIPE_LIST: usize = PAGE;
const FIRST_ISO_LIST: usize = 2 * PAGE;
const SETUP_BUFFER: usize = 3 * PAGE;
const CONTROL_BUFFER: usize = SETUP_BUFFER + 64;
const FIRST_PIPE_BUFFER: usize = 4 * PAGE;
/// The channel control transfers use; pipe `n` uses channel `n + 1`.
const CONTROL_CHANNEL: u32 = 0;

const _: () = assert!(
    FRAME_LIST + FRAMES * 4 <= CONTROL_LIST,
    "the frame list fits before the control list"
);
const _: () = assert!(
    FIRST_PIPE_LIST + MAX_PIPES * LIST_ALIGN <= DESCRIPTOR_BYTES,
    "the pipes' lists fit page 1"
);
const _: () = assert!(
    PIPE_DESCRIPTORS * DESCRIPTOR <= LIST_ALIGN,
    "a pipe's list fits its slot"
);
/// The largest control endpoint packet: 64 bytes at every speed but low.
const MAX_CONTROL_PACKET: usize = 64;
const _: () = assert!(
    CONTROL_BUFFER + CONTROL_BYTES.next_multiple_of(MAX_CONTROL_PACKET) <= FIRST_PIPE_BUFFER,
    "control buffers, rounded up to whole packets, fit page 3"
);
const _: () = assert!(
    FIRST_PIPE_BUFFER + MAX_PIPES * PIPE_DESCRIPTORS * PIPE_BYTES <= BASE_AREA_BYTES,
    "pipe buffers fit page 4"
);
const _: () = assert!(
    FIRST_ISO_LIST + MAX_ISOS * isochronous::LIST_BYTES <= SETUP_BUFFER
        && SETUP_BUFFER == DESCRIPTOR_BYTES,
    "the isochronous lists fit page 2, the last uncached"
);

const fn pipe_list(pipe: usize) -> usize {
    FIRST_PIPE_LIST + pipe * LIST_ALIGN
}

const fn pipe_buffer(pipe: usize, which: usize) -> usize {
    FIRST_PIPE_BUFFER + (pipe * PIPE_DESCRIPTORS + which) * PIPE_BYTES
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "MAX_PIPES channels and one more fit a u32"
)]
const fn pipe_channel(pipe: usize) -> u32 {
    pipe as u32 + 1
}

// ---------------------------------------------------------------------------
// Waits
// ---------------------------------------------------------------------------

/// How long the core's soft reset, a FIFO flush, or the AHB going idle may
/// take.
const RESET_PATIENCE: u64 = 100 * MILLISECOND;
/// How long the core takes to switch to host mode once forced: 25 ms by
/// the databook, as Linux waits.
const MODE_SWITCH: u64 = 25 * MILLISECOND;
/// How long a control stage may take before it is abandoned.
const TRANSFER_PATIENCE: u64 = 1000 * MILLISECOND;
/// How long a channel may take to halt once told to.
const HALT_PATIENCE: u64 = 10 * MILLISECOND;
/// How long the port takes to enable after its reset ends.
const ENABLE_PATIENCE: u64 = 20 * MILLISECOND;
/// How often a wait looks.
const POLL_STEP: u64 = MILLISECOND / 4;
/// How long the root port is held in reset: USB 2.0's `TDRSTR`.
const ROOT_RESET: u64 = 50 * MILLISECOND;
/// How long the port's power takes to settle.
const POWER_SETTLE: u64 = 20 * MILLISECOND;

// ---------------------------------------------------------------------------
// The FIFOs
// ---------------------------------------------------------------------------

/// The data FIFO split three ways, in words: what every channel receives
/// into, what non-periodic channels send from, and what periodic ones do.
/// With room, what Linux gives a high-bandwidth endpoint (its "method 2"):
/// two of the largest packets and a word a channel to receive into -- a
/// camera's three 1024-byte packets a microframe drain into it as they
/// come -- a bulk packet to send, and the rest for periodic sending:
/// on the ESP32-P4's 896 words, 236, an isochronous OUT packet of up to
/// 944 bytes. A smaller FIFO, a full-speed core's, is split a half, a
/// quarter and a quarter.
const fn fifo_split(depth: u32, channels: u32) -> (u32, u32, u32) {
    let receive = 2 * (1024 / 4 + 2) + channels;
    let non_periodic = 512 / 4;
    if depth >= receive + non_periodic + 512 / 4 {
        (receive, non_periodic, depth - receive - non_periodic)
    } else {
        (depth / 2, depth / 4, depth - depth / 2 - depth / 4)
    }
}

// ---------------------------------------------------------------------------
// The controller
// ---------------------------------------------------------------------------

/// How the core moves data, for as long as it runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Mode {
    /// The core walks lists of descriptors: little of the processor's time,
    /// and isochronous endpoints; no full- or low-speed device behind a
    /// high-speed hub.
    #[default]
    Descriptor,
    /// The driver starts each transaction: any device behind any hub, and
    /// of isochronous endpoints only a full-speed OUT one through a hub's
    /// transaction translator.
    Buffer,
}

/// One interrupt pipe's bookkeeping.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Pipe {
    /// The next descriptor to finish.
    next: usize,
    /// How many bytes each descriptor asks for: one packet.
    length: usize,
    /// Halts in a row on an error, reset by a good packet.
    halts: u32,
    /// The data toggle the channel starts with next.
    pid: u32,
    /// `HCCHAR` for it, without the enable.
    character: u32,
    /// `HCTSIZ`'s scheduling bits: the microframes it is polled in.
    schedule: u32,
    /// In buffer DMA mode, `HCSPLT` for it, zero if it needs no split.
    split: u32,
    /// In buffer DMA mode, what its channel is doing, and for a split the
    /// full frame it was last polled in.
    phase: buffered::Phase,
    polled: Option<u32>,
}

/// Halts in a row after which a pipe is left stopped, as EHCI's.
const MAX_HALTS: u32 = 4;

/// The controller, running, and its memory.
#[derive(Debug)]
pub struct Controller<R, D, C> {
    registers: R,
    memory: D,
    clock: C,
    mode: Mode,
    /// How many channels the core has.
    channels: u32,
    /// Channels that would not halt: each must halt before it starts again.
    stuck: u32,
    pipes: [Option<Pipe>; MAX_PIPES],
    isos: [Option<isochronous::Iso>; MAX_ISOS],
    /// The pool's pages not taken.
    pool: Buffers<{ isochronous::POOL_WORDS }>,
    /// The periodic FIFO's bytes: the largest isochronous OUT packet.
    periodic_bytes: usize,
}

impl<R: Registers, D: Dma, C: Clock> Controller<R, D, C> {
    /// [`Controller::start_in`] descriptor DMA mode.
    ///
    /// # Errors
    ///
    /// As [`Controller::start_in`].
    pub fn start(parts: Parts<R, D, C>) -> Result<Self, (Error, Parts<R, D, C>)> {
        Self::start_in(parts, Mode::Descriptor)
    }

    /// Reset the core into host mode, in `mode`, lay its memory out, and
    /// power its root port.
    ///
    /// # Errors
    ///
    /// The error and the parts: [`Error::Unsupported`] for a core that is
    /// not a DWC2, cannot be a host, or was built without the DMA `mode`
    /// asks for; [`Error::Memory`] for memory too small or out of the
    /// controller's reach; [`Error::Unresponsive`] for a core that would not
    /// reset or switch to host mode.
    pub fn start_in(parts: Parts<R, D, C>, mode: Mode) -> Result<Self, (Error, Parts<R, D, C>)> {
        let Parts {
            registers,
            memory,
            clock,
        } = parts;
        let channels = ((registers.read32(GHWCFG2) >> CHANNELS_SHIFT) & 0xF) + 1;
        let mut controller = Controller {
            registers,
            memory,
            clock,
            mode,
            channels,
            stuck: 0,
            pipes: [None; MAX_PIPES],
            isos: [None; MAX_ISOS],
            pool: Buffers::first(0),
            periodic_bytes: 0,
        };
        match controller.bring_up() {
            Ok(()) => Ok(controller),
            Err(error) => Err((error, controller.into_parts())),
        }
    }

    fn bring_up(&mut self) -> Result<(), Error> {
        self.check_core()?;
        self.check_memory()?;
        self.reset_core()?;
        let usb = self.read(GUSBCFG) & !USB_FORCE_DEVICE;
        self.write(GUSBCFG, usb | USB_FORCE_HOST);
        self.clock.sleep_nanos(MODE_SWITCH);
        if !self.wait_register(GINTSTS, INT_HOST_MODE, INT_HOST_MODE, RESET_PATIENCE) {
            return Err(Error::Unresponsive);
        }
        self.write(PCGCTL, 0);

        for offset in (0..BASE_AREA_BYTES).step_by(4) {
            self.memory.write32(offset, 0);
        }
        self.memory
            .flush(DESCRIPTOR_BYTES, BASE_AREA_BYTES - DESCRIPTOR_BYTES);
        self.memory.barrier();

        let clock = if usb & USB_PHY_SELECT == 0 {
            0
        } else {
            HCFG_CLOCK_48
        };
        // A soft reset need not clear what a run in the other mode set.
        let hcfg = self.read(HCFG)
            & !(HCFG_CLOCK_MASK | HCFG_DESCRIPTOR_DMA | HCFG_LIST_64 | HCFG_PERIODIC);
        let lists = match self.mode {
            Mode::Descriptor => HCFG_DESCRIPTOR_DMA | HCFG_LIST_64,
            Mode::Buffer => 0,
        };
        self.write(HCFG, hcfg | clock | lists);
        self.size_fifos()?;
        // The frame list, which only descriptor DMA mode walks.
        if self.mode == Mode::Descriptor {
            let frame_list = self.address(FRAME_LIST)?;
            self.write(HFLBADDR, frame_list);
            let hcfg = self.read(HCFG);
            self.write(HCFG, hcfg | HCFG_PERIODIC);
        }

        self.write(GINTSTS, INT_ACKNOWLEDGE);
        self.write(GINTMSK, INT_PORT | INT_CHANNEL);
        self.write(HAINTMSK, (1 << self.channels) - 1);
        self.write(GAHBCFG, AHB_DMA | AHB_INTERRUPTS);

        let port = self.read(HPRT0) & !PORT_WRITE_CLEARS;
        self.write(HPRT0, port | PORT_POWER);
        self.clock.sleep_nanos(POWER_SETTLE);
        Ok(())
    }

    /// Whether this is a DWC2 that can be a host in its mode.
    fn check_core(&self) -> Result<(), Error> {
        let id = self.read(GSNPSID);
        let config = self.read(GHWCFG2);
        let ours = IDS.contains(&(id & ID_MASK));
        let host = !DEVICE_ONLY.contains(&(config & MODE_MASK));
        let dma = (config >> ARCHITECTURE_SHIFT) & 3 == INTERNAL_DMA;
        let descriptors =
            self.mode == Mode::Buffer || self.read(GHWCFG4) & DESCRIPTOR_DMA_BUILT != 0;
        if ours && host && dma && descriptors {
            Ok(())
        } else {
            Err(Error::Unsupported)
        }
    }

    /// Whether the memory is large enough and every page where the
    /// controller can reach it, page-aligned there: a list's address must
    /// be a multiple of 512, or 2048, and a list is aligned only as far as
    /// its page. The pages past the base are the isochronous pool.
    fn check_memory(&mut self) -> Result<(), Error> {
        let pages =
            (self.memory.len().min(AREA_BYTES) / PAGE).saturating_sub(BASE_AREA_BYTES / PAGE);
        let used = BASE_AREA_BYTES + pages * PAGE;
        let aligned = |page: usize| {
            self.memory
                .device_address(page)
                .is_some_and(|address| (address as usize).is_multiple_of(PAGE))
        };
        if self.memory.len() < BASE_AREA_BYTES || !(0..used).step_by(PAGE).all(aligned) {
            return Err(Error::Memory);
        }
        self.pool = Buffers::first(pages);
        Ok(())
    }

    /// The core's soft reset, which also stops every channel.
    fn reset_core(&mut self) -> Result<(), Error> {
        if !self.wait_register(GRSTCTL, RESET_AHB_IDLE, RESET_AHB_IDLE, RESET_PATIENCE) {
            return Err(Error::Unresponsive);
        }
        let release = self.read(GSNPSID) & 0xFFFF;
        let reset = self.read(GRSTCTL);
        self.write(GRSTCTL, reset | RESET_CORE);
        let done = if release < RELEASE_4_20A {
            self.wait_register(GRSTCTL, RESET_CORE, 0, RESET_PATIENCE)
        } else {
            let done = self.wait_register(GRSTCTL, RESET_DONE, RESET_DONE, RESET_PATIENCE);
            let reset = self.read(GRSTCTL) & !RESET_CORE;
            self.write(GRSTCTL, reset | RESET_DONE);
            done
        };
        if done && self.wait_register(GRSTCTL, RESET_AHB_IDLE, RESET_AHB_IDLE, RESET_PATIENCE) {
            Ok(())
        } else {
            Err(Error::Unresponsive)
        }
    }

    /// Split the data FIFO ([`fifo_split`]) and flush it.
    fn size_fifos(&mut self) -> Result<(), Error> {
        let depth = self.read(GHWCFG3) >> FIFO_DEPTH_SHIFT;
        let (receive, non_periodic, periodic) = fifo_split(depth, self.channels);
        self.periodic_bytes = periodic as usize * 4;
        self.write(GRXFSIZ, receive);
        self.write(GNPTXFSIZ, (non_periodic << 16) | receive);
        self.write(HPTXFSIZ, (periodic << 16) | (receive + non_periodic));
        // What follows the FIFOs holds each channel's state in this mode.
        let fifo = self.read(GDFIFOCFG) & 0xFFFF;
        self.write(GDFIFOCFG, (depth << 16) | fifo);
        self.write(GRSTCTL, RESET_TX_ALL | RESET_TX_FLUSH);
        let sent = self.wait_register(GRSTCTL, RESET_TX_FLUSH, 0, RESET_PATIENCE);
        self.write(GRSTCTL, RESET_RX_FLUSH);
        let received = self.wait_register(GRSTCTL, RESET_RX_FLUSH, 0, RESET_PATIENCE);
        if sent && received {
            Ok(())
        } else {
            Err(Error::Unresponsive)
        }
    }

    /// Stop every channel, power the port off, and take the parts back.
    ///
    /// # Errors
    ///
    /// The parts, when a channel would not halt: the controller may still
    /// write the memory, which must then be kept.
    pub fn shutdown(mut self) -> Result<Parts<R, D, C>, Parts<R, D, C>> {
        let mut halted = self.halt_channel(CONTROL_CHANNEL);
        for pipe in 0..MAX_PIPES {
            if self.pipes.get(pipe).copied().flatten().is_some() {
                halted &= self.close(pipe);
            }
        }
        for iso in 0..MAX_ISOS {
            if self.isos.get(iso).copied().flatten().is_some() {
                halted &= self.close_iso_channel(iso);
            }
        }
        let hcfg = self.read(HCFG);
        self.write(HCFG, hcfg & !HCFG_PERIODIC);
        let port = self.read(HPRT0) & !PORT_WRITE_CLEARS;
        self.write(HPRT0, port & !PORT_POWER);
        let parts = self.into_parts();
        if halted { Ok(parts) } else { Err(parts) }
    }

    fn into_parts(self) -> Parts<R, D, C> {
        Parts {
            registers: self.registers,
            memory: self.memory,
            clock: self.clock,
        }
    }

    /// The clock the controller waits on.
    pub fn clock(&mut self) -> &mut C {
        &mut self.clock
    }

    // -----------------------------------------------------------------------
    // The root port
    // -----------------------------------------------------------------------

    /// The root port.
    #[must_use]
    pub fn root_port(&self) -> RootPort {
        let value = self.read(HPRT0);
        RootPort {
            connected: value & PORT_CONNECTED != 0,
            changed: value & PORT_CONNECT_CHANGE != 0,
            enabled: value & PORT_ENABLED != 0,
        }
    }

    /// Clear the root port's change bits, and nothing else.
    pub fn clear_root_changes(&mut self) {
        let value = self.read(HPRT0);
        let changes = value & (PORT_CONNECT_CHANGE | PORT_ENABLE_CHANGE | PORT_OVER_CURRENT_CHANGE);
        self.write(HPRT0, (value & !PORT_WRITE_CLEARS) | changes);
    }

    /// Reset the root port and say what is there: a device of any speed,
    /// since the core has no companion to hand one to.
    pub fn reset_root_port(&mut self) -> RootReset {
        let value = self.read(HPRT0) & !PORT_WRITE_CLEARS;
        if value & PORT_CONNECTED == 0 {
            return RootReset::Gone;
        }
        self.write(HPRT0, value | PORT_RESET);
        self.clock.sleep_nanos(ROOT_RESET);
        let value = self.read(HPRT0) & !PORT_WRITE_CLEARS;
        self.write(HPRT0, value & !PORT_RESET);
        let _ = self.wait_register(HPRT0, PORT_ENABLED, PORT_ENABLED, ENABLE_PATIENCE);
        let value = self.read(HPRT0);
        if value & PORT_CONNECTED == 0 {
            return RootReset::Gone;
        }
        if value & PORT_ENABLED == 0 {
            return RootReset::Failed;
        }
        let speed = match (value >> PORT_SPEED_SHIFT) & 3 {
            0 => Speed::High,
            1 => Speed::Full,
            _ => Speed::Low,
        };
        // The core loads the frame interval for the speed it found. Only
        // the full-speed PHY's, at the 48 MHz chosen in `HCFG`, is written:
        // a UTMI PHY's clock changes with the speed (on the ESP32-P4, 30 MHz
        // at high speed and 60 at full and low), and the core knows it.
        if self.read(GUSBCFG) & USB_PHY_SELECT != 0 {
            self.write(HFIR, FULL_SPEED_PHY_FRAME);
        }
        RootReset::Ready(speed)
    }

    // -----------------------------------------------------------------------
    // Control transfers
    // -----------------------------------------------------------------------

    /// Run one control transfer to completion: how many bytes the data stage
    /// moved.
    ///
    /// # Errors
    ///
    /// What the transfer ended in, or [`Error::TooLong`] for a data stage
    /// past [`CONTROL_BYTES`].
    pub fn control(
        &mut self,
        target: &Target,
        setup: &Setup,
        data: Data<'_>,
    ) -> Result<usize, Error> {
        let length = data.checked(setup, CONTROL_BYTES)?;
        // An IN stage asks for whole packets: a larger one would let the
        // controller write past the control buffer, and one not a power of
        // two would leave a split's packets off the words its DMA needs.
        let packet = usize::from(target.max_packet).max(8);
        if packet > MAX_CONTROL_PACKET || !packet.is_power_of_two() {
            return Err(Error::Unsupported);
        }
        self.refuse_split(target)?;
        self.unstick(CONTROL_CHANNEL)?;
        self.memory.write_bytes(SETUP_BUFFER, &setup.bytes());
        self.memory.flush(SETUP_BUFFER, 8);
        let _ = self.stage(target, Stage::Setup)?;
        let inward = setup.is_in();
        let mut moved = 0;
        if length > 0 {
            if let Data::Out(bytes) = &data {
                self.memory.write_bytes(CONTROL_BUFFER, bytes);
                self.memory.flush(CONTROL_BUFFER, length);
            }
            moved = self.stage(target, Stage::Data { inward, length })?;
        }
        // The status stage goes the other way from the data, and IN when
        // there was none.
        let _ = self.stage(
            target,
            Stage::Status {
                inward: !(inward && length > 0),
            },
        )?;
        if let Data::In(buffer) = data {
            self.memory.invalidate(CONTROL_BUFFER, moved);
            self.memory
                .read_bytes(CONTROL_BUFFER, crate::head_mut(buffer, moved));
        }
        Ok(moved)
    }

    /// Run one stage of a control transfer on channel 0: the bytes it
    /// moved.
    fn stage(&mut self, target: &Target, stage: Stage) -> Result<usize, Error> {
        match self.mode {
            Mode::Descriptor => self.listed_stage(target, stage),
            Mode::Buffer => self.buffered_stage(target, stage),
        }
    }

    /// [`Controller::stage`] in descriptor DMA mode, a descriptor of its
    /// own.
    fn listed_stage(&mut self, target: &Target, stage: Stage) -> Result<usize, Error> {
        let packet = usize::from(target.max_packet).max(8);
        let Plan {
            inward,
            length,
            pid,
            buffer,
        } = stage.plan();
        let flags = if matches!(stage, Stage::Setup) {
            DESC_SETUP
        } else {
            0
        };
        let asked = asked(inward, length, packet);
        let asked_bits = u32::try_from(asked).map_err(|_| Error::TooLong)?;
        let address = self.address(buffer)?;
        self.memory.write32(CONTROL_LIST + DESC_BUFFER, address);
        self.memory.write32(
            CONTROL_LIST,
            DESC_ACTIVE | DESC_LAST | DESC_INTERRUPT | flags | asked_bits,
        );
        self.memory.barrier();
        let character = channel_character(target, 0, packet, inward, TYPE_CONTROL);
        self.start_channel(
            CONTROL_CHANNEL,
            character,
            0,
            pid << PID_SHIFT,
            CONTROL_LIST,
        )?;
        let interrupts = self.await_halt(CONTROL_CHANNEL)?;
        let status = self.memory.read32(CONTROL_LIST);
        // The buffer, after the status that says what it holds.
        self.memory.barrier();
        if let Some(error) = channel_error(interrupts, status) {
            return Err(error);
        }
        if !inward {
            return Ok(length);
        }
        let left = (status & DESC_BYTES_MASK) as usize;
        Ok(asked.saturating_sub(left).min(length))
    }

    /// Set channel `channel` up for an endpoint, its split if it has one,
    /// and start it on the list (in buffer DMA mode the buffer) at `at`.
    fn start_channel(
        &mut self,
        channel: u32,
        character: u32,
        split: u32,
        size: u32,
        at: usize,
    ) -> Result<(), Error> {
        let address = self.address(at)?;
        self.write_channel(channel, HCINT, CH_ALL);
        self.write_channel(channel, HCINTMSK, CH_HALTED | CH_AHB_ERROR);
        self.write_channel(channel, HCSPLT, split);
        self.write_channel(channel, HCCHAR, character);
        self.write_channel(channel, HCTSIZ, size);
        self.write_channel(channel, HCDMA, address);
        self.write_channel(channel, HCCHAR, character | CHAR_ENABLE);
        Ok(())
    }

    /// [`Error::Unsupported`] for a full- or low-speed device behind a
    /// high-speed hub that cannot be reached: in descriptor DMA mode, which
    /// cannot split, or through a hub or port `HCSPLT` cannot name.
    const fn refuse_split(&self, target: &Target) -> Result<(), Error> {
        refuse_split(self.mode, target.speed, target.translator)
    }

    /// Wait for channel `channel` to halt: its interrupts, acknowledged.
    /// What it wrote -- a descriptor, a buffer -- may be read after.
    ///
    /// # Errors
    ///
    /// [`Error::Timeout`] if it has not halted in [`TRANSFER_PATIENCE`]: it
    /// is then told to.
    fn await_halt(&mut self, channel: u32) -> Result<u32, Error> {
        let finished = {
            let registers = &self.registers;
            let at = channel_register(channel, HCINT);
            wait_for(&mut self.clock, TRANSFER_PATIENCE, POLL_STEP, || {
                registers.read32(at) & CH_HALTED != 0
            })
        };
        if !finished {
            let _ = self.halt_channel(channel);
            return Err(Error::Timeout);
        }
        let interrupts = self.read_channel(channel, HCINT);
        self.write_channel(channel, HCINT, CH_ALL);
        // What it wrote, after the halt that says it is done.
        self.memory.barrier();
        Ok(interrupts)
    }

    /// Halt channel `channel` if an earlier halt did not take, before its
    /// list or buffers are touched: [`Error::Timeout`] if it still runs.
    fn unstick(&mut self, channel: u32) -> Result<(), Error> {
        if self.stuck & (1 << channel) != 0 && !self.halt_channel(channel) {
            return Err(Error::Timeout);
        }
        Ok(())
    }

    /// Halt channel `channel` if it runs: whether it did. One that does
    /// not stays stuck, and starts again only once it halts.
    fn halt_channel(&mut self, channel: u32) -> bool {
        let character = self.read_channel(channel, HCCHAR);
        if character & CHAR_ENABLE == 0 {
            self.stuck &= !(1 << channel);
            return true;
        }
        self.write_channel(channel, HCCHAR, character | CHAR_ENABLE | CHAR_DISABLE);
        let halted = {
            let registers = &self.registers;
            let at = channel_register(channel, HCINT);
            wait_for(&mut self.clock, HALT_PATIENCE, POLL_STEP, || {
                registers.read32(at) & CH_HALTED != 0
            })
        };
        self.write_channel(channel, HCINT, CH_ALL);
        if halted {
            self.stuck &= !(1 << channel);
        } else {
            self.stuck |= 1 << channel;
        }
        halted
    }

    // -----------------------------------------------------------------------
    // Interrupt pipes
    // -----------------------------------------------------------------------

    /// Open an interrupt IN pipe to `endpoint` of `target`, polled every
    /// frame: its index.
    ///
    /// # Errors
    ///
    /// [`Error::NoPipe`] when all [`MAX_PIPES`] are open, or the core has
    /// no channel for another; [`Error::TooLong`] for a packet past
    /// [`PIPE_BYTES`].
    pub fn open_pipe(&mut self, target: &Target, endpoint: &Endpoint) -> Result<usize, Error> {
        let length = usize::from(endpoint.packet());
        if length == 0 || length > PIPE_BYTES {
            return Err(Error::TooLong);
        }
        self.refuse_split(target)?;
        let pipe = self
            .pipes
            .iter()
            .position(Option::is_none)
            .filter(|&pipe| pipe_channel(pipe) < self.channels)
            .ok_or(Error::NoPipe)?;
        let character = channel_character(target, endpoint.number, length, true, TYPE_INTERRUPT);
        // A high-speed pipe in a microframe of its own, as EHCI's; a full-
        // or low-speed one is polled once a frame whatever this says.
        let schedule = if target.speed == Speed::High {
            1 << (pipe % 8)
        } else {
            0xFF
        };
        let mut state = Pipe {
            next: 0,
            length,
            halts: 0,
            pid: PID_DATA0,
            character,
            schedule,
            split: buffered::split_bits(target),
            phase: buffered::Phase::Idle,
            polled: None,
        };
        if self.mode == Mode::Buffer {
            // What a start needs, now, rather than at each service after.
            self.unstick(pipe_channel(pipe))?;
            let _ = self.address(pipe_buffer(pipe, 0))?;
            self.arm_pipe(pipe, &mut state);
        } else {
            // Its channel runs before the frames ask for it, so one that
            // will not start is never scheduled.
            self.start_pipe(pipe, &state)?;
            self.mark_frames(pipe_channel(pipe), true, 1);
        }
        if let Some(slot) = self.pipes.get_mut(pipe) {
            *slot = Some(state);
        }
        Ok(pipe)
    }

    /// Put channel `channel`'s bit in every frame list entry, or take it out.
    /// Put channel `channel`'s bit in every `every`th frame list entry, or
    /// take it out.
    fn mark_frames(&mut self, channel: u32, on: bool, every: usize) {
        for frame in (0..FRAMES).step_by(every.max(1)) {
            let at = FRAME_LIST + frame * 4;
            let entry = self.memory.read32(at);
            let entry = if on {
                entry | (1 << channel)
            } else {
                entry & !(1 << channel)
            };
            self.memory.write32(at, entry);
        }
        self.memory.barrier();
    }

    /// Arm every descriptor of a pipe and start its channel on them.
    fn start_pipe(&mut self, pipe: usize, state: &Pipe) -> Result<(), Error> {
        self.unstick(pipe_channel(pipe))?;
        let list = pipe_list(pipe);
        let bytes = u32::try_from(state.length).map_err(|_| Error::TooLong)?;
        for which in 0..PIPE_DESCRIPTORS {
            let at = list + which * DESCRIPTOR;
            let buffer = self.address(pipe_buffer(pipe, which))?;
            let last = if which + 1 == PIPE_DESCRIPTORS {
                DESC_LAST
            } else {
                0
            };
            self.memory.write32(at + DESC_BUFFER, buffer);
            self.memory
                .write32(at, DESC_ACTIVE | DESC_INTERRUPT | last | bytes);
        }
        self.memory.barrier();
        #[expect(
            clippy::cast_possible_truncation,
            reason = "PIPE_DESCRIPTORS fits HCTSIZ's eight bits"
        )]
        let size = (state.pid << PID_SHIFT)
            | (((PIPE_DESCRIPTORS - 1) as u32) << NTD_SHIFT)
            | state.schedule;
        self.start_channel(pipe_channel(pipe), state.character, 0, size, list)
    }

    /// Take pipe `pipe` out of the frames and halt its channel, so the
    /// controller can no longer be writing its buffers.
    pub fn close_pipe(&mut self, pipe: usize) {
        if self.pipes.get(pipe).copied().flatten().is_some() {
            let _ = self.close(pipe);
        }
    }

    fn close(&mut self, pipe: usize) -> bool {
        if self.mode == Mode::Descriptor {
            self.mark_frames(pipe_channel(pipe), false, 1);
        }
        let halted = self.halt_channel(pipe_channel(pipe));
        if let Some(slot) = self.pipes.get_mut(pipe) {
            *slot = None;
        }
        halted
    }

    /// Acknowledge the controller's interrupt and collect every packet its
    /// pipes finished, in order, handing each to `receive`.
    ///
    /// # Errors
    ///
    /// None yet: the core has no error of its own that stops it; a channel
    /// that could not reach memory halts that pipe alone.
    pub fn service(&mut self, mut receive: impl FnMut(Packet)) -> Result<(), Error> {
        let status = self.read(GINTSTS);
        self.write(GINTSTS, status & INT_ACKNOWLEDGE);
        for pipe in 0..MAX_PIPES {
            let Some(state) = self.pipes.get(pipe).copied().flatten() else {
                continue;
            };
            let mut state = state;
            if self.mode == Mode::Buffer {
                self.step_pipe(pipe, &mut state, &mut receive);
            } else {
                let channel = pipe_channel(pipe);
                let interrupts = self.read_channel(channel, HCINT);
                // The descriptors, after the halt that may say the last is
                // done.
                self.memory.barrier();
                while let Some(packet) = self.take(pipe, &mut state) {
                    receive(packet);
                }
                if interrupts & CH_HALTED != 0 {
                    self.write_channel(channel, HCINT, CH_ALL);
                    self.restart(pipe, &mut state, interrupts);
                }
            }
            if let Some(slot) = self.pipes.get_mut(pipe) {
                *slot = Some(state);
            }
        }
        for iso in 0..MAX_ISOS {
            self.reap_iso(iso);
        }
        Ok(())
    }

    /// The pipe's next finished descriptor, read.
    fn take(&mut self, pipe: usize, state: &mut Pipe) -> Option<Packet> {
        if state.next >= PIPE_DESCRIPTORS {
            return None;
        }
        let status = self
            .memory
            .read32(pipe_list(pipe) + state.next * DESCRIPTOR);
        if status & DESC_ACTIVE != 0 || (status >> DESC_STATUS_SHIFT) & DESC_STATUS_MASK != 0 {
            return None;
        }
        // The buffer, after the status that says it is filled.
        self.memory.barrier();
        let left = (status & DESC_BYTES_MASK) as usize;
        let packet = self.read_packet(pipe, state.next, state.length.saturating_sub(left));
        state.next += 1;
        state.halts = 0;
        Some(packet)
    }

    /// The `len` bytes the controller wrote to buffer `which` of pipe
    /// `pipe`, as a packet.
    fn read_packet(&mut self, pipe: usize, which: usize, len: usize) -> Packet {
        let len = len.min(PIPE_BYTES);
        let mut packet = Packet {
            pipe,
            bytes: [0; PIPE_BYTES],
            len,
        };
        let buffer = pipe_buffer(pipe, which);
        self.memory.invalidate(buffer, len);
        self.memory
            .read_bytes(buffer, crate::head_mut(&mut packet.bytes, len));
        packet
    }

    /// Start a pipe whose channel halted: at the toggle it left off at
    /// after its list ran out, at DATA0 after an error, up to
    /// [`MAX_HALTS`] errors in a row.
    fn restart(&mut self, pipe: usize, state: &mut Pipe, interrupts: u32) {
        // The descriptor it stopped at, if the list had not run out.
        let status = if state.next < PIPE_DESCRIPTORS {
            self.memory
                .read32(pipe_list(pipe) + state.next * DESCRIPTOR)
        } else {
            0
        };
        if channel_error(interrupts, status).is_some() {
            state.halts += 1;
            state.pid = PID_DATA0;
        } else {
            let size = self.read_channel(pipe_channel(pipe), HCTSIZ);
            state.pid = (size >> PID_SHIFT) & PID_MASK;
        }
        state.next = 0;
        if state.halts <= MAX_HALTS {
            let _ = self.start_pipe(pipe, state);
        }
    }

    /// Whether pipe `pipe` has halted for good.
    #[must_use]
    pub fn pipe_stopped(&self, pipe: usize) -> bool {
        self.pipes
            .get(pipe)
            .copied()
            .flatten()
            .is_some_and(|state| state.halts > MAX_HALTS)
    }

    // -----------------------------------------------------------------------
    // Plumbing
    // -----------------------------------------------------------------------

    /// The (micro)frame the controller is in: `HFNUM` read until two reads
    /// agree, as on the ESP32-P4 one now and then comes out two microframes
    /// ahead, and a packet would be taken for missed while its descriptor
    /// is still due.
    pub(super) fn frame_now(&self) -> u32 {
        let mut last = self.read(HFNUM) & COUNTER_MASK;
        for _ in 0..HFNUM_READS {
            let now = self.read(HFNUM) & COUNTER_MASK;
            if now == last {
                break;
            }
            last = now;
        }
        last
    }

    fn address(&self, offset: usize) -> Result<u32, Error> {
        self.memory.device_address(offset).ok_or(Error::Memory)
    }

    fn read(&self, register: u32) -> u32 {
        self.registers.read32(register)
    }

    fn write(&mut self, register: u32, value: u32) {
        self.registers.write32(register, value);
    }

    fn read_channel(&self, channel: u32, register: u32) -> u32 {
        self.registers.read32(channel_register(channel, register))
    }

    fn write_channel(&mut self, channel: u32, register: u32, value: u32) {
        self.registers
            .write32(channel_register(channel, register), value);
    }

    /// Wait until `register & mask == value`.
    fn wait_register(&mut self, register: u32, mask: u32, value: u32, limit: u64) -> bool {
        let registers = &self.registers;
        wait_for(&mut self.clock, limit, POLL_STEP, || {
            registers.read32(register) & mask == value
        })
    }
}

/// A control transfer's stage.
#[derive(Clone, Copy, Debug)]
enum Stage {
    Setup,
    Data { inward: bool, length: usize },
    Status { inward: bool },
}

/// What a stage moves: which way, how many bytes, from what toggle, and
/// in which buffer.
#[derive(Clone, Copy, Debug)]
struct Plan {
    inward: bool,
    length: usize,
    pid: u32,
    buffer: usize,
}

impl Stage {
    const fn plan(self) -> Plan {
        let (inward, length, pid, buffer) = match self {
            Stage::Setup => (false, 8, PID_SETUP, SETUP_BUFFER),
            Stage::Data { inward, length } => (inward, length, PID_DATA1, CONTROL_BUFFER),
            Stage::Status { inward } => (inward, 0, PID_DATA1, CONTROL_BUFFER),
        };
        Plan {
            inward,
            length,
            pid,
            buffer,
        }
    }
}

/// What a transfer of `length` bytes asks the core for: an IN one whole
/// packets of `packet` bytes, and one for none.
fn asked(inward: bool, length: usize, packet: usize) -> usize {
    if inward {
        length.div_ceil(packet).max(1) * packet
    } else {
        length
    }
}

const fn channel_register(channel: u32, register: u32) -> u32 {
    CHANNELS + channel * 0x20 + register
}

/// `HCCHAR` for endpoint `number` of `target`, without the enable.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a packet is at most 1024 bytes"
)]
fn channel_character(target: &Target, number: u8, packet: usize, inward: bool, kind: u32) -> u32 {
    let mut character = (packet as u32 & CHAR_PACKET_MASK)
        | (u32::from(number & 0xF) << CHAR_ENDPOINT_SHIFT)
        | (kind << CHAR_TYPE_SHIFT)
        | CHAR_ONE_PER_FRAME
        | (u32::from(target.address & 0x7F) << CHAR_ADDRESS_SHIFT);
    if inward {
        character |= CHAR_IN;
    }
    if target.speed == Speed::Low {
        character |= CHAR_LOW_SPEED;
    }
    character
}

/// The most a hub address or port number `HCSPLT` holds.
const SPLIT_FIELD_MAX: u8 = 0x7F;

/// [`Controller::refuse_split`], for a controller in `mode`.
const fn refuse_split(mode: Mode, speed: Speed, translator: Option<(u8, u8)>) -> Result<(), Error> {
    match (mode, split_of(speed, translator)) {
        (_, None) => Ok(()),
        (Mode::Buffer, Some((hub, port)))
            if hub != 0 && hub <= SPLIT_FIELD_MAX && port != 0 && port <= SPLIT_FIELD_MAX =>
        {
            Ok(())
        }
        _ => Err(Error::Unsupported),
    }
}

/// The hub and port a full- or low-speed device behind a high-speed hub
/// is reached through, by split transactions.
const fn split_of(speed: Speed, translator: Option<(u8, u8)>) -> Option<(u8, u8)> {
    if matches!(speed, Speed::High) {
        None
    } else {
        translator
    }
}

/// The error a halted channel's interrupts and its descriptor's status say,
/// if any.
const fn channel_error(interrupts: u32, status: u32) -> Option<Error> {
    if interrupts & CH_STALL != 0 {
        Some(Error::Stall)
    } else if interrupts & CH_BABBLE != 0 {
        Some(Error::Babble)
    } else if interrupts & CH_AHB_ERROR != 0 {
        Some(Error::Buffer)
    } else if interrupts & CH_TRANSACTION != 0
        || (status >> DESC_STATUS_SHIFT) & DESC_STATUS_MASK != 0
        || status & DESC_ACTIVE != 0
    {
        Some(Error::Transaction)
    } else {
        None
    }
}

impl<R: Registers, D: Dma, C: Clock> Host for Controller<R, D, C> {
    type Clock = C;
    type Parts = Parts<R, D, C>;

    fn clock(&mut self) -> &mut C {
        Controller::clock(self)
    }

    fn shutdown(self) -> Result<Parts<R, D, C>, Parts<R, D, C>> {
        Controller::shutdown(self)
    }

    fn ports(&self) -> u32 {
        1
    }

    fn root_port(&self, _port: u32) -> RootPort {
        Controller::root_port(self)
    }

    fn clear_root_changes(&mut self, _port: u32) {
        Controller::clear_root_changes(self);
    }

    fn reset_root_port(&mut self, _port: u32) -> RootReset {
        Controller::reset_root_port(self)
    }

    fn root_port_raw(&self, _port: u32) -> u32 {
        self.read(HPRT0)
    }

    /// Nothing to do but refuse a split it cannot make: a device in the
    /// default state answers at address zero, and a channel is set up for
    /// each transfer.
    fn open(&mut self, place: &Place) -> Result<Target, Error> {
        refuse_split(self.mode, place.speed, place.translator)?;
        Ok(place.default_target())
    }

    /// `SET_ADDRESS`, and the rest the device is owed after it.
    fn assign(&mut self, target: &mut Target, address: u8, max_packet: u16) -> Result<(), Error> {
        set_address(self, target, address, max_packet)
    }

    fn control(&mut self, target: &Target, setup: &Setup, data: Data<'_>) -> Result<usize, Error> {
        Controller::control(self, target, setup, data)
    }

    /// Every pipe is polled every frame, whatever interval it asks for.
    fn open_pipe(&mut self, target: &Target, endpoint: &Endpoint) -> Result<usize, Error> {
        Controller::open_pipe(self, target, endpoint)
    }

    fn close_pipe(&mut self, pipe: usize) {
        Controller::close_pipe(self, pipe);
    }

    fn pipe_stopped(&self, pipe: usize) -> bool {
        Controller::pipe_stopped(self, pipe)
    }

    fn service(&mut self, receive: impl FnMut(Packet)) -> Result<(), Error> {
        Controller::service(self, receive)
    }

    fn open_iso(
        &mut self,
        target: &Target,
        endpoint: &Endpoint,
        inward: bool,
    ) -> Result<usize, Error> {
        Controller::open_iso(self, target, endpoint, inward)
    }

    fn iso_bytes(&self) -> usize {
        ISO_BYTES
    }

    fn iso_transactions(&self) -> u16 {
        3
    }

    fn iso_write(&mut self, iso: usize, packet: &[u8]) -> bool {
        Controller::iso_write(self, iso, packet)
    }

    fn iso_room(&self, iso: usize) -> usize {
        Controller::iso_room(self, iso)
    }

    fn iso_queued(&self, iso: usize) -> usize {
        Controller::iso_queued(self, iso)
    }

    fn iso_read(&mut self, iso: usize, bytes: &mut [u8]) -> Option<usize> {
        Controller::iso_read(self, iso, bytes)
    }

    fn iso_missed(&self, iso: usize) -> u32 {
        Controller::iso_missed(self, iso)
    }

    fn close_iso(&mut self, iso: usize) {
        Controller::close_iso(self, iso);
    }
}
