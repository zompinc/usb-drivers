//! A full-speed isochronous OUT endpoint behind a high-speed hub, in
//! buffer DMA mode: each packet goes to the hub's transaction translator
//! by start-splits alone, with no complete-split, and the translator sends
//! it on in the full-speed frame after.
//!
//! A start-split carries at most [`SPLIT_BYTES`]: a larger packet, such as
//! 1 ms of 48 kHz stereo (192 bytes), goes in parts in microframes one
//! after the other -- the first, those between, the last -- each one the
//! driver starts when the one before it is done. A packet begins in
//! microframe [`FIRST_PART`] of its frame, or the first after it a service
//! comes in time for, if that leaves room for all its parts by microframe
//! [`LAST_PART`] (a packet of more than three parts begins earlier, to
//! fit); a part that would be late, the
//! service having come too late for it, ends the packet there, and it
//! counts as missed. A packet with no room left in its frame slips to the
//! next one, once, and after that is dropped as missed; a part's channel
//! that has not run [`PART_PATIENCE`] microframes on is disabled, and its
//! packet is missed too.
//!
//! So such an endpoint needs [`Controller::service`] (or its own calls)
//! every microframe while a packet goes out: at 192 bytes, two in a row.
//! Its packets queue as in descriptor DMA mode, up to [`ISO_QUEUED`]
//! (62 ms at one a frame).
//!
//! [`ISO_QUEUED`]: super::ISO_QUEUED

use super::super::buffered::{CHAR_ODD_FRAME, Outcome, SPLIT_ALL, outcome, transfer_size};
use super::{Iso, Queued, iso_channel};
use crate::dwc2::{
    CH_ALL, CH_HALTED, CHAR_DISABLE, CHAR_ENABLE, COUNTER_MASK, Controller, Error, HCCHAR, HCINT,
    PID_DATA0,
};
use crate::{Clock, Dma, Registers};

/// The most one start-split carries.
pub(super) const SPLIT_BYTES: usize = 188;
/// The largest full-speed isochronous packet.
pub(super) const FULL_BYTES: usize = 1023;
/// The microframe a packet's first part goes in, if it has room for all
/// its parts from there: after an interrupt pipe's start-split, in
/// microframes 0 to `LAST_START`, which a translator must not get in the
/// same microframe. A packet of more than three parts starts earlier.
pub(in crate::dwc2) const FIRST_PART: u32 = 3;
/// The last microframe of a frame a part goes in.
const LAST_PART: u32 = 5;

const _: () = assert!(
    super::super::buffered::LAST_START < FIRST_PART,
    "an interrupt start-split goes before the isochronous parts"
);
/// Microframes past its own a part's channel may go on running before it
/// is disabled: it was not run, and the packet is missed.
const PART_PATIENCE: u32 = 2;

const _: () = assert!(
    SPLIT_BYTES.is_multiple_of(4),
    "each part starts on a word, as buffer DMA needs"
);
/// `HCSPLT`'s part of the payload: in the middle, the last, the first, or
/// all of it.
const PART_MIDDLE: u32 = 0;
const PART_END: u32 = 1 << 14;
const PART_BEGIN: u32 = 2 << 14;

/// A packet going out: its buffer and bytes, those sent, the microframe
/// its last part was started for, and whether its channel was disabled.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Sending {
    slot: u16,
    length: u16,
    sent: u16,
    at: u32,
    disabled: bool,
}

/// Queue a packet of `length` bytes in buffer `slot` on `state`, to go
/// when it is the oldest.
pub(super) fn queue(state: &mut Iso, slot: usize, length: usize) -> Result<(), Error> {
    let (Ok(slot), Ok(length)) = (u16::try_from(slot), u16::try_from(length)) else {
        return Err(Error::TooLong);
    };
    state.stream.push(Queued {
        slot,
        at: 0,
        length,
    });
    Ok(())
}

/// The parts a packet of `length` bytes goes in.
const fn parts(length: usize) -> u32 {
    let parts = length.div_ceil(SPLIT_BYTES);
    if parts > 8 { 8 } else { parts as u32 }
}

