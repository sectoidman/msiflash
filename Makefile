UNAME_S := $(shell uname -s)
PREFIX  ?= /usr/local
UDEVDIR ?= /etc/udev/rules.d
RULE     = udev/72-msi-mpg272ux.rules

ifeq ($(UNAME_S),Linux)
TARGET  ?= x86_64-unknown-linux-gnu
BIN      = target/$(TARGET)/release/msiflash
BUILD_CMD = RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target $(TARGET)
else
BIN      = target/release/msiflash
BUILD_CMD = cargo build --release
endif

.PHONY: all build test preview install uninstall clean

all: build

build:
	$(BUILD_CMD)

test:
	cargo test
	cargo clippy --all-targets -- -D warnings

preview:
	cargo run --example ui_preview

install:
	@test -x "$(BIN)" || { echo "error: $(BIN) not built — run 'make' first" >&2; exit 1; }
	install -d "$(DESTDIR)$(PREFIX)/bin"
	install -m755 "$(BIN)" "$(DESTDIR)$(PREFIX)/bin/msiflash"
ifeq ($(UNAME_S),Linux)
	install -Dm644 "$(RULE)" "$(DESTDIR)$(UDEVDIR)/72-msi-mpg272ux.rules"
	@if [ -z "$(DESTDIR)" ] && command -v udevadm >/dev/null 2>&1; then \
		udevadm control --reload-rules && udevadm trigger; \
	fi
endif

uninstall:
	rm -f "$(DESTDIR)$(PREFIX)/bin/msiflash"
ifeq ($(UNAME_S),Linux)
	rm -f "$(DESTDIR)$(UDEVDIR)/72-msi-mpg272ux.rules"
	@if [ -z "$(DESTDIR)" ] && command -v udevadm >/dev/null 2>&1; then \
		udevadm control --reload-rules && udevadm trigger; \
	fi
endif

clean:
	cargo clean
