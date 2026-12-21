//! Android Open Accessory (AOA), version 1 and 2: how a USB host asks an
//! Android device to become its accessory's peer. The host stays the host,
//! and the Android device the USB device.
//!
//! 1. [`GET_PROTOCOL`]: an Android device answers with the AOA version it
//!    speaks, two bytes; anything else stalls, or has no such request.
//! 1. [`SEND_STRING`], once for each of the [`Identity`] strings: Android
//!    matches them against its apps' accessory filters, and offers the URI
//!    when no app matches.
//! 1. [`START`]: the device leaves the bus and comes back with Google's
//!    vendor ID and an accessory product ID ([`is_accessory`]). Its first
//!    interface then has a bulk IN and a bulk OUT endpoint, which the app that
//!    took the accessory reads and writes as a stream.
//!
//! From the AOA documentation in the Android Open Source Project.

/// A vendor request to the device: `bmRequestType`, `bRequest`, `wValue`,
/// `wIndex`; `wLength` is the data's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Request {
    /// `bmRequestType`.
    pub request_type: u8,
    /// `bRequest`.
    pub request: u8,
    /// `wValue`.
    pub value: u16,
    /// `wIndex`.
    pub index: u16,
}

/// Vendor, to the device, host to device.
const VENDOR_OUT: u8 = 0x40;
/// Vendor, to the device, device to host.
const VENDOR_IN: u8 = 0xC0;

/// Which AOA version the device speaks: two bytes, little-endian.
pub const GET_PROTOCOL: Request = Request {
    request_type: VENDOR_IN,
    request: 51,
    value: 0,
    index: 0,
};

/// One identity string, NUL-terminated, as `wIndex` says which.
pub const SEND_STRING: Request = Request {
    request_type: VENDOR_OUT,
    request: 52,
    value: 0,
    index: 0,
};

/// Become the accessory's peer.
pub const START: Request = Request {
    request_type: VENDOR_OUT,
    request: 53,
    value: 0,
    index: 0,
};

/// Google's vendor ID, which a device in accessory mode takes.
pub const GOOGLE: u16 = 0x18D1;
/// Accessory mode's product IDs: accessory, accessory and adb, then (AOA 2)
/// the same with audio.
pub const ACCESSORY_PRODUCTS: core::ops::RangeInclusive<u16> = 0x2D00..=0x2D05;

/// Whether a device is an Android device in accessory mode.
#[must_use]
pub fn is_accessory(vendor: u16, product: u16) -> bool {
    vendor == GOOGLE && ACCESSORY_PRODUCTS.contains(&product)
}

/// What the accessory says it is, in [`SEND_STRING`]'s order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Identity<'a> {
    /// The maker, matched against apps' filters.
    pub manufacturer: &'a str,
    /// The model, matched too.
    pub model: &'a str,
    /// Shown to the user.
    pub description: &'a str,
    /// Its version.
    pub version: &'a str,
    /// Offered to the user when no app takes the accessory.
    pub uri: &'a str,
    /// Its serial number.
    pub serial: &'a str,
}

impl<'a> Identity<'a> {
    /// The strings with the `wIndex` each goes with.
    #[must_use]
    pub fn strings(&self) -> [(u16, &'a str); 6] {
        [
            (0, self.manufacturer),
            (1, self.model),
            (2, self.description),
            (3, self.version),
            (4, self.uri),
            (5, self.serial),
        ]
    }
}

/// [`SEND_STRING`] for string `index`, with `text` and its NUL written into
/// `out`: the request and how many bytes of `out` to send, or `None` when
/// `text` holds a NUL or `out` is too short.
#[must_use]
pub fn send_string(index: u16, text: &str, out: &mut [u8]) -> Option<(Request, usize)> {
    let bytes = text.as_bytes();
    if bytes.contains(&0) {
        return None;
    }
    let (text_part, rest) = out.split_at_mut_checked(bytes.len())?;
    text_part.copy_from_slice(bytes);
    *rest.first_mut()? = 0;
    Some((
        Request {
            index,
            ..SEND_STRING
        },
        bytes.len() + 1,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accessory_ids() {
        assert!(is_accessory(0x18D1, 0x2D00));
        assert!(is_accessory(0x18D1, 0x2D01));
        assert!(is_accessory(0x18D1, 0x2D05));
        assert!(!is_accessory(0x18D1, 0x4EE7));
        assert!(!is_accessory(0x1209, 0x2D00));
    }

    #[test]
    fn strings_end_in_nul() {
        let mut out = [0xFFu8; 8];
        let (request, n) = send_string(4, "abc", &mut out).unwrap();
        assert_eq!(request.request, 52);
        assert_eq!(request.request_type, 0x40);
        assert_eq!(request.index, 4);
        assert_eq!(&out[..n], b"abc\0");
        assert!(send_string(0, "12345678", &mut out).is_none());
        assert!(send_string(0, "a\0b", &mut out).is_none());
    }
}
