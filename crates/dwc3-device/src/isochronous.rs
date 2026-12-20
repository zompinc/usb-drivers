//! Isochronous endpoints: a packet each service interval, never retried,
//! as a USB audio function's streams and their feedback move.
//!
//! # A ring that keeps going
//!
//! The bulk and interrupt endpoints run one transfer at a time
//! (`endpoint`). An isochronous stream cannot: a transfer that ends waits
//! for the host's next transfer-not-ready to start again, and loses
//! intervals every time. So each isochronous endpoint has a ring of
//! [`ISO_TRBS`] TRBs in its page, closed by a link TRB, and one transfer
//! runs over it for as long as the stream does, the way Linux drives every
//! DWC3 endpoint. Each TRB carries one interval's packet. The processor
//! hands TRBs over a group at a time (a cache line of four, see
//! [`crate::layout`]), with Update Transfer once the transfer runs; the
//! last TRB of each group has IOC, so the controller writes a transfer in
//! progress event as it finishes a group, and the processor takes the
//! group back.
//!
//! # Starting
//!
//! An enabled isochronous endpoint does nothing until the host asks for
//! data: the controller writes a transfer-not-ready event, once, carrying
//! the (micro)frame it happened in. Start Transfer must name a future
//! interval to begin at. As Linux's `__dwc3_gadget_start_isoc` does, the
//! frame is brought up to date from `DSTS` at high speed (the event may be
//! old by then), aligned to the interval, and tried up to five intervals
//! ahead; a frame already gone by fails with bus expiry, and after five
//! tries an End Transfer arms the event again.
//!
//! # Falling behind
//!
//! If the controller finishes a group and holds no other, or reports a
//! missed interval, the stream has run dry: the processor ends the transfer
//! and starts again at the host's next transfer-not-ready, a few intervals
//! lost. What was queued to send and handed over is dropped then; late
//! audio is worse than none. The intervals between the last group the
//! controller finished and the restart count as missed, so
//! [`Controller::iso_missed`] shows the gap, not only the intervals the
//! controller itself reports missed. A group ended part sent counts whole.
//!
//! # The program's side
//!
//! IN: [`Controller::iso_write`] queues one interval's packet, and a group
//! goes to the controller once its four packets are queued. OUT: every free
//! group is handed over to receive into, and [`Controller::iso_read`] takes
//! the packets in order, a missed interval as an empty one; a group goes
//! back once its four are read.

use usb_function::{EndpointInfo, Failed, Speed, TransferKind};

use crate::controller::{Controller, Notice};
use crate::endpoint::{Endpoint, physical};
use crate::event::{EndpointEvent, STATUS_BUS_ERROR, STATUS_MISSED_ISOC};
use crate::layout::{
    CACHE_LINE, ISO_GROUP, ISO_GROUPS, ISO_RING_BYTES, ISO_TRBS, iso_packet, iso_trb,
};
use crate::regs::{
    DEPCMD_PARAM_SHIFT, DEPCMD_STARTTRANSFER, DEPCMD_STATUS_BUS_EXPIRY, DEPCMD_UPDATETRANSFER,
    DSTS, DSTS_SOFFN_SHIFT, FRAME_NUMBER_MASK,
};
use crate::trb::{
    CSP, HWO, IOC, ISOCHRONOUS_FIRST, ISP_IMI, LINK, STATUS_MISSED_ISOC as TRB_MISSED, Trb,
};
use crate::{Clock, Dma, Error, Registers};

/// How many future intervals a start tries before it gives up until the
/// host's next transfer-not-ready: Linux's `DWC3_ISOC_MAX_RETRIES`.
const START_TRIES: u32 = 5;

/// Where a group of a ring is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Group {
    /// The processor's: IN, being filled; OUT, ready to receive into.
    Free,
    /// IN: its four packets queued, waiting to be handed over.
    Ready,
    /// The controller's.
    Owned,
    /// OUT: received, being read.
    Received,
}

/// Where a ring's one transfer is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Run {
    /// None started; `asked` once the host's transfer-not-ready came with
    /// nothing to start.
    Idle {
        /// The host is waiting.
        asked: bool,
    },
    /// Running, with this resource index.
    Started(u8),
    /// Ended with End Transfer, whose command complete event is awaited.
    Ending {
        /// The host's transfer-not-ready came meanwhile.
        asked: bool,
    },
}

