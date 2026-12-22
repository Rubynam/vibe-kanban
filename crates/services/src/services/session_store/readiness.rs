//! What session-store says of itself in `GET /readyz`, for the Web UI: is it
//! up, and which embedder does it run. session-store is a Cargo workspace of
//! its own, so its types are repeated here; a test compares them with the
//! generated `shared/session-store-types.ts`.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::client::{RawReply, ReadClient, Unreachable};

/// Answer of `GET /api/session-store/status`. Built field by field, so it
/// holds nothing else the store may send. Exactly one of `error` and `index`
/// is there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[ts(rename = "SessionStoreStatus")]
pub struct StoreStatus {
    /// `true` with an `error`: the store is up, but cannot say more now.
    pub reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<StatusError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub index: Option<StoreIndex>,
    /// A store whose `index.state` is `off` names none. Absent beside another
    /// state, the store is too old to name it: it is not known who gets the
    /// text.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub embedder: Option<StoreEmbedder>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename = "SessionStoreStatusError")]
pub enum StatusError {
    /// Not reachable: no connection, or it broke.
    Network,
    /// Not reachable: no whole answer in time.
    Timeout,
    /// Not reachable: something else answered, such as a proxy in front.
    NoInstance,
    /// Reachable, but it answered a 5xx: most often its database is away.
    NotReady,
    /// Reachable, but this version cannot read the answer.
    BadResponse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(rename = "SessionStoreIndex")]
pub struct StoreIndex {
    pub state: IndexState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename = "SessionStoreIndexState")]
pub enum IndexState {
    Off,
    Standby,
    Building,
    Ready,
    QdrantUnavailable,
    EmbedderUnavailable,
    EmbedderUnsupported,
    /// A state newer than this server.
    #[serde(other)]
    Unknown,
}

/// The configured embedder, whether it answers or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(rename = "SessionStoreEmbedder")]
pub struct StoreEmbedder {
    /// With `cloud`, a vendor receives the session text of every org.
    pub deployment: EmbedderDeployment,
    pub model_id: String,
}

/// Has no `unknown`: nobody may guess who receives the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename = "SessionStoreEmbedderDeployment")]
pub enum EmbedderDeployment {
    OnPremise,
    Cloud,
}

/// The part of `ReadyResponse` that is relayed.
#[derive(Deserialize)]
struct ReadyBody {
    index: StoreIndex,
    embedder: Option<StoreEmbedder>,
}

pub async fn read(client: &ReadClient) -> StoreStatus {
    match client.readyz().await {
        Ok(reply) => from_reply(&reply),
        Err(Unreachable::Timeout) => failed(false, StatusError::Timeout),
        Err(Unreachable::Network) => failed(false, StatusError::Network),
    }
}

fn from_reply(reply: &RawReply) -> StoreStatus {
    if reply.instance.is_none() {
        return failed(false, StatusError::NoInstance);
    }
    if reply.status.is_server_error() {
        return failed(true, StatusError::NotReady);
    }
    if !reply.status.is_success() {
        return failed(true, StatusError::BadResponse);
    }
    match serde_json::from_slice::<ReadyBody>(&reply.body) {
        Ok(body) => StoreStatus {
            reachable: true,
            error: None,
            index: Some(body.index),
            embedder: body.embedder,
        },
        Err(_) => failed(true, StatusError::BadResponse),
    }
}

