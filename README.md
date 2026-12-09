# Sublet

<img src="assets/logo.svg" alt="Sublet logo" width="120">

Disposable storage for AI agents that cleans itself up when nobody is using it.

Agents leave behind build output, test data, scratch databases and caches, often one copy for every worktree. Sublet gives them one rule: **worktrees hold code, and everything disposable goes in a leased folder.**

```sh
dir=$(sublet lease --name build --idle 2d) && CARGO_TARGET_DIR="$dir" cargo test
```

- Each `lease` call prints the folder's path and restarts its idle clock.
- The same worktree and name always get the same path.
- Writing files or running programs in the folder also restarts the clock.
- A scheduled job deletes folders unused for longer than their lifespan. It deletes only folders Sublet created, and skips folders your processes are using.

Sublet does not run your tools. Anything that lets you choose a folder can use one.

## Install

Sublet supports macOS.

```sh
brew install chasebank87/tap/sublet
sublet service install   # clean up every 15 minutes
sublet setup             # offers to add the rule to your agent files
```

To build it yourself, use Rust 1.89 or later and `cargo install --git https://github.com/chasebank87/sublet`.

`setup` asks before each change, and the default answer is no. `sublet instructions` prints the rule if you prefer to add it yourself, and `sublet setup --remove` takes it out again.

After an upgrade, run `sublet setup --update`. It updates the rules and skills that are installed, adds none, and keeps a skill that you changed. `sublet top` and `sublet service status` say when one is out of date.

## Commands

| Command | What it does |
|---|---|
| `sublet lease [--name NAME] [--idle 2d] [--until merge\|idle]` | Lease a folder and print its path |
| `sublet list` | Show every lease |
| `sublet top` | Open the dashboard |
| `sublet release ID` or `--name NAME` | Delete a folder now |
| `sublet reap [--dry-run [--explain]]` | Delete idle and merged folders, or show what would happen and why |
| `sublet terminate --idle 2d [--dry-run]` | Delete every folder unused for that long now, whatever its lifespan |
| `sublet notify ntfy\|off\|status\|test` | Send a message when cleanup deletes folders |
| `sublet service install\|status\|uninstall` | Manage scheduled cleanup |
| `sublet instructions [--skill]` | Print the rule for agents |
| `sublet space add\|list\|set\|rename\|remove` | Choose other disks for leased folders |
| `sublet setup [--update\|--remove]` | Add, update or remove the rule |

Lifespans run from 15 minutes to 365 days, in `m`, `h`, `d`, `w` or `mo` (30 days). The default is 7 days.

Everything is stored in `~/.sublet`, unless you add a storage space. Set `SUBLET_HOME` to use another folder, which the service does not clean. The dashboard honors `NO_COLOR`, and `SUBLET_ASCII=1` turns off Unicode.

## Delete after a merge

```sh
dir=$(sublet lease --name build --until merge) && CARGO_TARGET_DIR="$dir" cargo test
```

