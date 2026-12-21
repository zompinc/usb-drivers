//! An OHCI controller, as the Open Host Controller Interface specification
//! 1.0a describes it: the full- and low-speed host beside an EHCI, as the
//! Allwinner H618 has one for each of its host ports. Control transfers,
//! interrupt IN pipes and isochronous endpoints, polled: the driver enables
//! no interrupt and reads what the controller wrote back.
//!
//! # The memory
//!
//! [`AREA_BYTES`], a page at a time, that the program and the controller
//! see alike:
//!
//! * page 0: the HCCA (its 32 interrupt-table entries every one pointing at
//!   one skipped *anchor* endpoint descriptor, after which the interrupt
//!   pipes are linked, then a second anchor, after which the isochronous
//!   endpoints are: OHCI wants the isochronous ones last in each frame),
//!   the endpoint descriptors (EDs), the general transfer descriptors (TDs)
//!   and the isochronous ones (ITDs);
//! * page 1: the SETUP packet, the control data buffer and each pipe's
//!   buffers;
//! * from page 2: each isochronous endpoint's buffers.
//!
//! No descriptor or buffer crosses a page, so a page-at-a-time pin is all
//! the controller needs.
//!
//! # Queues
//!
//! An ED holds a queue of TDs from its head pointer to its tail pointer,
//! and the controller runs those before the tail: the tail is always an
//! unused TD. Software adds a TD by writing it in the tail's place, linked
//! to a fresh unused one, and moving the tail pointer there; the
//! controller moves the head pointer past each TD it retires. So each queue
//! here is a ring of TDs, and the head pointer alone says how many have
//! been retired: nothing reads the done queue, which the controller also
//! builds.
//!
//! # Control transfers
//!
//! One ED on the control list, empty between transfers (its head is its
//! tail, the same unused TD every time). A transfer writes its two or three
//! TDs before that TD, then points the head at the first, which is what
//! starts it, and waits for the head to come back to the tail, or for the
//! ED to halt. As on EHCI, a transfer blocks until it is over.
//!
//! # Interrupt pipes
//!
//! Each pipe is an ED with two TDs queued, polled every frame, whatever
//! interval the endpoint asks for. [`Host::service`] reads each TD the
//! controller retired and queues it again.

mod isochronous;

pub use crate::host::{
    CONTROL_BYTES, Data, Error, PIPE_BYTES, Packet, RootPort, RootReset, Target,
};
use crate::host::{Endpoint, Host, Place};
use crate::usb::{Setup, Speed};
use crate::{Clock, Dma, MILLISECOND, Parts, Registers, wait_for};
pub use isochronous::{ISO_BYTES, ISO_HELD, ISO_QUEUED, MAX_ISOS};
use isochronous::{ISO_RING, Iso};

// ---------------------------------------------------------------------------
// Registers
// ---------------------------------------------------------------------------

const HC_REVISION: u32 = 0x00;
const HC_CONTROL: u32 = 0x04;
const HC_COMMAND_STATUS: u32 = 0x08;
const HC_INTERRUPT_STATUS: u32 = 0x0C;
const HC_INTERRUPT_DISABLE: u32 = 0x14;
const HC_HCCA: u32 = 0x18;
const HC_CONTROL_HEAD_ED: u32 = 0x20;
const HC_CONTROL_CURRENT_ED: u32 = 0x24;
const HC_BULK_HEAD_ED: u32 = 0x28;
const HC_FM_INTERVAL: u32 = 0x34;
const HC_FM_NUMBER: u32 = 0x3C;
const HC_PERIODIC_START: u32 = 0x40;
const HC_LS_THRESHOLD: u32 = 0x44;
const HC_RH_DESCRIPTOR_A: u32 = 0x48;
const HC_RH_STATUS: u32 = 0x50;
const HC_RH_PORT_STATUS: u32 = 0x54;

/// `HcRevision`: the specification's version the controller implements.
const REVISION_MASK: u32 = 0xFF;
const REVISION_1_0: u32 = 0x10;

/// `HcControl`: four control EDs served for each bulk one.
const CONTROL_BULK_RATIO: u32 = 3;
const PERIODIC_LIST: u32 = 1 << 2;
const ISOCHRONOUS: u32 = 1 << 3;
const CONTROL_LIST: u32 = 1 << 4;
const STATE_MASK: u32 = 3 << 6;
const STATE_RESET: u32 = 0 << 6;
const STATE_OPERATIONAL: u32 = 2 << 6;
/// Firmware's System Management Mode owns the controller.
const INTERRUPT_ROUTING: u32 = 1 << 8;

/// `HcCommandStatus`.
const HOST_RESET: u32 = 1 << 0;
const CONTROL_FILLED: u32 = 1 << 1;
const OWNERSHIP_CHANGE: u32 = 1 << 3;

/// `HcInterruptStatus`: an error the controller cannot go on from.
const UNRECOVERABLE: u32 = 1 << 4;
/// Every interrupt, `MasterInterruptEnable` included.
const ALL_INTERRUPTS: u32 = 0xC000_007F;

/// `HcFmInterval`: a frame of 12 000 bit times, and the largest packet
/// that fits what is left of one after the overhead: OHCI 7.3.1's
/// `(FrameInterval - 210) * 6 / 7`.
const FRAME_INTERVAL: u32 = 11_999;
const LARGEST_DATA_PACKET: u32 = (FRAME_INTERVAL - 210) * 6 / 7;
const FRAME_INTERVAL_TOGGLE: u32 = 1 << 31;
/// `HcPeriodicStart`: the periodic lists start at 90 % of a frame.
const PERIODIC_START: u32 = FRAME_INTERVAL * 9 / 10;
/// `HcLSThreshold`: the specification's value.
const LS_THRESHOLD: u32 = 0x628;

