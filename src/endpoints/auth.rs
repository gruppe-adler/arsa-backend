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
    /// When to try again after the provider couldn't be reached for a refresh
    #[serde(skip)]
    refresh_retry_at: usize,
    /// When the browser was last sent the session cookie
    #[serde(skip)]
    cookie_set_at: usize,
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

    /// After a refresh that didn't go through: try again in `REFRESH_RETRY_SECONDS`, with the
    /// refresh token the provider answered with, if any. With rotating refresh tokens, the old one
    /// is revoked once the provider has answered, even if its answer couldn't be checked.
    fn postpone_refresh(&mut self, now: usize, new_refresh_token: Option<String>) {
        self.refresh_retry_at = now + REFRESH_RETRY_SECONDS;
        if new_refresh_token.is_some() {
            self.refresh_token = new_refresh_token;
        }
    }

    /// The claims, as long as the tokens haven't expired.
    fn unexpired_at(self, now: usize) -> Option<Self> {
        (now < self.exp).then_some(self)
    }

    /// Whether the session cookie should be set again, to last another `SESSION_MAX_AGE_SECONDS`.
    fn cookie_renewal_due(&self, now: usize) -> bool {
        now >= self.cookie_set_at + SESSION_COOKIE_RENEWAL_SECONDS
    }

    /// Whether the browser can't have the session cookie anymore.
    fn is_abandoned(&self, now: usize) -> bool {
        self.cookie_set_at + SESSION_MAX_AGE_SECONDS < now
    }
}

/// Tokens are refreshed this long before they expire at the latest.
const MAX_REFRESH_WINDOW_SECONDS: usize = 300;
/// How long a session waits before it tries to refresh again when the provider couldn't be reached.
/// Without it, every request of the session would wait for the provider's timeout in turn.
const REFRESH_RETRY_SECONDS: usize = 30;
/// How long the session cookie lasts.
const SESSION_MAX_AGE_SECONDS: usize = 86400;
/// How often a session in use gets its cookie set again, so it lasts `SESSION_MAX_AGE_SECONDS`
/// from then.
const SESSION_COOKIE_RENEWAL_SECONDS: usize = 300;
/// How long a user has to sign in at the provider.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(600);
/// Pending logins a browser may hold at once. Every visit to `/login` adds a cookie that's sent
/// with every request until it times out, so without a limit reloads during the sign-in would
/// pile them up until the `Cookie` header outgrows a proxy's limit.
const MAX_PENDING_LOGINS: usize = 5;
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

/// Verifies an ID token. When its signature can't be verified with the cached keys, the provider
/// may have rotated its signing keys, so it is verified once more with freshly fetched ones. Returns
/// the client whose keys verified the token, too.
async fn verify_id_token<N>(
    id_token: &KeycloakIdToken,
    nonce: N,
) -> Result<(Arc<KeycloakClient>, &KeycloakIdTokenClaims), VerifyError>
where
    N: NonceVerifier + Copy,
{
    let client = oidc_client().await.map_err(VerifyError::Unavailable)?;
    let verified = id_token.claims(&client.id_token_verifier(), nonce);
    match verified {
        Ok(claims) => return Ok((client, claims)),
        Err(err) if !keys_may_be_outdated(&err) => return Err(VerifyError::Invalid(err)),
        Err(_) => {}
    }

    forget_oidc_client();
    let client = oidc_client().await.map_err(VerifyError::Unavailable)?;
    let claims = id_token
        .claims(&client.id_token_verifier(), nonce)
        .map_err(VerifyError::Invalid)?;
    Ok((client, claims))
}

/// Whether fresh keys could make a failed verification pass. Other errors, e.g. an expired token,
/// a wrong audience or nonce, fail with fresh keys too: fetching them would only throw away the
/// cache that every other login and refresh uses.
fn keys_may_be_outdated(err: &ClaimsVerificationError) -> bool {
    matches!(err, ClaimsVerificationError::SignatureVerification(_))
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
        refresh_retry_at: 0,
        cookie_set_at: 0,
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

/// Removes the session cookie. Its attributes have to match the cookie's, or the browser keeps it.
fn build_session_removal_cookie() -> Cookie<'static> {
    build_session_cookie("").with_max_age(Duration::ZERO)
}

