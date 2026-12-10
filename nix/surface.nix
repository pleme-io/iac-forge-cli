{ iac-forge-cli }:
{
  pkgs,
  backend,
  source,
  src,
  lock ? "iac-forge.lock",
  manifest ? "forge-gen.toml",
  seams ? [ ],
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
  ++ lib.concatMap (seam: [
    "--seam"
    seam
  ]) seams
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
  app = {
    type = "app";
    program = "${generate}/bin/iac-forge-generate-${backend}";
  };
}
