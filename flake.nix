{
  description = "Herdr terminal runtime";

  inputs.self.submodules = true;
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/c555305170f8bdcc9d420912c04cdf3d6d61d08c";

  outputs =
    { self, nixpkgs }:
    {
      packages = nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ] (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          herdr-core = pkgs.herdr-core.overrideAttrs (old: {
            src = self;
            version = (builtins.fromTOML (builtins.readFile ./crates/herdr-core/Cargo.toml)).package.version;
            cargoHash = "sha256-FOWMO4473hR/wqS4P7zgcGMuEMvAkUQc9K47KhzzoK4=";

            nativeBuildInputs = old.nativeBuildInputs ++ [ pkgs.pkg-config ];
            buildInputs = (old.buildInputs or [ ]) ++ [ pkgs.aws-lc ];

            nativeCheckInputs =
              old.nativeCheckInputs ++ pkgs.lib.optional pkgs.stdenv.hostPlatform.isLinux pkgs.util-linux;

            # Update nixpkgs' scratch paths and patch generated scripts rather than the fixed Bash invocation.
            postPatch =
              builtins.replaceStrings
                [
                  "src/runtime/tests.rs,src/viewers/tests.rs"
                  ",tests/macos_distribution.rs"
                  "--replace-fail 'run(&s, &[&agent])' 'run(&s, &[\"bash\", &agent])'"
                ]
                [
                  "src/lib.rs"
                  ""
                  "--replace-fail '#!/bin/bash' '#!${pkgs.bash}/bin/bash'"
                ]
                old.postPatch
              + pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                # A sandbox build user has no interactive login shell for the fake SSH host.
                substituteInPlace crates/herdr-core/tests/common/mod.rs \
                  --replace-fail 'env -i HOME={r} PATH=' 'env -i HOME={r} SHELL=${pkgs.bash}/bin/bash PATH='
                substituteInPlace crates/herdr-core/tests/resume.rs \
                  --replace-fail 'Path::new("/bin/bash")' 'Path::new("${pkgs.bash}/bin/bash")'
                substituteInPlace crates/herdr-core/tests/login_environment.rs \
                  --replace-fail '/bin/bash' '${pkgs.bash}/bin/bash' \
                  --replace-fail '"sleep ' '"${pkgs.coreutils}/bin/sleep ' \
                  --replace-fail 'head -c ' '${pkgs.coreutils}/bin/head -c ' \
                  --replace-fail 'touch ' '${pkgs.coreutils}/bin/touch '
                substituteInPlace crates/herdr-core/tests/distribution.rs \
                  --replace-fail '/usr/bin/sh' '${pkgs.runtimeShell}' \
                  --replace-fail '.program("unshare")' '.program("${pkgs.util-linux}/bin/unshare")' \
                  --replace-fail 'set -e; mount --make-rprivate' 'set -e; PATH=${pkgs.util-linux}/bin:$PATH; mount --make-rprivate'
              '';
          });
        }
      );
    };
}
