//! Isochronous endpoints on the xHCI model: a headset's microphone and
//! earpiece, a packet each microframe each way, as the call recorder moves
//! them.

use std::vec::Vec;

use super::model::xhci::{Memory, Regs, Shared, Time, Xhci, headset};
use crate::host::{Data, Endpoint, Host, ISO_BYTES, Place, RootReset, Target};
use crate::usb::{DEVICE, Setup, Speed};
use crate::xhci::Controller;
use crate::{Clock, MILLISECOND, Parts};

type Hc = Controller<Regs, Memory, Time>;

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

/// The model with the headset on root port 0, and the controller with the
/// headset addressed and configured.
fn board() -> (Shared, Hc, Target, usize) {
    let model = Xhci::new();
    let device = {
        let mut m = model.borrow_mut();
        let device = m.add(headset());
        m.plug_root(0, device);
        device
    };
    let mut hc = Controller::start(Parts {
        registers: Regs(model.clone()),
        memory: Memory(model.clone()),
        clock: Time(model.clone()),
    })
    .map_err(|(error, _)| error)
    .expect("the controller starts");
    assert_eq!(hc.reset_root_port(0), RootReset::Ready(Speed::High));
    let place = Place {
        root_port: 0,
        route: 0,
        speed: Speed::High,
        translator: None,
    };
    let mut target = hc.open(&place).expect("a slot");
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
    (model, hc, target, device)
}

/// `n`, then bytes counting from it: what the model's IN endpoint sends as
/// its packet `n`.
fn packet(n: usize, length: usize) -> Vec<u8> {
    (0..length).map(|at| ((n + at) % 251) as u8).collect()
}

/// Let a millisecond pass, and take the controller's events.
fn millisecond(model: &Shared, hc: &mut Hc) {
    Time(model.clone()).sleep_nanos(MILLISECOND);
    hc.service(|_| {}).expect("the controller runs");
}

fn no_violations(model: &Shared) {
    let model = model.borrow();
    assert!(model.violations.is_empty(), "{:#?}", model.violations);
}

fn received(model: &Shared, device: usize) -> Vec<Vec<u8>> {
    model
        .borrow()
        .iso
        .get(&(device, 0x03))
        .map(|traffic| traffic.received.clone())
        .unwrap_or_default()
}

fn dry(model: &Shared, device: usize, address: u8) -> u32 {
    model
        .borrow()
        .iso
        .get(&(device, address))
        .map_or(0, |traffic| traffic.dry)
}

/// Read every packet the microphone has waiting.
fn read_all(hc: &mut Hc, iso: usize) -> Vec<Vec<u8>> {
    let mut packets = Vec::new();
    let mut bytes = [0; ISO_BYTES];
    while let Some(length) = hc.iso_read(iso, &mut bytes) {
        packets.push(bytes[..length].to_vec());
    }
    packets
}

#[test]
fn both_streams_move_a_packet_each_microframe() {
    let (model, mut hc, target, device) = board();
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    let (mut sent, mut heard) = (0, Vec::new());
    for _ in 0..20 {
        while hc.iso_room(earpiece) > 0 {
            assert!(hc.iso_write(earpiece, &packet(sent, 24)), "taken");
            sent += 1;
        }
        millisecond(&model, &mut hc);
        heard.extend(read_all(&mut hc, microphone));
    }
    let got = received(&model, device);
    assert!(
        (159..=161).contains(&got.len()),
        "one OUT packet a microframe for 20 ms: {}",
        got.len()
    );
    assert!(
        got.iter().enumerate().all(|(n, p)| *p == packet(n, 24)),
        "in order, whole"
    );
    assert!(
        (159..=161).contains(&heard.len()),
        "one IN packet a microframe: {}",
        heard.len()
    );
    assert!(
        heard.iter().enumerate().all(|(n, p)| *p == packet(n, 24)),
        "in order, whole"
    );
    assert_eq!(hc.iso_missed(microphone), 0, "nothing missed in");
    assert_eq!(hc.iso_missed(earpiece), 0, "nothing missed out");
    assert_eq!(dry(&model, device, 0x83) + dry(&model, device, 0x03), 0);
    no_violations(&model);
}