/// `HcRhDescriptorA`.
const PORTS_MASK: u32 = 0xFF;
const NO_POWER_SWITCHING: u32 = 1 << 9;
const POWER_ON_TO_GOOD_SHIFT: u32 = 24;
/// `HcRhStatus`, written: switch every port's power on.
const SET_GLOBAL_POWER: u32 = 1 << 16;

/// `HcRhPortStatus`, read.
const PORT_CONNECTED: u32 = 1 << 0;
const PORT_ENABLED: u32 = 1 << 1;
const PORT_LOW_SPEED: u32 = 1 << 9;
const PORT_CONNECT_CHANGE: u32 = 1 << 16;
const PORT_RESET_CHANGE: u32 = 1 << 20;
/// Every change bit, which a write of one clears.
const PORT_CHANGES: u32 = 0x1F << 16;
/// `HcRhPortStatus`, written: each bit a command.
const SET_PORT_RESET: u32 = 1 << 4;
const SET_PORT_POWER: u32 = 1 << 8;

// ---------------------------------------------------------------------------
// Descriptors
// ---------------------------------------------------------------------------

// An ED's words, by byte offset.
const ED_CONTROL: usize = 0;
const ED_TAIL: usize = 4;
const ED_HEAD: usize = 8;
const ED_NEXT: usize = 12;

/// `ED_CONTROL`: the direction comes from each TD.
const ED_DIRECTION_TD: u32 = 0 << 11;
const ED_DIRECTION_OUT: u32 = 1 << 11;
const ED_DIRECTION_IN: u32 = 2 << 11;
const ED_LOW_SPEED: u32 = 1 << 13;
const ED_SKIP: u32 = 1 << 14;
const ED_ISOCHRONOUS: u32 = 1 << 15;
const ED_PACKET_SHIFT: u32 = 16;
/// `ED_HEAD`: the queue halted on an error.
const ED_HALTED: u32 = 1 << 0;
/// `ED_HEAD`: the data toggle the next TD that takes it from the ED uses.
const ED_TOGGLE_CARRY: u32 = 1 << 1;
/// The pointer bits of `ED_HEAD` and `ED_TAIL`.
const ED_POINTER: u32 = !0xF;

// A TD's words.
const TD_CONTROL: usize = 0;
const TD_BUFFER: usize = 4;
const TD_NEXT: usize = 8;
const TD_END: usize = 12;

/// `TD_CONTROL`: a short IN packet ends the TD without an error.
const TD_ROUNDING: u32 = 1 << 18;
const TD_SETUP: u32 = 0 << 19;
const TD_OUT: u32 = 1 << 19;
const TD_IN: u32 = 2 << 19;
/// Delay Interrupt 7: the TD asks for no interrupt.
const TD_NO_INTERRUPT: u32 = 7 << 21;
/// The data toggle from the TD rather than the ED, DATA0 or DATA1.
const TD_DATA0: u32 = 2 << 24;
const TD_DATA1: u32 = 3 << 24;
const CC_SHIFT: u32 = 28;
/// What the controller has not written a condition code over.
const CC_NOT_ACCESSED: u32 = 0xF;

// Condition codes (OHCI 4.3.3).
const CC_NO_ERROR: u32 = 0;
const CC_STALL: u32 = 4;
const CC_DATA_OVERRUN: u32 = 8;
const CC_DATA_UNDERRUN: u32 = 9;
const CC_BUFFER_OVERRUN: u32 = 0xC;
const CC_BUFFER_UNDERRUN: u32 = 0xD;

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

/// A page.
const PAGE: usize = 4096;
/// The HCCA, 256 bytes aligned to 256.
const HCCA: usize = 0;
/// The HCCA's interrupt table.
const INTERRUPT_TABLE: usize = HCCA;
const INTERRUPT_ENTRIES: usize = 32;
/// EDs are 16 bytes, aligned to 16.
const ED_SLOT: usize = 16;
const CONTROL_ED: usize = 256;
const INTERRUPT_ANCHOR: usize = CONTROL_ED + ED_SLOT;
const ISO_ANCHOR: usize = INTERRUPT_ANCHOR + ED_SLOT;
/// How many interrupt pipes there may be at once.
pub const MAX_PIPES: usize = 8;
const FIRST_PIPE_ED: usize = ISO_ANCHOR + ED_SLOT;
const FIRST_ISO_ED: usize = FIRST_PIPE_ED + MAX_PIPES * ED_SLOT;
/// TDs are 16 bytes, aligned to 16.
const TD_SLOT: usize = 16;
/// The control transfer's SETUP, data and status TDs, and its tail.
const CONTROL_TDS: usize = 512;
const CONTROL_TAIL: usize = CONTROL_TDS + 3 * TD_SLOT;
/// A pipe's ring: two TDs queued and the tail.
const PIPE_RING: usize = 3;
const PIPE_QUEUED: usize = 2;
const FIRST_PIPE_TD: usize = CONTROL_TAIL + TD_SLOT;
/// ITDs are 32 bytes, aligned to 32.
const ITD_SLOT: usize = 32;
const FIRST_ITD: usize = 1024;
const SETUP_BUFFER: usize = PAGE;
const CONTROL_BUFFER: usize = SETUP_BUFFER + 64;
const FIRST_PIPE_BUFFER: usize = CONTROL_BUFFER + CONTROL_BYTES;
/// Where the isochronous endpoints' buffers start.
const FIRST_ISO_BUFFER: usize = 2 * PAGE;
/// The memory the controller is given.
pub const AREA_BYTES: usize = FIRST_ISO_BUFFER + MAX_ISOS * isochronous::BUFFER_BYTES;

