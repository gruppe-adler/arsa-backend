use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, PoisonError, Weak},
    time::{Duration, Instant},
};

use ::reqwest::{StatusCode, header};
use axum::{
    Extension,
    extract::{Query, State},
    http::HeaderValue,
    response::{IntoResponse, Redirect, Response},
};
use axum_cookie::CookieManager;
use axum_cookie::cookie::{Cookie, cookie::SameSite};
use chrono::Utc;
use openidconnect::{core::*, *};
use sea_orm::{ActiveValue::Set, EntityTrait, sea_query::OnConflict};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    AppState,
    config::AppConfig,
    models,
    shared::{AppJson, ArsaError},
};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct KeycloakAdditionalClaims {
    #[serde(default)]
    pub realm_access: Option<RealmAccess>,
    #[serde(default)]
    pub resource_access: Option<HashMap<String, ResourceAccess>>,
}

impl AdditionalClaims for KeycloakAdditionalClaims {}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct RealmAccess {
    #[serde(default)]
    pub roles: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ResourceAccess {
    #[serde(default)]
    pub roles: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct Claims {
    sub: String,
    // email: Option<String>,
    preferred_username: Option<String>,
    realm_access: Option<RealmAccess>,
    exp: usize,
    picture: Option<String>,
    #[serde(skip)]
    refresh_token: Option<String>,
    /// When the ID token was issued, to know how long the session's tokens last
    #[serde(skip)]
    iat: usize,
}

impl Claims {
    pub fn has_role(&self, role: &str) -> bool {
        if let Some(ra) = &self.realm_access {
            return ra.roles.contains(&role.to_owned());
        }
        false
    }

    pub fn get_user(&self) -> String {
        self.sub.clone()
    }

    /// Whether the session's tokens should be refreshed: once less than half their lifetime is
    /// left, and `MAX_REFRESH_WINDOW_SECONDS` before they expire at the latest. A fixed window as
    /// long as the lifetime (Keycloak's default is 5 minutes) would refresh on every request.
    pub fn needs_refresh(&self) -> bool {
        self.needs_refresh_at(Utc::now().timestamp() as usize)
    }

    fn needs_refresh_at(&self, now: usize) -> bool {
        let lifetime = self.exp.saturating_sub(self.iat);
        let window = (lifetime / 2).min(MAX_REFRESH_WINDOW_SECONDS);
        self.exp <= now + window
    }

    /// Whether the browser can't have the session cookie anymore. The cookie is set again with
    /// every refresh, which moves `exp` past the time it was set, so it is gone
    /// `SESSION_MAX_AGE_SECONDS` after `exp` at the latest.
    fn is_abandoned(&self, now: usize) -> bool {
        self.exp + SESSION_MAX_AGE_SECONDS < now
    }
}

/// Tokens are refreshed this long before they expire at the latest.
const MAX_REFRESH_WINDOW_SECONDS: usize = 300;
/// How long the session cookie lasts. Every refresh sets it again.
const SESSION_MAX_AGE_SECONDS: usize = 86400;
/// How long a user has to sign in at the provider.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(600);
/// Logins in progress that are kept at most. `/login` needs no session, so this keeps anyone from
/// filling memory with logins they never finish.
const MAX_PENDING_LOGINS: usize = 1000;
/// How long the provider's discovery document and keys are used before they are fetched again.
const OIDC_CLIENT_MAX_AGE: Duration = Duration::from_secs(3600);

type KeycloakClient = Client<
    KeycloakAdditionalClaims,
    core::CoreAuthDisplay,
    core::CoreGenderClaim,
    core::CoreJweContentEncryptionAlgorithm,
    core::CoreJsonWebKey,
    core::CoreAuthPrompt,
    StandardErrorResponse<core::CoreErrorResponseType>,
    StandardTokenResponse<
        IdTokenFields<
            KeycloakAdditionalClaims,
            EmptyExtraTokenFields,
            core::CoreGenderClaim,
            core::CoreJweContentEncryptionAlgorithm,
            core::CoreJwsSigningAlgorithm,
        >,
        core::CoreTokenType,
    >,
    StandardTokenIntrospectionResponse<EmptyExtraTokenFields, core::CoreTokenType>,
    core::CoreRevocableToken,
    StandardErrorResponse<RevocationErrorResponseType>,
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

type KeycloakIdToken = IdToken<
    KeycloakAdditionalClaims,
    core::CoreGenderClaim,
    core::CoreJweContentEncryptionAlgorithm,
    core::CoreJwsSigningAlgorithm,
>;

/// For the requests to the provider. The timeout keeps a provider that doesn't answer from holding
/// up a session's requests for long: they wait for its refresh.
static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::ClientBuilder::new()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .expect("Couldn't build http_client")
});

