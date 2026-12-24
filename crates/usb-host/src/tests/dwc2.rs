//! The DWC2 driver against its model: bring-up into host mode, the root
//! port, control transfers a stage at a time, interrupt pipes restarted as
//! their lists run out, devices behind a high-speed hub, and buffers the
//! processor caches.

use std::vec::Vec;

use super::model::dwc2::{Dwc2, Memory, Regs, Shared, Time};
use super::model::{keyboard, sem_keyboard, usb2514b};
use crate::dwc2::{BASE_AREA_BYTES, Controller, MAX_PIPES, PIPE_DESCRIPTORS};
use crate::host::{Data, Endpoint, Error, Host, Packet, Place, RootReset, Target};
use crate::usb::{CONFIGURATION, DEVICE, Setup, Speed};
use crate::{Clock, MILLISECOND, Parts};

type Hc = Controller<Regs<Dwc2>, Memory<Dwc2>, Time<Dwc2>>;

const KEYS: Endpoint = Endpoint {
    number: 1,
    max_packet: 8,
    interval: 10,
};

fn parts(model: &Shared) -> Parts<Regs<Dwc2>, Memory<Dwc2>, Time<Dwc2>> {
    Parts {
        registers: Regs(model.clone()),
        memory: Memory(model.clone()),
        clock: Time(model.clone()),
    }
}

fn start(model: &Shared) -> Hc {
    Controller::start(parts(model))
        .map_err(|(error, _)| error)
        .expect("the controller starts")
}

fn start_error(model: &Shared) -> Option<Error> {
    Controller::start(parts(model))
        .err()
        .map(|(error, _)| error)
}

fn place(speed: Speed, route: u32, translator: Option<(u8, u8)>) -> Place {
    Place {
        root_port: 0,
        route,
        speed,
        translator,
    }
}

/// Address the device at `place` as `address` and configure it.
fn enumerate(hc: &mut Hc, place: &Place, address: u8) -> Target {
    let mut target = hc.open(place).expect("a target");
    let mut bytes = [0; 8];
    let got = hc
        .control(
            &target,
            &Setup::get_descriptor(DEVICE, 0, 0, 8),
            Data::In(&mut bytes),
        )
        .expect("the descriptor's start");
    assert_eq!(got, 8);
    hc.assign(&mut target, address, u16::from(bytes[7]))
        .expect("addressed");
    let _ = hc
        .control(&target, &Setup::set_configuration(1), Data::None)
        .expect("configured");
    target
}

/// The model with `device` on the root port, and the controller with it
/// reset, addressed and configured.
fn board(device: super::model::Device) -> (Shared, Hc, Target, usize) {
    let model = Dwc2::new();
    let speed = device.speed;
    let index = {
        let mut m = model.borrow_mut();
        let index = m.add(device);
        m.plug(index);
        index
    };
    let mut hc = start(&model);
    assert_eq!(hc.reset_root_port(), RootReset::Ready(speed));
    hc.clear_root_changes();
    let target = enumerate(&mut hc, &place(speed, 0, None), 1);
    (model, hc, target, index)
}

/// Let `millis` frames go by, serving the controller each: the packets.
fn run(hc: &mut Hc, millis: u64) -> Vec<Packet> {
    let mut packets = Vec::new();
    for _ in 0..millis {
        hc.clock().sleep_nanos(MILLISECOND);
        hc.service(|packet| packets.push(packet)).expect("served");
    }
    packets
}

fn no_violations(model: &Shared) {
    let m = model.borrow();
    assert!(m.violations.is_empty(), "{:#?}", m.violations);
}

fn key(n: u8) -> [u8; 8] {
    [0, 0, n, 0, 0, 0, 0, 0]
}

#[test]
fn the_core_comes_up_a_host_with_its_port_powered_and_its_fifos_split() {
    let model = Dwc2::new();
    let hc = start(&model);
    assert_eq!(hc.ports(), 1);
    let m = model.borrow();
    assert!(m.powered());
    assert_eq!(m.hcfg & (1 << 23), 1 << 23, "descriptor DMA");
    assert_eq!(m.hcfg & (1 << 26), 1 << 26, "the periodic schedule");
    let [receive, non_periodic, periodic] = m.fifos;
    assert_eq!(receive, 532, "two 1024-byte packets and a word a channel");
    assert_eq!(non_periodic >> 16, 128);
    assert_eq!((periodic >> 16) + receive + (non_periodic >> 16), 0x380);
    assert!(m.violations.is_empty(), "{:?}", m.violations);
}

