# Silver microkernel — thin wrappers around the Cargo build and kernel scripts.
#
# The distribution (WerewolfOS) owns board placement and image assembly; this
# Makefile only builds and tests the kernel tree itself.

TARGET  ?= aarch64-unknown-none
PROFILE ?= release
FEATURES ?= no_std

.PHONY: all kernel test host-test kernel-test image clean

all: kernel

kernel:
	scripts/build.sh kernel $(PROFILE)

test: host-test kernel-test

host-test:
	cargo test --lib

kernel-test:
	cargo build --$(PROFILE) --target $(TARGET) \
		--no-default-features --features $(FEATURES)

image:
	python3 scripts/make_image.py \
		--dram-base 0x40000000 \
		--elf target/$(TARGET)/$(PROFILE)/silver_microkernel \
		--out silver.img

clean:
	cargo clean
	rm -rf target