fn failed(reachable: bool, error: StatusError) -> StoreStatus {
    StoreStatus {
        reachable,
        error: Some(error),
        index: None,
        embedder: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use reqwest::StatusCode;
    use serde_json::{Value, json};

    use super::*;

    const STORE_TYPES: &str = include_str!("../../../../../shared/session-store-types.ts");

    fn answer(status: u16, instance: bool, body: impl ToString) -> Value {
        let status = from_reply(&RawReply {
            status: StatusCode::from_u16(status).unwrap(),
            instance: instance.then(|| "instance-1".to_string()),
            revision: None,
            body: body.to_string().into_bytes(),
        });
        serde_json::to_value(status).unwrap()
    }

    /// The string literals of `type {name} = "a" | "b";` in `source`.
    fn literals(source: &str, name: &str) -> BTreeSet<String> {
        let (_, rest) = source
            .split_once(&format!("type {name} = "))
            .unwrap_or_else(|| panic!("no type {name}"));
        let (union, _) = rest.split_once(';').unwrap();
        // Doc comments may hold quotes; the odd parts are literals.
        assert!(!union.contains("/*"), "{union}");
        union
            .split('"')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn every_index_state_is_relayed_with_the_embedder() {
        let states = literals(STORE_TYPES, "IndexState");
        assert!(states.contains("embedder_unavailable"));
        let embedder = json!({"deployment": "on_premise", "model_id": "m"});
        for state in states {
            let body = json!({"index": {"state": state, "waiting": 3}, "embedder": embedder});
            assert_eq!(
                answer(200, true, body),
                json!({"reachable": true, "index": {"state": state}, "embedder": embedder})
            );
        }
        // Newer than this server.
        let body = json!({"index": {"state": "resting"}, "embedder": embedder});
        assert_eq!(
            answer(200, true, body),
            json!({"reachable": true, "index": {"state": "unknown"}, "embedder": embedder})
        );
    }

    #[test]
    fn every_deployment_is_relayed_and_an_unknown_one_is_not_guessed() {
        let deployments = literals(STORE_TYPES, "EmbedderDeployment");
        assert!(deployments.contains("cloud"));
        let body = |deployment: &str| {
            json!({
                "index": {"state": "ready"},
                "embedder": {"deployment": deployment, "model_id": "m"},
            })
        };
        for deployment in deployments {
            let answer = answer(200, true, body(&deployment));
            assert_eq!(answer["embedder"]["deployment"], json!(deployment));
        }
        assert_eq!(
            answer(200, true, body("shared")),
            json!({"reachable": true, "error": "bad_response"})
        );
    }

    #[test]
    fn the_enums_are_those_of_session_store() {
        let mut states = literals(STORE_TYPES, "IndexState");
        states.insert("unknown".into());
        assert_eq!(
            literals(&IndexState::decl(), "SessionStoreIndexState"),
            states
        );
        assert_eq!(
            literals(
                &EmbedderDeployment::decl(),
                "SessionStoreEmbedderDeployment"
            ),
            literals(STORE_TYPES, "EmbedderDeployment")
        );
    }

    /// A renamed `embedder` would else read as a store too old to name it.
    #[test]
    fn the_relayed_fields_are_those_of_session_store() {
        for (name, fields) in [
            (
                "ReadyResponse",
                ["index: IndexBody,", "embedder?: EmbedderBody,"],
            ),
            ("IndexBody", ["state: IndexState,", ""]),
            (
                "EmbedderBody",
                ["deployment: EmbedderDeployment,", "model_id: string,"],
            ),
        ] {
            let (_, rest) = STORE_TYPES
                .split_once(&format!("export type {name} = "))
                .unwrap_or_else(|| panic!("no type {name}"));
            let declared = rest.split("export type").next().unwrap();
            for field in fields {
                assert!(declared.contains(field), "{name} has no `{field}`");
            }
        }
    }

    #[test]
    fn without_an_embedder_none_is_named() {
        for state in ["off", "ready"] {
            assert_eq!(
                answer(200, true, json!({"index": {"state": state}})),
                json!({"reachable": true, "index": {"state": state}})
            );
        }
    }

    #[test]
    fn a_store_that_cannot_serve_is_reachable() {
        let envelope = json!({"error": {"code": "unavailable", "message": "later"}});
        for status in [500, 503] {
            assert_eq!(
                answer(status, true, &envelope),
                json!({"reachable": true, "error": "not_ready"})
            );
        }
    }

    #[test]
    fn an_unreadable_answer_is_a_bad_response() {
        let bad = json!({"reachable": true, "error": "bad_response"});
        for body in ["", "<html>", "null", "{}", r#"{"index":{}}"#] {
            assert_eq!(answer(200, true, body), bad, "{body}");
        }
        for status in [302, 404, 429] {
            assert_eq!(answer(status, true, "{}"), bad, "{status}");
        }
    }

    #[test]
    fn an_answer_without_the_instance_header_is_not_the_store() {
        let ready = json!({"index": {"state": "ready"}});
        for (status, body) in [(200, ready.to_string()), (502, "Bad Gateway".into())] {
            assert_eq!(
                answer(status, false, body),
                json!({"reachable": false, "error": "no_instance"}),
                "{status}"
            );
        }
    }
}
