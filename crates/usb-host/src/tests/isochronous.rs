//! Isochronous endpoints on the xHCI, EHCI and DWC2 models: a headset's
//! microphone and earpiece, a packet each microframe each way. Every test
//! runs on each.

use std::string::String;
use std::vec;
use std::vec::Vec;

use super::model::{self, IsoTraffic, xhci::headset};
use crate::host::{
    Data, Endpoint, Error, Host, ISO_BYTES, ISO_INTERVAL_BYTES, Place, RootReset, Target,
};
use crate::uac::{self, Earphones};
use crate::usb::{DEVICE, Setup, Speed};
use crate::{Clock, MILLISECOND, Parts};

const MICROPHONE: Endpoint = Endpoint {
    number: 3,
    max_packet: 24,
    interval: 1,
};
const EARPIECE: Endpoint = Endpoint {
    number: 3,
    max_packet: 48,
    interval: 1,
};

/// A model of one controller with the headset, device 0, on root port 0.
trait Bench: Sized {
    type Hc: Host;
    /// Microframes from a packet queued to the soonest it can move, at
    /// most.
    const LEAD: usize;
    /// The model and the controller, started.
    fn start() -> (Self, Self::Hc);
    /// The model with `device` on root port 0, and the controller started.
    fn with(device: model::Device) -> (Self, Self::Hc);
    fn sleep(&self, nanos: u64);
    fn traffic(&self, endpoint: u8) -> IsoTraffic;
    fn set_short(&self, bytes: usize);
    fn violations(&self) -> Vec<String>;
    /// The model of the device on root port 0.
    fn device(&self) -> model::Device;
}

struct Xhci(model::xhci::Shared);

impl Xhci {
    /// The model with `device` on root port 0, and the controller started.
    fn started(device: model::Device) -> (Self, <Self as Bench>::Hc) {
        let shared = model::xhci::Xhci::new();
        let device = shared.borrow_mut().add(device);
        shared.borrow_mut().plug_root(0, device);
        let hc = crate::xhci::Controller::start(Parts {
            registers: model::xhci::Regs(shared.clone()),
            memory: model::xhci::Memory(shared.clone()),
            clock: model::xhci::Time(shared.clone()),
        })
        .map_err(|(error, _)| error)
        .expect("the controller starts");
        (Self(shared), hc)
    }
}

impl Bench for Xhci {
    fn with(device: model::Device) -> (Self, Self::Hc) {
        Self::started(device)
    }

    type Hc = crate::xhci::Controller<model::xhci::Regs, model::xhci::Memory, model::xhci::Time>;
    const LEAD: usize = 1;

    fn start() -> (Self, Self::Hc) {
        Self::with(headset())
    }
    fn sleep(&self, nanos: u64) {
        model::xhci::Time(self.0.clone()).sleep_nanos(nanos);
    }

    fn traffic(&self, endpoint: u8) -> IsoTraffic {
        let model = self.0.borrow();
        model.iso.get(&(0, endpoint)).cloned().unwrap_or_default()
    }

    fn set_short(&self, bytes: usize) {
        self.0.borrow_mut().iso_short = bytes;
    }

    fn violations(&self) -> Vec<String> {
        self.0.borrow().violations.clone()
    }

    fn device(&self) -> model::Device {
        self.0.borrow().world.devices[0].clone()
    }
}

struct Ehci(model::Shared);

impl Ehci {
    /// The model with `device` on root port 0, and the controller started.
    fn started(device: model::Device) -> (Self, <Self as Bench>::Hc) {
        let shared = model::Model::new();
        let device = shared.borrow_mut().add(device);
        shared.borrow_mut().plug_root(0, device);
        let hc = crate::ehci::Controller::start(Parts {
            registers: model::Regs(shared.clone()),
            memory: model::Memory(shared.clone()),
            clock: model::Time(shared.clone()),
        })
        .map_err(|(error, _)| error)
        .expect("the controller starts");
        (Self(shared), hc)
    }
}

impl Bench for Ehci {
    fn with(device: model::Device) -> (Self, Self::Hc) {
        Self::started(device)
    }

    type Hc = crate::ehci::Controller<model::Regs, model::Memory, model::Time>;
    /// The model's threshold of two microframes, a frame, and up to a
    /// frame more for where in its frame the controller is.
    const LEAD: usize = 2 + 8 + 8;

    fn start() -> (Self, Self::Hc) {
        Self::with(headset())
    }

    fn sleep(&self, nanos: u64) {
        model::Time(self.0.clone()).sleep_nanos(nanos);
    }

    fn traffic(&self, endpoint: u8) -> IsoTraffic {
        let model = self.0.borrow();
        model.iso.get(&(0, endpoint)).cloned().unwrap_or_default()
    }

    fn set_short(&self, bytes: usize) {
        self.0.borrow_mut().iso_short = bytes;
    }

    fn violations(&self) -> Vec<String> {
        self.0.borrow().violations.clone()
    }

    fn device(&self) -> model::Device {
        self.0.borrow().devices[0].clone()
    }
}

/// The model with the headset on root port 0, and the controller with the
/// headset addressed and configured.
fn board<B: Bench>() -> (B, B::Hc, Target) {
    let (bench, mut hc, mut target) = plugged::<B>();
    let mut bytes = [0; 8];
    let _ = hc
        .control(
            &target,
            &Setup::get_descriptor(DEVICE, 0, 0, 8),
            Data::In(&mut bytes),
        )
        .expect("the descriptor's start");
    hc.assign(&mut target, 1, 64).expect("addressed");
    let _ = hc
        .control(&target, &Setup::set_configuration(1), Data::None)
        .expect("configured");
    (bench, hc, target)
}

/// `n`, then bytes counting from it: what the model's IN endpoint sends as
/// its packet `n`.
fn packet(n: usize, length: usize) -> Vec<u8> {
    (0..length).map(|at| ((n + at) % 251) as u8).collect()
}

/// Let `n` milliseconds pass, one at a time, taking the controller's
/// events after each.
fn milliseconds<B: Bench>(bench: &B, hc: &mut B::Hc, n: usize) {
    for _ in 0..n {
        bench.sleep(MILLISECOND);
        hc.service(|_| {}).expect("the controller runs");
    }
}

fn no_violations<B: Bench>(bench: &B) {
    let violations = bench.violations();
    assert!(violations.is_empty(), "{violations:#?}");
}

fn received<B: Bench>(bench: &B) -> Vec<Vec<u8>> {
    bench.traffic(0x03).received
}

fn dry<B: Bench>(bench: &B, endpoint: u8) -> u32 {
    bench.traffic(endpoint).dry
}

/// Read every packet the microphone has waiting.
fn read_all(hc: &mut impl Host, iso: usize) -> Vec<Vec<u8>> {
    let mut packets = Vec::new();
    let mut bytes = [0; ISO_INTERVAL_BYTES];
    while let Some(length) = hc.iso_read(iso, &mut bytes) {
        packets.push(bytes[..length].to_vec());
    }
    packets
}

/// Whether `count` is one a microframe for `microframes`, less what the
/// controller's lead takes from the start.
fn about<B: Bench>(count: usize, microframes: usize) -> bool {
    (microframes - B::LEAD..=microframes + 1).contains(&count)
}

fn both_streams_move_a_packet_each_microframe<B: Bench>() {
    let (bench, mut hc, target) = board::<B>();
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    let (mut sent, mut heard) = (0, Vec::new());
    for _ in 0..20 {
        while hc.iso_room(earpiece) > 0 {
            assert!(hc.iso_write(earpiece, &packet(sent, 24)), "taken");
            sent += 1;
        }
        milliseconds(&bench, &mut hc, 1);
        heard.extend(read_all(&mut hc, microphone));
    }
    let got = received(&bench);
    assert!(
        about::<B>(got.len(), 160),
        "one OUT packet a microframe for 20 ms: {}",
        got.len()
    );
    assert!(
        got.iter().enumerate().all(|(n, p)| *p == packet(n, 24)),
        "in order, whole"
    );
    assert!(
        about::<B>(heard.len(), 160),
        "one IN packet a microframe: {}",
        heard.len()
    );
    assert!(
        heard.iter().enumerate().all(|(n, p)| *p == packet(n, 24)),
        "in order, whole"
    );
    assert_eq!(hc.iso_missed(microphone), 0, "nothing missed in");
    assert_eq!(hc.iso_missed(earpiece), 0, "nothing missed out");
    assert_eq!(dry(&bench, 0x83) + dry(&bench, 0x03), 0);
    no_violations(&bench);
}

