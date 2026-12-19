//! The MTP interface on USB: its descriptors, its class requests, and
//! [`Link`], which carries [`crate::mtp`]'s containers over the bulk
//! endpoints.
//!
//! The interface is vendor specific (0xFF, 0xFF, 0) and named `MTP`, as
//! Android phones' own MTP interfaces are, rather than PTP's still-image
//! class (6, 1, 1): Android's file browser takes either, but camera apps
//! register for the still-image class and Android would offer them. Windows
//! binds its MTP driver through the compatible ID `MTP` in the Microsoft OS
//! 2.0 descriptors ([`super::hand_back::descriptor_set_with_mtp`]).

use dwc3_device::usb_function::{
    EndpointInfo, Reply, Setup, TransferKind,
    setup::{ENDPOINT, INTERFACE, RECIPIENT_INTERFACE, TYPE_CLASS},
};

use crate::mtp::{self, Identity, Phase, Responder, Store};

/// Commands from the host.
pub const BULK_OUT: u8 = 0x03;
/// Data and responses to it.
pub const BULK_IN: u8 = 0x83;
/// Events to it.
pub const EVENTS_IN: u8 = 0x84;
/// The interface's name, which Android checks.
pub const INTERFACE_STRING: &str = "MTP";

/// The interface's descriptors' bytes: the interface and three endpoints.
pub const DESCRIPTOR_BYTES: usize = 9 + 3 * 7;
const HIGH_SPEED_BULK: u16 = 512;
const FULL_SPEED_BULK: u16 = 64;
/// An event container: 12 bytes and up to three parameters.
const EVENT_PACKET: u16 = 24;
/// 2^(6-1) microframes, 4 ms.
const HIGH_SPEED_EVENT_INTERVAL: u8 = 6;
/// 4 frames, 4 ms.
const FULL_SPEED_EVENT_INTERVAL: u8 = 4;

/// The class requests (Still Image Class 1.0, 5.2).
const CANCEL: u8 = 0x64;
const DEVICE_RESET: u8 = 0x66;
const GET_DEVICE_STATUS: u8 = 0x67;

/// The interface `number` with its name at string index `name`, and its
/// endpoints, for `high_speed` or full speed.
#[must_use]
pub const fn descriptors(number: u8, name: u8, high_speed: bool) -> [u8; DESCRIPTOR_BYTES] {
    let [bulk_low, bulk_high] = bulk(high_speed).to_le_bytes();
    let [event_low, event_high] = EVENT_PACKET.to_le_bytes();
    [
        9,
        INTERFACE,
        number,
        0,
        3,
        0xFF,
        0xFF,
        0x00,
        name, // the interface
        7,
        ENDPOINT,
        BULK_OUT,
        0x02,
        bulk_low,
        bulk_high,
        0, //
        7,
        ENDPOINT,
        BULK_IN,
        0x02,
        bulk_low,
        bulk_high,
        0, //
        7,
        ENDPOINT,
        EVENTS_IN,
        0x03,
        event_low,
        event_high,
        interval(high_speed),
    ]
}

const fn bulk(high_speed: bool) -> u16 {
    if high_speed {
        HIGH_SPEED_BULK
    } else {
        FULL_SPEED_BULK
    }
}

const fn interval(high_speed: bool) -> u8 {
    if high_speed {
        HIGH_SPEED_EVENT_INTERVAL
    } else {
        FULL_SPEED_EVENT_INTERVAL
    }
}

/// The interface's endpoints, as [`descriptors`] has them.
#[must_use]
pub const fn endpoints(high_speed: bool) -> [EndpointInfo; 3] {
    [
        EndpointInfo {
            address: BULK_OUT,
            kind: TransferKind::Bulk,
            max_packet: bulk(high_speed),
            interval: 0,
        },
        EndpointInfo {
            address: BULK_IN,
            kind: TransferKind::Bulk,
            max_packet: bulk(high_speed),
            interval: 0,
        },
        EndpointInfo {
            address: EVENTS_IN,
            kind: TransferKind::Interrupt,
            max_packet: EVENT_PACKET,
            interval: interval(high_speed),
        },
    ]
}

/// What a class request to the interface asks of the program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// Nothing more: it is answered.
    None,
    /// Drop the transaction in progress; its ID comes in a 6-byte data
    /// stage, which is acknowledged.
    Cancel,
    /// Close the session and drop everything in progress.
    Reset,
}

/// The status Get Device Status returns: four bytes, then the response
/// code OK.
const STATUS_OK: [u8; 4] = [4, 0, 0x01, 0x20];

