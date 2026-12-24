//! What the bus asks of a host controller, whichever kind it is.
//!
//! `bus::Bus` (feature `bus`) enumerates devices, walks hubs and reads reports the
//! same way behind every controller; what differs is who schedules a
//! transfer and who gives a device its address. EHCI leaves both to
//! software: the bus sends `SET_ADDRESS` itself, and a transfer is a queue
//! head software links into a schedule. An xHCI controller does both itself:
//! it sends `SET_ADDRESS` when software issues an Address Device command, and
//! a transfer is a ring of requests it runs for an endpoint it was told
//! about. So the trait has a step for each place the two part ways, and each
//! controller does nothing in the steps the other needs:
//!
//! * [`Host::open`] and [`Host::assign`]: a device in the default state
//!   becomes one the bus can address. xHCI gives it a slot and an address in
//!   `open`, and `assign` only corrects the control endpoint's packet size;
//!   EHCI does nothing in `open`, and `assign` sends `SET_ADDRESS`.
//! * [`Host::set_hub`]: xHCI routes through a hub only once told it is one.
//! * [`Host::release`]: xHCI gives the slot back.
//!
//! The rest -- root ports, control transfers, interrupt IN pipes -- is what
//! `crate::ehci::Controller` always offered.

use crate::usb::{CONFIGURATION, Configuration, DEVICE, Setup, Speed, is_control_packet};
use crate::{Clock, MILLISECOND};

/// The largest control data stage every controller moves; xHCI moves a
/// page ([`Host::control_bytes`]).
pub const CONTROL_BYTES: usize = 1024;
/// The largest packet an interrupt pipe reads.
pub const PIPE_BYTES: usize = 64;
/// The most one request of a bulk IN stream reads: a high-speed bulk
/// endpoint's packet, or several full-speed ones.
pub const STREAM_BYTES: usize = 512;
/// The largest packet an isochronous endpoint moves on xHCI: a high-speed
/// endpoint's transaction, up to three of them a microframe
/// ([`ISO_INTERVAL_BYTES`]), as a camera's. EHCI's limit
/// (`ehci::ISO_BYTES`) and OHCI's (`ohci::ISO_BYTES`) are their own.
pub const ISO_BYTES: usize = 1024;
/// The most an isochronous IN packet holds on xHCI: a high-speed
/// endpoint's three transactions a microframe of [`ISO_BYTES`] each, which
/// [`Host::iso_read`] gives as one packet.
pub const ISO_INTERVAL_BYTES: usize = 3 * ISO_BYTES;

/// Why the controller would not come up, or a transfer failed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// The memory is too small, or a page of it has no address the
    /// controller can reach.
    Memory,
    /// The controller would not halt, reset or start, or stopped answering.
    Unresponsive,
    /// A schedule would not switch on or off.
    Schedule,
    /// The device stalled the request.
    Stall,
    /// A transaction failed three times: a device gone, or a bad cable.
    Transaction,
    /// The device sent more than the buffer held.
    Babble,
    /// The controller could not reach memory in time.
    Buffer,
    /// The transfer did not finish in time.
    Timeout,
    /// No pipe is free.
    NoPipe,
    /// The request was larger than the buffer.
    TooLong,
    /// The controller has no device slot left, or would not give one.
    NoSlot,
    /// The controller refused a command, with this completion code.
    Command(u8),
    /// The controller cannot do this at all.
    Unsupported,
}

/// Where a request goes: the device and how the controller reaches it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Target {
    /// The device's address.
    pub address: u8,
    /// Its speed.
    pub speed: Speed,
    /// The largest packet its control endpoint takes.
    pub max_packet: u16,
    /// For a full- or low-speed device behind a high-speed hub, that hub --
    /// by [`Target::handle`] -- and the port on it the device's path goes
    /// through.
    pub translator: Option<(u8, u8)>,
    /// The device slot an xHCI controller gave it; zero behind EHCI.
    pub slot: u8,
    /// The hub ports between the root port and the device, four bits each,
    /// the nearest the root lowest: USB 3's route string.
    pub route: u32,
    /// The root port its path starts at, counting from zero.
    pub root_port: u32,
}

