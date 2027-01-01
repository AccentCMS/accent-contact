//! Contact form plugin for Accent CMS, on the WebAssembly Component Model.
//!
//! Implements the `host-services-route-plugin` world:
//!
//! - `content-hooks::on-render` injects a hidden CSRF token into every
//!   `<form>` element of the rendered page.
//! - `routes::handle` handles `POST /contact-submit`: refuses a form that
//!   another site sent, validates the CSRF token and form fields, then hands the message to the host's built-in SMTP
//!   service through the typed `host-services::send-mail` capability.
//!
//! The typed WIT records (`content-input`, `request`/`response`, `mail`)
//! replace the hand-written JSON envelope structs the Extism version carried;
//! config arrives through the always-granted `config` capability rather than
//! `extism_pdk::config::get`. The plugin needs no network capability and no
//! `server_port`: the former outbound-HTTP call to the host's own
//! `/_internal/smtp/send` bridge is retired in favour of the direct typed
//! import.

#[allow(warnings)]
mod bindings;

use bindings::accent::plugin::config;
use bindings::accent::plugin::host_services::{self, HostError, Mail};
use bindings::accent::plugin::logging::{self, LogLevel};
use bindings::exports::accent::plugin::content_hooks::{ContentInput, Guest as ContentHooks};
use bindings::exports::accent::plugin::routes::{Guest as Routes, Request, Response};

// Feature f210 (Component Model port of the f138c contact-form plugin);
// Feature f270 (SMTP bridge call replaced by the host-services capability).
/// The unit struct the host instantiates. Its `Guest` impls are the plugin.
struct Component;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// Parsed `application/x-www-form-urlencoded` submission.
struct FormData {
    name: String,
    email: String,
    message: String,
    csrf_token: String,
}

// ---------------------------------------------------------------------------
// CSRF token
// ---------------------------------------------------------------------------

/// The `csrf_secret` of the site. `None` when the config has none, has an
/// empty one, or has a `${NAME}` whose variable is not in the environment.
/// The host leaves such a placeholder in the value.
fn usable_secret(configured: Option<String>) -> Option<String> {
    configured.filter(|secret| {
        let placeholder = secret
            .split_once("${")
            .is_some_and(|(_, rest)| rest.contains('}'));
        !secret.trim().is_empty() && !placeholder
    })
}

/// Log an error when the site has no `csrf_secret` of its own.
fn report_missing_secret() {
    if usable_secret(config::get("csrf_secret")).is_none() {
        logging::log(
            LogLevel::Error,
            "the contact form has no `csrf_secret`, so its security token is the same on \
             each site with no secret. Set `plugins.config.accent-contact.csrf_secret` to a \
             random value",
        );
    }
}

/// Derive the per-site CSRF token from the `csrf_secret` config value (a
/// deterministic FNV-style hash, matching the previous Extism behaviour).
///
/// The token is the same for each visitor, and it has no time in it: the
/// server keeps a rendered page in its cache, and a page with an old token
/// would refuse each form. [`from_another_site`] is the check that stops a
/// form of another site.
fn generate_csrf_token() -> String {
    let secret = usable_secret(config::get("csrf_secret"))
        .unwrap_or_else(|| "accent-contact-default".into());
    let mut hash: u64 = 0;
    for byte in secret.as_bytes() {
        hash = hash.wrapping_mul(31).wrapping_add(u64::from(*byte));
    }
    format!("{hash:016x}")
}

/// Constant-time comparison of a submitted token against the expected one.
fn validate_csrf_token(token: &str) -> bool {
    let expected = generate_csrf_token();
    if token.len() != expected.len() {
        return false;
    }
    let mut result = 0u8;
    for (a, b) in token.bytes().zip(expected.bytes()) {
        result |= a ^ b;
    }
    result == 0
}

