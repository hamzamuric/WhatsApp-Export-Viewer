//! Parser for WhatsApp "Export chat" text files, any platform and locale.
//!
//! ```text
//! [4. 11. 2025., 22:05:43] John Doe: hello          (iPhone)
//! 15/01/2026, 3:45 pm - Ravi: hello                 (Android)
//! ```
//!
//! * The timestamp layout depends on the phone's region; see [`crate::datetime`].
//! * Files may be CRLF, and some lines start with an invisible LRM (U+200E).
//! * A line that does not start with a header continues the previous message.
//! * Non-text content on iPhone is marked with an LRM at the start of the body
//!   (`‎Voice call`, `‎image omitted`, `‎<attached: …>`, system notices).
//!   Android writes `IMG-….jpg (file attached)` or `<Media omitted>`.

use nom::{
    IResult, Parser,
    branch::alt,
    bytes::complete::{tag, take_until, take_while},
    character::complete::char,
    combinator::{eof, map, rest},
    sequence::{preceded, terminated},
};

pub use crate::datetime::Timestamp;
use crate::datetime::{RawStamp, Resolver, split_header};

const LRM: char = '\u{200e}';
const LRM_STR: &str = "\u{200e}";
const EDITED_MARK: &str = "<This message was edited>";

/// Longest name taken as "sender" before ": ".
const MAX_SENDER: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    /// Ordinary text (may contain `\n`).
    Text(String),
    /// "You deleted this message." / "This message was deleted."
    Deleted,
    /// "Voice call 3 min", "Video call No answer", "Missed voice call", …
    Call { label: String, detail: String },
    /// `name • 17 pages <attached: 00000003-name.pdf>` or `IMG-….jpg (file attached)`
    Attachment {
        /// Human-friendly name.
        name: String,
        /// File name inside the export folder (`00000003-name.pdf`).
        file: String,
        /// e.g. `17 pages`.
        detail: Option<String>,
        /// Text sent together with the media, if any.
        caption: Option<String>,
    },
    /// "image omitted", "lcdtest.vhd document omitted" (export without media).
    Omitted { media: String, name: Option<String> },
    /// Android's `<Media omitted>` in any language: the text between `<` and `>`.
    Placeholder(String),
    /// Encryption notice, "X changed their phone number", "X added Y", …
    System(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub timestamp: Timestamp,
    /// `None` for sender-less system lines (group chats).
    pub sender: Option<String>,
    pub content: Content,
    pub edited: bool,
}

// -------------------------------------------------------------- headers ----

/// `Aladin Lakota: text` → `(Some("Aladin Lakota"), "text")`.
///
/// A body that starts with an LRM (iPhone) is a sender-less system line whose
/// text may itself contain ": ". For Android, a "name" that is long, has a
/// quote in it or spans lines is a system sentence such as
/// `You created group "a: b"`.
fn split_sender(rest: &str) -> (Option<&str>, &str) {
    if rest.starts_with(LRM) {
        return (None, rest);
    }
    match rest.split_once(": ") {
        Some((name, text))
            if !name.is_empty()
                && name.len() <= MAX_SENDER
                && !name.contains(['"', '\u{201c}', '\u{ab}']) =>
        {
            (Some(name), text)
        }
        _ => (None, rest),
    }
}

// ----------------------------------------------------------------- body ----

fn lrm0(i: &str) -> IResult<&str, &str> {
    take_while(|c| c == LRM).parse(i)
}

/// Spaces, direction marks and the narrow no-break space.
fn is_pad(c: char) -> bool {
    crate::datetime::is_invisible(c) || c.is_whitespace()
}

/// "You deleted this message." / "This message was deleted." (English).
fn is_deleted(body: &str) -> bool {
    let text = body.trim_matches(is_pad).trim_end_matches('.');
    matches!(text, "You deleted this message" | "This message was deleted")
}

