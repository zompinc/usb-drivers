//! A USB Audio Class 2.0 headset, as usb-drivers' DWC3 driver carries it: what a
//! phone sees when it is plugged into the call recorder. One mono 48 kHz
//! 16-bit stream each way: the phone's downlink to the device (OUT, with a
//! feedback endpoint, so the phone follows the device's clock), and the
//! device's microphone to the phone (IN).
//!
//! The layout follows the USB Audio 2.0 specification, and mirrors the
//! Linux `f_uac2` gadget that worked with a phone in the call recorder's
//! Linux prototype (`p_chmask=1`, `c_chmask=1`, `srate=48000`, `ssize=2`,
//! asynchronous OUT with feedback), with two changes: no feature units
//! (Linux's volume and mute controls were never applied to the audio), so
//! no interrupt endpoint either; and the terminal types are headphones and
//! a microphone rather than a speaker, which Android classes as a headset
//! rather than a generic USB audio device.
//!
//! Interfaces: 0, audio control; 1, the downlink stream; 2, the uplink
//! stream. Each stream is at alternate setting 0, no endpoints, until the
//! host opens it with alternate setting 1, and the controller is told with
//! [`Effect::Interface`]. Interface 3 is [`hand_back`]'s, which lets the PC
//! send the program back to the loader. Chapter 9 is usb-function's
//! [`Standard`], but for `SET_INTERFACE` and `GET_INTERFACE`, which this
//! function answers, and the BOS descriptor, which [`hand_back`] does.

use dwc3_device::usb_function::{
    Effect, EndpointInfo, Function, Reply, Setup, Speed, Status, TransferKind,
    setup::{
        CONFIGURATION, DEVICE, DEVICE_QUALIFIER, ENDPOINT, GET_INTERFACE, INTERFACE,
        INTERFACE_ASSOCIATION, RECIPIENT_INTERFACE, SET_INTERFACE, TYPE_CLASS, TYPE_STANDARD,
    },
    standard::{Descriptors, Standard, State},
};

use super::{
    hand_back::{self, Answer},
    mtp::{self, Request},
    serial::{PRODUCT, VENDOR},
};

/// `bcdDevice`: not the console's 0x0100, under the same test IDs, so a
/// host that cached the console's descriptors by ID and release reads
/// these afresh; 2.01 since the hand-back interface, 2.02 since the
/// device class moved to the interfaces, 2.03 since the MTP interface.
const RELEASE: u16 = 0x0203;
/// String 1.
pub const MANUFACTURER_STRING: &str = "Zomp";
/// String 2.
pub const PRODUCT_STRING: &str = "Call Recorder";

/// The audio control interface, which clock requests go to.
pub const CONTROL_INTERFACE: u8 = 0;
/// The downlink: the host's audio to the device.
pub const SPEAKER_INTERFACE: u8 = 1;
/// The uplink: the device's microphone to the host.
pub const MICROPHONE_INTERFACE: u8 = 2;
/// The hand-back interface ([`hand_back`]).
pub const HAND_BACK_INTERFACE: u8 = 3;
/// The MTP interface, through which a host browses the recordings.
pub const MTP_INTERFACE: u8 = 4;
/// The MTP interface's name: string 4, after the serial number.
const MTP_STRING: u8 = 4;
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

const CONTROL_PACKET: u8 = 64;
/// Bus powered: the phone powers the board.
const ATTRIBUTES_BUS_POWERED: u8 = 0x80;
/// 500 mA, in units of 2 mA.
const MAX_POWER: u8 = 250;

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

/// Class requests (UAC2 §5.2.1) and the clock controls (A.17.1).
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

/// The device descriptor. The class is in the interfaces, not here: the
/// code for interface associations (0xEF, 2, 1) is also a webcam's, and
/// Android offered the phone's camera apps for the headset.
const DEVICE_DESCRIPTOR: [u8; 18] = [
    18,
    DEVICE,
    0x01,
    0x02, // bcdUSB 2.01: there is a BOS descriptor
    0x00,
    0x00,
    0x00, // the class is the interfaces'
    CONTROL_PACKET,
    low(VENDOR),
    high(VENDOR),
    low(PRODUCT),
    high(PRODUCT),
    low(RELEASE),
    high(RELEASE),
    1, // iManufacturer
    2, // iProduct
    3, // iSerialNumber
    1, // bNumConfigurations
];

