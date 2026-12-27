//! Synchronous CLI environment overlays. Ordinary callers read the process
//! environment. Like discovery selections, overrides are scoped to this thread.
use std::{
    cell::RefCell,
    env::VarError,
    ffi::{OsStr, OsString},
};

/// Capture the inherited mask only from a single-threaded executable's
/// entry point, before starting workers or creating files. POSIX returns
/// the previous mask only on replacement. Never call this during dispatch.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // RawMode is u16 on Darwin and u32 on Linux.
pub fn capture_startup_umask() -> u32 {
    use rustix::{fs::Mode, process::umask};
    let mask = umask(Mode::from_raw_mode(0o777));
    umask(mask);
    mask.as_raw_mode() as u32
}

type Changes = Vec<(OsString, Option<OsString>)>;

thread_local! {
    static CHANGES: RefCell<Changes> = const { RefCell::new(Vec::new()) };
}

/// Each entry sets or removes one variable. The last entry wins.
pub fn with_overrides<T>(changes: Changes, operation: impl FnOnce() -> T) -> T {
    struct Restore(Changes);
    impl Drop for Restore {
        fn drop(&mut self) {
            CHANGES.replace(std::mem::take(&mut self.0));
        }
    }
    let _restore = Restore(CHANGES.replace(changes));
    operation()
}

pub fn var_os(key: impl AsRef<OsStr>) -> Option<OsString> {
    let key = key.as_ref();
    CHANGES.with_borrow(|changes| {
        changes
            .iter()
            .rev()
            .find(|(name, _)| {
                if cfg!(windows) {
                    name.eq_ignore_ascii_case(key)
                } else {
                    name == key
                }
            })
            .map_or_else(|| std::env::var_os(key), |(_, value)| value.clone())
    })
}

pub fn var(key: impl AsRef<OsStr>) -> Result<String, VarError> {
    var_os(key)
        .ok_or(VarError::NotPresent)?
        .into_string()
        .map_err(VarError::NotUnicode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_overlays_restore_on_unwind() {
        let original = std::env::var_os("PATH");
        with_overrides(vec![("PATH".into(), Some("outer".into()))], || {
            let result = std::panic::catch_unwind(|| {
                with_overrides(vec![("PATH".into(), None)], || {
                    std::panic::panic_any(var_os("PATH"));
                });
            });
            let Err(payload) = result else { unreachable!() };
            assert_eq!(payload.downcast_ref::<Option<OsString>>(), Some(&None));
            assert_eq!(var_os("PATH"), Some("outer".into()));
        });
        assert_eq!(var_os("PATH"), original);
    }
}
