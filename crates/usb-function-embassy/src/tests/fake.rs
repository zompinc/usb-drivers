//! A controller driver with a host on the other side, in memory: the test
//! queues bus events and OUT packets, and reads back what the device sent.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;
use std::vec::Vec;

use core::future::poll_fn;
use core::task::Poll;

use embassy_usb_driver::{
    Bus, Driver, Endpoint, EndpointAddress, EndpointAllocError, EndpointConfig,
    EndpointDisabledError, EndpointError, EndpointIn, EndpointInfo, EndpointOut, EndpointType,
    Event, Speed, Unsupported,
};

/// What the host sees and does.
#[derive(Debug, Default)]
pub(crate) struct Host {
    /// Bus events and SETUP packets, in the order they happen.
    pub(crate) events: VecDeque<Event>,
    /// The OUT data stages the host sends, in order.
    pub(crate) control_out: VecDeque<Vec<u8>>,
    /// The IN data stages the device sent, with whether a zero-length
    /// packet was asked for after them.
    pub(crate) control_in: Vec<(Vec<u8>, bool)>,
    /// Status stages acknowledged, and stalled.
    pub(crate) accepted: usize,
    pub(crate) rejected: usize,
    pub(crate) address: Option<u8>,
    pub(crate) enabled: BTreeSet<u8>,
    /// How many times each endpoint was enabled. As in the DWC2 driver, a
    /// transfer fails only when it is polled while its endpoint is
    /// disabled: one disabled and enabled again in between goes on.
    pub(crate) enables: BTreeMap<u8, usize>,
    /// The bus is at full speed: the driver's packets are at most 64 bytes
    /// (1023 isochronous).
    pub(crate) full_speed: bool,
    pub(crate) stalled: BTreeSet<u8>,
    /// IN transfers by endpoint address: the bytes, and the ZLP flag.
    pub(crate) sent: BTreeMap<u8, Vec<(Vec<u8>, bool)>>,
    /// OUT packets waiting to be received, by endpoint address.
    pub(crate) packets: BTreeMap<u8, VecDeque<Vec<u8>>>,
    /// While set, IN transfers wait: the host is not polling.
    pub(crate) hold_in: bool,
    /// How many endpoints the driver gives out before refusing.
    pub(crate) endpoint_limit: usize,
    pub(crate) allocated: usize,
}

pub(crate) type Shared = Rc<RefCell<Host>>;

pub(crate) fn host() -> Shared {
    Rc::new(RefCell::new(Host {
        endpoint_limit: usize::MAX,
        ..Host::default()
    }))
}

#[derive(Debug)]
pub(crate) struct FakeDriver(pub(crate) Shared);

#[derive(Debug)]
pub(crate) struct FakeBus(Shared);

#[derive(Debug)]
pub(crate) struct FakeEndpoint {
    host: Shared,
    info: EndpointInfo,
}

impl FakeDriver {
    fn alloc(&self, config: &EndpointConfig) -> Result<FakeEndpoint, EndpointAllocError> {
        let mut host = self.0.borrow_mut();
        if host.allocated >= host.endpoint_limit {
            return Err(EndpointAllocError);
        }
        host.allocated += 1;
        let address = config.addr.ok_or(EndpointAllocError)?;
        Ok(FakeEndpoint {
            host: Rc::clone(&self.0),
            info: EndpointInfo::new(
                address,
                config.ep_type,
                config.max_packet_size,
                config.interval,
            ),
        })
    }
}

impl Driver<'static> for FakeDriver {
    type EndpointOut = FakeEndpoint;
    type EndpointIn = FakeEndpoint;
    type Bus = FakeBus;

    fn max_speed(&self) -> Speed {
        Speed::High
    }

    fn alloc_endpoint_out(
        &mut self,
        config: &EndpointConfig,
    ) -> Result<FakeEndpoint, EndpointAllocError> {
        self.alloc(config)
    }

    fn alloc_endpoint_in(
        &mut self,
        config: &EndpointConfig,
    ) -> Result<FakeEndpoint, EndpointAllocError> {
        self.alloc(config)
    }

    fn start(self, _control_max_packet_size: u16) -> FakeBus {
        FakeBus(self.0)
    }
}

impl Bus for FakeBus {
    async fn enable(&mut self) {}

    async fn disable(&mut self) {}

