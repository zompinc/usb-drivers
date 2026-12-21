//! A model of an OHCI controller, over the same devices as the EHCI
//! model's, on its own root ports.
//!
//! The controller runs a frame every millisecond while it is operational:
//! the HCCA's interrupt-table entry for the frame, then, when the driver
//! has said the control list has something, the control list. A control
//! transfer's TDs all run in the frame they are found, an interrupt TD
//! moves one report a frame, and an isochronous ED moves the packet of the
//! ITD whose frame it is. Each retired TD is linked into a done queue
//! through its next pointer, as a real controller does, so a driver that
//! read a retired TD's link would go astray.
//!
//! What it checks as it goes, and records in [`Ohci::violations`], is what
//! a real controller would silently get wrong: the controller left more
//! than 2 ms between its reset and running, an ED for a device of another
//! speed or with the wrong packet size, a SETUP that is not eight bytes of
//! DATA0, a status stage the wrong way, an isochronous ED among the
//! interrupt ones, and an ITD with more than one packet, a packet larger
//! than its endpoint's, a buffer that crosses a page, or an offset that
//! does not say Not Accessed.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::format;
use std::rc::Rc;
use std::string::String;
use std::vec;
use std::vec::Vec;

use super::{Device, Fence, Model};
use crate::ohci::AREA_BYTES;
use crate::usb::Speed;
use crate::{Clock, Dma, MILLISECOND, Registers};

const PAGES: usize = AREA_BYTES / 4096;
/// Root ports.
pub(in crate::tests) const PORTS: usize = 2;
/// How long the controller's own port reset takes.
const PORT_RESET: u64 = 10 * MILLISECOND;

const STATE_MASK: u32 = 3 << 6;
const OPERATIONAL: u32 = 2 << 6;
const SUSPEND: u32 = 3 << 6;
const PERIODIC: u32 = 1 << 2;
const ISOCHRONOUS: u32 = 1 << 3;
const CONTROL: u32 = 1 << 4;
const INTERRUPT_ROUTING: u32 = 1 << 8;

const CC_STALL: u32 = 4;
const CC_NOT_RESPONDING: u32 = 5;
const CC_DATA_OVERRUN: u32 = 8;
const CC_DATA_UNDERRUN: u32 = 9;

/// Isochronous traffic of one endpoint.
#[derive(Clone, Debug, Default)]
pub(in crate::tests) struct IsoTraffic {
    /// OUT: every packet received, in order.
    pub(in crate::tests) received: Vec<Vec<u8>>,
    /// IN: how many packets were sent; packet `n` is `n`, then bytes
    /// counting from it.
    pub(in crate::tests) sent: usize,
    /// ITDs retired late, their frame gone by.
    pub(in crate::tests) late: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct Port {
    child: Option<usize>,
    power: bool,
    enabled: bool,
    connect_change: bool,
    enable_change: bool,
    reset_change: bool,
    reset_until: Option<u64>,
}

/// The direction and length of the control transfer under way, from its
/// SETUP.
#[derive(Clone, Copy, Debug)]
struct Transfer {
    inward: bool,
    length: usize,
    /// Its data stage has run.
    data_done: bool,
}

/// The controller and its bus.
#[derive(Debug)]
pub(in crate::tests) struct Ohci {
    /// The devices, and the requests they answer.
    pub(in crate::tests) world: Model,
    pub(in crate::tests) memory: Vec<u8>,
    pages: Vec<u32>,
    control: u32,
    control_filled: bool,
    status: u32,
    hcca: u32,
    control_head: u32,
    fm_interval: u32,
    ports: [Port; PORTS],
    /// When the controller was last reset, for the 2 ms it allows.
    reset_at: Option<u64>,
    /// When the next frame starts, and how many have run.
    next_frame: u64,
    frame: u64,
    done_head: u32,
    transfer: Option<Transfer>,
    pub(in crate::tests) violations: Vec<String>,
    /// Whether the driver orders its reads after a completion.
    fence: Fence,
    /// Firmware owns the controller until asked.
    pub(in crate::tests) firmware_owned: bool,
    /// Run no list: a controller that has stopped.
    pub(in crate::tests) mute: bool,
    /// Isochronous traffic, by device and endpoint address.
    pub(in crate::tests) iso: BTreeMap<(usize, u8), IsoTraffic>,
    /// IN packets come this short of what was asked.
    pub(in crate::tests) iso_short: usize,
    /// Control transfers run.
    pub(in crate::tests) transfers: u32,
    /// Stall this many of the next interrupt TDs found, report or not.
    pub(in crate::tests) stall_next: u32,
    /// The ED each TD was last run for.
    owners: BTreeMap<u32, u32>,
}

pub(in crate::tests) type Shared = Rc<RefCell<Ohci>>;

impl Ohci {
    pub(in crate::tests) fn new() -> Shared {
        let world = Rc::try_unwrap(Model::new())
            .expect("the only reference")
            .into_inner();
        // Scattered and out of order; eleven shares no factor with the
        // page count, so no two pages land on one address.
        let pages = (0..PAGES as u32)
            .map(|page| 0x4000_0000 + ((page * 11 + 3) % PAGES as u32) * 0x1000)
            .collect();
        Rc::new(RefCell::new(Ohci {
            world,
            memory: vec![0xA5; AREA_BYTES],
            pages,
            control: SUSPEND,
            control_filled: false,
            status: 0,
            hcca: 0,
            control_head: 0,
            fm_interval: 0x2EDF,
            ports: [Port::default(); PORTS],
            reset_at: None,
            next_frame: 0,
            frame: 0,
            done_head: 0,
            transfer: None,
            violations: Vec::new(),
            fence: Fence::new(AREA_BYTES),
            firmware_owned: false,
            mute: false,
            iso: BTreeMap::new(),
            iso_short: 0,
            transfers: 0,
            stall_next: 0,
            owners: BTreeMap::new(),
        }))
    }

