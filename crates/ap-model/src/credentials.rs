//! Keeps credentials out of the addresses that are stored, sent or written to files. Whoever loads
//! an address signs in with the connection of this device.

use std::borrow::Cow;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

use crate::models::Track;

/// Query parameters that carry a credential, in any case.
const SECRET_PARAMS: [&str; 6] = [
    "x-plex-token",
    "x-emby-token",
    "x-mediabrowser-token",
    "api_key",
    "apikey",
    "access_token",
];
const VALUE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Removes `user:password@` and every credential parameter from `url`, also inside an address that
/// is itself the value of a parameter. Everything else is kept as written. Borrowed when nothing
/// changes.
#[must_use]
pub fn strip_url_credentials(url: &str) -> Cow<'_, str> {
    if !url.contains(['?', '@']) {
        return Cow::Borrowed(url);
    }
    let (address, fragment) = url.split_at(url.find('#').unwrap_or(url.len()));
    let (path, query) = match address.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (address, None),
    };
    let base = strip_user_info(path);
    let params: Vec<Option<Cow<'_, str>>> = query
        .into_iter()
        .flat_map(|query| query.split('&'))
        .map(strip_param)
        .collect();
    let same = |param: &Option<Cow<'_, str>>| matches!(param, Some(Cow::Borrowed(_)));
    if matches!(base, Cow::Borrowed(_)) && params.iter().all(same) {
        return Cow::Borrowed(url);
    }
    let mut clean = base.into_owned();
    let mut separator = '?';
    for param in params.iter().flatten() {
        clean.push(separator);
        clean.push_str(param);
        separator = '&';
    }
    clean.push_str(fragment);
    Cow::Owned(clean)
}

/// The address of a server without `user:password@`, query and fragment, none of which it needs.
#[must_use]
pub fn strip_server_credentials(url: &str) -> Cow<'_, str> {
    strip_user_info(&url[..url.find(['?', '#']).unwrap_or(url.len())])
}

fn strip_user_info(address: &str) -> Cow<'_, str> {
    let start = address.find("://").map_or(0, |scheme| scheme + 3);
    let rest = &address[start..];
    let authority = &rest[..rest.find(['/', '\\']).unwrap_or(rest.len())];
    match authority.rfind('@').filter(|_| start > 0) {
        Some(at) => Cow::Owned(format!("{}{}", &address[..start], &rest[at + 1..])),
        None => Cow::Borrowed(address),
    }
}

/// `None` for a credential.
fn strip_param(param: &str) -> Option<Cow<'_, str>> {
    let (name, value) = param.split_once('=').unwrap_or((param, ""));
    let decoded = percent_decode_str(name).decode_utf8_lossy();
    if SECRET_PARAMS
        .iter()
        .any(|secret| decoded.eq_ignore_ascii_case(secret))
    {
        return None;
    }
    let decoded = percent_decode_str(value).decode_utf8_lossy();
    if let Cow::Owned(nested) = strip_url_credentials(&decoded) {
        let nested = utf8_percent_encode(&nested, VALUE);
        return Some(Cow::Owned(format!("{name}={nested}")));
    }
    Some(Cow::Borrowed(param))
}

impl Track {
    /// Removes credentials from the addresses of this track.
    pub fn strip_credentials(&mut self) {
        strip_in_place(&mut self.url);
        strip_in_place(&mut self.image_url);
    }

    /// This track without credentials in its addresses.
    #[must_use]
    pub fn without_credentials(&self) -> Cow<'_, Self> {
        let clean = |url: &Option<String>| {
            url.as_deref()
                .is_none_or(|url| matches!(strip_url_credentials(url), Cow::Borrowed(_)))
        };
        if clean(&self.url) && clean(&self.image_url) {
            return Cow::Borrowed(self);
        }
        let mut track = self.clone();
        track.strip_credentials();
        Cow::Owned(track)
    }
}

/// [`strip_url_credentials`] of an optional address.
pub fn strip_in_place(url: &mut Option<String>) {
    if let Some(Cow::Owned(clean)) = url.as_deref().map(strip_url_credentials) {
        *url = Some(clean);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_only_credentials() {
        for (url, clean) in [
            ("http://h/t?X-Plex-Token=S", "http://h/t"),
            (
                "http://h/a?x=1&x-plex-token=S&y=2#f",
                "http://h/a?x=1&y=2#f",
            ),
            ("http://h/a?X%2DPlex%2dToken=S&b", "http://h/a?b"),
            (
                "http://h/a?Container=mp3,aac&ApiKey=S&x=1#frag",
                "http://h/a?Container=mp3,aac&x=1#frag",
            ),
            (
                "http://h/i?tag=abc&api_key=S&access_token=S&X-Emby-Token=S&X-MediaBrowser-Token=S",
                "http://h/i?tag=abc",
            ),
            ("https://me:S@h:1/a?b=c@d", "https://h:1/a?b=c@d"),
            ("https://me@S@h/a", "https://h/a"),
            (
                "http://h/photo?url=%2Fthumb%2F1%3Fa%3Db%26X-Plex-Token%3DS&w=1",
                "http://h/photo?url=%2Fthumb%2F1%3Fa%3Db&w=1",
            ),
        ] {
            assert_eq!(strip_url_credentials(url), clean);
            assert_eq!(strip_url_credentials(clean), clean);
        }
        for url in [
            "http://h/a",
            "http://h/a?",
            "http://h/a?x=1&&y=%41",
            "http://h/@me?tag=a@b",
            "http://h/a#?api_key=not-a-query",
            "me@h",
        ] {
            assert!(matches!(strip_url_credentials(url), Cow::Borrowed(u) if u == url));
        }
    }

    #[test]
    fn server_address_keeps_only_origin_and_path() {
        assert_eq!(
            strip_server_credentials("https://me:S@h:1/plex?token=S#S"),
            "https://h:1/plex"
        );
        assert_eq!(strip_server_credentials("http://h/"), "http://h/");
    }
}
