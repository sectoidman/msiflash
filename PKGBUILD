# Maintainer: Joseph Woodruff <sectoidman@a7m2.me>
pkgname=msiflash
pkgver=0.4.0
pkgrel=1
pkgdesc="Linux firmware tool for MSI MPG QD-OLED monitors (MPG 272URX; MPG 322URX EXPERIMENTAL)"
arch=('x86_64')
license=('GPL-3.0-or-later')
depends=()
makedepends=('cargo')
options=('!lto')

# Builds from the local checkout; replace with a release tarball/git URL when publishing to AUR.
prepare() {
    export RUSTUP_TOOLCHAIN=stable
    cargo fetch --locked --target "${CARCH}-unknown-linux-gnu" \
        --manifest-path "${startdir}/Cargo.toml"
}

build() {
    export RUSTUP_TOOLCHAIN=stable
    export CARGO_TARGET_DIR="${srcdir}/target"
    RUSTFLAGS="-C target-feature=+crt-static" \
        cargo build --frozen --release --target "${CARCH}-unknown-linux-gnu" \
        --manifest-path "${startdir}/Cargo.toml"
    cargo run --frozen --quiet --example gen_completions \
        --manifest-path "${startdir}/Cargo.toml" -- "${srcdir}/completions"
}

check() {
    export RUSTUP_TOOLCHAIN=stable
    export CARGO_TARGET_DIR="${srcdir}/target"
    cargo test --frozen --manifest-path "${startdir}/Cargo.toml"
}

package() {
    install -Dm755 "${srcdir}/target/${CARCH}-unknown-linux-gnu/release/${pkgname}" \
        "${pkgdir}/usr/bin/${pkgname}"
    install -Dm644 "${srcdir}/completions/msiflash.bash" \
        "${pkgdir}/usr/share/bash-completion/completions/${pkgname}"
    install -Dm644 "${srcdir}/completions/_msiflash" \
        "${pkgdir}/usr/share/zsh/site-functions/_${pkgname}"
    install -Dm644 "${srcdir}/completions/msiflash.fish" \
        "${pkgdir}/usr/share/fish/vendor_completions.d/${pkgname}.fish"
    install -Dm644 "${startdir}/udev/72-msi-mpg272ux.rules" \
        "${pkgdir}/usr/lib/udev/rules.d/72-msi-mpg272ux.rules"
    install -Dm644 "${startdir}/README.md" \
        "${pkgdir}/usr/share/doc/${pkgname}/README.md"
}
