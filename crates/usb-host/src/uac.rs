//! USB Audio Class 2.0 devices as a host drives them: a headset's
//! microphone and earpiece, which the call recorder bridges to the phone.
//!
//! 1. [`Headset::parse`] reads the configuration: the audio control
//!    interface's clock sources, terminals and feature units, and each
//!    streaming interface's alternate settings. For each direction it takes
//!    the first setting with 16-bit samples and an isochronous endpoint.
//! 1. [`set_sample_rate`] sets each stream's clock source, 48 kHz for the
//!    call recorder; [`set_mute`] unmutes its feature unit, if it has one.
//! 1. The host opens each stream's isochronous endpoint, then
//!    [`set_interface`] selects its alternate setting, and the device
//!    starts moving samples: [`Stream::frames_per_interval`] each interval,
//!    as the endpoint is synchronous to the host's frames.
//!
//! [`Earphones`] does all of this over any [`Host`], for a headset with
//! both a microphone and an earpiece.
//!
//! From the USB Device Class Definition for Audio Devices, release 2.0.

use crate::host::{self, Data, Endpoint, Host, Target};
use crate::usb::{CONFIGURATION, Configuration, DEVICE, Setup, is_control_packet};

/// A request to the device: `bmRequestType`, `bRequest`, `wValue`,
/// `wIndex`; `wLength` is the data's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Request {
    /// `bmRequestType`.
    pub request_type: u8,
    /// `bRequest`.
    pub request: u8,
    /// `wValue`.
    pub value: u16,
    /// `wIndex`.
    pub index: u16,
}

impl Request {
    /// The request as a SETUP packet, with `length` bytes of data.
    #[must_use]
    pub const fn setup(self, length: u16) -> Setup {
        Setup {
            request_type: self.request_type,
            request: self.request,
            value: self.value,
            index: self.index,
            length,
        }
    }
}

/// Class, to an interface (or an entity in it), host to device.
const CLASS_OUT: u8 = 0x21;
/// Class, to an interface, device to host.
const CLASS_IN: u8 = 0xA1;
/// The CUR attribute (A.14).
const CUR: u8 = 0x01;
/// A clock source's sampling frequency control (A.17.1).
const SAMPLING_FREQUENCY: u16 = 0x01;
/// A feature unit's mute control (A.17.7).
const MUTE: u16 = 0x01;

/// `CS_INTERFACE` (A.4).
const CS_INTERFACE: u8 = 0x24;
const INTERFACE: u8 = 4;
const ENDPOINT: u8 = 5;
/// The audio interface class and its subclasses (A.5).
const AUDIO: u8 = 1;
const AUDIO_CONTROL: u8 = 1;
const AUDIO_STREAMING: u8 = 2;
/// Audio control descriptor subtypes (A.9).
const INPUT_TERMINAL: u8 = 2;
const OUTPUT_TERMINAL: u8 = 3;
const FEATURE_UNIT: u8 = 6;
const CLOCK_SOURCE: u8 = 0x0A;
/// Audio streaming descriptor subtypes (A.10).
const AS_GENERAL: u8 = 1;
const FORMAT_TYPE: u8 = 2;
/// The isochronous transfer type, in `bmAttributes`.
const ISOCHRONOUS: u8 = 1;
/// An isochronous endpoint's usage: data, rather than feedback.
const USAGE_DATA: u8 = 0;
/// `FORMAT_TYPE_I`: samples in frames, one subslot a channel.
const FORMAT_TYPE_I: u8 = 1;

/// The most entities of the audio control interface kept.
const MAX_ENTITIES: usize = 16;

/// One direction of a headset.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stream {
    /// Its audio streaming interface.
    pub interface: u8,
    /// The alternate setting that streams.
    pub alternate: u8,
    /// Its isochronous endpoint's address: IN for the microphone.
    pub endpoint: u8,
    /// The endpoint's largest packet.
    pub max_packet: u16,
    /// The endpoint's `bInterval`.
    pub interval: u8,
    /// Channels in each frame.
    pub channels: u8,
    /// Bytes each sample takes (`bSubslotSize`).
    pub subslot: u8,
    /// Bits each sample carries.
    pub bits: u8,
    /// The clock source the stream runs on.
    pub clock: u8,
    /// The feature unit on its path, with its mute and volume.
    pub feature_unit: Option<u8>,
}

