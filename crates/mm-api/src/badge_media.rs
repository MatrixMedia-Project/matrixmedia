//! Tier badge images: a creator's upload, and the public GET the apps load.
//!
//! `POST /_mm/client/v1/creator/tiers/{tier_id}/badge` takes one multipart field named `file`,
//! buffered in memory (the body is capped at [`BADGE_UPLOAD_BODY_LIMIT`], below the 1 MiB every
//! JSON route already accepts). The image is judged by its magic bytes only
//! ([`classify_badge_image`]), stored through [`MediaStorage`] under its content hash, and the
//! tier's `badge_url` is set to this server's own URL for it.
//!
//! `GET /_mm/client/v1/media/badges/{name}` serves a stored image to anyone: no auth, no
//! monetization switch. The apps accept a badge image only from this server's host, so it lives
//! under the client prefix every edge already routes to mm-core.

use std::sync::Arc;

use axum::extract::multipart::MultipartRejection;
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use mm_core::config_handle::ConfigHandle;
use mm_core::error::{ErrorCode, ErrorResponse, MMError};
use mm_core::media::MediaStorage;
use serde::Serialize;
use sqlx::PgPool;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::badge_image::{
    BADGE_KEY_PREFIX, BadgeImageError, MAX_BADGE_IMAGE_BYTES, badge_object_name, badge_public_url,
    classify_badge_image, https_public_base, parse_badge_object_name, parse_public_url,
};
use crate::error::ApiError;
use crate::guards::require_subscriptions_cfg;
use crate::middleware::AuthUser;
use crate::monetization::ensure_tier_owner;
use crate::rate_limit::SignupRateLimiter;
use crate::state::SharedState;

/// Badge uploads per creator per hour.
pub const UPLOADS_PER_CREATOR_PER_HOUR: u32 = 30;
/// The whole upload body: the image plus the multipart framing around it.
pub const BADGE_UPLOAD_BODY_LIMIT: usize = MAX_BADGE_IMAGE_BYTES + 16 * 1024;

const BAD_FORM: &str = "Send the image as multipart/form-data in a field named file.";
const NOT_FOUND: &str = "badge image not found";

#[derive(Clone)]
pub struct BadgeMedia {
    pub pool: PgPool,
    pub storage: Arc<dyn MediaStorage>,
    pub config: ConfigHandle,
    pub limiter: Arc<SignupRateLimiter>,
}

impl BadgeMedia {
    pub fn from_state(s: &SharedState) -> Self {
        Self {
            pool: s.signup_pool.clone(),
            storage: s.media_storage.clone(),
            config: s.config_handle.clone(),
            limiter: Arc::new(SignupRateLimiter::new(UPLOADS_PER_CREATOR_PER_HOUR)),
        }
    }
}

fn api_router() -> utoipa_axum::router::OpenApiRouter<BadgeMedia> {
    use utoipa_axum::router::OpenApiRouter;
    use utoipa_axum::routes;

    OpenApiRouter::new()
        .routes(routes!(upload_tier_badge))
        .routes(routes!(get_badge_image))
        // Overrides the listener-wide 1 MiB limit (as fleet_boot_report does). The GET has no
        // body, so the limit does nothing there.
        .layer(DefaultBodyLimit::max(BADGE_UPLOAD_BODY_LIMIT))
}

/// Mounted under `/_mm/client/v1`.
pub fn routes(m: BadgeMedia) -> Router {
    api_router().with_state(m).into()
}

