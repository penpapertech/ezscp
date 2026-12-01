use crate::remote::Entry;
use std::path::Path;

pub fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

pub fn format_time(secs: Option<i64>) -> String {
    use chrono::TimeZone;
    secs.and_then(|s| chrono::Local.timestamp_opt(s, 0).single())
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

pub fn format_perms(perms: Option<u32>, is_dir: bool, is_link: bool) -> String {
    let Some(p) = perms else {
        return String::new();
    };
    let mut s = String::with_capacity(10);
    s.push(if is_link { 'l' } else if is_dir { 'd' } else { '-' });
    for shift in [6, 3, 0] {
        let bits = (p >> shift) & 7;
        s.push(if bits & 4 != 0 { 'r' } else { '-' });
        s.push(if bits & 2 != 0 { 'w' } else { '-' });
        s.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    s
}

/// On Windows the empty path is a pseudo-root that lists the drives.
pub fn list_local(path: &str) -> std::io::Result<Vec<Entry>> {
    if path.is_empty() && cfg!(windows) {
        return Ok((b'A'..=b'Z')
            .map(|c| format!("{}:\\", c as char))
            .filter(|d| Path::new(d).exists())
            .map(|name| Entry { name, is_dir: true, is_link: false, size: 0, mtime: None, perms: None })
            .collect());
    }
    let mut out = Vec::new();
    for e in std::fs::read_dir(path)? {
        let Ok(e) = e else { continue };
        let name = e.file_name().to_string_lossy().into_owned();
        let is_link = e.file_type().map(|t| t.is_symlink()).unwrap_or(false);
        // Follow links so linked directories can be entered; fall back to the
        // link itself when it is dangling.
        let md = std::fs::metadata(e.path()).or_else(|_| e.metadata());
        let (is_dir, size, mtime, perms) = match &md {
            Ok(md) => (
                md.is_dir(),
                md.len(),
                md.modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64),
                unix_mode(md),
            ),
            Err(_) => (false, 0, None, None),
        };
        out.push(Entry { name, is_dir, is_link, size, mtime, perms });
    }
    Ok(out)
}

#[cfg(unix)]
fn unix_mode(md: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(md.permissions().mode())
}

#[cfg(not(unix))]
fn unix_mode(_: &std::fs::Metadata) -> Option<u32> {
    None
}

pub fn local_parent(path: &str) -> Option<String> {
    match Path::new(path).parent() {
        Some(p) if !p.as_os_str().is_empty() => Some(p.to_string_lossy().into_owned()),
        _ if cfg!(windows) && !path.is_empty() => Some(String::new()),
        _ => None,
    }
}

pub fn local_join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        return name.to_string();
    }
    Path::new(dir).join(name).to_string_lossy().into_owned()
}

/// A name the user typed for a new folder / rename target.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\\')
}

/// Path as a string, without the Windows verbatim prefix that canonicalize() adds.
pub fn clean_local(p: std::path::PathBuf) -> String {
    let s = p.to_string_lossy().into_owned();
    s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
}
