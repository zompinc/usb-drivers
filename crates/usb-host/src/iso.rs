//! What every controller's isochronous endpoints keep alike: the IN
//! packets waiting for the reader, the buffers packets move through, and
//! the (micro)frame the next packet is due in.

/// IN packets read and not yet taken, oldest first: where each one is and
/// how long it is. When every place is taken the oldest goes: late audio
/// is worse than none.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Held<const N: usize> {
    entries: [(u16, u16); N],
    head: usize,
    len: usize,
    /// The most kept, at most `N`.
    limit: usize,
}

impl<const N: usize> Held<N> {
    pub(crate) const fn new() -> Self {
        const { assert!(N > 0 && N <= 1 << 16, "a place each, counted in 16 bits") };
        Self {
            entries: [(0, 0); N],
            head: 0,
            len: 0,
            limit: N,
        }
    }

    /// Keeping at most `limit` packets, and never more than `N`.
    pub(crate) const fn with_limit(limit: usize) -> Self {
        let mut held = Self::new();
        held.limit = if limit < N { limit } else { N };
        held
    }

    /// Keep the packet at `at`, of `len` bytes: where the oldest was, if it
    /// was dropped to make room.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "places and packets are counted in 16 bits"
    )]
    pub(crate) fn push(&mut self, at: usize, len: usize) -> Option<usize> {
        let dropped = if self.len >= self.limit {
            self.pop().map(|(at, _)| at)
        } else {
            None
        };
        if let Some(entry) = self.entries.get_mut((self.head + self.len) % N) {
            *entry = (at as u16, len as u16);
            self.len += 1;
        }
        dropped
    }

    /// The oldest packet, no longer held: where it is and its length.
    pub(crate) fn pop(&mut self) -> Option<(usize, usize)> {
        if self.len == 0 {
            return None;
        }
        let (at, len) = *self.entries.get(self.head)?;
        self.head = (self.head + 1) % N;
        self.len -= 1;
        Some((usize::from(at), usize::from(len)))
    }
}

/// What an isochronous endpoint has queued on the controller, oldest
/// first, as each controller keeps a packet (`Q`); how many it may queue;
/// and the intervals it lost.
#[cfg(any(feature = "ehci", feature = "dwc2"))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Stream<Q, const N: usize> {
    pub(crate) inward: bool,
    /// Packets that may be queued at once, at most `N`.
    capacity: usize,
    packets: [Q; N],
    oldest: usize,
    len: usize,
    missed: u32,
}

#[cfg(any(feature = "ehci", feature = "dwc2"))]
impl<Q: Copy + Default, const N: usize> Stream<Q, N> {
    pub(crate) fn new(inward: bool, capacity: usize) -> Self {
        Self {
            inward,
            capacity: capacity.min(N),
            packets: [Q::default(); N],
            oldest: 0,
            len: 0,
            missed: 0,
        }
    }

    /// Packets queued.
    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    #[cfg(feature = "dwc2")]
    pub(crate) const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Whether another packet may be queued.
    pub(crate) const fn has_room(&self) -> bool {
        self.len < self.capacity
    }

    /// The oldest packet queued.
    pub(crate) fn oldest(&self) -> Option<Q> {
        if self.len == 0 {
            return None;
        }
        self.packets.get(self.oldest).copied()
    }

    /// The oldest packet, no longer queued.
    pub(crate) const fn pop(&mut self) {
        if self.len > 0 {
            self.oldest = (self.oldest + 1) % N;
            self.len -= 1;
        }
    }

    /// Queue `packet` after the newest.
    pub(crate) fn push(&mut self, packet: Q) {
        if let Some(place) = self.packets.get_mut((self.oldest + self.len) % N) {
            *place = packet;
            self.len += 1;
        }
    }

    /// One interval lost.
    pub(crate) const fn miss(&mut self) {
        self.missed = self.missed.saturating_add(1);
    }

    pub(crate) const fn missed(&self) -> u32 {
        self.missed
    }