    pub(in crate::tests) fn add(&mut self, device: Device) -> usize {
        self.world.add(device)
    }

    /// Plug `device` into root port `port`, counting from zero.
    pub(in crate::tests) fn plug_root(&mut self, port: usize, device: usize) {
        self.world.devices[device].address = 0;
        self.world.devices[device].configured = 0;
        self.ports[port].child = Some(device);
        self.ports[port].connect_change = true;
    }

    pub(in crate::tests) fn unplug_root(&mut self, port: usize) {
        self.ports[port].child = None;
        self.ports[port].enabled = false;
        self.ports[port].connect_change = true;
    }

    pub(in crate::tests) fn report(&mut self, device: usize, endpoint: u8, bytes: &[u8]) {
        self.world.report(device, endpoint, bytes);
    }

    /// Whether the port's power is on.
    pub(in crate::tests) fn powered(&self, port: usize) -> bool {
        self.ports[port].power
    }

    /// Whether the controller is running its frames.
    pub(in crate::tests) fn running(&self) -> bool {
        self.control & STATE_MASK == OPERATIONAL
    }

    fn violation(&mut self, text: String) {
        self.violations.push(text);
    }

    // -----------------------------------------------------------------------
    // Registers
    // -----------------------------------------------------------------------

    fn read(&self, offset: u32) -> u32 {
        match offset {
            0x00 => 0x10,
            0x04 => {
                self.control
                    | if self.firmware_owned {
                        INTERRUPT_ROUTING
                    } else {
                        0
                    }
            }
            0x08 => u32::from(self.control_filled) << 1,
            0x0C => self.status,
            0x18 => self.hcca,
            0x20 => self.control_head,
            0x34 => self.fm_interval,
            0x3C => (self.frame & 0xFFFF) as u32,
            // Two ports, switched each, power good 2 ms after.
            0x48 => PORTS as u32 | (1 << 8) | (1 << 24),
            0x54 | 0x58 => self.port_status((offset - 0x54) as usize / 4),
            _ => 0,
        }
    }

    fn port_status(&self, port: usize) -> u32 {
        let state = self.ports[port];
        let low = state
            .child
            .is_some_and(|child| self.world.devices[child].speed == Speed::Low);
        u32::from(state.child.is_some())
            | (u32::from(state.enabled) << 1)
            | (u32::from(state.reset_until.is_some()) << 4)
            | (u32::from(state.power) << 8)
            | (u32::from(low) << 9)
            | (u32::from(state.connect_change) << 16)
            | (u32::from(state.enable_change) << 17)
            | (u32::from(state.reset_change) << 20)
    }

