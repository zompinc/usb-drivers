//! The responder side of MTP (Media Transfer Protocol, built on PTP): what
//! lets a PC or a phone browse files on the board without the board giving
//! up its file system, as a USB drive would have to.
//!
//! The host sends a command container; the responder answers with a data
//! container when the operation has data for the host, then a response
//! container. [`Responder::command`] takes a command's bytes;
//! [`Responder::fill`] then hands out the data container a piece at a time,
//! as a file is too large to hold, and [`Responder::response`] the
//! response. The transport (USB bulk endpoints, in [`link`]) is
//! not this module's business.
//!
//! What the board offers is one storage of files through [`Store`]: the
//! host lists, reads and deletes them, and copies new ones in (Send Object
//! Info, then Send Object, whose data comes from the host:
//! [`Responder::receive`]). Nothing tells files apart by kind or puts them
//! in folders: all are in the root.

#![no_std]

pub mod link;

#[cfg(test)]
mod tests;

/// Container types.
const COMMAND: u16 = 1;
const DATA: u16 = 2;
const RESPONSE: u16 = 3;
const EVENT: u16 = 4;

/// The container header: length, type, code, transaction ID.
pub const HEADER: usize = 12;
/// The most parameters a command or response carries.
const MAX_PARAMS: usize = 5;
/// The largest response container.
pub const RESPONSE_BYTES: usize = HEADER + 4 * MAX_PARAMS;
/// An event container: the header and one parameter.
pub const EVENT_BYTES: usize = HEADER + 4;
/// The largest dataset this builds in memory: the device, storage and
/// object info.
pub const DATA_BYTES: usize = 1024;

/// Operations.
pub mod op {
    /// Who the device is and what it supports; allowed outside a session.
    pub const GET_DEVICE_INFO: u16 = 0x1001;
    /// Opens a session, whose ID the host picks.
    pub const OPEN_SESSION: u16 = 0x1002;
    /// Closes it.
    pub const CLOSE_SESSION: u16 = 0x1003;
    /// The storages' IDs.
    pub const GET_STORAGE_IDS: u16 = 0x1004;
    /// A storage's kind, size and free space.
    pub const GET_STORAGE_INFO: u16 = 0x1005;
    /// How many objects a storage holds.
    pub const GET_NUM_OBJECTS: u16 = 0x1006;
    /// The objects' handles.
    pub const GET_OBJECT_HANDLES: u16 = 0x1007;
    /// An object's name, size and dates.
    pub const GET_OBJECT_INFO: u16 = 0x1008;
    /// An object's bytes.
    pub const GET_OBJECT: u16 = 0x1009;
    /// Deletes an object.
    pub const DELETE_OBJECT: u16 = 0x100B;
    /// A new object's name and size, the object info dataset coming from
    /// the host; the response gives its handle.
    pub const SEND_OBJECT_INFO: u16 = 0x100C;
    /// The new object's bytes, from the host.
    pub const SEND_OBJECT: u16 = 0x100D;
    /// Some of an object's bytes: from an offset, up to a length.
    pub const GET_PARTIAL_OBJECT: u16 = 0x101B;
}

/// Events, each about one object, its handle the parameter.
pub mod event {
    /// A new object, such as a recording just started.
    pub const OBJECT_ADDED: u16 = 0x4002;
    /// An object is gone, such as a file the device deleted on its own.
    pub const OBJECT_REMOVED: u16 = 0x4003;
    /// An object's info changed, such as a recording's size once saved.
    pub const OBJECT_INFO_CHANGED: u16 = 0x4007;
}

/// The events the responder sends, as the device info lists them.
/// A host acts only on events listed there: Windows drops an unlisted
/// `ObjectRemoved`, and keeps showing the object.
const EVENTS: [u16; 3] = [
    event::OBJECT_ADDED,
    event::OBJECT_REMOVED,
    event::OBJECT_INFO_CHANGED,
];

/// Response codes.
pub mod response {
    /// Done.
    pub const OK: u16 = 0x2001;
    /// Failed, for no reason PTP names.
    pub const GENERAL_ERROR: u16 = 0x2002;
    /// The operation needs a session.
    pub const SESSION_NOT_OPEN: u16 = 0x2003;
    /// Not one of the device info's operations.
    pub const OPERATION_NOT_SUPPORTED: u16 = 0x2005;
    /// The data phase was cut short: what was sent is not all there is.
    pub const INCOMPLETE_TRANSFER: u16 = 0x2007;
    /// No room on the storage for the new object.
    pub const STORE_FULL: u16 = 0x200C;
    /// Not allowed, such as a name the storage cannot keep or has already.
    pub const ACCESS_DENIED: u16 = 0x200F;
    /// Send Object with no object info sent before it.
    pub const NO_VALID_OBJECT_INFO: u16 = 0x2015;
    /// A parameter this responder does not take, such as a format filter.
    pub const PARAMETER_NOT_SUPPORTED: u16 = 0x2006;
    /// No such storage.
    pub const INVALID_STORAGE_ID: u16 = 0x2008;
    /// No such object.
    pub const INVALID_OBJECT_HANDLE: u16 = 0x2009;
    /// Not now: try again later.
    pub const DEVICE_BUSY: u16 = 0x2019;
    /// Objects have no children here: only the root is a parent.
    pub const INVALID_PARENT_OBJECT: u16 = 0x201A;
    /// A parameter out of range, such as session ID 0.
    pub const INVALID_PARAMETER: u16 = 0x201D;
    /// A session is open already; its ID is the parameter.
    pub const SESSION_ALREADY_OPEN: u16 = 0x201E;
}

