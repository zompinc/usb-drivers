//! What the ABI promises, held against itself and against `src/lib/proto/linux-abi`.

use core::mem::{offset_of, size_of};

use ferrix_linux_abi::nr::{from_aarch64, from_arm, from_x86_64};

use crate::bootstrap::{
    INIT_HELLO_BYTES, INIT_HELLO_HANDLES, INIT_HELLO_VERSION, init_hello, init_hello_version,
};
use crate::handle::Handle;
use crate::nr::{self, ALL, FIRST, LAST, NativeCall};
use crate::rights::{Requested, Rights, SAME_RIGHTS};
use crate::signals::Signals;
use crate::status;
use crate::types::{
    APERTURE_INFO_BYTES, ApertureInfo, DEVICE_INFO_BYTES, DeviceInfo, IoMappingSpec,
    PROCESS_EXITED, PROCESS_KILLED, PROCESS_RUNNING, PortPacket, ProcessStatus, ReadActual,
    ReadAttested, TIMER_CLOCK_BOOT, TIMER_CLOCK_MONOTONIC, TIMER_SPEC_BYTES, TimerSpec,
};

#[test]
fn no_native_number_is_a_linux_number_on_any_architecture() {
    for number in FIRST..=LAST {
        assert_eq!(from_x86_64(number), None, "{number:#x} is an x86-64 call");
        assert_eq!(from_aarch64(number), None, "{number:#x} is an AArch64 call");
        assert_eq!(from_arm(number), None, "{number:#x} is an ARMv7-A call");
    }
}

#[test]
fn every_call_round_trips_through_its_number() {
    for call in ALL {
        let number = nr::number(call);
        assert!(nr::is_native(number), "{call:?} is outside the range");
        assert_eq!(nr::decode(number), Some(call), "{call:?} does not decode");
    }
}

#[test]
fn every_number_in_the_range_is_a_call_or_a_gap_and_no_call_is_listed_twice() {
    let decoded = (FIRST..=LAST).filter_map(nr::decode).count();
    assert_eq!(decoded, ALL.len(), "a number decodes to a call ALL omits");
    for (i, a) in ALL.iter().enumerate() {
        for b in ALL.iter().skip(i + 1) {
            assert_ne!(a, b, "{a:?} is listed twice");
        }
    }
}

#[test]
fn all_is_in_number_order() {
    let numbers = ALL.map(nr::number);
    assert!(numbers.is_sorted(), "ALL is out of order: {numbers:x?}");
}

#[test]
fn nothing_outside_the_range_decodes() {
    for number in [0, 1, FIRST - 1, LAST + 1, 0x0F_0000, usize::MAX] {
        assert!(!nr::is_native(number), "{number:#x} claimed as native");
        assert_eq!(nr::decode(number), None, "{number:#x} decoded");
    }
}

#[test]
fn pinning_sits_in_the_vmo_block() {
    assert_eq!(nr::decode(0x1025), Some(NativeCall::VmoPin));
    assert_eq!(nr::decode(0x1026), Some(NativeCall::VmoPinAddresses));
    assert_eq!(nr::decode(0x1048), Some(NativeCall::BlockRingCreate));
    assert_eq!(nr::decode(0x1049), Some(NativeCall::DeviceInfo));
    assert_eq!(nr::decode(0x104A), Some(NativeCall::DeviceQuiesce));
    assert_eq!(nr::decode(0x104F), Some(NativeCall::DeviceClock));
    assert_eq!(nr::decode(0x1057), Some(NativeCall::DeviceSetLimit));
    assert_eq!(nr::decode(0x1058), Some(NativeCall::DeviceGetLimit));
    assert_eq!(nr::decode(0x1059), Some(NativeCall::DeviceIsolation));
    assert_eq!(nr::decode(0x1027), Some(NativeCall::VmoExecutable));
    assert!(
        !Rights::PIN.contains(Rights::TRANSFER),
        "a pin stays with the driver that made it"
    );
}