impl Stream {
    /// The frames (a sample of each channel) one interval carries at
    /// `rate` Hz, on a high-speed bus: an interval is `2^(bInterval - 1)`
    /// microframes, 8000 a second.
    #[must_use]
    pub const fn frames_per_interval(&self, rate: u32) -> u32 {
        let interval = if self.interval == 0 { 1 } else { self.interval };
        let Some(microframes) = 1_u64.checked_shl(interval as u32 - 1) else {
            return u32::MAX;
        };
        let frames = (rate as u64).saturating_mul(microframes) / 8000;
        if frames > u32::MAX as u64 {
            u32::MAX
        } else {
            frames as u32
        }
    }

    /// Its isochronous endpoint, as [`Host::open_iso`] takes it.
    #[must_use]
    pub const fn endpoint(&self) -> Endpoint {
        Endpoint {
            number: self.endpoint & 0x0F,
            max_packet: self.max_packet,
            interval: self.interval,
        }
    }

    /// The bytes of one frame.
    #[must_use]
    pub const fn frame_bytes(&self) -> usize {
        self.channels as usize * self.subslot as usize
    }
}

/// A headset's audio: its control interface and the streams it has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Headset {
    /// The audio control interface, which class requests go to.
    pub control: u8,
    /// Device to host.
    pub microphone: Option<Stream>,
    /// Host to device.
    pub earpiece: Option<Stream>,
}

/// An entity of the audio control interface.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Entity {
    id: u8,
    subtype: u8,
    /// A terminal's clock source.
    clock: u8,
    /// An output terminal's or a unit's source.
    source: u8,
}

impl Headset {
    /// Read a configuration descriptor, every interface and alternate
    /// setting of it: the headset's audio, or `None` if it has no audio
    /// control interface or no stream.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Headset> {
        let mut entities = [Entity::default(); MAX_ENTITIES];
        let mut count = 0;
        let mut control = None;
        let mut microphone = None;
        let mut earpiece = None;
        // The interface being walked: number, alternate, subclass.
        let mut interface = (0, 0, 0);
        // Its AS_GENERAL and FORMAT_TYPE: terminal link and channels;
        // format type, subslot and bits.
        let mut general = (0, 0);
        let mut format = (0, 0, 0);
        let mut at = 0;
        while let Some(&length) = bytes.get(at) {
            let length = usize::from(length);
            let Some(descriptor) = bytes.get(at..at + length).filter(|_| length >= 2) else {
                break;
            };
            // Its first bytes, as far as any read here goes; the arms check
            // `length` before reading past what came.
            let mut d = [0; 16];
            for (to, from) in d.iter_mut().zip(descriptor) {
                *to = *from;
            }
            match (d[1], interface.2) {
                (INTERFACE, _) => {
                    interface = interface_of(&d, length);
                    general = (0, 0);
                    format = (0, 0, 0);
                    if interface.2 == AUDIO_CONTROL && control.is_none() {
                        control = Some(d[2]);
                    }
                }
                (CS_INTERFACE, AUDIO_CONTROL) => {
                    if let Some(entity) = entity_of(&d, length)
                        && let Some(slot) = entities.get_mut(count)
                    {
                        *slot = entity;
                        count += 1;
                    }
                }
                (CS_INTERFACE, AUDIO_STREAMING) => match d[2] {
                    AS_GENERAL if length >= 11 => general = (d[3], d[10]),
                    FORMAT_TYPE if length >= 6 => format = (d[3], d[4], d[5]),
                    _ => {}
                },
                (ENDPOINT, AUDIO_STREAMING) => {
                    let entities = entities.get(..count).unwrap_or(&[]);
                    let found = Walked {
                        interface,
                        general,
                        format,
                    }
                    .stream(&d, length, entities);
                    match found {
                        Some(stream) if stream.endpoint & 0x80 != 0 => {
                            microphone = microphone.or(found);
                        }
                        Some(_) => earpiece = earpiece.or(found),
                        None => {}
                    }
                }
                _ => {}
            }
            at += length;
        }
        let control = control?;
        if microphone.is_none() && earpiece.is_none() {
            return None;
        }
        Some(Headset {
            control,
            microphone,
            earpiece,
        })
    }
}

