//! What the OHCI and DWC2 models share: the memory their controller walks,
//! reached at scattered pages, with the read-ordering [`Fence`] and, for a
//! controller whose buffers the processor may cache, the cache; the
//! driver's view of a model through [`Registers`], [`Dma`] and [`Clock`];
//! and a control transfer's stages as a device sees them.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::format;
use std::rc::Rc;
use std::string::String;
use std::vec;
use std::vec::Vec;

use super::{Fence, Model};
use crate::{Clock, Dma, Registers};

/// The cache's line.
const LINE: usize = 64;

/// The memory, by offset and by the controller's address.
#[derive(Debug)]
pub(in crate::tests) struct Area {
    pub(in crate::tests) memory: Vec<u8>,
    /// Where the controller reaches each page.
    pub(in crate::tests) pages: Vec<u32>,
    /// Whether the driver orders its reads after a completion.
    pub(in crate::tests) fence: Fence,
    /// Where the cached part starts; the length for none.
    cached_from: usize,
    /// Lines the driver wrote and did not flush, and lines the controller
    /// wrote that the driver did not invalidate.
    dirty: Vec<bool>,
    stale: Vec<bool>,
    /// The time, in the model's own units, and when the driver last wrote
    /// each word with its top bit set: a descriptor made active.
    pub(in crate::tests) now: u64,
    pub(in crate::tests) activated: BTreeMap<usize, u64>,
    /// Words the driver wrote with their top bit cleared that had it set,
    /// and when: a descriptor put out.
    pub(in crate::tests) deactivated: Vec<(usize, u64)>,
    /// The driver's barriers so far, and how many there had been when it
    /// last wrote each word: two words written with none between them may
    /// reach memory in either order.
    barriers: u64,
    epochs: BTreeMap<usize, u64>,
}

impl Area {
    /// `bytes` of memory at `pages`, cached from `cached_from` on.
    pub(in crate::tests) fn new(bytes: usize, pages: Vec<u32>, cached_from: usize) -> Self {
        let lines = bytes.div_ceil(LINE);
        Area {
            memory: vec![0xA5; bytes],
            pages,
            fence: Fence::new(bytes),
            cached_from,
            dirty: vec![false; lines],
            stale: vec![false; lines],
            now: 0,
            activated: BTreeMap::new(),
            deactivated: Vec::new(),
            barriers: 0,
            epochs: BTreeMap::new(),
        }
    }

    /// Pages from `base`, scattered and out of order: page `n` at
    /// `(n * step + first) % count`, which with a step sharing no factor
    /// with the count puts no two pages at one address.
    pub(in crate::tests) fn scattered(base: u32, count: usize, step: u32, first: u32) -> Vec<u32> {
        let count = count as u32;
        let (mut a, mut b) = (step, count);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        assert_eq!(a, 1, "a step of {step} shares a factor with {count} pages");
        (0..count)
            .map(|page| base + ((page * step + first) % count) * 0x1000)
            .collect()
    }

    /// Whether the driver wrote the words at offsets `first` and `then`
    /// with a barrier between them, or did not write them both.
    pub(in crate::tests) fn ordered(&self, first: usize, then: usize) -> bool {
        match (self.epochs.get(&first), self.epochs.get(&then)) {
            (Some(first), Some(then)) => first < then,
            _ => true,
        }
    }

    pub(in crate::tests) fn offset(&self, address: u32) -> usize {
        let page = address & !0xFFF;
        let index = self
            .pages
            .iter()
            .position(|&p| p == page)
            .unwrap_or_else(|| panic!("an address outside the area: {address:#x}"));
        index * 4096 + (address & 0xFFF) as usize
    }

    // -----------------------------------------------------------------------
    // The controller's accesses, by its addresses
    // -----------------------------------------------------------------------

    pub(in crate::tests) fn read32(&self, address: u32) -> u32 {
        let at = self.offset(address);
        u32::from_le_bytes(self.memory[at..at + 4].try_into().expect("four bytes"))
    }

    pub(in crate::tests) fn write32(&mut self, address: u32, value: u32) {
        self.write(address, &value.to_le_bytes());
    }

    pub(in crate::tests) fn write16(&mut self, address: u32, value: u16) {
        self.write(address, &value.to_le_bytes());
    }

    pub(in crate::tests) fn read8(&self, address: u32) -> u8 {
        self.memory[self.offset(address)]
    }

    pub(in crate::tests) fn write8(&mut self, address: u32, value: u8) {
        self.write(address, &[value]);
    }

    fn write(&mut self, address: u32, bytes: &[u8]) {
        let at = self.offset(address);
        for (i, &byte) in bytes.iter().enumerate() {
            self.fence.wrote(at + i);
            self.memory[at + i] = byte;
        }
    }

    /// The controller finished the word at `address`.
    pub(in crate::tests) fn finish(&mut self, address: u32) {
        let at = self.offset(address);
        self.fence.finish(at);
    }

    /// The lines over `len` bytes at offset `at`.
    fn lines(at: usize, len: usize) -> std::ops::Range<usize> {
        at / LINE..(at + len).div_ceil(LINE)
    }