/// An isochronous endpoint's ring, and the program's place in it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Ring {
    groups: [Group; ISO_GROUPS],
    /// Each TRB's packet: IN, the bytes queued; OUT, the bytes received.
    lengths: [u16; ISO_TRBS],
    /// IN: the TRB whose packet the program writes next; OUT, reads next.
    cursor: usize,
    /// The group handed over next.
    hand: usize,
    /// The oldest group the controller holds, which it finishes next.
    done: usize,
    pub(crate) run: Run,
    /// The 16-bit (micro)frame of the host's last transfer-not-ready.
    frame: u16,
    /// Intervals that went by with nothing moved.
    missed: u32,
    /// The 16-bit (micro)frame of the interval after the last one the
    /// controller finished, while the endpoint has run since it was enabled:
    /// where a restart would have carried on from without a gap.
    next: Option<u16>,
}

impl Ring {
    pub(crate) const fn new() -> Self {
        Ring {
            groups: [Group::Free; ISO_GROUPS],
            lengths: [0; ISO_TRBS],
            cursor: 0,
            hand: 0,
            done: 0,
            run: Run::Idle { asked: false },
            frame: 0,
            missed: 0,
            next: None,
        }
    }

    fn group(&self, group: usize) -> Group {
        self.groups.get(group).copied().unwrap_or(Group::Owned)
    }

    fn set_group(&mut self, group: usize, state: Group) {
        if let Some(place) = self.groups.get_mut(group) {
            *place = state;
        }
    }

    fn length(&self, index: usize) -> usize {
        usize::from(self.lengths.get(index).copied().unwrap_or(0))
    }

    fn set_length(&mut self, index: usize, length: usize) {
        if let Some(place) = self.lengths.get_mut(index) {
            *place = u16::try_from(length).unwrap_or(u16::MAX);
        }
    }

    /// How many groups the controller holds.
    fn owned(&self) -> usize {
        self.groups
            .iter()
            .filter(|&&group| group == Group::Owned)
            .count()
    }

    /// Whether the group handed over next is ready to go: IN, its packets
    /// queued; OUT, free to receive into.
    fn can_hand(&self, is_in: bool) -> bool {
        let wanted = if is_in { Group::Ready } else { Group::Free };
        self.group(self.hand) == wanted
    }

    fn asked(&self) -> bool {
        matches!(
            self.run,
            Run::Idle { asked: true } | Run::Ending { asked: true }
        )
    }
}

/// The interval of an isochronous endpoint, in the (micro)frames its
/// transfer-not-ready and `DSTS` count: `2^(bInterval - 1)`.
fn interval(info: &EndpointInfo) -> u32 {
    1 << u32::from(info.interval.clamp(1, 16) - 1)
}

impl<R: Registers, D: Dma, C: Clock> Controller<R, D, C> {
    /// The slot of the enabled isochronous endpoint with `address`, it and
    /// its information, if it goes the way `is_in` says.
    fn iso_slot(&self, address: u8, is_in: bool) -> Option<(usize, Endpoint, EndpointInfo)> {
        let slot = self.slot(address)?;
        let endpoint = self.endpoint(slot);
        let info = endpoint.info?;
        (info.kind == TransferKind::Isochronous && info.is_in() == is_in)
            .then_some((slot, endpoint, info))
    }

    /// Queue one interval's packet on the isochronous IN endpoint with
    /// `address`: whether it was taken. It is not when the ring is full,
    /// the packet is larger than the endpoint's, or the endpoint is not
    /// enabled (its interface is at alternate setting 0, say).
    ///
    /// # Errors
    ///
    /// A Start or Update Transfer that failed, with `done` true: the
    /// packet stays queued.
    pub fn iso_write(&mut self, address: u8, packet: &[u8]) -> Result<bool, Failed<bool, Error>> {
        let Some((slot, mut endpoint, info)) = self.iso_slot(address, true) else {
            return Ok(false);
        };
        let ring = &mut endpoint.ring;
        let index = ring.cursor;
        let group = index / ISO_GROUP;
        if ring.group(group) != Group::Free || packet.len() > usize::from(info.max_packet) {
            return Ok(false);
        }
        self.memory.write_bytes(iso_packet(slot, index), packet);
        ring.set_length(index, packet.len());
        ring.cursor = (index + 1) % ISO_TRBS;
        if ring.cursor.is_multiple_of(ISO_GROUP) {
            ring.set_group(group, Group::Ready);
        }
        self.set_endpoint(slot, endpoint);
        self.iso_kick(slot)
            .map_err(|error| Failed { done: true, error })?;
        Ok(true)
    }