/// The operations [`Responder`] answers, as the device info lists them.
const OPERATIONS: [u16; 13] = [
    op::GET_DEVICE_INFO,
    op::OPEN_SESSION,
    op::CLOSE_SESSION,
    op::GET_STORAGE_IDS,
    op::GET_STORAGE_INFO,
    op::GET_NUM_OBJECTS,
    op::GET_OBJECT_HANDLES,
    op::GET_OBJECT_INFO,
    op::GET_OBJECT,
    op::DELETE_OBJECT,
    op::SEND_OBJECT_INFO,
    op::SEND_OBJECT,
    op::GET_PARTIAL_OBJECT,
];

/// Object formats: one PTP has no name for, a folder, and a WAV file.
const UNDEFINED: u16 = 0x3000;
const ASSOCIATION: u16 = 0x3001;
const WAV: u16 = 0x3008;
/// The formats the device info says it plays, which hosts read as the
/// formats it holds.
const FORMATS: [u16; 2] = [UNDEFINED, WAV];

/// The one storage's ID: physical storage 1, logical storage 1.
pub const STORAGE_ID: u32 = 0x0001_0001;
/// "All storages" and "all formats" in a command's parameters.
const ALL: u32 = 0xFFFF_FFFF;
/// Microsoft's vendor extension, which MTP is.
const MICROSOFT: u32 = 6;
/// Removable RAM: what an SD card is to PTP.
const REMOVABLE_RAM: u16 = 0x0004;
/// A file system with folders.
const HIERARCHICAL: u16 = 0x0002;
/// Objects may be read, written and deleted.
const READ_WRITE: u16 = 0x0000;

/// Who the device says it is.
#[derive(Clone, Copy, Debug)]
pub struct Identity<'a> {
    /// The manufacturer.
    pub manufacturer: &'a str,
    /// The product.
    pub model: &'a str,
    /// The firmware's version.
    pub version: &'a str,
    /// The serial number, which hosts use to recognise the device.
    pub serial: &'a str,
}

/// A file the storage holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Object {
    /// Its handle: neither 0 nor `0xFFFF_FFFF`, and the same for as long
    /// as the file lasts.
    pub handle: u32,
    /// Its name, ASCII, such as `CALL0001.WAV`.
    pub name: [u8; 12],
    /// How much of `name` is used.
    pub name_len: u8,
    /// Its length in bytes.
    pub size: u32,
    /// When it was last written, as FAT keeps it: the date, then the time.
    pub modified: (u16, u16),
}

impl Object {
    /// Its name.
    #[must_use]
    pub fn name(&self) -> &str {
        let name = part(&self.name, 0, usize::from(self.name_len));
        core::str::from_utf8(name).unwrap_or("")
    }

    fn format(&self) -> u16 {
        let name = self.name().as_bytes();
        let ext = name
            .len()
            .checked_sub(4)
            .map(|at| part(name, at, name.len()));
        if ext.is_some_and(|ext| ext.eq_ignore_ascii_case(b".wav")) {
            WAV
        } else {
            UNDEFINED
        }
    }
}

/// Why the storage did not do something.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// No such object.
    Gone,
    /// Not now, such as while a call is recorded.
    Busy,
    /// The storage failed.
    Io,
    /// No room for a new object.
    Full,
    /// Not allowed, such as a new object's name the storage cannot keep,
    /// or has already.
    Refused,
}