fn call(i: &str) -> IResult<&str, Content> {
    map(
        preceded(
            lrm0,
            (
                alt((
                    tag("Missed voice call"),
                    tag("Missed video call"),
                    tag("Voice call"),
                    tag("Video call"),
                )),
                rest,
            ),
        ),
        |(label, detail): (&str, &str)| Content::Call {
            label: label.to_string(),
            detail: detail.trim_matches(is_pad).to_string(),
        },
    )
    .parse(i)
}

/// `‎image omitted` / `name ‎document omitted` (iPhone, English).
fn omitted(i: &str) -> IResult<&str, Content> {
    map(
        (
            terminated(take_until(LRM_STR), char(LRM)),
            alt((
                tag("image"),
                tag("video"),
                tag("audio"),
                tag("sticker"),
                tag("GIF"),
                tag("document"),
            )),
            tag(" omitted"),
            eof,
        ),
        |(name, media, _, _): (&str, &str, _, _)| {
            let name = name.trim_matches(is_pad);
            Content::Omitted {
                media: media.to_string(),
                name: (!name.is_empty()).then(|| name.to_string()),
            }
        },
    )
    .parse(i)
}

/// `report.pdf`, `photo.jpeg`: something that ends in a short extension.
fn has_extension(file: &str) -> bool {
    file.rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && (1..=8).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// iPhone: `[name • ‎17 pages ‎]<label: file>` where the label ("attached",
/// "Anhang", "adjunto", "附件", …) depends on the language.
fn ios_attachment(body: &str, known: Known) -> Option<Content> {
    let body = body.trim_end_matches(is_pad);
    if !body.ends_with('>') {
        return None;
    }
    for (pos, _) in body.match_indices('<').rev() {
        let inner = &body[pos + 1..body.len() - 1];
        if inner.contains(['<', '>']) {
            continue;
        }
        let Some((label, file)) = inner.split_once(':') else { continue };
        let (label, file) = (label.trim(), file.trim_matches(is_pad));
        if label.is_empty() || label.chars().count() > 40 || !(has_extension(file) || known(file)) {
            continue;
        }
        let prefix = &body[..pos];
        // The export puts an invisible mark in front of `<`; without it only
        // a file that is really in the export counts, not typed text.
        if !prefix.contains(LRM) && !known(file) {
            continue;
        }

        // "00000020-AUDIO-….opus" -> "AUDIO-….opus"
        let plain = file.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start_matches('-');
        let prefix = prefix.trim_matches(is_pad);
        let (name, detail, caption) = match prefix.split_once('•') {
            // Documents: "name • 17 pages"
            Some((n, d)) => (n.trim_matches(is_pad), Some(d.trim_matches(is_pad)), None),
            None if prefix.is_empty() || prefix == plain => (plain, None, None),
            // Anything else in front of the marker is the caption.
            None => (plain, None, Some(prefix)),
        };
        let name = if name.is_empty() { plain } else { name };
        return Some(Content::Attachment {
            name: name.to_string(),
            file: file.to_string(),
            detail: detail.filter(|d| !d.is_empty()).map(str::to_string),
            caption: caption.map(str::to_string),
        });
    }
    None
}

/// `IMG-20260115-WA0001.jpg`, `PTT-…-WA0002.opus`, … Returns the media word.
fn whatsapp_media_name(name: &str) -> Option<&'static str> {
    let mut parts = name.splitn(3, '-');
    let kind = parts.next()?;
    let date = parts.next()?;
    let tail = parts.next()?;
    let (seq, ext) = tail.strip_prefix("WA")?.split_once('.')?;
    let ok = date.len() == 8
        && date.bytes().all(|b| b.is_ascii_digit())
        && !seq.is_empty()
        && seq.bytes().all(|b| b.is_ascii_digit())
        && !ext.is_empty();
    if !ok {
        return None;
    }
    Some(match kind {
        "IMG" => "image",
        "VID" => "video",
        "PTT" | "AUD" => "audio",
        "STK" => "sticker",
        "DOC" => "document",
        "GIF" => "GIF",
        _ => return None,
    })
}

