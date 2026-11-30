//! MBR primary-partition selection for FAT32 system volumes.
//!
//! This module is deliberately standalone: callers pass one complete MBR
//! sector and the device's sector count, and receive the unique supported
//! FAT32 primary partition. No partition type is treated as a fallback root.

use core::fmt;

/// The selected partition's half-open sector range `[start_lba, start_lba + sector_count)`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Partition {
    pub start_lba: u64,
    pub sector_count: u64,
}

/// Reasons an MBR cannot identify exactly one safe FAT32 partition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PartitionError {
    SectorTooSmall,
    InvalidSignature,
    InvalidEntry,
    EmptyCandidate,
    ExtendedPartition,
    OutOfBounds,
    OverlappingPartitions,
    NoSupportedPartition,
    MultipleSupportedPartitions,
}

impl fmt::Display for PartitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::SectorTooSmall => "MBR sector is shorter than 512 bytes",
            Self::InvalidSignature => "invalid MBR signature",
            Self::InvalidEntry => "invalid primary partition entry",
            Self::EmptyCandidate => "empty primary partition entry",
            Self::ExtendedPartition => "extended partitions are not supported",
            Self::OutOfBounds => "primary partition lies outside the device",
            Self::OverlappingPartitions => "primary partitions overlap",
            Self::NoSupportedPartition => "no supported FAT32 primary partition",
            Self::MultipleSupportedPartitions => "multiple supported FAT32 primary partitions",
        };
        f.write_str(message)
    }
}

impl core::error::Error for PartitionError {}

const MBR_SIZE: usize = 512;
const PARTITION_TABLE_OFFSET: usize = 446;
const PARTITION_ENTRY_SIZE: usize = 16;
const PARTITION_COUNT: usize = 4;
const EXTENDED_TYPES: [u8; 3] = [0x05, 0x0f, 0x85];
const FAT32_TYPES: [u8; 2] = [0x0b, 0x0c];