/// The interface descriptor's number, alternate setting and audio
/// subclass. A short one is no interface of ours, so what follows it is not
/// credited to the one before.
fn interface_of(d: &[u8; 16], length: usize) -> (u8, u8, u8) {
    if length < 9 {
        return (0, 0, 0);
    }
    let subclass = if d[5] == AUDIO { d[6] } else { 0 };
    (d[2], d[3], subclass)
}

/// An entity of the audio control interface that a stream's path goes
/// through.
fn entity_of(d: &[u8; 16], length: usize) -> Option<Entity> {
    let (clock, source) = match d[2] {
        INPUT_TERMINAL if length >= 8 => (d[7], 0),
        OUTPUT_TERMINAL if length >= 9 => (d[8], d[7]),
        CLOCK_SOURCE if length >= 8 => (0, 0),
        FEATURE_UNIT if length >= 5 => (0, d[4]),
        _ => return None,
    };
    Some(Entity {
        id: d[3],
        subtype: d[2],
        clock,
        source,
    })
}

/// What the walk knows of the streaming interface an endpoint is in.
struct Walked {
    /// Number, alternate setting, subclass.
    interface: (u8, u8, u8),
    /// `AS_GENERAL`: terminal link, channels.
    general: (u8, u8),
    /// `FORMAT_TYPE`: format type, subslot, bits.
    format: (u8, u8, u8),
}

impl Walked {
    /// The stream endpoint `d` is, if it is an isochronous data endpoint
    /// of 16-bit samples in two bytes, on a clock source that is there, at
    /// an interval USB allows.
    fn stream(&self, d: &[u8; 16], length: usize, entities: &[Entity]) -> Option<Stream> {
        let data = length >= 7 && d[3] & 3 == ISOCHRONOUS && (d[3] >> 4) & 3 == USAGE_DATA;
        let (link, channels) = self.general;
        let (kind, subslot, bits) = self.format;
        let usable = kind == FORMAT_TYPE_I
            && bits == 16
            && subslot == 2
            && channels > 0
            && (1..=16).contains(&d[6]);
        if !data || !usable {
            return None;
        }
        Some(Stream {
            interface: self.interface.0,
            alternate: self.interface.1,
            endpoint: d[2],
            max_packet: u16::from_le_bytes([d[4], d[5]]) & 0x7FF,
            interval: d[6],
            channels,
            subslot,
            bits,
            clock: clock_of(entities, link)?,
            feature_unit: unit_of(entities, link, d[2] & 0x80 != 0),
        })
    }
}

/// The clock source of the terminal a stream links to, if the
/// configuration has it.
fn clock_of(entities: &[Entity], terminal: u8) -> Option<u8> {
    let clock = entities
        .iter()
        .find(|e| e.id == terminal && matches!(e.subtype, INPUT_TERMINAL | OUTPUT_TERMINAL))?
        .clock;
    entities
        .iter()
        .any(|e| e.id == clock && e.subtype == CLOCK_SOURCE)
        .then_some(clock)
}

/// The feature unit on a stream's path: for a microphone, the source of
/// the output terminal the stream takes its samples from; for an earpiece,
/// the unit whose source is the input terminal the stream feeds.
fn unit_of(entities: &[Entity], terminal: u8, inward: bool) -> Option<u8> {
    let unit = if inward {
        let source = entities.iter().find(|e| e.id == terminal)?.source;
        entities.iter().find(|e| e.id == source)?
    } else {
        entities
            .iter()
            .find(|e| e.source == terminal && e.subtype == FEATURE_UNIT)?
    };
    (unit.subtype == FEATURE_UNIT).then_some(unit.id)
}

/// Set clock source `clock`'s sampling frequency: 4 bytes of data, the
/// rate in Hz, little-endian.
#[must_use]
pub const fn set_sample_rate(control: u8, clock: u8) -> Request {
    Request {
        request_type: CLASS_OUT,
        request: CUR,
        value: SAMPLING_FREQUENCY << 8,
        index: ((clock as u16) << 8) | control as u16,
    }
}

/// Read clock source `clock`'s sampling frequency: 4 bytes.
#[must_use]
pub const fn get_sample_rate(control: u8, clock: u8) -> Request {
    Request {
        request_type: CLASS_IN,
        ..set_sample_rate(control, clock)
    }
}

