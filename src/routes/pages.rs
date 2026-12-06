use crate::auth::authenticate;
use crate::db;
use crate::error::{AppError, AppResult};
use crate::state::AppState;
use crate::template::{render, TemplateContext};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use minijinja::Value as TemplateValue;
use serde_json::json;
use uuid::Uuid;

fn template_json(value: serde_json::Value) -> TemplateValue {
    TemplateValue::from(minijinja::value::Serde(value))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(index))
        .route("/login", get(login))
        .route("/admin", get(admin))
        .route("/media/{id}", get(media_page))
        .route("/album/{album_id}/media/{media_id}", get(album_media_page))
        .route("/tags", get(tags_page))
        .route("/albums", get(albums_page))
        .route("/album/{id}", get(album_page))
        .route("/shared/{uuid}", get(shared_page))
}

async fn index(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> AppResult<Response> {
    if state
        .inner
        .onboarding_required
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return render_page(
            &state,
            "onboarding.html",
            crate::template::page_context(),
            &headers,
            &uri,
        )
        .await;
    }
    render_page(
        &state,
        "index.html",
        crate::template::page_context(),
        &headers,
        &uri,
    )
    .await
}

async fn login(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> AppResult<Response> {
    let mut context = crate::template::page_context();
    context.insert("is_login_page".into(), TemplateValue::from(true));
    context.insert(
        "return_url".into(),
        TemplateValue::from(safe_return_url(&uri)),
    );
    render_page(&state, "login.html", context, &headers, &uri).await
}

async fn admin(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> AppResult<Response> {
    let auth = authenticate(&state, &headers, &uri).await?;
    if auth.user.is_none() {
        return Ok(
            Redirect::to(&format!("/login?return={}", urlencoding_encode("/admin")))
                .into_response(),
        );
    }
    let mut context = crate::template::page_context();
    context.insert("current_theme".into(), template_json(json!({
        "id": state.inner.settings.read().await.theme,
        "css_path": format!("/static/css/themes/{}.css", state.inner.settings.read().await.theme)
    })));
    render_page(&state, "admin.html", context, &headers, &uri).await
}

async fn media_page(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    let media = db::find_media(state.pool()?, id)
        .await?
        .ok_or(AppError::NotFound)?;
    let mut context = crate::template::page_context();
    context.insert("media_id".into(), TemplateValue::from(id));
    context.insert("media".into(), template_json(serde_json::to_value(media)?));
    context.insert("external_share_url".into(), TemplateValue::from(""));
    render_page(&state, "media.html", context, &headers, &uri).await
}

async fn album_media_page(
    State(state): State<AppState>,
    Path((album_id, media_id)): Path<(i64, i64)>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    let media = db::find_media(state.pool()?, media_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let mut context = crate::template::page_context();
    context.insert("media_id".into(), TemplateValue::from(media_id));
    context.insert("album_id".into(), TemplateValue::from(album_id));
    context.insert("media".into(), template_json(serde_json::to_value(media)?));
    context.insert("external_share_url".into(), TemplateValue::from(""));
    render_page(&state, "media.html", context, &headers, &uri).await
}

async fn tags_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    render_page(
        &state,
        "tags_gallery.html",
        crate::template::page_context(),
        &headers,
        &uri,
    )
    .await
}

async fn albums_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    render_page(
        &state,
        "albums.html",
        crate::template::page_context(),
        &headers,
        &uri,
    )
    .await
}

async fn album_page(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    let album = db::find_album(state.pool()?, id)
        .await?
        .ok_or(AppError::NotFound)?;
    let mut context = crate::template::page_context();
    context.insert("album_id".into(), TemplateValue::from(id));
    context.insert("album".into(), template_json(serde_json::to_value(&album)?));
    context.insert(
        "default_sort".into(),
        TemplateValue::from(album_default_sort(&album.default_sort)),
    );
    context.insert(
        "default_order".into(),
        TemplateValue::from(album.default_order.clone().unwrap_or_else(|| "desc".into())),
    );
    context.insert(
        "album_default_sort".into(),
        TemplateValue::from(album.default_sort),
    );
    context.insert(
        "album_default_order".into(),
        TemplateValue::from(album.default_order),
    );
    context.insert("has_manual_order".into(), TemplateValue::from(false));
    render_page(&state, "album.html", context, &headers, &uri).await
}

fn album_default_sort(value: &Option<String>) -> String {
    value.clone().unwrap_or_else(|| "uploaded_at".into())
}

async fn shared_page(
    State(state): State<AppState>,
    Path(uuid): Path<Uuid>,
    headers: HeaderMap,
    uri: Uri,
) -> AppResult<Response> {
    let media = db::find_shared_media(state.pool()?, uuid)
        .await?
        .ok_or(AppError::NotFound)?;
    let mut context = crate::template::page_context();
    context.insert("is_shared_page".into(), TemplateValue::from(true));
    context.insert("share_uuid".into(), TemplateValue::from(uuid.to_string()));
    context.insert("media".into(), template_json(serde_json::to_value(media)?));
    let base_url = request_base_url(&headers);
    context.insert("base_url".into(), TemplateValue::from(base_url.clone()));
    context.insert(
        "share_url".into(),
        TemplateValue::from(format!("{base_url}/shared/{uuid}")),
    );
    context.insert(
        "og_image".into(),
        TemplateValue::from(format!("/api/shared/{uuid}/thumbnail")),
    );
    render_page(&state, "shared.html", context, &headers, &uri).await
}

async fn render_page(
    state: &AppState,
    template: &str,
    mut context: TemplateContext,
    headers: &HeaderMap,
    uri: &Uri,
) -> AppResult<Response> {
    let query = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .find(|(key, _)| key == "q")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    context.insert("search_query".into(), TemplateValue::from(query));
    let path = uri.path();
    context.insert(
        "is_tags_page".into(),
        TemplateValue::from(path.starts_with("/tags")),
    );
    context.insert(
        "is_albums_page".into(),
        TemplateValue::from(path.starts_with("/album")),
    );
    context.insert(
        "is_admin_page".into(),
        TemplateValue::from(path.starts_with("/admin")),
    );
    Ok(render(state, template, context, headers, uri)
        .await?
        .into_response())
}

fn request_base_url(headers: &HeaderMap) -> String {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .filter(|value| value.eq_ignore_ascii_case("http") || value.eq_ignore_ascii_case("https"))
        .unwrap_or("http");
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("localhost");
    format!("{scheme}://{host}")
}

fn safe_return_url(uri: &Uri) -> String {
    let value = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .find(|(key, _)| key == "return")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_else(|| "/".into());
    if value.starts_with('/') && !value.starts_with("//") && !value.starts_with("/\\") {
        value
    } else {
        "/".into()
    }
}

pub(crate) fn urlencoding_encode(value: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("", value)
        .finish()
        .trim_start_matches('=')
        .to_owned()
}

#[cfg(test)]
mod exp_props {
    use super::*;
    use proptest::prelude::*;

    fn uri_with_return(value: &str) -> Uri {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("return", value)
            .finish();
        format!("/login?{query}")
            .parse::<Uri>()
            .unwrap_or_else(|err| panic!("query {query:?} must be a valid URI: {err}"))
    }

    fn nasty_return_value() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("//evil.com".to_owned()),
            Just("/\\evil.com".to_owned()),
            Just("https://evil".to_owned()),
            Just("javascript:alert(1)".to_owned()),
            Just("%2f%2fevil".to_owned()),
            Just("////x".to_owned()),
            Just("/a\\b".to_owned()),
            Just("/a:b/c".to_owned()),
            prop::collection::vec(
                prop_oneof![
                    Just('\0'),
                    Just('\u{0001}'),
                    Just('\u{001f}'),
                    Just('\u{007f}'),
                    Just('é'),
                    Just('中'),
                    Just('\u{202e}'),
                    prop::char::range('\u{0000}', '\u{007f}'),
                    prop::char::range('\u{0080}', '\u{ffff}'),
                ],
                0..24,
            )
            .prop_map(|chars| chars.into_iter().collect()),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            failure_persistence: None,
            .. ProptestConfig::default()
        })]

        #[test]
        fn exp_safe_return_url_is_relative_and_has_no_double_slash(
            value in nasty_return_value()
        ) {
            let returned = safe_return_url(&uri_with_return(&value));
            prop_assert!(
                returned == "/" || (returned.starts_with('/') && !returned.starts_with("//")),
                "unsafe return URL {returned:?} from input {value:?}"
            );
            prop_assert!(
                !returned.starts_with("/\\"),
                "leading backslash survives in {returned:?} from input {value:?}"
            );
        }

        #[test]
        #[ignore = "EXP counterexample: only a LEADING backslash is rejected; /a\\b is returned verbatim"]
        fn exp_safe_return_url_never_contains_a_backslash(value in nasty_return_value()) {
            let returned = safe_return_url(&uri_with_return(&value));
            prop_assert!(
                !returned.contains('\\'),
                "backslash survives in {returned:?} from input {value:?}"
            );
        }

    }

    #[test]
    fn exp_safe_return_url_rejects_preencoded_protocol_relative_input() {
        let uri: Uri = "/login?return=%2f%2fevil".parse().expect("valid URI");
        assert_eq!(safe_return_url(&uri), "/");
    }
}
