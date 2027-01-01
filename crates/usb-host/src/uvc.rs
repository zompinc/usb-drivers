//! USB Video Class cameras as a host drives them: a camera's formats and
//! frame sizes, the probe and commit that agree on one, and the payload
//! headers its frames come in.
//!
//! 1. [`Camera::parse`] reads the configuration: the video control
//!    interface, the video streaming interface with its isochronous
//!    endpoint, every MJPEG and uncompressed frame size, and every
//!    alternate setting's bandwidth. [`Camera::parse_with`] reads those of
//!    one kind alone, also H.264's in a frame-based format, which a camera
//!    may have on a streaming interface of its own.
//! 1. [`Probe`] is the streaming parameters: the host proposes a format,
//!    frame size and frame interval with `SET_CUR` on [`PROBE`], reads the
//!    camera's answer with `GET_CUR`, and sends it back on [`COMMIT`]. The
//!    answer says the most bytes the camera sends an interval.
//! 1. The host opens the endpoint and selects the smallest alternate
//!    setting that carries that much ([`Camera::alternate_for`]).
//! 1. Each packet starts with a payload header; [`Frames`] follows the
//!    frame ID bit and the end-of-frame bit to tell where frames end.
//!
//! [`Webcam`] does all of this over any [`Host`], and sets the camera's
//! exposure ([`Webcam::automatic_exposure`], [`Webcam::manual_exposure`]).
//!
//! From the USB Device Class Definition for Video Devices, 1.1 and 1.5.

use crate::host::{self, Data, Endpoint, Host, Target};
use crate::usb::{Setup, Speed};

mod exposure;

pub use exposure::{Automatic, Manual};

const INTERFACE: u8 = 4;
const ENDPOINT: u8 = 5;
/// The length of an interface descriptor.
const INTERFACE_BYTES: usize = 9;
const CS_INTERFACE: u8 = 0x24;
const VIDEO: u8 = 0x0E;
const VIDEO_CONTROL: u8 = 1;
const VIDEO_STREAMING: u8 = 2;
const ISOCHRONOUS: u8 = 1;

/// Video control interface descriptor subtypes (A.5).
const VC_HEADER: u8 = 1;
const VC_INPUT_TERMINAL: u8 = 2;
/// The input terminal type of a camera (B.2).
const ITT_CAMERA: u16 = 0x0201;
/// The bits of a camera terminal's `bmControls` for its auto-exposure mode
/// and its absolute exposure time.
const HAS_AE_MODE: u8 = 1 << 1;
const HAS_EXPOSURE_TIME: u8 = 1 << 3;
/// Video streaming interface descriptor subtypes (A.6).
const VS_INPUT_HEADER: u8 = 1;
const VS_FORMAT_UNCOMPRESSED: u8 = 4;
const VS_FRAME_UNCOMPRESSED: u8 = 5;
const VS_FORMAT_MJPEG: u8 = 6;
const VS_FRAME_MJPEG: u8 = 7;
const VS_FORMAT_FRAME_BASED: u8 = 0x10;
const VS_FRAME_FRAME_BASED: u8 = 0x11;
/// Every format descriptor's subtype: uncompressed, MJPEG, MPEG-2 TS, DV,
/// frame-based, stream-based, and UVC 1.5's H.264 and VP8 ones.
const FORMATS: [u8; 9] = [0x04, 0x06, 0x0A, 0x0C, 0x10, 0x12, 0x13, 0x16, 0x17];

/// Class requests to an interface (A.8).
const CLASS_OUT: u8 = 0x21;
const CLASS_IN: u8 = 0xA1;
const SET_CUR: u8 = 0x01;
const GET_CUR: u8 = 0x81;

/// The streaming interface's probe control (A.9.8).
pub const PROBE: u8 = 1;
/// The streaming interface's commit control.
pub const COMMIT: u8 = 2;

