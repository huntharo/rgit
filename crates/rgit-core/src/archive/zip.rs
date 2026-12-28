use super::{deflate, store_corrupt};
use crate::{Error, fsx::Anchor, maintenance::pack_plumbing::Spool};
use std::{cell::OnceCell, io::Write};

const UTF8: u16 = 1 << 11;
const VERSION: u16 = 10;
const UNIX: u16 = 3 << 8;
const WIDE: u64 = u32::MAX as u64;

pub(super) struct Zip<'a> {
    output: &'a mut dyn Write,
    offset: u64,
    central: Spool<'a>,
    count: u32,
    dos: u32,
    timestamp: [u8; 9],
    comment: Option<String>,
}

impl<'a> Zip<'a> {
    pub(super) fn new(
        time: i64,
        comment: Option<String>,
        output: &'a mut dyn Write,
        temp: &'a OnceCell<Anchor>,
    ) -> Self {
        // Extended Timestamp extra field, containing only the UTC mtime.
        let mut timestamp = *b"UT\x05\0\x01\0\0\0\0";
        timestamp[5..].copy_from_slice(&(time.clamp(0, i64::from(u32::MAX)) as u32).to_le_bytes());
        Self {
            output,
            offset: 0,
            central: Spool::new(temp),
            count: 0,
            dos: dos_time(time),
            timestamp,
            comment,
        }
    }

    pub(super) fn entry(&mut self, name: &[u8], mode: u32, data: &[u8]) -> Result<(), Error> {
        let limit = || store_corrupt("ZIP member exceeds field width");
        let size = u32::try_from(data.len()).map_err(|_| limit())?;
        let name_len = u16::try_from(name.len()).map_err(|_| limit())?;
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
        let offset = self.offset;
        self.offset +=
            30 + u64::from(name_len) + self.timestamp.len() as u64 + payload.len() as u64;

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

        self.output.write_all(b"PK\x03\x04")?;
        self.output.write_all(&fields)?;
        self.output.write_all(name)?;
        self.output.write_all(&self.timestamp)?;
        for chunk in payload.chunks(64 * 1024) {
            self.output.write_all(chunk)?;
        }

        // Only directory metadata survives the entry. ZIP64 adds just the
        // local header offset when that field exceeds the classic encoding.
        // Legacy unzip converts DOS names from CP437 even with the UTF-8 flag.
        let (creator, attributes) = match mode {
            0o040755 if name.is_ascii() => (0u16, 0x10),
            0o100644 if name.is_ascii() => (0, 0),
            _ => (UNIX | 23, mode << 16),
        };
        if offset >= WIDE {
            fields[..2].copy_from_slice(&45u16.to_le_bytes());
            fields[24..26].copy_from_slice(&(self.timestamp.len() as u16 + 12).to_le_bytes());
        }
        let text =
            file_type == 0o100000 && !data.is_empty() && !data[..data.len().min(8000)].contains(&0);
        self.central.write_all(b"PK\x01\x02")?;
        self.central.write_all(&creator.to_le_bytes())?;
        self.central.write_all(&fields)?;
        self.central.write_all(&[0; 4])?;
        self.central.write_all(&u16::from(text).to_le_bytes())?;
        self.central.write_all(&attributes.to_le_bytes())?;
        self.central
            .write_all(&(offset.min(WIDE) as u32).to_le_bytes())?;
        self.central.write_all(name)?;
        self.central.write_all(&self.timestamp)?;
        if offset >= WIDE {
            self.central.write_all(&[1, 0, 8, 0])?;
            self.central.write_all(&offset.to_le_bytes())?;
        }
        self.count += 1;
        Ok(())
    }

    pub(super) fn finish(self) -> Result<(), Error> {
        let length = self.central.finish(self.output)?;
        let count = self.count.min(u32::from(u16::MAX)) as u16;
        let mut end = Vec::with_capacity(180);
        if count == u16::MAX || self.offset >= WIDE || length >= WIDE {
            end.extend_from_slice(b"PK\x06\x06");
            end.extend_from_slice(&44u64.to_le_bytes());
            end.extend_from_slice(&(UNIX | 45).to_le_bytes());
            end.extend_from_slice(&45u16.to_le_bytes());
            end.extend_from_slice(&[0; 8]);
            for value in [
                u64::from(self.count),
                u64::from(self.count),
                length,
                self.offset,
            ] {
                end.extend_from_slice(&value.to_le_bytes());
            }
            end.extend_from_slice(b"PK\x06\x07");
            end.extend_from_slice(&0u32.to_le_bytes());
            end.extend_from_slice(&(self.offset + length).to_le_bytes());
            end.extend_from_slice(&1u32.to_le_bytes());
        }
        let comment = self.comment.as_deref().unwrap_or("").as_bytes();
        end.extend_from_slice(b"PK\x05\x06");
        end.extend_from_slice(&[0; 4]);
        end.extend_from_slice(&count.to_le_bytes());
        end.extend_from_slice(&count.to_le_bytes());
        end.extend_from_slice(&(length.min(WIDE) as u32).to_le_bytes());
        end.extend_from_slice(&(self.offset.min(WIDE) as u32).to_le_bytes());
        end.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        end.extend_from_slice(comment);
        self.output.write_all(&end)?;
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_spill_bounds_metadata_and_preserves_order() -> Result<(), Error> {
        let mut output = Vec::new();
        let temp = OnceCell::new();
        let mut zip = Zip::new(0, None, &mut output, &temp);
        let mut expected = Vec::new();
        for i in 0..100 {
            let mut name = vec![b'x'; 45_000];
            name.extend_from_slice(format!("/{i}/").as_bytes());
            zip.entry(&name, 0o040755, b"")?;
            expected.push(name);
        }
        assert!(temp.get().is_some());
        let mut pos = zip.offset as usize;
        zip.finish()?;
        for name in expected {
            assert_eq!(&output[pos..pos + 4], b"PK\x01\x02");
            assert_eq!(&output[pos + 46..pos + 46 + name.len()], name);
            pos += 46 + name.len() + 9;
        }
        assert_eq!(&output[pos..pos + 4], b"PK\x05\x06");
        Ok(())
    }

    #[test]
    fn zip64_offsets_survive_the_four_gib_boundary() -> Result<(), Error> {
        let mut output = Vec::new();
        let temp = OnceCell::new();
        let mut zip = Zip::new(0, None, &mut output, &temp);
        // The prefix has already been delivered to the caller.
        zip.offset = WIDE + 20;
        zip.entry(b"file", 0o100644, b"data")?;
        let central = zip.offset;
        zip.finish()?;
        let row = output
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .ok_or_else(|| store_corrupt("missing ZIP directory"))?;
        assert_eq!(&output[row + 42..row + 46], &u32::MAX.to_le_bytes());
        let extra = row + 46 + 4 + 9;
        assert_eq!(&output[extra..extra + 4], &[1, 0, 8, 0]);
        assert_eq!(&output[extra + 4..extra + 12], &(WIDE + 20).to_le_bytes());
        let end = extra + 12;
        assert_eq!(&output[end..end + 4], b"PK\x06\x06");
        assert_eq!(&output[end + 48..end + 56], &central.to_le_bytes());
        Ok(())
    }
}
