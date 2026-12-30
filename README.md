# pi-rs-pstack

A native executable extension for [pi-rs](https://github.com/quantum-box/pi-rs).
It adds `/pstack`, the installed pstack skills and the model tools `Task` and
`Await` to ordinary `pi` sessions. The package uses the unmodified host binary.

## Install

Install [pi-rs](https://github.com/quantum-box/pi-rs) and Rust 1.89 or newer.
With `pi` and `cargo` on PATH, run

```sh
git clone https://github.com/quantum-box/pi-rs-pstack.git
cd pi-rs-pstack
pi install "$PWD"
```

The extension supplies `Task` and `Await`. The `/pstack` command also needs
the [pstack skills and agents](#load-the-pstack-skills-and-agents).
Once those are available, start a normal `pi` session.

Pi builds the extension and registers this directory in the current user
profile. Keep the checkout at the same path. After changing the source, run
`pi update "$PWD"` from here and restart Pi. Run `pi remove "$PWD"` to
unregister the package. To skip it just once, run
`pi --disable-extension pstack`.

The runtime uses Unix sockets and locates the parent executable via libproc
on macOS or procfs on Linux. Set `PSTACK_PI_BIN` to an absolute pi-rs path if
the parent executable cannot be located. Windows and the TypeScript Pi
extension loader are outside the scope of this native package.

## Start in Pi

With a pstack distribution present, use any of these in the terminal.

```text
/pstack
/pstack Inspect this project and propose a minimal fix for the failing test.
/pstack poteto-mode Fix the failing test and verify the fix with cargo test.
/pstack tdd Reproduce the bug with a regression test.
/skill:poteto-mode Inspect the startup path.
```

`/pstack` alone lists the available skills without starting model inference.
A recognized first word selects a skill. Otherwise the full request runs
through [`poteto-mode`](https://github.com/cursor/plugins/blob/23ab063af02bb9b9c97936b0563879dd6bf21a05/pstack/skills/poteto-mode/SKILL.md).
Use `/pstack poteto-mode <task>` to make that choice explicit, especially
when the first word of your request is also a skill name. This loads the
instructions for that request. Invoke it again for each new task.
The original `/skill:<name>` commands are also available.

If you have a Fireworks Nexus model configured in Pi, select it in `/model`
or start with `pi --provider fireworks --model auto`. By default children use
the parent's model ID. The extension resolves its provider from Pi's model
selection, the session journal, and the profile's model catalog and settings.
When the provider is unknown, the child lets Pi resolve the ID. Children
use the existing profile credentials. Command-line credentials and endpoint
overrides are not forwarded. Each child may consume provider credits.

## Example prompt

> Start two read-only background tasks in parallel. Have one inspect the
> README and the other inspect the build configuration. Use Await to collect
> both results, then compare the documented and configured build commands.

Pi exposes `Task` and `Await` as model tools. A call like the following
returns a `task_id` and a status.

```json
{
  "description": "Check the build instructions",
  "prompt": "Read README.md and summarize the build commands.",
  "subagent_type": "generalPurpose",
  "readonly": true,
  "run_in_background": true
}
```

- Omit `run_in_background` for a foreground call that returns the final answer.
- `Await({})` collects all outstanding results. `Await({"task_ids":["<id>"],"timeout_seconds":0})` polls a specific task. A positive timeout applies to the entire wait. Running tasks continue after the timeout.
- Use `Task({"resume":"<id>","prompt":"Check the test commands too."})` to continue a finished child's conversation. A running child must finish first. The same ID, working directory, agent and any read-only restriction are retained.
- `model` accepts a configured `provider/id`, an ID on the current provider, or either with a Pi thinking suffix. `auto` and `inherit-parent` inherit the active model. Use `fireworks/auto` to select that route explicitly. An unknown model falls back to the parent with a note.
- `cwd` may be a directory inside the current workspace. Only local execution is supported. A child can change the shared working tree. Use `readonly: true` for inspections. That option removes shell, editing and MCP tools. The `comment-sicko` agent is always read-only.

## Load the pstack skills and agents

Set `PSTACK_HOME` to a trusted directory containing `skills/` and `agents/`.
By default Pi looks for `<agent-dir>/pstack`, then
`~/.codex/skills/pstack/references/.upstream`. The extension reads these files
in place. It does not install or update the pstack distribution.

If you need a copy, the following checks out the tested version of
[pstack from cursor/plugins](https://github.com/cursor/plugins/tree/23ab063af02bb9b9c97936b0563879dd6bf21a05/pstack)
in a new directory. Run it in a directory where you keep checkouts.

```sh
git clone --filter=blob:none --sparse https://github.com/cursor/plugins.git cursor-plugins
git -C cursor-plugins sparse-checkout set pstack
git -C cursor-plugins checkout --detach 23ab063af02bb9b9c97936b0563879dd6bf21a05
export PSTACK_HOME="$PWD/cursor-plugins/pstack"
pi
```

Type `/pstack` to check that the skills are listed. To keep using this
checkout in new shells, set `PSTACK_HOME` to its absolute pstack directory
in your shell profile.

Pi keeps resources returned by explicit extension hooks even with
`--no-skills`. Use `--disable-extension pstack` to hide this catalog and
the tools together. `--no-extensions` skips all automatic packages.

The built-in `generalPurpose` agent works without a pstack installation.
Markdown definitions in `<agent-dir>/agents/*.md` take precedence over the
distribution. Each file needs YAML frontmatter with `name` and `description`.
The body supplies extra system instructions. Optional `model` and `tools`
fields set the agent's model and narrow its allowed tools. Children receive
only supported built-in tools advertised to the parent.
They run with project trust, MCP, extensions and automatic context discovery
disabled. The `readonly` option restricts the tool list. It does not provide
an OS sandbox.

## Lifetime and limits

A worker starts on the first new Task of a session. It owns a private Unix
socket, a queue with four execution slots and up to 16 outstanding reports.
An explicit task ID can retrieve a collected result again. Session routing
metadata lives in a private per-user directory under `/tmp`. Prompts go to
child processes over stdin and child journals live in temporary directories.

Call `Await` to collect long tasks. If the parent finishes with outstanding
work, the extension waits up to five seconds within Pi's settlement hook
and sends completed results back to the parent. A still-running task causes
at most one reminder to call `Await`. The worker exits when the session ends.
Ending Pi before collection cancels outstanding work, including in print mode.

The session retains up to 64 child conversations, evicting the oldest
collected job first. Reports include up to 50 KiB per child and 512 KiB of
combined answer text per call. Task IDs expire on session changes, reloads
and exit. Cancellation cannot undo edits already made. An interrupted native
tool call is subject to Pi's normal reconciliation behavior.

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets --no-deps -- -D warnings
cargo test --locked
```

Tests launch the real `pi` on PATH or the binary selected by `PSTACK_TEST_PI`
in isolated profiles with a loopback model. No provider account is needed.
The host dependency is pinned in Cargo.toml. Native integration follows
[pi-rs executable extensions](https://github.com/quantum-box/pi-rs/blob/5836e04233f8b388f8bb2528ea265b53071fdbaf/docs/native-extensions.md).
Pi's [packages](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/packages.md),
[extensions](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/extensions.md)
and [subagent example](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/examples/extensions/subagent/index.ts)
inform the user experience. The pstack-specific task IDs, background jobs and
`Await` are provided by this extension.
