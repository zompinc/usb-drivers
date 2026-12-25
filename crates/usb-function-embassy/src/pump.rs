//! The future that drives the controller driver: the bus and its control
//! requests, and a pump per endpoint.

use core::cell::RefCell;
use core::convert::Infallible;
use core::future::{pending, poll_fn};
use core::task::Poll;

use embassy_futures::join::{join_array, join3};
use embassy_futures::yield_now;
use embassy_usb_driver::{
    Bus, Driver, EndpointAddress, EndpointConfig, EndpointError, EndpointIn, EndpointInterval,
    EndpointOut, EndpointType, Event,
};
use usb_function::{Effect, EndpointInfo, Speed, Status, TransferKind};

use crate::slot::{Slot, full_speed_limit};
use crate::{Answer, CONTROL_BYTES, Request, State};

/// The control endpoint's packet size: what USB 2.0 allows at every speed
/// the driver can come up at.
const CONTROL_MAX_PACKET: u16 = 64;

/// Drive `driver` for `state`'s [`Port`](crate::Port): take its endpoints,
/// start the bus, and move control requests and data until the program
/// stops polling. Never ends.
pub async fn run<'d, D: Driver<'d>, const N: usize, const B: usize>(
    mut driver: D,
    state: &State<N, B>,
) -> Infallible {
    let mut ins: [Option<D::EndpointIn>; N] = core::array::from_fn(|_| None);
    let mut outs: [Option<D::EndpointOut>; N] = core::array::from_fn(|_| None);
    for ((slot, endpoint_in), endpoint_out) in state.slots.iter().zip(&mut ins).zip(&mut outs) {
        let mut slot = slot.borrow_mut();
        let config = config(&slot.info);
        slot.allocated = if slot.info.is_in() {
            driver
                .alloc_endpoint_in(&config)
                .map(|endpoint| *endpoint_in = Some(endpoint))
                .is_ok()
        } else {
            driver
                .alloc_endpoint_out(&config)
                .map(|endpoint| *endpoint_out = Some(endpoint))
                .is_ok()
        };
    }
    let bus = driver.start(CONTROL_MAX_PACKET);

    let mut slots = state.slots.iter();
    let sends = ins.map(|endpoint| send(endpoint, slots.next()));
    let mut slots = state.slots.iter();
    let receives = outs.map(|endpoint| receive(endpoint, slots.next()));
    let (never, _, _) = join3(control(bus, state), join_array(sends), join_array(receives)).await;
    never
}

/// The driver's configuration for `info`, as the fastest speed has it.
fn config(info: &EndpointInfo) -> EndpointConfig {
    let kind = match info.kind {
        TransferKind::Bulk => EndpointType::Bulk,
        TransferKind::Interrupt => EndpointType::Interrupt,
        TransferKind::Isochronous => EndpointType::Isochronous,
    };
    // The DWC2 driver ignores the interval, so reading `bInterval` as at
    // high speed is harmless at full speed too.
    let interval =
        EndpointInterval::from_b_interval(embassy_usb_driver::Speed::High, kind, info.interval);
    let mut config = EndpointConfig::new(
        Some(EndpointAddress::from(info.address)),
        kind,
        info.max_packet,
        interval,
    );
    config.full_speed_max_packet_size = info.max_packet.min(full_speed_limit(info.kind));
    config
}

const fn speed(speed: embassy_usb_driver::Speed) -> Speed {
    match speed {
        embassy_usb_driver::Speed::Low | embassy_usb_driver::Speed::Full => Speed::Full,
        _ => Speed::High,
    }
}

// -- Control -------------------------------------------------------------

