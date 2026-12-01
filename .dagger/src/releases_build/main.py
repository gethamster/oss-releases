"""Build and verify the release service with a project-local Rust cache."""
import asyncio
import json
from typing import Annotated

import dagger
from dagger import DefaultPath, dag, function, object_type

RUST = "rust@sha256:620dbcd124499c59e2406d3741574b5c5838cf9eb9656f0c3a03948f79b02959"
UBUNTU = "ubuntu@sha256:076e7bf82319619f28dd0aa9c02ab34b055ad37100395b4f49a2ffba04fb5e11"
ARM_TARGET = "aarch64-unknown-linux-gnu"
TOOLCHAIN = "1.98.0"
# The cache volumes persist between builds of one project and branch (dagger.json
# declares the guard). Every cargo run holds scripts/cache-guard.sh's lock on the
# Cargo home, stamps the source newer than any cached output (Git checkouts carry
# a 1970 mtime, which would make cargo reuse the previous commit's crate) and
# keeps each volume under its bound. Targets are keyed by platform, toolchain and
# profile.
CACHE_LOCK = "/cargo-home/.cache-guard.lock"
CACHE_BOUNDS = ["--bound", "/cargo-home", "12", "--bound", "/target", "40"]


@object_type
class ReleasesBuild:
    def container(self, platform: str, source: dagger.Directory, variables: str) -> dagger.Container:
        if platform not in {"linux/amd64", "linux/arm64"}:
            raise ValueError("Use the native worker for macOS artifacts")
        values = json.loads(variables)
        host = dagger.Platform("linux/amd64")
        toolchain = dag.container(platform=host).from_(RUST)
        packages = "build-essential clang lsof ca-certificates git pkg-config libssl-dev"
        if platform == "linux/arm64":
            packages += " gcc-aarch64-linux-gnu g++-aarch64-linux-gnu libc6-dev-arm64-cross qemu-user"
        container = (
            dag.container(platform=host).from_(UBUNTU)
            .with_exec(["sh", "-ec", "apt-get update && apt-get install -y --no-install-recommends " + packages + " && rm -rf /var/lib/apt/lists/*"])
            .with_directory("/usr/local/rustup", toolchain.directory("/usr/local/rustup"))
            .with_directory("/usr/local/cargo", toolchain.directory("/usr/local/cargo"))
            .with_env_variable("PATH", "/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
            .with_env_variable("RUSTUP_HOME", "/usr/local/rustup")
            .with_env_variable("RUSTUP_TOOLCHAIN", TOOLCHAIN)
            # The Ubuntu base has no CARGO_HOME; without it Cargo downloads into
            # ~/.cargo and never uses the cache volume below. The toolchain stays
            # on PATH in /usr/local/cargo/bin.
            .with_env_variable("CARGO_HOME", "/cargo-home")
        )
        if platform == "linux/arm64":
            # Installed before the source is added so the layer stays cached.
            container = container.with_exec(["rustup", "target", "add", ARM_TARGET])
        container = (
            container
            # One volume holds the whole Cargo home, so Cargo's package-cache lock
            # (CARGO_HOME/.package-cache) is shared by every container that writes
            # the registry: concurrent sessions fetch and unpack one at a time.
            .with_mounted_cache("/cargo-home", dag.cache_volume("releases-cargo-home"))
            .with_mounted_cache("/target", dag.cache_volume(f"releases-target-{platform.replace('/', '-')}-{TOOLCHAIN}-release"))
            .with_env_variable("CARGO_TARGET_DIR", "/target")
            .with_env_variable("CARGO_PROFILE_DEV_DEBUG", "0")
            .with_env_variable("CARGO_INCREMENTAL", "1")
            .with_directory("/source", source, exclude=["target", ".git"])
            .with_workdir("/source")
        )
        if platform == "linux/arm64":
            container = (container
                         .with_env_variable("CARGO_BUILD_TARGET", ARM_TARGET)
                         .with_env_variable("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", "aarch64-linux-gnu-gcc")
                         .with_env_variable("CC_aarch64_unknown_linux_gnu", "aarch64-linux-gnu-gcc")
                         .with_env_variable("CXX_aarch64_unknown_linux_gnu", "aarch64-linux-gnu-g++")
                         .with_env_variable("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER", "qemu-aarch64 -L /usr/aarch64-linux-gnu"))
        for name, value in values.items():
            if name in {"CC", "CARGO_TARGET_DIR", "CARGO_HOME", "CARGO_BUILD_JOBS", "CARGO_INCREMENTAL", "PATH", "HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "CARGO_BUILD_TARGET", "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", "CC_aarch64_unknown_linux_gnu", "CXX_aarch64_unknown_linux_gnu", "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER"}:
                raise ValueError("Build variable conflicts with the recipe's execution settings")
            container = container.with_env_variable(name, value)
        return container

    @staticmethod
    def guarded(command: list[str], *fresh: str) -> list[str]:
        """COMMAND under the cache guard; each FRESH file must come from this run."""
        checks = [arg for path in fresh for arg in ("--fresh", path)]
        return ["sh", "scripts/cache-guard.sh", "--lock", CACHE_LOCK, *CACHE_BOUNDS, *checks, "--", *command]

    @function
    async def test(self, platform: str, source: Annotated[dagger.Directory, DefaultPath("/")], variables: str = "{}") -> str:
        command = ["cargo", "test", "--locked", "--release"]
        if platform == "linux/arm64":
            # Native ownership compares /proc/PID/exe with the verified application.
            # QEMU reports its own executable, so run that lifecycle test natively.
            # The halves use separate target volumes but share the Cargo home, so the
            # cache guard's lock on it runs them one after the other.
            native, target = await asyncio.gather(
                self.container("linux/amd64", source, variables).with_exec(self.guarded(command)).stdout(),
                self.container(platform, source, variables).with_exec(self.guarded(
                    command + ["--lib", "--bins", "--test", "atomic_git", "--test", "managed"]
                )).stdout(),
            )
            return native + target
        return await self.container(platform, source, variables).with_exec(self.guarded(command)).stdout()

    @function
    async def build(self, platform: str, source: Annotated[dagger.Directory, DefaultPath("/")], variables: str = "{}") -> dagger.Directory:
        binary = "/target/" + (ARM_TARGET + "/" if platform == "linux/arm64" else "") + "release/releases"
        compiled = (self.container(platform, source, variables)
                    .with_exec(self.guarded(["cargo", "build", "--locked", "--release", "--bin", "releases"], binary))
                    .with_exec([
                        "sh", "-ec", "mkdir -p /output /payload/bin && cp "
                        + binary + " /output/releases && cp LICENSE /output/LICENSE && cp /output/releases /payload/bin/releases"
                        + " && cp LICENSE /payload/LICENSE && tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner"
                        + " -cf /tmp/releases.tar -C /payload bin LICENSE && gzip -n -c /tmp/releases.tar > /output/releases-"
                        + platform.replace("/", "-") + ".tar.gz"
                    ]))
        await (dag.container(platform=dagger.Platform(platform)).from_(UBUNTU)
               .with_file("/usr/local/bin/releases", compiled.file("/output/releases"))
               .with_exec(["releases", "--help"]).sync())
        return compiled.directory("/output")