/// The YUY2 format's GUID, as the descriptor carries it.
const YUY2: [u8; 16] = [
    0x59, 0x55, 0x59, 0x32, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// The H.264 format's GUID, from the frame-based payload's descriptor.
const H264: [u8; 16] = [
    0x48, 0x32, 0x36, 0x34, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// The most frame sizes kept.
pub const MAX_FRAMES: usize = 32;
/// The most alternate settings kept.
pub const MAX_ALTERNATES: usize = 16;

/// What a frame's bytes are.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Kind {
    /// A JPEG image a frame.
    #[default]
    Mjpeg,
    /// YUY2: two bytes a pixel, uncompressed.
    Yuy2,
    /// Another uncompressed format, by its GUID.
    Uncompressed([u8; 16]),
    /// H.264: one picture's NAL units a frame, each after a start code.
    /// Most pictures only change the ones before them, so after a lost or
    /// damaged frame none is whole until the next that stands alone.
    H264,
}

impl Kind {
    /// The subtype of the frame descriptors under its format.
    const fn frame_subtype(self) -> u8 {
        match self {
            Self::Mjpeg => VS_FRAME_MJPEG,
            Self::Yuy2 | Self::Uncompressed(_) => VS_FRAME_UNCOMPRESSED,
            Self::H264 => VS_FRAME_FRAME_BASED,
        }
    }
}

/// One frame size of one format.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Frame {
    /// Its format's `bFormatIndex`.
    pub format: u8,
    /// What its bytes are.
    pub kind: Kind,
    /// Its `bFrameIndex`.
    pub index: u8,
    /// Pixels across.
    pub width: u16,
    /// Pixels down.
    pub height: u16,
    /// Its default frame interval, in 100 ns units.
    pub interval: u32,
    /// The most bytes a frame takes, or 0 where the descriptor does not say,
    /// as H.264's does not.
    pub max_bytes: u32,
}

/// An alternate setting of the streaming interface and its endpoint.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Alternate {
    /// Its `bAlternateSetting`.
    pub setting: u8,
    /// The endpoint's `wMaxPacketSize` as it stands: the packet in bits
    /// 10:0, the transactions past the first in bits 12:11.
    pub max_packet: u16,
    /// The endpoint's `bInterval`.
    pub interval: u8,
}

impl Alternate {
    /// Its endpoint, which is endpoint `number`.
    #[must_use]
    pub const fn endpoint(&self, number: u8) -> Endpoint {
        Endpoint {
            number,
            max_packet: self.max_packet,
            interval: self.interval,
        }
    }

    /// The bytes of one packet.
    #[must_use]
    pub const fn packet(&self) -> u16 {
        self.endpoint(0).packet()
    }

    /// Transactions a (micro)frame.
    #[must_use]
    pub const fn transactions(&self) -> u16 {
        self.endpoint(0).transactions()
    }

    /// The most bytes an interval carries.
    #[must_use]
    pub const fn bytes(&self) -> u32 {
        self.endpoint(0).bytes()
    }
}

/// A camera terminal, the entity of the video control interface that stands
/// for the lens and sensor, with an auto-exposure mode.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Terminal {
    id: u8,
    /// The first byte of its `bmControls`.
    controls: u8,
}

impl Terminal {
    const fn has_time(&self) -> bool {
        self.controls & HAS_EXPOSURE_TIME != 0
    }
}

/// A camera's video function, as its configuration describes it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Camera {
    /// The video control interface.
    pub control: u8,
    /// The video streaming interface.
    pub streaming: u8,
    /// Its isochronous IN endpoint's address.
    pub endpoint: u8,
    /// `bcdUVC`, which sets the probe's length.
    pub version: u16,
    /// What takes its exposure, if anything does.
    terminal: Option<Terminal>,
    frames: [Frame; MAX_FRAMES],
    frame_count: usize,
    alternates: [Alternate; MAX_ALTERNATES],
    alternate_count: usize,
}

