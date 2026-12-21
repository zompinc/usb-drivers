//! `Dma::read_bytes` and `write_bytes`: every byte, by words where they
//! can.

use std::cell::Cell;
use std::vec::Vec;

use crate::Dma;

/// Bytes, counting the accesses of each width.
struct Counted {
    bytes: Vec<u8>,
    bytes_read: Cell<usize>,
    words_read: Cell<usize>,
    bytes_written: usize,
}

impl Counted {
    fn new() -> Self {
        Self {
            bytes: (0..64).collect(),
            bytes_read: Cell::new(0),
            words_read: Cell::new(0),
            bytes_written: 0,
        }
    }
}

impl Dma for Counted {
    fn len(&self) -> usize {
        self.bytes.len()
    }
    fn read32(&self, offset: usize) -> u32 {
        assert_eq!(offset % 4, 0, "aligned");
        self.words_read.set(self.words_read.get() + 1);
        u32::from_le_bytes(self.bytes[offset..offset + 4].try_into().expect("4"))
    }
    fn write32(&mut self, offset: usize, value: u32) {
        assert_eq!(offset % 4, 0, "aligned");
        self.bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    fn read8(&self, offset: usize) -> u8 {
        self.bytes_read.set(self.bytes_read.get() + 1);
        self.bytes[offset]
    }
    fn write8(&mut self, offset: usize, value: u8) {
        self.bytes_written += 1;
        self.bytes[offset] = value;
    }
    fn device_address(&self, _: usize) -> Option<u32> {
        None
    }
    fn barrier(&self) {}
}

#[test]
fn reads_every_byte_at_any_offset_and_length() {
    for offset in 0..8 {
        for len in 0..20 {
            let memory = Counted::new();
            let mut bytes = [0xEE; 20];
            memory.read_bytes(offset, &mut bytes[..len]);
            let wanted: Vec<u8> = (offset..offset + len).map(|b| b as u8).collect();
            assert_eq!(bytes[..len], wanted[..], "{offset} {len}");
            assert!(bytes[len..].iter().all(|&b| b == 0xEE), "nothing past");
            assert!(memory.bytes_read.get() <= 6, "{offset} {len}: by words");
        }
    }
}

#[test]
fn writes_every_byte_at_any_offset_and_length() {
    for offset in 0..8 {
        for len in 0..20 {
            let mut memory = Counted::new();
            let bytes: Vec<u8> = (0..len).map(|b| 0x80 | b as u8).collect();
            memory.write_bytes(offset, &bytes);
            for (at, &byte) in memory.bytes.iter().enumerate() {
                let wanted = if (offset..offset + len).contains(&at) {
                    0x80 | (at - offset) as u8
                } else {
                    at as u8
                };
                assert_eq!(byte, wanted, "{offset} {len} at {at}");
            }
            assert!(memory.bytes_written <= 6, "{offset} {len}: by words");
        }
    }
}

#[test]
fn a_1024_byte_packet_is_256_words() {
    let mut big = Counted::new();
    big.bytes = (0..1024).map(|b| b as u8).collect();
    let mut bytes = [0; 1024];
    big.read_bytes(0, &mut bytes);
    assert_eq!((big.words_read.get(), big.bytes_read.get()), (256, 0));
}