    fn write(&mut self, offset: u32, value: u32) {
        match offset {
            0x04 => self.write_control(value),
            0x08 => self.write_command(value),
            0x0C => self.status &= !value,
            0x18 => self.hcca = value,
            0x20 => self.control_head = value,
            0x34 => self.fm_interval = value,
            0x50 if value & (1 << 16) != 0 => {
                for port in &mut self.ports {
                    port.power = true;
                }
            }
            0x54 | 0x58 => self.write_port((offset - 0x54) as usize / 4, value),
            _ => {}
        }
    }

    fn write_control(&mut self, value: u32) {
        let starting = value & STATE_MASK == OPERATIONAL && !self.running();
        if starting
            && let Some(at) = self.reset_at.take()
            && self.world.now - at > 2 * MILLISECOND
        {
            self.violation(
                "the controller was made operational more than 2 ms after its reset".into(),
            );
        }
        self.control = value & !INTERRUPT_ROUTING;
        if starting {
            self.next_frame = self.world.now + MILLISECOND;
        }
    }

    fn write_command(&mut self, value: u32) {
        if value & 1 != 0 {
            // A reset leaves the controller suspended, its registers at
            // their defaults.
            self.control = SUSPEND;
            self.status = 0;
            self.control_head = 0;
            self.hcca = 0;
            self.control_filled = false;
            self.reset_at = Some(self.world.now);
        }
        if value & (1 << 1) != 0 {
            self.control_filled = true;
        }
        if value & (1 << 3) != 0 {
            self.firmware_owned = false;
        }
    }

    fn write_port(&mut self, port: usize, value: u32) {
        let now = self.world.now;
        let state = &mut self.ports[port];
        if value & 1 != 0 {
            state.enabled = false;
        }
        if value & (1 << 4) != 0 {
            if !state.power {
                self.violations.push(format!("port {port} reset unpowered"));
            } else if state.child.is_some() {
                state.reset_until = Some(now + PORT_RESET);
                state.enabled = false;
            }
        }
        let state = &mut self.ports[port];
        if value & (1 << 8) != 0 {
            state.power = true;
        }
        if value & (1 << 16) != 0 {
            state.connect_change = false;
        }
        if value & (1 << 17) != 0 {
            state.enable_change = false;
        }
        if value & (1 << 20) != 0 {
            state.reset_change = false;
        }
    }

    // -----------------------------------------------------------------------
    // Time
    // -----------------------------------------------------------------------

    fn advance(&mut self, nanos: u64) {
        let until = self.world.now + nanos.max(1);
        while self.running() && self.next_frame <= until {
            self.world.now = self.next_frame;
            self.ports_tick();
            self.run_frame();
            self.next_frame += MILLISECOND;
        }
        self.world.now = until;
        self.ports_tick();
    }

    fn ports_tick(&mut self) {
        let now = self.world.now;
        for port in 0..PORTS {
            let state = &mut self.ports[port];
            if state.reset_until.is_some_and(|until| until <= now) {
                state.reset_until = None;
                state.reset_change = true;
                state.enabled = state.child.is_some();
                if let Some(child) = state.child {
                    self.world.devices[child].address = 0;
                }
            }
        }
    }

    fn run_frame(&mut self) {
        self.frame += 1;
        self.write16(self.hcca + 0x80, (self.frame & 0xFFFF) as u16);
        if self.mute {
            return;
        }
        if self.control & PERIODIC != 0 {
            let entry = self.read32(self.hcca + ((self.frame % 32) as u32) * 4);
            self.run_periodic(entry);
        }
        if self.control & CONTROL != 0 && self.control_filled {
            self.control_filled = false;
            let mut ed = self.control_head;
            while ed != 0 {
                if self.run_control_ed(ed) {
                    self.control_filled = true;
                }
                ed = self.read32(ed + 12);
            }
        }
        if self.done_head != 0 && self.status & 2 == 0 {
            self.write32(self.hcca + 0x84, self.done_head);
            self.done_head = 0;
            self.status |= 2;
        }
        self.status |= 4;
    }

    fn run_periodic(&mut self, mut ed: u32) {
        let mut seen_iso = false;
        for _ in 0..64 {
            if ed == 0 {
                return;
            }
            let control = self.read32(ed);
            let iso = control & (1 << 15) != 0;
            if seen_iso && !iso {
                self.violation(format!("an interrupt ED {ed:#x} after an isochronous one"));
            }
            seen_iso |= iso;
            let skipped = control & (1 << 14) != 0;
            if !skipped && iso && self.control & ISOCHRONOUS != 0 {
                self.run_iso_ed(ed);
            } else if !skipped && !iso {
                self.run_interrupt_ed(ed);
            }
            ed = self.read32(ed + 12);
        }
        self.violation("a periodic list that does not end".into());
    }