const _: () = assert!(
    FIRST_ISO_ED + MAX_ISOS * ED_SLOT <= CONTROL_TDS,
    "EDs fit before the TDs"
);
const _: () = assert!(
    FIRST_PIPE_TD + MAX_PIPES * PIPE_RING * TD_SLOT <= FIRST_ITD,
    "TDs fit before the ITDs"
);
const _: () = assert!(
    FIRST_ITD + MAX_ISOS * ISO_RING * ITD_SLOT <= PAGE,
    "ITDs fit page 0"
);
const _: () = assert!(
    FIRST_PIPE_BUFFER + MAX_PIPES * PIPE_RING * PIPE_BYTES <= 2 * PAGE,
    "control and pipe buffers fit page 1"
);

const fn pipe_ed(pipe: usize) -> usize {
    FIRST_PIPE_ED + pipe * ED_SLOT
}

const fn pipe_td(pipe: usize, index: usize) -> usize {
    FIRST_PIPE_TD + (pipe * PIPE_RING + index) * TD_SLOT
}

const fn pipe_buffer(pipe: usize, index: usize) -> usize {
    FIRST_PIPE_BUFFER + (pipe * PIPE_RING + index) * PIPE_BYTES
}

const fn iso_ed(iso: usize) -> usize {
    FIRST_ISO_ED + iso * ED_SLOT
}

// ---------------------------------------------------------------------------
// Waits
// ---------------------------------------------------------------------------

/// How long `HostControllerReset` may take: 10 microseconds by the
/// specification.
const RESET_PATIENCE: u64 = 20 * MILLISECOND;
/// Register reads that cover `HostControllerReset`'s 10 microseconds many
/// times over before the wait for it sleeps.
const RESET_SPINS: u32 = 10_000;
/// How long firmware may take to let go of the controller.
const OWNERSHIP_PATIENCE: u64 = 500 * MILLISECOND;
/// How long the bus is held in reset before the controller is set up, as
/// Linux holds it.
const BUS_RESET: u64 = 50 * MILLISECOND;
/// How long the frame counter may take to move once the controller runs.
const START_PATIENCE: u64 = 20 * MILLISECOND;
/// How long a control transfer may take before it is abandoned.
const TRANSFER_PATIENCE: u64 = 1000 * MILLISECOND;
/// How often a wait looks.
const POLL_STEP: u64 = MILLISECOND / 4;
/// How long a root port is held in reset: USB 2.0's `TDRSTR`, made of the
/// controller's 10 ms resets, as Linux does.
const ROOT_RESET: u64 = 50 * MILLISECOND;
/// How long one of the controller's port resets may take.
const PORT_RESET_PATIENCE: u64 = 20 * MILLISECOND;
/// The rest a device is owed after its port's reset: USB 2.0's `TRSTRCY`.
const RESET_RECOVERY: u64 = 10 * MILLISECOND;
/// The least time a port's power is given to settle.
const POWER_SETTLE: u64 = 20 * MILLISECOND;
/// How long after an ED is taken out of a list the controller may still be
/// reading it: the frame it is in, and one more.
const UNLINK_WAIT: u64 = 2 * MILLISECOND;
/// The rest after `SET_ADDRESS`: two milliseconds by the specification,
/// ten as Linux gives.
const ADDRESS_RECOVERY: u64 = 10 * MILLISECOND;

// ---------------------------------------------------------------------------
// The controller
// ---------------------------------------------------------------------------

/// One interrupt pipe's bookkeeping.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Pipe {
    /// The ring index of the oldest TD queued.
    oldest: usize,
    /// How many TDs are queued.
    queued: usize,
    /// How many bytes each TD asks for.
    length: usize,
    /// Halts in a row, reset by a good completion.
    halts: u32,
}

/// Halts in a row after which a pipe is left stopped: the device is most
/// likely gone, and the next hub poll will say so.
const MAX_HALTS: u32 = 4;

/// The controller, running, and its memory.
#[derive(Debug)]
pub struct Controller<R, D, C> {
    registers: R,
    memory: D,
    clock: C,
    ports: u32,
    pipes: [Option<Pipe>; MAX_PIPES],
    isos: [Option<Iso>; MAX_ISOS],
}

impl<R: Registers, D: Dma, C: Clock> Controller<R, D, C> {
    /// Take the controller from firmware if it has it, reset it, lay its
    /// memory out, and start it with the control and periodic lists on and
    /// every root port powered.
    ///
    /// # Errors
    ///
    /// The error and the parts. The memory is the controller's to write for
    /// as long as it may be running: [`Error::Unresponsive`] means it may
    /// be, and the memory must then be kept.
    pub fn start(parts: Parts<R, D, C>) -> Result<Self, (Error, Parts<R, D, C>)> {
        let Parts {
            registers,
            memory,
            clock,
        } = parts;
        let ports = registers.read32(HC_RH_DESCRIPTOR_A) & PORTS_MASK;
        let mut controller = Controller {
            registers,
            memory,
            clock,
            ports,
            pipes: [None; MAX_PIPES],
            isos: [None; MAX_ISOS],
        };
        match controller.bring_up() {
            Ok(()) => Ok(controller),
            Err(error) => Err((error, controller.into_parts())),
        }
    }

