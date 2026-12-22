#![expect(clippy::cast_possible_truncation, reason = "test sizes, all small")]
#![expect(
    clippy::panic_in_result_fn,
    reason = "the fakes assert how the code under test calls them"
)]

extern crate std;

use std::{string::String, vec, vec::Vec};

use super::*;

/// Files in memory: handle, name, bytes.
#[derive(Default)]
struct Card {
    files: Vec<(u32, &'static str, Vec<u8>)>,
    /// The file being written, and whether it was finished.
    writing: Option<u32>,
    finished: Vec<u32>,
    /// Room for new files, if limited.
    room: Option<u32>,
    /// Reads fail past this offset.
    fail_at: Option<u32>,
    busy: bool,
    /// A call is recorded: no transfers.
    calling: bool,
}

impl Card {
    fn with(files: &[(u32, &'static str, usize)]) -> Self {
        Self {
            files: files
                .iter()
                .map(|&(h, name, len)| {
                    (
                        h,
                        name,
                        (0..len).map(|i| (i * 7 + h as usize) as u8).collect(),
                    )
                })
                .collect(),
            ..Self::default()
        }
    }

    fn found(&self, handle: u32) -> Result<&(u32, &'static str, Vec<u8>), Failure> {
        self.files
            .iter()
            .find(|f| f.0 == handle)
            .ok_or(Failure::Gone)
    }
}

impl Store for Card {
    fn ready(&mut self) -> bool {
        true
    }

    fn can_transfer(&mut self) -> bool {
        !self.calling
    }

    fn space(&mut self) -> (u64, u64) {
        (64 << 30, 60 << 30)
    }

    fn next(&mut self, after: u32) -> Result<Option<Object>, Failure> {
        let Some(&(handle, ..)) = self.files.iter().find(|f| f.0 > after) else {
            return Ok(None);
        };
        self.object(handle).map(Some)
    }

    fn object(&mut self, handle: u32) -> Result<Object, Failure> {
        let (handle, name, bytes) = self.found(handle)?;
        let mut o = Object {
            handle: *handle,
            name: [0; 12],
            name_len: name.len() as u8,
            size: bytes.len() as u32,
            // 2026-12-16 10:51:38
            modified: (46 << 9 | 12 << 5 | 0x10, 10 << 11 | 51 << 5 | 0x13),
        };
        o.name[..name.len()].copy_from_slice(name.as_bytes());
        Ok(o)
    }

    fn read(&mut self, handle: u32, offset: u32, out: &mut [u8]) -> Result<usize, Failure> {
        if self.fail_at.is_some_and(|at| offset >= at) {
            return Err(Failure::Io);
        }
        assert!(!self.calling, "a read during a call");
        let bytes = &self.found(handle)?.2;
        let from = (offset as usize).min(bytes.len());
        let end = self
            .fail_at
            .map_or(bytes.len(), |at| bytes.len().min(at as usize));
        let n = out.len().min(end - from);
        out[..n].copy_from_slice(&bytes[from..from + n]);
        Ok(n)
    }

    fn delete(&mut self, handle: u32) -> Result<(), Failure> {
        let _ = self.found(handle)?;
        if self.busy {
            return Err(Failure::Busy);
        }
        self.files.retain(|f| f.0 != handle);
        Ok(())
    }

    fn create(&mut self, name: &str, size: u32) -> Result<u32, Failure> {
        if self.busy {
            return Err(Failure::Busy);
        }
        if self.room.is_some_and(|room| size > room) {
            return Err(Failure::Full);
        }
        if self.files.iter().any(|f| f.1 == name) {
            return Err(Failure::Refused);
        }
        let handle = self.files.iter().map(|f| f.0).max().unwrap_or(0) + 1;
        let name: &'static str = std::boxed::Box::leak(String::from(name).into_boxed_str());
        self.files.push((handle, name, Vec::new()));
        self.writing = Some(handle);
        Ok(handle)
    }

    fn write(&mut self, handle: u32, bytes: &[u8]) -> Result<(), Failure> {
        if self.writing != Some(handle) {
            return Err(Failure::Gone);
        }
        let file = self.files.iter_mut().find(|f| f.0 == handle).unwrap();
        file.2.extend_from_slice(bytes);
        Ok(())
    }

    fn finish(&mut self, handle: u32) -> Result<(), Failure> {
        if self.writing.take() != Some(handle) {
            return Err(Failure::Gone);
        }
        self.finished.push(handle);
        Ok(())
    }
}

const IDENTITY: Identity = Identity {
    manufacturer: "Zomp",
    model: "Model Device",
    version: "1.0",
    serial: "1234",
};

fn command(code: u16, transaction: u32, params: &[u32]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&((HEADER + 4 * params.len()) as u32).to_le_bytes());
    b.extend_from_slice(&COMMAND.to_le_bytes());
    b.extend_from_slice(&code.to_le_bytes());
    b.extend_from_slice(&transaction.to_le_bytes());
    for p in params {
        b.extend_from_slice(&p.to_le_bytes());
    }
    b
}

/// The answer's data (after its header, checked) and response code and
/// parameters, the data taken in 100-byte pieces.
fn ask_card(
    r: &mut Responder,
    card: &mut Card,
    code: u16,
    transaction: u32,
    params: &[u32],
) -> (Option<Vec<u8>>, u16, Vec<u32>) {
    let phase = r
        .command(&command(code, transaction, params), &IDENTITY, card)
        .unwrap();
    assert_ne!(phase, Phase::FromHost);
    let data = (phase == Phase::ToHost).then(|| {
        let mut d = Vec::new();
        let mut piece = [0; 100];
        while r.data_left() > 0 {
            let n = r.fill(card, &mut piece);
            assert!(n > 0);
            d.extend_from_slice(&piece[..n]);
        }
        assert_eq!(u32_at(&d, 0) as usize, d.len());
        assert_eq!(u16_at(&d, 4), DATA);
        assert_eq!(u16_at(&d, 6), code);
        assert_eq!(u32_at(&d, 8), transaction);
        d[HEADER..].to_vec()
    });
    let resp = r.response().to_vec();
    let resp = &resp[..];
    assert_eq!(u32_at(resp, 0) as usize, resp.len());
    assert_eq!(u16_at(resp, 4), RESPONSE);
    assert_eq!(u32_at(resp, 8), transaction);
    let params = resp[HEADER..].chunks(4).map(|c| u32_at(c, 0)).collect();
    (data, u16_at(resp, 6), params)
}

/// As [`ask_card`], with no files.
fn ask(
    r: &mut Responder,
    code: u16,
    transaction: u32,
    params: &[u32],
) -> (Option<Vec<u8>>, u16, Vec<u32>) {
    ask_card(r, &mut Card::default(), code, transaction, params)
}

/// Reads a PTP string at `at`: the text and where the next field is.
fn string(b: &[u8], at: usize) -> (String, usize) {
    let n = usize::from(b[at]);
    let text = (0..n.saturating_sub(1))
        .map(|i| char::from(b[at + 1 + 2 * i]))
        .collect();
    (text, at + 1 + 2 * n)
}

#[test]
fn device_info_lists_the_operations_and_identity() {
    let mut r = Responder::new();
    let (data, code, _) = ask(&mut r, op::GET_DEVICE_INFO, 0, &[]);
    assert_eq!(code, response::OK);
    let d = data.unwrap();
    assert_eq!(u16_at(&d, 0), 100);
    assert_eq!(u32_at(&d, 2), MICROSOFT);
    let (ext, mut at) = string(&d, 8);
    assert_eq!(ext, "microsoft.com: 1.0; ");
    at += 2; // functional mode
    let ops = u32_at(&d, at) as usize;
    let listed: Vec<u16> = (0..ops).map(|i| u16_at(&d, at + 4 + 2 * i)).collect();
    assert_eq!(listed, OPERATIONS);
    at += 4 + 2 * ops;
    let events = u32_at(&d, at) as usize;
    let listed: Vec<u16> = (0..events).map(|i| u16_at(&d, at + 4 + 2 * i)).collect();
    assert_eq!(listed, EVENTS);
    // Windows acts only on listed events: ObjectRemoved, for a file the
    // device deletes on its own.
    assert!(listed.contains(&0x4003), "ObjectRemoved listed");
    at += 4 + 2 * events;
    for _ in 0..2 {
        assert_eq!(u32_at(&d, at), 0);
        at += 4;
    }
    assert_eq!(u32_at(&d, at), 2);
    assert_eq!((u16_at(&d, at + 4), u16_at(&d, at + 6)), (UNDEFINED, WAV));
    at += 8;
    let mut strings = Vec::new();
    for _ in 0..4 {
        let (s, next) = string(&d, at);
        strings.push(s);
        at = next;
    }
    assert_eq!(strings, ["Zomp", "Model Device", "1.0", "1234"]);
    assert_eq!(at, d.len());
}

#[test]
fn a_session_must_be_open() {
    let mut r = Responder::new();
    let (_, code, _) = ask(&mut r, op::GET_STORAGE_IDS, 1, &[]);
    assert_eq!(code, response::SESSION_NOT_OPEN);
    assert_eq!(
        ask(&mut r, op::OPEN_SESSION, 0, &[0]).1,
        response::INVALID_PARAMETER
    );
    assert_eq!(ask(&mut r, op::OPEN_SESSION, 0, &[7]).1, response::OK);
    assert!(r.in_session());
    let (_, code, params) = ask(&mut r, op::OPEN_SESSION, 0, &[8]);
    assert_eq!((code, params), (response::SESSION_ALREADY_OPEN, vec![7]));
    assert_eq!(ask(&mut r, op::CLOSE_SESSION, 2, &[]).1, response::OK);
    assert!(!r.in_session());
}

#[test]
fn one_storage_with_its_space() {
    let mut r = Responder::new();
    let _ = ask(&mut r, op::OPEN_SESSION, 0, &[1]);
    let (data, code, _) = ask(&mut r, op::GET_STORAGE_IDS, 1, &[]);
    assert_eq!(code, response::OK);
    let d = data.unwrap();
    assert_eq!((u32_at(&d, 0), u32_at(&d, 4)), (1, STORAGE_ID));

    let (data, code, _) = ask(&mut r, op::GET_STORAGE_INFO, 2, &[STORAGE_ID]);
    assert_eq!(code, response::OK);
    let d = data.unwrap();
    assert_eq!(u16_at(&d, 0), REMOVABLE_RAM);
    assert_eq!(u16_at(&d, 4), READ_WRITE);
    assert_eq!(u64::from_le_bytes(d[6..14].try_into().unwrap()), 64 << 30);
    assert_eq!(u64::from_le_bytes(d[14..22].try_into().unwrap()), 60 << 30);
    let (description, at) = string(&d, 26);
    assert_eq!(description, "SD card");
    assert_eq!(string(&d, at), (String::new(), d.len()));

    let (_, code, _) = ask(&mut r, op::GET_STORAGE_INFO, 3, &[2]);
    assert_eq!(code, response::INVALID_STORAGE_ID);
}

#[test]
fn an_empty_storage_lists_nothing() {
    let mut r = Responder::new();
    let _ = ask(&mut r, op::OPEN_SESSION, 0, &[1]);
    let (_, code, params) = ask(&mut r, op::GET_NUM_OBJECTS, 1, &[ALL, 0, 0]);
    assert_eq!((code, params), (response::OK, vec![0]));
    let (data, code, _) = ask(&mut r, op::GET_OBJECT_HANDLES, 2, &[STORAGE_ID, 0, ALL]);
    assert_eq!(code, response::OK);
    assert_eq!(data.unwrap(), 0u32.to_le_bytes());
}

#[test]
fn other_operations_are_not_supported() {
    let mut r = Responder::new();
    let _ = ask(&mut r, op::OPEN_SESSION, 0, &[1]);
    // GetObjectPropsSupported, which Windows asks.
    let (data, code, _) = ask(&mut r, 0x9801, 1, &[0x3000]);
    assert_eq!((data, code), (None, response::OPERATION_NOT_SUPPORTED));
}

#[test]
fn what_is_not_a_command_is_ignored() {
    let mut r = Responder::new();
    let mut data = command(op::GET_DEVICE_INFO, 0, &[]);
    data[4] = DATA as u8;
    assert!(r.command(&data, &IDENTITY, &mut Card::default()).is_none());
    assert!(
        r.command(&[1, 2, 3], &IDENTITY, &mut Card::default())
            .is_none()
    );
}

fn opened() -> Responder {
    let mut r = Responder::new();
    let _ = ask(&mut r, op::OPEN_SESSION, 0, &[1]);
    r
}

#[test]
fn the_files_are_listed() {
    let mut r = opened();
    let mut card = Card::with(&[
        (3, "CALL0001.WAV", 10),
        (9, "CALL0002.WAV", 20),
        (10, "NOTES.TXT", 1),
    ]);
    let (_, code, params) = ask_card(&mut r, &mut card, op::GET_NUM_OBJECTS, 1, &[ALL, 0, ALL]);
    assert_eq!((code, params), (response::OK, vec![3]));
    let (data, code, _) = ask_card(
        &mut r,
        &mut card,
        op::GET_OBJECT_HANDLES,
        2,
        &[STORAGE_ID, 0, 0],
    );
    assert_eq!(code, response::OK);
    let words: Vec<u32> = data.unwrap().chunks(4).map(|c| u32_at(c, 0)).collect();
    assert_eq!(words, [3, 3, 9, 10]);
    // Files have no children, and the format filter is not taken.
    let (_, code, _) = ask_card(&mut r, &mut card, op::GET_OBJECT_HANDLES, 3, &[ALL, 0, 3]);
    assert_eq!(code, response::INVALID_PARENT_OBJECT);
    let (_, code, _) = ask_card(
        &mut r,
        &mut card,
        op::GET_OBJECT_HANDLES,
        4,
        &[ALL, WAV.into(), 0],
    );
    assert_eq!(code, response::PARAMETER_NOT_SUPPORTED);
}

#[test]
fn a_files_info_has_its_name_size_and_date() {
    let mut r = opened();
    let mut card = Card::with(&[(3, "CALL0001.WAV", 1000), (4, "NOTES.TXT", 5)]);
    let (data, code, _) = ask_card(&mut r, &mut card, op::GET_OBJECT_INFO, 1, &[3]);
    assert_eq!(code, response::OK);
    let d = data.unwrap();
    assert_eq!(u32_at(&d, 0), STORAGE_ID);
    assert_eq!(u16_at(&d, 4), WAV);
    assert_eq!(u32_at(&d, 8), 1000);
    assert_eq!(u32_at(&d, 38), 0, "in the root");
    let (name, at) = string(&d, 52);
    assert_eq!(name, "CALL0001.WAV");
    let (created, at) = string(&d, at);
    let (modified, at) = string(&d, at);
    assert_eq!(
        (created.as_str(), modified.as_str()),
        ("20261216T105138", "20261216T105138")
    );
    assert_eq!(string(&d, at), (String::new(), d.len()));

    let (data, _, _) = ask_card(&mut r, &mut card, op::GET_OBJECT_INFO, 2, &[4]);
    assert_eq!(u16_at(&data.unwrap(), 4), UNDEFINED);
    for handle in [0, 5, ALL] {
        let (data, code, _) = ask_card(&mut r, &mut card, op::GET_OBJECT_INFO, 3, &[handle]);
        assert_eq!((data, code), (None, response::INVALID_OBJECT_HANDLE));
    }
}

#[test]
fn a_file_comes_whole_or_in_part() {
    let mut r = opened();
    let mut card = Card::with(&[(3, "CALL0001.WAV", 5000)]);
    let bytes = card.files[0].2.clone();
    let (data, code, params) = ask_card(&mut r, &mut card, op::GET_OBJECT, 1, &[3]);
    assert_eq!((code, params), (response::OK, vec![]));
    assert_eq!(data.unwrap(), bytes);

    let (data, code, params) = ask_card(
        &mut r,
        &mut card,
        op::GET_PARTIAL_OBJECT,
        2,
        &[3, 4000, 300],
    );
    assert_eq!((code, params), (response::OK, vec![300]));
    assert_eq!(data.unwrap(), bytes[4000..4300]);
    // Asked past the end: what there is.
    let (data, _, params) = ask_card(
        &mut r,
        &mut card,
        op::GET_PARTIAL_OBJECT,
        3,
        &[3, 4900, 300],
    );
    assert_eq!((data.unwrap(), params), (bytes[4900..].to_vec(), vec![100]));
}

#[test]
fn a_read_that_fails_sends_zeros_and_says_so() {
    let mut r = opened();
    let mut card = Card::with(&[(3, "CALL0001.WAV", 1000)]);
    card.fail_at = Some(500);
    let bytes = card.files[0].2.clone();
    let (data, code, _) = ask_card(&mut r, &mut card, op::GET_OBJECT, 1, &[3]);
    assert_eq!(code, response::INCOMPLETE_TRANSFER);
    let data = data.unwrap();
    assert_eq!(data.len(), 1000);
    assert_eq!(data[..500], bytes[..500]);
    assert!(data[500..].iter().all(|&b| b == 0));
    // The next command starts afresh.
    card.fail_at = None;
    assert_eq!(
        ask_card(&mut r, &mut card, op::GET_OBJECT, 2, &[3]).1,
        response::OK
    );
}

#[test]
fn a_file_is_deleted_unless_busy() {
    let mut r = opened();
    let mut card = Card::with(&[(3, "CALL0001.WAV", 10), (4, "CALL0002.WAV", 10)]);
    card.busy = true;
    assert_eq!(
        ask_card(&mut r, &mut card, op::DELETE_OBJECT, 1, &[3, 0]).1,
        response::DEVICE_BUSY
    );
    card.busy = false;
    assert_eq!(
        ask_card(&mut r, &mut card, op::DELETE_OBJECT, 2, &[3, 0]).1,
        response::OK
    );
    assert_eq!(
        ask_card(&mut r, &mut card, op::DELETE_OBJECT, 3, &[3, 0]).1,
        response::INVALID_OBJECT_HANDLE
    );
    assert_eq!(
        ask_card(&mut r, &mut card, op::DELETE_OBJECT, 4, &[ALL, 0]).1,
        response::PARAMETER_NOT_SUPPORTED
    );
    assert_eq!(card.files.len(), 1);
}

#[test]
fn files_wait_for_the_call_to_end() {
    let mut r = opened();
    let mut card = Card::with(&[(3, "CALL0001.WAV", 1000)]);
    card.calling = true;
    let (data, code, _) = ask_card(&mut r, &mut card, op::GET_OBJECT, 1, &[3]);
    assert_eq!((data, code), (None, response::DEVICE_BUSY));
    let (_, code, _) = ask_card(&mut r, &mut card, op::GET_PARTIAL_OBJECT, 2, &[3, 0, 10]);
    assert_eq!(code, response::DEVICE_BUSY);
    // The list and the file's info need no transfer.
    assert_eq!(
        ask_card(&mut r, &mut card, op::GET_OBJECT_INFO, 3, &[3]).1,
        response::OK
    );
    assert_eq!(
        ask_card(&mut r, &mut card, op::GET_OBJECT_HANDLES, 4, &[ALL, 0, 0]).1,
        response::OK
    );

    // A call that starts during a transfer cuts it short.
    card.calling = false;
    assert_eq!(
        r.command(&command(op::GET_OBJECT, 5, &[3]), &IDENTITY, &mut card),
        Some(Phase::ToHost)
    );
    let mut piece = [0; 400];
    assert_eq!(r.fill(&mut card, &mut piece), 400);
    card.calling = true;
    while r.data_left() > 0 {
        let n = r.fill(&mut card, &mut piece);
        assert!(piece[..n].iter().all(|&b| b == 0));
    }
    let resp = r.response().to_vec();
    assert_eq!(u16_at(&resp, 6), response::INCOMPLETE_TRANSFER);
}

#[test]
fn an_event_names_its_object() {
    let mut r = opened();
    let _ = ask(&mut r, op::GET_STORAGE_IDS, 7, &[]);
    let e = r.event(event::OBJECT_ADDED, 3);
    assert_eq!(u32_at(&e, 0), 16);
    assert_eq!(u16_at(&e, 4), EVENT);
    assert_eq!(u16_at(&e, 6), event::OBJECT_ADDED);
    assert_eq!(u32_at(&e, 8), 7);
    assert_eq!(u32_at(&e, 12), 3);
}

/// Send Object Info's dataset for a file `name` of `size` bytes, in
/// `format`.
fn info(name: &str, size: u32, format: u16) -> Vec<u8> {
    let mut d = Vec::new();
    d.extend_from_slice(&STORAGE_ID.to_le_bytes());
    d.extend_from_slice(&format.to_le_bytes());
    d.extend_from_slice(&0u16.to_le_bytes());
    d.extend_from_slice(&size.to_le_bytes());
    d.extend_from_slice(&[0; 40]); // thumbnail, image, parent, association, sequence
    let units: Vec<u16> = name.encode_utf16().collect();
    d.push(units.len() as u8 + 1);
    for u in units.iter().chain(&[0]) {
        d.extend_from_slice(&u.to_le_bytes());
    }
    d.extend_from_slice(&[0, 0, 0]); // dates and keywords: empty
    d
}

/// Runs a command whose data comes from the host: `data`, taken `piece`
/// bytes at a time. The response code and parameters.
fn send_card(
    r: &mut Responder,
    card: &mut Card,
    code: u16,
    transaction: u32,
    params: &[u32],
    data: &[u8],
    piece: usize,
) -> (u16, Vec<u32>) {
    let phase = r
        .command(&command(code, transaction, params), &IDENTITY, card)
        .unwrap();
    assert_eq!(phase, Phase::FromHost);
    let mut c = Vec::new();
    let length = (HEADER + data.len()) as u32;
    c.extend_from_slice(&length.to_le_bytes());
    c.extend_from_slice(&DATA.to_le_bytes());
    c.extend_from_slice(&code.to_le_bytes());
    c.extend_from_slice(&transaction.to_le_bytes());
    c.extend_from_slice(data);
    let mut at = 0;
    while r.data_wanted() > 0 {
        let n = piece.min(r.data_wanted() as usize).min(c.len() - at);
        assert!(n > 0, "the responder wants more than the host sends");
        assert_eq!(r.receive(card, &c[at..at + n]), n);
        at += n;
    }
    assert_eq!(
        at,
        (length as usize).min(c.len()),
        "took the whole container"
    );
    let resp = r.response().to_vec();
    assert_eq!(u32_at(&resp, 8), transaction);
    let params = resp[HEADER..].chunks(4).map(|c| u32_at(c, 0)).collect();
    (u16_at(&resp, 6), params)
}

fn content(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 13 % 251) as u8).collect()
}

