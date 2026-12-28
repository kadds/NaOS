//! Partition table parsing (MBR `0x83`, GPT Linux Filesystem Data) and
//! read-only ext4 superblock probing (magic, UUID, volume label).

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

/// A candidate partition window in logical 512-byte sectors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Partition {
    /// 1-based partition number (0 for raw whole-disk volume).
    pub index: u32,
    pub start_lba: u64,
    pub sector_count: u64,
}

/// Summary extracted from an ext4 superblock at partition offset 1024.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ext4SuperblockProbe {
    pub uuid: [u8; 16],
    pub uuid_string: String,
    pub label: String,
    pub block_size: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PartitionError {
    SectorTooSmall,
    InvalidSignature,
    InvalidEntry,
    OutOfBounds,
    OverlappingPartitions,
    NotExt4,
}

impl fmt::Display for PartitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            Self::SectorTooSmall => "sector buffer shorter than 512 bytes",
            Self::InvalidSignature => "invalid partition table signature",
            Self::InvalidEntry => "invalid partition entry",
            Self::OutOfBounds => "partition lies outside the medium",
            Self::OverlappingPartitions => "partitions overlap",
            Self::NotExt4 => "superblock does not match ext4 magic",
        };
        f.write_str(msg)
    }
}

impl core::error::Error for PartitionError {}

const MBR_SIZE: usize = 512;
const PARTITION_TABLE_OFFSET: usize = 446;
const PARTITION_ENTRY_SIZE: usize = 16;
const PARTITION_COUNT: usize = 4;
const MBR_LINUX_TYPE: u8 = 0x83;
const MBR_GPT_PROTECTIVE_TYPE: u8 = 0xee;

/// Linux Filesystem Data GPT Partition Type GUID:
/// `0FC63DAF-8483-4772-8E79-3D69D8477DE4` (mixed-endian on disk).
const GPT_LINUX_FS_GUID: [u8; 16] = [
    0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4,
];

/// Returns true if the MBR contains a protective GPT partition entry (`0xee`).
pub fn is_protective_gpt_mbr(sector: &[u8]) -> bool {
    if sector.len() < MBR_SIZE || sector[510] != 0x55 || sector[511] != 0xaa {
        return false;
    }
    for i in 0..PARTITION_COUNT {
        let off = PARTITION_TABLE_OFFSET + i * PARTITION_ENTRY_SIZE;
        if sector[off + 4] == MBR_GPT_PROTECTIVE_TYPE {
            return true;
        }
    }
    false
}

/// Parse all Linux (`0x83`) primary partitions from an MBR sector, validating
/// bounds and non-overlap across all populated primary slots.
pub fn parse_mbr_linux_partitions(
    sector: &[u8],
    total_sectors: u64,
) -> Result<Vec<Partition>, PartitionError> {
    if sector.len() < MBR_SIZE {
        return Err(PartitionError::SectorTooSmall);
    }
    if sector[510] != 0x55 || sector[511] != 0xaa {
        return Err(PartitionError::InvalidSignature);
    }

    let mut all_ranges: Vec<(u64, u64)> = Vec::new();
    let mut linux_parts = Vec::new();

    for index in 0..PARTITION_COUNT {
        let offset = PARTITION_TABLE_OFFSET + index * PARTITION_ENTRY_SIZE;
        let entry = &sector[offset..offset + PARTITION_ENTRY_SIZE];
        let status = entry[0];
        let partition_type = entry[4];
        let start_lba = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as u64;
        let sector_count = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as u64;

        if partition_type == 0 && start_lba == 0 && sector_count == 0 {
            continue;
        }
        if status != 0 && status != 0x80 {
            return Err(PartitionError::InvalidEntry);
        }
        if partition_type == 0 || start_lba == 0 || sector_count == 0 {
            return Err(PartitionError::InvalidEntry);
        }
        let end_lba = start_lba
            .checked_add(sector_count)
            .ok_or(PartitionError::OutOfBounds)?;
        if end_lba > total_sectors {
            return Err(PartitionError::OutOfBounds);
        }
        for &(other_start, other_end) in &all_ranges {
            if start_lba < other_end && other_start < end_lba {
                return Err(PartitionError::OverlappingPartitions);
            }
        }
        all_ranges.push((start_lba, end_lba));

        if partition_type == MBR_LINUX_TYPE {
            linux_parts.push(Partition {
                index: (index as u32) + 1,
                start_lba,
                sector_count,
            });
        }
    }

    Ok(linux_parts)
}

