{ pkgs ? import <nixpkgs> { }, stage3 }:

let
  lib = pkgs.lib;
  stage3Name = "yakimo-stage3-0.1.0-x86_64.tar.xz";
  stage3Sha256 = "c14c5fcdd4323b4c9c3b3a80f35d72d305160182994e1f5af901bc7c930ebef9";
  checksum = pkgs.writeText "${stage3Name}.sha256"
    "${stage3Sha256}  ${stage3Name}\n";
  payload = pkgs.runCommand "yakimo-stage3-payload" { } ''
    mkdir -p "$out/share/yakimo"
    cp ${stage3} "$out/share/yakimo/${stage3Name}"
    cp ${checksum} "$out/share/yakimo/${stage3Name}.sha256"
  '';
  installer = pkgs.writeShellScriptBin "yakimo-install"
    (builtins.readFile ./yakimo-install.sh);
  installerCd = pkgs.path + "/nixos/modules/installer/cd-dvd/installation-cd-minimal.nix";
  nixos = import (pkgs.path + "/nixos") {
    system = "x86_64-linux";
    configuration = { config, lib, pkgs, ... }: {
      imports = [ installerCd ];

      networking.hostName = "yakimo-installer";
      networking.networkmanager.enable = lib.mkForce true;
      networking.wireless.enable = lib.mkForce false;
      services.openssh.enable = lib.mkForce false;
      services.getty.autologinUser = lib.mkForce "root";
      security.sudo.wheelNeedsPassword = lib.mkForce false;
      services.getty.helpLine = lib.mkForce ''
        SoupOS x86_64 UEFI test installer.
        Run 'yakimo-install' and read the destructive-operation prompts.
        The installed system has a passwordless test console; do not use it
        as a production login configuration.
      '';
      programs.bash.promptInit = "PS1='YAKIMO-INSTALLER# '";
      boot.kernelParams = [ "console=tty0" "console=ttyS0,115200n8" ];
      boot.kernel.sysctl."user.max_user_namespaces" = 1024;
      boot.zfs.forceImportRoot = false;
      systemd.services."serial-getty@ttyS0".enable = true;
      documentation.nixos.enable = lib.mkForce false;

      isoImage.volumeID = lib.mkForce "YAKIMO_INSTALL";
      isoImage.edition = lib.mkForce "yakimo-installer";

      environment.systemPackages = [ installer payload ] ++ (with pkgs; [
        bash
        bubblewrap
        cacert
        coreutils
        curl
        dosfstools
        e2fsprogs
        efibootmgr
        findutils
        gawk
        gnugrep
        gnused
        gptfdisk
        (lib.hiPrio grub2_efi)
        iproute2
        iputils
        kmod
        strace
        gnutar
        util-linux
        xz
      ]);

      system.activationScripts.yakimo-stage3 = ''
        mkdir -p /usr/share/yakimo
        ln -sfn ${payload}/share/yakimo/${stage3Name} \
          /usr/share/yakimo/${stage3Name}
        ln -sfn ${payload}/share/yakimo/${stage3Name}.sha256 \
          /usr/share/yakimo/${stage3Name}.sha256
      '';
    };
  };
in
{
  iso = nixos.config.system.build.isoImage;
}
