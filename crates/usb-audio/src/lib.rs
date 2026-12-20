//! A USB Audio Class 2.0 headset function: one mono 48 kHz 16-bit stream
//! each way. The host's audio comes to the device (OUT, asynchronous, with a
//! feedback endpoint, so the host follows the device's clock), and the
//! device's microphone goes to the host (IN).
//!
//! The layout follows the USB Audio 2.0 specification and mirrors the Linux
//! `f_uac2` gadget (`p_chmask=1`, `c_chmask=1`, `srate=48000`, `ssize=2`,
//! asynchronous OUT with feedback), with two changes: no feature units
//! (Linux's volume and mute controls were never applied to the audio), so
//! no interrupt endpoint either; and the terminal types are headphones and
//! a microphone rather than a speaker, which Android classes as a headset
//! rather than a generic USB audio device.
//!
//! This is a part of a device, not a device: [`descriptors`] are the
//! function's share of a configuration (an interface association and three
//! interfaces from a first number the device picks), and [`Headset`]
//! answers the requests addressed to them. The device descriptor, the
//! strings, the other interfaces and chapter 9 are the device's. The
//! control interface is the first; the streams follow, each at alternate
//! setting 0, no endpoints, until the host opens it with alternate
//! setting 1. The audio itself moves through the controller's isochronous
//! endpoints ([`SPEAKER_OUT`], [`FEEDBACK_IN`], [`MICROPHONE_IN`]), with
//! [`feedback`] for the feedback's packets.

#![no_std]

use usb_function::{
    Effect, EndpointInfo, Reply, Setup, Speed, Status, TransferKind,
    setup::{
        ENDPOINT, GET_INTERFACE, INTERFACE, INTERFACE_ASSOCIATION, RECIPIENT_INTERFACE,
        SET_INTERFACE, TYPE_CLASS, TYPE_STANDARD,
    },
};

/// The interfaces the function takes: control, downlink, uplink.
pub const INTERFACES: u8 = 3;
/// The downlink's samples (isochronous OUT, asynchronous).
pub const SPEAKER_OUT: u8 = 0x01;
/// The downlink's feedback: the device's rate (isochronous IN).
pub const FEEDBACK_IN: u8 = 0x81;
/// The uplink's samples (isochronous IN, asynchronous).
pub const MICROPHONE_IN: u8 = 0x82;

/// The sample rate, both ways.
pub const SAMPLE_RATE: u32 = 48_000;
/// Bytes a sample (`bSubslotSize`): 16-bit mono.
const SUBSLOT: u8 = 2;
/// Bytes a sample, for buffers.
pub const SAMPLE_BYTES: usize = SUBSLOT as usize;
/// A packet's samples at the nominal rate: a millisecond's.
const SAMPLES_PER_MILLISECOND: u32 = SAMPLE_RATE / 1000;
/// The same, for buffers.
pub const SAMPLES_PER_PACKET: usize = SAMPLES_PER_MILLISECOND as usize;
/// The largest packet: a millisecond and two samples, so the rate may run
/// up to 4% fast. Linux's gadget allows one sample, for 0.5%.
const PACKET: u16 = 100;
/// High speed: 2^(4-1) microframes, a millisecond.
const HIGH_SPEED_INTERVAL: u8 = 4;
/// Full speed: one frame, a millisecond.
const FULL_SPEED_INTERVAL: u8 = 1;
/// The feedback's size: 16.16 at high speed, 10.14 in three bytes at full.
const HIGH_SPEED_FEEDBACK: u16 = 4;
const FULL_SPEED_FEEDBACK: u16 = 3;

/// The clock sources' IDs, and the terminals'.
const SPEAKER_CLOCK: u8 = 1;
const MICROPHONE_CLOCK: u8 = 2;
const USB_OUT_TERMINAL: u8 = 3;
const HEADPHONES_TERMINAL: u8 = 4;
const MICROPHONE_TERMINAL: u8 = 5;
const USB_IN_TERMINAL: u8 = 6;