/// The generated paths, nested at `/_mm/client/v1` by `openapi.rs`.
pub fn openapi_fragment() -> utoipa::openapi::OpenApi {
    api_router().split_for_parts().1
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BadgeUploadResponse {
    /// This server's own URL for the stored image, now set as the tier's `badge_url`.
    pub badge_url: String,
}

/// The multipart body of the upload: one field named `file`.
#[derive(ToSchema)]
#[allow(dead_code)]
pub struct BadgeUploadForm {
    /// The image: PNG, JPEG, WebP or GIF.
    #[schema(value_type = String, format = Binary)]
    file: Vec<u8>,
}

fn invalid(message: &str) -> MMError {
    MMError::api(ErrorCode::InvalidRequest, message)
}

fn too_large() -> MMError {
    invalid(BadgeImageError::TooLarge.message())
}

/// The base of this server's badge URLs: `server.public_url` when it parses as a plain
/// `https://host[:port][/path]`, as the parser serialises it, without a trailing `/`.
/// No host means the URL points nowhere; userinfo, a query or a fragment would end up in
/// every stored badge URL.
fn badge_url_base(public_url: Option<&str>) -> Option<String> {
    let url = parse_public_url(https_public_base(public_url))?;
    let plain = url.scheme() == "https"
        && url.host_str().is_some_and(|h| !h.is_empty())
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    plain.then(|| url.as_str().trim_end_matches('/').to_owned())
}

/// Upload a tier's badge image.
///
/// The steps run in this order on purpose: the feature gates, then the tier owner, then the
/// size and rate limits, and only then is the body read.
#[utoipa::path(
    post,
    path = "/creator/tiers/{tier_id}/badge",
    tag = "monetization-creator",
    params(("tier_id" = Uuid, Path, description = "The creator's own tier")),
    request_body(content = BadgeUploadForm, content_type = "multipart/form-data"),
    responses(
        (status = 200, description = "Stored; the tier's badge_url is now this server's URL for the image", body = BadgeUploadResponse),
        (status = 400, description = "No `file` field; the file is empty; larger than 256 KiB (\"The badge image is larger than 256 KiB.\"); not a PNG, JPEG, WebP or GIF (\"The badge image must be a PNG, JPEG, WebP or GIF file.\"); or wider or taller than 512 pixels (\"Badge images can be at most 512\u{d7}512 pixels.\")", body = ErrorResponse),
        (status = 401, description = "Missing JWT, or not the tier's owner (MM_FORBIDDEN, the same answer as PUT /creator/tiers/{tier_id})", body = ErrorResponse),
        (status = 404, description = "Tier not found", body = ErrorResponse),
        (status = 429, description = "More than 30 uploads per creator per hour", body = ErrorResponse),
        (status = 501, description = "Subscriptions off, or server.public_url is not a plain https URL", body = ErrorResponse),
    ),
    security(("mm_jwt" = [])),
)]
async fn upload_tier_badge(
    auth: AuthUser,
    State(m): State<BadgeMedia>,
    Path(tier_id): Path<Uuid>,
    headers: HeaderMap,
    multipart: Result<Multipart, MultipartRejection>,
) -> Result<Json<BadgeUploadResponse>, ApiError> {
    let cfg = m.config.load();
    require_subscriptions_cfg(&cfg)?;
    let base = badge_url_base(cfg.server.public_url.as_deref()).ok_or_else(|| {
        MMError::api(
            ErrorCode::FeatureDisabled,
            "Badge image uploads need server.public_url to be an https URL",
        )
    })?;
    let caller = auth.user_id.0.as_str();

    // Outer `None`: no such tier. Inner `None`: a platform default, which nobody owns.
    let owner: Option<Option<String>> =
        sqlx::query_scalar("SELECT creator_user_id FROM mm_subscription_tiers WHERE id = $1")
            .bind(tier_id)
            .fetch_optional(&m.pool)
            .await
            .map_err(|e| MMError::Database(e.to_string()))?;
    let Some(owner) = owner else {
        return Err(MMError::api(ErrorCode::NotFound, "Tier not found").into());
    };
    ensure_tier_owner(owner.as_deref(), caller)?;

    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > BADGE_UPLOAD_BODY_LIMIT as u64) {
        return Err(too_large().into());
    }
    m.limiter.allow(caller).map_err(MMError::rate_limited)?;

    let mut multipart = multipart.map_err(|_| invalid(BAD_FORM))?;
    // The body limit can trip here already: the parser reads ahead to find the first part.
    let field = match multipart.next_field().await {
        Ok(Some(field)) if field.name() == Some("file") => field,
        Ok(_) => return Err(invalid(BAD_FORM).into()),
        Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => return Err(too_large().into()),
        Err(_) => return Err(invalid(BAD_FORM).into()),
    };
    let bytes = field.bytes().await.map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            too_large()
        } else {
            invalid("The upload was interrupted.")
        }
    })?;
    let kind = classify_badge_image(&bytes).map_err(|e| invalid(e.message()))?;

    let name = badge_object_name(&bytes, kind);
    let key = format!("{BADGE_KEY_PREFIX}{name}");
    // Addressed by content: an existing object already holds these bytes, and an object that
    // clients cache as immutable is never rewritten.
    if !m.storage.exists(&key).await? {
        m.storage.put(&key, &bytes, kind.content_type()).await?;
    }
    // The record of who stored (or re-used) an object, for a takedown.
    tracing::info!(
        user = %caller,
        tier_id = %tier_id,
        object = %name,
        bytes = bytes.len(),
        "badge image stored"
    );

    // Always this server's own URL, never `MediaStorage::public_url`: the apps refuse a badge
    // image from any other host, a CDN's included.
    let badge_url = badge_public_url(&base, &name);
    let updated = sqlx::query(
        "UPDATE mm_subscription_tiers SET badge_url = $1, updated_at = now()
         WHERE id = $2 AND creator_user_id = $3",
    )
    .bind(&badge_url)
    .bind(tier_id)
    .bind(caller)
    .execute(&m.pool)
    .await
    .map_err(|e| MMError::Database(e.to_string()))?;
    // The tier was deleted (or changed hands) while the image was read.
    if updated.rows_affected() == 0 {
        return Err(MMError::api(ErrorCode::NotFound, "Tier not found").into());
    }
    // The badges cache shows the new image within its 30 s TTL.
    Ok(Json(BadgeUploadResponse { badge_url }))
}

