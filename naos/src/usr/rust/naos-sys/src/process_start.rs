//! Rust view of the kernel's ProcessStart v1 snapshot in `naos/abi.h`.

use core::ffi::CStr;
use core::iter::FusedIterator;
use core::mem::size_of;
use core::ops::Range;

use crate::Handle;

pub const PROCESS_START_V1_VERSION: u32 = 1;
pub const PROCESS_START_MAX_ARGC: u64 = 256;
pub const PROCESS_START_MAX_ENVC: u64 = 256;
pub const PROCESS_START_MAX_PAYLOAD_BYTES: u64 = 1 << 20;
pub const PROCESS_START_FLAG_EXEC: u32 = 1 << 0;
pub const PROCESS_START_FLAG_EARLY_SERVICE: u32 = 1 << 1;
const PROCESS_START_KNOWN_FLAGS: u32 = PROCESS_START_FLAG_EXEC | PROCESS_START_FLAG_EARLY_SERVICE;

/// Fixed prefix of the immutable startup allocation.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessStartV1 {
    pub struct_size: u32,
    pub version: u32,
    pub flags: u32,
    pub reserved0: u32,
    pub total_size: u64,
    pub loader_generation: u64,
    pub target_image: Handle,
    pub argv_offset: u64,
    pub argv_bytes: u64,
    pub argc: u64,
    pub env_offset: u64,
    pub env_bytes: u64,
    pub envc: u64,
    pub root_directory: Handle,
    pub current_directory: Handle,
    pub service_directory: Handle,
    pub stdin_stream: Handle,
    pub stdout_stream: Handle,
    pub stderr_stream: Handle,
}

const HEADER_BYTES: usize = size_of::<ProcessStartV1>();
const _: () = assert!(HEADER_BYTES == 136);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessStartError {
    Truncated,
    UnsupportedVersion,
    InvalidHeaderSize,
    InvalidTotalSize,
    InvalidStringCount,
    InvalidPayloadRange,
    OverlappingPayloads,
    InvalidStringList,
}

/// Validated layout and borrowed strings from a ProcessStart v1 record.
///
/// Parsing checks the byte layout. The kernel supplies the immutable mapping
/// and installs the handles. Reading a record does not transfer their ownership
/// or extend their lifetime after startup.
#[derive(Clone, Debug)]
pub struct ProcessStart<'a> {
    header: ProcessStartV1,
    argv: &'a [u8],
    env: &'a [u8],
}

impl<'a> ProcessStart<'a> {
    /// Parse a v1 record inside a readable byte slice. The slice may include
    /// page padding after the record's declared end.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, ProcessStartError> {
        if bytes.len() < HEADER_BYTES {
            return Err(ProcessStartError::Truncated);
        }
        // The C header consists entirely of integers, and this slice contains
        // the full prefix. No alignment requirement is imposed on the slice.
        let header = unsafe { bytes.as_ptr().cast::<ProcessStartV1>().read_unaligned() };
        let total = validated_total_size(&header)?;
        let record = bytes.get(..total).ok_or(ProcessStartError::Truncated)?;
        Self::parse_payload(header, record)
    }

    /// Parse the snapshot pointer passed by the kernel in RDI at loader entry.
    ///
    /// # Safety
    ///
    /// If non-null, `record` must point to a readable, initialized header. If
    /// that header has a supported version and valid sizes, the entire declared
    /// record must belong to the same contiguous readable allocation. Those
    /// bytes must remain immutable and mapped for the returned view's lifetime.
    /// Use `parse` instead when a separately bounded slice is available.
    pub unsafe fn from_ptr(record: *const ProcessStartV1) -> Result<Self, ProcessStartError> {
        if record.is_null() {
            return Err(ProcessStartError::Truncated);
        }
        let header = unsafe { record.read_unaligned() };
        let total = validated_total_size(&header)?;
        let bytes = unsafe { core::slice::from_raw_parts(record.cast::<u8>(), total) };
        Self::parse_payload(header, bytes)
    }

    /// Original handle values and metadata. Stdio may contain aliases.
    pub fn header(&self) -> &ProcessStartV1 {
        &self.header
    }

    pub fn argv(&self) -> ProcessStartStrings<'a> {
        ProcessStartStrings {
            bytes: self.argv,
            remaining: self.header.argc as usize,
        }
    }

    pub fn env(&self) -> ProcessStartStrings<'a> {
        ProcessStartStrings {
            bytes: self.env,
            remaining: self.header.envc as usize,
        }
    }

    fn parse_payload(header: ProcessStartV1, record: &'a [u8]) -> Result<Self, ProcessStartError> {
        let argv = payload_range(
            header.argv_offset,
            header.argv_bytes,
            header.argc,
            PROCESS_START_MAX_ARGC,
            header.total_size,
        )?;
        let env = payload_range(
            header.env_offset,
            header.env_bytes,
            header.envc,
            PROCESS_START_MAX_ENVC,
            header.total_size,
        )?;
        if argv.start < env.end && env.start < argv.end {
            return Err(ProcessStartError::OverlappingPayloads);
        }
        // Both payloads lie in the bounded part of the record after the header.
        // Their nonoverlap also bounds their combined size.
        let argv = &record[argv];
        let env = &record[env];
        validate_strings(argv, header.argc as usize)?;
        validate_strings(env, header.envc as usize)?;
        Ok(Self { header, argv, env })
    }
}

