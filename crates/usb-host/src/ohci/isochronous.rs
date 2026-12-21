//! Isochronous endpoints: a packet each service interval, never retried,
//! as a full-speed USB audio device's streams move, one a frame.
//!
//! # One ITD a packet
//!
//! Each endpoint has an ED on the isochronous end of the periodic list and
//! a ring of [`ISO_RING`] ITDs, one of them always the queue's unused tail.
//! Every ITD carries one packet (its frame count is one) and names the
//! frame it moves in: OHCI has no "as soon as possible", so the driver
//! keeps the next frame each endpoint's packet is due in, a frame after the
//! last one queued, or [`LEAD`] frames ahead of the controller's when the
//! queue has run dry or fallen behind. An ITD whose frame went by before
//! the controller reached it comes back with Data Overrun in its own
//! condition code and moved nothing: that, a packet that failed, and a
//! queue that ran dry each count as one interval missed.
//!
//! # The program's side
//!
//! IN: [`ISO_QUEUED`] requests stay queued; each packet read waits in the
//! endpoint's buffers, at most [`ISO_HELD`] of them, until
//! [`Host::iso_read`](crate::host::Host::iso_read) takes it, and a request
//! is queued in its place as soon as it is retired. A reader that falls
//! behind loses the oldest packets, never the stream. OUT:
//! [`Host::iso_write`](crate::host::Host::iso_write) queues one packet, up
//! to [`ISO_QUEUED`] of them: 16 ms, so a program can be away about that
//! long, less what it keeps in hand, and lose nothing.
//!
//! Each endpoint has [`BUFFER_SLOTS`] buffers of [`ISO_BYTES`], one for
//! every request queued and every packet held, taken and given back by a
//! bit each, so a buffer is never in two places.

use super::{
    CC_DATA_UNDERRUN, CC_NO_ERROR, CC_NOT_ACCESSED, CC_SHIFT, Controller, ED_DIRECTION_IN,
    ED_DIRECTION_OUT, ED_HEAD, ED_ISOCHRONOUS, ED_POINTER, ED_TAIL, Error, FIRST_ISO_BUFFER,
    FIRST_ITD, ISO_ANCHOR, ITD_SLOT, TD_NO_INTERRUPT, ed_control, iso_ed,
};
use crate::host::{Endpoint, Target};
use crate::usb::Speed;
use crate::{Clock, Dma, Registers};

/// The most isochronous endpoints open at once: a headset's two, and two
/// to spare.
pub const MAX_ISOS: usize = 4;
/// The largest packet an isochronous endpoint moves here: 2.6 ms of
/// 48 kHz stereo at 16 bits, or a frame of 96 kHz stereo at 24.
pub const ISO_BYTES: usize = 512;
/// Requests or packets kept queued on an endpoint: 16 ms at one a frame.
pub const ISO_QUEUED: usize = 16;
/// IN packets kept for the reader.
pub const ISO_HELD: usize = 16;
/// An endpoint's ITDs: those queued and the tail.
pub(super) const ISO_RING: usize = ISO_QUEUED + 1;
/// An endpoint's buffers: one for each request queued and packet held.
const BUFFER_SLOTS: usize = ISO_QUEUED + ISO_HELD;
/// The bytes of an endpoint's buffers.
pub(super) const BUFFER_BYTES: usize = BUFFER_SLOTS * ISO_BYTES;
/// How many frames ahead of the controller's a queue that ran dry starts
/// again: the frame it is in may be past the point where it reads the
/// list.
const LEAD: u16 = 2;

// An ITD's words, by byte offset.
const ITD_CONTROL: usize = 0;
const ITD_PAGE: usize = 4;
const ITD_NEXT: usize = 8;
const ITD_END: usize = 12;
/// The first packet's offset, and once it has moved, its status word.
const ITD_STATUS: usize = 16;

/// A packet status word's size.
const STATUS_SIZE: u32 = 0x7FF;
/// A packet offset's condition code, Not Accessed, which the controller
/// writes over.
const OFFSET_NOT_ACCESSED: u32 = 0xE000;
/// The page bits of an address.
const PAGE_BITS: u32 = !0xFFF;

const _: () = assert!(BUFFER_SLOTS <= 32, "a bit for each buffer");
const _: () = assert!(
    (ISO_QUEUED + 1) * 1024 < 32_768,
    "a full queue spans under half the counter"
);
const _: () = assert!(
    super::PAGE.is_multiple_of(ISO_BYTES),
    "no buffer crosses a page"
);

const fn itd(iso: usize, index: usize) -> usize {
    FIRST_ITD + (iso * ISO_RING + index) * ITD_SLOT
}

const fn buffer(iso: usize, slot: usize) -> usize {
    FIRST_ISO_BUFFER + iso * BUFFER_BYTES + slot * ISO_BYTES
}

