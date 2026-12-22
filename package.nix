{ lib, rustPlatform, makeWrapper, systemd, git }:

rustPlatform.buildRustPackage {
  pname = "arrtui";
  version = (lib.importTOML ./Cargo.toml).package.version;

  # Only the files the build needs, so target/ never lands in the store.
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./src ];
  };
  cargoLock = {
    lockFile = ./Cargo.lock;
    # git dependencies need a fixed-output hash; update it whenever the flowmap rev changes.
    outputHashes."flowmap-0.1.0" = "sha256-CTCoKRRZI4aR9meGn0DqM22nmVobyb3zna0+rBZW0BI=";
  };

  nativeBuildInputs = [ makeWrapper ];
  # journalctl/systemctl and git are called at runtime; nixos-rebuild, sudo and $EDITOR come
  # from the host so they match the running system.
  postInstall = ''
    wrapProgram $out/bin/arrtui --suffix PATH : ${lib.makeBinPath [ systemd git ]}
  '';

  meta = {
    description = "Terminal UI for the nixflix media stack";
    mainProgram = "arrtui";
    platforms = lib.platforms.linux;
  };
}
