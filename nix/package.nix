# spoolframe-linux — Spoolframe Linux client: Relm4, libadwaita, GStreamer.
#
# Built with crane. flake.nix passes `src` (the Rust sources, the fonts and
# the launcher data) and its craneLib.
{
  craneLib,
  src,
  pkg-config,
  glib,
  wrapGAppsHook4,
  gtk4,
  libadwaita,
  libGL,
  systemdLibs,
  dbus,
  libfido2,
  libsecret,
  clapper-unwrapped,
  mpv-unwrapped,
  addDriverRunpath,
  openssl,
  rustPlatform,
  gst_all_1,
  lib,
  # The engines beside SpoolframeGst, which is always built. Both are on,
  # as in the app's default features; `.override { withMpv = false; }`
  # drops an engine and its library. With Clapper off, SpoolframeGst is the
  # engine a settings file naming none plays through.
  withClapper ? true,
  withMpv ? true,
}: let
  features = lib.optional withClapper "clapper" ++ lib.optional withMpv "mpv";
  # libmpv with the driver directory (/run/opengl-driver/lib) on its
  # RUNPATH. mpv's GL interop for NVDEC (video/out/hwdec/hwdec_cuda.c)
  # dlopens libcuda.so.1 from libmpv.so itself, and glibc searches the
  # RUNPATH of the object that calls dlopen, not the executable's: nixpkgs
  # patches only bin/mpv, so through libmpv the probe fails with "CUDA:
  # Cannot load libcuda.so.1" even where the NVIDIA driver is installed.
  # A RUNPATH and not LD_LIBRARY_PATH in the wrapper, so the host's
  # libraries never shadow the closure's and nothing leaks into processes
  # the app starts. Without an NVIDIA driver the probe fails as before and
  # mpv decodes some other way. ffmpeg's libavutil and libavcodec (NVDEC
  # itself) and GStreamer's nvcodec find the driver already: nixpkgs
  # patches those.
  mpv = mpv-unwrapped.overrideAttrs (old: {
    nativeBuildInputs = (old.nativeBuildInputs or []) ++ [addDriverRunpath];
    postFixup =
      (old.postFixup or "")
      + ''
        addDriverRunpath "$(readlink -f "$out/lib/libmpv.so")"
      '';
  });
  # The same plugins as the dev shell (devenv.nix). wrapGAppsHook4 puts them
  # on GST_PLUGIN_SYSTEM_PATH_1_0 in the wrapper, with GTK's icon and schema
  # paths, so the binary runs outside the dev shell. The wrapper sets that
  # path rather than prefixing it: see preFixup below.
  gstPlugins = with gst_all_1; [
    gstreamer
    gst-plugins-base
    gst-plugins-good
    gst-plugins-bad
    gst-plugins-ugly
    gst-libav
  ];

  commonArgs = {
    inherit src;
    strictDeps = true;
    pname = "spoolframe-linux";
    version = "0.8.2";
    # glib: glib-compile-resources, which build.rs runs for the icons.
    # bindgenHook: libclang for fido-hid-rs's bindings.
    nativeBuildInputs = [pkg-config glib wrapGAppsHook4 rustPlatform.bindgenHook];
    # libGL: egl.pc, for the video sink's GL path (see devenv.nix);
    # Passkeys: systemdLibs (libudev) for security keys; dbus (BlueZ) and
    # openssl (the tunnel's TLS) for the phone flow.
    # libfido2: a security key as a portable identity's root (P7-08).
    # libsecret: the device key and sessions in the Secret Service.
    # clapper-unwrapped: libclapper, for the Clapper playback engine (the
    # app's default `clapper` feature).
    # mpv: libmpv (see above), for the mpv playback engine (the `mpv`
    # feature); linked by name, its RPATH keeps it in the closure.
    buildInputs =
      [gtk4 libadwaita libGL systemdLibs dbus openssl libfido2 libsecret]
      ++ lib.optional withClapper clapper-unwrapped
      ++ lib.optional withMpv mpv
      ++ gstPlugins;
    # The features asked for, and no others: dependencies are built with
    # the same set, so they are cached per combination.
    cargoExtraArgs = "-p spoolframe-linux-app --no-default-features"
      + lib.optionalString (features != []) " --features ${lib.concatStringsSep "," features}";
  };

  # Build dependencies separately for caching.
  cargoArtifacts = craneLib.buildDepsOnly commonArgs;
in
  craneLib.buildPackage (commonArgs
    // {
      inherit cargoArtifacts;
      # wrapGAppsHook4 PREFIXES GST_PLUGIN_SYSTEM_PATH_1_0, which keeps the
      # session's value after the app's. A session with another GStreamer's
      # plugins on it (a NixOS profile on an older nixpkgs: 1.26 beside the
      # app's 1.28) then loads both copies of each plugin, and the second
      # fails with "cannot register existing type" CRITICALs. Setting the
      # app's own plugin path after the hook's --prefix makes the wrapper
      # export exactly the plugins this package was built with. Plugins a
      # user adds on purpose go through GST_PLUGIN_PATH_1_0, which is kept.
      preFixup = ''
        gappsWrapperArgs+=(--set GST_PLUGIN_SYSTEM_PATH_1_0 "$GST_PLUGIN_SYSTEM_PATH_1_0")
      '';
      # The launcher and its icons: the app's id is app.spoolframe.relm4,
      # which MPRIS names as its desktop entry too.
      postInstall = ''
        data=crates/spoolframe-linux-app/data
        install -Dm644 $data/app.spoolframe.relm4.desktop \
          $out/share/applications/app.spoolframe.relm4.desktop
        mkdir -p $out/share/icons
        cp -r $data/icons/hicolor $out/share/icons/
      '';
      # The tests run in the dev shell's ci:test; running them here too would
      # build the workspace a second time in test mode.
      doCheck = false;

      meta = {
        description = "Spoolframe Linux client: Relm4, libadwaita, GStreamer.";
        license = lib.licenses.gpl3Plus;
        mainProgram = "spoolframe-linux";
      };
    })
