# Maintainer: Ramon-Ariel-ET12 <128050805+Ramon-Ariel-ET12@users.noreply.github.com>
#
# The application is a runtime: providers, tools, policies and interfaces are
# extension packages, not parts of the binary. So this package installs
#
#   /usr/bin/own-harness                        the runtime
#   /usr/lib/own-harness/own-harness-sandbox    the Landlock launcher the runtime spawns
#   /usr/share/own-harness/sdk/                 the contract and the protocol, for compiling
#   /usr/lib/own-harness/extensions/<id>/       one directory per bundled extension
#
# and nothing else. The system extension root is under /usr/lib because it holds
# executables (they are not in $PATH: only the runtime invokes them), and the SDK
# stays under /usr/share because it is data. In particular the package never
# creates, modifies or assumes anything under /home: user configuration
# (~/.config/own-harness), user extension packages
# (~/.config/own-harness/extensions) and build caches
# (~/.cache/own-harness/extensions) belong to the user, are created by the
# application on first use, and survive both installing and removing this package.
#
# Bundled extensions ship **prebuilt**, so a normal install never compiles
# anything and needs no toolchain. `rust` is an optdepend: it is required only to
# compile an extension package the user writes.

pkgname=own-harness
pkgver=0.1.0
pkgrel=1
pkgdesc="Provider-agnostic agent harness whose providers are extension packages"
arch=('x86_64' 'aarch64')
url="https://github.com/Ramon-Ariel-ET12/own-harness"
license=('MIT')
depends=('gcc-libs' 'ca-certificates')
# Only needed to compile a user-written extension package; the bundled one is
# built below and ships as a binary.
optdepends=('rust: compile user-written extension packages'
            'cargo: compile user-written extension packages')
# `cmake` is not part of base-devel, and aws-lc-sys (via reqwest/rustls)
# configures its C library with it. gcc, make and perl come from base-devel.
makedepends=('cargo' 'rust' 'cmake')
# makepkg's default CFLAGS carry `-flto`. aws-lc-sys compiles its C library with
# the environment's CFLAGS, and the Rust link uses rust-lld, which cannot read
# GCC's LTO objects: every C symbol in the archive comes out undefined. C LTO
# must stay off for this package.
options=('!lto')

# The source is the repository itself. It is a VCS source rather than a
# checksummed release tarball for one reason: the v$pkgver GitHub release does
# not exist yet, so a tarball URL would not be fetchable today. Releases are
# published on GitHub Releases; when v$pkgver is released, replace this block
# with the two commented lines — nothing else in the recipe changes:
#
#   source=("$pkgname-$pkgver.tar.gz::$url/archive/refs/tags/v$pkgver.tar.gz")
#   sha256sums=('…')            # run `makepkg -g` after the release is published
#
# A maintainer can also build a local checkout that is committed but not pushed
# with:
#
#   OWN_HARNESS_SOURCE_DIR=$PWD makepkg -Ccf
if [[ -n ${OWN_HARNESS_SOURCE_DIR:-} ]]; then
    source=("$pkgname::git+file://$OWN_HARNESS_SOURCE_DIR")
else
    source=("$pkgname::git+$url#branch=master")
fi
sha256sums=('SKIP')

build() {
    cd "$pkgname"
    # A private CARGO_HOME keeps the build reproducible and off the user's.
    export CARGO_HOME="$srcdir/cargo-home"
    # aws-lc-sys (through reqwest/rustls) autodetects a system AWS-LC and would
    # link the build host's shared library, adding an undeclared runtime
    # dependency. Build the bundled copy and link it statically.
    export AWS_LC_SYS_USE_SYSTEM=0
    # The compiler records source paths in panic locations; remap them so the
    # package does not embed the maintainer's build directory.
    export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$srcdir=/build"
    # The runtime, the Landlock launcher and the bundled extension are three
    # programs built from one workspace: one invocation, one dependency
    # resolution, one target directory.
    cargo build --release --locked \
        --bin own-harness \
        --bin own-harness-sandbox \
        --bin command-code
}

check() {
    cd "$pkgname"
    export CARGO_HOME="$srcdir/cargo-home"
    export AWS_LC_SYS_USE_SYSTEM=0
    export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$srcdir=/build"
    # The suite needs no API key: providers are scripted or served over wiremock.
    # It never touches the network beyond crates.io, and the Landlock tests skip
    # themselves on a kernel without the boundary.
    cargo test --workspace --locked
}

package() {
    cd "$pkgname"

    install -Dm755 "target/release/own-harness" "$pkgdir/usr/bin/own-harness"

    # The kernel boundary. It is a helper the runtime spawns, not a command a
    # user runs, so it is not in $PATH.
    install -Dm755 "target/release/own-harness-sandbox" \
        "$pkgdir/usr/lib/own-harness/own-harness-sandbox"

    # The SDK, as source: the contract and the protocol an extension speaks. A
    # package declares
    #     harness-api = { path = "sdk/harness-api" }
    #     harness-extension-protocol = { path = "sdk/harness-extension-protocol" }
    # and the host links the install directory into the build tree, so the same
    # manifest works for a system package (root-owned, read-only) and a user one.
    # Only the manifests and sources are installed: no target directory, no
    # examples, nothing that would make cargo write inside /usr/share.
    local crate sdk
    for crate in harness-api harness-extension-protocol; do
        sdk="$pkgdir/usr/share/own-harness/sdk/$crate"
        install -d "$sdk"
        install -Dm644 "crates/$crate/Cargo.toml" "$sdk/Cargo.toml"
        cp -a "crates/$crate/src" "$sdk/src"
    done

    # The bundled extension: manifest and prebuilt binary. Its sources stay in
    # the repository: a system package is not a development checkout, and a
    # Cargo.toml that references workspace members does not compile outside it.
    local destination="$pkgdir/usr/lib/own-harness/extensions/command-code"
    install -Dm644 "extensions/command-code-provider-no-official/manifest.toml" \
        "$destination/manifest.toml"
    install -Dm755 "target/release/command-code" "$destination/bin/command-code"

    install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
}
