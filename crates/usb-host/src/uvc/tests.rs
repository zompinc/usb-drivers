use std::vec;
use std::vec::Vec;

use super::*;

/// The configuration descriptor of the Genius PC-W3 webcam (`0458:6006`),
/// rebuilt byte for byte from Windows' `USBView` report of it, read on
/// 2026-12-21: every descriptor's length matches its `bLength`, and the
/// whole its `wTotalLength`.
pub(crate) const PC_W3: [u8; 720] = [
    0x09, 0x02, 0xd0, 0x02, 0x04, 0x01, 0x00, 0x80, 0x80, 0x08, 0x0b, 0x00, 0x02, 0x0e, 0x03, 0x00,
    0x02, 0x09, 0x04, 0x00, 0x00, 0x01, 0x0e, 0x01, 0x00, 0x02, 0x0d, 0x24, 0x01, 0x00, 0x01, 0x4f,
    0x00, 0x80, 0xc3, 0xc9, 0x01, 0x01, 0x01, 0x12, 0x24, 0x02, 0x01, 0x01, 0x02, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x0a, 0x00, 0x00, 0x0b, 0x24, 0x05, 0x02, 0x01, 0x00, 0x00,
    0x02, 0x7f, 0x14, 0x00, 0x09, 0x24, 0x03, 0x03, 0x01, 0x01, 0x00, 0x02, 0x00, 0x1c, 0x24, 0x06,
    0x04, 0x5d, 0xc7, 0x17, 0xa9, 0x19, 0x41, 0xda, 0x11, 0xae, 0x0e, 0x00, 0x0d, 0x56, 0xac, 0x7b,
    0x4c, 0x09, 0x01, 0x01, 0x03, 0x59, 0x80, 0x80, 0x00, 0x07, 0x05, 0x81, 0x03, 0x10, 0x00, 0x05,
    0x05, 0x25, 0x03, 0x0a, 0x00, 0x09, 0x04, 0x01, 0x00, 0x00, 0x0e, 0x02, 0x00, 0x00, 0x0f, 0x24,
    0x01, 0x02, 0x5d, 0x01, 0x82, 0x00, 0x03, 0x02, 0x01, 0x00, 0x01, 0x00, 0x00, 0x0b, 0x24, 0x06,
    0x01, 0x04, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x1e, 0x24, 0x07, 0x01, 0x00, 0x00, 0x05, 0xd0,
    0x02, 0x00, 0x00, 0x5e, 0x1a, 0x00, 0x00, 0x5e, 0x1a, 0x00, 0x20, 0x1c, 0x00, 0x15, 0x16, 0x05,
    0x00, 0x01, 0x15, 0x16, 0x05, 0x00, 0x1e, 0x24, 0x07, 0x02, 0x00, 0x80, 0x07, 0x38, 0x04, 0x00,
    0x80, 0x53, 0x3b, 0x00, 0x80, 0x53, 0x3b, 0x00, 0x48, 0x3f, 0x00, 0x15, 0x16, 0x05, 0x00, 0x01,
    0x15, 0x16, 0x05, 0x00, 0x1e, 0x24, 0x07, 0x03, 0x00, 0x80, 0x02, 0xe0, 0x01, 0x00, 0x00, 0xca,
    0x08, 0x00, 0x00, 0xca, 0x08, 0x00, 0x60, 0x09, 0x00, 0x15, 0x16, 0x05, 0x00, 0x01, 0x15, 0x16,
    0x05, 0x00, 0x1e, 0x24, 0x07, 0x04, 0x00, 0xa0, 0x05, 0x38, 0x04, 0x00, 0xa0, 0x7e, 0x2c, 0x00,
    0xa0, 0x7e, 0x2c, 0x00, 0x76, 0x2f, 0x00, 0x15, 0x16, 0x05, 0x00, 0x01, 0x15, 0x16, 0x05, 0x00,
    0x16, 0x24, 0x03, 0x00, 0x04, 0x00, 0x05, 0xd0, 0x02, 0x80, 0x07, 0x38, 0x04, 0x80, 0x02, 0xe0,
    0x01, 0xa0, 0x05, 0x38, 0x04, 0x00, 0x06, 0x24, 0x0d, 0x01, 0x01, 0x04, 0x1b, 0x24, 0x04, 0x02,
    0x04, 0x59, 0x55, 0x59, 0x32, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
    0x71, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x1e, 0x24, 0x05, 0x01, 0x00, 0x00, 0x05, 0xd0, 0x02,
    0x00, 0x00, 0xca, 0x08, 0x00, 0x00, 0xca, 0x08, 0x00, 0x20, 0x1c, 0x00, 0x40, 0x42, 0x0f, 0x00,
    0x01, 0x40, 0x42, 0x0f, 0x00, 0x1e, 0x24, 0x05, 0x02, 0x00, 0x80, 0x07, 0x38, 0x04, 0x00, 0x40,
    0xe3, 0x09, 0x00, 0x40, 0xe3, 0x09, 0x00, 0x48, 0x3f, 0x00, 0x80, 0x84, 0x1e, 0x00, 0x01, 0x80,
    0x84, 0x1e, 0x00, 0x1e, 0x24, 0x05, 0x03, 0x00, 0x80, 0x02, 0xe0, 0x01, 0x00, 0x00, 0xca, 0x08,
    0x00, 0x00, 0xca, 0x08, 0x00, 0x60, 0x09, 0x00, 0x15, 0x16, 0x05, 0x00, 0x01, 0x15, 0x16, 0x05,
    0x00, 0x1e, 0x24, 0x05, 0x04, 0x00, 0xa0, 0x05, 0x38, 0x04, 0x00, 0x20, 0xe6, 0x08, 0x00, 0x20,
    0xe6, 0x08, 0x00, 0x76, 0x2f, 0x00, 0x6b, 0x6e, 0x19, 0x00, 0x01, 0x6b, 0x6e, 0x19, 0x00, 0x16,
    0x24, 0x03, 0x00, 0x04, 0x00, 0x05, 0xd0, 0x02, 0x80, 0x07, 0x38, 0x04, 0x80, 0x02, 0xe0, 0x01,
    0xa0, 0x05, 0x38, 0x04, 0x00, 0x06, 0x24, 0x0d, 0x01, 0x01, 0x04, 0x09, 0x04, 0x01, 0x01, 0x01,
    0x0e, 0x02, 0x00, 0x00, 0x07, 0x05, 0x82, 0x05, 0x80, 0x00, 0x01, 0x09, 0x04, 0x01, 0x02, 0x01,
    0x0e, 0x02, 0x00, 0x00, 0x07, 0x05, 0x82, 0x05, 0x00, 0x02, 0x01, 0x09, 0x04, 0x01, 0x03, 0x01,
    0x0e, 0x02, 0x00, 0x00, 0x07, 0x05, 0x82, 0x05, 0x00, 0x04, 0x01, 0x09, 0x04, 0x01, 0x04, 0x01,
    0x0e, 0x02, 0x00, 0x00, 0x07, 0x05, 0x82, 0x05, 0x00, 0x0b, 0x01, 0x09, 0x04, 0x01, 0x05, 0x01,
    0x0e, 0x02, 0x00, 0x00, 0x07, 0x05, 0x82, 0x05, 0x00, 0x0c, 0x01, 0x09, 0x04, 0x01, 0x06, 0x01,
    0x0e, 0x02, 0x00, 0x00, 0x07, 0x05, 0x82, 0x05, 0x80, 0x13, 0x01, 0x09, 0x04, 0x01, 0x07, 0x01,
    0x0e, 0x02, 0x00, 0x00, 0x07, 0x05, 0x82, 0x05, 0x00, 0x14, 0x01, 0x08, 0x0b, 0x02, 0x02, 0x01,
    0x02, 0x00, 0x04, 0x09, 0x04, 0x02, 0x00, 0x00, 0x01, 0x01, 0x00, 0x04, 0x09, 0x24, 0x01, 0x00,
    0x01, 0x28, 0x00, 0x01, 0x03, 0x0c, 0x24, 0x02, 0x01, 0x05, 0x02, 0x00, 0x02, 0x03, 0x00, 0x00,
    0x00, 0x0a, 0x24, 0x06, 0x02, 0x01, 0x01, 0x00, 0x03, 0x03, 0x00, 0x09, 0x24, 0x03, 0x03, 0x01,
    0x01, 0x00, 0x02, 0x00, 0x09, 0x04, 0x03, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x09, 0x04, 0x03,
    0x01, 0x01, 0x01, 0x02, 0x00, 0x00, 0x07, 0x24, 0x01, 0x03, 0x01, 0x01, 0x00, 0x23, 0x24, 0x02,
    0x01, 0x02, 0x02, 0x10, 0x09, 0x40, 0x1f, 0x00, 0x11, 0x2b, 0x00, 0xe0, 0x2e, 0x00, 0x80, 0x3e,
    0x00, 0x22, 0x56, 0x00, 0xc0, 0x5d, 0x00, 0x00, 0x7d, 0x00, 0x44, 0xac, 0x00, 0x80, 0xbb, 0x00,
    0x09, 0x05, 0x83, 0x01, 0xc2, 0x00, 0x04, 0x00, 0x00, 0x07, 0x25, 0x01, 0x01, 0x00, 0x00, 0x00,
];

