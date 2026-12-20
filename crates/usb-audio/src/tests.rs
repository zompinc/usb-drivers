extern crate std;

use std::vec::Vec;

use super::*;

const STANDARD_OUT: u8 = 0x01;
const STANDARD_IN: u8 = 0x81;
const CLASS_IN: u8 = 0xA1;
const CLASS_OUT: u8 = 0x21;

/// Each descriptor's length, type and subtype.
fn walk(bytes: &[u8]) -> Vec<(u8, u8, u8)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let subtype = bytes.get(at + 2).copied().unwrap_or(0);
        out.push((bytes[at], bytes[at + 1], subtype));
        at += usize::from(bytes[at]);
    }
    assert_eq!(at, bytes.len(), "descriptor lengths overrun");
    out
}

fn setup(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> Setup {
    Setup {
        request_type,
        request,
        value,
        index,
        length,
    }
}

/// Each interface descriptor's number and alternate setting, in order.
fn interfaces(bytes: &[u8]) -> Vec<(u8, u8)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at + 1] == INTERFACE {
            out.push((bytes[at + 2], bytes[at + 3]));
        }
        at += usize::from(bytes[at]);
    }
    out
}

#[test]
fn the_descriptors_add_up_at_both_speeds() {
    for high_speed in [true, false] {
        let bytes = descriptors(0, high_speed);
        let parts = walk(&bytes);
        assert_eq!(parts[0].1, INTERFACE_ASSOCIATION, "an association first");
        let endpoints = parts.iter().filter(|part| part.1 == ENDPOINT).count();
        assert_eq!(endpoints, 3, "downlink, feedback, uplink");
    }
}

#[test]
fn the_interfaces_are_numbered_from_the_first() {
    let bytes = descriptors(5, true);
    assert_eq!(
        &bytes[2..4],
        &[5, INTERFACES],
        "the association covers three"
    );
    assert_eq!(
        interfaces(&bytes),
        [(5, 0), (6, 0), (6, 1), (7, 0), (7, 1)],
        "control, then each stream closed and open"
    );
}

#[test]
fn the_control_header_counts_its_descriptors() {
    let bytes = descriptors(0, true);
    let header = 8 + 9;
    assert_eq!(&bytes[header..header + 3], &[9, CS_INTERFACE, HEADER]);
    let total = usize::from(u16::from_le_bytes([bytes[header + 6], bytes[header + 7]]));
    let next = header + total;
    assert_eq!(bytes[next + 1], INTERFACE, "the streams follow");
    assert_eq!(bytes[next + 2], 1, "the downlink's interface");
}

#[test]
fn the_endpoints_match_the_descriptors() {
    for high_speed in [true, false] {
        let bytes = descriptors(0, high_speed);
        let mut found = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            if bytes[at + 1] == ENDPOINT {
                found.push((
                    bytes[at + 2],
                    u16::from_le_bytes([bytes[at + 4], bytes[at + 5]]),
                    bytes[at + 6],
                ));
            }
            at += usize::from(bytes[at]);
        }
        let listed: Vec<_> = endpoints(high_speed)
            .iter()
            .map(|e| (e.address, e.max_packet, e.interval))
            .collect();
        assert_eq!(found, listed, "high speed {high_speed}");
    }
}

fn open(headset: &Headset) -> Vec<u8> {
    let (list, count) = headset.open_endpoints(true);
    list[..count].iter().map(|e| e.address).collect()
}

#[test]
fn alternate_settings_open_and_close_the_streams() {
    let mut headset = Headset::new(2);
    assert!(open(&headset).is_empty(), "both closed");
    assert_eq!(
        headset.setup(&setup(STANDARD_OUT, SET_INTERFACE, 1, 3, 0), true),
        Some(Reply::Ack(Effect::Interface {
            interface: 3,
            alternate: 1
        })),
        "the downlink opened"
    );
    assert_eq!(open(&headset), [SPEAKER_OUT, FEEDBACK_IN], "with feedback");
    let _ = headset.setup(&setup(STANDARD_OUT, SET_INTERFACE, 1, 4, 0), true);
    assert_eq!(open(&headset).len(), 3, "and the uplink");
    assert_eq!(
        headset.setup(&setup(STANDARD_IN, GET_INTERFACE, 0, 4, 1), true),
        Some(Reply::In(&[1])),
        "GET_INTERFACE"
    );
    let _ = headset.setup(&setup(STANDARD_OUT, SET_INTERFACE, 0, 3, 0), true);
    assert_eq!(open(&headset), [MICROPHONE_IN], "the uplink alone");
    assert!(headset.microphone_open() && !headset.speaker_open());
    assert_eq!(
        headset.setup(&setup(STANDARD_OUT, SET_INTERFACE, 1, 2, 0), true),
        Some(Reply::Stall),
        "the control interface has no alternate 1"
    );
    assert_eq!(
        headset.setup(&setup(STANDARD_OUT, SET_INTERFACE, 2, 3, 0), true),
        Some(Reply::Stall),
        "nor a stream an alternate 2"
    );
    headset.close();
    assert!(open(&headset).is_empty(), "closed");
}

