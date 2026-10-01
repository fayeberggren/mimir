pub fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(14695981039346656037, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(1099511628211)
    })
}
pub fn version(bytes: &[u8]) -> String {
    format!("fnv1a64:{:016x}:{}", fnv(bytes), bytes.len())
}
#[derive(Clone)]
pub(super) struct Line {
    pub(super) start: usize,
    pub(super) body_end: usize,
    pub(super) end: usize,
}
pub(super) fn lines(content: &str) -> Vec<Line> {
    let bytes = content.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' || bytes[i] == b'\n' {
            let body_end = i;
            i += 1;
            if bytes[body_end] == b'\r' && bytes.get(i) == Some(&b'\n') {
                i += 1;
            }
            out.push(Line {
                start,
                body_end,
                end: i,
            });
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        out.push(Line {
            start,
            body_end: bytes.len(),
            end: bytes.len(),
        });
    }
    out
}
pub(super) fn eol(content: &str) -> &'static str {
    let mut lf = 0;
    let mut crlf = 0;
    let mut other = 0;
    for l in lines(content) {
        match &content[l.body_end..l.end] {
            "\n" => lf += 1,
            "\r\n" => crlf += 1,
            "\r" => other += 1,
            _ => {}
        }
    }
    if usize::from(lf > 0) + usize::from(crlf > 0) + usize::from(other > 0) > 1 {
        "mixed"
    } else if crlf > 0 {
        "crlf"
    } else if lf > 0 {
        "lf"
    } else if other > 0 {
        "other"
    } else {
        "none"
    }
}
pub(super) fn preferred_eol(content: &str) -> &'static str {
    let list = lines(content);
    let crlf = list
        .iter()
        .filter(|l| &content[l.body_end..l.end] == "\r\n")
        .count();
    if crlf > list.len() / 2 { "\r\n" } else { "\n" }
}
pub(super) fn normalize_eol(s: &str, eol: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', eol)
}