impl Target {
    /// What the controller knows the device by: its slot behind xHCI, its
    /// address behind EHCI.
    #[must_use]
    pub const fn handle(&self) -> u8 {
        if self.slot == 0 {
            self.address
        } else {
            self.slot
        }
    }
}

/// Where a device in the default state is, before it has an address.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Place {
    /// The root port its path starts at, counting from zero.
    pub root_port: u32,
    /// The hub ports below the root port, as [`Target::route`].
    pub route: u32,
    /// Its speed.
    pub speed: Speed,
    /// As [`Target::translator`].
    pub translator: Option<(u8, u8)>,
}

#[cfg(any(feature = "ehci", feature = "ohci", feature = "dwc2"))]
impl Place {
    /// The device here in its default state, for a controller that leaves
    /// addressing to software ([`set_address`]): at address zero, with the
    /// control packet every device of its speed takes.
    pub(crate) const fn default_target(&self) -> Target {
        Target {
            address: 0,
            speed: self.speed,
            max_packet: self.speed.default_max_packet(),
            translator: self.translator,
            slot: 0,
            route: self.route,
            root_port: self.root_port,
        }
    }
}

/// The rest a device is owed after `SET_ADDRESS`: two milliseconds by the
/// specification, ten as Linux gives.
pub(crate) const ADDRESS_RECOVERY: u64 = 10 * MILLISECOND;

/// [`Host::assign`] for a controller that leaves addressing to software:
/// `SET_ADDRESS`, the rest the device is owed after it, and `target`
/// saying where it answers from now on.
#[cfg(any(feature = "ehci", feature = "ohci", feature = "dwc2"))]
pub(crate) fn set_address<H: Host>(
    hc: &mut H,
    target: &mut Target,
    address: u8,
    max_packet: u16,
) -> Result<(), Error> {
    let _ = hc.control(target, &Setup::set_address(address), Data::None)?;
    hc.clock().sleep_nanos(ADDRESS_RECOVERY);
    target.address = address;
    target.max_packet = max_packet;
    Ok(())
}

/// An endpoint a pipe is opened to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Endpoint {
    /// Its number, without the direction bit.
    pub number: u8,
    /// `wMaxPacketSize`, as its descriptor gives it: the largest packet in
    /// bits 10:0 and, on a high-speed periodic endpoint, the transactions
    /// a microframe past the first in bits 12:11.
    pub max_packet: u16,
    /// `bInterval`, as its descriptor gives it.
    pub interval: u8,
}

impl Endpoint {
    /// The bytes of one packet.
    #[must_use]
    pub const fn packet(&self) -> u16 {
        self.max_packet & 0x7FF
    }

    /// Transactions a (micro)frame: 1 to 3, or 4 for the reserved value.
    #[must_use]
    pub const fn transactions(&self) -> u16 {
        1 + ((self.max_packet >> 11) & 3)
    }

    /// The most bytes an interval carries.
    #[must_use]
    pub const fn bytes(&self) -> u32 {
        self.packet() as u32 * self.transactions() as u32
    }
}

/// A data stage.
#[derive(Debug)]
pub enum Data<'a> {
    /// None.
    None,
    /// Device to host, into the buffer.
    In(&'a mut [u8]),
    /// Host to device, from the buffer.
    Out(&'a [u8]),
}

impl Data<'_> {
    /// How many bytes the stage may move.
    #[must_use]
    pub const fn len(&self) -> usize {
        match self {
            Data::None => 0,
            Data::In(buffer) => buffer.len(),
            Data::Out(buffer) => buffer.len(),
        }
    }

    /// Whether there is no data stage, or an empty one.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The data stage's length, for a controller that moves at most `most`
    /// bytes in one.
    ///
    /// # Errors
    ///
    /// [`Error::TooLong`] for more than `most`, more than `setup` asks
    /// for, or data the other way from `setup`: IN bytes for an OUT request
    /// would hand back whatever the controller's buffer last held.
    pub const fn checked(&self, setup: &Setup, most: usize) -> Result<usize, Error> {
        let length = self.len();
        let against = match self {
            Data::None => false,
            Data::In(_) => !setup.is_in(),
            Data::Out(_) => setup.is_in(),
        };
        if length > most || length > setup.length as usize || (against && length > 0) {
            return Err(Error::TooLong);
        }
        Ok(length)
    }
}