#[test]
fn the_pc_w3_has_mjpeg_and_yuy2_and_seven_alternate_settings() {
    let camera = Camera::parse(&PC_W3).expect("a camera");
    assert_eq!(
        (camera.control, camera.streaming, camera.endpoint),
        (0, 1, 0x82)
    );
    assert_eq!(camera.version, 0x0100);
    assert_eq!(probe_length(camera.version), 26);
    let sizes: Vec<(Kind, u16, u16)> = camera
        .frames()
        .iter()
        .map(|f| (f.kind, f.width, f.height))
        .collect();
    assert_eq!(
        sizes,
        [
            (Kind::Mjpeg, 1280, 720),
            (Kind::Mjpeg, 1920, 1080),
            (Kind::Mjpeg, 640, 480),
            (Kind::Mjpeg, 1440, 1080),
            (Kind::Yuy2, 1280, 720),
            (Kind::Yuy2, 1920, 1080),
            (Kind::Yuy2, 640, 480),
            (Kind::Yuy2, 1440, 1080),
        ]
    );
    let vga = camera.frame(Kind::Mjpeg, 640, 480).expect("640x480");
    assert_eq!((vga.format, vga.index), (1, 3));
    assert_eq!(vga.interval, 333_333, "30 frames a second");
    assert_eq!(vga.max_bytes, 640 * 480 * 2);
    let yuy2 = camera.frame(Kind::Yuy2, 1280, 720).expect("720p");
    assert_eq!((yuy2.format, yuy2.index, yuy2.interval), (2, 1, 1_000_000));
    let bytes: Vec<(u8, u32)> = camera
        .alternates()
        .iter()
        .map(|a| (a.setting, a.bytes()))
        .collect();
    assert_eq!(
        bytes,
        [
            (1, 128),
            (2, 512),
            (3, 1024),
            (4, 2 * 768),
            (5, 2 * 1024),
            (6, 3 * 896),
            (7, 3 * 1024)
        ]
    );
}