/// The storage the responder offers.
pub trait Store {
    /// Whether it can be read now. Commands, and each piece of data, wait
    /// until it can.
    fn ready(&mut self) -> bool;
    /// Whether objects' bytes may be sent now. While not, getting an
    /// object answers busy, and one under way is cut short, for a store
    /// whose reads must wait for something more urgent.
    fn can_transfer(&mut self) -> bool;
    /// Its size and free space, in bytes.
    fn space(&mut self) -> (u64, u64);
    /// The first object whose handle is above `after`: handles go up in
    /// the order objects are listed.
    ///
    /// # Errors
    ///
    /// The storage's failure.
    fn next(&mut self, after: u32) -> Result<Option<Object>, Failure>;
    /// The object with `handle`.
    ///
    /// # Errors
    ///
    /// [`Failure::Gone`], or the storage's failure.
    fn object(&mut self, handle: u32) -> Result<Object, Failure>;
    /// Reads object `handle`'s bytes from `offset` into `out`: how many,
    /// fewer only at its end.
    ///
    /// # Errors
    ///
    /// [`Failure::Gone`], or the storage's failure.
    fn read(&mut self, handle: u32, offset: u32, out: &mut [u8]) -> Result<usize, Failure>;
    /// Deletes object `handle`.
    ///
    /// # Errors
    ///
    /// [`Failure::Gone`], [`Failure::Busy`], or the storage's failure.
    fn delete(&mut self, handle: u32) -> Result<(), Failure>;
    /// Makes an empty object named `name` (as the host gave it), whose
    /// `size` bytes come next through [`Store::write`]: its handle. A
    /// store that takes no new objects keeps this default.
    ///
    /// # Errors
    ///
    /// [`Failure::Refused`] (the default), [`Failure::Full`],
    /// [`Failure::Busy`], or the storage's failure.
    fn create(&mut self, name: &str, size: u32) -> Result<u32, Failure> {
        let _ = (name, size);
        Err(Failure::Refused)
    }
    /// Adds `bytes` to the end of object `handle`, the one made last.
    ///
    /// # Errors
    ///
    /// [`Failure::Gone`] when it is no longer being made, or the storage's
    /// failure.
    fn write(&mut self, handle: u32, bytes: &[u8]) -> Result<(), Failure> {
        let _ = (handle, bytes);
        Err(Failure::Gone)
    }
    /// Ends object `handle` with what was written: all of it, or less when
    /// the host stopped early.
    ///
    /// # Errors
    ///
    /// [`Failure::Gone`], or the storage's failure.
    fn finish(&mut self, handle: u32) -> Result<(), Failure> {
        let _ = handle;
        Err(Failure::Gone)
    }
}

/// What follows a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Only the response.
    Response,
    /// A data container to the host ([`Responder::fill`]), then the
    /// response.
    ToHost,
    /// A data container from the host ([`Responder::receive`]), then the
    /// response.
    FromHost,
}

/// What a data container from the host is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Incoming {
    /// Send Object Info's dataset, into [`Responder::data`].
    ObjectInfo,
    /// Send Object's bytes, for this object; `failed` once the store has
    /// refused some, the rest only taken in.
    Object {
        handle: u32,
        size: u32,
        failed: bool,
    },
}

/// A command from the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    /// The operation.
    pub code: u16,
    /// Its transaction ID, which the answer repeats.
    pub transaction: u32,
    /// Its parameters; those not sent are 0.
    pub params: [u32; MAX_PARAMS],
}

impl Command {
    /// Parses a command container: `None` if it is not one.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < HEADER {
            return None;
        }
        let length = u32_at(bytes, 0) as usize;
        if u16_at(bytes, 4) != COMMAND || length != bytes.len() || length > RESPONSE_BYTES {
            return None;
        }
        let mut params = [0; MAX_PARAMS];
        for (i, p) in params.iter_mut().enumerate() {
            let at = HEADER + 4 * i;
            if at + 4 <= length {
                *p = u32_at(bytes, at);
            }
        }
        Some(Self {
            code: u16_at(bytes, 6),
            transaction: u32_at(bytes, 8),
            params,
        })
    }
}

/// What a data container carries after its header (and, for handles,
/// their count).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Body {
    /// A dataset in [`Responder::data`], header included.
    Dataset,
    /// The objects' handles: the last one sent.
    Handles { after: u32 },
    /// An object's bytes from `offset`.
    Object { handle: u32, offset: u32 },
}

/// The responder: the session, and the answer under way.
#[derive(Debug)]
pub struct Responder {
    session: Option<u32>,
    data: [u8; DATA_BYTES],
    /// The data container's start: its header, and the handles' count.
    head: [u8; HEADER + 4],
    head_len: usize,
    body: Body,
    /// The data container's length, and how much of it is handed out.
    total: u32,
    sent: u32,
    /// The data could not all be had: the rest went as zeros.
    short: bool,
    transaction: u32,
    code: u16,
    /// The response's parameters, and how many there are.
    params: [u32; 3],
    params_len: usize,
    response: [u8; RESPONSE_BYTES],
    /// The data container the host is sending, if one is due.
    incoming: Option<Incoming>,
    /// The object the last Send Object Info made, and its size: Send
    /// Object's bytes go to it.
    new_object: Option<(u32, u32)>,
    /// The object being written, until it is finished.
    writing: Option<u32>,
}

impl Default for Responder {
    fn default() -> Self {
        Self::new()
    }
}

/// What [`Responder::run`] decides: the response code and parameter, and
/// the data phase's length, if there is one.
type Outcome = (u16, Option<u32>, Option<u32>);