impl Camera {
    /// Read the first video function out of a whole configuration
    /// descriptor, if it has one that streams over an isochronous
    /// endpoint. Frame sizes past [`MAX_FRAMES`] and alternate settings
    /// past [`MAX_ALTERNATES`] are left out, and so is H.264, which
    /// [`parse_with`](Self::parse_with) finds; a descriptor cut short keeps
    /// what came whole.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Camera> {
        Self::parse_streaming(bytes, 0, |kind| kind != Kind::H264)
    }

    /// Read a whole configuration descriptor like [`parse`](Self::parse),
    /// but take the first streaming interface with a frame size of `kind`,
    /// and only those.
    #[must_use]
    pub fn parse_with(bytes: &[u8], kind: Kind) -> Option<Camera> {
        // No configuration has more interfaces than a number can name.
        (0..=u8::MAX)
            .take_while(|&skip| bytes.len() > usize::from(skip) * INTERFACE_BYTES)
            .find_map(|skip| Self::parse_streaming(bytes, skip, |other| other == kind))
    }

    /// The video function with the streaming interface after the first
    /// `skip` ones, and its frame sizes of the kinds that are `wanted`.
    fn parse_streaming(
        bytes: &[u8],
        mut skip: u8,
        wanted: impl Fn(Kind) -> bool,
    ) -> Option<Camera> {
        let mut camera = Camera {
            control: 0,
            streaming: 0,
            endpoint: 0,
            version: 0,
            terminal: None,
            frames: [Frame::default(); MAX_FRAMES],
            frame_count: 0,
            alternates: [Alternate::default(); MAX_ALTERNATES],
            alternate_count: 0,
        };
        let mut control = None;
        let mut streaming = None;
        let mut skipped = None;
        // The interface being walked: number, alternate setting, subclass.
        let mut interface = (0, 0, 0);
        // The format being walked: its index and kind.
        let mut format = None;
        let mut at = 0;
        while let Some(&length) = bytes.get(at) {
            let length = usize::from(length);
            let Some(descriptor) = bytes.get(at..at + length).filter(|_| length >= 2) else {
                break;
            };
            // Its first bytes, as far as any read here goes; the arms check
            // `length` before reading past what came.
            let mut d = [0; 32];
            for (to, from) in d.iter_mut().zip(descriptor) {
                *to = *from;
            }
            match (d[1], interface.2) {
                (INTERFACE, _) => {
                    interface = if length >= 9 && d[5] == VIDEO {
                        (d[2], d[3], d[6])
                    } else {
                        (0, 0, 0)
                    };
                    format = None;
                    match interface.2 {
                        // The one before it had nothing to stream.
                        VIDEO_CONTROL if streaming.is_none() && control != Some(d[2]) => {
                            control = Some(d[2]);
                            camera.version = 0;
                            camera.terminal = None;
                        }
                        VIDEO_STREAMING if streaming.is_none() && skipped == Some(d[2]) => {}
                        VIDEO_STREAMING if streaming.is_none() && control.is_some() => {
                            let found = skip == 0;
                            (streaming, skipped) =
                                (found.then_some(d[2]), (!found).then_some(d[2]));
                            skip = skip.saturating_sub(1);
                        }
                        _ => {}
                    }
                }
                (CS_INTERFACE, VIDEO_CONTROL) if length >= 5 && d[2] == VC_HEADER => {
                    if control == Some(interface.0) && camera.version == 0 {
                        camera.version = u16::from_le_bytes([d[3], d[4]]);
                    }
                }
                // Its control bits come after the lens's focal lengths.
                (CS_INTERFACE, VIDEO_CONTROL)
                    if length >= 16
                        && d[2] == VC_INPUT_TERMINAL
                        && d[3] != 0
                        && u16::from_le_bytes([d[4], d[5]]) == ITT_CAMERA
                        && d[14] > 0
                        && d[15] & HAS_AE_MODE != 0 =>
                {
                    if control == Some(interface.0) && camera.terminal.is_none() {
                        camera.terminal = Some(Terminal {
                            id: d[3],
                            controls: d[15],
                        });
                    }
                }
                (CS_INTERFACE, VIDEO_STREAMING) if streaming == Some(interface.0) => {
                    camera.streaming_descriptor(&d, length, &mut format);
                    format = format.filter(|&(_, kind)| wanted(kind));
                }
                (ENDPOINT, VIDEO_STREAMING)
                    if length >= 7
                        && streaming == Some(interface.0)
                        && d[2] == camera.endpoint
                        && d[2] & 0x80 != 0
                        && d[3] & 3 == ISOCHRONOUS =>
                {
                    camera.add_alternate(Alternate {
                        setting: interface.1,
                        max_packet: u16::from_le_bytes([d[4], d[5]]),
                        interval: d[6],
                    });
                }
                _ => {}
            }
            at += length;
        }
        camera.control = control?;
        camera.streaming = streaming?;
        camera.streams().then_some(camera)
    }

    /// Whether it has frames and bandwidth to stream them with.
    fn streams(&self) -> bool {
        let carries = |a: &Alternate| a.setting != 0 && a.packet() > 0;
        self.endpoint & 0x80 != 0 && self.frame_count > 0 && self.alternates().iter().any(carries)
    }

    /// Keep `alternate`, if there is room.
    fn add_alternate(&mut self, alternate: Alternate) {
        if let Some(slot) = self.alternates.get_mut(self.alternate_count) {
            *slot = alternate;
            self.alternate_count += 1;
        }
    }

    /// A class-specific descriptor of the streaming interface: its header,
    /// a format, which the frames after it belong to, or a frame.
    fn streaming_descriptor(
        &mut self,
        d: &[u8; 32],
        length: usize,
        format: &mut Option<(u8, Kind)>,
    ) {
        match d[2] {
            VS_INPUT_HEADER if length >= 7 && self.endpoint == 0 => self.endpoint = d[6],
            VS_FORMAT_MJPEG if length >= 11 => *format = Some((d[3], Kind::Mjpeg)),
            VS_FORMAT_UNCOMPRESSED if length >= 27 => {
                let mut guid = [0; 16];
                for (to, from) in guid.iter_mut().zip(d.iter().skip(5)) {
                    *to = *from;
                }
                let kind = if guid == YUY2 {
                    Kind::Yuy2
                } else {
                    Kind::Uncompressed(guid)
                };
                *format = Some((d[3], kind));
            }
            VS_FORMAT_FRAME_BASED if length >= 28 => {
                let guid = d.iter().skip(5).take(H264.len());
                *format = guid.eq(&H264).then_some((d[3], Kind::H264));
            }
            VS_FRAME_MJPEG | VS_FRAME_UNCOMPRESSED | VS_FRAME_FRAME_BASED if length >= 26 => {
                // A frame belongs to the format before it, and only of its
                // own kind.
                if let Some((index, kind)) = *format
                    && kind.frame_subtype() == d[2]
                    && let Some(slot) = self.frames.get_mut(self.frame_count)
                {
                    let first = u32::from_le_bytes([d[17], d[18], d[19], d[20]]);
                    let second = u32::from_le_bytes([d[21], d[22], d[23], d[24]]);
                    // A frame-based one has no size before its interval.
                    let (max_bytes, interval) = if kind == Kind::H264 {
                        (0, first)
                    } else {
                        (first, second)
                    };
                    *slot = Frame {
                        format: index,
                        kind,
                        index: d[3],
                        width: u16::from_le_bytes([d[5], d[6]]),
                        height: u16::from_le_bytes([d[7], d[8]]),
                        interval,
                        max_bytes,
                    };
                    self.frame_count += 1;
                }
            }
            // Any other format, or one too short to read: the frames after
            // it are none of ours.
            subtype if FORMATS.contains(&subtype) => *format = None,
            _ => {}
        }
    }

    /// Every frame size, in the order the descriptor gives them.
    #[must_use]
    pub fn frames(&self) -> &[Frame] {
        self.frames.get(..self.frame_count).unwrap_or_default()
    }

    /// Every alternate setting with an isochronous endpoint.
    #[must_use]
    pub fn alternates(&self) -> &[Alternate] {
        self.alternates
            .get(..self.alternate_count)
            .unwrap_or_default()
    }

    /// The frame size `width` by `height` of `kind`, if the camera has it.
    #[must_use]
    pub fn frame(&self, kind: Kind, width: u16, height: u16) -> Option<Frame> {
        self.frames()
            .iter()
            .find(|f| f.kind == kind && f.width == width && f.height == height)
            .copied()
    }

    /// The alternate setting to stream `payload` bytes an interval with,
    /// in packets of at most `largest` bytes and at most `transactions` of
    /// them a microframe: the smallest that carries it, or failing that the
    /// largest there is, and whether it carries it.
    #[must_use]
    pub fn alternate_for(
        &self,
        payload: u32,
        largest: usize,
        transactions: u16,
    ) -> Option<(Alternate, bool)> {
        let usable = self.alternates().iter().filter(|a| {
            a.setting != 0
                && a.packet() > 0
                && a.transactions() <= transactions
                && usize::from(a.packet()) <= largest
        });
        let fits = usable
            .clone()
            .filter(|a| a.bytes() >= payload)
            .min_by_key(|a| a.bytes());
        match fits {
            Some(alternate) => Some((*alternate, true)),
            None => usable.max_by_key(|a| a.bytes()).map(|a| (*a, false)),
        }
    }
}

