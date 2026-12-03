# Sublet

Sublet is a Rust CLI that leases build folders to coding agents and deletes them when they sit idle.

**Status: design stage.** There is no working CLI yet. The commands below describe the planned behavior.

Agents build the same project in many worktrees and leave the output behind. With Sublet, an agent leases a folder before it builds:

```sh
dir=$(sublet lease --idle 2d) && CARGO_TARGET_DIR="$dir" cargo test
```

- Each `lease` call prints the folder's path and records it as used now.
- The same worktree and name always get the same folder.
- Writing files or running binaries in the folder also restarts the idle clock.
- A scheduled job deletes folders unused for longer than their lifespan. It deletes only folders Sublet created.

Any build tool works if it lets you choose its output folder. The first version targets macOS.

## Design

Read the [proposal](openspec/changes/add-build-leases/proposal.md), the [design and known limits](openspec/changes/add-build-leases/design.md), and the [tasks](openspec/changes/add-build-leases/tasks.md). The project uses [OpenSpec](https://github.com/Fission-AI/OpenSpec).

## License

[MIT](LICENSE)