    // -----------------------------------------------------------------------
    // General TDs
    // -----------------------------------------------------------------------

    /// The device at the ED's address, on an enabled root port; a speed
    /// the ED does not say is a violation.
    fn device_of(&mut self, ed: u32) -> Option<usize> {
        let control = self.read32(ed);
        let address = (control & 0x7F) as u8;
        let device = self
            .ports
            .iter()
            .filter(|port| port.enabled)
            .filter_map(|port| port.child)
            .find(|&child| self.world.devices[child].address == address)?;
        let low = self.world.devices[device].speed == Speed::Low;
        if low != (control & (1 << 13) != 0) {
            self.violation(format!("ED {ed:#x} for a device of another speed"));
        }
        Some(device)
    }

    /// The head TD of an ED, if it has one to run: its address. A TD run
    /// for another ED before is a violation: two queues share it.
    fn head_td(&mut self, ed: u32) -> Option<u32> {
        let head = self.read32(ed + 8);
        let tail = self.read32(ed + 4) & !0xF;
        let td = (head & 1 == 0 && head & !0xF != tail).then_some(head & !0xF)?;
        if let Some(owner) = self.owners.insert(td, ed)
            && owner != ed
        {
            self.violation(format!(
                "TD {td:#x} run for ED {ed:#x}, and for ED {owner:#x} before"
            ));
        }
        Some(td)
    }

    /// Retire the TD at `td` with condition code `code` and `left` bytes not
    /// moved: its head moved on, halted on an error, and the TD into the
    /// done queue.
    fn retire(&mut self, ed: u32, td: u32, code: u32, left: usize) {
        let control = self.read32(td);
        self.write32(td, (control & 0x0FFF_FFFF) | (code << 28));
        let current = self.read32(td + 4);
        if current != 0 {
            let end = self.read32(td + 12);
            let moved = (end.wrapping_sub(current) as usize + 1).saturating_sub(left);
            let next = if left == 0 { 0 } else { current + moved as u32 };
            self.write32(td + 4, next);
        }
        let next = self.read32(td + 8);
        let head = self.read32(ed + 8);
        let halted = u32::from(code != 0 && code != 0xF);
        self.write32(ed + 8, next | (head & 2) | halted);
        self.write32(td + 8, self.done_head);
        self.done_head = td;
        self.finish(&[td, ed + 8]);
    }

    /// Tell the fence the controller finished the words at `addresses`,
    /// in the order it writes them: the ED's head, which says so, last.
    fn finish(&mut self, addresses: &[u32]) {
        for &address in addresses {
            let at = self.offset(address);
            self.fence.finish(at);
        }
    }

    fn buffer_len(&self, td: u32) -> usize {
        let current = self.read32(td + 4);
        if current == 0 {
            0
        } else {
            self.read32(td + 12).wrapping_sub(current) as usize + 1
        }
    }

    /// Run every TD the control ED has: whether it still has some.
    fn run_control_ed(&mut self, ed: u32) -> bool {
        let control = self.read32(ed);
        if control & (1 << 14) != 0 {
            return self.head_td(ed).is_some();
        }
        while let Some(td) = self.head_td(ed) {
            let Some(device) = self.device_of(ed) else {
                self.retire(ed, td, CC_NOT_RESPONDING, self.buffer_len(td));
                return false;
            };
            let code = self.run_control_td(ed, td, device);
            if code != 0 {
                return false;
            }
        }
        false
    }

    /// Run one control TD against `device`: its condition code.
    fn run_control_td(&mut self, ed: u32, td: u32, device: usize) -> u32 {
        let control = self.read32(td);
        let pid = (control >> 19) & 3;
        let asked = self.buffer_len(td);
        let current = self.read32(td + 4);
        let data_stage = self
            .transfer
            .filter(|t| t.length > 0 && !t.data_done)
            .map(|t| t.inward);
        match (pid, data_stage) {
            (0, _) => self.run_setup(ed, td, device, control, asked),
            (1, Some(false)) => {
                let bytes = (0..asked as u32)
                    .map(|at| self.read8(current + at))
                    .collect();
                if let Some((interface, value)) = self.world.devices[device].expect_output.take() {
                    self.world.devices[device]
                        .outputs
                        .push((interface, value, bytes));
                }
                self.data_done();
                self.retire(ed, td, 0, 0);
                0
            }
            (2, Some(true)) => {
                let data = std::mem::take(&mut self.world.devices[device].control_in);
                let moved = data.len().min(asked);
                for (at, &byte) in data.iter().take(moved).enumerate() {
                    self.write8(current + at as u32, byte);
                }
                self.data_done();
                let rounding = control & (1 << 18) != 0;
                let code = if moved < asked && !rounding {
                    CC_DATA_UNDERRUN
                } else {
                    0
                };
                self.retire(ed, td, code, asked - moved);
                code
            }
            _ => self.run_status(ed, td, device, pid, asked),
        }
    }

