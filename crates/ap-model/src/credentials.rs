//! Keeps credentials out of the addresses that are stored, sent or written to files. Whoever loads
//! an address signs in with the connection of this device.
//!
//! Addresses for use on this device lose only the known credentials of media servers, which are
//! added again on loading ([`strip_url_credentials`]). Those that leave it keep only what is known
//! to be harmless ([`shareable_url`]).

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::Hash;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use url::{ParseError, Position, Url};

use crate::enums::SourceType;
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
    let base = strip_user_info(url, path.len());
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
    if separator == '?' && query.is_some() && fragment.is_empty() {
        keep_spaces_at_end(&mut clean);
    }
    clean.push_str(fragment);
    Cow::Owned(clean)
}

/// Parameters that say what a media server or a picture service should send, in lower case. Nothing
/// else is known to be harmless.
const HARMLESS_PARAMS: [&str; 40] = [
    // Jellyfin streams and pictures
    "userid",
    "container",
    "audiocodec",
    "transcodingcontainer",
    "transcodingprotocol",
    "maxstreamingbitrate",
    "audiobitrate",
    "audiosamplerate",
    "maxaudiochannels",
    "static",
    "mediasourceid",
    "tag",
    "imageindex",
    "maxwidth",
    "maxheight",
    "fillwidth",
    "fillheight",
    // Plex streams and pictures
    "path",
    "mediaindex",
    "partindex",
    "protocol",
    "directplay",
    "directstream",
    "musicbitrate",
    "maxaudiobitrate",
    "download",
    "url",
    "minsize",
    "upscale",
    // Pictures in general
    "w",
    "h",
    "width",
    "height",
    "size",
    "q",
    "quality",
    "format",
    "fit",
    "crop",
    "v",
];

/// `url` as it may leave this device: without `user:password@`, fragment and every parameter that
/// is not known to be harmless. `None` when a credential was removed that the receiver cannot add
/// again, or when nobody can tell whether the address holds one. The receiver can add those of a
/// `media_server`, where it signs in with its own connection.
#[must_use]
pub fn shareable_url(url: &str, media_server: bool) -> Option<Cow<'_, str>> {
    let address = &url[..url.find('#').unwrap_or(url.len())];
    let (path, query) = address.split_once('?').unwrap_or((address, ""));
    if !is_clear(path) {
        return None;
    }
    let base = strip_user_info(url, path.len());
    if matches!(base, Cow::Owned(_)) && !media_server {
        return None;
    }
    let mut clean = base.into_owned();
    let mut separator = '?';
    for param in query.split(['&', ';']) {
        let (name, value) = param.split_once('=').unwrap_or((param, ""));
        let name = percent_decode_str(name)
            .decode_utf8_lossy()
            .to_ascii_lowercase();
        if !HARMLESS_PARAMS.contains(&name.as_str()) {
            let of_server = media_server && SECRET_PARAMS.contains(&name.as_str());
            if is_credential(&name) && !of_server {
                return None;
            }
            continue;
        }
        let decoded = percent_decode_str(value).decode_utf8_lossy();
        let address = &decoded[..decoded.find(['?', '#']).unwrap_or(decoded.len())];
        if decoded.contains('%') || !is_clear(address) {
            // Whatever is still encoded in it cannot be checked.
            continue;
        }
        let nested = shareable_url(&decoded, media_server)?;
        clean.push(separator);
        separator = '&';
        if nested == decoded {
            clean.push_str(param);
        } else {
            clean.push_str(&name);
            clean.push('=');
            clean.extend(utf8_percent_encode(&nested, VALUE));
        }
    }
    if separator == '?' && path.len() < url.len() {
        keep_spaces_at_end(&mut clean);
    }
    Some(if clean == url {
        Cow::Borrowed(url)
    } else {
        Cow::Owned(clean)
    })
}

