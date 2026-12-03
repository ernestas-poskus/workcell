//! Open flags the crate needs, spelled without `libc` (the crate forbids `unsafe`).
//!
//! A target whose values are not listed here gets zero: the open is then a plain open, and the
//! checks made on the opened handle (regular file, owner-only mode) still apply.

/// The BSD family, including macOS.
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
mod flags {
    pub(crate) const O_NONBLOCK: i32 = 0x0004;
    pub(crate) const O_NOFOLLOW: i32 = 0x0100;
}

/// Linux on the asm-generic layout (x86, RISC-V, LoongArch, s390x).
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "riscv32",
        target_arch = "riscv64",
        target_arch = "loongarch64",
        target_arch = "s390x"
    )
))]
mod flags {
    pub(crate) const O_NONBLOCK: i32 = 0o4000;
    pub(crate) const O_NOFOLLOW: i32 = 0o400000;
}

/// Linux on ARM and PowerPC, where `O_NOFOLLOW` has its own value.
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "powerpc",
        target_arch = "powerpc64"
    )
))]
mod flags {
    pub(crate) const O_NONBLOCK: i32 = 0o4000;
    pub(crate) const O_NOFOLLOW: i32 = 0o100000;
}

/// Anything else: no extra flags.
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "riscv32",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x",
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    )
)))]
mod flags {
    pub(crate) const O_NONBLOCK: i32 = 0;
    pub(crate) const O_NOFOLLOW: i32 = 0;
}

#[cfg_attr(not(unix), allow(unused_imports))]
pub(crate) use flags::{O_NOFOLLOW, O_NONBLOCK};
