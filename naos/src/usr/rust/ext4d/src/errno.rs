//! POSIX errno values and deterministic `fs_ext4::Error` mapping.

/// POSIX error numbers (Linux/x86-64 ABI values).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
pub enum Errno {
    EPerm = 1,
    ENoent = 2,
    EIo = 5,
    EBadf = 9,
    EWouldBlock = 11,
    EAccess = 13,
    EBusy = 16,
    EExist = 17,
    EXdev = 18,
    ENodev = 19,
    ENotDir = 20,
    EIsDir = 21,
    EInval = 22,
    EFbig = 27,
    ENospc = 28,
    ERofs = 30,
    EMlink = 31,
    ENameTooLong = 36,
    ENotEmpty = 39,
    ELoop = 40,
    EOpNotSupp = 95,
    EStale = 116,
}

impl Errno {
    pub fn to_i32(self) -> i32 {
        self as i32
    }
}

/// A filesystem operation failure carrying the POSIX errno the protocol
/// layer must report.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FsError {
    pub errno: Errno,
}

impl FsError {
    pub fn new(errno: Errno) -> Self {
        Self { errno }
    }
}

impl core::fmt::Display for FsError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "FsError({:?})", self.errno)
    }
}

impl core::error::Error for FsError {}

/// Map an upstream `fs_ext4::Error` deterministically to a POSIX `FsError`.
pub fn map_ext4_error(err: fs_ext4::Error) -> FsError {
    use fs_ext4::Error;
    let errno = match err {
        Error::NotFound => Errno::ENoent,
        Error::AlreadyExists => Errno::EExist,
        Error::NotADirectory => Errno::ENotDir,
        Error::IsADirectory => Errno::EIsDir,
        Error::DirectoryNotEmpty => Errno::ENotEmpty,
        Error::NoSpaceLeftOnDevice => Errno::ENospc,
        Error::ReadOnly | Error::JournalNotReplayed => Errno::ERofs,
        Error::TooManyLinks => Errno::EMlink,
        Error::FileTooLarge => Errno::EFbig,
        Error::NameTooLong => Errno::ENameTooLong,
        Error::SymlinkLoop => Errno::ELoop,
        Error::Stale => Errno::EStale,
        Error::InvalidArgument(_) | Error::InvalidInode(_) | Error::InvalidBlock(_) | Error::OutOfBounds => {
            Errno::EInval
        }
        Error::Unsupported(_) | Error::UnsupportedIncompat(_) | Error::UnsupportedRoCompat(_) => {
            Errno::EOpNotSupp
        }
        Error::Io(_)
        | Error::BadMagic { .. }
        | Error::BadChecksum { .. }
        | Error::CorruptExtentTree(_)
        | Error::CorruptDirEntry(_)
        | Error::NeedsCheck(_)
        | Error::Corrupt(_)
        | _ => Errno::EIo,
    };
    FsError::new(errno)
}