    /// How many packets an OUT endpoint may still queue; none for IN.
    pub(crate) const fn room(&self) -> usize {
        if self.inward {
            0
        } else {
            self.capacity.saturating_sub(self.len)
        }
    }

    /// Packets an OUT endpoint has queued and not sent; none for IN.
    pub(crate) const fn queued_out(&self) -> usize {
        if self.inward { 0 } else { self.len }
    }
}

/// Which of `32 * WORDS` buffers are in use, a bit each, so a buffer is
/// never in two places.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Buffers<const WORDS: usize> {
    used: [u32; WORDS],
}

impl<const WORDS: usize> Buffers<WORDS> {
    #[cfg(any(feature = "ohci", feature = "ehci"))]
    pub(crate) const fn new() -> Self {
        Self { used: [0; WORDS] }
    }

    /// Only the first `count` buffers, all free; the rest are never
    /// handed out.
    pub(crate) fn first(count: usize) -> Self {
        let mut used = [u32::MAX; WORDS];
        for (word, bits) in used.iter_mut().enumerate() {
            let free = count.saturating_sub(word * 32).min(32);
            *bits = u32::MAX.checked_shl(free as u32).unwrap_or(0);
        }
        Self { used }
    }

    /// A free buffer, taken.
    pub(crate) fn take(&mut self) -> Option<usize> {
        self.used
            .iter_mut()
            .enumerate()
            .find(|(_, bits)| **bits != u32::MAX)
            .map(|(word, bits)| {
                let bit = (!*bits).trailing_zeros();
                *bits |= 1 << bit;
                word * 32 + bit as usize
            })
    }

    /// Buffer `slot`, free again.
    pub(crate) fn give(&mut self, slot: usize) {
        if let Some(bits) = self.used.get_mut(slot / 32) {
            *bits &= !(1 << (slot % 32));
        }
    }
}

#[cfg(any(feature = "ohci", feature = "ehci", feature = "dwc2"))]
/// When an endpoint's packets are due, in the (micro)frames of a
/// controller's counter, which comes round every `2^bits` of them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Schedule {
    /// (Micro)frames from one packet to the next.
    step: u32,
    mask: u32,
    /// The (micro)frame the next packet is due in, once one was placed.
    next: Option<u32>,
}

#[cfg(any(feature = "ohci", feature = "ehci", feature = "dwc2"))]
impl Schedule {
    /// A packet every `step` (micro)frames. The packets an endpoint may
    /// queue must span less than half the counter, or one due far ahead
    /// could not be told from one long gone.
    pub(crate) const fn new(step: u32, bits: u32) -> Self {
        Self {
            step,
            mask: (1 << bits) - 1,
            next: None,
        }
    }

    /// The (micro)frame the next packet goes in, after the `queued` ones
    /// before it, when `soonest` is the first the controller can still
    /// take; and whether intervals went by unused. The one due is kept
    /// only while it is no further ahead of `soonest` than the packets
    /// queued reach: otherwise the queue ran dry, fell behind or sat idle
    /// (perhaps until the counter came round), and starts again at
    /// `soonest`.
    pub(crate) fn place(&mut self, soonest: u32, queued: usize) -> (u32, bool) {
        let soonest = soonest & self.mask;
        // The next one due is an interval past the newest queued, so as
        // much as `queued + 1` intervals past the oldest.
        let intervals = u32::try_from(queued + 1).unwrap_or(u32::MAX);
        let reach = self.step.saturating_mul(intervals);
        let (at, missed) = match self.next {
            Some(due) if due.wrapping_sub(soonest) & self.mask <= reach => (due, false),
            Some(_) => (soonest, true),
            None => (soonest, false),
        };
        self.next = Some(at.wrapping_add(self.step) & self.mask);
        (at, missed)
    }

