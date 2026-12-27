//! Buffer DMA mode: the driver gives a channel one transfer at a time -- a
//! buffer's address, its bytes and packets, the toggle it starts at -- and
//! the core halts the channel once it is done, or on what stopped it.
//!
//! # Split transactions
//!
//! A full- or low-speed device behind a high-speed hub is reached through
//! the hub's transaction translator, a packet at a time: a *start-split*
//! hands the translator the transaction (with its data, going out), which
//! it runs on the slower bus, and a *complete-split* collects the outcome
//! (with its data, coming in). The core does each on its own when the
//! channel's `HCSPLT` asks for it, and halts after each: the start-split
//! with an ACK, the complete-split with what the device said -- or with
//! NYET while the translator is not done, when it is asked again. A NAK
//! sends it back to the start-split.
//!
//! A control transfer waits for each stage, so its splits follow each
//! other at once. An interrupt pipe moves on at each [`Controller::service`]:
//! a start-split goes in microframes 0 to [`LAST_START`] of a frame, so its
//! complete-splits, two to four microframes later as the translator's
//! budget has them, fall in the same frame; one whose frame ends first is
//! dropped, and no complete-split goes past it. A pipe is polled once a
//! frame, a NAK or not: the translator's periodic budget has room for one,
//! beside the other endpoints behind it. Its start-split keeps out of the
//! microframes an isochronous packet's parts go in, from
//! [`FIRST_PART`](super::isochronous): a translator that takes both in one
//! microframe garbles the isochronous packet, with nothing to say so.
//!
//! So such a pipe needs [`Controller::service`] every microframe or two
//! (125 to 250 us): a start-split, its complete-split and the report each
//! take a service, all inside one frame. Served once a millisecond it
//! brings nothing. A report a dropped split held is lost, and so is the
//! next one: the device, which the translator acknowledged, has moved its
//! toggle on, and the host throws away a packet at the toggle it does not
//! expect -- which brings the two back in step. A pipe to a device on the
//! root port, or a high-speed one, moves at each service, a report a
//! frame (a microframe) at most.

use super::{
    CH_AHB_ERROR, CH_ALL, CH_BABBLE, CH_HALTED, CH_STALL, CH_TRANSACTION, CONTROL_CHANNEL,
    COUNTER_MASK, Controller, Error, HCINT, HCTSIZ, MAX_HALTS, PID_DATA0, PID_DATA1, PID_MASK,
    PID_SHIFT, Packet, Pipe, Plan, Stage, TRANSFER_PATIENCE, TYPE_CONTROL, Target, asked,
    channel_character, pipe_buffer, pipe_channel, split_of,
};
use crate::{Clock, Dma, Registers};

/// `HCSPLT`: a split, a complete-split rather than a start-split, the
/// whole payload in one, and the hub's address above its port's.
pub(super) const SPLIT_ENABLE: u32 = 1 << 31;
const SPLIT_COMPLETE: u32 = 1 << 16;
pub(super) const SPLIT_ALL: u32 = 3 << 14;
const SPLIT_HUB_SHIFT: u32 = 7;
/// `HCCHAR`: a periodic transaction goes in an odd (micro)frame, or else
/// in an even one.
pub(super) const CHAR_ODD_FRAME: u32 = 1 << 29;
/// `HCTSIZ` in this mode: the bytes, and the packets above them.
const SIZE_MASK: u32 = 0x7_FFFF;
const PACKETS_SHIFT: u32 = 19;
const PACKETS_MASK: u32 = 0x3FF;
/// `HCINT`'s bits for how a transaction ended.
const CH_COMPLETE: u32 = 1 << 0;
const CH_NAK: u32 = 1 << 4;
const CH_ACK: u32 = 1 << 5;
const CH_NYET: u32 = 1 << 6;
const CH_TOGGLE: u32 = 1 << 10;
/// The last microframe of a frame an interrupt start-split goes in: before
/// the isochronous parts' first.
pub(super) const LAST_START: u32 = 2;
/// Transaction errors a split control packet takes before it fails.
const SPLIT_TRIES: u32 = 3;

/// What an interrupt pipe's channel is doing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Phase {
    /// Nothing: it starts at the next service.
    Idle,
    /// An IN, or the start-split for one, in full frame `frame`.
    Start { frame: u32 },
    /// The complete-split for a start-split in full frame `frame`.
    Complete { frame: u32 },
}

/// What a halted channel's interrupts say.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Outcome {
    /// The transfer moved.
    Done,
    /// The translator took the start-split.
    Started,
    /// The translator is not done: ask again.
    Again,
    /// The device, or a translator too busy, said NAK, or its packet came
    /// at the toggle not expected: start again.
    Restart,
    /// The (micro)frame ended before it ran.
    Missed,
    Failed(Error),
}

