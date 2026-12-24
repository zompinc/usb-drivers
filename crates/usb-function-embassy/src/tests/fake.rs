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
    EndpointDisabledError, EndpointError, EndpointIn, EndpointInfo, EndpointOut, Event, Speed,
    Unsupported,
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
    /// How many times each endpoint was enabled, and disabled. A disable
    /// aborts the transfer under way, as the DWC2 driver's does.
    pub(crate) enables: BTreeMap<u8, usize>,
    pub(crate) disables: BTreeMap<u8, usize>,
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
        let length = data.len().min(buf.len());
        buf[..length].copy_from_slice(&data[..length]);
        Ok(length)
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
            *host.disables.entry(address).or_default() += 1;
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

    fn disables(&self) -> usize {
        self.host
            .borrow()
            .disables
            .get(&self.address())
            .copied()
            .unwrap_or(0)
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
        let disables = self.disables();
        poll_fn(|_| {
            let mut host = self.host.borrow_mut();
            let aborted = host.disables.get(&address).copied().unwrap_or(0) != disables;
            if !host.enabled.contains(&address) || aborted {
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
    async fn read_transfer(&mut self, buf: &mut [u8]) -> Result<usize, EndpointError> {
        let address = self.address();
        poll_fn(|_| {
            let mut host = self.host.borrow_mut();
            if !host.enabled.contains(&address) {
                return Poll::Ready(Err(EndpointError::Disabled));
            }
            let Some(queue) = host.packets.get_mut(&address) else {
                return Poll::Pending;
            };
            // As the DWC2 driver does, a packet too long for `buf` stays
            // where it is.
            if queue.front().is_some_and(|packet| packet.len() > buf.len()) {
                return Poll::Ready(Err(EndpointError::BufferOverflow));
            }
            let Some(packet) = queue.pop_front() else {
                return Poll::Pending;
            };
            buf[..packet.len()].copy_from_slice(&packet);
            Poll::Ready(Ok(packet.len()))
        })
        .await
    }
}
