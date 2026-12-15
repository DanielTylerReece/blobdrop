//! Blob names, container names, links and download headers.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

/// Characters left as-is in a URL path segment (RFC 3986 unreserved).
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Eight random base62 characters: the folder that keeps links unguessable.
pub fn random_folder() -> String {
    let mut out = String::with_capacity(8);
    let mut buf = [0u8; 16];
    while out.len() < 8 {
        getrandom::fill(&mut buf).expect("OS random source");
        // 248 = 4 * 62: rejecting bytes above it keeps the choice unbiased.
        for b in buf.iter().copied().filter(|b| *b < 248) {
            if out.len() == 8 {
                break;
            }
            out.push(BASE62[(b % 62) as usize] as char);
        }
    }
    out
}

/// A local file name made safe for a blob name: no path separators, no control characters.
pub fn clean_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        "file".to_string()
    } else {
        trimmed.to_string()
    }
}

/// `<folder>/<name>` when a random folder is used, otherwise just the name.
pub fn blob_name(file_name: &str, folder: Option<&str>) -> String {
    let name = clean_file_name(file_name);
    match folder {
        Some(f) => format!("{f}/{name}"),
        None => name,
    }
}

/// "report.pdf" -> "report (1).pdf", "report (2).pdf"... until `taken` says no.
pub fn dedupe(name: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    let (dir, file) = match name.rfind('/') {
        Some(i) => (&name[..=i], &name[i + 1..]),
        None => ("", name),
    };
    let (stem, ext) = match file.rfind('.') {
        Some(i) if i > 0 => (&file[..i], &file[i..]),
        _ => (file, ""),
    };
    (1u32..)
        .map(|n| format!("{dir}{stem} ({n}){ext}"))
        .find(|c| !taken(c))
        .expect("an unused name exists")
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ContainerNameError {
    #[error("Use 3 to 63 characters.")]
    Length,
    #[error("Use only lowercase letters, numbers and hyphens.")]
    Characters,
    #[error("Start and end with a letter or number.")]
    Edges,
    #[error("Hyphens can't be next to each other.")]
    DoubleHyphen,
}

/// Azure container naming rules.
pub fn validate_container_name(name: &str) -> Result<(), ContainerNameError> {
    if !(3..=63).contains(&name.len()) {
        return Err(ContainerNameError::Length);
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(ContainerNameError::Characters);
    }
    if name.starts_with('-') || name.ends_with('-') {
        return Err(ContainerNameError::Edges);
    }
    if name.contains("--") {
        return Err(ContainerNameError::DoubleHyphen);
    }
    Ok(())
}

/// Public link: each path segment percent-encoded, `/` kept between them.
pub fn public_url(account: &str, container: &str, blob: &str) -> String {
    let path: Vec<String> = blob
        .split('/')
        .map(|s| utf8_percent_encode(s, SEGMENT).to_string())
        .collect();
    format!(
        "https://{account}.blob.core.windows.net/{container}/{}",
        path.join("/")
    )
}

/// `Content-Disposition` that makes browsers save the file under its own name (RFC 6266).
pub fn attachment_disposition(file_name: &str) -> String {
    let ascii: String = file_name
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = utf8_percent_encode(file_name, SEGMENT);
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

pub fn content_type(file_name: &str) -> String {
    mime_guess::from_path(file_name)
        .first_or_octet_stream()
        .essence_str()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_folder_is_8_base62_and_varies() {
        let a = random_folder();
        assert_eq!(a.len(), 8);
        assert!(a.bytes().all(|b| BASE62.contains(&b)));
        assert_ne!(a, random_folder());
    }

    #[test]
    fn file_names_lose_separators_and_controls() {
        assert_eq!(clean_file_name("a/b\\c\td.txt"), "a_b_c_d.txt");
        assert_eq!(clean_file_name("trail. . "), "trail");
        assert_eq!(clean_file_name("..."), "file");
        assert_eq!(blob_name("x.iso", Some("q7Rk2mXa")), "q7Rk2mXa/x.iso");
        assert_eq!(blob_name("x.iso", None), "x.iso");
    }

    #[test]
    fn dedupe_numbers_before_the_extension() {
        let taken = ["r.pdf", "r (1).pdf", "f/n", "f/.env"];
        let t = |s: &str| taken.contains(&s);
        assert_eq!(dedupe("new.pdf", t), "new.pdf");
        assert_eq!(dedupe("r.pdf", t), "r (2).pdf");
        assert_eq!(dedupe("f/n", t), "f/n (1)");
        assert_eq!(dedupe("f/.env", t), "f/.env (1)");
    }

    #[test]
    fn container_names_follow_azure_rules() {
        use ContainerNameError::*;
        assert_eq!(validate_container_name("drop"), Ok(()));
        assert_eq!(validate_container_name("a-1-b"), Ok(()));
        assert_eq!(validate_container_name("ab"), Err(Length));
        assert_eq!(validate_container_name(&"a".repeat(64)), Err(Length));
        assert_eq!(validate_container_name("Drop"), Err(Characters));
        assert_eq!(validate_container_name("blobdrop - hot"), Err(Characters));
        assert_eq!(validate_container_name("-ab"), Err(Edges));
        assert_eq!(validate_container_name("a--b"), Err(DoubleHyphen));
    }

    #[test]
    fn urls_encode_segments_but_keep_slashes() {
        assert_eq!(
            public_url("acct", "drop", "q7/Q4 Report #1.pdf"),
            "https://acct.blob.core.windows.net/drop/q7/Q4%20Report%20%231.pdf"
        );
        assert_eq!(
            public_url("a", "c", "é.txt"),
            "https://a.blob.core.windows.net/c/%C3%A9.txt"
        );
    }

    #[test]
    fn disposition_has_ascii_fallback_and_utf8_name() {
        assert_eq!(
            attachment_disposition("Résumé \"v2\".pdf"),
            "attachment; filename=\"R_sum_ _v2_.pdf\"; filename*=UTF-8''R%C3%A9sum%C3%A9%20%22v2%22.pdf"
        );
    }

    #[test]
    fn content_types_by_extension() {
        assert_eq!(content_type("a.pdf"), "application/pdf");
        assert_eq!(content_type("a.unknownext"), "application/octet-stream");
    }
}
