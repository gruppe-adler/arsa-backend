//! The startup parameters ARSA can pass to a game server.
//!
//! The backend owns the list of parameters, with their types, limits and tooltips. A server (and the
//! defaults) store only which parameters are on and their values. The API hands out the full
//! definitions merged with those values, so the form can show tooltips and check limits, and takes
//! back only the values.

use sea_orm::{ConnectionTrait, DbBackend, DbErr, FromJsonQueryResult, Statement};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use utoipa::ToSchema;

use crate::shared::ArsaError;

enum Kind {
    Number {
        default: i64,
        min: Option<i64>,
        max: Option<i64>,
    },
    /// A value that may also be left empty to pass the parameter alone.
    Text { default: &'static str },
    Select {
        default: &'static str,
        options: &'static [&'static str],
    },
}

struct Definition {
    parameter: &'static str,
    tooltip: &'static str,
    kind: Kind,
}

const fn number(
    parameter: &'static str,
    tooltip: &'static str,
    default: i64,
    min: Option<i64>,
    max: Option<i64>,
) -> Definition {
    Definition {
        parameter,
        tooltip,
        kind: Kind::Number { default, min, max },
    }
}

/// Every parameter ARSA offers, in the order the form shows them.
const DEFINITIONS: &[Definition] = &[
    number("autoReload", "value is in seconds", 10, Some(0), None),
    Definition {
        parameter: "loadSessionSave",
        tooltip: "It can be used alone to load the latest save, or with a specific save file name.",
        kind: Kind::Text { default: "" },
    },
    number(
        "logStats",
        "defined interval in milliseconds",
        10000,
        Some(1),
        None,
    ),
    number(
        "maxFPS",
        "should always be set to prevent high load on server",
        30,
        Some(1),
        None,
    ),
    number(
        "nds",
        "The provided value stands for diameter, or the number of cells which are being replicated - default is 2 in each direction.",
        2,
        Some(1),
        None,
    ),
    number(
        "nwkResolution",
        "defines what resolution Spatial Map cells should be set at in a 100..1000m range",
        500,
        Some(100),
        Some(1000),
    ),
    number(
        "rpl-timeout-ms",
        "sets the client/server timeout's value, in milliseconds",
        10000,
        Some(1),
        None,
    ),
    number(
        "staggeringBudget",
        "defines how many stationary spatial map cells are allowed to be processed in one tick in 1..10201 range",
        5000,
        Some(1),
        Some(10201),
    ),
    number(
        "streamingBudget",
        "The global streaming budget that is equally distributed between all connections. It cannot go under 100 to prevent the system stalling.",
        500,
        Some(100),
        None,
    ),
    number(
        "streamsDelta",
        "is a tool to limit the amount of streams being opened for a client in range 1..1000 (default 100)",
        200,
        Some(1),
        Some(1000),
    ),
    number(
        "keepNumOfLogs",
        "sets the maximum amount of logs to keep (default: 10)",
        10,
        Some(1),
        None,
    ),
    Definition {
        parameter: "logLevel",
        tooltip: "allows for different log levels. Each level includes the ones below it (e.g error includes error and fatal). Possible values range from normal (where everything is logged) to fatal (where only extreme issues are logged)",
        kind: Kind::Select {
            default: "normal",
            options: &["normal", "warning", "error", "fatal"],
        },
    },
];

fn definition(parameter: &str) -> Option<&'static Definition> {
    DEFINITIONS.iter().find(|d| d.parameter == parameter)
}

impl Definition {
    fn default_value(&self) -> Value {
        match self.kind {
            Kind::Number { default, .. } => default.into(),
            Kind::Text { default } | Kind::Select { default, .. } => default.into(),
        }
    }

