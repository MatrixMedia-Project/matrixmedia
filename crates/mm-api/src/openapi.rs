//! OpenAPI document assembly — spec generated from the code.
//!
//! Top-level document metadata (info, servers, tags, security schemes) is
//! ported from the hand-written `contracts/api/mm_api_v1.yaml` header; the
//! paths and component schemas are accumulated from the per-module
//! `OpenApiRouter` fragments, so a route or DTO change in the code is the
//! only way the generated spec changes.
//!
//! Conversion is incremental (see
//! `WorkingDirectory/docs/improvements/02-api-contract-typegen.md`): only the
//! client streams/recordings module (`crate::client`) is converted so far.
//! Until every module is converted, the generated document is emitted to
//! `contracts/api/generated/mm_api_gen.yaml` (via the `mm-openapi` bin) and
//! coexists with the hand-written `contracts/api/mm_api_v1.yaml`.

use utoipa::{Modify, OpenApi};
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};

#[derive(OpenApi)]
#[openapi(
    info(
        title = "MatrixMedia API",
        description = "MatrixMedia is an independent media streaming service for the Matrix \
ecosystem. It installs as a sidecar next to any Matrix homeserver and provides live \
audio/video streaming, VoD, and screen sharing.\n\n\
GENERATED SPEC — produced from the Axum handlers and serde DTOs in `crates/mm-api` by \
`cargo run -p mm-api --bin mm-openapi`. Do not edit by hand.\n\n\
Coverage: client streams/recordings module, `GET /discover/search` and the tier badge image routes so far; remaining modules are converted \
incrementally (the hand-written `mm_api_v1.yaml` still documents the rest).\n\n\
**Authentication:**\n\
- Client API endpoints require a Bearer MM JWT obtained via `/auth/token`.\n\
- Admin API endpoints require a Bearer shared secret configured at deployment.\n\
- The Appservice callback requires a Bearer `hs_token` issued by the homeserver.\n\n\
**Error envelope:**\n\
All non-2xx responses use a standard JSON envelope with `error` (machine-readable code), \
`message` (human-readable), and optional `retry_after_ms`.",
        license(name = "Apache-2.0", identifier = "Apache-2.0"),
    ),
    servers(
        (url = "http://localhost:6167", description = "Local development -- Client & Widget API"),
        (url = "http://localhost:6168", description = "Local development -- Admin API (localhost-only in production)"),
    ),
    tags(
        (name = "auth", description = "Authentication -- exchange Matrix OpenID tokens for MM JWTs"),
        (name = "streams", description = "Stream lifecycle -- create, join, leave, end, resume, query"),
        (name = "recordings", description = "Recording start/stop, listing, retrieval, and deletion"),
        (name = "discovery", description = "Search and browse the public catalogue"),
    ),
    modifiers(&SecuritySchemes),
)]
struct ApiDoc;

/// Registers the three bearer security schemes (ported from
/// `mm_api_v1.yaml` `components.securitySchemes`).
struct SecuritySchemes;

impl Modify for SecuritySchemes {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "mm_jwt",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("JWT")
                    .description(Some(
                        "MM session JWT obtained via `POST /auth/token`. HS256-signed, \
                         15-minute TTL. Claims include `iss: \"matrixmedia\"`, \
                         `aud: \"mm-api\"`, `sub: \"<matrix_user_id>\"`.",
                    ))
                    .build(),
            ),
        );
        components.add_security_scheme(
            "admin_token",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .description(Some(
                        "Shared secret configured via `MM_ADMIN_TOKEN` env var. Admin API \
                         listens on a separate port (default 6168) and is localhost-only \
                         by default.",
                    ))
                    .build(),
            ),
        );
        components.add_security_scheme(
            "hs_token",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .description(Some(
                        "Homeserver token (`hs_token`) from the appservice registration \
                         YAML. The homeserver sends this when pushing transaction batches.",
                    ))
                    .build(),
            ),
        );
    }
}