/// One isochronous endpoint's bookkeeping.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Iso {
    inward: bool,
    max_packet: usize,
    /// Frames between packets.
    step: u16,
    /// The ring index of the oldest ITD queued.
    oldest: usize,
    /// How many ITDs are queued.
    queued: usize,
    /// The frame the next packet queued is due in, once one has been.
    next_frame: Option<u16>,
    /// The buffer each ITD moves.
    buffers: [u8; ISO_RING],
    /// The buffers in use, a bit each.
    used: u32,
    /// IN packets read and not taken, oldest first: buffer and length.
    held: [(u8, u16); ISO_HELD],
    held_start: usize,
    held_len: usize,
    missed: u32,
}

impl Iso {
    /// A free buffer, taken.
    fn take_buffer(&mut self) -> Option<usize> {
        let slot = (!self.used).trailing_zeros() as usize;
        if slot >= BUFFER_SLOTS {
            return None;
        }
        self.used |= 1 << slot;
        Some(slot)
    }

    fn give_buffer(&mut self, slot: usize) {
        self.used &= !(1 << slot);
    }

    /// Hold an IN packet for the reader, dropping the oldest if they are
    /// all held.
    fn hold(&mut self, slot: usize, length: usize) {
        if self.held_len == ISO_HELD
            && let Some((dropped, _)) = self.pop_held()
        {
            self.give_buffer(dropped);
            self.missed = self.missed.saturating_add(1);
        }
        let at = (self.held_start + self.held_len) % ISO_HELD;
        if let Some(place) = self.held.get_mut(at) {
            *place = (slot as u8, length as u16);
            self.held_len += 1;
        }
    }

    /// The oldest packet held, no longer held: its buffer and length.
    fn pop_held(&mut self) -> Option<(usize, usize)> {
        if self.held_len == 0 {
            return None;
        }
        let (slot, length) = *self.held.get(self.held_start)?;
        self.held_start = (self.held_start + 1) % ISO_HELD;
        self.held_len -= 1;
        Some((usize::from(slot), usize::from(length)))
    }

    /// The frame the next packet goes in, and the one after it due next.
    /// The frame due is kept only while it is no further ahead of `now`
    /// than the packets queued before it reach: otherwise the queue ran
    /// dry, fell behind or sat idle (perhaps for long enough that the 16-bit
    /// frame counter came round), and starts again [`LEAD`] frames ahead,
    /// counting one interval missed.
    fn schedule(&mut self, now: u16) -> u16 {
        let soonest = now.wrapping_add(LEAD);
        // The next one due is an interval past the newest queued, so as
        // much as `queued + 1` intervals past the oldest.
        let reach = i32::from(self.step) * (self.queued as i32 + 1);
        let frame = match self.next_frame {
            Some(due) if (0..=reach).contains(&i32::from(due.wrapping_sub(soonest) as i16)) => due,
            Some(_) => {
                self.missed = self.missed.saturating_add(1);
                soonest
            }
            None => soonest,
        };
        self.next_frame = Some(frame.wrapping_add(self.step));
        frame
    }
}

