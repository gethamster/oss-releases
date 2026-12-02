# Contributing to Releases

Thanks for your interest in Releases. Bug reports, fixes, documentation and
ideas are all welcome. This guide covers the development setup, the checks to
run and how to send a change.

Before you start on something large, open an [issue](https://github.com/gethamster/oss-releases/issues)
so we can agree on the approach first. For a small fix, send the change directly.

## Development setup

You need Rust 1.98 or newer with `rustfmt` and `clippy`, and Git. No cloud
account is needed: the tests use temporary bare Git repositories and mocked
Docker, Cloud Run and object storage.

```sh
git clone https://github.com/gethamster/oss-releases.git
cd oss-releases
cargo build --locked
```

The [README](README.md#run-it-locally) shows how to run the service locally, and
the [reference](docs/reference.md) documents every API and setting.

## Checks

Run these before you send a change:

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

During development, `cargo test --locked --test <name>` runs one test file from
`tests/`. Live Cloud Run, image publication and full-installation checks need
infrastructure the test suite does not have; say in your pull request which of
those you could not run.

## Making a change

1. Fork the repository and create a branch from `main`.
2. Make the change. Keep it focused: one problem per pull request. Update
   `docs/reference.md` when an API, setting or limit changes.
3. Run the checks above.
4. Open a pull request and fill in the template: what changes, why, and how you
   checked it.

Keep the promotion protocol intact: a release deploys only what was validated
and accepted, `main` moves only from the head it expects, and an uncertain
promotion is reconciled, never replayed as a new one. Signing keys, credentials
and runtime databases never go into Git.

Commit messages follow [Conventional Commits](https://www.conventionalcommits.org):
`fix: …`, `feat: …`, `docs: …`, `refactor: …`, `test: …`, `chore: …`.

You are welcome to use a coding agent. `AGENTS.md` holds the instructions our own
agents follow; some of it describes the maintainers' workflow and does not apply
to outside contributors. You are responsible for every line you submit, and you
must be able to explain it.

## Contributor License Agreement

Before we can merge your first pull request, you sign our
[Contributor License Agreement](CLA.md) (CLA). The agreement is based on the Apache
Individual Contributor License Agreement. You keep the copyright in your work,
and you grant Wheel Go Fast, Inc. ("Hamster") a licence to use it, including
the right to relicense it. To sign on behalf of a company, contact max@tryhamster.com.

To sign, open your pull request. The CLA check adds a comment to it. Reply on the
pull request with this exact sentence:

```text
I have read the CLA Document and I hereby sign the CLA
```

The check records your signature and passes. Your signature covers all your
contributions to Hamster's repositories, but each repository keeps its own record,
so the check asks once in each repository you contribute to. The check looks at
the GitHub account of every commit author, so commit with an email address that is
linked to your GitHub account. If the check does not update, comment `recheck`.

## Reporting bugs and security problems

Open bugs and feature requests as [GitHub issues](https://github.com/gethamster/oss-releases/issues),
using the templates. Report security problems privately, as
[SECURITY.md](SECURITY.md) explains; never in a public issue.

## Code of Conduct

Everyone taking part follows our [Code of Conduct](CODE_OF_CONDUCT.md).
