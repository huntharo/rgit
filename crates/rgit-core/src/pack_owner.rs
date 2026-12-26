//! Host identity comes from the OS, never from repository or process settings.

#[cfg(unix)]
fn hostname() -> Option<Vec<u8>> {
    Some(rustix::system::uname().nodename().to_bytes().to_vec())
}

#[cfg(windows)]
fn hostname() -> Option<Vec<u8>> {
    rgit_fs_win::hostname()
}

#[cfg(not(any(unix, windows)))]
fn hostname() -> Option<Vec<u8>> {
    None
}

pub(crate) fn fetch_note() -> Vec<u8> {
    let pid = std::process::id();
    let mut note = format!("fetch-pack {pid}").into_bytes();
    if let Some(host) = hostname() {
        let mut local = note.clone();
        local.extend_from_slice(b" on ");
        local.extend_from_slice(&host);
        local.push(b'\n');
        if rgit_kernel::pack_keep::local_owner(&local, &host).is_some() {
            return local;
        }
    }
    // Without an unambiguous host identity, leave a permanent legacy pin.
    note.push(b'\n');
    note
}

pub(crate) fn confirmed_dead(note: &[u8]) -> bool {
    hostname()
        .and_then(|host| rgit_kernel::pack_keep::local_owner(note, &host))
        .is_some_and(dead)
}

#[cfg(unix)]
fn dead(pid: i32) -> bool {
    use rustix::process::{Pid, test_kill_process};
    Pid::from_raw(pid).is_some_and(|pid| missing(test_kill_process(pid)))
}

#[cfg(unix)]
fn missing(result: rustix::io::Result<()>) -> bool {
    result == Err(rustix::io::Errno::SRCH)
}

#[cfg(windows)]
fn dead(pid: i32) -> bool {
    rgit_fs_win::process_missing(pid as u32)
}

#[cfg(not(any(unix, windows)))]
fn dead(_: i32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(unix)]
    fn only_esrch_confirms_death() {
        use rustix::io::Errno;
        assert!(super::missing(Err(Errno::SRCH)));
        assert!(!super::missing(Ok(())));
        for error in [Errno::PERM, Errno::INTR, Errno::INVAL, Errno::ACCESS] {
            assert!(!super::missing(Err(error)));
        }
        assert!(!super::confirmed_dead(&super::fetch_note()));
    }
}