/// The device qualifier.
const QUALIFIER: [u8; 10] = [
    10,
    DEVICE_QUALIFIER,
    0x00,
    0x02,
    0x00,
    0x00,
    0x00,
    CONTROL_PACKET,
    1,
    0,
];

/// The class-specific audio control descriptors' bytes, header included.
const CONTROL_BYTES: u16 = 9 + 2 * 8 + 2 * 17 + 2 * 12;
/// The whole configuration's.
const CONFIGURATION_BYTES: usize =
    9 + 8 + 9 + CONTROL_BYTES as usize + 62 + 55 + 9 + mtp::DESCRIPTOR_BYTES;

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
    let config = CHANNEL_CONFIG.to_le_bytes();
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
        config[0],
        config[1],
        config[2],
        config[3],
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
    let config = CHANNEL_CONFIG.to_le_bytes();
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
        config[0],
        config[1],
        config[2],
        config[3],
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
const fn put<const N: usize>(
    bytes: &mut [u8; CONFIGURATION_BYTES],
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
const fn put_units(bytes: &mut [u8; CONFIGURATION_BYTES], at: usize) -> usize {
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
    at = put(
        bytes,
        at,
        output_terminal(
            USB_IN_TERMINAL,
            TERMINAL_STREAMING,
            MICROPHONE_TERMINAL,
            MICROPHONE_CLOCK,
        ),
    );
    at
}

/// The two streaming interfaces: where the next part goes.
const fn put_streams(
    bytes: &mut [u8; CONFIGURATION_BYTES],
    at: usize,
    interval: u8,
    feedback: u16,
) -> usize {
    let mut at = at;
    // Interface 1: the downlink, closed, then streaming with its feedback.
    at = put(
        bytes,
        at,
        interface(SPEAKER_INTERFACE, 0, 0, SUBCLASS_STREAMING),
    );
    at = put(
        bytes,
        at,
        interface(SPEAKER_INTERFACE, 1, 2, SUBCLASS_STREAMING),
    );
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
    // Interface 2: the uplink, closed, then streaming.
    at = put(
        bytes,
        at,
        interface(MICROPHONE_INTERFACE, 0, 0, SUBCLASS_STREAMING),
    );
    at = put(
        bytes,
        at,
        interface(MICROPHONE_INTERFACE, 1, 1, SUBCLASS_STREAMING),
    );
    at = put(bytes, at, stream_format(USB_IN_TERMINAL));
    at = put(
        bytes,
        at,
        endpoint(MICROPHONE_IN, ISOCHRONOUS_ASYNC, PACKET, interval),
    );
    put(bytes, at, ISO_ENDPOINT)
}

const fn configuration(interval: u8, feedback: u16, high_speed: bool) -> [u8; CONFIGURATION_BYTES] {
    let mut bytes = [0; CONFIGURATION_BYTES];
    #[allow(clippy::cast_possible_truncation, reason = "235 bytes")]
    let total = CONFIGURATION_BYTES as u16;
    let mut at = put(
        &mut bytes,
        0,
        [
            9,
            CONFIGURATION,
            low(total),
            high(total),
            5, // bNumInterfaces
            1, // bConfigurationValue
            0, // iConfiguration
            ATTRIBUTES_BUS_POWERED,
            MAX_POWER,
        ],
    );
    // Interfaces 0 to 2 are one audio function.
    at = put(
        &mut bytes,
        at,
        [
            8,
            INTERFACE_ASSOCIATION,
            CONTROL_INTERFACE,
            3,
            CLASS_AUDIO,
            0, // bFunctionSubClass: undefined
            PROTOCOL_UAC2,
            0,
        ],
    );
    at = put(
        &mut bytes,
        at,
        interface(CONTROL_INTERFACE, 0, 0, SUBCLASS_CONTROL),
    );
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
    at = put_streams(&mut bytes, at, interval, feedback);
    at = put(&mut bytes, at, hand_back::interface(HAND_BACK_INTERFACE));
    let end = put(
        &mut bytes,
        at,
        mtp::descriptors(MTP_INTERFACE, MTP_STRING, high_speed),
    );
    assert!(
        end == CONFIGURATION_BYTES,
        "the parts fill the configuration"
    );
    bytes
}

const HIGH_SPEED_CONFIGURATION: [u8; CONFIGURATION_BYTES] =
    configuration(HIGH_SPEED_INTERVAL, HIGH_SPEED_FEEDBACK, true);
const FULL_SPEED_CONFIGURATION: [u8; CONFIGURATION_BYTES] =
    configuration(FULL_SPEED_INTERVAL, FULL_SPEED_FEEDBACK, false);

const fn stream(address: u8, max_packet: u16, interval: u8) -> EndpointInfo {
    EndpointInfo {
        address,
        kind: TransferKind::Isochronous,
        max_packet,
        interval,
    }
}

/// Every endpoint, in the configuration's order: the downlink, its
/// feedback, the uplink. Each pair of alternate settings is a slice of it.
const fn all(interval: u8, feedback: u16) -> [EndpointInfo; 3] {
    [
        stream(SPEAKER_OUT, PACKET, interval),
        stream(FEEDBACK_IN, feedback, interval),
        stream(MICROPHONE_IN, PACKET, interval),
    ]
}

/// The Microsoft OS 2.0 descriptor set, for the hand-back interface and
/// the MTP interface, and the BOS descriptor that names it.
static MS_OS_SET: [u8; hand_back::SET_WITH_MTP_BYTES] =
    hand_back::descriptor_set_with_mtp(HAND_BACK_INTERFACE, MTP_INTERFACE);
static BOS: [u8; 40] = hand_back::bos(hand_back::SET_WITH_MTP_BYTES);

const HIGH_SPEED_ENDPOINTS: [EndpointInfo; 3] = all(HIGH_SPEED_INTERVAL, HIGH_SPEED_FEEDBACK);
const FULL_SPEED_ENDPOINTS: [EndpointInfo; 3] = all(FULL_SPEED_INTERVAL, FULL_SPEED_FEEDBACK);

fn descriptors<'a>(strings: &'a [&'a str]) -> Descriptors<'a> {
    Descriptors {
        device: &DEVICE_DESCRIPTOR,
        qualifier: &QUALIFIER,
        full_speed: &FULL_SPEED_CONFIGURATION,
        high_speed: &HIGH_SPEED_CONFIGURATION,
        full_speed_endpoints: &FULL_SPEED_ENDPOINTS,
        high_speed_endpoints: &HIGH_SPEED_ENDPOINTS,
        strings,
    }
}

/// What an OUT data stage is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Expect {
    Nothing,
    /// `SET_CUR` of a clock's sampling frequency.
    Frequency,
    /// MTP's Cancel: the transaction ID.
    Cancel,
}

/// The headset function: chapter 9, the streams' alternate settings, and
/// the clock sources' requests.
#[derive(Clone, Debug)]
pub struct Headset {
    standard: Standard,
    serial: &'static str,
    speed: Speed,
    /// Each interface's alternate setting, by interface number.
    alternates: [u8; 5],
    /// The MTP interface's endpoints, then those the alternate settings
    /// enable, in [`all`]'s order.
    enabled: [EndpointInfo; 6],
    count: usize,
    expect: Expect,
    buffer: [u8; 14],
    hand_back: bool,
    /// What the host last asked of MTP through a class request or a new
    /// configuration, not yet taken.
    mtp: Request,
}

impl Headset {
    /// The function, with `serial` as its serial number string.
    #[must_use]
    pub const fn new(serial: &'static str) -> Self {
        Self {
            standard: Standard::new(),
            serial,
            speed: Speed::High,
            alternates: [0; 5],
            enabled: [mtp::endpoints(true)[0]; 6],
            count: 0,
            expect: Expect::Nothing,
            buffer: [0; 14],
            hand_back: false,
            mtp: Request::None,
        }
    }

    /// Whether the host has configured the device.
    #[must_use]
    pub fn is_configured(&self) -> bool {
        self.standard.state() == State::Configured
    }

    /// Whether the host has the downlink open: it sends audio.
    #[must_use]
    pub const fn speaker_open(&self) -> bool {
        self.alternates[SPEAKER_INTERFACE as usize] == 1
    }

    /// Whether the host has the uplink open: it wants the microphone.
    #[must_use]
    pub const fn microphone_open(&self) -> bool {
        self.alternates[MICROPHONE_INTERFACE as usize] == 1
    }

    /// Whether the PC asked for the loader ([`hand_back::HAND_BACK`]): the
    /// program should stop its device and go back to it.
    #[must_use]
    pub const fn hand_back_requested(&self) -> bool {
        self.hand_back
    }

    /// What the host asked of MTP since the last call: [`Request::Reset`]
    /// after a reset or a new configuration, [`Request::Cancel`], or
    /// nothing.
    pub fn take_mtp_request(&mut self) -> Request {
        core::mem::replace(&mut self.mtp, Request::None)
    }

    /// The speed the bus came up at, which decides the feedback's format.
    #[must_use]
    pub const fn speed(&self) -> Speed {
        self.speed
    }

    /// Bring the endpoint list in line with the alternate settings.
    fn rebuild(&mut self) {
        (self.enabled, self.count) = enabled(self.speed, self.alternates);
    }

    fn close_all(&mut self) {
        self.alternates = [0; 5];
        self.rebuild();
    }

    /// `SET_INTERFACE` and `GET_INTERFACE`, which [`Standard`] answers only
    /// for alternate setting 0.
    fn interface_request(&mut self, setup: Setup) -> Reply<'_> {
        let number = setup.index;
        let streaming =
            number == u16::from(SPEAKER_INTERFACE) || number == u16::from(MICROPHONE_INTERFACE);
        if !self.is_configured() || number > u16::from(MTP_INTERFACE) {
            return Reply::Stall;
        }
        let index = usize::from(number);
        match (setup.request, setup.is_in(), setup.length) {
            (SET_INTERFACE, false, 0) if setup.value == 0 || (streaming && setup.value == 1) => {
                #[allow(clippy::cast_possible_truncation, reason = "0 or 1, and 0 to 3")]
                let (alternate, interface) = (setup.value as u8, number as u8);
                if let Some(place) = self.alternates.get_mut(index) {
                    *place = alternate;
                }
                self.rebuild();
                Reply::Ack(Effect::Interface {
                    interface,
                    alternate,
                })
            }
            (GET_INTERFACE, true, 1) => {
                self.buffer[0] = self.alternates.get(index).copied().unwrap_or(0);
                Reply::In(&self.buffer[..1])
            }
            _ => Reply::Stall,
        }
    }

    /// The clock sources' requests: the sampling frequency, its one range,
    /// and whether the clock is valid. Nothing else has controls.
    fn class(&mut self, setup: Setup) -> Reply<'_> {
        let [interface, entity] = setup.index.to_le_bytes();
        let [_channel, control] = setup.value.to_le_bytes();
        let clock = entity == SPEAKER_CLOCK || entity == MICROPHONE_CLOCK;
        if !clock || interface != CONTROL_INTERFACE || setup.recipient() != RECIPIENT_INTERFACE {
            return Reply::Stall;
        }
        let length = usize::from(setup.length);
        let reply = |buffer: &mut [u8; 14], bytes: &[u8]| {
            let taken = bytes.len().min(length).min(buffer.len());
            buffer[..taken].copy_from_slice(&bytes[..taken]);
            taken
        };
        match (setup.request, setup.is_in(), control) {
            (CUR, true, SAMPLING_FREQUENCY) => {
                let taken = reply(&mut self.buffer, &SAMPLE_RATE.to_le_bytes());
                Reply::In(&self.buffer[..taken])
            }
            (RANGE, true, SAMPLING_FREQUENCY) => {
                let rate = SAMPLE_RATE.to_le_bytes();
                let mut range = [0u8; 14];
                range[0] = 1; // wNumSubRanges
                range[2..6].copy_from_slice(&rate);
                range[6..10].copy_from_slice(&rate);
                let taken = reply(&mut self.buffer, &range);
                Reply::In(&self.buffer[..taken])
            }
            (CUR, true, CLOCK_VALID) => {
                let taken = reply(&mut self.buffer, &[1]);
                Reply::In(&self.buffer[..taken])
            }
            (CUR, false, SAMPLING_FREQUENCY) if length == 4 => {
                self.expect = Expect::Frequency;
                Reply::Out(4)
            }
            _ => Reply::Stall,
        }
    }
}