const CLASS_AUDIO: u8 = 0x01;
const SUBCLASS_CONTROL: u8 = 0x01;
const SUBCLASS_STREAMING: u8 = 0x02;
/// `IP_VERSION_02_00`.
const PROTOCOL_UAC2: u8 = 0x20;
const CS_INTERFACE: u8 = 0x24;
const CS_ENDPOINT: u8 = 0x25;
/// Audio control descriptor subtypes.
const HEADER: u8 = 0x01;
const INPUT_TERMINAL: u8 = 0x02;
const OUTPUT_TERMINAL: u8 = 0x03;
const CLOCK_SOURCE: u8 = 0x0A;
/// Audio streaming descriptor subtypes.
const AS_GENERAL: u8 = 0x01;
const FORMAT_TYPE: u8 = 0x02;
const EP_GENERAL: u8 = 0x01;
/// `bCategory`: a headset.
const CATEGORY_HEADSET: u8 = 0x04;
/// Terminal types (Universal Serial Bus Device Class Definition for
/// Terminal Types 2.0).
const TERMINAL_STREAMING: u16 = 0x0101;
const TERMINAL_MICROPHONE: u16 = 0x0201;
const TERMINAL_HEADPHONES: u16 = 0x0302;
/// An internal clock at a fixed rate.
const CLOCK_INTERNAL_FIXED: u8 = 0x01;
/// The sampling frequency control, readable and writable, as Linux's.
const CLOCK_FREQUENCY_READ_WRITE: u8 = 0x03;
/// Front left: the channel config Linux's gadget gives mono.
const CHANNEL_CONFIG: u32 = 0x0000_0001;
/// Isochronous, asynchronous.
const ISOCHRONOUS_ASYNC: u8 = 0x05;
/// Isochronous, no synchronisation, a feedback endpoint.
const ISOCHRONOUS_FEEDBACK: u8 = 0x11;

/// Class requests (UAC2 5.2.1) and the clock controls (A.17.1).
const CUR: u8 = 0x01;
const RANGE: u8 = 0x02;
const SAMPLING_FREQUENCY: u8 = 0x01;
const CLOCK_VALID: u8 = 0x02;

const fn low(value: u16) -> u8 {
    value.to_le_bytes()[0]
}

const fn high(value: u16) -> u8 {
    value.to_le_bytes()[1]
}

/// The class-specific audio control descriptors' bytes, header included.
const CONTROL_BYTES: u16 = 9 + 2 * 8 + 2 * 17 + 2 * 12;
/// The function's descriptors' bytes: the interface association, the
/// control interface and its class descriptors, and the two streams.
pub const DESCRIPTOR_BYTES: usize = 8 + 9 + CONTROL_BYTES as usize + 62 + 55;

const fn clock(id: u8) -> [u8; 8] {
    [
        8,
        CS_INTERFACE,
        CLOCK_SOURCE,
        id,
        CLOCK_INTERNAL_FIXED,
        CLOCK_FREQUENCY_READ_WRITE,
        0, // bAssocTerminal
        0, // iClockSource
    ]
}

const fn input_terminal(id: u8, kind: u16, clock: u8) -> [u8; 17] {
    let [c0, c1, c2, c3] = CHANNEL_CONFIG.to_le_bytes();
    [
        17,
        CS_INTERFACE,
        INPUT_TERMINAL,
        id,
        low(kind),
        high(kind),
        0, // bAssocTerminal
        clock,
        1, // bNrChannels
        c0,
        c1,
        c2,
        c3,
        0, // iChannelNames
        0,
        0, // bmControls
        0, // iTerminal
    ]
}

const fn output_terminal(id: u8, kind: u16, source: u8, clock: u8) -> [u8; 12] {
    [
        12,
        CS_INTERFACE,
        OUTPUT_TERMINAL,
        id,
        low(kind),
        high(kind),
        0, // bAssocTerminal
        source,
        clock,
        0,
        0, // bmControls
        0, // iTerminal
    ]
}

const fn interface(number: u8, alternate: u8, endpoints: u8, subclass: u8) -> [u8; 9] {
    [
        9,
        INTERFACE,
        number,
        alternate,
        endpoints,
        CLASS_AUDIO,
        subclass,
        PROTOCOL_UAC2,
        0,
    ]
}

/// A stream's class-specific descriptors: general, then format type I.
const fn stream_format(terminal: u8) -> [u8; 22] {
    let [c0, c1, c2, c3] = CHANNEL_CONFIG.to_le_bytes();
    [
        16,
        CS_INTERFACE,
        AS_GENERAL,
        terminal,
        0, // bmControls
        1, // bFormatType: I
        1,
        0,
        0,
        0, // bmFormats: PCM
        1, // bNrChannels
        c0,
        c1,
        c2,
        c3,
        0, // iChannelNames
        6,
        CS_INTERFACE,
        FORMAT_TYPE,
        1, // bFormatType: I
        SUBSLOT,
        16, // bBitResolution
    ]
}

