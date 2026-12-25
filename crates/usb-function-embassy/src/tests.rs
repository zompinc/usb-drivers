//! The adapter against an in-memory driver (`fake`): control requests
//! reach the function and its answers the host, configurations enable
//! their endpoints, and each transfer type moves as [`Endpoints`] says.

mod fake;

use std::collections::VecDeque;
use std::vec;
use std::vec::Vec;

use core::convert::Infallible;
use core::future::Future;
use core::pin::{Pin, pin};

use embassy_usb_driver::Event;
use usb_function::{
    Effect, EndpointInfo, Endpoints, Function, Reply, Setup, Speed, Status, TransferKind,
};

use crate::{Port, State, run};
use fake::{FakeDriver, Shared};

const BULK_IN: u8 = 0x81;
const BULK_OUT: u8 = 0x01;
const ISO_IN: u8 = 0x82;
const ISO_OUT: u8 = 0x02;
const INTERRUPT_IN: u8 = 0x83;

const fn endpoint(address: u8, kind: TransferKind, max_packet: u16, interval: u8) -> EndpointInfo {
    EndpointInfo {
        address,
        kind,
        max_packet,
        interval,
    }
}

/// Configuration 1: a bulk pair and an interrupt IN endpoint.
const BASE: [EndpointInfo; 3] = [
    endpoint(BULK_IN, TransferKind::Bulk, 512, 0),
    endpoint(BULK_OUT, TransferKind::Bulk, 512, 0),
    endpoint(INTERRUPT_IN, TransferKind::Interrupt, 16, 4),
];

/// Configuration 1 at full speed.
const BASE_FULL_SPEED: [EndpointInfo; 3] = [
    endpoint(BULK_IN, TransferKind::Bulk, 64, 0),
    endpoint(BULK_OUT, TransferKind::Bulk, 64, 0),
    endpoint(INTERRUPT_IN, TransferKind::Interrupt, 16, 4),
];

/// Interface 1's alternate setting 1 adds an isochronous pair.
const STREAMING: [EndpointInfo; 5] = [
    BASE[0],
    BASE[1],
    BASE[2],
    endpoint(ISO_IN, TransferKind::Isochronous, 16, 1),
    endpoint(ISO_OUT, TransferKind::Isochronous, 16, 1),
];

/// Alternate setting 2: the same isochronous addresses, smaller packets.
const STREAMING_SMALL: [EndpointInfo; 5] = [
    BASE[0],
    BASE[1],
    BASE[2],
    endpoint(ISO_IN, TransferKind::Isochronous, 8, 1),
    endpoint(ISO_OUT, TransferKind::Isochronous, 8, 1),
];

const BUFFER: usize = 2048;

type Pump<'a> = dyn Future<Output = Infallible> + 'a;

/// A function that answers what the tests ask, and records what it saw.
#[derive(Debug, Default)]
struct TestFunction {
    resets: usize,
    speed: Option<Speed>,
    configuration: u8,
    alternate: u8,
    out_data: Vec<u8>,
}

/// What `GET_DESCRIPTOR` answers: 100 bytes.
const DESCRIPTOR: [u8; 100] = [0x5A; 100];

impl Function for TestFunction {
    fn reset(&mut self) {
        self.resets += 1;
        self.configuration = 0;
        self.alternate = 0;
    }

    fn set_speed(&mut self, speed: Speed) {
        self.speed = Some(speed);
    }

