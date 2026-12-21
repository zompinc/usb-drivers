//! A way for the PC to send a program back to the resident loader while
//! the program's own USB device is on the bus, as the call bridge's
//! headset is: a vendor interface with no endpoints, and one vendor
//! request to it, [`HAND_BACK`].
//!
//! Windows lets a program send a vendor request only through a driver such
//! as `WinUSB`, and binds `WinUSB` to the interface by itself when the device
//! says so in Microsoft OS 2.0 descriptors: a BOS descriptor (so `bcdUSB`
//! must be 2.01) with Microsoft's platform capability, which names a vendor
//! request that returns the descriptor set. The set gives the interface
//! `WinUSB`'s compatible ID and a device interface GUID, which is how
//! `rockchip-run` (through `nusb`) finds it. Linux and macOS need neither,
//! and Android leaves a vendor interface alone.

#![no_std]
#![forbid(unsafe_code)]

use usb_function::{
    Effect, Reply, Setup,
    setup::{DIRECTION_IN, GET_DESCRIPTOR, INTERFACE, RECIPIENT_DEVICE, RECIPIENT_INTERFACE},
};

/// `bmRequestType`'s vendor type, which usb-function does not name.
const TYPE_VENDOR: u8 = 0x40;
/// The BOS descriptor's type.
const BOS: u8 = 0x0F;
/// The vendor request that returns the Microsoft OS 2.0 descriptor set:
/// any number, named in the platform capability.
pub const VENDOR_CODE: u8 = 0x20;
/// `wIndex` of that request for the descriptor set.
const MS_OS_20_DESCRIPTOR_INDEX: u16 = 7;
/// The request to the interface that sends the program back to the loader:
/// a vendor OUT request with no data.
pub const HAND_BACK: u8 = 0x01;
/// The interface's device interface GUID, as `rockchip-run` looks for it.
pub const GUID: &str = "{09D6326A-227C-4BF6-9C2D-FCE2484891ED}";

/// Windows 8.1, the first with Microsoft OS 2.0 descriptors.
const WINDOWS_8_1: [u8; 4] = 0x0603_0000_u32.to_le_bytes();

/// The descriptor set's bytes.
pub const SET_BYTES: usize = 10 + 8 + 8 + 20 + REGISTRY_BYTES;
const PROPERTY_NAME: &str = "DeviceInterfaceGUIDs";
/// The name, and the GUID as a one-string `REG_MULTI_SZ`, in UTF-16 with
/// their terminators.
const NAME_BYTES: usize = (PROPERTY_NAME.len() + 1) * 2;
const DATA_BYTES: usize = (GUID.len() + 2) * 2;
const REGISTRY_BYTES: usize = 10 + NAME_BYTES + DATA_BYTES;

/// The BOS descriptor for a device whose descriptor set is [`SET_BYTES`].
pub const BOS_DESCRIPTOR: [u8; 40] = bos(SET_BYTES);

/// The BOS descriptor for a descriptor set of `set_bytes`: a USB 2.0
/// extension (no link power management) and Microsoft's platform
/// capability.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    reason = "the set is below 256 bytes"
)]
pub const fn bos(set_bytes: usize) -> [u8; 40] {
    let set = (set_bytes as u16).to_le_bytes();
    [
        5,
        BOS,
        40,
        0, // wTotalLength
        2, // bNumDeviceCaps
        // USB 2.0 extension.
        7,
        0x10,
        0x02,
        0,
        0,
        0,
        0,
        // The platform capability: Microsoft OS 2.0's UUID,
        // {D8DD60DF-4589-4CC7-9CD2-659D9E648A9F}, then its one descriptor
        // set information.
        28,
        0x10,
        0x05,
        0,
        0xDF,
        0x60,
        0xDD,
        0xD8,
        0x89,
        0x45,
        0xC7,
        0x4C,
        0x9C,
        0xD2,
        0x65,
        0x9D,
        0x9E,
        0x64,
        0x8A,
        0x9F,
        WINDOWS_8_1[0],
        WINDOWS_8_1[1],
        WINDOWS_8_1[2],
        WINDOWS_8_1[3],
        set[0],
        set[1],
        VENDOR_CODE,
        0, // bAltEnumCode
    ]
}

