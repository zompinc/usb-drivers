//! The OHCI driver against its model: bring-up, root ports, control
//! transfers, interrupt pipes, and a full-speed headset's isochronous
//! streams, a packet a frame each way.

use std::vec::Vec;

use super::model::ohci::{Memory, Ohci, Regs, Shared, Time, headset};
use super::model::sem_keyboard as low_speed_keyboard;
use crate::host::{Data, Endpoint, Error, Host, Place, RootReset, Target};
use crate::ohci::{AREA_BYTES, Controller, ISO_HELD, ISO_QUEUED};
use crate::usb::{CONFIGURATION, DEVICE, Setup, Speed};
use crate::{Clock, MILLISECOND, Parts};

type Hc = Controller<Regs<Ohci>, Memory<Ohci>, Time<Ohci>>;

const MICROPHONE: Endpoint = Endpoint {
    number: 3,
    max_packet: 192,
    interval: 1,
};
const EARPIECE: Endpoint = Endpoint {
    number: 3,
    max_packet: 192,
    interval: 1,
};

fn parts(model: &Shared) -> Parts<Regs<Ohci>, Memory<Ohci>, Time<Ohci>> {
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

/// Reset root port 0, address the device there and configure it.
fn enumerate(hc: &mut Hc, speed: Speed) -> Target {
    assert_eq!(hc.reset_root_port(0), RootReset::Ready(speed));
    hc.clear_root_changes(0);
    let place = Place {
        root_port: 0,
        route: 0,
        speed,
        translator: None,
    };
    let mut target = hc.open(&place).expect("a target");
    let mut bytes = [0; 8];
    let got = hc
        .control(
            &target,
            &Setup::get_descriptor(DEVICE, 0, 0, 8),
            Data::In(&mut bytes),
        )
        .expect("the descriptor's start");
    assert_eq!(got, 8);
    hc.assign(&mut target, 1, u16::from(bytes[7]))
        .expect("addressed");
    let _ = hc
        .control(&target, &Setup::set_configuration(1), Data::None)
        .expect("configured");
    target
}

/// The model with a headset on root port 0, and the controller with it
/// addressed and configured.
fn board() -> (Shared, Hc, Target, usize) {
    let model = Ohci::new();
    let device = {
        let mut m = model.borrow_mut();
        let device = m.add(headset());
        m.plug_root(0, device);
        device
    };
    let mut hc = start(&model);
    let target = enumerate(&mut hc, Speed::Full);
    (model, hc, target, device)
}

fn packet(n: usize, length: usize) -> Vec<u8> {
    (0..length).map(|at| ((n + at) % 251) as u8).collect()
}

/// Let `millis` frames go by, serving the controller each.
fn run(hc: &mut Hc, millis: u64) {
    for _ in 0..millis {
        hc.clock().sleep_nanos(MILLISECOND);
        hc.service(|_| {}).expect("served");
    }
}

fn violations(model: &Shared) -> Vec<std::string::String> {
    model.borrow().violations.clone()
}

#[test]
fn the_controller_comes_up_running_with_its_ports_powered() {
    let model = Ohci::new();
    let hc = start(&model);
    assert_eq!(hc.ports(), 2);
    let m = model.borrow();
    assert!(m.running());
    assert!(m.powered(0) && m.powered(1));
    assert!(m.violations.is_empty(), "{:?}", m.violations);
}

#[test]
fn firmware_is_asked_to_let_go_of_the_controller() {
    let model = Ohci::new();
    model.borrow_mut().firmware_owned = true;
    let _hc = start(&model);
    assert!(!model.borrow().firmware_owned);
    assert!(model.borrow().running());
}

#[test]
fn too_little_memory_is_refused() {
    let model = Ohci::new();
    model.borrow_mut().area.memory.truncate(AREA_BYTES - 4096);
    let error = Controller::start(parts(&model))
        .map(|_| ())
        .map_err(|(e, _)| e);
    assert_eq!(error, Err(Error::Memory));
}

#[test]
fn a_root_port_reset_finds_a_full_or_low_speed_device_or_none() {
    let model = Ohci::new();
    let (headset, keyboard) = {
        let mut m = model.borrow_mut();
        (m.add(headset()), m.add(low_speed_keyboard()))
    };
    let mut hc = start(&model);
    assert_eq!(hc.reset_root_port(0), RootReset::Gone);
    model.borrow_mut().plug_root(0, headset);
    model.borrow_mut().plug_root(1, keyboard);
    assert!(hc.root_port(0).connected && hc.root_port(0).changed);
    assert_eq!(hc.reset_root_port(0), RootReset::Ready(Speed::Full));
    assert_eq!(hc.reset_root_port(1), RootReset::Ready(Speed::Low));
    hc.clear_root_changes(0);
    assert!(!hc.root_port(0).changed && hc.root_port(0).enabled);
}

#[test]
fn a_device_is_addressed_and_its_configuration_read() {
    let (model, mut hc, target, device) = board();
    assert_eq!(target.address, 1);
    let mut configuration = [0; 68];
    let got = hc
        .control(
            &target,
            &Setup::get_descriptor(CONFIGURATION, 0, 0, 68),
            Data::In(&mut configuration),
        )
        .expect("the configuration");
    assert_eq!(got, 68);
    let m = model.borrow();
    assert_eq!(
        configuration.as_slice(),
        m.world.devices[device].configuration.as_slice()
    );
    assert_eq!(m.world.devices[device].configured, 1);
    assert!(m.violations.is_empty(), "{:?}", m.violations);
}

#[test]
fn a_short_answer_is_not_an_error() {
    let (_model, mut hc, target, _) = board();
    let mut bytes = [0; 64];
    let got = hc
        .control(
            &target,
            &Setup::get_descriptor(DEVICE, 0, 0, 64),
            Data::In(&mut bytes),
        )
        .expect("the descriptor");
    assert_eq!(got, 18);
}

#[test]
fn a_stalled_request_fails_and_the_next_one_works() {
    let (model, mut hc, target, _) = board();
    let unknown = Setup {
        request_type: 0x80,
        request: 0x77,
        value: 0,
        index: 0,
        length: 4,
    };
    let mut bytes = [0; 4];
    assert_eq!(
        hc.control(&target, &unknown, Data::In(&mut bytes)),
        Err(Error::Stall)
    );
    let mut descriptor = [0; 18];
    assert_eq!(
        hc.control(
            &target,
            &Setup::get_descriptor(DEVICE, 0, 0, 18),
            Data::In(&mut descriptor)
        ),
        Ok(18)
    );
    assert!(violations(&model).is_empty(), "{:?}", violations(&model));
}

#[test]
fn a_device_gone_fails_its_transfer() {
    let (model, mut hc, target, _) = board();
    model.borrow_mut().unplug_root(0);
    assert_eq!(
        hc.control(&target, &Setup::set_configuration(1), Data::None),
        Err(Error::Transaction)
    );
}

#[test]
fn a_controller_that_stopped_times_out_and_is_left_ready() {
    let (model, mut hc, target, _) = board();
    model.borrow_mut().mute = true;
    assert_eq!(
        hc.control(&target, &Setup::set_configuration(1), Data::None),
        Err(Error::Timeout)
    );
    model.borrow_mut().mute = false;
    assert_eq!(
        hc.control(&target, &Setup::set_configuration(1), Data::None),
        Ok(0)
    );
}

#[test]
fn a_low_speed_keyboard_s_reports_come_through_its_pipe() {
    let model = Ohci::new();
    let keyboard = {
        let mut m = model.borrow_mut();
        let keyboard = m.add(low_speed_keyboard());
        m.plug_root(0, keyboard);
        keyboard
    };
    let mut hc = start(&model);
    let target = enumerate(&mut hc, Speed::Low);
    let endpoint = Endpoint {
        number: 1,
        max_packet: 8,
        interval: 10,
    };
    let pipe = Host::open_pipe(&mut hc, &target, &endpoint).expect("a pipe");
    let reports: Vec<[u8; 8]> = (0..5u8).map(|n| [0, 0, 4 + n, 0, 0, 0, 0, 0]).collect();
    for report in &reports {
        model.borrow_mut().report(keyboard, 1, report);
    }
    let mut got = Vec::new();
    for _ in 0..10 {
        hc.clock().sleep_nanos(MILLISECOND);
        hc.service(|packet| got.push(packet.bytes[..packet.len].to_vec()))
            .expect("served");
    }
    let wanted: Vec<Vec<u8>> = reports.iter().map(|r| r.to_vec()).collect();
    assert_eq!(got, wanted);
    assert!(!hc.pipe_stopped(pipe));
    assert!(violations(&model).is_empty(), "{:?}", violations(&model));
}

#[test]
fn a_pipe_that_halts_behind_a_good_packet_goes_on_from_where_it_was() {
    let model = Ohci::new();
    let keyboard = {
        let mut m = model.borrow_mut();
        let keyboard = m.add(low_speed_keyboard());
        m.plug_root(0, keyboard);
        keyboard
    };
    let mut hc = start(&model);
    let target = enumerate(&mut hc, Speed::Low);
    let endpoint = Endpoint {
        number: 1,
        max_packet: 8,
        interval: 10,
    };
    let pipe = Host::open_pipe(&mut hc, &target, &endpoint).expect("a pipe");
    // A good packet, a control transfer, then a stall, all retired before
    // the driver looks at the pipe: the stalled TD's link, which the
    // controller writes over with the done queue's, points at the control
    // transfer's last TD.
    model
        .borrow_mut()
        .report(keyboard, 1, &[0, 0, 4, 0, 0, 0, 0, 0]);
    hc.clock().sleep_nanos(MILLISECOND);
    let _ = hc
        .control(&target, &Setup::set_configuration(1), Data::None)
        .expect("configured");
    model.borrow_mut().stall_next = 1;
    hc.clock().sleep_nanos(MILLISECOND);
    let mut got = Vec::new();
    hc.service(|packet| got.push(packet.bytes[2]))
        .expect("served");
    for key in 5..9 {
        model
            .borrow_mut()
            .report(keyboard, 1, &[0, 0, key, 0, 0, 0, 0, 0]);
    }
    for _ in 0..10 {
        hc.clock().sleep_nanos(MILLISECOND);
        hc.service(|packet| got.push(packet.bytes[2]))
            .expect("served");
    }
    assert_eq!(got, [4, 5, 6, 7, 8]);
    assert!(!hc.pipe_stopped(pipe));
    assert!(violations(&model).is_empty(), "{:?}", violations(&model));
}

#[test]
fn a_pipe_that_keeps_stalling_is_left_stopped() {
    let model = Ohci::new();
    let keyboard = {
        let mut m = model.borrow_mut();
        let keyboard = m.add(low_speed_keyboard());
        m.plug_root(0, keyboard);
        keyboard
    };
    let mut hc = start(&model);
    let target = enumerate(&mut hc, Speed::Low);
    let endpoint = Endpoint {
        number: 1,
        max_packet: 8,
        interval: 10,
    };
    let pipe = Host::open_pipe(&mut hc, &target, &endpoint).expect("a pipe");
    model.borrow_mut().world.devices[keyboard].stall_interrupts = true;
    run(&mut hc, 20);
    assert!(hc.pipe_stopped(pipe));
    hc.close_pipe(pipe);
    assert!(!hc.pipe_stopped(pipe));
}

#[test]
fn earpiece_packets_go_out_one_a_frame_in_order() {
    let (model, mut hc, target, device) = board();
    let ear = hc
        .open_iso(&target, &EARPIECE, false)
        .expect("the earpiece");
    assert_eq!(hc.iso_room(ear), ISO_QUEUED);
    let mut sent = Vec::new();
    for n in 0..100 {
        while hc.iso_room(ear) > 0 {
            let bytes = packet(sent.len(), 192);
            assert!(hc.iso_write(ear, &bytes));
            sent.push(bytes);
        }
        if n == 0 {
            assert_eq!(hc.iso_queued(ear), ISO_QUEUED);
        }
        run(&mut hc, 1);
    }
    run(&mut hc, 20);
    let m = model.borrow();
    let traffic = &m.iso[&(device, 0x03)];
    assert_eq!(traffic.received, sent);
    assert_eq!(traffic.late, 0);
    assert!(m.violations.is_empty(), "{:?}", m.violations);
    drop(m);
    assert_eq!(hc.iso_queued(ear), 0);
    // Run dry after the last packet: counted once, when packets come again.
    assert_eq!(hc.iso_missed(ear), 0);
    assert!(hc.iso_write(ear, &packet(0, 192)));
    assert_eq!(hc.iso_missed(ear), 1);
}

#[test]
fn microphone_packets_come_in_one_a_frame_in_order() {
    let (model, mut hc, target, device) = board();
    let mic = hc
        .open_iso(&target, &MICROPHONE, true)
        .expect("the microphone");
    let mut got = Vec::new();
    let mut bytes = [0; 512];
    for _ in 0..100 {
        run(&mut hc, 1);
        while let Some(length) = hc.iso_read(mic, &mut bytes) {
            got.push(bytes[..length].to_vec());
        }
    }
    let sent = model.borrow().iso[&(device, 0x83)].sent;
    assert!(sent >= 98, "{sent} packets in 100 frames");
    let wanted: Vec<Vec<u8>> = (0..got.len()).map(|n| packet(n, 192)).collect();
    assert_eq!(got, wanted);
    assert_eq!(hc.iso_missed(mic), 0);
    assert!(violations(&model).is_empty(), "{:?}", violations(&model));
}

#[test]
fn a_short_microphone_packet_is_read_at_its_length() {
    let (model, mut hc, target, _) = board();
    model.borrow_mut().iso_short = 4;
    let mic = hc
        .open_iso(&target, &MICROPHONE, true)
        .expect("the microphone");
    run(&mut hc, 5);
    let mut bytes = [0; 512];
    assert_eq!(hc.iso_read(mic, &mut bytes), Some(188));
    assert_eq!(hc.iso_missed(mic), 0);
}

#[test]
fn a_reader_that_falls_behind_loses_the_oldest_packets() {
    let (_model, mut hc, target, _) = board();
    let mic = hc
        .open_iso(&target, &MICROPHONE, true)
        .expect("the microphone");
    run(&mut hc, 60);
    let missed = hc.iso_missed(mic);
    assert!(missed > 0);
    let mut bytes = [0; 512];
    let mut held = Vec::new();
    while let Some(length) = hc.iso_read(mic, &mut bytes) {
        held.push(bytes[..length].to_vec());
        if held.len() > ISO_HELD {
            break;
        }
    }
    assert_eq!(held.len(), ISO_HELD);
    // The newest, in order, after the ones dropped.
    let first = usize::from(held[0][0]);
    for (n, packet) in held.iter().enumerate() {
        assert_eq!(usize::from(packet[0]), (first + n) % 251);
    }
}

#[test]
fn a_processor_away_too_long_finds_late_packets_counted_missed() {
    let (model, mut hc, target, device) = board();
    let ear = hc
        .open_iso(&target, &EARPIECE, false)
        .expect("the earpiece");
    for n in 0..ISO_QUEUED {
        assert!(hc.iso_write(ear, &packet(n, 192)));
    }
    // Away for 40 ms without serving: the queue empties and runs dry.
    hc.clock().sleep_nanos(40 * MILLISECOND);
    hc.service(|_| {}).expect("served");
    assert_eq!(hc.iso_queued(ear), 0);
    assert_eq!(
        model.borrow().iso[&(device, 0x03)].received.len(),
        ISO_QUEUED
    );
    assert!(hc.iso_write(ear, &packet(0, 192)));
    assert_eq!(hc.iso_missed(ear), 1);
}

#[test]
fn an_earpiece_every_8_frames_gets_one_packet_each_8_frames_in_order() {
    let (model, mut hc, target, device) = board();
    let slow = Endpoint {
        interval: 4,
        ..EARPIECE
    };
    let ear = hc.open_iso(&target, &slow, false).expect("the earpiece");
    let mut sent = 0;
    for _ in 0..400 {
        while hc.iso_room(ear) > 0 {
            assert!(hc.iso_write(ear, &packet(sent, 192)));
            sent += 1;
        }
        run(&mut hc, 1);
    }
    let got = model.borrow().iso[&(device, 0x03)].received.clone();
    assert!(
        (49..=51).contains(&got.len()),
        "one each 8 ms: {}",
        got.len()
    );
    assert!(
        got.iter().enumerate().all(|(n, p)| *p == packet(n, 192)),
        "in order"
    );
    assert_eq!(hc.iso_missed(ear), 0);
    assert!(violations(&model).is_empty(), "{:?}", violations(&model));
}

#[test]
fn an_earpiece_idle_for_40_seconds_plays_again_at_once() {
    let (model, mut hc, target, device) = board();
    let ear = hc
        .open_iso(&target, &EARPIECE, false)
        .expect("the earpiece");
    for n in 0..4 {
        assert!(hc.iso_write(ear, &packet(n, 192)));
    }
    // 40 s: past half the 16-bit frame counter's 65.5 s.
    hc.clock().sleep_nanos(40_000 * MILLISECOND);
    hc.service(|_| {}).expect("served");
    assert!(hc.iso_write(ear, &packet(4, 192)));
    run(&mut hc, 5);
    assert_eq!(model.borrow().iso[&(device, 0x03)].received.len(), 5);
    assert_eq!(hc.iso_missed(ear), 1);
}

#[test]
fn both_streams_run_together_and_close() {
    let (model, mut hc, target, device) = board();
    let mic = hc
        .open_iso(&target, &MICROPHONE, true)
        .expect("the microphone");
    let ear = hc
        .open_iso(&target, &EARPIECE, false)
        .expect("the earpiece");
    let mut bytes = [0; 512];
    let mut heard = 0;
    let mut said = 0;
    for _ in 0..200 {
        run(&mut hc, 1);
        while hc.iso_read(mic, &mut bytes).is_some() {
            heard += 1;
        }
        while hc.iso_room(ear) > ISO_QUEUED / 2 {
            assert!(hc.iso_write(ear, &packet(said, 192)));
            said += 1;
        }
    }
    hc.close_iso(mic);
    hc.close_iso(ear);
    let before = model.borrow().iso[&(device, 0x83)].sent;
    run(&mut hc, 10);
    let m = model.borrow();
    assert_eq!(m.iso[&(device, 0x83)].sent, before, "nothing after closing");
    assert!(heard >= 195 && said >= 195, "{heard} heard, {said} said");
    assert!(m.violations.is_empty(), "{:?}", m.violations);
    drop(m);
    assert_eq!(hc.iso_missed(mic), 0);
    assert_eq!(hc.iso_missed(ear), 0);
    assert_eq!(hc.open_iso(&target, &EARPIECE, false), Ok(0));
}

#[test]
fn a_packet_too_large_or_a_low_speed_device_is_refused() {
    let (_model, mut hc, target, _) = board();
    let huge = Endpoint {
        max_packet: 1023,
        ..EARPIECE
    };
    assert_eq!(hc.open_iso(&target, &huge, false), Err(Error::TooLong));
    let low = Target {
        speed: Speed::Low,
        ..target
    };
    assert_eq!(hc.open_iso(&low, &EARPIECE, false), Err(Error::Unsupported));
    let ear = hc
        .open_iso(&target, &EARPIECE, false)
        .expect("the earpiece");
    assert!(!hc.iso_write(ear, &[0; 193]));
    assert!(!hc.iso_write(ear, &[]));
}

#[test]
fn the_controller_shuts_down() {
    let (model, hc, _, _) = board();
    assert!(Host::shutdown(hc).is_ok());
    assert!(!model.borrow().running());
}
