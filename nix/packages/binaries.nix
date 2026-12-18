# Agent Control binaries: native `default` for the current system, and cross-compiled builds
# available from every host: statically linked musl (the production targets) and Windows.
#
# Each target has one dependency derivation (`mkDeps`), shared by the on-host and the K8s binaries
# of that target, so CI can build it first and push it to the cache before the binaries.
# AGENT_CONTROL_VERSION is set only on the final derivations: setting it in the dependency
# arguments would give every commit a new dependency derivation.
{ self, ... }:
{
  perSystem =
    {
      config,
      pkgs,
      lib,
      ...
    }:
    let
      inherit (config) rustLib;

      # One version per commit, different from any released version so that the package under
      # test is the one installed.
      version = "0.900.${toString (self.lastModified or 0)}";

      onhostBins = "--package newrelic_agent_control --bin newrelic-agent-control --bin newrelic-agent-control-cli";
      k8sBins = "--package newrelic_agent_control --bin newrelic-agent-control-k8s --bin newrelic-agent-control-k8s-cli";

      mkDeps =
        craneLib: extraArgs:
        craneLib.buildDepsOnly (
          rustLib.commonArgs
          // extraArgs
          // {
            cargoExtraArgs = "--package newrelic_agent_control";
            # Only the build is needed: skip compiling the tests of the dependencies.
            doCheck = false;
          }
        );

      mkPackage =
        craneLib: extraArgs: deps: bins: extra:
        craneLib.buildPackage (
          rustLib.commonArgs
          // extraArgs
          // {
            cargoExtraArgs = bins;
            cargoArtifacts = deps;
            doCheck = false;
            AGENT_CONTROL_VERSION = version;
            meta.mainProgram = "newrelic-agent-control";
          }
          // extra
        );

      # Cross-compiled targets, built with the toolchains of nixpkgs from any host system.
      crossTargets = {
        x86_64-linux-musl = {
          triple = "x86_64-unknown-linux-musl";
          targetCc = pkgs.pkgsCross.musl64.stdenv.cc;
          rustflags = "-C target-feature=+crt-static";
        };
        aarch64-linux-musl = {
          triple = "aarch64-unknown-linux-musl";
          targetCc = pkgs.pkgsCross.aarch64-multiplatform-musl.stdenv.cc;
          rustflags = "-C target-feature=+crt-static";
        };
        # MinGW (GNU ABI): the MSVC target needs the Microsoft SDK, which Nix cannot provide.
        x86_64-windows-gnu = {
          triple = "x86_64-pc-windows-gnu";
          targetCc = pkgs.pkgsCross.mingwW64.stdenv.cc;
          rustflags = "-L native=${pkgs.pkgsCross.mingwW64.windows.pthreads}/lib";
          # aws-lc's jitterentropy needs <sched.h>, which MinGW only gets from winpthreads.
          cflags = "-I${
            pkgs.pkgsCross.mingwW64.windows.pthreads.dev or pkgs.pkgsCross.mingwW64.windows.pthreads
          }/include";
        };
      };

      mkCross =
        {
          triple,
          targetCc,
          rustflags,
          cflags ? "",
        }:
        let
          envTriple = lib.replaceStrings [ "-" ] [ "_" ] triple;
          cc = "${targetCc}/bin/${targetCc.targetPrefix}cc";
          craneLib = rustLib.mkCraneLib [ triple ];
          args = {
            nativeBuildInputs = rustLib.commonArgs.nativeBuildInputs ++ [ targetCc ];
            CARGO_BUILD_TARGET = triple;
            CARGO_BUILD_RUSTFLAGS = rustflags;
            # The host stdenv's fixup targets the host's binary format, so cargo strips instead.
            dontFixup = true;
            CARGO_PROFILE_RELEASE_STRIP = "symbols";
            "CFLAGS_${envTriple}" = cflags;
            HOST_CC = "${pkgs.stdenv.cc}/bin/cc";
            "CC_${envTriple}" = cc;
            "CARGO_TARGET_${lib.toUpper envTriple}_LINKER" = cc;
          };
          deps = mkDeps craneLib args;
          devDeps = mkDeps craneLib (args // { CARGO_PROFILE = "dev"; });
        in
        {
          inherit deps devDeps;
          onhost = mkPackage craneLib args deps onhostBins { };
          k8s = mkPackage craneLib args deps k8sBins { pname = "newrelic-agent-control-k8s"; };
          # Debug K8s binary for the Tilt integration tests: the version the tests expect.
          k8sDev = mkPackage craneLib (args // { CARGO_PROFILE = "dev"; }) devDeps k8sBins {
            pname = "newrelic-agent-control-k8s-dev";
            AGENT_CONTROL_VERSION = "0.0.0-dev";
          };
        };

      crosses = lib.mapAttrs (_: mkCross) crossTargets;
      native = rec {
        deps = mkDeps rustLib.craneLib { };
        onhost = mkPackage rustLib.craneLib { } deps onhostBins { };
      };
    in
    {
      packages = {
        default = native.onhost;
      }
      // lib.mapAttrs (_: c: c.onhost) crosses
      // {
        # Dependency sets: CI builds these first and pushes them to the cache.
        deps-x86_64-linux-musl = crosses.x86_64-linux-musl.deps;
        deps-x86_64-linux-musl-dev = crosses.x86_64-linux-musl.devDeps;
        # K8s binaries (x86_64 musl): release, and debug at version 0.0.0-dev for Tilt.
        k8s-x86_64-linux-musl = crosses.x86_64-linux-musl.k8s;
        k8s-dev-x86_64-linux-musl = crosses.x86_64-linux-musl.k8sDev;
      };
    };
}
