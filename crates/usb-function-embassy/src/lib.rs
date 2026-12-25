//! [`usb_function`]'s [`Endpoints`] and [`Function`] over any controller
//! driver that implements [`embassy_usb_driver`]'s traits, such as the
//! Synopsys DWC2 driver esp-hal, embassy-stm32 and embassy-rp use.
//!
//! A class written once for [`Endpoints`] (a serial port, MTP, audio) then
//! runs on those controllers too, and the function answers control
//! requests through [`Function`] as it does on `dwc3-device`. Only the
//! driver's traits are used, not `embassy-usb`'s device stack.
//!
//! # Polled
//!
//! The driver's methods are `async`; [`Endpoints`]' return at once. The
//! two meet through [`State`], which holds each endpoint's bytes:
//!
//! - [`run`] is one future that drives the driver: the bus and its control
//!   requests, and a pump per endpoint that moves bytes between the driver
//!   and the endpoint's buffer. It never ends, and is never dropped part
//!   way: a transfer it started finishes, so nothing is lost or sent twice.
//! - [`Port`] is the program's side. [`Port::poll`] polls the future once,
//!   with a waker that does nothing, and answers the control requests it
//!   brought with the [`Function`]; [`Port`]'s [`Endpoints`] methods only
//!   touch the buffers.
//!
//! ```ignore
//! let state = State::<4, 2048>::new(ENDPOINTS);
//! let mut pump = core::pin::pin!(usb_function_embassy::run(driver, &state));
//! let mut port = Port::new(&state);
//! loop {
//!     port.poll(pump.as_mut(), &mut function);
//!     class.poll(&mut port);
//! }
//! ```
//!
//! Since nothing wakes it, the future moves only as often as the program
//! calls [`Port::poll`]. An isochronous IN endpoint gets one packet to the
//! driver per call, and the DWC2 driver arms it for the host's next poll
//! only then: a stream with a 125 µs interval needs the program to call at
//! least that often.
//!
//! # Endpoints
//!
//! The driver hands out endpoints before the bus starts, so [`State::new`]
//! takes every endpoint any configuration or alternate setting enables, at
//! the fastest speed the function supports. [`Function::endpoints`] then
//! says which are enabled, and at what packet size, after each
//! `SET_CONFIGURATION` and `SET_INTERFACE`.
//!
//! Each endpoint's buffer holds `B` bytes: what waits to go on an IN
//! endpoint, what was received and not yet read on an OUT one, and for an
//! isochronous endpoint its packets, each behind two bytes of length. `B`
//! must be at least the largest packet. A bulk OUT endpoint receives the
//! host's next packet only once its buffer has room for it.
//!
//! The future [`run`] returns holds a further `B`-byte copy buffer for
//! each endpoint's transfers, and for each endpoint its pump's other
//! direction reserves one too: about `3 * N * B` bytes in all with
//! [`State`]'s.
//!
//! # What is not here
//!
//! - The driver reports no isochronous interval that went by without a
//!   packet, so [`Endpoints::iso_read`] never gives the empty packet
//!   `dwc3-device` gives for one.
//! - Suspend and resume are not passed on: [`Function`] has nothing for
//!   them.
//! - `embassy-usb-synopsys-otg` 0.5 keeps an OUT packet it holds when its
//!   endpoint is disabled. A packet the host sent while the endpoint's
//!   buffer here was full, before a `SET_CONFIGURATION` or `SET_INTERFACE`,
//!   is then read under the new setting. Only a bus reset drops it. The
//!   driver's fix, embassy-rs/embassy#7888, is merged and not yet released.

#![no_std]

mod pump;
mod ring;
mod slot;

#[cfg(test)]
extern crate std;

#[cfg(test)]
mod tests;

use core::cell::RefCell;
use core::convert::Infallible;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};

use usb_function::{
    Effect, EndpointInfo, Endpoints, Failed, Function, Reply, Setup, Speed, Stage, Status, plan,
};

pub use pump::run;

use slot::Slot;

