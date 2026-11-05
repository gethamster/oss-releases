"""Build and verify the release service with a project-local Rust cache."""
import json
from typing import Annotated

import dagger
from dagger import DefaultPath, dag, function, object_type

RUST = "rust@sha256:82150a52ec202c1b14d7817e14516c392bb7f5cfebd88f1ed531cb37ebd39922"


@object_type
class ReleasesBuild:
    def container(self, platform: str, source: dagger.Directory, variables: str) -> dagger.Container:
        values = json.loads(variables)
        container = (
            dag.container(platform=dagger.Platform(platform))
            .from_(RUST)
            .with_exec(["sh", "-ec", "apt-get update && apt-get install -y --no-install-recommends lsof && rm -rf /var/lib/apt/lists/*"])
            .with_mounted_cache("/usr/local/cargo/registry", dag.cache_volume("releases-cargo-registry"))
            .with_mounted_cache("/usr/local/cargo/git", dag.cache_volume("releases-cargo-git"))
            .with_mounted_cache("/target", dag.cache_volume("releases-target-" + platform.replace("/", "-")))
            .with_env_variable("CARGO_TARGET_DIR", "/target")
            .with_env_variable("CARGO_BUILD_JOBS", "2")
            .with_env_variable("CARGO_PROFILE_DEV_DEBUG", "0")
            .with_env_variable("CARGO_INCREMENTAL", "0")
            .with_directory("/source", source, exclude=["target", ".git"])
            .with_workdir("/source")
        )
        for name, value in values.items():
            if name in {"CARGO_TARGET_DIR", "CARGO_HOME", "CARGO_BUILD_JOBS", "CARGO_INCREMENTAL", "PATH", "HOME"}:
                raise ValueError("Build variable conflicts with the recipe's execution settings")
            container = container.with_env_variable(name, value)
        return container

    @function
    async def test(self, platform: str, source: Annotated[dagger.Directory, DefaultPath("/")], variables: str = "{}") -> str:
        return await self.container(platform, source, variables).with_exec(["cargo", "test", "--locked", "--release"]).stdout()

    @function
    def build(self, platform: str, source: Annotated[dagger.Directory, DefaultPath("/")], variables: str = "{}") -> dagger.Directory:
        compiled = self.container(platform, source, variables).with_exec([
            "sh", "-ec", "cargo build --locked --release --bin releases && mkdir -p /output && cp /target/release/releases /output/releases && cp LICENSE /output/LICENSE"
        ])
        return compiled.directory("/output")