/// The interface's descriptor: vendor specific, no endpoints.
#[must_use]
pub const fn interface(number: u8) -> [u8; 9] {
    [9, INTERFACE, number, 0, 0, 0xFF, 0, 0, 0]
}

/// Copies `text` as UTF-16 to `bytes` at `at`, with a terminator: where the
/// next part goes. ASCII only.
#[expect(
    clippy::indexing_slicing,
    reason = "a const fn evaluated in a constant: an index out of range fails the build"
)]
const fn utf16(bytes: &mut [u8; SET_BYTES], at: usize, text: &str) -> usize {
    let text = text.as_bytes();
    let mut i = 0;
    while i < text.len() {
        bytes[at + 2 * i] = text[i];
        i += 1;
    }
    at + 2 * (text.len() + 1)
}

/// The descriptor set for a device whose interface `first_interface` is the
/// hand-back interface: `WinUSB` for it, and the GUID.
///
/// # Panics
///
/// Never at run time: it is built in a constant, where a part of the wrong
/// length fails the build.
#[must_use]
#[expect(
    clippy::indexing_slicing,
    reason = "a const fn evaluated in a constant: an index out of range fails the build"
)]
#[expect(clippy::cast_possible_truncation, reason = "lengths below 256 bytes")]
pub const fn descriptor_set(first_interface: u8) -> [u8; SET_BYTES] {
    const fn word(value: usize) -> [u8; 2] {
        (value as u16).to_le_bytes()
    }
    let mut b = [0; SET_BYTES];
    let function = SET_BYTES - 10 - 8;
    let configuration = SET_BYTES - 10;
    let parts: [[u8; 10]; 3] = [
        // The set header.
        {
            let total = word(SET_BYTES);
            [
                10,
                0,
                0,
                0,
                WINDOWS_8_1[0],
                WINDOWS_8_1[1],
                WINDOWS_8_1[2],
                WINDOWS_8_1[3],
                total[0],
                total[1],
            ]
        },
        // The configuration subset (by index, 0), then the function subset.
        {
            let c = word(configuration);
            [8, 0, 1, 0, 0, 0, c[0], c[1], 0, 0]
        },
        {
            let f = word(function);
            [8, 0, 2, 0, first_interface, 0, f[0], f[1], 0, 0]
        },
    ];
    let mut at = 0;
    let mut p = 0;
    while p < parts.len() {
        let len = parts[p][0] as usize;
        let mut i = 0;
        while i < len {
            b[at + i] = parts[p][i];
            i += 1;
        }
        at += len;
        p += 1;
    }
    // The compatible ID: WinUSB.
    b[at] = 20;
    b[at + 2] = 3;
    let id = b"WINUSB";
    let mut i = 0;
    while i < id.len() {
        b[at + 4 + i] = id[i];
        i += 1;
    }
    at += 20;
    // The registry property: the GUID, a `REG_MULTI_SZ` (7).
    let (length, name, data) = (word(REGISTRY_BYTES), word(NAME_BYTES), word(DATA_BYTES));
    b[at] = length[0];
    b[at + 1] = length[1];
    b[at + 2] = 4;
    b[at + 4] = 7;
    b[at + 6] = name[0];
    b[at + 7] = name[1];
    at = utf16(&mut b, at + 8, PROPERTY_NAME);
    b[at] = data[0];
    b[at + 1] = data[1];
    at = utf16(&mut b, at + 2, GUID) + 2;
    assert!(at == SET_BYTES, "the parts fill the set");
    b
}