fn validated_total_size(header: &ProcessStartV1) -> Result<usize, ProcessStartError> {
    if header.version != PROCESS_START_V1_VERSION {
        return Err(ProcessStartError::UnsupportedVersion);
    }
    if header.struct_size != HEADER_BYTES as u32
        || header.reserved0 != 0
        || header.flags & !PROCESS_START_KNOWN_FLAGS != 0
        || header.flags & PROCESS_START_FLAG_EARLY_SERVICE != 0
            && header.flags & PROCESS_START_FLAG_EXEC != 0
    {
        return Err(ProcessStartError::InvalidHeaderSize);
    }
    if !(HEADER_BYTES as u64..=HEADER_BYTES as u64 + PROCESS_START_MAX_PAYLOAD_BYTES)
        .contains(&header.total_size)
    {
        return Err(ProcessStartError::InvalidTotalSize);
    }
    Ok(header.total_size as usize)
}

fn payload_range(
    offset: u64,
    bytes: u64,
    count: u64,
    max_count: u64,
    total_size: u64,
) -> Result<Range<usize>, ProcessStartError> {
    if count > max_count {
        return Err(ProcessStartError::InvalidStringCount);
    }
    if count == 0 {
        return if offset == 0 && bytes == 0 {
            Ok(0..0)
        } else {
            Err(ProcessStartError::InvalidPayloadRange)
        };
    }
    let end = offset
        .checked_add(bytes)
        .ok_or(ProcessStartError::InvalidPayloadRange)?;
    if offset < HEADER_BYTES as u64 || bytes < count || end > total_size {
        return Err(ProcessStartError::InvalidPayloadRange);
    }
    Ok(offset as usize..end as usize)
}

fn validate_strings(bytes: &[u8], count: usize) -> Result<(), ProcessStartError> {
    if count == 0
        || (bytes.ends_with(&[0]) && bytes.split_inclusive(|&byte| byte == 0).count() == count)
    {
        Ok(())
    } else {
        Err(ProcessStartError::InvalidStringList)
    }
}

/// Counted startup strings, including empty and non-UTF-8 values.
#[derive(Clone, Debug)]
pub struct ProcessStartStrings<'a> {
    bytes: &'a [u8],
    remaining: usize,
}

impl<'a> Iterator for ProcessStartStrings<'a> {
    type Item = &'a CStr;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        // The full string list was validated when constructing the snapshot.
        let value = CStr::from_bytes_until_nul(self.bytes).ok()?;
        self.bytes = &self.bytes[value.to_bytes_with_nul().len()..];
        self.remaining -= 1;
        Some(value)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for ProcessStartStrings<'_> {}
impl FusedIterator for ProcessStartStrings<'_> {}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::offset_of;

    const ARGV: &[u8] = b"app\0\0\xff\0";
    const ENV: &[u8] = b"KEY=value\0";
    const ENV_OFFSET: usize = HEADER_BYTES + ARGV.len();
    const RECORD_BYTES: usize = ENV_OFFSET + ENV.len();
    const SLICE_BYTES: usize = RECORD_BYTES + 8;

