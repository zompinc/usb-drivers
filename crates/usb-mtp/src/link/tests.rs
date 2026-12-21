#![expect(clippy::cast_possible_truncation, reason = "test sizes, all small")]
#![expect(
    clippy::panic_in_result_fn,
    clippy::unreachable,
    reason = "the fakes assert how the code under test calls them"
)]

extern crate std;

use std::{collections::VecDeque, vec::Vec};

use usb_function::{
    Failed,
    setup::{DIRECTION_IN, RECIPIENT_DEVICE},
};

use super::*;
use crate::{Failure, Object, op, response};

/// One file, handle 1, of `len` bytes, readable while `ready`.
struct Card {
    len: usize,
    ready: bool,
}

impl Default for Card {
    fn default() -> Self {
        Self {
            len: 0,
            ready: true,
        }
    }
}

fn byte(i: usize) -> u8 {
    (i * 7 % 251) as u8
}

impl Store for Card {
    fn ready(&mut self) -> bool {
        self.ready
    }

    fn can_transfer(&mut self) -> bool {
        true
    }

    fn space(&mut self) -> (u64, u64) {
        (1 << 30, 1 << 29)
    }

    fn next(&mut self, after: u32) -> Result<Option<Object>, Failure> {
        Ok((after == 0 && self.len > 0).then(|| self.object(1).unwrap()))
    }

    fn object(&mut self, handle: u32) -> Result<Object, Failure> {
        if handle != 1 || self.len == 0 {
            return Err(Failure::Gone);
        }
        Ok(Object {
            handle: 1,
            name: *b"CALL0001.WAV",
            name_len: 12,
            size: self.len as u32,
            modified: (0x21, 0),
        })
    }

    fn read(&mut self, _: u32, offset: u32, out: &mut [u8]) -> Result<usize, Failure> {
        assert!(self.ready, "read only when ready");
        let from = (offset as usize).min(self.len);
        let n = out.len().min(self.len - from);
        for (i, b) in out[..n].iter_mut().enumerate() {
            *b = byte(from + i);
        }
        Ok(n)
    }

    fn delete(&mut self, _: u32) -> Result<(), Failure> {
        Err(Failure::Busy)
    }
}

const IDENTITY: Identity = Identity {
    manufacturer: "Zomp",
    model: "Model Device",
    version: "1.0",
    serial: "1",
};

/// The endpoints: packets the host sent, and transfers that went out, each
/// leaving when the next poll finds it queued.
#[derive(Default)]
struct Host {
    out: VecDeque<Vec<u8>>,
    /// The transfer queued. Whether it ends with an empty packet is
    /// decided when it goes, as a controller does once its buffer drains.
    queued: Option<Vec<u8>>,
    sent: Vec<(Vec<u8>, bool)>,
    empty_packet: bool,
    /// The event queued on the interrupt endpoint, and those that went.
    event: Option<Vec<u8>>,
    events: Vec<Vec<u8>>,
    /// The most a bulk write takes, if less than it is given: a
    /// controller with a smaller buffer than a piece.
    room: Option<usize>,
}

impl Endpoints for Host {
    type Error = core::convert::Infallible;

    fn read(&mut self, address: u8, bytes: &mut [u8]) -> Result<usize, Failed<usize, Self::Error>> {
        assert_eq!(address, BULK_OUT);
        // A stream, as the controller's buffer is: what does not fit
        // waits for the next read.
        let Some(mut packet) = self.out.pop_front() else {
            return Ok(0);
        };
        let n = packet.len().min(bytes.len());
        bytes[..n].copy_from_slice(&packet[..n]);
        if n < packet.len() {
            self.out.push_front(packet.split_off(n));
        }
        Ok(n)
    }

    fn write(&mut self, address: u8, bytes: &[u8]) -> Result<usize, Failed<usize, Self::Error>> {
        if address == EVENTS_IN {
            assert!(bytes.len() <= usize::from(EVENT_PACKET), "one packet");
            if self.event.is_some() {
                return Ok(0);
            }
            self.event = Some(bytes.to_vec());
            return Ok(bytes.len());
        }
        assert_eq!(address, BULK_IN);
        assert!(self.queued.is_none(), "one transfer at a time");
        assert!(bytes.len() <= PIECE, "the controller's buffer");
        let n = bytes.len().min(self.room.unwrap_or(PIECE));
        self.queued = Some(bytes[..n].to_vec());
        Ok(n)
    }

