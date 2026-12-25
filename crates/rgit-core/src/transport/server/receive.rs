use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read, Write},
    path::Path,
};

use rgit_kernel::{
    oid::{HashKind, ObjectKind, Oid},
    pktline,
    refname::validate_refname,
};

use super::{Error, Protocol, ServiceMode, finish, line, packet_line_limit, sideband, wire};
use crate::{
    ObjectId, Repository,
    graph::commit_parents,
    store::{
        self,
        loose::checksum,
        odb::{Object, ReadSession},
        pack::{
            transfer::{encode_index, index_live_pack},
            write::{HEADER, PackWriter},
        },
    },
    transport::{
        Cancellation, RemoteRef, configuration, local,
        quarantine::{Quarantine, Validation, preflight, validate_objects},
        shallow,
    },
    write::{RefAction, RefEdit, RefExpectation, failpoint},
};

#[derive(Clone, Copy)]
pub enum ReceiveHook {
    PreReceive,
    Update,
    PostReceive,
}

pub struct ReceiveHookCall<'a> {
    pub input: &'a [u8],
    pub args: &'a [&'a [u8]],
    pub push_options: Option<&'a [Vec<u8>]>,
    pub quarantine: Option<&'a Path>,
}

pub trait ReceiveHooks {
    fn enabled(&self, hook: ReceiveHook) -> bool;
    fn run(&self, hook: ReceiveHook, call: ReceiveHookCall<'_>) -> io::Result<bool>;
}

#[derive(Clone, Copy, Default)]
struct Capabilities {
    report: bool,
    atomic: bool,
    push_options: bool,
    sideband: bool,
}

struct Policy {
    deny_non_fast_forwards: bool,
    deny_deletes: bool,
    push_options: bool,
    update_instead: bool,
}

impl Policy {
    fn read(repo: &Repository, hooks: Option<&dyn ReceiveHooks>) -> Result<Self, Error> {
        let common = repo.inner.shared();
        if repo.inner.git_dir() != repo.inner.common_dir() || common.lstat(b"worktrees")?.is_some()
        {
            return Err(Error::Protocol(
                "receive-pack with linked worktrees is unsupported",
            ));
        }
        super::super::check_hooks(
            repo,
            &[
                b"proc-receive",
                b"post-update",
                b"push-to-checkout",
                b"reference-transaction",
            ],
        )?;
        if hooks.is_none() {
            super::super::check_hooks(repo, &[b"pre-receive", b"update", b"post-receive"])?;
        }
        for entry in configuration(repo) {
            if (entry.section.as_ref() == b"transfer" && entry.name != b"advertisesid")
                || (entry.section.as_ref() == b"receive"
                    && !matches!(
                        entry.name.as_slice(),
                        b"denynonfastforwards"
                            | b"denydeletes"
                            | b"denycurrentbranch"
                            | b"advertisepushoptions"
                    ))
            {
                return Err(Error::Protocol("unsupported receive-pack configuration"));
            }
        }
        let update_instead = match repo.config_value("receive.denycurrentbranch") {
            Some(value) if value.eq_ignore_ascii_case(b"updateInstead") => true,
            None => false,
            Some(value)
                if [b"refuse".as_slice(), b"true", b"yes", b"on", b"1"]
                    .iter()
                    .any(|item| item.eq_ignore_ascii_case(value)) =>
            {
                false
            }
            _ => {
                return Err(Error::Protocol(
                    "unsupported receive.denyCurrentBranch policy",
                ));
            }
        };
        Ok(Self {
            deny_non_fast_forwards: repo
                .config_bool("receive.denynonfastforwards")?
                .unwrap_or(false),
            deny_deletes: repo.config_bool("receive.denydeletes")?.unwrap_or(false),
            push_options: repo
                .config_bool("receive.advertisepushoptions")?
                .unwrap_or(false),
            update_instead,
        })
    }
}

/// Serve the legacy push exchange used by Git peers regardless of fetch protocol.
pub fn receive_pack(
    repo: &Repository,
    version: Protocol,
    mode: ServiceMode,
    hooks: Option<&dyn ReceiveHooks>,
    input: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), Error> {
    let _fsync = repo.enter_fsync_policy()?;
    let policy = Policy::read(repo, hooks)?;
    let cancel = Cancellation::default();
    if mode != ServiceMode::Stateless {
        if version == Protocol::V1 {
            line(out, b"version 1\n")?;
        }
        advertise(repo, &policy, out, &cancel)?;
    }
    if mode == ServiceMode::Advertise {
        return Ok(());
    }
    let mut reader = wire::Reader::new(&cancel);
    let first = match reader.packet_or_eof(input)? {
        None | Some(wire::Packet::Flush) => return Ok(()),
        Some(wire::Packet::Data(data)) => data.to_vec(),
        _ => return Err(Error::Protocol("invalid receive-pack command packet")),
    };
    let mut lines = vec![first];
    lines.extend(reader.lines(input)?);
    let (capabilities, updates) = commands(&lines, repo.object_hash(), &policy)?;
    if updates.is_empty() {
        return Ok(());
    }
    let push_options = if capabilities.push_options {
        let options = reader.raw_lines(input)?;
        if options.len() > 256
            || options.iter().any(|option| {
                option.len() > 4096
                    || !option
                        .iter()
                        .copied()
                        .all(rgit_kernel::transport::server_option_byte)
            })
        {
            return Err(Error::Protocol("invalid receive-pack push options"));
        }
        Some(options)
    } else {
        None
    };
    let result = unpack(repo, mode, &updates, input, &cancel);
    let unpacked = match result {
        Ok(pack) => pack,
        Err(error) => {
            report(
                out,
                capabilities,
                &updates,
                Some(b"invalid pack or connectivity"),
                &vec![Some("unpacker error"); updates.len()],
            )?;
            return Err(error);
        }
    };
    let statuses = publish(
        repo,
        &policy,
        capabilities,
        &updates,
        unpacked,
        hooks,
        push_options.as_deref(),
    )?;
    report(out, capabilities, &updates, None, &statuses)?;
    Ok(())
}

fn advertise(
    repo: &Repository,
    policy: &Policy,
    out: &mut impl Write,
    cancel: &Cancellation,
) -> Result<(), Error> {
    let hash = repo.object_hash();
    let refs = local::list(repo, cancel)?;
    let mut caps =
        b"report-status report-status-v2 delete-refs side-band-64k ofs-delta atomic".to_vec();
    if let Some(sid) = super::session_id(repo)? {
        caps.push(b' ');
        caps.extend_from_slice(sid.as_bytes());
    }
    if policy.push_options {
        caps.extend_from_slice(b" push-options");
    }
    caps.extend_from_slice(
        &[
            b" object-format=",
            wire::format_name(hash),
            b" agent=",
            wire::AGENT,
        ]
        .concat(),
    );
    let mut refs = refs
        .refs
        .iter()
        .filter_map(|r| (r.name != b"HEAD").then_some((r.id?, r.name.as_slice())))
        .peekable();
    let empty = [(ObjectId::null(hash), b"capabilities^{}".as_slice())];
    let first = refs.peek().is_none().then_some(empty).into_iter().flatten();
    for (index, (id, name)) in first.chain(refs).enumerate() {
        let mut record = [id.to_string().as_bytes(), b" ", name].concat();
        if index == 0 {
            record.push(0);
            record.extend_from_slice(&caps);
        }
        record.push(b'\n');
        line(out, &record)?;
    }
    finish(out)
}

struct Update {
    edit: RefEdit,
    old: ObjectId,
    new: ObjectId,
}

fn commands(
    lines: &[Vec<u8>],
    hash: HashKind,
    policy: &Policy,
) -> Result<(Capabilities, Vec<Update>), Error> {
    let mut shallow = BTreeSet::new();
    let mut declarations = 0;
    for data in lines {
        let data = data.strip_suffix(b"\n").unwrap_or(data);
        let Some(hex) = data.strip_prefix(b"shallow ") else {
            break;
        };
        let id = wire::id(hash, hex)?;
        if ObjectId::from(id).is_null() || !shallow.insert(id) {
            return Err(Error::Protocol("invalid receive-pack shallow declaration"));
        }
        declarations += 1;
    }
    // A shallow sender may push a connected pack. Its shallow declarations
    // never extend the receiver's own persisted shallow boundary.
    let lines = &lines[declarations..];
    let mut caps = Capabilities::default();
    let mut updates = Vec::with_capacity(lines.len());
    let mut seen = BTreeSet::new();
    for (index, data) in lines.iter().enumerate() {
        let data = data.strip_suffix(b"\n").unwrap_or(data);
        let mut parts = data.splitn(2, |&b| b == 0);
        let command = parts.next().unwrap_or_default();
        if index == 0 {
            for cap in parts
                .next()
                .ok_or(Error::Protocol("missing receive-pack capability separator"))?
                .split(|&b| b == b' ')
                .filter(|v| !v.is_empty())
            {
                match cap {
                    b"report-status" | b"report-status-v2" => caps.report = true,
                    b"side-band-64k" => caps.sideband = true,
                    b"atomic" => caps.atomic = true,
                    b"push-options" if policy.push_options => caps.push_options = true,
                    b"ofs-delta" | b"delete-refs" => {}
                    cap if super::valid_sid(cap) => {}
                    cap if cap.strip_prefix(b"object-format=") == Some(wire::format_name(hash)) => {
                    }
                    cap if cap.strip_prefix(b"agent=").is_some_and(|value| {
                        !value.is_empty()
                            && value.len() <= 4096
                            && value.iter().all(u8::is_ascii_graphic)
                    }) => {}
                    _ => return Err(Error::Protocol("unsupported receive-pack capability")),
                }
            }
        } else if parts.next().is_some() {
            return Err(Error::Protocol(
                "unexpected receive-pack capability separator",
            ));
        }
        let mut fields = command.splitn(3, |&b| b == b' ');
        let old = ObjectId::from(wire::id(hash, fields.next().unwrap_or_default())?);
        let new = ObjectId::from(wire::id(hash, fields.next().unwrap_or_default())?);
        let name = fields.next().unwrap_or_default();
        if (old.is_null() && new.is_null())
            || !name.starts_with(b"refs/")
            || validate_refname(name).is_err()
            || !seen.insert(name)
        {
            return Err(Error::Protocol(
                "invalid or duplicate receive-pack destination",
            ));
        }
        updates.push(Update {
            edit: RefEdit {
                name: name.to_vec(),
                action: if new.is_null() {
                    RefAction::Delete
                } else {
                    RefAction::Set(new)
                },
                expected: if old.is_null() {
                    RefExpectation::MustNotExist
                } else {
                    RefExpectation::MustEqual(old)
                },
            },
            old,
            new,
        });
    }
    Ok((caps, updates))
}

fn unpack(
    repo: &Repository,
    mode: ServiceMode,
    updates: &[Update],
    input: &mut impl Read,
    cancel: &Cancellation,
) -> Result<BTreeMap<Oid, Object>, Error> {
    if updates.iter().all(|update| update.new.is_null()) {
        return Ok(BTreeMap::new());
    }
    let db = repo.inner.local_object_database()?;
    let mut reader = ReadSession::new(&db);
    let indexed = index_live_pack(
        input,
        wire::MAX_PACK as u64,
        mode == ServiceMode::Stateless,
        repo.object_hash(),
        || cancel.check().map_err(io::Error::other),
        |id| match reader.read(id) {
            Ok(object) => Ok(Some(object)),
            Err(store::Error::MissingObject(_)) => Ok(None),
            Err(error) => Err(error),
        },
    )?;
    let refs: Vec<_> = updates
        .iter()
        .filter(|update| !update.new.is_null())
        .map(|update| RemoteRef {
            name: update.edit.name.clone(),
            id: Some(update.new),
            symref_target: None,
            peeled: None,
        })
        .collect();
    let boundaries = shallow::read(repo, repo.inner.shared())?;
    validate_objects(
        repo.object_hash(),
        &Validation {
            required: &refs.iter().collect::<Vec<_>>(),
            optional: &[],
            boundaries: &boundaries,
            previous: &boundaries,
            destination: Some(&db),
            filter: None,
            follow_seed_tags: false,
            common_tips: None,
            wants: &BTreeSet::new(),
            ancestry: None,
        },
        &indexed.objects,
        &mut Vec::new(),
        cancel,
    )?;
    Ok(indexed.objects)
}

fn stage(
    quarantine: &Quarantine<'_>,
    hash: HashKind,
    objects: BTreeMap<Oid, Object>,
) -> Result<Oid, Error> {
    let count = u32::try_from(objects.len())
        .map_err(|_| Error::Protocol("too many receive-pack objects"))?;
    let mut file = quarantine.create_pack()?;
    file.write_all(HEADER)?;
    file.write_all(&count.to_be_bytes())?;
    let mut writer = PackWriter::new(file, (wire::MAX_PACK - hash.byte_len()) as u64);
    for (id, object) in objects {
        writer.add(id, object)?;
    }
    let (mut file, _, entries) = writer.finish()?;
    let digest = checksum(hash, quarantine.open_pack()?)?;
    file.write_all(digest.as_bytes())?;
    crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
    quarantine.stage_index(&encode_index(digest, &entries)?)?;
    failpoint("transport.pack-validated")?;
    Ok(digest)
}

struct ReceiveDecisions {
    statuses: Vec<Option<&'static str>>,
    checkout: Option<usize>,
}

fn classify(
    repo: &Repository,
    policy: &Policy,
    caps: Capabilities,
    updates: &[Update],
    objects: &BTreeMap<Oid, Object>,
) -> Result<ReceiveDecisions, Error> {
    let (head, _) = repo.inner.head_reference()?;
    let db = repo.inner.local_object_database()?;
    let mut reader = ReadSession::new(&db);
    let boundaries = shallow::read(repo, repo.inner.shared())?;
    let mut statuses = Vec::with_capacity(updates.len());
    let mut checkout = None;
    for (index, update) in updates.iter().enumerate() {
        let branch = update.edit.name.starts_with(b"refs/heads/");
        let current = head.as_ref() == Some(&update.edit.name);
        statuses.push(if current && update.new.is_null() {
            Some("deletion of the current branch is prohibited")
        } else if !repo.is_bare() && current && !policy.update_instead {
            Some("branch is currently checked out")
        } else if !repo.is_bare() && current && caps.atomic && updates.len() > 1 {
            Some("atomic checkout and multi-ref publication are unsupported")
        } else if branch && update.new.is_null() && policy.deny_deletes {
            Some("deletion prohibited")
        } else if branch
            && !update.old.is_null()
            && !update.new.is_null()
            && policy.deny_non_fast_forwards
            && !ancestor(
                &mut reader,
                objects,
                &boundaries,
                update.old.oid(),
                update.new.oid(),
            )?
        {
            Some("non-fast-forward")
        } else if !repo.is_bare() && current {
            if !repo.status(crate::status::UntrackedMode::None)?.is_empty() {
                Some("worktree or index is dirty")
            } else {
                checkout = Some(index);
                None
            }
        } else {
            None
        });
    }
    Ok(ReceiveDecisions { statuses, checkout })
}

fn ancestor(
    reader: &mut ReadSession<&store::odb::ObjectDatabase>,
    objects: &BTreeMap<Oid, Object>,
    boundaries: &BTreeSet<Oid>,
    old: Oid,
    new: Oid,
) -> Result<bool, Error> {
    let mut pending = vec![new];
    let mut visited = BTreeSet::new();
    let mut budget = 4_000_000usize;
    while let Some(id) = pending.pop() {
        if id == old {
            return Ok(true);
        }
        if boundaries.contains(&id) || !visited.insert(id) {
            continue;
        }
        let held;
        let object = if let Some(object) = objects.get(&id) {
            object
        } else {
            held = reader.read(id)?;
            &held
        };
        if object.kind != ObjectKind::Commit {
            return Ok(false);
        }
        let parents = commit_parents(&object.data, id.kind())?;
        budget = budget
            .checked_sub(parents.len() + 1)
            .ok_or(Error::Protocol("receive-pack ancestry exceeds limit"))?;
        pending.extend(parents.into_iter().map(ObjectId::oid));
    }
    Ok(false)
}

fn publish(
    repo: &Repository,
    policy: &Policy,
    caps: Capabilities,
    updates: &[Update],
    objects: BTreeMap<Oid, Object>,
    hooks: Option<&dyn ReceiveHooks>,
    push_options: Option<&[Vec<u8>]>,
) -> Result<Vec<Option<&'static str>>, Error> {
    let ReceiveDecisions {
        mut statuses,
        checkout,
    } = classify(repo, policy, caps, updates, &objects)?;
    let reject_atomic = |statuses: &mut [Option<&str>]| {
        if caps.atomic && statuses.iter().any(Option::is_some) {
            for status in statuses {
                status.get_or_insert("atomic push failure");
            }
            true
        } else {
            false
        }
    };
    if reject_atomic(&mut statuses) || statuses.iter().all(Option::is_some) {
        return Ok(statuses);
    }
    let root = preflight(repo)?;
    failpoint("transport.receive-before-stage")?;
    let staged = if objects.is_empty() {
        None
    } else {
        let quarantine = Quarantine::new(&root)?;
        let hash = stage(&quarantine, repo.object_hash(), objects)?;
        Some((quarantine, hash))
    };
    if let Some(hooks) = hooks {
        let hook_objects = staged
            .as_ref()
            .filter(|_| {
                hooks.enabled(ReceiveHook::PreReceive) || hooks.enabled(ReceiveHook::Update)
            })
            .map(|(quarantine, hash)| quarantine.prepare_hook_objects(*hash))
            .transpose()?;
        let input = hook_lines(updates.iter());
        if hooks.enabled(ReceiveHook::PreReceive)
            && !hooks.run(
                ReceiveHook::PreReceive,
                ReceiveHookCall {
                    input: &input,
                    args: &[],
                    push_options,
                    quarantine: hook_objects.as_deref(),
                },
            )?
        {
            statuses.fill(Some("pre-receive hook declined"));
            return Ok(statuses);
        }
        if hooks.enabled(ReceiveHook::Update) {
            for (update, status) in updates.iter().zip(&mut statuses) {
                if status.is_none()
                    && !hooks.run(
                        ReceiveHook::Update,
                        ReceiveHookCall {
                            input: &[],
                            args: &[
                                &update.edit.name,
                                update.old.to_string().as_bytes(),
                                update.new.to_string().as_bytes(),
                            ],
                            push_options: None,
                            quarantine: hook_objects.as_deref(),
                        },
                    )?
                {
                    *status = Some("hook declined");
                }
            }
        }
    }
    if reject_atomic(&mut statuses) {
        return Ok(statuses);
    }
    let mut stage = staged;
    let mut install = || {
        if let Some((staged, hash)) = stage.as_ref() {
            staged.install(*hash)?;
            stage = None;
        }
        failpoint("transport.push-before-refs")?;
        Ok(())
    };
    if caps.atomic && checkout.is_none() {
        let mut edits: Vec<_> = updates.iter().map(|update| update.edit.clone()).collect();
        edits.sort_by(|a, b| a.name.cmp(&b.name));
        if repo.publish_server_atomic_refs(&edits, install).is_err() {
            statuses.fill(Some("atomic ref transaction failed"));
        }
    } else {
        for (index, (update, status)) in updates.iter().zip(&mut statuses).enumerate() {
            if status.is_some() {
                continue;
            }
            let result = if checkout == Some(index) {
                install().and_then(|()| {
                    repo.checkout_received_branch(&update.edit.name, update.old, update.new)?;
                    Ok(())
                })
            } else {
                repo.publish_transport_refs(std::slice::from_ref(&update.edit), true, &mut install)
            };
            if result.is_err() {
                *status = Some("ref update failed");
            }
        }
    }
    if statuses.iter().any(Option::is_none) {
        failpoint("transport.receive-after-publish")?;
    }
    if let Some(hooks) = hooks
        && hooks.enabled(ReceiveHook::PostReceive)
        && statuses.iter().any(Option::is_none)
    {
        let input = hook_lines(
            updates
                .iter()
                .zip(&statuses)
                .filter_map(|(update, status)| status.is_none().then_some(update)),
        );
        let _ = hooks.run(
            ReceiveHook::PostReceive,
            ReceiveHookCall {
                input: &input,
                args: &[],
                push_options,
                quarantine: None,
            },
        );
    }
    Ok(statuses)
}

