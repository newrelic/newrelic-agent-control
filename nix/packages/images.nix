# Container images of the K8s binaries, built from the static musl binaries instead of the Debian
# base of the Dockerfiles. Same contract as Dockerfiles/Dockerfile_agent_control and
# Dockerfile_agent_control_cli: paths, user and entrypoint.
# The binaries are static, but the rustls platform verifier reads the system CA bundle, so the
# images carry `cacert` and point SSL_CERT_FILE at it.
_: {
  perSystem =
    {
      config,
      pkgs,
      lib,
      system,
      ...
    }:
    let
      k8s = config.packages.k8s-x86_64-linux-musl;
      certs = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";

      mkImage =
        args:
        pkgs.dockerTools.buildLayeredImage (
          {
            tag = "nix";
            # The static binaries are for x86_64.
            architecture = "amd64";
          }
          // args
        );

      acImage = mkImage {
        name = "newrelic-agent-control";
        contents = [
          pkgs.dockerTools.fakeNss
          pkgs.cacert
          (pkgs.runCommand "agent-control-bin" { } ''
            mkdir -p $out/bin
            ln -s ${k8s}/bin/newrelic-agent-control-k8s $out/bin/newrelic-agent-control
          '')
        ];
        config = {
          Entrypoint = [ "/bin/newrelic-agent-control" ];
          User = "nobody";
          Env = [ "SSL_CERT_FILE=${certs}" ];
        };
      };

      cliImage = mkImage {
        name = "newrelic-agent-control-cli";
        contents = [
          pkgs.dockerTools.fakeNss
          pkgs.dockerTools.binSh
          pkgs.bashInteractive
          pkgs.coreutils
          pkgs.cacert
          pkgs.kubectl
          pkgs.kubernetes-helm
          (pkgs.runCommand "agent-control-cli-bin" { } ''
            mkdir -p $out/bin
            ln -s ${k8s}/bin/newrelic-agent-control-k8s-cli $out/bin/newrelic-agent-control-cli
          '')
        ];
        # Helm writes to the home directory.
        fakeRootCommands = ''
          mkdir -p ./home/nobody ./tmp
          chown 65534:65534 ./home/nobody
          chmod 1777 ./tmp
        '';
        config = {
          Entrypoint = [ "/bin/newrelic-agent-control-cli" ];
          User = "nobody";
          Env = [
            "HOME=/home/nobody"
            "SSL_CERT_FILE=${certs}"
          ];
        };
      };
    in
    {
      packages = lib.optionalAttrs (system == "x86_64-linux") {
        image-agent-control = acImage;
        image-agent-control-cli = cliImage;
      };
    };
}
