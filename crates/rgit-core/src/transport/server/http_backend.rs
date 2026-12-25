//! Native Smart HTTP CGI backend (`rgit http-backend`).
//!
//! Serves stateless Smart HTTP (`git-upload-pack` / `git-receive-pack`) and
//! safe read-only dumb-HTTP endpoints (`HEAD` and `info/refs`) over native
//! `rgit` services without invoking C Git or a shell.

use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use rgit_kernel::path::validate_component;
use zlib_rs::{Inflate, InflateFlush, Status};

use super::{
    Error, Protocol, ReceiveHooks, ServiceMode, finish, line, open, receive_pack, upload_pack, wire,
};
use crate::{Repository, fsx::Kind, write::failpoint};

const NO_CACHE_HEADERS: &[u8] = b"Expires: Fri, 01 Jan 1980 00:00:00 GMT\r\n\
Pragma: no-cache\r\n\
Cache-Control: no-cache, max-age=0, must-revalidate\r\n";

/// Default upper bound on CGI request body bytes (matches wire pack ceiling).
pub const DEFAULT_MAX_REQUEST_BYTES: u64 = wire::MAX_PACK as u64;

/// CGI environment inputs parsed by `http_backend`.
#[derive(Clone, Debug)]
pub struct HttpBackendEnv {
    pub request_method: Option<Vec<u8>>,
    pub project_root: Option<PathBuf>,
    pub export_all: bool,
    pub path_info: Option<Vec<u8>>,
    pub query_string: Option<Vec<u8>>,
    pub content_type: Option<Vec<u8>>,
    pub content_length: Option<Vec<u8>>,
    pub git_protocol: Option<Vec<u8>>,
    pub http_git_protocol: Option<Vec<u8>>,
    pub remote_user: Option<Vec<u8>>,
    pub http_content_encoding: Option<Vec<u8>>,
    pub git_namespace: Option<Vec<u8>>,
    pub max_request_bytes: u64,
}

impl Default for HttpBackendEnv {
    fn default() -> Self {
        Self {
            request_method: None,
            project_root: None,
            export_all: false,
            path_info: None,
            query_string: None,
            content_type: None,
            content_length: None,
            git_protocol: None,
            http_git_protocol: None,
            remote_user: None,
            http_content_encoding: None,
            git_namespace: None,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
        }
    }
}