async fn control<BUS: Bus, const N: usize, const B: usize>(
    mut bus: BUS,
    state: &State<N, B>,
) -> Infallible {
    state.control.borrow_mut().max_packet = bus.control_max_packet_size();
    bus.enable().await;
    // A data stage's bytes, while the driver moves them.
    let mut bytes = [0; CONTROL_BYTES];
    loop {
        let event = bus.poll().await;
        match event {
            Event::Reset(at) => {
                for slot in &state.slots {
                    let mut slot = slot.borrow_mut();
                    slot.wanted = None;
                    slot.set_speed(speed(at));
                }
                reconcile(&mut bus, state, false).await;
                ask(state, Request::Reset(speed(at))).await;
            }
            Event::Setup(raw) => {
                ask(state, Request::Setup(raw)).await;
                let answer = answer(state).await;
                carry_out(&mut bus, state, answer, &mut bytes).await;
            }
            Event::PowerDetected => bus.enable().await,
            Event::PowerRemoved => bus.disable().await,
            // Suspend and resume: the function has nothing for them.
            _ => {}
        }
        // A driver can report these again at once; the next waits for the
        // next poll.
        if !matches!(event, Event::Setup(_) | Event::Reset(_)) {
            yield_now().await;
        }
    }
}

/// Leave `request` in the mailbox for [`Port::poll`](crate::Port::poll),
/// once the last one was taken.
async fn ask<const N: usize, const B: usize>(state: &State<N, B>, request: Request) {
    poll_fn(|_| {
        let mut mailbox = state.control.borrow_mut();
        if mailbox.request.is_some() {
            return Poll::Pending;
        }
        mailbox.request = Some(request);
        Poll::Ready(())
    })
    .await;
}

/// The function's answer to the last request.
async fn answer<const N: usize, const B: usize>(state: &State<N, B>) -> Answer {
    poll_fn(|_| {
        state
            .control
            .borrow_mut()
            .answer
            .take()
            .map_or(Poll::Pending, Poll::Ready)
    })
    .await
}

async fn carry_out<BUS: Bus, const N: usize, const B: usize>(
    bus: &mut BUS,
    state: &State<N, B>,
    answer: Answer,
    bytes: &mut [u8; CONTROL_BYTES],
) {
    match answer {
        Answer::In {
            length,
            zero_packet,
        } => {
            let data = bytes.get_mut(..length).unwrap_or_default();
            data.copy_from_slice(
                state
                    .control
                    .borrow()
                    .bytes
                    .get(..data.len())
                    .unwrap_or_default(),
            );
            // An error is a stage the host abandoned for a new request.
            let _abandoned = bus.control_data_in(data, zero_packet).await;
        }
        Answer::Out(length) => {
            let data = bytes.get_mut(..length).unwrap_or_default();
            let received = match bus.control_data_out(data).await {
                Ok(received) => received,
                // Longer than asked for.
                Err(EndpointError::BufferOverflow) => return bus.control_reject().await,
                // Abandoned for a new request: a stall now would hit that.
                Err(_) => return,
            };
            let data = data.get(..received).unwrap_or_default();
            if let Some(to) = state.control.borrow_mut().bytes.get_mut(..data.len()) {
                to.copy_from_slice(data);
            }
            ask(state, Request::OutData(data.len())).await;
            match self::answer(state).await {
                Answer::OutStatus(Status::Ack) => bus.control_accept().await,
                _ => bus.control_reject().await,
            }
        }
        Answer::Status(effect) => apply(bus, state, effect).await,
        Answer::Stall | Answer::OutStatus(_) => bus.control_reject().await,
    }
}

/// Do `effect`, then acknowledge the request.
async fn apply<BUS: Bus, const N: usize, const B: usize>(
    bus: &mut BUS,
    state: &State<N, B>,
    effect: Effect,
) {
    match effect {
        Effect::Address(address) => return bus.control_accept_set_address(address).await,
        Effect::Configure(_) => reconcile(bus, state, true).await,
        Effect::Interface { .. } => reconcile(bus, state, false).await,
        // The function has recorded the halt, so the request succeeds; the
        // controller is told only for an endpoint it has enabled: the
        // address is the host's, and the driver asserts on one it does not
        // have. One enabled later starts unhalted.
        Effect::Halt { endpoint, halted } => {
            if state.is_active(endpoint) {
                bus.endpoint_set_stalled(EndpointAddress::from(endpoint), halted)
                    .await;
            }
        }
        Effect::None => {}
    }
    bus.control_accept().await;
}