impl Responder {
    /// No session yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            session: None,
            data: [0; DATA_BYTES],
            head: [0; HEADER + 4],
            head_len: 0,
            body: Body::Dataset,
            total: 0,
            sent: 0,
            short: false,
            transaction: 0,
            code: response::OK,
            params: [0; 3],
            params_len: 0,
            response: [0; RESPONSE_BYTES],
            incoming: None,
            new_object: None,
            writing: None,
        }
    }

    /// Whether a session is open.
    #[must_use]
    pub const fn in_session(&self) -> bool {
        self.session.is_some()
    }

    /// The event container for `code` about object `handle`. It carries
    /// the last command's transaction ID, as Android's own responder's
    /// events do: hosts take it, though the event belongs to none.
    #[must_use]
    pub fn event(&self, code: u16, handle: u32) -> [u8; EVENT_BYTES] {
        let mut e = [0; EVENT_BYTES];
        put_u32(&mut e, 0, len32(EVENT_BYTES));
        put_u16(&mut e, 4, EVENT);
        put_u16(&mut e, 6, code);
        put_u32(&mut e, 8, self.transaction);
        put_u32(&mut e, 12, handle);
        e
    }

    /// Forgets the session, as a USB reset or a class reset does.
    pub fn reset(&mut self) {
        self.session = None;
        self.total = 0;
        self.sent = 0;
        self.incoming = None;
    }

    /// Ends the object being written, or announced and not yet sent, if
    /// the host stopped (a cancel or a reset), with what came: the store
    /// keeps it.
    pub fn abandon<S: Store>(&mut self, store: &mut S) {
        self.incoming = None;
        let announced = self.new_object.take().map(|(handle, _)| handle);
        if let Some(handle) = self.writing.take().or(announced) {
            let _ = store.finish(handle);
        }
    }

    /// Runs the command in `bytes`: what comes before the response, or
    /// `None` when it is not a command container, which the host should
    /// not send.
    pub fn command<S: Store>(
        &mut self,
        bytes: &[u8],
        identity: &Identity,
        store: &mut S,
    ) -> Option<Phase> {
        let command = Command::parse(bytes)?;
        self.transaction = command.transaction;
        self.body = Body::Dataset;
        self.head_len = 0;
        self.sent = 0;
        self.total = 0;
        self.short = false;
        self.params_len = 0;
        if let Some((incoming, code)) = self.expect_data(&command) {
            // The host sends the data whatever the answer: it is taken in,
            // and the response says what came of it.
            self.incoming = Some(incoming);
            self.code = code;
            return Some(Phase::FromHost);
        }
        self.incoming = None;
        let (code, param, data) = self.run(&command, identity, store);
        self.code = code;
        if let Some(p) = param {
            self.params[0] = p;
            self.params_len = 1;
        }
        self.total = data.unwrap_or(0);
        if let Some(length) = data {
            let header = match self.body {
                Body::Dataset => &mut self.data[..HEADER],
                Body::Handles { .. } | Body::Object { .. } => &mut self.head[..HEADER],
            };
            put_u32(header, 0, length);
            put_u16(header, 4, DATA);
            put_u16(header, 6, command.code);
            put_u32(header, 8, command.transaction);
        }
        Some(if data.is_some() {
            Phase::ToHost
        } else {
            Phase::Response
        })
    }

    /// For the operations whose data comes from the host, what it is for
    /// and the response so far.
    fn expect_data(&mut self, command: &Command) -> Option<(Incoming, u16)> {
        let [storage, parent, ..] = command.params;
        let open = self.session.is_some();
        match command.code {
            op::SEND_OBJECT_INFO => {
                self.new_object = None;
                let code = if !open {
                    response::SESSION_NOT_OPEN
                } else if storage != 0 && storage != STORAGE_ID {
                    response::INVALID_STORAGE_ID
                } else if parent != 0 && parent != ALL {
                    response::INVALID_PARENT_OBJECT
                } else {
                    response::OK
                };
                Some((Incoming::ObjectInfo, code))
            }
            op::SEND_OBJECT => {
                let new = if open { self.new_object.take() } else { None };
                let Some((handle, size)) = new else {
                    let code = if open {
                        response::NO_VALID_OBJECT_INFO
                    } else {
                        response::SESSION_NOT_OPEN
                    };
                    return Some((
                        Incoming::Object {
                            handle: 0,
                            size: 0,
                            failed: true,
                        },
                        code,
                    ));
                };
                self.writing = Some(handle);
                Some((
                    Incoming::Object {
                        handle,
                        size,
                        failed: false,
                    },
                    response::OK,
                ))
            }
            _ => None,
        }
    }

    /// How many more bytes of the host's data container are due: the
    /// header's until it is in, then the rest. Read no more than this, or
    /// the next command is taken for data.
    #[must_use]
    pub fn data_wanted(&self) -> u32 {
        if self.incoming.is_none() {
            0
        } else if (self.sent as usize) < HEADER {
            len32(HEADER) - self.sent
        } else {
            self.total - self.sent
        }
    }

    /// Takes the next bytes of the host's data container, at most
    /// [`Responder::data_wanted`]: how many it took. Send Object's go to
    /// the store as they come, so it must be ready. Once the last is in,
    /// the response is set.
    pub fn receive<S: Store>(&mut self, store: &mut S, bytes: &[u8]) -> usize {
        let mut used = 0;
        while used < bytes.len() && self.data_wanted() > 0 {
            let at = self.sent as usize;
            let k = (self.data_wanted() as usize).min(bytes.len() - used);
            let chunk = part(bytes, used, used + k);
            if at < HEADER {
                part_mut(&mut self.head, at, at + k).copy_from_slice(chunk);
                if at + k == HEADER {
                    self.start_incoming();
                }
            } else {
                self.take_incoming(store, at - HEADER, chunk);
            }
            used += k;
            self.sent += len32(k);
        }
        if self.incoming.is_some() && self.data_wanted() == 0 {
            self.end_incoming(store);
        }
        used
    }

    /// The header is in: the container's length, if it is the data
    /// container the command calls for.
    fn start_incoming(&mut self) {
        let length = u32_at(&self.head, 0);
        let fits = u16_at(&self.head, 4) == DATA && length as usize >= HEADER;
        self.total = if fits { length } else { len32(HEADER) };
        if !fits {
            self.fail_incoming(response::GENERAL_ERROR);
        }
    }

    fn fail_incoming(&mut self, code: u16) {
        if self.code == response::OK {
            self.code = code;
        }
        if let Some(Incoming::Object { failed, .. }) = self.incoming.as_mut() {
            *failed = true;
        }
    }

    /// The data's bytes from `offset` after the header.
    fn take_incoming<S: Store>(&mut self, store: &mut S, offset: usize, chunk: &[u8]) {
        match self.incoming {
            Some(Incoming::ObjectInfo) => {
                // A longer dataset than this keeps: its tail is keywords.
                let room = part_mut(&mut self.data, offset, DATA_BYTES);
                let k = room.len().min(chunk.len());
                part_mut(room, 0, k).copy_from_slice(part(chunk, 0, k));
            }
            Some(Incoming::Object {
                handle,
                failed: false,
                ..
            }) => {
                if let Err(f) = store.write(handle, chunk) {
                    self.fail_incoming(failure(f));
                }
            }
            _ => {}
        }
    }

    /// All the data is in: does what it was for.
    fn end_incoming<S: Store>(&mut self, store: &mut S) {
        let received = self.total - len32(HEADER);
        match self.incoming.take() {
            Some(Incoming::ObjectInfo) if self.code == response::OK => {
                let length = (received as usize).min(DATA_BYTES);
                match new_object(part(&self.data, 0, length)) {
                    Err(code) => self.code = code,
                    Ok((name, name_len, size)) => {
                        let name = core::str::from_utf8(part(&name, 0, name_len)).unwrap_or("");
                        match store.create(name, size) {
                            Ok(handle) => {
                                self.new_object = Some((handle, size));
                                self.params = [STORAGE_ID, 0, handle];
                                self.params_len = 3;
                            }
                            Err(f) => self.code = failure(f),
                        }
                    }
                }
            }
            Some(Incoming::Object {
                handle,
                size,
                failed,
            }) if handle != 0 => {
                self.writing = None;
                let finished = store.finish(handle);
                if !failed {
                    self.code = match finished {
                        Err(f) => failure(f),
                        Ok(()) if received < size => response::INCOMPLETE_TRANSFER,
                        Ok(()) => response::OK,
                    };
                }
            }
            _ => {}
        }
    }

    /// How much of the data container is still to be handed out.
    #[must_use]
    pub const fn data_left(&self) -> u32 {
        self.total - self.sent
    }

    /// Puts the data container's next bytes in `out`, at least 4 bytes
    /// long: how many. Reads the storage, which must be ready.
    pub fn fill<S: Store>(&mut self, store: &mut S, out: &mut [u8]) -> usize {
        let mut n = 0;
        while n < out.len() && self.sent < self.total {
            let at = self.sent as usize;
            let left = (self.total - self.sent) as usize;
            let room = part_mut(out, n, n + left);
            let wrote = if at < self.head_len {
                let k = room.len().min(self.head_len - at);
                part_mut(room, 0, k).copy_from_slice(part(&self.head, at, at + k));
                k
            } else {
                match self.fill_body(store, at, room) {
                    Some(wrote) => wrote,
                    None => break,
                }
            };
            n += wrote;
            #[expect(clippy::cast_possible_truncation, reason = "at most `out`")]
            {
                self.sent += wrote as u32;
            }
        }
        n
    }

    /// Puts the body's next bytes, from `at` in the container, in `room`:
    /// how many, or `None` when `room` is too small for the next.
    fn fill_body<S: Store>(&mut self, store: &mut S, at: usize, room: &mut [u8]) -> Option<usize> {
        let room_len = room.len();
        match self.body {
            Body::Dataset => {
                room.copy_from_slice(part(&self.data, at, at + room_len));
                Some(room_len)
            }
            Body::Handles { after } => {
                if room_len < 4 {
                    return None;
                }
                let handle = match store.next(after) {
                    Ok(Some(o)) if !self.short => o.handle,
                    _ => {
                        self.short = true;
                        0
                    }
                };
                self.body = Body::Handles { after: handle };
                part_mut(room, 0, 4).copy_from_slice(&handle.to_le_bytes());
                Some(4)
            }
            Body::Object { handle, offset } => {
                #[expect(clippy::cast_possible_truncation, reason = "16")]
                let from = offset + self.sent - self.head_len as u32;
                let k = if self.short || !store.can_transfer() {
                    0
                } else {
                    store.read(handle, from, room).unwrap_or(0)
                };
                if k == 0 {
                    // Gone or failed: the length is promised, so zeros, and a
                    // response that says so.
                    self.short = true;
                    room.fill(0);
                    Some(room_len)
                } else {
                    Some(k)
                }
            }
        }
    }

    /// The response container, once the data is out.
    pub fn response(&mut self) -> &[u8] {
        let code = if self.short {
            response::INCOMPLETE_TRANSFER
        } else {
            self.code
        };
        let mut writer = Writer::new(&mut self.response);
        writer.u32(0);
        writer.u16(RESPONSE);
        writer.u16(code);
        writer.u32(self.transaction);
        for &p in part(&self.params, 0, self.params_len) {
            writer.u32(p);
        }
        let length = writer.at;
        put_u32(&mut self.response, 0, len32(length));
        part(&self.response, 0, length)
    }

    /// A dataset written to `self.data` after the header: the outcome
    /// that sends it.
    fn dataset(written: usize) -> Outcome {
        (response::OK, None, Some(len32(HEADER + written)))
    }

    /// Runs `command`: its response code and parameter, and the data
    /// container's length if it has one, its body set up.
    fn run<S: Store>(&mut self, command: &Command, identity: &Identity, store: &mut S) -> Outcome {
        let [p1, p2, p3, ..] = command.params;
        if command.code == op::GET_DEVICE_INFO {
            let n = device_info(&mut self.data, identity);
            return (response::OK, None, Some(len32(n)));
        }
        if command.code == op::OPEN_SESSION {
            return match self.session {
                Some(id) => (response::SESSION_ALREADY_OPEN, Some(id), None),
                None if p1 == 0 => (response::INVALID_PARAMETER, None, None),
                None => {
                    self.session = Some(p1);
                    (response::OK, None, None)
                }
            };
        }
        if !OPERATIONS.contains(&command.code) {
            return (response::OPERATION_NOT_SUPPORTED, None, None);
        }
        if self.session.is_none() {
            return (response::SESSION_NOT_OPEN, None, None);
        }
        let storage_ok = p1 == STORAGE_ID || p1 == ALL;
        let listing = matches!(command.code, op::GET_NUM_OBJECTS | op::GET_OBJECT_HANDLES);
        if listing && !storage_ok {
            return (response::INVALID_STORAGE_ID, None, None);
        }
        if listing && p2 != 0 {
            // A format to filter by.
            return (response::PARAMETER_NOT_SUPPORTED, None, None);
        }
        if listing && p3 != 0 && p3 != ALL {
            return (response::INVALID_PARENT_OBJECT, None, None);
        }
        match command.code {
            op::CLOSE_SESSION => {
                self.session = None;
                (response::OK, None, None)
            }
            op::GET_STORAGE_IDS => {
                let mut w = Writer::new(&mut self.data[HEADER..]);
                w.u32(1);
                w.u32(STORAGE_ID);
                Self::dataset(w.at)
            }
            op::GET_STORAGE_INFO if p1 == STORAGE_ID => {
                let (size, free) = store.space();
                let mut w = Writer::new(&mut self.data[HEADER..]);
                w.u16(REMOVABLE_RAM);
                w.u16(HIERARCHICAL);
                w.u16(READ_WRITE);
                w.u64(size);
                w.u64(free);
                w.u32(ALL); // free space in objects: not counted
                w.string("SD card");
                w.string("");
                Self::dataset(w.at)
            }
            op::GET_STORAGE_INFO => (response::INVALID_STORAGE_ID, None, None),
            op::GET_NUM_OBJECTS => match count(store) {
                Ok(n) => (response::OK, Some(n), None),
                Err(_) => (response::GENERAL_ERROR, None, None),
            },
            op::GET_OBJECT_HANDLES => match count(store) {
                Ok(n) => {
                    put_u32(&mut self.head, HEADER, n);
                    self.head_len = HEADER + 4;
                    self.body = Body::Handles { after: 0 };
                    (response::OK, None, Some(len32(HEADER + 4) + 4 * n))
                }
                Err(_) => (response::GENERAL_ERROR, None, None),
            },
            op::GET_OBJECT_INFO => match object(store, p1) {
                Ok(o) => {
                    let n = object_info(&mut self.data, &o);
                    Self::dataset(n)
                }
                Err(code) => (code, None, None),
            },
            op::GET_OBJECT | op::GET_PARTIAL_OBJECT => self.send_object(command, store),
            op::DELETE_OBJECT if p1 == ALL => (response::PARAMETER_NOT_SUPPORTED, None, None),
            op::DELETE_OBJECT => match store.delete(p1) {
                Ok(()) => (response::OK, None, None),
                Err(f) => (failure(f), None, None),
            },
            _ => (response::GENERAL_ERROR, None, None),
        }
    }
}