fn an_earpiece_that_runs_dry_waits_for_its_next_packet<B: Bench>() {
    let (bench, mut hc, target) = board::<B>();
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    for n in 0..4 {
        assert!(hc.iso_write(earpiece, &packet(n, 24)), "taken");
    }
    milliseconds(&bench, &mut hc, 4);
    assert_eq!(received(&bench).len(), 4, "the four went");
    assert_eq!(dry(&bench, 0x03), 1, "then it waited, once");
    assert_eq!(hc.iso_missed(earpiece), 1, "counted once");
    assert_eq!(hc.iso_queued(earpiece), 0, "nothing left queued");
    for n in 4..12 {
        assert!(hc.iso_write(earpiece, &packet(n, 24)), "taken");
    }
    milliseconds(&bench, &mut hc, 4);
    let got = received(&bench);
    assert_eq!(got.len(), 12, "and went on with the next");
    assert!(got.iter().enumerate().all(|(n, p)| *p == packet(n, 24)));
    no_violations(&bench);
}

fn a_writer_that_fills_the_queue_finds_room_after_each_service<B: Bench>() {
    // As a program that writes while there is room, then services.
    let (bench, mut hc, target) = board::<B>();
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    let mut sent = 0;
    for _ in 0..100 {
        while hc.iso_room(earpiece) > 0 {
            assert!(hc.iso_write(earpiece, &packet(sent, 24)), "room, so taken");
            sent += 1;
        }
        milliseconds(&bench, &mut hc, 1);
    }
    let got = received(&bench);
    // All but the last millisecond or so, which may still be queued.
    assert!(
        got.len() >= 98 * 8,
        "a packet each microframe: {}",
        got.len()
    );
    assert!(got.iter().enumerate().all(|(n, p)| *p == packet(n, 24)));
    assert!(hc.iso_missed(earpiece) <= 1, "{}", hc.iso_missed(earpiece));
    no_violations(&bench);
}

fn both_streams_ride_out_10_ms_without_the_processor<B: Bench>() {
    // As when the program spends that long reading the SD card.
    let (bench, mut hc, target) = board::<B>();
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    let mut sent = 0;
    while sent < 96 && hc.iso_write(earpiece, &packet(sent, 24)) {
        sent += 1;
    }
    assert_eq!(sent, 96, "12 ms of earpiece packets queued");
    bench.sleep(10 * MILLISECOND);
    hc.service(|_| {}).expect("the controller runs");
    let heard = read_all(&mut hc, microphone);
    assert!(
        about::<B>(heard.len(), 80),
        "every microphone packet of the 10 ms: {}",
        heard.len()
    );
    assert!(
        heard.iter().enumerate().all(|(n, p)| *p == packet(n, 24)),
        "in order, whole"
    );
    assert!(
        about::<B>(received(&bench).len(), 80),
        "an earpiece packet each microframe"
    );
    assert_eq!(hc.iso_missed(microphone), 0, "nothing missed in");
    assert_eq!(hc.iso_missed(earpiece), 0, "nothing missed out");
    assert_eq!(dry(&bench, 0x83) + dry(&bench, 0x03), 0);
    no_violations(&bench);
}

fn a_reader_that_falls_behind_loses_the_oldest_packets_not_the_stream<B: Bench>() {
    let (bench, mut hc, target) = board::<B>();
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    milliseconds(&bench, &mut hc, 30);
    let heard = read_all(&mut hc, microphone);
    let sent = bench.traffic(0x83).sent;
    assert_eq!(heard.len(), 128, "16 ms kept");
    let first = sent - 128;
    assert!(
        heard
            .iter()
            .enumerate()
            .all(|(n, p)| *p == packet(first + n, 24)),
        "the newest, in order"
    );
    assert_eq!(hc.iso_missed(microphone), first as u32, "the rest counted");
    assert_eq!(dry(&bench, 0x83), 0, "requests stayed queued");
    no_violations(&bench);
}

fn a_short_packet_comes_with_its_length<B: Bench>() {
    let (bench, mut hc, target) = board::<B>();
    bench.set_short(4);
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    milliseconds(&bench, &mut hc, 4);
    let heard = read_all(&mut hc, microphone);
    assert!(!heard.is_empty(), "packets came");
    assert!(heard.iter().all(|p| p.len() == 20), "20 bytes each");
    assert_eq!(hc.iso_missed(microphone), 0);
    no_violations(&bench);
}

fn an_endpoint_closed_and_opened_again_streams_again<B: Bench>() {
    let (bench, mut hc, target) = board::<B>();
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    assert!(hc.iso_write(earpiece, &packet(0, 24)));
    milliseconds(&bench, &mut hc, 4);
    hc.close_iso(earpiece);
    assert!(!hc.iso_write(earpiece, &packet(1, 24)), "closed");
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT again");
    assert!(hc.iso_write(earpiece, &packet(1, 24)));
    milliseconds(&bench, &mut hc, 4);
    assert_eq!(received(&bench).len(), 2, "one each time");
    no_violations(&bench);
}

fn an_endpoint_closed_with_packets_queued_leaves_nothing_behind<B: Bench>() {
    let (bench, mut hc, target) = board::<B>();
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    for n in 0..64 {
        assert!(hc.iso_write(earpiece, &packet(n, 24)));
    }
    hc.close_iso(earpiece);
    let before = received(&bench).len();
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    // Past the frame list's second round, where a link left behind would
    // run again.
    let mut heard = 0;
    for _ in 0..1100 {
        milliseconds(&bench, &mut hc, 1);
        heard += read_all(&mut hc, microphone).len();
    }
    assert_eq!(received(&bench).len(), before, "nothing more went out");
    assert!(about::<B>(heard, 8800), "IN went on: {heard}");
    assert_eq!(hc.iso_missed(microphone), 0);
    no_violations(&bench);
}

fn an_earpiece_idle_for_3_seconds_plays_again_at_once<B: Bench>() {
    // Past the 2.048 s round of EHCI's microframe counter.
    let (bench, mut hc, target) = board::<B>();
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    for n in 0..8 {
        assert!(hc.iso_write(earpiece, &packet(n, 24)));
    }
    milliseconds(&bench, &mut hc, 4);
    bench.sleep(3000 * MILLISECOND);
    hc.service(|_| {}).expect("the controller runs");
    for n in 8..16 {
        assert!(hc.iso_write(earpiece, &packet(n, 24)));
    }
    milliseconds(&bench, &mut hc, 4);
    let got = received(&bench);
    assert_eq!(got.len(), 16, "all of them, the second eight at once");
    assert!(got.iter().enumerate().all(|(n, p)| *p == packet(n, 24)));
    assert_eq!(hc.iso_missed(earpiece), 2, "each time it ran dry, once");
    no_violations(&bench);
}

fn an_earpiece_every_4_ms_gets_one_packet_each_4_ms_in_order<B: Bench>() {
    let (bench, mut hc, target) = board::<B>();
    let slow = Endpoint {
        interval: 6,
        ..EARPIECE
    };
    let earpiece = hc.open_iso(&target, &slow, false).expect("OUT");
    let mut sent = 0;
    for _ in 0..200 {
        while hc.iso_room(earpiece) > 0 {
            assert!(hc.iso_write(earpiece, &packet(sent, 24)), "taken");
            sent += 1;
        }
        milliseconds(&bench, &mut hc, 1);
    }
    let got = received(&bench);
    assert!(
        (49..=51).contains(&got.len()),
        "one each 4 ms: {}",
        got.len()
    );
    assert!(
        got.iter().enumerate().all(|(n, p)| *p == packet(n, 24)),
        "in order"
    );
    assert_eq!(hc.iso_missed(earpiece), 0);
}