    fn setup(&mut self, setup: &Setup) -> Reply<'_> {
        let [value, _] = setup.value.to_le_bytes();
        match (setup.request_type, setup.request) {
            (0x80, 6) => Reply::In(&DESCRIPTOR),
            (0x00, 5) => Reply::Ack(Effect::Address(value)),
            (0x00, 9) => {
                self.configuration = value;
                self.alternate = 0;
                Reply::Ack(Effect::Configure(value))
            }
            (0x01, 11) => {
                self.alternate = value;
                Reply::Ack(Effect::Interface {
                    interface: 1,
                    alternate: value,
                })
            }
            (0x02, 3) => Reply::Ack(Effect::Halt {
                endpoint: setup.index.to_le_bytes()[0],
                halted: true,
            }),
            (0x21, 0x20) => Reply::Out(usize::from(setup.length)),
            _ => Reply::Stall,
        }
    }

    fn out_data(&mut self, data: &[u8]) -> Status {
        self.out_data = data.to_vec();
        if data.first() == Some(&0xFF) {
            Status::Stall
        } else {
            Status::Ack
        }
    }

    fn endpoints(&self) -> &[EndpointInfo] {
        match (self.configuration, self.alternate) {
            (0, _) => &[],
            (_, 0) if self.speed == Some(Speed::Full) => &BASE_FULL_SPEED,
            (_, 0) => &BASE,
            (_, 1) => &STREAMING,
            _ => &STREAMING_SMALL,
        }
    }
}

fn setup(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> Event {
    let [value_low, value_high] = value.to_le_bytes();
    let [index_low, index_high] = index.to_le_bytes();
    let [length_low, length_high] = length.to_le_bytes();
    Event::Setup([
        request_type,
        request,
        value_low,
        value_high,
        index_low,
        index_high,
        length_low,
        length_high,
    ])
}

/// The device under test: the program's side, the driver's future, the
/// function and the host.
struct Device<'s> {
    port: Port<'s, 5, BUFFER>,
    pump: Pin<&'s mut Pump<'s>>,
    function: TestFunction,
    host: Shared,
}

impl Device<'_> {
    /// Poll as a program's loop would, a few times over.
    fn step(&mut self) {
        for _ in 0..4 {
            self.port.poll(self.pump.as_mut(), &mut self.function);
        }
    }

    /// Queue `event` from the host and let the device handle it.
    fn host_does(&mut self, event: Event) {
        self.host.borrow_mut().events.push_back(event);
        self.step();
    }

    fn configure(&mut self) {
        self.host_does(Event::Reset(embassy_usb_driver::Speed::High));
        self.host_does(setup(0x00, 9, 1, 0, 0));
    }

    fn stream(&mut self) {
        self.configure();
        self.host_does(setup(0x01, 11, 1, 1, 0));
    }

    fn sent(&self, address: u8) -> Vec<(Vec<u8>, bool)> {
        self.host
            .borrow()
            .sent
            .get(&address)
            .cloned()
            .unwrap_or_default()
    }

    fn enabled(&self, address: u8) -> bool {
        self.host.borrow().enabled.contains(&address)
    }

    fn queue_out(&self, address: u8, packets: &[&[u8]]) {
        let mut host = self.host.borrow_mut();
        let queue = host.packets.entry(address).or_default();
        for packet in packets {
            queue.push_back(packet.to_vec());
        }
    }

    fn enables(&self, address: u8) -> usize {
        self.host
            .borrow()
            .enables
            .get(&address)
            .copied()
            .unwrap_or(0)
    }

    fn out_waiting(&self, address: u8) -> usize {
        self.host
            .borrow()
            .packets
            .get(&address)
            .map_or(0, VecDeque::len)
    }
}

