//! One endpoint's state, shared by the program's side ([`Port`]'s
//! [`Endpoints`] methods) and the driver's side (the endpoint's pump).
//!
//! [`Port`]: crate::Port
//! [`Endpoints`]: usb_function::Endpoints

use usb_function::{EndpointInfo, Speed, TransferKind};

use crate::ring::Ring;

#[derive(Debug)]
pub(crate) struct Slot<const B: usize> {
    /// The endpoint as allocated from the driver, at the fastest speed.
    pub(crate) info: EndpointInfo,
    /// Whether the driver gave it out. One it did not stays disabled.
    pub(crate) allocated: bool,
    /// The endpoint as the function's configuration has it now, at the
    /// current speed, if it enables the endpoint.
    pub(crate) wanted: Option<EndpointInfo>,
    /// The endpoint as the controller has it enabled.
    active: Option<EndpointInfo>,
    /// Whether a bulk transfer of whole packets ends with an empty one.
    zero_packets: bool,
    /// IN: what waits to go. OUT: what was received and not yet read.
    /// Isochronous packets keep their lengths in it.
    ring: Ring<B>,
    /// Bytes a bulk or interrupt IN transfer has taken and the driver has
    /// not finished sending.
    in_flight: usize,
    /// The driver's packet size at the bus's speed: an OUT read of this
    /// many bytes takes one packet, where a larger one would take several.
    pub(crate) driver_packet: u16,
}

/// The largest packet USB 2.0 allows at full speed, by transfer type.
pub(crate) const fn full_speed_limit(kind: TransferKind) -> u16 {
    match kind {
        TransferKind::Bulk | TransferKind::Interrupt => 64,
        TransferKind::Isochronous => 1023,
    }
}

impl<const B: usize> Slot<B> {
    pub(crate) const fn new(info: EndpointInfo) -> Self {
        Self {
            info,
            allocated: false,
            wanted: None,
            active: None,
            zero_packets: true,
            ring: Ring::new(),
            in_flight: 0,
            driver_packet: info.max_packet,
        }
    }

    /// The driver's packet size at `speed`, as `run` allocated the
    /// endpoint.
    pub(crate) fn set_speed(&mut self, speed: Speed) {
        self.driver_packet = match speed {
            Speed::High => self.info.max_packet,
            Speed::Full => self.info.max_packet.min(full_speed_limit(self.info.kind)),
        };
    }

    pub(crate) const fn active(&self) -> Option<EndpointInfo> {
        self.active
    }

    /// The controller enabled the endpoint as `info`, or disabled it for
    /// `None`. A change drops what waited: it was for the old setting.
    pub(crate) fn set_active(&mut self, info: Option<EndpointInfo>) {
        if self.active != info {
            self.ring.clear();
            self.in_flight = 0;
        }
        self.active = info;
    }

    /// The endpoint as enabled, if it is enabled with this direction and
    /// one of `kinds`.
    fn enabled(&self, is_in: bool, isochronous: bool) -> Option<EndpointInfo> {
        self.active.filter(|info| {
            info.is_in() == is_in && (info.kind == TransferKind::Isochronous) == isochronous
        })
    }

    // -- The program's side ---------------------------------------------

    pub(crate) fn write(&mut self, bytes: &[u8]) -> usize {
        let Some(info) = self.enabled(true, false) else {
            return 0;
        };
        // An interrupt IN endpoint carries messages: one write is one
        // transfer, whole, and only once the last one went.
        if info.kind == TransferKind::Interrupt
            && (self.pending() != 0 || bytes.is_empty() || bytes.len() > B)
        {
            return 0;
        }
        self.ring.push(bytes)
    }

    pub(crate) fn read(&mut self, bytes: &mut [u8]) -> usize {
        if self.enabled(false, false).is_none() {
            return 0;
        }
        self.ring.pop(bytes)
    }

    pub(crate) const fn pending(&self) -> usize {
        self.ring.len() + self.in_flight
    }

    pub(crate) const fn set_zero_length_packets(&mut self, on: bool) {
        self.zero_packets = on;
    }

    pub(crate) fn iso_write(&mut self, packet: &[u8]) -> bool {
        match self.enabled(true, true) {
            Some(info) if packet.len() <= usize::from(info.max_packet) => {
                self.ring.push_packet(packet)
            }
            Some(_) | None => false,
        }
    }

    pub(crate) fn iso_space(&self) -> usize {
        self.enabled(true, true).map_or(0, |info| {
            self.ring.packet_space(usize::from(info.max_packet))
        })
    }

    pub(crate) fn iso_read(&mut self, bytes: &mut [u8]) -> Option<usize> {
        let _info = self.enabled(false, true)?;
        self.ring.pop_packet(bytes)
    }

    // -- The driver's side ----------------------------------------------

    /// The next IN transfer, copied into `bytes`: its length and whether
    /// it ends with a zero-length packet. `None` while nothing waits, or a
    /// bulk or interrupt transfer is still going.
    pub(crate) fn take_in(&mut self, bytes: &mut [u8]) -> Option<(usize, bool)> {
        let info = self.active.filter(EndpointInfo::is_in)?;
        if info.kind == TransferKind::Isochronous {
            return self.ring.pop_packet(bytes).map(|length| (length, false));
        }
        if self.in_flight != 0 || self.ring.len() == 0 {
            return None;
        }
        let length = self.ring.pop(bytes);
        self.in_flight = length;
        Some((length, info.kind == TransferKind::Bulk && self.zero_packets))
    }

    /// The driver finished the bulk or interrupt transfer [`Slot::take_in`] gave.
    pub(crate) const fn in_done(&mut self) {
        self.in_flight = 0;
    }

    /// How many bytes to receive the next OUT packet into, once there is
    /// room for it: a bulk endpoint waits for its reader (the host's next
    /// packet is refused with NAK meanwhile); an isochronous one never
    /// waits, and a packet with no room is dropped.
    ///
    /// The size is the driver's packet, not the setting's: a host can send
    /// a packet too long for the setting, and the driver would fail on it
    /// again and again in a smaller buffer; and a larger buffer would have
    /// the driver join packets into it.
    pub(crate) fn room(&self) -> Option<usize> {
        let info = self.active.filter(|info| !info.is_in())?;
        let size = usize::from(self.driver_packet);
        (info.kind == TransferKind::Isochronous || self.ring.free() >= size).then_some(size)
    }

    /// Keep a received packet, an isochronous one cut to the setting's
    /// packet size: whether any of it was kept.
    pub(crate) fn received(&mut self, bytes: &[u8]) -> bool {
        let Some(info) = self.active else {
            return false;
        };
        match info.kind {
            TransferKind::Isochronous => {
                let (bytes, _) = bytes.split_at(bytes.len().min(usize::from(info.max_packet)));
                self.ring.push_packet(bytes) && !bytes.is_empty()
            }
            TransferKind::Bulk | TransferKind::Interrupt => self.ring.push(bytes) > 0,
        }
    }
}