    /// How many packets [`Controller::iso_write`] would take now on the
    /// isochronous IN endpoint with `address`.
    #[must_use]
    pub fn iso_space(&self, address: u8) -> usize {
        let Some((_, endpoint, _)) = self.iso_slot(address, true) else {
            return 0;
        };
        let ring = endpoint.ring;
        let mut index = ring.cursor;
        let mut space = 0;
        for _ in 0..ISO_GROUPS {
            if ring.group(index / ISO_GROUP) != Group::Free {
                break;
            }
            let left = ISO_GROUP - index % ISO_GROUP;
            space += left;
            index = (index + left) % ISO_TRBS;
        }
        space
    }

    /// Take the next interval's packet the isochronous OUT endpoint with
    /// `address` received into `bytes`: its length, 0 for an interval that
    /// went by with none, or `None` if no packet waits. A packet longer
    /// than `bytes` is cut to it.
    ///
    /// # Errors
    ///
    /// A Start or Update Transfer that failed, with the packet's length.
    pub fn iso_read(
        &mut self,
        address: u8,
        bytes: &mut [u8],
    ) -> Result<Option<usize>, Failed<Option<usize>, Error>> {
        let Some((slot, mut endpoint, _)) = self.iso_slot(address, false) else {
            return Ok(None);
        };
        let ring = &mut endpoint.ring;
        let index = ring.cursor;
        let group = index / ISO_GROUP;
        if ring.group(group) != Group::Received {
            return Ok(None);
        }
        let length = ring.length(index).min(bytes.len());
        let (bytes, _) = bytes.split_at_mut(length);
        self.memory.read_bytes(iso_packet(slot, index), bytes);
        ring.cursor = (index + 1) % ISO_TRBS;
        if ring.cursor.is_multiple_of(ISO_GROUP) {
            ring.set_group(group, Group::Free);
        }
        self.set_endpoint(slot, endpoint);
        self.iso_kick(slot).map_err(|error| Failed {
            done: Some(length),
            error,
        })?;
        Ok(Some(length))
    }

    /// How many intervals the isochronous endpoint with `address` has let
    /// go by with nothing moved since it was enabled.
    #[must_use]
    pub fn iso_missed(&self, address: u8) -> u32 {
        self.slot(address)
            .map_or(0, |slot| self.endpoint(slot).ring.missed)
    }

    /// Whether the isochronous endpoint with `address` has a transfer
    /// running: the host is moving its packets.
    #[must_use]
    pub fn iso_running(&self, address: u8) -> bool {
        self.slot(address)
            .is_some_and(|slot| matches!(self.endpoint(slot).ring.run, Run::Started(_)))
    }

    /// A transfer in progress or transfer-not-ready event on `number`, for
    /// an isochronous endpoint; others write neither.
    pub(crate) fn iso_event(
        &mut self,
        number: u8,
        kind: EndpointEvent,
        status: u8,
        parameter: u16,
        notice: &mut Notice,
    ) -> Result<(), Error> {
        let Some(slot) = self.slot_of_physical(number) else {
            return Ok(());
        };
        let isochronous = self
            .endpoint(slot)
            .info
            .is_some_and(|info| info.kind == TransferKind::Isochronous);
        match kind {
            _ if !isochronous => Ok(()),
            EndpointEvent::XferInProgress => self.iso_progress(slot, status, notice),
            EndpointEvent::XferNotReady => self.iso_not_ready(slot, parameter),
            _ => Ok(()),
        }
    }

    /// Write an enabled isochronous endpoint's ring afresh: no TRB the
    /// controller's, and the link back to the first.
    pub(crate) fn iso_prepare(&mut self, slot: usize) -> Result<(), Error> {
        let first = self.address(iso_trb(slot, 0))?;
        // Taken back from the controller, which may have written TRBs back
        // since the processor last read them, before a transfer ended.
        self.memory.invalidate(iso_trb(slot, 0), ISO_RING_BYTES);
        let empty = Trb {
            buffer: 0,
            size: 0,
            control: 0,
        };
        for index in 0..ISO_TRBS {
            empty.write(&mut self.memory, iso_trb(slot, index));
        }
        let link = Trb {
            buffer: first,
            size: 0,
            control: LINK | HWO,
        };
        link.write(&mut self.memory, iso_trb(slot, ISO_TRBS));
        self.memory.clean(iso_trb(slot, 0), ISO_RING_BYTES);
        Ok(())
    }

