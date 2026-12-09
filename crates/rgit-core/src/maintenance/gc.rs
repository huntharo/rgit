use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{Error, Repository, write::failpoint};

use super::{
    Storage, boxed,
    repack::{Inputs, RepackOptions},
};

impl Repository {
    pub fn gc(&self) -> Result<(), Error> {
        let storage = Storage::open(self)?;
        storage.mutation_policy()?;
        storage.deletion_policy(true)?;
        let stack = storage.stack()?;
        let cutoff = expiry(self.config_value("gc.pruneexpire"))?;
        let shallow = storage.graph_policy()?;
        let reachable = storage.closure(storage.roots()?, &shallow)?;
        let input = Inputs::read(&storage)?;
        let expired: std::collections::BTreeSet<_> = input
            .loose
            .iter()
            .filter_map(|(&id, meta)| cutoff.filter(|&cutoff| meta.mtime < cutoff).map(|_| id))
            .collect();
        let mut selected = input.packed_ids.clone();
        selected.extend(reachable.iter().copied());
        // Preserve old unreachable objects in the replacement pack. A
        // concurrent writer can refer to one after the root snapshot.
        selected.extend(expired.iter().copied());
        failpoint("maintenance.gc-before-repack")?;
        input.run(
            &storage,
            RepackOptions {
                all: true,
                delete: true,
                write_midx: true,
                write_bitmap: false,
            },
            &selected,
            |id| reachable.contains(&id) || expired.contains(&id),
        )?;
        failpoint("maintenance.gc-after-repack")?;
        if let Some(stack) = stack {
            stack.compact().map_err(boxed)?;
        }
        Ok(())
    }
}

fn expiry(config: Option<&[u8]>) -> Result<Option<(i64, u32)>, Error> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(boxed)?;
    let grace = match config {
        None => Duration::from_secs(14 * 24 * 3600),
        Some(b"never") => return Ok(None),
        Some(b"now") => Duration::ZERO,
        Some(bytes) => {
            let text = std::str::from_utf8(bytes).map_err(boxed)?.replace('.', " ");
            let mut words = text.split_ascii_whitespace();
            let unsupported = || Error::UnsupportedCapability("gc.pruneExpire date");
            let amount = words
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(unsupported)?;
            let unit = match words.next().map(|unit| unit.trim_end_matches('s')) {
                Some("second") => 1,
                Some("minute") => 60,
                Some("hour") => 3600,
                Some("day") => 24 * 3600,
                Some("week") => 7 * 24 * 3600,
                _ => return Err(unsupported()),
            };
            if words.next() != Some("ago") || words.next().is_some() {
                return Err(unsupported());
            }
            Duration::from_secs(amount.checked_mul(unit).ok_or_else(unsupported)?)
        }
    };
    Ok(now
        .checked_sub(grace)
        .map(|time| (time.as_secs() as i64, time.subsec_nanos())))
}