    /// What's wrong with a value for this parameter, if anything.
    fn problem(&self, value: &Value) -> Option<String> {
        match &self.kind {
            Kind::Number { min, max, .. } => {
                let Some(n) = value.as_i64() else {
                    return Some(format!("must be a whole number, not {value}"));
                };
                match (min, max) {
                    (Some(min), Some(max)) if n < *min || n > *max => {
                        Some(format!("must be between {min} and {max}, not {n}"))
                    }
                    (Some(min), _) if n < *min => Some(format!("must be at least {min}, not {n}")),
                    (_, Some(max)) if n > *max => Some(format!("must be at most {max}, not {n}")),
                    _ => None,
                }
            }
            Kind::Text { .. } => match value {
                Value::Null => None,
                // The game server would read a leading dash as another parameter.
                Value::String(s) if s.starts_with('-') => {
                    Some(format!("must not start with \"-\", not \"{s}\""))
                }
                Value::String(_) => None,
                other => Some(format!("must be text, not {other}")),
            },
            Kind::Select { options, .. } => match value.as_str() {
                Some(s) if options.contains(&s) => None,
                _ => Some(format!(
                    "must be one of {}, not {value}",
                    options.join(", ")
                )),
            },
        }
    }
}

/// What a server stores for one startup parameter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartupParameterValue {
    pub parameter: String,
    pub enabled: bool,
    #[serde(default)]
    pub value: Value,
}

/// The startup parameter values of a server or of the defaults, as stored in the database.
///
/// Rows saved before the backend owned the definitions also hold tooltips, types and limits for each
/// parameter; reading them ignores those.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, FromJsonQueryResult)]
#[serde(rename_all = "camelCase")]
pub struct StartupParameterWrapper {
    pub startup_parameters: Vec<StartupParameterValue>,
}

/// A startup parameter as the API hands it out: its definition and the server's value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct StartupParameter {
    pub parameter: String,
    pub tooltip: String,
    pub enabled: bool,
    /// "number", "string" or "select"
    #[serde(rename = "type")]
    pub param_type: String,
    pub value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_list: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_val: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_val: Option<i64>,
}

impl StartupParameterWrapper {
    fn stored(&self, parameter: &str) -> Option<&StartupParameterValue> {
        self.startup_parameters
            .iter()
            .find(|p| p.parameter == parameter)
    }

    /// Every parameter ARSA offers, with this server's values. A parameter the server has no value
    /// for is off and has its default value. Stored parameters ARSA no longer offers are left out.
    pub fn resolved(&self) -> Vec<StartupParameter> {
        DEFINITIONS
            .iter()
            .map(|d| {
                let (enabled, value) = match self.stored(d.parameter) {
                    Some(p) => (p.enabled, p.value.clone()),
                    None => (false, d.default_value()),
                };
                let (param_type, value_list, min_val, max_val) = match &d.kind {
                    Kind::Number { min, max, .. } => ("number", None, *min, *max),
                    Kind::Text { .. } => ("string", None, None, None),
                    Kind::Select { options, .. } => (
                        "select",
                        Some(options.iter().map(|o| o.to_string()).collect()),
                        None,
                        None,
                    ),
                };
                StartupParameter {
                    parameter: d.parameter.to_string(),
                    tooltip: d.tooltip.to_string(),
                    enabled,
                    param_type: param_type.to_string(),
                    value: Some(value),
                    value_list,
                    min_val,
                    max_val,
                }
            })
            .collect()
    }

    /// Everything that's wrong with these values. Empty if they're valid.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        for (i, p) in self.startup_parameters.iter().enumerate() {
            let field = format!("startupParameters.{}", p.parameter);
            let Some(definition) = definition(&p.parameter) else {
                problems.push(format!(
                    "startupParameters: \"{}\" is not a startup parameter ARSA offers",
                    p.parameter
                ));
                continue;
            };
            if self.startup_parameters[..i]
                .iter()
                .any(|earlier| earlier.parameter == p.parameter)
            {
                problems.push(format!("{field} must not be given twice"));
                continue;
            }
            if let Some(problem) = definition.problem(&p.value) {
                problems.push(format!("{field} {problem}"));
            }
        }
        problems
    }

    /// Rejects unknown parameters and values the game server can't take, naming every problem.
    pub fn validate(&self) -> Result<(), ArsaError> {
        let problems = self.problems();
        if problems.is_empty() {
            return Ok(());
        }
        Err(ArsaError::BadRequestMessage(format!(
            "Invalid startup parameters: {}",
            problems.join("; ")
        )))
    }

    /// The command line arguments for the parameters that are on. Call [`Self::validate`] first.
    pub fn args(&self) -> Vec<String> {
        let mut args = Vec::new();
        for p in self.resolved().into_iter().filter(|p| p.enabled) {
            args.push(format!("-{}", p.parameter));
            match p.value {
                None | Some(Value::Null) => {}
                // An empty value passes the parameter alone, as loadSessionSave allows.
                Some(Value::String(s)) if s.is_empty() => {}
                Some(Value::String(s)) => args.push(s),
                Some(other) => args.push(other.to_string()),
            }
        }
        args
    }

    /// Only the parameters ARSA offers, each once.
    fn cleaned(&self) -> Self {
        let mut startup_parameters: Vec<StartupParameterValue> = Vec::new();
        for p in &self.startup_parameters {
            if definition(&p.parameter).is_some()
                && !startup_parameters
                    .iter()
                    .any(|kept| kept.parameter == p.parameter)
            {
                startup_parameters.push(p.clone());
            }
        }
        Self { startup_parameters }
    }
}

