use super::{MAX_ARCHIVE, deflate, store_corrupt};
use crate::Error;

const UTF8: u16 = 1 << 11;
const VERSION: u16 = 20;
const UNIX: u16 = 3 << 8;
const END_SIZE: usize = 22;
const ZIP64_END_SIZE: usize = 76;

pub(super) struct Zip {
    bytes: Vec<u8>,
    central: Vec<u8>,
    count: u32,
    dos: u32,
    timestamp: [u8; 9],
    comment: Option<String>,
}

impl Zip {
    pub(super) fn new(time: i64, comment: Option<String>) -> Self {
        // Extended Timestamp extra field, containing only the UTC mtime.
        let mut timestamp = *b"UT\x05\0\x01\0\0\0\0";
        timestamp[5..].copy_from_slice(&(time.clamp(0, i64::from(u32::MAX)) as u32).to_le_bytes());
        Self {
            bytes: Vec::new(),
            central: Vec::new(),
            count: 0,
            dos: dos_time(time),
            timestamp,
            comment,
        }
    }

    pub(super) fn entry(&mut self, name: &[u8], mode: u32, data: &[u8]) -> Result<(), Error> {
        let limit = || store_corrupt("ZIP archive exceeds output limit");
        let size = u32::try_from(data.len()).map_err(|_| limit())?;
        let name_len = u16::try_from(name.len()).map_err(|_| limit())?;
        if data.len() > MAX_ARCHIVE {
            return Err(limit());
        }
        let flags = if !name.is_ascii() && std::str::from_utf8(name).is_ok() {
            UTF8
        } else {
            0
        };
        let file_type = mode & 0o170000;
        let mut compressed = Vec::new();
        if file_type == 0o100000 && !data.is_empty() {
            deflate(data, &mut compressed)?;
        }
        let (method, payload) = if !compressed.is_empty() && compressed.len() < data.len() {
            (8u16, compressed.as_slice())
        } else {
            (0u16, data)
        };
        let offset = self.bytes.len() as u32;
        let total = self.bytes.len()
            + self.central.len()
            + (30 + 46)
            + 2 * (name.len() + self.timestamp.len())
            + payload.len()
            + END_SIZE
            + ZIP64_END_SIZE
            + self.comment.as_ref().map_or(0, String::len);
        if total > MAX_ARCHIVE {
            return Err(limit());
        }

        let mut fields = Vec::with_capacity(26);
        fields.extend_from_slice(&VERSION.to_le_bytes());
        fields.extend_from_slice(&flags.to_le_bytes());
        fields.extend_from_slice(&method.to_le_bytes());
        fields.extend_from_slice(&self.dos.to_le_bytes());
        fields.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
        fields.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        fields.extend_from_slice(&size.to_le_bytes());
        fields.extend_from_slice(&name_len.to_le_bytes());
        fields.extend_from_slice(&(self.timestamp.len() as u16).to_le_bytes());

        self.bytes.extend_from_slice(b"PK\x03\x04");
        self.bytes.extend_from_slice(&fields);
        self.bytes.extend_from_slice(name);
        self.bytes.extend_from_slice(&self.timestamp);
        self.bytes.extend_from_slice(payload);

        let dos_attributes = if file_type == 0o040000 { 0x10 } else { 0 };
        self.central.extend_from_slice(b"PK\x01\x02");
        self.central
            .extend_from_slice(&(UNIX | VERSION).to_le_bytes());
        self.central.extend_from_slice(&fields);
        self.central.extend_from_slice(&[0; 6]); // Comment length, disk, internal attributes.
        self.central
            .extend_from_slice(&((mode << 16) | dos_attributes).to_le_bytes());
        self.central.extend_from_slice(&offset.to_le_bytes());
        self.central.extend_from_slice(name);
        self.central.extend_from_slice(&self.timestamp);

        self.count += 1;
        Ok(())
    }

    pub(super) fn finish(mut self) -> Vec<u8> {
        let offset = self.bytes.len() as u32;
        let length = self.central.len() as u32;
        self.bytes.append(&mut self.central);
        let count = self.count.min(u32::from(u16::MAX)) as u16;
        if count == u16::MAX {
            let end_offset = self.bytes.len() as u64;
            self.bytes.extend_from_slice(b"PK\x06\x06");
            self.bytes.extend_from_slice(&44u64.to_le_bytes());
            self.bytes.extend_from_slice(&(UNIX | 45).to_le_bytes());
            self.bytes.extend_from_slice(&45u16.to_le_bytes());
            self.bytes.extend_from_slice(&[0; 8]); // Disk numbers.
            for value in [self.count, self.count, length, offset] {
                self.bytes
                    .extend_from_slice(&u64::from(value).to_le_bytes());
            }
            self.bytes.extend_from_slice(b"PK\x06\x07");
            self.bytes.extend_from_slice(&0u32.to_le_bytes());
            self.bytes.extend_from_slice(&end_offset.to_le_bytes());
            self.bytes.extend_from_slice(&1u32.to_le_bytes());
        }
        let comment = self.comment.as_deref().unwrap_or("").as_bytes();
        self.bytes.extend_from_slice(b"PK\x05\x06");
        self.bytes.extend_from_slice(&[0; 4]); // Disk numbers.
        self.bytes.extend_from_slice(&count.to_le_bytes());
        self.bytes.extend_from_slice(&count.to_le_bytes());
        self.bytes.extend_from_slice(&length.to_le_bytes());
        self.bytes.extend_from_slice(&offset.to_le_bytes());
        self.bytes
            .extend_from_slice(&(comment.len() as u16).to_le_bytes());
        self.bytes.extend_from_slice(comment);
        self.bytes
    }
}

fn dos_time(time: i64) -> u32 {
    // DOS dates represent years 1980 through 2107 with two-second resolution.
    let time = time.clamp(315_532_800, 4_354_819_199) as u64;
    let mut days = time / 86_400;
    let mut year = 1970;
    let leap = |year| year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    loop {
        let length = 365 + u64::from(leap(year));
        if days < length {
            break;
        }
        days -= length;
        year += 1;
    }
    let mut month = 1;
    for length in [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
    ] {
        if days < length {
            break;
        }
        days -= length;
        month += 1;
    }
    let date = ((year - 1980) << 9) | (month << 5) | (days as u32 + 1);
    let seconds = (time % 86_400) as u32;
    let clock = (seconds / 3600) << 11 | ((seconds / 60) % 60) << 5 | ((seconds % 60) / 2);
    (date << 16) | clock
}
