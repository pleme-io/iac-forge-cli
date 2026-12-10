{ iac-forge-cli }:
{
  pkgs,
  backend,
  source,
  src,
  lock ? "iac-forge.lock",
  manifest ? "forge-gen.toml",
  seams ? [ ],
  dataSources ? null,
  baseline ? null,
  ecosystem ? backend,
  waivers ? null,
}:
let
  inherit (pkgs) lib;
  system = pkgs.stdenv.hostPlatform.system;
  bin = "${iac-forge-cli.packages.${system}.default}/bin/iac-forge";
  spec = (builtins.fromTOML (builtins.readFile "${source}/${manifest}")).spec.path;
  args = lib.escapeShellArgs (
    [
      "--backend"
      backend
      "--spec"
      "${source}/${spec}"
      "--resources"
      "${source}/resources"
      "--provider"
      "${source}/provider.toml"
      "--stamp"
    ]
    ++ lib.optionals (dataSources != null) [
      "--data-sources"
      "${source}/${dataSources}"
    ]
    ++ lib.concatMap (seam: [
      "--seam"
      seam
    ]) seams
  );
  gateArgs = lib.escapeShellArgs (
    [
      "--ecosystem"
      ecosystem
      "--old"
      "${baseline}"
      "--new"
      "${src}"
    ]
    ++ lib.optionals (waivers != null) [
      "--waivers"
      "${waivers}"
    ]
  );
  generate = pkgs.writeShellApplication {
    name = "iac-forge-generate-${backend}";
    text = ''exec ${bin} generate ${args} --output . --lock ${lock} "$@"'';
  };
in
{
  inherit spec;
  check = pkgs.runCommand "iac-forge-check-${backend}" { } ''
    ${bin} check ${args} --output ${src} --lock ${src}/${lock} > "$out" || { cat "$out"; exit 1; }
  '';
  surface =
    if baseline == null then
      null
    else
      pkgs.runCommand "iac-forge-surface-${backend}" { } ''
        ${bin} surface gate ${gateArgs} > "$out" || { cat "$out"; exit 1; }
      '';
  app = {
    type = "app";
    program = "${generate}/bin/iac-forge-generate-${backend}";
  };
}