impl Function for Headset {
    fn reset(&mut self) {
        self.standard.reset();
        self.expect = Expect::Nothing;
        self.mtp = Request::Reset;
        self.close_all();
    }

    fn set_speed(&mut self, speed: Speed) {
        self.standard.set_speed(speed);
        self.speed = speed;
        self.rebuild();
    }

    fn setup(&mut self, setup: &Setup) -> Reply<'_> {
        self.expect = Expect::Nothing;
        if let Some(answer) = hand_back::answer_with(setup, HAND_BACK_INTERFACE, &BOS, &MS_OS_SET) {
            if answer == Answer::HandBack {
                self.hand_back = true;
            }
            return answer.reply(setup);
        }
        if let Some((reply, request)) = mtp::class(setup, MTP_INTERFACE) {
            if request == Request::Cancel {
                self.expect = Expect::Cancel;
            } else if request == Request::Reset {
                self.mtp = Request::Reset;
            }
            return reply;
        }
        let interface_request = setup.recipient() == RECIPIENT_INTERFACE
            && matches!(setup.request, SET_INTERFACE | GET_INTERFACE);
        match setup.kind() {
            TYPE_STANDARD if interface_request => self.interface_request(*setup),
            TYPE_STANDARD => {
                let strings = [
                    MANUFACTURER_STRING,
                    PRODUCT_STRING,
                    self.serial,
                    mtp::INTERFACE_STRING,
                ];
                let reply = self.standard.answer(setup, &descriptors(&strings));
                if matches!(reply, Reply::Ack(Effect::Configure(_))) {
                    // A configuration, or none, starts with both streams
                    // closed and no MTP session.
                    self.alternates = [0; 5];
                    (self.enabled, self.count) = enabled(self.speed, self.alternates);
                    self.mtp = Request::Reset;
                }
                reply
            }
            TYPE_CLASS => self.class(*setup),
            _ => Reply::Stall,
        }
    }

    fn out_data(&mut self, data: &[u8]) -> Status {
        let expected = core::mem::replace(&mut self.expect, Expect::Nothing);
        match (expected, <[u8; 4]>::try_from(data)) {
            (Expect::Frequency, Ok(bytes)) if u32::from_le_bytes(bytes) == SAMPLE_RATE => {
                Status::Ack
            }
            (Expect::Cancel, _) if data.len() == 6 => {
                self.mtp = Request::Cancel;
                Status::Ack
            }
            _ => Status::Stall,
        }
    }

    fn endpoints(&self) -> &[EndpointInfo] {
        &self.enabled[..self.count]
    }
}

