# Repository guide

## Code and architecture

- Agents and other consumers use only the installed `siftwire config` and
  `siftwire brief` JSON processes. Keep the Rust modules private, and update the
  [runner contract](docs/runner-contract.md) and
  [agent skill](skills/siftwire/SKILL.md) with any protocol change.
- Follow the [AgentOps Surface Policy](docs/architecture/agentops-surface-policy.md)
  for architecture, evaluation, promotion, and deferred-capability decisions,
  including new actions, source kinds, or skill guidance.

## Working contracts

- Point every checkout run at a disposable database (`--db` or
  `SIFTWIRE_DATABASE_PATH`); even inspection can create or migrate the installed
  one.
- This repository is public: commit no operator configuration, state, private
  data, or machine-absolute paths.
- Work on the current branch unless asked to create or switch.
- Run `mise exec -- ./scripts/ci.sh`, plus the minimum-Rust check and
  `cargo audit` (see [workflows](.github/workflows)) when dependencies or Rust
  syntax/APIs change.
