{pkgs, ...}: {
  packages = [
    pkgs.taplo
    pkgs.openssl
  ];

  languages.rust.enable = true;
}
