# Core Memory for Claude Code

Keeps what is said in your Claude Code sessions in a Core Memory database
you run, and lets Claude look it up in later sessions.

- **Capture.** When a turn ends and when a session ends, a hook runs
  `core-memory capture claude-code` on the session's transcript. What you
  typed and what the assistant answered are stored, one event each.
- **Recall.** A skill tells Claude how to look things up with
  `core-memory recall`. Claude decides when to; nothing is put into a
  prompt for it.

The plugin is two hook lines and a skill. What is read from a transcript,
and how, is the engine's: see
[Capturing Claude Code sessions](../../docs/guide.md#capturing-claude-code-sessions).

## What is stored, and what is not

Stored: your prompts and the assistant's replies, word for word, with who
said each, when, in which session and in which working directory.

Not stored: tool calls and what they returned, so no file's contents and no
command's output; the model's thinking; a subagent's own conversation; the
summary written at a compaction; pictures.

Everything goes to the PostgreSQL database you configure and nowhere else.
No model is called to capture or to recall by words. Text is sent to a
model only if you add a reader, a judge or an embedder to the config and
allow its destination for the scope: see
[Reading with a model](../../docs/guide.md#reading-with-a-model).

## Set up

You need the `core-memory` command, in a version that has
`core-memory capture`, and PostgreSQL 15 or newer. The
[guide](../../docs/guide.md#install) covers both.

1. Keep a config file where every session can find it, and say where it and
   the database are. An empty config file is enough to store and to recall
   by words.

   ```bash
   mkdir -p ~/.config/core-memory && touch ~/.config/core-memory/core-memory.toml
   ```

   ```bash
   export CORE_MEMORY_CONFIG="$HOME/.config/core-memory/core-memory.toml"
   export CORE_MEMORY_DATABASE_URL="postgresql://postgres:<password>@127.0.0.1:5432/postgres"
   export CORE_MEMORY_SCOPE="work"
   ```

   Put the exports in your shell's profile, or the same three names under
   `env` in `~/.claude/settings.json`. The hooks, and the recall Claude
   runs, read them from the environment Claude Code runs in. Without
   `CORE_MEMORY_SCOPE` the scope is `claude-code`.

2. Create the schema, and a scope for these sessions in a workspace of its
   own.

   ```bash
   core-memory migrate
   core-memory scope add work --workspace work
   ```

3. See what would be stored from a session you already have. This opens no
   database and stores nothing.

   ```bash
   core-memory capture claude-code --scope work --dry-run ~/.claude/projects/*/*.jsonl
   ```

   Each line counts the statements by who said them and the lines left
   out, by reason. `would_be_refused` counts statements a capture would
   pass over, such as one larger than 1 MiB. If `user` is missing, or far below the number of prompts
   you typed, your build of Claude Code writes its transcript in a way this
   reader does not know: do not rely on the capture, and report it.

4. Install the plugin, in a Claude Code session:

   ```text
   /plugin install core-memory --marketplace JohnnyFiv3r/Core-Memory
   ```

   A Claude Code that does not know `--marketplace` takes two lines:
   `/plugin marketplace add JohnnyFiv3r/Core-Memory`, then
   `/plugin install core-memory@core-memory`. To run it from a checkout of
   this repository without installing, start Claude Code with
   `claude --plugin-dir <checkout>/plugins/claude-code`.

5. After a turn, check that it arrived:

   ```bash
   core-memory recall --scope work -- some words you just typed
   ```

## Earlier sessions

The same command stores sessions from before the plugin was installed.
Reading a file again stores nothing twice.

```bash
core-memory capture claude-code --scope work ~/.claude/projects/*/*.jsonl
```

It is also how to catch up a session that ended without its hooks running,
such as one whose terminal was closed mid-turn.

## When something is wrong

A hook that fails says why in Claude Code's own hook output, and does not
hold up the session. The usual causes:

- `core-memory: command not found`, or `unrecognized subcommand 'capture'`:
  the command is not installed where Claude Code can find it, or is older
  than this plugin needs.
- `core-memory.toml: No such file`: `CORE_MEMORY_CONFIG` is not set in the
  environment Claude Code runs in.
- `scope ... is not enrolled`: run the `scope add` line above.
- `is not the file the position ... was taken from`: a transcript was
  replaced by another file of the same name. Nothing is read from it.
- `the transcript the hook names is not there`: the session keeps no
  transcript file, so there is nothing to capture from.

To stop capturing, disable or uninstall the plugin, or pause the scope with
`core-memory scope pause work`. To remove something that was stored, see
[Erasing](../../docs/guide.md#erasing).