/// The endpoints enabled at `speed` with the interfaces' `alternates`:
/// MTP's always, then each stream's while it is open; and how many.
fn enabled(speed: Speed, alternates: [u8; 5]) -> ([EndpointInfo; 6], usize) {
    let high_speed = speed == Speed::High;
    let [speaker, feedback, microphone] = if high_speed {
        HIGH_SPEED_ENDPOINTS
    } else {
        FULL_SPEED_ENDPOINTS
    };
    let mut list = [speaker; 6];
    let mut count = 0;
    let mut add = |info| {
        list[count] = info;
        count += 1;
    };
    for info in mtp::endpoints(high_speed) {
        add(info);
    }
    if alternates[SPEAKER_INTERFACE as usize] == 1 {
        add(speaker);
        add(feedback);
    }
    if alternates[MICROPHONE_INTERFACE as usize] == 1 {
        add(microphone);
    }
    (list, count)
}

/// The feedback endpoint's packet for a rate of `samples_per_packet`, a
/// millisecond's samples in 16.16 fixed point: the bytes and how many.
///
/// High speed: samples per packet in 16.16, as Linux's gadget sends it and
/// Windows and macOS require (Linux hosts take samples per microframe as
/// well). Full speed: samples per frame in 10.14, in three bytes.
#[must_use]
pub fn feedback(speed: Speed, samples_per_packet: u32) -> ([u8; 4], usize) {
    match speed {
        Speed::High => (samples_per_packet.to_le_bytes(), 4),
        Speed::Full => ((samples_per_packet >> 2).to_le_bytes(), 3),
    }
}

