//! The DWC2 driver against its model, in both modes: bring-up into host
//! mode, the root port, control transfers a stage at a time, interrupt
//! pipes restarted as their lists run out (or polled a packet at a time),
//! devices behind a high-speed hub -- a full- or low-speed one through its
//! translator in buffer DMA mode -- and buffers the processor caches.

use std::vec::Vec;

use super::model::dwc2::{Dwc2, Memory, Regs, Shared, Time};
use super::model::{keyboard, sem_keyboard, sound_card, usb2514b};
use crate::dwc2::{BASE_AREA_BYTES, Controller, MAX_PIPES, Mode, PIPE_DESCRIPTORS};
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

const MODES: [Mode; 2] = [Mode::Descriptor, Mode::Buffer];

fn start(model: &Shared) -> Hc {
    start_in(model, Mode::Descriptor)
}

fn start_in(model: &Shared, mode: Mode) -> Hc {
    Controller::start_in(parts(model), mode)
        .map_err(|(error, _)| error)
        .expect("the controller starts")
}

fn start_error(model: &Shared, mode: Mode) -> Option<Error> {
    Controller::start_in(parts(model), mode)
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
    board_in(device, Mode::Descriptor)
}

/// As [`board`], the controller in `mode`.
fn board_in(device: super::model::Device, mode: Mode) -> (Shared, Hc, Target, usize) {
    let model = Dwc2::new();
    let speed = device.speed;
    let index = {
        let mut m = model.borrow_mut();
        let index = m.add(device);
        m.plug(index);
        index
    };
    let mut hc = start_in(&model, mode);
    assert_eq!(hc.reset_root_port(), RootReset::Ready(speed));
    hc.clear_root_changes();
    let target = enumerate(&mut hc, &place(speed, 0, None), 1);
    (model, hc, target, index)
}

/// Let `millis` frames go by, serving the controller each: the packets.
fn run(hc: &mut Hc, millis: u64) -> Vec<Packet> {
    serve(hc, millis, MILLISECOND)
}

/// Let `millis` frames go by, serving the controller every microframe, as
/// a pipe through a translator needs: the packets.
fn run_fast(hc: &mut Hc, millis: u64) -> Vec<Packet> {
    serve(hc, millis * 8, MILLISECOND / 8)
}

fn serve(hc: &mut Hc, times: u64, every: u64) -> Vec<Packet> {
    let mut packets = Vec::new();
    for _ in 0..times {
        hc.clock().sleep_nanos(every);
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
        assert_eq!(
            start_error(&model, Mode::Descriptor),
            Some(Error::Unsupported)
        );
    }
}

#[test]
fn a_core_without_descriptor_dma_comes_up_in_buffer_dma_mode() {
    let model = Dwc2::new();
    model.borrow_mut().hwcfg4 &= !(1 << 30);
    // What descriptor DMA mode left, which a soft reset need not clear.
    model.borrow_mut().hcfg |= (1 << 23) | (3 << 24) | (1 << 26);
    let _hc = start_in(&model, Mode::Buffer);
    let m = model.borrow();
    assert_eq!(m.hcfg & (1 << 23), 0, "no descriptor DMA");
    assert_eq!(m.hcfg & (3 << 24), 0, "no frame list size");
    assert_eq!(m.hcfg & (1 << 26), 0, "no frame list");
    assert!(m.powered());
    assert!(m.violations.is_empty(), "{:?}", m.violations);
}

