//! Isochronous endpoints: a packet each service interval, never retried,
//! as a camera's video or a headset's audio moves, up to three
//! transactions of 1024 bytes a microframe.
//!
//! # A descriptor a (micro)frame
//!
//! An isochronous channel runs in each (micro)frame its frame list bit and
//! its scheduling bits name, and there takes the descriptor that
//! (micro)frame's number picks from its list: for a high-speed device one
//! of [`LIST`] descriptors, one for each microframe of 32 frames (the
//! microframe number, modulo 256); for a full-speed one, one of 64, one a
//! frame. One that is not active is passed over, and nothing moves in its
//! interval. The channel is enabled when the endpoint opens and runs until
//! it closes.
//!
//! The driver names each packet's (micro)frame as EHCI's does: one interval
//! after the last one queued, or, when the queue ran dry or fell behind
//! (which counts as one interval missed), the first the controller is
//! surely not yet reading, [`HIGH_LEAD`] microframes or [`FULL_LEAD`]
//! frames ahead. It then makes that (micro)frame's descriptor active. A
//! packet still active two (micro)frames after its own went by was missed,
//! and is put out before the list comes round to it again, never while the
//! controller may be at it. A channel the core halts (on babble, or a bus
//! error) loses what it had queued and starts again. Nothing is
//! queued so far ahead that the controller could come to its descriptor a
//! round early.
//!
//! # The program's side
//!
//! IN: up to [`ISO_QUEUED`] requests stay queued; each packet read waits in
//! the endpoint's buffers, up to as many as it has queued and at most
//! [`ISO_HELD`], until [`Host::iso_read`](crate::host::Host::iso_read)
//! takes it, and a request is queued in its place. A reader that falls
//! behind loses the oldest packets, never the stream. OUT:
//! [`Host::iso_write`](crate::host::Host::iso_write) queues one packet, as
//! many ahead as it may queue.
//!
//! What moves is found by [`Host::service`](crate::host::Host::service) or
//! the endpoint's own calls, which must come more often than its queue
//! lasts: at one 3072-byte packet a microframe, 8 ms.
//!
//! # In buffer DMA mode
//!
//! A full-speed OUT endpoint behind a high-speed hub's transaction
//! translator, such as a sound card's playback, goes a packet a frame by
//! start-splits the driver starts itself: see [`split`].
//!
//! # Buffers
//!
//! The memory past [`BASE_AREA_BYTES`](super::BASE_AREA_BYTES) is a pool of
//! pages the endpoints share. One takes pages when it opens, for a buffer
//! for every packet it queues and holds, at most [`ISO_MAX_PAGES`]; and
//! gives them back when it closes. A buffer is one interval's bytes,
//! rounded up to 128 bytes, and never crosses a page: the controller
//! reaches each by one address, and pages need not be next to each other
//! where it sees them. An endpoint queues half the buffers it has, and
//! holds the rest for its reader.

use super::{
    BASE_AREA_BYTES, CH_ALL, CH_HALTED, CHAR_ENABLE, CHAR_TRANSACTIONS_MASK,
    CHAR_TRANSACTIONS_SHIFT, COUNTER_BITS, COUNTER_MASK, Controller, DESC_ACTIVE, DESC_BUFFER,
    DESC_STATUS_MASK, DESC_STATUS_SHIFT, DESCRIPTOR, Error, FIRST_ISO_LIST, HCCHAR, HCINT,
    MAX_PIPES, Mode, NTD_SHIFT, PAGE, PID_DATA0, PID_SHIFT, TYPE_ISOCHRONOUS, buffered,
    channel_character,
};
use crate::host::{Endpoint, ISO_BYTES, Target};
use crate::iso::{Buffers, Held, Schedule, Stream, gone_by};
use crate::usb::Speed;
use crate::{Clock, Dma, Registers};

mod split;

