//! The kernel: objects behind handles, the dispatcher that waits on them,
//! guest threads, and the xboxkrnl imports.

pub mod dispatch;
pub mod file;
pub mod memory;
pub mod misc;
pub mod objects;
pub mod rtl;
pub mod sync;
pub mod thread;
pub mod timer;

pub mod status {
    pub const SUCCESS: u32 = 0;
    pub const ABANDONED_WAIT_0: u32 = 0x80;
    pub const USER_APC: u32 = 0xC0;
    pub const ALERTED: u32 = 0x101;
    pub const TIMEOUT: u32 = 0x102;
    pub const PENDING: u32 = 0x103;
    pub const OBJECT_NAME_EXISTS: u32 = 0x4000_0000;
    pub const BUFFER_OVERFLOW: u32 = 0x8000_0005;
    pub const NO_MORE_FILES: u32 = 0x8000_0006;
    pub const UNSUCCESSFUL: u32 = 0xC000_0001;
    pub const NOT_IMPLEMENTED: u32 = 0xC000_0002;
    pub const INVALID_INFO_CLASS: u32 = 0xC000_0003;
    pub const INFO_LENGTH_MISMATCH: u32 = 0xC000_0004;
    pub const INVALID_HANDLE: u32 = 0xC000_0008;
    pub const INVALID_PARAMETER: u32 = 0xC000_000D;
    pub const NO_SUCH_FILE: u32 = 0xC000_000F;
    pub const END_OF_FILE: u32 = 0xC000_0011;
    pub const NO_MEMORY: u32 = 0xC000_0017;
    pub const CONFLICTING_ADDRESSES: u32 = 0xC000_0018;
    pub const ALREADY_COMMITTED: u32 = 0xC000_0021;
    pub const ACCESS_DENIED: u32 = 0xC000_0022;
    pub const BUFFER_TOO_SMALL: u32 = 0xC000_0023;
    pub const OBJECT_TYPE_MISMATCH: u32 = 0xC000_0024;
    pub const OBJECT_NAME_INVALID: u32 = 0xC000_0033;
    pub const OBJECT_NAME_NOT_FOUND: u32 = 0xC000_0034;
    pub const OBJECT_NAME_COLLISION: u32 = 0xC000_0035;
    pub const OBJECT_PATH_NOT_FOUND: u32 = 0xC000_003A;
    pub const SEMAPHORE_LIMIT_EXCEEDED: u32 = 0xC000_0047;
    pub const MUTANT_NOT_OWNED: u32 = 0xC000_0046;
    pub const FREE_VM_NOT_AT_BASE: u32 = 0xC000_009F;
    pub const MEMORY_NOT_ALLOCATED: u32 = 0xC000_00A0;
    pub const FILE_IS_A_DIRECTORY: u32 = 0xC000_00BA;
    pub const NOT_A_DIRECTORY: u32 = 0xC000_0103;
    pub const CANCELLED: u32 = 0xC000_0120;
}

/// `CURRENT_THREAD` pseudo-handle (NtCurrentThread()).
pub const CURRENT_THREAD_HANDLE: u32 = 0xFFFF_FFFE;

#[cfg(test)]
mod sync_tests;
