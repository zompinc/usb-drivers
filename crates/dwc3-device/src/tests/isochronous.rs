//! Isochronous streams, as a USB audio function's are: opened and closed
//! by an alternate setting, a packet each interval both ways, started at a
//! frame still to come, and started again after running dry.

use std::vec::Vec;

use usb_function::{
    Effect, EndpointInfo, Endpoints, Function, Reply, Setup, Speed, Status, TransferKind,
};

use super::rig::{ADDRESS, Rig};
use crate::layout::ISO_TRBS;

/// The downlink: the host's audio to the device.
const SPEAKER: u8 = 0x01;
/// Its feedback: the device's rate, back to the host.
const FEEDBACK: u8 = 0x81;
/// The uplink: the device's audio to the host.
const MICROPHONE: u8 = 0x82;
/// Their physical endpoints.
const SPEAKER_PHYSICAL: usize = 2;
const FEEDBACK_PHYSICAL: usize = 3;
const MICROPHONE_PHYSICAL: usize = 5;
/// A millisecond of 48 kHz mono 16-bit audio, and room for a sample more.
const PACKET: u16 = 100;

/// Two streaming interfaces, 1 and 2, each with alternate settings 0
/// (no endpoints) and 1 (streaming), as a UAC2 headset has.
struct Streams {
    list: [EndpointInfo; 3],
    count: usize,
    alternates: [u8; 3],
    speed: Speed,
}

impl Streams {
    fn new() -> Self {
        let none = EndpointInfo {
            address: 0,
            kind: TransferKind::Isochronous,
            max_packet: 0,
            interval: 0,
        };
        Streams {
            list: [none; 3],
            count: 0,
            alternates: [0; 3],
            speed: Speed::High,
        }
    }

    fn rebuild(&mut self) {
        // A millisecond: eight microframes at high speed, one frame at full.
        let interval = if self.speed == Speed::High { 4 } else { 1 };
        let stream = |address, max_packet| EndpointInfo {
            address,
            kind: TransferKind::Isochronous,
            max_packet,
            interval,
        };
        self.count = 0;
        let mut add = |info| {
            if let Some(place) = self.list.get_mut(self.count) {
                *place = info;
                self.count += 1;
            }
        };
        if self.alternates[1] == 1 {
            add(stream(SPEAKER, PACKET));
            add(stream(FEEDBACK, 4));
        }
        if self.alternates[2] == 1 {
            add(stream(MICROPHONE, PACKET));
        }
    }
}

impl Function for Streams {
    fn reset(&mut self) {
        self.alternates = [0; 3];
        self.rebuild();
    }

    fn set_speed(&mut self, speed: Speed) {
        self.speed = speed;
    }

    fn setup(&mut self, setup: &Setup) -> Reply<'_> {
        match (setup.request_type, setup.request) {
            (0x00, 5) => Reply::Ack(Effect::Address(setup.value as u8)),
            (0x00, 9) => {
                self.alternates = [0; 3];
                self.rebuild();
                Reply::Ack(Effect::Configure(setup.value as u8))
            }
            (0x01, 11) if (1..=2).contains(&setup.index) && setup.value <= 1 => {
                self.alternates[usize::from(setup.index)] = setup.value as u8;
                self.rebuild();
                Reply::Ack(Effect::Interface {
                    interface: setup.index as u8,
                    alternate: setup.value as u8,
                })
            }
            _ => Reply::Stall,
        }
    }

    fn out_data(&mut self, _data: &[u8]) -> Status {
        Status::Stall
    }

    fn endpoints(&self) -> &[EndpointInfo] {
        &self.list[..self.count]
    }
}

fn configured(high_speed: bool) -> Rig<Streams> {
    let mut rig = Rig::with(Streams::new());
    rig.attach(high_speed);
    rig.bus_reset();
    let _ = rig
        .control(0x00, 5, ADDRESS, 0, 0, &[])
        .expect("SET_ADDRESS");
    let _ = rig
        .control(0x00, 9, 1, 0, 0, &[])
        .expect("SET_CONFIGURATION");
    rig.notice = crate::Notice::default();
    rig
}

