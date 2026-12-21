//! Isochronous endpoints: a packet each service interval, never retried,
//! as a USB audio device's streams move.
//!
//! # One TRB an interval
//!
//! Each isochronous endpoint has a ring of its own and up to
//! [`ISO_PAGES`] pages of buffers, each page cut into slots of the
//! most bytes an interval carries, rounded up to a power of two, from 64
//! bytes to a page: up to [`ISO_SLOTS`] of them. A high-speed endpoint of
//! two or three transactions a microframe ([`ISO_INTERVAL_BYTES`] at most)
//! has them in one TD, whose packet count the TRB gives (TLBPC, 4.11.2.3).
//!  A TRB takes a free slot
//! when it is queued, and a slot is free again once its OUT packet moved,
//! or the reader took its IN packet. Every Isoch TRB is one interval's packet, with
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
//! IN: up to [`ISO_IN_QUEUED`] requests stay queued; each packet read
//! waits in the endpoint, at most [`ISO_HELD`] of them, until
//! [`Host::iso_read`](crate::host::Host::iso_read) takes it, and a request
//! is queued in its place as soon as it completes. A reader that falls
//! behind loses the oldest packets, never the stream. OUT:
//! [`Host::iso_write`](crate::host::Host::iso_write) queues one packet, up
//! to [`ISO_OUT_QUEUED`] of them. An endpoint with fewer slots, as one of
//! large packets has, keeps three eighths of them queued and half held.
//!
//! # Riding out a busy processor
//!
//! The controller moves every packet itself; the processor only has to
//! keep the queues topped up. For intervals up to 1024 bytes, both queues
//! are 12 ms deep (6 ms, with 8 ms held, for larger ones), so a program can spend up to about 10 ms elsewhere, such as
//! reading an SD card, and lose
//! no interval either way: the IN requests already queued go on capturing,
//! and the packets wait in [`ISO_HELD`]. A program chooses how much of the
//! OUT queue it fills, trading delay for the time it may be away.
//!
//! The slots in use -- queued and held -- are fewer than an endpoint has,
//! so a TRB always finds one free. A headset's two endpoints away that
//! long give at most
//! `ISO_IN_QUEUED + ISO_OUT_QUEUED` transfer events, which fit the event
//! ring.

use super::{
    CODE_RING_OVERRUN, CODE_RING_UNDERRUN, CODE_SHORT_PACKET, CODE_STOPPED, CODE_STOPPED_SHORT,
    CODE_SUCCESS, Controller, EP_PACKET_SHIFT, EP_TYPE_SHIFT, LINK_INDEX, PAGE, Ring, TRB_BYTES,
    TRB_CONFIGURE_ENDPOINT, TRB_IOC, TRB_SHORT, TRB_TYPE_SHIFT, Trouble,
};
use crate::host::{Endpoint, Error, ISO_BYTES, ISO_INTERVAL_BYTES, Target};
use crate::iso::{Buffers, Held};
use crate::usb::Speed;
use crate::{Clock, Dma, Registers};

/// The most isochronous endpoints open at once: a headset's two.
pub const MAX_ISOS: usize = 4;
/// The most pages of an endpoint's buffers: 512 KiB, two fifths of the
/// pool.
pub(super) const ISO_PAGES: usize = 128;
/// The smallest slot.
const MIN_SLOT: usize = 64;
/// The most slots an endpoint has.
pub(super) const ISO_SLOTS: usize = 256;
/// IN requests kept queued at most: 12 ms at one a microframe.
pub(super) const ISO_IN_QUEUED: usize = 96;
/// IN packets kept for the reader at most: 16 ms at one a microframe.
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
/// An endpoint context's Max Burst Size: on a high-speed periodic
/// endpoint, its transactions a microframe past the first (6.2.3.4).
const EP_BURST_SHIFT: u32 = 8;
/// An Isoch TRB's Transfer Last Burst Packet Count: the TD's packets less
/// one, as a high-speed TD is a single burst (4.11.2.3).
const TRB_TLBPC_SHIFT: u32 = 16;

const _: () = assert!(
    ISO_IN_QUEUED + ISO_HELD < ISO_SLOTS && ISO_OUT_QUEUED < LINK_INDEX,
    "a TRB always finds a free slot, and the ring room for it"
);
const _: () = assert!(
    ISO_INTERVAL_BYTES.next_power_of_two() <= PAGE && ISO_SLOTS <= 1 << 8,
    "a slot never crosses a page, and is counted in a byte"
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
    /// Its buffers' pages; the first [`Iso::pages`] are taken.
    buffers: [usize; ISO_PAGES],
    pages: usize,
    /// Bytes in a slot.
    slot: usize,
    /// Which slots are in use.
    used: Buffers<{ ISO_SLOTS / 32 }>,
    /// The slot each ring index's TRB moves.
    slot_of: [u8; LINK_INDEX],
    /// The most bytes an interval carries: an IN request's length.
    length: usize,
    /// The bytes of one of its packets.
    packet: usize,
    /// The ring index of the oldest TRB the controller holds.
    oldest: usize,
    /// TRBs the controller holds.
    queued: usize,
    /// TRBs it may hold: IN requests kept queued, or OUT packets at most.
    queue: usize,
    /// IN: the packets read and not yet taken: their slot and length.
    held: Held<ISO_HELD>,
    missed: u32,
}