    /// Hand over what is ready, if a transfer runs, or start one if the
    /// host is waiting.
    pub(crate) fn iso_kick(&mut self, slot: usize) -> Result<(), Error> {
        let endpoint = self.endpoint(slot);
        let Some(info) = endpoint.info else {
            return Ok(());
        };
        let ring = endpoint.ring;
        if !ring.can_hand(info.is_in()) {
            return Ok(());
        }
        match ring.run {
            Run::Started(resource) => {
                let mut endpoint = endpoint;
                self.iso_hand(slot, &mut endpoint, info)?;
                self.set_endpoint(slot, endpoint);
                let command = DEPCMD_UPDATETRANSFER | (u32::from(resource) << DEPCMD_PARAM_SHIFT);
                self.command(physical(info.address), command, [0; 3])
                    .map(|_| ())
            }
            Run::Idle { asked: true } => self.iso_start(slot),
            Run::Idle { asked: false } | Run::Ending { .. } => Ok(()),
        }
    }

    /// Write the TRBs of every group ready to go and give them to the
    /// controller's side of memory: the caller starts or updates the
    /// transfer after.
    fn iso_hand(
        &mut self,
        slot: usize,
        endpoint: &mut Endpoint,
        info: EndpointInfo,
    ) -> Result<(), Error> {
        let is_in = info.is_in();
        let max_packet = usize::from(info.max_packet);
        while endpoint.ring.can_hand(is_in) {
            let group = endpoint.ring.hand;
            // The controller wrote this line back the lap before.
            self.memory
                .invalidate(iso_trb(slot, group * ISO_GROUP), CACHE_LINE);
            for index in group * ISO_GROUP..(group + 1) * ISO_GROUP {
                let packet = iso_packet(slot, index);
                let buffer = self.address(packet)?;
                let last = index % ISO_GROUP == ISO_GROUP - 1;
                let mut flags = if last { IOC | ISP_IMI } else { 0 };
                let length = if is_in {
                    let length = endpoint.ring.length(index);
                    self.memory.clean(packet, length);
                    length
                } else {
                    // An OUT TRB goes on to the next interval's whatever
                    // the packet's length, as Linux's do.
                    flags |= CSP;
                    max_packet
                };
                Trb::new(buffer, length, ISOCHRONOUS_FIRST, flags)
                    .write(&mut self.memory, iso_trb(slot, index));
            }
            self.memory
                .clean(iso_trb(slot, group * ISO_GROUP), CACHE_LINE);
            endpoint.ring.set_group(group, Group::Owned);
            endpoint.ring.hand = (group + 1) % ISO_GROUPS;
        }
        Ok(())
    }

    /// Start the ring's transfer at a future interval: what is ready is
    /// handed over first.
    fn iso_start(&mut self, slot: usize) -> Result<(), Error> {
        let mut endpoint = self.endpoint(slot);
        let Some(info) = endpoint.info else {
            return Ok(());
        };
        let first = iso_trb(slot, endpoint.ring.hand * ISO_GROUP);
        self.iso_hand(slot, &mut endpoint, info)?;
        let address = self.address(first)?;
        let step = interval(&info);
        let mut frame = u32::from(endpoint.ring.frame);
        if self.speed() == Some(Speed::High) {
            // The event's frame may be old: take the current one from DSTS,
            // keeping the event's top two bits, carried if DSTS wrapped.
            let now = (self.load(DSTS) >> DSTS_SOFFN_SHIFT) & FRAME_NUMBER_MASK;
            let wrapped = now < frame & FRAME_NUMBER_MASK;
            frame = (frame & !FRAME_NUMBER_MASK) | now;
            if wrapped {
                frame += FRAME_NUMBER_MASK + 1;
            }
        }
        let number = physical(info.address);
        let mut resource = 0;
        for attempt in 1..=START_TRIES {
            // At least half a millisecond ahead, as Linux gives the
            // controller to schedule in.
            let ahead = attempt + 3u32.saturating_sub(u32::from(info.interval));
            let start = (frame + step * ahead) & !(step - 1) & 0xFFFF;
            let command = DEPCMD_STARTTRANSFER | (start << DEPCMD_PARAM_SHIFT);
            let parameters = [(address >> 32) as u32, address as u32, 0];
            let (status, ended) = self.command_status(number, command, parameters)?;
            resource = ((ended >> DEPCMD_PARAM_SHIFT) & 0x7F) as u8;
            if status == 0 {
                let ring = &mut endpoint.ring;
                if let Some(next) = ring.next {
                    // The intervals from where the last run stopped to this
                    // start went by with nothing moved. Frames count modulo
                    // 2^16, so a gap of more than that is undercounted.
                    let gap = (start.wrapping_sub(u32::from(next)) & 0xFFFF) / step;
                    ring.missed = ring.missed.saturating_add(gap);
                }
                ring.next = Some(start as u16);
                ring.run = Run::Started(resource);
                self.set_endpoint(slot, endpoint);
                return Ok(());
            }
            if status != DEPCMD_STATUS_BUS_EXPIRY {
                self.set_endpoint(slot, endpoint);
                return Err(Error::Command {
                    physical: number,
                    command: DEPCMD_STARTTRANSFER as u8,
                    status: Some(status),
                });
            }
        }
        // Every frame tried had gone by: end, so the controller writes a
        // new transfer-not-ready.
        endpoint.ring.run = Run::Ending { asked: false };
        self.set_endpoint(slot, endpoint);
        self.end_transfer(number, resource)
    }