/// The largest control data stage, either way: a configuration descriptor
/// with an audio function's interfaces fits.
pub const CONTROL_BYTES: usize = 1024;

/// How many times [`Port::poll`] polls the future while it brings control
/// requests, so a request and its stages move in one call.
const CONTROL_ROUNDS: usize = 4;

/// The endpoints' buffers and the control requests between [`run`] and
/// [`Port`]: `N` endpoints of `B` bytes each.
///
/// Both sides borrow its cells only between awaits, so no borrow is ever
/// held while the other side runs, and none of them can fail.
#[derive(Debug)]
pub struct State<const N: usize, const B: usize> {
    slots: [RefCell<Slot<B>>; N],
    control: RefCell<Mailbox>,
}

impl<const N: usize, const B: usize> State<N, B> {
    /// Buffers for `endpoints`: every endpoint any configuration or
    /// alternate setting enables, at the fastest speed.
    #[must_use]
    pub fn new(endpoints: [EndpointInfo; N]) -> Self {
        Self {
            slots: endpoints.map(|info| RefCell::new(Slot::new(info))),
            control: RefCell::new(Mailbox::new()),
        }
    }

    fn slot(&self, address: u8) -> Option<&RefCell<Slot<B>>> {
        self.slots
            .iter()
            .find(|slot| slot.borrow().info.address == address)
    }

    /// Whether the driver gave out the endpoint with `address`. One it
    /// could not (too many, or a FIFO too small) stays disabled.
    #[must_use]
    pub fn is_allocated(&self, address: u8) -> bool {
        self.slot(address)
            .is_some_and(|slot| slot.borrow().allocated)
    }

    /// Whether the controller has the endpoint with `address` enabled.
    fn is_active(&self, address: u8) -> bool {
        self.slot(address)
            .is_some_and(|slot| slot.borrow().active().is_some())
    }

    /// Mark what the function's current configuration enables, for [`run`]
    /// to enable in the controller.
    fn want(&self, endpoints: &[EndpointInfo]) {
        for slot in &self.slots {
            let mut slot = slot.borrow_mut();
            let address = slot.info.address;
            slot.wanted = endpoints
                .iter()
                .find(|info| info.address == address)
                .copied()
                .filter(|_| slot.allocated);
        }
    }
}

/// A control request [`run`] brings to the function.
#[derive(Clone, Copy, Debug)]
enum Request {
    /// The bus was reset, and came up at this speed.
    Reset(Speed),
    /// A SETUP packet.
    Setup([u8; 8]),
    /// The OUT data stage the last answer asked for, this many bytes of
    /// it in the mailbox.
    OutData(usize),
}

/// The function's answer to a [`Request`].
#[derive(Clone, Copy, Debug)]
enum Answer {
    /// Send this many bytes of the mailbox, and a zero-length packet after
    /// them if so.
    In { length: usize, zero_packet: bool },
    /// Receive an OUT data stage of this many bytes.
    Out(usize),
    /// Do the effect, then acknowledge.
    Status(Effect),
    /// Stall.
    Stall,
    /// What the OUT data stage was worth.
    OutStatus(Status),
}

#[derive(Debug)]
struct Mailbox {
    request: Option<Request>,
    answer: Option<Answer>,
    /// The control endpoint's packet size, once the bus started.
    max_packet: usize,
    /// A data stage's bytes, either way.
    bytes: [u8; CONTROL_BYTES],
}

impl Mailbox {
    const fn new() -> Self {
        Self {
            request: None,
            answer: None,
            max_packet: 64,
            bytes: [0; CONTROL_BYTES],
        }
    }
}

/// The program's side: [`Endpoints`] for the classes, and
/// [`Port::poll`] to move the driver and answer control requests.
#[derive(Debug)]
pub struct Port<'s, const N: usize, const B: usize> {
    state: &'s State<N, B>,
}

impl<'s, const N: usize, const B: usize> Port<'s, N, B> {
    /// The program's side of `state`, which [`run`] drives.
    #[must_use]
    pub const fn new(state: &'s State<N, B>) -> Self {
        Self { state }
    }