/// Outcome of handling one CGI request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpBackendResponse {
    pub status: u16,
    pub diagnostic: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Method {
    Get,
    Head,
    Post,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Route {
    InfoRefs,
    UploadPack,
    ReceivePack,
    Head,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ContentEncoding {
    Identity,
    Gzip,
}

/// Serve one CGI request from `env` and `input`, writing CGI headers and body
/// to `output`.
///
/// The `make_hooks` callback is invoked only when a `git-receive-pack` POST
/// has been authorized against an anchored, exported repository, allowing the
/// CLI to attach its audited receiver hook launcher while keeping `rgit-core`
/// subprocess-free.
pub fn http_backend<H, F>(
    env: &HttpBackendEnv,
    input: &mut impl Read,
    output: &mut impl Write,
    make_hooks: F,
) -> Result<HttpBackendResponse, Error>
where
    H: ReceiveHooks,
    F: FnOnce(&Repository) -> Result<Option<H>, Error>,
{
    let Some(raw_method) = env.request_method.as_deref().filter(|m| !m.is_empty()) else {
        return Err(Error::Protocol("No REQUEST_METHOD from server"));
    };
    if env
        .git_namespace
        .as_deref()
        .is_some_and(|value| !value.is_empty())
    {
        return write_status(
            output,
            500,
            "Internal Server Error",
            None,
            Some("server namespaces are unsupported".into()),
        );
    }
    let method = match raw_method {
        b"GET" => Method::Get,
        b"HEAD" => Method::Head,
        b"POST" => Method::Post,
        _ => {
            return write_status(
                output,
                400,
                "Bad Request",
                None,
                Some("Unsupported HTTP method".into()),
            );
        }
    };
    let Some(project_root) = env.project_root.as_deref() else {
        return write_status(
            output,
            500,
            "Internal Server Error",
            None,
            Some("fatal: No GIT_PROJECT_ROOT from server".into()),
        );
    };
    if project_root.as_os_str().is_empty()
        || project_root.as_os_str().as_encoded_bytes().contains(&0)
    {
        return write_status(
            output,
            500,
            "Internal Server Error",
            None,
            Some("fatal: Invalid GIT_PROJECT_ROOT from server".into()),
        );
    }
    let canonical_root = match fs::canonicalize(project_root) {
        Ok(path) if path.is_dir() => path,
        _ => {
            return write_status(
                output,
                500,
                "Internal Server Error",
                None,
                Some("fatal: GIT_PROJECT_ROOT is not a directory".into()),
            );
        }
    };

    let Some(path_info) = env.path_info.as_deref().filter(|p| !p.is_empty()) else {
        return write_status(
            output,
            404,
            "Not Found",
            None,
            Some("Missing PATH_INFO".into()),
        );
    };
    let (repo_components, route) = match parse_path_info(path_info) {
        Ok(parsed) => parsed,
        Err(PathRejection::InvalidPath) => {
            return write_status(
                output,
                400,
                "Bad Request",
                None,
                Some("Invalid or aliased PATH_INFO".into()),
            );
        }
        Err(PathRejection::NotFound) => {
            return write_status(output, 404, "Not Found", None, None);
        }
    };

    match (route, method) {
        (Route::InfoRefs | Route::Head, Method::Get | Method::Head)
        | (Route::UploadPack | Route::ReceivePack, Method::Post) => {}
        _ => {
            return write_status(output, 400, "Bad Request", None, None);
        }
    }

    let repo = match open_anchored_repo(&canonical_root, &repo_components) {
        Ok(repo) => repo,
        Err(RepoLookupError::Forbidden(msg)) => {
            return write_status(output, 403, "Forbidden", None, Some(msg.into()));
        }
        Err(RepoLookupError::NotFound(msg)) => {
            return write_status(output, 404, "Not Found", None, Some(msg.into()));
        }
        Err(RepoLookupError::Internal(err)) => return Err(err),
    };

    if !is_exported(&repo, env.export_all)? {
        return write_status(
            output,
            404,
            "Not Found",
            None,
            Some("Repository not exported".into()),
        );
    }

    let protocol = negotiate_protocol(env);
    let include_body = method != Method::Head;
    match route {
        Route::InfoRefs => handle_info_refs(&repo, env, protocol, include_body, output, make_hooks),
        Route::Head => handle_head(&repo, include_body, output),
        Route::UploadPack => handle_post_service(
            &repo,
            env,
            protocol,
            PostService::UploadPack,
            input,
            output,
            None::<&H>,
        ),
        Route::ReceivePack => {
            if !receive_pack_enabled(&repo, env)? {
                return write_status(
                    output,
                    403,
                    "Forbidden",
                    None,
                    Some("Service not enabled: 'receive-pack'".into()),
                );
            }
            if !content_type_matches(
                env.content_type.as_deref(),
                b"application/x-git-receive-pack-request",
            ) {
                let received = String::from_utf8_lossy(env.content_type.as_deref().unwrap_or(b""));
                let body = format!(
                    "Expected POST with Content-Type 'application/x-git-receive-pack-request', but received '{received}' instead.\n"
                );
                return write_status(
                    output,
                    415,
                    "Unsupported Media Type",
                    Some(body.as_bytes()),
                    None,
                );
            }
            let hooks = make_hooks(&repo)?;
            handle_post_service(
                &repo,
                env,
                protocol,
                PostService::ReceivePack,
                input,
                output,
                hooks.as_ref(),
            )
        }
    }
}

#[derive(Clone, Copy)]
enum PostService {
    UploadPack,
    ReceivePack,
}

fn handle_info_refs<H, F>(
    repo: &Repository,
    env: &HttpBackendEnv,
    protocol: Protocol,
    include_body: bool,
    output: &mut impl Write,
    make_hooks: F,
) -> Result<HttpBackendResponse, Error>
where
    H: ReceiveHooks,
    F: FnOnce(&Repository) -> Result<Option<H>, Error>,
{
    let service = parse_service_param(env.query_string.as_deref().unwrap_or_default());
    match service.as_deref() {
        Some(b"git-upload-pack") => {
            if !upload_pack_enabled(repo)? {
                return write_status(
                    output,
                    403,
                    "Forbidden",
                    None,
                    Some("Service not enabled: 'upload-pack'".into()),
                );
            }
            failpoint("transport.http-backend-before-service")?;
            let mut body = Vec::new();
            if protocol != Protocol::V2 {
                line(&mut body, b"# service=git-upload-pack\n")?;
                finish(&mut body)?;
            }
            let mut empty = io::empty();
            upload_pack(
                repo,
                protocol,
                ServiceMode::Advertise,
                &mut empty,
                &mut body,
            )?;
            output.write_all(NO_CACHE_HEADERS)?;
            output
                .write_all(b"Content-Type: application/x-git-upload-pack-advertisement\r\n\r\n")?;
            if include_body {
                output.write_all(&body)?;
            }
            output.flush()?;
            Ok(HttpBackendResponse {
                status: 200,
                diagnostic: None,
            })
        }
        Some(b"git-receive-pack") => {
            if !receive_pack_enabled(repo, env)? {
                return write_status(
                    output,
                    403,
                    "Forbidden",
                    None,
                    Some("Service not enabled: 'receive-pack'".into()),
                );
            }
            failpoint("transport.http-backend-before-service")?;
            let hooks = make_hooks(repo)?;
            let hooks_ref: Option<&dyn ReceiveHooks> =
                hooks.as_ref().map(|h| h as &dyn ReceiveHooks);
            let mut body = Vec::new();
            line(&mut body, b"# service=git-receive-pack\n")?;
            finish(&mut body)?;
            let mut empty = io::empty();
            receive_pack(
                repo,
                protocol,
                ServiceMode::Advertise,
                hooks_ref,
                &mut empty,
                &mut body,
            )?;
            output.write_all(NO_CACHE_HEADERS)?;
            output
                .write_all(b"Content-Type: application/x-git-receive-pack-advertisement\r\n\r\n")?;
            if include_body {
                output.write_all(&body)?;
            }
            output.flush()?;
            Ok(HttpBackendResponse {
                status: 200,
                diagnostic: None,
            })
        }
        Some(other) => {
            let name = String::from_utf8_lossy(other);
            write_status(
                output,
                403,
                "Forbidden",
                None,
                Some(format!("Unsupported service: '{name}'")),
            )
        }
        None => {
            if !getanyfile_enabled(repo)? {
                return write_status(
                    output,
                    403,
                    "Forbidden",
                    None,
                    Some("Service not enabled: 'getanyfile'".into()),
                );
            }
            let body = super::super::server_info::format_info_refs(repo)?;
            output.write_all(NO_CACHE_HEADERS)?;
            write!(
                output,
                "Content-Length: {}\r\nContent-Type: text/plain\r\n\r\n",
                body.len()
            )?;
            if include_body {
                output.write_all(&body)?;
            }
            output.flush()?;
            Ok(HttpBackendResponse {
                status: 200,
                diagnostic: None,
            })
        }
    }
}

fn handle_head(
    repo: &Repository,
    include_body: bool,
    output: &mut impl Write,
) -> Result<HttpBackendResponse, Error> {
    if !getanyfile_enabled(repo)? {
        return write_status(
            output,
            403,
            "Forbidden",
            None,
            Some("Service not enabled: 'getanyfile'".into()),
        );
    }
    let (symref, oid) = repo.inner.head_reference()?;
    let mut body = Vec::new();
    if let Some(target) = symref {
        body.extend_from_slice(b"ref: ");
        body.extend_from_slice(&target);
        body.push(b'\n');
    } else if let Some(id) = oid {
        body.extend_from_slice(crate::ObjectId::from(id).to_string().as_bytes());
        body.push(b'\n');
    } else {
        return write_status(output, 404, "Not Found", None, None);
    }
    write!(
        output,
        "Content-Length: {}\r\nContent-Type: text/plain\r\n\r\n",
        body.len()
    )?;
    if include_body {
        output.write_all(&body)?;
    }
    output.flush()?;
    Ok(HttpBackendResponse {
        status: 200,
        diagnostic: None,
    })
}

fn handle_post_service<H: ReceiveHooks>(
    repo: &Repository,
    env: &HttpBackendEnv,
    protocol: Protocol,
    service: PostService,
    input: &mut impl Read,
    output: &mut impl Write,
    hooks: Option<&H>,
) -> Result<HttpBackendResponse, Error> {
    let (expected_ct, result_ct) = match service {
        PostService::UploadPack => {
            if !upload_pack_enabled(repo)? {
                return write_status(
                    output,
                    403,
                    "Forbidden",
                    None,
                    Some("Service not enabled: 'upload-pack'".into()),
                );
            }
            (
                b"application/x-git-upload-pack-request".as_slice(),
                b"application/x-git-upload-pack-result".as_slice(),
            )
        }
        PostService::ReceivePack => (
            b"application/x-git-receive-pack-request".as_slice(),
            b"application/x-git-receive-pack-result".as_slice(),
        ),
    };
    if !content_type_matches(env.content_type.as_deref(), expected_ct) {
        let received = String::from_utf8_lossy(env.content_type.as_deref().unwrap_or(b""));
        let expected = String::from_utf8_lossy(expected_ct);
        let body = format!(
            "Expected POST with Content-Type '{expected}', but received '{received}' instead.\n"
        );
        return write_status(
            output,
            415,
            "Unsupported Media Type",
            Some(body.as_bytes()),
            None,
        );
    }
    let encoding = match parse_content_encoding(env.http_content_encoding.as_deref()) {
        Ok(encoding) => encoding,
        Err(()) => {
            return write_status(
                output,
                415,
                "Unsupported Media Type",
                Some(b"Unsupported Content-Encoding\n"),
                Some("Unsupported HTTP Content-Encoding".into()),
            );
        }
    };
    let declared_len = match parse_content_length(env.content_length.as_deref()) {
        Ok(Some(len)) if len > env.max_request_bytes => {
            return write_status(
                output,
                413,
                "Payload Too Large",
                None,
                Some("Request body exceeds maximum size".into()),
            );
        }
        Ok(len) => len,
        Err(()) => {
            return write_status(
                output,
                400,
                "Bad Request",
                None,
                Some("Invalid Content-Length header".into()),
            );
        }
    };

    failpoint("transport.http-backend-before-service")?;

    let decoded_gzip;
    let mut framed_input: Box<dyn Read + '_> = match encoding {
        ContentEncoding::Identity => match declared_len {
            Some(len) => Box::new(input.take(len)),
            None => Box::new(BoundedReader::new(input, env.max_request_bytes)),
        },
        ContentEncoding::Gzip => {
            let mut raw = Vec::new();
            let read_result = match declared_len {
                Some(len) => input.take(len).read_to_end(&mut raw),
                None => BoundedReader::new(input, env.max_request_bytes).read_to_end(&mut raw),
            };
            if let Err(err) = read_result {
                if err.kind() == io::ErrorKind::InvalidData {
                    return write_status(
                        output,
                        413,
                        "Payload Too Large",
                        None,
                        Some("Request body exceeds maximum size".into()),
                    );
                }
                return Err(err.into());
            }
            decoded_gzip = match inflate_gzip_bounded(&raw, env.max_request_bytes) {
                Ok(bytes) => bytes,
                Err(GzipError::LimitExceeded) => {
                    return write_status(
                        output,
                        413,
                        "Payload Too Large",
                        None,
                        Some("Decompressed gzip body exceeds maximum size".into()),
                    );
                }
                Err(GzipError::Invalid) => {
                    return write_status(
                        output,
                        400,
                        "Bad Request",
                        None,
                        Some("Malformed gzip request body".into()),
                    );
                }
            };
            Box::new(io::Cursor::new(decoded_gzip))
        }
    };

    output.write_all(NO_CACHE_HEADERS)?;
    output.write_all(b"Content-Type: ")?;
    output.write_all(result_ct)?;
    output.write_all(b"\r\n\r\n")?;
    output.flush()?;

    match service {
        PostService::UploadPack => {
            upload_pack(
                repo,
                protocol,
                ServiceMode::Stateless,
                &mut framed_input,
                output,
            )?;
        }
        PostService::ReceivePack => {
            let hooks_ref: Option<&dyn ReceiveHooks> = hooks.map(|h| h as &dyn ReceiveHooks);
            receive_pack(
                repo,
                protocol,
                ServiceMode::Stateless,
                hooks_ref,
                &mut framed_input,
                output,
            )?;
        }
    }
    output.flush()?;
    Ok(HttpBackendResponse {
        status: 200,
        diagnostic: None,
    })
}

fn write_status(
    output: &mut impl Write,
    status: u16,
    reason: &str,
    body: Option<&[u8]>,
    diagnostic: Option<String>,
) -> Result<HttpBackendResponse, Error> {
    write!(output, "Status: {status} {reason}\r\n")?;
    output.write_all(NO_CACHE_HEADERS)?;
    output.write_all(b"\r\n")?;
    if let Some(body) = body {
        output.write_all(body)?;
    }
    output.flush()?;
    Ok(HttpBackendResponse { status, diagnostic })
}

fn negotiate_protocol(env: &HttpBackendEnv) -> Protocol {
    if let Some(value) = env
        .http_git_protocol
        .as_deref()
        .filter(|v| !v.is_empty())
        .or_else(|| env.git_protocol.as_deref().filter(|v| !v.is_empty()))
    {
        Protocol::negotiate(value)
    } else {
        Protocol::V0
    }
}

fn upload_pack_enabled(repo: &Repository) -> Result<bool, Error> {
    Ok(repo.config_bool("http.uploadpack")?.unwrap_or(true))
}

fn getanyfile_enabled(repo: &Repository) -> Result<bool, Error> {
    Ok(repo.config_bool("http.getanyfile")?.unwrap_or(true))
}

fn receive_pack_enabled(repo: &Repository, env: &HttpBackendEnv) -> Result<bool, Error> {
    match repo.config_bool("http.receivepack")? {
        Some(value) => Ok(value),
        None => Ok(env
            .remote_user
            .as_deref()
            .is_some_and(|user| !user.is_empty())),
    }
}

fn is_exported(repo: &Repository, export_all: bool) -> Result<bool, Error> {
    if export_all {
        return Ok(true);
    }
    Ok(repo
        .inner
        .git_anchor()
        .lstat(b"git-daemon-export-ok")?
        .is_some_and(|meta| matches!(meta.kind, Kind::File { .. })))
}

enum PathRejection {
    InvalidPath,
    NotFound,
}

fn parse_path_info(path_info: &[u8]) -> Result<(Vec<Vec<u8>>, Route), PathRejection> {
    if !path_info.starts_with(b"/")
        || path_info.len() > 8192
        || path_info
            .iter()
            .any(|&b| b == 0 || b == b'\\' || b.is_ascii_control())
    {
        return Err(PathRejection::InvalidPath);
    }
    let trimmed = &path_info[1..];
    let raw_parts: Vec<&[u8]> = trimmed.split(|&b| b == b'/').collect();
    if raw_parts.is_empty() {
        return Err(PathRejection::NotFound);
    }
    for part in &raw_parts {
        if part.is_empty() || *part == b"." || *part == b".." || validate_component(part).is_err() {
            return Err(PathRejection::InvalidPath);
        }
    }
    let (repo_parts, route) = match raw_parts.as_slice() {
        [prefix @ .., b"info", b"refs"] if !prefix.is_empty() => (prefix, Route::InfoRefs),
        [prefix @ .., b"git-upload-pack"] if !prefix.is_empty() => (prefix, Route::UploadPack),
        [prefix @ .., b"git-receive-pack"] if !prefix.is_empty() => (prefix, Route::ReceivePack),
        [prefix @ .., b"HEAD"] if !prefix.is_empty() => (prefix, Route::Head),
        _ => return Err(PathRejection::NotFound),
    };
    Ok((
        repo_parts.iter().map(|part| (*part).to_vec()).collect(),
        route,
    ))
}

enum RepoLookupError {
    NotFound(&'static str),
    Forbidden(&'static str),
    Internal(Error),
}

fn open_anchored_repo(
    canonical_root: &Path,
    components: &[Vec<u8>],
) -> Result<Repository, RepoLookupError> {
    let mut direct = canonical_root.to_path_buf();
    for part in components {
        direct.push(bytes_to_os_str(part).ok_or(RepoLookupError::Forbidden("invalid path bytes"))?);
    }
    let try_open = |candidate: &Path| -> Result<Repository, RepoLookupError> {
        let meta = match fs::symlink_metadata(candidate) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(RepoLookupError::NotFound("Not a git repository"));
            }
            Err(err) => return Err(RepoLookupError::Internal(err.into())),
        };
        let _ = meta;
        let canonical = match fs::canonicalize(candidate) {
            Ok(path) => path,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(RepoLookupError::NotFound("Not a git repository"));
            }
            Err(err) => return Err(RepoLookupError::Internal(err.into())),
        };
        if !canonical.starts_with(canonical_root) {
            return Err(RepoLookupError::Forbidden(
                "Repository path escapes GIT_PROJECT_ROOT",
            ));
        }
        let repo = match open(&canonical) {
            Ok(repo) => repo,
            Err(err) if super::may_try_git_suffix(&err) => {
                return Err(RepoLookupError::NotFound("Not a git repository"));
            }
            Err(err) => return Err(RepoLookupError::Internal(err)),
        };
        // Re-verify both git_dir and common_dir remain anchored inside
        // GIT_PROJECT_ROOT so a symlinked `.git` inside a non-bare repo
        // cannot escape.
        let git_dir = fs::canonicalize(repo.inner.git_dir())
            .map_err(|err| RepoLookupError::Internal(err.into()))?;
        let common_dir = fs::canonicalize(repo.inner.common_dir())
            .map_err(|err| RepoLookupError::Internal(err.into()))?;
        if !git_dir.starts_with(canonical_root) || !common_dir.starts_with(canonical_root) {
            return Err(RepoLookupError::Forbidden(
                "Repository git directory escapes GIT_PROJECT_ROOT",
            ));
        }
        Ok(repo)
    };

    match try_open(&direct) {
        Ok(repo) => Ok(repo),
        Err(RepoLookupError::NotFound(_))
            if !components
                .last()
                .is_some_and(|last| last.ends_with(b".git")) =>
        {
            let mut with_git = direct.into_os_string();
            with_git.push(".git");
            try_open(Path::new(&with_git))
        }
        Err(other) => Err(other),
    }
}