/// The streaming parameters the host and the camera agree on (4.3.1.1).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Probe {
    /// `bmHint`: which fields the camera should keep; bit 0 the frame
    /// interval.
    pub hint: u16,
    /// `bFormatIndex`.
    pub format: u8,
    /// `bFrameIndex`.
    pub frame: u8,
    /// `dwFrameInterval`, in 100 ns units.
    pub interval: u32,
    /// `dwMaxVideoFrameSize`: the most bytes a frame takes.
    pub max_frame_bytes: u32,
    /// `dwMaxPayloadTransferSize`: the most bytes an interval carries.
    pub max_payload: u32,
}

/// The longest probe: UVC 1.5's.
pub const PROBE_BYTES: usize = 48;

impl Probe {
    /// A probe asking for `frame` at its default interval.
    #[must_use]
    pub const fn of(frame: &Frame) -> Probe {
        Probe {
            hint: 1,
            format: frame.format,
            frame: frame.index,
            interval: frame.interval,
            max_frame_bytes: 0,
            max_payload: 0,
        }
    }

    /// Its bytes, as `SET_CUR` sends them; only the first
    /// [`probe_length`] go.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; PROBE_BYTES] {
        let mut bytes = [0; PROBE_BYTES];
        let [h0, h1] = self.hint.to_le_bytes();
        let [i0, i1, i2, i3] = self.interval.to_le_bytes();
        let [f0, f1, f2, f3] = self.max_frame_bytes.to_le_bytes();
        let [p0, p1, p2, p3] = self.max_payload.to_le_bytes();
        bytes[0] = h0;
        bytes[1] = h1;
        bytes[2] = self.format;
        bytes[3] = self.frame;
        bytes[4] = i0;
        bytes[5] = i1;
        bytes[6] = i2;
        bytes[7] = i3;
        bytes[18] = f0;
        bytes[19] = f1;
        bytes[20] = f2;
        bytes[21] = f3;
        bytes[22] = p0;
        bytes[23] = p1;
        bytes[24] = p2;
        bytes[25] = p3;
        bytes
    }

    /// The probe `GET_CUR` read, if all of UVC 1.0's 26 bytes came.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Probe> {
        let word = |at: usize| -> Option<u32> {
            let field = bytes.get(at..at + 4)?;
            Some(u32::from_le_bytes([
                *field.first()?,
                *field.get(1)?,
                *field.get(2)?,
                *field.get(3)?,
            ]))
        };
        Some(Probe {
            hint: u16::from_le_bytes([*bytes.first()?, *bytes.get(1)?]),
            format: *bytes.get(2)?,
            frame: *bytes.get(3)?,
            interval: word(4)?,
            max_frame_bytes: word(18)?,
            max_payload: word(22)?,
        })
    }
}