/// Answers a class request to interface `interface`: `None` when `setup`
/// is not one.
#[must_use]
pub fn class(setup: &Setup, interface: u8) -> Option<(Reply<'static>, Request)> {
    let ours = setup.kind() == TYPE_CLASS
        && setup.recipient() == RECIPIENT_INTERFACE
        && setup.index == u16::from(interface);
    if !ours {
        return None;
    }
    Some(match (setup.request, setup.is_in()) {
        (GET_DEVICE_STATUS, true) => {
            let n = STATUS_OK.len().min(usize::from(setup.length));
            (Reply::In(&STATUS_OK[..n]), Request::None)
        }
        (CANCEL, false) if setup.length == 6 => (Reply::Out(6), Request::Cancel),
        (DEVICE_RESET, false) if setup.length == 0 => (
            Reply::Ack(dwc3_device::usb_function::Effect::None),
            Request::Reset,
        ),
        _ => (Reply::Stall, Request::None),
    })
}

/// The bulk endpoints, as [`Link`] uses them: a controller, or a test's
/// stand-in.
pub trait Bulk {
    /// Takes what the OUT endpoint `address` has received: how many bytes.
    fn read(&mut self, address: u8, bytes: &mut [u8]) -> usize;
    /// Queues `bytes` on the IN endpoint `address`: how many were taken.
    fn write(&mut self, address: u8, bytes: &[u8]) -> usize;
    /// How many bytes wait to go on the IN endpoint `address`.
    fn pending(&self, address: u8) -> usize;
    /// Whether the next write to the IN endpoint `address` ends with an
    /// empty packet when it is a whole number of packets.
    fn end_with_empty_packet(&mut self, address: u8, on: bool);
}

impl<R, D, C> Bulk for dwc3_device::Controller<R, D, C>
where
    R: dwc3_device::Registers,
    D: dwc3_device::Dma,
    C: dwc3_device::Clock,
{
    fn read(&mut self, address: u8, bytes: &mut [u8]) -> usize {
        Self::read(self, address, bytes).unwrap_or(0)
    }

    fn write(&mut self, address: u8, bytes: &[u8]) -> usize {
        Self::write(self, address, bytes).unwrap_or(0)
    }

    fn pending(&self, address: u8) -> usize {
        Self::pending(self, address)
    }

    fn end_with_empty_packet(&mut self, address: u8, on: bool) {
        Self::set_zero_length_packets(self, address, on);
    }
}

/// The most a write to the bulk IN endpoint takes: the controller's
/// buffer.
pub const PIECE: usize = 4096;
/// Events that wait to go: a recording makes two, a while apart.
const EVENT_QUEUE: usize = 4;

/// Where an answer has got to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sending {
    /// Waiting for a command.
    Idle,
    /// A command of this length has arrived; it runs once the storage is
    /// ready.
    Command(usize),
    /// The data container, a piece at a time, then the response.
    Data,
    /// The host's data container, taken a piece at a time when the
    /// storage is ready, then the response.
    Receiving,
    /// The response.
    Response,
}

/// Carries commands to a [`Responder`] and its answers back.
///
/// A data container goes out as writes of up to [`PIECE`] bytes, one at a
/// time, that the host reads as one transfer: only the last may end with
/// an empty packet, which tells the host the container ended on a packet's
/// boundary.
#[derive(Debug)]
pub struct Link {
    responder: Responder,
    /// A command as it arrives.
    command: [u8; mtp::RESPONSE_BYTES],
    received: usize,
    /// The data's next piece, and how much of it is written.
    piece: [u8; PIECE],
    piece_len: usize,
    piece_sent: usize,
    sending: Sending,
    /// Events for the host, oldest first: a code and an object's handle.
    events: [Option<(u16, u32)>; EVENT_QUEUE],
    /// The host stopped sending an object: it is to be ended with what
    /// came, once the storage is ready.
    abandoned: bool,
}

impl Default for Link {
    fn default() -> Self {
        Self::new()
    }
}

