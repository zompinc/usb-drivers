//! `FXSP`: a native service unit's declared ports, as the kernel says them to `netd`
//! (`docs/microkernel/NATIVE-SERVICES-NET.md` §2, ledger 11596 P1). The kernel writes one,
//! read from the description's `net` link, as the first message of the pair it makes for the
//! unit, its attested sender the kernel; `netd` takes its steering table from these alone.
//!
//! ```text
//! 0   magic "FXSP"        4   version u16 = 1    6   row u16 (the unit's row index)
//! 8   tcp_count u8 <= 16  9   udp_count u8 <= 16 10  range_count u8 <= 4   11  reserved u8 = 0
//! 12  tcp[16] u16         44  udp[16] u16        76  ranges[4] {protocol u8, reserved u8, first u16, last u16}
//! 100 reserved, zero, to 112
//! ```
//!
//! Bytes 8 to 100 are, byte for byte, a `net` link's payload in the partitions description
//! (`ferrix-partition-desc`), which bounds them the same way.

/// The message's first four bytes.
pub const MAGIC: [u8; 4] = *b"FXSP";
/// The one version.
pub const VERSION: u16 = 1;
/// Bytes of the message.
pub const BYTES: usize = 112;
/// Where the ports start: what a `net` link's payload is, from here.
pub const PORTS_AT: usize = 8;
/// Bytes of the ports: counts, TCP, UDP, ranges.
pub const PORTS_BYTES: usize = 92;
/// The most TCP, or UDP, ports.
pub const MOST_PORTS: usize = 16;
/// The most ranges.
pub const MOST_RANGES: usize = 4;
/// TCP's protocol number in a range.
pub const TCP: u8 = 6;
/// UDP's.
pub const UDP: u8 = 17;

/// The most ends `devmgr` keeps for `netd` past the first partition's cores: further
/// partitions' and units' together. The one source (ledger 11750 A2) of the kernel's refusal
/// of an eighth (`boot_authority`), `devmgr`'s slots for them (`FURTHER_MOST`) and `netd`'s
/// switch ports, which are one more, the first partition's (`ferrix-netswitch`'s
/// `MAX_PORTS`).
pub const NETD_FURTHER_ENDS: usize = 7;

/// The kernel's word to `devmgr` with the further ends (`PARTS`, then how many of them,
/// from the first, are partitions' cores; the rest are units' network ends), and the bytes
/// it takes (F-147).
pub const FURTHER_ENDS_MAGIC: [u8; 5] = *b"PARTS";
/// Bytes of that word.
pub const FURTHER_ENDS_BYTES: usize = 8;
/// `devmgr`'s word to `netd` with a further partition's cores.
pub const FURTHER_PARTITION: [u8; 8] = *b"PART    ";
/// `devmgr`'s word to `netd` with a unit's network end: a unit's, never a partition's,
/// served only with the kernel's `FXSP` (F-147).
pub const FURTHER_UNIT: [u8; 8] = *b"UNIT    ";

/// The kernel's word saying `partitions` of the further ends are partitions' cores, or
/// `None` past [`NETD_FURTHER_ENDS`].
#[must_use]
pub fn further_ends(partitions: usize) -> Option<[u8; FURTHER_ENDS_BYTES]> {
    let count = u8::try_from(partitions)
        .ok()
        .filter(|_| partitions <= NETD_FURTHER_ENDS)?;
    let mut out = [0_u8; FURTHER_ENDS_BYTES];
    for (slot, byte) in out
        .iter_mut()
        .zip(FURTHER_ENDS_MAGIC.iter().chain(&[count]))
    {
        *slot = *byte;
    }
    Some(out)
}

/// How many further ends are partitions', if `bytes` are that word whole: the magic, a
/// count of at most [`NETD_FURTHER_ENDS`], and every other byte zero.
#[must_use]
pub fn partitions_of(bytes: &[u8]) -> Option<usize> {
    let bytes = <[u8; FURTHER_ENDS_BYTES]>::try_from(bytes).ok()?;
    let count = usize::from(*bytes.get(5)?);
    let rest_zero = bytes
        .get(6..)
        .is_some_and(|rest| rest.iter().all(|&byte| byte == 0));
    (bytes.get(..5) == Some(&FURTHER_ENDS_MAGIC[..]) && rest_zero && count <= NETD_FURTHER_ENDS)
        .then_some(count)
}

/// The message for the unit at `row`, from its link's payload's first [`PORTS_BYTES`].
#[must_use]
pub fn encode(row: u16, ports: &[u8; PORTS_BYTES]) -> [u8; BYTES] {
    let mut out = [0_u8; BYTES];
    let (version, row) = (VERSION.to_le_bytes(), row.to_le_bytes());
    let head = MAGIC.iter().chain(&version).chain(&row).chain(ports.iter());
    for (slot, byte) in out.iter_mut().zip(head) {
        *slot = *byte;
    }
    out
}

/// A message read and checked whole: the unit's row and what it declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Declared {
    bytes: [u8; BYTES],
}

fn half(bytes: &[u8], at: usize) -> u16 {
    bytes
        .get(at..at + 2)
        .and_then(|two| <[u8; 2]>::try_from(two).ok())
        .map_or(0, u16::from_le_bytes)
}

