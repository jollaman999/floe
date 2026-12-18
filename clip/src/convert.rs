//! Text and HTML conversions between the wire formats and what desktops store.

/// `bytes` without trailing NULs and with CRLF made LF.
pub fn normalize_text(bytes: &[u8]) -> Vec<u8> {
    let end = bytes.len() - bytes.iter().rev().take_while(|&&b| b == 0).count();
    let bytes = &bytes[..end];
    let mut out = Vec::with_capacity(bytes.len());
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            continue;
        }
        out.push(b);
    }
    out
}

/// HTML as a desktop gave it to UTF-8 with LF line ends. HTML that is not UTF-8
/// is read as UTF-16 (Firefox on Linux offers that), little-endian without a
/// byte order mark.
pub fn normalize_html(bytes: &[u8]) -> Vec<u8> {
    if std::str::from_utf8(bytes).is_ok() {
        return normalize_text(bytes);
    }
    let (big, body) = match bytes {
        [0xfe, 0xff, rest @ ..] => (true, rest),
        [0xff, 0xfe, rest @ ..] => (false, rest),
        _ => (false, bytes),
    };
    let units: Vec<u16> = body
        .chunks_exact(2)
        .map(|c| {
            if big {
                u16::from_be_bytes([c[0], c[1]])
            } else {
                u16::from_le_bytes([c[0], c[1]])
            }
        })
        .collect();
    normalize_text(String::from_utf16_lossy(&units).as_bytes())
}

/// UTF-16 units (up to the first NUL) to UTF-8 text with LF line ends.
pub fn utf16_to_text(units: &[u16]) -> Vec<u8> {
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    normalize_text(String::from_utf16_lossy(&units[..end]).as_bytes())
}

/// UTF-8 text to NUL-terminated UTF-16 with CRLF line ends, as
/// `CF_UNICODETEXT` holds it. Invalid UTF-8 is replaced.
pub fn text_to_utf16(text: &[u8]) -> Vec<u16> {
    let text = String::from_utf8_lossy(&normalize_text(text)).replace('\n', "\r\n");
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    units
}

const START_FRAGMENT: &str = "<!--StartFragment-->";
const END_FRAGMENT: &str = "<!--EndFragment-->";

/// Wraps UTF-8 HTML in the Windows `HTML Format` header (CF_HTML, version 0.9),
/// NUL-terminated. A document with a `<body>` keeps it and the fragment is
/// its content; anything else becomes the fragment of a new document.
pub fn to_cf_html(html: &[u8]) -> Vec<u8> {
    let html = String::from_utf8_lossy(&normalize_html(html)).into_owned();
    let (doc, frag_start, frag_end) = if let Some((s, e)) = marked_fragment(&html) {
        (html, s, e)
    } else if let Some((s, e)) = body_bounds(&html) {
        let mut doc = String::with_capacity(html.len() + 40);
        doc.push_str(&html[..s]);
        doc.push_str(START_FRAGMENT);
        let fs = doc.len();
        doc.push_str(&html[s..e]);
        let fe = doc.len();
        doc.push_str(END_FRAGMENT);
        doc.push_str(&html[e..]);
        (doc, fs, fe)
    } else {
        let head = format!("<html><body>{START_FRAGMENT}");
        let doc = format!("{head}{html}{END_FRAGMENT}</body></html>");
        let fs = head.len();
        (doc, fs, fs + html.len())
    };
    let header_len = cf_html_header(0, 0, 0, 0).len();
    let header = cf_html_header(
        header_len,
        header_len + doc.len(),
        header_len + frag_start,
        header_len + frag_end,
    );
    let mut out = Vec::with_capacity(header_len + doc.len() + 1);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(doc.as_bytes());
    out.push(0);
    out
}

fn cf_html_header(start: usize, end: usize, frag_start: usize, frag_end: usize) -> String {
    format!(
        "Version:0.9\r\nStartHTML:{start:010}\r\nEndHTML:{end:010}\r\n\
         StartFragment:{frag_start:010}\r\nEndFragment:{frag_end:010}\r\n"
    )
}

