//! What players get of a recording whose video is H.264, as OBS sends it.
//!
//! mm-switch writes every recording into the same kind of file. With VP8 that is WebM, which
//! players open while its MP4 is being made, and after that when they have no use for the MP4.
//! With H.264 it is Matroska, which iPhones and Safari do not open at all. So nobody gets a link
//! to that file: the recording is `processing` until its MP4 is there, and then the MP4 is the
//! file to play. In the database such a recording is `ready` like any other, because it is
//! complete, and everything that works on complete recordings goes by that.

use mm_core::switch_client::RecordingFile;
use mm_db::models::Recording;

/// `mm_recordings.mime_type` of a recording that only its MP4 can be played of.
pub(crate) const RAW_H264: &str = "video/x-matroska";

pub(crate) fn mime_type(file: RecordingFile, is_audio: bool) -> &'static str {
    match file {
        RecordingFile::H264 => RAW_H264,
        RecordingFile::WebM if is_audio => "audio/webm",
        RecordingFile::WebM => "video/webm",
    }
}

/// The state of a recording as clients see it.
pub(crate) fn shown_status(r: &Recording) -> &str {
    let elsewhere = r.cdn_url.is_some() || r.mxc_url.is_some();
    if r.mime_type != RAW_H264 || r.status != "ready" || elsewhere {
        return &r.status;
    }
    match r.mp4_status.as_str() {
        "ready" => "ready",
        "failed" => "failed",
        _ => "processing",
    }
}

/// The storage key of the file that `playback_url` names, `None` while there is none. Apps
/// take a recording without a `playback_url` for one that cannot be played, so an MP4 that is
/// the only file to play is named there as well.
pub(crate) fn playable_key(r: &Recording) -> Option<String> {
    if r.mime_type != RAW_H264 {
        return Some(r.storage_key.clone());
    }
    let stem = r.storage_key.strip_suffix(".webm")?;
    (r.mp4_status == "ready").then(|| format!("{stem}.mp4"))
}