/// Whether the parser for requests finds the user name of `address`, which ends before the query, if
/// there is one.
fn is_clear(address: &str) -> bool {
    match Url::parse(address) {
        Ok(url) => url.has_host() || url.scheme() == "file" || !address.contains('@'),
        // Relative to a server that is not known here.
        Err(ParseError::RelativeUrlWithoutBase) => {
            let start = address.trim_start_matches(|c| matches!(c, '/' | '\\' | '\0'..=' '));
            let mut parts = start.split(['/', '\\']);
            parts.next().is_none_or(|first| !first.contains('@'))
        }
        Err(_) => false,
    }
}

/// Whether an address needs the parameter `name`, in lower case, to be let in.
fn is_credential(name: &str) -> bool {
    SECRET_PARAMS.contains(&name)
        || ["key", "pass", "policy", "sig"].contains(&name)
        || [
            "token",
            "secret",
            "passw",
            "pwd",
            "auth",
            "signature",
            "credential",
            "jwt",
            "apikey",
            "api_key",
            "api-key",
            "accesskey",
            "access_key",
        ]
        .iter()
        .any(|part| name.contains(part))
}

/// Whether `url` is an address below the one of `server`.
fn is_at_server(url: &str, server: &str) -> bool {
    fn parts(url: &str) -> Option<(String, String, &str)> {
        let (scheme, rest) = url.split_once("://")?;
        let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
        let (authority, path) = rest.split_at(rest.find(['/', '\\']).unwrap_or(rest.len()));
        let host = authority.rsplit('@').next()?.to_ascii_lowercase();
        let scheme = scheme.to_ascii_lowercase();
        let port = if scheme == "https" { ":443" } else { ":80" };
        let host = host.strip_suffix(port).map(str::to_owned).unwrap_or(host);
        Some((scheme, host, path))
    }
    let (Some(url), Some(server)) = (parts(url.trim()), parts(server.trim())) else {
        return false;
    };
    let below = url.2.strip_prefix(server.2.trim_end_matches('/'));
    (url.0, url.1) == (server.0, server.1)
        && below.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether `received` is what this version, or an older one, sends for the address `known` of a media
/// server or a picture.
#[must_use]
pub fn is_sent_form(received: Option<&str>, known: &str) -> bool {
    let [shared, stripped] = sent_forms(known);
    received == shared.as_deref() || received == stripped.as_deref()
}

/// The address `known` as this version sends it, if it does, and as older ones did.
fn sent_forms(known: &str) -> [Option<Cow<'_, str>>; 2] {
    [
        shareable_url(known, true),
        Some(strip_url_credentials(known)),
    ]
}

/// Keeps the address `known` that this device uses, unless the `received` one leads to the
/// connected `server` too. Received addresses can lack what this device needs, and come from
/// another network.
pub fn keep_usable(received: &mut Option<String>, known: Option<&str>, server: Option<&str>) {
    let Some(known) = known.filter(|known| !known.trim().is_empty()) else {
        return;
    };
    let better = received.as_deref().is_some_and(|new| {
        server.is_some_and(|server| is_at_server(new, server)) && !is_sent_form(Some(new), known)
    });
    if !better {
        *received = Some(known.to_owned());
    }
}

/// For each of the `received` songs, given by key and picture, the position of its copy among the
/// `known` ones. Copies of a song are told apart by the picture that this device sends for each, the
/// others by their order. Those that are too many count as the first copy.
pub fn match_copies<'a, K: Eq + Hash>(
    received: impl Iterator<Item = (K, Option<&'a str>)>,
    known: impl Iterator<Item = (K, Option<&'a str>)>,
) -> Vec<Option<usize>> {
    struct Copy<'a> {
        index: usize,
        picture: Option<&'a str>,
        /// What this and older versions send for the picture, if there are other copies.
        sent: [Option<Cow<'a, str>>; 2],
        found: bool,
    }
    let mut copies: HashMap<_, Vec<_>> = HashMap::new();
    for (index, (key, picture)) in known.enumerate() {
        copies.entry(key).or_default().push(Copy {
            index,
            picture,
            sent: [None, None],
            found: false,
        });
    }
    for copy in copies.values_mut().filter(|c| c.len() > 1).flatten() {
        if let Some(picture) = copy.picture {
            copy.sent = sent_forms(picture);
        }
    }
    let received: Vec<_> = received.collect();
    let mut found = vec![None; received.len()];
    for by_picture in [true, false] {
        for ((key, picture), found) in received.iter().zip(&mut found) {
            if found.is_some() || (by_picture && picture.is_none()) {
                continue;
            }
            let Some(copies) = copies.get_mut(key) else {
                continue;
            };
            let first = copies[0].index;
            let free = copies.iter_mut().find(|copy| {
                let sent = || {
                    copy.sent
                        .iter()
                        .flatten()
                        .any(|sent| Some(&**sent) == *picture)
                };
                !copy.found && (!by_picture || sent())
            });
            if let Some(copy) = free {
                copy.found = true;
                *found = Some(copy.index);
            } else if !by_picture {
                *found = Some(first);
            }
        }
    }
    found
}

/// The address of a server without `user:password@`, query and fragment, none of which it needs.
#[must_use]
pub fn strip_server_credentials(url: &str) -> Cow<'_, str> {
    let address = &url[..url.find(['?', '#']).unwrap_or(url.len())];
    strip_user_info(address, address.len())
}

/// The address of a server as it may leave this device; `None` when nobody can tell whether it
/// holds a user name.
#[must_use]
pub fn shareable_server(url: &str) -> Option<Cow<'_, str>> {
    let address = &url[..url.find(['?', '#']).unwrap_or(url.len())];
    is_clear(address).then(|| strip_user_info(address, address.len()))
}

