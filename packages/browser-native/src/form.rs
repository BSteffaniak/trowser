//! Form submission: the request a submitted form makes (HTML "form
//! submission algorithm", without file inputs).
//!
//! The engine reports a submitted form's resolved action, method and
//! successful controls; this module turns them into the navigation the
//! daemon performs: a GET to the action with the fields as its query, or a
//! POST whose body is encoded per the form's `enctype`
//! (`application/x-www-form-urlencoded`, `multipart/form-data` or
//! `text/plain`).

use std::fmt::Write as _;

/// A form's `method`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormMethod {
    /// `get`: the fields become the action URL's query.
    Get,
    /// `post`: the fields are the request body.
    Post,
}

/// A form's `enctype`, which encodes POST bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FormEnctype {
    /// `application/x-www-form-urlencoded` (the default and the fallback for
    /// unknown values).
    #[default]
    UrlEncoded,
    /// `multipart/form-data`.
    Multipart,
    /// `text/plain`.
    TextPlain,
}

impl FormEnctype {
    /// The enctype an `enctype` attribute value names (ASCII
    /// case-insensitive; missing or invalid values are url-encoded).
    #[must_use]
    pub fn parse(value: Option<&str>) -> Self {
        match value
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("multipart/form-data") => Self::Multipart,
            Some("text/plain") => Self::TextPlain,
            _ => Self::UrlEncoded,
        }
    }
}

/// A submitted form, ready to navigate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormSubmission {
    /// The resolved action URL (the document URL when the form has none).
    pub action: String,
    /// The method.
    pub method: FormMethod,
    /// How a POST body is encoded.
    pub enctype: FormEnctype,
    /// Successful controls' names and values in document order (file inputs
    /// are not included).
    pub fields: Vec<(String, String)>,
}

/// An encoded request body and its `Content-Type`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormBody {
    /// The `Content-Type` header value.
    pub content_type: String,
    /// The body bytes.
    pub bytes: Vec<u8>,
}

impl FormSubmission {
    /// The URL a GET submission navigates to: the action with its query
    /// replaced by the url-encoded fields and its fragment dropped.
    #[must_use]
    pub fn get_url(&self) -> String {
        get_submission_url(&self.action, None, &self.fields)
    }

    /// The URL a POST submission is sent to: the action without its
    /// fragment.
    #[must_use]
    pub fn post_url(&self) -> String {
        self.action
            .split('#')
            .next()
            .unwrap_or(&self.action)
            .to_string()
    }

    /// The POST body for the form's enctype.
    #[must_use]
    pub fn body(&self) -> FormBody {
        match self.enctype {
            FormEnctype::UrlEncoded => FormBody {
                content_type: "application/x-www-form-urlencoded".to_string(),
                bytes: urlencoded(&self.fields).into_bytes(),
            },
            FormEnctype::Multipart => {
                let boundary = multipart_boundary(&self.fields);
                FormBody {
                    content_type: format!("multipart/form-data; boundary={boundary}"),
                    bytes: multipart(&self.fields, &boundary),
                }
            }
            FormEnctype::TextPlain => FormBody {
                content_type: "text/plain;charset=UTF-8".to_string(),
                bytes: text_plain(&self.fields).into_bytes(),
            },
        }
    }
}

/// The URL a GET form submission navigates to: `action` (or `current` when
/// the form has none) with its query replaced by the `application/x-www-form-urlencoded`
/// `fields`. Fragments are dropped, as browsers do.
#[must_use]
pub fn get_submission_url(
    current: &str,
    action: Option<&str>,
    fields: &[(String, String)],
) -> String {
    let target = action
        .filter(|action| !action.is_empty())
        .unwrap_or(current);
    let target = target.split('#').next().unwrap_or(target);
    let target = target.split('?').next().unwrap_or(target);
    format!("{target}?{}", urlencoded(fields))
}

/// Line breaks in a submitted value normalized to CRLF, as the
/// "converting an entry list to a list of name-value pairs" step does.
fn crlf(text: &str) -> String {
    if !text.contains(['\r', '\n']) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("\r\n");
            }
            '\n' => out.push_str("\r\n"),
            other => out.push(other),
        }
    }
    out
}

/// The `application/x-www-form-urlencoded` serialization of `fields`.
#[must_use]
pub fn urlencoded(fields: &[(String, String)]) -> String {
    fields
        .iter()
        .map(|(name, value)| format!("{}={}", form_encode(&crlf(name)), form_encode(&crlf(value))))
        .collect::<Vec<_>>()
        .join("&")
}