impl Responder {
    /// Sets up an object's bytes as the data: all of them, or for a
    /// partial object those from parameter 2, at most parameter 3.
    fn send_object<S: Store>(&mut self, command: &Command, store: &mut S) -> Outcome {
        let [handle, from, most, ..] = command.params;
        let o = match object(store, handle) {
            Ok(o) => o,
            Err(code) => return (code, None, None),
        };
        if !store.can_transfer() {
            return (response::DEVICE_BUSY, None, None);
        }
        let partial = command.code == op::GET_PARTIAL_OBJECT;
        let offset = if partial { from.min(o.size) } else { 0 };
        let length = if partial {
            (o.size - offset).min(most)
        } else {
            o.size
        };
        self.head_len = HEADER;
        self.body = Body::Object {
            handle: o.handle,
            offset,
        };
        let param = partial.then_some(length);
        (
            response::OK,
            param,
            Some(len32(HEADER).saturating_add(length)),
        )
    }
}

/// How many objects `store` holds.
fn count<S: Store>(store: &mut S) -> Result<u32, Failure> {
    let (mut n, mut after) = (0, 0);
    while let Some(o) = store.next(after)? {
        n += 1;
        after = o.handle;
    }
    Ok(n)
}

/// The object with `handle`, or the response that says why not.
fn object<S: Store>(store: &mut S, handle: u32) -> Result<Object, u16> {
    if handle == 0 || handle == ALL {
        return Err(response::INVALID_OBJECT_HANDLE);
    }
    store.object(handle).map_err(failure)
}