/// `url` up to `end`, where the query or the fragment begins if there is one.
fn strip_user_info(url: &str, end: usize) -> Cow<'_, str> {
    let (address, rest) = url.split_at(end);
    if !address.contains('@') {
        return Cow::Borrowed(address);
    }
    let start = address.find("://").map_or(0, |scheme| scheme + 3);
    let authority = &address[start..];
    let authority = &authority[..authority.find(['/', '\\']).unwrap_or(authority.len())];
    let clean = match authority.rfind('@').filter(|_| start > 0) {
        Some(at) => Cow::Owned(format!(
            "{}{}",
            &address[..start],
            &address[start + at + 1..]
        )),
        None => Cow::Borrowed(address),
    };
    // The parser for requests takes other spellings, too: `http:\\me:pw@host`. It must see the whole
    // address, because it drops spaces at the end. Without the rest it can still find a user name in
    // one that nobody can request.
    let parsed = Url::parse(&format!("{clean}{rest}")).or_else(|_| Url::parse(&clean));
    match parsed {
        Ok(mut url) if !url.username().is_empty() || url.password().is_some() => {
            // Neither fails for an address that has them.
            let _ = url.set_username("");
            let _ = url.set_password(None);
            Cow::Owned(url[..Position::AfterPath].to_owned())
        }
        _ => clean,
    }
}