/// Mute or unmute feature unit `unit`'s master channel: 1 byte of data,
/// 1 to mute.
#[must_use]
pub const fn set_mute(control: u8, unit: u8) -> Request {
    Request {
        request_type: CLASS_OUT,
        request: CUR,
        value: MUTE << 8,
        index: ((unit as u16) << 8) | control as u16,
    }
}

/// Select alternate setting `alternate` of `interface`: the standard
/// `SET_INTERFACE`, no data.
#[must_use]
pub const fn set_interface(interface: u8, alternate: u8) -> Request {
    Request {
        request_type: 0x01,
        request: 11,
        value: alternate as u16,
        index: interface as u16,
    }
}

/// The most configuration descriptor [`Earphones::enumerate`] reads.
const CONFIGURATION_BYTES: usize = 1024;

/// Why [`Earphones`] could not go on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// A request or the controller failed.
    Host(host::Error),
    /// The device is not a headset with both a microphone and an earpiece.
    NotEarphones,
}

impl From<host::Error> for Error {
    fn from(error: host::Error) -> Self {
        Self::Host(error)
    }
}

/// A headset with a microphone and an earpiece, addressed and configured,
/// and its isochronous endpoints while they stream. Finding the device,
/// waiting for its port and replugging it are the board's.
#[derive(Debug)]
pub struct Earphones {
    target: Target,
    /// Its audio control interface.
    pub control: u8,
    /// The stream from it.
    pub microphone: Stream,
    /// The stream to it.
    pub earpiece: Stream,
    /// The microphone's and the earpiece's isochronous endpoints, while
    /// open.
    isos: Option<(usize, usize)>,
}

