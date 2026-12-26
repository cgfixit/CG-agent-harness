//! The character encoding of a fetched text page. Evidence is stored, hashed
//! and quoted as UTF-8, so a page in another declared encoding is converted
//! here instead of reaching the model as replacement characters.

use encoding_rs::Encoding;

/// How far into a page a `<meta charset>` counts (HTML's own prescan bound).
const META_SCAN_BYTES: usize = 1024;

/// Decode `data` as UTF-8, or as the encoding its byte order mark,
/// `Content-Type` or (HTML only) `<meta>` declares, in that order. Bytes that
/// are valid UTF-8 stay UTF-8 whatever an ASCII-compatible label claims: a
/// stale label is common, legacy text that happens to be valid UTF-8 is not.
pub(super) fn decode(data: Vec<u8>, content_type: &str, html: bool) -> String {
    if let Some((encoding, mark)) = Encoding::for_bom(&data) {
        return encoding.decode_without_bom_handling(&data[mark..]).0.into_owned();
    }
    let declared = label(content_type)
        .or_else(|| html.then(|| meta_label(&data)).flatten())
        // UTF-16 text has a zero byte in every space and line break.
        .filter(|encoding| ![encoding_rs::UTF_16LE, encoding_rs::UTF_16BE].contains(encoding) || data.contains(&0))
        // The placeholder for retired encodings decodes to nothing but an error mark.
        .filter(|encoding| *encoding != encoding_rs::REPLACEMENT);
    if let Some(encoding) = declared.filter(|encoding| !encoding.is_ascii_compatible()) {
        return encoding.decode_without_bom_handling(&data).0.into_owned();
    }
    String::from_utf8(data).unwrap_or_else(|invalid| {
        let data = invalid.as_bytes();
        declared
            .filter(|_| !mostly_utf8(data))
            .unwrap_or(encoding_rs::UTF_8)
            .decode_without_bom_handling(data)
            .0
            .into_owned()
    })
}

/// A stray byte in UTF-8 text: legacy text rarely forms one valid multibyte
/// character per invalid sequence, let alone more than four.
fn mostly_utf8(data: &[u8]) -> bool {
    let (mut valid, mut invalid) = (0usize, 0usize);
    for chunk in data.utf8_chunks() {
        valid += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        invalid += usize::from(!chunk.invalid().is_empty());
    }
    valid > 4 * invalid
}

/// The encoding named after `charset=` in a header value or a `<meta>` tag.
fn label(text: &str) -> Option<&'static Encoding> {
    let lower = text.to_ascii_lowercase();
    lower.match_indices("charset").find_map(|(at, word)| {
        let value = lower[at + word.len()..].trim_start().strip_prefix('=')?.trim_start();
        let name = match value.chars().next()? {
            quote @ ('"' | '\'') => value[1..].split(quote).next()?,
            _ => value
                .split(|c: char| c.is_whitespace() || matches!(c, ';' | '"' | '\'' | '>' | '/'))
                .next()?,
        };
        Encoding::for_label(name.trim().as_bytes())
    })
}