Sublet records the branch that is checked out. Cleanup asks GitHub, through [`gh`](https://cli.github.com), whether a pull request that contains the branch's latest commit was merged. Once it was, the folder goes after an hour without use. Squash and rebase merges count.

- A closed or open pull request, newer commits, another feature branch in the worktree, or no answer from GitHub keeps the folder. A branch may be deleted after its merge.
- A rewritten branch, such as an amended commit, counts only when the merged pull request ends at its latest commit.
- The idle lifespan still applies, so abandoned branches are cleaned up. It is 30 days unless you give `--idle`.
- Later `lease` calls keep the setting. `--until idle` turns it off and restores the earlier lifespan unless you chose one.
- Sublet follows the new branch at the next `lease` call after you switch.
- It works with github.com. Run `env -u GH_TOKEN gh auth login` once, because scheduled cleanup does not see a `GH_TOKEN` from your shell, and gh does not save a login while `GH_TOKEN` is set. `sublet service status` shows when checks fail.
- An open pull request from a fork with the same branch name keeps the folder only when it ends at the branch's latest commit or comes from the same fork as the merged one.

## Storage spaces

```sh
sublet space add /Volumes/SSD/sublet --limit 200gb
sublet space list
```

A new lease goes to the first space that is connected, below its limit, and has at least 1 GB free. `~/.sublet` comes last. `--priority 1` puts a space first, `sublet space set` changes the order or the limit, and `sublet space rename OLD NEW` changes the name.

- A lease keeps its folder while its space is connected and has 1 GB free. Otherwise the next `lease` call prints a new, empty folder in the next space and says so. The lease stays there when the disk comes back, and the old folder is deleted after an hour without use.
- Cleanup skips folders on a disconnected disk. Releasing one deletes it when the disk is back.
- The limit is checked when a new folder is leased. A folder that grows later can pass it.
- The disk must be formatted as APFS or Mac OS Extended. Network folders and exFAT are refused. Sublet recognizes the disk by an ID that it writes there.
- macOS decides which apps may read an external disk. It asks about the app that runs sublet, such as your terminal or an agent's app, not about sublet itself. Errors name that app and what to turn on under Privacy & Security in System Settings: Removable Volumes under Files & Folders when the app is listed there, Full Disk Access otherwise. The app has to be quit and reopened afterwards. An app that was updated while it was running often loses access until it is reopened, and sublet says so first.
- When a space is blocked, `sublet lease` uses the next one and tells the agent to pass the fix on to you. Sublet also records it, so `sublet top`, `sublet space list` and `sublet service status` show it until a lease from that app gets through. With notifications on, you get a message about it once a day.
- When `sublet space add` or `sublet space list` runs in a terminal and the disk is blocked, sublet offers to have macOS ask again, and opens the setting if that doesn't work.
- Scheduled cleanup runs on its own, so macOS asks about sublet there, and asks again after an upgrade moves the program. `sublet service status` shows spaces that it skipped, and `reap.log` notes when a space is first skipped.
- Many external disks ignore ownership, so other users of the Mac can read folders there.
- In `sublet top`, `f` switches the free space at the top between the total of every connected disk, each space side by side, and one space at a time. With one space, only its leases are listed, and `tab` goes to the next space.
- `sublet space remove NAME` needs an empty space. `--forget` stops using a lost disk and leaves its folders there.

## Notifications

```sh
sublet notify ntfy        # makes up a secret topic to subscribe to
sublet notify test
```

Sublet sends one [ntfy](https://ntfy.sh) message after a cleanup that deleted folders, with their number and size. `--names` adds project and lease names, and `--names=false` stops that. Use `--server`, `--topic` and `--token-stdin` for your own server. The settings are in `~/.sublet/config.json`, readable only by you. A failed message never affects cleanup.

## Which agent

`sublet top` and `sublet list` show which agent leased each folder last. Sublet looks at its parent processes, then at variables that agents set. Set `SUBLET_AGENT` to choose the name yourself.

## Limits

- **Leased data is disposable.** It is deleted when idle and is not backed up. Never keep the only copy of something you need there.
- **Some reads are invisible.** macOS often does not record a repeated plain read, so call `lease` before reading too.
- **Containers can hide their use of a folder.** Renew the lease while one runs.
- **A folder in constant use keeps growing.** Sublet has no size limit.
- **Time asleep counts as idle.**
- **Some tools replace links.** npm replaces a linked `node_modules`, so that folder stays in the worktree.
- **A process that starts using an idle folder during cleanup, without leasing it, can lose the folder.**
- **Some folders cannot be released.** A folder with an unreadable subfolder, a path over 1024 bytes, or a locked file with several hard links is kept and reported.
- **Sublet 0.1.0 cannot read records with an agent, a merge setting or a storage space.** It keeps those folders, but `lease` fails for them after a downgrade.
- **A sandboxed agent needs write access to `~/.sublet`, and to each storage space.** Without the latter it uses the next space.
- **Output an agent does not lease is not managed.**

## License

[MIT](LICENSE)