    fn pending(&self, _: u8) -> usize {
        self.queued.as_ref().map_or(0, Vec::len)
    }

    fn set_zero_length_packets(&mut self, address: u8, on: bool) {
        assert_eq!(address, BULK_IN);
        self.empty_packet = on;
    }

    // MTP has no isochronous endpoints.
    fn iso_write(&mut self, _: u8, _: &[u8]) -> Result<bool, Failed<bool, Self::Error>> {
        unreachable!("no isochronous endpoints")
    }

    fn iso_space(&self, _: u8) -> usize {
        unreachable!("no isochronous endpoints")
    }

    fn iso_read(
        &mut self,
        _: u8,
        _: &mut [u8],
    ) -> Result<Option<usize>, Failed<Option<usize>, Self::Error>> {
        unreachable!("no isochronous endpoints")
    }
}

impl Host {
    /// The controller sends what is queued.
    fn send(&mut self) {
        if let Some(t) = self.queued.take() {
            self.sent.push((t, self.empty_packet));
        }
        if let Some(e) = self.event.take() {
            self.events.push(e);
        }
    }
}

fn command(code: u16, transaction: u32, params: &[u32]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&((12 + 4 * params.len()) as u32).to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&code.to_le_bytes());
    b.extend_from_slice(&transaction.to_le_bytes());
    for p in params {
        b.extend_from_slice(&p.to_le_bytes());
    }
    b
}

fn run_with(link: &mut Link, host: &mut Host, card: &mut Card) {
    for _ in 0..20 {
        link.poll(host, &IDENTITY, card);
        host.send();
    }
}

fn run(link: &mut Link, host: &mut Host) {
    run_with(link, host, &mut Card::default());
}

fn kind_and_code(t: &[u8]) -> (u16, u16) {
    (
        u16::from_le_bytes([t[4], t[5]]),
        u16::from_le_bytes([t[6], t[7]]),
    )
}

#[test]
fn data_then_response_each_its_own_transfer() {
    let (mut link, mut host) = (Link::new(), Host::default());
    host.out.push_back(command(op::GET_DEVICE_INFO, 0, &[]));
    run(&mut link, &mut host);
    assert_eq!(host.sent.len(), 2);
    assert_eq!(kind_and_code(&host.sent[0].0), (2, op::GET_DEVICE_INFO));
    assert_eq!(kind_and_code(&host.sent[1].0), (3, response::OK));
}

/// Opens a session, then asks for the file: the transfers after the
/// session's response.
fn get_file(card: &mut Card) -> Vec<(Vec<u8>, bool)> {
    get_file_through(card, Host::default())
}

/// The same, through `host`.
fn get_file_through(card: &mut Card, mut host: Host) -> Vec<(Vec<u8>, bool)> {
    let mut link = Link::new();
    host.out.push_back(command(op::OPEN_SESSION, 0, &[1]));
    host.out.push_back(command(op::GET_OBJECT, 1, &[1]));
    run_with(&mut link, &mut host, card);
    host.sent.split_off(1)
}

#[test]
fn a_file_goes_as_one_container_in_pieces() {
    let mut card = Card {
        len: 10_000,
        ready: true,
    };
    let sent = get_file(&mut card);
    let lengths: Vec<_> = sent.iter().map(|t| t.0.len()).collect();
    assert_eq!(lengths, [4096, 4096, 1820, 12]);
    // Only the container's last piece may end it with an empty packet.
    let empty: Vec<_> = sent.iter().map(|t| t.1).collect();
    assert_eq!(empty, [false, false, true, true]);
    let data: Vec<u8> = sent[..3].iter().flat_map(|t| t.0.clone()).collect();
    assert_eq!(u32::from_le_bytes(data[..4].try_into().unwrap()), 10_012);
    assert!(data[12..].iter().enumerate().all(|(i, &b)| b == byte(i)));
    assert_eq!(kind_and_code(&sent[3].0), (3, response::OK));
}

#[test]
fn a_container_of_whole_packets_ends_with_an_empty_one() {
    let mut card = Card {
        len: 8192 - 12,
        ready: true,
    };
    let sent = get_file(&mut card);
    let pieces: Vec<_> = sent.iter().map(|t| (t.0.len(), t.1)).collect();
    assert_eq!(pieces, [(4096, false), (4096, true), (12, true)]);
}