/// The first usable `<meta … charset=…>` outside a comment near the page start.
/// A `content` counts only with `http-equiv`: a description may say "charset=".
fn meta_label(data: &[u8]) -> Option<&'static Encoding> {
    let head = String::from_utf8_lossy(&data[..data.len().min(META_SCAN_BYTES)]).to_ascii_lowercase();
    let mut rest = head.as_str();
    while let Some(at) = rest.find('<') {
        rest = &rest[at..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.split_once("-->")?.1;
            continue;
        }
        let end = rest.find('>')?;
        let declares = |tag: &&str| !tag.contains("content") || tag.contains("http-equiv");
        if let Some(found) = rest[..end].strip_prefix("<meta").filter(declares).and_then(label) {
            return Some(found);
        }
        rest = &rest[end..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::decode;

    fn html(content_type: &str, body: &[u8]) -> String {
        decode(body.to_vec(), content_type, true)
    }

    #[test]
    fn declared_encodings_are_converted_and_utf8_is_left_alone() {
        // Header, quoted header, both `<meta>` spellings.
        assert_eq!(html("text/html; charset=iso-8859-1", b"Caf\xe9"), "Café");
        assert_eq!(html("text/html; Charset = \"windows-1252\"", b"\x93hi\x94"), "“hi”");
        assert!(html("text/html", b"<meta charset='gbk'><p>\xc4\xe3\xba\xc3").ends_with("你好"));
        let http_equiv = b"<meta http-equiv=Content-Type content=\"text/html; charset=Shift_JIS\"><p>\x93\xfa\x96\x7b";
        assert!(html("text/html", http_equiv).ends_with("日本"));
        // The header wins over `<meta>`; a mark wins over both.
        assert!(html("text/html; charset=iso-8859-1", b"<meta charset=gbk>\xe9").ends_with('é'));
        assert_eq!(
            html("text/html; charset=iso-8859-1", b"\xef\xbb\xbfCaf\xc3\xa9"),
            "Café"
        );
        assert_eq!(html("text/plain", b"\xff\xfeh\0i\0"), "hi");
        assert_eq!(html("text/plain; charset=utf-16le", b"h\0i\0"), "hi");
        // ASCII bytes throughout, yet not UTF-8 text.
        assert_eq!(html("text/plain; charset=iso-2022-jp", b"\x1b$BF|K\\\x1b(B"), "日本");
        // A label that UTF-16 text would contradict, and prose about charsets.
        assert_eq!(html("text/html; charset=utf-16", b"<p>hi"), "<p>hi");
        let prose = b"<meta name=description content='fix charset=gbk'><meta charset=iso-8859-1>Caf\xe9";
        assert!(html("text/html", prose).ends_with("Café"));
        // A stale legacy label on a UTF-8 page, also with one broken byte.
        let broken = [&b"Caf\xe9 "[..], "“naïve” déjà".as_bytes()].concat();
        assert_eq!(
            html("text/html; charset=iso-8859-1", &broken),
            "Caf\u{fffd} “naïve” déjà"
        );
        assert_eq!(html("text/html; charset=iso-8859-1", "Café".as_bytes()), "Café");
        assert_eq!(html("text/html; charset=utf-8", "Café".as_bytes()), "Café");
    }

    #[test]
    fn unusable_declarations_fall_back_to_utf8() {
        let lossy = "Caf\u{fffd}";
        assert_eq!(html("text/html", b"Caf\xe9"), lossy);
        assert_eq!(html("text/html; charset=", b"Caf\xe9"), lossy);
        assert_eq!(html("text/html; charset=\"", b"Caf\xe9"), lossy);
        assert_eq!(html("text/html; charset=no-such-thing", b"Caf\xe9"), lossy);
        assert_eq!(html("text/html; charset=hz-gb-2312", b"Caf\xe9"), lossy);
        assert!(html("text/html", b"<!-- <meta charset=gbk> -->Caf\xe9").ends_with(lossy));
        assert!(html("text/html", b"<meta charset=utf-16le>Caf\xe9").ends_with(lossy));
        assert!(html("text/html", b"<meta charset=gbk").ends_with("gbk"));
        // `<meta>` counts in HTML only, and only near the start.
        assert!(decode(b"<meta charset=gbk>\xc4\xe3".to_vec(), "text/plain", false).contains('\u{fffd}'));
        let late = [vec![b' '; 2000], b"<meta charset=iso-8859-1>Caf\xe9".to_vec()].concat();
        assert!(html("text/html", &late).ends_with(lossy));
        // A multi-byte character cut by the prescan bound is not a panic.
        for cut in 1020..1030 {
            html(
                "text/html",
                &["é".repeat(cut / 2).as_bytes(), b"a\xe9".as_slice()].concat(),
            );
        }
    }
}
