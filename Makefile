# make                    build the release binary (as yourself)
# sudo make install       install it and restart the service if it is running
#
# TARGET=aarch64-unknown-linux-musl   build / install a cross-compiled binary
# PREFIX, BINDIR, DESTDIR             the usual install locations (DESTDIR skips the restart)
# make deploy             cross-build for the router (profile 'deploy': faster build, bigger binary), copy it to HOST:BINDIR and restart the service
#                         (HOST is an ssh host, default bananapi4; needs sudo without a password there)

NAME    = rpi4pro-cockpit
SERVICE = $(NAME).service
CARGO  ?= cargo
TARGET ?=
PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin
BIN     = target/$(if $(TARGET),$(TARGET)/)release/$(NAME)

all: build

build:
	$(CARGO) build --release $(if $(TARGET),--target $(TARGET))

# A running binary cannot be overwritten ("Text file busy"): write a new file beside it and rename
# it over the old one. The running service keeps the old file until it is restarted.
install:
	@test -f $(BIN) || { echo "$(BIN) not found: run make first (as yourself, not as root)"; exit 1; }
	install -d $(DESTDIR)$(BINDIR)
	install -m 755 $(BIN) $(DESTDIR)$(BINDIR)/.$(NAME).new
	mv -f $(DESTDIR)$(BINDIR)/.$(NAME).new $(DESTDIR)$(BINDIR)/$(NAME)
	@if [ -z "$(DESTDIR)" ] && systemctl is-active --quiet $(SERVICE) 2>/dev/null; then \
		echo "systemctl restart $(SERVICE)"; systemctl restart $(SERVICE); fi

HOST          ?= bananapi4
DEPLOY_TARGET ?= aarch64-unknown-linux-musl
DEPLOY_BIN     = target/$(DEPLOY_TARGET)/deploy/$(NAME)

deploy:
	CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=$${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER:-aarch64-linux-gnu-gcc} \
		$(CARGO) build --profile deploy --target $(DEPLOY_TARGET)
	scp $(DEPLOY_BIN) $(HOST):/tmp/.$(NAME).new
	ssh $(HOST) 'sudo install -m 755 /tmp/.$(NAME).new $(BINDIR)/.$(NAME).new && rm -f /tmp/.$(NAME).new \
		&& sudo mv -f $(BINDIR)/.$(NAME).new $(BINDIR)/$(NAME) \
		&& sudo systemctl restart $(SERVICE) && systemctl is-active $(SERVICE)'

.PHONY: all build install deploy