#[test]
fn a_file_sent_with_its_info_is_kept() {
    let mut r = opened();
    let mut card = Card::default();
    let (code, params) = send_card(
        &mut r,
        &mut card,
        op::SEND_OBJECT_INFO,
        2,
        &[STORAGE_ID, ALL],
        &info("UPDATE.BIN", 1000, UNDEFINED),
        7,
    );
    assert_eq!(code, response::OK);
    assert_eq!(params, [STORAGE_ID, 0, 1]);
    let bytes = content(1000);
    let (code, params) = send_card(&mut r, &mut card, op::SEND_OBJECT, 3, &[], &bytes, 333);
    assert_eq!((code, params.len()), (response::OK, 0));
    assert_eq!(card.files, [(1, "UPDATE.BIN", bytes)]);
    assert_eq!(card.finished, [1]);
    let (data, code, _) = ask_card(&mut r, &mut card, op::GET_OBJECT_INFO, 4, &[1]);
    assert_eq!(code, response::OK);
    let d = data.unwrap();
    assert_eq!(u32_at(&d, 8), 1000);
    assert_eq!(string(&d, 52).0, "UPDATE.BIN");
}

#[test]
fn an_empty_file_is_kept_too() {
    // Android makes a file this way, then sends it again with its bytes.
    let mut r = opened();
    let mut card = Card::default();
    let i = info("NOTES.TXT", 0, UNDEFINED);
    let (code, _) = send_card(&mut r, &mut card, op::SEND_OBJECT_INFO, 2, &[0, 0], &i, 512);
    assert_eq!(code, response::OK);
    let (code, _) = send_card(&mut r, &mut card, op::SEND_OBJECT, 3, &[], &[], 512);
    assert_eq!(code, response::OK);
    assert_eq!(card.files, [(1, "NOTES.TXT", Vec::new())]);
    assert_eq!(card.finished, [1]);
}