#[test]
fn too_little_memory_is_refused() {
    let model = Dwc2::new();
    model
        .borrow_mut()
        .area
        .memory
        .truncate(BASE_AREA_BYTES - 4096);
    assert_eq!(start_error(&model, Mode::Descriptor), Some(Error::Memory));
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
    for (mode, device) in MODES.into_iter().flat_map(|mode| {
        [keyboard(Speed::High), keyboard(Speed::Full), sem_keyboard()].map(|device| (mode, device))
    }) {
        let (model, mut hc, target, index) = board_in(device, mode);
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
    for mode in MODES {
        let (model, mut hc, target, index) = board_in(keyboard(Speed::Full), mode);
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
}

#[test]
fn a_stalled_request_fails_and_the_next_one_works() {
    for mode in MODES {
        let (model, mut hc, target, index) = board_in(keyboard(Speed::Full), mode);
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
}

#[test]
fn a_device_that_is_gone_fails_its_transfer() {
    for mode in MODES {
        let (model, mut hc, target, _) = board_in(keyboard(Speed::Full), mode);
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
}

#[test]
fn a_channel_that_will_not_halt_is_not_started_again_until_it_does() {
    for mode in MODES {
        let (model, mut hc, target, _) = board_in(keyboard(Speed::Full), mode);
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
fn a_control_packet_size_no_device_has_is_refused() {
    for mode in MODES {
        let (model, mut hc, target, _) = board_in(keyboard(Speed::Full), mode);
        let request = Setup::get_descriptor(DEVICE, 0, 0, 18);
        let mut bytes = [0; 18];
        let transfers = model.borrow().transfers;
        for max_packet in [10, 63] {
            let odd = Target {
                max_packet,
                ..target
            };
            assert_eq!(
                hc.control(&odd, &request, Data::In(&mut bytes)),
                Err(Error::Unsupported),
                "{max_packet}"
            );
        }
        assert_eq!(model.borrow().transfers, transfers);
        no_violations(&model);
    }
}

#[test]
fn a_translator_at_a_hub_or_port_hcsplt_cannot_name_is_refused() {
    let (model, mut hc, _hub, _) = behind_a_hub(std::vec![keyboard(Speed::Full)]);
    let request = Setup::get_descriptor(DEVICE, 0, 0, 8);
    let mut bytes = [0; 8];
    let transfers = model.borrow().transfers;
    for translator in [(1, 0), (1, 128), (1, 129), (0, 1), (128, 1)] {
        let place = place(Speed::Full, 1, Some(translator));
        assert_eq!(hc.open(&place), Err(Error::Unsupported), "{translator:?}");
        let target = Target {
            address: 2,
            speed: Speed::Full,
            max_packet: 8,
            translator: Some(translator),
            slot: 0,
            route: 1,
            root_port: 0,
        };
        assert_eq!(
            hc.control(&target, &request, Data::In(&mut bytes)),
            Err(Error::Unsupported),
            "{translator:?}"
        );
        assert_eq!(hc.open_pipe(&target, &KEYS), Err(Error::Unsupported));
    }
    assert_eq!(model.borrow().transfers, transfers);
    no_violations(&model);
}

#[test]
fn a_split_control_transfer_gives_up_in_its_time_whatever_its_packets() {
    // A low-speed device: its configuration is eight packets.
    let (model, mut hc, hub, _) = behind_a_hub(std::vec![sem_keyboard()]);
    reset_hub_port(&mut hc, &hub, 1);
    let target = enumerate(&mut hc, &place(Speed::Low, 1, Some((1, 1))), 2);
    // A translator slow enough that each packet takes half a second: a
    // stage has a second, not a second a packet.
    model.borrow_mut().translator_delay = 4_000;
    let mut config = [0; 128];
    let began = hc.clock().now_nanos();
    let result = hc.control(
        &target,
        &Setup::get_descriptor(CONFIGURATION, 0, 0, 128),
        Data::In(&mut config),
    );
    let took = hc.clock().now_nanos() - began;
    assert_eq!(result, Err(Error::Timeout));
    assert!(took < 2500 * MILLISECOND, "{} ms", took / MILLISECOND);
}

#[test]
fn a_nyet_from_a_device_with_no_split_is_polled_again() {
    let (model, mut hc, target, index) = board_in(keyboard(Speed::High), Mode::Buffer);
    let _ = hc.open_pipe(&target, &KEYS).expect("a pipe");
    model.borrow_mut().nyet_next = 2;
    model.borrow_mut().report(index, 1, &key(5));
    let packets = run_fast(&mut hc, 10);
    assert_eq!(packets.iter().map(|p| p.bytes[2]).collect::<Vec<_>>(), [5]);
    no_violations(&model);
}

#[test]
fn a_pipe_on_a_channel_that_will_not_halt_is_refused() {
    for mode in MODES {
        let (model, mut hc, target, _) = board_in(keyboard(Speed::Full), mode);
        let pipe = hc.open_pipe(&target, &KEYS).expect("a pipe");
        model.borrow_mut().wedged = true;
        hc.close_pipe(pipe);
        assert_eq!(
            hc.open_pipe(&target, &KEYS),
            Err(Error::Timeout),
            "{mode:?}"
        );
    }
}

#[test]
fn an_interrupt_pipe_delivers_every_report_in_order_across_restarts() {
    for (mode, device) in MODES.into_iter().flat_map(|mode| {
        [keyboard(Speed::High), keyboard(Speed::Full), sem_keyboard()].map(|device| (mode, device))
    }) {
        let (model, mut hc, target, index) = board_in(device, mode);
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
    for mode in MODES {
        let (model, mut hc, target, index) = board_in(keyboard(Speed::Full), mode);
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
    for mode in MODES {
        let (model, mut hc, target, _) = board_in(keyboard(Speed::High), mode);
        for _ in 0..MAX_PIPES {
            let _ = hc.open_pipe(&target, &KEYS).expect("a pipe");
        }
        assert_eq!(hc.open_pipe(&target, &KEYS), Err(Error::NoPipe));
        no_violations(&model);
    }
}

#[test]
fn a_closed_pipe_in_buffer_dma_mode_stops_its_channel() {
    let (model, mut hc, target, index) = board_in(keyboard(Speed::High), Mode::Buffer);
    let pipe = hc.open_pipe(&target, &KEYS).expect("a pipe");
    hc.close_pipe(pipe);
    assert!(!model.borrow().running(pipe + 1));
    model.borrow_mut().report(index, 1, &key(9));
    assert!(run(&mut hc, 5).is_empty());
    let again = hc.open_pipe(&target, &KEYS).expect("the slot again");
    assert_eq!(again, pipe);
    assert_eq!(run(&mut hc, 5).len(), 1);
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
    for mode in MODES {
        let (model, mut hc, target, _) = board_in(keyboard(Speed::Full), mode);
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
}

/// The model with a high-speed hub on the root port and `devices` on its
/// ports from 1, the controller in buffer DMA mode with the hub addressed
/// as 1: the model, the controller, the hub, and the devices' indexes.
fn behind_a_hub(devices: Vec<super::model::Device>) -> (Shared, Hc, Target, Vec<usize>) {
    let model = Dwc2::new();
    let indexes = {
        let mut m = model.borrow_mut();
        let hub = m.add(usb2514b());
        m.plug(hub);
        devices
            .into_iter()
            .enumerate()
            .map(|(port, device)| {
                let index = m.add(device);
                m.world.plug(hub, port + 1, index);
                index
            })
            .collect()
    };
    let mut hc = start_in(&model, Mode::Buffer);
    assert_eq!(hc.reset_root_port(), RootReset::Ready(Speed::High));
    let hub = enumerate(&mut hc, &place(Speed::High, 0, None), 1);
    (model, hc, hub, indexes)
}

#[test]
fn buffer_dma_mode_reaches_full_and_low_speed_devices_through_a_hubs_translator() {
    let (model, mut hc, hub, indexes) =
        behind_a_hub(std::vec![keyboard(Speed::Full), sem_keyboard()]);
    for (port, (&index, speed)) in indexes.iter().zip([Speed::Full, Speed::Low]).enumerate() {
        let port = port as u8 + 1;
        reset_hub_port(&mut hc, &hub, u16::from(port));
        let address = port + 1;
        let target = enumerate(
            &mut hc,
            &place(speed, u32::from(port), Some((1, port))),
            address,
        );
        assert_eq!(model.borrow().world.devices[index].address, address);
        // Longer than a packet: a split a packet at a time.
        let mut config = [0; 128];
        let got = hc
            .control(
                &target,
                &Setup::get_descriptor(CONFIGURATION, 0, 0, 128),
                Data::In(&mut config),
            )
            .expect("the configuration");
        assert_eq!(
            &config[..got],
            &model.borrow().world.devices[index].configuration[..]
        );
        let pipe = hc.open_pipe(&target, &KEYS).expect("a pipe");
        for n in 0..5 {
            model.borrow_mut().report(index, 1, &key(n));
        }
        let packets = run_fast(&mut hc, 20);
        let keys: Vec<u8> = packets.iter().map(|p| p.bytes[2]).collect();
        assert_eq!(keys, [0, 1, 2, 3, 4], "{speed:?}");
        assert!(packets.iter().all(|p| p.pipe == pipe && p.len == 8));
        hc.close_pipe(pipe);
    }
    assert!(model.borrow().start_splits > 0);
    no_violations(&model);
}

#[test]
fn a_split_control_out_data_stage_reaches_the_device() {
    let (model, mut hc, hub, indexes) = behind_a_hub(std::vec![keyboard(Speed::Full)]);
    reset_hub_port(&mut hc, &hub, 1);
    let target = enumerate(&mut hc, &place(Speed::Full, 1, Some((1, 1))), 2);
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
        model.borrow().world.devices[indexes[0]].outputs,
        [(0, 0x0200, std::vec![0b101])]
    );
    no_violations(&model);
}

#[test]
fn a_slow_translator_is_asked_again_until_it_is_done() {
    let (model, mut hc, hub, indexes) = behind_a_hub(std::vec![keyboard(Speed::Full)]);
    model.borrow_mut().translator_delay = 2;
    reset_hub_port(&mut hc, &hub, 1);
    let target = enumerate(&mut hc, &place(Speed::Full, 1, Some((1, 1))), 2);
    let _ = hc.open_pipe(&target, &KEYS).expect("a pipe");
    model.borrow_mut().report(indexes[0], 1, &key(3));
    let packets = run_fast(&mut hc, 10);
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].bytes[2], 3);
    no_violations(&model);
}

#[test]
fn an_idle_keyboard_behind_a_hub_is_polled_once_a_frame() {
    let (model, mut hc, hub, _) = behind_a_hub(std::vec![keyboard(Speed::Full)]);
    reset_hub_port(&mut hc, &hub, 1);
    let target = enumerate(&mut hc, &place(Speed::Full, 1, Some((1, 1))), 2);
    let _ = hc.open_pipe(&target, &KEYS).expect("a pipe");
    let splits = model.borrow().start_splits;
    // Nothing to report: every poll is a NAK.
    assert!(run_fast(&mut hc, 20).is_empty());
    let polls = model.borrow().start_splits - splits;
    assert!(
        (19..=21).contains(&polls),
        "{polls} start-splits in 20 frames"
    );
    no_violations(&model);
}

#[test]
fn an_interrupt_split_its_frame_passes_by_is_polled_again() {
    let (model, mut hc, hub, indexes) = behind_a_hub(std::vec![keyboard(Speed::Full)]);
    reset_hub_port(&mut hc, &hub, 1);
    let target = enumerate(&mut hc, &place(Speed::Full, 1, Some((1, 1))), 2);
    let pipe = hc.open_pipe(&target, &KEYS).expect("a pipe");
    // A translator that never has the answer in the frame: the report goes
    // with it, as on a real one, and the pipe goes on polling. The device's
    // next report comes at the toggle after, and is thrown away; the one
    // after that arrives.
    model.borrow_mut().translator_delay = 8;
    model.borrow_mut().report(indexes[0], 1, &key(1));
    assert!(run_fast(&mut hc, 10).is_empty());
    assert!(!hc.pipe_stopped(pipe));
    model.borrow_mut().translator_delay = 0;
    for n in [2, 3, 4] {
        model.borrow_mut().report(indexes[0], 1, &key(n));
    }
    let packets = run_fast(&mut hc, 10);
    assert_eq!(
        packets.iter().map(|p| p.bytes[2]).collect::<Vec<_>>(),
        [3, 4]
    );
    assert!(!hc.pipe_stopped(pipe));
    no_violations(&model);
}

/// The sound card's playback endpoint: 1 ms of 48 kHz stereo a frame.
const EARPIECE: Endpoint = Endpoint {
    number: 5,
    max_packet: 192,
    interval: 1,
};

/// The sound card behind a hub, in buffer DMA mode, enumerated: the model,
/// the controller and the card.
fn card_behind_a_hub() -> (Shared, Hc, Target) {
    let (model, mut hc, hub, _) = behind_a_hub(std::vec![sound_card()]);
    reset_hub_port(&mut hc, &hub, 1);
    let card = enumerate(&mut hc, &place(Speed::Full, 1, Some((1, 1))), 2);
    (model, hc, card)
}

/// Packet `n` of `length` bytes: its number, then bytes counting from it.
fn audio(n: usize, length: usize) -> Vec<u8> {
    (0..length).map(|i| ((n + i) % 251) as u8).collect()
}

/// Keep `iso`'s queue full for `millis` frames, serving every
/// `every` nanoseconds: the packets written.
fn play(hc: &mut Hc, iso: usize, millis: u64, every: u64, length: usize) -> usize {
    let mut sent = 0;
    for _ in 0..millis * MILLISECOND / every {
        while hc.iso_room(iso) > 0 {
            assert!(hc.iso_write(iso, &audio(sent, length)));
            sent += 1;
        }
        hc.clock().sleep_nanos(every);
        hc.service(|_| {}).expect("served");
    }
    sent
}

fn played(model: &Shared) -> Vec<Vec<u8>> {
    let m = model.borrow();
    m.iso
        .iter()
        .find(|((_, endpoint), _)| *endpoint == 5)
        .map(|(_, traffic)| traffic.received.clone())
        .unwrap_or_default()
}

#[test]
fn a_full_speed_card_behind_a_hub_plays_a_packet_a_frame_in_two_parts() {
    let (model, mut hc, card) = card_behind_a_hub();
    let earpiece = hc.open_iso(&card, &EARPIECE, false).expect("open");
    let splits = model.borrow().start_splits;
    let _ = play(&mut hc, earpiece, 50, MILLISECOND / 8, 192);
    let got = played(&model);
    assert!((45..=50).contains(&got.len()), "one a frame: {}", got.len());
    assert!(got.iter().enumerate().all(|(n, p)| *p == audio(n, 192)));
    // 188 bytes, then 4; the last packet's second may still be to come.
    let parts = model.borrow().start_splits - splits;
    let packets = u32::try_from(got.len()).expect("fits");
    assert!((2 * packets..=2 * packets + 1).contains(&parts), "{parts}");
    assert_eq!(hc.iso_missed(earpiece), 0);
    let m = model.borrow();
    assert_eq!(m.iso.values().map(|t| t.dry).sum::<u32>(), 0, "never dry");
    assert_eq!(m.garbled, 0);
    drop(m);
    no_violations(&model);
}

#[test]
fn a_packet_that_fits_one_start_split_goes_in_one() {
    let (model, mut hc, card) = card_behind_a_hub();
    let earpiece = hc.open_iso(&card, &EARPIECE, false).expect("open");
    let splits = model.borrow().start_splits;
    // 44.1 kHz: 176 bytes a frame.
    let _ = play(&mut hc, earpiece, 20, MILLISECOND / 8, 176);
    let got = played(&model);
    assert!(got.len() >= 15, "{}", got.len());
    assert!(got.iter().enumerate().all(|(n, p)| *p == audio(n, 176)));
    assert_eq!(
        model.borrow().start_splits - splits,
        u32::try_from(got.len()).expect("fits")
    );
    no_violations(&model);
}

#[test]
fn a_part_the_service_comes_too_late_for_ends_its_packet_as_missed() {
    let (model, mut hc, card) = card_behind_a_hub();
    let earpiece = hc.open_iso(&card, &EARPIECE, false).expect("open");
    // Served every third microframe: a packet's second part is late.
    let _ = play(&mut hc, earpiece, 20, 3 * MILLISECOND / 8, 192);
    assert!(hc.iso_missed(earpiece) > 0);
    // Served every microframe again: it plays.
    let before = played(&model).len();
    let _ = play(&mut hc, earpiece, 20, MILLISECOND / 8, 192);
    assert!(played(&model).len() - before >= 15);
    no_violations(&model);
}

#[test]
fn a_channel_that_never_halts_is_stopped_and_the_stream_goes_on() {
    let (model, mut hc, card) = card_behind_a_hub();
    let earpiece = hc.open_iso(&card, &EARPIECE, false).expect("open");
    model.borrow_mut().iso_silent = true;
    let _ = play(&mut hc, earpiece, 5, MILLISECOND / 8, 192);
    assert!(hc.iso_missed(earpiece) > 0, "counted");
    model.borrow_mut().iso_silent = false;
    let before = played(&model).len();
    let _ = play(&mut hc, earpiece, 10, MILLISECOND / 8, 192);
    assert!(played(&model).len() - before >= 5, "it plays again");
    no_violations(&model);
}

#[test]
fn a_packet_the_service_never_comes_in_time_to_start_is_dropped() {
    let (model, mut hc, card) = card_behind_a_hub();
    // Five parts: it starts only in microframe 0 or 1.
    let large = Endpoint {
        max_packet: 900,
        ..EARPIECE
    };
    let earpiece = hc.open_iso(&card, &large, false).expect("open");
    // Served in microframes 2 and 6 only: never in time.
    while model.borrow().microframes % 8 != 2 {
        hc.clock().sleep_nanos(MILLISECOND / 8);
    }
    let queue = hc.iso_room(earpiece);
    let sent = play(&mut hc, earpiece, 100, MILLISECOND / 2, 900);
    assert!(hc.iso_missed(earpiece) > 0, "counted");
    assert!(sent > queue, "the queue moves: {sent} of {queue}");
    no_violations(&model);
}

#[test]
fn a_stream_opened_late_in_a_frame_starts_in_the_next_with_none_missed() {
    let (model, mut hc, card) = card_behind_a_hub();
    let earpiece = hc.open_iso(&card, &EARPIECE, false).expect("open");
    // First looked at in microframe 6: no room left for its two parts.
    while model.borrow().microframes % 8 != 5 {
        hc.clock().sleep_nanos(MILLISECOND / 8);
    }
    let _ = play(&mut hc, earpiece, 20, MILLISECOND / 8, 192);
    assert_eq!(hc.iso_missed(earpiece), 0);
    assert!(played(&model).len() >= 15);
    no_violations(&model);
}

#[test]
fn a_keyboard_and_a_card_behind_one_translator_keep_out_of_each_others_way() {
    let (model, mut hc, hub, indexes) =
        behind_a_hub(std::vec![keyboard(Speed::Full), sound_card()]);
    reset_hub_port(&mut hc, &hub, 1);
    let keys = enumerate(&mut hc, &place(Speed::Full, 1, Some((1, 1))), 2);
    reset_hub_port(&mut hc, &hub, 2);
    let card = enumerate(&mut hc, &place(Speed::Full, 2, Some((1, 2))), 3);
    let pipe = hc.open_pipe(&keys, &KEYS).expect("a pipe");
    let earpiece = hc.open_iso(&card, &EARPIECE, false).expect("open");
    let mut reports = Vec::new();
    let mut sent = 0;
    for frame in 0..40 {
        if frame % 8 == 0 {
            model.borrow_mut().report(indexes[0], 1, &key(frame / 8));
        }
        for _ in 0..8 {
            while hc.iso_room(earpiece) > 0 {
                assert!(hc.iso_write(earpiece, &audio(sent, 192)));
                sent += 1;
            }
            hc.clock().sleep_nanos(MILLISECOND / 8);
            hc.service(|packet| reports.push(packet)).expect("served");
        }
    }
    let got = played(&model);
    assert!(got.len() >= 35, "{}", got.len());
    assert!(got.iter().enumerate().all(|(n, p)| *p == audio(n, 192)));
    assert_eq!(hc.iso_missed(earpiece), 0);
    let keys: Vec<u8> = reports.iter().map(|p| p.bytes[2]).collect();
    assert_eq!(keys, [0, 1, 2, 3, 4]);
    assert!(reports.iter().all(|p| p.pipe == pipe));
    no_violations(&model);
}

#[test]
fn a_closed_card_endpoint_stops_and_opens_again() {
    let (model, mut hc, card) = card_behind_a_hub();
    let earpiece = hc.open_iso(&card, &EARPIECE, false).expect("open");
    let _ = play(&mut hc, earpiece, 5, MILLISECOND / 8, 192);
    hc.close_iso(earpiece);
    assert!(!model.borrow().running(1 + MAX_PIPES + earpiece));
    let before = played(&model).len();
    let _ = run_fast(&mut hc, 5);
    assert_eq!(played(&model).len(), before, "nothing after closing");
    let again = hc.open_iso(&card, &EARPIECE, false).expect("again");
    let _ = play(&mut hc, again, 10, MILLISECOND / 8, 192);
    assert!(played(&model).len() > before);
    no_violations(&model);
}

#[test]
fn buffer_dma_mode_has_isochronous_endpoints_only_out_through_a_translator() {
    let (model, mut hc, card) = card_behind_a_hub();
    let microphone = Endpoint {
        number: 6,
        max_packet: 100,
        interval: 1,
    };
    assert_eq!(
        hc.open_iso(&card, &microphone, true),
        Err(Error::Unsupported),
        "IN"
    );
    let large = Endpoint {
        max_packet: 1024,
        ..EARPIECE
    };
    assert_eq!(hc.open_iso(&card, &large, false), Err(Error::TooLong));
    no_violations(&model);

    let (model, mut hc, target, _) = board_in(keyboard(Speed::High), Mode::Buffer);
    assert_eq!(
        hc.open_iso(&target, &EARPIECE, false),
        Err(Error::Unsupported),
        "no translator"
    );
    no_violations(&model);
}