#[test]
fn process_creation_opens_its_block() {
    assert_eq!(nr::decode(0x1030), Some(NativeCall::ProcessCreate));
    assert_eq!(nr::decode(0x1031), Some(NativeCall::ProcessStart));
    assert_eq!(nr::decode(0x1032), Some(NativeCall::ProcessGive));
    assert_eq!(nr::decode(0x1033), Some(NativeCall::ProcessBootstrap));
    assert_eq!(nr::decode(0x1034), Some(NativeCall::ProcessStatus));
    assert_eq!(nr::decode(0x1035), Some(NativeCall::ProcessSpace));
    assert_eq!(nr::decode(0x10A0), Some(NativeCall::ProcessMake));
    assert_eq!(nr::decode(0x10A1), Some(NativeCall::ProcessRun));
    for number in 0x1036..=0x1037 {
        assert_eq!(nr::decode(number), None, "{number:#x} was assigned");
    }
    assert_eq!(
        nr::decode(0x1029),
        Some(NativeCall::JobKill),
        "JobKill moved"
    );
}

#[test]
fn the_address_space_has_its_block() {
    assert_eq!(nr::decode(0x1079), Some(NativeCall::SpaceCreate));
    assert_eq!(nr::decode(0x107A), Some(NativeCall::SpaceMap));
    assert_eq!(nr::decode(0x107B), Some(NativeCall::SpaceUnmap));
    assert_eq!(nr::decode(0x107C), Some(NativeCall::SpaceProtect));
    assert_eq!(nr::decode(0x107D), Some(NativeCall::SpaceAllocate));
    assert_eq!(nr::decode(0x107E), Some(NativeCall::SpaceRead));
    assert_eq!(nr::decode(0x107F), Some(NativeCall::SpaceWrite));
    assert_eq!(nr::decode(0x1080), Some(NativeCall::SpaceClone));
}

#[test]
fn execute_is_never_given_with_a_new_vmo() {
    assert!(
        !Rights::VMO.contains(Rights::EXECUTE),
        "VmoCreate gives no EXECUTE"
    );
    assert!(Rights::SPACE.contains(Rights::EXECUTE | Rights::MAP));
    assert!(Rights::EXECUTE.is_known());
    assert_eq!(
        Requested::Exactly(Rights::READ | Rights::EXECUTE).resolve(Rights::VMO),
        None,
        "a duplicate cannot add EXECUTE"
    );
}

#[test]
fn status_names_are_pairwise_distinct() {
    for (i, a) in status::ALL.iter().enumerate() {
        for b in status::ALL.iter().skip(i + 1) {
            assert_ne!(a, b, "two native failures share errno {}", a.0);
        }
    }
}

#[test]
fn a_handle_that_does_not_fit_is_refused_rather_than_truncated() {
    assert_eq!(
        Handle::from_register(0x1001),
        Handle(0x1001),
        "a real value"
    );
    assert_eq!(
        Handle::from_register(0x1_0000_1001),
        Handle::INVALID,
        "upper bits must not be dropped"
    );
    assert_eq!(Handle::from_register(u64::MAX), Handle::INVALID, "all ones");
    assert!(!Handle::INVALID.is_valid(), "zero names nothing");
}

#[test]
fn rights_only_shrink() {
    let held = Rights::CHANNEL;
    assert_eq!(Requested::Same.resolve(held), Some(held), "same");
    assert_eq!(
        Requested::Exactly(Rights::READ).resolve(held),
        Some(Rights::READ),
        "a subset"
    );
    assert_eq!(
        Requested::Exactly(Rights::READ | Rights::MAP).resolve(held),
        None,
        "MAP is not held"
    );
    assert_eq!(
        Requested::Exactly(Rights::NONE).resolve(Rights::NONE),
        Some(Rights::NONE),
        "nothing from nothing"
    );
}

#[test]
fn a_rights_request_with_an_unknown_bit_is_refused() {
    assert_eq!(
        Requested::from_register(u64::from(SAME_RIGHTS)),
        Some(Requested::Same),
        "the sentinel"
    );
    assert_eq!(
        Requested::from_register(u64::from(Rights::ALL.0)),
        Some(Requested::Exactly(Rights::ALL)),
        "every defined right"
    );
    assert_eq!(
        Requested::from_register(0x100),
        Some(Requested::Exactly(Rights::RESERVE)),
        "bit 8 is RESERVE"
    );
    assert_eq!(
        Requested::from_register(1 << 14),
        None,
        "bit 14 is not a right"
    );
    assert_eq!(
        Requested::from_register(u64::from(Rights::SUPERVISE.0)),
        Some(Requested::Exactly(Rights::SUPERVISE)),
        "bit 11 is SUPERVISE"
    );
    assert_eq!(
        Requested::from_register(u64::from(SAME_RIGHTS | 1)),
        None,
        "the sentinel is exact"
    );
    assert_eq!(
        Requested::from_register(1 << 32),
        None,
        "wider than 32 bits"
    );
}

