//! Isochronous endpoints of high-speed devices: a packet each service
//! interval, never retried, as a USB audio device's streams move, one a
//! microframe.
//!
//! # An iTD a frame
//!
//! EHCI keeps no queue for isochronous transfers. An iTD holds one
//! endpoint's packets for one frame, up to one a microframe, and is linked
//! into that frame's entry of the periodic frame list, ahead of the anchor
//! queue head. Each endpoint has a ring of [`ITD_RING`] iTDs, and the
//! driver names the microframe of every packet: one interval after the
//! last one queued, or, when the queue ran dry or fell behind (which
//! counts as one interval missed), the first the controller can still
//! take. That is past its isochronous scheduling threshold, the
//! microframes ahead of the one it is in that it may already have read
//! (`HCCPARAMS`), and a frame more for the time the driver takes to write.
//!
//! A packet is done when the controller clears its Active bit; one still
//! active two frames after its own went by was missed. An iTD leaves its
//! frame list entry once its frame is over and its packets are done, and
//! only then is it written for another frame, so nothing is unlinked from
//! a frame the controller may be in.
//!
//! # The program's side
//!
//! IN: [`ISO_FRAMES`] frames of requests stay queued; each packet read
//! waits in the endpoint's buffers, at most [`ISO_HELD`] of them, until
//! [`Host::iso_read`](crate::host::Host::iso_read) takes it, and a request
//! is queued in its place. A reader that falls behind loses the oldest
//! packets, never the stream. OUT:
//! [`Host::iso_write`](crate::host::Host::iso_write) queues one packet, up
//! to [`ISO_FRAMES`] frames of them: 16 ms, so a program can be away about
//! that long, less what it keeps in hand, and lose nothing.
//!
//! The controller comes back to a frame list entry every 1.024 s: an
//! endpoint must be looked at (by [`Host::service`](crate::host::Host::service)
//! or any of its own calls) more often than that, or packets that missed
//! their frame move a second late.
//!
//! Each endpoint has [`ISO_PAGES`] pages of buffers of [`ISO_BYTES`], one
//! for every packet queued or held, and every iTD names all of them as its
//! buffer pages, so any of its transactions can move any buffer.

use super::{
    Controller, Error, FIRST_ISO_BUFFER, FIRST_ITD, FRAME_LIST, FRAMES, ITD_SLOT, PAGE, TERMINATE,
};
use crate::host::{Endpoint, Target};
use crate::iso::{Buffers, Held, Schedule};
use crate::usb::Speed;
use crate::{Clock, Dma, MILLISECOND, Registers};

/// The most isochronous endpoints open at once: a headset's two, and two
/// to spare.
pub const MAX_ISOS: usize = 4;
/// The largest packet an isochronous endpoint moves: a high-speed USB
/// audio device's, a microframe's worth.
pub const ISO_BYTES: usize = 64;
/// Frames of packets an endpoint keeps queued: 16 ms.
pub const ISO_FRAMES: usize = 16;
/// IN packets kept for the reader: 16 ms at one a microframe.
pub const ISO_HELD: usize = 128;
/// Microframes in a frame.
const MICROFRAMES: usize = 8;
/// Packets queued at most: [`ISO_FRAMES`] frames at one a microframe.
const ISO_QUEUED: usize = ISO_FRAMES * MICROFRAMES;
/// Pages of an endpoint's buffers: one for each packet queued and held.
pub(super) const ISO_PAGES: usize = 4;
/// Buffers in a page.
const PAGE_SLOTS: usize = PAGE / ISO_BYTES;
/// An endpoint's iTDs: those of the frames queued, of the frames being
/// left, and of the threshold's.
pub(super) const ITD_RING: usize = 24;
/// The bits of `FRINDEX`, which counts microframes.
const FRINDEX_BITS: u32 = 14;
const FRINDEX_MASK: u32 = (1 << FRINDEX_BITS) - 1;
/// Frame numbers, as `FRINDEX` counts them: 2048, twice the frame list.
const FRAME_MASK: u32 = FRINDEX_MASK >> 3;
/// The largest `bInterval` taken: a packet every 256 microframes, so the
/// frames an endpoint queues stay well inside the frame list.
const MAX_INTERVAL: u8 = 9;

const _: () = assert!(
    ISO_PAGES * PAGE_SLOTS == ISO_QUEUED + ISO_HELD,
    "a buffer for every packet queued and held"
);
const _: () = assert!(ISO_PAGES <= 7, "an iTD names every buffer page");
const _: () = assert!(
    ISO_FRAMES << (MAX_INTERVAL - 4) <= FRAMES / 2,
    "the frames queued stay inside the frame list"
);