const fn endpoint(address: u8, attributes: u8, packet: u16, interval: u8) -> [u8; 7] {
    [
        7,
        ENDPOINT,
        address,
        attributes,
        low(packet),
        high(packet),
        interval,
    ]
}

/// The class-specific isochronous endpoint descriptor: nothing to say.
const ISO_ENDPOINT: [u8; 8] = [8, CS_ENDPOINT, EP_GENERAL, 0, 0, 0, 0, 0];

/// Append `part` to `bytes` at `at`: where the next part goes.
#[expect(
    clippy::indexing_slicing,
    reason = "the parts' sizes are constants that add up to DESCRIPTOR_BYTES, which descriptors asserts"
)]
const fn put<const N: usize>(
    bytes: &mut [u8; DESCRIPTOR_BYTES],
    at: usize,
    part: [u8; N],
) -> usize {
    let mut i = 0;
    while i < N {
        bytes[at + i] = part[i];
        i += 1;
    }
    at + N
}

/// The clock sources and terminals, after the control header: where the
/// next part goes.
const fn put_units(bytes: &mut [u8; DESCRIPTOR_BYTES], at: usize) -> usize {
    let mut at = at;
    at = put(bytes, at, clock(SPEAKER_CLOCK));
    at = put(bytes, at, clock(MICROPHONE_CLOCK));
    // The downlink: the USB stream in, to the headphones.
    at = put(
        bytes,
        at,
        input_terminal(USB_OUT_TERMINAL, TERMINAL_STREAMING, SPEAKER_CLOCK),
    );
    at = put(
        bytes,
        at,
        output_terminal(
            HEADPHONES_TERMINAL,
            TERMINAL_HEADPHONES,
            USB_OUT_TERMINAL,
            SPEAKER_CLOCK,
        ),
    );
    // The uplink: the microphone, to the USB stream out.
    at = put(
        bytes,
        at,
        input_terminal(MICROPHONE_TERMINAL, TERMINAL_MICROPHONE, MICROPHONE_CLOCK),
    );
    put(
        bytes,
        at,
        output_terminal(
            USB_IN_TERMINAL,
            TERMINAL_STREAMING,
            MICROPHONE_TERMINAL,
            MICROPHONE_CLOCK,
        ),
    )
}

/// The two streaming interfaces, `speaker` and `speaker + 1`: where the
/// next part goes.
const fn put_streams(
    bytes: &mut [u8; DESCRIPTOR_BYTES],
    at: usize,
    speaker: u8,
    high_speed: bool,
) -> usize {
    let (interval, feedback) = timing(high_speed);
    let microphone = speaker + 1;
    let mut at = at;
    // The downlink, closed, then streaming with its feedback.
    at = put(bytes, at, interface(speaker, 0, 0, SUBCLASS_STREAMING));
    at = put(bytes, at, interface(speaker, 1, 2, SUBCLASS_STREAMING));
    at = put(bytes, at, stream_format(USB_OUT_TERMINAL));
    at = put(
        bytes,
        at,
        endpoint(SPEAKER_OUT, ISOCHRONOUS_ASYNC, PACKET, interval),
    );
    at = put(bytes, at, ISO_ENDPOINT);
    at = put(
        bytes,
        at,
        endpoint(FEEDBACK_IN, ISOCHRONOUS_FEEDBACK, feedback, interval),
    );
    // The uplink, closed, then streaming.
    at = put(bytes, at, interface(microphone, 0, 0, SUBCLASS_STREAMING));
    at = put(bytes, at, interface(microphone, 1, 1, SUBCLASS_STREAMING));
    at = put(bytes, at, stream_format(USB_IN_TERMINAL));
    at = put(
        bytes,
        at,
        endpoint(MICROPHONE_IN, ISOCHRONOUS_ASYNC, PACKET, interval),
    );
    put(bytes, at, ISO_ENDPOINT)
}

/// The endpoints' interval and the feedback's size, at a speed.
const fn timing(high_speed: bool) -> (u8, u16) {
    if high_speed {
        (HIGH_SPEED_INTERVAL, HIGH_SPEED_FEEDBACK)
    } else {
        (FULL_SPEED_INTERVAL, FULL_SPEED_FEEDBACK)
    }
}

