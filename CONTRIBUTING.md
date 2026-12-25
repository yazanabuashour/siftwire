# Develop SiftWire

## Set up a checkout

Install ShellCheck separately and run `mise install` for the Rust toolchain
pinned in `rust-toolchain.toml`. Run commands from the repository root. The
[repository guide](AGENTS.md#code-and-architecture) states the interface boundaries.

## Exercise the runner without personal state

Use an explicit disposable database for checkout development. Even inspection
and archive reads can initialize storage; omitting `--db` can touch your installed
database. Source-built binaries are for development, not production agent tasks.

```bash
run_root="$(mktemp -d)"
mise exec -- cargo build --locked --bin siftwire
printf '%s\n' '{"action":"inspect_config"}' | target/debug/siftwire config --db "$run_root/siftwire.sqlite"
```

A fresh database has runtime defaults and no sources. Use the
[runner contract](docs/runner-contract.md) for requests, compatibility checks,
rejections, and retry rules. Remove the disposable directory when finished.

## Run checks

Run the full gate before handing off a change:

```bash
mise exec -- ./scripts/ci.sh
```

The gate checks Rust toolchain selection, formatting, lint, workspace tests,
shell scripts, the agent skill, and release installation. To run only the Rust
tests, use `mise exec -- cargo test --locked -p siftwire`.

## Prepare a contribution

Use repo-relative paths in committed docs and reports. Public contributions must
not depend on private infrastructure, credentials, or internal services.

When a change affects the public runner, skill, release, or security contract,
update the matching docs and release notes. Before tagging a release, run:

```bash
mise exec -- ./scripts/validate-release-docs.sh <tag>
```

Use GitHub issues and pull requests for tracked project work. Follow the
[maintainer guide](docs/maintainers.md) for repository administration and release
publication.