#[test]
fn default_rights_are_defined_rights() {
    for rights in [
        Rights::CHANNEL,
        Rights::PORT,
        Rights::VMO,
        Rights::JOB,
        Rights::INTERRUPT,
        Rights::IO_MAPPING,
        Rights::DEVICE,
        Rights::PROCESS,
        Rights::PROCESS_CREATED,
        Rights::JOB_CREATED,
        Rights::EXCEPTION_CHANNEL,
        Rights::SPACE,
    ] {
        assert!(rights.is_known(), "{rights:?} has an undefined bit");
    }
    assert!(!Rights::INTERRUPT.contains(Rights::DUPLICATE), "one owner");
    assert!(
        !Rights::IO_MAPPING.contains(Rights::DUPLICATE),
        "one driver"
    );
    assert!(
        Rights::INTERRUPT.contains(Rights::TRANSFER),
        "devmgr hands it on"
    );
    for rights in [
        Rights::CHANNEL,
        Rights::PORT,
        Rights::VMO,
        Rights::JOB,
        Rights::INTERRUPT,
        Rights::IO_MAPPING,
        Rights::DEVICE,
    ] {
        assert!(
            !rights.contains(Rights::RESERVE),
            "{rights:?}: no new object carries RESERVE"
        );
    }
}

#[test]
fn a_wait_for_an_undefined_signal_is_refused() {
    assert_eq!(
        Signals::from_register(u64::from(Signals::ALL.0)),
        Some(Signals::ALL),
        "every defined signal"
    );
    assert_eq!(
        Signals::from_register(1 << 4),
        Some(Signals::EMPTY),
        "bit 4 is a job's EMPTY"
    );
    assert_eq!(Signals::from_register(1 << 5), None, "bit 5");
    assert_eq!(Signals::from_register(1 << 40), None, "a high bit");
    assert!(
        (Signals::READABLE | Signals::PEER_CLOSED).intersects(Signals::PEER_CLOSED),
        "any, not all"
    );
}

#[test]
fn layouts_have_no_padding_and_match_on_every_target() {
    assert_eq!(size_of::<PortPacket>(), 32, "PortPacket");
    assert_eq!(offset_of!(PortPacket, key), 0, "key");
    assert_eq!(offset_of!(PortPacket, kind), 8, "kind");
    assert_eq!(offset_of!(PortPacket, signals), 12, "signals");
    assert_eq!(offset_of!(PortPacket, data), 16, "data");

    assert_eq!(size_of::<ReadActual>(), 8, "ReadActual");
    assert_eq!(offset_of!(ReadActual, handles), 4, "handles");

    assert_eq!(size_of::<ReadAttested>(), 24, "ReadAttested");
    assert_eq!(offset_of!(ReadAttested, handles), 4, "handles");
    assert_eq!(offset_of!(ReadAttested, process), 8, "process");
    assert_eq!(offset_of!(ReadAttested, job), 16, "job");

    assert_eq!(size_of::<IoMappingSpec>(), 16, "IoMappingSpec");
    assert_eq!(offset_of!(IoMappingSpec, len), 8, "len");

    assert_eq!(size_of::<Handle>(), 4, "Handle");

    assert_eq!(size_of::<ProcessStatus>(), 8, "ProcessStatus");
    assert_eq!(offset_of!(ProcessStatus, value), 4, "value");

    assert_eq!(
        size_of::<ApertureInfo>(),
        APERTURE_INFO_BYTES,
        "ApertureInfo"
    );
    assert_eq!(offset_of!(ApertureInfo, len), 8, "len");
    assert_eq!(offset_of!(ApertureInfo, bar), 16, "bar");
    assert_eq!(offset_of!(ApertureInfo, flags), 17, "flags");
    assert_eq!(offset_of!(ApertureInfo, offset), 24, "offset");
}