impl Earphones {
    /// Give the device at `target`, which [`Host::open`] gave and nothing
    /// has addressed, `address`, read its configuration and, if it is a
    /// headset with both streams, configure it. On failure the target is
    /// released.
    ///
    /// # Errors
    ///
    /// [`Error::NotEarphones`] for any other device, [`Error::Host`] when a
    /// request fails.
    pub fn enumerate<H: Host>(hc: &mut H, mut target: Target, address: u8) -> Result<Self, Error> {
        match configure(hc, &mut target, address) {
            Ok(headset) => Ok(Self {
                target,
                control: headset.control,
                microphone: headset.microphone,
                earpiece: headset.earpiece,
                isos: None,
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

    /// Set both streams' clocks to `rate` Hz, unmute both paths, open both
    /// isochronous endpoints and select both streaming settings: the
    /// microphone's endpoint and the earpiece's, for [`Host::iso_read`] and
    /// [`Host::iso_write`]. If they are open already, they stay as they are.
    ///
    /// # Errors
    ///
    /// [`Error::Host`] when a request fails or the controller has no
    /// isochronous endpoint to give; nothing is left open.
    pub fn open<H: Host>(&mut self, hc: &mut H, rate: u32) -> Result<(usize, usize), Error> {
        if let Some(isos) = self.isos {
            return Ok(isos);
        }
        for stream in [self.microphone, self.earpiece] {
            let _ = hc.control(
                &self.target,
                &set_sample_rate(self.control, stream.clock).setup(4),
                Data::Out(&rate.to_le_bytes()),
            )?;
            if let Some(unit) = stream.feature_unit {
                let _ = hc.control(
                    &self.target,
                    &set_mute(self.control, unit).setup(1),
                    Data::Out(&[0]),
                )?;
            }
        }
        let microphone = hc.open_iso(&self.target, &self.microphone.endpoint(), true)?;
        let earpiece = match hc.open_iso(&self.target, &self.earpiece.endpoint(), false) {
            Ok(earpiece) => earpiece,
            Err(error) => {
                hc.close_iso(microphone);
                return Err(error.into());
            }
        };
        self.isos = Some((microphone, earpiece));
        for stream in [self.microphone, self.earpiece] {
            let selected = hc.control(
                &self.target,
                &set_interface(stream.interface, stream.alternate).setup(0),
                Data::None,
            );
            if let Err(error) = selected {
                self.stop(hc);
                return Err(error.into());
            }
        }
        Ok((microphone, earpiece))
    }

    /// The microphone's and the earpiece's isochronous endpoints, while
    /// open.
    #[must_use]
    pub const fn isos(&self) -> Option<(usize, usize)> {
        self.isos
    }

    /// Stop both streams, if open: select both interfaces' alternate
    /// setting 0, as far as the device still answers, and close both
    /// endpoints.
    pub fn stop<H: Host>(&mut self, hc: &mut H) {
        let Some((microphone, earpiece)) = self.isos.take() else {
            return;
        };
        for stream in [self.microphone, self.earpiece] {
            let _ = hc.control(
                &self.target,
                &set_interface(stream.interface, 0).setup(0),
                Data::None,
            );
        }
        hc.close_iso(microphone);
        hc.close_iso(earpiece);
    }

    /// Stop both streams and release the device.
    pub fn release<H: Host>(mut self, hc: &mut H) {
        self.stop(hc);
        hc.release(&self.target);
    }
}

/// Both streams of a headset, and its control interface.
struct Both {
    control: u8,
    microphone: Stream,
    earpiece: Stream,
}

/// Address the device and read its configuration: both its streams, then
/// configured.
fn configure<H: Host>(hc: &mut H, target: &mut Target, address: u8) -> Result<Both, Error> {
    let mut start = [0; 8];
    let _ = hc.control(
        target,
        &Setup::get_descriptor(DEVICE, 0, 0, 8),
        Data::In(&mut start),
    )?;
    let max_packet = if is_control_packet(start[7]) {
        u16::from(start[7])
    } else {
        64
    };
    hc.assign(target, address, max_packet)?;
    let mut config = [0; CONFIGURATION_BYTES];
    let got = hc.control(
        target,
        &Setup::get_descriptor(CONFIGURATION, 0, 0, 9),
        Data::In(&mut config[..9]),
    )?;
    let total = config
        .get(..got)
        .and_then(Configuration::total_length)
        .map_or(9, usize::from)
        .min(CONFIGURATION_BYTES);
    let length = u16::try_from(total).unwrap_or(9);
    let read = config.get_mut(..total).unwrap_or_default();
    let got = hc.control(
        target,
        &Setup::get_descriptor(CONFIGURATION, 0, 0, length),
        Data::In(read),
    )?;
    let bytes = config.get(..got).unwrap_or_default();
    let headset = Headset::parse(bytes).ok_or(Error::NotEarphones)?;
    let (Some(microphone), Some(earpiece)) = (headset.microphone, headset.earpiece) else {
        return Err(Error::NotEarphones);
    };
    let value = Configuration::parse(bytes).map_or(1, |c| c.value);
    let _ = hc.control(target, &Setup::set_configuration(value), Data::None)?;
    Ok(Both {
        control: headset.control,
        microphone,
        earpiece,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The configuration descriptor of the LUDOS USB-C earphones
    /// (`3302:3b77`), read on the board's host port on 2026-12-14.
    pub(crate) const LUDOS: [u8; 648] = [
        0x09, 0x02, 0x88, 0x02, 0x04, 0x01, 0x00, 0x80, 0x32, 0x08, 0x0b, 0x00, 0x03, 0x01, 0x00,
        0x20, 0x00, 0x09, 0x04, 0x00, 0x00, 0x00, 0x01, 0x01, 0x20, 0x00, 0x09, 0x24, 0x01, 0x00,
        0x02, 0x04, 0x77, 0x00, 0x00, 0x08, 0x24, 0x0a, 0x01, 0x07, 0x07, 0x00, 0x00, 0x08, 0x24,
        0x0a, 0x02, 0x07, 0x07, 0x00, 0x00, 0x11, 0x24, 0x02, 0x03, 0x02, 0x04, 0x08, 0x01, 0x02,
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x24, 0x06, 0x04, 0x03, 0x0f, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x0c, 0x24, 0x03, 0x05,
        0x01, 0x01, 0x00, 0x04, 0x01, 0x00, 0x00, 0x00, 0x11, 0x24, 0x02, 0x06, 0x01, 0x01, 0x00,
        0x02, 0x02, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x24, 0x06, 0x07, 0x06,
        0x0f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x0c, 0x24,
        0x03, 0x08, 0x01, 0x03, 0x00, 0x07, 0x02, 0x00, 0x00, 0x00, 0x09, 0x04, 0x01, 0x00, 0x00,
        0x01, 0x02, 0x20, 0x00, 0x09, 0x04, 0x01, 0x01, 0x01, 0x01, 0x02, 0x20, 0x00, 0x10, 0x24,
        0x01, 0x05, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00, 0x00, 0x06,
        0x24, 0x02, 0x01, 0x02, 0x10, 0x07, 0x05, 0x83, 0x0d, 0x18, 0x00, 0x01, 0x08, 0x25, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x04, 0x02, 0x00, 0x00, 0x01, 0x02, 0x20, 0x00, 0x09,
        0x04, 0x02, 0x01, 0x01, 0x01, 0x02, 0x20, 0x00, 0x10, 0x24, 0x01, 0x06, 0x00, 0x01, 0x01,
        0x00, 0x00, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00, 0x00, 0x06, 0x24, 0x02, 0x01, 0x02, 0x10,
        0x07, 0x05, 0x03, 0x0d, 0x30, 0x00, 0x01, 0x08, 0x25, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x09, 0x04, 0x02, 0x02, 0x01, 0x01, 0x02, 0x20, 0x00, 0x10, 0x24, 0x01, 0x06, 0x00, 0x01,
        0x01, 0x00, 0x00, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00, 0x00, 0x06, 0x24, 0x02, 0x01, 0x02,
        0x10, 0x07, 0x05, 0x03, 0x0d, 0x60, 0x00, 0x01, 0x08, 0x25, 0x01, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x09, 0x04, 0x02, 0x03, 0x01, 0x01, 0x02, 0x20, 0x00, 0x10, 0x24, 0x01, 0x06, 0x00,
        0x01, 0x01, 0x00, 0x00, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00, 0x00, 0x06, 0x24, 0x02, 0x01,
        0x02, 0x10, 0x07, 0x05, 0x03, 0x0d, 0xc0, 0x00, 0x01, 0x08, 0x25, 0x01, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x09, 0x04, 0x02, 0x04, 0x01, 0x01, 0x02, 0x20, 0x00, 0x10, 0x24, 0x01, 0x06,
        0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00, 0x00, 0x06, 0x24, 0x02,
        0x01, 0x03, 0x18, 0x07, 0x05, 0x03, 0x0d, 0x48, 0x00, 0x01, 0x08, 0x25, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x09, 0x04, 0x02, 0x05, 0x01, 0x01, 0x02, 0x20, 0x00, 0x10, 0x24, 0x01,
        0x06, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00, 0x00, 0x06, 0x24,
        0x02, 0x01, 0x03, 0x18, 0x07, 0x05, 0x03, 0x0d, 0x90, 0x00, 0x01, 0x08, 0x25, 0x01, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x09, 0x04, 0x02, 0x06, 0x01, 0x01, 0x02, 0x20, 0x00, 0x10, 0x24,
        0x01, 0x06, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00, 0x00, 0x06,
        0x24, 0x02, 0x01, 0x03, 0x18, 0x07, 0x05, 0x03, 0x0d, 0x20, 0x01, 0x01, 0x08, 0x25, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x04, 0x02, 0x07, 0x01, 0x01, 0x02, 0x20, 0x00, 0x10,
        0x24, 0x01, 0x06, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00, 0x00,
        0x06, 0x24, 0x02, 0x01, 0x04, 0x20, 0x07, 0x05, 0x03, 0x0d, 0x60, 0x00, 0x01, 0x08, 0x25,
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x04, 0x02, 0x08, 0x01, 0x01, 0x02, 0x20, 0x00,
        0x10, 0x24, 0x01, 0x06, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00,
        0x00, 0x06, 0x24, 0x02, 0x01, 0x04, 0x20, 0x07, 0x05, 0x03, 0x0d, 0xc0, 0x00, 0x01, 0x08,
        0x25, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x04, 0x02, 0x09, 0x01, 0x01, 0x02, 0x20,
        0x00, 0x10, 0x24, 0x01, 0x06, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x02, 0x03, 0x00, 0x00,
        0x00, 0x00, 0x06, 0x24, 0x02, 0x01, 0x04, 0x20, 0x07, 0x05, 0x03, 0x0d, 0x80, 0x01, 0x01,
        0x08, 0x25, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x04, 0x03, 0x00, 0x01, 0x03, 0x00,
        0x00, 0x00, 0x09, 0x21, 0x11, 0x01, 0x00, 0x01, 0x22, 0x2f, 0x00, 0x07, 0x05, 0x84, 0x03,
        0x03, 0x00, 0x06,
    ];

    #[test]
    fn the_earphones_have_a_microphone_and_an_earpiece() {
        let headset = Headset::parse(&LUDOS).expect("audio");
        assert_eq!(headset.control, 0);
        assert_eq!(
            headset.microphone,
            Some(Stream {
                interface: 1,
                alternate: 1,
                endpoint: 0x83,
                max_packet: 24,
                interval: 1,
                channels: 2,
                subslot: 2,
                bits: 16,
                clock: 1,
                feature_unit: Some(4),
            })
        );
        assert_eq!(
            headset.earpiece,
            Some(Stream {
                interface: 2,
                alternate: 1,
                endpoint: 0x03,
                max_packet: 48,
                interval: 1,
                channels: 2,
                subslot: 2,
                bits: 16,
                clock: 2,
                feature_unit: Some(7),
            })
        );
    }

    /// The earphones' descriptor with the byte `at` past where `start`
    /// first is set to `value`.
    fn patched(start: &[u8], at: usize, value: u8) -> [u8; 648] {
        let mut bytes = LUDOS;
        let found = LUDOS
            .windows(start.len())
            .position(|window| window == start)
            .expect("in the descriptor");
        bytes[found + at] = value;
        bytes
    }

    const MICROPHONE_ENDPOINT: [u8; 4] = [7, 5, 0x83, 0x0d];
    const MICROPHONE_GENERAL: [u8; 4] = [0x10, 0x24, 0x01, 0x05];
    const MICROPHONE_FORMAT: [u8; 6] = [0x06, 0x24, 0x02, 0x01, 0x02, 0x10];
    const MICROPHONE_TERMINAL: [u8; 4] = [0x0c, 0x24, 0x03, 0x05];

    fn microphone(bytes: &[u8]) -> Option<Stream> {
        Headset::parse(bytes).and_then(|headset| headset.microphone)
    }

    #[test]
    fn an_interval_past_16_is_not_taken() {
        assert_eq!(microphone(&patched(&MICROPHONE_ENDPOINT, 6, 40)), None);
        let stream = Stream {
            interval: 40,
            ..microphone(&LUDOS).expect("a microphone")
        };
        assert_eq!(stream.frames_per_interval(48_000), u32::MAX, "no overflow");
    }

    #[test]
    fn a_feedback_endpoint_is_not_a_microphone() {
        assert_eq!(microphone(&patched(&MICROPHONE_ENDPOINT, 3, 0x11)), None);
    }

    #[test]
    fn a_stream_without_channels_or_two_byte_samples_is_not_taken() {
        assert_eq!(microphone(&patched(&MICROPHONE_GENERAL, 10, 0)), None);
        assert_eq!(microphone(&patched(&MICROPHONE_FORMAT, 4, 1)), None);
        assert_eq!(
            microphone(&patched(&MICROPHONE_FORMAT, 3, 2)),
            None,
            "not type I"
        );
    }

    #[test]
    fn a_stream_without_a_clock_source_is_not_taken() {
        assert_eq!(microphone(&patched(&MICROPHONE_TERMINAL, 8, 9)), None);
    }

    #[test]
    fn a_microframe_at_48_khz_is_six_frames() {
        let headset = Headset::parse(&LUDOS).expect("audio");
        let microphone = headset.microphone.expect("a microphone");
        assert_eq!(microphone.frames_per_interval(48_000), 6);
        assert_eq!(microphone.frame_bytes(), 4);
    }

    #[test]
    fn a_descriptor_cut_short_keeps_what_came_whole() {
        // Up to the end of the microphone's endpoint, and a few bytes more,
        // short of the earpiece's at 240.
        let cut = Headset::parse(&LUDOS[..200]).expect("audio");
        assert!(cut.microphone.is_some(), "the microphone came whole");
        assert_eq!(cut.earpiece, None, "the earpiece did not");
        assert_eq!(Headset::parse(&LUDOS[..20]), None, "no stream");
    }

    #[test]
    fn requests_name_the_entity_and_the_interface() {
        assert_eq!(
            set_sample_rate(0, 2),
            Request {
                request_type: 0x21,
                request: 1,
                value: 0x0100,
                index: 0x0200,
            }
        );
        assert_eq!(get_sample_rate(0, 1).request_type, 0xA1);
        assert_eq!(set_mute(0, 7).index, 0x0700);
        assert_eq!(set_interface(2, 1).value, 1);
        assert_eq!(set_interface(2, 1).index, 2);
    }
}
