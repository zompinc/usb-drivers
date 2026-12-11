//! What a handle permits.
//!
//! Rights live on the *handle*, not on the object. Two handles to one channel
//! can differ — a driver is given a VMO it may map but not write through, or a
//! job it may watch but not kill — and a handle's rights can only ever be
//! reduced: [`Requested::resolve`] refuses anything that is not a subset of
//! what is held. That monotonicity is the whole security argument of a
//! capability system, so it is decided in one function here rather than at
//! each call site in the kernel.

use core::ops::BitOr;

/// A set of rights.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct Rights(
    /// The flag word. Only the bits in [`Rights::ALL`] are defined.
    pub u32,
);

impl Rights {
    /// Nothing at all. A handle with no rights can still be closed.
    pub const NONE: Rights = Rights(0);
    /// A second handle to the same object may be made from this one.
    pub const DUPLICATE: Rights = Rights(1 << 0);
    /// The handle may be sent through a channel to another process.
    pub const TRANSFER: Rights = Rights(1 << 1);
    /// Data may be read: a channel's messages, a VMO's pages, a port's packets.
    pub const READ: Rights = Rights(1 << 2);
    /// Data may be written: a channel's messages, a VMO's pages, a port's
    /// user packets.
    pub const WRITE: Rights = Rights(1 << 3);
    /// The object's memory may be mapped into an address space.
    pub const MAP: Rights = Rights(1 << 4);
    /// The object's signals may be waited on, directly or through a port.
    pub const WAIT: Rights = Rights(1 << 5);
    /// The object may be controlled: a job killed, an interrupt bound or
    /// acknowledged.
    pub const MANAGE: Rights = Rights(1 << 6);
    /// A job's own limits may be set: its memory, its tasks and its processor
    /// weight (`job_set_limit`).
    ///
    /// Apart from [`Rights::MANAGE`] because the two are held by different
    /// people. Whoever is delegated a cgroup may kill and fill its job, but
    /// its limits are its delegator's, as on Linux, where the delegatee owns
    /// `cgroup.procs` and root still owns `memory.max`. A job made with
    /// `job_create` carries it, so a limit can be set on what one makes.
    pub const SET_LIMIT: Rights = Rights(1 << 7);
    /// Memory may be promised to the job: its reservation set
    /// (`job_set_limit` with `JOB_RESERVE`, `docs/microkernel/K12.md`).
    ///
    /// Apart from [`Rights::SET_LIMIT`], and in no set a new object carries,
    /// because a limit binds the job while a reservation binds every other
    /// job on the machine: what it promises, nobody else may take. A job made
    /// with `job_create` carries it only when the handle it was made through
    /// does, so it is delegated only by whoever holds it.
    pub const RESERVE: Rights = Rights(1 << 8);

    /// A pager may be served through the handle: VMOs made over it, pages
    /// supplied, requests failed, pages marked dirty and written back
    /// (`docs/microkernel/K3.md`). Bit 8 is K12's.
    pub const PAGER: Rights = Rights(1 << 9);

    /// Instructions may be fetched from the object's memory: on a VMO, its
    /// pages may be mapped executable; on an address space, executable
    /// mappings may be made in it. An executable mapping by handle needs it on
    /// both (`docs/microkernel/K2.md`). Bits 8 and 9 are K12's and K3's.
    pub const EXECUTE: Rights = Rights(1 << 10);

    /// A supervisor may be attached: an exception channel on a process or a
    /// job (`docs/microkernel/K4.md` §2.2), which hears the faults of the
    /// process, or of every process in the job and the jobs inside it.
    ///
    /// Apart from [`Rights::MANAGE`] because it is more: a supervisor that
    /// resumes a fault with a context of its own runs any code it likes with
    /// every handle the process holds, including those others give it later.
    /// So the kernel never hands it out with authority of its own: only
    /// `process_create` and `job_create` answer it ([`Rights::PROCESS_CREATED`],
    /// [`Rights::JOB_CREATED`]), to the caller that chose the image and
    /// holds `MANAGE` on the job, which is the authority a parent has over
    /// a child under `ptrace`. [`Rights::PROCESS`] and [`Rights::JOB`],
    /// what `devmgr_start`, `job_for_cgroup` and the root job's handles carry,
    /// never hold it. Bits 8 to 10 are other rows' (K12, K3, K2).
    pub const SUPERVISE: Rights = Rights(1 << 11);
    /// A thread may be kicked out of restricted mode
    /// (`docs/microkernel/K1.md` §2.4).
    pub const SIGNAL: Rights = Rights(1 << 12);