    fn data_done(&mut self) {
        if let Some(transfer) = &mut self.transfer {
            transfer.data_done = true;
        }
    }

    fn run_setup(&mut self, ed: u32, td: u32, device: usize, control: u32, asked: usize) -> u32 {
        self.transfers += 1;
        if asked != 8 || (control >> 24) & 3 != 2 {
            self.violation(format!("a SETUP TD of {control:#x}, {asked} bytes"));
        }
        let current = self.read32(td + 4);
        let setup: [u8; 8] = core::array::from_fn(|at| self.read8(current + at as u32));
        let length = usize::from(u16::from_le_bytes([setup[6], setup[7]]));
        let packet = (self.read32(ed) >> 16) & 0x7FF;
        let own = u32::from(self.world.devices[device].device_descriptor[7]);
        if length > 8 && packet != own {
            self.violation(format!(
                "a request of {length} bytes to a control endpoint of {own} set up as {packet}"
            ));
        }
        if self.world.setup(device, setup).is_err() {
            self.transfer = None;
            self.retire(ed, td, CC_STALL, 0);
            return CC_STALL;
        }
        self.transfer = Some(Transfer {
            inward: setup[0] & 0x80 != 0,
            length,
            data_done: false,
        });
        self.retire(ed, td, 0, 0);
        0
    }

    fn run_status(&mut self, ed: u32, td: u32, device: usize, pid: u32, asked: usize) -> u32 {
        let Some(transfer) = self.transfer.take() else {
            self.violation("a status stage with no SETUP before it".into());
            self.retire(ed, td, 0, 0);
            return 0;
        };
        if transfer.length > 0 && !transfer.data_done {
            self.violation("a status stage before the data stage".into());
        }
        // The other way from the data, and IN when there was none.
        let wanted = if transfer.inward && transfer.length > 0 {
            1
        } else {
            2
        };
        if pid != wanted || asked != 0 {
            self.violation(format!("a status TD of PID {pid}, {asked} bytes"));
        }
        self.world.status_done(device);
        self.retire(ed, td, 0, 0);
        0
    }

    /// Move one report on an interrupt ED's head TD, if one waits.
    fn run_interrupt_ed(&mut self, ed: u32) {
        let Some(td) = self.head_td(ed) else {
            return;
        };
        let Some(device) = self.device_of(ed) else {
            return;
        };
        let endpoint = ((self.read32(ed) >> 7) & 0xF) as u8;
        if self.stall_next > 0 {
            self.stall_next -= 1;
            self.retire(ed, td, CC_STALL, self.buffer_len(td));
            return;
        }
        if self.world.devices[device].stall_interrupts {
            self.retire(ed, td, CC_STALL, self.buffer_len(td));
            return;
        }
        let report = self.world.devices[device]
            .reports
            .iter_mut()
            .find(|(number, _)| *number == endpoint)
            .and_then(|(_, queue)| queue.pop_front());
        let Some(report) = report else {
            return;
        };
        let asked = self.buffer_len(td);
        let current = self.read32(td + 4);
        let moved = report.len().min(asked);
        for (at, &byte) in report.iter().take(moved).enumerate() {
            self.write8(current + at as u32, byte);
        }
        self.retire(ed, td, 0, asked - moved);
    }

    // -----------------------------------------------------------------------
    // Isochronous TDs
    // -----------------------------------------------------------------------

