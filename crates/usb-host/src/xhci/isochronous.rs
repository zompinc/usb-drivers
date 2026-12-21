//! Isochronous endpoints: a packet each service interval, never retried,
//! as a USB audio device's streams move.
//!
//! # One TRB an interval
//!
//! Each isochronous endpoint has a ring of its own and [`ISO_PAGES`] pages
//! of buffers, [`ISO_SLOTS`] packets of [`ISO_BYTES`]: one for every ring
//! index, so the TRB at ring index `i` moves buffer `i`. Every Isoch TRB is one interval's packet, with
//! Start Isoch ASAP set, so neither side names a frame: the controller
//! runs a TD the next interval it can, and each following one the interval
//! after (xHCI 1.2, 4.11.2.5). Each has IOC, so its transfer event comes
//! as it finishes, in order, and [`Iso::oldest`] says which one it is.
//!
//! # Running dry
//!
//! A ring with nothing queued when its interval comes gives a Ring
//! Underrun (OUT) or Ring Overrun (IN) event, and the endpoint waits for
//! its doorbell; the next TRB queued rings it and starts as soon as it can.
//! Neither event says how many intervals went by, so each counts as one
//! missed. A TD the controller could not run in its interval comes back
//! with Missed Service Error and counts as one too.
//!
//! # The program's side
//!
//! IN: [`ISO_IN_QUEUED`] requests stay queued; each packet read waits in
//! the endpoint, at most [`ISO_HELD`] of them, until
//! [`Host::iso_read`](crate::host::Host::iso_read) takes it, and a request
//! is queued in its place as soon as it completes. A reader that falls
//! behind loses the oldest packets, never the stream. OUT:
//! [`Host::iso_write`](crate::host::Host::iso_write) queues one packet, up
//! to [`ISO_OUT_QUEUED`] of them.
//!
//! # Riding out a busy processor
//!
//! The controller moves every packet itself; the processor only has to
//! keep the queues topped up. Both queues are 12 ms deep, so a program can
//! spend up to about 10 ms elsewhere, such as reading an SD card, and lose
//! no interval either way: the IN requests already queued go on capturing,
//! and the packets wait in [`ISO_HELD`]. A program chooses how much of the
//! OUT queue it fills, trading delay for the time it may be away.
//!
//! The buffers in use -- queued and held -- are at most
//! `ISO_IN_QUEUED + ISO_HELD` or `ISO_OUT_QUEUED` consecutive ring indices,
//! fewer than the ring's [`LINK_INDEX`], and each ring index has a buffer
//! of its own, so no two of them share a buffer even where the ring wraps.
//! A headset's two endpoints away that long give at most
//! `ISO_IN_QUEUED + ISO_OUT_QUEUED` transfer events, which fit the event
//! ring.

use super::{
    CODE_RING_OVERRUN, CODE_RING_UNDERRUN, CODE_SHORT_PACKET, CODE_STOPPED, CODE_STOPPED_SHORT,
    CODE_SUCCESS, Controller, EP_PACKET_SHIFT, EP_TYPE_SHIFT, LINK_INDEX, PAGE, Ring, TRB_BYTES,
    TRB_CONFIGURE_ENDPOINT, TRB_IOC, TRB_SHORT, TRB_TYPE_SHIFT, Trouble,
};
use crate::host::{Endpoint, Error, ISO_BYTES, Target};
use crate::usb::Speed;
use crate::{Clock, Dma, Registers};

/// The most isochronous endpoints open at once: a headset's two.
pub const MAX_ISOS: usize = 4;
/// Pages of an endpoint's buffers.
pub(super) const ISO_PAGES: usize = 4;
/// Packets in a buffer page.
const PAGE_SLOTS: usize = PAGE / ISO_BYTES;
/// Packets in an endpoint's buffers.
pub(super) const ISO_SLOTS: usize = ISO_PAGES * PAGE_SLOTS;
/// IN requests kept queued: 12 ms at one a microframe.
pub(super) const ISO_IN_QUEUED: usize = 96;
/// IN packets kept for the reader: 16 ms at one a microframe.
pub(super) const ISO_HELD: usize = 128;
/// OUT packets queued at most: 12 ms at one a microframe.
pub(super) const ISO_OUT_QUEUED: usize = 96;

