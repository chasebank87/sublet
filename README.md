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

## Commands

| Command | What it does |
|---|---|
| `sublet lease [--name NAME] [--idle 2d]` | Lease a folder and print its path |
| `sublet list` | Show every lease |
| `sublet top` | Open the dashboard |
| `sublet release ID` | Delete a folder now |
| `sublet reap [--dry-run]` | Delete idle folders |
| `sublet service install\|status\|uninstall` | Manage scheduled cleanup |
| `sublet instructions [--skill]` | Print the rule for agents |
| `sublet setup [--remove]` | Add or remove the rule |

Lifespans run from 15 minutes to 365 days, in `m`, `h`, `d`, `w` or `mo` (30 days). The default is 7 days.

Everything is stored in `~/.sublet`. Set `SUBLET_HOME` to use another folder, which the service does not clean. The dashboard honors `NO_COLOR`, and `SUBLET_ASCII=1` turns off Unicode.

## Limits

- **Leased data is disposable.** It is deleted when idle and is not backed up. Never keep the only copy of something you need there.
- **Some reads are invisible.** macOS often does not record a repeated plain read, so call `lease` before reading too.
- **Containers can hide their use of a folder.** Renew the lease while one runs.
- **A folder in constant use keeps growing.** Sublet has no size limit.
- **Time asleep counts as idle.**
- **Some tools replace links.** npm replaces a linked `node_modules`, so that folder stays in the worktree.
- **A process that starts using an idle folder during cleanup, without leasing it, can lose the folder.**
- **Some folders cannot be released.** A folder with an unreadable subfolder, a path over 1024 bytes, or a locked file that is hard-linked elsewhere is kept and reported.
- **Output an agent does not lease is not managed.**

## License

[MIT](LICENSE)