fn both_streams_go_on_after_1_5_seconds_away<B: Bench>() {
    // Over the 1.024 s the EHCI frame list takes to come round, and under
    // the 2.048 s of its microframe counter.
    let (bench, mut hc, target) = board::<B>();
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    let mut sent = 0;
    while hc.iso_write(earpiece, &packet(sent, 24)) {
        sent += 1;
    }
    bench.sleep(1500 * MILLISECOND);
    hc.service(|_| {}).expect("the controller runs");
    let _ = read_all(&mut hc, microphone);
    let (before, mut heard) = (received(&bench).len(), 0);
    for _ in 0..20 {
        while hc.iso_room(earpiece) > 0 {
            assert!(hc.iso_write(earpiece, &packet(sent, 24)), "taken");
            sent += 1;
        }
        milliseconds(&bench, &mut hc, 1);
        heard += read_all(&mut hc, microphone).len();
    }
    let after = received(&bench).len() - before;
    assert!(
        about::<B>(after, 160),
        "the earpiece went on at once: {after}"
    );
    assert!(about::<B>(heard, 160), "and the microphone: {heard}");
    no_violations(&bench);
}

fn packets_too_large_or_the_wrong_way_are_refused<B: Bench>() {
    let (bench, mut hc, target) = board::<B>();
    let big = Endpoint {
        max_packet: ISO_BYTES as u16 + 1,
        ..EARPIECE
    };
    assert!(hc.open_iso(&target, &big, false).is_err(), "too large");
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    assert!(!hc.iso_write(microphone, &[0; 24]), "not OUT");
    assert!(!hc.iso_write(earpiece, &[0; 49]), "past its packet");
    let mut bytes = [0; ISO_BYTES];
    assert_eq!(hc.iso_read(earpiece, &mut bytes), None, "not IN");
    no_violations(&bench);
}

struct Dwc2(model::dwc2::Shared);

type Dwc2Hc = crate::dwc2::Controller<
    model::dwc2::Regs<model::dwc2::Dwc2>,
    model::dwc2::Memory<model::dwc2::Dwc2>,
    model::dwc2::Time<model::dwc2::Dwc2>,
>;

impl Dwc2 {
    /// The model with `device` on its root port, and the controller
    /// started.
    fn started(device: model::Device) -> (Self, Dwc2Hc) {
        Self::with_memory(device, crate::dwc2::AREA_BYTES)
    }

    /// As [`Dwc2::started`], with `bytes` of memory.
    fn with_memory(device: model::Device, bytes: usize) -> (Self, Dwc2Hc) {
        let shared = model::dwc2::Dwc2::new();
        shared.borrow_mut().area.memory.truncate(bytes);
        let device = shared.borrow_mut().add(device);
        shared.borrow_mut().plug(device);
        let hc = crate::dwc2::Controller::start(Parts {
            registers: model::dwc2::Regs(shared.clone()),
            memory: model::dwc2::Memory(shared.clone()),
            clock: model::dwc2::Time(shared.clone()),
        })
        .map_err(|(error, _)| error)
        .expect("the controller starts");
        (Self(shared), hc)
    }
}

impl Bench for Dwc2 {
    fn with(device: model::Device) -> (Self, Self::Hc) {
        Self::started(device)
    }

    type Hc = Dwc2Hc;
    /// Four microframes ahead of the one it is in, and the one it is in.
    const LEAD: usize = 5;

    fn start() -> (Self, Self::Hc) {
        Self::with(headset())
    }

    fn sleep(&self, nanos: u64) {
        model::dwc2::Time(self.0.clone()).sleep_nanos(nanos);
    }

    fn traffic(&self, endpoint: u8) -> IsoTraffic {
        let model = self.0.borrow();
        model.iso.get(&(0, endpoint)).cloned().unwrap_or_default()
    }

    fn set_short(&self, bytes: usize) {
        self.0.borrow_mut().iso_short = bytes;
    }

    fn violations(&self) -> Vec<String> {
        self.0.borrow().violations.clone()
    }

    fn device(&self) -> model::Device {
        self.0.borrow().world.devices[0].clone()
    }
}

/// Every test above, as a test on one controller.
/// The model with the headset on root port 0, and the controller with it
/// opened there, not yet addressed.
fn plugged<B: Bench>() -> (B, B::Hc, Target) {
    let (bench, mut hc) = B::start();
    let target = opened(&mut hc);
    (bench, hc, target)
}

/// The high-speed device on root port 0, reset and opened.
fn opened(hc: &mut impl Host) -> Target {
    opened_at(hc, Speed::High)
}

/// The device of `speed` on root port 0, reset and opened.
fn opened_at(hc: &mut impl Host, speed: Speed) -> Target {
    assert_eq!(hc.reset_root_port(0), RootReset::Ready(speed));
    let place = Place {
        root_port: 0,
        route: 0,
        speed,
        translator: None,
    };
    hc.open(&place).expect("a slot")
}

/// The requests after configuring: `bmRequestType`, `bRequest`, `wValue`,
/// `wIndex`.
fn requests_after_configuring(headset: &model::Device) -> Vec<(u8, u8, u16, u16)> {
    let configured = headset
        .setups
        .iter()
        .position(|setup| setup[..2] == [0, 9])
        .expect("configured");
    headset.setups[configured + 1..]
        .iter()
        .map(|setup| {
            (
                setup[0],
                setup[1],
                u16::from_le_bytes([setup[2], setup[3]]),
                u16::from_le_bytes([setup[4], setup[5]]),
            )
        })
        .collect()
}

fn the_earphones_open_stream_and_stop<B: Bench>() {
    let (bench, mut hc, target) = plugged::<B>();
    let mut earphones = Earphones::enumerate(&mut hc, target, 1).expect("earphones");
    assert_eq!(bench.device().configured, 1);
    assert_eq!(earphones.microphone.endpoint(), MICROPHONE);
    assert_eq!(earphones.earpiece.endpoint(), EARPIECE);

    let (microphone, earpiece) = earphones.open(&mut hc, 48_000).expect("open");
    assert_eq!(
        earphones.open(&mut hc, 48_000),
        Ok((microphone, earpiece)),
        "once"
    );
    let headset = bench.device();
    assert_eq!(
        requests_after_configuring(&headset),
        [
            (0x21, 1, 0x0100, 0x0100),
            (0x21, 1, 0x0100, 0x0400),
            (0x21, 1, 0x0100, 0x0200),
            (0x21, 1, 0x0100, 0x0700),
            (0x01, 11, 1, 1),
            (0x01, 11, 1, 2),
        ]
    );
    let rate = 48_000_u32.to_le_bytes().to_vec();
    assert_eq!(
        headset.outputs,
        [
            (1, 0x0100, rate.clone()),
            (4, 0x0100, vec![0]),
            (2, 0x0100, rate),
            (7, 0x0100, vec![0]),
        ],
        "both clocks at 48 kHz, both units unmuted"
    );

    for n in 0..B::LEAD + 16 {
        assert!(hc.iso_write(earpiece, &packet(n, 48)));
    }
    milliseconds(&bench, &mut hc, 4);
    assert!(!received(&bench).is_empty(), "the earpiece plays");
    assert!(
        !read_all(&mut hc, microphone).is_empty(),
        "the microphone hears"
    );

    earphones.release(&mut hc);
    let after = requests_after_configuring(&bench.device());
    assert_eq!(
        after[after.len() - 2..],
        [(0x01, 11, 0, 1), (0x01, 11, 0, 2)]
    );
    no_violations(&bench);
}