/// `DeviceInfo` keeps its 96 bytes, which drivers built before
/// `device_aperture` pass to `device_info`; the new call is beside it.
#[test]
fn device_info_keeps_its_size_and_apertures_have_a_call_of_their_own() {
    assert_eq!(size_of::<DeviceInfo>(), DEVICE_INFO_BYTES);
    assert_eq!(DEVICE_INFO_BYTES, 96);
    assert_eq!(nr::decode(0x1054), Some(NativeCall::DeviceAperture));
    assert_eq!(nr::decode(0x1055), Some(NativeCall::DeviceConfigRead));
    assert_eq!(nr::decode(0x1056), Some(NativeCall::DeviceConfigWrite));
}

#[test]
fn a_process_status_says_running_exited_or_killed_and_nothing_else() {
    assert_eq!(
        ProcessStatus::default().state,
        PROCESS_RUNNING,
        "a zeroed status reads as running"
    );
    let states = [PROCESS_RUNNING, PROCESS_EXITED, PROCESS_KILLED];
    for (i, a) in states.iter().enumerate() {
        for b in states.iter().skip(i + 1) {
            assert_ne!(a, b, "two states share {a}");
        }
    }
}

#[test]
fn quotas_follow_the_job_calls() {
    assert_eq!(nr::decode(0x102A), Some(NativeCall::JobForCgroup));
    assert_eq!(nr::decode(0x102B), Some(NativeCall::JobSetLimit));
    assert_eq!(nr::decode(0x102C), Some(NativeCall::JobGetQuota));
    for number in 0x102D..=0x102F {
        assert_eq!(nr::decode(number), None, "{number:#x} was assigned");
    }
}

#[test]
fn init_hello_is_eight_fixed_bytes() {
    assert_eq!(INIT_HELLO_BYTES, 8, "the header's length");
    assert_eq!(INIT_HELLO_HANDLES, 0, "version 1 carries no handle");
    assert_eq!(
        init_hello(),
        *b"FXIN\x01\x00\x00\x00",
        "magic, then 1 little-endian"
    );
    assert_eq!(init_hello_version(&init_hello()), Some(INIT_HELLO_VERSION));
}

#[test]
fn init_hello_is_recognised_and_nothing_else_is() {
    let mut later = init_hello().to_vec();
    later[4] = 2;
    later.extend_from_slice(b"what version 2 adds");
    assert_eq!(
        init_hello_version(&later),
        Some(2),
        "a later version, longer"
    );
    assert_eq!(init_hello_version(&init_hello()[..7]), None, "short");
    assert_eq!(init_hello_version(b""), None, "empty");
    assert_eq!(init_hello_version(b"FXIM\x01\x00\x00\x00"), None, "magic");
    assert_eq!(
        init_hello_version(b"FXIN\x00\x00\x00\x00"),
        None,
        "version zero"
    );
}

#[test]
fn a_port_descriptor_sits_in_the_port_block() {
    assert_eq!(nr::decode(0x1018), Some(NativeCall::PortCreate));
    assert_eq!(nr::decode(0x101A), Some(NativeCall::PortWait));
    assert_eq!(nr::decode(0x101B), Some(NativeCall::PortFd));
    for number in 0x101C..=0x101F {
        assert_eq!(nr::decode(number), None, "{number:#x} was assigned");
    }
}

#[test]
fn the_messages_after_the_hello_read_back() {
    use crate::bootstrap::{
        AUDIT_MAGIC, DEVMGR_STARTER_MAGIC, ROOT_MAGIC, ROOT_SWITCHED, after_hello, read_after_hello,
    };
    let audit = after_hello(AUDIT_MAGIC, 1);
    assert_eq!(&audit[..4], b"FXAU");
    assert_eq!(read_after_hello(&audit), Some((AUDIT_MAGIC, 1)));
    let starter = after_hello(DEVMGR_STARTER_MAGIC, 1);
    assert_eq!(&starter[..4], b"FXDS");
    assert_eq!(read_after_hello(&starter), Some((DEVMGR_STARTER_MAGIC, 1)));
    let root = after_hello(ROOT_MAGIC, ROOT_SWITCHED);
    assert_eq!(root[4..], 1_u32.to_le_bytes());
    assert_eq!(read_after_hello(&root), Some((ROOT_MAGIC, ROOT_SWITCHED)));
    assert_eq!(read_after_hello(&root[..7]), None, "short");
    assert_eq!(read_after_hello(&[0; 9]), None, "long");
}

