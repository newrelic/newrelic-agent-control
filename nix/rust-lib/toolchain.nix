# Values of the `rustLib` options (see options.nix): the Rust toolchain, crane and the sources and
# arguments of the builds.
{ inputs, ... }:
{
  perSystem =
    { pkgs, lib, ... }:
    let
      workspaceToml = fromTOML (builtins.readFile ../../Cargo.toml);
      agentControlToml = fromTOML (builtins.readFile ../../agent-control/Cargo.toml);
      rustVersion = workspaceToml.workspace.package.rust-version;

      mkToolchain =
        targets:
        pkgs.rust-bin.stable.${rustVersion}.default.override {
          extensions = [
            "rust-src"
            "rust-analyzer"
            "llvm-tools"
          ];
          inherit targets;
        };

      mkCraneLib = targets: (inputs.crane.mkLib pkgs).overrideToolchain (_: mkToolchain targets);

      toolchain = mkToolchain [ ];
      craneLib = mkCraneLib [ ];

      # Cargo sources plus the agent type registry embedded by agent-control/build.rs.
      src = lib.fileset.toSource {
        root = ../../.;
        fileset = lib.fileset.unions [
          (craneLib.fileset.commonCargoSources ../../.)
          (lib.fileset.fileFilter (f: f.hasExt "yaml") ../../agent-control/agent-type-registry)
        ];
      };

      commonArgs = {
        inherit src;
        strictDeps = true;
        # Changing nix/cache-salt changes every derivation, which the cold benchmark scenario uses to
        # start with no cache hit without deleting shared caches.
        CACHE_SALT = lib.removeSuffix "\n" (builtins.readFile ../cache-salt);
        pname = "newrelic-agent-control";
        version = agentControlToml.package.version;
        nativeBuildInputs = [ ];
        buildInputs = lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.libiconv ];
      };

      workspaceDevArgs = commonArgs // {
        cargoExtraArgs = "--workspace";
        # Tests rely on debug assertions, as in CI.
        CARGO_PROFILE = "dev";
      };
    in
    {
      config.rustLib = {
        depsHostDev = craneLib.buildDepsOnly workspaceDevArgs;
        inherit
          rustVersion
          toolchain
          mkToolchain
          mkCraneLib
          craneLib
          src
          commonArgs
          workspaceDevArgs
          ;
      };
    };
}