/// What channel interrupts `interrupts` say, for a start-split if
/// `starting`.
pub(super) const fn outcome(interrupts: u32, starting: bool) -> Outcome {
    if interrupts & CH_STALL != 0 {
        Outcome::Failed(Error::Stall)
    } else if interrupts & CH_BABBLE != 0 {
        Outcome::Failed(Error::Babble)
    } else if interrupts & CH_AHB_ERROR != 0 {
        Outcome::Failed(Error::Buffer)
    } else if interrupts & CH_TRANSACTION != 0 {
        Outcome::Failed(Error::Transaction)
    } else if starting && interrupts & (CH_ACK | CH_COMPLETE) != 0 {
        Outcome::Started
    } else if interrupts & CH_COMPLETE != 0 {
        Outcome::Done
    } else if interrupts & CH_NYET != 0 {
        Outcome::Again
    } else if interrupts & (CH_NAK | CH_TOGGLE) != 0 {
        // A packet at the toggle not expected was thrown away, and the
        // device's toggle is back in step: as good as a NAK.
        Outcome::Restart
    } else {
        Outcome::Missed
    }
}

/// `HCSPLT` for `target`: zero for a device reached without a split.
pub(super) fn split_bits(target: &Target) -> u32 {
    // Hubs and ports past 127 were refused (`refuse_split`).
    split_of(target.speed, target.translator).map_or(0, |(hub, port)| {
        SPLIT_ENABLE | SPLIT_ALL | (u32::from(hub) << SPLIT_HUB_SHIFT) | u32::from(port)
    })
}

/// `HCTSIZ` for `bytes` in `packets` packets, from toggle `pid`.
pub(super) fn transfer_size(bytes: usize, packets: usize, pid: u32) -> Result<u32, Error> {
    let bytes = u32::try_from(bytes)
        .ok()
        .filter(|&bytes| bytes <= SIZE_MASK)
        .ok_or(Error::TooLong)?;
    let packets = u32::try_from(packets)
        .ok()
        .filter(|&packets| packets <= PACKETS_MASK)
        .ok_or(Error::TooLong)?;
    Ok((pid << PID_SHIFT) | (packets << PACKETS_SHIFT) | bytes)
}

/// `HCSPLT` `split`, for a complete-split if `complete`.
const fn splitting(split: u32, complete: bool) -> u32 {
    if complete {
        split | SPLIT_COMPLETE
    } else {
        split
    }
}

const fn toggled(pid: u32) -> u32 {
    if pid == PID_DATA0 {
        PID_DATA1
    } else {
        PID_DATA0
    }
}

impl<R: Registers, D: Dma, C: Clock> Controller<R, D, C> {
    /// One control stage: the whole of it in one transfer, or for a split a
    /// packet at a time, each with its own toggle.
    pub(super) fn buffered_stage(&mut self, target: &Target, stage: Stage) -> Result<usize, Error> {
        let packet = usize::from(target.max_packet).max(8);
        let plan = stage.plan();
        let character = channel_character(target, 0, packet, plan.inward, TYPE_CONTROL);
        let split = split_bits(target);
        if split != 0 {
            return self.split_stage(character, split, plan, packet);
        }
        let asked = asked(plan.inward, plan.length, packet);
        let size = transfer_size(asked, asked.div_ceil(packet).max(1), plan.pid)?;
        self.start_channel(CONTROL_CHANNEL, character, 0, size, plan.buffer)?;
        let interrupts = self.await_halt(CONTROL_CHANNEL)?;
        match outcome(interrupts, false) {
            Outcome::Done => Ok(self.moved(plan, asked)),
            Outcome::Failed(error) => Err(error),
            _ => Err(Error::Transaction),
        }
    }

    /// The bytes a transfer of `plan`, asking for `asked`, moved.
    fn moved(&self, plan: Plan, asked: usize) -> usize {
        if !plan.inward {
            return plan.length;
        }
        let left = (self.read_channel(CONTROL_CHANNEL, HCTSIZ) & SIZE_MASK) as usize;
        asked.saturating_sub(left).min(plan.length)
    }

    /// A control stage through a translator, a packet at a time, until it
    /// has all its bytes or an IN packet comes short: in
    /// [`TRANSFER_PATIENCE`], however many packets it has.
    fn split_stage(
        &mut self,
        character: u32,
        split: u32,
        plan: Plan,
        packet: usize,
    ) -> Result<usize, Error> {
        let deadline = self.clock.now_nanos().saturating_add(TRANSFER_PATIENCE);
        let mut done = 0;
        let mut pid = plan.pid;
        loop {
            let length = if plan.inward {
                packet
            } else {
                (plan.length - done).min(packet)
            };
            let one = Plan {
                length,
                pid,
                buffer: plan.buffer + done,
                ..plan
            };
            let moved = self.split_packet(character, split, one, deadline)?;
            done += moved;
            pid = toggled(pid);
            if done >= plan.length || (plan.inward && moved < packet) {
                return Ok(done.min(plan.length));
            }
        }
    }