struct CachedOidcClient {
    fetched: Instant,
    client: Arc<KeycloakClient>,
}

/// Never held while waiting for the provider, so a provider that doesn't answer doesn't queue up
/// every login and refresh behind one request.
static OIDC_CLIENT: std::sync::Mutex<Option<CachedOidcClient>> = std::sync::Mutex::new(None);

/// One lock per session that is being refreshed. Requests that come in together with an expiring
/// session would otherwise all send the same refresh token, and when the provider rotates refresh
/// tokens all but the first are rejected, which signs the user out. Requests of other sessions
/// don't wait for them. An entry lives as long as a request holds or waits for its lock.
static REFRESH_LOCKS: LazyLock<std::sync::Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);

fn session_refresh_lock(session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = REFRESH_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(lock) = locks.get(session_id).and_then(Weak::upgrade) {
        return lock;
    }
    locks.retain(|_, lock| lock.strong_count() > 0);
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(session_id.to_string(), Arc::downgrade(&lock));
    lock
}

fn forget_oidc_client() {
    OIDC_CLIENT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
}

/// The OIDC client, from the provider's discovery document. Kept for `OIDC_CLIENT_MAX_AGE`, so
/// logins and refreshes don't each fetch the document and the provider's keys again.
async fn oidc_client() -> Result<Arc<KeycloakClient>, ArsaError> {
    {
        let cached = OIDC_CLIENT.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = cached.as_ref()
            && cached.fetched.elapsed() < OIDC_CLIENT_MAX_AGE
        {
            return Ok(cached.client.clone());
        }
    }

    // Requests that miss the cache together each fetch it. That costs a few extra fetches once an
    // hour, but none of them waits for another's timeout.
    let client = Arc::new(build_oidc_client().await?);
    *OIDC_CLIENT.lock().unwrap_or_else(PoisonError::into_inner) = Some(CachedOidcClient {
        fetched: Instant::now(),
        client: client.clone(),
    });
    Ok(client)
}

#[derive(Debug)]
enum VerifyError {
    /// The provider's keys couldn't be fetched
    Unavailable(ArsaError),
    /// The token isn't valid
    Invalid(ClaimsVerificationError),
}

impl From<VerifyError> for ArsaError {
    fn from(err: VerifyError) -> Self {
        match err {
            VerifyError::Unavailable(err) => err,
            VerifyError::Invalid(err) => ArsaError::UnknownError(err.to_string()),
        }
    }
}

/// Verifies an ID token. When that fails with the cached keys, the provider may have rotated its
/// signing keys, so it is verified once more with freshly fetched ones. Returns the client whose
/// keys verified the token, too.
async fn verify_id_token<N>(
    id_token: &KeycloakIdToken,
    nonce: N,
) -> Result<(Arc<KeycloakClient>, &KeycloakIdTokenClaims), VerifyError>
where
    N: NonceVerifier + Copy,
{
    let client = oidc_client().await.map_err(VerifyError::Unavailable)?;
    let verified = id_token.claims(&client.id_token_verifier(), nonce);
    if let Ok(claims) = verified {
        return Ok((client, claims));
    }

    forget_oidc_client();
    let client = oidc_client().await.map_err(VerifyError::Unavailable)?;
    let claims = id_token
        .claims(&client.id_token_verifier(), nonce)
        .map_err(VerifyError::Invalid)?;
    Ok((client, claims))
}

