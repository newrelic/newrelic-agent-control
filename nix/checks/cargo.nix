# Cargo steps of CI that `nix flake check` runs: rustfmt and clippy.
# treefmt and git-hooks contribute their own checks from their modules.
_: {
  perSystem =
    {
      config,
      pkgs,
      lib,
      ...
    }:
    let
      inherit (config) rustLib;
      inherit (rustLib) craneLib;
      workspaceArgs = rustLib.workspaceDevArgs;
      cargoArtifacts = rustLib.depsHostDev;
      # These tests count reports or elapsed time over real timers, which tick late in the macOS build
      # sandbox while passing in the dev shell.
      darwinExclusions = lib.optionalString pkgs.stdenv.hostPlatform.isDarwin " and not test(=agent_control::uptime_report::tests::test_uptime_report) and not test(/retry::tests::retry_with_backoff_no_sleep_after_final_attempt/)";
      # Process adoption needs a real process tree: these tests fail with ESRCH in the build sandbox
      # while passing in CI's `cargo nextest` job.
      sandboxExclusions = " and not test(/managed_process::unix::tests::(adopted_process|shutting_down_an_adopted_process|waiting_a_process_that_is_not_our_child)/)";
    in
    {
      checks = {
        cargo-clippy = craneLib.cargoClippy (
          workspaceArgs
          // {
            inherit cargoArtifacts;
            cargoClippyExtraArgs = "--all-targets -- -D warnings -D clippy::all";
          }
        );

        # Tests that need no root, network or cluster: every workspace crate but agent-control in
        # full, and the agent-control lib. Its integration suites run in their own CI jobs.
        cargo-nextest = craneLib.cargoNextest (
          workspaceArgs
          // {
            inherit cargoArtifacts;
            # The HTTP clients load the system CA roots when built, and the sandbox has none.
            SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
            # jiff reads the time zone database from TZDIR, and the sandbox has none.
            TZDIR = "${pkgs.tzdata}/share/zoneinfo";
            cargoNextestExtraArgs = lib.concatStringsSep " " [
              "--all-targets"
              "--no-fail-fast"
              "--retries 2"
              "-E"
              "'not (package(newrelic_agent_control) and not kind(lib))${sandboxExclusions}${darwinExclusions}'"
            ];
            preCheck = ''
              echo testing-machine-id > "$TMPDIR/machine-id"
              export TEST_MACHINE_ID_PATH="$TMPDIR/machine-id"
            '';
          }
        );

        cargo-doc = craneLib.cargoDoc (
          workspaceArgs
          // {
            inherit cargoArtifacts;
            cargoDocExtraArgs = "--no-deps";
            # As in CI: rustdoc lints are errors.
            RUSTDOCFLAGS = "--cfg docsrs -D warnings";
          }
        );

        # Unused dependencies. Reads the manifests and the vendored sources: no build.
        cargo-shear = craneLib.mkCargoDerivation (
          rustLib.commonArgs
          // {
            pnameSuffix = "-shear";
            cargoArtifacts = null;
            doInstallCargoArtifacts = false;
            nativeBuildInputs = rustLib.commonArgs.nativeBuildInputs ++ [ pkgs.cargo-shear ];
            buildPhaseCargoCommand = "cargo shear";
            installPhaseCommand = "touch $out";
          }
        );

        cargo-fmt = craneLib.cargoFmt {
          inherit (rustLib) src;
          inherit (rustLib.commonArgs) pname version;
        };
      };
    };
}