/// The most isochronous endpoints open at once: a headset's two, or a
/// camera's one and one to spare.
pub const MAX_ISOS: usize = 2;
/// Packets an endpoint keeps queued at most: 16 ms at one a microframe.
pub const ISO_QUEUED: usize = 128;
/// IN packets kept for the reader at most.
pub const ISO_HELD: usize = 128;
/// The pool's pages at most: what [`AREA_BYTES`](super::AREA_BYTES) gives.
pub const ISO_POOL_PAGES: usize = 256;
/// Pages one endpoint takes at most: 128 buffers of 3072 bytes, 8 ms
/// queued and 8 ms held.
pub const ISO_MAX_PAGES: usize = 128;
/// Buffers an endpoint has at most: a packet queued or held each.
const ISO_SLOTS: usize = ISO_QUEUED + ISO_HELD;
/// The words of a bitmap of the pool's pages.
pub(super) const POOL_WORDS: usize = ISO_POOL_PAGES / 32;
/// A high-speed endpoint's list: a descriptor for each microframe of 32
/// frames.
const LIST: usize = 256;
/// A full-speed endpoint's: one for each frame of 64.
const FULL_LIST: usize = 64;
/// A list's bytes, and the alignment the controller needs of it.
pub(super) const LIST_BYTES: usize = LIST * DESCRIPTOR;
/// Microframes ahead of the controller a packet is first queued: past the
/// one it may already have read, and the time the driver takes to write.
const HIGH_LEAD: usize = 4;
/// Frames ahead, for a full-speed endpoint.
const FULL_LEAD: usize = 2;
/// The largest `bInterval` taken, at high speed and at full: a packet every
/// 128 microframes, or 32 frames, so the next one due is never as far
/// ahead as a list's round.
const HIGH_MAX_INTERVAL: u8 = 8;
const FULL_MAX_INTERVAL: u8 = 6;
/// An isochronous descriptor's bytes: asked for, and once done not moved.
const DESC_ISO_BYTES_MASK: u32 = 0xFFF;
/// What a buffer is rounded up to: the largest cache line it may sit in
/// (a 128-byte one, before external memory on some chips), so cleaning or
/// invalidating one buffer never touches another's.
const LINE: usize = 128;

const _: () = assert!(
    ISO_SLOTS <= 256,
    "a buffer counted in a byte's worth of bits"
);
const _: () = assert!(
    ISO_POOL_PAGES.is_multiple_of(32),
    "the pool's bitmap is whole words"
);
const _: () = assert!(
    ISO_QUEUED <= LIST - HIGH_LEAD,
    "the queue stays inside a list's round"
);
const _: () = assert!(
    ISO_BYTES * 3 <= DESC_ISO_BYTES_MASK as usize,
    "three transactions fit a descriptor"
);

const fn iso_list(iso: usize) -> usize {
    FIRST_ISO_LIST + iso * LIST_BYTES
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "MAX_PIPES and MAX_ISOS channels fit a u32"
)]
const fn iso_channel(iso: usize) -> u32 {
    (1 + MAX_PIPES + iso) as u32
}

/// A packet queued: its buffer, the (micro)frame it is due in, and in
/// buffer DMA mode its bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Queued {
    slot: u16,
    at: u16,
    length: u16,
}

/// One isochronous endpoint's bookkeeping.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Iso {
    high: bool,
    /// Its packet, its transactions a (micro)frame, and the bytes one
    /// interval moves: the two multiplied.
    packet: usize,
    transactions: u32,
    bytes: usize,
    /// Each buffer's bytes, and how many a page holds.
    slot_bytes: usize,
    per_page: usize,
    /// The pool's pages it took, by index, and how many.
    pages: [u8; ISO_MAX_PAGES],
    page_count: usize,
    /// The descriptors in its list.
    list: usize,
    /// (Micro)frames from one packet to the next.
    step: u32,
    schedule: Schedule,
    /// Its channel's `HCCHAR` and `HCTSIZ`, to start it again.
    character: u32,
    size: u32,
    /// Closed, with a channel that did not halt: its pages go back once it
    /// does.
    closing: bool,
    /// The packets queued.
    stream: Stream<Queued, ISO_QUEUED>,
    /// In buffer DMA mode: its `HCSPLT`, the packet going out, the full
    /// frame the last one began in, and the frame the oldest found no room
    /// in, if it did.
    split: u32,
    sending: Option<split::Sending>,
    last: Option<u32>,
    slipped: Option<u32>,
    pool: Buffers<{ ISO_SLOTS / 32 }>,
    /// IN packets read and not taken: buffer and length.
    held: Held<ISO_HELD>,
}