    /// The controller reads a buffer: lines the driver did not flush are a
    /// violation.
    pub(in crate::tests) fn read_buffer(
        &mut self,
        address: u32,
        len: usize,
        violations: &mut Vec<String>,
    ) -> Vec<u8> {
        let at = self.offset(address);
        self.check_buffer(at, violations);
        if Self::lines(at, len).any(|line| self.dirty[line]) {
            violations.push(format!(
                "the controller read {len} bytes at {at:#x} not flushed"
            ));
        }
        self.memory[at..at + len].to_vec()
    }

    /// The controller writes a buffer: its lines go stale in the cache.
    pub(in crate::tests) fn write_buffer(
        &mut self,
        address: u32,
        bytes: &[u8],
        violations: &mut Vec<String>,
    ) {
        let at = self.offset(address);
        self.check_buffer(at, violations);
        for line in Self::lines(at, bytes.len()) {
            if self.dirty[line] {
                violations.push(format!(
                    "the controller wrote line {line:#x}, dirty in the cache"
                ));
            }
            self.stale[line] = at >= self.cached_from;
        }
        self.write(address, bytes);
    }

    fn check_buffer(&self, at: usize, violations: &mut Vec<String>) {
        if self.cached_from < self.memory.len() && at < self.cached_from {
            violations.push(format!("a buffer at {at:#x}, among the descriptors"));
        }
    }

    // -----------------------------------------------------------------------
    // The driver's accesses, by offset
    // -----------------------------------------------------------------------

    /// The driver reads or writes `len` bytes at `at`: a write dirties the
    /// cached lines, and reading a stale one is a violation.
    fn driver(&mut self, at: usize, len: usize, write: bool, violations: &mut Vec<String>) {
        if write {
            self.fence.write(at);
        } else {
            self.fence.read(at, violations);
        }
        if at < self.cached_from {
            return;
        }
        for line in Self::lines(at, len) {
            if write {
                self.dirty[line] = true;
            } else if self.stale[line] {
                violations.push(format!(
                    "the driver read line {line:#x}, which the controller wrote, not invalidated"
                ));
            }
        }
    }

    fn cache_lines(
        &self,
        what: &str,
        at: usize,
        len: usize,
        violations: &mut Vec<String>,
    ) -> std::ops::Range<usize> {
        if len > 0 && at < self.cached_from {
            violations.push(format!(
                "{what} {len} bytes at {at:#x}, which is not cached"
            ));
        }
        Self::lines(at, len)
    }
}

/// A model of a controller whose memory is an [`Area`].
pub(in crate::tests) trait Walked {
    fn area(&self) -> &Area;
    /// The area, and where violations go.
    fn area_mut(&mut self) -> (&mut Area, &mut Vec<String>);
    fn read_register(&self, offset: u32) -> u32;
    fn write_register(&mut self, offset: u32, value: u32);
    fn now(&self) -> u64;
    fn advance(&mut self, nanos: u64);
}

/// The registers.
#[derive(Debug)]
pub(in crate::tests) struct Regs<M>(pub(in crate::tests) Rc<RefCell<M>>);
/// The memory.
#[derive(Debug)]
pub(in crate::tests) struct Memory<M>(pub(in crate::tests) Rc<RefCell<M>>);
/// The time.
#[derive(Debug)]
pub(in crate::tests) struct Time<M>(pub(in crate::tests) Rc<RefCell<M>>);

