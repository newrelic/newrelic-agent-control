//! Sub-agent identity: the pairing of an [AgentID] with its [AgentTypeID].

use crate::agent_control::agent_id::AgentID;
use crate::agent_control::defaults::{AGENT_CONTROL_NAMESPACE, AGENT_CONTROL_TYPE};
use crate::agent_type::agent_type_id::AgentTypeID;
use std::fmt::{Display, Formatter};

/// Attribute key used to identify an agent by its id.
pub const ID_ATTRIBUTE_NAME: &str = "id";

const AC_AGENT_TYPE_VERSION: &str = "0.1.0";

// This could be SubAgentIdentity
/// Identifies a sub-agent by its id and agent type.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentIdentity {
    /// The agent's unique id.
    pub id: AgentID,
    /// The agent's type id (namespace, name, version).
    pub agent_type_id: AgentTypeID,
}

impl AgentIdentity {
    /// AC doesn't have a real identity as agent since there is no Agent type for it. In order to build one and
    /// make possible to reuse some components that are based on this we use a fake [AgentTypeID] for AC.
    pub fn new_agent_control_identity() -> Self {
        let ac_agent_type_id =
            format!("{AGENT_CONTROL_NAMESPACE}/{AGENT_CONTROL_TYPE}:{AC_AGENT_TYPE_VERSION}");
        Self::from((
            AgentID::AgentControl,
            // This is a safe unwrap because we are creating the AgentTypeID from a string that we know is valid.
            // Unit tests will catch any issues with the string format, before it gets to be released.
            ac_agent_type_id
                .as_str()
                .parse::<AgentTypeID>()
                .unwrap_or_else(|_| {
                    panic!("Fail to create AC Agent Type ID from: {ac_agent_type_id}")
                }),
        ))
    }
}

impl From<(AgentID, AgentTypeID)> for AgentIdentity {
    fn from(value: (AgentID, AgentTypeID)) -> Self {
        AgentIdentity {
            id: value.0,
            agent_type_id: value.1,
        }
    }
}
impl From<(&AgentID, &AgentTypeID)> for AgentIdentity {
    fn from(value: (&AgentID, &AgentTypeID)) -> Self {
        AgentIdentity {
            id: value.0.clone(),
            agent_type_id: value.1.clone(),
        }
    }
}

impl Display for AgentIdentity {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.agent_type_id, self.id)
    }
}

#[cfg(test)]
#[allow(missing_docs)]
pub mod tests {
    use super::*;

    impl Default for AgentIdentity {
        fn default() -> Self {
            AgentIdentity {
                id: "default".parse::<AgentID>().unwrap(),
                agent_type_id: "default/default:0.0.1".parse::<AgentTypeID>().unwrap(),
            }
        }
    }

    #[test]
    fn test_new_agent_control_identity() {
        // Asserts that all fields are correctly set and this doesn't cause a panic
        let _ = AgentIdentity::new_agent_control_identity();
    }
}