/// Assemble the full generated OpenAPI document: top-level metadata plus the
/// per-module path/schema fragments nested under their mount prefixes.
pub fn api_doc() -> utoipa::openapi::OpenApi {
    ApiDoc::openapi()
        // Client streams/recordings module — mounted at /_mm/client/v1 in
        // `crate::client_router`. Further modules merge here as they convert.
        .nest("/_mm/client/v1", crate::client::openapi_fragment())
        // Discovery: `GET /discover/search` so far — mounted at /_mm/client/v1 too.
        .nest("/_mm/client/v1", crate::discovery::openapi_fragment())
        // Tier badge image upload and serve — mounted at /_mm/client/v1 too.
        .nest("/_mm/client/v1", crate::badge_media::openapi_fragment())
        // S1 viewer proxy (FR-346) — mounted at /_mm/fleet/v1 in `client_router`.
        .nest("/_mm/fleet/v1", crate::switch_proxy::openapi_fragment())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_api_doc_contains_client_module_paths() {
        let doc = api_doc();
        let paths = &doc.paths.paths;
        assert!(paths.contains_key("/_mm/client/v1/streams"));
        assert!(
            paths
                .get("/_mm/client/v1/discover/search")
                .is_some_and(|p| p.get.is_some()),
            "search route missing from the spec"
        );
        assert!(paths.contains_key("/_mm/client/v1/streams/{id}/resume"));
        assert!(paths.contains_key("/_mm/client/v1/streams/{id}/pause"));
        assert!(paths.contains_key("/_mm/client/v1/recordings/{recording_id}"));
        // FR-314a: the per-broadcast transcode opt-in, GET and PUT on one path.
        let transcode = paths
            .get("/_mm/client/v1/streams/{id}/transcode")
            .expect("transcode opt-in route missing from the spec");
        assert!(transcode.get.is_some() && transcode.put.is_some());
        // VOD captions E2E: the per-broadcast captions opt-in, GET and PUT
        // on one path, plus the operator re-run for one recording.
        let captions = paths
            .get("/_mm/client/v1/streams/{id}/captions")
            .expect("captions opt-in route missing from the spec");
        assert!(captions.get.is_some() && captions.put.is_some());
        let rerun = paths
            .get("/_mm/client/v1/recordings/{id}/captions/rerun")
            .expect("captions rerun route missing from the spec");
        assert!(rerun.post.is_some());
        // The in-app credits banner: the caller's own account, read-only.
        let credits = paths
            .get("/_mm/client/v1/credits")
            .expect("credits route missing from the spec");
        assert!(credits.get.is_some() && credits.post.is_none());
        // The S1 proxy. This is the exact URL a shipped SDK builds by appending
        // `/api/viewers/offer` to the `switch_url` it was handed, so the mounted
        // prefix and the annotated path have to agree — and getting that wrong is
        // silent, because the route still exists, just not where clients look.
        assert!(
            paths.contains_key("/_mm/fleet/v1/streams/{id}/api/viewers/offer"),
            "the proxy offer route moved; shipped clients build this path verbatim"
        );
        assert!(paths.contains_key("/_mm/fleet/v1/streams/{id}/api/viewers"));
        // Schemas accumulated from the module fragment.
        let components = doc.components.as_ref().expect("components");
        assert!(components.schemas.contains_key("StreamResponse"));
        assert!(components.schemas.contains_key("ErrorResponse"));
        assert!(components.schemas.contains_key("CreditsResponse"));
        assert!(components.schemas.contains_key("CreditNotice"));
        // Security schemes ported from the hand-written header.
        assert!(components.security_schemes.contains_key("mm_jwt"));
    }

    #[test]
    fn badge_image_routes_are_in_the_spec() {
        let doc = api_doc();
        let p = &doc.paths.paths;
        assert!(
            p.get("/_mm/client/v1/creator/tiers/{tier_id}/badge")
                .is_some_and(|i| i.post.is_some()),
            "upload route missing; the dashboard posts to this exact path"
        );
        assert!(
            p.get("/_mm/client/v1/media/badges/{name}")
                .is_some_and(|i| i.get.is_some()),
            "serve route missing; badge_url points at this exact path"
        );
        assert!(
            doc.components
                .as_ref()
                .unwrap()
                .schemas
                .contains_key("BadgeUploadResponse")
        );
    }

    #[test]
    fn test_api_doc_serializes_to_yaml() {
        let yaml = api_doc().to_yaml().expect("to_yaml");
        assert!(yaml.starts_with("openapi:"));
    }
}