/// The bytes of [`descriptor_set_with_mtp`]'s set: [`SET_BYTES`] and a
/// function subset with its compatible ID.
pub const SET_WITH_MTP_BYTES: usize = SET_BYTES + 8 + 20;

/// [`descriptor_set`] with a second function, the MTP interface `mtp`
/// (after the hand-back interface), whose compatible ID `MTP` makes
/// Windows bind its MTP driver to it.
///
/// # Panics
///
/// Never at run time, as [`descriptor_set`].
#[must_use]
#[expect(
    clippy::indexing_slicing,
    reason = "a const fn evaluated in a constant: an index out of range fails the build"
)]
#[expect(clippy::cast_possible_truncation, reason = "lengths below 256 bytes")]
pub const fn descriptor_set_with_mtp(first_interface: u8, mtp: u8) -> [u8; SET_WITH_MTP_BYTES] {
    let base = descriptor_set(first_interface);
    let mut b = [0; SET_WITH_MTP_BYTES];
    let mut i = 0;
    while i < SET_BYTES {
        b[i] = base[i];
        i += 1;
    }
    // The set's and the configuration subset's lengths grow by the new
    // function subset.
    let total = (SET_WITH_MTP_BYTES as u16).to_le_bytes();
    b[8] = total[0];
    b[9] = total[1];
    let configuration = ((SET_WITH_MTP_BYTES - 10) as u16).to_le_bytes();
    b[16] = configuration[0];
    b[17] = configuration[1];
    let at = SET_BYTES;
    let function = [8, 0, 2, 0, mtp, 0, 28, 0];
    i = 0;
    while i < 8 {
        b[at + i] = function[i];
        i += 1;
    }
    b[at + 8] = 20;
    b[at + 10] = 3;
    b[at + 12] = b'M';
    b[at + 13] = b'T';
    b[at + 14] = b'P';
    b
}

/// What a request to the hand-back interface comes to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Answer {
    /// Reply with these bytes, cut to what the host asked for.
    Bytes(&'static [u8]),
    /// [`HAND_BACK`]: acknowledge it, then go back to the loader.
    HandBack,
}

/// The requests this module answers, for a device whose hand-back
/// interface is `interface` and descriptor set `set`: `None` for any other.
#[must_use]
pub fn answer(setup: &Setup, interface: u8, set: &'static [u8]) -> Option<Answer> {
    answer_with(setup, interface, &BOS_DESCRIPTOR, set)
}

/// [`answer`] for a device with its own BOS descriptor, as one with
/// [`descriptor_set_with_mtp`]'s set has ([`bos`]).
#[must_use]
pub fn answer_with(
    setup: &Setup,
    interface: u8,
    bos_descriptor: &'static [u8],
    set: &'static [u8],
) -> Option<Answer> {
    let bos = setup.request_type == DIRECTION_IN | RECIPIENT_DEVICE
        && setup.request == GET_DESCRIPTOR
        && setup.descriptor_type() == BOS
        && setup.descriptor_index() == 0;
    if bos {
        return Some(Answer::Bytes(bos_descriptor));
    }
    let set_request = setup.request_type == DIRECTION_IN | TYPE_VENDOR | RECIPIENT_DEVICE
        && setup.request == VENDOR_CODE
        && setup.index == MS_OS_20_DESCRIPTOR_INDEX;
    if set_request {
        return Some(Answer::Bytes(set));
    }
    let hand_back = setup.request_type == TYPE_VENDOR | RECIPIENT_INTERFACE
        && setup.request == HAND_BACK
        && setup.index == u16::from(interface)
        && setup.length == 0;
    hand_back.then_some(Answer::HandBack)
}