impl Iso {
    fn lead(&self) -> u32 {
        if self.high { HIGH_LEAD } else { FULL_LEAD }
            .try_into()
            .unwrap_or(u32::MAX)
    }

    /// Where buffer `slot` is: its page's, and its place in it.
    fn buffer(&self, slot: usize) -> Option<usize> {
        let per_page = self.per_page.max(1);
        let page = usize::from(*self.pages.get(..self.page_count)?.get(slot / per_page)?);
        Some(BASE_AREA_BYTES + page * PAGE + slot % per_page * self.slot_bytes)
    }
}

/// `HCTSIZ`'s scheduling bits for a high-speed endpoint every `step`
/// microframes: the microframes of a frame it may move in.
const fn microframes(step: u32) -> u32 {
    match step {
        1 => 0xFF,
        2 => 0x55,
        4 => 0x11,
        _ => 0x01,
    }
}

impl<R: Registers, D: Dma, C: Clock> Controller<R, D, C> {
    /// Open isochronous endpoint `endpoint` of `target`, IN if `inward`:
    /// its index. An IN endpoint's requests are queued at once. A
    /// `bInterval` past 8 (16 ms), or at full speed 6 (32 ms), is taken as
    /// that.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] for a low-speed device; in descriptor DMA mode
    /// for one behind a hub's transaction translator, and in buffer DMA
    /// mode for anything but an OUT endpoint behind one; [`Error::TooLong`]
    /// for a packet past [`ISO_BYTES`] (in buffer DMA mode, a full-speed
    /// packet's 1023 bytes), more than three transactions a microframe (one
    /// at full speed), or an OUT interval larger than the periodic FIFO;
    /// [`Error::NoPipe`] when all [`MAX_ISOS`] are open or the core has too
    /// few channels; [`Error::Memory`] when the pool has too few pages
    /// left.
    pub fn open_iso(
        &mut self,
        target: &Target,
        endpoint: &Endpoint,
        inward: bool,
    ) -> Result<usize, Error> {
        self.refuse_split(target)?;
        let split = buffered::split_bits(target);
        if self.mode == Mode::Buffer && (inward || split == 0) {
            return Err(Error::Unsupported);
        }
        let high = match target.speed {
            Speed::High => true,
            Speed::Full => false,
            _ => return Err(Error::Unsupported),
        };
        let packet = usize::from(endpoint.packet());
        let transactions = usize::from(endpoint.transactions());
        let bytes = packet * transactions;
        let largest = if split == 0 {
            ISO_BYTES
        } else {
            split::FULL_BYTES
        };
        if packet == 0
            || packet > largest
            || transactions > if high { 3 } else { 1 }
            || (!inward && bytes > self.periodic_bytes)
        {
            return Err(Error::TooLong);
        }
        let iso = self
            .isos
            .iter()
            .position(Option::is_none)
            .filter(|&iso| iso_channel(iso) < self.channels)
            .ok_or(Error::NoPipe)?;
        let channel = iso_channel(iso);
        self.unstick(channel)?;
        let (list, max_interval, lead) = if high {
            (LIST, HIGH_MAX_INTERVAL, HIGH_LEAD)
        } else {
            (FULL_LIST, FULL_MAX_INTERVAL, FULL_LEAD)
        };
        // bInterval n: a packet every 2^(n-1) (micro)frames.
        let step = 1_usize << (endpoint.interval.clamp(1, max_interval) - 1);
        let slot_bytes = bytes.next_multiple_of(LINE);
        let per_page = PAGE / slot_bytes;
        let mut state = Iso {
            high,
            packet,
            transactions: u32::from(endpoint.transactions()),
            bytes,
            slot_bytes,
            per_page,
            pages: [0; ISO_MAX_PAGES],
            page_count: 0,
            list,
            step: u32::try_from(step).map_err(|_| Error::TooLong)?,
            schedule: Schedule::new(
                u32::try_from(step).map_err(|_| Error::TooLong)?,
                COUNTER_BITS,
            ),
            character: 0,
            size: 0,
            closing: false,
            stream: Stream::new(inward, 0),
            split,
            sending: None,
            last: None,
            slipped: None,
            pool: Buffers::first(0),
            held: Held::new(),
        };
        let capacity = ISO_QUEUED.min((list - lead) / step);
        self.take_pages(&mut state, (2 * capacity).div_ceil(per_page))?;
        let slots = (state.page_count * per_page).min(ISO_SLOTS);
        state.stream = Stream::new(inward, capacity.min(slots / 2));
        state.pool = Buffers::first(slots);
        state.held = Held::with_limit(slots - state.stream.capacity());
        let started = if split == 0 {
            self.start_iso(iso, target, endpoint.number, &mut state)
        } else {
            self.unstick(channel).map(|()| {
                state.character = Self::iso_character(target, endpoint.number, &state);
            })
        };
        if let Err(error) = started {
            self.give_pages(&state);
            return Err(error);
        }
        if let Some(place) = self.isos.get_mut(iso) {
            *place = Some(state);
        }
        Ok(iso)
    }

