//! What every controller refuses before a control transfer reaches the bus.

use super::model::{self, dwc2::Dwc2, ohci::Ohci, xhci::Xhci};
use crate::Parts;
use crate::host::{Data, Error, Host, Target};
use crate::usb::{DEVICE, Setup, Speed};

/// A data stage the other way from its SETUP is refused: IN bytes for an OUT
/// request would hand back whatever the buffer last held, and OUT bytes for
/// an IN request would send it.
fn refuses_a_data_stage_against_its_setup(hc: &mut impl Host) {
    let target = Target {
        address: 1,
        speed: Speed::Full,
        max_packet: 64,
        translator: None,
        slot: 1,
        route: 0,
        root_port: 0,
    };
    let mut bytes = [0; 8];
    let out = Setup::set_output_report(0, 0, 8);
    assert_eq!(
        hc.control(&target, &out, Data::In(&mut bytes)),
        Err(Error::TooLong)
    );
    let inward = Setup::get_descriptor(DEVICE, 0, 0, 8);
    assert_eq!(
        hc.control(&target, &inward, Data::Out(&bytes)),
        Err(Error::TooLong)
    );
}

macro_rules! parts {
    ($model:expr, $module:path) => {{
        use $module as m;
        Parts {
            registers: m::Regs($model.clone()),
            memory: m::Memory($model.clone()),
            clock: m::Time($model.clone()),
        }
    }};
}

#[test]
fn ehci_refuses_a_data_stage_against_its_setup() {
    let shared = model::Model::new();
    let mut hc = crate::ehci::Controller::start(parts!(shared, model))
        .map_err(|(error, _)| error)
        .expect("the controller starts");
    refuses_a_data_stage_against_its_setup(&mut hc);
}

#[test]
fn ohci_refuses_a_data_stage_against_its_setup() {
    let shared = Ohci::new();
    let mut hc = crate::ohci::Controller::start(parts!(shared, model::ohci))
        .map_err(|(error, _)| error)
        .expect("the controller starts");
    refuses_a_data_stage_against_its_setup(&mut hc);
}

#[test]
fn dwc2_refuses_a_data_stage_against_its_setup() {
    let shared = Dwc2::new();
    let mut hc = crate::dwc2::Controller::start(parts!(shared, model::dwc2))
        .map_err(|(error, _)| error)
        .expect("the controller starts");
    refuses_a_data_stage_against_its_setup(&mut hc);
}

#[test]
fn xhci_refuses_a_data_stage_against_its_setup() {
    let shared = Xhci::new();
    let mut hc = crate::xhci::Controller::start(parts!(shared, model::xhci))
        .map_err(|(error, _)| error)
        .expect("the controller starts");
    refuses_a_data_stage_against_its_setup(&mut hc);
}