    /// Run an isochronous ED's ITDs whose frame has gone by, late, and move
    /// the packet of the one whose frame this is.
    fn run_iso_ed(&mut self, ed: u32) {
        let frame = (self.frame & 0xFFFF) as u16;
        for _ in 0..64 {
            let Some(itd) = self.head_td(ed) else {
                return;
            };
            let control = self.read32(itd);
            let start = (control & 0xFFFF) as u16;
            let count = (control >> 24) & 7;
            if count != 0 {
                self.violation(format!("an ITD of {} packets", count + 1));
            }
            let relative = frame.wrapping_sub(start) as i16;
            if relative < 0 {
                return;
            }
            if relative > count as i16 {
                self.retire_iso(ed, itd, CC_DATA_OVERRUN, None);
                if let Some(device) = self.device_of(ed) {
                    let address = self.iso_address(ed);
                    self.iso.entry((device, address)).or_default().late += 1;
                }
                continue;
            }
            self.move_packet(ed, itd);
            return;
        }
    }

    fn iso_address(&self, ed: u32) -> u8 {
        let control = self.read32(ed);
        let number = ((control >> 7) & 0xF) as u8;
        if (control >> 11) & 3 == 2 {
            0x80 | number
        } else {
            number
        }
    }

    /// Move the ITD's one packet, and retire it.
    fn move_packet(&mut self, ed: u32, itd: u32) {
        let offset = self.read32(itd + 16) & 0xFFFF;
        if offset & 0xE000 != 0xE000 {
            self.violation(format!("an ITD offset of {offset:#x}"));
        }
        let page = self.read32(itd + 4) & !0xFFF;
        let end = self.read32(itd + 12);
        let start = page | (offset & 0xFFF);
        if offset & 0x1000 != 0 || end & !0xFFF != page {
            self.violation(format!("an ITD buffer {start:#x}..={end:#x} across a page"));
        }
        let size = end.wrapping_sub(start) as usize + 1;
        let packet = ((self.read32(ed) >> 16) & 0x7FF) as usize;
        let inward = (self.read32(ed) >> 11) & 3 == 2;
        if size > packet {
            self.violation(format!("an ITD of {size} bytes for packets of {packet}"));
        }
        let device = self
            .device_of(ed)
            .filter(|&d| self.world.devices[d].configured != 0);
        let Some(device) = device else {
            self.retire_iso(ed, itd, 0, Some((CC_NOT_RESPONDING, 0)));
            return;
        };
        let traffic = self.iso.entry((device, self.iso_address(ed))).or_default();
        if inward {
            let length = size.saturating_sub(self.iso_short);
            let n = traffic.sent;
            traffic.sent += 1;
            for at in 0..length {
                self.write8(start + at as u32, ((n + at) % 251) as u8);
            }
            let code = if length < size { CC_DATA_UNDERRUN } else { 0 };
            self.retire_iso(ed, itd, 0, Some((code, length)));
        } else {
            let bytes = (0..size as u32).map(|at| self.read8(start + at)).collect();
            self.iso
                .entry((device, self.iso_address(ed)))
                .or_default()
                .received
                .push(bytes);
            self.retire_iso(ed, itd, 0, Some((0, 0)));
        }
    }

    /// Retire an ITD: its own condition code, and its packet's status word.
    fn retire_iso(&mut self, ed: u32, itd: u32, code: u32, packet: Option<(u32, usize)>) {
        let control = self.read32(itd);
        self.write32(itd, (control & 0x0FFF_FFFF) | (code << 28));
        if let Some((status, size)) = packet {
            let word = self.read32(itd + 16) & 0xFFFF_0000;
            self.write32(itd + 16, word | (status << 12) | size as u32);
        }
        let next = self.read32(itd + 8);
        let head = self.read32(ed + 8);
        self.write32(ed + 8, next | (head & 2));
        self.write32(itd + 8, self.done_head);
        self.done_head = itd;
        self.finish(&[itd, itd + 16, ed + 8]);
    }

    // -----------------------------------------------------------------------
    // Memory, by the controller's addresses
    // -----------------------------------------------------------------------

    fn offset(&self, address: u32) -> usize {
        let page = address & !0xFFF;
        let index = self
            .pages
            .iter()
            .position(|&p| p == page)
            .unwrap_or_else(|| panic!("an address outside the area: {address:#x}"));
        index * 4096 + (address & 0xFFF) as usize
    }

    fn read32(&self, address: u32) -> u32 {
        let at = self.offset(address);
        u32::from_le_bytes(self.memory[at..at + 4].try_into().expect("four bytes"))
    }