fn hook_lines<'a>(updates: impl Iterator<Item = &'a Update>) -> Vec<u8> {
    let mut input = Vec::new();
    for update in updates {
        input.extend_from_slice(format!("{} {} ", update.old, update.new).as_bytes());
        input.extend_from_slice(&update.edit.name);
        input.push(b'\n');
    }
    input
}

fn report(
    out: &mut impl Write,
    caps: Capabilities,
    updates: &[Update],
    unpack_error: Option<&[u8]>,
    statuses: &[Option<&str>],
) -> Result<(), Error> {
    if caps.report {
        let mut response = Vec::new();
        pktline::append(
            &mut response,
            &[b"unpack ", unpack_error.unwrap_or(b"ok"), b"\n"].concat(),
        )?;
        for (update, status) in updates.iter().zip(statuses) {
            let mut record = [
                if status.is_some() { b"ng " } else { b"ok " },
                &update.edit.name[..],
            ]
            .concat();
            if let Some(reason) = status {
                record.push(b' ');
                record.extend_from_slice(reason.as_bytes());
            }
            record.push(b'\n');
            pktline::append(&mut response, &record)?;
        }
        response.extend_from_slice(b"0000");
        if caps.sideband {
            sideband(out, 1, &response, packet_line_limit())?;
        } else {
            out.write_all(&response)?;
        }
    }
    if caps.sideband {
        finish(out)?;
    }
    out.flush()?;
    Ok(())
}