/// Run `test` on a device with every endpoint of [`STREAMING`], from a
/// driver that gives out `limit` endpoints.
fn with_device(limit: usize, test: impl FnOnce(&mut Device<'_>)) {
    let host = fake::host();
    host.borrow_mut().endpoint_limit = limit;
    let state = State::<5, BUFFER>::new(STREAMING);
    let mut pump = pin!(run(FakeDriver(host.clone()), &state));
    let mut device = Device {
        port: Port::new(&state),
        pump: pump.as_mut(),
        function: TestFunction::default(),
        host,
    };
    device.step();
    test(&mut device);
}

fn device(test: impl FnOnce(&mut Device<'_>)) {
    with_device(usize::MAX, test);
}

// -- Control -----------------------------------------------------------------

#[test]
fn a_reset_reaches_the_function_with_its_speed() {
    device(|device| {
        device.host_does(Event::Reset(embassy_usb_driver::Speed::High));
        assert_eq!(device.function.resets, 1);
        assert_eq!(device.function.speed, Some(Speed::High));
        device.host_does(Event::Reset(embassy_usb_driver::Speed::Full));
        assert_eq!(device.function.speed, Some(Speed::Full));
    });
}

#[test]
fn an_in_request_is_answered_with_the_function_s_bytes_cut_to_w_length() {
    device(|device| {
        device.host_does(setup(0x80, 6, 0x0200, 0, 255));
        device.host_does(setup(0x80, 6, 0x0200, 0, 9));
        assert_eq!(
            device.host.borrow().control_in,
            vec![
                (DESCRIPTOR.to_vec(), false),
                (DESCRIPTOR[..9].to_vec(), false)
            ]
        );
    });
}

#[test]
fn a_short_in_stage_of_whole_packets_asks_for_a_zero_length_packet() {
    device(|device| {
        device.host_does(setup(0x80, 6, 0x0200, 0, 64));
        device.host_does(setup(0x80, 6, 0x0200, 0, 100));
        device.host_does(setup(0x80, 6, 0x0200, 0, 128));
        let flags: Vec<bool> = device
            .host
            .borrow()
            .control_in
            .iter()
            .map(|(_, zero)| *zero)
            .collect();
        assert_eq!(
            flags,
            vec![false, false, false],
            "none is short of whole packets"
        );
    });
}

#[test]
fn set_address_takes_the_address_in_its_status_stage() {
    device(|device| {
        device.host_does(setup(0x00, 5, 7, 0, 0));
        assert_eq!(device.host.borrow().address, Some(7));
    });
}

#[test]
fn an_unknown_request_is_stalled() {
    device(|device| {
        device.host_does(setup(0xC0, 0x42, 0, 0, 4));
        let host = device.host.borrow();
        assert_eq!(host.rejected, 1);
        assert!(host.control_in.is_empty(), "nothing is sent for a stall");
    });
}

#[test]
fn an_out_data_stage_reaches_the_function_and_its_status_the_host() {
    device(|device| {
        device
            .host
            .borrow_mut()
            .control_out
            .push_back(vec![1, 2, 3]);
        device.host_does(setup(0x21, 0x20, 0, 0, 3));
        assert_eq!(device.function.out_data, vec![1, 2, 3]);
        assert_eq!(device.host.borrow().accepted, 1);

        device.host.borrow_mut().control_out.push_back(vec![0xFF]);
        device.host_does(setup(0x21, 0x20, 0, 0, 1));
        assert_eq!(device.host.borrow().rejected, 1);
    });
}

#[test]
fn a_halt_stalls_the_endpoint_before_the_status_stage() {
    device(|device| {
        device.configure();
        device.host_does(setup(0x02, 3, 0, u16::from(BULK_IN), 0));
        let host = device.host.borrow();
        assert!(host.stalled.contains(&BULK_IN), "the endpoint is halted");
        assert_eq!(host.accepted, 2, "SET_CONFIGURATION and SET_FEATURE");
    });
}

// -- Configurations ----------------------------------------------------------

#[test]
fn a_configuration_enables_its_endpoints_and_0_disables_them() {
    device(|device| {
        device.configure();
        let enabled: Vec<u8> = device.host.borrow().enabled.iter().copied().collect();
        assert_eq!(enabled, vec![BULK_OUT, BULK_IN, INTERRUPT_IN]);

        device.host_does(setup(0x00, 9, 0, 0, 0));
        assert!(device.host.borrow().enabled.is_empty(), "all disabled");
    });
}

#[test]
fn an_alternate_setting_enables_and_disables_its_endpoints() {
    device(|device| {
        device.stream();
        assert!(device.enabled(ISO_IN), "on at 1");
        assert!(device.enabled(ISO_OUT), "on at 1");
        device.host_does(setup(0x01, 11, 0, 1, 0));
        assert!(!device.enabled(ISO_IN), "off at 0");
        assert!(device.enabled(BULK_IN), "kept");
    });
}

#[test]
fn a_reset_disables_every_endpoint() {
    device(|device| {
        device.stream();
        device.host_does(Event::Reset(embassy_usb_driver::Speed::High));
        assert!(device.host.borrow().enabled.is_empty(), "all disabled");
        assert_eq!(device.port.write(BULK_IN, &[1]), Ok(0));
    });
}

#[test]
fn an_endpoint_the_driver_did_not_give_out_stays_disabled() {
    // The driver gives out the first four of STREAMING's five.
    with_device(4, |device| {
        device.stream();
        assert!(device.enabled(ISO_IN), "allocated");
        assert!(!device.enabled(ISO_OUT), "not allocated, so never enabled");
        assert_eq!(device.port.iso_read(ISO_OUT, &mut [0; 16]), Ok(None));
    });
}

#[test]
fn nothing_moves_before_the_host_configures() {
    device(|device| {
        assert_eq!(device.port.write(BULK_IN, &[1, 2]), Ok(0));
        assert_eq!(device.port.read(BULK_OUT, &mut [0; 4]), Ok(0));
        assert_eq!(device.port.iso_write(ISO_IN, &[1]), Ok(false));
        assert_eq!(device.port.iso_space(ISO_IN), 0);
    });
}

// -- Bulk and interrupt --------------------------------------------------------

#[test]
fn a_bulk_write_goes_as_one_transfer_asking_for_a_zero_length_packet() {
    device(|device| {
        device.configure();
        assert_eq!(device.port.write(BULK_IN, &[1; 1024]), Ok(1024));
        device.step();
        assert_eq!(device.port.write(BULK_IN, &[2; 100]), Ok(100));
        device.step();
        assert_eq!(
            device.sent(BULK_IN),
            vec![(vec![1; 1024], true), (vec![2; 100], true)],
            "the driver adds the packet only after whole packets"
        );
        assert_eq!(device.port.pending(BULK_IN), 0);
    });
}

#[test]
fn zero_length_packets_can_be_turned_off() {
    device(|device| {
        device.configure();
        device.port.set_zero_length_packets(BULK_IN, false);
        assert_eq!(device.port.write(BULK_IN, &[1; 512]), Ok(512));
        device.step();
        assert_eq!(device.sent(BULK_IN), vec![(vec![1; 512], false)]);
    });
}

#[test]
fn bytes_written_during_a_transfer_go_as_the_next() {
    device(|device| {
        device.configure();
        device.host.borrow_mut().hold_in = true;
        assert_eq!(device.port.write(BULK_IN, &[1; 10]), Ok(10));
        device.step();
        assert_eq!(device.port.write(BULK_IN, &[2; 5]), Ok(5));
        assert_eq!(device.port.pending(BULK_IN), 15, "in flight and queued");
        device.host.borrow_mut().hold_in = false;
        device.step();
        assert_eq!(
            device.sent(BULK_IN),
            vec![(vec![1; 10], true), (vec![2; 5], true)]
        );
    });
}

#[test]
fn a_bulk_write_takes_only_what_fits() {
    device(|device| {
        device.configure();
        device.host.borrow_mut().hold_in = true;
        assert_eq!(device.port.write(BULK_IN, &[1; 3000]), Ok(BUFFER));
        assert_eq!(device.port.write(BULK_IN, &[1; 1]), Ok(0), "full");
    });
}

#[test]
fn bulk_out_is_a_byte_stream() {
    device(|device| {
        device.configure();
        device.queue_out(BULK_OUT, &[&[1, 2, 3], &[4, 5]]);
        device.step();
        let mut bytes = [0; 4];
        assert_eq!(device.port.read(BULK_OUT, &mut bytes), Ok(4));
        assert_eq!(bytes, [1, 2, 3, 4]);
        assert_eq!(device.port.read(BULK_OUT, &mut bytes), Ok(1));
        assert_eq!(bytes[0], 5);
        assert_eq!(device.port.read(BULK_OUT, &mut bytes), Ok(0));
    });
}

#[test]
fn bulk_out_receives_only_while_there_is_room() {
    device(|device| {
        device.configure();
        let packets: Vec<Vec<u8>> = (0..5).map(|value| vec![value; 512]).collect();
        let packets: Vec<&[u8]> = packets.iter().map(Vec::as_slice).collect();
        device.queue_out(BULK_OUT, &packets);
        device.step();
        assert_eq!(device.out_waiting(BULK_OUT), 1, "four fill the buffer");
        let mut bytes = [0xEE; 512];
        assert_eq!(device.port.read(BULK_OUT, &mut bytes), Ok(512));
        assert_eq!(bytes, [0; 512]);
        device.step();
        assert_eq!(device.out_waiting(BULK_OUT), 0, "room for the fifth");
    });
}

#[test]
fn an_interrupt_write_is_one_message_at_a_time() {
    device(|device| {
        device.configure();
        device.host.borrow_mut().hold_in = true;
        assert_eq!(device.port.write(INTERRUPT_IN, &[7; 12]), Ok(12));
        assert_eq!(device.port.write(INTERRUPT_IN, &[8; 12]), Ok(0), "busy");
        device.host.borrow_mut().hold_in = false;
        device.step();
        assert_eq!(device.port.write(INTERRUPT_IN, &[8; 12]), Ok(12));
        device.step();
        assert_eq!(
            device.sent(INTERRUPT_IN),
            vec![(vec![7; 12], false), (vec![8; 12], false)],
            "no zero-length packet on an interrupt endpoint"
        );
    });
}

// -- Isochronous -------------------------------------------------------------

#[test]
fn an_isochronous_write_is_one_packet_each() {
    device(|device| {
        device.stream();
        assert_eq!(device.port.iso_space(ISO_IN), BUFFER / 18);
        assert_eq!(device.port.iso_write(ISO_IN, &[1; 16]), Ok(true));
        assert_eq!(device.port.iso_write(ISO_IN, &[2; 4]), Ok(true));
        assert_eq!(
            device.port.iso_write(ISO_IN, &[0; 17]),
            Ok(false),
            "too big"
        );
        device.step();
        assert_eq!(
            device.sent(ISO_IN),
            vec![(vec![1; 16], false), (vec![2; 4], false)]
        );
    });
}

#[test]
fn isochronous_packets_keep_their_boundaries_and_a_long_one_is_cut() {
    device(|device| {
        device.stream();
        device.queue_out(ISO_OUT, &[&[1, 2, 3], &[], &[4; 16]]);
        device.step();
        let mut bytes = [0; 8];
        assert_eq!(device.port.iso_read(ISO_OUT, &mut bytes), Ok(Some(3)));
        assert_eq!(bytes[..3], [1, 2, 3]);
        assert_eq!(device.port.iso_read(ISO_OUT, &mut bytes), Ok(Some(0)));
        assert_eq!(device.port.iso_read(ISO_OUT, &mut bytes), Ok(Some(8)));
        assert_eq!(device.port.iso_read(ISO_OUT, &mut bytes), Ok(None));
    });
}

// -- A hostile host ----------------------------------------------------------

#[test]
fn a_halt_of_an_endpoint_the_driver_did_not_give_out_leaves_the_driver_alone() {
    with_device(4, |device| {
        device.stream();
        // The function acknowledges both; the driver has neither endpoint,
        // and would assert on the second's index.
        device.host_does(setup(0x02, 3, 0, u16::from(ISO_OUT), 0));
        device.host_does(setup(0x02, 3, 0, 0x8F, 0));
        let host = device.host.borrow();
        assert!(
            host.stalled.is_empty(),
            "nothing halted: {:?}",
            host.stalled
        );
        assert_eq!(host.rejected, 0, "the function's answer stands");
    });
}

#[test]
fn a_packet_larger_than_the_setting_s_does_not_stop_the_endpoint() {
    device(|device| {
        device.stream();
        device.host_does(setup(0x01, 11, 2, 1, 0));
        device.queue_out(ISO_OUT, &[&[1; 16], &[2; 8]]);
        device.step();
        assert_eq!(device.out_waiting(ISO_OUT), 0, "both received");
        let mut bytes = [0; 16];
        assert_eq!(
            device.port.iso_read(ISO_OUT, &mut bytes),
            Ok(Some(8)),
            "cut"
        );
        assert_eq!(device.port.iso_read(ISO_OUT, &mut bytes), Ok(Some(8)));
    });
}

#[test]
fn another_setting_of_the_same_endpoint_restarts_it() {
    device(|device| {
        device.stream();
        assert_eq!(device.enables(ISO_IN), 1);
        device.host.borrow_mut().hold_in = true;
        assert_eq!(device.port.iso_write(ISO_IN, &[1; 16]), Ok(true));
        device.step();
        device.host_does(setup(0x01, 11, 2, 1, 0));
        assert_eq!(device.enables(ISO_IN), 2, "disabled and enabled again");
        device.host.borrow_mut().hold_in = false;
        device.step();
        assert!(
            device.sent(ISO_IN).is_empty(),
            "the old setting's packet is gone"
        );
    });
}

#[test]
fn a_repeated_configuration_clears_halts_and_restarts_endpoints() {
    device(|device| {
        device.configure();
        device.host_does(setup(0x02, 3, 0, u16::from(BULK_IN), 0));
        assert!(device.host.borrow().stalled.contains(&BULK_IN), "halted");
        device.host_does(setup(0x00, 9, 1, 0, 0));
        assert!(!device.host.borrow().stalled.contains(&BULK_IN), "cleared");
        assert_eq!(device.enables(BULK_IN), 2, "restarted");
    });
}

#[test]
fn an_out_data_stage_longer_than_asked_is_stalled() {
    device(|device| {
        device.host.borrow_mut().control_out.push_back(vec![1; 10]);
        device.host_does(setup(0x21, 0x20, 0, 0, 3));
        assert_eq!(device.host.borrow().rejected, 1);
    });
}

#[test]
fn an_abandoned_out_data_stage_is_not_stalled() {
    device(|device| {
        // The host sends a new SETUP instead of the data stage: the driver
        // reports the stage disabled, and a stall would hit the new request.
        device.host_does(setup(0x21, 0x20, 0, 0, 3));
        assert_eq!(device.host.borrow().rejected, 0);
    });
}

#[test]
fn full_speed_bulk_out_keeps_every_packet_the_driver_joins() {
    device(|device| {
        device.host.borrow_mut().full_speed = true;
        device.host_does(Event::Reset(embassy_usb_driver::Speed::Full));
        device.host_does(setup(0x00, 9, 1, 0, 0));
        device.queue_out(BULK_OUT, &[&[1; 64], &[2; 64], &[3; 10]]);
        device.step();
        let mut bytes = [0; 256];
        assert_eq!(device.port.read(BULK_OUT, &mut bytes), Ok(138));
        assert_eq!(bytes[64..128], [2; 64]);
    });
}

#[test]
fn empty_packets_one_after_another_do_not_hold_one_poll() {
    device(|device| {
        device.configure();
        let empty: Vec<&[u8]> = vec![&[]; 100];
        device.queue_out(BULK_OUT, &empty);
        device.port.poll(device.pump.as_mut(), &mut device.function);
        assert!(device.out_waiting(BULK_OUT) > 90, "a few per poll at most");
    });
}