    /// Take up to `wanted` pages from the pool for `state`, and at least
    /// enough for two buffers.
    fn take_pages(&mut self, state: &mut Iso, wanted: usize) -> Result<(), Error> {
        for _ in 0..wanted.min(ISO_MAX_PAGES) {
            let Some(page) = self.pool.take() else {
                break;
            };
            let (Ok(index), Some(place)) =
                (u8::try_from(page), state.pages.get_mut(state.page_count))
            else {
                self.pool.give(page);
                break;
            };
            *place = index;
            state.page_count += 1;
        }
        if state.page_count * state.per_page < 2 {
            self.give_pages(state);
            return Err(Error::Memory);
        }
        Ok(())
    }

    fn give_pages(&mut self, state: &Iso) {
        for &page in state.pages.iter().take(state.page_count) {
            self.pool.give(usize::from(page));
        }
    }

    /// Clear `iso`'s list, put its channel in the frames it moves in, queue
    /// an IN endpoint's requests, and enable the channel.
    fn start_iso(
        &mut self,
        iso: usize,
        target: &Target,
        number: u8,
        state: &mut Iso,
    ) -> Result<(), Error> {
        let channel = iso_channel(iso);
        self.clear_list(iso, state);
        state.character = Self::iso_character(target, number, state);
        let list = u32::try_from(state.list - 1).unwrap_or(0);
        let schedule = if state.high {
            microframes(state.step)
        } else {
            0xFF
        };
        state.size = (PID_DATA0 << PID_SHIFT) | (list << NTD_SHIFT) | schedule;
        let every = if state.high {
            (state.step as usize / 8).max(1)
        } else {
            state.step as usize
        };
        self.mark_frames(channel, true, every);
        self.top_up(iso, state);
        if let Err(error) =
            self.start_channel(channel, state.character, 0, state.size, iso_list(iso))
        {
            self.mark_frames(channel, false, 1);
            return Err(error);
        }
        Ok(())
    }

    /// `HCCHAR` for endpoint `number` of `target`, as `state` has it.
    fn iso_character(target: &Target, number: u8, state: &Iso) -> u32 {
        (channel_character(
            target,
            number,
            state.packet,
            state.stream.inward,
            TYPE_ISOCHRONOUS,
        ) & !CHAR_TRANSACTIONS_MASK)
            | (state.transactions << CHAR_TRANSACTIONS_SHIFT)
    }

    /// Put out every descriptor of `iso`'s list.
    fn clear_list(&mut self, iso: usize, state: &Iso) {
        for index in 0..state.list {
            self.memory.write32(iso_list(iso) + index * DESCRIPTOR, 0);
        }
        self.memory.barrier();
    }

    /// `iso`'s bookkeeping, if it is open.
    fn iso_state(&self, iso: usize) -> Option<Iso> {
        self.isos
            .get(iso)
            .copied()
            .flatten()
            .filter(|state| !state.closing)
    }

    fn store_iso(&mut self, iso: usize, state: Option<Iso>) {
        if let Some(place) = self.isos.get_mut(iso) {
            *place = state;
        }
    }

    /// Queue IN requests on `iso` until its capacity is, or no buffer is
    /// free.
    fn top_up(&mut self, iso: usize, state: &mut Iso) {
        while state.stream.inward && state.stream.has_room() {
            let Some(slot) = state.pool.take() else {
                break;
            };
            if self.queue_iso(iso, state, slot, state.bytes).is_err() {
                state.pool.give(slot);
                break;
            }
        }
    }