// An iTD's words, by byte offset (EHCI 3.3).
const ITD_NEXT: usize = 0;
const ITD_TRANSACTIONS: usize = 4;
const ITD_PAGES: usize = 36;
/// The words of an iTD, with the upper halves of its page pointers that a
/// controller with 64-bit addressing reads: all zero here.
const ITD_WORDS: usize = 23;

/// A transaction word's bits.
const TX_ACTIVE: u32 = 1 << 31;
const TX_ERRORS: u32 = 0b111 << 28;
const TX_LENGTH_SHIFT: u32 = 16;
const TX_LENGTH_MASK: u32 = 0xFFF;
const TX_PAGE_SHIFT: u32 = 12;
/// Buffer page 1's direction bit.
const PAGE_DIRECTION_IN: u32 = 1 << 11;
/// Buffer page 2's transactions a microframe: one.
const PAGE_MULT_ONE: u32 = 1;
const PAGE_BITS: u32 = !0xFFF;

const _: () = assert!(ITD_WORDS * 4 <= ITD_SLOT, "an iTD fits its slot");

const fn itd(iso: usize, index: usize) -> usize {
    FIRST_ITD + (iso * ITD_RING + index) * ITD_SLOT
}

const fn buffer_page(iso: usize, page: usize) -> usize {
    FIRST_ISO_BUFFER + (iso * ISO_PAGES + page) * PAGE
}

const fn buffer(iso: usize, slot: usize) -> usize {
    buffer_page(iso, slot / PAGE_SLOTS) + slot % PAGE_SLOTS * ISO_BYTES
}

/// A packet queued: its buffer, its microframe, and the ring index of the
/// iTD it is in.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Queued {
    slot: u16,
    microframe: u16,
    itd: u8,
}

/// One isochronous endpoint's bookkeeping.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Iso {
    inward: bool,
    max_packet: usize,
    /// The microframe each packet is due in.
    schedule: Schedule,
    /// Packets that may be queued at once: [`ISO_FRAMES`] frames of them.
    capacity: usize,
    /// The packets queued, oldest first.
    packets: [Queued; ISO_QUEUED],
    oldest: usize,
    queued: usize,
    /// The frame each iTD in use is linked in, oldest first.
    frames: [u16; ITD_RING],
    first_itd: usize,
    itds: usize,
    pool: Buffers<{ ISO_PAGES * PAGE_SLOTS / 32 }>,
    /// IN packets read and not taken: buffer and length.
    held: Held<ISO_HELD>,
    missed: u32,
}

impl Iso {
    fn miss(&mut self) {
        self.missed = self.missed.saturating_add(1);
    }

    fn newest_itd(&self) -> Option<(usize, u16)> {
        let index = (self.first_itd + self.itds.checked_sub(1)?) % ITD_RING;
        Some((index, *self.frames.get(index)?))
    }
}

/// The furthest ahead of the controller a packet is ever queued, in
/// frames: the queue's reach at the longest interval, and the lead.
const FURTHEST: u32 = (((ISO_FRAMES + 1) << (MAX_INTERVAL - 4)) + 4) as u32;

/// Whether `frame` went by at least `frames` frames ago. A frame is ahead
/// only as far as a packet is ever queued, so one left from before an
/// absence of up to 2.048 s, less that, counts as gone by.
const fn gone_by(now: u32, frame: u32, frames: u32) -> bool {
    let ahead = frame.wrapping_sub(now) & FRAME_MASK;
    let behind = now.wrapping_sub(frame) & FRAME_MASK;
    behind >= frames && !(ahead > 0 && ahead <= FURTHEST)
}