/// The timer calls sit at the numbers allotted to them, a timer handle
/// carries only defined rights, and a `TimerSpec` carries both words whole,
/// past 2^32, in the 16 bytes every architecture reads through `timer_set`'s
/// pointer: ARMv7-A's 32-bit registers never carry them.
///
/// Verifies: L.object.214
#[test]
fn timers_have_their_numbers_rights_and_a_whole_spec() {
    assert_eq!(nr::decode(0x1071), Some(NativeCall::TimerCreate));
    assert_eq!(nr::decode(0x1072), Some(NativeCall::TimerSet));
    assert_eq!(nr::decode(0x1073), Some(NativeCall::TimerCancel));
    assert!(Rights::TIMER.is_known(), "a timer's rights are defined");
    assert!(Rights::TIMER.contains(Rights::WAIT | Rights::WRITE));
    assert!(!Rights::TIMER.contains(Rights::MANAGE));
    assert_eq!(size_of::<TimerSpec>(), TIMER_SPEC_BYTES, "TimerSpec");
    assert_eq!(offset_of!(TimerSpec, slack), 8, "slack");
    let spec = TimerSpec {
        deadline: (1 << 32) + 7,
        slack: (5 << 32) | 3,
    };
    assert_eq!(TimerSpec::from_bytes(&spec.to_bytes()), Some(spec));
    assert_eq!(TimerSpec::from_bytes(&spec.to_bytes()[..15]), None, "short");
    assert_ne!(TIMER_CLOCK_MONOTONIC, TIMER_CLOCK_BOOT);
}

/// K4's attach: `SUPERVISE` only where a creator made the process or job,
/// never in the rights the kernel hands out with authority of its own, and
/// an exception channel's read end never writes.
#[test]
fn supervise_is_only_a_creators_and_the_read_end_never_writes() {
    assert_eq!(Rights::SUPERVISE, Rights(1 << 11));
    assert!(Rights::ALL.contains(Rights::SUPERVISE));
    assert!(
        !Rights::PROCESS.contains(Rights::SUPERVISE),
        "devmgr_start's"
    );
    assert!(
        !Rights::JOB.contains(Rights::SUPERVISE),
        "job_for_cgroup's and the root's"
    );
    assert!(Rights::PROCESS_CREATED.contains(Rights::PROCESS | Rights::SUPERVISE));
    assert!(Rights::JOB_CREATED.contains(Rights::JOB | Rights::SUPERVISE));
    assert!(!Rights::EXCEPTION_CHANNEL.contains(Rights::WRITE));
    assert!(Rights::EXCEPTION_CHANNEL.contains(Rights::READ | Rights::WAIT));
    assert_eq!(nr::decode(0x1081), Some(NativeCall::ExceptionChannelCreate));
    assert_eq!(nr::number(NativeCall::ExceptionChannelCreate), 0x1081);
    assert_eq!(nr::decode(0x1082), Some(NativeCall::ExceptionState));
    assert_eq!(nr::decode(0x1083), Some(NativeCall::ExceptionResolve));
    assert!(
        !Rights::EXCEPTION.contains(Rights::DUPLICATE),
        "one holder decides"
    );
    assert!(Rights::EXCEPTION.contains(Rights::READ | Rights::WRITE | Rights::MANAGE));
    assert!(Rights::EXCEPTION.is_known());
}