macro_rules! on {
    ($controller:ident, $bench:ty) => {
        mod $controller {
            use super::*;

            #[test]
            fn the_earphones_open_stream_and_stop() {
                super::the_earphones_open_stream_and_stop::<$bench>();
            }

            #[test]
            fn both_streams_move_a_packet_each_microframe() {
                super::both_streams_move_a_packet_each_microframe::<$bench>();
            }

            #[test]
            fn an_earpiece_that_runs_dry_waits_for_its_next_packet() {
                super::an_earpiece_that_runs_dry_waits_for_its_next_packet::<$bench>();
            }

            #[test]
            fn a_writer_that_fills_the_queue_finds_room_after_each_service() {
                super::a_writer_that_fills_the_queue_finds_room_after_each_service::<$bench>();
            }

            #[test]
            fn both_streams_ride_out_10_ms_without_the_processor() {
                super::both_streams_ride_out_10_ms_without_the_processor::<$bench>();
            }

            #[test]
            fn a_reader_that_falls_behind_loses_the_oldest_packets_not_the_stream() {
                super::a_reader_that_falls_behind_loses_the_oldest_packets_not_the_stream::<$bench>(
                );
            }

            #[test]
            fn a_short_packet_comes_with_its_length() {
                super::a_short_packet_comes_with_its_length::<$bench>();
            }

            #[test]
            fn an_endpoint_closed_and_opened_again_streams_again() {
                super::an_endpoint_closed_and_opened_again_streams_again::<$bench>();
            }

            #[test]
            fn an_endpoint_closed_with_packets_queued_leaves_nothing_behind() {
                super::an_endpoint_closed_with_packets_queued_leaves_nothing_behind::<$bench>();
            }

            #[test]
            fn an_earpiece_idle_for_3_seconds_plays_again_at_once() {
                super::an_earpiece_idle_for_3_seconds_plays_again_at_once::<$bench>();
            }

            #[test]
            fn an_earpiece_every_4_ms_gets_one_packet_each_4_ms_in_order() {
                super::an_earpiece_every_4_ms_gets_one_packet_each_4_ms_in_order::<$bench>();
            }

            #[test]
            fn both_streams_go_on_after_1_5_seconds_away() {
                super::both_streams_go_on_after_1_5_seconds_away::<$bench>();
            }

            #[test]
            fn packets_too_large_or_the_wrong_way_are_refused() {
                super::packets_too_large_or_the_wrong_way_are_refused::<$bench>();
            }
        }
    };
}

on!(xhci, Xhci);
on!(ehci, Ehci);
on!(dwc2, Dwc2);

#[test]
fn ehci_refuses_a_full_speed_isochronous_endpoint() {
    let (_, mut hc, mut target) = board::<Ehci>();
    target.speed = Speed::Full;
    assert_eq!(
        hc.open_iso(&target, &EARPIECE, false),
        Err(Error::Unsupported)
    );
}

#[test]
fn ehci_counts_packets_the_controller_missed_and_never_moves_them_late() {
    let (bench, mut hc, target) = board::<Ehci>();
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    milliseconds(&bench, &mut hc, 4);
    bench.0.borrow_mut().iso_skip = 3;
    let mut heard = read_all(&mut hc, microphone);
    // Past the frame list's round, where one left active would move.
    for _ in 0..1100 {
        milliseconds(&bench, &mut hc, 1);
        heard.extend(read_all(&mut hc, microphone));
    }
    assert_eq!(hc.iso_missed(microphone), 3, "the three missed");
    assert_eq!(heard.len(), bench.traffic(0x83).sent, "every one that came");
    assert!(
        heard.iter().enumerate().all(|(n, p)| *p == packet(n, 24)),
        "in order, none twice"
    );
    no_violations(&bench);
}

#[test]
fn dwc2_counts_packets_the_controller_missed_and_never_moves_them_late() {
    let (bench, mut hc, target) = board::<Dwc2>();
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    milliseconds(&bench, &mut hc, 4);
    bench.0.borrow_mut().iso_skip = 3;
    let mut heard = read_all(&mut hc, microphone);
    // Past a few rounds of the list, where one left active would move.
    for _ in 0..200 {
        milliseconds(&bench, &mut hc, 1);
        heard.extend(read_all(&mut hc, microphone));
    }
    assert_eq!(hc.iso_missed(microphone), 3, "the three missed");
    assert_eq!(heard.len(), bench.traffic(0x83).sent, "every one that came");
    assert!(
        heard.iter().enumerate().all(|(n, p)| *p == packet(n, 24)),
        "in order, none twice"
    );
    no_violations(&bench);
}

#[test]
fn dwc2_never_puts_out_a_descriptor_the_core_may_be_reading() {
    // A descriptor the core passed over, and the reader away about one
    // round of the list, at each microframe around it: it comes round as
    // the reader returns.
    for extra in 0..24 {
        let (bench, mut hc, target) = board::<Dwc2>();
        let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
        milliseconds(&bench, &mut hc, 2);
        let _ = read_all(&mut hc, microphone);
        bench.0.borrow_mut().iso_skip = 1;
        bench.sleep(31 * MILLISECOND + extra * MILLISECOND / 8);
        let _ = read_all(&mut hc, microphone);
        milliseconds(&bench, &mut hc, 2);
        no_violations(&bench);
    }
}

#[test]
fn dwc2_takes_no_packet_for_missed_on_one_frame_number_read_ahead() {
    // As the ESP32-P4's core now and then reads HFNUM two microframes
    // ahead, once.
    let (bench, mut hc, target) = board::<Dwc2>();
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    let mut sent = 0;
    milliseconds(&bench, &mut hc, 2);
    bench.0.borrow().hfnum_jumps.set(20);
    for _ in 0..100 {
        while hc.iso_room(earpiece) > 0 {
            assert!(hc.iso_write(earpiece, &packet(sent, 24)), "taken");
            sent += 1;
        }
        let _ = read_all(&mut hc, microphone);
        // A microframe more than a millisecond, so the reads come in every
        // microframe of a frame in turn.
        bench.sleep(MILLISECOND * 9 / 8);
        hc.service(|_| {}).expect("the controller runs");
    }
    assert_eq!(bench.0.borrow().hfnum_jumps.get(), 0, "every jump read");
    assert_eq!(hc.iso_missed(microphone), 0);
    assert_eq!(hc.iso_missed(earpiece), 0);
    no_violations(&bench);
}

#[test]
fn dwc2_starts_a_stream_again_after_the_core_halts_it() {
    let (bench, mut hc, target) = board::<Dwc2>();
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    milliseconds(&bench, &mut hc, 2);
    bench.0.borrow_mut().iso_babble = 1;
    let _ = read_all(&mut hc, microphone);
    let mut heard = 0;
    for _ in 0..10 {
        milliseconds(&bench, &mut hc, 1);
        heard += read_all(&mut hc, microphone).len();
    }
    assert!(heard >= 60, "streaming again: {heard}");
    assert!(hc.iso_missed(microphone) > 0, "what the halt lost, counted");
    let channel = 1 + crate::dwc2::MAX_PIPES + microphone;
    assert_eq!(bench.0.borrow().interrupts(channel), 0, "acknowledged");
    no_violations(&bench);
}

#[test]
fn dwc2_gets_the_pages_back_of_a_channel_that_halts_late() {
    let mut camera = model::xhci::camera(0, 0);
    camera.video = None;
    // The base and 129 pages: one wide endpoint's 128, and not the two a
    // second needs.
    let (bench, mut hc) = Dwc2::with_memory(camera, crate::dwc2::BASE_AREA_BYTES + 129 * 4096);
    let mut target = opened(&mut hc);
    hc.assign(&mut target, 1, 64).expect("addressed");
    let wide = Endpoint {
        number: 2,
        max_packet: 1024 | (2 << 11),
        interval: 1,
    };
    let iso = hc.open_iso(&target, &wide, true).expect("open");
    bench.0.borrow_mut().wedged = true;
    hc.close_iso(iso);
    assert_eq!(
        hc.open_iso(&target, &wide, true).map(|_| ()),
        Err(Error::Memory),
        "its pages kept while it may still write them"
    );
    bench.0.borrow_mut().wedged = false;
    milliseconds(&bench, &mut hc, 1);
    let again = hc.open_iso(&target, &wide, true);
    assert!(again.is_ok(), "the pages came back: {again:?}");
}

/// The sound card plugged into the DWC2 model, enumerated, with `stalls`
/// the requests it stalls.
fn sound_card(stalls: &[(u8, u8)]) -> (Dwc2, Dwc2Hc, Earphones) {
    let mut card = model::sound_card();
    card.stall = stalls.to_vec();
    let (bench, mut hc) = Dwc2::with(card);
    let target = opened_at(&mut hc, Speed::Full);
    let card = Earphones::enumerate(&mut hc, target, 1).expect("a card");
    (bench, hc, card)
}

