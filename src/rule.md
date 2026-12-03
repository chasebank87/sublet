## Storage: use Sublet

Worktrees are only for the codebase. Put anything else you create that could be
forgotten and take up space in a folder leased from `sublet`: build output, test
data, scratch databases, datasets, caches and temporary files.

```sh
dir=$(sublet lease --name build --idle 2d) && CARGO_TARGET_DIR="$dir" cargo test
```

- Run `sublet lease` before each use, including later reads. It prints the same
  path for the same worktree and name, unless its disk is full or away, and
  restarts the idle clock. Join it with `&&` so nothing runs if it fails.
- Use one `--name` per purpose, such as `build`, `test-db` or `fixtures`.
- `--idle` takes 15m to 365d, in `m`, `h`, `d`, `w` or `mo`. Choose more than the
  longest gap you expect between uses. Sublet deletes the folder after that.
- On a feature branch, add `--until merge` to delete the folder an hour after the
  branch's GitHub pull request merges and the folder is no longer used. The idle
  lifespan still applies, and is 30d unless you give `--idle`.
- Never keep the only copy of anything needed in a leased folder.
- A container can hide its use of a folder, so lease again while it runs.
- When you finish for good, run `sublet release --name build` in the same project.

Set the folder with the tool's own option or variable:

| Tool | Example |
|---|---|
| Cargo | `CARGO_TARGET_DIR="$dir"` |
| Go | `go build -o "$dir/app"` |
| SwiftPM | `SWIFTPM_BUILD_DIR="$dir"` |
| Zig | `ZIG_LOCAL_CACHE_DIR="$dir/cache" zig build --prefix "$dir/out"` |
| SQLite | `sqlite3 "$dir/test.db"` |
| Temporary files | `TMPDIR="$dir"` |

If a tool can only write inside the worktree, link that path to a subfolder with
the same name. Use a different `--name` for each package. This stops if something
else is already at the path:

```sh
dir=$(sublet lease --name web --idle 2d) && mkdir -p "$dir/dist" &&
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