    /// A transfer-not-ready on the isochronous endpoint in `slot`: the host
    /// wants packets, at the (micro)frame given.
    pub(crate) fn iso_not_ready(&mut self, slot: usize, frame: u16) -> Result<(), Error> {
        let mut endpoint = self.endpoint(slot);
        endpoint.ring.frame = frame;
        endpoint.ring.run = match endpoint.ring.run {
            Run::Idle { .. } => Run::Idle { asked: true },
            Run::Ending { .. } => Run::Ending { asked: true },
            started @ Run::Started(_) => started,
        };
        self.set_endpoint(slot, endpoint);
        self.iso_kick(slot)
    }

    /// A transfer in progress on the isochronous endpoint in `slot`: the
    /// controller finished its oldest group. Take it back, and hand over
    /// more, or end the transfer if the stream ran dry.
    pub(crate) fn iso_progress(
        &mut self,
        slot: usize,
        status: u8,
        notice: &mut Notice,
    ) -> Result<(), Error> {
        let mut endpoint = self.endpoint(slot);
        let (Some(info), Run::Started(resource)) = (endpoint.info, endpoint.ring.run) else {
            return Ok(());
        };
        let group = endpoint.ring.done;
        if endpoint.ring.group(group) != Group::Owned {
            return Ok(());
        }
        let first = group * ISO_GROUP;
        self.memory.invalidate(iso_trb(slot, first), CACHE_LINE);
        let mut missed = 0;
        for index in first..first + ISO_GROUP {
            let trb = Trb::read(&self.memory, iso_trb(slot, index));
            let late = trb.status() == TRB_MISSED;
            missed += u32::from(late);
            if !info.is_in() {
                let length = if late {
                    0
                } else {
                    usize::from(info.max_packet).saturating_sub(trb.remaining())
                };
                self.memory.invalidate(iso_packet(slot, index), length);
                endpoint.ring.set_length(index, length);
            }
        }
        let ring = &mut endpoint.ring;
        ring.missed = ring.missed.saturating_add(missed);
        ring.set_group(
            group,
            if info.is_in() {
                Group::Free
            } else {
                Group::Received
            },
        );
        ring.done = (group + 1) % ISO_GROUPS;
        let step = interval(&info) * ISO_GROUP as u32;
        ring.next = ring
            .next
            .map(|next| (u32::from(next).wrapping_add(step) & 0xFFFF) as u16);
        if info.is_in() {
            notice.sent = true;
        } else {
            notice.received = true;
        }
        if status & STATUS_MISSED_ISOC != 0 && missed == 0 {
            ring.missed = ring.missed.saturating_add(1);
        }
        let dry = ring.owned() == 0 || status & (STATUS_MISSED_ISOC | STATUS_BUS_ERROR) != 0;
        if dry {
            ring.run = Run::Ending { asked: false };
            self.set_endpoint(slot, endpoint);
            return self.end_transfer(physical(info.address), resource);
        }
        self.set_endpoint(slot, endpoint);
        self.iso_kick(slot)
    }

    /// The End Transfer of the isochronous endpoint in `slot` finished:
    /// the controller holds none of the ring. Take every TRB back, drop
    /// what was handed over and not sent, and start again if the host
    /// asked meanwhile.
    pub(crate) fn iso_ended(&mut self, slot: usize) -> Result<(), Error> {
        let mut endpoint = self.endpoint(slot);
        let Some(info) = endpoint.info else {
            return Ok(());
        };
        let asked = endpoint.ring.asked();
        self.iso_prepare(slot)?;
        let ring = &mut endpoint.ring;
        for group in 0..ISO_GROUPS {
            if ring.group(group) == Group::Owned {
                ring.set_group(group, Group::Free);
            }
        }
        if info.is_in() {
            ring.done = ring.hand;
        } else {
            ring.hand = ring.done;
        }
        ring.run = Run::Idle { asked };
        self.set_endpoint(slot, endpoint);
        self.iso_kick(slot)
    }
}