/// Parse Linux Filesystem Data partitions from a GPT header (LBA 1) and its
/// partition entry array bytes.
pub fn parse_gpt_linux_partitions(
    header_sector: &[u8],
    entries_bytes: &[u8],
    total_sectors: u64,
) -> Result<Vec<Partition>, PartitionError> {
    if header_sector.len() < 92 {
        return Err(PartitionError::SectorTooSmall);
    }
    if &header_sector[0..8] != b"EFI PART" {
        return Err(PartitionError::InvalidSignature);
    }
    let num_entries = u32::from_le_bytes(header_sector[80..84].try_into().unwrap()) as usize;
    let entry_size = u32::from_le_bytes(header_sector[84..88].try_into().unwrap()) as usize;
    if entry_size < 128 || num_entries == 0 {
        return Err(PartitionError::InvalidEntry);
    }
    let max_entries = (entries_bytes.len() / entry_size).min(num_entries);

    let mut linux_parts = Vec::new();
    for idx in 0..max_entries {
        let off = idx * entry_size;
        let entry = &entries_bytes[off..off + entry_size];
        let type_guid = &entry[0..16];
        if type_guid == [0u8; 16] {
            continue;
        }
        if type_guid != GPT_LINUX_FS_GUID {
            continue;
        }
        let first_lba = u64::from_le_bytes(entry[32..40].try_into().unwrap());
        let last_lba = u64::from_le_bytes(entry[40..48].try_into().unwrap());
        if first_lba == 0 || last_lba < first_lba || last_lba >= total_sectors {
            return Err(PartitionError::OutOfBounds);
        }
        let sector_count = last_lba - first_lba + 1;
        linux_parts.push(Partition {
            index: (idx as u32) + 1,
            start_lba: first_lba,
            sector_count,
        });
    }
    Ok(linux_parts)
}

/// Format a 16-byte UUID into canonical lowercase dashed form.
pub fn format_uuid(uuid: &[u8; 16]) -> String {
    alloc::format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        uuid[0],
        uuid[1],
        uuid[2],
        uuid[3],
        uuid[4],
        uuid[5],
        uuid[6],
        uuid[7],
        uuid[8],
        uuid[9],
        uuid[10],
        uuid[11],
        uuid[12],
        uuid[13],
        uuid[14],
        uuid[15],
    )
}

/// Probe a 1024-byte ext4 superblock slice (located at byte offset 1024 of a
/// partition or raw volume) and extract UUID, label, and block size.
pub fn probe_ext4_superblock(sb: &[u8]) -> Result<Ext4SuperblockProbe, PartitionError> {
    if sb.len() < 1024 {
        return Err(PartitionError::SectorTooSmall);
    }
    let magic = u16::from_le_bytes([sb[0x38], sb[0x39]]);
    if magic != 0xef53 {
        return Err(PartitionError::NotExt4);
    }
    let log_block_size = u32::from_le_bytes([sb[0x18], sb[0x19], sb[0x1a], sb[0x1b]]);
    if log_block_size > 6 {
        return Err(PartitionError::InvalidEntry);
    }
    let block_size = 1024u32 << log_block_size;

    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&sb[0x68..0x78]);
    let uuid_string = format_uuid(&uuid);

    let raw_label = &sb[0x78..0x88];
    let label_len = raw_label
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(raw_label.len());
    let label = String::from_utf8_lossy(&raw_label[..label_len]).into_owned();

    Ok(Ext4SuperblockProbe {
        uuid,
        uuid_string,
        label,
        block_size,
    })
}
