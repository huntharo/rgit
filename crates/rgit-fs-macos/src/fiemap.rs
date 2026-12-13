//! Linux UAPI linux/fiemap.h. Limit the probe to one request per file.
use std::{
    io,
    os::fd::{AsRawFd, BorrowedFd},
};

#[repr(C)]
#[derive(Default)]
struct Header {
    start: u64,
    length: u64,
    flags: u32,
    mapped: u32,
    count: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Default)]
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

/// Compare overlapping logical ranges even when their extent boundaries
/// differ. A truncated observation can show sharing but cannot vote private.
pub fn shares_blocks(a: BorrowedFd<'_>, b: BorrowedFd<'_>, len: u64) -> io::Result<Option<bool>> {
    let first = observe(a, len)?;
    let second = observe(b, len)?;
    let (Some(left), Some(right)) = (mapped(&first), mapped(&second)) else {
        return Ok(None);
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
                return Ok(Some(true));
            }
        }
    }
    Ok([left, right]
        .iter()
        .all(|list| list.last().is_some_and(|e| e.flags & LAST != 0))
        .then_some(false))
}