/// Parse an MBR and return its unique supported FAT32 primary partition.
///
/// All nonempty entries are validated and checked for overlap, including
/// entries with partition types not supported as a filesystem root.
pub fn parse_mbr_partition(sector: &[u8], total_sectors: u64) -> Result<Partition, PartitionError> {
    if sector.len() < MBR_SIZE {
        return Err(PartitionError::SectorTooSmall);
    }
    if sector[510] != 0x55 || sector[511] != 0xaa {
        return Err(PartitionError::InvalidSignature);
    }

    let mut ranges = [(0u64, 0u64); PARTITION_COUNT];
    let mut range_count = 0usize;
    let mut candidate = None;

    for index in 0..PARTITION_COUNT {
        let offset = PARTITION_TABLE_OFFSET + index * PARTITION_ENTRY_SIZE;
        let entry = &sector[offset..offset + PARTITION_ENTRY_SIZE];
        let status = entry[0];
        let partition_type = entry[4];
        let start_lba = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as u64;
        let sector_count = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as u64;

        // A truly unused MBR slot has no type or range. Status/CHS bytes are
        // ignored for these slots, as they are not consistently initialized.
        if partition_type == 0 && start_lba == 0 && sector_count == 0 {
            continue;
        }
        if status != 0 && status != 0x80 {
            return Err(PartitionError::InvalidEntry);
        }
        if partition_type == 0 {
            return Err(PartitionError::InvalidEntry);
        }
        if EXTENDED_TYPES.contains(&partition_type) {
            return Err(PartitionError::ExtendedPartition);
        }
        if start_lba == 0 || sector_count == 0 {
            return Err(PartitionError::EmptyCandidate);
        }
        let end_lba = start_lba
            .checked_add(sector_count)
            .ok_or(PartitionError::OutOfBounds)?;
        if end_lba > total_sectors {
            return Err(PartitionError::OutOfBounds);
        }

        for &(other_start, other_end) in &ranges[..range_count] {
            if start_lba < other_end && other_start < end_lba {
                return Err(PartitionError::OverlappingPartitions);
            }
        }
        ranges[range_count] = (start_lba, end_lba);
        range_count += 1;

        if FAT32_TYPES.contains(&partition_type) {
            if candidate.is_some() {
                return Err(PartitionError::MultipleSupportedPartitions);
            }
            candidate = Some(Partition {
                start_lba,
                sector_count,
            });
        }
    }

    candidate.ok_or(PartitionError::NoSupportedPartition)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    fn blank_mbr() -> Vec<u8> {
        let mut sector = vec![0; MBR_SIZE];
        sector[510] = 0x55;
        sector[511] = 0xaa;
        sector
    }

    fn set_entry(sector: &mut [u8], index: usize, status: u8, kind: u8, start: u32, count: u32) {
        let offset = PARTITION_TABLE_OFFSET + index * PARTITION_ENTRY_SIZE;
        sector[offset] = status;
        sector[offset + 4] = kind;
        sector[offset + 8..offset + 12].copy_from_slice(&start.to_le_bytes());
        sector[offset + 12..offset + 16].copy_from_slice(&count.to_le_bytes());
    }

    #[test]
    fn selects_each_supported_fat32_type() {
        for kind in FAT32_TYPES {
            let mut sector = blank_mbr();
            set_entry(&mut sector, 0, 0x80, kind, 2048, 4096);
            assert_eq!(
                parse_mbr_partition(&sector, 8192),
                Ok(Partition {
                    start_lba: 2048,
                    sector_count: 4096,
                })
            );
        }
    }

    #[test]
    fn accepts_valid_empty_slots_and_longer_sector_buffer() {
        let mut sector = blank_mbr();
        set_entry(&mut sector, 2, 0, 0x0c, 63, 100);
        sector.extend_from_slice(&[0; 16]);
        assert_eq!(parse_mbr_partition(&sector, 1024).unwrap().start_lba, 63);
    }

    #[test]
    fn rejects_short_sector_or_bad_signature() {
        assert_eq!(
            parse_mbr_partition(&[0; 511], 10),
            Err(PartitionError::SectorTooSmall)
        );
        let mut sector = blank_mbr();
        sector[511] = 0;
        assert_eq!(
            parse_mbr_partition(&sector, 10),
            Err(PartitionError::InvalidSignature)
        );
    }

    #[test]
    fn rejects_missing_or_multiple_supported_candidates() {
        let sector = blank_mbr();
        assert_eq!(
            parse_mbr_partition(&sector, 10),
            Err(PartitionError::NoSupportedPartition)
        );

        let mut sector = blank_mbr();
        set_entry(&mut sector, 0, 0, 0x0b, 1, 2);
        set_entry(&mut sector, 1, 0, 0x0c, 4, 2);
        assert_eq!(
            parse_mbr_partition(&sector, 10),
            Err(PartitionError::MultipleSupportedPartitions)
        );
    }

    #[test]
    fn rejects_empty_or_malformed_entries() {
        let mut sector = blank_mbr();
        set_entry(&mut sector, 0, 0, 0x0c, 1, 0);
        assert_eq!(
            parse_mbr_partition(&sector, 10),
            Err(PartitionError::EmptyCandidate)
        );

        set_entry(&mut sector, 0, 0, 0, 1, 2);
        assert_eq!(
            parse_mbr_partition(&sector, 10),
            Err(PartitionError::InvalidEntry)
        );

        set_entry(&mut sector, 0, 0x7f, 0x0c, 1, 2);
        assert_eq!(
            parse_mbr_partition(&sector, 10),
            Err(PartitionError::InvalidEntry)
        );
    }

    #[test]
    fn rejects_extended_partitions_and_unsupported_only() {
        for kind in EXTENDED_TYPES {
            let mut sector = blank_mbr();
            set_entry(&mut sector, 0, 0, kind, 1, 5);
            assert_eq!(
                parse_mbr_partition(&sector, 10),
                Err(PartitionError::ExtendedPartition)
            );
        }

        let mut sector = blank_mbr();
        set_entry(&mut sector, 0, 0, 0x83, 1, 5);
        assert_eq!(
            parse_mbr_partition(&sector, 10),
            Err(PartitionError::NoSupportedPartition)
        );
    }

    #[test]
    fn rejects_out_of_bounds_and_overlapping_entries() {
        let mut sector = blank_mbr();
        set_entry(&mut sector, 0, 0, 0x0c, 8, 3);
        assert_eq!(
            parse_mbr_partition(&sector, 10),
            Err(PartitionError::OutOfBounds)
        );

        set_entry(&mut sector, 0, 0, 0x0c, 1, 5);
        set_entry(&mut sector, 1, 0, 0x83, 5, 2);
        assert_eq!(
            parse_mbr_partition(&sector, 10),
            Err(PartitionError::OverlappingPartitions)
        );
    }

    #[test]
    fn fat16_partition_does_not_become_root() {
        for kind in [0x06, 0x0e] {
            let mut sector = blank_mbr();
            set_entry(&mut sector, 0, 0, kind, 1, 5);
            assert_eq!(
                parse_mbr_partition(&sector, 10),
                Err(PartitionError::NoSupportedPartition)
            );
        }
    }

    #[test]
    fn adjacent_non_fat_partition_does_not_become_root() {
        let mut sector = blank_mbr();
        set_entry(&mut sector, 0, 0, 0x83, 1, 5);
        set_entry(&mut sector, 1, 0, 0x0c, 6, 2);
        assert_eq!(
            parse_mbr_partition(&sector, 10),
            Ok(Partition {
                start_lba: 6,
                sector_count: 2,
            })
        );
    }
}