/// `application/x-www-form-urlencoded` byte serialization.
fn form_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b' ' => out.push('+'),
            b'*' | b'-' | b'.' | b'_' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => {
                out.push(char::from(byte));
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// The `text/plain` serialization: one `name=value` line per field.
#[must_use]
pub fn text_plain(fields: &[(String, String)]) -> String {
    fields.iter().fold(String::new(), |mut out, (name, value)| {
        let _ = write!(out, "{}={}\r\n", crlf(name), crlf(value));
        out
    })
}

/// A multipart boundary that occurs in no field: derived from the fields'
/// contents (so submissions are reproducible) and lengthened until unique.
#[must_use]
pub fn multipart_boundary(fields: &[(String, String)]) -> String {
    // FNV-1a over the fields.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (name, value) in fields {
        for byte in name.bytes().chain([0]).chain(value.bytes()).chain([0]) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    let mut boundary = format!("----trowserFormBoundary{hash:016x}");
    while fields
        .iter()
        .any(|(name, value)| name.contains(&boundary) || value.contains(&boundary))
    {
        hash = hash.wrapping_mul(0x0100_0000_01b3).wrapping_add(1);
        let _ = write!(boundary, "{:x}", hash & 0xffff);
    }
    boundary
}

/// A field name as a quoted multipart `name` parameter: `"`, CR and LF are
/// percent-encoded, as the HTML standard specifies.
fn multipart_name(name: &str) -> String {
    crlf(name)
        .replace('"', "%22")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// The `multipart/form-data` body of `fields` with `boundary`.
#[must_use]
pub fn multipart(fields: &[(String, String)], boundary: &str) -> Vec<u8> {
    let mut body = String::new();
    for (name, value) in fields {
        let _ = write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n",
            multipart_name(name),
            crlf(value)
        );
    }
    let _ = write!(body, "--{boundary}--\r\n");
    body.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::{FormEnctype, FormMethod, FormSubmission, get_submission_url};

    fn fields(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect()
    }

    fn submission(enctype: FormEnctype, pairs: &[(&str, &str)]) -> FormSubmission {
        FormSubmission {
            action: "https://x.test/post?keep=1#frag".to_string(),
            method: FormMethod::Post,
            enctype,
            fields: fields(pairs),
        }
    }

    #[test]
    fn get_submissions_replace_the_query() {
        let fields = fields(&[("q", "rust & c++"), ("lang", "é")]);
        assert_eq!(
            get_submission_url(
                "https://x.test/a?old=1#top",
                Some("https://x.test/search?x=2"),
                &fields
            ),
            "https://x.test/search?q=rust+%26+c%2B%2B&lang=%C3%A9"
        );
        assert_eq!(
            get_submission_url("https://x.test/a?old=1#top", None, &[]),
            "https://x.test/a?"
        );
    }

    #[test]
    fn enctypes_parse_case_insensitively() {
        assert_eq!(FormEnctype::parse(None), FormEnctype::UrlEncoded);
        assert_eq!(
            FormEnctype::parse(Some(" Multipart/Form-Data ")),
            FormEnctype::Multipart
        );
        assert_eq!(
            FormEnctype::parse(Some("TEXT/PLAIN")),
            FormEnctype::TextPlain
        );
        assert_eq!(
            FormEnctype::parse(Some("application/json")),
            FormEnctype::UrlEncoded
        );
    }

    #[test]
    fn urlencoded_bodies_normalize_line_breaks() {
        let form = submission(
            FormEnctype::UrlEncoded,
            &[("name", "Ada Lovelace"), ("note", "a\nb\r\nc")],
        );
        let body = form.body();
        assert_eq!(body.content_type, "application/x-www-form-urlencoded");
        assert_eq!(
            String::from_utf8(body.bytes).unwrap(),
            "name=Ada+Lovelace&note=a%0D%0Ab%0D%0Ac"
        );
        assert_eq!(form.post_url(), "https://x.test/post?keep=1");
    }

    #[test]
    fn multipart_bodies_quote_names_and_end_with_the_boundary() {
        let form = submission(
            FormEnctype::Multipart,
            &[("a\"b", "one\ntwo"), ("empty", "")],
        );
        let body = form.body();
        let boundary = body
            .content_type
            .strip_prefix("multipart/form-data; boundary=")
            .expect("boundary")
            .to_string();
        assert_eq!(
            String::from_utf8(body.bytes).unwrap(),
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"a%22b\"\r\n\r\none\r\ntwo\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"empty\"\r\n\r\n\r\n\
                 --{boundary}--\r\n"
            )
        );
        // Deterministic, and never inside a value.
        assert_eq!(
            form.body().content_type,
            format!("multipart/form-data; boundary={boundary}")
        );
        let tricky = submission(FormEnctype::Multipart, &[("x", &boundary)]);
        let other = tricky.body().content_type;
        assert!(!other.ends_with(&format!("={boundary}")));
    }

    #[test]
    fn text_plain_bodies_are_lines() {
        let body = submission(FormEnctype::TextPlain, &[("a", "1"), ("b", "x y")]).body();
        assert_eq!(body.content_type, "text/plain;charset=UTF-8");
        assert_eq!(String::from_utf8(body.bytes).unwrap(), "a=1\r\nb=x y\r\n");
    }
}
