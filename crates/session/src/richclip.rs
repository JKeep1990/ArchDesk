//! Rich clipboard formats (RTF, CF_HTML): size limit and sanitizing on the
//! receiving side, before anything reaches the local clipboard. RTF loses
//! embedded objects and field instructions (DDE/INCLUDE*: the shown field
//! result stays); HTML loses scripts, frames, plugins, event handlers and
//! script URLs, and gets a fresh CF_HTML header.

/// Largest RTF/HTML clipboard payload accepted (each way).
pub const RICH_MAX: usize = 4 * 1024 * 1024;

/// RTF control words whose whole group is dropped.
const RTF_DROP: [&str; 6] = [
    "object",
    "objdata",
    "objclass",
    "datastore",
    "fldinst",
    "xmlopen",
];

/// Sanitized RTF, or None when it is not RTF or too large.
pub fn sanitize_rtf(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() > RICH_MAX || !data.starts_with(b"{\\rtf") {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let c = data[i];
        if c == b'\\' && i + 1 < data.len() {
            // Escapes and control words are copied as they are.
            out.extend_from_slice(&data[i..i + 2]);
            i += 2;
            continue;
        }
        if c == b'{' && drop_group(&data[i + 1..]) {
            i = group_end(data, i);
            continue;
        }
        out.push(c);
        i += 1;
    }
    Some(out)
}

/// Does the group whose body starts at `body` begin with a dropped word?
fn drop_group(body: &[u8]) -> bool {
    let mut b = body;
    if b.starts_with(b"\\*") {
        b = &b[2..];
    }
    while b.first().is_some_and(|c| c.is_ascii_whitespace()) {
        b = &b[1..];
    }
    let Some(rest) = b.strip_prefix(b"\\") else {
        return false;
    };
    let word: Vec<u8> = rest
        .iter()
        .take_while(|c| c.is_ascii_alphabetic())
        .copied()
        .collect();
    RTF_DROP.iter().any(|d| d.as_bytes() == word.as_slice())
}

/// Index just past the group opened at `open` (or the end of the data).
fn group_end(data: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    let mut i = open;
    while i < data.len() {
        match data[i] {
            b'\\' => i += 1,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    data.len()
}

/// Elements removed together with their content.
const HTML_DROP_BLOCK: [&str; 8] = [
    "script", "iframe", "object", "applet", "noscript", "frameset", "template", "svg",
];
/// Elements removed (tag only; void or harmless content).
const HTML_DROP_TAG: [&str; 7] = ["embed", "frame", "link", "meta", "base", "form", "param"];

/// Sanitized CF_HTML ("HTML Format"), or None when it has no fragment or is too large.
pub fn sanitize_cf_html(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() > RICH_MAX {
        return None;
    }
    let text = String::from_utf8_lossy(data);
    let fragment = cf_html_fragment(&text)?;
    Some(cf_html(&sanitize_html(fragment)).into_bytes())
}

/// The fragment of a CF_HTML block (header offsets, else the comment markers).
pub fn cf_html_fragment(text: &str) -> Option<&str> {
    let num = |key: &str| -> Option<usize> {
        let at = text.find(key)? + key.len();
        let digits: String = text[at..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().ok()
    };
    if let (Some(s), Some(e)) = (num("StartFragment:"), num("EndFragment:"))
        && s <= e
        && e <= text.len()
        && let Some(f) = text.get(s..e)
    {
        return Some(f);
    }
    let s = text.find("<!--StartFragment-->")? + "<!--StartFragment-->".len();
    let e = text[s..].find("<!--EndFragment-->")? + s;
    Some(&text[s..e])
}

/// A CF_HTML block around `fragment` with correct byte offsets.
pub fn cf_html(fragment: &str) -> String {
    const HEAD: &str = "Version:0.9\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n";
    let pre = "<html><body>\r\n<!--StartFragment-->";
    let post = "<!--EndFragment-->\r\n</body></html>";
    let start_html = HEAD.len();
    let start_frag = start_html + pre.len();
    let end_frag = start_frag + fragment.len();
    let end_html = end_frag + post.len();
    format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_frag:010}\r\nEndFragment:{end_frag:010}\r\n{pre}{fragment}{post}"
    )
}

/// Removes active content from an HTML fragment (tag-level, conservative).
pub fn sanitize_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        rest = &rest[lt..];
        if let Some(c) = rest.strip_prefix("<!--") {
            // Comments (incl. conditional ones) are dropped.
            rest = c.find("-->").map_or("", |e| &c[e + 3..]);
            continue;
        }
        let Some(gt) = tag_end(rest) else {
            // Unterminated tag: drop the rest.
            rest = "";
            break;
        };
        let tag = &rest[1..gt];
        rest = &rest[gt + 1..];
        let closing = tag.starts_with('/');
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == ':')
            .collect::<String>()
            .to_ascii_lowercase();
        if name.is_empty() {
            // "<!DOCTYPE", "<?xml", stray "<": dropped.
            continue;
        }
        if HTML_DROP_BLOCK.contains(&name.as_str()) {
            if !closing && !tag.ends_with('/') {
                rest = skip_block(rest, &name);
            }
            continue;
        }
        if HTML_DROP_TAG.contains(&name.as_str()) {
            continue;
        }
        if closing {
            out.push_str("</");
            out.push_str(&name);
            out.push('>');
            continue;
        }
        out.push('<');
        out.push_str(&name);
        for (k, v) in attributes(&tag[name.len()..]) {
            if !attribute_ok(&k, v.as_deref()) {
                continue;
            }
            out.push(' ');
            out.push_str(&k);
            if let Some(v) = v {
                out.push_str("=\"");
                out.push_str(&v.replace('"', "&quot;"));
                out.push('"');
            }
        }
        if tag.trim_end().ends_with('/') {
            out.push_str(" /");
        }
        out.push('>');
    }
    out.push_str(rest);
    out
}