/// Android: the first line is the file name, optionally followed by a
/// localized " (file attached)"; further lines are the caption.
fn android_attachment(body: &str, known: Known) -> Option<Content> {
    let (first, caption) = match body.split_once('\n') {
        Some((first, rest)) => (first, Some(rest)),
        None => (body, None),
    };
    let first = first.trim_matches(is_pad);
    if first.is_empty() {
        return None;
    }

    // Exact name, or name followed by " (…)" (try every " (" from the right,
    // since the name itself may contain one).
    let mut file = known(first).then_some(first);
    if file.is_none() && first.ends_with(')') {
        file = first
            .rmatch_indices(" (")
            .map(|(i, _)| &first[..i])
            .find(|candidate| known(candidate));
    }

    let Some(file) = file else {
        // Media that is not part of the export (plain .txt): still say what it was.
        let name = first.split(" (").next().unwrap_or(first);
        let media = whatsapp_media_name(name)?;
        return Some(Content::Omitted { media: media.to_string(), name: Some(name.to_string()) });
    };

    let caption = caption.map(|c| c.trim_matches(is_pad)).filter(|c| !c.is_empty());
    Some(Content::Attachment {
        name: file.to_string(),
        file: file.to_string(),
        detail: None,
        caption: caption.map(str::to_string),
    })
}

/// Android: `<Media omitted>`, `<Medien ausgeschlossen>`, … (any language).
fn placeholder(body: &str) -> Option<Content> {
    let inner = body.trim_matches(is_pad).strip_prefix('<')?.strip_suffix('>')?;
    if inner.is_empty() || inner.contains(['<', '>', '\n', ':']) || inner.chars().count() > 60 {
        return None;
    }
    Some(Content::Placeholder(inner.to_string()))
}

/// Tells whether a file name is part of the export's media.
pub type Known<'a> = &'a dyn Fn(&str) -> bool;

/// Turns a raw (possibly multi-line) body into typed content.
fn classify(body: &str, has_sender: bool, known: Known) -> (Content, bool) {
    let (body, edited) = match body.strip_suffix(EDITED_MARK) {
        Some(b) => (b.trim_end_matches(is_pad), true),
        None => (body, false),
    };

    if is_deleted(body) {
        return (Content::Deleted, edited);
    }
    if let Ok((_, c)) = call(body) {
        return (c, edited);
    }
    if let Some(c) = ios_attachment(body, known) {
        return (c, edited);
    }
    if let Some(c) = android_attachment(body, known) {
        return (c, edited);
    }
    if let Ok((_, c)) = omitted(body) {
        return (c, edited);
    }
    if let Some(c) = placeholder(body) {
        return (c, edited);
    }

    // An LRM-prefixed body that is none of the above is a system notice.
    // So is anything without a sender.
    if body.starts_with(LRM) || !has_sender {
        return (Content::System(body.trim_matches(is_pad).to_string()), edited);
    }

    (Content::Text(body.to_string()), edited)
}

// ----------------------------------------------------------- whole file ----

/// Parses a full export without knowing its media files.
#[cfg(test)]
pub fn parse_chat(input: &str) -> Vec<ChatMessage> {
    parse_chat_with(input, &|_| false)
}

/// Parses a full export. `known` says which attachment files exist in the
/// export (Android names them only by file name). Never fails: unparseable
/// leading garbage is skipped and lines without a header are appended to the
/// previous message.
pub fn parse_chat_with(input: &str, known: Known) -> Vec<ChatMessage> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);

    // Pass 1: find everything that looks like a header, then decide from the
    // whole file how its dates are written (day first, month first, …).
    let heads: Vec<Option<(RawStamp, &str)>> = input.lines().map(split_header).collect();
    let stamps: Vec<&RawStamp> = heads.iter().flatten().map(|(raw, _)| raw).collect();
    let resolver = Resolver::infer(&stamps);

    struct Raw<'a> {
        ts: Timestamp,
        sender: Option<&'a str>,
        body: String,
    }

    // Pass 2: group lines into messages.
    let mut raws: Vec<Raw> = Vec::new();
    for (line, head) in input.lines().zip(&heads) {
        let start = head.as_ref().and_then(|(raw, rest)| Some((resolver.stamp(raw)?, rest)));
        match start {
            Some((ts, rest)) => {
                let (sender, text) = split_sender(rest);
                raws.push(Raw { ts, sender, body: text.to_string() });
            }
            None => {
                if let Some(cur) = raws.last_mut() {
                    cur.body.push('\n');
                    cur.body.push_str(line);
                }
            }
        }
    }

    raws.into_iter()
        .map(|r| {
            let body = r.body.trim_end_matches(['\n', '\r']);
            let (content, edited) = classify(body, r.sender.is_some(), known);
            ChatMessage {
                timestamp: r.ts,
                sender: r.sender.map(str::to_string),
                content,
                edited,
            }
        })
        .collect()
}

