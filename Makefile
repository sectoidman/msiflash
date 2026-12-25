PREFIX  ?= /usr/local
UDEVDIR ?= /etc/udev/rules.d
TARGET  ?= x86_64-unknown-linux-gnu
BIN      = target/$(TARGET)/release/msiflash
RULE     = udev/72-msi-mpg272ux.rules

.PHONY: all build test preview install uninstall clean

all: build

build:
	RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target $(TARGET)

test:
	cargo test
	cargo clippy --all-targets -- -D warnings

preview:
	cargo run --example ui_preview

install:
	@test -x "$(BIN)" || { echo "error: $(BIN) not built — run 'make' first" >&2; exit 1; }
	install -Dm755 "$(BIN)" "$(DESTDIR)$(PREFIX)/bin/msiflash"
	install -Dm644 "$(RULE)" "$(DESTDIR)$(UDEVDIR)/72-msi-mpg272ux.rules"
	@if [ -z "$(DESTDIR)" ] && command -v udevadm >/dev/null 2>&1; then \
		udevadm control --reload-rules && udevadm trigger; \
	fi

uninstall:
	rm -f "$(DESTDIR)$(PREFIX)/bin/msiflash" "$(DESTDIR)$(UDEVDIR)/72-msi-mpg272ux.rules"
	@if [ -z "$(DESTDIR)" ] && command -v udevadm >/dev/null 2>&1; then \
		udevadm control --reload-rules && udevadm trigger; \
	fi

clean:
	cargo clean