    fn bring_up(&mut self) -> Result<(), Error> {
        // Every page where the controller can reach it, and page-aligned
        // there: the HCCA must be aligned to 256, and a descriptor is
        // aligned only as far as its page is.
        let aligned = |page: usize| {
            self.memory
                .device_address(page)
                .is_some_and(|address| (address as usize).is_multiple_of(PAGE))
        };
        if self.memory.len() < AREA_BYTES || !(0..AREA_BYTES).step_by(PAGE).all(aligned) {
            return Err(Error::Memory);
        }
        if self.read(HC_REVISION) & REVISION_MASK != REVISION_1_0 {
            return Err(Error::Unsupported);
        }
        self.write(HC_INTERRUPT_DISABLE, ALL_INTERRUPTS);
        self.take_from_firmware()?;
        // The bus in reset, as the controller's own reset leaves it
        // suspended, which a device would have to be woken from; and the
        // controller off its lists, which firmware may have left it walking.
        self.write(HC_CONTROL, STATE_RESET);
        // Laid out before the controller's reset: zeroing the area through
        // an uncached mapping takes longer than the 2 ms it allows after.
        self.lay_out()?;
        self.clock.sleep_nanos(BUS_RESET);
        self.write(HC_COMMAND_STATUS, HOST_RESET);
        if !self.reset_done() {
            return Err(Error::Unresponsive);
        }
        // From here the controller must be made operational within 2 ms,
        // or it suspends itself: nothing below waits.
        let hcca = self.address(HCCA)?;
        let control = self.address(CONTROL_ED)?;
        self.write(HC_HCCA, hcca);
        self.write(HC_CONTROL_HEAD_ED, control);
        self.write(HC_CONTROL_CURRENT_ED, 0);
        self.write(HC_BULK_HEAD_ED, 0);
        let toggle = !self.read(HC_FM_INTERVAL) & FRAME_INTERVAL_TOGGLE;
        self.write(
            HC_FM_INTERVAL,
            toggle | (LARGEST_DATA_PACKET << 16) | FRAME_INTERVAL,
        );
        self.write(HC_PERIODIC_START, PERIODIC_START);
        self.write(HC_LS_THRESHOLD, LS_THRESHOLD);
        self.write(HC_INTERRUPT_STATUS, ALL_INTERRUPTS);
        self.write(
            HC_CONTROL,
            CONTROL_BULK_RATIO | PERIODIC_LIST | ISOCHRONOUS | CONTROL_LIST | STATE_OPERATIONAL,
        );
        if self.read(HC_CONTROL) & STATE_MASK != STATE_OPERATIONAL || !self.frames_run() {
            return Err(Error::Unresponsive);
        }
        self.power_ports();
        Ok(())
    }

    /// Whether `HostControllerReset` cleared. It takes 10 microseconds, and
    /// the 2 ms after it are the controller's: it is read back to back
    /// first, as Linux does, so a clock that sleeps in whole ticks does not
    /// spend them, and only then waited for.
    fn reset_done(&mut self) -> bool {
        for _ in 0..RESET_SPINS {
            if self.read(HC_COMMAND_STATUS) & HOST_RESET == 0 {
                return true;
            }
        }
        self.wait_register(HC_COMMAND_STATUS, HOST_RESET, 0, RESET_PATIENCE)
    }

    /// Ask firmware's System Management Mode to let go of the controller,
    /// if it has it, as OHCI 5.1.1.3.3 says.
    fn take_from_firmware(&mut self) -> Result<(), Error> {
        if self.read(HC_CONTROL) & INTERRUPT_ROUTING == 0 {
            return Ok(());
        }
        self.write(HC_COMMAND_STATUS, OWNERSHIP_CHANGE);
        if self.wait_register(HC_CONTROL, INTERRUPT_ROUTING, 0, OWNERSHIP_PATIENCE) {
            Ok(())
        } else {
            Err(Error::Unresponsive)
        }
    }

    /// Zero the memory and write the HCCA, the anchors and the control ED.
    fn lay_out(&mut self) -> Result<(), Error> {
        for offset in (0..AREA_BYTES).step_by(4) {
            self.memory.write32(offset, 0);
        }
        let interrupt_anchor = self.address(INTERRUPT_ANCHOR)?;
        let iso_anchor = self.address(ISO_ANCHOR)?;
        let tail = self.address(CONTROL_TAIL)?;
        self.memory.write32(INTERRUPT_ANCHOR + ED_CONTROL, ED_SKIP);
        self.memory.write32(INTERRUPT_ANCHOR + ED_NEXT, iso_anchor);
        self.memory
            .write32(ISO_ANCHOR + ED_CONTROL, ED_SKIP | ED_ISOCHRONOUS);
        self.memory.write32(ISO_ANCHOR + ED_NEXT, 0);
        for entry in 0..INTERRUPT_ENTRIES {
            self.memory
                .write32(INTERRUPT_TABLE + entry * 4, interrupt_anchor);
        }
        self.memory.write32(CONTROL_ED + ED_TAIL, tail);
        self.memory.write32(CONTROL_ED + ED_HEAD, tail);
        self.memory.write32(CONTROL_ED + ED_NEXT, 0);
        self.memory.barrier();
        Ok(())
    }

    /// Whether the frame counter moves.
    fn frames_run(&mut self) -> bool {
        let first = self.frame();
        let registers = &self.registers;
        wait_for(&mut self.clock, START_PATIENCE, POLL_STEP, || {
            frame_number(registers) != first
        })
    }

