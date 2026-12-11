# Build environment for the hub: big-endian MIPS32, static musl (SPEC.md phase 3).
# Nothing here ends up on the hub except the one binary this environment builds.
# gcc and libc6-dev are for build scripts and proc macros, which run on the build machine.
FROM debian:trixie-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl xz-utils file gcc libc6-dev && rm -rf /var/lib/apt/lists/*

# Bootlin's musl toolchain for MIPS32 (soft float, like the hub's AR9330). Harmony-NG's own
# build uses the uClibc variant of the same toolchains.
ARG BOOTLIN=mips32--musl--stable-2025.08-1
ARG BOOTLIN_SHA256=35b434d3ae1a46065d9e37de56b71bcf0e72bcda652f96d185e51dbea7ef045c
RUN curl -fsSL -o /tmp/tc.tar.xz \
        "https://toolchains.bootlin.com/downloads/releases/toolchains/mips32/tarballs/${BOOTLIN}.tar.xz" \
    && echo "${BOOTLIN_SHA256}  /tmp/tc.tar.xz" | sha256sum -c - \
    && mkdir -p /opt && tar -xJf /tmp/tc.tar.xz -C /opt && mv "/opt/${BOOTLIN}" /opt/toolchain \
    && rm /tmp/tc.tar.xz && /opt/toolchain/relocate-sdk.sh

# The target is tier 3: no prebuilt standard library, so nightly builds it from source.
ARG NIGHTLY=nightly-2026-12-01
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:/opt/toolchain/bin:$PATH
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal \
        --default-toolchain "${NIGHTLY}" --component rust-src

# A static Rust program links `-lunwind`; with GCC that library is libgcc_eh.
RUN cd /opt/toolchain/lib/gcc/mips-buildroot-linux-musl/* && ln -s libgcc_eh.a libunwind.a

ENV CC_mips_hub_linux_musl=mips-buildroot-linux-musl-gcc \
    AR_mips_hub_linux_musl=mips-buildroot-linux-musl-ar \
    CARGO_TARGET_DIR=/target

# The target is described in mips-hub-linux-musl.json beside this file: Rust's own
# mips-unknown-linux-musl is soft-float, but the hub's userland and this toolchain's C
# library use the hard-float ABI (the kernel emulates the missing FPU).
WORKDIR /src
CMD ["cargo", "build", "--profile", "hub", \
     "--target", "build/mips/mips-hub-linux-musl.json", \
     "-Zbuild-std=std,panic_abort", "-Zbuild-std-features=optimize_for_size", \
     "-Zjson-target-spec"]