impl<R: Registers, D: Dma, C: Clock> Controller<R, D, C> {
    /// Open isochronous endpoint `endpoint` of `target`, IN if `inward`:
    /// its index. An IN endpoint's requests are queued at once. A
    /// `bInterval` over 9 (32 ms) is taken as 9.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] for a device that is not high-speed (a
    /// full-speed one behind a hub's transaction translator would need
    /// split isochronous transfers), [`Error::NoPipe`] when all
    /// [`MAX_ISOS`] are open, [`Error::TooLong`] for a packet past
    /// [`ISO_BYTES`].
    pub fn open_iso(
        &mut self,
        target: &Target,
        endpoint: &Endpoint,
        inward: bool,
    ) -> Result<usize, Error> {
        let max_packet = usize::from(endpoint.max_packet);
        if max_packet == 0 || max_packet > ISO_BYTES {
            return Err(Error::TooLong);
        }
        if target.speed != Speed::High {
            return Err(Error::Unsupported);
        }
        let iso = self
            .isos
            .iter()
            .position(Option::is_none)
            .ok_or(Error::NoPipe)?;
        // bInterval n: a packet every 2^(n-1) microframes.
        let step = 1_usize << (endpoint.interval.clamp(1, MAX_INTERVAL) - 1);
        let mut state = Iso {
            inward,
            max_packet,
            schedule: Schedule::new(step as u32, FRINDEX_BITS),
            capacity: ISO_FRAMES * (MICROFRAMES / step).max(1),
            packets: [Queued::default(); ISO_QUEUED],
            oldest: 0,
            queued: 0,
            frames: [0; ITD_RING],
            first_itd: 0,
            itds: 0,
            pool: Buffers::new(),
            held: Held::new(),
            missed: 0,
        };
        for index in 0..ITD_RING {
            self.write_itd(iso, index, target, endpoint.number, &state)?;
        }
        self.top_up(iso, &mut state);
        if let Some(slot) = self.isos.get_mut(iso) {
            *slot = Some(state);
        }
        Ok(iso)
    }

    /// Write iTD `index` of `iso` with no transactions, and the endpoint
    /// and buffer pages every transaction of it uses.
    fn write_itd(
        &mut self,
        iso: usize,
        index: usize,
        target: &Target,
        number: u8,
        state: &Iso,
    ) -> Result<(), Error> {
        let at = itd(iso, index);
        for word in 0..ITD_WORDS {
            self.memory.write32(at + 4 * word, 0);
        }
        self.memory.write32(at + ITD_NEXT, TERMINATE);
        let mut extra = [
            u32::from(target.address & 0x7F) | (u32::from(number & 0xF) << 8),
            state.max_packet as u32 | if state.inward { PAGE_DIRECTION_IN } else { 0 },
            PAGE_MULT_ONE,
        ]
        .into_iter();
        for page in 0..ISO_PAGES {
            let address = self.address(buffer_page(iso, page))?;
            self.memory.write32(
                at + ITD_PAGES + 4 * page,
                address | extra.next().unwrap_or(0),
            );
        }
        Ok(())
    }

    /// The microframe the controller is in.
    fn microframe(&self) -> u32 {
        self.read(super::FRINDEX) & FRINDEX_MASK
    }

    /// Queue IN requests on `iso` until its capacity is, or no buffer or
    /// iTD is free.
    fn top_up(&mut self, iso: usize, state: &mut Iso) {
        while state.inward && state.queued < state.capacity {
            let Some(slot) = state.pool.take() else {
                break;
            };
            if self
                .queue_packet(iso, state, slot, state.max_packet)
                .is_err()
            {
                state.pool.give(slot);
                break;
            }
        }
    }

    /// Queue a packet on `iso` moving `length` bytes of buffer `slot`, in
    /// the next microframe due: into the newest iTD if that is its frame's,
    /// or a new one linked into the frame list.
    fn queue_packet(
        &mut self,
        iso: usize,
        state: &mut Iso,
        slot: usize,
        length: usize,
    ) -> Result<(), Error> {
        if state.itds >= ITD_RING {
            return Err(Error::NoPipe);
        }
        let soonest = self.microframe() + self.iso_lead;
        let (microframe, missed) = state.schedule.place(soonest, state.queued);
        if missed {
            state.miss();
        }
        let frame = microframe >> 3;
        let index = match state.newest_itd() {
            Some((index, newest)) if u32::from(newest) == frame => index,
            _ => self.link_itd(iso, state, frame)?,
        };
        let page = (slot / PAGE_SLOTS) as u32;
        let offset = (slot % PAGE_SLOTS * ISO_BYTES) as u32;
        let transaction = TX_ACTIVE
            | ((length as u32 & TX_LENGTH_MASK) << TX_LENGTH_SHIFT)
            | (page << TX_PAGE_SHIFT)
            | offset;
        // The packet's bytes, and the iTD's link, before it is active.
        self.memory.barrier();
        self.memory.write32(
            itd(iso, index) + ITD_TRANSACTIONS + 4 * (microframe as usize & 7),
            transaction,
        );
        self.memory.barrier();
        let at = (state.oldest + state.queued) % ISO_QUEUED;
        if let Some(place) = state.packets.get_mut(at) {
            *place = Queued {
                slot: slot as u16,
                microframe: microframe as u16,
                itd: index as u8,
            };
        }
        state.queued += 1;
        Ok(())
    }