/// Isoch TRB (Table 6-35).
const TRB_ISOCH: u32 = 5;
/// Start Isoch ASAP: the TD's Frame ID is not used.
const TRB_SIA: u32 = 1 << 31;
/// Endpoint types (Table 6-9).
const EP_ISOCH_OUT: u32 = 1;
const EP_ISOCH_IN: u32 = 5;
/// The completion code of a TD the controller could not run in time.
const CODE_MISSED_SERVICE: u8 = 23;

const _: () = assert!(
    ISO_SLOTS >= LINK_INDEX && ISO_IN_QUEUED + ISO_HELD < LINK_INDEX && ISO_OUT_QUEUED < LINK_INDEX,
    "no two packets in use share a buffer"
);
const _: () = assert!(
    ISO_IN_QUEUED + ISO_OUT_QUEUED < LINK_INDEX,
    "a headset's transfer events fit the event ring"
);

/// An open isochronous endpoint.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Iso {
    pub(super) target: Target,
    inward: bool,
    pub(super) dci: u8,
    ring: Ring,
    /// Its buffers' pages.
    buffers: [usize; ISO_PAGES],
    /// The endpoint's largest packet.
    length: usize,
    /// The ring index of the oldest TRB the controller holds.
    oldest: usize,
    /// TRBs the controller holds.
    queued: usize,
    /// IN: the packets read and not yet taken, oldest first: their ring
    /// index and length.
    held: [(u16, u16); ISO_HELD],
    held_head: usize,
    held_len: usize,
    missed: u32,
}

impl Iso {
    /// The pages it holds, for a slot's release.
    pub(super) fn pages(&self) -> impl Iterator<Item = usize> {
        core::iter::once(self.ring.page).chain(self.buffers)
    }

    fn buffer(&self, index: usize) -> usize {
        let page = self.buffers.get(index / PAGE_SLOTS % ISO_PAGES).copied();
        page.unwrap_or_default() + index % PAGE_SLOTS * ISO_BYTES
    }

    fn miss(&mut self) {
        self.missed = self.missed.saturating_add(1);
    }

    /// Keep the IN packet read into ring index `at` for the reader. When
    /// every place is taken the oldest goes: late audio is worse than none.
    fn hold(&mut self, at: usize, len: usize) {
        if self.held_len == ISO_HELD {
            self.held_head = (self.held_head + 1) % ISO_HELD;
            self.held_len -= 1;
            self.miss();
        }
        let place = (self.held_head + self.held_len) % ISO_HELD;
        if let Some(entry) = self.held.get_mut(place) {
            // Both fit: a ring index is under 256, a packet ISO_BYTES.
            *entry = (at as u16, len as u16);
        }
        self.held_len += 1;
    }
}

/// An endpoint context's interval for an isochronous endpoint (Table
/// 6-12): the exponent of a count of 125-microsecond frames,
/// `2^(bInterval - 1)` intervals of a (micro)frame each.
fn interval(speed: Speed, interval: u8) -> u32 {
    let exponent = u32::from(interval.clamp(1, 16)) - 1;
    match speed {
        Speed::Low | Speed::Full => (exponent + 3).min(15),
        Speed::High | Speed::Super => exponent,
    }
}