impl Iso {
    /// The pages it holds, for a slot's release.
    pub(super) fn pages(&self) -> impl Iterator<Item = usize> {
        core::iter::once(self.ring.page).chain(self.buffers.into_iter().take(self.pages))
    }

    /// Where slot `slot` is.
    fn buffer(&self, slot: usize) -> usize {
        let per_page = PAGE / self.slot;
        let page = self.buffers.get(slot / per_page).copied();
        page.unwrap_or_default() + slot % per_page * self.slot
    }

    /// The slot ring index `index`'s TRB moves.
    fn slot_at(&self, index: usize) -> usize {
        self.slot_of.get(index).copied().map_or(0, usize::from)
    }

    fn miss(&mut self) {
        self.missed = self.missed.saturating_add(1);
    }

    /// Keep the IN packet read into slot `slot` for the reader,
    /// dropping the oldest if every place is taken.
    fn hold(&mut self, slot: usize, len: usize) {
        if let Some(dropped) = self.held.push(slot, len) {
            self.used.give(dropped);
            self.miss();
        }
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

/// An endpoint's packet and the most bytes an interval carries, or
/// [`Error::TooLong`] for one this driver does not move: a packet of
/// nothing or past [`ISO_BYTES`], several transactions a microframe other
/// than on a high-speed endpoint, or the reserved fourth.
fn sizes(target: &Target, endpoint: &Endpoint) -> Result<(usize, usize), Error> {
    let packet = usize::from(endpoint.packet());
    let transactions = endpoint.transactions();
    if packet == 0
        || packet > ISO_BYTES
        || transactions > 3
        || (transactions > 1 && target.speed != Speed::High)
        || endpoint.number == 0
        || endpoint.number > 15
    {
        return Err(Error::TooLong);
    }
    Ok((packet, endpoint.bytes() as usize))
}

impl<R: Registers, D: Dma, C: Clock> Controller<R, D, C> {
    pub(super) fn open_iso_endpoint(
        &mut self,
        target: &Target,
        endpoint: &Endpoint,
        inward: bool,
    ) -> Result<usize, Error> {
        let (packet, length) = sizes(target, endpoint)?;
        let index = self
            .isos
            .iter()
            .position(Option::is_none)
            .ok_or(Error::NoPipe)?;
        let mut slot = self.slot(target.slot)?;
        let dci = endpoint.number * 2 + u8::from(inward);
        let ring = self.take_ring()?;
        let slot_bytes = length.next_power_of_two().max(MIN_SLOT);
        let pages = (ISO_SLOTS * slot_bytes).div_ceil(PAGE).min(ISO_PAGES);
        let slots = pages * PAGE / slot_bytes;
        let mut buffers = [0; ISO_PAGES];
        let mut taken = Ok(());
        for buffer in buffers.iter_mut().take(pages) {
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
                endpoint.packet(),
                interval(target.speed, endpoint.interval),
                &ring,
                // The average TD, and above it the most an interval carries:
                // a TD.
                endpoint.bytes() | (endpoint.bytes() << 16),
            )
            .and_then(|()| {
                // An isochronous endpoint's error count is 0: it never
                // retries (Table 6-9's note on CErr).
                self.memory.write32(
                    self.context(super::INPUT_CONTEXT, usize::from(dci) + 1, 1),
                    (kind << EP_TYPE_SHIFT)
                        | (u32::from(endpoint.transactions() - 1) << EP_BURST_SHIFT)
                        | (u32::from(endpoint.packet()) << EP_PACKET_SHIFT),
                );
                self.memory.barrier();
                let input = self.input_address()?;
                self.slot_command(TRB_CONFIGURE_ENDPOINT, target.slot, input)
            });
        if let Err(error) = configured {
            self.give_page(ring.page);
            for page in buffers.into_iter().take(pages) {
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
            pages,
            slot: slot_bytes,
            used: Buffers::first(slots),
            slot_of: [0; LINK_INDEX],
            length,
            packet,
            oldest: 0,
            queued: 0,
            queue: (slots * 3 / 8).min(if inward {
                ISO_IN_QUEUED
            } else {
                ISO_OUT_QUEUED
            }),
            held: Held::with_limit((slots / 2).min(ISO_HELD)),
            missed: 0,
        };
        if inward {
            for _ in 0..iso.queue {
                let _ = self.queue_iso(&mut iso, None);
            }
            self.ring_doorbell(target.slot, dci);
        }
        if let Some(entry) = self.isos.get_mut(index) {
            *entry = Some(iso);
        }
        Ok(index)
    }

    /// Put one Isoch TRB on the ring: an IN request for a whole packet, or
    /// `packet` OUT. Whether it went on.
    fn queue_iso(&mut self, iso: &mut Iso, packet: Option<&[u8]>) -> bool {
        let Some(slot) = iso.used.take() else {
            return false;
        };
        let buffer = iso.buffer(slot);
        let Ok(address) = self.address(buffer) else {
            iso.used.give(slot);
            return false;
        };
        if let Some(entry) = iso.slot_of.get_mut(iso.ring.enqueue) {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "slots are counted in a byte"
            )]
            let slot = slot as u8;
            *entry = slot;
        }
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
        let packets = length.div_ceil(iso.packet).max(1) as u32;
        let _ = self.enqueue(
            &mut iso.ring,
            address,
            length as u32,
            (TRB_ISOCH << TRB_TYPE_SHIFT)
                | TRB_IOC
                | TRB_SIA
                | extra
                | ((packets - 1) << TRB_TLBPC_SHIFT),
        );
        iso.queued += 1;
        true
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
                let good = matches!(code, CODE_SUCCESS | CODE_SHORT_PACKET);
                match self.queued_at(&iso, pointer) {
                    // A missed service that names no TD: the controller fell
                    // behind and passed over some, which the next event
                    // after them shows (xHCI 4.10.3.2). Anything else naming
                    // none of ours is trouble, and retires nothing.
                    None => {
                        if code != CODE_MISSED_SERVICE {
                            self.note_trouble(Trouble {
                                slot: iso.target.slot,
                                endpoint: iso.dci,
                                code,
                                known: false,
                            });
                        }
                    }
                    Some(position) => {
                        // A missed service is a lost interval, counted as
                        // it retires, not trouble to tell anyone about.
                        if !good && code != CODE_MISSED_SERVICE {
                            self.note_trouble(Trouble {
                                slot: iso.target.slot,
                                endpoint: iso.dci,
                                code,
                                known: true,
                            });
                        }
                        // The TDs before it were passed over: each a lost
                        // interval.
                        for _ in 0..position {
                            self.retire_iso(&mut iso, false, 0);
                        }
                        self.retire_iso(&mut iso, good, left);
                        if iso.inward {
                            self.ring_doorbell(iso.target.slot, iso.dci);
                        }
                    }
                }
            }
        }
        if let Some(entry) = self.isos.get_mut(index) {
            *entry = Some(iso);
        }
    }

    /// How far into the TDs the controller holds the one at `pointer` is,
    /// if it is one of them.
    fn queued_at(&self, iso: &Iso, pointer: u64) -> Option<usize> {
        let base = self.address(iso.ring.page).ok()?;
        let offset = usize::try_from(pointer.checked_sub(base)?).ok()?;
        let index = Some(offset / TRB_BYTES)
            .filter(|&index| offset % TRB_BYTES == 0 && index < LINK_INDEX)?;
        let position = (index + LINK_INDEX - iso.oldest) % LINK_INDEX;
        (position < iso.queued).then_some(position)
    }

    /// The oldest TD the controller holds is done: `good`, with `left`
    /// bytes of it unmoved, or lost. Its slot goes to the reader or back to
    /// the pool, and an IN endpoint queues a request in its place.
    fn retire_iso(&mut self, iso: &mut Iso, good: bool, left: u32) {
        let slot = iso.slot_at(iso.oldest);
        iso.oldest = (iso.oldest + 1) % LINK_INDEX;
        iso.queued -= 1;
        if !good {
            // A missed service, a packet lost on the bus, or one passed
            // over.
            iso.miss();
        }
        if iso.inward && good {
            iso.hold(slot, iso.length.saturating_sub(left as usize));
        } else {
            iso.used.give(slot);
        }
        if iso.inward {
            let _ = self.queue_iso(iso, None);
        }
    }

    pub(super) fn write_iso(&mut self, index: usize, packet: &[u8]) -> bool {
        let Some(Some(mut iso)) = self.isos.get(index).copied() else {
            return false;
        };
        if iso.inward || iso.queued >= iso.queue || packet.len() > iso.length {
            return false;
        }
        if !self.queue_iso(&mut iso, Some(packet)) {
            return false;
        }
        self.ring_doorbell(iso.target.slot, iso.dci);
        if let Some(entry) = self.isos.get_mut(index) {
            *entry = Some(iso);
        }
        true
    }

    pub(super) fn iso_room_of(&self, index: usize) -> usize {
        match self.isos.get(index).copied().flatten() {
            Some(iso) if !iso.inward => iso.queue - iso.queued,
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
        if !iso.inward {
            return None;
        }
        let (slot, len) = iso.held.pop()?;
        let len = len.min(bytes.len());
        let buffer = iso.buffer(slot);
        for (offset, byte) in bytes.iter_mut().take(len).enumerate() {
            *byte = self.memory.read8(buffer + offset);
        }
        iso.used.give(slot);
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
