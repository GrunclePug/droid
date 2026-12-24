include config.mk

.PHONY: all build run test fmt fmt-check lint vuln ci clean sweep install uninstall

all: build

sweep:
	@if [ -d target ]; then \
		bytes=$$(du -sb target | cut -f1); \
		limit=$$(( $(TARGET_MAX) * 1024 * 1024 * 1024 )); \
		if [ "$$bytes" -gt "$$limit" ]; then \
			$(CARGO) clean --workspace; \
			if [ -d target ]; then \
				bytes=$$(du -sb target | cut -f1); \
				if [ "$$bytes" -gt "$$limit" ]; then \
					$(CARGO) clean; \
				fi; \
			fi; \
		fi; \
	fi

build: sweep
	$(CARGO) build --release --locked

run: sweep
	$(CARGO) run -- $(ARGS)

test: sweep
	$(CARGO) test --workspace --all-targets --locked
	$(CARGO) test --workspace --doc --locked

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all --check

lint: sweep
	$(CARGO) clippy --workspace --all-targets --locked -- -D warnings

vuln:
	$(CARGO) audit

ci: fmt-check lint test vuln

clean:
	$(CARGO) clean

install:
	$(INSTALL) -Dm755 target/release/$(APP) "$(DESTDIR)$(PREFIX)/bin/$(APP)"

uninstall:
	rm -f "$(DESTDIR)$(PREFIX)/bin/$(APP)"
