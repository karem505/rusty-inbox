//! Exporting mail: pure helpers for `.eml` / `.mbox` / `.zip` output (the engine fetches the bytes).
//!
//! Design from the review of PR #14 (@karkraeg): every header value is stripped of control
//! characters and RFC 2047 encoded, bodies of rebuilt messages are base64, mbox bodies use the
//! mboxrd `>From ` escaping, and files are written to a `.part` file that is renamed when complete.

use crate::store::MessageRow;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};

/// Result of an export: where it went, how many messages, and how many of them could not be
/// fetched from the server and were rebuilt from the local copy (no attachments, no original headers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exported {
    pub path: PathBuf,
    pub messages: usize,
    pub rebuilt: usize,
}

/// A header value that cannot break out of its line: control characters (CR, LF, NUL…) become
/// spaces, and anything non-ASCII is encoded as RFC 2047 `=?utf-8?B?…?=` words.
pub fn header_value(v: &str) -> String {
    let clean: String = v.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let clean = clean.trim();
    if clean.is_ascii() {
        return clean.to_string();
    }
    let mut words: Vec<String> = vec![];
    let mut chunk = String::new();
    for c in clean.chars() {
        // 45 bytes of text become 60 base64 characters; with the delimiters the word stays under 75
        if chunk.len() + c.len_utf8() > 45 {
            words.push(encoded_word(&chunk));
            chunk.clear();
        }
        chunk.push(c);
    }
    if !chunk.is_empty() {
        words.push(encoded_word(&chunk));
    }
    words.join("\r\n ")
}

fn encoded_word(s: &str) -> String {
    format!("=?utf-8?B?{}?=", base64::engine::general_purpose::STANDARD.encode(s))
}

/// An address that is safe inside `<...>`: no controls, spaces, angle brackets or quotes.
fn addr(a: &str) -> String {
    a.chars().filter(|c| !c.is_control() && !c.is_whitespace() && !matches!(c, '<' | '>' | '"' | ',')).collect()
}

fn display_name(n: &str) -> String {
    let v = header_value(n);
    // only a name that really needed encoding is written as encoded words; an ASCII name that
    // merely looks like one (`=?x <a@b>`) is quoted like any other
    if n.is_ascii() {
        format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        v
    }
}

