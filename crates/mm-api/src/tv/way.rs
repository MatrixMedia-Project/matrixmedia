//! Whether a broadcast can be shown on a TV.
//!
//! A TV gets what the media server gets from the host, unchanged. Phones send VP8, which the TV's
//! browser takes live. OBS sends H.264, which it does not.

use mm_db::models::Stream;

use crate::state::SharedState;
use crate::switch_pool::SwitchPool;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    /// Over the live connection, like every viewer.
    Live,
    /// There is none.
    None,
}

impl Way {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Way::Live => "live",
            Way::None => "none",
        }
    }
}

/// `None`: it is not known, or not yet. Then nobody is offered a TV, and one that plays goes on.
pub(crate) async fn of(
    pool: Option<&SwitchPool>,
    stream_id: &str,
    media_type: &str,
    encrypted: bool,
) -> Option<Way> {
    // The page on the TV has no key.
    if encrypted {
        return Some(Way::None);
    }
    let source = pool?.source_of(stream_id).await?;
    match source.video_codec.as_deref() {
        Some(codec) if codec.eq_ignore_ascii_case("VP8") => Some(Way::Live),
        Some(_) => Some(Way::None),
        None if media_type == "audio" => Some(Way::Live),
        // A phone whose camera is off: there is sound, and the picture will be VP8. An encoder
        // sends its picture at once, and it will be H.264.
        None if source.active && !source.whip => Some(Way::Live),
        None => None,
    }
}

/// What the details of a broadcast say about it: nothing while TVs are switched off.
pub(crate) async fn for_the_apps(state: &SharedState, stream: &Stream) -> Option<&'static str> {
    if stream.status != "active" || super::tvs(state, &state.config()) != super::Tvs::On {
        return None;
    }
    of(state.switch_pool.as_deref(), &stream.id, &stream.media_type, stream.e2ee_enabled)
        .await
        .map(Way::word)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use mm_core::switch_client::SwitchClient;

    use super::*;
    use crate::stream_pause::SourceState;

    async fn way(codec: Option<&str>, media_type: &str, encrypted: bool) -> Option<Way> {
        way_of(SourceState { video_codec: codec.map(Into::into), ..Default::default() }, media_type, encrypted).await
    }

    async fn way_of(source: SourceState, media_type: &str, encrypted: bool) -> Option<Way> {
        let pool = SwitchPool::new(Arc::new(SwitchClient::new("http://origin.invalid")));
        pool.set_sources(HashMap::from([("stream-s1".to_string(), source)])).await;
        of(Some(&pool), "s1", media_type, encrypted).await
    }

    #[tokio::test]
    async fn phones_can_be_shown_and_obs_cannot() {
        assert_eq!(way(Some("VP8"), "video", false).await, Some(Way::Live));
        assert_eq!(way(Some("H264"), "video", false).await, Some(Way::None));
        assert_eq!(way(Some("AV1"), "video", false).await, Some(Way::None));
        assert_eq!(way(Some("VP8"), "video", true).await, Some(Way::None), "encrypted");
    }

    #[tokio::test]
    async fn without_a_picture_it_is_sound_only_or_not_known_yet() {
        assert_eq!(way(None, "audio", false).await, Some(Way::Live));
        assert_eq!(way(None, "video", false).await, None, "still connecting");
        let on = SourceState { active: true, ..Default::default() };
        assert_eq!(way_of(on.clone(), "video", false).await, Some(Way::Live), "the camera is off");
        let obs = SourceState { whip: true, ..on };
        assert_eq!(way_of(obs, "video", false).await, None);
    }

    /// Nobody could read the list any more: it says nothing about now.
    #[tokio::test(start_paused = true)]
    async fn an_old_list_says_nothing() {
        let pool = SwitchPool::new(Arc::new(SwitchClient::new("http://origin.invalid")));
        let source = SourceState { video_codec: Some("VP8".into()), ..Default::default() };
        pool.set_sources(HashMap::from([("stream-s1".to_string(), source)])).await;
        tokio::time::advance(std::time::Duration::from_secs(20)).await;
        assert_eq!(of(Some(&pool), "s1", "video", false).await, Some(Way::Live));
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        assert_eq!(of(Some(&pool), "s1", "video", false).await, None);
    }

    #[tokio::test]
    async fn a_broadcast_that_is_not_listed_is_not_known() {
        let pool = SwitchPool::new(Arc::new(SwitchClient::new("http://origin.invalid")));
        assert_eq!(of(Some(&pool), "s1", "audio", false).await, None, "no list yet");
        pool.set_sources(HashMap::new()).await;
        assert_eq!(of(Some(&pool), "s1", "audio", false).await, None);
        assert_eq!(of(None, "s1", "audio", false).await, None, "no media server");
    }
}
