# pleb-bin for Arch Linux and CachyOS

The [PKGBUILD](pleb-bin/PKGBUILD) downloads the prebuilt Linux release for
`x86_64` or `aarch64`, checks its SHA-256 digest, and packages the CLI and
Cronet together. Install it directly from GitHub until it is available in
the AUR.

## Install

Run these commands as your regular user. Review the recipe before building.

```bash
sudo pacman -S --needed base-devel git
git clone --depth 1 https://github.com/MeSH-Inc/pleb.git
cd pleb/packaging/arch/pleb-bin
cat PKGBUILD
makepkg -si
/usr/bin/pleb --version
```

If you use paru, you can replace `makepkg -si` with `paru -Bi .` in the same
directory. The dot tells paru to build the local recipe. `paru -S pleb-bin`
requires an AUR listing.

If `pleb --version` gives a different result, run `type -a pleb` to check
for a Cargo or Homebrew installation earlier on your `PATH`. Use
`/usr/bin/pleb` to select the pacman copy explicitly.

## Optional setup

The CLI works immediately. Follow the [agent setup guide](../../README.md#2-connect-your-agent-harness)
to register MCP and the bundled skill. The package leaves agent settings and
user data alone.

For JavaScript rendering, install the CEF prerequisites and run the packaged
installer as your regular user. It downloads a large SDK on first use and
builds the renderer under `${PLEB_HOME:-$HOME/.pleb}/cef`.

```bash
sudo pacman -S --needed gcc python curl tar bzip2 alsa-lib at-spi2-core libcups \
  libxcomposite libxdamage libxrandr mesa libxkbcommon nss pango
bash /usr/share/pleb/scripts/install-cef-linux.sh
/usr/bin/pleb status --json
```

## Update or remove

Pacman tracks the installed package. While the recipe lives only on GitHub,
`pacman -Syu` and `paru -Syu` won't pick up new releases. In the same
`pleb/packaging/arch/pleb-bin` directory, pull and review the updated recipe.
Run `makepkg -si` when `pkgver` or `pkgrel` changes.

```bash
git pull --ff-only
cat PKGBUILD
makepkg -si
```

If you installed CEF, check the [upgrade notes](../../README-FULL.md#upgrading).
To rebuild it, stop the daemon with `/usr/bin/pleb daemon stop` and run
`bash /usr/share/pleb/scripts/install-cef-linux.sh --force` as your regular user.

To uninstall, run `/usr/bin/pleb setup --remove` first if you registered
agent integrations and want to remove them. Then run
`/usr/bin/pleb daemon stop` and `sudo pacman -R pleb-bin`. Your state
directory and any user-installed renderer remain in place.

## Maintaining the package

1. After publishing a [release](https://github.com/MeSH-Inc/pleb/releases),
   verify both Linux archives against its `SHA256SUMS`. Update `pkgver` and
   the two architecture-specific digests in `PKGBUILD`. Reset `pkgrel` to
   `1` for a new upstream version or increment it for a packaging-only change.
2. From `packaging/arch/pleb-bin` on Arch, run `makepkg --printsrcinfo > .SRCINFO`.
3. From the repository root, run `bash scripts/test-arch-package.sh` with
   `base-devel` and `python` installed. This checks the metadata, builds for
   the current architecture and tests the unpacked package without installing it.

Keep only `PKGBUILD`, `.SRCINFO` and the [0BSD packaging license](pleb-bin/LICENSE)
in the recipe directory under version control. The installed software ships
its own MIT license and third-party notices under `/usr/share/licenses/pleb-bin`.