impl<M: Walked> Registers for Regs<M> {
    fn read32(&self, offset: u32) -> u32 {
        self.0.borrow().read_register(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.0.borrow_mut().write_register(offset, value);
    }
}

impl<M: Walked> Dma for Memory<M> {
    fn len(&self) -> usize {
        self.0.borrow().area().memory.len()
    }
    fn read32(&self, offset: usize) -> u32 {
        assert_eq!(offset % 4, 0, "an aligned word");
        let mut model = self.0.borrow_mut();
        let (area, violations) = model.area_mut();
        area.driver(offset, 4, false, violations);
        u32::from_le_bytes(
            area.memory[offset..offset + 4]
                .try_into()
                .expect("four bytes"),
        )
    }
    fn write32(&mut self, offset: usize, value: u32) {
        assert_eq!(offset % 4, 0, "an aligned word");
        let mut model = self.0.borrow_mut();
        let (area, violations) = model.area_mut();
        area.driver(offset, 4, true, violations);
        let was = u32::from_le_bytes(
            area.memory[offset..offset + 4]
                .try_into()
                .expect("four bytes"),
        );
        area.memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        if was & (1 << 31) != 0 && value & (1 << 31) == 0 {
            let now = area.now;
            area.deactivated.push((offset, now));
        }
        let barriers = area.barriers;
        let _ = area.epochs.insert(offset, barriers);
        if value & (1 << 31) != 0 {
            let now = area.now;
            let _ = area.activated.insert(offset, now);
        }
    }
    fn read8(&self, offset: usize) -> u8 {
        let mut model = self.0.borrow_mut();
        let (area, violations) = model.area_mut();
        area.driver(offset, 1, false, violations);
        area.memory[offset]
    }
    fn write8(&mut self, offset: usize, value: u8) {
        let mut model = self.0.borrow_mut();
        let (area, violations) = model.area_mut();
        area.driver(offset, 1, true, violations);
        area.memory[offset] = value;
    }
    fn device_address(&self, offset: usize) -> Option<u32> {
        let model = self.0.borrow();
        let page = model.area().pages.get(offset / 4096)?;
        Some(page + (offset % 4096) as u32)
    }
    fn flush(&self, offset: usize, len: usize) {
        let mut model = self.0.borrow_mut();
        let (area, violations) = model.area_mut();
        for line in area.cache_lines("flushed", offset, len, violations) {
            area.dirty[line] = false;
        }
    }
    fn invalidate(&self, offset: usize, len: usize) {
        let mut model = self.0.borrow_mut();
        let (area, violations) = model.area_mut();
        for line in area.cache_lines("invalidated", offset, len, violations) {
            if area.dirty[line] {
                violations.push(format!(
                    "line {line:#x} invalidated before what the driver wrote there was flushed"
                ));
            }
            area.stale[line] = false;
        }
    }
    fn barrier(&self) {
        let mut model = self.0.borrow_mut();
        let area = model.area_mut().0;
        area.fence.barrier();
        area.barriers += 1;
    }
}

impl<M: Walked> Clock for Time<M> {
    fn now_nanos(&self) -> u64 {
        self.0.borrow().now()
    }
    fn sleep_nanos(&mut self, nanos: u64) {
        self.0.borrow_mut().advance(nanos);
    }
}

// ---------------------------------------------------------------------------
// Control transfers, as a device sees them
// ---------------------------------------------------------------------------

/// What a control transfer's SETUP asked for, until its status stage.
#[derive(Clone, Copy, Debug)]
pub(in crate::tests) struct Transfer {
    pub(in crate::tests) inward: bool,
    pub(in crate::tests) length: usize,
    /// Its data stage has run.
    pub(in crate::tests) data_done: bool,
}

impl Transfer {
    /// The data stage's direction, while it has not run.
    pub(in crate::tests) fn data_stage(transfer: Option<Self>) -> Option<bool> {
        transfer
            .filter(|t| t.length > 0 && !t.data_done)
            .map(|t| t.inward)
    }
}

impl Model {
    /// A SETUP to `device`, on a control endpoint set up for packets of
    /// `packet` bytes: the transfer it starts, or `None` for a stall. A
    /// request of more than eight bytes on an endpoint set up with the
    /// wrong packet size is a violation.
    pub(in crate::tests) fn begin_control(
        &mut self,
        device: usize,
        setup: [u8; 8],
        packet: usize,
        violations: &mut Vec<String>,
    ) -> Option<Transfer> {
        let length = usize::from(u16::from_le_bytes([setup[6], setup[7]]));
        let own = usize::from(self.devices[device].device_descriptor[7]);
        if length > 8 && packet != own {
            violations.push(format!(
                "a request of {length} bytes to a control endpoint of {own} set up as {packet}"
            ));
        }
        self.setup(device, setup).ok()?;
        Some(Transfer {
            inward: setup[0] & 0x80 != 0,
            length,
            data_done: false,
        })
    }

    /// The oldest report `device` has waiting on interrupt endpoint
    /// `endpoint`, taken.
    pub(in crate::tests) fn next_report(&mut self, device: usize, endpoint: u8) -> Option<Vec<u8>> {
        self.devices[device]
            .reports
            .iter_mut()
            .find(|(number, _)| *number == endpoint)
            .and_then(|(_, queue)| queue.pop_front())
    }

    /// An IN data stage: what the device sends, at most `room` bytes.
    pub(in crate::tests) fn control_in(&mut self, device: usize, room: usize) -> Vec<u8> {
        let mut data = std::mem::take(&mut self.devices[device].control_in);
        data.truncate(room);
        data
    }

    /// An OUT data stage: `bytes`, for the output it was announced as.
    pub(in crate::tests) fn control_out(&mut self, device: usize, bytes: Vec<u8>) {
        if let Some((interface, value)) = self.devices[device].expect_output.take() {
            self.devices[device].outputs.push((interface, value, bytes));
        }
    }

    /// A status stage, IN if `inward`, of `bytes` bytes, for `transfer`:
    /// the other way from the data, IN when there was none, and empty.
    pub(in crate::tests) fn end_control(
        &mut self,
        device: usize,
        transfer: Option<Transfer>,
        inward: bool,
        bytes: usize,
        violations: &mut Vec<String>,
    ) {
        let Some(transfer) = transfer else {
            violations.push("a status stage with no SETUP before it".into());
            return;
        };
        if transfer.length > 0 && !transfer.data_done {
            violations.push("a status stage before the data stage".into());
        }
        let wanted = !(transfer.inward && transfer.length > 0);
        if inward != wanted || bytes != 0 {
            violations.push(format!(
                "a status stage {} of {bytes} bytes",
                if inward { "IN" } else { "OUT" }
            ));
        }
        self.status_done(device);
    }
}