#[test]
fn a_core_that_is_not_a_dwc2_cannot_host_or_has_no_descriptor_dma_is_refused() {
    let cases: [fn(&mut Dwc2); 4] = [
        |m| m.snpsid = 0x1234_5678,
        |m| m.hwcfg2 = (m.hwcfg2 & !7) | 4,
        |m| m.hwcfg2 &= !(3 << 3),
        |m| m.hwcfg4 &= !(1 << 30),
    ];
    for change in cases {
        let model = Dwc2::new();
        change(&mut model.borrow_mut());
        assert_eq!(start_error(&model), Some(Error::Unsupported));
    }
}

#[test]
fn too_little_memory_is_refused() {
    let model = Dwc2::new();
    model
        .borrow_mut()
        .area
        .memory
        .truncate(BASE_AREA_BYTES - 4096);
    assert_eq!(start_error(&model), Some(Error::Memory));
}

#[test]
fn a_root_port_reset_finds_a_device_of_each_speed_with_its_frame_interval() {
    let devices = [
        // What the core loaded: a UTMI PHY runs at 60 MHz at full and
        // low speed, though at 30 MHz at high speed.
        (keyboard(Speed::High), Speed::High, 3750),
        (keyboard(Speed::Full), Speed::Full, 60_000),
        (sem_keyboard(), Speed::Low, 60_000),
    ];
    for (device, speed, interval) in devices {
        let model = Dwc2::new();
        let mut hc = start(&model);
        assert_eq!(hc.reset_root_port(), RootReset::Gone);
        let index = model.borrow_mut().add(device);
        model.borrow_mut().plug(index);
        assert!(hc.root_port().connected && hc.root_port().changed);
        assert_eq!(hc.reset_root_port(), RootReset::Ready(speed));
        assert!(hc.root_port().enabled);
        hc.clear_root_changes();
        assert!(!hc.root_port().changed && hc.root_port().enabled);
        assert_eq!(model.borrow().hfir, interval);
        no_violations(&model);
    }
}

#[test]
fn control_transfers_read_a_configuration_longer_than_a_packet() {
    for device in [keyboard(Speed::High), keyboard(Speed::Full), sem_keyboard()] {
        let (model, mut hc, target, index) = board(device);
        let mut config = [0; 128];
        let total = model.borrow().world.devices[index].configuration.len();
        let got = hc
            .control(
                &target,
                &Setup::get_descriptor(CONFIGURATION, 0, 0, 128),
                Data::In(&mut config),
            )
            .expect("the configuration");
        assert_eq!(got, total);
        assert_eq!(
            &config[..got],
            &model.borrow().world.devices[index].configuration[..]
        );
        assert_eq!(model.borrow().world.devices[index].address, 1);
        no_violations(&model);
    }
}

#[test]
fn a_control_out_data_stage_reaches_the_device() {
    let (model, mut hc, target, index) = board(keyboard(Speed::Full));
    // SET_REPORT, an output report: the LEDs.
    let setup = Setup {
        request_type: 0x21,
        request: 0x09,
        value: 0x0200,
        index: 0,
        length: 1,
    };
    let _ = hc
        .control(&target, &setup, Data::Out(&[0b101]))
        .expect("sent");
    assert_eq!(
        model.borrow().world.devices[index].outputs,
        [(0, 0x0200, std::vec![0b101])]
    );
    no_violations(&model);
}

#[test]
fn a_stalled_request_fails_and_the_next_one_works() {
    let (model, mut hc, target, index) = board(keyboard(Speed::Full));
    model.borrow_mut().world.devices[index]
        .stall
        .push((0x80, 6));
    let mut bytes = [0; 18];
    let request = Setup::get_descriptor(DEVICE, 0, 0, 18);
    assert_eq!(
        hc.control(&target, &request, Data::In(&mut bytes)),
        Err(Error::Stall)
    );
    model.borrow_mut().world.devices[index].stall.clear();
    assert_eq!(hc.control(&target, &request, Data::In(&mut bytes)), Ok(18));
    no_violations(&model);
}

