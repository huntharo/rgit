use crate::support::Result;

pub fn tar_member<'a>(mut tar: &'a [u8], name: &[u8]) -> Result<&'a [u8]> {
    while let Some((header, body)) = tar.split_at_checked(512) {
        if header.iter().all(|&byte| byte == 0) {
            break;
        }
        let size = std::str::from_utf8(&header[124..136])?.trim_matches(['\0', ' ']);
        let size = usize::from_str_radix(size, 8)?;
        let path = header[..100].split(|&byte| byte == 0).next();
        if path == Some(name) && header[156] == b'0' {
            return body
                .get(..size)
                .ok_or_else(|| "truncated tar member".into());
        }
        tar = body
            .get(size.div_ceil(512) * 512..)
            .ok_or("truncated tar archive")?;
    }
    Err(format!("missing tar member {}", String::from_utf8_lossy(name)).into())
}