fn set_interface(rig: &mut Rig<Streams>, interface: u16, alternate: u16) {
    let _ = rig
        .control(0x01, 11, alternate, interface, 0, &[])
        .expect("SET_INTERFACE");
}

/// The host polls the streams whose physical endpoints are given.
fn open(rig: &Rig<Streams>, physical: &[usize]) {
    let mut model = rig.model.borrow_mut();
    for &number in physical {
        model.iso_open |= 1 << number;
    }
}

/// One (micro)frame goes by, and the driver takes its events.
fn tick(rig: &mut Rig<Streams>) {
    rig.model.borrow_mut().iso_tick();
    rig.pump();
}

/// The packet numbered `n`: its number, then bytes counting from it.
fn packet(n: usize, length: usize) -> Vec<u8> {
    (0..length).map(|at| ((n + at) % 251) as u8).collect()
}

fn received(rig: &Rig<Streams>, physical: usize) -> Vec<Vec<u8>> {
    rig.model.borrow().in_reads[physical].clone()
}

fn lost(rig: &Rig<Streams>, physical: usize) -> u32 {
    rig.model.borrow().iso_lost[physical]
}

/// Keep the microphone's ring full, numbering the packets from `next`.
fn fill(rig: &mut Rig<Streams>, next: &mut usize) {
    while rig.controller.iso_space(MICROPHONE) > 0 {
        let taken = rig
            .controller
            .iso_write(MICROPHONE, &packet(*next, 96))
            .expect("queued");
        assert!(taken, "taken while there is space");
        *next += 1;
    }
}

/// Whether each packet the host read follows the one before it.
fn in_order(packets: &[Vec<u8>]) -> bool {
    packets.windows(2).all(|pair| {
        pair[1].first().copied() == pair[0].first().map(|n| ((*n as usize + 1) % 251) as u8)
    })
}

#[test]
fn an_alternate_setting_brings_its_endpoints_up_and_down() {
    let mut rig = configured(true);
    set_interface(&mut rig, 1, 1);
    assert!(rig.notice.interface, "noticed");
    let enabled = |rig: &Rig<Streams>| rig.model.borrow().dalepena_bits() >> 2;
    assert_eq!(enabled(&rig), 0b11, "the speaker and its feedback");
    set_interface(&mut rig, 2, 1);
    assert_eq!(enabled(&rig), 0b1011, "and the microphone");
    set_interface(&mut rig, 1, 0);
    assert_eq!(enabled(&rig), 0b1000, "the microphone alone");
    set_interface(&mut rig, 2, 0);
    assert_eq!(enabled(&rig), 0, "none");
    rig.assert_clean();
}

#[test]
fn packets_go_to_the_host_each_interval() {
    let mut rig = configured(true);
    set_interface(&mut rig, 2, 1);
    let mut next = 0;
    fill(&mut rig, &mut next);
    assert_eq!(next, ISO_TRBS, "a whole ring queued before the host asks");
    open(&rig, &[MICROPHONE_PHYSICAL]);
    for _ in 0..8 * 200 {
        tick(&mut rig);
        fill(&mut rig, &mut next);
    }
    let packets = received(&rig, MICROPHONE_PHYSICAL);
    assert!(
        packets.len() >= 195,
        "a packet a millisecond: {}",
        packets.len()
    );
    assert_eq!(packets[0], packet(0, 96), "from the first queued");
    assert!(in_order(&packets), "none lost or repeated");
    assert!(rig.controller.iso_running(MICROPHONE), "still running");
    assert_eq!(rig.controller.iso_missed(MICROPHONE), 0, "nothing missed");
    // Only the intervals before the transfer's first frame went empty.
    assert!(
        lost(&rig, MICROPHONE_PHYSICAL) <= 3,
        "{}",
        lost(&rig, MICROPHONE_PHYSICAL)
    );
    rig.assert_clean();
}

