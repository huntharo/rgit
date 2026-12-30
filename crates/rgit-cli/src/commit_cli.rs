//! Commit porcelain. Resolve message sources, authorship and cleanup before
//! passing the selection to the existing commit transaction.
use crate::{
    Result, external_git, identity_with_stack, native_path, os_bytes, parse_date, status_cli,
    stripspace, without_crud,
};
use clap::Args;
use rgit_core::{BStr, Repository, store::config_stack::Setting, trailers, write::Signature};
use std::{
    ffi::{OsStr, OsString},
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Args)]
#[group(skip)]
pub(crate) struct Input {
    #[command(flatten)]
    source: Box<Source>,
    #[command(flatten)]
    meta: InputMeta,
}

#[derive(Args)]
#[group(skip)]
struct InputMeta {
    #[arg(long, conflicts_with = "reset_author")]
    author: Option<OsString>,
    #[arg(long)]
    reset_author: bool,
    #[arg(long)]
    date: Option<String>,
    #[arg(short = 's', long, overrides_with = "no_signoff")]
    signoff: bool,
    #[arg(long, overrides_with = "signoff")]
    no_signoff: bool,
    #[arg(long)]
    trailer: Vec<OsString>,
    #[arg(short='v',long,action=clap::ArgAction::Count, overrides_with="no_verbose")]
    verbose: u8,
    #[arg(long, overrides_with = "verbose")]
    no_verbose: bool,
    #[arg(long)]
    cleanup: Option<String>,
    #[arg(long, overrides_with = "no_allow_empty_message")]
    allow_empty_message: bool,
    #[arg(long, overrides_with = "allow_empty_message")]
    no_allow_empty_message: bool,
}

#[derive(Args)]
#[group(skip)]
struct Source {
    #[arg(short = 'F', long, conflicts_with_all = ["messages","fixup"])]
    file: Option<PathBuf>,
    #[arg(long, conflicts_with_all = ["messages","file","fixup","reedit_message"])]
    reuse_message: Option<OsString>,
    #[arg(short = 'c', long, conflicts_with_all = ["messages","file","fixup"])]
    reedit_message: Option<OsString>,
    #[arg(short = 't', long)]
    template: Option<PathBuf>,
    #[arg(short = 'e', long, overrides_with = "no_edit")]
    edit: bool,
    #[arg(long, overrides_with = "edit")]
    no_edit: bool,
    #[arg(long, overrides_with = "no_status")]
    status: bool,
    #[arg(long, overrides_with = "status")]
    no_status: bool,
}

pub(crate) struct Context<'a> {
    pub repo: &'a Repository,
    pub directory: &'a Path,
    pub settings: &'a [Setting],
    pub overrides: &'a [OsString],
    pub no_advice: bool,
    pub amend: bool,
    pub committer: &'a Signature,
    pub now: i64,
}

pub(crate) struct Prepared {
    pub author: Option<Signature>,
    pub message: Option<Vec<u8>>,
}