/// Sets the session cookie again once it is `SESSION_COOKIE_RENEWAL_SECONDS` old, so it lasts as
/// long as the session is in use. This isn't tied to refreshes: an open WebSocket refreshes its
/// session too, but can't set a cookie, and HTTP requests would then find nothing to refresh.
pub async fn renew_session_cookie(
    state: &Arc<AppState>,
    cookie_manager: &CookieManager,
    session_id: &str,
    claims: &Claims,
) {
    let now = Utc::now().timestamp() as usize;
    if !claims.cookie_renewal_due(now) {
        return;
    }
    // Only if the session is still there: the user may have signed out meanwhile.
    if let Some(session) = state.sessions.write().await.get_mut(session_id) {
        session.cookie_set_at = now;
        cookie_manager.add(build_session_cookie(session_id));
    }
}

/// Refreshes the session's tokens. `None` when the user has to sign in again.
///
/// When the provider can't be reached, the session keeps its tokens until they expire: refreshing
/// starts well before that, so a short outage doesn't sign anyone out.
pub async fn refresh_session(state: &Arc<AppState>, session_id: &str) -> Option<Claims> {
    let lock = session_refresh_lock(session_id);
    let _refreshing = lock.lock().await;

    // Read the session only now: a request that waited for the lock may find it refreshed already.
    let claims = state.sessions.read().await.get(session_id)?.clone();
    let now = Utc::now().timestamp() as usize;
    if !claims.needs_refresh_at(now) {
        return Some(claims);
    }
    if now < claims.refresh_retry_at {
        return claims.unexpired_at(now);
    }

    match refresh_claims(&claims).await {
        Ok(mut refreshed_claims) => {
            // Only if the session is still there: the user may have signed out meanwhile.
            let mut sessions = state.sessions.write().await;
            let session = sessions.get_mut(session_id)?;
            refreshed_claims.cookie_set_at = session.cookie_set_at;
            *session = refreshed_claims.clone();
            Some(refreshed_claims)
        }
        Err(RefreshError::Rejected) => {
            // It won't work later either, so the session is gone.
            state.sessions.write().await.remove(session_id);
            None
        }
        // The provider may be back in a bit.
        Err(RefreshError::Unavailable(new_refresh_token)) => {
            state
                .sessions
                .write()
                .await
                .get_mut(session_id)?
                .postpone_refresh(now, new_refresh_token);
            claims.unexpired_at(now)
        }
    }
}

enum RefreshError {
    /// The provider couldn't be asked, or its answer couldn't be checked. Holds the refresh token
    /// the provider answered with, if it did: it may have replaced the session's already.
    Unavailable(Option<String>),
    /// The provider refused the refresh, or its answer doesn't vouch for the user
    Rejected,
}

/// Whether the provider's error means the refresh token won't work again. Any other error, e.g.
/// `server_error` or `temporarily_unavailable` (also sent with a 5xx), may pass, so the session is
/// kept like when the provider can't be reached.
fn ends_session(error: &CoreErrorResponseType) -> bool {
    matches!(
        error,
        CoreErrorResponseType::InvalidGrant
            | CoreErrorResponseType::InvalidClient
            | CoreErrorResponseType::UnauthorizedClient
    )
}

async fn refresh_claims(claims: &Claims) -> Result<Claims, RefreshError> {
    let refresh_token = claims
        .refresh_token
        .as_ref()
        .ok_or(RefreshError::Rejected)?;
    let client = oidc_client()
        .await
        .map_err(|_| RefreshError::Unavailable(None))?;

    let token_response = client
        .exchange_refresh_token(&RefreshToken::new(refresh_token.clone()))
        .map_err(|err| {
            eprintln!("Failed to build OIDC refresh request: {err}");
            RefreshError::Unavailable(None)
        })?
        .request_async(&*HTTP_CLIENT)
        .await
        .map_err(|err| {
            eprintln!("Failed to refresh OIDC session: {err}");
            match err {
                RequestTokenError::ServerResponse(response) if ends_session(response.error()) => {
                    RefreshError::Rejected
                }
                _ => RefreshError::Unavailable(None),
            }
        })?;
    let new_refresh_token = token_response
        .refresh_token()
        .map(|token| token.secret().to_string());

    // Take roles and profile from the refreshed ID token, not the old session: roles taken away
    // in the identity provider then end the user's access at the next refresh. Without an ID
    // token the roles can't be checked, so the session ends.
    let Some(id_token) = token_response.extra_fields().id_token() else {
        eprintln!(
            "OIDC refresh returned no ID token, ending session. The provider has to return one on refresh, see the README."
        );
        return Err(RefreshError::Rejected);
    };
    // A refreshed ID token carries the nonce of the login or none at all, so it isn't checked.
    let (_, id_token_claims) = verify_id_token(id_token, |_: Option<&Nonce>| Ok(()))
        .await
        .map_err(|err| {
            eprintln!("Couldn't verify the refreshed ID token: {err:?}");
            match err {
                VerifyError::Unavailable(_) => RefreshError::Unavailable(new_refresh_token.clone()),
                VerifyError::Invalid(_) => RefreshError::Rejected,
            }
        })?;
    if id_token_claims.subject().as_str() != claims.sub {
        eprintln!("Refreshed ID token is for another user, ending session");
        return Err(RefreshError::Rejected);
    }

    Ok(claims_from_id_token(
        id_token_claims,
        new_refresh_token.or_else(|| claims.refresh_token.clone()),
    ))
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
}