#[test]
fn dwc2_plays_and_records_through_a_full_speed_audio_1_0_card() {
    let (bench, mut hc, mut card) = sound_card(&[]);
    assert_eq!(card.frames_each_interval(48_000), (48, 48));
    let (microphone, earpiece) = card.open(&mut hc, 48_000).expect("open");
    let device = bench.device();
    assert_eq!(
        requests_after_configuring(&device),
        [
            (0x22, 1, 0x0100, 0x0086),
            (0x21, 1, 0x0100, 0x0500),
            (0x22, 1, 0x0100, 0x0005),
            (0x21, 1, 0x0100, 0x0600),
            (0x01, 11, 1, 2),
            (0x01, 11, 1, 1),
        ]
    );
    let rate = vec![0x80, 0xBB, 0x00];
    assert_eq!(
        device.outputs,
        [
            (0x86, 0x0100, rate.clone()),
            (5, 0x0100, vec![0]),
            (0x05, 0x0100, rate),
            (6, 0x0100, vec![0]),
        ],
        "both endpoints at 48 kHz in 3 bytes, both units unmuted"
    );

    for n in 0..8 {
        assert!(hc.iso_write(earpiece, &packet(n, 192)));
    }
    milliseconds(&bench, &mut hc, 10);
    assert!(!bench.traffic(0x05).received.is_empty(), "the card plays");
    assert!(!read_all(&mut hc, microphone).is_empty(), "the card hears");
    card.release(&mut hc);
    no_violations(&bench);
}

#[test]
fn an_audio_1_0_card_that_stalls_the_rate_runs_at_its_own() {
    let (_, mut hc, mut card) = sound_card(&[(0x22, 1)]);
    assert!(card.open(&mut hc, 48_000).is_ok());
}

#[test]
fn dwc2_moves_a_full_speed_headset_s_packets_a_frame_each_way() {
    let (bench, mut hc) = Dwc2::with(model::ohci::headset());
    let mut target = opened_at(&mut hc, Speed::Full);
    hc.assign(&mut target, 1, 64).expect("addressed");
    let stream = Endpoint {
        max_packet: 192,
        ..MICROPHONE
    };
    let microphone = hc.open_iso(&target, &stream, true).expect("IN");
    let earpiece = hc.open_iso(&target, &stream, false).expect("OUT");
    let (mut sent, mut heard) = (0, Vec::new());
    for _ in 0..40 {
        while hc.iso_room(earpiece) > 0 {
            assert!(hc.iso_write(earpiece, &packet(sent, 192)), "taken");
            sent += 1;
        }
        milliseconds(&bench, &mut hc, 1);
        heard.extend(read_all(&mut hc, microphone));
    }
    let got = received(&bench);
    assert!((37..=40).contains(&got.len()), "one a frame: {}", got.len());
    assert!(got.iter().enumerate().all(|(n, p)| *p == packet(n, 192)));
    assert!(
        (37..=40).contains(&heard.len()),
        "one a frame: {}",
        heard.len()
    );
    assert!(heard.iter().enumerate().all(|(n, p)| *p == packet(n, 192)));
    assert_eq!(hc.iso_missed(microphone) + hc.iso_missed(earpiece), 0);
    no_violations(&bench);
}

#[test]
fn dwc2_refuses_what_it_cannot_move() {
    let (_bench, mut hc, mut target) = board::<Dwc2>();
    let wide_out = Endpoint {
        max_packet: 1024 | (2 << 11),
        ..EARPIECE
    };
    assert_eq!(
        hc.open_iso(&target, &wide_out, false),
        Err(Error::TooLong),
        "past the periodic FIFO"
    );
    let _first = hc.open_iso(&target, &MICROPHONE, true).expect("one");
    let _second = hc.open_iso(&target, &EARPIECE, false).expect("two");
    assert_eq!(
        hc.open_iso(&target, &MICROPHONE, true),
        Err(Error::NoPipe),
        "past MAX_ISOS"
    );
    target.speed = Speed::Low;
    hc.close_iso(0);
    assert_eq!(
        hc.open_iso(&target, &MICROPHONE, true),
        Err(Error::Unsupported)
    );
    target.speed = Speed::Full;
    assert_eq!(
        hc.open_iso(&target, &wide_out, true),
        Err(Error::TooLong),
        "three transactions at full speed"
    );
    target.translator = Some((1, 1));
    assert_eq!(
        hc.open_iso(&target, &MICROPHONE, true),
        Err(Error::Unsupported),
        "a split"
    );
}

#[test]
fn dwc2_shares_its_pool_and_gets_its_pages_back() {
    let mut camera = model::xhci::camera(0, 0);
    camera.video = None;
    // The base and 200 pages of pool.
    let (bench, mut hc) = Dwc2::with_memory(camera, crate::dwc2::BASE_AREA_BYTES + 200 * 4096);
    let mut target = opened(&mut hc);
    hc.assign(&mut target, 1, 64).expect("addressed");
    let wide = Endpoint {
        number: 2,
        max_packet: 1024 | (2 << 11),
        interval: 1,
    };
    let first = hc.open_iso(&target, &wide, true).expect("128 pages");
    // 72 pages left: 36 queued.
    let second = hc.open_iso(&target, &wide, true).expect("the rest");
    hc.close_iso(first);
    let mut bytes = [0; ISO_INTERVAL_BYTES];
    milliseconds(&bench, &mut hc, 20);
    let mut kept = 0;
    while hc.iso_read(second, &mut bytes).is_some() {
        kept += 1;
    }
    assert_eq!(kept, 36, "half of 72 buffers held");
    hc.close_iso(second);
    assert!(hc.open_iso(&target, &wide, true).is_ok(), "pages back");
    no_violations(&bench);
}

#[test]
fn dwc2_with_no_pool_opens_no_isochronous_endpoint() {
    let (_bench, mut hc) = Dwc2::with_memory(headset(), crate::dwc2::BASE_AREA_BYTES);
    let target = opened(&mut hc);
    assert_eq!(hc.open_iso(&target, &MICROPHONE, true), Err(Error::Memory));
}

#[test]
fn dwc2_closing_takes_the_channel_out_of_the_frames_and_halts_it() {
    let (bench, mut hc, target) = board::<Dwc2>();
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    milliseconds(&bench, &mut hc, 2);
    let channel = 1 + crate::dwc2::MAX_PIPES + microphone;
    assert!(bench.0.borrow().running(channel));
    hc.close_iso(microphone);
    assert!(!bench.0.borrow().running(channel), "halted");
    assert!(
        bench
            .0
            .borrow()
            .frame_list()
            .iter()
            .all(|entry| entry & (1 << channel) == 0),
        "out of every frame"
    );
    let sent = bench.traffic(0x83).sent;
    milliseconds(&bench, &mut hc, 40);
    assert_eq!(bench.traffic(0x83).sent, sent, "nothing more moved");
    no_violations(&bench);
}

#[test]
fn a_device_without_both_streams_is_not_earphones_and_is_released() {
    let (Xhci(shared), mut hc) = Xhci::with(model::xhci::stick(Speed::High));
    let target = opened(&mut hc);
    assert_eq!(
        Earphones::enumerate(&mut hc, target, 1).map(|_| ()),
        Err(uac::Error::NotEarphones)
    );
    assert_eq!(shared.borrow().slots_used(), 0, "released");
    assert_eq!(shared.borrow().world.devices[0].configured, 0);
}

/// Large packets, on xHCI and DWC2: a camera's video stream, 1024 bytes
/// each microframe, or three times that.
mod camera {
    use super::*;

    const VIDEO: Endpoint = Endpoint {
        number: 2,
        max_packet: 1024,
        interval: 1,
    };
    /// Three transactions of 1024 bytes a microframe: 3072 bytes.
    const WIDE: Endpoint = Endpoint {
        max_packet: 1024 | (2 << 11),
        ..VIDEO
    };

    /// The model with the camera on root port 0, sending the model's
    /// numbered packets rather than video, and the controller with it
    /// addressed.
    fn board_on<B: Bench>() -> (B, B::Hc, Target) {
        let mut camera = model::xhci::camera(0, 0);
        camera.video = None;
        let (bench, mut hc) = B::with(camera);
        let mut target = opened(&mut hc);
        hc.assign(&mut target, 1, 64).expect("addressed");
        (bench, hc, target)
    }