fn recipients(v: &serde_json::Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    let address = addr(x.get("mailbox").or_else(|| x.get("address")).and_then(|s| s.as_str())?);
                    if address.is_empty() {
                        return None;
                    }
                    match x.get("name").and_then(|s| s.as_str()).filter(|s| !s.trim().is_empty()) {
                        Some(n) => Some(format!("{} <{address}>", display_name(n))),
                        None => Some(format!("<{address}>")),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A valid RFC 822 message built from the local copy (used when the server cannot supply the
/// original). Attachments are not included.
pub fn synthesize_eml(m: &MessageRow) -> Vec<u8> {
    let mut h = String::new();
    if let Some(mid) = m.message_id.as_deref().map(addr).filter(|s| !s.is_empty()) {
        let mid = mid.trim_matches(|c| c == '<' || c == '>');
        h.push_str(&format!("Message-ID: <{mid}>\r\n"));
    }
    let date = DateTime::<Utc>::from_timestamp_millis(m.date_ms).unwrap_or_default();
    h.push_str(&format!("Date: {}\r\n", date.to_rfc2822()));
    match m.from_name.as_deref().filter(|n| !n.trim().is_empty()) {
        Some(n) => h.push_str(&format!("From: {} <{}>\r\n", display_name(n), addr(&m.from_addr))),
        None => h.push_str(&format!("From: <{}>\r\n", addr(&m.from_addr))),
    }
    for (name, list) in [("To", &m.to), ("Cc", &m.cc), ("Reply-To", &m.reply_to)] {
        let r = recipients(list);
        if !r.is_empty() {
            h.push_str(&format!("{name}: {}\r\n", r.join(", ")));
        }
    }
    h.push_str(&format!("Subject: {}\r\n", header_value(&m.subject)));
    h.push_str("MIME-Version: 1.0\r\n");
    let (ctype, body) = match (&m.body_html, &m.body_text) {
        (Some(html), _) if !html.is_empty() => ("text/html", html.as_str()),
        (_, Some(t)) if !t.is_empty() => ("text/plain", t.as_str()),
        _ => ("text/plain", m.preview.as_str()),
    };
    h.push_str(&format!("Content-Type: {ctype}; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n"));
    let b64 = base64::engine::general_purpose::STANDARD.encode(body);
    for line in b64.as_bytes().chunks(76) {
        h.push_str(std::str::from_utf8(line).unwrap_or_default());
        h.push_str("\r\n");
    }
    h.into_bytes()
}

/// mboxrd: every line that is `>`* followed by `From ` gets one more `>`, so that no body line
/// can be read as the start of the next message.
pub fn mbox_escape(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 16);
    for line in raw.split_inclusive(|&b| b == b'\n') {
        // mbox files use bare LF: CRLF from the server or the rebuilt message is normalised
        let line = match line.strip_suffix(b"\r\n") {
            Some(body) => [body, b"\n"].concat(),
            None => line.to_vec(),
        };
        let rest = line.iter().position(|&b| b != b'>').map(|i| &line[i..]).unwrap_or(&[]);
        if rest.starts_with(b"From ") {
            out.push(b'>');
        }
        out.extend_from_slice(&line);
    }
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    out
}

/// One mbox record: `From <sender> <asctime date>`, the escaped message, a blank line.
pub fn mbox_record(from: &str, date_ms: i64, raw: &[u8]) -> Vec<u8> {
    let sender = addr(from);
    let sender = if sender.is_empty() { "MAILER-DAEMON".to_string() } else { sender };
    let date = DateTime::<Utc>::from_timestamp_millis(date_ms).unwrap_or_default();
    let mut out = format!("From {sender} {}\n", date.format("%a %b %e %H:%M:%S %Y")).into_bytes();
    out.extend(mbox_escape(raw));
    out.push(b'\n');
    out
}

/// `<dir>/<name>`-style target: an existing folder gets `<safe stem><ext>` (never replacing a file),
/// anything else is the file the user picked.
pub fn target_path(dest: &Path, subject: &str, ext: &str, fallback: &str) -> PathBuf {
    if dest.is_dir() {
        let stem = crate::engine::safe_file_name(subject);
        let stem = if subject.trim().is_empty() || stem == "attachment" { fallback.to_string() } else { stem };
        crate::engine::unique_path(dest, &format!("{stem}{ext}"))
    } else {
        dest.to_path_buf()
    }
}

/// Write via `<target>.part` and rename, so a failure never leaves a half-written export.
pub fn write_atomic(target: &Path, write: impl FnOnce(&mut std::fs::File) -> anyhow::Result<()>) -> anyhow::Result<()> {
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut part = target.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let result = (|| {
        let mut f = std::fs::File::create(&part)?;
        write(&mut f)?;
        f.sync_all()?;
        std::fs::rename(&part, target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row() -> MessageRow {
        MessageRow {
            id: 1,
            account: "me@example.com".into(),
            folder_id: 1,
            folder_role: None,
            uid: 1,
            message_id: Some("<abc@example.com>".into()),
            subject: "Hi\r\nBcc: evil@example.com".into(),
            from_name: Some("Zoë \"Z\"\r\nX-Evil: 1".into()),
            from_addr: "z@example.org".into(),
            to: json!([{"name": "A, B", "mailbox": "a@example.com"}, {"name": "=?x <evil@example.com>,", "mailbox": "b@example.com"}]),
            cc: json!([]),
            bcc: json!([]),
            reply_to: json!([]),
            date_ms: 1_700_000_000_000,
            seen: true,
            flagged: false,
            preview: "preview".into(),
            body_text: Some("From me\nhello ünï".into()),
            body_html: None,
            body_fetched: true,
            has_attachments: false,
            attachments: vec![],
        }
    }

    #[test]
    fn header_values_cannot_inject_lines_and_are_2047_encoded() {
        assert_eq!(header_value("a\r\nBcc: x"), "a  Bcc: x");
        let v = header_value("Grüße aus Köln, ein sehr langer Betreff mit vielen Zeichen drin");
        assert!(v.starts_with("=?utf-8?B?") && v.contains("\r\n =?utf-8?B?"));
        assert!(v.is_ascii());
    }

    #[test]
    fn rebuilt_message_has_no_injected_headers_and_decodes() {
        let eml = String::from_utf8(synthesize_eml(&row())).unwrap();
        let (head, body) = eml.split_once("\r\n\r\n").unwrap();
        for line in head.lines() {
            assert!(!line.starts_with("Bcc:") && !line.starts_with("X-Evil:"), "{line}");
        }
        assert!(head.contains("Subject: Hi  Bcc: evil@example.com"));
        assert!(head.contains("Content-Transfer-Encoding: base64"));
        // the store's recipient shape is {name, mailbox}; a name that looks like an encoded word is quoted
        assert!(head.contains("To: \"A, B\" <a@example.com>, \"=?x <evil@example.com>,\" <b@example.com>"), "{head}");
        let joined: String = body.lines().collect();
        let dec = base64::engine::general_purpose::STANDARD.decode(joined).unwrap();
        assert_eq!(String::from_utf8(dec).unwrap(), "From me\nhello ünï");
    }

    #[test]
    fn mboxrd_escapes_from_lines() {
        let out = mbox_escape(b"a\nFrom x\n>From y\n>>From z\nFromage\nlast");
        assert_eq!(out, b"a\n>From x\n>>From y\n>>>From z\nFromage\nlast\n".to_vec());
        // CRLF becomes LF, and CRLF "From " lines are escaped too
        assert_eq!(mbox_escape(b"a\r\nFrom x\r\n"), b"a\n>From x\n".to_vec());
        let rec = String::from_utf8(mbox_record("a@b.c\n", 0, b"Subject: s\n\nFrom here\n")).unwrap();
        assert!(rec.starts_with("From a@b.c Thu Jan  1 00:00:00 1970\n"));
        assert!(rec.contains("\n>From here\n") && rec.ends_with("\n\n"));
    }

    #[test]
    fn target_names_are_safe() {
        let d = tempfile::tempdir().unwrap();
        let p = target_path(d.path(), "../../etc/passwd", ".eml", "message");
        assert_eq!(p.parent().unwrap(), d.path());
        assert_eq!(p.file_name().unwrap(), "passwd.eml");
        std::fs::write(&p, b"x").unwrap();
        assert_eq!(target_path(d.path(), "../../etc/passwd", ".eml", "message").file_name().unwrap(), "passwd (1).eml");
        assert_eq!(target_path(d.path(), "  ", ".eml", "message").file_name().unwrap(), "message.eml");
        assert_eq!(target_path(d.path(), "CON", ".eml", "message").file_name().unwrap(), "_CON.eml");
    }

    #[test]
    fn failed_write_leaves_nothing_behind() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("x.mbox");
        assert!(write_atomic(&t, |_| anyhow::bail!("boom")).is_err());
        assert!(std::fs::read_dir(d.path()).unwrap().next().is_none());
        write_atomic(&t, |f| {
            use std::io::Write;
            Ok(f.write_all(b"ok")?)
        })
        .unwrap();
        assert_eq!(std::fs::read(&t).unwrap(), b"ok");
    }
}