/// The bytes of a probe for a camera of `bcdUVC` `version`: 26 for 1.0,
/// 34 for 1.1, 48 from 1.5.
#[must_use]
pub const fn probe_length(version: u16) -> u16 {
    match version {
        0..0x0110 => 26,
        0x0110..0x0150 => 34,
        _ => 48,
    }
}

/// `SET_CUR` of control `selector` ([`PROBE`] or [`COMMIT`]) of streaming
/// interface `interface`, with `length` bytes.
#[must_use]
pub const fn set_cur(selector: u8, interface: u8, length: u16) -> Setup {
    entity_request(SET_CUR, selector, 0, interface, length)
}

/// `GET_CUR` of control `selector` of streaming interface `interface`.
#[must_use]
pub const fn get_cur(selector: u8, interface: u8, length: u16) -> Setup {
    entity_request(GET_CUR, selector, 0, interface, length)
}

/// `request` of control `selector` of `entity` of `interface`, whose own
/// controls are entity 0's.
const fn entity_request(
    request: u8,
    selector: u8,
    entity: u8,
    interface: u8,
    length: u16,
) -> Setup {
    Setup {
        request_type: if request & 0x80 == 0 {
            CLASS_OUT
        } else {
            CLASS_IN
        },
        request,
        value: (selector as u16) << 8,
        index: u16::from_le_bytes([interface, entity]),
        length,
    }
}

/// Where a frame ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ended {
    /// Its bytes, headers left out.
    pub bytes: usize,
    /// Whether a packet of it was lost, malformed or marked in error.
    pub error: bool,
}

