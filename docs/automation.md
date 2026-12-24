# Operate the automation

`siftwire automation` runs one scheduled brief end to end: collect, select with
an agent, prepare, send through Mailgate, and confirm. The launcher and selector prompt
ship inside the binary, so they change only with a release. This guide covers
operation and recovery on the host that runs it. The
[runner contract](runner-contract.md) defines the actions the launcher calls.

The host owns the schedule, the service unit, and its environment, the Mailgate
profile, and failure notifications. SiftWire does not install any of them.

## Requirements

`siftwire automation` runs collection and delivery preparation and confirmation
directly in-process. It needs `agent-run` and `mailgate` on
`PATH`, and a Mailgate profile named `siftwire`. These checks run before any
durable attempt starts.

The launcher runs `agent-run "<prompt>"`. The host's `agent-run` command
chooses the agent harness and model and must let the agent write the attempt
file without permission prompts. The plain-text prompt names the instruction, input, and per-attempt output paths. Selection
requires a successful child exit and a result file that passes SiftWire's
selection validator; stdout and stderr are human diagnostics only. Use a
[replay](#replay-selection) to check selection after a harness upgrade.

## Find durable state

| Item                         | Location                                                                 |
| ---------------------------- | ------------------------------------------------------------------------ |
| Database                     | `SIFTWIRE_DATABASE_PATH`, or the [default](runner-contract.md#storage-selection) |
| State root                   | `${XDG_STATE_HOME:-$HOME/.local/state}/automations/siftwire`          |
| Runs, outbox, and journals   | `runs/`, `outbox/`, `active-job.json`, and `run-brief-*` in the state root |
| Installed prompt, per release | `${XDG_DATA_HOME:-$HOME/.local/share}/siftwire/automation/VERSION/`      |

Keep the database and state root across upgrades. They hold delivery history,
the outbox, and recovery records.

## Override the launcher

Each variable below is optional.

| Variable                                  | Effect                                      |
| ----------------------------------------- | ------------------------------------------- |
| `SIFTWIRE_STATE_DIR`, `SIFTWIRE_RUN_ROOT` | Move the state root or the run directories. |
| `MAILGATE_BIN`                            | Change the email transport command.         |

The agent runs from the embedded prompt's private directory. Do not load the full SiftWire skill into selection; ordinary
research skills stay available.

The embedded prompt holds the selection contract and general editorial rules.
Your interests are configuration: store them with `set_brief_options`
`reader_priorities`, and the selector receives them with each run's candidates.

The automation runner strips Resend credentials from child processes
(`agent-run` and `mailgate`). Mailgate loads the Resend key in its own process.

## Understand what can retry

- **Collection:** source markers, fetch evidence, warnings, and the brief commit in
  one database transaction, so a run that stops earlier changes nothing and the
  next run collects again. `run-brief-result.json` and `run-brief-attempt.json`,
  which names the run ID, bracket that commit. The next run resumes the saved
  result if the run committed, and otherwise clears the attempt. Only an attempt
  without a run ID, written by v0.17.0 or earlier, can still need manual
  reconciliation.
- **Selection:** No candidates or zero optional capacity skips the agent and records an
  empty selection with its reason. `active-job.json` saves the brief and later the chosen indexes,
  so the next run resumes without collecting. An invalid selection retries up to
  three times in one run, retaining every raw attempt file. A nonzero child exit
  blocks delivery without a retry, even if it wrote a valid selection.
- **Delivery:** a pending outbox record holds the immutable bodies and one
  `siftwire-v2-` idempotency key. Each run retries pending records first. A
  failed or expired record stays pending and makes the run exit nonzero, but the
  run still collects and delivers a new brief, then retries the record once more.
  If only an earlier record failed, the run [exits 69](#read-the-exit-status).
  Its stories enter delivery history only once confirmed, so a newer brief can
  repeat them. Accepted email is never resent.
  Attempt counts are diagnostics, not a retry budget.

Unsupported or malformed records stop the run and stay unchanged. The launcher
never resets counters, rewrites keys, or imports old state. Outbox records are
written through `outbox/tmp/`, so a crash cannot leave a partial record in
`outbox/pending/`. A run moves any `.tmp.*` file that an earlier release left
there to `outbox/tmp/`.

## Read the exit status

| Status | Meaning | Rerun |
| ------ | ------- | ----- |
| 0      | The brief was delivered, or there was nothing to send | |
| 1      | The run failed; its saved progress resumes | Safe |
| 64     | Unknown arguments | No |
| 69     | The brief was delivered, but an earlier outbox record is still undelivered | Collects and selects again; wait for the next scheduled run |
| 70     | Durable state is unsupported or malformed | No; reconcile it first |
| 75     | Another run holds the lock | Safe |
| 127    | `agent-run` or `mailgate` is missing | After installing it |

With systemd, list both statuses that a restart cannot fix:
`RestartPreventExitStatus=69 70`. The unit still fails, so monitoring reports it.

## Inspect a run

Scheduled runs keep a private directory under `runs/` on success and failure.
After a clean scheduled completion, the launcher prunes older `run.*`
directories beyond the most recent 60 runs. The launcher prints the current run
path as `retained evidence`.

| File                                                | Contents                                     |
| --------------------------------------------------- | -------------------------------------------- |
| `brief.json`, `siftwire-render.md`                  | Full normalized brief and the prompt used    |
| `selector-input.json`                               | Editorial projection given to the selector             |
| `selection.json`, `selection-receipt.json`          | Chosen indexes and the sanitized receipt     |
| `selection.N.json`, `selector.N.log`, `selector.N.stderr` | Raw evidence for each selection attempt      |
| `prepared.json`, `delivery-KEY.json`, `delivery-KEY.stderr` | Delivery plan and confirmation       |

The projection keeps candidate order and membership, and it adds each candidate's
`candidate_index`. It drops identifier aliases, fetch statistics, paths, and
transport bodies. The host binds selected indexes to URLs in the full brief.

Optional items share the allowance across all delivery sections. Required items
and sports remain outside it. Prepared bodies separate each populated category;
empty categories do not add headings.

Selector stderr diagnostics warn without blocking delivery. `selection-receipt.json` stays
local and holds counts and identifiers, not story content. Recording errors and
`empty_selection_with_candidates` warn too; there is no minimum story floor.

## Replay selection

Replay runs selection against a saved brief without collecting or delivering:

```bash
siftwire automation --replay [--prompt PROMPT_FILE] BRIEF_JSON NEW_OUTPUT_DIRECTORY
```

Use a run's `brief.json`, not its projection. The output directory must not
exist. Only the selection JSON goes to stdout. To replay unreleased launcher or
prompt changes, use a checkout build such as `target/release/siftwire`.

Replay never invokes the SiftWire runner or Mailgate, and it
creates no state. It uses the current prompt, model, and agent tools, so it cannot
recreate a past judgment. Agent tools stay available: replay avoids delivery, but it
is not a sandbox.

## Upgrade

Install the runner and skill from one release, and update process consumers with
them.

1. Stop the timer and the service, then prove that no durable work remains:

   ```bash
   set -euo pipefail
   systemctl --user stop siftwire.timer siftwire.service

   state_root="${XDG_STATE_HOME:-$HOME/.local/state}/automations/siftwire"
   test ! -e "$state_root/active-job.json" && test ! -L "$state_root/active-job.json"
   test ! -e "$state_root/run-brief-attempt.json" && test ! -L "$state_root/run-brief-attempt.json"
   pending="$state_root/outbox/pending"
   test ! -L "$pending"
   if test -e "$pending"; then
     test -d "$pending"
     test -z "$(find "$pending" -mindepth 1 -maxdepth 1 -print -quit)"
   fi
   ```

   If a check fails, finish or reconcile that state first. Before replacing the
   runner, preserve a consistent database backup and the installed runner and
   skill. Schema-changing upgrades require that backup for rollback; an older
   runner cannot open a newer schema.

2. Verify and install the runner at the path the unit uses:

   ```bash
   tag="$(gh release view --repo yazanabuashour/siftwire --json tagName --jq .tagName)"
   tmp="$(mktemp -d)"
   trap 'rm -rf "$tmp"' EXIT
   gh release download "$tag" --repo yazanabuashour/siftwire \
     --pattern install.sh --dir "$tmp"
   gh attestation verify "$tmp/install.sh" --repo yazanabuashour/siftwire
   SIFTWIRE_VERSION="$tag" SIFTWIRE_INSTALL_DIR="$HOME/.local/bin" \
     sh "$tmp/install.sh"
   test "$("$HOME/.local/bin/siftwire" --version)" = "siftwire $tag"
   ```

3. Install the skill outside global discovery, in the same shell:

   ```bash
   asset="siftwire_${tag#v}_skill.tar.gz"
   gh release download "$tag" --repo yazanabuashour/siftwire \
     --pattern "$asset" --dir "$tmp"
   gh attestation verify "$tmp/$asset" --repo yazanabuashour/siftwire
   test "$(tar -tzf "$tmp/$asset")" = SKILL.md
   tar -xzf "$tmp/$asset" -C "$tmp" SKILL.md
   install -Dm644 "$tmp/SKILL.md" \
     "$HOME/.local/share/siftwire/skills/siftwire/SKILL.md"
   ```

   Load it explicitly for full runner tasks. The selector
   does not use it.

4. Start one run, then restart the schedule:

   ```bash
   systemctl --user start siftwire.service
   journalctl --user -u siftwire.service -n 100 --no-pager
   systemctl --user start siftwire.timer
   ```

A release that embeds the launcher replaces the previous launcher and embedded
prompt with step 2. An upgrade that crosses `siftwire-runner` needs matching consumers; a
fresh database loses delivery history and latest-seen markers.

### Move an older host onto the embedded launcher

Hosts that still start a separately installed launcher cross one boundary: the old
launcher runs new binaries, but `siftwire automation` cannot start old ones.

1. Install the new binary. Do not change the unit. A timer firing now runs the old
   launcher against the new binary.
2. Set `ExecStart=%h/.local/bin/siftwire automation`. Move the host prompt's
   reader priorities into `reader_priorities`. Reload systemd and start one run. A pending delivery or saved selection from the old launcher finishes
   here, without a resend, because both launchers share the state root, lock, and
   record schemas.
3. After a clean scheduled run, remove the old launcher and its prompt file.

To roll back before step 3, restore the old `ExecStart` first, then the old binary
if needed. The reverse order fails with exit 2 on `unknown siftwire command`
until the unit changes. After step 3, restore the old files before restoring the
unit; the old launcher refuses to run without its prompt.

## Stop the automation

Stop future runs, then remove the host's unit. Keep the database and state root.
Do not roll back with unresolved active, attempt, or pending state.

```bash
systemctl --user disable --now siftwire.timer
systemctl --user stop siftwire.service
```

## Evaluate sports selection

Structured schedules own fixtures, results, and scores, so keep schedule sources
enabled. If your prompt limits optional sports news to major developments, run
the offline selection evaluation after you change it:

```bash
scripts/eval-sports-selection.sh PROMPT NEW_OUTPUT_DIRECTORY
```

It offers 59 stream promotions, nine routine stories, three major developments,
and two items without demonstrated impact, and it passes only when the agent selects the
three. The embedded prompt does not set that limit, so use your own. The evaluation
uses the real model, so it costs money and its judgment varies. It appends a
fixture-only instruction to a private copy of the prompt, which means it tests
editorial classification, not source verification. It never collects, prepares,
confirms, or sends.
