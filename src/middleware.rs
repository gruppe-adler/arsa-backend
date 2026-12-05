use std::sync::Arc;

use crate::{AppState, config::AppConfig};
use axum::{
    body::Body,
    http::{
        HeaderMap, HeaderValue, Request, StatusCode,
        header::{HOST, ORIGIN, UPGRADE},
    },
    middleware::Next,
    response::Response,
};
use axum_cookie::CookieManager;

pub async fn auth_middleware(mut req: Request<Body>, next: Next) -> Result<Response, StatusCode> {
    let state = req
        .extensions()
        .get::<Arc<AppState>>()
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?
        .clone();

    let cookie_manager = req
        .extensions()
        .get::<Result<CookieManager, (StatusCode, String)>>()
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?
        .as_ref()
        .map_err(|_| StatusCode::BAD_REQUEST)?;

    // No session, an unknown one, or one that could not be refreshed: the user has to sign in (again).
    let claims = get_claims(&state, cookie_manager)
        .await
        .ok_or(StatusCode::UNAUTHORIZED)?;

    // Signed in, but not allowed to use the app.
    if !claims.has_role(&AppConfig::get().access_role) {
        return Err(StatusCode::FORBIDDEN);
    }

    req.extensions_mut().insert(claims);

    Ok(next.run(req).await)
}

/// Rejects requests from other sites that could change something or open the WebSocket.
///
/// The session cookie is `SameSite=None`, so the browser sends it along with requests that other
/// sites trigger. CORS only keeps them from reading the answer: a form posted from another site
/// still runs, and WebSockets aren't covered by CORS at all. Browsers send `Origin` with both, so
/// only the frontend's origins (`ARSA_ALLOWED_ORIGINS`) and the backend's own are let through. The
/// backend's own is the origin of `ARSA_OIDC_CALLBACK_URI`, or the request's `Host` with that
/// origin's scheme.
/// Requests without `Origin` don't come from a page in a browser, and pass.
pub async fn origin_middleware(req: Request<Body>, next: Next) -> Result<Response, StatusCode> {
    let headers = req.headers();
    let needs_check = !req.method().is_safe() || is_websocket_upgrade(headers);

    let config = AppConfig::get();
    if needs_check
        && !origin_allowed(
            headers.get(ORIGIN),
            headers.get(HOST),
            &config.allowed_origins,
            config.backend_origin.as_ref(),
        )
    {
        return Err(StatusCode::FORBIDDEN);
    }

    Ok(next.run(req).await)
}

fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(UPGRADE)
        .is_some_and(|upgrade| upgrade.as_bytes().eq_ignore_ascii_case(b"websocket"))
}

fn origin_allowed(
    origin: Option<&HeaderValue>,
    host: Option<&HeaderValue>,
    allowed_origins: &[HeaderValue],
    backend_origin: Option<&HeaderValue>,
) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    if allowed_origins.contains(origin) || backend_origin == Some(origin) {
        return true;
    }

    // Same origin, e.g. the Swagger UI the backend serves itself. `Host` carries no scheme, so the
    // backend's own scheme is taken from `ARSA_OIDC_CALLBACK_URI`: otherwise a page served over
    // plain http on the backend's host name would pass for an https backend.
    let scheme = backend_origin
        .and_then(|origin| origin.to_str().ok())
        .and_then(|origin| origin.split_once("://"))
        .map_or("https", |(scheme, _)| scheme);
    let origin_host = origin.to_str().ok().and_then(|origin| {
        origin
            .strip_prefix(scheme)
            .and_then(|origin| origin.strip_prefix("://"))
    });
    match (origin_host, host.and_then(|host| host.to_str().ok())) {
        (Some(origin_host), Some(host)) => origin_host.eq_ignore_ascii_case(host),
        _ => false,
    }
}

pub async fn get_claims(
    state: &Arc<AppState>,
    cookie_manager: &CookieManager,
) -> Option<crate::endpoints::auth::Claims> {
    let session_id = cookie_manager
        .get("session")
        .map(|cookie| cookie.value().to_string())?;
    session_claims(state, Some(cookie_manager), &session_id).await
}

