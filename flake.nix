{
  description = "Maincopy - Git-native publishing for the open web";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    crane.url = "github:ipetkov/crane";

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      crane,
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      workspaceVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs supportedSystems;

      projectFor =
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ (import rust-overlay) ];
          };

          rustToolchain = pkgs.rust-bin.stable.latest.default.override {
            extensions = [
              "rust-analyzer"
              "rust-src"
            ];
          };
          craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;

          src = pkgs.lib.cleanSourceWith {
            src = craneLib.path ./.;
            filter =
              path: type:
              (craneLib.filterCargoSources path type)
              || (builtins.match ".*\\.(css|html|js|json|sql|svg)$" path != null)
              || (builtins.match ".*/examples/content(/.*)?" path != null)
              || (builtins.match ".*/tests/fixtures(/.*)?" path != null)
              || (builtins.match ".*/migrations(/.*)?" path != null)
              || (builtins.match ".*/LICENSE" path != null)
              || (builtins.match ".*/templates(/.*)?" path != null);
          };

          cargoArtifacts = craneLib.buildDepsOnly {
            inherit src;
            pname = "maincopy-dependencies";
            version = workspaceVersion;
            cargoExtraArgs = "--locked";
            strictDeps = true;
          };

          # Nix can expose unmapped root ownership inside its build namespace.
          # Give tests real, trusted ancestors without changing credential policy.
          testRunner = pkgs.writeShellScript "maincopy-nix-test-runner" ''
            exec ${pkgs.bubblewrap}/bin/bwrap --unshare-user --die-with-parent \
              --ro-bind /nix/store /nix/store \
              --perms 1777 --tmpfs /tmp \
              --bind "$NIX_BUILD_TOP" "$NIX_BUILD_TOP" \
              --ro-bind /etc /etc \
              --dir /bin --ro-bind /bin/sh /bin/sh \
              --proc /proc --dev /dev \
              --chdir "$PWD" -- "$@"
          '';
          testEnvironment = {
            nativeCheckInputs = [
              pkgs.git
              pkgs.openssh
            ];
            MAINCOPY_SSH_KEYGEN = "${pkgs.openssh}/bin/ssh-keygen";
            "CARGO_TARGET_${
              pkgs.lib.toUpper (builtins.replaceStrings [ "-" ] [ "_" ] pkgs.stdenv.hostPlatform.rust.rustcTarget)
            }_RUNNER" =
              testRunner;
          };

          maincopy = craneLib.buildPackage (
            testEnvironment
            // {
              inherit cargoArtifacts src;
              pname = "maincopy-workspace";
              version = workspaceVersion;
              cargoExtraArgs = "--locked";
              nativeBuildInputs = [ pkgs.makeWrapper ];
              strictDeps = true;
              postInstall = ''
                install -Dm444 LICENSE "$out/share/licenses/maincopy/LICENSE"
                wrapProgram "$out/bin/maincopyd" \
                  --set MAINCOPY_GIT_EXECUTABLE ${pkgs.git}/bin/git \
                  --set MAINCOPY_SSH_EXECUTABLE ${pkgs.openssh}/bin/ssh
              '';
            }
          );
        in
        {
          inherit
            cargoArtifacts
            craneLib
            maincopy
            pkgs
            rustToolchain
            src
            testEnvironment
            ;
        };
    in
    {
      nixosModules.default = { lib, pkgs, ... }: {
        imports = [ ./nix/modules/maincopy.nix ];
        services.maincopy.package = lib.mkDefault (projectFor pkgs.stdenv.hostPlatform.system).maincopy;
      };

      packages = forAllSystems (system: {
        default = (projectFor system).maincopy;
        maincopy = (projectFor system).maincopy;
      });

      apps = forAllSystems (system: {
        default = {
          type = "app";
          program = "${(projectFor system).maincopy}/bin/maincopyd";
          meta.description = "Run the Maincopy server";
        };
        maincopy = {
          type = "app";
          program = "${(projectFor system).maincopy}/bin/maincopy";
          meta.description = "Operate a running Maincopy server";
        };
        maincopyd = {
          type = "app";
          program = "${(projectFor system).maincopy}/bin/maincopyd";
          meta.description = "Run the Maincopy server";
        };
      });

      checks = forAllSystems (
        system:
        let
          project = projectFor system;
          moduleEvaluation = import ./nix/tests/module-eval.nix {
            inherit (project) pkgs;
            module = ./nix/modules/maincopy.nix;
            package = project.maincopy;
          };
        in
        {
          deployment-module = project.pkgs.runCommand "maincopy-deployment-module" { } ''
            test ${if moduleEvaluation.passed then "true" else "false"} = true
            export PYTHONDONTWRITEBYTECODE=1
            export XDG_DATA_HOME="$TMPDIR/caddy-data"
            export XDG_CONFIG_HOME="$TMPDIR/caddy-config"
            ${project.pkgs.caddy}/bin/caddy validate --config ${moduleEvaluation.gatewayConfig} --adapter caddyfile
            ${project.pkgs.python3}/bin/python3 ${./nix/tests/test-operations.py} \
              --scripts ${./nix/scripts} \
              --litestream ${project.pkgs.callPackage ./nix/packages/litestream.nix { }}/bin/litestream \
              --rclone ${project.pkgs.rclone}/bin/rclone
            touch "$out"
          '';

          deployment-vm = import ./nix/tests/deployment-vm.nix {
            inherit (project) pkgs;
            module = ./nix/modules/maincopy.nix;
            package = project.maincopy;
          };

          build = project.maincopy;

          package-binaries = project.pkgs.runCommand "maincopy-package-binaries" { } ''
            test -x ${project.maincopy}/bin/maincopy
            test -x ${project.maincopy}/bin/maincopyd
            test -x ${project.maincopy}/bin/maincopy-mermaid
            test -x ${project.maincopy}/bin/maincopy-ssh
            test -x ${project.maincopy}/bin/markdowncompiler
            test -r ${project.maincopy}/share/licenses/maincopy/LICENSE
            cmp \
              ${project.src}/LICENSE \
              ${project.maincopy}/share/licenses/maincopy/LICENSE
            touch "$out"
          '';

          clippy = project.craneLib.cargoClippy {
            inherit (project) cargoArtifacts src;
            cargoClippyExtraArgs = "--all-targets --all-features -- --deny warnings";
            strictDeps = true;
          };

          formatting = project.craneLib.cargoFmt {
            inherit (project) src;
          };

          browser-signin =
            project.pkgs.runCommand "maincopy-browser-signin"
              {
                nativeBuildInputs = [ project.pkgs.nodejs ];
              }
              ''
                node --check ${project.src}/crates/server/frontend/admin/nostr-login.js
                node --test ${project.src}/crates/server/frontend/admin/nostr-login.test.js
                touch "$out"
              '';

          tests = project.craneLib.cargoTest (
            project.testEnvironment
            // {
              inherit (project) cargoArtifacts src;
              cargoTestExtraArgs = "--all-targets --all-features";
              strictDeps = true;
            }
          );

          nix-formatting = project.pkgs.runCommand "maincopy-nix-formatting" { } ''
            ${project.pkgs.nixfmt}/bin/nixfmt --check ${./flake.nix} ${
              project.pkgs.lib.escapeShellArgs (
                map (path: "${path}") (
                  builtins.filter (path: project.pkgs.lib.hasSuffix ".nix" (toString path)) (
                    project.pkgs.lib.filesystem.listFilesRecursive ./nix
                  )
                )
              )
            }
            touch "$out"
          '';

          development-gateway =
            project.pkgs.runCommand "maincopy-development-gateway"
              {
                nativeBuildInputs = [
                  project.pkgs.caddy
                  project.pkgs.curl
                  project.pkgs.just
                  project.pkgs.jq
                  project.pkgs.nssTools
                  project.pkgs.openssl
                  project.pkgs.shellcheck
                  project.pkgs.util-linux
                ];
              }
              ''
                openssl req -x509 -newkey rsa:2048 -nodes \
                  -keyout "$TMPDIR/key.pem" \
                  -out "$TMPDIR/certificate.pem" \
                  -subj "/CN=admin.localhost" \
                  -addext "subjectAltName=DNS:admin.localhost,DNS:maincopy.localhost" \
                  -days 1 >/dev/null 2>&1
                export MAINCOPY_DEV_TLS_CERTIFICATE="$TMPDIR/certificate.pem"
                export MAINCOPY_DEV_TLS_PRIVATE_KEY="$TMPDIR/key.pem"
                caddy validate --config ${./dev/Caddyfile} --adapter caddyfile
                just --justfile ${./Justfile} --fmt --check
                shellcheck \
                  ${./scripts/dev-browser-trust.sh} \
                  ${./scripts/dev.sh} \
                  ${./scripts/dev-gateway.sh} \
                  ${./scripts/dev-maincopy.sh} \
                  ${./scripts/reset-dev.sh} \
                  ${./scripts/test-dev-browser-trust.sh} \
                  ${./scripts/test-dev-gateway.sh} \
                  ${./scripts/test-dev.sh} \
                  ${./scripts/test-reset-dev.sh}
                ${project.pkgs.bash}/bin/bash \
                  ${./scripts/test-dev-browser-trust.sh} \
                  ${./scripts/dev-browser-trust.sh}
                ${project.pkgs.bash}/bin/bash \
                  ${./scripts/test-dev.sh} ${./scripts/dev.sh} ${./Justfile}
                ${project.pkgs.bash}/bin/bash \
                  ${./scripts/test-reset-dev.sh} ${./scripts/reset-dev.sh}
                ${project.pkgs.bash}/bin/bash \
                  ${./scripts/test-dev-gateway.sh} ${./dev/Caddyfile}
                touch "$out"
              '';
        }
      );

      formatter = forAllSystems (system: (projectFor system).pkgs.nixfmt-tree);

      devShells = forAllSystems (
        system:
        let
          project = projectFor system;
        in
        {
          default = project.pkgs.mkShell {
            inputsFrom = [ project.maincopy ];
            packages = [
              project.pkgs.caddy
              project.pkgs.curl
              project.pkgs.git
              project.pkgs.gnupg
              project.pkgs.jq
              project.pkgs.just
              project.pkgs.litestream
              project.pkgs.mkcert
              project.pkgs.nixfmt-tree
              project.pkgs.nssTools
              project.pkgs.openssh
              project.pkgs.python3
              project.pkgs.shellcheck
              project.pkgs.sqlite
              project.pkgs.util-linux
              project.rustToolchain
            ];

            MAINCOPY_DEV_SHELL = "1";
            RUST_BACKTRACE = "1";

            # The frontend build rejects symlinks in every output path component.
            # Give unseeded verification runs a checkout-local Cargo target directory.
            shellHook = ''
              if [[ -n "''${ORDER_UP_TIER:-}" && -z "''${CARGO_TARGET_DIR:-}" ]]; then
                export CARGO_TARGET_DIR="$PWD/.cargo-target"
              fi
            '';
          };
        }
      );
    };
}