#[test]
fn send_object_needs_its_info_first() {
    let mut r = opened();
    let mut card = Card::default();
    let bytes = content(100);
    let (code, _) = send_card(&mut r, &mut card, op::SEND_OBJECT, 2, &[], &bytes, 64);
    assert_eq!(code, response::NO_VALID_OBJECT_INFO);
    // Once: a second Send Object has no info either.
    let i = info("A.BIN", 100, UNDEFINED);
    let _ = send_card(&mut r, &mut card, op::SEND_OBJECT_INFO, 3, &[0, 0], &i, 64);
    let _ = send_card(&mut r, &mut card, op::SEND_OBJECT, 4, &[], &bytes, 64);
    let (code, _) = send_card(&mut r, &mut card, op::SEND_OBJECT, 5, &[], &bytes, 64);
    assert_eq!(code, response::NO_VALID_OBJECT_INFO);
    assert_eq!(card.files.len(), 1);
}

#[test]
fn new_files_the_store_cannot_keep_are_refused() {
    let mut r = opened();
    let mut card = Card::with(&[(1, "CALL0001.WAV", 10)]);
    card.room = Some(500);
    let mut try_info = |card: &mut Card, d: &[u8], params: &[u32]| {
        send_card(&mut r, card, op::SEND_OBJECT_INFO, 2, params, d, 100).0
    };
    let folder = info("MUSIC", 0, ASSOCIATION);
    assert_eq!(
        try_info(&mut card, &folder, &[0, 0]),
        response::ACCESS_DENIED
    );
    let accented = info("caf\u{e9}.txt", 1, UNDEFINED);
    assert_eq!(
        try_info(&mut card, &accented, &[0, 0]),
        response::ACCESS_DENIED
    );
    let taken = info("CALL0001.WAV", 1, UNDEFINED);
    assert_eq!(
        try_info(&mut card, &taken, &[0, 0]),
        response::ACCESS_DENIED
    );
    let large = info("BIG.BIN", 501, UNDEFINED);
    assert_eq!(try_info(&mut card, &large, &[0, 0]), response::STORE_FULL);
    let fine = info("OK.BIN", 1, UNDEFINED);
    assert_eq!(
        try_info(&mut card, &fine, &[7, 0]),
        response::INVALID_STORAGE_ID
    );
    assert_eq!(
        try_info(&mut card, &fine, &[0, 5]),
        response::INVALID_PARENT_OBJECT
    );
    card.busy = true;
    assert_eq!(try_info(&mut card, &fine, &[0, 0]), response::DEVICE_BUSY);
    assert_eq!(card.files.len(), 1);
}