    /// For a queue that ran dry: forget the (micro)frame due once
    /// `soonest` is past it, and say whether it was.
    #[cfg(any(feature = "ehci", feature = "dwc2"))]
    pub(crate) fn lapse(&mut self, soonest: u32) -> bool {
        let soonest = soonest & self.mask;
        let lapsed = self
            .next
            .is_some_and(|due| due.wrapping_sub(soonest) & self.mask > self.step);
        if lapsed {
            self.next = None;
        }
        lapsed
    }
}

/// Whether (micro)frame `at` went by at least `by` of them ago, on a
/// counter that comes round at `mask + 1`, when nothing is ever queued
/// more than `furthest` ahead: one that far ahead or less is to come,
/// and one further is left from before the counter came round.
#[cfg(any(feature = "ehci", feature = "dwc2"))]
pub(crate) const fn gone_by(now: u32, at: u32, by: u32, mask: u32, furthest: u32) -> bool {
    let ahead = at.wrapping_sub(now) & mask;
    let behind = now.wrapping_sub(at) & mask;
    behind >= by && !(ahead > 0 && ahead <= furthest)
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    #[cfg(any(feature = "ohci", feature = "ehci"))]
    use super::Schedule;
    use super::{Buffers, Held};

    #[test]
    fn the_oldest_held_packet_makes_room() {
        let mut held = Held::<2>::new();
        assert_eq!(held.push(5, 10), None);
        assert_eq!(held.push(6, 11), None);
        assert_eq!(held.push(7, 12), Some(5));
        assert_eq!(held.pop(), Some((6, 11)));
        assert_eq!(held.pop(), Some((7, 12)));
        assert_eq!(held.pop(), None);
    }

    #[test]
    fn held_packets_past_the_limit_drop_the_oldest() {
        let mut held = Held::<4>::with_limit(2);
        assert_eq!(held.push(1, 10), None);
        assert_eq!(held.push(2, 10), None);
        assert_eq!(held.push(3, 10), Some(1));
        assert_eq!(Held::<2>::with_limit(9).push(1, 1), None, "at most N");
    }

    #[test]
    fn only_the_first_buffers_are_handed_out() {
        let mut buffers = Buffers::<2>::first(33);
        let taken: Vec<usize> = (0..64).filter_map(|_| buffers.take()).collect();
        assert_eq!(taken, (0..33).collect::<Vec<_>>());
        assert_eq!(
            Buffers::<1>::first(64).take(),
            Some(0),
            "past the end is all"
        );
    }

    #[cfg(any(feature = "ohci", feature = "ehci"))]
    #[test]
    fn buffers_are_taken_once_until_given_back() {
        let mut buffers = Buffers::<2>::new();
        let taken: Vec<usize> = (0..64).filter_map(|_| buffers.take()).collect();
        assert_eq!(taken, (0..64).collect::<Vec<_>>());
        assert_eq!(buffers.take(), None);
        buffers.give(40);
        assert_eq!(buffers.take(), Some(40));
    }

    #[cfg(any(feature = "ohci", feature = "ehci"))]
    #[test]
    #[cfg(feature = "ehci")]
    fn a_schedule_that_ran_dry_lapses_once_soonest_is_past_it() {
        let mut schedule = Schedule::new(1, 14);
        assert_eq!(schedule.place(100, 0), (100, false));
        assert!(!schedule.lapse(101), "due now");
        assert!(schedule.lapse(110), "gone by");
        assert!(!schedule.lapse(110), "once");
        assert_eq!(schedule.place(120, 0), (120, false), "counted already");
    }

    #[test]
    fn a_schedule_keeps_its_place_only_within_reach() {
        let mut schedule = Schedule::new(8, 11);
        assert_eq!(schedule.place(100, 0), (100, false));
        assert_eq!(schedule.place(100, 1), (108, false), "the next one due");
        assert_eq!(schedule.place(200, 2), (200, true), "fell behind");
        assert_eq!(schedule.place(150, 0), (150, true), "far ahead: idle");
        assert_eq!(schedule.place(2040, 1), (2040, true));
        assert_eq!(schedule.place(2045, 1), (0, false), "round the counter");
    }
}