    /// Take the next iTD of `iso` for `frame`, with no transactions, and
    /// link it at the head of the frame's entry: its ring index.
    fn link_itd(&mut self, iso: usize, state: &mut Iso, frame: u32) -> Result<usize, Error> {
        let index = (state.first_itd + state.itds) % ITD_RING;
        let at = itd(iso, index);
        let address = self.address(at)?;
        for microframe in 0..MICROFRAMES {
            self.memory
                .write32(at + ITD_TRANSACTIONS + 4 * microframe, 0);
        }
        let entry = FRAME_LIST + (frame as usize % FRAMES) * 4;
        let following = self.memory.read32(entry);
        self.memory.write32(at + ITD_NEXT, following);
        self.memory.barrier();
        // Type 0, an iTD.
        self.memory.write32(entry, address);
        if let Some(place) = state.frames.get_mut(index) {
            *place = frame as u16;
        }
        state.itds += 1;
        Ok(index)
    }

    /// Take iTD `index` of `iso` out of its frame's entry, whose frame the
    /// controller is not in: whether it was found there. One that was not
    /// is kept, never written for another frame.
    fn unlink_itd(&mut self, iso: usize, index: usize, frame: u32) -> bool {
        let at = itd(iso, index);
        let Ok(address) = self.address(at) else {
            return false;
        };
        let following = self.memory.read32(at + ITD_NEXT);
        // Its predecessor: the entry, or another endpoint's iTD.
        let mut previous = FRAME_LIST + (frame as usize % FRAMES) * 4;
        // Each endpoint has at most one iTD in a frame's entry.
        for _ in 0..=MAX_ISOS {
            let link = self.memory.read32(previous);
            if link & !0x1F == address && link & 0b111 == 0 {
                self.memory.write32(previous, following);
                return true;
            }
            match self.itd_offset(link) {
                Some(next) => previous = next + ITD_NEXT,
                None => return false,
            }
        }
        false
    }

    /// The offset of the iTD `link` points at, if it is one of ours.
    fn itd_offset(&self, link: u32) -> Option<usize> {
        if link & 0b111 != 0 {
            return None;
        }
        let address = link & !0x1F;
        let pages = (MAX_ISOS * ITD_RING * ITD_SLOT).div_ceil(PAGE);
        (0..pages).find_map(|page| {
            let base = FIRST_ITD + page * PAGE;
            let start = self.memory.device_address(base)?;
            (address & PAGE_BITS == start).then(|| base + (address & !PAGE_BITS) as usize)
        })
    }

    /// Take every packet of `iso` the controller is done with: an IN packet
    /// that came is held for the reader; then every iTD whose frame is
    /// over leaves the frame list, and requests are queued again.
    pub(super) fn reap(&mut self, iso: usize) {
        let Some(mut state) = self.isos.get(iso).copied().flatten() else {
            return;
        };
        let now = self.microframe() >> 3;
        while let Some(packet) = state.packets.get(state.oldest).copied() {
            if state.queued == 0 {
                break;
            }
            let word = itd(iso, usize::from(packet.itd))
                + ITD_TRANSACTIONS
                + 4 * (usize::from(packet.microframe) & 7);
            let transaction = self.memory.read32(word);
            let slot = usize::from(packet.slot);
            if transaction & TX_ACTIVE != 0 {
                if !gone_by(now, u32::from(packet.microframe) >> 3, 2) {
                    break;
                }
                // Missed: it must not move when the frame list comes round.
                self.memory.write32(word, 0);
                state.pool.give(slot);
                state.miss();
            } else if transaction & TX_ERRORS != 0 {
                state.pool.give(slot);
                state.miss();
            } else if state.inward {
                let length = ((transaction >> TX_LENGTH_SHIFT) & TX_LENGTH_MASK) as usize;
                if let Some(dropped) = state.held.push(slot, length.min(state.max_packet)) {
                    state.pool.give(dropped);
                    state.miss();
                }
            } else {
                state.pool.give(slot);
            }
            state.oldest = (state.oldest + 1) % ISO_QUEUED;
            state.queued -= 1;
        }
        // What the controller wrote to the buffers, after the words that
        // said it was done.
        self.memory.barrier();
        self.leave_frames(iso, &mut state, now);
        if !state.inward && state.queued == 0 {
            let soonest = self.microframe() + self.iso_lead;
            if state.schedule.lapse(soonest) {
                state.miss();
            }
        }
        self.top_up(iso, &mut state);
        if let Some(place) = self.isos.get_mut(iso) {
            *place = Some(state);
        }
    }