#[test]
fn a_file_cut_short_keeps_what_came() {
    let mut r = opened();
    let mut card = Card::default();
    let i = info("A.BIN", 1000, UNDEFINED);
    let _ = send_card(&mut r, &mut card, op::SEND_OBJECT_INFO, 2, &[0, 0], &i, 100);
    let bytes = content(600);
    let (code, _) = send_card(&mut r, &mut card, op::SEND_OBJECT, 3, &[], &bytes, 100);
    assert_eq!(code, response::INCOMPLETE_TRANSFER);
    assert_eq!(card.files[0].2, bytes);
    assert_eq!(card.finished, [1]);
}

#[test]
fn a_file_the_host_abandons_is_ended() {
    let mut r = opened();
    let mut card = Card::default();
    let i = info("A.BIN", 1000, UNDEFINED);
    let _ = send_card(&mut r, &mut card, op::SEND_OBJECT_INFO, 2, &[0, 0], &i, 100);
    let _ = r.command(&command(op::SEND_OBJECT, 3, &[]), &IDENTITY, &mut card);
    let mut c = Vec::new();
    c.extend_from_slice(&1012u32.to_le_bytes());
    c.extend_from_slice(&DATA.to_le_bytes());
    c.extend_from_slice(&op::SEND_OBJECT.to_le_bytes());
    c.extend_from_slice(&3u32.to_le_bytes());
    c.extend_from_slice(&content(300));
    assert_eq!(r.receive(&mut card, &c), c.len());
    assert_eq!(r.data_wanted(), 700);
    r.abandon(&mut card);
    assert_eq!(r.data_wanted(), 0);
    assert_eq!(card.finished, [1]);
    assert_eq!(card.files[0].2, content(300));
}

