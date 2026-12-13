//! Parse core.sharedRepository and apply its modes to held handles.
use crate::Error;

#[derive(Clone, Copy)]
pub(super) enum Sharing {
    Group,
    All,
    Exact(u32),
}

impl Sharing {
    pub(super) fn configured(repo: &crate::store::Repository) -> Result<Option<Self>, Error> {
        let get = |config: &crate::store::config::Config| {
            config.get(b"core", None, b"sharedrepository").map(|entry| {
                let raw = entry.value.as_deref().unwrap_or(b"group");
                Self::parse(std::str::from_utf8(raw).map_err(|_| {
                    Error::UnsupportedCapability("invalid core.sharedRepository mode")
                })?)
            })
        };
        repo.worktree_config()
            .and_then(get)
            .or_else(|| get(repo.config()))
            .unwrap_or(Ok(None))
    }

    #[cfg(unix)]
    pub(super) fn adjust_file(self, file: &std::fs::File, readonly: bool) -> Result<(), Error> {
        use std::os::unix::fs::PermissionsExt;
        let mut mode = self.mode(file.metadata()?.permissions().mode(), false);
        if readonly {
            mode &= 0o444;
        }
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    pub(super) fn parse(value: &str) -> Result<Option<Self>, Error> {
        Ok(match value.to_ascii_lowercase().as_str() {
            "0" | "false" | "no" | "off" | "umask" => None,
            "1" | "group" | "true" | "yes" | "on" => Some(Self::Group),
            "2" | "all" | "world" | "everybody" => Some(Self::All),
            _ => {
                let mode = u32::from_str_radix(value, 8).map_err(|_| {
                    Error::UnsupportedCapability("invalid core.sharedRepository mode")
                })?;
                if mode == 0 {
                    return Ok(None);
                }
                if mode > 0o777 || mode & 0o600 != 0o600 {
                    return Err(Error::UnsupportedCapability(
                        "core.sharedRepository requires owner read and write",
                    ));
                }
                Some(Self::Exact(mode & 0o666))
            }
        })
    }
    pub(super) fn config(self) -> String {
        match self {
            Self::Group => "1".into(),
            Self::All => "2".into(),
            Self::Exact(mode) => format!("0{mode:o}"),
        }
    }
    #[cfg(unix)]
    pub(super) fn mode(self, current: u32, dir: bool) -> u32 {
        let base = match self {
            Self::Group => current & 0o666 | 0o660,
            Self::All => current & 0o666 | 0o664,
            Self::Exact(mode) => mode,
        };
        if dir {
            base | ((base & 0o444) >> 2) | if base & 0o060 != 0 { 0o2000 } else { 0 }
        } else {
            base
        }
    }
}