impl Context<'_> {
    fn author(&self, input: &Input, reused: Option<Signature>) -> Result<Option<Signature>> {
        let meta = &input.meta;
        if meta.reset_author && !self.amend && reused.is_none() {
            return Err("--reset-author requires -C, -c or --amend".into());
        }
        let mut author = if !meta.reset_author
            && let Some(author) = reused
        {
            author
        } else if self.amend && !meta.reset_author {
            if meta.author.is_none() && meta.date.is_none() {
                return Ok(None);
            }
            self.repo.commit_source(BStr::new(b"HEAD"))?.0
        } else {
            identity_with_stack(self.repo, "AUTHOR", self.now, self.settings)?
        };
        if let Some(value) = &meta.author {
            let bytes: &[u8] = os_bytes(value)?.as_ref();
            let bytes = bytes
                .trim_ascii()
                .strip_suffix(b">")
                .ok_or("expected --author='Name <email>'")?;
            let split = bytes
                .iter()
                .rposition(|b| *b == b'<')
                .ok_or("expected --author='Name <email>'")?;
            author.name = without_crud(&bytes[..split]);
            author.email = without_crud(&bytes[split + 1..]);
        }
        if let Some(date) = &meta.date {
            (author.seconds, author.offset_minutes) =
                parse_date(date).ok_or_else(|| format!("invalid date format: {date}"))?;
        }
        Ok(Some(author))
    }

    fn read(&self, path: &Path) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        let limit = trailers::INPUT_LIMIT as u64 + 1;
        if path == Path::new("-") {
            crate::runner::stdin().take(limit).read_to_end(&mut data)?;
        } else {
            std::fs::File::open(self.directory.join(path))?
                .take(limit)
                .read_to_end(&mut data)?;
        }
        if data.len() > trailers::INPUT_LIMIT {
            return Err("commit message exceeds byte limit".into());
        }
        Ok(data)
    }

    pub fn prepare(
        &self,
        input: &Input,
        messages: &[OsString],
        fixup: Option<&OsStr>,
        squash: Option<&OsStr>,
    ) -> Result<Option<Prepared>> {
        let source = &input.source;
        let meta = &input.meta;
        let configured = |key| external_git::setting(self.settings, b"commit", None, key);
        let value = |key| configured(key).and_then(|s| s.entry.value.as_deref());
        let reuse = source
            .reuse_message
            .as_ref()
            .or(source.reedit_message.as_ref());
        let (reused, mut raw) = if let Some(name) = reuse {
            let (author, message) = self.repo.commit_source(os_bytes(name)?)?;
            (Some(author), message)
        } else if let Some(file) = &source.file {
            (None, self.read(file)?)
        } else {
            let mut raw = Vec::new();
            for part in messages {
                if !raw.is_empty() {
                    raw.push(b'\n');
                }
                raw.extend_from_slice(os_bytes(part)?);
                if !raw.ends_with(b"\n") {
                    raw.push(b'\n');
                }
            }
            (None, raw)
        };
        let author = self.author(input, reused)?;
        let implicit = messages.is_empty()
            && source.file.is_none()
            && reuse.is_none()
            && fixup.is_none()
            && squash.is_none();
        let replacement = fixup.is_some_and(|v| {
            let name = v.as_encoded_bytes();
            name.starts_with(b"amend:") || name.starts_with(b"reword:")
        });
        let mut edit = source.edit
            || (!source.no_edit && (implicit || replacement || source.reedit_message.is_some()));
        let mut template = None;
        if let Some(target) = fixup.or(squash) {
            if squash == reuse.map(OsString::as_os_str) && squash.is_some() {
                raw.splice(..0, b"squash! ".iter().copied());
            } else {
                raw = self
                    .repo
                    .commit_marker_message(os_bytes(target)?, squash.is_some(), &raw)?;
            }
        } else if implicit {
            if self.amend {
                if !edit
                    && !(meta.signoff && !meta.no_signoff)
                    && meta.trailer.is_empty()
                    && meta.cleanup.is_none()
                    && value(b"cleanup").is_none()
                {
                    return Ok(Some(Prepared {
                        author,
                        message: None,
                    }));
                }
                raw = self.repo.commit_message(BStr::new(b"HEAD"))?;
            } else if let Some(message) = self.repo.integration_merge_message()? {
                raw = message;
                edit = source.edit;
            } else if let Some(message) = self.repo.squash_message()? {
                raw = message;
            } else if edit
                && let Some(file) = source
                    .template
                    .clone()
                    .or(value(b"template").map(native_path).transpose()?)
            {
                raw = self.read(&file)?;
                template = Some(raw.clone());
            }
        }
        let config = trailers::Config::load(Some(self.repo), self.directory, self.overrides)?;
        let comment = config.comment();
        let mode = meta
            .cleanup
            .as_ref()
            .map(|s| s.as_bytes())
            .or(value(b"cleanup"))
            .unwrap_or(b"default");
        let strip = match mode {
            b"default" => edit,
            b"strip" => true,
            b"whitespace" | b"verbatim" | b"scissors" => false,
            _ => return Err("invalid commit cleanup mode".into()),
        };
        let scissors = [
            comment,
            b" ------------------------ >8 ------------------------",
        ]
        .concat();
        let clean = |data: &[u8]| {
            if mode == b"verbatim" {
                return data.to_vec();
            }
            let mut kept = Vec::new();
            for line in data.split_inclusive(|b| *b == b'\n') {
                if edit && mode == b"scissors" && line.trim_ascii_end() == scissors {
                    break;
                }
                if !strip || !line.starts_with(comment) {
                    kept.extend_from_slice(line);
                }
            }
            stripspace(&kept)
        };
        if meta.signoff && !meta.no_signoff {
            raw = trailers::signoff(&raw, self.committer);
        }
        if !meta.trailer.is_empty() {
            let mut options = trailers::Options::default();
            for item in &meta.trailer {
                options.additions.push(trailers::Addition {
                    input: os_bytes(item)?.to_vec(),
                    rule: Default::default(),
                });
            }
            raw = trailers::interpret(&raw, &options, &config)?;
        }
        if edit {
            let status = source.status
                || !source.no_status
                    && configured(b"status")
                        .map(|s| s.entry.boolean())
                        .transpose()?
                        .unwrap_or(true);
            let verbose = if meta.no_verbose || !status {
                0
            } else if meta.verbose > 0 {
                meta.verbose
            } else if let Some(setting) = configured(b"verbose") {
                match value(b"verbose")
                    .and_then(|v| std::str::from_utf8(v).ok()?.parse::<u8>().ok())
                {
                    Some(n) => n,
                    None => u8::from(setting.entry.boolean()?),
                }
            } else {
                0
            };
            if status {
                let mut report = Vec::new();
                status_cli::run(
                    Default::default(),
                    self.repo,
                    self.directory,
                    self.overrides,
                    self.no_advice,
                    &mut report,
                )?;
                if !raw.is_empty() && !raw.ends_with(b"\n") {
                    raw.push(b'\n');
                }
                raw.push(b'\n');
                if mode == b"scissors" {
                    raw.extend_from_slice(&scissors);
                    raw.push(b'\n');
                }
                for line in report.split_inclusive(|b| *b == b'\n') {
                    raw.extend_from_slice(comment);
                    if !line.starts_with(b"\n") {
                        raw.push(b' ');
                    }
                    raw.extend_from_slice(line);
                }
            }
            if verbose > 0 {
                if mode != b"scissors" {
                    raw.extend_from_slice(&scissors);
                    raw.push(b'\n');
                }
                raw.extend(self.repo.diff_patch(true)?);
                if verbose > 1 {
                    raw.extend(self.repo.diff_patch(false)?);
                }
            }
            raw = external_git::edit(self.repo, self.settings, &raw, false)?;
            // The verbose diff is editor context even with verbatim cleanup.
            if verbose > 0 {
                let kept = raw
                    .split_inclusive(|&b| b == b'\n')
                    .take_while(|line| line.trim_ascii_end() != scissors)
                    .map(<[u8]>::len)
                    .sum();
                raw.truncate(kept);
            }
        }
        let message = clean(&raw);
        if !(meta.allow_empty_message && !meta.no_allow_empty_message) {
            let empty = if mode == b"verbatim" {
                message.is_empty()
            } else {
                message
                    .split(|b| *b == b'\n')
                    .all(|line| line.trim_ascii().is_empty() || line.starts_with(b"Signed-off-by:"))
            };
            if empty {
                diagnostic!("Aborting commit due to empty commit message.");
                return Ok(None);
            }
            if template.is_some_and(|text| clean(&text) == message) {
                diagnostic!("Aborting commit; you did not edit the message.");
                return Ok(None);
            }
        }
        Ok(Some(Prepared {
            author,
            message: Some(message),
        }))
    }
}