/// A root port, as its status register says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RootPort {
    /// A device is there.
    pub connected: bool,
    /// The connection changed since this was last cleared.
    pub changed: bool,
    /// The port is enabled.
    pub enabled: bool,
}

/// What a root port reset found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RootReset {
    /// A device of this speed, its port enabled.
    Ready(Speed),
    /// A full- or low-speed device, which EHCI hands to its companion
    /// controller: nothing this driver drives.
    Handed,
    /// Nothing is there any more.
    Gone,
    /// Something is there, and its port would not enable.
    Failed,
}

/// A packet an interrupt pipe received.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Packet {
    /// The pipe.
    pub pipe: usize,
    /// The bytes, of which `len` were received.
    pub bytes: [u8; PIPE_BYTES],
    /// How many.
    pub len: usize,
}

/// What one request of a bulk IN stream read: whole packets of the
/// endpoint's size, the last perhaps short.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Chunk {
    /// The bytes, of which `len` were received.
    pub bytes: [u8; STREAM_BYTES],
    /// How many.
    pub len: usize,
}

impl Chunk {
    /// The bytes received.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or(&[])
    }
}

/// A transfer event on an interrupt pipe that was not a plain success.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Trouble {
    /// The device's slot.
    pub slot: u8,
    /// The endpoint's context index.
    pub endpoint: u8,
    /// The completion code.
    pub code: u8,
    /// Whether the event's TRB pointer was one of the pipe's requests.
    pub known: bool,
}

/// A host controller, running.
pub trait Host {
    /// The clock it waits on.
    type Clock: Clock;
    /// What it was built from, and gives back when it stops.
    type Parts;

    /// The clock the controller waits on.
    fn clock(&mut self) -> &mut Self::Clock;

    /// Stop the controller and take its parts back.
    ///
    /// # Errors
    ///
    /// The parts, when the controller would not halt: it may still write
    /// the memory, which must then be kept.
    fn shutdown(self) -> Result<Self::Parts, Self::Parts>
    where
        Self: Sized;

    /// How many root ports there are.
    fn ports(&self) -> u32;

    /// Root port `port`, counting from zero.
    fn root_port(&self, port: u32) -> RootPort;

    /// Clear a root port's change bits.
    fn clear_root_changes(&mut self, port: u32);

    /// Reset root port `port` and say what is there.
    fn reset_root_port(&mut self, port: u32) -> RootReset;

    /// Whether a root port's status changed since this was last asked: a
    /// controller that says so itself spares the wait for the next poll.
    fn ports_changed(&mut self) -> bool {
        false
    }

    /// The oldest transfer event on an interrupt pipe that was not a plain
    /// success, not yet taken: for the console, since real controllers say
    /// things a model does not.
    fn take_trouble(&mut self) -> Option<Trouble> {
        None
    }

    /// The oldest Port Status Change event not yet taken: the root port,
    /// counting from zero, and its status register as the event found it.
    fn take_port_event(&mut self) -> Option<(u32, u32)> {
        None
    }

    /// A root port's raw status register, for the console; 0 where the
    /// controller has none to give.
    fn root_port_raw(&self, _port: u32) -> u32 {
        0
    }

    /// Make the device in the default state at `place` one that control
    /// transfers reach: its target, with the packet size every device of its
    /// speed takes.
    ///
    /// # Errors
    ///
    /// A controller with no slot left, or a device that would not take its
    /// address.
    fn open(&mut self, place: &Place) -> Result<Target, Error>;

    /// Finish what [`Host::open`] began, once the device's descriptor has
    /// said its control endpoint's `max_packet`: the device answers at an
    /// address of its own -- `address`, unless the controller chose one --
    /// and `target` says how to reach it from now on.
    ///
    /// # Errors
    ///
    /// A device that would not take the address, or a controller that would
    /// not take the packet size.
    fn assign(&mut self, target: &mut Target, address: u8, max_packet: u16) -> Result<(), Error>;

