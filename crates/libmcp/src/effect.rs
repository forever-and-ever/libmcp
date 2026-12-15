//! Effect-recovery and session-migration contracts extracted from MCP catalogs.

mod recovery;

pub use self::recovery::EffectRecovery;
use crate::jsonrpc::ToolName;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use thiserror::Error;

const META_KEY: &str = "io.libmcp/effect";

/// Logical session-state treatment during generation rollover.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionStateContract {
    /// No business-session state must cross generations.
    Stateless,
    /// Successful session-only calls compact under this key and replay before activation.
    Journaled {
        /// Stable journal compaction key.
        key: String,
    },
    /// State moves through a bounded, versioned business checkpoint.
    Checkpointed {
        /// Checkpoint format version.
        version: u64,
    },
    /// The generation cannot be replaced while this state remains live.
    GenerationPinned,
}

/// Complete host-visible contract for one MCP tool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolEffectContract {
    recovery: EffectRecovery,
    state: SessionStateContract,
    deduplication_key_pointer: Option<String>,
    observes_session: bool,
}

impl ToolEffectContract {
    /// Constructs an explicit tool contract.
    pub const fn new(recovery: EffectRecovery, state: SessionStateContract) -> Self {
        Self {
            recovery,
            state,
            deduplication_key_pointer: None,
            observes_session: false,
        }
    }

    /// A stateless read of this supervisor's public-session counters.
    pub fn observation() -> Self {
        Self {
            observes_session: true,
            ..Self::new(EffectRecovery::ReplaySafe, SessionStateContract::Stateless)
        }
    }

    /// Private tool metadata for a full MCP worker. The public projection
    /// strips this entry. Admission validates the same contract as for JSON producers.
    pub fn metadata(&self) -> Value {
        let mut contract = serde_json::json!({
            "recovery": {"kind": self.recovery},
            "state": self.state
        });
        if let Some(key) = self.deduplication_key_pointer() {
            contract["recovery"]["key"] = Value::String(key.to_owned());
        }
        if self.observes_session {
            contract["observe"] = Value::Bool(true);
        }
        serde_json::json!({(META_KEY): contract})
    }

    pub(crate) const fn observes_session(&self) -> bool {
        self.observes_session
    }

    /// Returns the crash-recovery law.
    pub const fn recovery(&self) -> EffectRecovery {
        self.recovery
    }

    /// Returns the rollover state law.
    pub const fn state(&self) -> &SessionStateContract {
        &self.state
    }

    /// Returns the JSON Pointer naming a durable operation key.
    pub fn deduplication_key_pointer(&self) -> Option<&str> {
        self.deduplication_key_pointer.as_deref()
    }

    pub(crate) fn operation_key<'a>(&self, call: &'a Value) -> Option<&'a Value> {
        call.pointer(self.deduplication_key_pointer()?)
            .filter(|key| key.is_string() || key.is_number())
    }

    /// A slot rebase and the private ID rewrite must both preserve the key.
    pub(crate) fn retains_key(&self, before: &Value, after: &Value) -> bool {
        self.deduplication_key_pointer() != Some("/id")
            && self
                .operation_key(before)
                .is_some_and(|key| Some(key) == self.operation_key(after))
    }
}

/// Public tool catalog plus host-private contracts removed from its projection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolCatalog {
    public_tools: Vec<Value>,
    contracts: HashMap<ToolName, ToolEffectContract>,
    observed: bool,
}

impl ToolCatalog {
    /// Refines a `tools/list` result and removes the reserved private metadata.
    pub fn parse(result: &Value) -> Result<Self, EffectContractError> {
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .ok_or(EffectContractError::MissingTools)?;
        let mut public_tools = Vec::with_capacity(tools.len());
        let mut contracts = HashMap::with_capacity(tools.len());

        for raw in tools {
            let object = raw.as_object().ok_or(EffectContractError::ToolNotObject)?;
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .ok_or(EffectContractError::MissingToolName)?;
            let name = ToolName::try_new(name.to_owned())
                .map_err(|_| EffectContractError::InvalidToolName)?;
            if contracts.contains_key(&name) {
                return Err(EffectContractError::DuplicateTool(name.as_str().to_owned()));
            }

            let contract = parse_contract(object)?;
            let mut public = raw.clone();
            strip_private_contract(&mut public);
            let _previous = contracts.insert(name, contract);
            public_tools.push(public);
        }

        Ok(Self {
            public_tools,
            observed: contracts.values().any(ToolEffectContract::observes_session),
            contracts,
        })
    }

    pub(crate) const fn observed(&self) -> bool {
        self.observed
    }

    /// Returns the public catalog projection.
    pub fn public_tools(&self) -> &[Value] {
        &self.public_tools
    }

    /// Returns the contract for one named tool.
    pub fn contract(&self, name: &ToolName) -> Option<&ToolEffectContract> {
        self.contracts.get(name)
    }