/// The session's claims, refreshed when due. `None` when the user has to sign in again. With a
/// `cookie_manager`, the session cookie is set again when due; a WebSocket has none to set it with.
pub async fn session_claims(
    state: &Arc<AppState>,
    cookie_manager: Option<&CookieManager>,
    session_id: &str,
) -> Option<crate::endpoints::auth::Claims> {
    let mut claims = state.sessions.read().await.get(session_id)?.clone();

    if claims.needs_refresh() {
        claims = crate::endpoints::auth::refresh_session(state, session_id).await?;
    }
    if let Some(cookie_manager) = cookie_manager {
        crate::endpoints::auth::renew_session_cookie(state, cookie_manager, session_id, &claims)
            .await;
    }

    Some(claims)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(s: &str) -> HeaderValue {
        HeaderValue::from_str(s).unwrap()
    }

    fn allowed(origin: Option<&str>, host: Option<&str>) -> bool {
        allowed_with_backend(origin, host, "https://api.arsa.example.org")
    }

    fn allowed_with_backend(origin: Option<&str>, host: Option<&str>, backend: &str) -> bool {
        let allowed_origins = [value("https://arsa.example.org")];
        origin_allowed(
            origin.map(value).as_ref(),
            host.map(value).as_ref(),
            &allowed_origins,
            Some(&value(backend)),
        )
    }

    #[test]
    fn lets_the_frontend_through() {
        assert!(allowed(
            Some("https://arsa.example.org"),
            Some("api.arsa.example.org")
        ));
    }

    #[test]
    fn lets_requests_without_origin_through() {
        assert!(allowed(None, Some("api.arsa.example.org")));
    }

    #[test]
    fn lets_the_backends_own_origin_through() {
        assert!(allowed(
            Some("https://api.arsa.example.org"),
            Some("api.arsa.example.org")
        ));
        // Another host name for the backend, e.g. its address on the local network
        assert!(allowed(
            Some("https://10.0.0.5:3000"),
            Some("10.0.0.5:3000")
        ));
        assert!(allowed_with_backend(
            Some("http://localhost:3000"),
            Some("localhost:3000"),
            "http://localhost:3000"
        ));
        assert!(allowed_with_backend(
            Some("http://127.0.0.1:3000"),
            Some("127.0.0.1:3000"),
            "http://localhost:3000"
        ));
    }

    #[test]
    fn rejects_the_backends_host_with_another_scheme() {
        assert!(!allowed(
            Some("http://api.arsa.example.org"),
            Some("api.arsa.example.org")
        ));
        assert!(!allowed(
            Some("http://10.0.0.5:3000"),
            Some("10.0.0.5:3000")
        ));
        assert!(!allowed_with_backend(
            Some("https://localhost:3000"),
            Some("localhost:3000"),
            "http://localhost:3000"
        ));
    }

    #[test]
    fn lets_the_backends_own_origin_through_behind_a_proxy() {
        // The proxy set `Host` to the upstream address.
        assert!(allowed(
            Some("https://api.arsa.example.org"),
            Some("arsa:3000")
        ));
        assert!(!allowed(
            Some("https://evil.example.com"),
            Some("arsa:3000")
        ));
    }

    #[test]
    fn rejects_other_sites() {
        assert!(!allowed(
            Some("https://evil.example.com"),
            Some("api.arsa.example.org")
        ));
        assert!(!allowed(Some("null"), Some("api.arsa.example.org")));
        assert!(!allowed(Some("https://evil.example.com"), None));
        // Same host name, other port
        assert!(!allowed(
            Some("http://localhost:8000"),
            Some("localhost:3000")
        ));
    }

    #[tokio::test]
    async fn renews_the_session_cookie_even_after_a_websocket_used_the_session() {
        crate::test_support::init_config();
        let state = crate::test_support::state().await;
        let session: crate::endpoints::auth::Claims = serde_json::from_value(serde_json::json!({
            "sub": "test-user",
            // Not due for refresh
            "exp": chrono::Utc::now().timestamp() + 3600,
        }))
        .unwrap();
        state
            .sessions
            .write()
            .await
            .insert("session".to_string(), session);
        let sets_cookie = |cookie_manager: &CookieManager| {
            cookie_manager
                .as_header_value()
                .iter()
                .any(|header| header.starts_with("session=session;"))
        };

        // A WebSocket's check can't set the cookie, and leaves it due.
        assert!(session_claims(&state, None, "session").await.is_some());
        let request = CookieManager::new(Default::default());
        assert!(
            session_claims(&state, Some(&request), "session")
                .await
                .is_some()
        );
        assert!(sets_cookie(&request));

        // Just set
        let request = CookieManager::new(Default::default());
        assert!(
            session_claims(&state, Some(&request), "session")
                .await
                .is_some()
        );
        assert!(!sets_cookie(&request));

        // Signed out
        state.sessions.write().await.remove("session");
        let request = CookieManager::new(Default::default());
        assert!(
            session_claims(&state, Some(&request), "session")
                .await
                .is_none()
        );
        assert!(!sets_cookie(&request));
    }

    #[test]
    fn recognizes_websocket_upgrades() {
        let mut headers = HeaderMap::new();
        assert!(!is_websocket_upgrade(&headers));
        headers.insert(UPGRADE, value("WebSocket"));
        assert!(is_websocket_upgrade(&headers));
    }
}
