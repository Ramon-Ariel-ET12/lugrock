# Maintainer: own-harness
#
# The application is a runtime: providers, tools, policies and interfaces are
# extension packages, not parts of the binary. So this package installs
#
#   /usr/bin/own-harness                        the runtime
#   /usr/share/own-harness/sdk/                 the contract and the protocol, for compiling
#   /usr/share/own-harness/extensions/<id>/     one directory per bundled extension
#
# and nothing else. In particular it never creates, modifies or assumes anything
# under /home: user configuration (~/.config/own-harness), user extension
# packages (~/.config/own-harness/extensions) and build caches
# (~/.cache/own-harness) belong to the user, are created by the application on
# first use, and survive both installing and removing this package.
#
# Bundled extensions ship **prebuilt**, so a normal install never compiles
# anything and needs no toolchain. `rust` is an optdepend: it is required only to
# compile a package the user writes.

pkgname=own-harness
pkgver=0.1.0
pkgrel=1
pkgdesc="Provider-agnostic agent harness whose providers are extension packages"
arch=('x86_64' 'aarch64')
url="https://github.com/ramon-bin/own-harness"
license=('MIT')
depends=('gcc-libs')
# Only needed to compile a user extension; the bundled one is built below.
optdepends=('rust: compile user-written extension packages'
            'cargo: compile user-written extension packages')
makedepends=('cargo' 'rust')
options=('!lto')

# Replace with the release tarball once there is one; a git checkout is what the
# repository provides today.
source=("$pkgname::git+$url#tag=v$pkgver")
sha256sums=('SKIP')

prepare() {
    cd "$pkgname"
    # A private CARGO_HOME keeps the build reproducible and off the user's.
    export CARGO_HOME="${srcdir}/cargo-home"
}

build() {
    cd "$pkgname"
    export CARGO_HOME="${srcdir}/cargo-home"
    cargo build --release --locked --bin own-harness
    # The bundled extension, built from the same tree into its own target
    # directory: it is a program, not a library this binary links.
    cargo build --release --locked \
        --bin command-code \
        --target-dir "${srcdir}/target-extensions"
}

package() {
    cd "$pkgname"

    install -Dm755 "target/release/own-harness" "$pkgdir/usr/bin/own-harness"

    # The SDK, as source: the contract and the protocol an extension speaks. A
    # package declares
    #     harness-api = { path = "sdk/harness-api" }
    #     harness-extension-protocol = { path = "sdk/harness-extension-protocol" }
    # and the host links the install directory into the build tree, so the same
    # manifest works for a system package (root-owned, read-only) and a user one.
    install -d "$pkgdir/usr/share/own-harness/sdk"
    cp -a "crates/harness-api" "$pkgdir/usr/share/own-harness/sdk/harness-api"
    cp -a "crates/harness-extension-protocol" \
        "$pkgdir/usr/share/own-harness/sdk/harness-extension-protocol"

    # The bundled extension: manifest and prebuilt binary. Its sources stay in
    # the repository: a system package is not a development checkout, and a
    # Cargo.toml that references workspace members does not compile outside it.
    local destination="$pkgdir/usr/share/own-harness/extensions/command-code"
    install -d "$destination/bin"
    install -Dm644 "extensions/command-code-provider-no-official/manifest.toml" \
        "$destination/manifest.toml"
    install -Dm755 "${srcdir}/target-extensions/release/command-code" \
        "$destination/bin/command-code"

    install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
}
