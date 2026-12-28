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
  repository and in a [nono](https://nono.sh) sandbox:
  [agents.md](docs/guide/agents.md), [machine-config.md](docs/guide/machine-config.md#the-sandbox).
- **Review and merge**: review levels with agent and principal steps, checks at submission and at the
  merge, recovery levels, and merging in wf or through GitHub pull requests:
  [review-and-merge.md](docs/guide/review-and-merge.md), [origin.md](docs/guide/origin.md).
- **The dashboard**, `wf inbox`, `wf status`, `wf stats` and notifications:
  [dashboard.md](docs/guide/dashboard.md).
- **Several machines and several members**, synced peer to peer without a server:
  [machines.md](docs/guide/machines.md).
- **Removing a machine** that was lost, sold or replaced: `wf device remove` ends its sessions, lets
  others take its tasks, and no machine answers it any more. With a new invite it can join again. Only one that held the founder's
  principal key still takes a fork: [machines.md](docs/guide/machines.md#removing-a-machine).
- **Removing a member**: an owner runs `wf members remove @bob`, and he leaves with all his machines and
  invites, without a fork. Blockers that waited on him wait on the owners, and what he wrote stays under
  his handle. A fork is for a lost founder key or a split:
  [machines.md](docs/guide/machines.md#removing-a-member).
- **Replacing a member's key** that was lost or stolen: an owner runs `wf invite member @bob --replace`,
  and whoever joins with the code goes on as `@bob` with a new key, with the same tasks, agents and
  blockers. The old key counts for nothing from then on, and no fork is needed:
  [machines.md](docs/guide/machines.md#replacing-a-members-key).
- **Scrubbing** of keys and personal data from transcripts and from what agents write into the log:
  [machine-config.md](docs/guide/machine-config.md#keys-and-personal-data).

- **Domains the sandbox does not list** are asked about, through the deciders and the inbox, instead
  of just failing; what agents may reach on top is said in nono profiles, one per workforce:
  [machine-config.md](docs/guide/machine-config.md#domains-that-are-not-listed).
- **Agents do not see your logins**: nono's proxy puts them into the requests to the provider, and
  agents get a placeholder. `login_proxy = false` turns this off, for those whom it costs too much:
  [machine-config.md](docs/guide/machine-config.md#what-the-login-proxy-does).
- **The task in a commit trailer**: with `[merge] task_reference = "trailer"` the history names the task
  in `Task: #<task>` at the end of the message, never in the subject, however work lands:
  [policy.md](docs/guide/policy.md#what-the-history-shows).
- **The stats in the dashboard**: the Agents tab opens with the summary of `wf stats` and compares the
  agents with the same figures and bars; the detail of an agent and `wf agent show` list what its
  sessions used in the same look: [dashboard.md](docs/guide/dashboard.md#tabs).
- **More owners**: the founder makes a member an owner with `wf owner add @bob`, who then sets the
  policy, renames the workforce and invites members too, and takes it back with `wf owner remove @bob`:
  [machines.md](docs/guide/machines.md#owners).
- **Unstaffed tasks**: an open task that requires what no agent offers reads `unstaffed` instead of
  `ready`, and `wf task show`, `wf status` and the dashboard say what is missing:
  [tasks.md](docs/guide/tasks.md#dependencies).

### If you ran wf before 0.1

- wf runs nono itself now, without a script or `jq`: see
  [Moving from the sandbox script](#moving-from-the-sandbox-script). Until then no agent starts.
- Restart the daemon after installing (`wf daemon restart`), and install the same version on all
  machines.
- `wf --item <id>` is now `wf --open <id>`, `wf log --item <id>` is `wf log <id>`, and `wf stats items`
  is `wf stats tasks`. In `--json` (schema 18) fields that only ever hold tasks say so: `task` for
  `item` in sessions and search results, `tasks` for `items` in groups and stats, `ready_tasks` for
  `ready_items` in the status.
- `wf members` and `wf status` call whoever ran `wf init` the `founder`, also in `--json` (schema 19),
  where they said `owner`; an `owner` is now a member the founder made one.
- A new task is a draft, also in a bundle: release it with `wf task open`, or add it with
  `wf task add --open`. `wf bundle open` does not release the drafts in it.
- Invite codes start with `wfi2`: an open invite from before needs a new code.
- A log of an older event version has to be signed again:
  [Moving to a new event version](docs/guide/machines.md#moving-to-a-new-event-version).

### Moving from the sandbox script

`command` under `[sandbox]` and `sandbox` of an agent are gone, with the script `wf sandbox init` wrote.
What you changed in the script goes in the machine config or in a nono profile of yours:

| In the script | Now |
|---|---|
| `profile_of`, a profile for each workforce | `[sandbox.profiles]`: `default = "wf-agents"`, `<workforce id> = "my-game"` |
| `extra`, `write`, `read` and domains you added | `filesystem` and `network` of [your profile](docs/guide/machine-config.md#what-you-allow-on-top) |
| `login_proxy=no`, or `wf sandbox init nono` | `login_proxy = false` under `[sandbox]` |
| a line you added to `logins` | `custom_credentials` and `credentials` in your profile ([Hiding another login](docs/guide/machine-config.md#hiding-another-login)) |
| `gpu=yes`, `keychain=yes`, `local_udp=yes` | `gpu = true`, `keychain = true`, `local_udp = true` under `[sandbox]` |
| `isolate=yes`, `no`, `auto` | `isolate = "always"`, `"never"`, `"auto"` under `[sandbox]` |
| `WF_SANDBOX_HINT` | gone: agents in nono are told how to ask it why something is refused |
| another script for one agent | `sandbox_profile = "docs"` under `[agent.<name>]`, a profile in place of the workforce's |
| a command that is not nono | gone: run wf itself in that sandbox, with `kind = "external"` |

1. Move what you added, by the table.
2. Run `wf sandbox init`. It writes `kind = "nono"` in place of `command`, shows what stood there and tries
   nono out. It does not read the script.
3. Delete the script and, under `[agent.<name>]`, `sandbox`.

Two things are stricter than in the script. A profile with a key wf does not know is refused, such as
`platform_overrides`. And a profile must not let agents write a directory that holds something wf denies,
such as `~/.local/share`: allow the directories in it that they need. Tests that skip themselves in the
sandbox look for `NONO_CAP_FILE` instead of `WF_SANDBOX_ACCESS`.

### Known limits

- Codex and Gemini CLI have not been tried yet with version 2 of ACP, which wf speaks by default. If a
  session with one fails, [send it back to version 1](docs/guide/machine-config.md#the-protocol).
- A workforce with several members cannot move to a new event version yet.
- Scrubbing finds keys and personal data of a known form, not all of them. Members can read all code
  and all transcripts.