    fn write32(&mut self, address: u32, value: u32) {
        let at = self.offset(address);
        self.fence.wrote(at);
        self.memory[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn write16(&mut self, address: u32, value: u16) {
        let at = self.offset(address);
        self.fence.wrote(at);
        self.memory[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn read8(&self, address: u32) -> u8 {
        self.memory[self.offset(address)]
    }

    fn write8(&mut self, address: u32, value: u8) {
        let at = self.offset(address);
        self.fence.wrote(at);
        self.memory[at] = value;
    }
}

// ---------------------------------------------------------------------------
// The driver's view
// ---------------------------------------------------------------------------

/// The registers.
#[derive(Debug)]
pub(in crate::tests) struct Regs(pub(in crate::tests) Shared);
/// The memory.
#[derive(Debug)]
pub(in crate::tests) struct Memory(pub(in crate::tests) Shared);
/// The time.
#[derive(Debug)]
pub(in crate::tests) struct Time(pub(in crate::tests) Shared);

impl Registers for Regs {
    fn read32(&self, offset: u32) -> u32 {
        self.0.borrow().read(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.0.borrow_mut().write(offset, value);
    }
}

impl Dma for Memory {
    fn len(&self) -> usize {
        self.0.borrow().memory.len()
    }
    fn read32(&self, offset: usize) -> u32 {
        assert_eq!(offset % 4, 0, "an aligned word");
        let model = &mut *self.0.borrow_mut();
        model.fence.read(offset, &mut model.violations);
        u32::from_le_bytes(
            model.memory[offset..offset + 4]
                .try_into()
                .expect("four bytes"),
        )
    }
    fn write32(&mut self, offset: usize, value: u32) {
        assert_eq!(offset % 4, 0, "an aligned word");
        let mut model = self.0.borrow_mut();
        model.fence.write(offset);
        model.memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    fn read8(&self, offset: usize) -> u8 {
        let model = &mut *self.0.borrow_mut();
        model.fence.read(offset, &mut model.violations);
        model.memory[offset]
    }
    fn write8(&mut self, offset: usize, value: u8) {
        let mut model = self.0.borrow_mut();
        model.fence.write(offset);
        model.memory[offset] = value;
    }
    fn device_address(&self, offset: usize) -> Option<u32> {
        let model = self.0.borrow();
        let page = model.pages.get(offset / 4096)?;
        Some(page + (offset % 4096) as u32)
    }
    fn barrier(&self) {
        self.0.borrow_mut().fence.barrier();
    }
}

impl Clock for Time {
    fn now_nanos(&self) -> u64 {
        self.0.borrow().world.now
    }
    fn sleep_nanos(&mut self, nanos: u64) {
        self.0.borrow_mut().advance(nanos);
    }
}

// ---------------------------------------------------------------------------
// Devices
// ---------------------------------------------------------------------------

/// A full-speed USB audio headset, as a pair of USB earphones on the
/// Orange Pi's host port is: a control interface, a microphone on interface
/// 1 (isochronous IN 0x83, 192 bytes a frame: 1 ms of 48 kHz stereo) and an
/// earpiece on interface 2 (isochronous OUT 0x03, the same), each stream at
/// alternate setting 1.
pub(in crate::tests) fn headset() -> Device {
    let configuration = vec![
        9, 2, 68, 0, 3, 1, 0, 0x80, 50, //
        9, 4, 0, 0, 0, 1, 1, 0x20, 0, //
        9, 4, 1, 0, 0, 1, 2, 0x20, 0, //
        9, 4, 1, 1, 1, 1, 2, 0x20, 0, //
        7, 5, 0x83, 0x0D, 192, 0, 1, //
        9, 4, 2, 0, 0, 1, 2, 0x20, 0, //
        9, 4, 2, 1, 1, 1, 2, 0x20, 0, //
        7, 5, 0x03, 0x0D, 192, 0, 1,
    ];
    super::device(
        Speed::Full,
        super::device_descriptor(0, 64, 0x3302, 0x3b77, 0x0100),
        configuration,
        &[(1, "Ferrix"), (2, "Model Headset")],
    )
}

/// A low-speed keyboard: one boot-protocol interface, interrupt IN on
/// endpoint 1, 8 bytes.
pub(in crate::tests) fn low_speed_keyboard() -> Device {
    let mut keyboard = super::sem_keyboard();
    keyboard.speed = Speed::Low;
    keyboard.device_descriptor[7] = 8;
    keyboard
}
