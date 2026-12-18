# Host dev-profile outputs of the CI: the dependencies, built first so that CI pushes them to the
# binary cache before the jobs that consume them start, and the nextest archive of all the tests.
_: {
  perSystem =
    { config, pkgs, ... }:
    let
      inherit (config) rustLib;
    in
    {
      packages = {
        deps-host-dev = rustLib.depsHostDev;

        # Every test binary of the workspace, built once. The test jobs run it with
        # `cargo nextest run --archive-file archive.tar.zst --workspace-remap .` on the runner, so
        # they skip the compilation and need no sandbox exclusions.
        # AGENT_CONTROL_VERSION stays unset, as in the old CI's nextest build.
        nextest-archive = rustLib.craneLib.mkCargoDerivation (
          rustLib.workspaceDevArgs
          // {
            cargoArtifacts = rustLib.depsHostDev;
            pnameSuffix = "-nextest-archive";
            doInstallCargoArtifacts = false;
            nativeBuildInputs = rustLib.commonArgs.nativeBuildInputs ++ [ pkgs.cargo-nextest ];
            buildPhaseCargoCommand = ''
              mkdir -p $out
              cargo nextest archive --cargo-profile dev --workspace --all-targets \
                --archive-format tar-zst --archive-file $out/archive.tar.zst
            '';
          }
        );
      };
    };
}