fn bytes_to_os_str(bytes: &[u8]) -> Option<&std::ffi::OsStr> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(std::ffi::OsStr::new)
    }
}

fn parse_service_param(query: &[u8]) -> Option<Vec<u8>> {
    for pair in query.split(|&b| b == b'&') {
        if let Some(value) = pair.strip_prefix(b"service=") {
            return Some(percent_decode_query_value(value));
        }
    }
    None
}

fn percent_decode_query_value(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let (Some(hi), Some(lo)) = (hex_val(raw[i + 1]), hex_val(raw[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn content_type_matches(actual: Option<&[u8]>, expected: &[u8]) -> bool {
    let Some(actual) = actual else {
        return false;
    };
    let media_type = actual.split(|&b| b == b';').next().unwrap_or(actual);
    trim_ascii_ws(media_type).eq_ignore_ascii_case(expected)
}

fn parse_content_encoding(raw: Option<&[u8]>) -> Result<ContentEncoding, ()> {
    let Some(raw) = raw else {
        return Ok(ContentEncoding::Identity);
    };
    let trimmed = trim_ascii_ws(raw);
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(b"identity") {
        Ok(ContentEncoding::Identity)
    } else if trimmed.eq_ignore_ascii_case(b"gzip") || trimmed.eq_ignore_ascii_case(b"x-gzip") {
        Ok(ContentEncoding::Gzip)
    } else {
        Err(())
    }
}

fn parse_content_length(raw: Option<&[u8]>) -> Result<Option<u64>, ()> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    if !raw.iter().all(u8::is_ascii_digit) {
        return Err(());
    }
    std::str::from_utf8(raw)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Some)
        .ok_or(())
}

fn trim_ascii_ws(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

struct BoundedReader<'a, R: ?Sized> {
    inner: &'a mut R,
    remaining: u64,
}

impl<'a, R: Read + ?Sized> BoundedReader<'a, R> {
    fn new(inner: &'a mut R, limit: u64) -> Self {
        Self {
            inner,
            remaining: limit,
        }
    }
}

impl<R: Read + ?Sized> Read for BoundedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut extra = [0u8; 1];
            if self.inner.read(&mut extra)? != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP request body exceeds maximum size",
                ));
            }
            return Ok(0);
        }
        let cap = (buf.len() as u64).min(self.remaining) as usize;
        let n = self.inner.read(&mut buf[..cap])?;
        self.remaining -= n as u64;
        Ok(n)
    }
}