/// What one packet carried.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Payload<'a> {
    /// The frame before it, if this packet's frame ID showed it ended
    /// without an end-of-frame bit.
    pub before: Option<Ended>,
    /// The frame's bytes in this packet.
    pub data: &'a [u8],
    /// The frame, if this packet ended it.
    pub ended: Option<Ended>,
}

/// Header bits (2.4.3.3).
const FID: u8 = 1 << 0;
const EOF: u8 = 1 << 1;
const ERR: u8 = 1 << 6;

/// Frames out of a stream of packets, by their payload headers.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Frames {
    /// The frame ID of the frame being read, once a packet came.
    fid: Option<bool>,
    /// Its bytes so far.
    bytes: usize,
    /// Whether it went wrong.
    error: bool,
}

impl Frames {
    /// Nothing read yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            fid: None,
            bytes: 0,
            error: false,
        }
    }

    /// A packet was lost: the frame being read, or between frames the
    /// next one, may be missing it.
    pub fn lost(&mut self) {
        self.error = true;
    }

    /// Read one packet. An empty one carries nothing; one whose header
    /// does not fit it spoils the frame.
    pub fn push<'a>(&mut self, packet: &'a [u8]) -> Payload<'a> {
        let mut payload = Payload {
            before: None,
            data: &[],
            ended: None,
        };
        let Some(&header) = packet.first() else {
            return payload;
        };
        let (Some(&info), Some(data)) = (packet.get(1), packet.get(usize::from(header)..)) else {
            self.error = true;
            return payload;
        };
        if header < 2 {
            self.error = true;
            return payload;
        }
        let fid = info & FID != 0;
        if self.fid.is_some_and(|was| was != fid) && self.bytes > 0 {
            payload.before = Some(self.finish());
        }
        self.fid = Some(fid);
        self.bytes += data.len();
        self.error |= info & ERR != 0;
        payload.data = data;
        if info & EOF != 0 && self.bytes > 0 {
            payload.ended = Some(self.finish());
        }
        payload
    }

    fn finish(&mut self) -> Ended {
        let ended = Ended {
            bytes: self.bytes,
            error: self.error,
        };
        self.bytes = 0;
        self.error = false;
        ended
    }
}

/// The most configuration descriptor [`Webcam::enumerate`] reads.
const CONFIGURATION_BYTES: usize = 4096;

/// Why [`Webcam`] could not go on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// A request or the controller failed.
    Host(host::Error),
    /// The device has no video function that streams isochronously.
    NotCamera,
    /// The camera's probe answer was too short to read.
    Probe,
    /// An answer about a camera control was short, or no value it can have.
    Control,
    /// No alternate setting has packets and transactions the controller
    /// moves.
    NoBandwidth,
}

impl From<host::Error> for Error {
    fn from(error: host::Error) -> Self {
        Self::Host(error)
    }
}

/// What [`Webcam::start`] set going.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Streaming {
    /// The isochronous endpoint, for [`Host::iso_read`].
    pub iso: usize,
    /// What the camera agreed to.
    pub probe: Probe,
    /// The alternate setting selected.
    pub alternate: Alternate,
    /// Whether it carries all the camera asked for; if not, it was the
    /// largest there was, and frames may come with errors.
    pub enough: bool,
}

/// A camera, addressed and configured, and its stream while it runs.
/// Finding the device, waiting for its port and replugging it are the
/// board's.
#[derive(Debug)]
pub struct Webcam {
    target: Target,
    /// Its video function.
    pub camera: Camera,
    streaming: Option<Streaming>,
}

impl Webcam {
    /// Give the device at `target`, which [`Host::open`] gave and nothing
    /// has addressed, `address`, read its configuration and, if it is a
    /// camera, configure it. On failure the target is released.
    ///
    /// # Errors
    ///
    /// [`Error::NotCamera`] for any other device, [`Error::Host`] when a
    /// request fails.
    pub fn enumerate<H: Host>(hc: &mut H, target: Target, address: u8) -> Result<Self, Error> {
        Self::enumerate_as(hc, target, address, Camera::parse)
    }