#[test]
fn a_device_that_is_gone_fails_its_transfer() {
    let (model, mut hc, target, _) = board(keyboard(Speed::Full));
    model.borrow_mut().unplug();
    let mut bytes = [0; 8];
    let result = hc.control(
        &target,
        &Setup::get_descriptor(DEVICE, 0, 0, 8),
        Data::In(&mut bytes),
    );
    assert_eq!(result, Err(Error::Transaction));
    assert!(!hc.root_port().connected && hc.root_port().changed);
}

#[test]
fn a_channel_that_will_not_halt_is_not_started_again_until_it_does() {
    let (model, mut hc, target, _) = board(keyboard(Speed::Full));
    let request = Setup::get_descriptor(DEVICE, 0, 0, 18);
    let mut bytes = [0; 18];
    model.borrow_mut().wedged = true;
    assert_eq!(
        hc.control(&target, &request, Data::In(&mut bytes)),
        Err(Error::Timeout)
    );
    let transfers = model.borrow().transfers;
    assert_eq!(
        hc.control(&target, &request, Data::In(&mut bytes)),
        Err(Error::Timeout)
    );
    assert_eq!(model.borrow().transfers, transfers, "nothing more was sent");
    model.borrow_mut().wedged = false;
    assert_eq!(hc.control(&target, &request, Data::In(&mut bytes)), Ok(18));
    no_violations(&model);
}

#[test]
fn a_target_the_driver_cannot_serve_is_refused() {
    let (model, mut hc, target, _) = board(keyboard(Speed::Full));
    let request = Setup::get_descriptor(DEVICE, 0, 0, 18);
    let mut bytes = [0; 18];
    let transfers = model.borrow().transfers;
    let large = Target {
        max_packet: 1024,
        ..target
    };
    assert_eq!(
        hc.control(&large, &request, Data::In(&mut bytes)),
        Err(Error::Unsupported)
    );
    let split = Target {
        translator: Some((1, 1)),
        ..target
    };
    assert_eq!(
        hc.control(&split, &request, Data::In(&mut bytes)),
        Err(Error::Unsupported)
    );
    assert_eq!(model.borrow().transfers, transfers);
    no_violations(&model);
}

#[test]
fn an_interrupt_pipe_delivers_every_report_in_order_across_restarts() {
    for device in [keyboard(Speed::High), keyboard(Speed::Full), sem_keyboard()] {
        let (model, mut hc, target, index) = board(device);
        let pipe = hc.open_pipe(&target, &KEYS).expect("a pipe");
        // More than a list holds, so the channel runs out and starts again,
        // its toggle carried over.
        let count = 3 * PIPE_DESCRIPTORS + 1;
        for n in 0..count {
            model.borrow_mut().report(index, 1, &key(n as u8));
        }
        let packets = run(&mut hc, 40);
        let keys: Vec<u8> = packets.iter().map(|p| p.bytes[2]).collect();
        assert_eq!(keys, (0..count as u8).collect::<Vec<_>>());
        assert!(packets.iter().all(|p| p.pipe == pipe && p.len == 8));
        no_violations(&model);
    }
}

#[test]
fn a_pipe_that_keeps_stalling_stops_and_one_that_stalls_once_recovers() {
    let (model, mut hc, target, index) = board(keyboard(Speed::Full));
    let pipe = hc.open_pipe(&target, &KEYS).expect("a pipe");
    model.borrow_mut().stall_next = 1;
    model.borrow_mut().report(index, 1, &key(4));
    let packets = run(&mut hc, 10);
    assert_eq!(packets.len(), 1, "the report after the stall");
    assert!(!hc.pipe_stopped(pipe));

    model.borrow_mut().world.devices[index].stall_interrupts = true;
    let _ = run(&mut hc, 20);
    assert!(hc.pipe_stopped(pipe));
    no_violations(&model);
}

