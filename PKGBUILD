# Maintainer: Joseph Woodruff <sectoidman@a7m2.me>
pkgname=msiflash
pkgver=0.3.0
pkgrel=1
pkgdesc="Linux firmware tool for the MSI MPG 272UX OLED (RTD2739 scaler, VL817/VL103R Share-SPI, NUC1261 MCU)"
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
}

check() {
    export RUSTUP_TOOLCHAIN=stable
    export CARGO_TARGET_DIR="${srcdir}/target"
    cargo test --frozen --manifest-path "${startdir}/Cargo.toml"
}

package() {
    install -Dm755 "${srcdir}/target/${CARCH}-unknown-linux-gnu/release/${pkgname}" \
        "${pkgdir}/usr/bin/${pkgname}"
    install -Dm644 "${startdir}/udev/72-msi-mpg272ux.rules" \
        "${pkgdir}/usr/lib/udev/rules.d/72-msi-mpg272ux.rules"
    install -Dm644 "${startdir}/README.md" \
        "${pkgdir}/usr/share/doc/${pkgname}/README.md"
}
