//! Where everything the controller reads or writes lives in the DMA area.
//!
//! Nine pages, [`AREA_BYTES`]. Nothing crosses a page, so a pin that gives
//! the area a page at a time, wherever each page is, is all the controller
//! needs:
//!
//! * page 0: the event buffer, one page, which the controller writes and
//!   the processor only reads;
//! * page 1: the TRBs. Endpoint 0's two in one cache line, then each other
//!   endpoint's two in a line of its own: the controller writes a TRB back
//!   when it finishes one, and a line the processor was writing for another
//!   endpoint at the time would, written back from the cache, undo it;
//! * page 2: the SETUP packet, in a line of its own because the controller
//!   writes it while the processor may be writing the data buffer, and
//!   endpoint 0's data buffer;
//! * pages 3 to 8: a page for each of [`MAX_ENDPOINTS`] other endpoints --
//!   a ring of bytes waiting to go for an IN endpoint, the packet being
//!   received for an OUT one. An isochronous endpoint keeps its own ring of
//!   TRBs in its page instead, then a slot for each TRB's packet:
//!   [`ISO_TRBS`] TRBs in groups of four, one cache line each, then the
//!   link TRB back to the first in a line of its own, then the slots.
//!
//! # An isochronous ring, a line at a time
//!
//! The controller writes each TRB back as it finishes it, while the
//! processor fills the TRBs it has finished earlier. Were they in one
//! cache line, the processor's clean of its own TRB would write back its
//! stale copy of the controller's, and undo it. So the processor fills and
//! hands over whole lines, four TRBs a time, and only lines the controller
//! holds no TRB of.

use crate::trb::TRB_BYTES;

/// A page.
pub const PAGE: usize = 4096;
/// The processor's cache line, for the Cortex-A55, A76 and X1 alike. Every
/// piece the controller writes starts on one and fills whole ones.
pub const CACHE_LINE: usize = 64;
/// How many endpoints besides endpoint 0 there are places for: the serial
/// port's three and adb's two, and one to spare.
pub const MAX_ENDPOINTS: usize = 6;

/// The event buffer.
pub const EVENTS: usize = 0;
/// Its size: `GEVNTSIZ`.
pub const EVENT_BYTES: usize = PAGE;

/// Endpoint 0's TRBs: the one a stage uses, and the zero-length packet
/// after an IN data stage that needs one.
pub const EP0_TRBS: usize = PAGE;
/// Each other endpoint's TRBs: data, and a zero-length packet.
#[must_use]
pub const fn endpoint_trbs(slot: usize) -> usize {
    PAGE + CACHE_LINE * (1 + slot)
}
/// The TRBs each endpoint has.
pub const TRBS_PER_ENDPOINT: usize = 2;
/// Their bytes.
pub const ENDPOINT_TRB_BYTES: usize = TRBS_PER_ENDPOINT * TRB_BYTES;

/// The SETUP packet's eight bytes.
pub const SETUP: usize = 2 * PAGE;
/// Endpoint 0's data stage buffer.
pub const EP0_DATA: usize = SETUP + CACHE_LINE;
/// Its size: the largest data stage, a multiple of every control packet
/// size, 64 and 512.
pub const EP0_BYTES: usize = 512;

/// Each other endpoint's buffer.
#[must_use]
pub const fn endpoint_buffer(slot: usize) -> usize {
    (3 + slot) * PAGE
}
/// Its size.
pub const ENDPOINT_BYTES: usize = PAGE;

/// The area.
pub const AREA_BYTES: usize = endpoint_buffer(MAX_ENDPOINTS);

/// An isochronous ring's TRBs that carry packets: one per service
/// interval, so twelve milliseconds of audio at an interval of one.
pub const ISO_TRBS: usize = 12;
/// The TRBs in a group, which is a cache line of them.
pub const ISO_GROUP: usize = CACHE_LINE / TRB_BYTES;
/// The groups in a ring.
pub const ISO_GROUPS: usize = ISO_TRBS / ISO_GROUP;
/// An isochronous endpoint's TRB `index`, of `0..=ISO_TRBS`: the last is
/// the link.
#[must_use]
pub const fn iso_trb(slot: usize, index: usize) -> usize {
    endpoint_buffer(slot) + index * TRB_BYTES
}
/// The bytes of a ring's TRBs, the link's line included.
pub const ISO_RING_BYTES: usize = (ISO_GROUPS + 1) * CACHE_LINE;
/// The most a packet of an isochronous endpoint here may be: what a slot
/// holds. High-speed isochronous packets go up to 1024 bytes, but a
/// millisecond of 48 kHz stereo at 24 bits is 288, and the slots of
/// twelve such fill the page.
pub const ISO_PACKET_BYTES: usize = 320;
/// Where the packet of TRB `index` goes.
#[must_use]
pub const fn iso_packet(slot: usize, index: usize) -> usize {
    endpoint_buffer(slot) + ISO_RING_BYTES + index * ISO_PACKET_BYTES
}

const _: () = assert!(
    TRBS_PER_ENDPOINT * TRB_BYTES <= CACHE_LINE,
    "an endpoint's TRBs fit its line"
);
const _: () = assert!(
    endpoint_trbs(MAX_ENDPOINTS) <= 2 * PAGE,
    "the TRBs fit page 1"
);
const _: () = assert!(EP0_DATA + EP0_BYTES <= 3 * PAGE, "endpoint 0 fits page 2");
const _: () = assert!(
    ISO_TRBS.is_multiple_of(ISO_GROUP) && ISO_PACKET_BYTES.is_multiple_of(CACHE_LINE),
    "an isochronous ring is whole groups, and its slots whole lines"
);
const _: () = assert!(
    ISO_RING_BYTES + ISO_TRBS * ISO_PACKET_BYTES <= ENDPOINT_BYTES,
    "an isochronous ring and its slots fit the endpoint's page"
);
