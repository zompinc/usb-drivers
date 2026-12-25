//! USB Audio Class devices, release 1.0 or 2.0, as a host drives them: a
//! headset's microphone and earpiece, or a sound card's input and output.
//!
//! 1. [`Headset::parse`] reads the configuration: the audio control
//!    interface's clock sources, terminals and units, and each streaming
//!    interface's alternate settings. For each direction it takes the first
//!    setting with 16-bit samples and an isochronous endpoint.
//! 1. Each stream's rate is set, such as to 48 kHz: on a 2.0 device on its
//!    clock source ([`set_sample_rate`]), on a 1.0 device on its endpoint
//!    ([`set_endpoint_rate`]); [`set_mute`] unmutes the feature unit on its
//!    path, if it has one.
//! 1. The host opens each stream's isochronous endpoint, then
//!    [`set_interface`] selects its alternate setting, and the device
//!    starts moving samples: [`Stream::frames_each_interval`] each
//!    interval, as the endpoint is paced by the host's frames.
//!
//! [`Earphones`] does all of this over any [`Host`], for a device with both
//! a microphone and an earpiece.
//!
//! From the USB Device Class Definitions for Audio Devices, releases 1.0
//! and 2.0.

use crate::host::{self, Data, Endpoint, Host, Target};
use crate::usb::{Setup, Speed};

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
/// Class, to an endpoint, host to device.
const CLASS_ENDPOINT_OUT: u8 = 0x22;
/// The CUR attribute (A.14).
const CUR: u8 = 0x01;
/// A clock source's sampling frequency control (2.0, A.17.1), and an
/// endpoint's (1.0, A.10.3 of the 1.0 release).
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
/// The interface protocol of a 2.0 device's audio interfaces; a 1.0
/// device's is 0, and one of any other release is not taken.
const IP_VERSION_02_00: u8 = 0x20;
/// Audio control descriptor subtypes (A.9), the same in both releases.
const INPUT_TERMINAL: u8 = 2;
const OUTPUT_TERMINAL: u8 = 3;
const MIXER_UNIT: u8 = 4;
const SELECTOR_UNIT: u8 = 5;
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
/// The most input pins of a mixer or selector unit followed.
const MAX_PINS: usize = 4;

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
    /// The clock source the stream runs on; 0 on a 1.0 device, which has
    /// none, and whose rate is set on the endpoint.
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
        self.frames_each_interval(rate, Speed::High)
    }

    /// The frames one interval carries at `rate` Hz on a bus of `speed`:
    /// an interval is `2^(bInterval - 1)` microframes at high speed, 8000 a
    /// second, or frames at full speed, 1000 a second. At a rate the
    /// intervals do not divide, such as 44.1 kHz in 1 ms, the frames of a
    /// whole interval: the rest is the caller's to spread.
    #[must_use]
    pub const fn frames_each_interval(&self, rate: u32, speed: Speed) -> u32 {
        let interval = if self.interval == 0 { 1 } else { self.interval };
        let Some(ticks) = 1_u64.checked_shl(interval as u32 - 1) else {
            return u32::MAX;
        };
        let second = if matches!(speed, Speed::High) {
            8000
        } else {
            1000
        };
        let frames = (rate as u64).saturating_mul(ticks) / second;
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

    /// Whether it is a 1.0 device's: its rate is set on its endpoint, with
    /// [`set_endpoint_rate`], rather than on a clock source.
    #[must_use]
    pub const fn rate_on_endpoint(&self) -> bool {
        self.clock == 0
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
    /// A 2.0 terminal's clock source.
    clock: u8,
    /// An output terminal's or a unit's sources: one, or a mixer's or a
    /// selector's input pins, as far as [`MAX_PINS`]; 0 for none.
    sources: [u8; MAX_PINS],
}

impl Entity {
    /// The first of its sources.
    const fn source(&self) -> u8 {
        self.sources[0]
    }

    fn takes(&self, id: u8) -> bool {
        id != 0 && self.sources.contains(&id)
    }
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
        // The interface being walked: number, alternate, subclass, and
        // whether it is a 1.0 device's.
        let mut interface = (0, 0, 0, false);
        // Its AS_GENERAL and FORMAT_TYPE: terminal link and channels;
        // format type, subslot and bits.
        let mut general = (0, 0);
        let mut format = (0, 0, 0);
        // Endpoints of the setting seen: a 1.0 setting's data endpoint is
        // its first, and one after it is a synch endpoint.
        let mut endpoints = 0_u8;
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
            let v1 = interface.3;
            match (d[1], interface.2) {
                (INTERFACE, _) => {
                    interface = interface_of(&d, length);
                    endpoints = 0;
                    general = (0, 0);
                    format = (0, 0, 0);
                    if interface.2 == AUDIO_CONTROL && control.is_none() {
                        control = Some(d[2]);
                    }
                }
                (CS_INTERFACE, AUDIO_CONTROL) => {
                    if let Some(entity) = entity_of(&d, length, v1)
                        && let Some(slot) = entities.get_mut(count)
                    {
                        *slot = entity;
                        count += 1;
                    }
                }
                // A 1.0 device names the channels in its format, a 2.0 one
                // in its general descriptor.
                (CS_INTERFACE, AUDIO_STREAMING) => match d[2] {
                    AS_GENERAL if v1 && length >= 7 => general.0 = d[3],
                    AS_GENERAL if length >= 11 => general = (d[3], d[10]),
                    FORMAT_TYPE if v1 && length >= 8 => {
                        general.1 = d[4];
                        format = (d[3], d[5], d[6]);
                    }
                    FORMAT_TYPE if !v1 && length >= 6 => format = (d[3], d[4], d[5]),
                    _ => {}
                },
                (ENDPOINT, AUDIO_STREAMING) if v1 && endpoints > 0 => {}
                (ENDPOINT, AUDIO_STREAMING) => {
                    endpoints = endpoints.saturating_add(1);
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

/// The interface descriptor's number, alternate setting, audio subclass,
/// and whether it is a 1.0 device's. A short one is no interface of ours,
/// so what follows it is not credited to the one before.
fn interface_of(d: &[u8; 16], length: usize) -> (u8, u8, u8, bool) {
    if length < 9 {
        return (0, 0, 0, false);
    }
    // Release 1.0's protocol is 0, 2.0's 0x20; any other is not ours.
    let ours = d[5] == AUDIO && matches!(d[7], 0 | IP_VERSION_02_00);
    let subclass = if ours { d[6] } else { 0 };
    (d[2], d[3], subclass, d[7] == 0)
}

/// An entity of the audio control interface that a stream's path goes
/// through, of a 1.0 device if `v1`.
fn entity_of(d: &[u8; 16], length: usize, v1: bool) -> Option<Entity> {
    let mut sources = [0; MAX_PINS];
    let clock = match d[2] {
        INPUT_TERMINAL if v1 && length >= 12 => 0,
        INPUT_TERMINAL if !v1 && length >= 8 => d[7],
        OUTPUT_TERMINAL if length >= 9 => {
            sources[0] = d[7];
            if v1 { 0 } else { d[8] }
        }
        CLOCK_SOURCE if !v1 && length >= 8 => 0,
        FEATURE_UNIT if length >= 5 => {
            sources[0] = d[4];
            0
        }
        // bNrInPins, then a source each.
        MIXER_UNIT | SELECTOR_UNIT if length >= 5 => {
            let pins = usize::from(d[4]).min(length.saturating_sub(5));
            for (to, from) in sources.iter_mut().zip(d.iter().skip(5).take(pins)) {
                *to = *from;
            }
            0
        }
        _ => return None,
    };
    Some(Entity {
        id: d[3],
        subtype: d[2],
        clock,
        sources,
    })
}

/// What the walk knows of the streaming interface an endpoint is in.
struct Walked {
    /// Number, alternate setting, subclass, a 1.0 device's.
    interface: (u8, u8, u8, bool),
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
        // An endpoint other than 0, with no reserved bit of its address set.
        let data = length >= 7
            && d[2] & 0x0F != 0
            && d[2] & 0x70 == 0
            && d[3] & 3 == ISOCHRONOUS
            && (d[3] >> 4) & 3 == USAGE_DATA;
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
            clock: if self.interface.3 {
                0
            } else {
                clock_of(entities, link)?
            },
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
    // 0 names no entity, and is what a 1.0 stream's clock reads.
    if clock == 0 {
        return None;
    }
    entities
        .iter()
        .any(|e| e.id == clock && e.subtype == CLOCK_SOURCE)
        .then_some(clock)
}

/// The feature unit nearest a stream on its path, past any mixer or
/// selector: for a microphone, up from the output terminal the stream takes
/// its samples from (a mixer's or selector's first pin); for an earpiece,
/// down from the input terminal the stream feeds.
fn unit_of(entities: &[Entity], terminal: u8, inward: bool) -> Option<u8> {
    let mut at = terminal;
    for _ in 0..MAX_ENTITIES {
        let next = if inward {
            let source = entities.iter().find(|e| e.id == at)?.source();
            entities.iter().find(|e| e.id == source)?
        } else {
            entities.iter().find(|e| {
                e.takes(at) && matches!(e.subtype, MIXER_UNIT | SELECTOR_UNIT | FEATURE_UNIT)
            })?
        };
        match next.subtype {
            FEATURE_UNIT => return Some(next.id),
            MIXER_UNIT | SELECTOR_UNIT => at = next.id,
            _ => return None,
        }
    }
    None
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

/// On a 1.0 device, set endpoint `endpoint`'s sampling frequency (its
/// address, with the direction bit): 3 bytes of data, the rate in Hz,
/// little-endian.
#[must_use]
pub const fn set_endpoint_rate(endpoint: u8) -> Request {
    Request {
        request_type: CLASS_ENDPOINT_OUT,
        request: CUR,
        value: SAMPLING_FREQUENCY << 8,
        index: endpoint as u16,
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
    let setup = Setup::set_interface(interface, alternate);
    Request {
        request_type: setup.request_type,
        request: setup.request,
        value: setup.value,
        index: setup.index,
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

    /// The frames each stream carries an interval at `rate` Hz, on the bus
    /// the device is on: the microphone's and the earpiece's.
    #[must_use]
    pub const fn frames_each_interval(&self, rate: u32) -> (u32, u32) {
        let speed = self.target.speed;
        (
            self.microphone.frames_each_interval(rate, speed),
            self.earpiece.frames_each_interval(rate, speed),
        )
    }

    /// Set both streams to `rate` Hz, unmute both paths, open both
    /// isochronous endpoints and select both streaming settings: the
    /// microphone's endpoint and the earpiece's, for [`Host::iso_read`] and
    /// [`Host::iso_write`]. If they are open already, they stay as they are.
    /// A 1.0 device that stalls the rate is taken to have only the one it
    /// runs at.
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
            let hz = rate.to_le_bytes();
            if stream.rate_on_endpoint() {
                let set = hc.control(
                    &self.target,
                    &set_endpoint_rate(stream.endpoint).setup(3),
                    Data::Out(hz.get(..3).unwrap_or(&hz)),
                );
                match set {
                    Ok(_) | Err(host::Error::Stall) => {}
                    Err(error) => return Err(error.into()),
                }
            } else {
                let _ = hc.control(
                    &self.target,
                    &set_sample_rate(self.control, stream.clock).setup(4),
                    Data::Out(&hz),
                )?;
            }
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
    let mut config = [0; CONFIGURATION_BYTES];
    let bytes = host::read_configuration(hc, target, address, &mut config)?;
    let headset = Headset::parse(bytes).ok_or(Error::NotEarphones)?;
    let (Some(microphone), Some(earpiece)) = (headset.microphone, headset.earpiece) else {
        return Err(Error::NotEarphones);
    };
    host::set_configuration(hc, target, bytes)?;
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

    /// The configuration descriptor of a full-speed Audio 1.0 sound card
    /// (`1b3f:2008`): playback from input terminal 1 through mixer 8 to
    /// feature unit 6; the microphone's through feature unit 5 and
    /// selector 9 to output terminal 2.
    pub(crate) const SOUND_CARD: [u8; 253] = [
        0x09, 0x02, 0xfd, 0x00, 0x04, 0x01, 0x00, 0x80, 0x32, 0x09, 0x04, 0x00, 0x00, 0x00, 0x01,
        0x01, 0x00, 0x00, 0x0a, 0x24, 0x01, 0x00, 0x01, 0x64, 0x00, 0x02, 0x01, 0x02, 0x0c, 0x24,
        0x02, 0x01, 0x01, 0x01, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00, 0x0c, 0x24, 0x02, 0x04, 0x01,
        0x02, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x09, 0x24, 0x03, 0x03, 0x01, 0x03, 0x00, 0x06,
        0x00, 0x09, 0x24, 0x03, 0x02, 0x01, 0x01, 0x00, 0x09, 0x00, 0x07, 0x24, 0x05, 0x09, 0x01,
        0x05, 0x00, 0x0a, 0x24, 0x06, 0x06, 0x08, 0x01, 0x01, 0x02, 0x02, 0x00, 0x09, 0x24, 0x06,
        0x05, 0x04, 0x01, 0x43, 0x00, 0x00, 0x09, 0x24, 0x06, 0x07, 0x04, 0x01, 0x03, 0x00, 0x00,
        0x0d, 0x24, 0x04, 0x08, 0x02, 0x01, 0x07, 0x02, 0x03, 0x00, 0x00, 0x00, 0x00, 0x09, 0x04,
        0x01, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x09, 0x04, 0x01, 0x01, 0x01, 0x01, 0x02, 0x00,
        0x00, 0x07, 0x24, 0x01, 0x01, 0x01, 0x01, 0x00, 0x0e, 0x24, 0x02, 0x01, 0x02, 0x02, 0x10,
        0x02, 0x44, 0xac, 0x00, 0x80, 0xbb, 0x00, 0x09, 0x05, 0x05, 0x01, 0xc0, 0x00, 0x01, 0x00,
        0x00, 0x07, 0x25, 0x01, 0x01, 0x00, 0x00, 0x00, 0x09, 0x04, 0x02, 0x00, 0x00, 0x01, 0x02,
        0x00, 0x00, 0x09, 0x04, 0x02, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00, 0x07, 0x24, 0x01, 0x02,
        0x01, 0x01, 0x00, 0x0e, 0x24, 0x02, 0x01, 0x01, 0x02, 0x10, 0x02, 0x44, 0xac, 0x00, 0x80,
        0xbb, 0x00, 0x09, 0x05, 0x86, 0x01, 0x64, 0x00, 0x01, 0x00, 0x00, 0x07, 0x25, 0x01, 0x01,
        0x00, 0x00, 0x00, 0x09, 0x04, 0x03, 0x00, 0x01, 0x03, 0x00, 0x00, 0x00, 0x09, 0x21, 0x01,
        0x02, 0x00, 0x01, 0x22, 0x29, 0x00, 0x07, 0x05, 0x83, 0x03, 0x08, 0x00, 0x20,
    ];

    #[test]
    fn an_audio_1_0_card_has_its_streams_and_their_feature_units() {
        let card = Headset::parse(&SOUND_CARD).expect("audio");
        assert_eq!(card.control, 0);
        assert_eq!(
            card.microphone,
            Some(Stream {
                interface: 2,
                alternate: 1,
                endpoint: 0x86,
                max_packet: 100,
                interval: 1,
                channels: 1,
                subslot: 2,
                bits: 16,
                clock: 0,
                feature_unit: Some(5),
            }),
            "past the selector"
        );
        assert_eq!(
            card.earpiece,
            Some(Stream {
                interface: 1,
                alternate: 1,
                endpoint: 0x05,
                max_packet: 192,
                interval: 1,
                channels: 2,
                subslot: 2,
                bits: 16,
                clock: 0,
                feature_unit: Some(6),
            }),
            "past the mixer, not the sidetone's unit"
        );
        assert!(
            card.earpiece
                .is_some_and(|stream| stream.rate_on_endpoint())
        );
        let ludos = Headset::parse(&LUDOS).expect("audio");
        assert!(
            ludos
                .earpiece
                .is_some_and(|stream| !stream.rate_on_endpoint())
        );
    }

    #[test]
    fn a_1_0_synch_endpoint_is_not_a_microphone() {
        // Asynchronous playback: the earpiece's data endpoint, then its
        // synch endpoint, IN 0x81, refreshed every 32 ms.
        let data = [9, 5, 0x05, 0x01, 0xc0, 0x00, 0x01, 0x00, 0x00];
        let at = SOUND_CARD
            .windows(data.len())
            .position(|window| window == data)
            .expect("the earpiece's endpoint")
            + data.len()
            + 7;
        let mut bytes = SOUND_CARD[..at].to_vec();
        bytes.extend_from_slice(&[9, 5, 0x81, 0x01, 3, 0, 1, 5, 0]);
        bytes.extend_from_slice(&SOUND_CARD[at..]);
        let card = Headset::parse(&bytes).expect("audio");
        assert_eq!(card.microphone.map(|stream| stream.endpoint), Some(0x86));
        assert_eq!(card.earpiece.map(|stream| stream.endpoint), Some(0x05));
    }

    #[test]
    fn a_2_0_clock_source_0_is_no_clock() {
        // The microphone's clock source and its terminal's clock made 0.
        let mut bytes = patched(&[8, 0x24, 0x0a, 1], 3, 0);
        let terminal = bytes
            .windows(MICROPHONE_TERMINAL.len())
            .position(|window| window == MICROPHONE_TERMINAL)
            .expect("the terminal");
        bytes[terminal + 8] = 0;
        assert_eq!(microphone(&bytes), None);
    }

    #[test]
    fn an_endpoint_0_or_with_reserved_bits_is_not_a_stream() {
        assert_eq!(microphone(&patched(&MICROPHONE_ENDPOINT, 2, 0x80)), None);
        assert_eq!(microphone(&patched(&MICROPHONE_ENDPOINT, 2, 0xf3)), None);
    }

    #[test]
    fn an_audio_3_0_device_is_not_taken() {
        // Every audio interface's protocol made IP_VERSION_03_00, on a
        // card whose descriptors are otherwise 1.0's.
        let mut bytes = SOUND_CARD;
        let mut at = 0;
        while let Some(&length) = bytes.get(at) {
            if bytes[at + 1] == INTERFACE && bytes[at + 5] == AUDIO {
                bytes[at + 7] = 0x30;
            }
            at += usize::from(length);
        }
        assert_eq!(Headset::parse(&bytes), None);
    }

    #[test]
    fn a_full_speed_frame_at_48_khz_is_48_frames() {
        let earpiece = Headset::parse(&SOUND_CARD)
            .and_then(|card| card.earpiece)
            .expect("an earpiece");
        assert_eq!(earpiece.frames_each_interval(48_000, Speed::Full), 48);
        assert_eq!(earpiece.frames_each_interval(44_100, Speed::Full), 44);
        assert_eq!(earpiece.frames_each_interval(48_000, Speed::High), 6);
        assert_eq!(earpiece.frames_per_interval(48_000), 6);
    }

    #[test]
    fn a_selector_with_more_pins_than_it_has_bytes_reads_only_what_came() {
        // The selector's bNrInPins, 1, made 9: its one source byte is
        // still the only one taken.
        let mut bytes = SOUND_CARD;
        let at = bytes
            .windows(4)
            .position(|window| window == [7, 0x24, 5, 9])
            .expect("the selector");
        bytes[at + 4] = 9;
        let microphone = Headset::parse(&bytes).and_then(|card| card.microphone);
        assert_eq!(microphone.and_then(|stream| stream.feature_unit), Some(5));
    }

    #[test]
    fn a_path_that_loops_ends() {
        // The selector's source made itself.
        let mut bytes = SOUND_CARD;
        let at = bytes
            .windows(4)
            .position(|window| window == [7, 0x24, 5, 9])
            .expect("the selector");
        bytes[at + 5] = 9;
        let microphone = Headset::parse(&bytes).and_then(|card| card.microphone);
        assert_eq!(microphone.and_then(|stream| stream.feature_unit), None);
    }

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
        assert_eq!(
            set_endpoint_rate(0x86),
            Request {
                request_type: 0x22,
                request: 1,
                value: 0x0100,
                index: 0x0086,
            }
        );
        assert_eq!(set_interface(2, 1).value, 1);
        assert_eq!(set_interface(2, 1).index, 2);
    }
}