async fn build_oidc_client() -> Result<KeycloakClient, ArsaError> {
    let config = AppConfig::get();
    let http_client = &*HTTP_CLIENT;

    let issuer_url = IssuerUrl::new(config.oidc_issuer.clone()).map_err(|err| {
        println!("OIDC: {:?}", err);
        ArsaError::UnknownError(err.to_string())
    })?;

    let provider_metadata = CoreProviderMetadata::discover_async(issuer_url, http_client)
        .await
        .map_err(|err| {
            println!("OIDC: {:?}", err);
            ArsaError::UnknownError(err.to_string())
        })?;

    let client = KeycloakClient::from_provider_metadata(
        provider_metadata,
        ClientId::new(config.oidc_client_id.clone()),
        Some(ClientSecret::new(config.oidc_client_secret.clone())),
    )
    .set_redirect_uri(
        RedirectUrl::new(config.oidc_callback_uri.clone()).map_err(|err| {
            println!("OIDC: {:?}", err);
            ArsaError::UnknownError(err.to_string())
        })?,
    );

    Ok(client)
}

type KeycloakIdTokenClaims = IdTokenClaims<KeycloakAdditionalClaims, core::CoreGenderClaim>;

/// The session's claims from a verified ID token.
fn claims_from_id_token(
    id_token_claims: &KeycloakIdTokenClaims,
    refresh_token: Option<String>,
) -> Claims {
    Claims {
        sub: id_token_claims.subject().to_string(),
        preferred_username: id_token_claims
            .preferred_username()
            .map(|username| username.to_string()),
        realm_access: id_token_claims.additional_claims().realm_access.clone(),
        exp: id_token_claims.expiration().timestamp() as usize,
        iat: id_token_claims.issue_time().timestamp() as usize,
        picture: id_token_claims
            .picture()
            .and_then(|claim| claim.get(None))
            .map(|url| url.as_str().to_string()),
        refresh_token,
    }
}

pub fn build_session_cookie(session_id: &str) -> Cookie<'static> {
    Cookie::new("session", session_id.to_string())
        .with_path("/")
        .with_http_only(true)
        .with_same_site(SameSite::None)
        .with_secure(true)
        .with_max_age(Duration::from_secs(SESSION_MAX_AGE_SECONDS as u64))
}

/// Refreshes the session's tokens. `None` when the user has to sign in again.
pub async fn refresh_session(
    state: &Arc<AppState>,
    cookie_manager: &CookieManager,
    session_id: &str,
) -> Option<Claims> {
    let lock = session_refresh_lock(session_id);
    let _refreshing = lock.lock().await;

    // Read the session only now: a request that waited for the lock may find it refreshed already.
    let claims = state.sessions.read().await.get(session_id)?.clone();
    if !claims.needs_refresh() {
        return Some(claims);
    }

    match refresh_claims(&claims).await {
        Ok(refreshed_claims) => {
            state
                .sessions
                .write()
                .await
                .insert(session_id.to_string(), refreshed_claims.clone());
            cookie_manager.add(build_session_cookie(session_id));
            Some(refreshed_claims)
        }
        Err(RefreshError::Rejected) => {
            // It won't work later either, so the session is gone.
            state.sessions.write().await.remove(session_id);
            None
        }
        // The provider may be back for the next request.
        Err(RefreshError::Unavailable) => None,
    }
}

enum RefreshError {
    /// The provider couldn't be asked
    Unavailable,
    /// The provider refused the refresh, or its answer doesn't vouch for the user
    Rejected,
}

async fn refresh_claims(claims: &Claims) -> Result<Claims, RefreshError> {
    let refresh_token = claims
        .refresh_token
        .as_ref()
        .ok_or(RefreshError::Rejected)?;
    let client = oidc_client().await.map_err(|_| RefreshError::Unavailable)?;

    let token_response = client
        .exchange_refresh_token(&RefreshToken::new(refresh_token.clone()))
        .map_err(|err| {
            eprintln!("Failed to build OIDC refresh request: {err}");
            RefreshError::Unavailable
        })?
        .request_async(&*HTTP_CLIENT)
        .await
        .map_err(|err| {
            eprintln!("Failed to refresh OIDC session: {err}");
            match err {
                RequestTokenError::ServerResponse(_) => RefreshError::Rejected,
                _ => RefreshError::Unavailable,
            }
        })?;

    // Take roles and profile from the refreshed ID token, not the old session: roles taken away
    // in the identity provider then end the user's access at the next refresh. Without an ID
    // token the roles can't be checked, so the session ends.
    let Some(id_token) = token_response.extra_fields().id_token() else {
        eprintln!("OIDC refresh returned no ID token, ending session");
        return Err(RefreshError::Rejected);
    };
    // A refreshed ID token carries the nonce of the login or none at all, so it isn't checked.
    let (_, id_token_claims) = verify_id_token(id_token, |_: Option<&Nonce>| Ok(()))
        .await
        .map_err(|err| {
            eprintln!("Couldn't verify the refreshed ID token: {err:?}");
            match err {
                VerifyError::Unavailable(_) => RefreshError::Unavailable,
                VerifyError::Invalid(_) => RefreshError::Rejected,
            }
        })?;
    if id_token_claims.subject().as_str() != claims.sub {
        eprintln!("Refreshed ID token is for another user, ending session");
        return Err(RefreshError::Rejected);
    }

    Ok(claims_from_id_token(
        id_token_claims,
        token_response
            .refresh_token()
            .map(|token| token.secret().to_string())
            .or_else(|| claims.refresh_token.clone()),
    ))
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
}

