use axum::extract::State;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait, sea_query::OnConflict};
use std::sync::Arc;

use crate::{
    AppState,
    models::{self, defaults::DEFAULTS_ID},
    shared::{AppJson, ArsaError},
};

/// The built-in seed used the first time defaults are requested and no row exists yet.
/// Mirrors arsa-frontend's `src/utils/defaults.ts`.
const SEED_JSON: &str = include_str!("./defaults_seed.json");

/// The stored defaults, with the RCON password blanked. Rows saved before defaults stopped carrying
/// it may still hold the old, publicly known seed password; it never leaves the backend. The shared
/// join and admin passwords are kept.
async fn get_or_seed(state: &Arc<AppState>) -> Result<models::defaults::Model, ArsaError> {
    let mut defaults = get_or_seed_stored(state).await?;
    defaults.config.clear_generated_passwords();
    Ok(defaults)
}

async fn get_or_seed_stored(state: &Arc<AppState>) -> Result<models::defaults::Model, ArsaError> {
    if let Some(existing) = models::defaults::Entity::find_by_id(DEFAULTS_ID)
        .one(&state.db)
        .await?
    {
        return Ok(existing);
    }

    let seed: models::defaults::Model =
        serde_json::from_str(SEED_JSON).map_err(ArsaError::SerdeError)?;

    // Requests that come in together on a fresh database all find no row. Only the first insert
    // goes through; the others leave its row alone instead of failing, and all read it back.
    models::defaults::Entity::insert(models::defaults::ActiveModel {
        id: Set(DEFAULTS_ID),
        name: Set(seed.name),
        branch: Set(seed.branch),
        config: Set(seed.config),
        startup_parameters_wrapper: Set(seed.startup_parameters_wrapper),
    })
    .on_conflict(
        OnConflict::column(models::defaults::Column::Id)
            .do_nothing()
            .to_owned(),
    )
    .exec_without_returning(&state.db)
    .await?;

    models::defaults::Entity::find_by_id(DEFAULTS_ID)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)
}

#[utoipa::path(
    get,
    tag = "defaults",
    path = "/defaults",
    responses(
        (status = OK, description = "Global server defaults used to prefill new servers", body = models::defaults::Model)
    )
)]
pub async fn get_defaults(
    State(state): State<Arc<AppState>>,
) -> Result<AppJson<models::defaults::Model>, ArsaError> {
    Ok(AppJson(get_or_seed(&state).await?))
}

#[utoipa::path(
    put,
    tag = "defaults",
    path = "/defaults",
    request_body(
        description = "Global server defaults to save",
        content = inline(models::defaults::Model)
    ),
    responses(
        (status = OK, description = "Defaults were saved", body = models::defaults::Model),
        (status = BAD_REQUEST, description = "Invalid server configuration", body = models::responses::ErrorResponse)
    )
)]
pub async fn put_defaults(
    State(state): State<Arc<AppState>>,
    AppJson(mut params): AppJson<models::defaults::Model>,
) -> Result<AppJson<models::defaults::Model>, ArsaError> {
    params.config.clear_generated_passwords();
    params.config.validate()?;
    params.startup_parameters_wrapper.validate()?;

    // Ensure a row exists (and is seeded) before updating it, so PUT works
    // the same whether or not GET was ever called first.
    get_or_seed_stored(&state).await?;

    let updated = models::defaults::ActiveModel {
        id: Set(DEFAULTS_ID),
        name: Set(params.name),
        branch: Set(params.branch),
        config: Set(params.config),
        startup_parameters_wrapper: Set(params.startup_parameters_wrapper),
    }
    .update(&state.db)
    .await?;

    Ok(AppJson(updated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn seeds_once_when_first_requested_together() {
        let state = crate::test_support::state().await;

        let results = futures::future::join_all((0..5).map(|_| get_or_seed(&state))).await;

        for result in &results {
            assert!(result.is_ok(), "{result:?}");
        }
        assert_eq!(
            models::defaults::Entity::find()
                .all(&state.db)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn never_hands_out_or_stores_rcon_password() {
        let state = crate::test_support::state().await;

        // A row saved before defaults stopped carrying passwords.
        let mut stored = get_or_seed_stored(&state).await.unwrap();
        stored.config.rcon.password = "old-rcon".into();
        stored.config.game.password = "old-join".into();
        stored.config.game.password_admin = "old-admin".into();
        models::defaults::ActiveModel {
            id: Set(DEFAULTS_ID),
            name: Set(stored.name.clone()),
            branch: Set(stored.branch),
            config: Set(stored.config.clone()),
            startup_parameters_wrapper: Set(stored.startup_parameters_wrapper.clone()),
        }
        .update(&state.db)
        .await
        .unwrap();

        let served = get_or_seed(&state).await.unwrap();
        assert_eq!(served.config.rcon.password, "");
        assert_eq!(
            served.config.game.password, "old-join",
            "join password is shared"
        );
        assert_eq!(
            served.config.game.password_admin, "old-admin",
            "admin password is shared"
        );

        let AppJson(saved) = put_defaults(State(state.clone()), AppJson(stored))
            .await
            .unwrap();
        assert_eq!(saved.config.rcon.password, "");
        let row = get_or_seed_stored(&state).await.unwrap();
        assert_eq!(row.config.rcon.password, "");
        assert_eq!(row.config.game.password, "old-join");
        assert_eq!(row.config.game.password_admin, "old-admin");
    }

    #[tokio::test]
    async fn rejects_invalid_defaults_and_keeps_the_stored_ones() {
        let state = crate::test_support::state().await;
        let stored = get_or_seed(&state).await.unwrap();

        let mut edited = stored.clone();
        edited.config.game.scenario_id = "not a scenario".into();
        let result = put_defaults(State(state.clone()), AppJson(edited)).await;

        assert!(
            matches!(&result, Err(ArsaError::BadRequestMessage(m)) if m.contains("game.scenarioId")),
            "{:?}",
            result.err()
        );
        assert_eq!(get_or_seed(&state).await.unwrap(), stored);
    }

    #[tokio::test]
    async fn rejects_out_of_range_startup_parameters() {
        let state = crate::test_support::state().await;
        let stored = get_or_seed(&state).await.unwrap();

        let mut edited = stored.clone();
        edited.startup_parameters_wrapper.startup_parameters[0].value = 0.into();
        let result = put_defaults(State(state.clone()), AppJson(edited)).await;

        assert!(
            matches!(&result, Err(ArsaError::BadRequestMessage(m)) if m.contains("startupParameters.maxFPS must be at least 1")),
            "{:?}",
            result.err()
        );
        assert_eq!(get_or_seed(&state).await.unwrap(), stored);
    }
}