/// Serve a stored badge image. Public: no auth, no monetization switch.
#[utoipa::path(
    get,
    path = "/media/badges/{name}",
    tag = "monetization-viewer",
    params(("name" = String, Path, description = "64 lowercase hex characters plus .png, .jpg, .webp or .gif", pattern = r"^[0-9a-f]{64}\.(png|jpg|webp|gif)$")),
    responses(
        (status = 200, description = "The image; Content-Type image/png, image/jpeg, image/webp or image/gif; immutable", content(("image/png"), ("image/jpeg"), ("image/webp"), ("image/gif"))),
        (status = 404, description = "No such badge image", body = ErrorResponse),
    ),
    security(()),
)]
async fn get_badge_image(
    State(m): State<BadgeMedia>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let not_found = || MMError::api(ErrorCode::NotFound, NOT_FOUND);
    let kind = parse_badge_object_name(&name).ok_or_else(not_found)?;
    let bytes = m
        .storage
        .get(&format!("{BADGE_KEY_PREFIX}{name}"))
        .await?
        .ok_or_else(not_found)?;
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static(kind.content_type()),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            ),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monetization::validate_badge_url;

    /// The dashboard's Save sends a tier's stored badge_url back through the tier update,
    /// so the URL an upload stores must pass the badge_url check.
    #[test]
    fn an_uploaded_badge_url_passes_the_badge_url_check() {
        let name = format!("{}.gif", "0f".repeat(32));
        for public_url in [
            "https://mm.example",
            "https://mm.example/",
            "https://mm.example:8443",
            "https://mm.example/base",
            "https://mm.example/base/",
            "https://MM.Example:443/base/",
        ] {
            let base = badge_url_base(Some(public_url)).expect(public_url);
            let url = badge_public_url(&base, &name);
            assert!(
                validate_badge_url(&url, Some(public_url)).is_ok(),
                "{public_url} -> {url}"
            );
        }
    }
}