/// Enable in the controller what the function wants enabled, and disable
/// the rest. An endpoint that stays enabled is restarted (disabled, its
/// halt cleared, enabled again: a transfer under way is dropped and the
/// data toggle goes back to DATA0) when its setting changed, and for a new
/// configuration, `restart`, as USB 2.0 §9.1.1.5 has it.
///
/// Every endpoint is disabled first, then the pumps are polled once before
/// any is enabled again: the driver ends a transfer only when it finds its
/// endpoint disabled, so one disabled and enabled within a poll would go
/// on with the old setting's bytes.
async fn reconcile<BUS: Bus, const N: usize, const B: usize>(
    bus: &mut BUS,
    state: &State<N, B>,
    restart: bool,
) {
    let mut restarted = [false; N];
    for (slot, restarted) in state.slots.iter().zip(&mut restarted) {
        let (address, wanted, active) = {
            let slot = slot.borrow();
            (slot.info.address, slot.wanted, slot.active())
        };
        let kept = wanted.is_some() && active.is_some();
        *restarted = kept && (restart || wanted != active);
        if *restarted || (active.is_some() && wanted.is_none()) {
            bus.endpoint_set_enabled(EndpointAddress::from(address), false)
                .await;
            slot.borrow_mut().set_active(None);
        }
    }
    if restarted.contains(&true) {
        yield_now().await;
    }
    for (slot, restarted) in state.slots.iter().zip(restarted) {
        let (address, wanted, active) = {
            let slot = slot.borrow();
            (slot.info.address, slot.wanted, slot.active())
        };
        let address = EndpointAddress::from(address);
        if wanted.is_some() && active.is_none() {
            if restarted {
                bus.endpoint_set_stalled(address, false).await;
            }
            bus.endpoint_set_enabled(address, true).await;
        }
        slot.borrow_mut().set_active(wanted);
    }
}

// -- Data ----------------------------------------------------------------

/// Move an IN endpoint's transfers from its buffer to the driver.
async fn send<E: EndpointIn, const B: usize>(
    endpoint: Option<E>,
    slot: Option<&RefCell<Slot<B>>>,
) -> Infallible {
    match (endpoint, slot) {
        (Some(endpoint), Some(slot)) => send_through(endpoint, slot).await,
        // Not allocated: nothing to move.
        _ => pending().await,
    }
}

async fn send_through<E: EndpointIn, const B: usize>(
    mut endpoint: E,
    slot: &RefCell<Slot<B>>,
) -> Infallible {
    let mut bytes = [0; B];
    loop {
        let (length, zero_packet) = poll_fn(|_| {
            slot.borrow_mut()
                .take_in(&mut bytes)
                .map_or(Poll::Pending, Poll::Ready)
        })
        .await;
        let data = bytes.get(..length).unwrap_or_default();
        let result = endpoint.write_transfer(data, zero_packet).await;
        slot.borrow_mut().in_done();
        if result.is_err() {
            // Disabled under the transfer: what it carried is gone with the
            // setting it was for.
            yield_now().await;
        }
    }
}

/// Move an OUT endpoint's packets from the driver to its buffer.
async fn receive<E: EndpointOut, const B: usize>(
    endpoint: Option<E>,
    slot: Option<&RefCell<Slot<B>>>,
) -> Infallible {
    match (endpoint, slot) {
        (Some(endpoint), Some(slot)) => receive_through(endpoint, slot).await,
        _ => pending().await,
    }
}

async fn receive_through<E: EndpointOut, const B: usize>(
    mut endpoint: E,
    slot: &RefCell<Slot<B>>,
) -> Infallible {
    let mut bytes = [0; B];
    loop {
        let size = poll_fn(|_| slot.borrow().room().map_or(Poll::Pending, Poll::Ready)).await;
        let buffer = bytes.get_mut(..size.min(B)).unwrap_or_default();
        match endpoint.read_transfer(buffer).await {
            Ok(length) => {
                let kept = slot
                    .borrow_mut()
                    .received(buffer.get(..length).unwrap_or_default());
                // Empty or dropped packets can come as fast as the host
                // sends them: one each poll.
                if !kept {
                    yield_now().await;
                }
            }
            // Disabled, or a packet larger than the endpoint's: try again
            // on the next poll rather than spin in this one.
            Err(_) => yield_now().await,
        }
    }
}