    /// Switch the ports' power on, if the controller switches it, and give
    /// it the time the root hub asks for.
    fn power_ports(&mut self) {
        let descriptor = self.read(HC_RH_DESCRIPTOR_A);
        if descriptor & NO_POWER_SWITCHING != 0 {
            return;
        }
        self.write(HC_RH_STATUS, SET_GLOBAL_POWER);
        for port in 0..self.ports {
            self.write(port_register(port), SET_PORT_POWER);
        }
        let good = u64::from(descriptor >> POWER_ON_TO_GOOD_SHIFT) * 2 * MILLISECOND;
        self.clock.sleep_nanos(good.max(POWER_SETTLE));
    }

    /// Stop the controller and take its parts back.
    ///
    /// # Errors
    ///
    /// The parts, when the controller would not reset: it may still write
    /// the memory, which must then be kept.
    pub fn shutdown(mut self) -> Result<Parts<R, D, C>, Parts<R, D, C>> {
        self.write(HC_CONTROL, STATE_RESET);
        self.write(HC_COMMAND_STATUS, HOST_RESET);
        let reset = self.wait_register(HC_COMMAND_STATUS, HOST_RESET, 0, RESET_PATIENCE);
        let parts = self.into_parts();
        if reset { Ok(parts) } else { Err(parts) }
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

    /// How many root ports there are.
    #[must_use]
    pub const fn ports(&self) -> u32 {
        self.ports
    }

    /// The frame the controller is in, as its 16-bit counter says.
    fn frame(&self) -> u16 {
        frame_number(&self.registers)
    }

    // -----------------------------------------------------------------------
    // Root ports
    // -----------------------------------------------------------------------

    /// Root port `port`, counting from zero.
    #[must_use]
    pub fn root_port(&self, port: u32) -> RootPort {
        let value = if port < self.ports {
            self.read(port_register(port))
        } else {
            0
        };
        RootPort {
            connected: value & PORT_CONNECTED != 0,
            changed: value & PORT_CONNECT_CHANGE != 0,
            enabled: value & PORT_ENABLED != 0,
        }
    }

    /// Clear a root port's change bits.
    pub fn clear_root_changes(&mut self, port: u32) {
        if port >= self.ports {
            return;
        }
        self.write(port_register(port), PORT_CHANGES);
    }

    /// Reset root port `port` and say what is there: a full- or low-speed
    /// device, which is all an OHCI port has.
    pub fn reset_root_port(&mut self, port: u32) -> RootReset {
        let register = port_register(port);
        if port >= self.ports || self.read(register) & PORT_CONNECTED == 0 {
            return RootReset::Gone;
        }
        // The controller times each reset itself, 10 ms; Linux repeats it
        // to make up USB 2.0's 50.
        let until = self.clock.now_nanos().saturating_add(ROOT_RESET);
        loop {
            self.write(register, SET_PORT_RESET);
            if !self.wait_register(
                register,
                PORT_RESET_CHANGE,
                PORT_RESET_CHANGE,
                PORT_RESET_PATIENCE,
            ) {
                return RootReset::Failed;
            }
            self.write(register, PORT_RESET_CHANGE);
            if self.clock.now_nanos() >= until || self.read(register) & PORT_CONNECTED == 0 {
                break;
            }
        }
        self.clock.sleep_nanos(RESET_RECOVERY);
        let value = self.read(register);
        if value & PORT_CONNECTED == 0 {
            RootReset::Gone
        } else if value & PORT_ENABLED == 0 {
            RootReset::Failed
        } else if value & PORT_LOW_SPEED != 0 {
            RootReset::Ready(Speed::Low)
        } else {
            RootReset::Ready(Speed::Full)
        }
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
        let length = data.len();
        if length > CONTROL_BYTES || length > usize::from(setup.length) {
            return Err(Error::TooLong);
        }
        if let Data::Out(bytes) = &data {
            for (at, &byte) in bytes.iter().enumerate() {
                self.memory.write8(CONTROL_BUFFER + at, byte);
            }
        }
        for (at, byte) in setup.bytes().into_iter().enumerate() {
            self.memory.write8(SETUP_BUFFER + at, byte);
        }
        self.build_control(target, length, setup.is_in())?;
        let ran = self.run_control();
        let moved = self.control_outcome(ran, length)?;
        if let Data::In(buffer) = data {
            for (at, slot) in buffer.iter_mut().enumerate().take(moved) {
                *slot = self.memory.read8(CONTROL_BUFFER + at);
            }
        }
        Ok(moved)
    }

    /// Write the control transfer's TDs before the tail -- SETUP, the data
    /// stage if there is one, and the status stage the other way -- and
    /// the control ED for `target`, its head still at the tail.
    fn build_control(&mut self, target: &Target, length: usize, inward: bool) -> Result<(), Error> {
        let setup_td = CONTROL_TDS;
        let data_td = CONTROL_TDS + TD_SLOT;
        let status_td = CONTROL_TDS + 2 * TD_SLOT;
        let setup_buffer = self.address(SETUP_BUFFER)?;
        let after_setup = if length > 0 { data_td } else { status_td };
        self.write_td(setup_td, TD_SETUP | TD_DATA0, setup_buffer, 8, after_setup)?;
        if length > 0 {
            let direction = if inward { TD_IN | TD_ROUNDING } else { TD_OUT };
            let buffer = self.address(CONTROL_BUFFER)?;
            self.write_td(data_td, direction | TD_DATA1, buffer, length, status_td)?;
        }
        // The status stage goes the other way from the data, and IN when
        // there was none.
        let status = if inward && length > 0 { TD_OUT } else { TD_IN };
        self.write_td(status_td, status | TD_DATA1, 0, 0, CONTROL_TAIL)?;
        self.memory.write32(
            CONTROL_ED + ED_CONTROL,
            ed_control(target, 0, target.max_packet) | ED_DIRECTION_TD,
        );
        self.memory.barrier();
        Ok(())
    }

    /// Point the control ED's head at the SETUP TD, which starts the
    /// transfer, and wait until the head is back at the tail or the ED
    /// halts. A transfer that does not end is taken off the controller.
    fn run_control(&mut self) -> Result<(), Error> {
        let first = self.address(CONTROL_TDS)?;
        let tail = self.address(CONTROL_TAIL)?;
        self.memory.write32(CONTROL_ED + ED_HEAD, first);
        self.memory.barrier();
        self.write(HC_COMMAND_STATUS, CONTROL_FILLED);
        let finished = {
            let memory = &self.memory;
            wait_for(&mut self.clock, TRANSFER_PATIENCE, POLL_STEP, || {
                let head = memory.read32(CONTROL_ED + ED_HEAD);
                head & ED_HALTED != 0 || head & ED_POINTER == tail
            })
        };
        if finished {
            return Ok(());
        }
        // Skipped, then left a frame or two to finish with it, the ED may
        // be rewritten.
        let control = self.memory.read32(CONTROL_ED + ED_CONTROL);
        self.memory
            .write32(CONTROL_ED + ED_CONTROL, control | ED_SKIP);
        self.memory.barrier();
        self.clock.sleep_nanos(UNLINK_WAIT);
        self.memory.write32(CONTROL_ED + ED_HEAD, tail);
        // The empty queue seen before the skip is lifted.
        self.memory.barrier();
        self.memory.write32(CONTROL_ED + ED_CONTROL, control);
        self.memory.barrier();
        Err(Error::Timeout)
    }

    /// What the control transfer's TDs say: the data stage's bytes moved,
    /// or the error the first that failed ended in. A halted ED is emptied
    /// for the next transfer.
    fn control_outcome(&mut self, ran: Result<(), Error>, length: usize) -> Result<usize, Error> {
        let head = self.memory.read32(CONTROL_ED + ED_HEAD);
        if head & ED_HALTED != 0 {
            let tail = self.address(CONTROL_TAIL)?;
            self.memory.write32(CONTROL_ED + ED_HEAD, tail);
            self.memory.barrier();
        }
        ran?;
        let stages = if length > 0 { 3 } else { 2 };
        let tds = [
            CONTROL_TDS,
            CONTROL_TDS + TD_SLOT,
            CONTROL_TDS + 2 * TD_SLOT,
        ];
        for (index, &td) in tds.iter().enumerate() {
            if index == 1 && stages == 2 {
                continue;
            }
            let code = condition(self.memory.read32(td + TD_CONTROL));
            if code == CC_NOT_ACCESSED || code & 0xE == 0xE {
                // Never run: a stage before it failed, which said so.
                return Err(Error::Transaction);
            }
            if let Some(error) = error_of(code) {
                return Err(error);
            }
        }
        if length == 0 {
            return Ok(0);
        }
        Ok(length.saturating_sub(self.left(CONTROL_TDS + TD_SLOT)))
    }

    /// The bytes a retired TD did not move: none once its current buffer
    /// pointer is zero, otherwise up to its buffer's end.
    fn left(&self, td: usize) -> usize {
        let current = self.memory.read32(td + TD_BUFFER);
        if current == 0 {
            return 0;
        }
        let end = self.memory.read32(td + TD_END);
        (end.wrapping_sub(current) as usize).saturating_add(1)
    }

    /// Write a general TD: `flags` (direction and toggle), `length` bytes at
    /// `buffer`, linked to `next`. Its condition code is Not Accessed, and
    /// it asks for no interrupt.
    fn write_td(
        &mut self,
        at: usize,
        flags: u32,
        buffer: u32,
        length: usize,
        next: usize,
    ) -> Result<(), Error> {
        let next = self.address(next)?;
        let bytes = u32::try_from(length).map_err(|_| Error::TooLong)?;
        let (current, end) = if bytes == 0 {
            (0, 0)
        } else {
            (buffer, buffer + bytes - 1)
        };
        self.memory.write32(
            at + TD_CONTROL,
            flags | TD_NO_INTERRUPT | (CC_NOT_ACCESSED << CC_SHIFT),
        );
        self.memory.write32(at + TD_BUFFER, current);
        self.memory.write32(at + TD_NEXT, next);
        self.memory.write32(at + TD_END, end);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Interrupt pipes
    // -----------------------------------------------------------------------

    /// Open an interrupt IN pipe to `endpoint` of `target`, reading packets
    /// of up to `max_packet` bytes, polled every frame: its index.
    ///
    /// # Errors
    ///
    /// [`Error::NoPipe`] when all [`MAX_PIPES`] are open, [`Error::TooLong`]
    /// for a packet past [`PIPE_BYTES`].
    pub fn open_pipe(
        &mut self,
        target: &Target,
        endpoint: u8,
        max_packet: u16,
    ) -> Result<usize, Error> {
        let length = usize::from(max_packet);
        if length == 0 || length > PIPE_BYTES {
            return Err(Error::TooLong);
        }
        let pipe = self
            .pipes
            .iter()
            .position(Option::is_none)
            .ok_or(Error::NoPipe)?;
        let ed = pipe_ed(pipe);
        let first = self.address(pipe_td(pipe, 0))?;
        self.memory.write32(
            ed + ED_CONTROL,
            ed_control(target, endpoint, max_packet) | ED_DIRECTION_IN,
        );
        self.memory.write32(ed + ED_TAIL, first);
        self.memory.write32(ed + ED_HEAD, first);
        let mut state = Pipe {
            oldest: 0,
            queued: 0,
            length,
            halts: 0,
        };
        for _ in 0..PIPE_QUEUED {
            self.queue_pipe_td(pipe, &mut state)?;
        }
        self.link(INTERRUPT_ANCHOR, ed)?;
        if let Some(slot) = self.pipes.get_mut(pipe) {
            *slot = Some(state);
        }
        Ok(pipe)
    }

    /// Queue a TD on pipe `pipe`: written in the tail's place, then the
    /// tail moved past it.
    fn queue_pipe_td(&mut self, pipe: usize, state: &mut Pipe) -> Result<(), Error> {
        let index = (state.oldest + state.queued) % PIPE_RING;
        let next = (index + 1) % PIPE_RING;
        let buffer = self.address(pipe_buffer(pipe, index))?;
        self.write_td(
            pipe_td(pipe, index),
            TD_IN | TD_ROUNDING,
            buffer,
            state.length,
            pipe_td(pipe, next),
        )?;
        self.memory.barrier();
        let tail = self.address(pipe_td(pipe, next))?;
        self.memory.write32(pipe_ed(pipe) + ED_TAIL, tail);
        self.memory.barrier();
        state.queued += 1;
        Ok(())
    }

    /// Take pipe `pipe` out of the periodic list, and wait until the
    /// controller can no longer be reading it.
    pub fn close_pipe(&mut self, pipe: usize) {
        if self.pipes.get(pipe).copied().flatten().is_none() {
            return;
        }
        self.unlink(INTERRUPT_ANCHOR, pipe_ed(pipe));
        if let Some(slot) = self.pipes.get_mut(pipe) {
            *slot = None;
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

    /// Clear the controller's status, and collect every packet its pipes
    /// finished, in order, handing each to `receive`, and every packet its
    /// isochronous endpoints did.
    ///
    /// # Errors
    ///
    /// [`Error::Unresponsive`] when the controller reported an
    /// unrecoverable error.
    pub fn service(&mut self, mut receive: impl FnMut(Packet)) -> Result<(), Error> {
        let status = self.read(HC_INTERRUPT_STATUS);
        self.write(HC_INTERRUPT_STATUS, status);
        if status & UNRECOVERABLE != 0 {
            return Err(Error::Unresponsive);
        }
        for pipe in 0..MAX_PIPES {
            for _ in 0..PIPE_QUEUED {
                match self.take(pipe) {
                    Some(packet) => receive(packet),
                    None => break,
                }
            }
        }
        for iso in 0..MAX_ISOS {
            self.reap(iso);
        }
        Ok(())
    }

    /// The oldest TD of `pipe` the controller retired, read and queued
    /// again; a pipe that halted is started again.
    fn take(&mut self, pipe: usize) -> Option<Packet> {
        let mut state = self.pipes.get(pipe).copied().flatten()?;
        let ed = pipe_ed(pipe);
        let head = self.memory.read32(ed + ED_HEAD);
        let oldest = pipe_td(pipe, state.oldest);
        let retired = state.queued > 0 && self.address(oldest).ok()? != head & ED_POINTER;
        let packet = if retired {
            let code = condition(self.memory.read32(oldest + TD_CONTROL));
            let len = state
                .length
                .saturating_sub(self.left(oldest))
                .min(PIPE_BYTES);
            let buffer = pipe_buffer(pipe, state.oldest);
            state.oldest = (state.oldest + 1) % PIPE_RING;
            state.queued -= 1;
            if code == CC_NO_ERROR {
                state.halts = 0;
                let mut packet = Packet {
                    pipe,
                    bytes: [0; PIPE_BYTES],
                    len,
                };
                for (at, slot) in packet.bytes.iter_mut().enumerate().take(len) {
                    *slot = self.memory.read8(buffer + at);
                }
                Some(packet)
            } else {
                state.halts += 1;
                None
            }
        } else {
            None
        };
        // Every TD the controller retired read, a halted pipe goes on from
        // where the controller stopped: past the TD that failed, whose own
        // link the done queue has since taken. The controller leaves a
        // halted ED alone, so its head may be written, the halt cleared and
        // the toggle carry kept.
        let caught_up = state.queued == 0
            || self.address(pipe_td(pipe, state.oldest)).ok()? == head & ED_POINTER;
        if head & ED_HALTED != 0 && state.halts <= MAX_HALTS && caught_up {
            self.memory
                .write32(ed + ED_HEAD, head & (ED_POINTER | ED_TOGGLE_CARRY));
            self.memory.barrier();
        }
        while state.queued < PIPE_QUEUED && state.halts <= MAX_HALTS {
            self.queue_pipe_td(pipe, &mut state).ok()?;
        }
        if let Some(slot) = self.pipes.get_mut(pipe) {
            *slot = Some(state);
        }
        packet
    }

    // -----------------------------------------------------------------------
    // Lists
    // -----------------------------------------------------------------------

    /// Link the ED at `ed` in after the anchor at `anchor`: it first points
    /// where the anchor did, and only then does the anchor point at it.
    fn link(&mut self, anchor: usize, ed: usize) -> Result<(), Error> {
        let address = self.address(ed)?;
        let after = self.memory.read32(anchor + ED_NEXT);
        self.memory.write32(ed + ED_NEXT, after);
        self.memory.barrier();
        self.memory.write32(anchor + ED_NEXT, address);
        self.memory.barrier();
        Ok(())
    }

    /// Take the ED at `ed` out of the list that starts at `anchor`, and
    /// wait until the controller can no longer be reading it.
    fn unlink(&mut self, anchor: usize, ed: usize) {
        let Ok(address) = self.address(ed) else {
            return;
        };
        let control = self.memory.read32(ed + ED_CONTROL);
        self.memory.write32(ed + ED_CONTROL, control | ED_SKIP);
        let following = self.memory.read32(ed + ED_NEXT);
        let mut previous = anchor;
        for _ in 0..=(MAX_PIPES + MAX_ISOS + 1) {
            let link = self.memory.read32(previous + ED_NEXT);
            if link == address {
                self.memory.write32(previous + ED_NEXT, following);
                break;
            }
            match self.ed_at(link) {
                Some(next) if link != 0 => previous = next,
                _ => break,
            }
        }
        self.memory.barrier();
        // A frame's walk may already have passed the predecessor and be
        // about to read this ED.
        self.clock.sleep_nanos(UNLINK_WAIT);
    }

    /// The offset of the ED whose address is `address`, among the anchors,
    /// the pipes' and the isochronous endpoints'.
    fn ed_at(&self, address: u32) -> Option<usize> {
        [INTERRUPT_ANCHOR, ISO_ANCHOR]
            .into_iter()
            .chain((0..MAX_PIPES).map(pipe_ed))
            .chain((0..MAX_ISOS).map(iso_ed))
            .find(|&offset| self.address(offset).ok() == Some(address))
    }

    // -----------------------------------------------------------------------
    // Plumbing
    // -----------------------------------------------------------------------

    fn address(&self, offset: usize) -> Result<u32, Error> {
        self.memory.device_address(offset).ok_or(Error::Memory)
    }

    fn read(&self, register: u32) -> u32 {
        self.registers.read32(register)
    }

    fn write(&mut self, register: u32, value: u32) {
        self.registers.write32(register, value);
    }

    /// Wait until `register & mask == value`.
    fn wait_register(&mut self, register: u32, mask: u32, value: u32, limit: u64) -> bool {
        let registers = &self.registers;
        wait_for(&mut self.clock, limit, POLL_STEP, || {
            registers.read32(register) & mask == value
        })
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
        Controller::ports(self)
    }

    fn root_port(&self, port: u32) -> RootPort {
        Controller::root_port(self, port)
    }

    fn clear_root_changes(&mut self, port: u32) {
        Controller::clear_root_changes(self, port);
    }

    fn reset_root_port(&mut self, port: u32) -> RootReset {
        Controller::reset_root_port(self, port)
    }

    /// Nothing to do: a device in the default state answers at address
    /// zero, and the control ED is written for each transfer.
    fn open(&mut self, place: &Place) -> Result<Target, Error> {
        Ok(Target {
            address: 0,
            speed: place.speed,
            max_packet: place.speed.default_max_packet(),
            translator: None,
            slot: 0,
            route: place.route,
            root_port: place.root_port,
        })
    }

    /// `SET_ADDRESS`, and the rest the device is owed after it.
    fn assign(&mut self, target: &mut Target, address: u8, max_packet: u16) -> Result<(), Error> {
        let _ = self.control(target, &Setup::set_address(address), Data::None)?;
        self.clock.sleep_nanos(ADDRESS_RECOVERY);
        target.address = address;
        target.max_packet = max_packet;
        Ok(())
    }

    fn control(&mut self, target: &Target, setup: &Setup, data: Data<'_>) -> Result<usize, Error> {
        Controller::control(self, target, setup, data)
    }

    /// Every pipe is polled every frame, whatever interval it asks for.
    fn open_pipe(&mut self, target: &Target, endpoint: &Endpoint) -> Result<usize, Error> {
        Controller::open_pipe(self, target, endpoint.number, endpoint.max_packet)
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

/// `HcRhPortStatus` of root port `port`.
const fn port_register(port: u32) -> u32 {
    HC_RH_PORT_STATUS + 4 * (port & PORTS_MASK)
}

fn frame_number<R: Registers>(registers: &R) -> u16 {
    (registers.read32(HC_FM_NUMBER) & 0xFFFF) as u16
}

/// An ED's first word for endpoint `number` of `target`, without the
/// direction.
fn ed_control(target: &Target, number: u8, max_packet: u16) -> u32 {
    let mut control = u32::from(target.address & 0x7F)
        | (u32::from(number & 0xF) << 7)
        | (u32::from(max_packet & 0x7FF) << ED_PACKET_SHIFT);
    if target.speed == Speed::Low {
        control |= ED_LOW_SPEED;
    }
    control
}

/// A TD's condition code.
const fn condition(word: u32) -> u32 {
    word >> CC_SHIFT
}

/// The error a condition code stands for: none for success.
const fn error_of(code: u32) -> Option<Error> {
    match code {
        CC_NO_ERROR => None,
        CC_STALL => Some(Error::Stall),
        CC_DATA_OVERRUN => Some(Error::Babble),
        CC_BUFFER_OVERRUN | CC_BUFFER_UNDERRUN => Some(Error::Buffer),
        // CRC, bit stuffing, toggle mismatch, no response, a bad PID, and
        // an IN shorter than asked of a TD that did not allow it.
        _ => Some(Error::Transaction),
    }
}

const _: () = assert!(CC_DATA_UNDERRUN == 9, "OHCI 4.3.3's code");
