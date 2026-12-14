## Storage: use Sublet

Worktrees are only for the codebase. Put anything else you create that could be
forgotten and take up space in a folder leased from `sublet`: build output, test
data, scratch databases, datasets, caches, temporary files, throwaway clones and
extra checkouts. Never use the session scratchpad, `/tmp` or a scratch folder of
your own for these.

```sh
dir=$(sublet lease --name cargo --idle 1d) && CARGO_TARGET_DIR="$dir" sublet run --name cargo -- cargo test
```

- Run `sublet lease` before each use, including later reads. It prints the same
  path for the same worktree and name, unless its disk is full or away, and
  restarts the idle clock. Join it with `&&` so nothing runs if it fails.
- If `sublet lease` fails, stop and tell the user what it printed. If it only
  warns that the folder is on the internal disk, go on, and tell the user the
  warning when you finish.
- Use one `--name` per purpose, such as `cargo`, `test-db` or `fixtures`. Use one
  `cargo` lease per worktree for every cargo command.
- `--idle` takes 15m to 365d, in `m`, `h`, `d`, `w` or `mo`. Choose more than the
  longest gap you expect between uses. Sublet deletes the folder after that. Use
  `1d` for build output and test temp files, which are cheap to rebuild and grow
  fast. Use longer only for small data you reuse, such as a venv or downloaded
  browsers.
- On a feature branch, add `--until merge` to delete the folder an hour after the
  branch's GitHub pull request merges and the folder is no longer used. The idle
  lifespan still applies, and is 30d unless you give `--idle`.
- Cargo never deletes old build files. If `sublet lease` says a folder is near or
  over its max, delete old files in it, such as with
  `cargo clean --target-dir "$dir"`. Cleanup deletes the whole folder once it is
  over its max and unused for 15 minutes.
- Run every test suite with `TMPDIR` in a lease, because test suites leave temp
  folders behind:

  ```sh
  dir=$(sublet lease --name tmp --idle 1d) && TMPDIR="$dir" sublet run --name npm -- npm test
  ```

- Tests must not start the user's Google Chrome. Use the browser the test tool
  installs, with `PLAYWRIGHT_BROWSERS_PATH` in a lease, and stop every browser
  you start.
- Do not create Docker volumes or Colima or other VM disks. Sublet cannot clean
  them. Use what the project already has, and remove what you created.
- Write logs inside the leased folder, never next to it.
- Never keep the only copy of anything needed in a leased folder. Push work from
  an extra checkout before its lease can end, and run `git worktree prune` after
  it does.
- A container can hide its use of a folder, so lease again while it runs.
- When you finish for good, run `sublet release --name cargo` in the same project.

Set the folder with the tool's own option or variable:

| Tool | Example |
|---|---|
| Cargo | `CARGO_TARGET_DIR="$dir"` |
| Go | `go build -o "$dir/app"` |
| SwiftPM | `SWIFTPM_BUILD_DIR="$dir"` |
| Xcode | `xcodebuild -derivedDataPath "$dir"` |
| Zig | `ZIG_LOCAL_CACHE_DIR="$dir/cache" zig build --prefix "$dir/out"` |
| SQLite | `sqlite3 "$dir/test.db"` |
| Temporary files | `TMPDIR="$dir"` |
| Playwright | `PLAYWRIGHT_BROWSERS_PATH="$dir"` |
| Extra checkout | `git worktree add --detach "$dir/wt"` |

If a tool can only write inside the worktree, link that path to a subfolder with
the same name. Use a different `--name` for each package. This stops if something
else is already at the path:

```sh
dir=$(sublet lease --name web --idle 1d) && mkdir -p "$dir/dist" &&
  link="/$(git rev-parse --show-prefix | sed 's/[][\\*?]/\\&/g')dist" &&
  exclude=$(git rev-parse --git-path info/exclude) && mkdir -p "$(dirname "$exclude")" &&
  { grep -qxF "$link" "$exclude" 2>/dev/null || printf '\n%s\n' "$link" >> "$exclude"; } &&
  case "$(readlink dist)" in
    "$dir/dist") ;;
    */leases/"${dir##*/}/dist") ln -sfn "$dir/dist" dist ;;
    *) [ ! -e dist ] && [ ! -L dist ] && ln -s "$dir/dist" dist ;;
  esac
```

Lease and repeat the `mkdir` before each use, because cleanup leaves the link
pointing at nothing. Never commit the link. npm replaces a linked
`node_modules`, so leave that folder in the worktree.

## Builds and tests: run them through Sublet

Many agents share this Mac. Put `sublet run` in front of builds, test suites and
other heavy commands, so they wait their turn instead of slowing the Mac down
together. It starts your command when there is room, and passes its output and
exit code through.

```sh
dir=$(sublet lease --name cargo --idle 1d) && CARGO_TARGET_DIR="$dir" sublet run --name cargo -- cargo test
```

- Give `sublet run` the same `--name` as the folder lease, or the tool's name
  when the lease is only for temporary files, such as `--name npm`. Sublet knows
  the size of common build and test tools, and gives other commands a default
  size. For a heavy command it does not know, add `--size large` or `--memory`.
- Do not use it for dev servers, watchers or quick commands like `git status`.
  They would hold their share for as long as they run.
- It can wait up to 9 minutes. Give the command a longer time limit, or run it in
  the background. Exit code 75 means nothing ran. Run the same command again
  within 2 minutes to keep your place on the waitlist.
- Exit code 125 means Sublet itself failed. Stop and tell the user what it
  printed. Any other code comes from your command.
- Do not set `-j` or other job counts yourself. Sublet sets them for cargo, make,
  nextest and CMake. For xcodebuild, pass `-jobs "$SUBLET_CPU"`.