/// Whether a page of another site sent the request, by the headers that a
/// browser sets and that a page cannot change.
///
/// `Sec-Fetch-Site` gives the answer on HTTPS and on localhost, also behind a
/// proxy that changes `Host`. On plain HTTP, and from an older browser, there
/// is only `Origin`, or else `Referer`. It must name the host of the request,
/// or the public host that a proxy gives in `X-Forwarded-Host` or `Forwarded`.
/// A request with none of these headers passes: a script sends it, or a
/// browser that hides where the visitor comes from.
// Bug b846
fn from_another_site(headers: &[(String, String)]) -> bool {
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
            .filter(|value| !value.is_empty())
    };
    if let Some(site) = header("sec-fetch-site") {
        return site != "same-origin" && site != "none";
    }
    let Some(source) = header("origin").or_else(|| header("referer")) else {
        return false;
    };
    let Some(source) = authority_of(source) else {
        return true;
    };
    // The first value of a list is the one of the outermost proxy.
    let first = |name| header(name).and_then(|value| value.split(',').next());
    !["host", "x-forwarded-host"]
        .into_iter()
        .filter_map(first)
        .chain(first("forwarded").and_then(forwarded_host))
        .any(|host| without_default_port(host.trim()) == source)
}

/// The host and the port of a URL or an origin. `None` for a value without a
/// scheme, as `null`.
fn authority_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = rest[..end].rsplit('@').next().unwrap_or_default();
    (!authority.is_empty()).then(|| without_default_port(authority))
}

/// A host and port in lower case, without the default port of HTTP or HTTPS.
/// A browser leaves that port out of `Origin`, and a proxy can write it.
fn without_default_port(authority: &str) -> String {
    let lower = authority.to_ascii_lowercase();
    lower
        .strip_suffix(":443")
        .or_else(|| lower.strip_suffix(":80"))
        .unwrap_or(&lower)
        .to_string()
}

/// The `host` parameter of one element of a `Forwarded` header, without
/// quotes.
fn forwarded_host(element: &str) -> Option<&str> {
    element.split(';').find_map(|pair| {
        let (name, host) = pair.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("host")
            .then(|| host.trim().trim_matches('"'))
    })
}