    /// Queue a packet on `iso` moving `length` bytes of buffer `slot`, in
    /// the next (micro)frame due.
    fn queue_iso(
        &mut self,
        iso: usize,
        state: &mut Iso,
        slot: usize,
        length: usize,
    ) -> Result<(), Error> {
        // The first the controller is surely not reading, on the interval.
        let soonest = (self.frame_now() + state.lead()).next_multiple_of(state.step) & COUNTER_MASK;
        let (at, missed) = state.schedule.place(soonest, state.stream.len());
        if missed {
            state.stream.miss();
        }
        let word = iso_list(iso) + at as usize % state.list * DESCRIPTOR;
        if self.memory.read32(word) & DESC_ACTIVE != 0 {
            // Never so: the queue stays inside a list's round.
            return Err(Error::NoPipe);
        }
        let address = self.address(state.buffer(slot).ok_or(Error::Memory)?)?;
        let bytes = u32::try_from(length).map_err(|_| Error::TooLong)?;
        self.memory.write32(word + DESC_BUFFER, address);
        // The packet's bytes and its address, before it is active.
        self.memory.barrier();
        self.memory
            .write32(word, DESC_ACTIVE | (bytes & DESC_ISO_BYTES_MASK));
        self.memory.barrier();
        if let (Ok(slot), Ok(at)) = (u16::try_from(slot), u16::try_from(at)) {
            state.stream.push(Queued {
                slot,
                at,
                length: 0,
            });
        }
        Ok(())
    }

    /// Take every packet of `iso` the controller is done with: an IN packet
    /// that came is held for the reader; then requests are queued again.
    pub(super) fn reap_iso(&mut self, iso: usize) {
        let Some(mut state) = self.isos.get(iso).copied().flatten() else {
            return;
        };
        let channel = iso_channel(iso);
        if state.closing {
            if self.read_channel(channel, HCCHAR) & CHAR_ENABLE == 0 {
                self.stuck &= !(1 << channel);
                self.give_pages(&state);
                self.store_iso(iso, None);
            }
            return;
        }
        if state.split != 0 {
            self.step_split_iso(iso, &mut state);
            self.store_iso(iso, Some(state));
            return;
        }
        let halted = self.read_channel(channel, HCINT) & CH_HALTED != 0;
        // The descriptors, after the halt that may say the last is done.
        self.memory.barrier();
        let now = self.frame_now();
        let furthest = u32::try_from(state.list).unwrap_or(u32::MAX);
        let list = furthest.max(1);
        while let Some(packet) = state.stream.oldest() {
            let word = iso_list(iso) + usize::from(packet.at) % state.list * DESCRIPTOR;
            let status = self.memory.read32(word);
            let slot = usize::from(packet.slot);
            if status & DESC_ACTIVE != 0 {
                let at = u32::from(packet.at);
                // Its place in the list, behind the controller's: not the
                // one it is at, nor the one before or after.
                let behind = (now.wrapping_sub(at) & COUNTER_MASK) % list;
                if !halted
                    && (!gone_by(now, at, 2, COUNTER_MASK, furthest)
                        || !(2..=list - 2).contains(&behind))
                {
                    break;
                }
                // Missed: it must not move when the list comes round.
                self.memory.write32(word, 0);
                state.pool.give(slot);
                state.stream.miss();
            } else if (status >> DESC_STATUS_SHIFT) & DESC_STATUS_MASK != 0 {
                state.pool.give(slot);
                state.stream.miss();
            } else if state.stream.inward {
                let left = (status & DESC_ISO_BYTES_MASK) as usize;
                if let Some(dropped) = state.held.push(slot, state.bytes.saturating_sub(left)) {
                    state.pool.give(dropped);
                    state.stream.miss();
                }
            } else {
                state.pool.give(slot);
            }
            state.stream.pop();
        }
        // What the controller wrote to the buffers, after the words that
        // said it was done.
        self.memory.barrier();
        if !state.stream.inward && state.stream.len() == 0 {
            let soonest = (now + state.lead()) & COUNTER_MASK;
            if state.schedule.lapse(soonest) {
                state.stream.miss();
            }
        }
        if halted {
            // Everything it had queued is lost; it starts again.
            self.write_channel(channel, HCINT, CH_ALL);
            self.clear_list(iso, &state);
            state.schedule = Schedule::new(state.step, COUNTER_BITS);
            self.top_up(iso, &mut state);
            let _ = self.start_channel(channel, state.character, 0, state.size, iso_list(iso));
        } else {
            self.top_up(iso, &mut state);
        }
        self.store_iso(iso, Some(state));
    }

