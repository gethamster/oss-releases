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
        return await self.container(platform, source, variables).with_exec(["cargo", "test", "--locked"]).stdout()

    @function
    def build(self, platform: str, source: Annotated[dagger.Directory, DefaultPath("/")], variables: str = "{}") -> dagger.Directory:
        compiled = self.container(platform, source, variables).with_exec([
            "sh", "-ec", "cargo build --locked && mkdir -p /output && cp /target/debug/releases /output/releases"
        ])
        return compiled.directory("/output")

    def secret_container(self, platform: str, source: dagger.Directory, variables: str,
                         build_token: dagger.Secret, secret_versions: str) -> dagger.Container:
        # Public version identities invalidate only work that depends on the secret.
        # The token is mounted for its consuming commands, never put in an ordinary env.
        return (self.container(platform, source, variables)
                .with_env_variable("RELEASE_SECRET_VERSIONS", secret_versions)
                .with_mounted_secret("/run/secrets/build-token", build_token)
                .with_exec(["sh", "-ec", "test -s /run/secrets/build-token && printf 'Build credential accepted\\n'"]))

    @function
    async def test_with_secret(self, platform: str, build_token: dagger.Secret,
                               secret_versions: str, source: Annotated[dagger.Directory, DefaultPath("/")],
                               variables: str = "{}") -> str:
        return await self.secret_container(platform, source, variables, build_token, secret_versions).with_exec(["cargo", "test", "--locked"]).stdout()

    @function
    def build_with_secret(self, platform: str, build_token: dagger.Secret,
                          secret_versions: str, source: Annotated[dagger.Directory, DefaultPath("/")],
                          variables: str = "{}") -> dagger.Directory:
        compiled = self.secret_container(platform, source, variables, build_token, secret_versions).with_exec([
            "sh", "-ec", "cargo build --locked && mkdir -p /output && cp /target/debug/releases /output/releases"
        ])
        return compiled.directory("/output")

    @function
    async def publish_fixture(self, platform: str, artifacts: dagger.Directory, execution: str,
                              variables: str, access_key_id: dagger.Secret, secret_access_key: dagger.Secret,
                              phase_token: dagger.Secret, secret_versions: str) -> str:
        from .release_fixture import run
        return await run("publication", platform, artifacts, execution, variables,
                         access_key_id, secret_access_key, phase_token, secret_versions)

    @function
    async def deploy_fixture(self, platform: str, artifacts: dagger.Directory, execution: str,
                             variables: str, access_key_id: dagger.Secret, secret_access_key: dagger.Secret,
                             phase_token: dagger.Secret, secret_versions: str) -> str:
        from .release_fixture import run
        return await run("deployment", platform, artifacts, execution, variables,
                         access_key_id, secret_access_key, phase_token, secret_versions)