// ---------------------------------------------------------------- tests ----

#[cfg(test)]
mod tests {
    use super::*;

    fn one(line: &str) -> ChatMessage {
        let mut v = parse_chat(line);
        assert_eq!(v.len(), 1, "{line:?}");
        v.remove(0)
    }

    #[test]
    fn plain_text() {
        let m = one("[20. 12. 2025., 01:05:52] Hamza: brat ne patise\r\n");
        assert_eq!(m.sender.as_deref(), Some("Hamza"));
        assert_eq!(m.content, Content::Text("brat ne patise".into()));
        assert!(!m.edited);
        assert_eq!(
            m.timestamp,
            Timestamp { year: 2025, month: 12, day: 20, hour: 1, minute: 5, second: 52 }
        );
        assert_eq!(m.timestamp.time_string(), "01:05");
        assert_eq!(m.timestamp.date_string(), "20 Dec 2025");
    }

    #[test]
    fn text_containing_colon() {
        let m = one("[1. 1. 2026., 10:00:00] Hamza: note: a: b");
        assert_eq!(m.sender.as_deref(), Some("Hamza"));
        assert_eq!(m.content, Content::Text("note: a: b".into()));
    }

    #[test]
    fn system_with_sender() {
        let m = one("[4. 11. 2025., 22:05:43] Aladin Lakota: \u{200e}Aladin changed their phone number to a new number");
        assert_eq!(
            m.content,
            Content::System("Aladin changed their phone number to a new number".into())
        );
    }

    #[test]
    fn system_without_sender() {
        let m = one("\u{200e}[1. 1. 2026., 10:00:00] \u{200e}Hamza created group \"a: b\"");
        assert_eq!(m.sender, None);
        assert_eq!(m.content, Content::System("Hamza created group \"a: b\"".into()));
    }

    #[test]
    fn calls() {
        let m = one("[5. 11. 2025., 16:35:21] Aladin Lakota: \u{200e}Voice call\u{202f} \u{200e}3 min");
        assert_eq!(
            m.content,
            Content::Call { label: "Voice call".into(), detail: "3 min".into() }
        );
        let m = one("[8. 12. 2025., 15:48:37] Hamza: \u{200e}Voice call\u{202f} \u{200e}No answer");
        assert_eq!(
            m.content,
            Content::Call { label: "Voice call".into(), detail: "No answer".into() }
        );
    }

    #[test]
    fn omitted_media() {
        let m = one("\u{200e}[20. 12. 2025., 01:04:09] Aladin Lakota: \u{200e}image omitted");
        assert_eq!(m.content, Content::Omitted { media: "image".into(), name: None });
        let m = one("\u{200e}[22. 3. 2026., 18:20:25] Hamza: lcdtest.vhd \u{200e}document omitted");
        assert_eq!(
            m.content,
            Content::Omitted { media: "document".into(), name: Some("lcdtest.vhd".into()) }
        );
    }

    #[test]
    fn typed_text_that_looks_like_omitted_is_text() {
        let m = one("[1. 1. 2026., 10:00:00] Hamza: image omitted");
        assert_eq!(m.content, Content::Text("image omitted".into()));
    }

