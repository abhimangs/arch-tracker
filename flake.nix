{
  description = "Local screen-time and activity tracker for KDE Plasma, GNOME, Hyprland, Sway and niri on Wayland";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);

      # The same files as packaging/install-files.sh installs for the Arch package. That script
      # writes them under /usr, so they are moved up into the store path, and the paths to the
      # binary in the unit and in the browser bridge manifests are pointed at the store binary.
      mkPackage = pkgs:
        let
          lib = pkgs.lib;
        in
        pkgs.rustPlatform.buildRustPackage {
          pname = "arch-tracker";
          version = cargoToml.package.version;
          src = self;
          cargoLock.lockFile = ./Cargo.lock;

          nativeBuildInputs = [ pkgs.pkg-config pkgs.makeWrapper ];
          buildInputs = [ pkgs.sqlite ];

          # The tests write under HOME, which the build sandbox does not have.
          preCheck = ''
            export HOME=$(mktemp -d)
          '';

          installPhase = ''
            runHook preInstall

            bin=$(find target -path '*/release/arch-tracker' -type f | head -n 1)
            test -n "$bin"
            sh packaging/install-files.sh . "$bin" "$out" arch-tracker
            cp -a "$out/usr/." "$out/"
            rm -rf "$out/usr"

            substituteInPlace "$out/lib/systemd/user/arch-tracker.service" \
              --replace-fail /usr/bin/arch-tracker "$out/bin/arch-tracker"
            for f in "$out"/lib/mozilla/native-messaging-hosts/dev.archtracker.native.json \
                     "$out"/lib/librewolf/native-messaging-hosts/dev.archtracker.native.json; do
              substituteInPlace "$f" --replace-fail /usr/bin/arch-tracker "$out/bin/arch-tracker"
            done

            # Helpers the tracker runs when it is there. The system's own copies come first.
            wrapProgram "$out/bin/arch-tracker" \
              --suffix PATH : ${lib.makeBinPath [ pkgs.curl pkgs.fontconfig pkgs.glib pkgs.xdg-utils pkgs.tmux ]}

            runHook postInstall
          '';

          meta = {
            description = "Local screen-time and activity tracker for KDE Plasma, GNOME, Hyprland, Sway and niri on Wayland";
            homepage = "https://github.com/abhimangs/arch-tracker";
            license = lib.licenses.mit;
            platforms = systems;
            mainProgram = "arch-tracker";
          };
        };
    in
    {
      packages = forSystems (pkgs:
        let
          package = mkPackage pkgs;
        in
        {
          default = package;
          arch-tracker = package;
        });

      apps = forSystems (pkgs: {
        default = {
          type = "app";
          program = "${mkPackage pkgs}/bin/arch-tracker";
        };
      });

      # Builds the package (tests included) for `nix flake check`.
      checks = forSystems (pkgs: {
        package = mkPackage pkgs;
      });

      devShells = forSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ (mkPackage pkgs) ];
          packages = [ pkgs.clippy pkgs.rustfmt pkgs.rust-analyzer ];
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
      });
    };
}