/// [`feedback`]'s nominal rate: 48.0 samples a packet.
pub const NOMINAL_FEEDBACK: u32 = SAMPLES_PER_MILLISECOND << 16;

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;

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

    fn configured() -> Headset {
        let mut headset = Headset::new("TEST");
        headset.reset();
        headset.set_speed(Speed::High);
        let _ = headset.setup(&setup(0x00, 5, 7, 0, 0));
        let reply = headset.setup(&setup(0x00, 9, 1, 0, 0));
        assert_eq!(reply, Reply::Ack(Effect::Configure(1)), "configured");
        headset
    }

    #[test]
    fn configurations_add_up() {
        for config in [HIGH_SPEED_CONFIGURATION, FULL_SPEED_CONFIGURATION] {
            assert_eq!(
                usize::from(u16::from_le_bytes([config[2], config[3]])),
                config.len(),
                "wTotalLength"
            );
            let parts = walk(&config);
            let interfaces = parts.iter().filter(|part| part.1 == INTERFACE).count();
            assert_eq!(interfaces, 7, "control, two of each stream, hand-back, MTP");
            let endpoints = parts.iter().filter(|part| part.1 == ENDPOINT).count();
            assert_eq!(endpoints, 6, "downlink, feedback, uplink, MTP's three");
        }
    }

    #[test]
    fn the_control_header_counts_its_descriptors() {
        let config = HIGH_SPEED_CONFIGURATION;
        let header = 9 + 8 + 9;
        assert_eq!(
            &config[header..header + 3],
            &[9, CS_INTERFACE, HEADER],
            "the header"
        );
        let total = usize::from(u16::from_le_bytes([config[header + 6], config[header + 7]]));
        let next_interface = header + total;
        assert_eq!(config[next_interface + 1], INTERFACE, "the streams follow");
        assert_eq!(config[next_interface + 2], SPEAKER_INTERFACE, "interface 1");
    }

    /// The streams' endpoints: those after MTP's, which are always there.
    fn streams(headset: &Headset) -> Vec<u8> {
        let all: Vec<u8> = headset.endpoints().iter().map(|e| e.address).collect();
        assert_eq!(all[..3], [mtp::BULK_OUT, mtp::BULK_IN, mtp::EVENTS_IN]);
        all[3..].to_vec()
    }

    #[test]
    fn alternate_settings_open_and_close_the_streams() {
        let mut headset = configured();
        assert!(streams(&headset).is_empty(), "both closed");
        let reply = headset.setup(&setup(0x01, SET_INTERFACE, 1, 1, 0));
        assert_eq!(
            reply,
            Reply::Ack(Effect::Interface {
                interface: 1,
                alternate: 1
            }),
            "the downlink opened"
        );
        assert_eq!(
            streams(&headset),
            [SPEAKER_OUT, FEEDBACK_IN],
            "with its feedback"
        );
        let _ = headset.setup(&setup(0x01, SET_INTERFACE, 1, 2, 0));
        assert_eq!(streams(&headset).len(), 3, "and the uplink");
        assert_eq!(
            headset.setup(&setup(0x81, GET_INTERFACE, 0, 2, 1)),
            Reply::In(&[1]),
            "GET_INTERFACE"
        );
        let _ = headset.setup(&setup(0x01, SET_INTERFACE, 0, 1, 0));
        assert_eq!(streams(&headset), [MICROPHONE_IN], "the uplink alone");
        assert_eq!(
            headset.setup(&setup(0x01, SET_INTERFACE, 1, 0, 0)),
            Reply::Stall,
            "the control interface has no alternate 1"
        );
        assert_eq!(
            headset.setup(&setup(0x01, SET_INTERFACE, 2, 1, 0)),
            Reply::Stall,
            "nor a stream an alternate 2"
        );
    }

    #[test]
    fn a_new_configuration_closes_the_streams() {
        let mut headset = configured();
        let _ = headset.setup(&setup(0x01, SET_INTERFACE, 1, 2, 0));
        let _ = headset.setup(&setup(0x00, 9, 1, 0, 0));
        assert!(streams(&headset).is_empty(), "closed");
        assert!(!headset.microphone_open(), "closed");
    }

    #[test]
    fn mtp_requests_reach_the_program() {
        let mut headset = configured();
        assert_eq!(headset.take_mtp_request(), Request::Reset, "configured");
        assert_eq!(headset.take_mtp_request(), Request::None);
        let class_out = TYPE_CLASS | RECIPIENT_INTERFACE;
        let index = u16::from(MTP_INTERFACE);
        assert_eq!(
            headset.setup(&setup(class_out, 0x64, 0, index, 6)),
            Reply::Out(6)
        );
        assert_eq!(headset.out_data(&[1, 0x40, 7, 0, 0, 0]), Status::Ack);
        assert_eq!(headset.take_mtp_request(), Request::Cancel);
        let _ = headset.setup(&setup(class_out, 0x66, 0, index, 0));
        assert_eq!(headset.take_mtp_request(), Request::Reset);
    }

    #[test]
    fn windows_is_told_of_mtp() {
        let mut headset = configured();
        let set = headset.setup(&setup(0xC0, hand_back::VENDOR_CODE, 0, 7, 512));
        let Reply::In(bytes) = set else {
            panic!("no set: {set:?}");
        };
        assert_eq!(bytes.len(), hand_back::SET_WITH_MTP_BYTES);
        assert!(bytes.windows(3).any(|w| w == b"MTP"));
    }

    #[test]
    fn the_clock_says_48_khz() {
        let mut headset = configured();
        let rate = SAMPLE_RATE.to_le_bytes();
        let index = (u16::from(SPEAKER_CLOCK) << 8) | u16::from(CONTROL_INTERFACE);
        assert_eq!(
            headset.setup(&setup(0xA1, CUR, 0x0100, index, 4)),
            Reply::In(&rate),
            "GET_CUR"
        );
        let mut range = [0u8; 14];
        range[0] = 1;
        range[2..6].copy_from_slice(&rate);
        range[6..10].copy_from_slice(&rate);
        assert_eq!(
            headset.setup(&setup(0xA1, RANGE, 0x0100, index, 14)),
            Reply::In(&range),
            "GET_RANGE"
        );
        assert_eq!(
            headset.setup(&setup(0xA1, RANGE, 0x0100, index, 2)),
            Reply::In(&[1, 0]),
            "a range's count first"
        );
        assert_eq!(
            headset.setup(&setup(0xA1, CUR, 0x0200, index, 1)),
            Reply::In(&[1]),
            "valid"
        );
        assert_eq!(
            headset.setup(&setup(0x21, CUR, 0x0100, index, 4)),
            Reply::Out(4),
            "SET_CUR"
        );
        assert_eq!(headset.out_data(&rate), Status::Ack, "48 kHz taken");
        let _ = headset.setup(&setup(0x21, CUR, 0x0100, index, 4));
        assert_eq!(
            headset.out_data(&44_100u32.to_le_bytes()),
            Status::Stall,
            "44.1 kHz refused"
        );
        let terminal = (u16::from(USB_OUT_TERMINAL) << 8) | u16::from(CONTROL_INTERFACE);
        assert_eq!(
            headset.setup(&setup(0xA1, CUR, 0x0100, terminal, 4)),
            Reply::Stall,
            "nothing else has controls"
        );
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
}