/// An audio class's side of a stream, on any controller: keeps the
/// microphone's queue full and takes the speaker's packets.
fn stream<E: Endpoints>(
    endpoints: &mut E,
    next: &mut usize,
    got: &mut Vec<Vec<u8>>,
) -> Result<(), E::Error> {
    while endpoints.iso_space(MICROPHONE) > 0 {
        if !endpoints
            .iso_write(MICROPHONE, &packet(*next, 96))
            .map_err(|f| f.error)?
        {
            break;
        }
        *next += 1;
    }
    let mut bytes = [0; PACKET as usize];
    while let Some(length) = endpoints
        .iso_read(SPEAKER, &mut bytes)
        .map_err(|f| f.error)?
    {
        got.push(bytes[..length].to_vec());
    }
    Ok(())
}

#[test]
fn a_class_streams_through_the_endpoints_trait() {
    let mut rig = configured(true);
    set_interface(&mut rig, 1, 1);
    set_interface(&mut rig, 2, 1);
    open(&rig, &[SPEAKER_PHYSICAL, MICROPHONE_PHYSICAL]);
    let (mut next, mut sent, mut got) = (0, 0, Vec::new());
    for frame in 0..8 * 200 {
        if frame % 8 == 7 {
            rig.model
                .borrow_mut()
                .iso_send(SPEAKER_PHYSICAL, &packet(sent, 96));
            sent += 1;
        }
        tick(&mut rig);
        stream(&mut rig.controller, &mut next, &mut got).expect("streams");
    }
    let packets = received(&rig, MICROPHONE_PHYSICAL);
    assert!(packets.len() >= 195, "to the host: {}", packets.len());
    assert!(in_order(&packets), "to the host in order");
    assert!(got.len() >= 190, "from the host: {}", got.len());
    assert!(in_order(&got), "from the host in order");
    rig.assert_clean();
}

#[test]
fn packets_come_from_the_host_each_interval() {
    let mut rig = configured(true);
    set_interface(&mut rig, 1, 1);
    open(&rig, &[SPEAKER_PHYSICAL]);
    let mut sent = 0;
    let mut got = Vec::new();
    for frame in 0..8 * 200 {
        if frame % 8 == 7 {
            rig.model
                .borrow_mut()
                .iso_send(SPEAKER_PHYSICAL, &packet(sent, 96));
            sent += 1;
        }
        tick(&mut rig);
        let mut bytes = [0; PACKET as usize];
        while let Some(length) = rig.controller.iso_read(SPEAKER, &mut bytes).expect("read") {
            got.push(bytes[..length].to_vec());
        }
    }
    let lost = lost(&rig, SPEAKER_PHYSICAL) as usize;
    assert!(lost <= 3, "only before the first frame: {lost}");
    // The packets still in the controller's ring are not read yet.
    assert!(
        got.len() + lost + ISO_TRBS >= sent,
        "{} of {sent}",
        got.len()
    );
    assert_eq!(got[0], packet(lost, 96), "the first after those lost");
    assert!(in_order(&got), "in order");
    assert_eq!(rig.controller.iso_missed(SPEAKER), 0, "nothing missed");
    rig.assert_clean();
}

#[test]
fn the_frame_counter_wraps() {
    let mut rig = configured(true);
    rig.model.borrow_mut().frame = 0xFFE0;
    set_interface(&mut rig, 2, 1);
    let mut next = 0;
    fill(&mut rig, &mut next);
    open(&rig, &[MICROPHONE_PHYSICAL]);
    for _ in 0..8 * 50 {
        tick(&mut rig);
        fill(&mut rig, &mut next);
    }
    let packets = received(&rig, MICROPHONE_PHYSICAL);
    assert!(packets.len() >= 45, "across 0xFFFF: {}", packets.len());
    assert!(in_order(&packets), "in order");
    rig.assert_clean();
}

#[test]
fn full_speed_counts_frames() {
    let mut rig = configured(false);
    set_interface(&mut rig, 2, 1);
    let mut next = 0;
    fill(&mut rig, &mut next);
    open(&rig, &[MICROPHONE_PHYSICAL]);
    for _ in 0..100 {
        tick(&mut rig);
        fill(&mut rig, &mut next);
    }
    let packets = received(&rig, MICROPHONE_PHYSICAL);
    assert!(packets.len() >= 95, "a packet a frame: {}", packets.len());
    assert!(in_order(&packets), "in order");
    rig.assert_clean();
}

