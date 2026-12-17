# the release binary: the nix build with its store paths taken out, so it runs
# off any distro against the system's own libraries
{
  runCommand,
  stdenv,
  patchelf,
  yip,
}: let
  sysInterpreter =
    if stdenv.hostPlatform.isAarch64
    then "/lib/ld-linux-aarch64.so.1"
    else "/lib64/ld-linux-x86-64.so.2";
in
  runCommand "yip-portable-${yip.version}" {
    nativeBuildInputs = [patchelf];
    inherit (yip) meta;
  } ''
    install -Dm755 ${yip}/bin/yip $out/bin/yip
    patchelf --set-interpreter ${sysInterpreter} --remove-rpath $out/bin/yip
  ''