impl<R: Registers, D: Dma, C: Clock> Controller<R, D, C> {
    pub(super) fn open_iso_endpoint(
        &mut self,
        target: &Target,
        endpoint: &Endpoint,
        inward: bool,
    ) -> Result<usize, Error> {
        let length = usize::from(endpoint.max_packet);
        if length == 0 || length > ISO_BYTES || endpoint.number == 0 || endpoint.number > 15 {
            return Err(Error::TooLong);
        }
        let index = self
            .isos
            .iter()
            .position(Option::is_none)
            .ok_or(Error::NoPipe)?;
        let mut slot = self.slot(target.slot)?;
        let dci = endpoint.number * 2 + u8::from(inward);
        let ring = self.take_ring()?;
        let mut buffers = [0; ISO_PAGES];
        let mut taken = Ok(());
        for buffer in &mut buffers {
            match self.take_page() {
                Ok(page) => *buffer = page,
                Err(error) => {
                    taken = Err(error);
                    break;
                }
            }
        }
        if let Err(error) = taken {
            self.give_page(ring.page);
            for page in buffers.into_iter().take_while(|&page| page != 0) {
                self.give_page(page);
            }
            return Err(error);
        }
        let entries = slot.entries.max(dci);
        self.begin_input(super::ADD_SLOT | (1 << dci), 0, Some((&slot, entries)));
        let kind = if inward { EP_ISOCH_IN } else { EP_ISOCH_OUT };
        let configured = self
            .input_endpoint(
                dci,
                kind,
                endpoint.max_packet,
                interval(target.speed, endpoint.interval),
                &ring,
                // The average TD, and above it the most an interval carries:
                // a packet.
                u32::from(endpoint.max_packet) | (u32::from(endpoint.max_packet) << 16),
            )
            .and_then(|()| {
                // An isochronous endpoint's error count is 0: it never
                // retries (Table 6-9's note on CErr).
                self.memory.write32(
                    self.context(super::INPUT_CONTEXT, usize::from(dci) + 1, 1),
                    (kind << EP_TYPE_SHIFT) | (u32::from(endpoint.max_packet) << EP_PACKET_SHIFT),
                );
                self.memory.barrier();
                let input = self.input_address()?;
                self.slot_command(TRB_CONFIGURE_ENDPOINT, target.slot, input)
            });
        if let Err(error) = configured {
            self.give_page(ring.page);
            for page in buffers {
                self.give_page(page);
            }
            return Err(error);
        }
        slot.entries = entries;
        if let Some(entry) = self.slots.get_mut(usize::from(target.slot)) {
            *entry = Some(slot);
        }
        let mut iso = Iso {
            target: *target,
            inward,
            dci,
            ring,
            buffers,
            length,
            oldest: 0,
            queued: 0,
            held: [(0, 0); ISO_HELD],
            held_head: 0,
            held_len: 0,
            missed: 0,
        };
        if inward {
            for _ in 0..ISO_IN_QUEUED {
                self.queue_iso(&mut iso, None);
            }
            self.ring_doorbell(target.slot, dci);
        }
        if let Some(entry) = self.isos.get_mut(index) {
            *entry = Some(iso);
        }
        Ok(index)
    }

    /// Put one Isoch TRB on the ring: an IN request for a whole packet, or
    /// `packet` OUT.
    fn queue_iso(&mut self, iso: &mut Iso, packet: Option<&[u8]>) {
        let buffer = iso.buffer(iso.ring.enqueue);
        let Ok(address) = self.address(buffer) else {
            return;
        };
        let (length, extra) = match packet {
            Some(bytes) => {
                for (at, &byte) in bytes.iter().enumerate() {
                    self.memory.write8(buffer + at, byte);
                }
                (bytes.len(), 0)
            }
            // Interrupt on a short packet too: it ends the TD the same way.
            None => (iso.length, TRB_SHORT),
        };
        let _ = self.enqueue(
            &mut iso.ring,
            address,
            length as u32,
            (TRB_ISOCH << TRB_TYPE_SHIFT) | TRB_IOC | TRB_SIA | extra,
        );
        iso.queued += 1;
    }

    /// The isochronous endpoint on `slot`'s `dci`, if one is open.
    pub(super) fn iso_of(&self, slot: u8, dci: u8) -> Option<usize> {
        self.isos
            .iter()
            .position(|iso| iso.is_some_and(|iso| iso.target.slot == slot && iso.dci == dci))
    }

