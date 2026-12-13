BINARY_NAME := eth-monitor
PREFIX      := /usr/local/bin
SYSTEMD_DIR := /etc/systemd/system
SERVICE     := $(BINARY_NAME).service
MUSL_TARGET := x86_64-unknown-linux-musl

# Override with TARGET=x86_64-unknown-linux-musl (or use build-static / install-static)
TARGET ?=
ifdef TARGET
	CARGO_TARGET_FLAG := --target $(TARGET)
	BIN_PATH          := target/$(TARGET)/release/$(BINARY_NAME)
else
	CARGO_TARGET_FLAG :=
	BIN_PATH          := target/release/$(BINARY_NAME)
endif

.PHONY: all test build build-static install install-static uninstall clean

all: build

test:
	cargo test

build:
	cargo build --release $(CARGO_TARGET_FLAG)

build-static:
	$(MAKE) build TARGET=$(MUSL_TARGET)

install: build
	sudo install -m 0755 $(BIN_PATH) $(PREFIX)/$(BINARY_NAME)
	-sudo restorecon -v $(PREFIX)/$(BINARY_NAME)
	sudo install -m 0644 $(SERVICE) $(SYSTEMD_DIR)/$(SERVICE)
	-sudo restorecon -v $(SYSTEMD_DIR)/$(SERVICE)
	sudo systemctl daemon-reload
	sudo systemctl enable --now $(SERVICE)

install-static:
	$(MAKE) install TARGET=$(MUSL_TARGET)

uninstall:
	-sudo systemctl disable --now $(SERVICE)
	sudo rm -f $(SYSTEMD_DIR)/$(SERVICE) $(PREFIX)/$(BINARY_NAME)
	sudo systemctl daemon-reload

clean:
	cargo clean