/// A login in progress. It is kept in a cookie in the browser that started it, not in the backend:
/// `/login` needs no session, so anything kept in the backend could be filled up or pushed out by
/// anyone. The cookie also ties the login to that browser, so a callback link from someone else's
/// login doesn't sign the user in to their account.
#[derive(Debug, PartialEq)]
struct PendingLogin {
    pkce_verifier: String,
    nonce: String,
}

const PENDING_LOGIN_COOKIE_PREFIX: &str = "__Host-arsa-login-";

impl PendingLogin {
    /// One cookie per login, so logins started in several tabs don't replace each other.
    /// `__Host-` keeps other subdomains from setting it.
    fn cookie_name(csrf_state: &str) -> String {
        format!("{PENDING_LOGIN_COOKIE_PREFIX}{csrf_state}")
    }

    /// The states of the pending-login cookies to remove before another login is added: all of
    /// them once `MAX_PENDING_LOGINS` is reached. Their age isn't known, so none is kept over
    /// another; that many logins at once in one browser are mostly abandoned ones, and a tab
    /// whose login was dropped answers 400 on its callback and is signed in again from there.
    fn states_to_drop<'a>(cookie_names: impl Iterator<Item = &'a str>) -> Vec<String> {
        let states: Vec<String> = cookie_names
            .filter_map(|name| name.strip_prefix(PENDING_LOGIN_COOKIE_PREFIX))
            .map(str::to_string)
            .collect();
        if states.len() >= MAX_PENDING_LOGINS {
            states
        } else {
            Vec::new()
        }
    }

    /// Lax: the callback is a top-level navigation from the provider, which a Lax cookie is sent
    /// with. The browser drops it once `LOGIN_TIMEOUT` is over.
    fn cookie(&self, csrf_state: &str) -> Cookie<'static> {
        Self::login_cookie(csrf_state, self.to_cookie_value(), LOGIN_TIMEOUT)
    }

    fn removal_cookie(csrf_state: &str) -> Cookie<'static> {
        Self::login_cookie(csrf_state, String::new(), Duration::ZERO)
    }

    fn login_cookie(csrf_state: &str, value: String, max_age: Duration) -> Cookie<'static> {
        Cookie::new(Self::cookie_name(csrf_state), value)
            .with_path("/")
            .with_http_only(true)
            .with_same_site(SameSite::Lax)
            .with_secure(true)
            .with_max_age(max_age)
    }

    /// Both are URL-safe base64, so `.` separates them.
    fn to_cookie_value(&self) -> String {
        format!("{}.{}", self.pkce_verifier, self.nonce)
    }

    fn from_cookie_value(value: &str) -> Option<Self> {
        let (pkce_verifier, nonce) = value.split_once('.')?;
        if pkce_verifier.is_empty() || nonce.is_empty() {
            return None;
        }
        Some(Self {
            pkce_verifier: pkce_verifier.to_string(),
            nonce: nonce.to_string(),
        })
    }
}