#[test]
fn other_interfaces_are_the_devices() {
    let mut headset = Headset::new(2);
    for interface in [0, 1, 5] {
        assert_eq!(
            headset.setup(&setup(STANDARD_OUT, SET_INTERFACE, 0, interface, 0), true),
            None,
            "interface {interface}"
        );
    }
    assert_eq!(
        headset.setup(&setup(STANDARD_OUT, SET_INTERFACE, 1, 3, 0), false),
        Some(Reply::Stall),
        "not before a configuration"
    );
    assert_eq!(
        headset.setup(&setup(CLASS_IN, CUR, 0x0100, 0x0100, 4), true),
        None,
        "a class request to another interface"
    );
}

#[test]
fn the_clock_says_48_khz() {
    let mut headset = Headset::new(0);
    let rate = SAMPLE_RATE.to_le_bytes();
    let index = u16::from(SPEAKER_CLOCK) << 8;
    assert_eq!(
        headset.setup(&setup(CLASS_IN, CUR, 0x0100, index, 4), true),
        Some(Reply::In(&rate)),
        "GET_CUR"
    );
    let mut range = [0u8; 14];
    range[0] = 1;
    range[2..6].copy_from_slice(&rate);
    range[6..10].copy_from_slice(&rate);
    assert_eq!(
        headset.setup(&setup(CLASS_IN, RANGE, 0x0100, index, 14), true),
        Some(Reply::In(&range)),
        "GET_RANGE"
    );
    assert_eq!(
        headset.setup(&setup(CLASS_IN, RANGE, 0x0100, index, 2), true),
        Some(Reply::In(&[1, 0])),
        "a range's count first"
    );
    assert_eq!(
        headset.setup(&setup(CLASS_IN, CUR, 0x0200, index, 1), true),
        Some(Reply::In(&[1])),
        "valid"
    );
    assert_eq!(
        headset.setup(&setup(CLASS_OUT, CUR, 0x0100, index, 4), true),
        Some(Reply::Out(4)),
        "SET_CUR"
    );
    assert_eq!(headset.out_data(&rate), Some(Status::Ack), "48 kHz taken");
    assert_eq!(headset.out_data(&rate), None, "nothing more expected");
    let _ = headset.setup(&setup(CLASS_OUT, CUR, 0x0100, index, 4), true);
    assert_eq!(
        headset.out_data(&44_100u32.to_le_bytes()),
        Some(Status::Stall),
        "44.1 kHz refused"
    );
    let terminal = u16::from(USB_OUT_TERMINAL) << 8;
    assert_eq!(
        headset.setup(&setup(CLASS_IN, CUR, 0x0100, terminal, 4), true),
        Some(Reply::Stall),
        "nothing else has controls"
    );
}

#[test]
fn a_setup_ends_a_waiting_set_cur() {
    let mut headset = Headset::new(0);
    let index = u16::from(SPEAKER_CLOCK) << 8;
    let _ = headset.setup(&setup(CLASS_OUT, CUR, 0x0100, index, 4), true);
    let _ = headset.setup(&setup(0x80, 6, 0x0100, 0, 18), true);
    assert_eq!(headset.out_data(&SAMPLE_RATE.to_le_bytes()), None);
}

#[test]
fn feedback_is_48_samples_a_packet() {
    assert_eq!(
        feedback(Speed::High, NOMINAL_FEEDBACK),
        ([0, 0, 0x30, 0], 4),
        "16.16"
    );
    assert_eq!(
        feedback(Speed::Full, NOMINAL_FEEDBACK),
        ([0, 0, 0x0C, 0], 3),
        "10.14"
    );
}