#[test]
fn the_smallest_alternate_setting_that_carries_the_payload_is_taken() {
    let camera = Camera::parse(&PC_W3).expect("a camera");
    let setting = |payload, largest, transactions| {
        camera
            .alternate_for(payload, largest, transactions)
            .map(|(a, enough)| (a.setting, enough))
    };
    assert_eq!(setting(100, 1024, 1), Some((1, true)));
    assert_eq!(setting(512, 1024, 1), Some((2, true)));
    assert_eq!(setting(600, 1024, 1), Some((3, true)));
    assert_eq!(
        setting(3072, 1024, 1),
        Some((3, false)),
        "no more than one transaction"
    );
    assert_eq!(setting(1100, 1024, 3), Some((4, true)), "2 x 768");
    assert_eq!(setting(2500, 1024, 3), Some((6, true)), "3 x 896");
    assert_eq!(setting(3072, 1024, 3), Some((7, true)));
    assert_eq!(setting(1600, 1024, 2), Some((5, true)), "two at most");
    assert_eq!(setting(3072, 1024, 2), Some((5, false)));
    assert_eq!(
        setting(600, 512, 3),
        Some((2, false)),
        "no more than the controller moves"
    );
    assert_eq!(setting(100, 64, 3), None);
}

#[test]
fn a_descriptor_cut_short_or_without_video_is_no_camera() {
    assert_eq!(
        Camera::parse(&PC_W3[..100]),
        None,
        "no streaming interface yet"
    );
    assert_eq!(Camera::parse(&crate::uac::tests::LUDOS), None);
    let cut = Camera::parse(&PC_W3[..500]).expect("the first alternate settings came whole");
    assert_eq!(cut.frames().len(), 8);
    assert!(cut.alternates().len() < 7);
}

