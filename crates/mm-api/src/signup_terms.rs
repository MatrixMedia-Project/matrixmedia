//! What a new person has to accept, told before there is an account.
//!
//! Public; version and links are operator-set settings, re-read per request.

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderName, header},
    routing::get,
};
use mm_core::config::MatrixConfig;
use mm_core::config_handle::ConfigHandle;
use serde::Serialize;

use crate::legal::published_url;

#[derive(Debug, Serialize)]
pub struct SignupTerms {
    /// What `POST /register` accepts as `tos_version`; sent without any link too,
    /// or an app could only guess it.
    pub tos_version: String,
    /// The `policies` of the Matrix protocol's `m.login.terms`, unchanged.
    pub policies: Policies,
}

/// Policy id to document; one without a published link is left out.
#[derive(Debug, Serialize)]
pub struct Policies {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terms_of_service: Option<Policy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privacy_policy: Option<Policy>,
}

/// The protocol puts the language codes beside `version`.
#[derive(Debug, Serialize)]
pub struct Policy {
    pub version: String,
    pub en: PolicyText,
}

#[derive(Debug, Serialize)]
pub struct PolicyText {
    pub name: &'static str,
    pub url: String,
}

pub fn signup_terms(m: &MatrixConfig) -> SignupTerms {
    let version = &m.signup_tos_current_version;
    let policy = |name, link: &Option<String>| {
        published_url(link.as_deref()).map(|url| Policy {
            version: version.clone(),
            en: PolicyText { name, url },
        })
    };
    SignupTerms {
        tos_version: version.clone(),
        policies: Policies {
            terms_of_service: policy("Terms of Service", &m.signup_terms_url),
            privacy_policy: policy("Privacy Policy", &m.signup_privacy_url),
        },
    }
}

async fn get_terms(
    State(config): State<ConfigHandle>,
) -> ([(HeaderName, &'static str); 1], Json<SignupTerms>) {
    let terms = signup_terms(&config.load().matrix);
    ([(header::CACHE_CONTROL, "no-store")], Json(terms))
}

/// `GET /register/terms`, unauthenticated.
pub fn routes(config: ConfigHandle) -> Router {
    Router::new()
        .route("/register/terms", get(get_terms))
        .with_state(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
        response::Response,
    };
    use mm_core::config::Config;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    const TERMS: &str = "https://example.org/terms.html";
    const PRIVACY: &str = "https://example.org/privacy.html";

    fn handle(terms: Option<&str>, privacy: Option<&str>) -> ConfigHandle {
        let mut c = Config::default();
        c.matrix.signup_terms_url = terms.map(str::to_owned);
        c.matrix.signup_privacy_url = privacy.map(str::to_owned);
        ConfigHandle::new(c)
    }

    /// Without any login.
    async fn ask(app: &Router) -> Response {
        let request = Request::get("/register/terms").body(Body::empty());
        app.clone().oneshot(request.unwrap()).await.unwrap()
    }

    async fn json_of(response: Response) -> Value {
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    }

    async fn answer(config: ConfigHandle) -> Value {
        let response = ask(&routes(config)).await;
        assert_eq!(response.status(), StatusCode::OK);
        json_of(response).await
    }

    /// `policies` is word for word what the protocol sends in `m.login.terms`.
    #[tokio::test]
    async fn both_documents_in_the_form_of_the_protocol() {
        assert_eq!(
            answer(handle(Some(TERMS), Some(PRIVACY))).await,
            json!({
                "tos_version": "v1",
                "policies": {
                    "terms_of_service": {
                        "version": "v1",
                        "en": { "name": "Terms of Service", "url": TERMS },
                    },
                    "privacy_policy": {
                        "version": "v1",
                        "en": { "name": "Privacy Policy", "url": PRIVACY },
                    },
                },
            })
        );
    }

    #[tokio::test]
    async fn only_the_document_that_has_a_link() {
        let terms = answer(handle(Some(TERMS), None)).await;
        assert_eq!(terms["policies"]["terms_of_service"]["en"]["url"], TERMS);
        assert_eq!(terms["policies"].as_object().unwrap().len(), 1, "{terms}");

        let privacy = answer(handle(None, Some(PRIVACY))).await;
        assert_eq!(privacy["policies"]["privacy_policy"]["en"]["url"], PRIVACY);
        assert_eq!(
            privacy["policies"].as_object().unwrap().len(),
            1,
            "{privacy}"
        );
    }

    /// Without the version an app could only guess what sign-up accepts.
    #[tokio::test]
    async fn no_link_still_names_the_version() {
        assert_eq!(
            answer(handle(None, None)).await,
            json!({ "tos_version": "v1", "policies": {} })
        );
    }

    /// Values from the environment are not checked when they are read.
    #[tokio::test]
    async fn a_bad_link_is_not_published() {
        for bad in [
            "javascript:alert(1)",
            "https://user:pw@example.org/t",
            "example.org/t",
            " ",
        ] {
            assert_eq!(
                answer(handle(Some(bad), Some(PRIVACY))).await["policies"],
                json!({ "privacy_policy": {
                    "version": "v1",
                    "en": { "name": "Privacy Policy", "url": PRIVACY },
                } }),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn a_saved_change_shows_at_once() {
        let config = handle(None, None);
        let app = routes(config.clone());
        let first = ask(&app).await;
        assert_eq!(first.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(json_of(first).await["tos_version"], "v1");

        let mut c = (*config.load()).clone();
        c.matrix.signup_tos_current_version = "v2".into();
        c.matrix.signup_terms_url = Some(TERMS.into());
        config.store(c);

        let body = json_of(ask(&app).await).await;
        assert_eq!(body["tos_version"], "v2");
        assert_eq!(body["policies"]["terms_of_service"]["version"], "v2");
        assert_eq!(body["policies"]["terms_of_service"]["en"]["url"], TERMS);
    }
}