#[test]
fn a_last_piece_taken_in_parts_ends_the_container_only_with_its_last_part() {
    // A last piece of 2896 bytes, through a controller that takes 2048 at
    // a time: an empty packet after the first part would end the data
    // phase 848 bytes early.
    let mut card = Card {
        len: 4096 + 2896 - 12,
        ready: true,
    };
    let host = Host {
        room: Some(2048),
        ..Host::default()
    };
    let sent = get_file_through(&mut card, host);
    let pieces: Vec<_> = sent.iter().map(|t| (t.0.len(), t.1)).collect();
    assert_eq!(
        pieces,
        [
            (2048, false),
            (2048, false),
            (2048, false),
            (848, true),
            (12, true)
        ]
    );
}

#[test]
fn commands_wait_for_the_storage() {
    let (mut link, mut host) = (Link::new(), Host::default());
    let mut card = Card {
        len: 100,
        ready: false,
    };
    host.out.push_back(command(op::OPEN_SESSION, 0, &[1]));
    run_with(&mut link, &mut host, &mut card);
    assert_eq!(host.sent, []);
    assert!(link.busy());
    card.ready = true;
    run_with(&mut link, &mut host, &mut card);
    assert_eq!(kind_and_code(&host.sent[0].0), (3, response::OK));
    assert!(!link.busy());
}

#[test]
fn a_command_in_two_packets_is_put_together() {
    let (mut link, mut host) = (Link::new(), Host::default());
    let c = command(op::OPEN_SESSION, 0, &[1]);
    host.out.push_back(c[..6].to_vec());
    host.out.push_back(c[6..].to_vec());
    run(&mut link, &mut host);
    assert_eq!(host.sent.len(), 1);
    assert_eq!(kind_and_code(&host.sent[0].0), (3, response::OK));
    assert!(link.in_session());
}

#[test]
fn a_reset_closes_the_session() {
    let (mut link, mut host) = (Link::new(), Host::default());
    host.out.push_back(command(op::OPEN_SESSION, 0, &[1]));
    run(&mut link, &mut host);
    link.reset(Request::Cancel);
    assert!(link.in_session());
    link.reset(Request::Reset);
    assert!(!link.in_session());
}

fn setup(request_type: u8, request: u8, index: u16, length: u16) -> Setup {
    Setup {
        request_type,
        request,
        value: 0,
        index,
        length,
    }
}

#[test]
fn class_requests() {
    let to_interface = TYPE_CLASS | RECIPIENT_INTERFACE;
    let (reply, request) = class(&setup(DIRECTION_IN | to_interface, 0x67, 4, 4), 4).unwrap();
    assert_eq!(request, Request::None);
    assert!(matches!(reply, Reply::In(&[4, 0, 0x01, 0x20])));
    let (reply, request) = class(&setup(to_interface, 0x64, 4, 6), 4).unwrap();
    assert_eq!(
        (request, matches!(reply, Reply::Out(6))),
        (Request::Cancel, true)
    );
    let (_, request) = class(&setup(to_interface, 0x66, 4, 0), 4).unwrap();
    assert_eq!(request, Request::Reset);
    assert!(
        class(&setup(to_interface, 0x66, 3, 0), 4).is_none(),
        "another interface"
    );
    assert!(class(&setup(TYPE_CLASS | RECIPIENT_DEVICE, 0x66, 4, 0), 4).is_none());
}

#[test]
fn descriptors_match_the_endpoints() {
    for high in [true, false] {
        let d = descriptors(4, 4, high);
        assert_eq!(&d[..9], &[9, INTERFACE, 4, 0, 3, 0xFF, 0xFF, 0, 4]);
        for (i, e) in endpoints(high).iter().enumerate() {
            let at = 9 + 7 * i;
            assert_eq!(d[at + 2], e.address);
            assert_eq!(u16::from_le_bytes([d[at + 4], d[at + 5]]), e.max_packet);
            assert_eq!(d[at + 6], e.interval);
        }
    }
}

/// An event's code and object handle.
fn event_of(e: &[u8]) -> (u16, u16, u32) {
    (
        u16::from_le_bytes([e[4], e[5]]),
        u16::from_le_bytes([e[6], e[7]]),
        u32::from_le_bytes(e[12..16].try_into().unwrap()),
    )
}