#[utoipa::path(
    get,
    tag = "auth",
    path = "/login",
    responses((status = SEE_OTHER, description = "Redirect to the configured OpenID provider"))
)]
pub async fn login(cookie_manager: CookieManager) -> Result<Redirect, ArsaError> {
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

    let pending_login = PendingLogin {
        pkce_verifier: pkce_verifier.secret().to_string(),
        nonce: nonce.secret().to_string(),
    };
    let cookies = cookie_manager.cookie();
    for csrf_state in PendingLogin::states_to_drop(cookies.iter().map(|cookie| cookie.name())) {
        cookie_manager.add(PendingLogin::removal_cookie(&csrf_state));
    }
    cookie_manager.add(pending_login.cookie(csrf_token.secret()));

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
    cookie_manager: CookieManager,
    Query(query): Query<CallbackQuery>,
) -> Result<Response, ArsaError> {
    let code = query.code.ok_or(ArsaError::BadRequest)?;
    let csrf_state = query.state.ok_or(ArsaError::BadRequest)?;

    // Missing when this browser didn't start the login, or it timed out.
    let auth_state = cookie_manager
        .get(&PendingLogin::cookie_name(&csrf_state))
        .and_then(|cookie| PendingLogin::from_cookie_value(cookie.value()))
        .ok_or(ArsaError::BadRequest)?;
    // A login can be finished once.
    cookie_manager.add(PendingLogin::removal_cookie(&csrf_state));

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
    let mut app_claims = claims_from_id_token(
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

    // Only a login that passed every check gets a session.
    {
        let mut sessions = state.sessions.write().await;
        let now = Utc::now().timestamp() as usize;
        sessions.retain(|_, claims| !claims.is_abandoned(now));
        app_claims.cookie_set_at = now;
        sessions.insert(session_id.clone(), app_claims.clone());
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
    post,
    tag = "auth",
    path = "/logout",
    responses((status = SEE_OTHER, description = "Redirect to the frontend"))
)]
pub async fn logout(State(state): State<Arc<AppState>>, cookie_manager: CookieManager) -> Redirect {
    // A POST, so the origin check keeps other sites from signing users out: the session cookie is
    // sent along with their requests too. Without a session there is nothing to end.
    if let Some(session) = cookie_manager.get("session") {
        state.sessions.write().await.remove(session.value());
    }

    cookie_manager.add(build_session_removal_cookie());
    Redirect::to(&AppConfig::get().oidc_frontend_uri)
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
            refresh_retry_at: 0,
            cookie_set_at: 0,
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
    fn removes_the_session_cookie_where_it_was_set() {
        let header = build_session_removal_cookie().to_string();
        for attribute in [
            "session=;",
            "Path=/",
            "Secure",
            "SameSite=None",
            "Max-Age=0",
        ] {
            assert!(header.contains(attribute), "{header} lacks {attribute}");
        }
    }

    #[test]
    fn ends_sessions_only_for_errors_that_last() {
        assert!(ends_session(&CoreErrorResponseType::InvalidGrant));
        assert!(ends_session(&CoreErrorResponseType::InvalidClient));
        assert!(ends_session(&CoreErrorResponseType::UnauthorizedClient));
        for error in ["server_error", "temporarily_unavailable", "unknown_error"] {
            assert!(!ends_session(&CoreErrorResponseType::Extension(
                error.to_string()
            )));
        }
        assert!(!ends_session(&CoreErrorResponseType::InvalidRequest));
    }

    #[test]
    fn keeps_the_new_refresh_token_when_a_refresh_is_postponed() {
        let mut claims = claims_issued(1_000_000, 1_000_300);
        claims.refresh_token = Some("old".to_string());

        claims.postpone_refresh(1_000_200, None);
        assert_eq!(claims.refresh_token.as_deref(), Some("old"));
        assert_eq!(claims.refresh_retry_at, 1_000_200 + REFRESH_RETRY_SECONDS);

        claims.postpone_refresh(1_000_250, Some("new".to_string()));
        assert_eq!(claims.refresh_token.as_deref(), Some("new"));
    }

    #[test]
    fn keeps_using_tokens_until_they_expire() {
        let claims = claims_issued(1_000_000, 1_000_300);
        assert!(claims.clone().unexpired_at(1_000_299).is_some());
        assert!(claims.clone().unexpired_at(1_000_300).is_none());
    }

    #[test]
    fn abandons_sessions_only_once_the_cookie_is_gone() {
        let now = Utc::now().timestamp() as usize;
        let cookie_set_at = |cookie_set_at: usize| Claims {
            cookie_set_at,
            // Kept fresh by an open WebSocket: doesn't keep the cookie alive.
            ..claims_expiring_at(now + 3600)
        };
        // Expired an hour ago: the browser still has the cookie, the next request refreshes it.
        assert!(
            !Claims {
                cookie_set_at: now - 7200,
                ..claims_expiring_at(now - 3600)
            }
            .is_abandoned(now)
        );
        assert!(!cookie_set_at(now - SESSION_MAX_AGE_SECONDS).is_abandoned(now));
        assert!(cookie_set_at(now - SESSION_MAX_AGE_SECONDS - 1).is_abandoned(now));
    }

    #[test]
    fn renews_the_session_cookie_every_few_minutes() {
        let now = Utc::now().timestamp() as usize;
        let cookie_set_at = |cookie_set_at: usize| Claims {
            cookie_set_at,
            ..claims_expiring_at(now + 3600)
        };
        assert!(!cookie_set_at(now).cookie_renewal_due(now));
        assert!(!cookie_set_at(now - SESSION_COOKIE_RENEWAL_SECONDS + 1).cookie_renewal_due(now));
        assert!(cookie_set_at(now - SESSION_COOKIE_RENEWAL_SECONDS).cookie_renewal_due(now));
    }

    #[test]
    fn keeps_a_pending_login_in_a_cookie() {
        let pkce_verifier = PkceCodeChallenge::new_random_sha256().1;
        let login = PendingLogin {
            pkce_verifier: pkce_verifier.secret().to_string(),
            nonce: Nonce::new_random().secret().to_string(),
        };
        let csrf_state = CsrfToken::new_random();

        let cookie = login.cookie(csrf_state.secret());

        assert_eq!(
            cookie.name(),
            format!("__Host-arsa-login-{}", csrf_state.secret())
        );
        assert_eq!(PendingLogin::from_cookie_value(cookie.value()), Some(login));
        let header = cookie.to_string();
        for attribute in [
            "Path=/",
            "HttpOnly",
            "Secure",
            "SameSite=Lax",
            "Max-Age=600",
        ] {
            assert!(header.contains(attribute), "{header} lacks {attribute}");
        }
    }

    #[test]
    fn removes_a_finished_login_cookie() {
        let header = PendingLogin::removal_cookie("state").to_string();
        assert!(header.starts_with("__Host-arsa-login-state=;"), "{header}");
        assert!(header.contains("Max-Age=0"), "{header}");
        assert!(header.contains("Path=/"), "{header}");
        assert!(header.contains("Secure"), "{header}");
    }

    #[test]
    fn drops_pending_logins_once_there_are_too_many() {
        let names = |count: usize| -> Vec<String> {
            (0..count)
                .map(|i| PendingLogin::cookie_name(&format!("state{i}")))
                .chain(["session".to_string(), "other".to_string()])
                .collect()
        };

        let few = names(MAX_PENDING_LOGINS - 1);
        assert!(PendingLogin::states_to_drop(few.iter().map(String::as_str)).is_empty());

        let many = names(MAX_PENDING_LOGINS);
        let mut dropped = PendingLogin::states_to_drop(many.iter().map(String::as_str));
        dropped.sort();
        let expected: Vec<String> = (0..MAX_PENDING_LOGINS)
            .map(|i| format!("state{i}"))
            .collect();
        assert_eq!(dropped, expected);
    }

    #[test]
    fn fetches_fresh_keys_only_for_signature_errors() {
        use openidconnect::SignatureVerificationError;

        assert!(keys_may_be_outdated(
            &ClaimsVerificationError::SignatureVerification(
                SignatureVerificationError::NoMatchingKey
            )
        ));
        assert!(keys_may_be_outdated(
            &ClaimsVerificationError::SignatureVerification(
                SignatureVerificationError::CryptoError("bad signature".to_string())
            )
        ));
        for err in [
            ClaimsVerificationError::Expired("expired".to_string()),
            ClaimsVerificationError::InvalidAudience("audience".to_string()),
            ClaimsVerificationError::InvalidIssuer("issuer".to_string()),
            ClaimsVerificationError::InvalidNonce("nonce".to_string()),
        ] {
            assert!(!keys_may_be_outdated(&err), "{err:?}");
        }
    }

    #[test]
    fn rejects_malformed_login_cookies() {
        for value in ["", "verifier", "verifier.", ".nonce"] {
            assert_eq!(PendingLogin::from_cookie_value(value), None, "{value:?}");
        }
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
