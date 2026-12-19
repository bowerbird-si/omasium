{
  description = "Omasium Wayland browser and automation tools";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/23bf3288d87fd6d46b0f2ef6e7050b770839f5d6";

  outputs = { nixpkgs, ... }:
    let
      version = "0.2.0";
      hashes = {
        x86_64-linux = "f8bf9c8ca36cfb8a6368e0da1aa56d6a9c185a48958e7b1943ec44b464c18c22";
        aarch64-linux = "d5063f76d5ee8bf15de5d5f649a5d67742949ff0ad07444e19338571777a0410";
      };
    in {
      packages = nixpkgs.lib.mapAttrs (system: sha256:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          arch = pkgs.stdenv.hostPlatform.parsed.cpu.name;
          runtime = with pkgs; [ wayland vulkan-loader libGL libxkbcommon ];
          omasium = pkgs.stdenv.mkDerivation {
            pname = "omasium";
            inherit version;
            src = pkgs.fetchurl {
              url = "https://github.com/bowerbird-si/omasium/releases/download/v${version}/omasium-${version}-linux-${arch}.tar.gz";
              inherit sha256;
            };
            nativeBuildInputs = [ pkgs.autoPatchelfHook ];
            buildInputs = with pkgs; [
              alsa-lib at-spi2-core cairo cups dbus expat fontconfig freetype glib
              libdrm libgbm libx11 libxcb libxcomposite libxdamage libxext libxfixes
              libxrandr nspr nss pango stdenv.cc.cc.lib systemd
            ] ++ runtime;
            runtimeDependencies = runtime;
            dontBuild = true;
            dontStrip = true;
            installPhase = ''
              runHook preInstall
              mkdir -p "$out"
              cp -a bin lib share "$out/"
              substituteInPlace "$out/share/applications/omasium.desktop" \
                --replace-fail /usr/bin/omasium "$out/bin/omasium"
              runHook postInstall
            '';
            meta = {
              mainProgram = "omasium";
              license = pkgs.lib.licenses.mit;
              platforms = builtins.attrNames hashes;
            };
          };
        in { inherit omasium; default = omasium; }
      ) hashes;
    };
}