pub struct OidcAuthState {
    pkce_verifier: String,
    nonce: String,
    started: Instant,
}

/// Drops logins older than `LOGIN_TIMEOUT`, and the oldest ones while there are
/// `MAX_PENDING_LOGINS` or more, to make room for one more.
fn prune_pending_logins(pending: &mut HashMap<String, OidcAuthState>, now: Instant) {
    pending.retain(|_, login| now.saturating_duration_since(login.started) < LOGIN_TIMEOUT);

    if pending.len() >= MAX_PENDING_LOGINS {
        let mut by_age: Vec<(Instant, String)> = pending
            .iter()
            .map(|(csrf, login)| (login.started, csrf.clone()))
            .collect();
        by_age.sort_unstable();
        let excess = pending.len() + 1 - MAX_PENDING_LOGINS;
        for (_, csrf) in by_age.into_iter().take(excess) {
            pending.remove(&csrf);
        }
    }
}

#[utoipa::path(
    get,
    tag = "auth",
    path = "/login",
    responses((status = SEE_OTHER, description = "Redirect to the configured OpenID provider"))
)]
pub async fn login(State(state): State<Arc<AppState>>) -> Result<Redirect, ArsaError> {
    let client = oidc_client().await?;
    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

    let (auth_url, csrf_token, nonce) = client
        .authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        )
        .add_scope(Scope::new("openid".to_string()))
        .add_scope(Scope::new("profile".to_string()))
        .set_pkce_challenge(pkce_challenge)
        .url();

    {
        let mut oauth_states = state.oauth_states.write().await;
        prune_pending_logins(&mut oauth_states, Instant::now());
        oauth_states.insert(
            csrf_token.secret().to_string(),
            OidcAuthState {
                pkce_verifier: pkce_verifier.secret().to_string(),
                nonce: nonce.secret().to_string(),
                started: Instant::now(),
            },
        );
    }

    Ok(Redirect::to(auth_url.as_str()))
}

