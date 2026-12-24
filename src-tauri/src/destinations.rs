use std::path::PathBuf;
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

pub const LEGACY_KICK_RTMP_SERVER: &str = "rtmp://fps.kick.com/app";
pub const KICK_RTMP_SERVER: &str =
    "rtmps://fa723fc1b171.global-contribute.live-video.net:443/app";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AudioMode {
    Preserve,
    Track1,
    Track2,
}

impl AudioMode {
    pub fn default_for_platform(platform: &str) -> Self {
        if platform.eq_ignore_ascii_case("twitch") {
            Self::Preserve
        } else {
            Self::Track1
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamDestination {
    pub id: String,
    pub platform: String,
    pub name: String,
    pub rtmp_server: String,
    pub stream_key: String,
    pub enabled: bool,
    pub audio_mode: AudioMode,
}

#[derive(Deserialize)]
struct StreamDestinationWire {
    id: String,
    platform: String,
    name: String,
    #[serde(alias = "rtmpServer")]
    rtmp_server: String,
    #[serde(alias = "streamKey")]
    stream_key: String,
    enabled: bool,
    #[serde(default, alias = "audioMode")]
    audio_mode: Option<AudioMode>,
}

impl<'de> Deserialize<'de> for StreamDestination {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = StreamDestinationWire::deserialize(deserializer)?;
        Ok(Self {
            id: wire.id,
            audio_mode: wire
                .audio_mode
                .unwrap_or_else(|| AudioMode::default_for_platform(&wire.platform)),
            platform: wire.platform,
            name: wire.name,
            rtmp_server: wire.rtmp_server,
            stream_key: wire.stream_key,
            enabled: wire.enabled,
        })
    }
}

impl StreamDestination {
    pub fn new(
        platform: String,
        name: String,
        rtmp_server: String,
        stream_key: String,
        enabled: bool,
        audio_mode: Option<AudioMode>,
    ) -> Self {
        let audio_mode = audio_mode.unwrap_or_else(|| AudioMode::default_for_platform(&platform));
        Self {
            id: Uuid::new_v4().to_string(),
            platform,
            name,
            rtmp_server,
            stream_key,
            enabled,
            audio_mode,
        }
    }

    /// Full RTMP push URL  e.g. "rtmp://live.twitch.tv/app/MY_KEY"
    pub fn full_url(&self) -> String {
        format!("{}/{}", self.rtmp_server.trim_end_matches('/'), self.stream_key)
    }
}

pub fn is_retired_platform(platform: &str) -> bool {
    matches!(
        platform.trim().to_ascii_lowercase().as_str(),
        "tiktok" | "relay"
    )
}

pub fn load_destinations(data_dir: &PathBuf) -> Vec<StreamDestination> {
    let path = data_dir.join("destinations.json");
    let mut destinations: Vec<StreamDestination> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let original_len = destinations.len();
    destinations.retain(|destination| !is_retired_platform(&destination.platform));
    let migrated_kick = destinations.iter_mut().any(|destination| {
        if destination.platform.eq_ignore_ascii_case("kick")
            && destination.rtmp_server == LEGACY_KICK_RTMP_SERVER
        {
            destination.rtmp_server = KICK_RTMP_SERVER.to_owned();
            true
        } else {
            false
        }
    });
    if destinations.len() != original_len || migrated_kick {
        save_destinations(data_dir, &destinations);
    }
    destinations
}

pub fn save_destinations(data_dir: &PathBuf, dests: &[StreamDestination]) {
    let path = data_dir.join("destinations.json");
    if let Ok(json) = serde_json::to_string_pretty(dests) {
        let _ = std::fs::write(path, json);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_mode_defaults_by_platform() {
        assert_eq!(AudioMode::default_for_platform("twitch"), AudioMode::Preserve);
        assert_eq!(AudioMode::default_for_platform("youtube"), AudioMode::Track1);
        assert_eq!(AudioMode::default_for_platform("kick"), AudioMode::Track1);
        assert_eq!(AudioMode::default_for_platform("custom"), AudioMode::Track1);
    }

    #[test]
    fn missing_audio_mode_deserializes_to_platform_default() {
        let json = r#"{
            "id":"abc",
            "platform":"twitch",
            "name":"Twitch",
            "rtmp_server":"rtmp://live.twitch.tv/app",
            "stream_key":"secret",
            "enabled":true
        }"#;

        let dest: StreamDestination = serde_json::from_str(json).unwrap();

        assert_eq!(dest.audio_mode, AudioMode::Preserve);
    }

    #[test]
    fn explicit_audio_mode_round_trips_as_camel_case_json() {
        let dest = StreamDestination::new(
            "youtube".into(),
            "YouTube".into(),
            "rtmp://a.rtmp.youtube.com/live2".into(),
            "secret".into(),
            true,
            Some(AudioMode::Track2),
        );

        let json = serde_json::to_string(&dest).unwrap();

        assert!(json.contains(r#""audioMode":"track2""#));
        assert!(json.contains(r#""rtmpServer":"rtmp://a.rtmp.youtube.com/live2""#));
        assert!(json.contains(r#""streamKey":"secret""#));
        let parsed: StreamDestination = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.audio_mode, AudioMode::Track2);
    }

    #[test]
    fn load_removes_retired_platforms() {
        let data_dir = std::env::temp_dir().join(format!(
            "antisnipe-destinations-test-{}",
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();

        let destinations = vec![
            StreamDestination::new(
                "twitch".into(),
                "Twitch".into(),
                "rtmp://live.twitch.tv/app".into(),
                "twitch-key".into(),
                true,
                None,
            ),
            StreamDestination::new(
                "tiktok".into(),
                "TikTok".into(),
                "rtmp://push.live.tiktok.com/live".into(),
                "tiktok-key".into(),
                true,
                None,
            ),
            StreamDestination::new(
                "relay".into(),
                "TikTok Relay".into(),
                "rtmp://127.0.0.1:1936".into(),
                "relay/antisnipe".into(),
                true,
                None,
            ),
            StreamDestination::new(
                "facebook".into(),
                "Legacy custom endpoint".into(),
                "rtmps://example.com/legacy".into(),
                "legacy-key".into(),
                false,
                None,
            ),
            StreamDestination::new(
                "custom".into(),
                "Private endpoint".into(),
                "rtmps://example.com/live".into(),
                "custom-key".into(),
                false,
                None,
            ),
        ];
        save_destinations(&data_dir, &destinations);

        let loaded = load_destinations(&data_dir);
        let persisted: Vec<StreamDestination> = serde_json::from_str(
            &std::fs::read_to_string(data_dir.join("destinations.json")).unwrap(),
        )
        .unwrap();

        assert_eq!(
            loaded.iter().map(|dest| dest.platform.as_str()).collect::<Vec<_>>(),
            vec!["twitch", "facebook", "custom"]
        );
        assert_eq!(
            persisted
                .iter()
                .map(|dest| dest.platform.as_str())
                .collect::<Vec<_>>(),
            vec!["twitch", "facebook", "custom"]
        );

        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn load_migrates_only_legacy_kick_server() {
        let data_dir = std::env::temp_dir().join(format!(
            "antisnipe-kick-destinations-test-{}",
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();

        let destinations = vec![
            StreamDestination::new(
                "kick".into(),
                "Kick".into(),
                "rtmp://fps.kick.com/app".into(),
                "legacy-key".into(),
                true,
                None,
            ),
            StreamDestination::new(
                "kick".into(),
                "Custom Kick".into(),
                "rtmps://example.com/app".into(),
                "custom-key".into(),
                true,
                None,
            ),
        ];
        save_destinations(&data_dir, &destinations);

        let loaded = load_destinations(&data_dir);
        let persisted: Vec<StreamDestination> = serde_json::from_str(
            &std::fs::read_to_string(data_dir.join("destinations.json")).unwrap(),
        )
        .unwrap();

        assert_eq!(
            loaded[0].rtmp_server,
            "rtmps://fa723fc1b171.global-contribute.live-video.net:443/app"
        );
        assert_eq!(loaded[1].rtmp_server, "rtmps://example.com/app");
        assert_eq!(persisted[0].rtmp_server, loaded[0].rtmp_server);
        assert_eq!(persisted[1].rtmp_server, loaded[1].rtmp_server);

        std::fs::remove_dir_all(data_dir).unwrap();
    }
}