/// The function's share of a configuration, for `high_speed` or full
/// speed, with its interfaces numbered from `first`: an interface
/// association over the three, the control interface and its class
/// descriptors, then the downlink and the uplink.
///
/// # Panics
///
/// When `first` leaves no room for three interfaces below 256; in a
/// `const`, that fails the build.
#[must_use]
pub const fn descriptors(first: u8, high_speed: bool) -> [u8; DESCRIPTOR_BYTES] {
    assert!(first <= u8::MAX - INTERFACES, "three interface numbers");
    let mut bytes = [0; DESCRIPTOR_BYTES];
    let mut at = put(
        &mut bytes,
        0,
        [
            8,
            INTERFACE_ASSOCIATION,
            first,
            INTERFACES,
            CLASS_AUDIO,
            0, // bFunctionSubClass: undefined
            PROTOCOL_UAC2,
            0,
        ],
    );
    at = put(&mut bytes, at, interface(first, 0, 0, SUBCLASS_CONTROL));
    at = put(
        &mut bytes,
        at,
        [
            9,
            CS_INTERFACE,
            HEADER,
            0x00,
            0x02, // bcdADC 2.00
            CATEGORY_HEADSET,
            low(CONTROL_BYTES),
            high(CONTROL_BYTES),
            0, // bmControls
        ],
    );
    at = put_units(&mut bytes, at);
    let end = put_streams(&mut bytes, at, first + 1, high_speed);
    assert!(end == DESCRIPTOR_BYTES, "the parts fill the descriptors");
    bytes
}

const fn stream(address: u8, max_packet: u16, interval: u8) -> EndpointInfo {
    EndpointInfo {
        address,
        kind: TransferKind::Isochronous,
        max_packet,
        interval,
    }
}

/// Every endpoint, as [`descriptors`] has them: the downlink, its
/// feedback, the uplink.
#[must_use]
pub const fn endpoints(high_speed: bool) -> [EndpointInfo; 3] {
    let (interval, feedback) = timing(high_speed);
    [
        stream(SPEAKER_OUT, PACKET, interval),
        stream(FEEDBACK_IN, feedback, interval),
        stream(MICROPHONE_IN, PACKET, interval),
    ]
}

/// `GET_CUR` of a clock's sampling frequency.
static RATE: [u8; 4] = SAMPLE_RATE.to_le_bytes();
/// `GET_RANGE` of it: one subrange, minimum and maximum the rate,
/// resolution 0.
static RANGE_BYTES: [u8; 14] = {
    let [r0, r1, r2, r3] = SAMPLE_RATE.to_le_bytes();
    [1, 0, r0, r1, r2, r3, r0, r1, r2, r3, 0, 0, 0, 0]
};

/// The headset's state: each stream's alternate setting, and a `SET_CUR`
/// of the sampling frequency waiting for its data.
#[derive(Clone, Copy, Debug)]
pub struct Headset {
    first: u8,
    speaker: bool,
    microphone: bool,
    frequency_expected: bool,
}

impl Headset {
    /// The function with its interfaces numbered from `first`, as in
    /// [`descriptors`].
    #[must_use]
    pub const fn new(first: u8) -> Self {
        Self {
            first,
            speaker: false,
            microphone: false,
            frequency_expected: false,
        }
    }

    /// Close both streams: for a bus reset and for every `SET_CONFIGURATION`.
    pub const fn close(&mut self) {
        self.speaker = false;
        self.microphone = false;
        self.frequency_expected = false;
    }

    /// Whether the host has the downlink open: it sends audio.
    #[must_use]
    pub const fn speaker_open(&self) -> bool {
        self.speaker
    }

    /// Whether the host has the uplink open: it wants the microphone.
    #[must_use]
    pub const fn microphone_open(&self) -> bool {
        self.microphone
    }

    /// The endpoints the open streams enable, at a speed: the downlink and
    /// its feedback while the downlink is open, then the uplink while it
    /// is; and how many.
    #[must_use]
    pub const fn open_endpoints(&self, high_speed: bool) -> ([EndpointInfo; 3], usize) {
        let [speaker, feedback, microphone] = endpoints(high_speed);
        match (self.speaker, self.microphone) {
            (true, true) => ([speaker, feedback, microphone], 3),
            (true, false) => ([speaker, feedback, microphone], 2),
            (false, true) => ([microphone, speaker, feedback], 1),
            (false, false) => ([speaker, feedback, microphone], 0),
        }
    }

