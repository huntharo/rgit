//! Linux UAPI linux/fiemap.h. Limit the probe to one request per file.
#[cfg(target_os = "linux")]
use std::{
    io,
    os::fd::{AsRawFd, BorrowedFd},
};

#[repr(C)]
#[derive(Default)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct Header {
    start: u64,
    length: u64,
    flags: u32,
    mapped: u32,
    count: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct Extent {
    logical: u64,
    physical: u64,
    length: u64,
    reserved64: [u64; 2],
    flags: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Default)]
struct Map {
    header: Header,
    extents: [Extent; 8],
}

const LAST: u32 = 1;
const SHARED: u32 = 0x2000;

#[cfg(target_os = "linux")]
fn observe(fd: BorrowedFd<'_>, len: u64) -> io::Result<Map> {
    let mut map = Map::default();
    map.header.length = len;
    map.header.count = map.extents.len() as u32;
    let request = libc::_IOWR::<Header>(b'f'.into(), 11);
    // SAFETY: The ioctl number encodes only the fixed header. The aligned,
    // initialized repr(C) buffer includes exactly count trailing extents,
    // and both the borrowed descriptor and buffer live through the call.
    if unsafe { libc::ioctl(fd.as_raw_fd(), request, &mut map) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(map)
}

fn mapped(map: &Map) -> Option<&[Extent]> {
    let extents = map.extents.get(..map.header.mapped as usize)?;
    // Unknown, delayed, encoded, inline and unwritten data are inconclusive.
    extents
        .iter()
        .all(|e| e.flags & !(LAST | SHARED) == 0 && e.length > 0)
        .then_some(extents)
}

fn compare_maps(first: &Map, second: &Map) -> Option<bool> {
    let (Some(left), Some(right)) = (mapped(first), mapped(second)) else {
        return None;
    };
    for x in left {
        for y in right {
            let start = x.logical.max(y.logical);
            if start - x.logical < x.length
                && start - y.logical < y.length
                && x.physical != 0
                && y.physical != 0
                && x.physical
                    .checked_add(start - x.logical)
                    .is_some_and(|p| Some(p) == y.physical.checked_add(start - y.logical))
            {
                return Some(true);
            }
        }
    }
    [left, right]
        .iter()
        .all(|list| list.last().is_some_and(|e| e.flags & LAST != 0))
        .then_some(false)
}

/// Compare overlapping logical ranges even when their extent boundaries
/// differ. A truncated observation can show sharing but cannot vote private.
#[cfg(target_os = "linux")]
pub fn shares_blocks(a: BorrowedFd<'_>, b: BorrowedFd<'_>, len: u64) -> io::Result<Option<bool>> {
    let first = observe(a, len)?;
    let second = observe(b, len)?;
    Ok(compare_maps(&first, &second))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ext(logical: u64, physical: u64, length: u64, flags: u32) -> Extent {
        Extent {
            logical,
            physical,
            length,
            flags,
            ..Extent::default()
        }
    }

    fn make_map(list: &[Extent]) -> Map {
        let mut map = Map::default();
        map.header.mapped = list.len() as u32;
        map.extents[..list.len()].copy_from_slice(list);
        map
    }

    #[test]
    fn fiemap_compare_detects_shared_split_boundaries_and_rejects_inconclusive_extents() {
        // Overlapping split extents pointing to the same physical range report Some(true).
        let a = make_map(&[ext(0, 10_000, 8192, SHARED | LAST)]);
        let b = make_map(&[
            ext(0, 20_000, 4096, 0),
            ext(4096, 14_096, 4096, SHARED), // truncated (no LAST), still proves sharing
        ]);
        assert_eq!(compare_maps(&a, &b), Some(true));

        // Complete non-overlapping physical ranges with LAST on both report Some(false).
        let c = make_map(&[ext(0, 30_000, 8192, LAST)]);
        assert_eq!(compare_maps(&a, &c), Some(false));

        // Missing LAST on either side cannot prove private -> None.
        let truncated = make_map(&[ext(0, 30_000, 8192, 0)]);
        assert_eq!(compare_maps(&a, &truncated), None);

        // Unknown/delayed/inline/unwritten flags or zero length are inconclusive -> None.
        let delayed = make_map(&[ext(0, 10_000, 4096, 0x0002 | LAST)]);
        assert_eq!(compare_maps(&a, &delayed), None);
        let zero_len = make_map(&[ext(0, 10_000, 0, LAST)]);
        assert_eq!(compare_maps(&a, &zero_len), None);

        // Mapped count exceeding fixed buffer length -> None.
        let mut oversized = Map::default();
        oversized.header.mapped = 9;
        assert_eq!(compare_maps(&a, &oversized), None);

        // Physical address 0 or checked_add overflow never falsely claims sharing.
        let phys_zero = make_map(&[ext(0, 0, 4096, LAST)]);
        assert_eq!(compare_maps(&phys_zero, &phys_zero), Some(false));
        let overflow_a = make_map(&[ext(0, u64::MAX, 4096, LAST)]);
        let overflow_b = make_map(&[ext(1024, u64::MAX, 4096, LAST)]);
        assert_eq!(compare_maps(&overflow_a, &overflow_b), Some(false));
    }
}
