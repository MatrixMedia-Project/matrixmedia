//! Ad-creative conversion policy (internal spec 2026-10-11): what profile v1 encodes, which
//! uploads are accepted, and how an encoded file is judged. Pure — no processes, no files, no
//! database. mm-media-worker does the I/O and hands this module strings and bytes.
pub mod ebml;
pub mod error;
pub mod media_url;
pub mod probe;
pub mod profile;
pub mod validate;
pub mod verify;

pub use error::{ConversionError, ErrorCode};
pub use media_url::{classify_cdn_url, local_rel_path, public_media_url, LocalMedia};
pub use probe::{Loudness, Ratio, SourceInfo, SourceKind, VideoInfo};
pub use profile::{Geometry, Plan, RenditionKind, PROFILE_VERSION};
pub use validate::{validate, Limits, Warning};
pub use verify::Facts;
