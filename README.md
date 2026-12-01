<p align="center">
  <img src="crates/spoolframe-linux-app/data/icons/hicolor/scalable/apps/app.spoolframe.relm4.svg" alt="Spoolframe" width="128" height="128">
</p>

<h1 align="center">Spoolframe for Linux</h1>

<p align="center">
  The Spoolframe client for the Linux desktop: Relm4, libadwaita,
  GStreamer.
</p>

<p align="center">
  <img src="docs/screenshots/library.png" alt="A movie library: six film posters in a grid, with the sidebar on the left">
</p>

<p align="center">
  <img src="docs/screenshots/details.png" alt="A film's page: backdrop, poster, year, runtime, rating, summary, and Play, Mark watched and Download buttons">
</p>

<p align="center">
  <sub>The library is the Blender Foundation's open movies; see
  <a href="docs/screenshots/CREDITS.md">the artwork credits</a>.</sub>
</p>

## Building

Every crate comes from crates.io, the Spoolframe SDK crates
(`spoolframe-types`, `-protocol`, `-client-sdk`, `-policy`, `-test-dir`)
too. The one exception is noq-proto, from a git commit of
github.com/n0-computer/noq that has its fix for playback on a lossy link
(Cargo.toml's `[patch.crates-io]`).

With Nix, the package (the app, its launcher and icons):

```bash
nix build
./result/bin/spoolframe-linux --version
```

Every push to master builds the package for x86_64-linux and puts it in
the public `spoolframe` Cachix cache, so with the cache `nix build`
downloads it instead of compiling it. With Cachix:

```bash
cachix use spoolframe
```

Or without it, in `nix.conf` (on NixOS, `nix.settings`), as a trusted
user or root:

```
extra-substituters = https://spoolframe.cachix.org
extra-trusted-public-keys = spoolframe.cachix.org-1:pc6sZmax6H90UErhCpOgUSoGzm0aoGDfDyWbjGtqUVs=
```

```nix
nix.settings = {
  extra-substituters = ["https://spoolframe.cachix.org"];
  extra-trusted-public-keys = ["spoolframe.cachix.org-1:pc6sZmax6H90UErhCpOgUSoGzm0aoGDfDyWbjGtqUVs="];
};
```

In the dev shell, which has the Rust toolchain, GTK 4, libadwaita and
GStreamer:

```bash
devenv shell
cargo run -p spoolframe-linux-app -- --version
```

CI runs the same phases in the `ci` profile:

```bash
devenv --no-tui tasks run --profile ci ci:style ci:static ci:test
```

`ci:static` runs the license check (below) and clippy; `ci:test` runs the
tests with nextest. Tests that need a display, GStreamer's plugins or a
running server are `#[ignore]`d; each says what it needs.

A Flatpak bundle builds from `flatpak/` (see `flatpak/README.md`).

To see the app in plain libadwaita, as on a desktop where no theme of
Spoolframe's is chosen, without changing your own settings or desktop
theme: `scripts/adwaita.sh` (light) or `scripts/adwaita.sh dark`.

## Logs and environment variables

Where the log goes:

- **Terminal, file or pipe:** if stderr goes to any of them (for example
  `2>run.log`), the log goes there.
- **Journal:** started from the desktop, a launcher usually sends stderr to
  `/dev/null`. The log then goes to the journal, with no systemd unit
  needed:

  ```bash
  journalctl --user -t spoolframe-linux
  ```

  Panics and GLib, GTK and GStreamer warnings go there too.
- **File:** on a system without a journal, the log goes to
  `$XDG_STATE_HOME/spoolframe-relm4/spoolframe-linux.log`
  (`~/.local/state/…`).

The log level is info. Use `-v` for debug or `-vv` for trace.

Environment variables:

| Variable | What it does |
|---|---|
| `SPOOLFRAME_LINUX_LOG` | A [tracing filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html#directives) for the log. It overrides `-v`, for example `info,spoolframe_linux::playback=debug,spoolframe_client_sdk=debug`. |
| `SPOOLFRAME_LINUX_LOG_FILE` | Sends the log, and everything else written to stderr, to this file, whatever stderr is. The app adds to the file. At start, a file over 10 MB is moved to `<file>.1`. |
| `SPOOLFRAME_NO_SANDBOX` | When `1`, the app runs without its Landlock and seccomp confinement. For debugging only. |
| `SPOOLFRAME_LINUX` | The binary `scripts/adwaita.sh` runs. The default is `target/release/spoolframe-linux`, then `spoolframe-linux` on the `PATH`. |

The variables that only tests use, such as `SPOOLFRAME_TEST_*`, are
described with the tests that read them.

## Installing on NixOS

This flake has a NixOS module for the client:

```nix
{
  inputs.spoolframe-linux.url = "git+https://git.coldsteel.casa/Spoolframe/spoolframe-linux.git";
  # ...
  imports = [inputs.spoolframe-linux.nixosModules.default];
  programs.spoolframe.enable = true;
}
```

It installs the app (with its launcher and icons) and sets up what a user
cannot alone:

- `securityKeys` (default on): libfido2's udev rules, so the logged-in user
  can open FIDO2 security keys for passkey sign-in.
- `phonePasskeys` (default on): Bluetooth, for a passkey on a phone (a
  default only; a host's own Bluetooth setting wins).
- the graphics stack (a default), for VA-API hardware decoding.

## License

GPL-3.0-or-later (see `LICENSE`). The client links the permissively
licensed Spoolframe protocol, types and client SDK (MIT OR Apache-2.0);
the server is a separate program under the AGPL and is reached only over
the wire.

Run `devenv tasks run spoolframe-linux:deny` to check the Rust dependency
graph with cargo-deny (`deny.toml`: licenses, advisories, sources and
bans). This also runs before `ci:static`. The license policy permits the
named GPL application crates and LGPL/MPL dependencies, rejects AGPL, and
requires an explicit decision for new licenses. Native libraries, codecs
and bundled assets are outside the Cargo dependency graph.

Bundled with the app:

- Fonts in `crates/spoolframe-linux-app/fonts/`: Figtree, Outfit,
  JetBrains Mono and Bricolage Grotesque, each under the SIL Open Font
  License 1.1 (the `*-OFL.txt` beside it).
- Icons in `crates/spoolframe-linux-app/icons/`: Lucide, under the ISC
  license (`icons/LICENSE`).