impl<R: Registers, D: Dma, C: Clock> Controller<R, D, C> {
    /// Open isochronous endpoint `endpoint` of `target`, IN if `inward`,
    /// and link it into the periodic list: its index. An IN endpoint's
    /// requests are queued at once.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] for a low-speed device, which has no
    /// isochronous endpoints, [`Error::NoPipe`] when all [`MAX_ISOS`] are
    /// open, [`Error::TooLong`] for a packet past [`ISO_BYTES`].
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
        if target.speed == Speed::Low {
            return Err(Error::Unsupported);
        }
        let iso = self
            .isos
            .iter()
            .position(Option::is_none)
            .ok_or(Error::NoPipe)?;
        let ed = iso_ed(iso);
        let first = self.address(itd(iso, 0))?;
        let direction = if inward {
            ED_DIRECTION_IN
        } else {
            ED_DIRECTION_OUT
        };
        self.memory.write32(
            ed + super::ED_CONTROL,
            ed_control(target, endpoint.number, endpoint.max_packet) | ED_ISOCHRONOUS | direction,
        );
        self.memory.write32(ed + ED_TAIL, first);
        self.memory.write32(ed + ED_HEAD, first);
        // bInterval n: a packet every 2^(n-1) frames, at most 1024, so a
        // full queue spans less than half the 16-bit frame counter.
        let exponent = u32::from(endpoint.interval.clamp(1, 11)) - 1;
        let mut state = Iso {
            inward,
            max_packet,
            step: 1 << exponent,
            oldest: 0,
            queued: 0,
            next_frame: None,
            buffers: [0; ISO_RING],
            used: 0,
            held: [(0, 0); ISO_HELD],
            held_start: 0,
            held_len: 0,
            missed: 0,
        };
        self.top_up(iso, &mut state)?;
        self.link(ISO_ANCHOR, ed)?;
        if let Some(slot) = self.isos.get_mut(iso) {
            *slot = Some(state);
        }
        Ok(iso)
    }

    /// Queue IN requests on `iso` until [`ISO_QUEUED`] are, or no buffer is
    /// free.
    fn top_up(&mut self, iso: usize, state: &mut Iso) -> Result<(), Error> {
        while state.inward && state.queued < ISO_QUEUED {
            let Some(slot) = state.take_buffer() else {
                break;
            };
            self.queue_itd(iso, state, slot, state.max_packet)?;
        }
        Ok(())
    }

    /// Queue an ITD on `iso` moving `length` bytes of buffer `slot`: written
    /// in the tail's place, then the tail moved past it.
    fn queue_itd(
        &mut self,
        iso: usize,
        state: &mut Iso,
        slot: usize,
        length: usize,
    ) -> Result<(), Error> {
        let index = (state.oldest + state.queued) % ISO_RING;
        let next = (index + 1) % ISO_RING;
        let at = itd(iso, index);
        let start = self.address(buffer(iso, slot))?;
        let next_address = self.address(itd(iso, next))?;
        let bytes = u32::try_from(length).map_err(|_| Error::TooLong)?;
        let frame = state.schedule(self.frame());
        self.memory.write32(
            at + ITD_CONTROL,
            u32::from(frame) | TD_NO_INTERRUPT | (CC_NOT_ACCESSED << CC_SHIFT),
        );
        self.memory.write32(at + ITD_PAGE, start & PAGE_BITS);
        self.memory.write32(at + ITD_NEXT, next_address);
        self.memory.write32(at + ITD_END, start + bytes - 1);
        self.memory
            .write32(at + ITD_STATUS, (start & !PAGE_BITS) | OFFSET_NOT_ACCESSED);
        for word in 1..4 {
            self.memory.write32(at + ITD_STATUS + 4 * word, 0);
        }
        self.memory.barrier();
        self.memory.write32(iso_ed(iso) + ED_TAIL, next_address);
        self.memory.barrier();
        if let Some(place) = state.buffers.get_mut(index) {
            *place = slot as u8;
        }
        state.queued += 1;
        Ok(())
    }

    /// Take every ITD of `iso` the controller retired off its queue: an IN
    /// packet that came is held for the reader, and requests are queued in
    /// the retired ones' place.
    pub(super) fn reap(&mut self, iso: usize) {
        let Some(mut state) = self.isos.get(iso).copied().flatten() else {
            return;
        };
        let head = self.memory.read32(iso_ed(iso) + ED_HEAD) & ED_POINTER;
        while state.queued > 0 {
            let at = itd(iso, state.oldest);
            if self.address(at).ok() == Some(head) {
                break;
            }
            let control = self.memory.read32(at + ITD_CONTROL) >> CC_SHIFT;
            let status = self.memory.read32(at + ITD_STATUS) & 0xFFFF;
            let code = status >> 12;
            let moved = control == CC_NO_ERROR
                && (code == CC_NO_ERROR || (state.inward && code == CC_DATA_UNDERRUN));
            let slot = usize::from(state.buffers.get(state.oldest).copied().unwrap_or(0));
            if moved && state.inward {
                let length = ((status & STATUS_SIZE) as usize).min(state.max_packet);
                state.hold(slot, length);
            } else {
                state.give_buffer(slot);
            }
            if !moved {
                state.missed = state.missed.saturating_add(1);
            }
            state.oldest = (state.oldest + 1) % ISO_RING;
            state.queued -= 1;
        }
        let _ = self.top_up(iso, &mut state);
        if let Some(place) = self.isos.get_mut(iso) {
            *place = Some(state);
        }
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
            || state.queued >= ISO_QUEUED
        {
            return false;
        }
        let Some(slot) = state.take_buffer() else {
            return false;
        };
        let start = buffer(iso, slot);
        for (at, &byte) in packet.iter().enumerate() {
            self.memory.write8(start + at, byte);
        }
        if self.queue_itd(iso, &mut state, slot, packet.len()).is_err() {
            return false;
        }
        if let Some(place) = self.isos.get_mut(iso) {
            *place = Some(state);
        }
        true
    }

    /// How many packets [`Controller::iso_write`] would take now on `iso`.
    #[must_use]
    pub fn iso_room(&self, iso: usize) -> usize {
        self.isos
            .get(iso)
            .copied()
            .flatten()
            .filter(|state| !state.inward)
            .map_or(0, |state| ISO_QUEUED - state.queued)
    }

    /// Packets queued on isochronous OUT endpoint `iso` and not yet sent,
    /// as of the last time they were counted.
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
    /// read, copied into `bytes`: its length, or `None` if none waits.
    pub fn iso_read(&mut self, iso: usize, bytes: &mut [u8]) -> Option<usize> {
        self.reap(iso);
        let mut state = self.isos.get(iso).copied().flatten()?;
        let (slot, length) = state.pop_held()?;
        let start = buffer(iso, slot);
        let length = length.min(bytes.len());
        for (at, place) in bytes.iter_mut().enumerate().take(length) {
            *place = self.memory.read8(start + at);
        }
        state.give_buffer(slot);
        let _ = self.top_up(iso, &mut state);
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

    /// Take `iso` out of the periodic list, and wait until the controller
    /// can no longer be using its memory.
    pub fn close_iso(&mut self, iso: usize) {
        if self.isos.get(iso).copied().flatten().is_none() {
            return;
        }
        self.unlink(ISO_ANCHOR, iso_ed(iso));
        if let Some(slot) = self.isos.get_mut(iso) {
            *slot = None;
        }
    }
}