    /// Poll `pump`, the future [`run`] returned for this port's state,
    /// and answer the control requests it brings through `function`.
    pub fn poll<F: Function, P: Future<Output = Infallible> + ?Sized>(
        &mut self,
        mut pump: Pin<&mut P>,
        function: &mut F,
    ) {
        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..CONTROL_ROUNDS {
            if let Poll::Ready(never) = pump.as_mut().poll(&mut context) {
                match never {}
            }
            if !self.answer(function) {
                break;
            }
        }
    }

    /// Answer the request waiting in the mailbox, if one does: whether one
    /// did.
    fn answer<F: Function>(&self, function: &mut F) -> bool {
        let mut mailbox = self.state.control.borrow_mut();
        let Some(request) = mailbox.request.take() else {
            return false;
        };
        let answer = match request {
            Request::Reset(speed) => {
                function.reset();
                function.set_speed(speed);
                None
            }
            Request::Setup(raw) => Some(setup(&mut mailbox, function, &Setup::parse(raw))),
            Request::OutData(length) => {
                let data = mailbox.bytes.get(..length).unwrap_or_default();
                Some(Answer::OutStatus(function.out_data(data)))
            }
        };
        mailbox.answer = answer;
        drop(mailbox);
        if let Some(Answer::Status(Effect::Configure(_) | Effect::Interface { .. })) = answer {
            self.state.want(function.endpoints());
        }
        true
    }
}

/// The function's answer to `setup`, with an IN stage's bytes copied into
/// the mailbox.
fn setup<F: Function>(mailbox: &mut Mailbox, function: &mut F, setup: &Setup) -> Answer {
    let reply: Reply<'_> = function.setup(setup);
    match plan(setup, reply, CONTROL_BYTES, mailbox.max_packet) {
        Stage::In { data, zero_packet } => {
            let length = data.len();
            if let Some(bytes) = mailbox.bytes.get_mut(..length) {
                bytes.copy_from_slice(data);
            }
            Answer::In {
                length,
                zero_packet,
            }
        }
        Stage::Out(length) => Answer::Out(length),
        Stage::Status(effect) => Answer::Status(effect),
        Stage::Stall => Answer::Stall,
    }
}

impl<const N: usize, const B: usize> Endpoints for Port<'_, N, B> {
    /// Nothing here fails: a transfer the driver could not make is retried
    /// by the endpoint's pump.
    type Error = Infallible;

    fn write(&mut self, address: u8, bytes: &[u8]) -> Result<usize, Failed<usize, Infallible>> {
        Ok(self
            .state
            .slot(address)
            .map_or(0, |slot| slot.borrow_mut().write(bytes)))
    }

    fn read(&mut self, address: u8, bytes: &mut [u8]) -> Result<usize, Failed<usize, Infallible>> {
        Ok(self
            .state
            .slot(address)
            .map_or(0, |slot| slot.borrow_mut().read(bytes)))
    }

    fn pending(&self, address: u8) -> usize {
        self.state
            .slot(address)
            .map_or(0, |slot| slot.borrow().pending())
    }

    fn set_zero_length_packets(&mut self, address: u8, on: bool) {
        if let Some(slot) = self.state.slot(address) {
            slot.borrow_mut().set_zero_length_packets(on);
        }
    }

    fn iso_write(&mut self, address: u8, packet: &[u8]) -> Result<bool, Failed<bool, Infallible>> {
        Ok(self
            .state
            .slot(address)
            .is_some_and(|slot| slot.borrow_mut().iso_write(packet)))
    }

    fn iso_space(&self, address: u8) -> usize {
        self.state
            .slot(address)
            .map_or(0, |slot| slot.borrow().iso_space())
    }

    fn iso_read(
        &mut self,
        address: u8,
        bytes: &mut [u8],
    ) -> Result<Option<usize>, Failed<Option<usize>, Infallible>> {
        Ok(self
            .state
            .slot(address)
            .and_then(|slot| slot.borrow_mut().iso_read(bytes)))
    }
}