#[test]
fn events_go_on_the_interrupt_endpoint_one_at_a_time() {
    let (mut link, mut host) = (Link::new(), Host::default());
    host.out.push_back(command(op::OPEN_SESSION, 0, &[1]));
    run(&mut link, &mut host);
    link.notify(mtp::event::OBJECT_ADDED, 5);
    link.notify(mtp::event::OBJECT_INFO_CHANGED, 5);
    // The endpoint takes one; the next waits for it to go.
    link.poll(&mut host, &IDENTITY, &mut Card::default());
    link.poll(&mut host, &IDENTITY, &mut Card::default());
    assert_eq!(host.events.len(), 0);
    run(&mut link, &mut host);
    let events: Vec<_> = host.events.iter().map(|e| event_of(e)).collect();
    assert_eq!(
        events,
        [
            (4, mtp::event::OBJECT_ADDED, 5),
            (4, mtp::event::OBJECT_INFO_CHANGED, 5)
        ]
    );
}

#[test]
fn events_need_a_session() {
    let (mut link, mut host) = (Link::new(), Host::default());
    link.notify(mtp::event::OBJECT_ADDED, 5);
    run(&mut link, &mut host);
    host.out.push_back(command(op::OPEN_SESSION, 0, &[1]));
    run(&mut link, &mut host);
    link.notify(mtp::event::OBJECT_ADDED, 6);
    link.reset(Request::Reset);
    run(&mut link, &mut host);
    assert_eq!(host.events.len(), 0);
}

#[test]
fn too_many_events_drop_the_oldest() {
    let (mut link, mut host) = (Link::new(), Host::default());
    host.out.push_back(command(op::OPEN_SESSION, 0, &[1]));
    run(&mut link, &mut host);
    for handle in 1..=6 {
        link.notify(mtp::event::OBJECT_ADDED, handle);
    }
    run(&mut link, &mut host);
    let handles: Vec<_> = host.events.iter().map(|e| event_of(e).2).collect();
    assert_eq!(handles, [3, 4, 5, 6]);
}

/// A store that takes one new file.
#[derive(Default)]
struct Inbox {
    name: std::string::String,
    bytes: Vec<u8>,
    writing: bool,
    finished: bool,
    not_ready: bool,
}

impl Store for Inbox {
    fn ready(&mut self) -> bool {
        !self.not_ready
    }

    fn can_transfer(&mut self) -> bool {
        true
    }

    fn space(&mut self) -> (u64, u64) {
        (1 << 30, 1 << 29)
    }

    fn next(&mut self, _: u32) -> Result<Option<Object>, Failure> {
        Ok(None)
    }

    fn object(&mut self, _: u32) -> Result<Object, Failure> {
        Err(Failure::Gone)
    }

    fn read(&mut self, _: u32, _: u32, _: &mut [u8]) -> Result<usize, Failure> {
        Err(Failure::Gone)
    }

    fn delete(&mut self, _: u32) -> Result<(), Failure> {
        Err(Failure::Gone)
    }

    fn create(&mut self, name: &str, _: u32) -> Result<u32, Failure> {
        self.name = name.into();
        self.writing = true;
        Ok(5)
    }