impl<R: Registers, D: Dma, C: Clock> Controller<R, D, C> {
    /// Move `iso` on: take the part its channel sent, start the next part
    /// or the next packet due.
    pub(super) fn step_split_iso(&mut self, iso: usize, state: &mut Iso) {
        let channel = iso_channel(iso);
        if let Some(sending) = state.sending {
            let interrupts = self.read_channel(channel, HCINT);
            if interrupts & CH_HALTED == 0 {
                // Never run: disable it, without waiting, and take the halt
                // at a later service; its buffer is kept until then.
                let late = self.frame_now().wrapping_sub(sending.at) & COUNTER_MASK;
                if !sending.disabled && (PART_PATIENCE..COUNTER_MASK / 2).contains(&late) {
                    let character = self.read_channel(channel, HCCHAR);
                    self.write_channel(channel, HCCHAR, character | CHAR_ENABLE | CHAR_DISABLE);
                    state.sending = Some(Sending {
                        disabled: true,
                        ..sending
                    });
                }
                return;
            }
            self.write_channel(channel, HCINT, CH_ALL);
            state.sending = None;
            let sent = usize::from(sending.sent)
                + usize::from(sending.length)
                    .saturating_sub(usize::from(sending.sent))
                    .min(SPLIT_BYTES);
            let done = sent >= usize::from(sending.length);
            match outcome(interrupts, true) {
                Outcome::Started if done => state.pool.give(usize::from(sending.slot)),
                Outcome::Started => {
                    let next = Sending {
                        sent: u16::try_from(sent).unwrap_or(u16::MAX),
                        at: sending.at.wrapping_add(1) & COUNTER_MASK,
                        ..sending
                    };
                    // Its microframe, or the one before: later, it is late.
                    let now = self.frame_now();
                    if (next.at.wrapping_sub(now) & COUNTER_MASK) <= 1
                        && self.send_part(iso, state, next).is_ok()
                    {
                        return;
                    }
                    state.pool.give(usize::from(sending.slot));
                    state.stream.miss();
                }
                _ => {
                    state.pool.give(usize::from(sending.slot));
                    state.stream.miss();
                }
            }
        }
        self.begin_split_packet(iso, state);
    }

    /// Start the oldest packet queued on `iso`, if one is due and the next
    /// microframe leaves room for all its parts.
    fn begin_split_packet(&mut self, iso: usize, state: &mut Iso) {
        let Some(packet) = state.stream.oldest() else {
            return;
        };
        let length = usize::from(packet.length);
        let next = self.next_frame();
        let frame = next >> 3;
        let frames = COUNTER_MASK >> 3;
        // The frame the last packet went (or was dropped) in; the first is
        // due at once.
        let last = *state
            .last
            .get_or_insert(frame.wrapping_sub(state.step) & frames);
        let gap = frame.wrapping_sub(last) & frames;
        if gap < state.step {
            return;
        }
        let parts = parts(length);
        // Not yet: it starts in its own microframe.
        if next & 7 < FIRST_PART.min((LAST_PART + 1).saturating_sub(parts)) {
            return;
        }
        if (next & 7) + parts > LAST_PART + 1 {
            // No room left in this frame: it slips to the next, once; one
            // that slipped already is dropped.
            match state.slipped {
                Some(slipped) if slipped != frame => {
                    state.stream.pop();
                    state.pool.give(usize::from(packet.slot));
                    state.stream.miss();
                    state.last = Some(frame);
                    state.slipped = None;
                }
                Some(_) => {}
                None => state.slipped = Some(frame),
            }
            return;
        }
        // A frame or more went by with nothing sent before it was due: one
        // interval missed, as in descriptor DMA mode, however long it was.
        // A slip is not.
        let due = state
            .slipped
            .take()
            .map_or(gap, |slipped| slipped.wrapping_sub(last) & frames);
        if due >= 2 * state.step {
            state.stream.miss();
        }
        state.stream.pop();
        state.last = Some(frame);
        let sending = Sending {
            slot: packet.slot,
            length: packet.length,
            sent: 0,
            at: next,
            disabled: false,
        };
        if self.send_part(iso, state, sending).is_err() {
            state.pool.give(usize::from(packet.slot));
            state.stream.miss();
        }
    }

    /// Start the part of `sending` from its bytes sent, in its microframe.
    fn send_part(&mut self, iso: usize, state: &mut Iso, sending: Sending) -> Result<(), Error> {
        let channel = iso_channel(iso);
        let (length, sent) = (usize::from(sending.length), usize::from(sending.sent));
        let bytes = (length - sent.min(length)).min(SPLIT_BYTES);
        let first = sent == 0;
        let last = sent + bytes >= length;
        let part = match (first, last) {
            (true, true) => SPLIT_ALL,
            (true, false) => PART_BEGIN,
            (false, true) => PART_END,
            (false, false) => PART_MIDDLE,
        };
        let split = (state.split & !SPLIT_ALL) | part;
        let odd = if sending.at & 1 == 0 {
            0
        } else {
            CHAR_ODD_FRAME
        };
        let buffer = state
            .buffer(usize::from(sending.slot))
            .ok_or(Error::Memory)?
            + sent;
        let size = transfer_size(bytes, 1, PID_DATA0)?;
        self.start_channel(channel, state.character | odd, split, size, buffer)?;
        state.sending = Some(sending);
        Ok(())
    }
}
