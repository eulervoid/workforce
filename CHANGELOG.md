# Changelog

What changes for those who use wf, newest first. How to upgrade is in the
[README](README.md#upgrading). While wf is at 0.x, a new minor version (0.2) may break the event log,
the policy and the machine config, and says so here; 0.1.x versions read each other's logs.

## Unreleased

The first release, 0.1. wf runs on macOS and Linux.

### What is in it

- **Tasks and bundles** in a signed event log, with steps, dependencies, comments, blockers and
  change requests: [tasks.md](docs/guide/tasks.md).
- **Agents** on Claude Code, opencode, Codex and Gemini CLI, each session in its own clone of the
  repository and in a sandbox of your choice, with a script for nono:
  [agents.md](docs/guide/agents.md), [machine-config.md](docs/guide/machine-config.md#the-sandbox).
- **Review and merge**: review levels with agent and principal steps, checks at submission and at the
  merge, recovery levels, and merging in wf or through GitHub pull requests:
  [review-and-merge.md](docs/guide/review-and-merge.md), [origin.md](docs/guide/origin.md).
- **The dashboard**, `wf inbox`, `wf status`, `wf stats` and notifications:
  [dashboard.md](docs/guide/dashboard.md).
- **Several machines and several members**, synced peer to peer without a server:
  [machines.md](docs/guide/machines.md).
- **Scrubbing** of keys and personal data from transcripts and from what agents write into the log:
  [machine-config.md](docs/guide/machine-config.md#keys-and-personal-data).

- **Domains the sandbox does not list** are asked about, through the deciders and the inbox, instead
  of just failing; what agents may reach on top is said in nono profiles, one per workforce:
  [machine-config.md](docs/guide/machine-config.md#domains-that-are-not-listed).
- **Two presets of the nono sandbox**: `wf sandbox init` hides logins from agents behind nono's proxy;
  `wf sandbox init nono` does not, for those whom the proxy costs too much:
  [machine-config.md](docs/guide/machine-config.md#with-or-without-the-login-proxy).

### If you ran wf before 0.1

- To be asked about domains, move what `extra` in your sandbox script allows to a nono profile and
  write the script anew with `wf sandbox init --force`. The old script works on without asking.
- The new script hides logins from agents. To have them see the real values as before, write it with
  `wf sandbox init nono --force`.
- Restart the daemon after installing (`wf daemon restart`), and install the same version on all
  machines.
- `wf --item <id>` is now `wf --open <id>`, `wf log --item <id>` is `wf log <id>`, and `wf stats items`
  is `wf stats tasks`. In `--json` (schema 18) fields that only ever hold tasks say so: `task` for
  `item` in sessions and search results, `tasks` for `items` in groups and stats, `ready_tasks` for
  `ready_items` in the status.
- Invite codes start with `wfi2`: an open invite from before needs a new code.
- A log of an older event version has to be signed again:
  [Moving to a new event version](docs/guide/machines.md#moving-to-a-new-event-version).

### Known limits

- Codex and Gemini CLI have not been tried yet with version 2 of ACP, which wf speaks by default. If a
  session with one fails, [send it back to version 1](docs/guide/machine-config.md#the-protocol).
- A workforce with several members cannot move to a new event version yet.
- Scrubbing finds keys and personal data of a known form, not all of them. Members can read all code
  and all transcripts.