#[utoipa::path(
    get,
    tag = "auth",
    path = "/callback",
    responses((status = SEE_OTHER, description = "Redirect back to the app after completing the OpenID flow"))
)]
pub async fn callback(
    State(state): State<Arc<AppState>>,
    Query(query): Query<CallbackQuery>,
) -> Result<Response, ArsaError> {
    let code = query.code.ok_or(ArsaError::BadRequest)?;
    let csrf_state = query.state.ok_or(ArsaError::BadRequest)?;

    let auth_state = {
        let mut oauth_states = state.oauth_states.write().await;
        oauth_states.remove(&csrf_state)
    }
    .filter(|login| login.started.elapsed() < LOGIN_TIMEOUT)
    .ok_or(ArsaError::BadRequest)?;

    let client = oidc_client().await?;

    let token_response = client
        .exchange_code(AuthorizationCode::new(code))
        .map_err(|err| ArsaError::UnknownError(err.to_string()))?
        .set_pkce_verifier(PkceCodeVerifier::new(auth_state.pkce_verifier.clone()))
        .request_async(&*HTTP_CLIENT)
        .await
        .map_err(|err| ArsaError::UnknownError(err.to_string()))?;

    let id_token = token_response
        .extra_fields()
        .id_token()
        .ok_or_else(|| ArsaError::UnknownError("Server did not return an ID token".to_string()))?;
    let nonce = Nonce::new(auth_state.nonce.clone());
    let (verifying_client, id_token_claims) = verify_id_token(id_token, &nonce).await?;
    let id_token_verifier = verifying_client.id_token_verifier();

    let session_id = Uuid::new_v4().to_string();
    let app_claims = claims_from_id_token(
        id_token_claims,
        token_response
            .refresh_token()
            .map(|token| token.secret().to_string()),
    );

    let user = models::user::ActiveModel {
        id: Set(app_claims.sub.clone()),
        name: Set(app_claims
            .preferred_username
            .as_deref()
            .unwrap_or("User")
            .to_string()),
    };

    let _ = models::user::Entity::insert(user)
        .on_conflict(
            OnConflict::column(models::user::Column::Id)
                .update_columns([models::user::Column::Name])
                .to_owned(),
        )
        .exec(&state.db)
        .await?;

    if !app_claims.has_role(&AppConfig::get().access_role) {
        return Ok(StatusCode::UNAUTHORIZED.into_response());
    }

    {
        let mut sessions = state.sessions.write().await;
        let now = Utc::now().timestamp() as usize;
        sessions.retain(|_, claims| !claims.is_abandoned(now));
        sessions.insert(session_id.clone(), app_claims.clone());
    }

    if let Some(expected_access_token_hash) = id_token_claims.access_token_hash() {
        let actual_access_token_hash = AccessTokenHash::from_token(
            token_response.access_token(),
            id_token
                .signing_alg()
                .map_err(|err| ArsaError::UnknownError(err.to_string()))?,
            id_token
                .signing_key(&id_token_verifier)
                .map_err(|err| ArsaError::UnknownError(err.to_string()))?,
        )
        .map_err(|err| ArsaError::UnknownError(err.to_string()))?;
        if actual_access_token_hash != *expected_access_token_hash {
            return Err(ArsaError::Unauthorized);
        }
    }

    let cookie = build_session_cookie(&session_id);

    let mut response = Redirect::to(&AppConfig::get().oidc_frontend_uri).into_response();
    *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie.to_string())
            .map_err(|err| ArsaError::UnknownError(err.to_string()))?,
    );

    Ok(response)
}

#[utoipa::path(
    get,
    tag = "auth",
    path = "/userclaims",
    responses(
        (status = OK, description = "User Claims", body = Claims),
    )
)]
pub async fn user_claims(
    Extension(claims): Extension<Claims>,
) -> Result<AppJson<Claims>, ArsaError> {
    Ok(AppJson(claims))
}

