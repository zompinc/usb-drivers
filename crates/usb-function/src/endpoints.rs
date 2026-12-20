//! A controller's endpoints, as a class moves data through them.
//!
//! [`Function`](crate::Function) is the control side: what a controller
//! asks a function. [`Endpoints`] is the data side: what a class asks the
//! controller, so that a class (a serial port, MTP, audio) is written once
//! for any controller. `dwc3-device`'s controller is one; an adapter over
//! another stack's driver, with its own buffers, can be another.
//!
//! Every method returns at once: what was taken or received, 0 or `None`
//! when nothing was, and `false` when a packet does not fit now. A caller
//! polls again later; nothing here waits.
//!
//! # Transfers
//!
//! Classes rely on where a bulk transfer ends, so an implementation keeps
//! to this:
//!
//! - What [`Endpoints::write`] takes while nothing is pending goes to the
//!   host as one transfer, ended by a short packet or, when it is a whole
//!   number of packets, by a zero-length packet, unless
//!   [`Endpoints::set_zero_length_packets`] turned those off. A host that
//!   reads a message a part at a time (adb, MTP's data phase) sees the
//!   transfer's end where the class meant it.
//! - [`Endpoints::read`] is a byte stream: packet and transfer boundaries
//!   are not kept, and what does not fit `bytes` waits for the next read.
//! - Isochronous packets keep their boundaries: one per interval.
//!
//! # Failures
//!
//! A controller can fail after data has moved: a write's bytes queued, a
//! read's bytes taken, when it then fails to start the next transfer. The
//! error then carries what moved ([`Failed::done`]), which stays moved: a
//! class that counted it as nothing would send the bytes again or lose
//! them. [`done`] takes the count either way.

/// A failure the controller reported after `done` had moved.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Failed<T, E> {
    /// What moved before the failure, as the call would have returned it.
    pub done: T,
    /// What failed.
    pub error: E,
}

/// What moved, whether or not the controller then failed: for a class that
/// carries on and lets the next call try again.
pub fn done<T, E>(result: Result<T, Failed<T, E>>) -> T {
    result.unwrap_or_else(|failed| failed.done)
}

/// The data side of a controller's endpoints, by endpoint address (bit 7
/// set for IN).
pub trait Endpoints {
    /// A failure the controller reports.
    type Error;

    /// Queue `bytes` on the bulk or interrupt IN endpoint `address`: how
    /// many were taken, fewer when its buffer is full and 0 when the
    /// endpoint is not enabled. Taken while nothing is pending, they go as
    /// one transfer (see the module's docs).
    ///
    /// # Errors
    ///
    /// The controller failed to start the transfer, with what it took.
    fn write(&mut self, address: u8, bytes: &[u8]) -> Result<usize, Failed<usize, Self::Error>>;

    /// Take what the bulk or interrupt OUT endpoint `address` has received
    /// into `bytes`: how many, 0 if nothing waits. A byte stream: what does
    /// not fit waits for the next read.
    ///
    /// # Errors
    ///
    /// The controller failed to start the next transfer, with what was
    /// taken.
    fn read(&mut self, address: u8, bytes: &mut [u8]) -> Result<usize, Failed<usize, Self::Error>>;

    /// How many bytes wait to go on the IN endpoint `address`.
    fn pending(&self, address: u8) -> usize;

    /// Whether a bulk transfer on the IN endpoint `address` that is a whole
    /// number of packets ends with a zero-length packet, as it does unless
    /// told otherwise. A host that reads exactly the length it expects
    /// wants none; one that reads what comes needs it to see the end.
    fn set_zero_length_packets(&mut self, address: u8, on: bool);

    /// Queue one interval's packet on the isochronous IN endpoint
    /// `address`: whether it was taken. It is not when the queue is full,
    /// the packet is larger than the endpoint's, or the endpoint is not
    /// enabled.
    ///
    /// # Errors
    ///
    /// The controller failed to start the transfer, with what it took.
    fn iso_write(&mut self, address: u8, packet: &[u8]) -> Result<bool, Failed<bool, Self::Error>>;

    /// How many packets [`Endpoints::iso_write`] would take now on the
    /// isochronous IN endpoint `address`.
    fn iso_space(&self, address: u8) -> usize;

    /// Take the next interval's packet the isochronous OUT endpoint
    /// `address` received into `bytes`: its length, 0 for an interval that
    /// went by with none, or `None` if no packet waits. A packet longer
    /// than `bytes` is cut to it.
    ///
    /// # Errors
    ///
    /// The controller failed to start the next transfer, with what was
    /// taken.
    fn iso_read(
        &mut self,
        address: u8,
        bytes: &mut [u8],
    ) -> Result<Option<usize>, Failed<Option<usize>, Self::Error>>;
}