    /// A retry keeps the public ID; a private restoration rewrites it and
    /// additionally needs the same session compaction law on both sides.
    pub(crate) fn preserves(
        &self,
        original: &Self,
        name: &ToolName,
        call: &Value,
        private: bool,
    ) -> bool {
        let Some(old) = original.contract(name) else {
            return false;
        };
        if private && !matches!(old.state(), SessionStateContract::Journaled { .. }) {
            return false;
        }
        let keyed = if private {
            old.retains_key(call, call)
        } else {
            old.operation_key(call).is_some()
        };
        old.recovery()
            .migrates(self.contract(name) == Some(old), keyed)
    }

    /// Returns a deterministic equality witness for catalog rollover.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(&self.public_tools)
    }
}

/// Invalid or contradictory private effect metadata.
#[derive(Debug, Error)]
pub enum EffectContractError {
    /// The `tools/list` result omitted its tool array.
    #[error("tools/list result has no tools array")]
    MissingTools,
    /// One tool definition was not an object.
    #[error("tool definition is not an object")]
    ToolNotObject,
    /// One tool omitted its name.
    #[error("tool definition has no name")]
    MissingToolName,
    /// One tool name violated MCP token bounds.
    #[error("tool definition has an invalid name")]
    InvalidToolName,
    /// The catalog defined one tool more than once.
    #[error("tool catalog contains duplicate `{0}`")]
    DuplicateTool(String),
    /// Reserved metadata used an unknown recovery kind.
    #[error("tool `{tool}` uses unknown recovery kind `{kind}`")]
    UnknownRecovery {
        /// Tool carrying the invalid contract.
        tool: String,
        /// Unrecognized recovery value.
        kind: String,
    },
    /// Reserved metadata used malformed state data.
    #[error("tool `{tool}` has invalid state contract: {reason}")]
    InvalidState {
        /// Tool carrying the invalid contract.
        tool: String,
        /// Precise rejected field.
        reason: &'static str,
    },
}