    /// One control packet through a translator: its start-split, then
    /// complete-splits until it is done, or [`Error::Timeout`] past
    /// `deadline`.
    fn split_packet(
        &mut self,
        character: u32,
        split: u32,
        packet: Plan,
        deadline: u64,
    ) -> Result<usize, Error> {
        let mut complete = false;
        let mut errors = 0;
        loop {
            if self.clock.now_nanos() >= deadline {
                return Err(Error::Timeout);
            }
            // A complete-split OUT carries nothing: its data went with the
            // start.
            let bytes = if complete && !packet.inward {
                0
            } else {
                packet.length
            };
            let size = transfer_size(bytes, 1, packet.pid)?;
            let split = splitting(split, complete);
            self.start_channel(CONTROL_CHANNEL, character, split, size, packet.buffer)?;
            let interrupts = self.await_halt(CONTROL_CHANNEL)?;
            match outcome(interrupts, !complete) {
                Outcome::Done => return Ok(self.moved(packet, packet.length)),
                Outcome::Started => complete = true,
                Outcome::Again => {}
                Outcome::Restart | Outcome::Missed => complete = false,
                Outcome::Failed(Error::Transaction) if errors + 1 < SPLIT_TRIES => {
                    errors += 1;
                    complete = false;
                }
                Outcome::Failed(error) => return Err(error),
            }
        }
    }

    /// Start pipe `pipe`'s next poll, unless it has stopped or, for a
    /// split, the frame is too far on for its start-split or was polled in
    /// already: then it waits for the next service. A split is polled once
    /// a frame, as a translator's budget has it, even after a NAK.
    pub(super) fn arm_pipe(&mut self, pipe: usize, state: &mut Pipe) {
        state.phase = Phase::Idle;
        if state.halts > MAX_HALTS {
            return;
        }
        let next = self.next_frame();
        let frame = next >> 3;
        if state.split != 0 && (next & 7 > LAST_START || state.polled == Some(frame)) {
            return;
        }
        if self.begin_poll(pipe, state, next, false).is_ok() {
            state.phase = Phase::Start { frame };
            state.polled = Some(frame);
        }
    }

    /// The (micro)frame after the one the controller is in.
    pub(super) fn next_frame(&self) -> u32 {
        self.frame_now().wrapping_add(1) & COUNTER_MASK
    }

    /// Start pipe `pipe`'s channel on its one packet in (micro)frame
    /// `next`, as a complete-split if `complete`.
    fn begin_poll(
        &mut self,
        pipe: usize,
        state: &Pipe,
        next: u32,
        complete: bool,
    ) -> Result<(), Error> {
        let channel = pipe_channel(pipe);
        self.unstick(channel)?;
        let odd = if next & 1 == 0 { 0 } else { CHAR_ODD_FRAME };
        let split = splitting(state.split, complete);
        let size = transfer_size(state.length, 1, state.pid)?;
        self.start_channel(
            channel,
            state.character | odd,
            split,
            size,
            pipe_buffer(pipe, 0),
        )
    }

    /// Ask for the outcome of pipe `pipe`'s start-split in full frame
    /// `frame`.
    fn complete_split(&mut self, pipe: usize, state: &mut Pipe, frame: u32) {
        let next = self.next_frame();
        if self.begin_poll(pipe, state, next, true).is_ok() {
            state.phase = Phase::Complete { frame };
        }
    }

    /// Move pipe `pipe` on: take a report its channel brought, go on to a
    /// complete-split, or start the next poll.
    pub(super) fn step_pipe(
        &mut self,
        pipe: usize,
        state: &mut Pipe,
        receive: &mut impl FnMut(Packet),
    ) {
        let (frame, starting) = match state.phase {
            Phase::Idle => {
                self.arm_pipe(pipe, state);
                return;
            }
            Phase::Start { frame } => (frame, state.split != 0),
            Phase::Complete { frame } => (frame, false),
        };
        let channel = pipe_channel(pipe);
        let interrupts = self.read_channel(channel, HCINT);
        if interrupts & CH_HALTED == 0 {
            return;
        }
        self.write_channel(channel, HCINT, CH_ALL);
        // The buffer, after the halt that says it is filled.
        self.memory.barrier();
        state.phase = Phase::Idle;
        match outcome(interrupts, starting) {
            Outcome::Done => {
                let size = self.read_channel(channel, HCTSIZ);
                state.pid = (size >> PID_SHIFT) & PID_MASK;
                state.halts = 0;
                let left = (size & SIZE_MASK) as usize;
                receive(self.read_packet(pipe, 0, state.length.saturating_sub(left)));
            }
            // While the frame lasts; past it the translator has dropped it.
            // A NYET with no split is no answer at all.
            Outcome::Started | Outcome::Again
                if state.split != 0 && self.next_frame() >> 3 == frame =>
            {
                self.complete_split(pipe, state, frame);
            }
            Outcome::Started => {}
            Outcome::Again | Outcome::Restart | Outcome::Missed => {}
            Outcome::Failed(error) => {
                state.halts += 1;
                if error == Error::Stall {
                    // A halted endpoint, once cleared, starts at DATA0.
                    state.pid = PID_DATA0;
                }
            }
        }
        if state.phase == Phase::Idle {
            self.arm_pipe(pipe, state);
        }
    }
}