    /// Answer `setup` if it is the function's: `SET_INTERFACE` and
    /// `GET_INTERFACE` on its interfaces while `configured`, and the class
    /// requests to its control interface. `None` leaves it to the device.
    /// A reply borrows nothing, so the device can go on to update itself.
    ///
    /// Give it every SETUP the device gets, before the device's other
    /// parts: a SETUP ends a `SET_CUR` still waiting for its data.
    pub fn setup(&mut self, setup: &Setup, configured: bool) -> Option<Reply<'static>> {
        self.frequency_expected = false;
        let [interface, _] = setup.index.to_le_bytes();
        let own = setup.recipient() == RECIPIENT_INTERFACE
            && setup.index >> 8 == 0
            && interface >= self.first
            && interface - self.first < INTERFACES;
        let class = setup.kind() == TYPE_CLASS
            && setup.recipient() == RECIPIENT_INTERFACE
            && interface == self.first;
        if class {
            return Some(self.class(*setup));
        }
        let interface_request =
            setup.kind() == TYPE_STANDARD && matches!(setup.request, SET_INTERFACE | GET_INTERFACE);
        if !(own && interface_request) {
            return None;
        }
        Some(if configured {
            self.interface_request(*setup, interface - self.first)
        } else {
            Reply::Stall
        })
    }

    /// Take the data stage of the `SET_CUR` [`Headset::setup`] asked for;
    /// `None` if it asked for none.
    pub fn out_data(&mut self, data: &[u8]) -> Option<Status> {
        if !core::mem::replace(&mut self.frequency_expected, false) {
            return None;
        }
        Some(match <[u8; 4]>::try_from(data) {
            Ok(bytes) if u32::from_le_bytes(bytes) == SAMPLE_RATE => Status::Ack,
            _ => Status::Stall,
        })
    }

    /// `SET_INTERFACE` and `GET_INTERFACE` on the function's interface
    /// `offset` past the first: the control interface has alternate
    /// setting 0 only, each stream 0 and 1.
    fn interface_request(&mut self, setup: Setup, offset: u8) -> Reply<'static> {
        let streaming = offset > 0;
        match (setup.request, setup.is_in(), setup.length) {
            (SET_INTERFACE, false, 0) if setup.value == 0 || (streaming && setup.value == 1) => {
                let open = setup.value == 1;
                match offset {
                    1 => self.speaker = open,
                    2 => self.microphone = open,
                    _ => {}
                }
                Reply::Ack(Effect::Interface {
                    interface: self.first + offset,
                    alternate: u8::from(open),
                })
            }
            (GET_INTERFACE, true, 1) => {
                let open = match offset {
                    1 => self.speaker,
                    2 => self.microphone,
                    _ => false,
                };
                answer(if open { &[1] } else { &[0] }, setup.length)
            }
            _ => Reply::Stall,
        }
    }

    /// The clock sources' requests: the sampling frequency, its one range,
    /// and whether the clock is valid. Nothing else has controls.
    fn class(&mut self, setup: Setup) -> Reply<'static> {
        let [_, entity] = setup.index.to_le_bytes();
        let [_channel, control] = setup.value.to_le_bytes();
        if entity != SPEAKER_CLOCK && entity != MICROPHONE_CLOCK {
            return Reply::Stall;
        }
        let bytes: &'static [u8] = match (setup.request, setup.is_in(), control) {
            (CUR, true, SAMPLING_FREQUENCY) => &RATE,
            (RANGE, true, SAMPLING_FREQUENCY) => &RANGE_BYTES,
            (CUR, true, CLOCK_VALID) => &[1],
            (CUR, false, SAMPLING_FREQUENCY) if setup.length == 4 => {
                self.frequency_expected = true;
                return Reply::Out(4);
            }
            _ => return Reply::Stall,
        };
        answer(bytes, setup.length)
    }
}

/// Reply with `bytes`, cut to the host's `length`.
fn answer(bytes: &'static [u8], length: u16) -> Reply<'static> {
    let (reply, _) = bytes.split_at(bytes.len().min(usize::from(length)));
    Reply::In(reply)
}

/// The feedback endpoint's packet for a rate of `samples_per_packet`, a
/// millisecond's samples in 16.16 fixed point: the bytes and how many.
///
/// High speed: samples per packet in 16.16, as Linux's gadget sends it and
/// Windows and macOS require (Linux hosts take samples per microframe as
/// well). Full speed: samples per frame in 10.14, in three bytes.
#[must_use]
pub const fn feedback(speed: Speed, samples_per_packet: u32) -> ([u8; 4], usize) {
    match speed {
        Speed::High => (samples_per_packet.to_le_bytes(), 4),
        Speed::Full => ((samples_per_packet >> 2).to_le_bytes(), 3),
    }
}

/// [`feedback`]'s nominal rate: 48.0 samples a packet.
pub const NOMINAL_FEEDBACK: u32 = SAMPLES_PER_MILLISECOND << 16;

#[cfg(test)]
mod tests;