impl Declared {
    /// `bytes`, if they are one `FXSP` within every bound: the magic and version, the counts,
    /// used slots non-zero and unused ones zero, each range ordered and of TCP or UDP, every
    /// reserved byte zero, and exactly [`BYTES`] long.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let bytes = <[u8; BYTES]>::try_from(bytes).ok()?;
        if bytes.get(..4) != Some(&MAGIC[..]) || half(&bytes, 4) != VERSION {
            return None;
        }
        let count = |at: usize| usize::from(bytes.get(at).copied().unwrap_or(u8::MAX));
        let (tcp, udp, ranges) = (count(8), count(9), count(10));
        if tcp > MOST_PORTS || udp > MOST_PORTS || ranges > MOST_RANGES || count(11) != 0 {
            return None;
        }
        for (used, at) in [(tcp, 12), (udp, 44)] {
            for slot in 0..MOST_PORTS {
                if (slot < used) != (half(&bytes, at + 2 * slot) != 0) {
                    return None;
                }
            }
        }
        for slot in 0..MOST_RANGES {
            let entry = bytes.get(76 + 6 * slot..82 + 6 * slot)?;
            let (protocol, first, last) = (entry.first().copied(), half(entry, 2), half(entry, 4));
            let good = if slot < ranges {
                matches!(protocol, Some(TCP | UDP))
                    && entry.get(1) == Some(&0)
                    && first != 0
                    && first <= last
            } else {
                entry.iter().all(|&byte| byte == 0)
            };
            if !good {
                return None;
            }
        }
        bytes
            .get(100..)?
            .iter()
            .all(|&byte| byte == 0)
            .then_some(Self { bytes })
    }

    /// The unit's row in the description.
    #[must_use]
    pub fn row(&self) -> u16 {
        half(&self.bytes, 6)
    }

    /// Its TCP ports.
    pub fn tcp(&self) -> impl Iterator<Item = u16> + '_ {
        let count = usize::from(self.bytes.get(8).copied().unwrap_or(0)).min(MOST_PORTS);
        (0..count).map(move |slot| half(&self.bytes, 12 + 2 * slot))
    }

    /// Its UDP ports.
    pub fn udp(&self) -> impl Iterator<Item = u16> + '_ {
        let count = usize::from(self.bytes.get(9).copied().unwrap_or(0)).min(MOST_PORTS);
        (0..count).map(move |slot| half(&self.bytes, 44 + 2 * slot))
    }

    /// Its ranges: protocol, first and last port.
    pub fn ranges(&self) -> impl Iterator<Item = (u8, u16, u16)> + '_ {
        let count = usize::from(self.bytes.get(10).copied().unwrap_or(0)).min(MOST_RANGES);
        (0..count).map(move |slot| {
            let at = 76 + 6 * slot;
            (
                self.bytes.get(at).copied().unwrap_or(0),
                half(&self.bytes, at + 2),
                half(&self.bytes, at + 4),
            )
        })
    }

    /// Every port it declares as an inclusive span with its protocol: each single port, then
    /// each range.
    pub fn spans(&self) -> impl Iterator<Item = (u8, u16, u16)> + '_ {
        self.tcp()
            .map(|port| (TCP, port, port))
            .chain(self.udp().map(|port| (UDP, port, port)))
            .chain(self.ranges())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::{BYTES, Declared, PORTS_BYTES, TCP, UDP, encode};

    fn ports() -> [u8; PORTS_BYTES] {
        let mut ports = [0_u8; PORTS_BYTES];
        ports[0] = 1;
        ports[1] = 1;
        ports[2] = 1;
        ports[4..6].copy_from_slice(&7_u16.to_le_bytes());
        ports[36..38].copy_from_slice(&443_u16.to_le_bytes());
        ports[68] = TCP;
        ports[70..72].copy_from_slice(&61_000_u16.to_le_bytes());
        ports[72..74].copy_from_slice(&61_099_u16.to_le_bytes());
        ports
    }

    #[test]
    fn a_declaration_reads_back_as_written() {
        let message = encode(3, &ports());
        let declared = Declared::parse(&message).expect("parses");
        assert_eq!(declared.row(), 3);
        assert_eq!(declared.tcp().collect::<std::vec::Vec<_>>(), [7]);
        assert_eq!(declared.udp().collect::<std::vec::Vec<_>>(), [443]);
        assert_eq!(
            declared.spans().collect::<std::vec::Vec<_>>(),
            [(TCP, 7, 7), (UDP, 443, 443), (TCP, 61_000, 61_099)]
        );
    }

    #[test]
    fn every_bound_is_a_refusal() {
        let good = encode(3, &ports());
        let refused = |at: usize, value: u8| {
            let mut bad = good;
            bad[at] = value;
            assert!(Declared::parse(&bad).is_none(), "byte {at} = {value}");
        };
        refused(0, b'x');
        refused(4, 2);
        refused(8, 17);
        refused(9, 2);
        refused(10, 5);
        refused(11, 1);
        refused(14, 1);
        refused(76, 1);
        refused(77, 1);
        refused(82, 1);
        refused(100, 1);
        refused(111, 1);
        let mut backwards = good;
        backwards[78..80].copy_from_slice(&62_000_u16.to_le_bytes());
        assert!(Declared::parse(&backwards).is_none());
        assert!(Declared::parse(&good[..BYTES - 1]).is_none());
        let mut longer = std::vec::Vec::from(good);
        longer.push(0);
        assert!(Declared::parse(&longer).is_none());
    }
}