#[utoipa::path(
    get,
    tag = "auth",
    path = "/logout",
    responses((status = SEE_OTHER, description = "Redirect to frontend?"))
)]
pub async fn logout(
    State(state): State<Arc<AppState>>,
    cookie_manager: CookieManager,
) -> Result<Redirect, ArsaError> {
    println!("in loguot");
    let session_id = cookie_manager
        .get("session")
        .map(|cookie| cookie.value().to_string())
        .ok_or(ArsaError::Unauthorized)?;
    {
        let mut sessions = state.sessions.write().await;
        sessions.remove(&session_id);
    }

    cookie_manager.remove("session");
    Ok(Redirect::to(&AppConfig::get().oidc_frontend_uri))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims_issued(iat: usize, exp: usize) -> Claims {
        Claims {
            sub: "user".to_string(),
            preferred_username: None,
            realm_access: None,
            exp,
            picture: None,
            refresh_token: None,
            iat,
        }
    }

    fn claims_expiring_at(exp: usize) -> Claims {
        claims_issued(exp - 300, exp)
    }

    #[test]
    fn refreshes_expired_tokens() {
        let now = Utc::now().timestamp() as usize;
        assert!(claims_issued(now - 360, now - 60).needs_refresh());
    }

    #[test]
    fn keeps_fresh_tokens_from_refresh() {
        let now = Utc::now().timestamp() as usize;
        assert!(!claims_issued(now, now + 3600).needs_refresh());
    }

    #[test]
    fn refreshes_short_lived_tokens_halfway() {
        // Keycloak's default: 5 minutes. A fixed 5-minute window would refresh them right away.
        let issued = 1_000_000;
        let claims = claims_issued(issued, issued + 300);
        assert!(!claims.needs_refresh_at(issued));
        assert!(!claims.needs_refresh_at(issued + 149));
        assert!(claims.needs_refresh_at(issued + 150));
    }

    #[test]
    fn refreshes_long_lived_tokens_five_minutes_before_they_expire() {
        let issued = 1_000_000;
        let claims = claims_issued(issued, issued + 3600);
        assert!(!claims.needs_refresh_at(issued + 3600 - 301));
        assert!(claims.needs_refresh_at(issued + 3600 - 300));
    }

    #[test]
    fn abandons_sessions_only_once_the_cookie_is_gone() {
        let now = Utc::now().timestamp() as usize;
        // Expired an hour ago: the browser still has the cookie, the next request refreshes it.
        assert!(!claims_expiring_at(now - 3600).is_abandoned(now));
        assert!(!claims_expiring_at(now - SESSION_MAX_AGE_SECONDS).is_abandoned(now));
        assert!(claims_expiring_at(now - SESSION_MAX_AGE_SECONDS - 1).is_abandoned(now));
    }

    fn pending_login(started: Instant) -> OidcAuthState {
        OidcAuthState {
            pkce_verifier: String::new(),
            nonce: String::new(),
            started,
        }
    }

    #[test]
    fn drops_logins_that_timed_out() {
        let start = Instant::now();
        let mut pending = HashMap::from([
            ("stale".to_string(), pending_login(start)),
            ("fresh".to_string(), pending_login(start + LOGIN_TIMEOUT)),
        ]);

        prune_pending_logins(
            &mut pending,
            start + LOGIN_TIMEOUT + Duration::from_secs(60),
        );

        assert_eq!(pending.keys().collect::<Vec<_>>(), ["fresh"]);
    }

    #[test]
    fn keeps_room_for_one_more_login_by_dropping_the_oldest() {
        // Login `i` started `MAX_PENDING_LOGINS - i` ms after `start`, so the last one is the oldest.
        let start = Instant::now();
        let mut pending: HashMap<String, OidcAuthState> = (0..MAX_PENDING_LOGINS)
            .map(|i| {
                let started = start + Duration::from_millis((MAX_PENDING_LOGINS - i) as u64);
                (i.to_string(), pending_login(started))
            })
            .collect();

        prune_pending_logins(&mut pending, start + Duration::from_secs(5));

        assert_eq!(pending.len(), MAX_PENDING_LOGINS - 1);
        assert!(!pending.contains_key(&(MAX_PENDING_LOGINS - 1).to_string()));
    }

    #[tokio::test]
    async fn refreshes_of_different_sessions_dont_wait_for_each_other() {
        let a = session_refresh_lock("refresh-lock-a");
        let b = session_refresh_lock("refresh-lock-b");
        let _a_refreshing = a.lock().await;

        assert!(b.try_lock().is_ok());
        assert!(session_refresh_lock("refresh-lock-a").try_lock().is_err());
    }

    #[test]
    fn forgets_refresh_locks_nobody_holds() {
        drop(session_refresh_lock("refresh-lock-gone"));
        session_refresh_lock("refresh-lock-other");

        let locks = REFRESH_LOCKS.lock().unwrap();
        assert!(!locks.contains_key("refresh-lock-gone"));
    }
    #[test]
    fn takes_roles_and_profile_from_the_id_token() {
        let iat = Utc::now();
        let exp = iat + chrono::Duration::minutes(5);
        let id_token_claims = KeycloakIdTokenClaims::new(
            IssuerUrl::new("https://sso.example.org/realms/test".to_string()).unwrap(),
            vec![Audience::new("arsa".to_string())],
            exp,
            iat,
            StandardClaims::new(SubjectIdentifier::new("user".to_string()))
                .set_preferred_username(Some(EndUserUsername::new("Renamed".to_string()))),
            KeycloakAdditionalClaims {
                realm_access: Some(RealmAccess {
                    roles: vec!["adler".to_string()],
                }),
                resource_access: None,
            },
        );

        let claims = claims_from_id_token(&id_token_claims, Some("refresh".to_string()));

        assert_eq!(claims.get_user(), "user");
        assert_eq!(claims.preferred_username.as_deref(), Some("Renamed"));
        assert!(claims.has_role("adler"));
        assert!(!claims.has_role("arsa-admin"));
        assert_eq!(claims.exp, exp.timestamp() as usize);
        assert_eq!(claims.iat, iat.timestamp() as usize);
        assert_eq!(claims.refresh_token.as_deref(), Some("refresh"));
    }
}