    /// A device's function may be attached to the IOMMU domain the kernel
    /// makes for it (`device_bind_domain`, `docs/microkernel/K8.md`). The
    /// kernel mints it only on the handle `devmgr` keeps of each pair, and
    /// only in a kernel whose nodes need an explicit bind. No call names a
    /// domain, a unit or a table: this right moves none of them.
    pub const BIND_DOMAIN: Rights = Rights(1 << 13);

    /// Every defined right.
    pub const ALL: Rights = Rights(
        0xFF | Rights::RESERVE.0
            | Rights::PAGER.0
            | Rights::EXECUTE.0
            | Rights::SUPERVISE.0
            | Rights::SIGNAL.0
            | Rights::BIND_DOMAIN.0,
    );

    /// What a new channel endpoint carries.
    pub const CHANNEL: Rights = Rights(
        Rights::DUPLICATE.0
            | Rights::TRANSFER.0
            | Rights::READ.0
            | Rights::WRITE.0
            | Rights::WAIT.0,
    );
    /// What a new port carries.
    pub const PORT: Rights = Rights::CHANNEL;
    /// What a new VMO carries.
    pub const VMO: Rights = Rights(
        Rights::DUPLICATE.0 | Rights::TRANSFER.0 | Rights::READ.0 | Rights::WRITE.0 | Rights::MAP.0,
    );
    /// What a new job carries.
    pub const JOB: Rights = Rights(
        Rights::DUPLICATE.0
            | Rights::TRANSFER.0
            | Rights::WAIT.0
            | Rights::MANAGE.0
            | Rights::SET_LIMIT.0,
    );
    /// What a new interrupt carries.
    ///
    /// No [`Rights::DUPLICATE`]. An interrupt is acknowledged by whoever
    /// serviced it, and two holders racing to acknowledge one line is a lost
    /// or doubled interrupt. It can still be *moved*, which is how `devmgr`
    /// hands it to a driver.
    pub const INTERRUPT: Rights = Rights(Rights::TRANSFER.0 | Rights::WAIT.0 | Rights::MANAGE.0);
    /// What a handle to a device node carries.
    ///
    /// [`Rights::MANAGE`] to mint the device's interrupts and I/O mappings,
    /// and [`Rights::TRANSFER`] so `devmgr` can hand it to a driver. No
    /// [`Rights::DUPLICATE`], for the reason [`Rights::INTERRUPT`] has none: a
    /// device has one driver.
    pub const DEVICE: Rights = Rights(Rights::TRANSFER.0 | Rights::MANAGE.0);
    /// What a new I/O mapping carries.
    ///
    /// No [`Rights::DUPLICATE`], for the reason [`Rights::INTERRUPT`] has
    /// none: a device's registers have one driver.
    pub const IO_MAPPING: Rights = Rights(Rights::TRANSFER.0 | Rights::MAP.0);
    /// What a new pin carries.
    ///
    /// [`Rights::READ`] to ask for its device addresses, and nothing else. No
    /// [`Rights::TRANSFER`]: a pin is the driver's promise that its device may
    /// reach those pages, and it is kept, or given back by closing it, where it
    /// was made.
    pub const PIN: Rights = Rights(Rights::READ.0);
    /// What a new address space carries, from `space_create`, and the most
    /// `process_space` may give.
    ///
    /// No [`Rights::WAIT`] or [`Rights::MANAGE`]: a space has no signal, and
    /// nothing to control beyond its mappings ([`Rights::MAP`]), executable
    /// ones ([`Rights::EXECUTE`]), and copies out of ([`Rights::READ`]) and
    /// into ([`Rights::WRITE`]) its memory.
    pub const SPACE: Rights = Rights(
        Rights::DUPLICATE.0
            | Rights::TRANSFER.0
            | Rights::READ.0
            | Rights::WRITE.0
            | Rights::MAP.0
            | Rights::EXECUTE.0,
    );
    /// What a new pager carries.
    ///
    /// No [`Rights::DUPLICATE`]: there is one handle, so its close is the
    /// pager's death, which fails every fault waiting on it. It can be moved,
    /// so that a restarted server can take it up (K13).
    pub const PAGER_OBJECT: Rights = Rights(Rights::TRANSFER.0 | Rights::PAGER.0);
    /// What a pager's keeper carries (K13): it takes the pager up, and moves. No
    /// `DUPLICATE`: there is one keeper, and its close is what it is.
    pub const KEEPER: Rights = Rights(Rights::TRANSFER.0 | Rights::MANAGE.0);
    /// What a handle to a thread carries (`docs/microkernel/K11.md` §2.2).
    /// [`Rights::MANAGE`] is `THREAD_AFFINITY`'s (ledger 6268, A).
    pub const THREAD: Rights = Rights(
        Rights::MANAGE.0
            | Rights::SIGNAL.0
            | Rights::WAIT.0
            | Rights::READ.0
            | Rights::DUPLICATE.0
            | Rights::TRANSFER.0,
    );
    /// What a handle to a region carries (`docs/microkernel/K11.md` §2.2).
    pub const REGION: Rights = Rights(Rights::MANAGE.0 | Rights::DUPLICATE.0 | Rights::TRANSFER.0);
    /// What a handle to a process carries.
    ///
    /// [`Rights::WAIT`] to hear that it has ended, directly or through a port,
    /// and [`Rights::MANAGE`] for the calls that act on it, which come with
    /// native process creation.
    ///
    /// One of those calls reaches inside the process, and only before it
    /// starts: `process_space` gives the creator -- through a handle
    /// `process_create` made -- a handle to its address space, until
    /// `process_start`. That space handle keeps its rights after the start;
    /// no other call reads or writes a process's memory, takes or copies its
    /// handles, or gives it anything once it has started. So the rule is:
    /// only the creator, only through a space handle it took before the
    /// start, and no wider than that handle's rights. A handle to a process
    /// the kernel started with authority of its own -- `devmgr` under
    /// `ferrix.devmgr=init` -- hands its holder none of that authority.
    pub const PROCESS: Rights =
        Rights(Rights::DUPLICATE.0 | Rights::TRANSFER.0 | Rights::WAIT.0 | Rights::MANAGE.0);
    /// What a new timer carries (`docs/microkernel/K10.md`).
    ///
    /// [`Rights::WAIT`] to hear it fire, directly or through a port, and
    /// [`Rights::WRITE`] to set and cancel it. It may be duplicated and moved:
    /// a timer holds nothing but its deadline.
    pub const TIMER: Rights =
        Rights(Rights::DUPLICATE.0 | Rights::TRANSFER.0 | Rights::WAIT.0 | Rights::WRITE.0);
    /// What `process_create` answers: [`Rights::PROCESS`] and
    /// [`Rights::SUPERVISE`], for the caller that chose its image and its
    /// bootstrap.
    pub const PROCESS_CREATED: Rights = Rights(Rights::PROCESS.0 | Rights::SUPERVISE.0);
    /// What `job_create` answers: [`Rights::JOB`] and [`Rights::SUPERVISE`].
    pub const JOB_CREATED: Rights = Rights(Rights::JOB.0 | Rights::SUPERVISE.0);
    /// What the read end of an exception channel carries: a supervisor reads
    /// its reports and may hand the end on, but never writes to it, since
    /// the kernel holds the only writing end.
    pub const EXCEPTION_CHANNEL: Rights =
        Rights(Rights::DUPLICATE.0 | Rights::TRANSFER.0 | Rights::READ.0 | Rights::WAIT.0);
    /// What an exception -- one faulting thread, held in the kernel until a
    /// verdict -- carries: its registers read ([`Rights::READ`]) and written
    /// ([`Rights::WRITE`]), a verdict given ([`Rights::MANAGE`]), and the
    /// handle moved to another supervisor ([`Rights::TRANSFER`]). No
    /// [`Rights::DUPLICATE`]: one holder decides, and its last handle closed
    /// undecided hands the fault on.
    pub const EXCEPTION: Rights =
        Rights(Rights::TRANSFER.0 | Rights::READ.0 | Rights::WRITE.0 | Rights::MANAGE.0);