#[test]
fn a_closed_pipe_leaves_the_frames_and_its_channel_stops() {
    let (model, mut hc, target, index) = board(keyboard(Speed::High));
    let pipe = hc.open_pipe(&target, &KEYS).expect("a pipe");
    let bit = 1 << (pipe + 1);
    assert!(
        model
            .borrow()
            .frame_list()
            .iter()
            .all(|entry| entry & bit != 0)
    );
    hc.close_pipe(pipe);
    assert!(
        model
            .borrow()
            .frame_list()
            .iter()
            .all(|entry| entry & bit == 0)
    );
    assert!(!model.borrow().running(pipe + 1));
    model.borrow_mut().report(index, 1, &key(9));
    assert!(run(&mut hc, 5).is_empty());
    let again = hc.open_pipe(&target, &KEYS).expect("the slot again");
    assert_eq!(again, pipe);
    assert_eq!(run(&mut hc, 5).len(), 1);
    no_violations(&model);
}

#[test]
fn pipes_run_out_at_max_pipes() {
    let (model, mut hc, target, _) = board(keyboard(Speed::High));
    for _ in 0..MAX_PIPES {
        let _ = hc.open_pipe(&target, &KEYS).expect("a pipe");
    }
    assert_eq!(hc.open_pipe(&target, &KEYS), Err(Error::NoPipe));
    no_violations(&model);
}

/// Power and reset port `port` of the hub at `hub`, as the bus does.
fn reset_hub_port(hc: &mut Hc, hub: &Target, port: u16) {
    let feature = |request, value| Setup {
        request_type: 0x23,
        request,
        value,
        index: port,
        length: 0,
    };
    let _ = hc
        .control(hub, &feature(3, 8), Data::None)
        .expect("powered");
    let _ = hc.control(hub, &feature(3, 4), Data::None).expect("reset");
    hc.clock().sleep_nanos(30 * MILLISECOND);
    let mut status = [0; 4];
    let request = Setup {
        request_type: 0xA3,
        request: 0,
        value: 0,
        index: port,
        length: 4,
    };
    let _ = hc
        .control(hub, &request, Data::In(&mut status))
        .expect("the port's status");
    assert_eq!(status[0] & 3, 3, "port {port} connected and enabled");
}

#[test]
fn a_high_speed_hub_reaches_a_high_speed_device_and_refuses_a_full_speed_one() {
    let model = Dwc2::new();
    let (hub, fast, slow) = {
        let mut m = model.borrow_mut();
        let hub = m.add(usb2514b());
        let fast = m.add(keyboard(Speed::High));
        let slow = m.add(keyboard(Speed::Full));
        m.plug(hub);
        m.world.plug(hub, 1, fast);
        m.world.plug(hub, 2, slow);
        (hub, fast, slow)
    };
    let mut hc = start(&model);
    assert_eq!(hc.reset_root_port(), RootReset::Ready(Speed::High));
    let hub_target = enumerate(&mut hc, &place(Speed::High, 0, None), 1);
    reset_hub_port(&mut hc, &hub_target, 1);
    let target = enumerate(&mut hc, &place(Speed::High, 1, None), 2);
    assert_eq!(model.borrow().world.devices[fast].configured, 1);
    let _ = hc.open_pipe(&target, &KEYS).expect("a pipe");
    model.borrow_mut().report(fast, 1, &key(7));
    assert_eq!(run(&mut hc, 5).len(), 1);

    reset_hub_port(&mut hc, &hub_target, 2);
    assert_eq!(
        hc.open(&place(Speed::Full, 2, Some((1, 2)))),
        Err(Error::Unsupported)
    );
    assert_eq!(model.borrow().world.devices[slow].setups.len(), 0);
    assert_eq!(model.borrow().world.devices[hub].address, 1);
    no_violations(&model);
}

#[test]
fn shutdown_halts_every_channel_and_powers_the_port_off() {
    let (model, mut hc, target, _) = board(keyboard(Speed::Full));
    let pipe = hc.open_pipe(&target, &KEYS).expect("a pipe");
    let _parts = hc
        .shutdown()
        .map_err(|_| "a channel would not halt")
        .expect("stopped");
    let m = model.borrow();
    assert!(!m.running(pipe + 1));
    assert!(!m.powered());
    assert!(m.violations.is_empty(), "{:?}", m.violations);
}