    /// Like [`enumerate`](Self::enumerate), for the camera's first streaming
    /// interface with a frame size of `kind`.
    ///
    /// # Errors
    ///
    /// As [`enumerate`](Self::enumerate), with [`Error::NotCamera`] for a
    /// camera that has no such frame size.
    pub fn enumerate_with<H: Host>(
        hc: &mut H,
        target: Target,
        address: u8,
        kind: Kind,
    ) -> Result<Self, Error> {
        Self::enumerate_as(hc, target, address, |bytes| Camera::parse_with(bytes, kind))
    }

    fn enumerate_as<H: Host>(
        hc: &mut H,
        mut target: Target,
        address: u8,
        parse: impl FnOnce(&[u8]) -> Option<Camera>,
    ) -> Result<Self, Error> {
        let mut config = [0; CONFIGURATION_BYTES];
        let found = host::read_configuration(hc, &mut target, address, &mut config)
            .map_err(Error::from)
            .and_then(|bytes| {
                let camera = parse(bytes).ok_or(Error::NotCamera)?;
                host::set_configuration(hc, &target, bytes)?;
                Ok(camera)
            });
        match found {
            Ok(camera) => Ok(Self {
                target,
                camera,
                streaming: None,
            }),
            Err(error) => {
                hc.release(&target);
                Err(error)
            }
        }
    }

    /// The device, for requests of the caller's own.
    #[must_use]
    pub const fn target(&self) -> &Target {
        &self.target
    }

    /// Agree on `frame` with the camera, open its endpoint and select the
    /// alternate setting its bandwidth needs. If it streams already, it
    /// stays as it is.
    ///
    /// # Errors
    ///
    /// [`Error::Host`] when a request fails, [`Error::Probe`] when the
    /// camera's answer is short, [`Error::NoBandwidth`] when no alternate
    /// setting fits the controller; nothing is left open.
    pub fn start<H: Host>(&mut self, hc: &mut H, frame: &Frame) -> Result<Streaming, Error> {
        if let Some(streaming) = self.streaming {
            return Ok(streaming);
        }
        let interface = self.camera.streaming;
        let length = probe_length(self.camera.version);
        let size = usize::from(length);
        let asked = Probe::of(frame).to_bytes();
        let _ = hc.control(
            &self.target,
            &set_cur(PROBE, interface, length),
            Data::Out(asked.get(..size).unwrap_or_default()),
        )?;
        let mut answer = [0; PROBE_BYTES];
        let got = hc.control(
            &self.target,
            &get_cur(PROBE, interface, length),
            Data::In(answer.get_mut(..size).unwrap_or_default()),
        )?;
        let probe = answer
            .get(..got)
            .and_then(Probe::parse)
            .ok_or(Error::Probe)?;
        let _ = hc.control(
            &self.target,
            &set_cur(COMMIT, interface, length),
            Data::Out(answer.get(..size).unwrap_or_default()),
        )?;
        // Several transactions a microframe are high speed's alone.
        let transactions = if self.target.speed == Speed::High {
            hc.iso_transactions()
        } else {
            1
        };
        let (alternate, enough) = self
            .camera
            .alternate_for(probe.max_payload, hc.iso_bytes(), transactions)
            .ok_or(Error::NoBandwidth)?;
        let endpoint = alternate.endpoint(self.camera.endpoint & 0x0F);
        let iso = hc.open_iso(&self.target, &endpoint, true)?;
        let selected = hc.control(
            &self.target,
            &Setup::set_interface(interface, alternate.setting),
            Data::None,
        );
        if let Err(error) = selected {
            hc.close_iso(iso);
            return Err(error.into());
        }
        let streaming = Streaming {
            iso,
            probe,
            alternate,
            enough,
        };
        self.streaming = Some(streaming);
        Ok(streaming)
    }

    /// The stream, while it runs.
    #[must_use]
    pub const fn streaming(&self) -> Option<Streaming> {
        self.streaming
    }

    /// Stop the stream, if it runs: select alternate setting 0, as far as
    /// the camera still answers, and close the endpoint.
    pub fn stop<H: Host>(&mut self, hc: &mut H) {
        let Some(streaming) = self.streaming.take() else {
            return;
        };
        let _ = hc.control(
            &self.target,
            &Setup::set_interface(self.camera.streaming, 0),
            Data::None,
        );
        hc.close_iso(streaming.iso);
    }

    /// Stop the stream and release the device.
    pub fn release<H: Host>(mut self, hc: &mut H) {
        self.stop(hc);
        hc.release(&self.target);
    }
}

#[cfg(test)]
pub(crate) mod tests;