fn parse_contract(object: &Map<String, Value>) -> Result<ToolEffectContract, EffectContractError> {
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(contract) = object
        .get("_meta")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get(META_KEY))
    {
        let contract = contract
            .as_object()
            .ok_or_else(|| EffectContractError::InvalidState {
                tool: name.to_owned(),
                reason: "effect contract must be an object",
            })?;
        let recovery_object = contract
            .get("recovery")
            .and_then(Value::as_object)
            .ok_or_else(|| EffectContractError::UnknownRecovery {
                tool: name.to_owned(),
                kind: "<missing>".to_owned(),
            })?;
        let recovery = recovery_object
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| EffectContractError::UnknownRecovery {
                tool: name.to_owned(),
                kind: "<missing>".to_owned(),
            })?;
        let recovery = match recovery {
            "replay_safe" => EffectRecovery::ReplaySafe,
            "deduplicated" => EffectRecovery::Deduplicated,
            "probe_required" => EffectRecovery::ProbeRequired,
            "at_most_once" => EffectRecovery::AtMostOnce,
            other => {
                return Err(EffectContractError::UnknownRecovery {
                    tool: name.to_owned(),
                    kind: other.to_owned(),
                });
            }
        };
        let state = parse_state(name, contract.get("state"))?;
        if matches!(state, SessionStateContract::Journaled { .. })
            && !matches!(
                recovery,
                EffectRecovery::ReplaySafe | EffectRecovery::Deduplicated
            )
        {
            return Err(EffectContractError::InvalidState {
                tool: name.to_owned(),
                reason: "journaled transitions must be replay-safe",
            });
        }
        let deduplication_key_pointer = if recovery == EffectRecovery::Deduplicated {
            let pointer = recovery_object
                .get("key")
                .and_then(Value::as_str)
                .filter(|pointer| pointer.starts_with('/') && pointer.len() > 1)
                .ok_or_else(|| EffectContractError::InvalidState {
                    tool: name.to_owned(),
                    reason: "deduplicated recovery requires a JSON Pointer key",
                })?;
            Some(pointer.to_owned())
        } else {
            None
        };
        let observes_session = match contract.get("observe") {
            None | Some(Value::Bool(false)) => false,
            Some(Value::Bool(true))
                if recovery == EffectRecovery::ReplaySafe
                    && state == SessionStateContract::Stateless =>
            {
                true
            }
            _ => {
                return Err(EffectContractError::InvalidState {
                    tool: name.to_owned(),
                    reason: "observation requires a stateless replay-safe read",
                });
            }
        };
        return Ok(ToolEffectContract {
            recovery,
            state,
            deduplication_key_pointer,
            observes_session,
        });
    }

    let recovery = legacy_recovery(object).unwrap_or_else(|| {
        let annotations = object.get("annotations").and_then(Value::as_object);
        if annotations
            .and_then(|value| value.get("readOnlyHint"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || annotations
                .and_then(|value| value.get("idempotentHint"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            EffectRecovery::ReplaySafe
        } else {
            EffectRecovery::AtMostOnce
        }
    });
    Ok(ToolEffectContract::new(
        recovery,
        SessionStateContract::Stateless,
    ))
}

fn parse_state(
    tool: &str,
    value: Option<&Value>,
) -> Result<SessionStateContract, EffectContractError> {
    let Some(state) = value.and_then(Value::as_object) else {
        return Err(EffectContractError::InvalidState {
            tool: tool.to_owned(),
            reason: "missing state object",
        });
    };
    let Some(kind) = state.get("kind").and_then(Value::as_str) else {
        return Err(EffectContractError::InvalidState {
            tool: tool.to_owned(),
            reason: "missing state kind",
        });
    };
    match kind {
        "stateless" => Ok(SessionStateContract::Stateless),
        "journaled" => {
            let key = state
                .get("key")
                .and_then(Value::as_str)
                .filter(|key| !key.is_empty())
                .ok_or_else(|| EffectContractError::InvalidState {
                    tool: tool.to_owned(),
                    reason: "journal key is missing",
                })?;
            Ok(SessionStateContract::Journaled {
                key: key.to_owned(),
            })
        }
        "checkpointed" => {
            let version = state
                .get("version")
                .and_then(Value::as_u64)
                .ok_or_else(|| EffectContractError::InvalidState {
                    tool: tool.to_owned(),
                    reason: "checkpoint version is missing",
                })?;
            Ok(SessionStateContract::Checkpointed { version })
        }
        "generation_pinned" => Ok(SessionStateContract::GenerationPinned),
        _ => Err(EffectContractError::InvalidState {
            tool: tool.to_owned(),
            reason: "unknown state kind",
        }),
    }
}

fn legacy_recovery(object: &Map<String, Value>) -> Option<EffectRecovery> {
    let annotations = object.get("annotations")?;
    find_named_text(annotations, "replayContract").and_then(|contract| match contract {
        "convergent" => Some(EffectRecovery::ReplaySafe),
        "probe_required" => Some(EffectRecovery::ProbeRequired),
        "never_replay" => Some(EffectRecovery::AtMostOnce),
        _ => None,
    })
}

fn find_named_text<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    match value {
        Value::Object(object) => object.get(name).and_then(Value::as_str).or_else(|| {
            object
                .values()
                .find_map(|child| find_named_text(child, name))
        }),
        Value::Array(array) => array.iter().find_map(|child| find_named_text(child, name)),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => None,
    }
}

fn strip_private_contract(tool: &mut Value) {
    let Some(meta) = tool.get_mut("_meta").and_then(Value::as_object_mut) else {
        return;
    };
    let _removed = meta.remove(META_KEY);
    if meta.is_empty()
        && let Some(tool) = tool.as_object_mut()
    {
        let _removed = tool.remove("_meta");
    }
}

#[cfg(test)]
mod tests {
    use super::{EffectRecovery, SessionStateContract, ToolCatalog, ToolEffectContract};
    use crate::ToolName;
    use serde_json::json;

    #[test]
    fn catalog_refinement_is_conservative_and_private() -> Result<(), Box<dyn std::error::Error>> {
        // A malformed private declaration cannot fall back to a public hint.
        let corrupt = json!({"tools": [{
            "name": "spend",
            "annotations": {"idempotentHint": true},
            "_meta": {"io.libmcp/effect": "at_most_once"}
        }]});
        assert!(ToolCatalog::parse(&corrupt).is_err());
        let mut invalid = ToolEffectContract::observation().metadata();
        invalid["io.libmcp/effect"]["recovery"]["kind"] = json!("at_most_once");
        assert!(ToolCatalog::parse(&json!({"tools":[{"name":"spend","_meta":invalid}]})).is_err());
        let result = json!({"tools": [
            {
                "name": "health",
                "_meta": ToolEffectContract::observation().metadata()
            },
            {
                "name": "observe",
                "annotations": {"readOnlyHint": true}
            },
            {
                "name": "spend",
                "annotations": {
                    "readOnlyHint": true,
                    "consult": {"replayContract": "never_replay"}
                }
            },
            {
                "name": "bind",
                "_meta": {"io.libmcp/effect": {
                    "recovery": {"kind": "replay_safe"},
                    "state": {"kind": "journaled", "key": "project"}
                }}
            }
        ]});
        let catalog = ToolCatalog::parse(&result)?;
        assert!(catalog.observed());
        assert_eq!(
            catalog.contract(&ToolName::try_new("health")?),
            Some(&ToolEffectContract::observation())
        );
        let observe = catalog.contract(&ToolName::try_new("observe")?);
        assert!(observe.is_some_and(|value| value.recovery() == EffectRecovery::ReplaySafe));
        let spend = catalog.contract(&ToolName::try_new("spend")?);
        assert!(spend.is_some_and(|value| value.recovery() == EffectRecovery::AtMostOnce));
        let bind = catalog.contract(&ToolName::try_new("bind")?);
        assert!(bind.is_some_and(|value| matches!(
            value.state(),
            SessionStateContract::Journaled { key } if key == "project"
        )));
        assert!(
            catalog
                .public_tools()
                .iter()
                .all(|tool| tool.get("_meta").is_none())
        );
        Ok(())
    }
}