/// Inject a hidden `_csrf` field after every opening `<form ...>` tag.
fn inject_csrf(content: &str) -> String {
    let csrf_token = generate_csrf_token();
    let csrf_field = format!(r#"<input type="hidden" name="_csrf" value="{csrf_token}">"#);

    let mut result = String::with_capacity(content.len() + 200);
    let mut remaining = content;
    while let Some(pos) = remaining.to_lowercase().find("<form") {
        let after_form = &remaining[pos..];
        if let Some(close) = after_form.find('>') {
            result.push_str(&remaining[..pos + close + 1]);
            result.push_str(&csrf_field);
            remaining = &remaining[pos + close + 1..];
        } else {
            result.push_str(remaining);
            remaining = "";
        }
    }
    result.push_str(remaining);
    result
}

// ---------------------------------------------------------------------------
// content-hooks
// ---------------------------------------------------------------------------

impl ContentHooks for Component {
    /// Pass raw markdown through unchanged (CSRF injection happens on render).
    fn on_page_load(input: ContentInput) -> Result<String, String> {
        Ok(input.content)
    }

    /// Inject a CSRF token into the rendered HTML's forms.
    fn on_render(input: ContentInput) -> Result<String, String> {
        Ok(inject_csrf(&input.content))
    }
}

// ---------------------------------------------------------------------------
// routes: POST /contact-submit
// ---------------------------------------------------------------------------

impl Routes for Component {
    fn handle(req: Request) -> Result<Response, String> {
        if req.method != "POST" || req.path != "/contact-submit" {
            return Ok(Response {
                status: 404,
                headers: vec![],
                body: "Not found".to_string(),
            });
        }

        let form = match parse_form_data(&req.body) {
            Ok(f) => f,
            Err(reason) => return Ok(redirect_error(&reason)),
        };

        if !validate_csrf_token(&form.csrf_token) {
            return Ok(redirect_error("csrf"));
        }
        // The token comes first, so a request with no token writes no log.
        if from_another_site(&req.headers) {
            logging::log(
                LogLevel::Warn,
                "refused a contact form: the browser says that a page of another site sent \
                 it. If it was your site, let the proxy send the public host in \
                 `X-Forwarded-Host`",
            );
            return Ok(redirect_error("csrf"));
        }
        report_missing_secret();
        if form.name.trim().is_empty() {
            return Ok(redirect_error("name"));
        }
        if form.email.trim().is_empty() || !form.email.contains('@') {
            return Ok(redirect_error("email"));
        }
        if form.message.trim().is_empty() {
            return Ok(redirect_error("message"));
        }

        let to_email = config::get("to_email").unwrap_or_else(|| "admin@example.com".into());
        let subject_prefix = config::get("subject_prefix").unwrap_or_else(|| "[Contact] ".into());

        let subject = format!("{subject_prefix}{}", form.name);
        let body_text = format!(
            "Name: {}\nEmail: {}\n\nMessage:\n{}",
            form.name, form.email, form.message
        );
        let body_html = format!(
            "<h2>Contact Form Submission</h2>\
             <p><strong>Name:</strong> {}</p>\
             <p><strong>Email:</strong> {}</p>\
             <hr>\
             <p>{}</p>",
            html_escape(&form.name),
            html_escape(&form.email),
            html_escape(&form.message).replace('\n', "<br>")
        );

        // Hand the message to the host's SMTP service through the typed
        // host-services capability. The host knows who is calling; no bridge
        // URL, no server_port, no JSON envelope.
        let mail = Mail {
            to: vec![to_email],
            subject,
            body_text,
            body_html: Some(body_html),
        };
        if let Err(e) = host_services::send_mail(&mail) {
            return Ok(Response {
                status: 302,
                headers: vec![(
                    "Location".to_string(),
                    format!("/contact?error=smtp&detail={}", host_error_code(&e)),
                )],
                body: String::new(),
            });
        }

        Ok(Response {
            status: 302,
            headers: vec![("Location".to_string(), "/contact-sent".to_string())],
            body: String::new(),
        })
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn redirect_error(reason: &str) -> Response {
    Response {
        status: 302,
        headers: vec![("Location".to_string(), format!("/contact?error={reason}"))],
        body: String::new(),
    }
}

/// Stable short code for a host-service failure, carried in the redirect's
/// `detail` query parameter (the typed replacement for the bridge's HTTP
/// status code).
fn host_error_code(e: &HostError) -> &'static str {
    match e {
        HostError::NotPermitted(_) => "not-permitted",
        HostError::NotConfigured(_) => "not-configured",
        HostError::InvalidRequest(_) => "invalid-request",
        HostError::RateLimited(_) => "rate-limited",
        HostError::Internal(_) => "internal",
    }
}

fn parse_form_data(body: &str) -> Result<FormData, String> {
    let mut name = String::new();
    let mut email = String::new();
    let mut message = String::new();
    let mut csrf_token = String::new();

    for pair in body.split('&') {
        let mut parts = pair.splitn(2, '=');
        let key = parts.next().unwrap_or("");
        let value = parts.next().unwrap_or("");
        let decoded = url_decode(value);

        match key {
            "name" => name = decoded,
            "email" => email = decoded,
            "message" => message = decoded,
            "_csrf" => csrf_token = decoded,
            _ => {}
        }
    }

    if csrf_token.is_empty() {
        return Err("csrf".into());
    }

    Ok(FormData {
        name,
        email,
        message,
        csrf_token,
    })
}

/// Percent-decode an `application/x-www-form-urlencoded` value.
///
/// Decoded `%XX` escapes are accumulated as raw **bytes** and the whole buffer
/// is interpreted as UTF-8 at the end, so multi-byte sequences reassemble
/// correctly: `%C3%A9` -> "é". Malformed escapes are emitted verbatim, and any
/// leftover bytes that are not valid UTF-8 fall back to the replacement
/// character rather than panicking.
fn url_decode(input: &str) -> String {
    let input = input.replace('+', " ");
    let mut bytes = Vec::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            let hex: String = chars.by_ref().take(2).collect();
            if hex.len() == 2 {
                if let Ok(byte) = u8::from_str_radix(&hex, 16) {
                    bytes.push(byte);
                    continue;
                }
            }
            bytes.push(b'%');
            bytes.extend_from_slice(hex.as_bytes());
        } else {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// Wires `Component` into the generated component exports. Required by
// cargo-component; keep it as the last item in the crate.
bindings::export!(Component with_types_in bindings);

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether a request with `headers` comes from another site.
    fn refused(headers: &[(&str, &str)]) -> bool {
        let headers: Vec<(String, String)> = headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        from_another_site(&headers)
    }

    // Bug b846
    #[test]
    fn a_form_of_another_site_is_refused() {
        let host = ("host", "example.com");
        for site in ["cross-site", "same-site", "other"] {
            assert!(refused(&[host, ("Sec-Fetch-Site", site)]), "{site}");
        }
        for origin in [
            "https://evil.test",
            "https://example.com.evil.test",
            "https://example.com:8443",
            "null",
        ] {
            assert!(refused(&[host, ("Origin", origin)]), "{origin}");
        }
        assert!(refused(&[host, ("referer", "https://evil.test/a")]));
        // A list names the public host first.
        assert!(refused(&[
            host,
            ("x-forwarded-host", "inner, evil.test"),
            ("origin", "https://evil.test"),
        ]));
        // The value of `Origin` does not win over `Sec-Fetch-Site`.
        assert!(refused(&[
            host,
            ("origin", "https://example.com"),
            ("sec-fetch-site", "cross-site"),
        ]));
    }

    // Bug b846
    #[test]
    fn a_form_of_the_site_is_accepted() {
        assert!(!refused(&[("sec-fetch-site", "same-origin")]));
        assert!(!refused(&[("sec-fetch-site", "none")]));
        assert!(!refused(&[
            ("host", "localhost:4400"),
            ("origin", "http://localhost:4400"),
        ]));
        // A proxy in front of Accent changed `Host`.
        assert!(!refused(&[
            ("host", "127.0.0.1:4400"),
            ("origin", "https://example.com"),
            ("sec-fetch-site", "same-origin"),
        ]));
        assert!(!refused(&[
            ("host", "127.0.0.1:4400"),
            ("x-forwarded-host", "Example.com"),
            ("origin", "https://example.com"),
        ]));
        // Plain HTTP: the proxies write a port, a list, or `Forwarded`.
        for (name, value) in [
            ("host", "example.com:80"),
            ("x-forwarded-host", "example.com, inner:4400"),
            ("forwarded", "for=1.2.3.4;host=\"example.com\", for=5.6.7.8"),
        ] {
            assert!(
                !refused(&[(name, value), ("origin", "http://example.com")]),
                "{name}: {value}"
            );
        }
        assert!(!refused(&[
            ("host", "example.com"),
            ("referer", "http://example.com/contact?a=b"),
        ]));
        // A script sent it.
        assert!(!refused(&[("host", "example.com")]));
    }

    // Bug b846
    #[test]
    fn a_secret_that_is_not_set_is_no_secret() {
        for value in [None, Some(""), Some("  "), Some("${A}"), Some("x-${A}")] {
            assert_eq!(usable_secret(value.map(String::from)), None, "{value:?}");
        }
        assert_eq!(usable_secret(Some("s3".into())).as_deref(), Some("s3"));
    }

    #[test]
    fn url_decode_ascii_and_plus() {
        assert_eq!(url_decode("hello+world"), "hello world");
        assert_eq!(url_decode("a%20b"), "a b");
        assert_eq!(url_decode("plain"), "plain");
    }

    #[test]
    fn url_decode_multibyte_utf8() {
        assert_eq!(url_decode("Andr%C3%A9"), "André");
        assert_eq!(url_decode("M%C3%BCller"), "Müller");
        assert_eq!(url_decode("%E2%82%AC"), "€");
        assert_eq!(url_decode("%F0%9F%98%80"), "😀");
    }

    #[test]
    fn url_decode_malformed_escape_passed_through() {
        assert_eq!(url_decode("100%"), "100%");
        assert_eq!(url_decode("50%2"), "50%2");
        assert_eq!(url_decode("%zz"), "%zz");
    }

    #[test]
    fn url_decode_form_field_with_accent() {
        assert_eq!(
            url_decode("Gr%C3%BCezi+from+Z%C3%BCrich"),
            "Grüezi from Zürich"
        );
    }
}