    fn board() -> (Xhci, <Xhci as Bench>::Hc, Target) {
        board_on::<Xhci>()
    }

    /// Let `n` milliseconds pass, reading `iso` after each.
    fn reading<B: Bench>(bench: &B, hc: &mut B::Hc, n: usize, iso: usize) -> Vec<Vec<u8>> {
        let mut packets = Vec::new();
        for _ in 0..n {
            milliseconds(bench, hc, 1);
            packets.extend(read_all(hc, iso));
        }
        packets
    }

    /// Whether `packets` are the model's, one after another, from `first`,
    /// each as long as `endpoint` carries in an interval.
    fn in_order(packets: &[Vec<u8>], first: usize, endpoint: &Endpoint) -> bool {
        let length = endpoint.bytes() as usize;
        packets
            .iter()
            .enumerate()
            .all(|(n, bytes)| *bytes == packet(first + n, length))
    }

    /// `endpoint` moves a whole interval's bytes each microframe.
    fn moves_each_microframe<B: Bench>(endpoint: &Endpoint) {
        let (bench, mut hc, target) = board_on::<B>();
        let iso = hc.open_iso(&target, endpoint, true).expect("open");
        let packets = reading(&bench, &mut hc, 40, iso);
        assert!(packets.len() >= 39 * 8, "{} packets", packets.len());
        assert!(
            in_order(&packets, 0, endpoint),
            "every byte of every packet"
        );
        assert_eq!(hc.iso_missed(iso), 0);
        assert_eq!(dry(&bench, 0x82), 0, "never ran dry");
        no_violations(&bench);
    }

    #[test]
    fn a_1024_byte_endpoint_moves_a_whole_packet_each_microframe() {
        moves_each_microframe::<Xhci>(&VIDEO);
    }

    #[test]
    fn a_three_transaction_endpoint_moves_3072_bytes_each_microframe() {
        moves_each_microframe::<Xhci>(&WIDE);
    }

    /// `endpoint` loses nothing while its reader is away 5 ms.
    fn rides_out_5_ms_away<B: Bench>(endpoint: &Endpoint) {
        let (bench, mut hc, target) = board_on::<B>();
        let iso = hc.open_iso(&target, endpoint, true).expect("open");
        let mut packets = reading(&bench, &mut hc, 2, iso);
        bench.sleep(5 * MILLISECOND);
        packets.extend(reading(&bench, &mut hc, 3, iso));
        assert!(in_order(&packets, 0, endpoint), "none lost");
        assert_eq!(
            packets.len(),
            bench.traffic(0x82).sent,
            "every packet sent was read"
        );
        assert_eq!(hc.iso_missed(iso), 0);
        no_violations(&bench);
    }

    #[test]
    fn a_1024_byte_endpoint_rides_out_5_ms_away() {
        rides_out_5_ms_away::<Xhci>(&VIDEO);
    }

    #[test]
    fn a_three_transaction_endpoint_rides_out_5_ms_away() {
        rides_out_5_ms_away::<Xhci>(&WIDE);
    }

    /// A reader of `endpoint` away 20 ms finds the newest `held` packets.
    fn falls_behind<B: Bench>(endpoint: &Endpoint, held: usize) {
        let (bench, mut hc, target) = board_on::<B>();
        let iso = hc.open_iso(&target, endpoint, true).expect("open");
        milliseconds(&bench, &mut hc, 20);
        let packets = read_all(&mut hc, iso);
        assert_eq!(packets.len(), held, "half its slots");
        // The newest taken off the controller: some it finished after the
        // last service may not be among them.
        let sent = bench.traffic(0x82).sent;
        let first = (sent - held - 8..=sent - held)
            .find(|&first| in_order(&packets, first, endpoint))
            .expect("packets in a row, among the newest");
        assert_eq!(
            hc.iso_missed(iso) as usize,
            first,
            "each one dropped counted"
        );
        no_violations(&bench);
    }

    #[test]
    fn a_reader_that_falls_behind_keeps_the_newest_128_packets() {
        falls_behind::<Xhci>(&VIDEO, 128);
    }

    #[test]
    fn a_reader_of_three_transactions_that_falls_behind_keeps_the_newest_64() {
        falls_behind::<Xhci>(&WIDE, 64);
    }

    #[test]
    fn dwc2_moves_1024_bytes_each_microframe() {
        moves_each_microframe::<Dwc2>(&VIDEO);
    }

    #[test]
    fn dwc2_moves_3072_bytes_each_microframe() {
        moves_each_microframe::<Dwc2>(&WIDE);
    }

    #[test]
    fn dwc2_rides_out_5_ms_away_at_1024_bytes() {
        rides_out_5_ms_away::<Dwc2>(&VIDEO);
    }

    #[test]
    fn dwc2_rides_out_5_ms_away_at_3072_bytes() {
        rides_out_5_ms_away::<Dwc2>(&WIDE);
    }

    #[test]
    fn dwc2_keeps_the_newest_128_packets_of_1024_bytes() {
        falls_behind::<Dwc2>(&VIDEO, 128);
    }

    #[test]
    fn dwc2_keeps_the_newest_64_packets_of_3072_bytes() {
        falls_behind::<Dwc2>(&WIDE, 64);
    }

    #[test]
    fn endpoints_past_the_pool_are_refused_and_give_their_pages_back() {
        let (_bench, mut hc, target) = board();
        let first = hc
            .open_iso(&target, &WIDE, true)
            .expect("two fifths of the pool");
        let other = |number| Endpoint { number, ..WIDE };
        let second = hc
            .open_iso(&target, &other(3), true)
            .expect("another two fifths");
        assert_eq!(hc.open_iso(&target, &other(4), true), Err(Error::Memory));
        let small = Endpoint {
            number: 5,
            max_packet: 64,
            interval: 1,
        };
        let refused_gave_back = hc.open_iso(&target, &small, true);
        assert!(refused_gave_back.is_ok(), "{refused_gave_back:?}");
        hc.close_iso(second);
        let again = hc.open_iso(&target, &other(3), true);
        assert!(again.is_ok(), "the pages came back: {again:?}");
        hc.close_iso(first);
    }

    /// Read for `n` milliseconds after trouble was set on the model, then
    /// be away 5 ms, which only a whole queue rides out, then read 10 more:
    /// the packets before those 10, and theirs.
    fn after(
        bench: &Xhci,
        hc: &mut <Xhci as Bench>::Hc,
        iso: usize,
        n: usize,
    ) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let during = reading(bench, hc, n, iso);
        bench.sleep(5 * MILLISECOND);
        let later = reading(bench, hc, 10, iso);
        (during, later)
    }

    #[test]
    fn a_stream_goes_on_after_more_missed_services_than_its_slack() {
        let (bench, mut hc, target) = board();
        let iso = hc.open_iso(&target, &VIDEO, true).expect("open");
        let mut packets = reading(&bench, &mut hc, 2, iso);
        bench.0.borrow_mut().iso_missed = 100;
        let (during, later) = after(&bench, &mut hc, iso, 20);
        packets.extend(during);
        packets.extend(later.iter().cloned());
        assert!(
            later.len() >= 75,
            "still a packet a microframe: {}",
            later.len()
        );
        assert!(in_order(&packets, 0, &VIDEO), "no stale packet");
        assert_eq!(hc.iso_missed(iso), 100);
        no_violations(&bench);
    }

    #[test]
    fn a_stream_goes_on_after_the_controller_skips_tds() {
        let (bench, mut hc, target) = board();
        let iso = hc.open_iso(&target, &VIDEO, true).expect("open");
        let mut packets = reading(&bench, &mut hc, 2, iso);
        bench.0.borrow_mut().iso_skipped = 10;
        let (during, later) = after(&bench, &mut hc, iso, 20);
        packets.extend(during);
        packets.extend(later.iter().cloned());
        assert!(
            later.len() >= 75,
            "still a packet a microframe: {}",
            later.len()
        );
        assert!(in_order(&packets, 0, &VIDEO), "no stale packet");
        assert_eq!(hc.iso_missed(iso), 10);
        no_violations(&bench);
    }

    #[test]
    fn packets_past_1024_bytes_or_three_transactions_are_refused() {
        let (_bench, mut hc, mut target) = board();
        for max_packet in [1025, 1024 | (3 << 11), 64 | (3 << 11)] {
            let endpoint = Endpoint {
                max_packet,
                ..VIDEO
            };
            assert_eq!(
                hc.open_iso(&target, &endpoint, true),
                Err(Error::TooLong),
                "{max_packet:#x}"
            );
        }
        for speed in [Speed::Full, Speed::Super] {
            target.speed = speed;
            assert_eq!(
                hc.open_iso(&target, &WIDE, true),
                Err(Error::TooLong),
                "several transactions only at high speed"
            );
        }
    }
}