/// Index of the '>' closing the tag at the start of `s` (quotes respected).
fn tag_end(s: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in s.char_indices().skip(1) {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => return Some(i),
            _ => {}
        }
    }
    None
}

/// The text after the closing tag of `name` (case-insensitive), or "".
fn skip_block<'a>(s: &'a str, name: &str) -> &'a str {
    let lower = s.to_ascii_lowercase();
    let close = format!("</{name}");
    match lower.find(&close) {
        Some(at) => match s[at..].find('>') {
            Some(gt) => &s[at + gt + 1..],
            None => "",
        },
        None => "",
    }
}

/// Attributes of a tag body: (lowercase name, unquoted value).
fn attributes(body: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let b: Vec<char> = body.chars().collect();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_whitespace() || b[i] == '/') {
            i += 1;
        }
        let start = i;
        while i < b.len() && !b[i].is_whitespace() && b[i] != '=' && b[i] != '/' {
            i += 1;
        }
        if start == i {
            i += 1;
            continue;
        }
        let name: String = b[start..i].iter().collect::<String>().to_ascii_lowercase();
        while i < b.len() && b[i].is_whitespace() {
            i += 1;
        }
        let mut value = None;
        if i < b.len() && b[i] == '=' {
            i += 1;
            while i < b.len() && b[i].is_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == '"' || b[i] == '\'') {
                let q = b[i];
                i += 1;
                let s = i;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                value = Some(b[s..i.min(b.len())].iter().collect());
                i += 1;
            } else {
                let s = i;
                while i < b.len() && !b[i].is_whitespace() {
                    i += 1;
                }
                value = Some(b[s..i].iter().collect());
            }
        }
        out.push((name, value));
    }
    out
}

fn attribute_ok(name: &str, value: Option<&str>) -> bool {
    if name.starts_with("on") || name == "formaction" || name == "srcdoc" {
        return false;
    }
    if let Some(v) = value {
        let v: String = v
            .chars()
            .filter(|c| !c.is_whitespace() && !c.is_control())
            .collect::<String>()
            .to_ascii_lowercase();
        if v.starts_with("javascript:") || v.starts_with("vbscript:") {
            return false;
        }
        if v.starts_with("data:") && !(name == "src" && v.starts_with("data:image/")) {
            return false;
        }
        if name == "style" && (v.contains("expression(") || v.contains("url(javascript")) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtf_keeps_text_and_drops_objects_and_fields() {
        let rtf = br"{\rtf1\ansi {\b bold\}} {\object\objemb{\*\objdata 0102}}{\field{\*\fldinst DDEAUTO c:\\x}{\fldrslt shown}} end}";
        let out = String::from_utf8(sanitize_rtf(rtf).unwrap()).unwrap();
        assert!(out.contains(r"{\b bold\}}"));
        assert!(out.contains("shown") && out.contains("end"));
        assert!(!out.contains("objdata") && !out.contains("DDEAUTO") && !out.contains("object"));
        assert!(sanitize_rtf(b"not rtf").is_none());
        assert!(sanitize_rtf(&vec![b'{'; RICH_MAX + 1]).is_none());
    }

    #[test]
    fn html_loses_active_content() {
        let h = r#"<p onclick="x()" class=a>Hi <b>there</b></p><script>alert(1)</script><a href=" javascript:evil()">l</a><img src="data:image/png;base64,AA" onerror='y'><iframe src=x></iframe><!-- c --><a href="https://ok">ok</a>"#;
        let s = sanitize_html(h);
        assert_eq!(
            s,
            r#"<p class="a">Hi <b>there</b></p><a>l</a><img src="data:image/png;base64,AA"><a href="https://ok">ok</a>"#
        );
    }

    #[test]
    fn cf_html_round_trip_has_valid_offsets() {
        let block = cf_html("<b>x</b>");
        assert_eq!(cf_html_fragment(&block), Some("<b>x</b>"));
        let src = cf_html("<i>a</i><script>b</script>");
        let out = String::from_utf8(sanitize_cf_html(src.as_bytes()).unwrap()).unwrap();
        assert_eq!(cf_html_fragment(&out), Some("<i>a</i>"));
        // Markers only (no usable offsets).
        let m = "Version:0.9\r\n<html><!--StartFragment--><u>m</u><!--EndFragment--></html>";
        assert_eq!(cf_html_fragment(m), Some("<u>m</u>"));
        assert!(sanitize_cf_html(b"no fragment here").is_none());
    }
}
