//! A ring of bytes: a bulk endpoint's stream, or an isochronous
//! endpoint's packets, each behind a two-byte length.

/// Bytes in the order they were pushed, `B` at most.
#[derive(Debug)]
pub(crate) struct Ring<const B: usize> {
    bytes: [u8; B],
    /// Where the oldest byte is.
    start: usize,
    /// How many bytes are held.
    fill: usize,
}

/// The length that goes before each isochronous packet.
const LENGTH: usize = 2;

impl<const B: usize> Ring<B> {
    pub(crate) const fn new() -> Self {
        Self {
            bytes: [0; B],
            start: 0,
            fill: 0,
        }
    }

    pub(crate) const fn len(&self) -> usize {
        self.fill
    }

    pub(crate) const fn free(&self) -> usize {
        B - self.fill
    }

    pub(crate) const fn clear(&mut self) {
        self.start = 0;
        self.fill = 0;
    }

    /// Push as much of `bytes` as fits: how many.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> usize {
        // An empty ring starts again at its beginning, so what is pushed
        // into it stays in one piece.
        if self.fill == 0 {
            self.start = 0;
        }
        let taken = bytes.len().min(self.free());
        let (bytes, _) = bytes.split_at(taken);
        let at = (self.start + self.fill) % B.max(1);
        let (head, tail) = bytes.split_at(taken.min(B - at));
        copy(self.bytes.get_mut(at..at + head.len()), head);
        copy(self.bytes.get_mut(..tail.len()), tail);
        self.fill += taken;
        taken
    }

    /// Take the oldest bytes into `bytes`: how many.
    pub(crate) fn pop(&mut self, bytes: &mut [u8]) -> usize {
        let count = self.peek(bytes);
        self.skip(count);
        count
    }

    /// Copy the oldest bytes into `bytes` without taking them: how many.
    fn peek(&self, bytes: &mut [u8]) -> usize {
        let count = bytes.len().min(self.fill);
        let (bytes, _) = bytes.split_at_mut(count);
        let (head, tail) = bytes.split_at_mut(count.min(B - self.start));
        copy_out(head, self.bytes.get(self.start..self.start + head.len()));
        copy_out(tail, self.bytes.get(..tail.len()));
        count
    }

    fn skip(&mut self, count: usize) {
        let count = count.min(self.fill);
        self.start = (self.start + count) % B.max(1);
        self.fill -= count;
    }

    /// How many packets of `size` bytes [`Ring::push_packet`] would take.
    pub(crate) const fn packet_space(&self, size: usize) -> usize {
        self.free() / (size + LENGTH)
    }

    /// Push `packet` whole, behind its length: whether it fit.
    pub(crate) fn push_packet(&mut self, packet: &[u8]) -> bool {
        let Ok(length) = u16::try_from(packet.len()) else {
            return false;
        };
        if packet.len() + LENGTH > self.free() {
            return false;
        }
        let _length = self.push(&length.to_le_bytes());
        let _packet = self.push(packet);
        true
    }

    /// Take the oldest packet into `bytes`, cut to it: its length, or
    /// `None` when none waits.
    pub(crate) fn pop_packet(&mut self, bytes: &mut [u8]) -> Option<usize> {
        let mut length = [0; LENGTH];
        if self.peek(&mut length) < LENGTH {
            return None;
        }
        self.skip(LENGTH);
        let length = usize::from(u16::from_le_bytes(length));
        let (bytes, _) = bytes.split_at_mut(length.min(bytes.len()));
        let copied = self.pop(bytes);
        self.skip(length - copied);
        Some(copied)
    }
}

/// Copy `from` into `to`, which a caller has cut to the same length.
fn copy(to: Option<&mut [u8]>, from: &[u8]) {
    if let Some(to) = to {
        to.copy_from_slice(from);
    }
}

fn copy_out(to: &mut [u8], from: Option<&[u8]>) {
    if let Some(from) = from {
        to.copy_from_slice(from);
    }
}

#[cfg(test)]
mod tests {
    use super::Ring;

    #[test]
    fn bytes_come_out_in_order_across_the_end() {
        let mut ring = Ring::<8>::new();
        assert_eq!(ring.push(&[1, 2, 3, 4, 5, 6]), 6);
        let mut out = [0; 4];
        assert_eq!(ring.pop(&mut out), 4);
        assert_eq!(out, [1, 2, 3, 4]);
        assert_eq!(ring.push(&[7, 8, 9, 10, 11, 12, 13]), 6, "only 6 are free");
        let mut out = [0; 8];
        assert_eq!(ring.pop(&mut out), 8);
        assert_eq!(out, [5, 6, 7, 8, 9, 10, 11, 12]);
        assert_eq!(ring.len(), 0);
    }

    #[test]
    fn packets_keep_their_lengths_and_a_long_one_is_cut() {
        let mut ring = Ring::<16>::new();
        assert!(ring.push_packet(&[1, 2, 3]), "first packet fits");
        assert!(ring.push_packet(&[]), "an empty packet fits");
        assert!(ring.push_packet(&[4, 5, 6, 7]), "third packet fits");
        assert!(!ring.push_packet(&[0; 4]), "a fourth does not");
        let mut out = [0; 2];
        assert_eq!(ring.pop_packet(&mut out), Some(2));
        assert_eq!(out, [1, 2]);
        assert_eq!(ring.pop_packet(&mut out), Some(0));
        let mut out = [0; 8];
        assert_eq!(ring.pop_packet(&mut out), Some(4));
        assert_eq!(out[..4], [4, 5, 6, 7]);
        assert_eq!(ring.pop_packet(&mut out), None);
    }
}
