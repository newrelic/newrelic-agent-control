//! On-host executable definition: binary path, arguments, environment and restart policy.
use std::collections::HashMap;
use std::fmt::Display;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::agent_type::variable::value::VariableValues;
use crate::agent_type::{
    error::AgentTypeError,
    runtime_config::{restart_policy::RestartPolicyConfig, templateable_value::TemplateableValue},
    templates::Templateable,
};

pub mod rendered;

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub(super) struct Executable {
    /// Executable identifier, unique within the agent. It is not templated.
    pub(super) id: ExecId,

    /// Executable binary path. If not an absolute path, the PATH will be searched in an OS-defined way.
    pub(super) path: TemplateableValue<String>, // make it templatable

    /// Arguments passed to the executable.
    #[serde(default)]
    pub(super) args: Args,

    /// Environmental variables passed to the process.
    #[serde(default)]
    pub(super) env: Env,

    /// Defines how the executable will be restarted in case of failure.
    #[serde(default)]
    pub(super) restart_policy: RestartPolicyConfig,
}

impl Templateable for Executable {
    type Output = rendered::Executable;

    fn template_with(self, variables: &VariableValues) -> Result<Self::Output, AgentTypeError> {
        Ok(Self::Output {
            id: self.id,
            path: self.path.template_with(variables)?,
            args: self.args.template_with(variables)?,
            env: self.env.template_with(variables)?,
            restart_policy: self.restart_policy.template_with(variables)?,
        })
    }
}

/// Command-line arguments, each a templateable value.
#[derive(Debug, Default, Deserialize, Serialize, Clone, PartialEq)]
pub struct Args(
    /// The argument list.
    pub Vec<TemplateableValue<String>>,
);

impl Templateable for Args {
    type Output = rendered::Args;

    fn template_with(self, variables: &VariableValues) -> Result<Self::Output, AgentTypeError> {
        self.0
            .into_iter()
            .map(|arg| arg.template_with(variables))
            .collect::<Result<Vec<String>, AgentTypeError>>()
            .map(rendered::Args)
    }
}

/// Environment variables passed to the executable, each value templateable.
#[derive(Debug, Default, Deserialize, Serialize, Clone, PartialEq)]
pub struct Env(pub(super) HashMap<String, TemplateableValue<String>>);

impl Templateable for Env {
    type Output = rendered::Env;

    fn template_with(self, variables: &VariableValues) -> Result<Self::Output, AgentTypeError> {
        self.0
            .into_iter()
            .map(|(k, v)| Ok((k, v.template_with(variables)?)))
            .collect::<Result<HashMap<_, _>, _>>()
            .map(rendered::Env)
    }
}

/// Identifier of an executable, unique within its agent.
///
/// It must contain 64 characters at most, contain lowercase alphanumeric characters or dashes only,
/// and start with a letter.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Clone, Hash)]
#[serde(try_from = "String")]
#[serde(into = "String")]
pub struct ExecId(String);

impl ExecId {
    pub(crate) const MAX_LENGTH: usize = 64;
}

/// Error building an [`ExecId`] from an invalid string.
#[derive(Error, Debug, PartialEq, Eq)]
#[error(
    "invalid executable id '{0}': it must have {max_length} characters at most, contain lowercase alphanumeric characters or dashes only, and start with a letter",
    max_length = ExecId::MAX_LENGTH
)]
pub struct ExecIdError(String);

impl TryFrom<String> for ExecId {
    type Error = ExecIdError;

    fn try_from(input: String) -> Result<Self, Self::Error> {
        let valid = input.len() <= Self::MAX_LENGTH
            && input.starts_with(|c: char| c.is_ascii_lowercase())
            && input
                .chars()
                .all(|c| c == '-' || c.is_ascii_digit() || c.is_ascii_lowercase());
        if !valid {
            return Err(ExecIdError(input));
        }
        Ok(Self(input))
    }
}

impl TryFrom<&str> for ExecId {
    type Error = ExecIdError;

    fn try_from(input: &str) -> Result<Self, Self::Error> {
        Self::try_from(String::from(input))
    }
}

impl From<ExecId> for String {
    fn from(val: ExecId) -> Self {
        val.0
    }
}

impl Display for ExecId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rstest::rstest;

    pub fn exec_id(id: &str) -> ExecId {
        ExecId::try_from(id).unwrap()
    }

    #[rstest]
    #[case::single_letter("a")]
    #[case::with_dash("foo-bar")]
    #[case::with_digits("a1-b2")]
    #[case::trailing_dash("a-")]
    #[case::max_length("a".repeat(ExecId::MAX_LENGTH))]
    fn valid_ids(#[case] input: String) {
        let exec_id = ExecId::try_from(input.clone()).unwrap();

        assert_eq!(exec_id.to_string(), input);
        assert_eq!(String::from(exec_id), input);
    }

    #[rstest]
    #[case::empty("")]
    #[case::uppercase("Foo")]
    #[case::underscore("a_b")]
    #[case::leading_digit("1a")]
    #[case::leading_dash("-a")]
    #[case::dot("a.b")]
    #[case::slash("a/b")]
    #[case::backslash(r"a\b")]
    #[case::space("a b")]
    #[case::non_ascii("ñandú")]
    #[case::template("${nr-var:id}")]
    fn invalid_ids(#[case] input: &str) {
        ExecId::try_from(input).unwrap_err();
    }

    #[test]
    fn error_message_names_the_invalid_id() {
        assert_eq!(
            ExecId::try_from("A").unwrap_err().to_string(),
            "invalid executable id 'A': it must have 64 characters at most, contain lowercase alphanumeric characters or dashes only, and start with a letter"
        );
    }

    #[test]
    fn deserialization_validates() {
        let valid = serde_saphyr::from_str::<ExecId>("foo-bar").unwrap();
        assert_eq!(valid, exec_id("foo-bar"));

        serde_saphyr::from_str::<ExecId>("Bad_Id").unwrap_err();
    }
}