    /// A transfer event on isochronous endpoint `index`.
    pub(super) fn take_iso_transfer(&mut self, index: usize, pointer: u64, code: u8, left: u32) {
        let Some(Some(mut iso)) = self.isos.get(index).copied() else {
            return;
        };
        match code {
            // Nothing was queued when the interval came; no TRB ended.
            CODE_RING_UNDERRUN | CODE_RING_OVERRUN => iso.miss(),
            // What a Stop Endpoint command, or a close, leaves behind.
            CODE_STOPPED..=CODE_STOPPED_SHORT => {}
            _ if iso.queued == 0 => {}
            _ => {
                let at = iso.oldest;
                let expected = self
                    .address(iso.ring.page + at * TRB_BYTES)
                    .is_ok_and(|address| address == pointer);
                let good = matches!(code, CODE_SUCCESS | CODE_SHORT_PACKET);
                // A missed service is a lost interval, counted below, not
                // trouble to tell anyone about.
                if (!good && code != CODE_MISSED_SERVICE) || !expected {
                    self.note_trouble(Trouble {
                        slot: iso.target.slot,
                        endpoint: iso.dci,
                        code,
                        known: expected,
                    });
                }
                iso.oldest = (at + 1) % LINK_INDEX;
                iso.queued -= 1;
                if !good {
                    // A missed service, or a packet lost on the bus.
                    iso.miss();
                }
                if iso.inward {
                    if good {
                        iso.hold(at, iso.length.saturating_sub(left as usize));
                    }
                    self.queue_iso(&mut iso, None);
                    self.ring_doorbell(iso.target.slot, iso.dci);
                }
            }
        }
        if let Some(entry) = self.isos.get_mut(index) {
            *entry = Some(iso);
        }
    }

    pub(super) fn write_iso(&mut self, index: usize, packet: &[u8]) -> bool {
        let Some(Some(mut iso)) = self.isos.get(index).copied() else {
            return false;
        };
        if iso.inward || iso.queued >= ISO_OUT_QUEUED || packet.len() > iso.length {
            return false;
        }
        self.queue_iso(&mut iso, Some(packet));
        self.ring_doorbell(iso.target.slot, iso.dci);
        if let Some(entry) = self.isos.get_mut(index) {
            *entry = Some(iso);
        }
        true
    }

    pub(super) fn iso_room_of(&self, index: usize) -> usize {
        match self.isos.get(index).copied().flatten() {
            Some(iso) if !iso.inward => ISO_OUT_QUEUED - iso.queued,
            _ => 0,
        }
    }

    pub(super) fn iso_queued_of(&self, index: usize) -> usize {
        match self.isos.get(index).copied().flatten() {
            Some(iso) if !iso.inward => iso.queued,
            _ => 0,
        }
    }

    pub(super) fn read_iso(&mut self, index: usize, bytes: &mut [u8]) -> Option<usize> {
        let mut iso = self.isos.get(index).copied().flatten()?;
        if !iso.inward || iso.held_len == 0 {
            return None;
        }
        let (at, len) = iso.held.get(iso.held_head).copied()?;
        let len = usize::from(len).min(bytes.len());
        let buffer = iso.buffer(usize::from(at));
        for (offset, byte) in bytes.iter_mut().take(len).enumerate() {
            *byte = self.memory.read8(buffer + offset);
        }
        iso.held_head = (iso.held_head + 1) % ISO_HELD;
        iso.held_len -= 1;
        if let Some(entry) = self.isos.get_mut(index) {
            *entry = Some(iso);
        }
        Some(len)
    }

    pub(super) fn iso_missed_of(&self, index: usize) -> u32 {
        self.isos
            .get(index)
            .copied()
            .flatten()
            .map_or(0, |iso| iso.missed)
    }

    /// Drop the endpoint from the slot's configuration; its pages are free
    /// again only if the controller took the command, as a pipe's.
    pub(super) fn close_iso_endpoint(&mut self, index: usize) {
        let Some(Some(iso)) = self.isos.get(index).copied() else {
            return;
        };
        let Ok(slot) = self.slot(iso.target.slot) else {
            return;
        };
        self.begin_input(super::ADD_SLOT, 1 << iso.dci, Some((&slot, slot.entries)));
        self.memory.barrier();
        let dropped = self
            .input_address()
            .and_then(|input| self.slot_command(TRB_CONFIGURE_ENDPOINT, iso.target.slot, input));
        if dropped.is_ok() {
            for page in iso.pages() {
                self.give_page(page);
            }
            if let Some(entry) = self.isos.get_mut(index) {
                *entry = None;
            }
        }
    }
}
