//! Windows / cloud naming rules and conflict-copy naming.

use chrono::{DateTime, Local};

const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];
const FORBIDDEN_CHARS: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NameIssue {
    #[error("empty name")]
    Empty,
    #[error("contains forbidden character '{0}'")]
    ForbiddenChar(char),
    #[error("reserved device name")]
    Reserved,
    #[error("ends with a dot or space")]
    TrailingDotOrSpace,
    #[error("contains control characters")]
    Control,
}

/// Validate a single path component for Windows (and therefore OneDrive).
pub fn validate_name(name: &str) -> Result<(), NameIssue> {
    if name.is_empty() {
        return Err(NameIssue::Empty);
    }
    if let Some(c) = name.chars().find(|c| FORBIDDEN_CHARS.contains(c)) {
        return Err(NameIssue::ForbiddenChar(c));
    }
    if name.chars().any(|c| (c as u32) < 0x20) {
        return Err(NameIssue::Control);
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err(NameIssue::TrailingDotOrSpace);
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        return Err(NameIssue::Reserved);
    }
    Ok(())
}

/// Make a remote name usable locally by replacing forbidden characters with
/// visually similar full-width ones. Returns the name unchanged if already valid.
pub fn sanitize_for_windows(name: &str) -> String {
    if validate_name(name).is_ok() {
        return name.to_owned();
    }
    let mut out: String = name
        .chars()
        .map(|c| match c {
            '<' => '＜',
            '>' => '＞',
            ':' => '：',
            '"' => '＂',
            '/' => '／',
            '\\' => '＼',
            '|' => '｜',
            '?' => '？',
            '*' => '＊',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    while out.ends_with('.') || out.ends_with(' ') {
        out.pop();
        out.push('_');
    }
    if out.is_empty() {
        out.push('_');
    }
    if validate_name(&out) == Err(NameIssue::Reserved) {
        out.insert(0, '_');
    }
    out
}

/// Longest file name the local filesystem takes, in [`name_len`] units.
const MAX_NAME: usize = 255;

/// Name length as the local filesystem counts it (UTF-16 units on Windows, bytes
/// elsewhere).
fn name_len(s: &str) -> usize {
    if cfg!(windows) {
        s.encode_utf16().count()
    } else {
        s.len()
    }
}

/// Split into stem and extension (with its dot). A leading dot isn't an extension.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    }
}

/// `<stem><suffix><ext>`, shortening the stem so the whole fits a file name.
fn with_suffix(name: &str, suffix: &str) -> String {
    let (mut stem, mut ext) = split_ext(name);
    // An absurdly long "extension" is just part of a title with a dot in it.
    if name_len(ext) > 32 {
        (stem, ext) = (name, "");
    }
    let room = MAX_NAME.saturating_sub(name_len(suffix) + name_len(ext));
    while name_len(stem) > room {
        let mut cut = stem.chars();
        cut.next_back();
        stem = cut.as_str();
    }
    format!("{stem}{suffix}{ext}")
}

/// Make a remote name usable on this machine: a valid Windows name on Windows; elsewhere
/// only what no Unix filesystem takes is replaced.
pub fn local_name(name: &str) -> String {
    let out = if cfg!(windows) {
        sanitize_for_windows(name)
    } else {
        sanitize_for_unix(name)
    };
    if name_len(&out) > MAX_NAME {
        with_suffix(&out, "…")
    } else {
        out
    }
}

/// Equal for two names that can't both be in a folder on this machine. Case never tells
/// them apart, even where the filesystem would.
pub fn name_key(name: &str) -> String {
    let lower = name.to_lowercase();
    // `é` can be one character or two, which macOS takes for the same.
    #[cfg(target_os = "macos")]
    let lower = unicode_normalization::UnicodeNormalization::nfc(lower.as_str()).collect();
    lower
}

/// `\\` is legal on Unix, but would read as a separator anywhere else.
fn sanitize_for_unix(name: &str) -> String {
    match name {
        "" => "_".into(),
        "." => "_.".into(),
        ".." => "_..".into(),
        _ => name
            .chars()
            .map(|c| match c {
                '/' => '／',
                '\\' => '＼',
                c if (c as u32) < 0x20 => '_',
                c => c,
            })
            .collect(),
    }
}

/// Local name for one of several cloud siblings that would share `name`: tagged with a
/// piece of the item's id, so it is the same on every sync.
pub fn duplicate_name(name: &str, id: &str) -> String {
    let id: Vec<char> = id.chars().filter(char::is_ascii_alphanumeric).collect();
    let tag: String = id[id.len().saturating_sub(8)..].iter().collect();
    with_suffix(name, &format!(" ({tag})"))
}

/// `report.docx` -> `report (conflict HOSTNAME 2026-11-15 1634).docx`.
pub fn conflict_name(name: &str, machine: &str, at: DateTime<Local>) -> String {
    let tag = format!("conflict {} {}", machine, at.format("%Y-%m-%d %H%M%S"));
    with_suffix(name, &format!(" ({tag})"))
}

/// Files that are transient by nature (editor/Office temp files) and should never be
/// uploaded even when not explicitly ignored.
pub fn is_transient_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("~$")
        || lower.starts_with(".~lock.")
        || lower.ends_with(".tmp")
        || lower.ends_with(".crdownload")
        || lower.ends_with(".partial")
        || lower.ends_with(".holo-tmp")
        || lower == "thumbs.db"
        || lower == "desktop.ini"
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn validates_windows_rules() {
        assert!(validate_name("ok.txt").is_ok());
        assert_eq!(validate_name("a:b"), Err(NameIssue::ForbiddenChar(':')));
        assert_eq!(validate_name("CON.txt"), Err(NameIssue::Reserved));
        assert_eq!(validate_name("trail."), Err(NameIssue::TrailingDotOrSpace));
        assert!(validate_name("CONSOLE.txt").is_ok());
    }

    #[test]
    fn sanitizes() {
        assert_eq!(sanitize_for_windows("a:b?.txt"), "a：b？.txt");
        assert_eq!(sanitize_for_windows("nul"), "_nul");
        assert_eq!(sanitize_for_windows("x."), "x_");
    }

    #[test]
    fn unix_names_only_lose_separators() {
        assert_eq!(sanitize_for_unix("10:30 a?.txt"), "10:30 a?.txt");
        assert_eq!(sanitize_for_unix(r"a/b\c"), "a／b＼c");
        assert_eq!(sanitize_for_unix(".."), "_..");
    }

    #[test]
    fn long_names_fit_and_keep_extension() {
        let long = format!("{}.pdf", "é".repeat(400));
        let n = local_name(&long);
        assert!(name_len(&n) <= MAX_NAME && n.ends_with("….pdf"), "{n}");
        let d = duplicate_name(&n, "1AbCdEfGhIjKl");
        assert!(
            name_len(&d) <= MAX_NAME && d.ends_with(" (EfGhIjKl).pdf"),
            "{d}"
        );
        assert_eq!(duplicate_name("a.txt", "x-1"), "a (x1).txt");
    }

    #[test]
    fn conflict_names_keep_extension() {
        let at = Local.with_ymd_and_hms(2026, 11, 15, 16, 34, 5).unwrap();
        assert_eq!(
            conflict_name("r.docx", "PC", at),
            "r (conflict PC 2026-11-15 163405).docx"
        );
        assert_eq!(
            conflict_name(".env", "PC", at),
            ".env (conflict PC 2026-11-15 163405)"
        );
        assert_eq!(
            conflict_name("Makefile", "PC", at),
            "Makefile (conflict PC 2026-11-15 163405)"
        );
    }
}