    fn write_u32(record: &mut [u8], offset: usize, value: u32) {
        record[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
    }

    fn write_u64(record: &mut [u8], offset: usize, value: u64) {
        record[offset..offset + 8].copy_from_slice(&value.to_ne_bytes());
    }

    fn fixture() -> [u8; SLICE_BYTES] {
        let mut record = [0; SLICE_BYTES];
        write_u32(&mut record, 0, HEADER_BYTES as u32);
        write_u32(&mut record, 4, PROCESS_START_V1_VERSION);
        for (offset, value) in [
            (16, RECORD_BYTES as u64),
            (24, 12),
            (32, 42),
            (40, HEADER_BYTES as u64),
            (48, ARGV.len() as u64),
            (56, 3),
            (64, ENV_OFFSET as u64),
            (72, ENV.len() as u64),
            (80, 1),
            (120, 5),
            (128, 5),
        ] {
            write_u64(&mut record, offset, value);
        }
        record[HEADER_BYTES..ENV_OFFSET].copy_from_slice(ARGV);
        record[ENV_OFFSET..RECORD_BYTES].copy_from_slice(ENV);
        record
    }

    #[test]
    fn borrows_counted_bytes_and_preserves_handle_aliases() {
        let record = fixture();
        let start = ProcessStart::parse(&record).unwrap();
        assert_eq!(start.header().loader_generation, 12);
        assert_eq!(start.header().target_image, 42);
        assert_eq!(start.header().stdout_stream, 5);
        assert_eq!(start.header().stderr_stream, 5);

        let mut args = start.argv();
        assert_eq!(args.len(), 3);
        let first = args.next().unwrap();
        assert_eq!(first.to_bytes(), b"app");
        assert_eq!(first.to_bytes().as_ptr(), record[HEADER_BYTES..].as_ptr());
        assert_eq!(args.next().unwrap().to_bytes(), b"");
        assert_eq!(args.next().unwrap().to_bytes(), b"\xff");
        assert_eq!(args.next(), None);
        assert_eq!(start.env().next().unwrap().to_bytes(), b"KEY=value");

        let via_entry = unsafe { ProcessStart::from_ptr(record.as_ptr().cast()) }.unwrap();
        assert_eq!(via_entry.argv().count(), 3);
    }

    #[test]
    fn validates_header_and_declared_allocation_extent() {
        let mut record = fixture();
        assert_eq!(
            ProcessStart::parse(&record[..HEADER_BYTES - 1]).unwrap_err(),
            ProcessStartError::Truncated
        );
        assert_eq!(
            ProcessStart::parse(&record[..RECORD_BYTES - 1]).unwrap_err(),
            ProcessStartError::Truncated
        );
        write_u32(&mut record, 4, PROCESS_START_V1_VERSION + 1);
        assert_eq!(
            ProcessStart::parse(&record).unwrap_err(),
            ProcessStartError::UnsupportedVersion
        );
        write_u32(&mut record, 4, PROCESS_START_V1_VERSION);
        write_u32(&mut record, 0, HEADER_BYTES as u32 - 1);
        assert_eq!(
            ProcessStart::parse(&record).unwrap_err(),
            ProcessStartError::InvalidHeaderSize
        );
        write_u32(&mut record, 0, HEADER_BYTES as u32);
        for size in [
            HEADER_BYTES as u64 - 1,
            HEADER_BYTES as u64 + PROCESS_START_MAX_PAYLOAD_BYTES + 1,
            u64::MAX,
        ] {
            write_u64(&mut record, offset_of!(ProcessStartV1, total_size), size);
            assert_eq!(
                ProcessStart::parse(&record).unwrap_err(),
                ProcessStartError::InvalidTotalSize
            );
        }
    }

    #[test]
    fn rejects_counts_offsets_and_lengths_outside_the_contract() {
        for (offset, value, error) in [
            (
                offset_of!(ProcessStartV1, argc),
                PROCESS_START_MAX_ARGC + 1,
                ProcessStartError::InvalidStringCount,
            ),
            (
                offset_of!(ProcessStartV1, envc),
                PROCESS_START_MAX_ENVC + 1,
                ProcessStartError::InvalidStringCount,
            ),
            (
                offset_of!(ProcessStartV1, argv_offset),
                HEADER_BYTES as u64 - 1,
                ProcessStartError::InvalidPayloadRange,
            ),
            (
                offset_of!(ProcessStartV1, argv_offset),
                u64::MAX,
                ProcessStartError::InvalidPayloadRange,
            ),
            (
                offset_of!(ProcessStartV1, env_bytes),
                ENV.len() as u64 + 1,
                ProcessStartError::InvalidPayloadRange,
            ),
            (
                offset_of!(ProcessStartV1, argv_bytes),
                2,
                ProcessStartError::InvalidPayloadRange,
            ),
            (
                offset_of!(ProcessStartV1, env_offset),
                HEADER_BYTES as u64,
                ProcessStartError::OverlappingPayloads,
            ),
            (
                offset_of!(ProcessStartV1, envc),
                0,
                ProcessStartError::InvalidPayloadRange,
            ),
        ] {
            let mut record = fixture();
            write_u64(&mut record, offset, value);
            assert_eq!(ProcessStart::parse(&record).unwrap_err(), error);
        }
    }

    #[test]
    fn rejects_unterminated_lists_and_extra_strings() {
        let mut record = fixture();
        record[ENV_OFFSET - 1] = b'z';
        assert_eq!(
            ProcessStart::parse(&record).unwrap_err(),
            ProcessStartError::InvalidStringList
        );
        let mut record = fixture();
        write_u64(&mut record, offset_of!(ProcessStartV1, argc), 2);
        assert_eq!(
            ProcessStart::parse(&record).unwrap_err(),
            ProcessStartError::InvalidStringList
        );
    }

    #[test]
    fn accepts_empty_lists_with_zero_offsets_and_lengths() {
        let mut record = fixture();
        record[offset_of!(ProcessStartV1, argv_offset)..offset_of!(ProcessStartV1, envc) + 8].fill(0);
        write_u64(&mut record, offset_of!(ProcessStartV1, total_size), HEADER_BYTES as u64);
        let start = ProcessStart::parse(&record).unwrap();
        assert_eq!(start.argv().len(), 0);
        assert_eq!(start.env().len(), 0);
    }
}