    fn write(&mut self, handle: u32, bytes: &[u8]) -> Result<(), Failure> {
        assert!(self.ready(), "written only when ready");
        assert!(self.writing && handle == 5);
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    fn finish(&mut self, handle: u32) -> Result<(), Failure> {
        assert!(self.writing && handle == 5);
        self.writing = false;
        self.finished = true;
        Ok(())
    }
}

/// A data container for `code`, in 512-byte packets.
fn data_packets(code: u16, transaction: u32, body: &[u8]) -> Vec<Vec<u8>> {
    let mut c = Vec::new();
    c.extend_from_slice(&((12 + body.len()) as u32).to_le_bytes());
    c.extend_from_slice(&2u16.to_le_bytes());
    c.extend_from_slice(&code.to_le_bytes());
    c.extend_from_slice(&transaction.to_le_bytes());
    c.extend_from_slice(body);
    c.chunks(512).map(<[u8]>::to_vec).collect()
}

/// Send Object Info's dataset for `name`, `size` bytes.
fn info(name: &str, size: u32) -> Vec<u8> {
    let mut d = Vec::new();
    d.extend_from_slice(&[0; 8]);
    d.extend_from_slice(&size.to_le_bytes());
    d.extend_from_slice(&[0; 40]);
    d.push(name.len() as u8 + 1);
    for b in name.bytes().chain([0]) {
        d.extend_from_slice(&u16::from(b).to_le_bytes());
    }
    d.extend_from_slice(&[0, 0, 0]);
    d
}

fn responses(host: &Host) -> Vec<u16> {
    host.sent.iter().map(|t| kind_and_code(&t.0).1).collect()
}

#[test]
fn a_file_from_the_host_is_taken_in_pieces_and_the_next_command_kept() {
    let (mut link, mut host) = (Link::new(), Host::default());
    let mut inbox = Inbox::default();
    let body: Vec<u8> = (0..10_000).map(byte).collect();
    host.out.push_back(command(op::OPEN_SESSION, 0, &[1]));
    host.out
        .push_back(command(op::SEND_OBJECT_INFO, 1, &[0, 0xFFFF_FFFF]));
    host.out.extend(data_packets(
        op::SEND_OBJECT_INFO,
        1,
        &info("UPDATE.BIN", 10_000),
    ));
    host.out.push_back(command(op::SEND_OBJECT, 2, &[]));
    host.out.extend(data_packets(op::SEND_OBJECT, 2, &body));
    // 10012 bytes is not a whole number of packets: no empty one.
    host.out.push_back(command(op::OPEN_SESSION, 3, &[1]));
    for _ in 0..100 {
        link.poll(&mut host, &IDENTITY, &mut inbox);
        host.send();
    }
    assert_eq!(
        responses(&host),
        [
            response::OK,
            response::OK,
            response::OK,
            response::SESSION_ALREADY_OPEN
        ]
    );
    assert_eq!(inbox.name, "UPDATE.BIN");
    assert_eq!(inbox.bytes, body);
    assert!(inbox.finished);
}

#[test]
fn a_file_waits_for_the_storage() {
    let (mut link, mut host) = (Link::new(), Host::default());
    let mut inbox = Inbox::default();
    host.out.push_back(command(op::OPEN_SESSION, 0, &[1]));
    host.out
        .push_back(command(op::SEND_OBJECT_INFO, 1, &[0, 0]));
    host.out
        .extend(data_packets(op::SEND_OBJECT_INFO, 1, &info("A.BIN", 100)));
    host.out.push_back(command(op::SEND_OBJECT, 2, &[]));
    host.out.extend(data_packets(op::SEND_OBJECT, 2, &[7; 100]));
    for _ in 0..10 {
        link.poll(&mut host, &IDENTITY, &mut inbox);
        host.send();
    }
    // Stalled mid-file: nothing more is read.
    inbox.not_ready = true;
    host.out.push_front(std::vec![0xEE; 1]);
    let waiting = host.out.len();
    for _ in 0..10 {
        link.poll(&mut host, &IDENTITY, &mut inbox);
    }
    assert_eq!(host.out.len(), waiting);
    let _ = host.out.pop_front();
    inbox.not_ready = false;
    for _ in 0..20 {
        link.poll(&mut host, &IDENTITY, &mut inbox);
        host.send();
    }
    assert_eq!(responses(&host), [response::OK; 3]);
    assert_eq!(inbox.bytes, [7; 100]);
}

#[test]
fn a_cancel_mid_file_ends_it_with_what_came() {
    let (mut link, mut host) = (Link::new(), Host::default());
    let mut inbox = Inbox::default();
    host.out.push_back(command(op::OPEN_SESSION, 0, &[1]));
    host.out
        .push_back(command(op::SEND_OBJECT_INFO, 1, &[0, 0]));
    host.out
        .extend(data_packets(op::SEND_OBJECT_INFO, 1, &info("A.BIN", 5000)));
    host.out.push_back(command(op::SEND_OBJECT, 2, &[]));
    let packets = data_packets(op::SEND_OBJECT, 2, &[9; 5000]);
    host.out.extend(packets[..4].iter().cloned());
    for _ in 0..20 {
        link.poll(&mut host, &IDENTITY, &mut inbox);
        host.send();
    }
    assert!(inbox.writing);
    link.reset(Request::Cancel);
    link.poll(&mut host, &IDENTITY, &mut inbox);
    assert!(inbox.finished);
    assert_eq!(inbox.bytes.len(), 4 * 512 - 12);
    assert!(!link.busy());
}