    /// Whether every right in `other` is also in `self`.
    #[must_use]
    pub const fn contains(self, other: Rights) -> bool {
        self.0 & other.0 == other.0
    }

    /// The rights in both.
    #[must_use]
    pub const fn intersection(self, other: Rights) -> Rights {
        Rights(self.0 & other.0)
    }

    /// Whether no bit outside [`Rights::ALL`] is set.
    #[must_use]
    pub const fn is_known(self) -> bool {
        self.0 & !Rights::ALL.0 == 0
    }
}

impl BitOr for Rights {
    type Output = Rights;

    fn bitor(self, other: Rights) -> Rights {
        Rights(self.0 | other.0)
    }
}

/// The register value that asks for a duplicate with the rights already held.
///
/// Bit 31, outside [`Rights::ALL`] and never a right, so it cannot be confused
/// with a request for some particular set.
pub const SAME_RIGHTS: u32 = 1 << 31;

/// What a `handle_duplicate` or `handle_replace` caller asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requested {
    /// Whatever the original holds.
    Same,
    /// Exactly these, which must be a subset of what the original holds.
    Exactly(Rights),
}

impl Requested {
    /// Read a request from an argument register.
    ///
    /// `None` for any bit that is not a defined right, rather than ignoring
    /// it. A program asking to keep a right this kernel does not know about
    /// believes it will hold something it will not; a newer program on an
    /// older kernel should find that out here, as `EINVAL`, not later as a
    /// refusal it cannot explain.
    #[must_use]
    pub const fn from_register(value: u64) -> Option<Requested> {
        if value == SAME_RIGHTS as u64 {
            return Some(Requested::Same);
        }
        if value > u32::MAX as u64 {
            return None;
        }
        let rights = Rights(value as u32);
        if rights.is_known() {
            Some(Requested::Exactly(rights))
        } else {
            None
        }
    }

