# Git hooks: formatting, lint and cargo checks on commit. The `hooks` dev shell installs them (see
# devshells/hooks.nix) and CI runs them with `prek`. They are not a flake check: the cargo hooks
# need the crates vendored, which crane already does for the cargo checks (checks/cargo.nix).
{ inputs, ... }:
{
  imports = [ inputs.git-hooks.flakeModule ];

  perSystem =
    { config, pkgs, ... }:
    let
      rustToolchain = config.rustLib.toolchain;
    in
    {
      pre-commit.check.enable = false;

      pre-commit.settings = {
        package = pkgs.prek;
        hooks = {
          treefmt = {
            enable = true;
            package = config.treefmt.build.wrapper;
          };

          codespell = {
            enable = true;
            name = "codespell";
            entry = pkgs.lib.getExe pkgs.codespell;
            language = "system";
            pass_filenames = false;
            always_run = true;
          };

          shellcheck.enable = true;
          # Disabled for now. zizmor audits security and its findings would fail every run;
          # action-validator checks the workflow schema, as a replacement for actionlint's syntax checks.
          zizmor.enable = false;
          action-validator.enable = false;

          yamllint = {
            enable = false;
            settings.configPath = ".yamllint.yml";
          };

          # The default `files` only matches a file named `Dockerfile`.
          hadolint = {
            enable = false;
            files = "(^|/)Dockerfile";
          };

          deadnix.enable = true;
          statix.enable = true;
          check-merge-conflicts.enable = true;
          check-added-large-files.enable = true;
          # The opamp, k8s identity and GCP secret manager tests embed dummy keys on purpose.
          detect-private-keys = {
            enable = true;
            excludes = [
              "^agent-control/src/cli/k8s/system_identity.rs$"
              "^agent-control/src/value_provider/gcp_secret_manager.rs$"
              "^agent-control/tests/k8s/tools/agent_control.rs$"
              "^agent-control/tests/on_host/opamp_auth.rs$"
            ];
          };

          cargo-check = {
            enable = true;
            package = rustToolchain;
          };

          clippy = {
            enable = true;
            packageOverrides = {
              cargo = rustToolchain;
              clippy = rustToolchain;
            };
            settings = {
              denyWarnings = true;
              extraArgs = "--workspace --tests";
            };
          };
        };
      };
    };
}
