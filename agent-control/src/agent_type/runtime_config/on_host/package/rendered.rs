//! Rendered package definitions plus validated OCI repository and version types.
use oci_client::Reference;
use serde::{Deserialize, Serialize};
use std::{fmt::Display, str::FromStr};
use url::Url;

use crate::agent_control::config::Registry;
use crate::agent_type::runtime_config::on_host::executable::rendered::{Args, Env};

const REPOSITORY_TOTAL_LENGTH_MAX: usize = 255;
const TAG_TOTAL_LENGTH_MAX: usize = 128;

/// A rendered package with its download source and optional post-download hook.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Package {
    /// Download defines the supported repository sources for the packages.
    pub download: Download,
    /// Post-download hook script to execute after downloading and extracting the package.
    pub post_download_hook: Option<PostDownloadHook>,
}

/// Rendered download source for a package.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Download {
    /// OCI repository definition
    pub oci: Oci,
}

/// Rendered, validated OCI source for a package.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Oci {
    /// The repository name.
    pub repository: Repository,
    /// The package version (tag, digest, or both).
    pub version: Version,
    /// Optional URL of the public key used to verify the artifact.
    pub public_key_url: Option<Url>,
}

/// Rendered post-download hook.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct PostDownloadHook {
    /// Absolute path to the command/executable (e.g., "/bin/bash", "/usr/bin/python3")
    pub path: String,
    /// Arguments passed to the executable on `path`.
    pub args: Args,
    /// Environmental variables
    pub env: Env,
}

impl Oci {
    /// Builds an OCI [`Reference`] from this source for the given registry, using the version's
    /// tag and/or digest. Returns an error if the version is empty.
    pub fn to_reference(&self, registry: &Registry) -> Result<Reference, InvalidVersion> {
        let registry_str = registry.to_string();
        let repository_str = self.repository.to_string();

        match self.version.tag_and_digest() {
            (Some(tag), Some(digest)) => Ok(Reference::with_tag_and_digest(
                registry_str,
                repository_str,
                tag,
                digest,
            )),
            (Some(tag), None) => Ok(Reference::with_tag(registry_str, repository_str, tag)),
            (None, Some(digest)) => {
                Ok(Reference::with_digest(registry_str, repository_str, digest))
            }

            // We should never reach this case.
            // For sub-agents, the version is always required. If the version is empty, it should be caught during validation.
            // For Agent Control, the version is optional. If the version isn't configured, or it's an empty string,
            // we don't update and this function is never called.
            // This error is here as a defensive programming measure to catch any unexpected cases where the version is empty.
            (None, None) => Err(InvalidVersion("version cannot be empty".to_string())),
        }
    }
}

/// Error returned when a repository name is invalid.
#[derive(thiserror::Error, Debug)]
#[error("{0}")]
pub struct InvalidRepository(String);

/// A validated OCI repository name.
#[derive(Serialize, Debug, Deserialize, Clone, PartialEq)]
pub struct Repository(String);

impl Display for Repository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

// Check validation rules from https://github.com/opencontainers/distribution-spec/blob/main/spec.md#pull
impl FromStr for Repository {
    type Err = InvalidRepository;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.is_empty() {
            return Err(InvalidRepository(
                "repository name cannot be empty".to_string(),
            ));
        }

        if s.len() > REPOSITORY_TOTAL_LENGTH_MAX {
            return Err(InvalidRepository("repository name too long".to_string()));
        }

        // Validate that every path component of the repository contains only `[a-z0-9._-]`.
        s.split('/').try_for_each(|component| {
            if component.is_empty() {
                return Err(InvalidRepository(
                    "repository name contains empty component".to_string(),
                ));
            }

            component.chars().try_for_each(validate_repository_char)
        })?;

        Ok(Repository(s.to_string()))
    }
}

fn validate_repository_char(c: char) -> Result<(), InvalidRepository> {
    if c.is_ascii_uppercase() {
        Err(InvalidRepository(
            "repository name contains uppercase character".to_string(),
        ))
    } else if !c.is_ascii_alphanumeric() && c != '.' && c != '_' && c != '-' {
        Err(InvalidRepository(
            "repository name contains invalid character".to_string(),
        ))
    } else {
        Ok(())
    }
}

/// Error returned when a version string is invalid.
#[derive(thiserror::Error, Debug)]
#[error("{0}")]
pub struct InvalidVersion(String);

/// A validated OCI version (tag, digest, or `tag@digest`).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct Version(String);

impl Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl TryFrom<String> for Version {
    type Error = InvalidVersion;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Version::from_str(&value)
    }
}

// Check validation rules from
//
// * https://github.com/opencontainers/distribution-spec/blob/main/spec.md#pulling-manifests
// * https://github.com/opencontainers/image-spec/blob/main/descriptor.md#digests
impl FromStr for Version {
    type Err = InvalidVersion;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.is_empty() {
            return Err(InvalidVersion("version cannot be empty".to_string()));
        }

        if s.ends_with('@') {
            return Err(InvalidVersion("version cannot end with '@'".to_string()));
        }