    #[test]
    fn attachments() {
        let m = one("\u{200e}[12. 4. 2026., 02:12:43] Hamza: Hamza Muric Diplomski.pdf • \u{200e}17 pages \u{200e}<attached: 00000003-Hamza Muric Diplomski.pdf>");
        assert_eq!(
            m.content,
            Content::Attachment {
                name: "Hamza Muric Diplomski.pdf".into(),
                file: "00000003-Hamza Muric Diplomski.pdf".into(),
                detail: Some("17 pages".into()),
                caption: None,
            }
        );
        let m = one("\u{200e}[12. 4. 2026., 14:43:07] Aladin Lakota: \u{200e}<attached: 00000020-AUDIO-2026-04-12-14-43-07.opus>");
        assert_eq!(
            m.content,
            Content::Attachment {
                name: "AUDIO-2026-04-12-14-43-07.opus".into(),
                file: "00000020-AUDIO-2026-04-12-14-43-07.opus".into(),
                detail: None,
                caption: None,
            }
        );
    }

    #[test]
    fn attachment_with_caption_and_plain_document() {
        let m = one("\u{200e}[1. 1. 2026., 10:00:00] A: look at this \u{200e}<attached: 00000001-PHOTO-2026-01-01-10-00-00.jpg>");
        assert_eq!(
            m.content,
            Content::Attachment {
                name: "PHOTO-2026-01-01-10-00-00.jpg".into(),
                file: "00000001-PHOTO-2026-01-01-10-00-00.jpg".into(),
                detail: None,
                caption: Some("look at this".into()),
            }
        );
        // A bare document name in front of the marker is the name, not a caption.
        let m = one("\u{200e}[1. 1. 2026., 10:00:00] A: lcdtest.vhd \u{200e}<attached: 00000002-lcdtest.vhd>");
        assert_eq!(
            m.content,
            Content::Attachment {
                name: "lcdtest.vhd".into(),
                file: "00000002-lcdtest.vhd".into(),
                detail: None,
                caption: None,
            }
        );
    }

    #[test]
    fn edited_and_deleted() {
        let m = one("[13. 2. 2026., 20:33:26] Hamza: moze kod sebilja \u{200e}<This message was edited>");
        assert_eq!(m.content, Content::Text("moze kod sebilja".into()));
        assert!(m.edited);
        let m = one("[15. 2. 2026., 19:48:25] Hamza: \u{200e}You deleted this message.");
        assert_eq!(m.content, Content::Deleted);
    }