#[test]
fn a_frame_gone_by_is_tried_later() {
    let mut rig = configured(true);
    set_interface(&mut rig, 2, 1);
    let mut next = 0;
    fill(&mut rig, &mut next);
    rig.model.borrow_mut().expire_starts = 4;
    open(&rig, &[MICROPHONE_PHYSICAL]);
    for _ in 0..8 * 20 {
        tick(&mut rig);
        fill(&mut rig, &mut next);
    }
    assert!(
        rig.controller.iso_running(MICROPHONE),
        "the fifth try started it"
    );
    assert!(
        received(&rig, MICROPHONE_PHYSICAL).len() >= 10,
        "and it streams"
    );
    rig.assert_clean();
}

#[test]
fn five_frames_gone_by_wait_for_the_host_to_ask_again() {
    let mut rig = configured(true);
    set_interface(&mut rig, 2, 1);
    let mut next = 0;
    fill(&mut rig, &mut next);
    rig.model.borrow_mut().expire_starts = 5;
    open(&rig, &[MICROPHONE_PHYSICAL]);
    for _ in 0..8 * 30 {
        tick(&mut rig);
        fill(&mut rig, &mut next);
    }
    let packets = received(&rig, MICROPHONE_PHYSICAL);
    assert!(
        rig.controller.iso_running(MICROPHONE),
        "started at the next ask"
    );
    assert!(packets.len() >= 15, "and streams: {}", packets.len());
    assert!(in_order(&packets), "in order");
    rig.assert_clean();
}

#[test]
fn a_stream_that_runs_dry_starts_again() {
    let mut rig = configured(true);
    set_interface(&mut rig, 2, 1);
    for n in 0..4 {
        assert_eq!(
            rig.controller.iso_write(MICROPHONE, &packet(n, 96)),
            Ok(true),
            "queued"
        );
    }
    open(&rig, &[MICROPHONE_PHYSICAL]);
    // The intervals the host lost before the first packet went: the start,
    // which no run came before.
    let mut starting = None;
    for _ in 0..8 * 20 {
        tick(&mut rig);
        if starting.is_none() && !received(&rig, MICROPHONE_PHYSICAL).is_empty() {
            starting = Some(lost(&rig, MICROPHONE_PHYSICAL));
        }
    }
    assert_eq!(
        received(&rig, MICROPHONE_PHYSICAL).len(),
        4,
        "the four went"
    );
    assert!(!rig.controller.iso_running(MICROPHONE), "then it ended");
    let mut next = 4;
    for _ in 0..8 * 40 {
        fill(&mut rig, &mut next);
        tick(&mut rig);
    }
    let packets = received(&rig, MICROPHONE_PHYSICAL);
    assert!(rig.controller.iso_running(MICROPHONE), "running again");
    assert!(packets.len() >= 30, "and streaming: {}", packets.len());
    assert!(in_order(&packets), "nothing repeated");
    let gap = lost(&rig, MICROPHONE_PHYSICAL) - starting.expect("the four went");
    assert!(gap > 0, "the host lost intervals while it was dry");
    assert_eq!(
        rig.controller.iso_missed(MICROPHONE),
        gap,
        "the gap counts as missed"
    );
    rig.assert_clean();
}

#[test]
fn a_reader_that_falls_behind_starts_again() {
    let mut rig = configured(true);
    set_interface(&mut rig, 1, 1);
    open(&rig, &[SPEAKER_PHYSICAL]);
    let mut sent = 0;
    let mut send = |rig: &mut Rig<Streams>, frame: usize| {
        if frame % 8 == 7 {
            rig.model
                .borrow_mut()
                .iso_send(SPEAKER_PHYSICAL, &packet(sent, 96));
            sent += 1;
        }
    };
    // Nobody reads for 30 ms: the ring fills and the transfer ends.
    for frame in 0..8 * 30 {
        send(&mut rig, frame);
        tick(&mut rig);
    }
    assert!(!rig.controller.iso_running(SPEAKER), "ended, full");
    let mut got = 0;
    let mut bytes = [0; PACKET as usize];
    for frame in 0..8 * 60 {
        send(&mut rig, frame);
        tick(&mut rig);
        while let Some(length) = rig.controller.iso_read(SPEAKER, &mut bytes).expect("read") {
            assert_eq!(length, 96, "whole packets");
            got += 1;
        }
    }
    assert!(rig.controller.iso_running(SPEAKER), "running again");
    assert!(got >= 50, "{got}");
    rig.assert_clean();
}