#[test]
fn a_file_announced_before_a_reset_is_ended() {
    let mut r = opened();
    let mut card = Card::default();
    let i = info("A.BIN", 1000, UNDEFINED);
    let _ = send_card(&mut r, &mut card, op::SEND_OBJECT_INFO, 2, &[0, 0], &i, 100);
    r.reset();
    r.abandon(&mut card);
    assert_eq!(card.finished, [1]);
}

#[test]
fn a_store_that_takes_no_files_refuses_them() {
    struct ReadOnly;
    impl Store for ReadOnly {
        fn ready(&mut self) -> bool {
            true
        }
        fn can_transfer(&mut self) -> bool {
            true
        }
        fn space(&mut self) -> (u64, u64) {
            (0, 0)
        }
        fn next(&mut self, _: u32) -> Result<Option<Object>, Failure> {
            Ok(None)
        }
        fn object(&mut self, _: u32) -> Result<Object, Failure> {
            Err(Failure::Gone)
        }
        fn read(&mut self, _: u32, _: u32, _: &mut [u8]) -> Result<usize, Failure> {
            Err(Failure::Gone)
        }
        fn delete(&mut self, _: u32) -> Result<(), Failure> {
            Err(Failure::Gone)
        }
    }
    let mut r = opened();
    let _ = r.command(
        &command(op::SEND_OBJECT_INFO, 2, &[0, 0]),
        &IDENTITY,
        &mut ReadOnly,
    );
    let i = info("A.BIN", 1, UNDEFINED);
    let mut c = Vec::new();
    c.extend_from_slice(&((HEADER + i.len()) as u32).to_le_bytes());
    c.extend_from_slice(&DATA.to_le_bytes());
    c.extend_from_slice(&op::SEND_OBJECT_INFO.to_le_bytes());
    c.extend_from_slice(&2u32.to_le_bytes());
    c.extend_from_slice(&i);
    let _ = r.receive(&mut ReadOnly, &c);
    assert_eq!(u16_at(r.response(), 6), response::ACCESS_DENIED);
}