/// The response for `failure`.
const fn failure(failure: Failure) -> u16 {
    match failure {
        Failure::Gone => response::INVALID_OBJECT_HANDLE,
        Failure::Busy => response::DEVICE_BUSY,
        Failure::Io => response::GENERAL_ERROR,
        Failure::Full => response::STORE_FULL,
        Failure::Refused => response::ACCESS_DENIED,
    }
}

/// The longest name a new object may have.
const NAME_BYTES: usize = 254;

/// A new object's name, its length, and its size, from Send Object Info's
/// dataset; folders and names that are not ASCII are refused.
fn new_object(d: &[u8]) -> Result<([u8; NAME_BYTES], usize, u32), u16> {
    // Storage, format, protection, size, thumbnail (14 bytes), image (12),
    // parent, association (6), sequence number: the name is at 52.
    const NAME_AT: usize = 52;
    if d.len() <= NAME_AT {
        return Err(response::GENERAL_ERROR);
    }
    if u16_at(d, 4) == ASSOCIATION {
        return Err(response::ACCESS_DENIED);
    }
    let size = u32_at(d, 8);
    let units = usize::from(d.get(NAME_AT).copied().unwrap_or(0)).saturating_sub(1);
    let mut name = [0; NAME_BYTES];
    if units == 0 || units > NAME_BYTES || d.len() < NAME_AT + 1 + 2 * units {
        return Err(response::ACCESS_DENIED);
    }
    for (i, c) in name.iter_mut().take(units).enumerate() {
        let unit = u16_at(d, NAME_AT + 1 + 2 * i);
        match u8::try_from(unit) {
            Ok(b) if b.is_ascii() && b != 0 => *c = b,
            _ => return Err(response::ACCESS_DENIED),
        }
    }
    Ok((name, units, size))
}