#[test]
fn a_frame_of_another_kind_than_its_format_is_left_out() {
    let mut bytes = PC_W3;
    // The first MJPEG frame descriptor made an uncompressed one.
    let at = PC_W3
        .windows(3)
        .position(|w| w == [0x1e, 0x24, 0x07])
        .expect("an MJPEG frame");
    bytes[at + 2] = 0x05;
    let camera = Camera::parse(&bytes).expect("a camera");
    assert_eq!(camera.frames().len(), 7);
    assert_eq!(camera.frame(Kind::Mjpeg, 1280, 720), None);
}

#[test]
fn a_probe_goes_out_and_comes_back_in_its_fields() {
    let camera = Camera::parse(&PC_W3).expect("a camera");
    let frame = camera.frame(Kind::Mjpeg, 640, 480).expect("640x480");
    let bytes = Probe::of(&frame).to_bytes();
    assert_eq!(bytes[..8], [1, 0, 1, 3, 0x15, 0x16, 0x05, 0]);
    let mut answer = bytes;
    answer[18..26].copy_from_slice(&[0, 0x60, 0x09, 0, 0x00, 0x0C, 0, 0]);
    let probe = Probe::parse(&answer[..26]).expect("26 bytes");
    assert_eq!((probe.format, probe.frame, probe.interval), (1, 3, 333_333));
    assert_eq!(probe.max_frame_bytes, 0x9_6000);
    assert_eq!(probe.max_payload, 0xC00);
    assert_eq!(Probe::parse(&answer[..25]), None, "short");
    assert_eq!(probe_length(0x0110), 34);
    assert_eq!(probe_length(0x0150), 48);
    assert_eq!(set_cur(PROBE, 1, 26).bytes(), [0x21, 1, 0, 1, 1, 0, 26, 0]);
    assert_eq!(
        get_cur(COMMIT, 1, 26).bytes(),
        [0xA1, 0x81, 0, 2, 1, 0, 26, 0]
    );
}

/// A packet with a two-byte header of `info` and `data`.
fn packet(info: u8, data: &[u8]) -> Vec<u8> {
    let mut bytes = vec![2, 0x80 | info];
    bytes.extend_from_slice(data);
    bytes
}

#[test]
fn frames_end_at_their_end_of_frame_bit() {
    let mut frames = Frames::new();
    let first = packet(0, &[1, 2, 3]);
    let p = frames.push(&first);
    assert_eq!((p.before, p.data, p.ended), (None, &[1, 2, 3][..], None));
    let last = packet(EOF, &[4]);
    let p = frames.push(&last);
    assert_eq!(
        p.ended,
        Some(Ended {
            bytes: 4,
            error: false
        })
    );
    let next = packet(FID | EOF, &[5, 6]);
    assert_eq!(
        frames.push(&next).ended,
        Some(Ended {
            bytes: 2,
            error: false
        })
    );
}

#[test]
fn a_frame_without_its_end_ends_when_the_frame_id_turns() {
    let mut frames = Frames::new();
    let _ = frames.push(&packet(0, &[1, 2]));
    let turned = packet(FID, &[3]);
    let p = frames.push(&turned);
    assert_eq!(
        p.before,
        Some(Ended {
            bytes: 2,
            error: false
        })
    );
    assert_eq!(p.data, &[3]);
    assert_eq!(p.ended, None);
}

#[test]
fn errors_lost_packets_and_bad_headers_mark_the_frame() {
    let mut frames = Frames::new();
    let _ = frames.push(&packet(ERR, &[1]));
    assert_eq!(
        frames.push(&packet(EOF, &[2])).ended,
        Some(Ended {
            bytes: 2,
            error: true
        })
    );
    let _ = frames.push(&packet(FID, &[1]));
    frames.lost();
    assert_eq!(
        frames.push(&packet(FID | EOF, &[])).ended,
        Some(Ended {
            bytes: 1,
            error: true
        })
    );
    let _ = frames.push(&packet(0, &[1]));
    let p = frames.push(&[200, 0x80, 1, 2]);
    assert_eq!(
        p.data,
        &[] as &[u8],
        "a header past the packet carries nothing"
    );
    let p = frames.push(&[1, 0x80, 5]);
    assert_eq!(
        p.data,
        &[] as &[u8],
        "a header shorter than its own two bytes"
    );
    assert_eq!(
        frames.push(&packet(EOF, &[])).ended,
        Some(Ended {
            bytes: 1,
            error: true
        })
    );
    assert_eq!(
        frames.push(&[]),
        Payload {
            before: None,
            data: &[],
            ended: None
        }
    );
}