/// K4's report and register layouts: fixed sizes, every field where the
/// documentation puts it, and a round trip through bytes.
#[test]
fn exception_layouts_are_fixed_and_round_trip() {
    use crate::exception::{
        AARCH64_REGISTERS_BYTES, ARMV7A_REGISTERS_BYTES, Aarch64Registers, Armv7aRegisters,
        REPORT_BYTES, Report, Words, X86_64_REGISTERS_BYTES, X86_64Registers,
    };
    assert_eq!(size_of::<Report>(), REPORT_BYTES);
    assert_eq!(offset_of!(Report, tid), 16);
    assert_eq!(offset_of!(Report, pc), 48);
    assert_eq!(offset_of!(Report, flags), 56);
    assert_eq!(size_of::<X86_64Registers>(), X86_64_REGISTERS_BYTES);
    assert_eq!(size_of::<Aarch64Registers>(), AARCH64_REGISTERS_BYTES);
    assert_eq!(size_of::<Armv7aRegisters>(), ARMV7A_REGISTERS_BYTES);
    let report = Report {
        kind: 1,
        level: 2,
        pid: 3,
        repeat: 4,
        tid: 5,
        job: 6,
        address: 7,
        code: 8,
        pc: 9,
        flags: 10,
        reserved: 0,
    };
    let bytes = report.to_bytes();
    assert_eq!(Report::from_bytes(&bytes), Some(report));
    assert_eq!(&bytes[48..56], &9_u64.to_ne_bytes());
    assert_eq!(Report::from_bytes(&bytes[..63]), None);
    let mut x86 = X86_64Registers::default();
    x86.general[7] = 0x7000;
    x86.rip = 0x1234;
    x86.cs = 0x33;
    let mut out = [0_u8; X86_64_REGISTERS_BYTES];
    x86.write(&mut out);
    assert_eq!(&out[16 * 8..17 * 8], &0x1234_u64.to_ne_bytes());
    assert_eq!(X86_64Registers::read(&out), Some(x86));
    let mut a64 = Aarch64Registers::default();
    a64.x[30] = 30;
    a64.pc = 0x4000;
    let mut out = [0_u8; AARCH64_REGISTERS_BYTES];
    a64.write(&mut out);
    assert_eq!(Aarch64Registers::read(&out), Some(a64));
    let mut a32 = Armv7aRegisters::default();
    a32.r[15] = 0x8000;
    a32.cpsr = 0x10;
    let mut out = [0_u8; ARMV7A_REGISTERS_BYTES];
    a32.write(&mut out);
    assert_eq!(&out[15 * 4..16 * 4], &0x8000_u32.to_ne_bytes());
    assert_eq!(Armv7aRegisters::read(&out), Some(a32));
    assert_eq!(Armv7aRegisters::read(&out[..4]), None);
}
/// K3's five calls sit at 0x1074-0x1078, in that order, and K7's and K10's
/// numbers before them are not K3's (`docs/microkernel/K3.md` §4).
#[test]
fn the_pager_calls_sit_where_they_were_allotted() {
    assert_eq!(nr::decode(0x1074), Some(NativeCall::PagerCreate));
    assert_eq!(nr::decode(0x1075), Some(NativeCall::PagerCreateVmo));
    assert_eq!(nr::decode(0x1076), Some(NativeCall::PagerSupply));
    assert_eq!(nr::decode(0x1077), Some(NativeCall::PagerOp));
    assert_eq!(nr::decode(0x1078), Some(NativeCall::PagerQueryDirty));
}

/// A pager handle can be moved and never duplicated, and its right is bit 9,
/// which `ALL` holds and a request may name.
#[test]
fn a_pager_has_one_handle_and_its_own_right() {
    assert_eq!(Rights::PAGER.0, 1 << 9);
    assert!(Rights::ALL.contains(Rights::PAGER));
    assert!(Rights::PAGER_OBJECT.is_known());
    assert!(
        !Rights::PAGER_OBJECT.contains(Rights::DUPLICATE),
        "one handle"
    );
    assert!(
        Rights::PAGER_OBJECT.contains(Rights::TRANSFER),
        "K13 moves it"
    );
    assert!(
        !Rights::VMO.contains(Rights::PAGER),
        "a VMO serves no pager"
    );
    assert_eq!(
        Requested::from_register(u64::from(Rights::PAGER.0)),
        Some(Requested::Exactly(Rights::PAGER))
    );
}