    /// Unlink the iTDs of `iso` whose frames are over, and whose packets
    /// are all taken.
    fn leave_frames(&mut self, iso: usize, state: &mut Iso, now: u32) {
        while let Some(&frame) = state.frames.get(state.first_itd) {
            let in_use = state.queued > 0
                && state
                    .packets
                    .get(state.oldest)
                    .is_some_and(|packet| usize::from(packet.itd) == state.first_itd);
            if state.itds == 0
                || in_use
                || !gone_by(now, u32::from(frame), 1)
                || !self.unlink_itd(iso, state.first_itd, u32::from(frame))
            {
                break;
            }
            state.first_itd = (state.first_itd + 1) % ITD_RING;
            state.itds -= 1;
        }
        self.memory.barrier();
    }

    /// Queue one interval's packet on isochronous OUT endpoint `iso`:
    /// whether it was taken. It is not when the queue is full, the packet
    /// is empty or larger than the endpoint's, or `iso` is not an open OUT
    /// endpoint.
    pub fn iso_write(&mut self, iso: usize, packet: &[u8]) -> bool {
        self.reap(iso);
        let Some(mut state) = self.isos.get(iso).copied().flatten() else {
            return false;
        };
        if state.inward
            || packet.is_empty()
            || packet.len() > state.max_packet
            || state.queued >= state.capacity
        {
            return false;
        }
        let Some(slot) = state.pool.take() else {
            return false;
        };
        let start = buffer(iso, slot);
        for (at, &byte) in packet.iter().enumerate() {
            self.memory.write8(start + at, byte);
        }
        if self
            .queue_packet(iso, &mut state, slot, packet.len())
            .is_err()
        {
            state.pool.give(slot);
            return false;
        }
        if let Some(place) = self.isos.get_mut(iso) {
            *place = Some(state);
        }
        true
    }

    /// How many packets [`Controller::iso_write`] would take on `iso`, as
    /// of the last time its queue was looked at.
    #[must_use]
    pub fn iso_room(&self, iso: usize) -> usize {
        self.isos
            .get(iso)
            .copied()
            .flatten()
            .filter(|state| !state.inward && state.itds < ITD_RING)
            .map_or(0, |state| state.capacity - state.queued)
    }

    /// Packets queued on isochronous OUT endpoint `iso` and not yet sent,
    /// as of the last time its queue was looked at.
    #[must_use]
    pub fn iso_queued(&self, iso: usize) -> usize {
        self.isos
            .get(iso)
            .copied()
            .flatten()
            .filter(|state| !state.inward)
            .map_or(0, |state| state.queued)
    }

    /// The oldest packet isochronous IN endpoint `iso` received and nobody
    /// read, copied into as much of `bytes` as it fills: its length, or
    /// `None` if none waits.
    pub fn iso_read(&mut self, iso: usize, bytes: &mut [u8]) -> Option<usize> {
        self.reap(iso);
        let mut state = self.isos.get(iso).copied().flatten()?;
        let (slot, length) = state.held.pop()?;
        let start = buffer(iso, slot);
        let length = length.min(bytes.len());
        for (at, place) in bytes.iter_mut().enumerate().take(length) {
            *place = self.memory.read8(start + at);
        }
        state.pool.give(slot);
        self.top_up(iso, &mut state);
        if let Some(place) = self.isos.get_mut(iso) {
            *place = Some(state);
        }
        Some(length)
    }

    /// How many intervals `iso` lost since it was opened.
    #[must_use]
    pub fn iso_missed(&self, iso: usize) -> u32 {
        self.isos
            .get(iso)
            .copied()
            .flatten()
            .map_or(0, |state| state.missed)
    }

    /// Take `iso`'s iTDs out of the frame list, and wait until the
    /// controller can no longer be using its memory.
    pub fn close_iso(&mut self, iso: usize) {
        let Some(state) = self.isos.get(iso).copied().flatten() else {
            return;
        };
        for n in 0..state.itds {
            let index = (state.first_itd + n) % ITD_RING;
            for microframe in 0..MICROFRAMES {
                self.memory
                    .write32(itd(iso, index) + ITD_TRANSACTIONS + 4 * microframe, 0);
            }
            if let Some(&frame) = state.frames.get(index) {
                let _ = self.unlink_itd(iso, index, u32::from(frame));
            }
        }
        self.memory.barrier();
        // A frame's walk may be at one of them: two frames, and it is done.
        self.clock.sleep_nanos(2 * MILLISECOND);
        if let Some(slot) = self.isos.get_mut(iso) {
            *slot = None;
        }
    }
}
