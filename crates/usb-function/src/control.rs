//! What a controller does after a SETUP packet, decided once for every
//! controller: [`plan`] takes the request and the function's [`Reply`] and
//! gives the [`Stage`] to start. A controller driver turns that into its own
//! registers or descriptors; the decision itself (how much to send, when a
//! zero-length packet ends an IN stage, what is stalled) does not depend on
//! the controller.

use crate::{Effect, Reply, Setup};

/// The stage a controller starts after a SETUP packet.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage<'a> {
    /// An IN data stage with these bytes, already cut to `wLength` and to
    /// the controller's buffer. They may be none: the stage is then one
    /// zero-length packet.
    In {
        /// The bytes to send.
        data: &'a [u8],
        /// End the stage with a zero-length packet: the data is shorter
        /// than `wLength` and a whole number of packets, so without one the
        /// host would wait for more (USB 2.0 §5.5.3).
        zero_packet: bool,
    },
    /// An OUT data stage of this many bytes, never 0, at most `wLength` and
    /// the controller's buffer; they go to
    /// [`Function::out_data`](crate::Function::out_data).
    Out(usize),
    /// No data stage: do the effect, then acknowledge the status stage.
    Status(Effect),
    /// Refuse the request with a STALL.
    Stall,
}

/// The stage to start for `setup`, given the function's `reply`, a
/// controller whose control buffer holds `buffer` bytes, and control
/// packets of `max_packet` bytes.
///
/// - A request with no data stage (`wLength` 0) is acknowledged, with the
///   reply's effect if it was [`Reply::Ack`]; a data reply to it has
///   nothing to send, so it is acknowledged too.
/// - A reply whose direction is not the request's is stalled, as is an OUT
///   reply that wants no bytes of a request that has some.
/// - A stall is a stall.
#[must_use]
pub fn plan<'a>(setup: &Setup, reply: Reply<'a>, buffer: usize, max_packet: usize) -> Stage<'a> {
    let length = usize::from(setup.length);
    if length == 0 {
        return match reply {
            Reply::Stall => Stage::Stall,
            Reply::Ack(effect) => Stage::Status(effect),
            Reply::In(_) | Reply::Out(_) => Stage::Status(Effect::None),
        };
    }
    match reply {
        Reply::In(data) if setup.is_in() => {
            let (data, _) = data.split_at(data.len().min(length).min(buffer));
            let filled = data.len();
            let zero_packet =
                filled > 0 && filled < length && filled.is_multiple_of(max_packet.max(1));
            Stage::In { data, zero_packet }
        }
        Reply::Out(wanted) if !setup.is_in() => match wanted.min(length).min(buffer) {
            0 => Stage::Stall,
            wanted => Stage::Out(wanted),
        },
        Reply::In(_) | Reply::Out(_) | Reply::Ack(_) | Reply::Stall => Stage::Stall,
    }
}

#[cfg(test)]
mod tests {
    use super::{Stage, plan};
    use crate::{Effect, Reply, Setup};

    const BUFFER: usize = 512;
    const PACKET: usize = 64;

    fn setup(request_type: u8, length: u16) -> Setup {
        let [low, high] = length.to_le_bytes();
        Setup::parse([request_type, 6, 0, 1, 0, 0, low, high])
    }

    fn device_to_host(length: u16) -> Setup {
        setup(0x80, length)
    }

    fn host_to_device(length: u16) -> Setup {
        setup(0x00, length)
    }

    #[test]
    fn an_in_stage_is_cut_to_what_the_host_asked() {
        let data = [7; 18];
        let stage = plan(&device_to_host(8), Reply::In(&data), BUFFER, PACKET);
        assert_eq!(
            stage,
            Stage::In {
                data: &data[..8],
                zero_packet: false
            }
        );
    }

    #[test]
    fn an_in_stage_is_cut_to_the_controller_s_buffer() {
        let data = [7; 600];
        let stage = plan(&device_to_host(1024), Reply::In(&data), BUFFER, PACKET);
        assert_eq!(
            stage,
            Stage::In {
                data: &data[..BUFFER],
                zero_packet: true
            }
        );
    }

    #[test]
    fn a_short_in_stage_of_whole_packets_ends_with_a_zero_length_packet() {
        let data = [7; 128];
        let stage = plan(&device_to_host(255), Reply::In(&data), BUFFER, PACKET);
        assert_eq!(
            stage,
            Stage::In {
                data: &data,
                zero_packet: true
            }
        );
    }

    #[test]
    fn an_in_stage_of_exactly_what_was_asked_needs_no_zero_length_packet() {
        let data = [7; 64];
        let stage = plan(&device_to_host(64), Reply::In(&data), BUFFER, PACKET);
        assert_eq!(
            stage,
            Stage::In {
                data: &data,
                zero_packet: false
            }
        );
    }

    #[test]
    fn a_short_in_stage_ending_mid_packet_needs_no_zero_length_packet() {
        let data = [7; 18];
        let stage = plan(&device_to_host(64), Reply::In(&data), BUFFER, PACKET);
        assert_eq!(
            stage,
            Stage::In {
                data: &data,
                zero_packet: false
            }
        );
    }

    #[test]
    fn an_empty_in_stage_is_one_zero_length_packet() {
        let stage = plan(&device_to_host(4), Reply::In(&[]), BUFFER, PACKET);
        assert_eq!(
            stage,
            Stage::In {
                data: &[],
                zero_packet: false
            }
        );
    }

    #[test]
    fn an_out_stage_wants_no_more_than_the_host_sends_or_the_buffer_holds() {
        assert_eq!(
            plan(&host_to_device(6), Reply::Out(100), BUFFER, PACKET),
            Stage::Out(6)
        );
        assert_eq!(
            plan(&host_to_device(1000), Reply::Out(800), BUFFER, PACKET),
            Stage::Out(BUFFER)
        );
        assert_eq!(
            plan(&host_to_device(100), Reply::Out(7), BUFFER, PACKET),
            Stage::Out(7)
        );
    }

    #[test]
    fn an_out_stage_that_wants_nothing_is_stalled() {
        assert_eq!(
            plan(&host_to_device(6), Reply::Out(0), BUFFER, PACKET),
            Stage::Stall
        );
    }

    #[test]
    fn a_request_with_no_data_stage_is_acknowledged_with_its_effect() {
        let effect = Effect::Address(5);
        assert_eq!(
            plan(&host_to_device(0), Reply::Ack(effect), BUFFER, PACKET),
            Stage::Status(effect)
        );
        assert_eq!(
            plan(&host_to_device(0), Reply::In(&[1, 2]), BUFFER, PACKET),
            Stage::Status(Effect::None)
        );
        assert_eq!(
            plan(&host_to_device(0), Reply::Out(4), BUFFER, PACKET),
            Stage::Status(Effect::None)
        );
        assert_eq!(
            plan(&host_to_device(0), Reply::Stall, BUFFER, PACKET),
            Stage::Stall
        );
    }

    #[test]
    fn a_reply_against_the_request_s_direction_is_stalled() {
        assert_eq!(
            plan(&host_to_device(4), Reply::In(&[1, 2]), BUFFER, PACKET),
            Stage::Stall
        );
        assert_eq!(
            plan(&device_to_host(4), Reply::Out(4), BUFFER, PACKET),
            Stage::Stall
        );
        assert_eq!(
            plan(&device_to_host(4), Reply::Ack(Effect::None), BUFFER, PACKET),
            Stage::Stall
        );
        assert_eq!(
            plan(&device_to_host(4), Reply::Stall, BUFFER, PACKET),
            Stage::Stall
        );
    }
}