/// Ends `address`, which has lost its query or fragment, with an empty query if there are spaces
/// before it. The parser for requests would drop them now, but took them for a part of the path.
fn keep_spaces_at_end(address: &mut String) {
    if address.ends_with(|c| c <= ' ') {
        address.push('?');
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

impl Track {
    /// This track with its addresses as they may leave this device: see [`shareable_url`].
    #[must_use]
    pub fn for_sharing(&self) -> Cow<'_, Self> {
        let media_server = matches!(self.source, SourceType::Jellyfin | SourceType::Plex);
        let clean = |url: &Option<String>| {
            let shared = url.as_deref().map(|url| shareable_url(url, media_server));
            matches!(shared, None | Some(Some(Cow::Borrowed(_))))
        };
        if clean(&self.url) && clean(&self.image_url) {
            return Cow::Borrowed(self);
        }
        let mut track = self.clone();
        share_in_place(&mut track.url, media_server);
        share_in_place(&mut track.image_url, media_server);
        Cow::Owned(track)
    }
}

/// [`shareable_url`] of an optional address.
pub fn share_in_place(url: &mut Option<String>, media_server: bool) {
    let shared = url.as_deref().map(|url| shareable_url(url, media_server));
    match shared {
        None | Some(Some(Cow::Borrowed(_))) => {}
        Some(shared) => *url = shared.map(Cow::into_owned),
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
    fn shared_addresses_keep_only_what_is_known_to_be_harmless() {
        let shared = |url, media_server| shareable_url(url, media_server).map(Cow::into_owned);
        for (url, of_server, public) in [
            (
                "http://h/a?tag=1&w=2",
                Some("http://h/a?tag=1&w=2"),
                Some("http://h/a?tag=1&w=2"),
            ),
            (
                "http://h/a?foo=S&W=2;bar=S&&x#S",
                Some("http://h/a?W=2"),
                Some("http://h/a?W=2"),
            ),
            (
                "http://h/a?X-Plex-Token=S&w=1",
                Some("http://h/a?w=1"),
                None,
            ),
            ("http://me:S@h/a?w=1", Some("http://h/a?w=1"), None),
            ("http://h/a?w=1;api_key=S", Some("http://h/a?w=1"), None),
            ("http://h/a?w=1&token=S", None, None),
            ("http://h/a?X-Amz-Signature=S", None, None),
            ("http://h/a?t%6fken=S", None, None),
            (
                "http://h/photo?url=%2Fthumb%3Ffoo%3DS%26X-Plex-Token%3DS%26w%3D1&width=1",
                Some("http://h/photo?url=%2Fthumb%3Fw%3D1&width=1"),
                None,
            ),
            // Encoded twice.
            (
                "http://h/photo?url=%252Fthumb%253FX-Plex-Token%253DS&width=1",
                Some("http://h/photo?width=1"),
                Some("http://h/photo?width=1"),
            ),
            ("http://h/a", Some("http://h/a"), Some("http://h/a")),
        ] {
            assert_eq!(shared(url, true).as_deref(), of_server, "{url}");
            assert_eq!(shared(url, false).as_deref(), public, "{url}");
        }
    }

    /// The spellings that the parser for requests takes for `http://me:S@h/a`.
    const SPELLINGS: [&str; 8] = [
        "http:\\\\me:S@h/a",
        "http:/me:S@h/a",
        "http:me:S@h/a",
        "http:///me:S@h/a",
        "http:/\\me:S@h\\a",
        "\u{1}http:\\\\me:S@h/a ",
        "http:/\n/me:S@h/a",
        "hTTp:me@S:S@h/a",
    ];
    #[test]
    fn no_spelling_of_an_address_keeps_its_user_name() {
        for address in SPELLINGS {
            assert_eq!(strip_url_credentials(address), "http://h/a", "{address:?}");
            assert_eq!(strip_server_credentials(address), "http://h/a");
            let shared = shareable_url(address, true);
            assert_eq!(shared.as_deref(), Some("http://h/a"), "{address:?}");
            assert_eq!(shareable_url(address, false), None, "{address:?}");
            // The same as the value of a parameter.
            let nested = utf8_percent_encode(address, VALUE);
            let nested = format!("http://s/photo?w=1&url={nested}");
            assert_eq!(
                shareable_url(&nested, true).as_deref(),
                Some("http://s/photo?w=1&url=http%3A%2F%2Fh%2Fa")
            );
            assert_eq!(shareable_url(&nested, false), None, "{nested}");
        }
        for (address, of_server) in [
            (" http://me:S@h/a", Some(" http://h/a")),
            ("ht\ttp://me:S@h/a", Some("ht\ttp://h/a")),
            ("rtsp://me:S@h/a", Some("rtsp://h/a")),
            ("rtsp://me:p\\S@h/a", Some("rtsp://h/a")),
            ("ftp:/me:S@h/a", Some("ftp://h/a")),
            ("smb://S@h/a?token=S", None),
            // Nobody can tell what these mean.
            ("rtsp:/me:S@h/a", None),
            ("me:S@h/a", None),
            ("S@h/a", None),
            ("//me:S@h/a", None),
            ("\\/me:S@h/a", None),
            ("blob:http:me:S@h/a", None),
            ("blob:http://me:S@h/a", None),
            ("http://me:S@h:99999/a", None),
            ("http://me%3AS%40h/a", None),
            ("http://me:S@/a", None),
        ] {
            assert_eq!(shareable_url(address, true).as_deref(), of_server);
            assert_eq!(shareable_url(address, false), None, "{address}");
        }
    }

    /// A request cuts off spaces at the end of an address, but not those before the query.
    #[test]
    fn the_path_that_is_requested_stays_the_same() {
        let path = |url: &str| Url::parse(url).unwrap().path().to_owned();
        let server = Url::parse("http://h/jf/").unwrap();
        for start in [
            "http://h",
            "http://me:LOGIN@h",
            "http:/me:LOGIN@h",
            "http:\\\\me:LOGIN@h",
            "ftp:/me:LOGIN@h",
            " http:///me:LOGIN@h",
        ] {
            for end in [
                "/art ",
                "/art  ",
                "/art \t",
                "/a b/art ",
                "/art\u{1}",
                "/ ",
                "/art",
                "/art%20",
                "/art/",
            ] {
                for rest in [
                    "?w=1",
                    "?w=1&api_key=LOGIN",
                    "?api_key=LOGIN",
                    "?api_key=LOGIN#x",
                    "?proxy=x",
                    "?",
                    "#x",
                    "",
                ] {
                    let url = format!("{start}{end}{rest}");
                    for clean in [
                        strip_url_credentials(&url),
                        shareable_url(&url, true).unwrap(),
                    ] {
                        assert_eq!(path(&clean), path(&url), "{url:?} {clean:?}");
                        assert!(!clean.contains("LOGIN") && !clean.contains('@'), "{url:?}");
                        // Cleaning it again changes nothing.
                        assert_eq!(strip_url_credentials(&clean), clean, "{url:?}");
                    }
                    let shared = shareable_url(&url, true).unwrap();
                    let again = shareable_url(&shared, true);
                    assert_eq!(again.as_deref(), Some(&*shared), "{url:?}");
                    // The same as the value of a parameter.
                    let nested = utf8_percent_encode(&url, VALUE);
                    let nested = format!("http://s/photo?w=1&url={nested}");
                    if url.contains('%') {
                        // What is encoded twice is not shared at all.
                        continue;
                    }
                    for clean in [
                        strip_url_credentials(&nested),
                        shareable_url(&nested, true).unwrap(),
                    ] {
                        let clean = Url::parse(&clean).unwrap();
                        let inner = clean.query_pairs().find(|(name, _)| name == "url");
                        assert_eq!(path(&inner.unwrap().1), path(&url), "{url:?} {clean}");
                    }
                }
            }
        }
        // Below a server that is known only to the one who loads it.
        for url in ["/art ?X-Plex-Token=LOGIN", "art ?w=1&X-Plex-Token=LOGIN"] {
            for clean in [
                strip_url_credentials(url),
                shareable_url(url, true).unwrap(),
            ] {
                assert!(!clean.contains("LOGIN"));
                let path = |url: &str| server.join(url).unwrap().path().to_owned();
                assert_eq!(path(&clean), path(url), "{url} {clean}");
            }
        }
        // Without anything to remove it is kept as written.
        let plain = "http://h/art ?w=1";
        assert!(matches!(strip_url_credentials(plain), Cow::Borrowed(u) if u == plain));
        assert!(matches!(shareable_url(plain, false), Some(Cow::Borrowed(u)) if u == plain));
    }

    /// Nobody can request these, but their logins are removed all the same.
    #[test]
    fn a_space_after_the_host_does_not_keep_the_user_name() {
        for url in [
            "http:/me:LOGIN@h ?w=1",
            "http:me:LOGIN@h ?api_key=LOGIN",
            "http://me:LOGIN@h ?w=1",
        ] {
            let shared = shareable_url(url, true);
            for clean in [Some(strip_url_credentials(url)), shared]
                .into_iter()
                .flatten()
            {
                assert!(
                    !clean.contains("LOGIN") && !clean.contains('@'),
                    "{url} {clean}"
                );
            }
        }
    }

    #[test]
    fn addresses_without_a_user_name_are_shared_as_written() {
        for address in [
            "",
            "/thumb/1?w=1",
            "art.jpg",
            "spotify:image:1",
            "file:///music/me@home.jpg",
            "HTTP://H:80/a b/@me?tag=a:b",
            "http:\\\\h\\a",
            "rtsp://h:1/a",
            "data:image/png;base64,AA==",
        ] {
            for media_server in [true, false] {
                let shared = shareable_url(address, media_server);
                assert!(matches!(shared, Some(Cow::Borrowed(s)) if s == address));
            }
            assert!(matches!(strip_url_credentials(address), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn a_shared_copy_of_an_address_does_not_replace_it() {
        let server = Some("http://h/jf");
        let known = "http://me:S@h/jf/a?w=1&proxy=S&api_key=S#S";
        for (received, expected) in [
            // As this device sends it, and as an older version did.
            ("http://h/jf/a?w=1", known),
            ("http://h/jf/a?w=1&proxy=S#S", known),
            ("http://h/jf/a?w=2", "http://h/jf/a?w=2"),
            ("http://h/jf/b?w=1", "http://h/jf/b?w=1"),
        ] {
            let mut address = Some(received.to_owned());
            keep_usable(&mut address, Some(known), server);
            assert_eq!(address.as_deref(), Some(expected), "{received}");
        }
    }

    #[test]
    fn a_usable_address_gives_way_only_to_one_of_the_connected_server() {
        let known = "http://10.0.0.2/art";
        for (received, server, expected) in [
            (None, Some("http://h"), known),
            (Some("http://other/art"), Some("http://h/plex"), known),
            (Some("http://h/other/art"), Some("http://h/plex"), known),
            (Some("http://h/plexus/art"), Some("http://h/plex"), known),
            (Some("http://h.evil/plex/art"), Some("http://h/plex"), known),
            (Some("https://h/plex/art"), Some("http://h/plex"), known),
            (Some("http://h/plex/art"), None, known),
            (
                Some("http://H:80/plex/art"),
                Some("http://me:pw@h/plex/"),
                "http://H:80/plex/art",
            ),
        ] {
            let mut address = received.map(str::to_owned);
            keep_usable(&mut address, Some(known), server);
            assert_eq!(address.as_deref(), Some(expected), "{received:?}");
        }
        let mut address = Some("http://other/art".to_owned());
        keep_usable(&mut address, None, None);
        assert_eq!(address.as_deref(), Some("http://other/art"));
        // The same address, as another device sends it back.
        let mut address = Some("http://h/a".to_owned());
        keep_usable(&mut address, Some("http://me:pw@h/a"), Some("http://h"));
        assert_eq!(address.as_deref(), Some("http://me:pw@h/a"));
    }

    #[test]
    fn server_address_keeps_only_origin_and_path() {
        let shared = |url| shareable_server(url).map(Cow::into_owned);
        assert_eq!(
            shared("http:\\\\me:S@h:1\\plex?token=S").as_deref(),
            Some("http://h:1/plex")
        );
        assert_eq!(shared("http://h/").as_deref(), Some("http://h/"));
        assert_eq!(shared("me:S@h:1/plex"), None);
        assert_eq!(
            strip_server_credentials("https://me:S@h:1/plex?token=S#S"),
            "https://h:1/plex"
        );
        assert_eq!(strip_server_credentials("http://h/"), "http://h/");
    }

    #[test]
    fn many_copies_of_one_song_are_matched_quickly() {
        let picture = |host: &str, i| format!("http://{host}/{i}.jpg?w=1&proxy=LOCAL");
        let known: Vec<_> = (0..1000).map(|i| picture("h", i)).collect();
        let shared: Vec<_> = known
            .iter()
            .rev()
            .map(|url| shareable_url(url, true).unwrap())
            .collect();
        let unknown: Vec<_> = (0..1000).map(|i| picture("other", i)).collect();
        let known = || known.iter().map(|url| ("song", Some(url.as_str())));
        let started = std::time::Instant::now();
        let reversed = match_copies(shared.iter().map(|url| ("song", Some(&**url))), known());
        assert!(reversed.into_iter().eq((0..1000).rev().map(Some)));
        let in_order = match_copies(unknown.iter().map(|url| ("song", Some(&**url))), known());
        assert!(in_order.into_iter().eq((0..1000).map(Some)));
        // Takes far less; reading every address for every copy takes many times this.
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(3), "{took:?}");
    }
}