    /// Queue one interval's packet on isochronous OUT endpoint `iso`:
    /// whether it was taken. It is not when the queue is full, the packet
    /// is empty or larger than the endpoint's, or `iso` is not an open OUT
    /// endpoint.
    pub fn iso_write(&mut self, iso: usize, packet: &[u8]) -> bool {
        self.reap_iso(iso);
        let Some(mut state) = self.iso_state(iso) else {
            return false;
        };
        if state.stream.inward
            || packet.is_empty()
            || packet.len() > state.bytes
            || !state.stream.has_room()
        {
            return false;
        }
        let Some(slot) = state.pool.take() else {
            return false;
        };
        let Some(start) = state.buffer(slot) else {
            state.pool.give(slot);
            return false;
        };
        self.memory.write_bytes(start, packet);
        self.memory.flush(start, packet.len());
        let queued = if state.split == 0 {
            self.queue_iso(iso, &mut state, slot, packet.len())
        } else {
            split::queue(&mut state, slot, packet.len())
        };
        if queued.is_err() {
            state.pool.give(slot);
            return false;
        }
        self.store_iso(iso, Some(state));
        true
    }

    /// How many packets [`Controller::iso_write`] would take on `iso`, as
    /// of the last time its queue was looked at.
    #[must_use]
    pub fn iso_room(&self, iso: usize) -> usize {
        self.iso_state(iso).map_or(0, |state| state.stream.room())
    }

    /// Packets queued on isochronous OUT endpoint `iso` and not yet sent,
    /// as of the last time its queue was looked at.
    #[must_use]
    pub fn iso_queued(&self, iso: usize) -> usize {
        self.iso_state(iso)
            .map_or(0, |state| state.stream.queued_out())
    }

    /// The oldest packet isochronous IN endpoint `iso` received and nobody
    /// read, copied into as much of `bytes` as it fills: its length, or
    /// `None` if none waits.
    pub fn iso_read(&mut self, iso: usize, bytes: &mut [u8]) -> Option<usize> {
        self.reap_iso(iso);
        let mut state = self.iso_state(iso)?;
        let (slot, length) = state.held.pop()?;
        let start = state.buffer(slot)?;
        let length = length.min(bytes.len());
        self.memory.invalidate(start, length);
        self.memory
            .read_bytes(start, crate::head_mut(bytes, length));
        state.pool.give(slot);
        self.top_up(iso, &mut state);
        self.store_iso(iso, Some(state));
        Some(length)
    }

    /// How many intervals `iso` lost since it was opened.
    #[must_use]
    pub fn iso_missed(&self, iso: usize) -> u32 {
        self.iso_state(iso).map_or(0, |state| state.stream.missed())
    }

    /// Close `iso`: take its channel out of the frames and halt it, so the
    /// controller can no longer be using its memory, and give its pages
    /// back.
    pub fn close_iso(&mut self, iso: usize) {
        if self.iso_state(iso).is_some() {
            let _ = self.close_iso_channel(iso);
        }
    }

    /// Close `iso`: whether its channel halted. Its pages go back to the
    /// pool only then; one that did not halt may still write them, and
    /// keeps them, and its place, until [`Controller::service`] finds it
    /// halted.
    pub(super) fn close_iso_channel(&mut self, iso: usize) -> bool {
        let Some(mut state) = self.iso_state(iso) else {
            return true;
        };
        let channel = iso_channel(iso);
        if state.split == 0 {
            self.mark_frames(channel, false, 1);
        }
        let halted = self.halt_channel(channel);
        if state.split == 0 {
            self.clear_list(iso, &state);
        }
        if halted {
            self.give_pages(&state);
            self.store_iso(iso, None);
        } else {
            state.closing = true;
            self.store_iso(iso, Some(state));
        }
        halted
    }
}