    /// The rights the new handle gets, given what the original `held`.
    ///
    /// `None` if the request would add a right. This is the one place the
    /// rule "rights only ever shrink" is decided.
    #[must_use]
    pub const fn resolve(self, held: Rights) -> Option<Rights> {
        match self {
            Requested::Same => Some(held),
            Requested::Exactly(wanted) => {
                if held.contains(wanted) {
                    Some(wanted)
                } else {
                    None
                }
            }
        }
    }
}

/// What a handle to a native image carries (K15): it can be read and mapped
/// executable and moved, and neither written through nor duplicated. What the
/// kernel hands `devmgr` for each driver, and what `ferrix-process-builder`'s
/// `Image::new` narrows a VMO handle to.
pub const IMAGE_RIGHTS: Rights =
    Rights(Rights::READ.0 | Rights::MAP.0 | Rights::EXECUTE.0 | Rights::TRANSFER.0);

/// What the partition manager holds of an image a service unit is handed
/// (`docs/microkernel/NATIVE-SERVICES.md` §3.4, NS-4a): [`IMAGE_RIGHTS`] and
/// `DUPLICATE`, so that each start of the service gets a duplicate with
/// [`IMAGE_RIGHTS`] alone and the manager keeps the image for the next.
pub const HANDED_IMAGE_RIGHTS: Rights = Rights(IMAGE_RIGHTS.0 | Rights::DUPLICATE.0);

/// The debug log as a service unit holds it (NS-4a, ledger 11563 D4): it writes, and
/// the handle can be moved, which is how the manager gives it and how a unit gives its
/// own children theirs; never duplicated, so a unit has the one handle it was given.
pub const UNIT_LOG_RIGHTS: Rights = Rights(Rights::WRITE.0 | Rights::TRANSFER.0);

/// A data file or a public data file as a service unit holds it (NS-4a; ledger 11576 M2,
/// 11632 T5): read and mapped and moved, never written, executed or duplicated.
pub const UNIT_DATA_RIGHTS: Rights = Rights(Rights::READ.0 | Rights::MAP.0 | Rights::TRANSFER.0);

/// What the partition manager holds of a data file or public data file a unit is handed
/// (NS-4a, ledger 11656 H1): [`UNIT_DATA_RIGHTS`] and `DUPLICATE`, never `EXECUTE`.
pub const HANDED_DATA_RIGHTS: Rights = Rights(UNIT_DATA_RIGHTS.0 | Rights::DUPLICATE.0);

/// The TPM's node as the TPM service holds it (`docs/microkernel/TPM-SEALED-KEYS.md`
/// §4, L.object.380): `MANAGE`, to map its one window, and `TRANSFER`, without which the
/// manager could not write it into the service's start; never duplicated or bound, so the
/// service holds the one handle it was given.
pub const TPM_DEVICE_RIGHTS: Rights = Rights(Rights::MANAGE.0 | Rights::TRANSFER.0);

/// A unit's end of the kernel's network pair as the unit holds it
/// (NATIVE-SERVICES-NET.md §2): a channel's rights but `DUPLICATE`, so the end the
/// manager keeps across starts is the only one there is to keep.
pub const UNIT_NET_RIGHTS: Rights = Rights(Rights::CHANNEL.0 & !Rights::DUPLICATE.0);