/// A UVC camera through [`Webcam`], on xHCI and DWC2: the PC-W3's
/// descriptor, 1024 bytes a microframe.
mod webcam {
    use super::*;
    use crate::uvc::{self, Automatic, Frames, Kind, Manual, Webcam};

    /// The camera, enumerated, with frames of `frame_bytes` that it says
    /// need `payload` bytes a microframe.
    fn board_on<B: Bench>(frame_bytes: usize, payload: u32) -> (B, B::Hc, Webcam) {
        let (bench, mut hc) = B::with(model::xhci::camera(frame_bytes, payload));
        let target = opened(&mut hc);
        let webcam = Webcam::enumerate(&mut hc, target, 1).expect("a camera");
        (bench, hc, webcam)
    }

    fn board(frame_bytes: usize, payload: u32) -> (Xhci, <Xhci as Bench>::Hc, Webcam) {
        board_on::<Xhci>(frame_bytes, payload)
    }

    #[test]
    fn the_camera_agrees_on_640x480_streams_whole_frames_and_stops() {
        streams_640x480::<Xhci>();
    }

    #[test]
    fn dwc2_streams_640x480_from_the_camera() {
        streams_640x480::<Dwc2>();
    }

    #[test]
    fn a_camera_asking_for_three_transactions_streams_whole_frames() {
        streams_1080p::<Xhci>();
    }

    #[test]
    fn dwc2_streams_1080p_at_three_transactions_a_microframe() {
        streams_1080p::<Dwc2>();
    }

    fn streams_640x480<B: Bench>() {
        let (bench, mut hc, mut webcam) = board_on::<B>(20_000, 0x400);
        assert_eq!(bench.device().configured, 1);
        let vga = webcam.camera.frame(Kind::Mjpeg, 640, 480).expect("640x480");
        let streaming = webcam.start(&mut hc, &vga).expect("streaming");
        assert_eq!(streaming.alternate.setting, 3, "1024 bytes");
        assert!(streaming.enough);
        assert_eq!(streaming.probe.max_payload, 0x400);
        assert_eq!(webcam.start(&mut hc, &vga), Ok(streaming), "once");

        let mut frames = Frames::new();
        let mut ended = Vec::new();
        let mut bytes = [0; ISO_BYTES];
        for _ in 0..100 {
            milliseconds(&bench, &mut hc, 1);
            while let Some(length) = hc.iso_read(streaming.iso, &mut bytes) {
                let payload = frames.push(&bytes[..length]);
                ended.extend(payload.before);
                ended.extend(payload.ended);
            }
        }
        let sent = bench.device().video.expect("video").frames;
        assert!(ended.len() >= 30, "{} frames", ended.len());
        assert!(sent - ended.len() <= 1, "{} of {sent}", ended.len());
        assert!(ended.iter().all(|e| *e
            == uvc::Ended {
                bytes: 20_000,
                error: false
            }));
        assert_eq!(hc.iso_missed(streaming.iso), 0);

        webcam.release(&mut hc);
        let camera = bench.device();
        let requests: Vec<(u8, u8, u16, u16, u16)> = camera
            .setups
            .iter()
            .skip_while(|setup| setup[..2] != [0, 9])
            .skip(1)
            .map(|s| {
                let word = |at: usize| u16::from_le_bytes([s[at], s[at + 1]]);
                (s[0], s[1], word(2), word(4), word(6))
            })
            .collect();
        assert_eq!(
            requests,
            [
                (0x21, 1, 0x0100, 1, 26),
                (0xA1, 0x81, 0x0100, 1, 26),
                (0x21, 1, 0x0200, 1, 26),
                (0x01, 11, 3, 1, 0),
                (0x01, 11, 0, 1, 0),
            ]
        );
        let probe = &camera.outputs[0].2;
        assert_eq!(
            probe[..8],
            [1, 0, 1, 3, 0x15, 0x16, 0x05, 0],
            "MJPEG frame 3 at 30 fps"
        );
        let answer = &camera.video.as_ref().expect("video").probe;
        assert_eq!(&camera.outputs[1].2, answer, "the answer committed");
        no_violations(&bench);
    }

    fn streams_1080p<B: Bench>() {
        let (bench, mut hc, mut webcam) = board_on::<B>(300_000, 3 * 1024);
        let hd = webcam.camera.frame(Kind::Mjpeg, 1920, 1080).expect("1080p");
        let streaming = webcam.start(&mut hc, &hd).expect("streaming");
        assert_eq!(streaming.alternate.setting, 7, "3 x 1024 bytes");
        assert!(streaming.enough);
        let mut frames = Frames::new();
        let mut ended = Vec::new();
        for _ in 0..200 {
            milliseconds(&bench, &mut hc, 1);
            for packet in read_all(&mut hc, streaming.iso) {
                let payload = frames.push(&packet);
                ended.extend(payload.before);
                ended.extend(payload.ended);
            }
        }
        assert!(ended.len() >= 15, "{} frames", ended.len());
        assert!(ended.iter().all(|e| *e
            == uvc::Ended {
                bytes: 300_000,
                error: false
            }));
        assert_eq!(hc.iso_missed(streaming.iso), 0);
        no_violations(&bench);
    }

    #[test]
    fn a_full_speed_camera_gets_one_transaction_a_frame() {
        let mut camera = model::xhci::camera(20_000, 3 * 1024);
        camera.speed = Speed::Full;
        let (_bench, mut hc) = Xhci::with(camera);
        let target = opened_at(&mut hc, Speed::Full);
        let mut webcam = Webcam::enumerate(&mut hc, target, 1).expect("a camera");
        let vga = webcam.camera.frame(Kind::Mjpeg, 640, 480).expect("640x480");
        let streaming = webcam.start(&mut hc, &vga).expect("streaming");
        assert_eq!(streaming.alternate.setting, 3, "the largest of one");
        assert!(!streaming.enough);
    }

    #[test]
    fn a_camera_asking_for_more_than_three_transactions_gets_the_largest() {
        let (_bench, mut hc, mut webcam) = board(20_000, 4000);
        let vga = webcam.camera.frame(Kind::Mjpeg, 640, 480).expect("640x480");
        let streaming = webcam.start(&mut hc, &vga).expect("streaming");
        assert_eq!(streaming.alternate.setting, 7);
        assert!(!streaming.enough);
    }

    #[test]
    fn a_configuration_past_1024_bytes_is_read_whole() {
        let mut camera = model::xhci::camera(20_000, 0x400);
        // Vendor descriptors after the rest, as large cameras have.
        for _ in 0..10 {
            camera.configuration.extend_from_slice(&[51, 0xFF]);
            camera.configuration.extend_from_slice(&[0; 49]);
        }
        let total = camera.configuration.len() as u16;
        camera.configuration[2..4].copy_from_slice(&total.to_le_bytes());
        let (_bench, mut hc) = Xhci::with(camera);
        let target = opened(&mut hc);
        let webcam = Webcam::enumerate(&mut hc, target, 1).expect("a camera");
        assert_eq!(webcam.camera.alternates().len(), 7);
    }