impl Answer {
    /// The reply to `setup`.
    #[must_use]
    pub fn reply(self, setup: &Setup) -> Reply<'static> {
        match self {
            Self::Bytes(bytes) => {
                Reply::In(bytes.get(..usize::from(setup.length)).unwrap_or(bytes))
            }
            Self::HandBack => Reply::Ack(Effect::None),
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    fn setup(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> Setup {
        Setup {
            request_type,
            request,
            value,
            index,
            length,
        }
    }

    #[test]
    fn the_bos_names_the_set() {
        let b = BOS_DESCRIPTOR;
        assert_eq!(usize::from(u16::from_le_bytes([b[2], b[3]])), b.len());
        assert_eq!(usize::from(b[5]) + usize::from(b[12]) + 5, b.len());
        assert_eq!(usize::from(u16::from_le_bytes([b[36], b[37]])), SET_BYTES);
        assert_eq!(b[38], VENDOR_CODE);
    }

    #[test]
    fn the_set_s_lengths_nest() {
        let s = descriptor_set(3);
        assert_eq!(usize::from(u16::from_le_bytes([s[8], s[9]])), SET_BYTES);
        assert_eq!(
            usize::from(u16::from_le_bytes([s[16], s[17]])),
            SET_BYTES - 10
        );
        assert_eq!(s[22], 3, "bFirstInterface");
        assert_eq!(
            usize::from(u16::from_le_bytes([s[24], s[25]])),
            SET_BYTES - 18
        );
        assert_eq!(&s[30..36], b"WINUSB");
        let registry = 46;
        assert_eq!(
            usize::from(u16::from_le_bytes([s[registry], s[registry + 1]])),
            REGISTRY_BYTES
        );
        let name: Vec<u8> = s[registry + 8..registry + 8 + NAME_BYTES]
            .iter()
            .step_by(2)
            .copied()
            .collect();
        assert_eq!(name, b"DeviceInterfaceGUIDs\0");
        let data_at = registry + 8 + NAME_BYTES + 2;
        let data: Vec<u8> = s[data_at..].iter().step_by(2).copied().collect();
        assert_eq!(&data[..GUID.len()], GUID.as_bytes());
        assert_eq!(&data[GUID.len()..], &[0, 0], "two terminators");
    }

    #[test]
    fn the_mtp_set_adds_a_function() {
        let s = descriptor_set_with_mtp(3, 4);
        let base = descriptor_set(3);
        assert_eq!(&s[18..SET_BYTES], &base[18..], "the hand-back function");
        assert_eq!(usize::from(u16::from_le_bytes([s[8], s[9]])), s.len());
        assert_eq!(
            usize::from(u16::from_le_bytes([s[16], s[17]])),
            s.len() - 10
        );
        let f = &s[SET_BYTES..];
        assert_eq!(&f[..8], &[8, 0, 2, 0, 4, 0, 28, 0]);
        assert_eq!(&f[8..12], &[20, 0, 3, 0]);
        assert_eq!(&f[12..20], b"MTP\0\0\0\0\0");
        assert_eq!(&f[20..], &[0; 8], "no sub-compatible ID");
        let bos = bos(s.len());
        assert_eq!(usize::from(u16::from_le_bytes([bos[36], bos[37]])), s.len());
    }

    #[test]
    fn requests() {
        static SET: [u8; SET_BYTES] = descriptor_set(3);
        let ask = |s: Setup| answer(&s, 3, &SET).map(|a| a.reply(&s));
        assert_eq!(
            ask(setup(0x80, 6, 0x0F00, 0, 5)),
            Some(Reply::In(&BOS_DESCRIPTOR[..5]))
        );
        assert_eq!(
            ask(setup(0xC0, VENDOR_CODE, 0, 7, 0xFFFF)),
            Some(Reply::In(&SET[..]))
        );
        assert_eq!(
            ask(setup(0x41, HAND_BACK, 0, 3, 0)),
            Some(Reply::Ack(Effect::None))
        );
        assert_eq!(
            ask(setup(0x41, HAND_BACK, 0, 2, 0)),
            None,
            "another interface"
        );
        assert_eq!(
            ask(setup(0x80, 6, 0x0100, 0, 18)),
            None,
            "the device descriptor"
        );
    }
}