/// Serializes the stored values as the API hands them out: every definition with its value.
pub fn serialize<S: Serializer>(
    wrapper: &StartupParameterWrapper,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    wrapper.resolved().serialize(serializer)
}

/// Takes only `parameter`, `enabled` and `value` of each parameter the API is sent; the definitions
/// come from the backend.
pub fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<StartupParameterWrapper, D::Error> {
    Ok(StartupParameterWrapper {
        startup_parameters: Vec::deserialize(deserializer)?,
    })
}

/// Strips stored startup parameters down to their values, and drops parameters ARSA doesn't offer
/// and repeated ones. Rows that are already clean are left alone.
pub async fn migrate_stored_values(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    for table in ["server", "server_defaults"] {
        let rows = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                format!(r#"SELECT rowid, "startup_parameters_wrapper" FROM "{table}""#),
            ))
            .await?;
        for row in rows {
            let rowid: i64 = row.try_get_by_index(0)?;
            let stored: String = row.try_get_by_index(1)?;
            let Ok(stored) = serde_json::from_str::<Value>(&stored) else {
                continue;
            };
            let Ok(wrapper) = serde_json::from_value::<StartupParameterWrapper>(stored.clone())
            else {
                continue;
            };
            let cleaned = serde_json::to_value(wrapper.cleaned())
                .map_err(|e| DbErr::Custom(e.to_string()))?;
            if cleaned == stored {
                continue;
            }
            db.execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                format!(r#"UPDATE "{table}" SET "startup_parameters_wrapper" = ? WHERE rowid = ?"#),
                [cleaned.to_string().into(), rowid.into()],
            ))
            .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wrapper(values: Value) -> StartupParameterWrapper {
        StartupParameterWrapper {
            startup_parameters: serde_json::from_value(values).unwrap(),
        }
    }

    #[test]
    fn seed_is_valid() {
        let seed: crate::models::defaults::Model =
            serde_json::from_str(include_str!("../endpoints/defaults_seed.json")).unwrap();
        assert_eq!(
            seed.startup_parameters_wrapper.problems(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn definition_defaults_are_valid() {
        for d in DEFINITIONS {
            assert_eq!(d.problem(&d.default_value()), None, "{}", d.parameter);
        }
    }

    #[test]
    fn resolves_every_definition_with_stored_values() {
        let w = wrapper(json!([
            { "parameter": "maxFPS", "enabled": true, "value": 60 },
            { "parameter": "gone", "enabled": true, "value": 1 }
        ]));
        let resolved = w.resolved();

        assert_eq!(
            resolved
                .iter()
                .map(|p| p.parameter.as_str())
                .collect::<Vec<_>>(),
            DEFINITIONS.iter().map(|d| d.parameter).collect::<Vec<_>>()
        );
        let max_fps = resolved.iter().find(|p| p.parameter == "maxFPS").unwrap();
        assert!(max_fps.enabled);
        assert_eq!(max_fps.value, Some(json!(60)));
        assert_eq!(max_fps.min_val, Some(1));
        let nds = resolved.iter().find(|p| p.parameter == "nds").unwrap();
        assert!(!nds.enabled, "missing parameters are off");
        assert_eq!(nds.value, Some(json!(2)));
        let log_level = resolved.iter().find(|p| p.parameter == "logLevel").unwrap();
        assert_eq!(log_level.param_type, "select");
        assert_eq!(log_level.value_list.as_ref().unwrap().len(), 4);
    }

    #[test]
    fn takes_only_values_from_the_api() {
        let sent = json!([{
            "parameter": "maxFPS",
            "tooltip": "made up",
            "enabled": true,
            "type": "string",
            "value": 45,
            "minVal": -5
        }]);
        let w = deserialize(sent).unwrap();
        assert_eq!(
            w,
            wrapper(json!([{ "parameter": "maxFPS", "enabled": true, "value": 45 }]))
        );
        assert_eq!(
            serde_json::to_value(&w).unwrap(),
            json!({ "startupParameters": [{ "parameter": "maxFPS", "enabled": true, "value": 45 }] }),
            "stores only the values"
        );
        let served = serialize(&w, serde_json::value::Serializer).unwrap();
        assert_eq!(served[3]["tooltip"], DEFINITIONS[3].tooltip);
        assert_eq!(served[3]["minVal"], 1);
    }

    #[test]
    fn names_every_problem() {
        let w = wrapper(json!([
            { "parameter": "config", "enabled": true, "value": "/etc/passwd" },
            { "parameter": "maxFPS", "enabled": false, "value": 0 },
            { "parameter": "nwkResolution", "enabled": true, "value": 2000 },
            { "parameter": "logStats", "enabled": true, "value": "fast" },
            { "parameter": "logStats", "enabled": true, "value": 5 },
            { "parameter": "loadSessionSave", "enabled": true, "value": "-config" },
            { "parameter": "logLevel", "enabled": true, "value": "verbose" }
        ]));
        assert_eq!(
            w.problems(),
            vec![
                r#"startupParameters: "config" is not a startup parameter ARSA offers"#,
                "startupParameters.maxFPS must be at least 1, not 0",
                "startupParameters.nwkResolution must be between 100 and 1000, not 2000",
                r#"startupParameters.logStats must be a whole number, not "fast""#,
                "startupParameters.logStats must not be given twice",
                r#"startupParameters.loadSessionSave must not start with "-", not "-config""#,
                r#"startupParameters.logLevel must be one of normal, warning, error, fatal, not "verbose""#,
            ]
        );
        assert!(matches!(w.validate(), Err(ArsaError::BadRequestMessage(_))));
    }

    #[test]
    fn builds_arguments_for_enabled_parameters() {
        let w = wrapper(json!([
            { "parameter": "logLevel", "enabled": true, "value": "error" },
            { "parameter": "maxFPS", "enabled": true, "value": 60 },
            { "parameter": "nds", "enabled": false, "value": 3 },
            { "parameter": "loadSessionSave", "enabled": true, "value": "" },
            { "parameter": "unknown", "enabled": true, "value": 1 }
        ]));
        assert_eq!(
            w.args(),
            ["-loadSessionSave", "-maxFPS", "60", "-logLevel", "error"]
        );
    }

    #[tokio::test]
    async fn migration_strips_stored_definitions() {
        let state = crate::test_support::state().await;
        let server = crate::test_support::add_server(&state, "old", 2001, false).await;
        let old = json!({ "startupParameters": [
            { "parameter": "maxFPS", "tooltip": "t", "enabled": true, "type": "number", "value": 30, "minVal": 1 },
            { "parameter": "port", "tooltip": "t", "enabled": true, "type": "number", "value": 2302 },
            { "parameter": "maxFPS", "tooltip": "t", "enabled": false, "type": "number", "value": 10 }
        ]});
        state
            .db
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                r#"UPDATE "server" SET "startup_parameters_wrapper" = ?"#,
                [old.to_string().into()],
            ))
            .await
            .unwrap();

        migrate_stored_values(&state.db).await.unwrap();
        migrate_stored_values(&state.db).await.unwrap();

        let row = state
            .db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                r#"SELECT "startup_parameters_wrapper" FROM "server""#,
            ))
            .await
            .unwrap()
            .unwrap();
        let stored: String = row.try_get_by_index(0).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&stored).unwrap(),
            json!({ "startupParameters": [{ "parameter": "maxFPS", "enabled": true, "value": 30 }] })
        );

        use sea_orm::EntityTrait;
        let loaded = crate::models::server::Entity::find_by_id(server.uuid)
            .one(&state.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            loaded.startup_parameters_wrapper,
            wrapper(json!([{ "parameter": "maxFPS", "enabled": true, "value": 30 }]))
        );
    }
}