/// Byte range between fragment markers already in `html`, ignoring ASCII case.
fn marked_fragment(html: &str) -> Option<(usize, usize)> {
    let lower = html.to_ascii_lowercase();
    let s = lower.find("<!--startfragment-->")? + START_FRAGMENT.len();
    let e = lower.rfind("<!--endfragment-->")?;
    (s <= e).then_some((s, e))
}

/// Byte range of the content of the first `<body ...>` up to its last
/// `</body>`, ignoring ASCII case.
fn body_bounds(html: &str) -> Option<(usize, usize)> {
    let lower = html.to_ascii_lowercase();
    let open = lower.find("<body")?;
    let after = open + lower[open..].find('>')? + 1;
    let close = lower.rfind("</body")?;
    (after <= close).then_some((after, close))
}

/// The HTML in a Windows `HTML Format` (CF_HTML) clipboard item as UTF-8: the
/// fragment when its offsets are sound, else the whole HTML, else `None`.
pub fn from_cf_html(data: &[u8]) -> Option<Vec<u8>> {
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    let data = &data[..end];
    let mut fields = [None::<usize>; 4];
    let names = ["StartHTML:", "EndHTML:", "StartFragment:", "EndFragment:"];
    let mut pos = 0;
    while pos < data.len() && data[pos] != b'<' {
        let line_end = data[pos..]
            .iter()
            .position(|&b| b == b'\n' || b == b'\r')
            .map_or(data.len(), |n| pos + n);
        let line = std::str::from_utf8(&data[pos..line_end]).ok()?;
        for (slot, name) in fields.iter_mut().zip(names) {
            if let Some(v) = line.strip_prefix(name) {
                *slot = v
                    .trim()
                    .parse::<i64>()
                    .ok()
                    .and_then(|n| usize::try_from(n).ok());
            }
        }
        pos = line_end;
        while pos < data.len() && (data[pos] == b'\n' || data[pos] == b'\r') {
            pos += 1;
        }
    }
    let range = |s: Option<usize>, e: Option<usize>| match (s, e) {
        (Some(s), Some(e)) if s <= e && e <= data.len() => Some(&data[s..e]),
        _ => None,
    };
    let html = range(fields[2], fields[3]).or_else(|| range(fields[0], fields[1]))?;
    Some(normalize_html(html))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_loses_trailing_nuls_and_carriage_returns() {
        assert_eq!(normalize_text(b"a\r\nb\rc\n\0\0"), b"a\nb\rc\n");
        assert_eq!(normalize_text(b""), b"");
    }

    #[test]
    fn utf16_text_round_trips_with_crlf() {
        let units = text_to_utf16("a\n\u{d55c}\r\nb".as_bytes());
        let want: Vec<u16> = "a\r\n\u{d55c}\r\nb\0".encode_utf16().collect();
        assert_eq!(units, want);
        assert_eq!(utf16_to_text(&units), "a\n\u{d55c}\nb".as_bytes());
        let mut tail = units.clone();
        tail.extend_from_slice(&[b'x' as u16, 0]);
        assert_eq!(utf16_to_text(&tail), "a\n\u{d55c}\nb".as_bytes());
    }

    #[test]
    fn utf16_html_is_read_as_utf8() {
        let mut le = vec![0xff, 0xfe];
        le.extend(
            "<b>\u{fc}</b>\r\n"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        assert_eq!(normalize_html(&le), "<b>\u{fc}</b>\n".as_bytes());
        let mut be = vec![0xfe, 0xff];
        be.extend("<i>x</i>".encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(normalize_html(&be), b"<i>x</i>");
        assert_eq!(
            normalize_html("<p>\u{d55c}</p>".as_bytes()),
            "<p>\u{d55c}</p>".as_bytes()
        );
    }

    fn offsets(cf: &[u8]) -> Vec<usize> {
        let s = std::str::from_utf8(cf).unwrap();
        ["StartHTML:", "EndHTML:", "StartFragment:", "EndFragment:"]
            .iter()
            .map(|k| {
                let i = s.find(k).unwrap() + k.len();
                s[i..i + 10].parse().unwrap()
            })
            .collect()
    }

    #[test]
    fn a_fragment_is_wrapped_and_read_back() {
        let frag = "<b>\u{d55c}\u{ae00}</b> & more";
        let cf = to_cf_html(frag.as_bytes());
        assert_eq!(cf.last(), Some(&0));
        let o = offsets(&cf);
        let body = &cf[..cf.len() - 1];
        assert_eq!(o[1], body.len());
        assert!(body[o[0]..].starts_with(b"<html><body><!--StartFragment-->"));
        assert_eq!(&body[o[2]..o[3]], frag.as_bytes());
        assert_eq!(from_cf_html(&cf).unwrap(), frag.as_bytes());
    }

    #[test]
    fn a_document_keeps_its_body() {
        let doc = "<html><head><title>t</title></head><BODY class=x>\n<p>hi</p>\n</body></html>";
        let cf = to_cf_html(doc.as_bytes());
        let o = offsets(&cf);
        assert_eq!(&cf[o[2]..o[3]], b"\n<p>hi</p>\n");
        assert!(
            cf[o[0]..].starts_with(
                b"<html><head><title>t</title></head><BODY class=x><!--StartFragment-->"
            )
        );
        assert_eq!(from_cf_html(&cf).unwrap(), b"\n<p>hi</p>\n");
    }

    #[test]
    fn markers_already_there_are_used() {
        let doc = "<html><body>a<!--StartFragment--><i>b</i><!--EndFragment-->c</body></html>";
        let cf = to_cf_html(doc.as_bytes());
        let o = offsets(&cf);
        assert_eq!(&cf[o[0]..o[1]], doc.as_bytes());
        assert_eq!(&cf[o[2]..o[3]], b"<i>b</i>");
        assert_eq!(from_cf_html(&cf).unwrap(), b"<i>b</i>");
    }

    #[test]
    fn cf_html_from_other_programs_is_read() {
        // As a browser writes it: version 1.0 header, CRLF, offsets to the markers.
        let doc = "<html>\r\n<body>\r\n<!--StartFragment--><a href=\"x\">link</a><!--EndFragment-->\r\n</body>\r\n</html>";
        let head_len = "Version:1.0\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\nSourceURL:https://example.org/\r\n".len();
        let fs = head_len + doc.find("<a ").unwrap();
        let fe = head_len + doc.find("<!--EndFragment").unwrap();
        let cf = format!(
            "Version:1.0\r\nStartHTML:{head_len:010}\r\nEndHTML:{:010}\r\nStartFragment:{fs:010}\r\nEndFragment:{fe:010}\r\nSourceURL:https://example.org/\r\n{doc}\0",
            head_len + doc.len()
        );
        assert_eq!(
            from_cf_html(cf.as_bytes()).unwrap(),
            b"<a href=\"x\">link</a>"
        );

        // Fragment offsets out of range: the whole HTML.
        let bad = format!(
            "Version:0.9\r\nStartHTML:0000000105\r\nEndHTML:{:010}\r\nStartFragment:0000099999\r\nEndFragment:0000000001\r\n<p>x</p>",
            105 + 8
        );
        assert_eq!(bad.find("<p>"), Some(105));
        assert_eq!(from_cf_html(bad.as_bytes()).unwrap(), b"<p>x</p>");

        // StartHTML -1 (no context) with a sound fragment.
        let mut neg = String::from("Version:1.0\r\nStartHTML:-1\r\nEndHTML:-1\r\nStartFragment:");
        let tail_len = "0000000000\r\nEndFragment:0000000000\r\n".len();
        let fs = neg.len() + tail_len;
        neg.push_str(&format!(
            "{fs:010}\r\nEndFragment:{:010}\r\n<i>y</i>",
            fs + 8
        ));
        assert_eq!(from_cf_html(neg.as_bytes()).unwrap(), b"<i>y</i>");

        assert_eq!(from_cf_html(b"Version:0.9\r\n<p>no offsets</p>"), None);
        assert_eq!(from_cf_html(b""), None);
    }
}