impl Link {
    /// Idle, with no session.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            responder: Responder::new(),
            command: [0; mtp::RESPONSE_BYTES],
            received: 0,
            piece: [0; PIECE],
            piece_len: 0,
            piece_sent: 0,
            sending: Sending::Idle,
            events: [None; EVENT_QUEUE],
            abandoned: false,
        }
    }

    /// Whether the host has a session open.
    #[must_use]
    pub const fn in_session(&self) -> bool {
        self.responder.in_session()
    }

    /// Whether an answer is under way.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.sending != Sending::Idle
    }

    /// Drops what is in progress, and the session too on a reset or a new
    /// configuration.
    pub fn reset(&mut self, request: Request) {
        self.abandoned = true;
        self.received = 0;
        self.piece_len = 0;
        self.piece_sent = 0;
        self.sending = Sending::Idle;
        if request == Request::Reset {
            self.responder.reset();
            self.events = [None; EVENT_QUEUE];
        }
    }

    /// Tells the host about object `handle` (an event from
    /// [`mtp::event`]), so it need not list the objects again to see a
    /// new recording or its final size. Only a session's host is told: one
    /// that opens a session later lists them then. When too many wait, the
    /// oldest is dropped.
    pub fn notify(&mut self, code: u16, handle: u32) {
        if !self.in_session() {
            return;
        }
        if self.events[EVENT_QUEUE - 1].is_some() {
            self.pop_event();
        }
        if let Some(slot) = self.events.iter_mut().find(|e| e.is_none()) {
            *slot = Some((code, handle));
        }
    }

    fn pop_event(&mut self) {
        self.events.rotate_left(1);
        self.events[EVENT_QUEUE - 1] = None;
    }

    /// Sends the oldest event when the interrupt endpoint is free.
    fn send_event<B: Bulk>(&mut self, bulk: &mut B) {
        let Some((code, handle)) = self.events[0] else {
            return;
        };
        if !self.in_session() {
            self.events = [None; EVENT_QUEUE];
            return;
        }
        let event = self.responder.event(code, handle);
        if bulk.write(EVENTS_IN, &event) == event.len() {
            self.pop_event();
        }
    }

    /// Moves things along: sends an event, takes a command when one has
    /// arrived, runs it when the storage is ready, and sends its answer a
    /// piece at a time.
    pub fn poll<B: Bulk, S: Store>(&mut self, bulk: &mut B, identity: &Identity, store: &mut S) {
        self.send_event(bulk);
        if self.abandoned && store.ready() {
            self.abandoned = false;
            self.responder.abandon(store);
        }
        match self.sending {
            Sending::Idle => self.receive(bulk),
            Sending::Command(length) if store.ready() => {
                self.sending =
                    match self
                        .responder
                        .command(&self.command[..length], identity, store)
                    {
                        None => Sending::Idle,
                        Some(Phase::ToHost) => Sending::Data,
                        Some(Phase::FromHost) => Sending::Receiving,
                        Some(Phase::Response) => Sending::Response,
                    };
            }
            Sending::Receiving if store.ready() => self.receive_piece(bulk, store),
            Sending::Data if bulk.pending(BULK_IN) == 0 => self.send_piece(bulk, store),
            Sending::Response if bulk.pending(BULK_IN) == 0 => {
                bulk.end_with_empty_packet(BULK_IN, true);
                let response = self.responder.response();
                if bulk.write(BULK_IN, response) == response.len() {
                    self.sending = Sending::Idle;
                }
            }
            Sending::Command(_) | Sending::Data | Sending::Receiving | Sending::Response => {}
        }
    }

    /// Writes the data's next piece, reading it first when the last is
    /// out and the storage is ready.
    fn send_piece<B: Bulk, S: Store>(&mut self, bulk: &mut B, store: &mut S) {
        if self.piece_sent == self.piece_len {
            if self.responder.data_left() == 0 {
                self.sending = Sending::Response;
                return;
            }
            if !store.ready() {
                return;
            }
            self.piece_len = self.responder.fill(store, &mut self.piece);
            self.piece_sent = 0;
        }
        let last = self.responder.data_left() == 0;
        bulk.end_with_empty_packet(BULK_IN, last);
        self.piece_sent += bulk.write(BULK_IN, &self.piece[self.piece_sent..self.piece_len]);
        if last && self.piece_sent == self.piece_len {
            self.sending = Sending::Response;
        }
    }

    /// Reads the host's next piece of data, no further than its container
    /// goes, and hands it to the responder.
    fn receive_piece<B: Bulk, S: Store>(&mut self, bulk: &mut B, store: &mut S) {
        let wanted = (self.responder.data_wanted() as usize).min(PIECE);
        let n = bulk.read(BULK_OUT, &mut self.piece[..wanted]);
        self.responder.receive(store, &self.piece[..n]);
        if self.responder.data_wanted() == 0 {
            self.sending = Sending::Response;
        }
    }

    fn receive<B: Bulk>(&mut self, bulk: &mut B) {
        let room = &mut self.command[self.received..];
        self.received += bulk.read(BULK_OUT, room);
        if self.received < 4 {
            return;
        }
        let length = u32::from_le_bytes([
            self.command[0],
            self.command[1],
            self.command[2],
            self.command[3],
        ]) as usize;
        if length > self.command.len() {
            // Not a command this takes: drop it.
            self.received = 0;
            return;
        }
        if self.received < length {
            return;
        }
        self.received = 0;
        self.sending = Sending::Command(length);
    }
}

#[cfg(test)]
mod tests;
