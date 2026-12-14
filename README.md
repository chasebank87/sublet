# Sublet

<img src="assets/logo.svg" alt="Sublet logo" width="120">

Disposable storage for AI agents that cleans itself up when nobody is using it.

Agents leave behind build output, test data, scratch databases and caches, often one copy for every worktree. Sublet gives them one rule: **worktrees hold code, and everything disposable goes in a leased folder.**

```sh
dir=$(sublet lease --name cargo --idle 1d) && CARGO_TARGET_DIR="$dir" cargo test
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
| `sublet lease [--name NAME] [--idle 1d] [--until merge\|idle] [--max SIZE]` | Lease a folder and print its path |
| `sublet list` | Show every lease |
| `sublet top` | Open the dashboard: `r` releases the selected folder, `e` changes its lifespan, `t` terminates folders unused for a time you enter |
| `sublet release ID` or `--name NAME` | Delete a folder now |
| `sublet reap [--dry-run [--explain]]` | Delete idle and merged folders, or show what would happen and why |
| `sublet terminate --idle 2d [--dry-run]` | Delete every folder unused for that long now, whatever its lifespan |
| `sublet notify ntfy\|off\|status\|test` | Send a message when cleanup deletes folders |
| `sublet service install\|status\|uninstall` | Manage scheduled cleanup |
| `sublet instructions [--skill]` | Print the rule for agents |
| `sublet space add\|list\|set\|rename\|remove` | Choose other disks for leased folders, and limits for the internal disk with `set local` |
| `sublet setup [--update\|--remove]` | Add, update or remove the rule |

Lifespans run from 15 minutes to 365 days, in `m`, `h`, `d`, `w` or `mo` (30 days). The default is 7 days. A lease whose project folder is gone is deleted an hour after its last use.

Everything is stored in `~/.sublet`, unless you add a storage space. Set `SUBLET_HOME` to use another folder, which the service does not clean. The dashboard honors `NO_COLOR`, and `SUBLET_ASCII=1` turns off Unicode.

## Delete after a merge

```sh
dir=$(sublet lease --name cargo --until merge) && CARGO_TARGET_DIR="$dir" cargo test
```

Sublet records the branch that is checked out. Cleanup asks GitHub, through [`gh`](https://cli.github.com), whether a pull request that contains the branch's latest commit was merged. Once it was, the folder goes after an hour without use. Squash and rebase merges count.

- A closed or open pull request, newer commits, another feature branch in the worktree, or no answer from GitHub keeps the folder. A branch may be deleted after its merge.
- A worktree on a detached HEAD that contains the merged commit, such as `origin/main` or a tag, does not keep the folder.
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

A new lease goes to the first space that is connected, below its limit, and above its floor. The floor is 1 GB free unless `--min-free` sets it. `~/.sublet` comes last. `--priority 1` puts a space first, `sublet space set` changes the order, the limit or the floor, and `sublet space rename OLD NEW` changes the name.

```sh
sublet space set ssd --limit 500gb --min-free 50gb
```

- A lease keeps its folder while its space is connected and has 1 GB free, or its floor if that is lower. A higher floor only turns new leases away, and cleanup frees the rest from quiet folders. Otherwise the next `lease` call prints a new, empty folder in the next space and says so. The old folder is deleted after an hour without use.
- A lease that moved to another space stays there when the disk comes back. A lease on the internal disk moves to the first space with room at its next `lease` call when nothing uses it, and the old folder goes after an hour without use. `lease` prints the old path. A lease that holds a git checkout does not move by itself.
- When a lease lands on the internal disk while spaces exist, `lease` says why on stderr. `reap.log` gets a line at most once an hour per lease, and notifications send it at most once every 6 hours.
- A space check that stalls is tried once more after 2 seconds.
- Cleanup skips folders on a disconnected disk. Releasing one deletes it when the disk is back.
- The limit is checked when a new folder is leased. A folder that grows later can pass it. Sublet first compares the disk's whole used space with the limit, then a total measured in the last 2 hours, and measures only after that. A folder it cannot measure does not make the space count as full.
- When a space is over its limit or below its floor, cleanup deletes its folders that are not in use and were last used over an hour ago. Left folders go first, then the least recently used. `reap.log` says "to bring NAME under its limit" or "to free space on NAME" for each, and `sublet service status` says when that was not enough. A space that does not answer is skipped.
- The disk must be formatted as APFS or Mac OS Extended. Network folders and exFAT are refused. Sublet recognizes the disk by an ID that it writes there.
- macOS decides which apps may read an external disk. It asks about the app that runs sublet, such as your terminal or an agent's app, not about sublet itself. Errors name that app and the setting to turn on, as described [below](#let-the-agents-app-read-external-spaces).
- When a space is blocked, `sublet lease` uses the next one and tells the agent to pass the fix on to you. Sublet also records it, so `sublet top`, `sublet space list` and `sublet service status` show it until a lease from that app gets through. With notifications on, you get a message about it once a day.
- When `sublet space add` or `sublet space list` runs in a terminal and the disk is blocked, sublet offers to have macOS ask again, and opens the setting if that doesn't work.
- Scheduled cleanup runs on its own, so macOS asks about sublet there, and asks again after an upgrade moves the program. `sublet service status` shows spaces that it skipped, and `reap.log` notes when a space is first skipped.
- Many external disks ignore ownership, so other users of the Mac can read folders there.
- In `sublet top`, `f` switches the free space at the top between the total of every connected disk, each space side by side, and one space at a time. With one space, only its leases are listed, and `tab` goes to the next space.
- `sublet space remove NAME` needs an empty space. `--forget` stops using a lost disk and leaves its folders there.

### Let the agent's app read external spaces

1. Open System Settings > Privacy & Security > Files & Folders, find the app, and turn on Removable Volumes. When the app is not listed there, turn it on under Full Disk Access instead.
2. Quit and reopen the app.

Check again after the app updates, because an update can drop the grant. An app that was updated while it was running often loses access until it is reopened, and sublet says so first. `sublet space list` run from that app shows whether it is blocked.

## The internal disk

`~/.sublet` is on the internal disk. Leases go there when no space can take them, or when you have no space. Three settings keep it from filling the disk:

```sh
sublet space set local --limit 100gb --min-free 100gb --max 50gb
```

Each one takes `none` to turn it off. `sublet space list` shows the settings.

- `--min-free` is the floor. It defaults to 10% of the disk or 100 GB, whichever is smaller. Below it, every lease on the internal disk fails and says why.
- `--limit` defaults to 100 GB while any space exists, and to none otherwise. At the limit, new leases there fail, and renewals keep their folders.
- `--max` caps each lease, and defaults to 50 GB. `sublet lease --max SIZE` can lower it, not raise it. `sublet space set NAME --max` sets one for a space, which has none otherwise.
- Cleanup deletes a folder over its max once it is unused for 15 minutes. `lease` warns at 80%.
- When the disk is below the floor or over the limit, cleanup deletes unused leases there that were last used over an hour ago, oldest first. `sublet service status` says when that was not enough.
- Local snapshots can hold deleted files for a day, so free space may not rise at once. For a day, cleanup and `lease` count what cleanup deleted there as free, until free space shows it. They count only bytes that deleting gives back. A file that is also linked from outside the lease, or cloned from a cache such as uv's, does not count.

### A separate volume for the fallback

Time Machine takes local snapshots of the Data volume, so deleted lease data stays on the disk until those snapshots expire, after about a day. The `tmutil addexclusion` that Sublet runs on its folders keeps them out of backups, but not out of local snapshots. A volume that Time Machine excludes as a volume gets no local snapshots, and an APFS quota caps its size.

```sh
diskutil apfs list   # find the container of the startup disk, such as disk3
sudo diskutil apfs addVolume disk3 APFS Sublet -quota 300g
sudo tmutil addexclusion -v /Volumes/Sublet
tmutil isexcluded /Volumes/Sublet   # prints [Excluded]
sublet space add /Volumes/Sublet/sublet
```

`tmutil addexclusion -v` needs an administrator, and Full Disk Access for the terminal. After the next backup, `diskutil apfs listSnapshots /Volumes/Sublet` should list none. macOS may ask about the agent's app for this volume, as it does for an external disk.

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
- **A folder in constant use can pass its max until it is unused for 15 minutes.**
- **Time asleep counts as idle.**
- **Some tools replace links.** npm replaces a linked `node_modules`, so that folder stays in the worktree.
- **A process that starts using an idle folder during cleanup, without leasing it, can lose the folder.**
- **Some folders cannot be released.** A folder with an unreadable subfolder, a path over 1024 bytes, or a locked file with several hard links is kept and reported.
- **Older versions cannot read newer records.** Sublet 0.1.0 cannot read records with an agent, a merge setting or a storage space, and `lease` fails for them after a downgrade. Older versions cannot read records with `max`, or a `spaces.json` with `local` settings, a space `max` or a space `min_free`. Older `sublet service status` cannot read a run where more than one place was low on space. Each keeps the folders it cannot read. Restart `sublet top` after an upgrade.
- **A sandboxed agent needs write access to `~/.sublet`, and to each storage space.** Without the latter it uses the next space.
- **Output an agent does not lease is not managed.**

## License

[MIT](LICENSE)
