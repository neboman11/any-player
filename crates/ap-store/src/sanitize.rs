//! Credential stripping before anything is persisted (design §6.2: `track_json` never stores
//! auth headers or tokens).

use ap_model::{Track, strip_url_credentials};

pub(crate) fn strip_opt(url: Option<&str>) -> Option<String> {
    url.map(|u| strip_url_credentials(u).into_owned())
}

/// The JSON stored in `track_json` columns: the kotlinx-compatible [`Track`] shape without
/// credentials in `url` and `image_url`.
pub fn persisted_track_json(track: &Track) -> serde_json::Result<String> {
    serde_json::to_string(&*track.without_credentials())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ap_model::SourceType;

    #[test]
    fn persisted_json_has_no_token() {
        let t = Track {
            url: Some("http://plex/l/1?X-Plex-Token=secret".into()),
            image_url: Some("http://plex/t?X-Plex-Token=secret&w=1".into()),
            ..Track::new("1", "T", "A", SourceType::Plex)
        };
        let json = persisted_track_json(&t).unwrap();
        assert!(!json.contains("secret"), "{json}");
        let back: Track = serde_json::from_str(&json).unwrap();
        assert_eq!(back.url.as_deref(), Some("http://plex/l/1"));
        assert_eq!(back.image_url.as_deref(), Some("http://plex/t?w=1"));
    }
}