    #[test]
    fn multiline_message_and_crlf() {
        let src = "[1. 1. 2026., 10:00:00] A: first\r\nsecond\r\n\r\nthird\r\n[1. 1. 2026., 10:00:05] B: next\r\n";
        let v = parse_chat(src);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].content, Content::Text("first\nsecond\n\nthird".into()));
        assert_eq!(v[1].content, Content::Text("next".into()));
    }

    #[test]
    fn leading_garbage_and_bom_are_ignored() {
        let v = parse_chat("\u{feff}junk\n[1. 1. 2026., 10:00:00] A: hi");
        assert_eq!(v.len(), 1);
    }

    /// Runs against the real export when it is present next to Cargo.toml.
    #[test]
    fn real_export_smoke() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/_chat.txt");
        let Ok(raw) = std::fs::read_to_string(path) else { return };
        let headers = raw.lines().filter(|l| split_header(l).is_some()).count();
        let msgs = parse_chat(&raw);
        assert_eq!(msgs.len(), headers);
        assert!(msgs.iter().all(|m| match &m.content {
            Content::Text(t) => !t.is_empty(),
            _ => true,
        }));
        let sys = msgs.iter().filter(|m| matches!(m.content, Content::System(_))).count();
        eprintln!("{} messages, {} system", msgs.len(), sys);
        // Dates must be read day-first, in order.
        assert!(msgs.windows(2).all(|w| w[0].timestamp.day_key() <= w[1].timestamp.day_key()));
    }

    // ---- other platforms and locales ----

    fn texts(v: &[ChatMessage]) -> Vec<String> {
        v.iter()
            .map(|m| match &m.content {
                Content::Text(t) => t.clone(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn android_us_english() {
        let src = "1/15/26, 3:45\u{202f}PM - Messages and calls are end-to-end encrypted. No one outside of this chat, not even WhatsApp, can read or listen to them. Tap to learn more.\n\
1/15/26, 3:46\u{202f}PM - Jordan: On my way\n\
1/15/26, 3:47\u{202f}PM - Sam: line one\nline two\n\
1/15/26, 3:48\u{202f}PM - Jordan created group \"Trip: Rome\"\n\
1/16/26, 9:05\u{202f}AM - Sam: <Media omitted>\n\
1/16/26, 12:05\u{202f}AM - Sam: after midnight\n";
        let v = parse_chat(src);
        assert_eq!(v.len(), 6);
        assert!(matches!(v[0].content, Content::System(_)));
        assert_eq!(v[1].sender.as_deref(), Some("Jordan"));
        assert_eq!(v[1].timestamp.hour, 15);
        assert_eq!(v[2].content, Content::Text("line one\nline two".into()));
        assert_eq!(v[3].sender, None);
        assert!(matches!(v[3].content, Content::System(_)));
        assert_eq!(v[4].content, Content::Placeholder("Media omitted".into()));
        assert_eq!((v[4].timestamp.month, v[4].timestamp.day, v[4].timestamp.hour), (1, 16, 9));
        assert_eq!(v[5].timestamp.hour, 0);
    }

    #[test]
    fn ios_us_english_is_month_first() {
        let src = "[1/15/26, 3:45:00 PM] Jordan: hi\n[1/15/26, 3:46:10 PM] Sam: yo\n[2/3/26, 8:00:00 AM] Sam: later";
        let v = parse_chat(src);
        assert_eq!(v.len(), 3);
        assert_eq!((v[0].timestamp.month, v[0].timestamp.day, v[0].timestamp.hour), (1, 15, 15));
        // 2/3/26 is February 3rd in this file.
        assert_eq!((v[2].timestamp.month, v[2].timestamp.day, v[2].timestamp.hour), (2, 3, 8));
    }

    #[test]
    fn india_and_uk_day_first() {
        let src = "15/01/2026, 3:45 pm - Ravi: hi\n05/02/2026, 10:00 am - Asha: ok\n";
        let v = parse_chat(src);
        assert_eq!((v[1].timestamp.month, v[1].timestamp.day, v[1].timestamp.hour), (2, 5, 10));
    }

    #[test]
    fn european_and_asian_layouts() {
        // Germany (Android)
        let v = parse_chat("15.01.26, 15:45 - Jonas: Bin unterwegs\n19.09.24, 1:15 nachm. - Jonas: x");
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].content, Content::Text("Bin unterwegs".into()));
        // France (Android) with "18 h 39"
        let v = parse_chat("2024-07-12, 18 h 39 - Marie: Salut");
        assert_eq!((v[0].timestamp.month, v[0].timestamp.day, v[0].timestamp.hour, v[0].timestamp.minute), (7, 12, 18, 39));
        // Brazil: no comma, "da noite"
        let v = parse_chat("17/08/2024 9:45 da noite - Ana: Oi");
        assert_eq!(v[0].timestamp.hour, 21);
        // Korea (iPhone)
        let v = parse_chat("[2026. 1. 15. 오후 3:45:00] 지우: 안녕");
        assert_eq!((v[0].timestamp.month, v[0].timestamp.hour), (1, 15));
        // China (iPhone)
        let v = parse_chat("[20/8/2025 下午7:27:06] 小明: 你好");
        assert_eq!((v[0].timestamp.month, v[0].timestamp.day, v[0].timestamp.hour), (8, 20, 19));
        // Croatia (Android)
        let v = parse_chat("15. 08. 2026. 13:27 - Ivo: bok");
        assert_eq!((v[0].timestamp.month, v[0].timestamp.day), (8, 15));
    }

    #[test]
    fn arabic_and_persian_digits() {
        let v = parse_chat("\u{200f}[\u{200f}20/2/2026، 10:57:14 م\u{200f}] \u{200f}كريم: مرحبا\n[١٧/٤/٢٠٢٦، ١٨:٢٨:٠٠] علي: سلام");
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].sender.as_deref(), Some("\u{200f}كريم"));
        assert_eq!(v[0].timestamp.hour, 22);
        assert_eq!((v[1].timestamp.month, v[1].timestamp.day), (4, 17));
        let v = parse_chat("۱۷/۴/۲۰۲۶، ۱۸:۲۸ - علی: سلام");
        assert_eq!((v[0].timestamp.year, v[0].timestamp.day, v[0].timestamp.minute), (2026, 17, 28));
    }

    #[test]
    fn thai_buddhist_era() {
        let v = parse_chat("[18/09/69 BE, 14:31:55] Nok: สวัสดี");
        assert_eq!((v[0].timestamp.year, v[0].timestamp.month, v[0].timestamp.day), (2026, 9, 18));
    }

    #[test]
    fn android_attachments_by_file_name() {
        let known = |f: &str| matches!(f, "IMG-20260115-WA0001.jpg" | "My report (final).pdf");
        let src = "15/01/2026, 15:45 - Ravi: IMG-20260115-WA0001.jpg (file attached)\n\
15/01/2026, 15:46 - Ravi: IMG-20260115-WA0001.jpg (Datei angehängt)\nlook at this\n\
15/01/2026, 15:47 - Ravi: My report (final).pdf (file attached)\n\
15/01/2026, 15:48 - Ravi: VID-20260115-WA0002.mp4 (file attached)\n";
        let v = parse_chat_with(src, &known);
        assert_eq!(v.len(), 4);
        assert_eq!(
            v[0].content,
            Content::Attachment {
                name: "IMG-20260115-WA0001.jpg".into(),
                file: "IMG-20260115-WA0001.jpg".into(),
                detail: None,
                caption: None,
            }
        );
        match &v[1].content {
            Content::Attachment { file, caption, .. } => {
                assert_eq!(file, "IMG-20260115-WA0001.jpg");
                assert_eq!(caption.as_deref(), Some("look at this"));
            }
            other => panic!("{other:?}"),
        }
        match &v[2].content {
            Content::Attachment { file, .. } => assert_eq!(file, "My report (final).pdf"),
            other => panic!("{other:?}"),
        }
        // Not part of the export: shown as omitted media.
        assert_eq!(
            v[3].content,
            Content::Omitted { media: "video".into(), name: Some("VID-20260115-WA0002.mp4".into()) }
        );
    }

    #[test]
    fn localized_iphone_markers() {
        let v = parse_chat("\u{200e}[15.01.2026, 15:45:00] Jonas: \u{200e}<Anhang: 00000001-PHOTO-2026-01-15-15-45-00.jpg>");
        assert!(matches!(&v[0].content, Content::Attachment { file, .. } if file == "00000001-PHOTO-2026-01-15-15-45-00.jpg"));
        let v = parse_chat("\u{200e}[20/8/2025 下午7:27:06] 小明: \u{200e}<附件: 00000002-x.pdf>");
        assert!(matches!(&v[0].content, Content::Attachment { file, .. } if file == "00000002-x.pdf"));
        // Typed text that merely looks like a marker stays text.
        let v = parse_chat("[15.01.2026, 15:45:00] Jonas: <Anhang: x.jpg>");
        assert_eq!(texts(&v), vec!["<Anhang: x.jpg>"]);
    }

    #[test]
    fn stray_header_lookalikes_do_not_decide_the_date_order() {
        // A pasted line "13/13/2026, 10:00 - x" inside a message must not
        // flip the whole file to month-first.
        let src = "15/01/2026, 10:00 - A: a\n05/02/2026, 10:00 - B: b\n13/13/2026, 10:00 - x\n";
        let v = parse_chat(src);
        assert_eq!(v.len(), 2);
        assert_eq!((v[1].timestamp.month, v[1].timestamp.day), (2, 5));
        assert!(matches!(&v[1].content, Content::Text(t) if t.contains("13/13/2026")));
    }
}