enum GzipError {
    Invalid,
    LimitExceeded,
}

/// Bounded RFC 1952 gzip decoder verifying header, CRC32, and ISIZE.
fn inflate_gzip_bounded(input: &[u8], limit: u64) -> Result<Vec<u8>, GzipError> {
    if input.len() < 18 || input[0] != 0x1f || input[1] != 0x8b || input[2] != 8 {
        return Err(GzipError::Invalid);
    }
    let flags = input[3];
    if flags & 0xe0 != 0 {
        return Err(GzipError::Invalid);
    }
    let mut pos = 10usize;
    if flags & 0x04 != 0 {
        let len = u16::from_le_bytes(
            input
                .get(pos..pos + 2)
                .ok_or(GzipError::Invalid)?
                .try_into()
                .map_err(|_| GzipError::Invalid)?,
        ) as usize;
        pos = pos.checked_add(2 + len).ok_or(GzipError::Invalid)?;
    }
    if flags & 0x08 != 0 {
        let nul = input
            .get(pos..)
            .ok_or(GzipError::Invalid)?
            .iter()
            .position(|&b| b == 0)
            .ok_or(GzipError::Invalid)?;
        pos = pos.checked_add(nul + 1).ok_or(GzipError::Invalid)?;
    }
    if flags & 0x10 != 0 {
        let nul = input
            .get(pos..)
            .ok_or(GzipError::Invalid)?
            .iter()
            .position(|&b| b == 0)
            .ok_or(GzipError::Invalid)?;
        pos = pos.checked_add(nul + 1).ok_or(GzipError::Invalid)?;
    }
    if flags & 0x02 != 0 {
        pos = pos.checked_add(2).ok_or(GzipError::Invalid)?;
    }
    if pos + 8 > input.len() {
        return Err(GzipError::Invalid);
    }
    let mut inflate = Inflate::new(false, 15);
    let mut out = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let deflate_end = input.len() - 8;
    loop {
        let before_in = inflate.total_in();
        let before_out = inflate.total_out();
        let status = inflate
            .decompress(&input[pos..deflate_end], &mut chunk, InflateFlush::NoFlush)
            .map_err(|_| GzipError::Invalid)?;
        let consumed = (inflate.total_in() - before_in) as usize;
        let produced = (inflate.total_out() - before_out) as usize;
        pos += consumed;
        if (out.len() as u64).saturating_add(produced as u64) > limit {
            return Err(GzipError::LimitExceeded);
        }
        out.extend_from_slice(&chunk[..produced]);
        match status {
            Status::StreamEnd => break,
            Status::Ok | Status::BufError => {
                if consumed == 0 && produced == 0 {
                    return Err(GzipError::Invalid);
                }
            }
        }
    }
    if pos != deflate_end {
        return Err(GzipError::Invalid);
    }
    let expected_crc = u32::from_le_bytes(
        input[pos..pos + 4]
            .try_into()
            .map_err(|_| GzipError::Invalid)?,
    );
    let expected_size = u32::from_le_bytes(
        input[pos + 4..pos + 8]
            .try_into()
            .map_err(|_| GzipError::Invalid)?,
    );
    if crc32fast::hash(&out) != expected_crc || (out.len() as u32) != expected_size {
        return Err(GzipError::Invalid);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BStr, ObjectId,
        write::{self, CommitRequest, InitOptions, Signature},
    };
    use rgit_kernel::pktline;
    use zlib_rs::{Deflate, DeflateFlush};

    struct NoHooks;
    impl ReceiveHooks for NoHooks {
        fn enabled(&self, _: super::super::ReceiveHook) -> bool {
            false
        }
        fn run(
            &self,
            _: super::super::ReceiveHook,
            _: super::super::ReceiveHookCall<'_>,
        ) -> io::Result<bool> {
            Ok(true)
        }
    }

    fn no_hooks(_: &Repository) -> Result<Option<NoHooks>, Error> {
        Ok(None)
    }

    fn gzip_compress(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];
        let mut def = Deflate::new(6, false, 15);
        let mut buf = vec![0u8; data.len() + 64];
        let _ = def.compress(data, &mut buf, DeflateFlush::Finish);
        out.extend_from_slice(&buf[..def.total_out() as usize]);
        out.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out
    }

    fn setup_project(dir: &Path) -> Result<(PathBuf, ObjectId), Box<dyn std::error::Error>> {
        let project = dir.join("srv");
        fs::create_dir_all(&project)?;
        let repo_path = project.join("repo.git");
        let work = write::init(&dir.join("work"), &InitOptions::default())?;
        fs::write(dir.join("work/hello.txt"), b"hello cgi\n")?;
        work.add(&[BStr::new(b"hello.txt")])?;
        let sig = Signature {
            name: b"CgiTest".to_vec(),
            email: b"cgi@example.invalid".to_vec(),
            seconds: 1_700_000_000,
            offset_minutes: 0,
        };
        let tip = work
            .commit(&CommitRequest {
                message: b"seed\n".to_vec(),
                author: sig.clone(),
                committer: sig,
                allow_empty: false,
            })?
            .id;
        crate::transport::clone(
            dir.join("work").as_os_str().as_encoded_bytes(),
            &repo_path,
            true,
            false,
            &crate::transport::Options::default(),
        )?;
        Ok((project, tip))
    }

    #[test]
    fn http_backend_path_traversal_and_header_validation_corpus()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (project, _tip) = setup_project(dir.path())?;

        // Missing REQUEST_METHOD fails closed before emitting output.
        let mut out = Vec::new();
        assert!(
            http_backend(
                &HttpBackendEnv::default(),
                &mut io::empty(),
                &mut out,
                no_hooks
            )
            .is_err()
        );
        assert!(out.is_empty());

        // Path traversal, NUL, backslash, double slash, and dot-segments are all refused.
        for bad_path in [
            b"/../repo.git/HEAD".as_slice(),
            b"/repo.git/../repo.git/HEAD",
            b"/./repo.git/HEAD",
            b"//repo.git/HEAD",
            b"/repo.git/HEAD\0evil",
            b"/repo.git\\HEAD",
            b"repo.git/HEAD",
            b"/repo.git/config",
            b"/repo.git/objects/info/alternates",
            b"/repo.git/hooks/pre-receive",
        ] {
            let env = HttpBackendEnv {
                request_method: Some(b"GET".to_vec()),
                project_root: Some(project.clone()),
                export_all: true,
                path_info: Some(bad_path.to_vec()),
                ..HttpBackendEnv::default()
            };
            let mut resp_bytes = Vec::new();
            let resp = http_backend(&env, &mut io::empty(), &mut resp_bytes, no_hooks)?;
            assert!(
                resp.status == 400 || resp.status == 404,
                "path {:?} got status {}",
                bad_path.escape_ascii(),
                resp.status
            );
            assert!(!resp_bytes.windows(4).any(|w| w == b"ref:"));
        }

        // Unsupported HTTP method -> 400.
        let mut out = Vec::new();
        let resp = http_backend(
            &HttpBackendEnv {
                request_method: Some(b"PUT".to_vec()),
                project_root: Some(project.clone()),
                export_all: true,
                path_info: Some(b"/repo.git/HEAD".to_vec()),
                ..HttpBackendEnv::default()
            },
            &mut io::empty(),
            &mut out,
            no_hooks,
        )?;
        assert_eq!(resp.status, 400);

        // Wrong method on smart endpoints -> 400.
        let mut out = Vec::new();
        let resp = http_backend(
            &HttpBackendEnv {
                request_method: Some(b"GET".to_vec()),
                project_root: Some(project),
                export_all: true,
                path_info: Some(b"/repo.git/git-upload-pack".to_vec()),
                ..HttpBackendEnv::default()
            },
            &mut io::empty(),
            &mut out,
            no_hooks,
        )?;
        assert_eq!(resp.status, 400);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn http_backend_refuses_symlink_escape_outside_project_root()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let (project, _tip) = setup_project(dir.path())?;
        let outside = dir.path().join("outside.git");
        write::init(
            &outside,
            &InitOptions {
                bare: true,
                ..InitOptions::default()
            },
        )?;
        fs::write(outside.join("git-daemon-export-ok"), b"")?;
        symlink(&outside, project.join("escape.git"))?;

        let env = HttpBackendEnv {
            request_method: Some(b"GET".to_vec()),
            project_root: Some(project),
            export_all: true,
            path_info: Some(b"/escape.git/HEAD".to_vec()),
            ..HttpBackendEnv::default()
        };
        let mut out = Vec::new();
        let resp = http_backend(&env, &mut io::empty(), &mut out, no_hooks)?;
        assert_eq!(resp.status, 403);
        assert!(!out.windows(4).any(|w| w == b"ref:"));
        Ok(())
    }

    #[test]
    fn http_backend_export_ok_and_service_policy_and_encoding_checks()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (project, tip) = setup_project(dir.path())?;

        // Without GIT_HTTP_EXPORT_ALL or git-daemon-export-ok -> 404.
        let mut out = Vec::new();
        let resp = http_backend(
            &HttpBackendEnv {
                request_method: Some(b"GET".to_vec()),
                project_root: Some(project.clone()),
                export_all: false,
                path_info: Some(b"/repo.git/info/refs".to_vec()),
                query_string: Some(b"service=git-upload-pack".to_vec()),
                ..HttpBackendEnv::default()
            },
            &mut io::empty(),
            &mut out,
            no_hooks,
        )?;
        assert_eq!(resp.status, 404);

        // Creating git-daemon-export-ok allows export without GIT_HTTP_EXPORT_ALL.
        fs::write(project.join("repo.git/git-daemon-export-ok"), b"")?;
        let mut out = Vec::new();
        let resp = http_backend(
            &HttpBackendEnv {
                request_method: Some(b"GET".to_vec()),
                project_root: Some(project.clone()),
                export_all: false,
                path_info: Some(b"/repo.git/info/refs".to_vec()),
                query_string: Some(b"service=git-upload-pack".to_vec()),
                http_git_protocol: Some(b"version=2".to_vec()),
                ..HttpBackendEnv::default()
            },
            &mut io::empty(),
            &mut out,
            no_hooks,
        )?;
        assert_eq!(resp.status, 200);
        assert!(String::from_utf8_lossy(&out).contains("version 2\n"));

        // Anonymous receive-pack denied by default (403); authenticated REMOTE_USER allowed (200).
        let mut out = Vec::new();
        let resp = http_backend(
            &HttpBackendEnv {
                request_method: Some(b"GET".to_vec()),
                project_root: Some(project.clone()),
                export_all: true,
                path_info: Some(b"/repo.git/info/refs".to_vec()),
                query_string: Some(b"service=git-receive-pack".to_vec()),
                ..HttpBackendEnv::default()
            },
            &mut io::empty(),
            &mut out,
            no_hooks,
        )?;
        assert_eq!(resp.status, 403);

        let mut out = Vec::new();
        let resp = http_backend(
            &HttpBackendEnv {
                request_method: Some(b"GET".to_vec()),
                project_root: Some(project.clone()),
                export_all: true,
                path_info: Some(b"/repo.git/info/refs".to_vec()),
                query_string: Some(b"service=git-receive-pack".to_vec()),
                remote_user: Some(b"alice".to_vec()),
                ..HttpBackendEnv::default()
            },
            &mut io::empty(),
            &mut out,
            no_hooks,
        )?;
        assert_eq!(resp.status, 200);
        assert!(String::from_utf8_lossy(&out).contains("# service=git-receive-pack\n"));

        // Unsupported Content-Encoding rejected with 415.
        let mut out = Vec::new();
        let resp = http_backend(
            &HttpBackendEnv {
                request_method: Some(b"POST".to_vec()),
                project_root: Some(project.clone()),
                export_all: true,
                path_info: Some(b"/repo.git/git-upload-pack".to_vec()),
                content_type: Some(b"application/x-git-upload-pack-request".to_vec()),
                http_content_encoding: Some(b"br".to_vec()),
                ..HttpBackendEnv::default()
            },
            &mut io::empty(),
            &mut out,
            no_hooks,
        )?;
        assert_eq!(resp.status, 415);

        // Gzipped POST body works cleanly and oversized gzip / Content-Length returns 413.
        let mut body = Vec::new();
        pktline::append(&mut body, b"command=ls-refs\n").map_err(Error::from)?;
        body.extend_from_slice(b"0001");
        pktline::append(&mut body, b"symrefs\n").map_err(Error::from)?;
        body.extend_from_slice(b"0000");
        let gz = gzip_compress(&body);
        let mut out = Vec::new();
        let resp = http_backend(
            &HttpBackendEnv {
                request_method: Some(b"POST".to_vec()),
                project_root: Some(project.clone()),
                export_all: true,
                path_info: Some(b"/repo.git/git-upload-pack".to_vec()),
                content_type: Some(b"application/x-git-upload-pack-request".to_vec()),
                content_length: Some(gz.len().to_string().into_bytes()),
                http_git_protocol: Some(b"version=2".to_vec()),
                http_content_encoding: Some(b"gzip".to_vec()),
                ..HttpBackendEnv::default()
            },
            &mut gz.as_slice(),
            &mut out,
            no_hooks,
        )?;
        assert_eq!(resp.status, 200);
        assert!(String::from_utf8_lossy(&out).contains(&tip.to_string()));

        // Oversized Content-Length -> 413.
        let mut out = Vec::new();
        let resp = http_backend(
            &HttpBackendEnv {
                request_method: Some(b"POST".to_vec()),
                project_root: Some(project.clone()),
                export_all: true,
                path_info: Some(b"/repo.git/git-upload-pack".to_vec()),
                content_type: Some(b"application/x-git-upload-pack-request".to_vec()),
                content_length: Some(b"1024".to_vec()),
                max_request_bytes: 16,
                ..HttpBackendEnv::default()
            },
            &mut io::empty(),
            &mut out,
            no_hooks,
        )?;
        assert_eq!(resp.status, 413);

        // Safe dumb-HTTP GET HEAD and GET info/refs (without service=).
        let mut head_out = Vec::new();
        let resp = http_backend(
            &HttpBackendEnv {
                request_method: Some(b"GET".to_vec()),
                project_root: Some(project.clone()),
                export_all: true,
                path_info: Some(b"/repo.git/HEAD".to_vec()),
                ..HttpBackendEnv::default()
            },
            &mut io::empty(),
            &mut head_out,
            no_hooks,
        )?;
        assert_eq!(resp.status, 200);
        assert!(String::from_utf8_lossy(&head_out).contains("ref: refs/heads/"));

        let mut dumb_refs = Vec::new();
        let resp = http_backend(
            &HttpBackendEnv {
                request_method: Some(b"GET".to_vec()),
                project_root: Some(project),
                export_all: true,
                path_info: Some(b"/repo.git/info/refs".to_vec()),
                ..HttpBackendEnv::default()
            },
            &mut io::empty(),
            &mut dumb_refs,
            no_hooks,
        )?;
        assert_eq!(resp.status, 200);
        assert!(String::from_utf8_lossy(&dumb_refs).contains(&format!("{tip}\trefs/heads/")));
        Ok(())
    }

    #[test]
    fn http_backend_receive_pack_discovery_with_hooks_and_head_omits_body_and_large_gzip()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (project, _tip) = setup_project(dir.path())?;
        // Install a pre-receive hook file inside the bare repo.
        let hooks_dir = project.join("repo.git/hooks");
        fs::create_dir_all(&hooks_dir)?;
        fs::write(hooks_dir.join("pre-receive"), b"#!/bin/sh\nexit 0\n")?;

        // 1. GET /info/refs?service=git-receive-pack succeeds when make_hooks supplies a ReceiveHooks impl.
        let mut out = Vec::new();
        let resp = http_backend(
            &HttpBackendEnv {
                request_method: Some(b"GET".to_vec()),
                project_root: Some(project.clone()),
                export_all: true,
                path_info: Some(b"/repo.git/info/refs".to_vec()),
                query_string: Some(b"service=git-receive-pack".to_vec()),
                remote_user: Some(b"alice".to_vec()),
                ..HttpBackendEnv::default()
            },
            &mut io::empty(),
            &mut out,
            |_| Ok(Some(NoHooks)),
        )?;
        assert_eq!(resp.status, 200);
        assert!(String::from_utf8_lossy(&out).contains("# service=git-receive-pack\n"));

        // 2. HEAD requests return headers (with Content-Length where applicable) and an empty body.
        for (path, query) in [
            (b"/repo.git/HEAD".as_slice(), b"".as_slice()),
            (b"/repo.git/info/refs".as_slice(), b"".as_slice()),
            (
                b"/repo.git/info/refs".as_slice(),
                b"service=git-upload-pack".as_slice(),
            ),
        ] {
            let mut head_out = Vec::new();
            let resp = http_backend(
                &HttpBackendEnv {
                    request_method: Some(b"HEAD".to_vec()),
                    project_root: Some(project.clone()),
                    export_all: true,
                    path_info: Some(path.to_vec()),
                    query_string: Some(query.to_vec()),
                    ..HttpBackendEnv::default()
                },
                &mut io::empty(),
                &mut head_out,
                |_| Ok(Some(NoHooks)),
            )?;
            assert_eq!(resp.status, 200);
            let sep = head_out
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or("missing header terminator")?;
            assert!(
                head_out[sep + 4..].is_empty(),
                "HEAD response for {:?} must not include body",
                path.escape_ascii()
            );
            if query.is_empty() {
                assert!(
                    String::from_utf8_lossy(&head_out[..sep]).contains("Content-Length: "),
                    "HEAD response must still advertise Content-Length"
                );
            }
        }

        // 3. Highly compressible gzip payload whose trailing deflate bytes expand well past 16 KiB.
        let large_payload = vec![b'A'; 64 * 1024];
        let large_gz = gzip_compress(&large_payload);
        assert!(large_gz.len() < 1024, "expected high compression ratio");
        let decoded = inflate_gzip_bounded(&large_gz, 128 * 1024)
            .map_err(|_| "large compressible gzip must decode cleanly")?;
        assert_eq!(decoded, large_payload);
        // Zip-bomb exceeding limit is still rejected cleanly.
        assert!(matches!(
            inflate_gzip_bounded(&large_gz, 32 * 1024),
            Err(GzipError::LimitExceeded)
        ));
        Ok(())
    }
}