    async fn poll(&mut self) -> Event {
        poll_fn(|_| {
            self.0
                .borrow_mut()
                .events
                .pop_front()
                .map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }

    fn control_max_packet_size(&self) -> usize {
        64
    }

    async fn control_data_out(&mut self, buf: &mut [u8]) -> Result<usize, EndpointError> {
        let data = self
            .0
            .borrow_mut()
            .control_out
            .pop_front()
            .ok_or(EndpointError::Disabled)?;
        if data.len() > buf.len() {
            return Err(EndpointError::BufferOverflow);
        }
        buf[..data.len()].copy_from_slice(&data);
        Ok(data.len())
    }

    async fn control_data_in(
        &mut self,
        data: &[u8],
        needs_zlp: bool,
    ) -> Result<(), EndpointDisabledError> {
        self.0
            .borrow_mut()
            .control_in
            .push((data.to_vec(), needs_zlp));
        Ok(())
    }

    async fn control_accept(&mut self) {
        self.0.borrow_mut().accepted += 1;
    }

    async fn control_reject(&mut self) {
        self.0.borrow_mut().rejected += 1;
    }

    async fn control_accept_set_address(&mut self, addr: u8) {
        let mut host = self.0.borrow_mut();
        host.address = Some(addr);
        host.accepted += 1;
    }

    async fn endpoint_set_enabled(&mut self, ep_addr: EndpointAddress, enabled: bool) {
        let mut host = self.0.borrow_mut();
        let address = u8::from(ep_addr);
        if enabled {
            let _new = host.enabled.insert(address);
            *host.enables.entry(address).or_default() += 1;
        } else {
            let _was = host.enabled.remove(&address);
        }
    }

    fn endpoint_is_enabled(&mut self, ep_addr: EndpointAddress) -> bool {
        self.0.borrow().enabled.contains(&u8::from(ep_addr))
    }

    async fn endpoint_set_stalled(&mut self, ep_addr: EndpointAddress, stalled: bool) {
        let mut host = self.0.borrow_mut();
        let address = u8::from(ep_addr);
        if stalled {
            let _new = host.stalled.insert(address);
        } else {
            let _was = host.stalled.remove(&address);
        }
    }

    fn endpoint_is_stalled(&mut self, ep_addr: EndpointAddress) -> bool {
        self.0.borrow().stalled.contains(&u8::from(ep_addr))
    }

    async fn remote_wakeup(&mut self) -> Result<(), Unsupported> {
        Err(Unsupported)
    }
}

impl FakeEndpoint {
    fn address(&self) -> u8 {
        u8::from(self.info.addr)
    }

    fn is_enabled_now(&self) -> bool {
        self.host.borrow().enabled.contains(&self.address())
    }
}

impl Endpoint for FakeEndpoint {
    fn info(&self) -> EndpointInfo {
        self.info
    }

    async fn wait_enabled(&mut self) {
        poll_fn(|_| {
            if self.is_enabled_now() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    fn is_enabled(&self) -> bool {
        self.is_enabled_now()
    }

    async fn set_stalled(&mut self, stalled: bool) {
        let address = self.address();
        let mut host = self.host.borrow_mut();
        if stalled {
            let _new = host.stalled.insert(address);
        } else {
            let _was = host.stalled.remove(&address);
        }
    }

    fn is_stalled(&self) -> bool {
        self.host.borrow().stalled.contains(&self.address())
    }
}

impl EndpointIn for FakeEndpoint {
    async fn write_transfer(&mut self, buf: &[u8], needs_zlp: bool) -> Result<(), EndpointError> {
        let address = self.address();
        poll_fn(|_| {
            let mut host = self.host.borrow_mut();
            if !host.enabled.contains(&address) {
                return Poll::Ready(Err(EndpointError::Disabled));
            }
            if host.hold_in {
                return Poll::Pending;
            }
            host.sent
                .entry(address)
                .or_default()
                .push((buf.to_vec(), needs_zlp));
            Poll::Ready(Ok(()))
        })
        .await
    }
}

impl EndpointOut for FakeEndpoint {
    /// As the DWC2 driver does: whole packets go on into `buf` until a short
    /// one or `buf` is full, and a packet too long for what is left of
    /// `buf` stays where it is (an error if it is the first).
    async fn read_transfer(&mut self, buf: &mut [u8]) -> Result<usize, EndpointError> {
        let address = self.address();
        let isochronous = self.info.ep_type == EndpointType::Isochronous;
        poll_fn(|_| {
            let mut host = self.host.borrow_mut();
            if !host.enabled.contains(&address) {
                return Poll::Ready(Err(EndpointError::Disabled));
            }
            let limit = if isochronous { 1023 } else { 64 };
            let packet_size = if host.full_speed {
                usize::from(self.info.max_packet_size.min(limit))
            } else {
                usize::from(self.info.max_packet_size)
            };
            let Some(queue) = host.packets.get_mut(&address) else {
                return Poll::Pending;
            };
            join(queue, buf, packet_size, isochronous)
        })
        .await
    }
}

/// Take packets from `queue` into `buf` as the DWC2 driver joins them.
fn join(
    queue: &mut VecDeque<Vec<u8>>,
    buf: &mut [u8],
    packet_size: usize,
    isochronous: bool,
) -> Poll<Result<usize, EndpointError>> {
    let mut length = 0;
    let mut took = false;
    while let Some(packet) = queue.front() {
        if packet.len() > buf.len() - length {
            if length == 0 {
                return Poll::Ready(Err(EndpointError::BufferOverflow));
            }
            break;
        }
        let Some(packet) = queue.pop_front() else {
            break;
        };
        buf[length..length + packet.len()].copy_from_slice(&packet);
        length += packet.len();
        took = true;
        if isochronous || packet.len() < packet_size || buf.len() - length < packet_size {
            break;
        }
    }
    if took {
        Poll::Ready(Ok(length))
    } else {
        Poll::Pending
    }
}