/// The page request's `signals` word and the specs' layouts, the same on
/// every target.
#[test]
fn page_requests_and_pager_specs_have_one_layout() {
    use crate::types::{
        DirtyRange, MAP_NO_PAGER, MAP_READ, MAP_WRITE, PACKET_INTERRUPT, PACKET_PAGE_REQUEST,
        PAGE_REQUEST_DIRTY, PAGE_REQUEST_READ, PagerOpSpec, PagerRange, PagerSupplySpec,
        PagerVmoSpec, page_request, page_request_parts,
    };
    assert_eq!(PACKET_PAGE_REQUEST, PACKET_INTERRUPT + 1);
    assert_eq!(page_request(PAGE_REQUEST_READ, 32), 0x2001);
    assert_eq!(
        page_request_parts(page_request(PAGE_REQUEST_DIRTY, 1)),
        (PAGE_REQUEST_DIRTY, 1)
    );
    assert_eq!(
        page_request_parts(page_request(PAGE_REQUEST_READ, 0x00FF_FFFF)).1,
        0x00FF_FFFF
    );
    assert_eq!(MAP_NO_PAGER, 1 << 3, "1 << 2 is K2's MAP_EXECUTE");
    assert_eq!(MAP_NO_PAGER & (MAP_READ | MAP_WRITE), 0);
    assert_eq!(size_of::<PagerVmoSpec>(), 24);
    assert_eq!(offset_of!(PagerVmoSpec, options), 16);
    assert_eq!(size_of::<PagerSupplySpec>(), 32);
    assert_eq!(offset_of!(PagerSupplySpec, aux_offset), 16);
    assert_eq!(size_of::<PagerOpSpec>(), 32);
    assert_eq!(offset_of!(PagerOpSpec, value), 16);
    assert_eq!(offset_of!(PagerOpSpec, request), 24);
    assert_eq!(size_of::<PagerRange>(), 16);
    assert_eq!(size_of::<DirtyRange>(), 24);
    assert_eq!(offset_of!(DirtyRange, state), 16);
}

#[test]
fn restricted_mode_and_shared_processes_have_their_block() {
    assert_eq!(nr::decode(0x1090), Some(NativeCall::RestrictedEnter));
    assert_eq!(nr::decode(0x1091), Some(NativeCall::RestrictedResume));
    assert_eq!(nr::decode(0x1092), Some(NativeCall::RestrictedKick));
    assert_eq!(nr::decode(0x1097), Some(NativeCall::RegionCreate));
    assert_eq!(nr::decode(0x1098), Some(NativeCall::ProcessCreateShared));
    assert_eq!(nr::decode(0x109D), Some(NativeCall::RestrictedContinue));
    assert_eq!(nr::decode(0x109E), Some(NativeCall::ProcessStartShared));
    assert_eq!(nr::decode(0x109F), Some(NativeCall::ThreadSelf));
}

/// Every native call has a row, by the match being exhaustive, and the rows that may run
/// again are counted, so that a row moved out of `AnswersFault` is seen here (ledger 6326
/// P2).
#[test]
fn copy_miss_rows_are_counted() {
    use nr::CopyMiss;
    let count = |row| {
        ALL.iter()
            .filter(|call| nr::copy_miss(**call) == row)
            .count()
    };
    assert_eq!(count(CopyMiss::Rerun), 20);
    assert_eq!(count(CopyMiss::Restores), 3);
    // It sends first and does not unsend: a copy added to it must not re-send (6667).
    assert_eq!(
        nr::copy_miss(NativeCall::ChannelWriteRead),
        CopyMiss::AnswersFault
    );
    assert_eq!(nr::copy_miss(NativeCall::ChannelRead), CopyMiss::Restores);
    assert_eq!(nr::copy_miss(NativeCall::PortWait), CopyMiss::Restores);
    assert_eq!(nr::copy_miss(NativeCall::VmoWrite), CopyMiss::Rerun);
    assert_eq!(
        nr::copy_miss(NativeCall::SpaceWrite),
        CopyMiss::AnswersFault
    );
}