    /// Tell the controller the device is a hub of `ports` ports, whose
    /// transaction translator needs `think_time` (the hub descriptor's two
    /// bits) between transactions.
    ///
    /// # Errors
    ///
    /// A controller that refused.
    fn set_hub(&mut self, target: &Target, ports: u8, think_time: u8) -> Result<(), Error> {
        let _ = (target, ports, think_time);
        Ok(())
    }

    /// Let go of a device [`Host::open`] made, which is gone or could not be
    /// set up.
    fn release(&mut self, target: &Target) {
        let _ = target;
    }

    /// Run one control transfer to completion: how many bytes the data stage
    /// moved.
    ///
    /// # Errors
    ///
    /// What the transfer ended in, or [`Error::TooLong`] for a data stage
    /// past [`Host::control_bytes`].
    fn control(&mut self, target: &Target, setup: &Setup, data: Data<'_>) -> Result<usize, Error>;

    /// The largest control data stage this controller moves: at least
    /// [`CONTROL_BYTES`].
    fn control_bytes(&self) -> usize {
        CONTROL_BYTES
    }

    /// The largest packet [`Host::open_iso`] takes; 0 without isochronous
    /// transfers.
    fn iso_bytes(&self) -> usize {
        0
    }

    /// The most transactions a microframe [`Host::open_iso`] takes on a
    /// high-speed endpoint.
    fn iso_transactions(&self) -> u16 {
        1
    }

    /// Open an interrupt IN pipe to `endpoint` of `target`: its index.
    ///
    /// # Errors
    ///
    /// [`Error::NoPipe`] when every pipe is open, [`Error::TooLong`] for a
    /// packet past [`PIPE_BYTES`].
    fn open_pipe(&mut self, target: &Target, endpoint: &Endpoint) -> Result<usize, Error>;

    /// Close pipe `pipe`, and wait until the controller can no longer be
    /// reading it.
    fn close_pipe(&mut self, pipe: usize);

    /// Whether pipe `pipe` has halted for good.
    fn pipe_stopped(&self, pipe: usize) -> bool;

    /// Acknowledge the controller's interrupt and collect every packet its
    /// pipes finished, in order, handing each to `receive`.
    ///
    /// # Errors
    ///
    /// [`Error::Unresponsive`] when the controller reported an error of its
    /// own and stopped.
    fn service(&mut self, receive: impl FnMut(Packet)) -> Result<(), Error>;

    /// Whether the controller moves bulk data at all: a disk or an
    /// exported interface needs it.
    fn moves_bulk(&self) -> bool {
        false
    }

    /// Open the bulk endpoints `inward` and `outward` of `target`, for
    /// [`Host::bulk`]: the pair's index.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] from a controller that moves no bulk data.
    fn open_bulk(
        &mut self,
        target: &Target,
        inward: &Endpoint,
        outward: &Endpoint,
    ) -> Result<usize, Error> {
        let _ = (target, inward, outward);
        Err(Error::Unsupported)
    }

    /// Move `data` over bulk pair `pair` -- IN from its inward endpoint, OUT
    /// to its outward one -- and wait for it: how many bytes moved.
    ///
    /// # Errors
    ///
    /// What the transfer ended in. After [`Error::Stall`] the endpoint is
    /// ready again, its halt cleared on the device too.
    fn bulk(&mut self, pair: usize, data: Data<'_>) -> Result<usize, Error> {
        let _ = (pair, data);
        Err(Error::Unsupported)
    }

    /// Close bulk pair `pair`.
    fn close_bulk(&mut self, pair: usize) {
        let _ = pair;
    }

    /// Open bulk OUT endpoint `outward` of `target` alone, for
    /// [`Host::bulk`] with [`Data::Out`]: the pair's index. Its inward
    /// half is not there, and [`Data::In`] on it is [`Error::NoPipe`]:
    /// for a device whose IN endpoint is read as a stream.
    ///
    /// # Errors
    ///
    /// As [`Host::open_bulk`].
    fn open_bulk_out(&mut self, target: &Target, outward: &Endpoint) -> Result<usize, Error> {
        let _ = (target, outward);
        Err(Error::Unsupported)
    }

    /// Open a bulk IN stream to `endpoint` of `target`: a few requests of
    /// [`STREAM_BYTES`] kept queued, as an interrupt pipe's are, so a
    /// device that answers only when it has something -- a serial port --
    /// is read without anything waiting for it. Its index.
    ///
    /// What a request read waits, in order, for [`Host::take_chunk`]; a
    /// request is queued again only as its chunk is taken, so a reader
    /// that falls behind holds the device back rather than losing bytes.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] from a controller that moves no bulk data,
    /// [`Error::NoPipe`] when every stream is open, [`Error::TooLong`] for
    /// a packet past [`STREAM_BYTES`].
    fn open_stream(&mut self, target: &Target, endpoint: &Endpoint) -> Result<usize, Error> {
        let _ = (target, endpoint);
        Err(Error::Unsupported)
    }

    /// The oldest chunk stream `stream` read and nobody took, its request
    /// queued again. Only what [`Host::service`] or a wait has taken off
    /// the controller is here.
    fn take_chunk(&mut self, stream: usize) -> Option<Chunk> {
        let _ = stream;
        None
    }

    /// Open a bulk OUT stream to `endpoint` of `target`: what [`Host::send`]
    /// is given goes out without anything waiting for the device to take
    /// it, so a device that holds its OUT endpoint off -- a UART whose CTS
    /// is low -- holds back only its own bytes. Its index, among the
    /// streams [`Host::close_stream`] closes.
    ///
    /// # Errors
    ///
    /// As [`Host::open_stream`].
    fn open_out_stream(&mut self, target: &Target, endpoint: &Endpoint) -> Result<usize, Error> {
        let _ = (target, endpoint);
        Err(Error::Unsupported)
    }

    /// Queue as much of `bytes` on OUT stream `stream` as it has room for,
    /// without waiting: how many bytes it took. Zero when it is full, which
    /// [`Host::in_flight`] says empties as the device takes them.
    fn send(&mut self, stream: usize, bytes: &[u8]) -> usize {
        let _ = (stream, bytes);
        0
    }

    /// How many bytes [`Host::send`] would take on OUT stream `stream` now.
    fn out_room(&self, stream: usize) -> usize {
        let _ = stream;
        0
    }

    /// Bytes OUT stream `stream` holds that the device has not taken yet.
    fn in_flight(&self, stream: usize) -> usize {
        let _ = stream;
        0
    }

    /// Bytes OUT stream `stream` lost to a halt since this was last asked:
    /// what was in flight when the device stalled the endpoint.
    fn take_lost(&mut self, stream: usize) -> usize {
        let _ = stream;
        0
    }

    /// Close stream `stream`, and wait until the controller can no longer
    /// be writing it.
    fn close_stream(&mut self, stream: usize) {
        let _ = stream;
    }

    /// Open isochronous endpoint `endpoint` of `target`, IN if `inward`:
    /// its index. A packet moves each service interval, never retried, as
    /// a USB audio device's streams do. The device's interface must be at
    /// the alternate setting that has the endpoint; selecting it is the
    /// caller's, after this.
    ///
    /// IN: requests are kept queued, and what each read waits for
    /// [`Host::iso_read`]; a reader that falls behind loses the oldest.
    /// OUT: [`Host::iso_write`] queues one interval's packet.
    ///
    /// What the controller finished is taken off it by [`Host::service`],
    /// which the program calls more often than the endpoint's queue lasts.
    /// Until it does, a full OUT queue stays full and an IN endpoint has
    /// nothing new to read, on every controller.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] from a controller without isochronous
    /// transfers, [`Error::NoPipe`] when every isochronous endpoint is open,
    /// [`Error::TooLong`] for a packet past the controller's limit
    /// ([`ISO_BYTES`] on xHCI, `ehci::ISO_BYTES` on EHCI).
    fn open_iso(
        &mut self,
        target: &Target,
        endpoint: &Endpoint,
        inward: bool,
    ) -> Result<usize, Error> {
        let _ = (target, endpoint, inward);
        Err(Error::Unsupported)
    }

    /// Queue one interval's packet on isochronous OUT endpoint `iso`:
    /// whether it was taken. It is not when the queue is full, the packet
    /// is larger than the endpoint's, or `iso` is not an open OUT endpoint.
    fn iso_write(&mut self, iso: usize, packet: &[u8]) -> bool {
        let _ = (iso, packet);
        false
    }

    /// How many packets [`Host::iso_write`] would take on `iso`, as of the
    /// last [`Host::service`]: a full queue has room again only after it.
    fn iso_room(&self, iso: usize) -> usize {
        let _ = iso;
        0
    }

    /// Packets queued on isochronous OUT endpoint `iso` and not yet sent,
    /// as of the last [`Host::service`].
    fn iso_queued(&self, iso: usize) -> usize {
        let _ = iso;
        0
    }

    /// The oldest packet isochronous IN endpoint `iso` received and nobody
    /// read, copied into `bytes`: its length, or `None` if none waits.
    /// Only what [`Host::service`] or a wait took off the controller is
    /// here. A packet longer than `bytes` is cut short: an endpoint of
    /// several transactions a microframe needs room for all of them
    /// ([`Endpoint::bytes`]).
    fn iso_read(&mut self, iso: usize, bytes: &mut [u8]) -> Option<usize> {
        let _ = (iso, bytes);
        None
    }

    /// How many intervals isochronous endpoint `iso` lost since it was
    /// opened: missed by the controller, failed, or gone by with nothing
    /// queued to move (each counted once, though it may stand for several),
    /// and IN packets dropped because nobody read them.
    fn iso_missed(&self, iso: usize) -> u32 {
        let _ = iso;
        0
    }

    /// Close isochronous endpoint `iso`, and wait until the controller can
    /// no longer be using its memory.
    fn close_iso(&mut self, iso: usize) {
        let _ = iso;
    }
}

/// Give the device at `target`, which [`Host::open`] gave and nothing has
/// addressed, `address`, and read its configuration descriptor into
/// `config`: the bytes that came, as far as `config` holds them.
///
/// # Errors
///
/// When a request fails.
pub fn read_configuration<'a, H: Host>(
    hc: &mut H,
    target: &mut Target,
    address: u8,
    config: &'a mut [u8],
) -> Result<&'a [u8], Error> {
    let mut start = [0; 8];
    let _ = hc.control(
        target,
        &Setup::get_descriptor(DEVICE, 0, 0, 8),
        Data::In(&mut start),
    )?;
    let max_packet = if is_control_packet(start[7]) {
        u16::from(start[7])
    } else {
        64
    };
    hc.assign(target, address, max_packet)?;
    let header = config.get_mut(..9).ok_or(Error::TooLong)?;
    let got = hc.control(
        target,
        &Setup::get_descriptor(CONFIGURATION, 0, 0, 9),
        Data::In(header),
    )?;
    let total = config
        .get(..got)
        .and_then(Configuration::total_length)
        .map_or(9, usize::from)
        .min(config.len())
        .min(hc.control_bytes());
    let length = u16::try_from(total).unwrap_or(9);
    let got = hc.control(
        target,
        &Setup::get_descriptor(CONFIGURATION, 0, 0, length),
        Data::In(config.get_mut(..total).unwrap_or_default()),
    )?;
    Ok(config.get(..got).unwrap_or_default())
}

/// Select the configuration `config` describes, as
/// [`read_configuration`] read it.
///
/// # Errors
///
/// When the request fails.
pub fn set_configuration<H: Host>(hc: &mut H, target: &Target, config: &[u8]) -> Result<(), Error> {
    let value = Configuration::parse(config).map_or(1, |c| c.value);
    let _ = hc.control(target, &Setup::set_configuration(value), Data::None)?;
    Ok(())
}