/// FAT's date and time as PTP writes them: `YYYYMMDDThhmmss`.
fn date_time((date, time): (u16, u16)) -> [u8; 15] {
    let fields = [
        (1980 + u32::from(date >> 9), 4),
        (u32::from((date >> 5) & 0x0F), 2),
        (u32::from(date & 0x1F), 2),
        (u32::from(time >> 11), 2),
        (u32::from((time >> 5) & 0x3F), 2),
        (u32::from(time & 0x1F) * 2, 2),
    ];
    let mut out = [b'T'; 15];
    let mut at = 0;
    for (i, (mut value, digits)) in fields.into_iter().enumerate() {
        if i == 3 {
            at += 1; // the T
        }
        for d in out.iter_mut().skip(at).take(digits).rev() {
            *d = b'0' + (value % 10) as u8;
            value /= 10;
        }
        at += digits;
    }
    out
}

/// The object info dataset after the header: its length.
fn object_info(data: &mut [u8; DATA_BYTES], object: &Object) -> usize {
    let mut w = Writer::new(&mut data[HEADER..]);
    w.u32(STORAGE_ID);
    w.u16(object.format());
    w.u16(0); // protection: none
    w.u32(object.size);
    w.u16(0); // no thumbnail: its format,
    w.u32(0); // size,
    w.u32(0); // width
    w.u32(0); // and height
    w.u32(0); // not an image: width,
    w.u32(0); // height
    w.u32(0); // and depth
    w.u32(0); // parent: the root
    w.u16(0); // not an association (a folder)
    w.u32(0);
    w.u32(0); // sequence number
    w.string(object.name());
    let stamp = date_time(object.modified);
    let stamp = core::str::from_utf8(&stamp).unwrap_or("");
    w.string(stamp); // created: FAT's creation date is not kept apart
    w.string(stamp);
    w.string(""); // keywords
    w.at
}