        if s.contains('@') {
            let (tag, digest) = s
                .split_once('@')
                .expect("split_once should succeed since we checked contains('@')");

            if !tag.is_empty() {
                if tag.len() > TAG_TOTAL_LENGTH_MAX {
                    return Err(InvalidVersion("version tag too long".to_string()));
                }

                tag.chars().try_for_each(validate_version_tag_char)?;
            }

            validate_digest(digest)?;
        } else {
            if s.len() > TAG_TOTAL_LENGTH_MAX {
                return Err(InvalidVersion("version tag too long".to_string()));
            }

            s.chars().try_for_each(validate_version_tag_char)?;
        }

        Ok(Version(s.to_string()))
    }
}

/// Validate that the version tag contains only `[a-zA-Z0-9_][a-zA-Z0-9._-]`.
fn validate_version_tag_char(c: char) -> Result<(), InvalidVersion> {
    if !c.is_ascii_alphanumeric() && c != '.' && c != '_' && c != '-' {
        Err(InvalidVersion(
            "version tag contains invalid character".to_string(),
        ))
    } else {
        Ok(())
    }
}

/// Validate a digest string of the form `<algorithm>:<hex>`.
fn validate_digest(digest: &str) -> Result<(), InvalidVersion> {
    match digest.split_once(':') {
        Some(("sha256", hex)) if hex.len() == 64 => Ok(()),
        Some(("sha384", hex)) if hex.len() == 96 => Ok(()),
        Some(("sha512", hex)) if hex.len() == 128 => Ok(()),
        Some(("sha256", _)) | Some(("sha384", _)) | Some(("sha512", _)) => {
            Err(InvalidVersion("digest has invalid length".to_string()))
        }
        Some(_) => Err(InvalidVersion("digest algorithm unsupported".to_string())),
        None => Err(InvalidVersion("digest has invalid format".to_string())),
    }
}

impl Version {
    /// Splits this version into its optional tag and optional digest components.
    pub fn tag_and_digest(&self) -> (Option<String>, Option<String>) {
        if self.0.is_empty() {
            return (None, None);
        }

        match self.0.split_once('@') {
            Some(("", digest)) => (None, Some(digest.to_string())),
            Some((tag, "")) => (Some(tag.to_string()), None), //This should never happen
            Some((tag, digest)) => (Some(tag.to_string()), Some(digest.to_string())),
            None => (Some(self.0.clone()), None),
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use std::str::FromStr;

    use super::*;

    #[rstest]
    #[case("latest")]
    #[case("v1.0.0")]
    #[case("1.0.0-alpha")]
    #[case("@sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff")]
    #[case("v1.0.0@sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff")]
    fn test_valid_version(#[case] input: &str) {
        assert!(Version::from_str(input).is_ok());
    }

    #[rstest]
    #[case("")]
    #[case("v1.0.0@")]
    #[case("v1.0.0@sha256:123")]
    #[case("v1.0.0@invaliddigest")]
    fn test_invalid_version(#[case] input: &str) {
        assert!(Version::from_str(input).is_err());
    }

    #[rstest]
    #[case("repo")]
    #[case("myrepo/myimage")]
    #[case("myrepo-123/myimage_456/subdir")]
    fn test_valid_repository(#[case] input: &str) {
        assert!(Repository::from_str(input).is_ok());
    }

    #[rstest]
    #[case("")]
    #[case("InvalidRepo")]
    #[case("invalid/repo/")]
    #[case("invalid/repo//subdir")]
    #[case(String::from("a").repeat(REPOSITORY_TOTAL_LENGTH_MAX + 1))]
    fn test_invalid_repository(#[case] input: impl AsRef<str>) {
        assert!(Repository::from_str(input.as_ref()).is_err());
    }

    mod to_reference {
        use super::*;

        #[rstest]
        #[case::with_tag("docker.io", "nr/test", "v1.0.0", "docker.io/nr/test:v1.0.0")]
        #[case::with_digest(
            "docker.io",
            "nr/test",
            "@sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
            "docker.io/nr/test@sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
        )]
        #[case::with_tag_and_digest(
            "docker.io",
            "nr/test",
            "v1.0.0@sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
            "docker.io/nr/test:v1.0.0@sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
        )]
        fn test_to_reference(
            #[case] registry: &str,
            #[case] repository: &str,
            #[case] version: &str,
            #[case] expected_whole: &str,
        ) {
            let registry = Registry::from_str(registry).unwrap();
            let oci = Oci {
                repository: Repository::from_str(repository).unwrap(),
                version: Version::from_str(version).unwrap(),
                public_key_url: None,
            };
            let reference = oci.to_reference(&registry).unwrap();
            assert_eq!(expected_whole, reference.whole());
        }

        #[test]
        fn test_to_reference_empty_version_returns_error() {
            let registry = Registry::from_str("docker.io").unwrap();
            let oci = Oci {
                repository: Repository::from_str("nr/test").unwrap(),
                version: Version(String::new()),
                public_key_url: None,
            };
            assert!(oci.to_reference(&registry).is_err());
        }
    }
}