#[test]
fn closing_a_running_stream_ends_it() {
    let mut rig = configured(true);
    set_interface(&mut rig, 2, 1);
    let mut next = 0;
    fill(&mut rig, &mut next);
    open(&rig, &[MICROPHONE_PHYSICAL]);
    for _ in 0..8 * 10 {
        tick(&mut rig);
        fill(&mut rig, &mut next);
    }
    assert!(rig.controller.iso_running(MICROPHONE), "running");
    set_interface(&mut rig, 2, 0);
    assert!(
        !rig.controller.iso_running(MICROPHONE),
        "gone with its endpoint"
    );
    assert_eq!(
        rig.controller.iso_space(MICROPHONE),
        0,
        "nothing to write to"
    );
    set_interface(&mut rig, 2, 1);
    let before = received(&rig, MICROPHONE_PHYSICAL).len();
    let mut next = 1000;
    fill(&mut rig, &mut next);
    for _ in 0..8 * 20 {
        tick(&mut rig);
        fill(&mut rig, &mut next);
    }
    let packets = received(&rig, MICROPHONE_PHYSICAL);
    assert!(packets.len() >= before + 15, "streams again");
    assert_eq!(packets[before], packet(1000, 96), "with the new packets");
    rig.assert_clean();
}

#[test]
fn both_ways_at_once() {
    let mut rig = configured(true);
    set_interface(&mut rig, 1, 1);
    set_interface(&mut rig, 2, 1);
    let mut next = 0;
    fill(&mut rig, &mut next);
    open(
        &rig,
        &[SPEAKER_PHYSICAL, FEEDBACK_PHYSICAL, MICROPHONE_PHYSICAL],
    );
    let mut sent = 0;
    let mut got = 0;
    let mut bytes = [0; PACKET as usize];
    for frame in 0..8 * 100 {
        if frame % 8 == 7 {
            rig.model
                .borrow_mut()
                .iso_send(SPEAKER_PHYSICAL, &packet(sent, 96));
            sent += 1;
        }
        tick(&mut rig);
        fill(&mut rig, &mut next);
        while rig.controller.iso_space(FEEDBACK) > 0 {
            let _ = rig
                .controller
                .iso_write(FEEDBACK, &[0, 0, 6, 0])
                .expect("feedback");
        }
        while rig
            .controller
            .iso_read(SPEAKER, &mut bytes)
            .expect("read")
            .is_some()
        {
            got += 1;
        }
    }
    assert!(got >= 80, "downlink {got}");
    assert!(received(&rig, MICROPHONE_PHYSICAL).len() >= 95, "uplink");
    assert!(received(&rig, FEEDBACK_PHYSICAL).len() >= 95, "feedback");
    rig.assert_clean();
}

#[test]
fn a_ring_handed_over_unclean_is_caught() {
    // The negative control for the tests above: the model sees a TRB the
    // controller reads that the processor left in its cache.
    let mut rig = configured(true);
    set_interface(&mut rig, 2, 1);
    let ring = crate::layout::iso_trb(0, 0);
    rig.model.borrow_mut().skip_clean_in = Some(ring..ring + crate::layout::ISO_RING_BYTES);
    let mut next = 0;
    fill(&mut rig, &mut next);
    open(&rig, &[MICROPHONE_PHYSICAL]);
    for _ in 0..8 * 10 {
        tick(&mut rig);
        fill(&mut rig, &mut next);
    }
    assert!(
        rig.violations().iter().any(|text| text.contains("TRB")),
        "caught: {:?}",
        rig.violations()
    );
}