/// Verifies: L.trap.29
#[test]
fn every_native_call_has_a_row_from_restricted_mode() {
    use nr::FromRestricted;
    for call in ALL {
        let _ = nr::from_restricted(call);
    }
    assert_eq!(
        nr::from_restricted(NativeCall::PortFd),
        FromRestricted::Exits
    );
    assert_eq!(
        nr::from_restricted(NativeCall::RestrictedEnter),
        FromRestricted::NormalOnly
    );
    assert_eq!(
        nr::from_restricted(NativeCall::HandleClose),
        FromRestricted::Answered
    );
}

#[test]
fn continue_goes_back_in_after_a_kick_or_a_fault_at_a_user_address() {
    use crate::restricted::{Reason, may_continue};
    const END: u64 = 0x8000_0000_0000;
    let (kick, fault, call) = (
        Reason::Kick as u64,
        Reason::Fault as u64,
        Reason::Syscall as u64,
    );
    assert!(may_continue(true, kick, 0x1000, END));
    assert!(may_continue(true, fault, END - 1, END));
    assert!(!may_continue(false, fault, 0x1000, END));
    assert!(!may_continue(true, call, 0x1000, END));
    assert!(!may_continue(true, fault, END, END));
    assert!(!may_continue(true, fault, 0xFFFF_8000_0000_0000, END));
}

#[test]
fn the_reserved_table_reads_back_and_refuses_past_its_room() {
    use crate::lift::{RESERVED_MOST, reserved_spans, reserved_table};
    let spans = [(6_u8, 7_u16, 7_u16), (17, 443, 443), (6, 61_000, 61_099)];
    let table = reserved_table(spans.iter().copied()).expect("it fits");
    assert!(reserved_spans(&table).eq(spans.iter().copied()));
    assert_eq!(reserved_spans(&[0; 4]).count(), 0, "an empty table");
    let many = (0..=RESERVED_MOST).map(|port| (6_u8, port as u16 + 1, port as u16 + 1));
    assert!(reserved_table(many).is_none(), "one span past the room");
    let full = (0..RESERVED_MOST).map(|port| (6_u8, port as u16 + 1, port as u16 + 1));
    assert_eq!(
        reserved_spans(&reserved_table(full).expect("fits")).count(),
        RESERVED_MOST
    );
}

/// Verifies: L.object.413
#[test]
fn the_kernels_word_on_further_ends_reads_back_and_refuses_the_rest() {
    use crate::declared::{NETD_FURTHER_ENDS, further_ends, partitions_of};
    for partitions in 0..=NETD_FURTHER_ENDS {
        let said = further_ends(partitions).expect("within the most");
        assert_eq!(partitions_of(&said), Some(partitions));
    }
    assert_eq!(further_ends(NETD_FURTHER_ENDS + 1), None);
    let mut said = further_ends(1).expect("one");
    said[7] = 1;
    assert_eq!(partitions_of(&said), None, "a byte past the count");
    assert_eq!(
        partitions_of(b"PARTS"),
        None,
        "the old word, without a count"
    );
    let mut past = further_ends(0).expect("none");
    past[5] = 8;
    assert_eq!(partitions_of(&past), None, "a count past the most");
    assert_eq!(partitions_of(b"PARTZ\x01\0\0"), None, "another magic");
}

/// R2's pass-through control (ledger 12057 C3): with `R2_PASSTHROUGH` false, as every landed
/// tree has it, `/dev/tpm-test` is not published even when the boot page's field names a
/// handle; with it true, only a handle publishes it. And the field is written where the
/// struct holds it, so a kernel's 0 is what `linuxd` reads.
#[test]
fn tpm_test_is_never_published_while_the_constant_is_false() {
    use crate::lift::{BootPage, tpm_test_published};
    for handle in [0_u32, 1, 7, u32::MAX] {
        assert!(!tpm_test_published(false, handle), "handle {handle}");
    }
    assert!(!tpm_test_published(true, 0));
    assert!(tpm_test_published(true, 7));
    let page = BootPage {
        tpm_test: 0x1234_5678,
        ..BootPage::EMPTY
    };
    let at = core::mem::offset_of!(BootPage, tpm_test);
    assert_eq!(
        page.to_bytes().get(at..at + 4),
        Some(&0x1234_5678_u32.to_le_bytes()[..])
    );
    assert_eq!(BootPage::EMPTY.tpm_test, 0, "the landed kernel's value");
}