    #[test]
    fn a_failed_start_leaves_nothing_open() {
        let (bench, mut hc, mut webcam) = board(20_000, 0x400);
        let vga = webcam.camera.frame(Kind::Mjpeg, 640, 480).expect("640x480");
        bench.0.borrow_mut().world.devices[0].stall.push((0x01, 11));
        for _ in 0..5 {
            // A third of the pool each, were the endpoint left open.
            assert_eq!(
                webcam.start(&mut hc, &vga),
                Err(uvc::Error::Host(Error::Stall))
            );
        }
        bench.0.borrow_mut().world.devices[0].stall.clear();
        bench.0.borrow_mut().world.devices[0]
            .video
            .as_mut()
            .expect("video")
            .probe
            .truncate(20);
        assert_eq!(webcam.start(&mut hc, &vga), Err(uvc::Error::Probe));
        bench.0.borrow_mut().world.devices[0]
            .stall
            .push((0xA1, 0x81));
        assert_eq!(
            webcam.start(&mut hc, &vga),
            Err(uvc::Error::Host(Error::Stall))
        );
        let probe = model::xhci::camera(20_000, 0x400)
            .video
            .expect("video")
            .probe;
        let mut model = bench.0.borrow_mut();
        model.world.devices[0].stall.clear();
        model.world.devices[0].video.as_mut().expect("video").probe = probe;
        drop(model);
        assert!(
            webcam.start(&mut hc, &vga).is_ok(),
            "nothing was left behind"
        );
    }

    #[test]
    fn a_failed_configuration_releases_the_device() {
        let mut camera = model::xhci::camera(20_000, 0x400);
        camera.stall.push((0, 9));
        let (Xhci(shared), mut hc) = Xhci::with(camera);
        let target = opened(&mut hc);
        assert_eq!(
            Webcam::enumerate(&mut hc, target, 1).map(|_| ()),
            Err(uvc::Error::Host(Error::Stall))
        );
        assert_eq!(shared.borrow().slots_used(), 0, "released");
    }

    #[test]
    fn a_controller_without_room_for_any_alternate_has_no_bandwidth() {
        let (_bench, mut hc) = Ehci::with(model::xhci::camera(20_000, 0x400));
        let target = opened(&mut hc);
        let mut webcam = Webcam::enumerate(&mut hc, target, 1).expect("a camera");
        let vga = webcam.camera.frame(Kind::Mjpeg, 640, 480).expect("640x480");
        assert_eq!(
            webcam.start(&mut hc, &vga),
            Err(uvc::Error::NoBandwidth),
            "EHCI's 64 bytes"
        );
    }

    #[test]
    fn a_device_without_video_is_no_camera_and_is_released() {
        let (Xhci(shared), mut hc) = Xhci::with(headset());
        let target = opened(&mut hc);
        assert_eq!(
            Webcam::enumerate(&mut hc, target, 1).map(|_| ()),
            Err(uvc::Error::NotCamera)
        );
        assert_eq!(shared.borrow().slots_used(), 0, "released");
    }

    /// A camera whose exposure mode, `modes` of them there, is `now`.
    fn exposed(now: u8, modes: u8) -> (Xhci, <Xhci as Bench>::Hc, Webcam) {
        let (bench, hc, webcam) = board(20_000, 0x400);
        control(&bench, 0, vec![now]);
        control(&bench, 1, vec![modes]);
        (bench, hc, webcam)
    }

    /// Have the camera's control number `at` of the model's answer `bytes`.
    fn control(bench: &Xhci, at: usize, bytes: Vec<u8>) {
        let mut model = bench.0.borrow_mut();
        let video = model.world.devices[0].video.as_mut().expect("video");
        video.controls[at].3 = bytes;
    }

    /// Every setting the camera got: the terminal, `wValue`, the bytes.
    fn settings(bench: &Xhci) -> Vec<(u8, u16, Vec<u8>)> {
        bench.0.borrow().world.devices[0].outputs.clone()
    }

    #[test]
    fn an_exposure_set_by_hand_goes_back_to_the_camera() {
        for (now, modes, set) in [(1, 1 | 8, 8), (1, 0x0F, 2), (4, 4 | 2, 2)] {
            let (bench, mut hc, webcam) = exposed(now, modes);
            assert_eq!(webcam.automatic_exposure(&mut hc), Ok(Automatic::Set));
            assert_eq!(settings(&bench), [(1, 0x0200, vec![set])]);
            assert_eq!(webcam.automatic_exposure(&mut hc), Ok(Automatic::Already));
            no_violations(&bench);
        }
    }

    #[test]
    fn an_exposure_the_camera_sets_is_left_alone() {
        for now in [2, 8] {
            let (bench, mut hc, webcam) = exposed(now, 0x0F);
            assert_eq!(webcam.automatic_exposure(&mut hc), Ok(Automatic::Already));
            assert_eq!(settings(&bench), []);
        }
    }

    #[test]
    fn a_camera_with_only_manual_exposure_stays_on_it() {
        let (bench, mut hc, webcam) = exposed(1, 1 | 4);
        assert_eq!(webcam.automatic_exposure(&mut hc), Ok(Automatic::Missing));
        assert_eq!(settings(&bench), []);
    }

    #[test]
    fn a_fixed_exposure_stays_in_the_cameras_range() {
        for (asked, time) in [(166, 166), (1, 5), (u32::MAX, 2500)] {
            let (bench, mut hc, webcam) = exposed(8, 1 | 8);
            let manual = Manual {
                time,
                min: 5,
                max: 2500,
            };
            assert_eq!(webcam.manual_exposure(&mut hc, asked), Ok(Some(manual)));
            assert_eq!(
                settings(&bench),
                [
                    (1, 0x0200, vec![1]),
                    (1, 0x0400, time.to_le_bytes().to_vec())
                ]
            );
            no_violations(&bench);
        }
    }

    #[test]
    fn a_range_that_makes_no_sense_changes_nothing() {
        // The shortest and the longest: cut short, and the wrong way round.
        for (at, bytes) in [(3, vec![5, 0]), (4, vec![]), (4, vec![2, 0, 0, 0])] {
            let (bench, mut hc, webcam) = exposed(8, 0x0F);
            control(&bench, at, bytes);
            assert_eq!(
                webcam.manual_exposure(&mut hc, 166),
                Err(uvc::Error::Control)
            );
            assert_eq!(settings(&bench), [], "still the camera's own");
        }
    }

    #[test]
    fn a_camera_without_manual_exposure_is_left_alone() {
        let (bench, mut hc, webcam) = exposed(8, 2 | 8);
        assert_eq!(webcam.manual_exposure(&mut hc, 166), Ok(None));
        assert_eq!(settings(&bench), []);
    }

    #[test]
    fn a_camera_without_exposure_controls_is_asked_nothing() {
        // Its terminal's `bmControls`: the mode without the time, then neither.
        for (controls, automatic) in [(2, Automatic::Already), (0, Automatic::Missing)] {
            let mut camera = model::xhci::camera(20_000, 0x400);
            assert_eq!(camera.configuration[54], 0x0A);
            camera.configuration[54] = controls;
            let (bench, mut hc) = Xhci::with(camera);
            let target = opened(&mut hc);
            let webcam = Webcam::enumerate(&mut hc, target, 1).expect("a camera");
            let before = bench.0.borrow().world.devices[0].setups.len();
            assert_eq!(webcam.manual_exposure(&mut hc, 166), Ok(None));
            assert_eq!(bench.0.borrow().world.devices[0].setups.len(), before);
            assert_eq!(webcam.automatic_exposure(&mut hc), Ok(automatic));
        }
    }

    #[test]
    fn a_mode_there_is_not_is_an_error() {
        for mode in [vec![], vec![0], vec![3], vec![0xFF]] {
            let (bench, mut hc, webcam) = exposed(1, 0x0F);
            control(&bench, 0, mode);
            assert_eq!(webcam.automatic_exposure(&mut hc), Err(uvc::Error::Control));
            assert_eq!(settings(&bench), []);
        }
    }

    #[test]
    fn a_refused_exposure_request_is_the_callers_to_judge() {
        for request in [(0xA1, 0x84), (0x21, 0x01)] {
            let (bench, mut hc, webcam) = exposed(1, 0x0F);
            bench.0.borrow_mut().world.devices[0].stall.push(request);
            let stalled = uvc::Error::Host(Error::Stall);
            assert_eq!(webcam.automatic_exposure(&mut hc), Err(stalled));
            assert_eq!(webcam.manual_exposure(&mut hc, 166), Err(stalled));
        }
    }
}