#[test]
fn a_packet_lost_between_frames_marks_the_next() {
    let mut frames = Frames::new();
    let _ = frames.push(&packet(EOF, &[1]));
    frames.lost();
    assert_eq!(
        frames.push(&packet(FID | EOF, &[2])).ended,
        Some(Ended {
            bytes: 1,
            error: true
        }),
        "its start may be missing"
    );
}

/// The PC-W3's descriptor with `insert` put in at the first `before`.
fn with_inserted(before: &[u8], insert: &[u8]) -> Vec<u8> {
    let at = PC_W3
        .windows(before.len())
        .position(|w| w == before)
        .expect("in the descriptor");
    let mut bytes = PC_W3[..at].to_vec();
    bytes.extend_from_slice(insert);
    bytes.extend_from_slice(&PC_W3[at..]);
    let total = bytes.len() as u16;
    bytes[2..4].copy_from_slice(&total.to_le_bytes());
    bytes
}

#[test]
fn a_streaming_interface_before_the_control_interface_is_not_ours() {
    // Interface 5, video streaming, before the camera's IAD.
    let stray = [
        9, 4, 5, 0, 0, 0x0E, 2, 0, 0, //
        14, 0x24, 1, 1, 14, 0, 0x85, 0, 3, 0, 0, 0, 1, 0, //
        9, 4, 5, 1, 1, 0x0E, 2, 0, 0, //
        7, 5, 0x85, 5, 64, 0, 1,
    ];
    let bytes = with_inserted(&[8, 0x0B], &stray);
    let camera = Camera::parse(&bytes).expect("a camera");
    assert_eq!((camera.streaming, camera.endpoint), (1, 0x82));
    assert_eq!(camera.alternates().len(), 7);
    assert!(camera.alternates().iter().all(|a| a.packet() != 64));
}

#[test]
fn frames_after_a_format_not_read_belong_to_none() {
    let mut bytes = PC_W3;
    // The YUY2 format made a frame-based one, and its frames MJPEG ones.
    let at = PC_W3
        .windows(3)
        .position(|w| w == [0x1b, 0x24, 0x04])
        .expect("the YUY2 format");
    bytes[at + 2] = 0x10;
    for (i, window) in PC_W3.windows(3).enumerate() {
        if window == [0x1e, 0x24, 0x05] {
            bytes[i + 2] = 0x07;
        }
    }
    let camera = Camera::parse(&bytes).expect("a camera");
    assert_eq!(camera.frames().len(), 4, "only the MJPEG format's own");
}

#[test]
fn an_endpoint_other_than_the_headers_is_no_alternate() {
    let mut bytes = PC_W3;
    let at = PC_W3
        .windows(4)
        .position(|w| w == [7, 5, 0x82, 5])
        .expect("the first alternate's endpoint");
    bytes[at + 2] = 0x84;
    let camera = Camera::parse(&bytes).expect("a camera");
    assert_eq!(camera.alternates().len(), 6);
    assert!(camera.alternates().iter().all(|a| a.setting != 1));
}

#[test]
fn an_alternate_of_no_bytes_is_never_taken() {
    let mut bytes = PC_W3;
    let at = PC_W3
        .windows(6)
        .position(|w| w == [7, 5, 0x82, 5, 0x80, 0])
        .expect("the first alternate's endpoint");
    bytes[at + 4] = 0;
    let camera = Camera::parse(&bytes).expect("a camera");
    assert_eq!(
        camera.alternate_for(0, 1024, 1).map(|(a, _)| a.setting),
        Some(2)
    );
}

#[test]
fn an_end_of_frame_with_nothing_in_it_is_no_frame() {
    let mut frames = Frames::new();
    assert_eq!(frames.push(&packet(EOF, &[])).ended, None);
}