#[test]
fn an_earpiece_that_runs_dry_waits_for_its_next_packet() {
    let (model, mut hc, target, device) = board();
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    for n in 0..4 {
        assert!(hc.iso_write(earpiece, &packet(n, 24)), "taken");
    }
    for _ in 0..3 {
        millisecond(&model, &mut hc);
    }
    assert_eq!(received(&model, device).len(), 4, "the four went");
    assert_eq!(dry(&model, device, 0x03), 1, "then it waited, once");
    assert_eq!(hc.iso_missed(earpiece), 1, "counted once");
    assert_eq!(hc.iso_queued(earpiece), 0, "nothing left queued");
    for n in 4..12 {
        assert!(hc.iso_write(earpiece, &packet(n, 24)), "taken");
    }
    millisecond(&model, &mut hc);
    millisecond(&model, &mut hc);
    let got = received(&model, device);
    assert_eq!(got.len(), 12, "and went on with the next");
    assert!(got.iter().enumerate().all(|(n, p)| *p == packet(n, 24)));
    no_violations(&model);
}

#[test]
fn both_streams_ride_out_10_ms_without_the_processor() {
    // As when the program spends that long reading the SD card.
    let (model, mut hc, target, device) = board();
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    let mut sent = 0;
    while sent < 96 && hc.iso_write(earpiece, &packet(sent, 24)) {
        sent += 1;
    }
    assert_eq!(sent, 96, "12 ms of earpiece packets queued");
    Time(model.clone()).sleep_nanos(10 * MILLISECOND);
    hc.service(|_| {}).expect("the controller runs");
    let heard = read_all(&mut hc, microphone);
    assert!(
        (79..=81).contains(&heard.len()),
        "every microphone packet of the 10 ms: {}",
        heard.len()
    );
    assert!(
        heard.iter().enumerate().all(|(n, p)| *p == packet(n, 24)),
        "in order, whole"
    );
    assert!(
        (79..=81).contains(&received(&model, device).len()),
        "an earpiece packet each microframe"
    );
    assert_eq!(hc.iso_missed(microphone), 0, "nothing missed in");
    assert_eq!(hc.iso_missed(earpiece), 0, "nothing missed out");
    assert_eq!(dry(&model, device, 0x83) + dry(&model, device, 0x03), 0);
    no_violations(&model);
}

#[test]
fn a_reader_that_falls_behind_loses_the_oldest_packets_not_the_stream() {
    let (model, mut hc, target, device) = board();
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    for _ in 0..30 {
        millisecond(&model, &mut hc);
    }
    let heard = read_all(&mut hc, microphone);
    let sent = model.borrow().iso[&(device, 0x83)].sent;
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
    assert_eq!(dry(&model, device, 0x83), 0, "requests stayed queued");
    no_violations(&model);
}

#[test]
fn a_short_packet_comes_with_its_length() {
    let (model, mut hc, target, _) = board();
    model.borrow_mut().iso_short = 4;
    let microphone = hc.open_iso(&target, &MICROPHONE, true).expect("IN");
    millisecond(&model, &mut hc);
    let heard = read_all(&mut hc, microphone);
    assert!(!heard.is_empty(), "packets came");
    assert!(heard.iter().all(|p| p.len() == 20), "20 bytes each");
    assert_eq!(hc.iso_missed(microphone), 0);
    no_violations(&model);
}

#[test]
fn an_endpoint_closed_and_opened_again_streams_again() {
    let (model, mut hc, target, device) = board();
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT");
    assert!(hc.iso_write(earpiece, &packet(0, 24)));
    millisecond(&model, &mut hc);
    hc.close_iso(earpiece);
    assert!(!hc.iso_write(earpiece, &packet(1, 24)), "closed");
    let earpiece = hc.open_iso(&target, &EARPIECE, false).expect("OUT again");
    assert!(hc.iso_write(earpiece, &packet(1, 24)));
    millisecond(&model, &mut hc);
    assert_eq!(received(&model, device).len(), 2, "one each time");
    no_violations(&model);
}

#[test]
fn packets_too_large_or_the_wrong_way_are_refused() {
    let (model, mut hc, target, _) = board();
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
    no_violations(&model);
}