/// The device info dataset after the header: its container's length.
fn device_info(data: &mut [u8; DATA_BYTES], identity: &Identity) -> usize {
    let mut w = Writer::new(&mut data[HEADER..]);
    w.u16(100); // PTP 1.00
    w.u32(MICROSOFT);
    w.u16(100);
    w.string("microsoft.com: 1.0; ");
    w.u16(0); // functional mode: standard
    w.u32(len32(OPERATIONS.len()));
    for code in OPERATIONS {
        w.u16(code);
    }
    w.u32(len32(EVENTS.len()));
    for code in EVENTS {
        w.u16(code);
    }
    w.u32(0); // device properties
    w.u32(0); // capture formats
    w.u32(len32(FORMATS.len()));
    for format in FORMATS {
        w.u16(format);
    }
    w.string(identity.manufacturer);
    w.string(identity.model);
    w.string(identity.version);
    w.string(identity.serial);
    HEADER + w.at
}

/// Writes little-endian values and PTP strings to a buffer, dropping what
/// does not fit.
struct Writer<'a> {
    bytes: &'a mut [u8],
    at: usize,
}

impl<'a> Writer<'a> {
    fn new(bytes: &'a mut [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn put(&mut self, part: &[u8]) {
        if let Some(place) = self.bytes.get_mut(self.at..self.at + part.len()) {
            place.copy_from_slice(part);
        }
        self.at += part.len();
    }

    fn u16(&mut self, value: u16) {
        self.put(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.put(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.put(&value.to_le_bytes());
    }

    /// A PTP string: its length in UTF-16 units with the terminator, then
    /// the units; an empty string is one zero byte. ASCII only, at most
    /// 254 characters.
    fn string(&mut self, text: &str) {
        let text = part(text.as_bytes(), 0, 254);
        if text.is_empty() {
            self.put(&[0]);
            return;
        }
        #[expect(clippy::cast_possible_truncation, reason = "at most 255")]
        self.put(&[(text.len() + 1) as u8]);
        for &c in text {
            self.u16(u16::from(c));
        }
        self.u16(0);
    }
}

/// `items[from..to]`, cut to what there is. The bounds here come from
/// lengths this module keeps, so the cut never happens; it stands in for a
/// panic, which firmware cannot afford.
pub(crate) fn part<T>(items: &[T], from: usize, to: usize) -> &[T] {
    let to = to.min(items.len());
    items.get(from.min(to)..to).unwrap_or_default()
}

/// [`part`], to write.
pub(crate) fn part_mut<T>(items: &mut [T], from: usize, to: usize) -> &mut [T] {
    let to = to.min(items.len());
    items.get_mut(from.min(to)..to).unwrap_or_default()
}

/// The little-endian value at `at`, or 0 past the end, which callers have
/// checked for.
fn u16_at(bytes: &[u8], at: usize) -> u16 {
    bytes
        .get(at..at + 2)
        .and_then(|b| b.try_into().ok())
        .map_or(0, u16::from_le_bytes)
}

/// [`u16_at`], for 32 bits.
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    bytes
        .get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .map_or(0, u32::from_le_bytes)
}

/// Writes `value` at `at`, if it fits.
fn put_u16(bytes: &mut [u8], at: usize, value: u16) {
    if let Some(field) = bytes.get_mut(at..at + 2) {
        field.copy_from_slice(&value.to_le_bytes());
    }
}

/// [`put_u16`], for 32 bits.
fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    if let Some(field) = bytes.get_mut(at..at + 4) {
        field.copy_from_slice(&value.to_le_bytes());
    }
}

/// A length that fits 32 bits: a dataset's, or a small count.
#[expect(clippy::cast_possible_truncation, reason = "a dataset or a piece")]
const fn len32(bytes: usize) -> u32 {
    bytes as u32
}