/// Where the PC-W3's camera terminal starts in its descriptor, and its
/// length.
const TERMINAL: std::ops::Range<usize> = 39..57;

#[test]
fn the_pc_w3_takes_its_exposure_at_terminal_1() {
    assert_eq!(PC_W3[TERMINAL][..6], [18, 0x24, 2, 1, 1, 2]);
    let terminal = Camera::parse(&PC_W3).expect("a camera").terminal;
    assert_eq!(
        terminal,
        Some(Terminal {
            id: 1,
            controls: 0x0A
        })
    );
}

#[test]
fn a_terminal_that_takes_no_exposure_is_left_out() {
    let changed = |at: usize, to: u8| {
        let mut bytes = PC_W3;
        bytes[TERMINAL][at] = to;
        Camera::parse(&bytes).expect("a camera").terminal
    };
    assert_eq!(changed(4, 2), None, "another input than a camera");
    assert_eq!(changed(2, 3), None, "an output");
    assert_eq!(changed(14, 0), None, "no control bits");
    assert_eq!(changed(15, 0xFF - HAS_AE_MODE), None, "no exposure mode");
    assert_eq!(changed(3, 0), None, "the interface itself is entity 0");
    // One too short to have control bits: the bytes after it are not its.
    let mut bytes = PC_W3.to_vec();
    bytes[TERMINAL.start] = 15;
    let _ = bytes.splice(TERMINAL.start + 15..TERMINAL.end, [3, HAS_AE_MODE, 0]);
    assert_eq!(Camera::parse(&bytes).expect("a camera").terminal, None);
}

#[test]
fn the_first_terminal_of_the_right_interface_takes_the_exposure() {
    // Another function's terminal, in an audio control interface before it,
    // and a second camera terminal after the first.
    let mut other = PC_W3[TERMINAL].to_vec();
    other[3] = 9;
    let audio = [&[9, 4, 7, 0, 0, 1, 1, 0, 0][..], &other].concat();
    let mut bytes = PC_W3.to_vec();
    let _ = bytes.splice(TERMINAL.end..TERMINAL.end, other);
    let _ = bytes.splice(9..9, audio);
    let terminal = Camera::parse(&bytes).expect("a camera").terminal;
    assert_eq!(terminal.map(|terminal| terminal.id), Some(1));
}

#[test]
fn another_video_functions_terminal_does_not_take_the_exposure() {
    let mut bytes = PC_W3.to_vec();
    let second = [
        &[9, 4, 7, 0, 0, VIDEO, VIDEO_CONTROL, 0, 0][..],
        &PC_W3[TERMINAL],
    ]
    .concat();
    bytes.extend_from_slice(&second);
    // The first function's own takes none.
    bytes[TERMINAL][15] = 0;
    assert_eq!(Camera::parse(&bytes).expect("a camera").terminal, None);
}

#[test]
fn a_video_function_that_streams_nothing_is_passed_over() {
    // Its control interface, UVC 1.5 with a terminal 9, before the camera's.
    let mut terminal = PC_W3[TERMINAL].to_vec();
    terminal[3] = 9;
    let before = [
        &[9, 4, 7, 0, 0, VIDEO, VIDEO_CONTROL, 0, 0][..],
        &[13, 0x24, VC_HEADER, 0x50, 1, 0, 0, 0, 0, 0, 0, 1, 1],
        &terminal,
    ]
    .concat();
    let mut bytes = PC_W3.to_vec();
    let _ = bytes.splice(9..9, before);
    assert_eq!(Camera::parse(&bytes), Camera::parse(&PC_W3));
}

/// The configuration descriptor of an Arducam IMX462 camera: MJPEG and YUY2
/// on interface 1, H.264 on interface 2, and a microphone.
const IMX462: &[u8] = include_bytes!("imx462.bin");

#[test]
fn h264_on_an_interface_of_its_own_is_found_when_asked_for() {
    let camera = Camera::parse_with(IMX462, Kind::H264).expect("a camera");
    assert_eq!(
        (camera.control, camera.streaming, camera.endpoint),
        (0, 2, 0x82)
    );
    let sizes: Vec<_> = camera
        .frames()
        .iter()
        .map(|f| (f.width, f.height))
        .collect();
    assert_eq!(sizes, [(1920, 1080), (1280, 720), (640, 480), (640, 360)]);
    for frame in camera.frames() {
        assert_eq!(
            (frame.kind, frame.interval, frame.max_bytes),
            (Kind::H264, 333_333, 0)
        );
    }
    assert_eq!(camera.alternates().len(), 6);
    let probe = Probe::of(&camera.frame(Kind::H264, 1280, 720).expect("720 lines"));
    assert_eq!((probe.format, probe.frame, probe.interval), (1, 2, 333_333));
}

#[test]
fn the_first_streaming_interface_is_the_one_unless_asked() {
    let camera = Camera::parse(IMX462).expect("a camera");
    assert_eq!((camera.streaming, camera.endpoint), (1, 0x81));
    assert_eq!(camera.frame(Kind::H264, 1280, 720), None);
    let mjpeg = Camera::parse_with(IMX462, Kind::Mjpeg).expect("a camera");
    assert_eq!((mjpeg.streaming, mjpeg.endpoint), (1, 0x81));
    let (first, others) = camera.frames().split_at(4);
    assert_eq!(mjpeg.frames(), first);
    assert!(others.iter().all(|f| f.kind == Kind::Yuy2));
    assert_eq!(Camera::parse_with(&PC_W3, Kind::H264), None);
}

/// A streaming interface with `first`'s and then `second`'s formats: each a
/// format of `count` frame sizes, 1 to `count` pixels across.
fn with_formats(formats: [(Kind, u8); 2]) -> Vec<u8> {
    let mut bytes = std::vec![
        9, 4, 0, 0, 0, 0x0E, 1, 0, 0, // the control interface
        9, 4, 1, 0, 0, 0x0E, 2, 0, 0, // the streaming interface
        7, 0x24, 1, 2, 0, 0, 0x81,
    ];
    for (index, (kind, count)) in (1..).zip(formats) {
        let (length, format, frame) = match kind {
            Kind::H264 => (28, 0x10, 0x11),
            _ => (11, 6, 7),
        };
        let mut descriptor = [0; 28];
        descriptor[..5].copy_from_slice(&[length, 0x24, format, index, count]);
        if kind == Kind::H264 {
            descriptor[5..21].copy_from_slice(&H264);
        }
        bytes.extend(&descriptor[..usize::from(length)]);
        for size in 1..=count {
            let mut descriptor = [0; 30];
            descriptor[..8].copy_from_slice(&[30, 0x24, frame, size, 0, size, 0, 1]);
            bytes.extend(descriptor);
        }
    }
    bytes.extend([9, 4, 1, 1, 1, 0x0E, 2, 0, 0]);
    bytes.extend([7, 5, 0x81, 1, 0, 2, 1]);
    bytes
}

#[test]
fn many_sizes_of_one_kind_leave_room_for_the_other() {
    let many = u8::try_from(MAX_FRAMES).unwrap();
    let bytes = with_formats([(Kind::H264, many), (Kind::Mjpeg, 1)]);
    let camera = Camera::parse(&bytes).expect("a camera");
    assert!(camera.frame(Kind::Mjpeg, 1, 1).is_some());
    let bytes = with_formats([(Kind::Mjpeg, many), (Kind::H264, 1)]);
    let camera = Camera::parse_with(&bytes, Kind::H264).expect("a camera");
    assert!(camera.frame(Kind::H264, 1, 1).is_some());
}

#[test]
fn another_frame_based_format_is_not_h264() {
    let mut bytes = IMX462.to_vec();
    let at = bytes
        .windows(4)
        .position(|w| w == b"H264")
        .expect("its GUID");
    bytes[at + 3] = b'5';
    assert_eq!(Camera::parse_with(&bytes, Kind::H264), None);
}

#[test]
fn no_descriptor_cut_short_or_with_a_wrong_byte_panics() {
    for end in 0..IMX462.len() {
        let _ = Camera::parse_with(&IMX462[..end], Kind::H264);
    }
    let mut bytes = IMX462.to_vec();
    for at in 0..bytes.len() {
        for wrong in [0, 1, 0x7f, 0xff] {
            let was = std::mem::replace(&mut bytes[at], wrong);
            let _ = Camera::parse_with(&bytes, Kind::H264);
            bytes[at] = was;
        }
    }
}
