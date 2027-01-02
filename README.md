# tgrep

Trigram-indexed grep with a client/server architecture for fast regex search
in large codebases.

**tgrep is integrated into [GitHub Copilot CLI](https://github.com/github/copilot-cli)
to power fast grep searches across large repositories.**

## Quick start

[Install tgrep](#installation), then start a server:

```bash
tgrep serve .           # builds the index if needed; runs in the foreground
```

In another terminal:

```bash
tgrep -- "fn main" .    # automatically connects to the server
tgrep status .          # show indexing and refresh status
```

Without a server, run `tgrep index .` to build an on-disk index. Searches use
the server when available, then the local index, or scan the filesystem if no
usable index exists. Indexes are stored in `.tgrep/` by default; add this
directory to `.gitignore`. It is generated build output and must not be committed
or distributed with a repository. Build indexes locally for repositories you
search; index metadata is not a statement of trust or freshness.

Indexed file reads stay beneath the selected root and do not follow descendant
symlinks or Windows reparse points. Invalid stored paths are rejected; indexes
with an unavailable or unrelated recorded root fall back to a filesystem scan.
Explicit file arguments and `--no-index --follow` retain their normal scan
semantics.

`index` and `serve` write only to ordinary files in the index directory. They refuse
symlinked index files, and an index directory reached through a symlink or junction
inside the repository. Links outside the repository are followed. To keep the
index elsewhere, pass its real location with `--index-path`. They also refuse to
overwrite a hard-linked index file in place, for example in a checkout copied with
`cp -al`; delete the copied `.tgrep` directory and rebuild.

**Indexes can lag filesystem changes.** The server updates asynchronously;
without a server, rerun `tgrep index .` after changes. Use `--no-index` when a
search must read the current files. Queries scan during an initial build until
complete coverage is available.

For coding agents, see [AGENTS.md](AGENTS.md). To install MCP search tools and
startup hooks for Codex or pi, run `bash install-agent.sh` from this checkout
(Linux/macOS, Python 3.11+). See the
[agent integration guide](scripts/agent/README.md)
for the requirements when the installer builds tgrep from the checkout.

## Performance

A trigram index narrows each query to files that could match, then verifies
those files with the regex engine in parallel. Patterns without useful
trigrams may still require searching every indexed file.

In the August 24, 2026 benchmark sweep, tgrep was faster than ripgrep in 17 of
18 repo/platform combinations, with speedups from 0.93x to 51.9x. These measure
client/server search latency with the index already built, not indexing time.
Results depend on the query, repository, storage, and match volume. See
[BENCHMARKS.md](BENCHMARKS.md) for measurements and methodology.

### Shared-worktree benchmark

The [shared-worktree baseline](SHARED_INDEX_BENCHMARKS.md) compares one ordinary
server/index per worktree with one shared daemon across 1, 4, 16 and 32 synthetic
Git worktrees. It covers LF, clean CRLF, private branch changes and bounded churn,
with scan-checked results, fresh/restart startup, query percentiles, reconciliation
counters, process resources and retained storage. It includes a small Windows/Linux
smoke command and distinguishes logical sharing from OS page-cache and RSS effects.
The measured baseline saves LF memory/storage but has higher startup/query latency;
clean CRLF can cost more memory/storage too. Shared mode remains opt-in.

## Usage

### Build the index

```bash
tgrep index .                        # index current directory
tgrep index /path/to/repo             # index a specific repo
tgrep index . --index-path /tmp/idx    # custom index location
tgrep index . --exclude vendor --exclude third_party  # skip directories
```

Each build reports elapsed time and, where available, peak memory:

```
Index built successfully at /tmp/idx
Indexed in 22.6s using external strategy (peak memory 160.1 MiB)
```

Windows reports peak private committed bytes; Linux samples anonymous resident
memory. Both exclude file-backed mappings and report the working set separately
when it is substantially larger. macOS reports resident memory instead.

#### Repositories without a `.git` directory

Like ripgrep, tgrep applies `.gitignore` only inside a Git repository. It warns
when a root `.gitignore` is present but not applied. Use `--no-require-git` on
indexing, serving, and searching to apply those rules outside Git:

```bash
tgrep index . --no-require-git
tgrep serve . --no-require-git
tgrep --no-require-git -- "pattern" .
```

#### Case-insensitive repositories

When Git's `core.ignorecase` is enabled, tgrep applies an additional
case-insensitive exclusion pass for the repository's root `.gitignore` and
`.git/info/exclude`. Git-tracked paths are exempt from this additional pass,
but not from ordinary traversal, binary, or size filtering.

Nested `.gitignore` files and global ignore rules do not get this additional
pass. `--no-ignore` disables it along with the normal ignore rules.

#### Keep `index` and `serve` flags in step

Use the same `--no-require-git`, `--no-ignore`, `--max-filesize` (or
`--no-max-filesize`), and `--exclude` settings for `index` and `serve`.
Startup reconciliation removes indexed files excluded by the server's current
settings. For example, serving an uncapped index with `--max-filesize 8M`
removes files larger than 8 MiB from that index.

Pass the same size policy, `--no-require-git`, and any custom `--index-path`
to searches too. `--exclude` is only available on `index` and `serve`;
`--no-ignore` on a search forces a filesystem scan.

```bash
tgrep index . --max-filesize 8M
tgrep serve . --max-filesize 8M
tgrep --max-filesize 8M -- "pattern" .
```

#### Memory use on very large repos

`tgrep index` defaults to an external merge sort with a 64 MiB posting buffer.
When the buffer fills, sorted segments spill to disk and are merged into the
index. This bounds posting-buffer memory, not total process memory: file
tables, worker buffers, and decoded content also consume memory.

```bash
tgrep index .                          # external, 64 MiB posting buffer
tgrep index . --index-buffer 16        # smaller buffer, lower peak
tgrep index . --index-strategy=memory  # sort entirely in RAM
```

`--index-buffer` is in MiB and applies only to the external strategy.
`--index-strategy=memory` avoids temporary spill files but holds all postings
in RAM. Both strategies still need a writable index directory.

`tgrep serve` uses the external builder with the default buffer for new
indexes; it does not accept `--index-strategy` or `--index-buffer`.
Large files can be memory-mapped, but files needing decoding or UTF-8 repair
require heap buffers. Use `--max-filesize` to limit admitted file sizes.
See [index-build benchmarks](BENCHMARKS.md#index-build-strategies).

#### Temporary storage and free space

Ordinary `index` and `serve` processes share an exclusive `serve.lock` in the
index directory. Stop a server before running `index` against the same directory;
use the server's `reload` RPC to rebuild without stopping it.
Core API callers sharing an output directory with the CLI must hold the same lock.
After acquiring the lock, both commands recover journaled interrupted index
publications, then remove abandoned numeric `spill-<pid>[-<sequence>].tmp`
artifacts and the known bootstrap, reload, filename, delta, merge, and flush
staging directories. Published index files and unrelated entries are preserved.
Legacy unjournaled backups are left untouched. Invalid or ambiguous recovery
records stop startup rather than guessing which generation to restore.
Linked or unremovable fixed staging entries stop startup before writers can
reuse them. Spill cleanup failures produce warnings; spill writers allocate
fresh names instead of reusing leftovers. Windows files still mapped by readers
are not force-unlinked, including during recovery.
If publication and its rollback both fail, the server preserves the recovery
journal and blocks further publications, including reloads and filename-only
saves. `status` reports that a restart is required; recovery must finish before
any later index can be published. Existing in-memory readers remain available.
Managed shared storage uses its own lifecycle and is not cleaned by this path.

Before extracting content, ordinary builds check available space on the index
filesystem. The estimate is three times candidate-file bytes for external
sorting, or twice for in-memory sorting, plus 1 KiB per candidate path and
64 MiB of headroom. An unavailable file size is charged as 64 MiB. Staged
rewrites also check their known posting and lookup sizes before writing.
These are estimates, not space reservations or worst-case bounds: content,
path lengths, concurrent writers, and filesystem quotas can still cause later
write failures. Destination and spill I/O failures, including permission errors,
stop the build instead of triggering an in-memory retry. An initial preflight
rejection leaves the existing index intact.
Free space or choose `--index-path` on another volume if a check fails. A failed
initial server build reports the error in `status` and leaves queries scanning;
fix the storage issue and reload or restart it to retry.

### Start the server

```bash
tgrep serve .                         # auto-build index if missing
tgrep serve . --index-path /tmp/idx   # custom index location
tgrep serve . --watch-mode poll       # poll without native subscriptions
tgrep serve . --poll-interval 60      # polling cadence after fallback
tgrep serve . --watch-budget 4096     # lower this process's native watch ceiling
tgrep serve . --no-watch              # disable all automatic refresh
tgrep serve . --exclude node_modules  # exclude directories from indexing
```

The server builds the index in the background if none exists and resumes
incomplete builds. Clients scan the filesystem until the full corpus is ready;
`tgrep status` reports indexing progress and hidden-file coverage. Legacy
indexes are upgraded by startup reconciliation. Multiple clients can connect
simultaneously.

Initial and resumed builds save a partial checkpoint after the first bounded
extraction batch, then after approximately 30 seconds of extraction between
checkpoints, and at the end. Restart reuses the checkpoint's indexed paths and
read evidence; edits, deletions, and changed ignore rules are reconciled before
indexed queries are enabled. Termination during publication is recovered under
`serve.lock` on the next start, before scratch directories are cleaned.

The checkpoint cadence is not a hard time limit: the filesystem walk, one
extraction batch, streaming a checkpoint, or final reconciliation can take
longer. Checkpoints stream existing postings into the replacement rather than
loading them into heap, trading additional disk I/O for restart progress.
`--no-watch` retains its full catch-up reads before completion. These guarantees
cover process termination, not storage loss or power-failure durability.

Index builds and server refreshes exclude `.git` directory subtrees by default,
including nested repositories' Git internals. `--hidden` does not override this;
use `--no-ignore` consistently on `index` and `serve` to include them. Explicit
filesystem scans (`--no-index`) retain ripgrep-style hidden and ignore behavior.
Git metadata needed for ignore rules and tracked-file detection is still read.
As in ripgrep, a file a scan cannot read is reported and makes the exit code 2.
On Windows a shared daemon holds a byte-range lock on
`.git/tgrep-daemon-v1.lock`, so `--no-index --hidden` scans of that checkout
report it; add `-g '!.git'` when Git internals are not wanted.

On Windows, replaced index generations stay in `.retired` while readers have
them memory-mapped. Cleanup retries after publication, every minute, and on
startup; journaled uncommitted backups are restored on startup. This does not reclaim
storage already stranded in NTFS's `$Deleted` namespace by older versions.

These tuning options apply only to `tgrep serve`:

| Flag | Default | Effect |
|------|---------|--------|
| `--max-memory <MB>` | 50% of RAM (512 MiB–16 GiB) | Overlay flush threshold for fallback in-memory builds; not a process-wide hard limit |
| `--max-cpu <PERCENT>` | `50` | Size the indexing worker pool for initial, resumed, fallback, reload, and stale-delta builds as a share of logical cores, with at least one worker |
| `--auto-save-mutations <N>` | `5000` | Pending content mutations that trigger a background save |
| `--watcher-queue-cap <N>` | `16384` | Buffered filesystem events; overflow triggers reconciliation |

Initial and resumed external builds use a 64 MiB posting buffer and the
`--max-cpu` indexing pool. Search parallelism is independent: the server does
not change `RAYON_NUM_THREADS` or resize the global search pool. `--max-cpu` is a
worker-count budget, not an OS CPU quota. `--max-memory` applies only to the
exceptional in-memory fallback, which is allowed only before any checkpoint
publication is attempted and never for destination, spill, or disk-space
failures. Existing checkpoint progress is not discarded to enter that fallback.

The server checks for pending saves once a minute. It saves at the mutation
threshold, when filename-only membership changes, or when content changes
remain unsaved for at least ten minutes since startup or the last successful
save. Active builds and flushes defer this check.

Startup watcher traces count filesystem notifications, not confirmed content
edits. Replay re-reads notified files and avoids content-index mutations when
their decoded contents match the indexed fingerprint. Delta-save traces report
the unique candidate paths plus separate scan and live-overlay counts; these
inputs can overlap and do not represent a count of user edits.

#### Staying in step with the filesystem

Automatic refresh has two modes, configured on `tgrep serve`:

| Flag | Default | Effect |
|------|---------|--------|
| `--watch-mode <auto\|poll>` | `auto` | Prefer native notifications with polling fallback, or use polling only |
| `--poll-interval <SECONDS>` | `120` | Minimum wait between managed metadata checks; full rereads wait at least 15 intervals, with cost-based backoff. Legacy polling keeps this interval; range 1-86400 |
| `--watch-budget <N>` | `8192` | Conservative process-local native watch ceiling; range 1-4294967295 |
| `--no-watch` | off | Disable all automatic refresh: native watching, polling, and periodic reconciliation |

In `auto` mode, a watch-budget or native-registration failure releases this
process's watches and switches it to polling until restart. Status reports the
reason. Explicit `poll` mode creates no native subscriptions.

On Linux/Android, the budget counts admitted directories; ignored subtrees do
not consume watches. The OS inotify quota is shared with other processes, so
registration can fail before this budget is reached. Raising `--watch-budget`
does not raise the OS quota. Windows and macOS use one recursive root
subscription and filter ignored events after delivery.

Polling checks filesystem metadata for additions, changes, and deletions.
The next poll waits `--poll-interval` seconds after the previous reconciliation
finishes; scan time and ongoing builds/saves add to the delay. Queries do not
defer polling. Queue overflows and native rescan notifications also request
reconciliation; read-only access events are discarded.

Ordinary (non-shared) native mode reconciles about once an hour to recover missed
notifications.
It waits for a two-minute gap in queries, deferring no longer than four hours.
`--poll-interval` does not change this native safety cadence.

No-change scans do not rewrite the index; changed merges may rewrite it.
Metadata-preserving changes can be missed, and reconciliation is not an atomic
filesystem snapshot. Failures appear in status. Use `--no-index` for current
file contents.

`--no-watch` permits the initial build/startup reconciliation but disables later
refresh. It conflicts with explicitly supplied `--watch-mode`, `--poll-interval`,
and `--watch-budget`. `--watch-mode poll` also rejects an explicit
`--watch-budget`.

### Search

```bash
tgrep -- "pattern" .                    # regex search
tgrep -- "pattern" file1.rs file2.rs     # multiple files/paths
tgrep -- "TODO|FIXME" .                 # alternation
tgrep -- '\w+(?!_test)' .               # backtracking-engine fallback
tgrep -i -- "error" .                   # case-insensitive
tgrep -F -- "Vec<T>" .                  # literal string
tgrep -l -- "MyStruct" .                # filenames only
tgrep -c -- "pattern" .                 # matching lines per file
tgrep -m 5 -- "pattern" .               # at most 5 matching lines per file
tgrep -g "*.rs" -g "*.toml" -- "pattern" .  # multiple globs (OR)
tgrep -t rust -C 3 -- "pattern" .       # Rust files, 3 lines of context
tgrep -e "pattern" -e "also_this" .     # multiple patterns (OR)
tgrep --json -- "pattern" .             # JSON stream
tgrep --vimgrep -- "pattern" .          # editor jump targets
tgrep --stats -- "pattern" .            # query plan and timing
tgrep --no-index -- "pattern" .         # read current files, bypass index
tgrep -U -- 'first\nsecond' .           # multiline match
tgrep -q -- "pattern" .                 # exit code only
tgrep --files .                        # list admitted paths, including binary files
tgrep --files -t rust .                # list Rust files
tgrep --type-list                      # show file types
```

With the default traversal rules, `--files` reads the live server or the local
index instead of walking the repository. The local result is an index snapshot;
use `--no-index` to inspect the filesystem as it exists now. Flags that change
traversal membership or the file-size policy also fall back to a walk.

### Check status

```bash
tgrep status .
```

```
Server status for /src/my-monorepo
  PID:        37980
  Port:       51043
  Files:      152
  Trigrams:   12265
  Cache:      2/50000
  Watcher:    active
  Watch mode: native (requested: auto)
  Watch budget: 8192
  Poll interval: 120s (after completion)
  Reconcile:  idle
  Last successful reconcile: 2m ago
  Reconcile pending: no
  Reconcile overdue: no
  Last reconcile duration: 42ms
  Indexing:   complete
  Hidden coverage: complete
```

`Watcher` refers to native notifications, so it is normally inactive in polling
mode. Refresh fields report fallback reasons, errors, pending work, and elapsed
deadlines. Older servers may omit these fields.

`Indexing: complete` and `Hidden coverage: complete` describe index readiness,
not freshness. An existing index can be queried while startup reconciliation
is still running. Without a server, `status` shows on-disk metadata.

### Count files

```bash
tgrep count-files .              # count candidate text files (no server needed)
tgrep count-files /path/to/repo  # scan a specific repo
```

Counts files admitted by the walk's ignore, visibility, extension, and default
size rules, without reading their contents. The reported "text files" can
therefore include files containing NUL bytes. Prints the count to stdout and
details to stderr:

```
284957
284957 text files (47516 binary skipped, 0 too large, 0 errors) in 1200ms
```

## CLI Flags

These tables describe search flags. Use `tgrep index --help` and
`tgrep serve --help` for subcommand options.

As in ripgrep, a flag may be given more than once, and the last of several
flags that override each other wins: `-n -N`, `-H -I`, `-p --no-heading`,
`-l -c`, `--sort path --sortr path`. An alias that sets some flags can thus be
called with others.

| Flag | Description |
|------|-------------|
| `-i, --ignore-case` | Case-insensitive matching (the last of `-i`, `-s` and `-S` wins) |
| `-s, --case-sensitive` | Force case-sensitive matching (the last of `-i`, `-s` and `-S` wins) |
| `-S, --smart-case` | Case-insensitive when the patterns contain literals and none are uppercase (the last of `-i`, `-s` and `-S` wins) |
| `-F, --fixed-strings` | Treat pattern as a literal string |
| `-w, --word-regexp` | Require non-word characters or text boundaries on both sides of the match; overrides earlier `-x` |
| `-v, --invert-match` | Show lines that do NOT match |
| `-o, --only-matching` | Print only the matched parts |
| `--match-context <N>` | Like `-o`, with up to N Unicode characters on each side of each match on its line. Nearby excerpts may overlap. Columns and byte offsets still identify the match. JSON keeps its full-line events. |
| `-e, --regexp <PAT>` | Additional pattern (repeatable for OR); may start with a dash |
| `-f, --file <FILE>` | Read patterns verbatim, one per line; blank lines are empty patterns (repeatable) |
| `-U, --multiline` | Enable multiline matching (`.` still excludes `\n`) |
| `--multiline-dotall` | Make `.` match `\n`; implies `-U` |
| `-n, --line-number` | Show line numbers (default: on when stdout is a terminal) |
| `-N, --no-line-number` | Suppress line numbers |
| `-c, --count` | Count matching lines per file |
| `-l, --files-with-matches` | Print only filenames |
| `--files-without-match` | Print files that do NOT match |
| `-q, --quiet` | Suppress output; exit code only |
| `-m, --max-count <N>` | Limit matching lines per file (see [Match limits](#match-limits)) |
| `--max-results <N>` | Stop after the file in which the N-th matching line is found (see [Match limits](#match-limits)) |
| `-g, --glob <GLOB>` | Filter files by glob pattern, case-sensitive (repeatable); overrides `-t`/`-T` |
| `--iglob <GLOB>` | Case-insensitive glob filter (repeatable) |
| `--glob-case-insensitive` | Treat all `-g` globs as case-insensitive |
| `-t, --type <TYPE>` | Filter by file type (`rust`, `py`, `js`, …; repeatable). `all` stands for every type, also with `-T` |
| `-T, --type-not <TYPE>` | Exclude a file type (repeatable); the last `-t`/`-T` matching a file wins |
| `--type-add <SPEC>` | Add/extend a type, e.g. `--type-add 'web:*.html'` |
| `--type-clear <TYPE>` | Remove a type's definitions given before it |
| `--type-list` | Print all supported file types (reflects `--type-add`/`--type-clear`) |
| `--files` | List admitted paths without content checks; includes binary files. Exits 1 if there are none, 2 after an error |
| `-A, --after-context <N>` | Lines of context after match |
| `-B, --before-context <N>` | Lines of context before match |
| `-C, --context <N>` | Lines of context before and after |
| `--heading / --no-heading` | Grouped vs flat output |
| `-H, --with-filename` | Show filenames (default: on unless a single file was named) |
| `-I, --no-filename` | Suppress filenames in output |
| `--json` | ripgrep-compatible JSON stream (one object per line) |
| `--vimgrep` | Vim-compatible `file:line:col:content`, one row per match |
| `--color auto/always/never` | Color mode control |
| `-0, --null` | Follow every printed file path with a NUL byte instead of its separator, in all output modes except JSON (for xargs) |
| `--trim` | Trim leading ASCII whitespace from printed lines (JSON lines are unchanged) |
| `-., --hidden` | Include hidden files and directories |
| `--no-ignore` | Don't respect `.gitignore` or `p4ignore.ini` files |
| `-a, --text` | Search binary files as if they were text |
| `--binary` | Search binary files, reporting a note instead of their contents |
| `--content-eligibility extensions/content` | `content` admits text behind the binary-extension heuristic; uses only a matching managed view (see below) |
| `-u, --unrestricted` | Unrestricted: `-u` = no-ignore, `-uu` = +hidden, `-uuu` = +binary |
| `--max-filesize <SIZE>` | Skip files larger than `SIZE` (`K`/`M`/`G` suffixes); default 64M |
| `--no-max-filesize` | Apply no size limit, as ripgrep does |
| `-L, --follow` | Follow symbolic links |
| `--no-messages` | Suppress error messages about unreadable/missing paths |
| `--no-index` | Read files from disk, bypassing the server and index; normal filters still apply |
| `--shared` | Require a registered shared view for queries (otherwise scan); on `serve`, opt into the repository daemon |
| `--exclude <DIR>` | Exclude directory from indexing (repeatable); `index` and `serve` only, not accepted by a search |
| `--stats` | Print query plan and candidate stats |
| `--index-path <DIR>` | Custom index directory |

**Pattern matching**

| Flag | Description |
|------|-------------|
| `-x, --line-regexp` | The pattern must match a whole line; overrides earlier `-w` |
| `-P, --pcre2` | Use the backtracking engine (lookaround, backreferences) |
| `--engine <auto\|default\|pcre2>` | Pick the regex engine explicitly; `auto` falls back to `pcre2` |
| `--pcre2-version` | Print the backtracking engine in use and exit |
| `--no-unicode` | Disable Unicode-aware character classes |
| `--regex-size-limit <SIZE>` | Cap the compiled regex size (`K`/`M`/`G` suffixes) |
| `--dfa-size-limit <SIZE>` | Cap the regex DFA cache size |
| `-r, --replace <TEXT>` | Replace each match; `$1`/`${name}` expand capture groups |
| `--passthru` | Print every line, matching or not; overrides `-A`/`-B`/`-C` and is overridden by them, the last one wins |
| `--stop-on-nonmatch` | Stop searching a file at its first non-matching line |

`--engine auto` (the default) uses Rust's `regex` crate, with fallback to
`fancy-regex` for lookaround and backreferences. `-P` and `--engine pcre2`
select `fancy-regex`, not the PCRE2 library; they do not promise full PCRE2
syntax compatibility.

Each `-e` or `-f` pattern has its own inline-flag scope: `(?i)` in one does
not make the others case-insensitive. Smart case considers all supplied patterns
together, counting literal characters rather than escapes such as `\S` or
Unicode property names. With `-F`, every pattern character is literal.

Patterns from every `-e` and `-f` accumulate in command-line order, including
those given after the `search` subcommand. Case flags do not accumulate: as in
ripgrep, the last of `-i`, `-s` and `-S` decides.

With `--json`, `-r` leaves `lines` and each submatch's `match` text and offsets
pointing at the source, and adds the expanded text as the submatch's
`replacement`, as ripgrep does.

Pattern files preserve leading and trailing whitespace and accept LF or CRLF
line endings. A blank line supplies an empty pattern that matches every input
line. An empty file supplies no patterns: the search produces no output and
exits 1, unless `-e` supplies another pattern or `-v` inverts the selection.

**Output formatting**

| Flag | Description |
|------|-------------|
| `--column` / `--no-column` | Show the 1-based column of the first match |
| `-b, --byte-offset` | Show the byte offset of the line (or match, with `-o`) |
| `-M, --max-columns <N>` | Omit lines longer than `N` bytes |
| `--max-columns-preview` | Show a truncated preview instead of omitting |
| `--count-matches` | Count matches rather than matching lines |
| `--include-zero` | With `-c`, also print files with a count of `0` |
| `-p, --pretty` | Alias for `--color always --heading -n` |
| `--context-separator <SEP>` | Separator between context groups (default `--`) |
| `--no-context-separator` | Print no separator between context groups |
| `--field-match-separator <SEP>` | Separator between match fields (default `:`) |
| `--field-context-separator <SEP>` | Separator between context fields (default `-`) |
| `--path-separator <SEP>` | Rewrite the separator in printed paths |
| `--sort <KEY>` / `--sortr <KEY>` | Sort by `path`/`modified`/`accessed`/`created`/`none` |
| `--sort-files` | Shorthand for `--sort path` |
| `--line-buffered` / `--block-buffered` | Force line- or block-buffered stdout |

**Encoding**

| Flag | Description |
|------|-------------|
| `-E, --encoding <LABEL>` | Decode as `LABEL` (e.g. `utf-16le`, `latin1`, `sjis`); `none` disables BOM sniffing and transcoding |
| `--no-encoding` | Restore BOM-sniffing auto-detection |

By default, a UTF-8/UTF-16LE/UTF-16BE BOM selects decoding; otherwise files are
treated as UTF-8. A BOM overrides a named encoding, but not `-E none`.
Any non-`auto` encoding bypasses the index and server. Invalid UTF-8 is still
repaired, including with `-E none`; this is not raw-byte matching.

**File walking**

| Flag | Description |
|------|-------------|
| `--max-depth <N>` | Limit directory recursion depth |
| `--one-file-system` | Don't cross file-system boundaries |
| `--ignore-file <FILE>` | Read extra ignore rules from `FILE` (repeatable) |
| `--ignore-file-case-insensitive` | Match `--ignore-file` rules case-insensitively |
| `--no-ignore-dot` | Ignore `.ignore` files |
| `--no-ignore-exclude` | Ignore `.git/info/exclude` |
| `--no-ignore-files` | Ignore any `--ignore-file` arguments |
| `--no-ignore-global` | Ignore the global gitignore |
| `--no-ignore-parent` | Ignore rules from parent directories |
| `--no-ignore-vcs` | Ignore `.gitignore` files |
| `--no-ignore-messages` | Suppress errors about malformed ignore files |
| `--no-require-git` | Apply git ignore rules outside a git repository |
| `-j, --threads <N>` | Filesystem walker threads; does not set the regex-search or server worker pool |

**Accepted for compatibility**

`--mmap`/`--no-mmap` (tgrep chooses memory mapping automatically), `--crlf`/`--no-crlf`
(a trailing `\r` is always stripped), `--no-config` (tgrep reads no config
file), and `--colors <SPEC>` (colors are not yet configurable) are accepted and
ignored so ripgrep command lines keep working. `--debug`/`--trace` imply
`--stats`.

For indexed content searches, `--stats` reports **Raw candidates** before
path, visibility, glob, and type filters, and **Candidates** after those filters
but before size checks, reads, or matching. **`no index narrowing`** means the
raw set covers the entire nonempty index. **`(via server)`** describes transport,
not index effectiveness. Older servers may omit candidate statistics.

`-z/--search-zip` is **not** supported and exits with code `2` rather than
silently reporting no matches in compressed files.

> **Note:** `-L` means `--follow` (as in ripgrep). Use the long
> `--files-without-match` for the non-matching-files listing.

### Patterns and paths

Without `-e`/`-f`, the first positional argument is the pattern and the rest are
paths. As soon as `-e` or `-f` supplies a pattern, **every** positional becomes
a path, matching ripgrep:

```bash
tgrep -e needle .            # searches for "needle" under .
tgrep -e needle -e other .   # both patterns, still just one path
```

Use `--` before a positional pattern that starts with `-` or is a subcommand
name, such as `serve` or `index`. Quoting alone does not prevent subcommand
parsing. Put all flags before `--`:

```bash
tgrep -F -- serve .
```

### File types and globs

`-t`/`-T` selections and `--type-add`/`--type-clear` definitions apply in
command-line order, as in ripgrep, including flags given after `search`:

- When several `-t`/`-T` selections match a file, the last one decides:
  `-T rust -t rust` searches Rust files, while `-t rust -T rust` searches none.
- `--type-clear` removes a type with every definition given before it. A later
  `--type-add` defines the type afresh, while selecting a cleared type that was
  not redefined is an error. `--type-list` reflects the same order.
- Globs take precedence over types. A file that matches a `-g`/`--iglob` glob
  is included or excluded by that glob alone, and when any positive glob is
  given, a file matching none of them is excluded. `-t`/`-T` decide only the
  files that globs leave open, so `-t rust -g '*.txt'` searches `.txt` files.
- A glob that contains a `/` is relative to the current directory, not to the
  path being searched: `tgrep -g 'src/*.rs' foo src` searches `src/main.rs`.
  For a path outside the current directory, start the glob with `**/`. A glob
  without a `/` matches a name at any depth.

Servers and shared daemons from releases that predate ordered filters cannot
answer searches whose result depends on this order; those searches fall back
with a diagnostic. Clients from those releases keep their old filtering when
they search a newer server.

### Output defaults

tgrep matches ripgrep's context-dependent defaults rather than fixed ones:

- **Line numbers** are on only when stdout is a terminal. Piping to another
  command drops them, so `tgrep needle . | cut -d: -f1` behaves the same as it
  does with ripgrep. `--column`, `--vimgrep` and `-p` turn them back on;
  `-b` and `-A/-B/-C` do not.
- **Filenames** are shown unless you named exactly one *file*. A directory
  argument always shows them. `-H`/`-I` override either way.
- **Paths** are printed by appending onto the argument you typed: the argument
  survives verbatim and only the appended part uses the platform separator. So
  `tgrep needle src/` prints `src/main.rs` while `tgrep needle src` prints
  `src\main.rs` on Windows. `--path-separator` rewrites every separator.

### Match limits

`-m/--max-count` limits matching lines, not individual matches. All matches
on an admitted line are reported. With `-U`, the unit is a contiguous block
of lines covered by matches, so a multiline match is not cut short.

As in ripgrep, lines in the after-context of the last admitted line are
reported and counted as matches if they match, so `-m` with `-A` or `-C` can
give more matching lines than the limit. They do not extend the context. This
does not apply to a pattern that runs on `fancy-regex` (`-P`, lookaround or
backreferences), `--passthru`, `--stop-on-nonmatch`, or `-U` with a pattern
that can match a line end or has an anchor such as `^` or `$`.

tgrep reads a whole-file buffer even with `-m`; its `bytes_searched` statistic
can therefore exceed ripgrep's.

`--max-results` limits matching lines across the whole invocation, which
ripgrep has no flag for. Files are reported whole: the search ends after the
file that brings the total to the limit, so a few more lines than the limit
can be printed. The lines counted are those of the source: a multiline match
counts every line it covers, however it is printed, and so do the matching
lines of a binary file that is reported with a note. A server stops reading
candidate files at that point too,
which keeps a broad query on a large tree fast; a shared daemon and a search
with `--sort` search every candidate and apply the limit to the result. It
cannot be combined with `-l`, `--files-without-match`, `-c`,
`--count-matches`, `-q` or `--files`.

### JSON statistics

`--json` emits ripgrep-shaped `begin`, `match`, `context`, `end`, and `summary`
records. Result paths, contents, offsets, submatches and match/line counts do
not depend on whether an index was used. Statistics describe the work of the
selected backend, not an imaginary full scan:

- `searches` counts eligible files actually searched, including candidates
  that produced no rows. Indexed routes can search fewer files than a scan.
- `bytes_searched` sums those files' existing buffer-byte counts (the binary
  detection offset when applicable). It is not physical disk I/O: cached
  content still counts, index construction is excluded, and whole-buffer
  matching can count more bytes than ripgrep with an early match limit.
- Each `end` has one search and that file's bytes. Summary work totals also
  include searched files without an `end`; they are not inferred from output.
- `searches_with_match`, `matches`, and `matched_lines` describe emitted
  matching results. `bytes_printed` counts serialized `begin`/`match`/`context`
  bytes, including newlines; `end` and `summary` exclude themselves. Summary
  printed bytes are the sum of the per-file `end` values.

Elapsed timings are diagnostic, not equality-comparable output. tgrep's
per-file elapsed measures the client writer's file-output interval; summary
`stats.elapsed` equals `elapsed_total`, the writer's invocation-wide wall time.
Ripgrep instead aggregates per-search elapsed into summary `stats.elapsed`,
which is distinct from its wall-clock `elapsed_total`. These timing conventions
are unchanged; neither proves a search backend or the work done.

JSON clients request per-file search-work statistics from ordinary and shared
servers. A server too old to supply them is not used for JSON output: an
ordinary connection falls back to the local index, and a shared connection
that rejects the request falls back to scanning, with the usual diagnostics.
Non-JSON requests retain their existing protocol behavior.

### Multiline matches

`-U/--multiline` allows matches across line boundaries and prints every covered
line. `--vimgrep` reports one row per match, on its starting line.
Adjacent matches remain separate for `-o`, `--vimgrep`, `--count-matches`
and JSON submatches.
`--count-matches` counts each original regex match once, after applying `-m`,
even when the match spans several lines. This does not depend on `--stats`;
`-c` retains its matching-line count and `-v` counts selected non-matching lines.
Server `-c` and `--count-matches` requests return one count or path row per
matching file, rather than transmitting every matching line, span and column.
`--stats` still reports the original match and matched-line totals; it does not
restore unused line detail. Counts therefore do not consume reply space
proportional to matching content, but remain subject to the same response limit.
Server `-l` returns one path row per file and, without `--stats`, stops at the
first match in each file.
Ordinary older servers that ignore `-c` projection retain line-row counting.
Shared servers that reject the new option, and servers without metadata needed
for `--count-matches`, fall back with a diagnostic. Malformed projected counts
or incomplete match totals are rejected before any counts are printed.
Without `-r`, tgrep reports columns relative to each printed line, whereas
ripgrep repeats the starting column on continuation lines.

With `-r`, each block of lines joined by matches is rewritten as a whole, as in
ripgrep: the rewritten text replaces the block, so a match that spans lines can
become a single line, and `-o` prints the expanded replacement of each match.
Line numbers and columns of the rewritten lines follow ripgrep, which numbers
them consecutively from the block's first line and repeats its starting column.
A block whose rewrite is empty prints nothing. With context, a file that then
prints no lines at all still adds a `--` under `--sort` or `-j1`, or on a single
CPU, as ripgrep's one-file-at-a-time search does; otherwise it adds none, as in
ripgrep's parallel search.
Servers and shared daemons that predate this rendering are bypassed with a
diagnostic.

`--json` reports a multiline match as one `match` event per covered line,
while ripgrep emits a single event whose `lines.text` holds the whole block.
With `-r`, the first of these fragments carries the whole replacement and the
others an empty one.

### Binary files

A file is treated as binary if its decoded content contains a NUL byte:

- Binary files found by walking a directory are **skipped silently** — they
  appear in neither the output, `-l`, `-c`, nor `--files-without-match`.
- A binary file **named explicitly** on the command line reports a note:
  `bin.dat: binary file matches (found "\0" byte around offset 7)`.
- `--binary` promotes traversal to the explicit behaviour, so binary files are
  searched and summarised with that note.
- `-a`/`--text` disables binary detection entirely and prints matches as text.
- `--json` has no note. As in ripgrep, the matching lines are emitted as
  ordinary `match` events and the file's `end` message carries
  `binary_offset` — the offset of the first NUL — so a consumer can still tell
  a binary hit apart from a text one. `stats.bytes_searched` stops at that
  offset rather than counting the whole file.

tgrep also skips known binary extensions during directory content searches
and indexing, unlike ripgrep. For searches, `--binary` and `-a` lift this
restriction and bypass the index; they do not change what `index` or `serve`
indexes. `--files` lists binary paths too.

`--content-eligibility content` is the explicit ripgrep-parity alternative for
managed shared views. It drops only the extension heuristic: files are still
classified by content, so NUL-containing files stay excluded as binary, and
ignore, hidden, size and filename rules are unchanged. It is indexed only by a
managed v2 view attached with the `content-only` eligibility profile (see
[SHARED_WORKTREE_INDEXES.md](SHARED_WORKTREE_INDEXES.md#content-eligibility-profiles)).
It bypasses ordinary servers and local indexes, which use the extension rule.
Any profile mismatch, in either direction, produces the usual shared-fallback
warning and a filesystem scan using the requested rule. The default,
`extensions`, keeps the behaviour above. `index` and `serve` reject the flag.

### Flags that bypass the index

`index` and `serve` include hidden, **non-ignored** files by default.
`--hidden` is accepted on either command but is redundant. Ordinary queries
still hide hidden files and directories; `-./--hidden` includes them using the
index or server, for content searches and `--files`. Visibility is relative to
the requested search root and includes Windows hidden attributes. Ignore rules
inside hidden directories remain active. The configured index directory,
including its staging and retired generations, is always excluded from indexing
and query filesystem walks.

Flags that widen or re-interpret the indexed corpus still walk the tree:
non-`auto` `-E/--encoding`, `-a/--text`, `--binary`, and ignore-disabling flags
such as `--no-ignore`. Explicit file arguments also bypass the index.

For content searches, `--follow`, `--one-file-system`, `--ignore-file`, and
`--ignore-file-case-insensitive` do **not** trigger fallback: indexed searches
ignore them. Add `--no-index` to apply them. `--files` falls back to walking
for these options automatically. `index` and `serve` reject these traversal options,
`--max-depth`, and individual `--no-ignore-*` discovery switches.

Both positive and negative `--glob`/`--iglob` patterns filter the indexed corpus
when a compatible index or server is available, for content searches and
`--files`. Positive globs such as `--glob '*.ts'` do not reinclude ignored files
in indexed mode. Use `--no-index` when those matches are needed: filesystem
scans retain ripgrep-style glob overrides, which can reinclude ignored files.
Negative globs, such as `--glob '!.git'`, exclude entire matching directory
subtrees. `--hidden` never disables ignore rules.

Incomplete indexes and legacy indexes without hidden-file coverage fall back
to scanning. Rebuild with `tgrep index .` or let a current server reconcile
them. Older servers without coverage support also cause fallback.

Older binaries reject the new content-index format. To downgrade, rebuild
with the older binary, preferably at a separate `--index-path`.

### Invalid UTF-8

ripgrep can search raw bytes; tgrep searches decoded text, replacing invalid
UTF-8 sequences with `U+FFFD`. A pattern can match those replacement characters.
For UTF-8 repair, text-output columns and byte offsets are mapped back to the
source bytes.

JSON output follows ripgrep for invalid UTF-8: such a line is emitted as base64
`lines.bytes` of the original source bytes, with submatch offsets into those
bytes and each submatch as `text` when valid UTF-8, otherwise `bytes`.
`lines.text` keeps each line's own terminator, including `\r\n`.
Paths are always emitted as `path.text`.
Transcoded encodings use decoded-text offsets rather than original byte
positions; offsets also exclude stripped BOM bytes.

### File size limits

Directory searches and indexing skip files larger than **64 MiB** by default;
ripgrep has no default limit. These files are absent from the index and its
filename listing, so their matches will not appear.

Use `--max-filesize` to choose another bound, or `--no-max-filesize` to remove
it. Rebuild or serve the index with the same setting; an uncapped query cannot
recover paths that a capped index never recorded. Use
`--no-index --no-max-filesize` to scan without either restriction.

A directly named file ignores the inherited cap, but respects an explicit
`--max-filesize`: `tgrep -- pattern ./huge.log` searches that file regardless
of its size.

### Exit codes

Same as ripgrep:

| Code | Meaning |
|------|---------|
| `0` | At least one match was found |
| `1` | No matches |
| `2` | An error occurred (e.g. a path could not be read) |

A match plus an error yields `2`, unless `-q` is set, which yields `0`.

A reader that closes the output early, as `| head` does, ends the search
quietly, as in ripgrep. Nothing is reported, and the path whose results were
cut off counts as a match.

An ignore file that fails to parse is *not* one of these errors. Like ripgrep,
tgrep reports it on stderr, skips the offending rule and carries on, leaving the
exit code determined by the search alone. Suppress the message with
`--no-ignore-messages`, or with `--no-messages`, which covers it as well.

## How It Works

1. **Indexing** walks the repository with ignore rules, including root-level
   `p4ignore.ini`, and filters by size and binary extension. It decodes files,
   checks the first 8 KiB for NUL bytes, and extracts overlapping three-byte
   trigrams in parallel. Sorted postings map trigrams to candidate files.
2. **Querying** decomposes regex literals into trigram lookups, intersects or
   unions posting lists, and verifies candidates with the full regex engine.
   Concatenations retain alternation constraints: `React\.(useImperativeHandle|useReducer)`
   intersects the prefix's candidates with the union of the branches' candidates,
   without expanding combinations of multiple alternations.
   Inline case flags participate in planning; unsupported constructs use
   conservative plans rather than excluding possible matches. Case-insensitive
   fixed strings use the same Unicode-aware planning after escaping regex
   syntax. Both paths require only trigrams safe for the index's ASCII folding;
   if none remain, all indexed files are candidates.
3. **Serving** combines a memory-mapped `IndexReader` with a mutable `LiveIndex`
   overlay in `HybridIndex`. Updates take precedence over disk entries.
   Clients use JSON-RPC 2.0 over newline-delimited TCP on loopback, with one
   thread per connection. Shared read locks allow concurrent queries but can
   contend with writers. A `search` request with `"stream": true` is answered
   in several lines with the same `id`: results marked `"partial": true`, each
   with the rows of the candidates searched since the last one and the
   `candidates` and `searched` counts so far, then the final result with the
   remaining rows. The CLI asks for this when it prints one file's rows after
   another, and prints each part as it arrives. `"max_results": N` ends the
   search after the file in which the N-th matching line is found, and the
   final result then carries `"truncated": true`.

The server's content cache is limited to 50,000 entries and 1 GiB of decoded
content, with a 64 MiB per-entry limit. `--files` combines content-index paths
with a filename-only sidecar for admitted paths without searchable content.

### Ordinary server authentication

Starting with 1.3.4, `tgrep serve` creates a fresh credential on each start
and publishes it atomically in the index directory's owner-only `serve.json`.
Startup fails if the file cannot be protected. Keep it out of logs, source
control and diagnostic bundles. The CLI verifies the file's ownership and
permissions and authenticates automatically; launch and query flags are unchanged.

**Stop older servers and restart them with the updated binary.** Upgrading
the client alone does not protect an already running server. Current clients
ignore legacy or unsafe discovery records and use the local index or scan
instead. Older clients cannot query the updated server directly.

Direct ordinary RPC clients must include the private `authorization` string
from that file at the top level of **every** request, including `status`,
`files`, `search` and `reload` on a reused connection. The server rejects
missing or invalid credentials before dispatch and closes the connection.
Check `instance` on every response, including streamed parts; it identifies
the server but is not a credential. Shared daemon protocols are separate.

### Shared repository daemon (opt-in)

An agent runtime can explicitly attach linked Git worktrees to one repository
daemon. They share an immutable committed-tree index and keep private overlays.
Ordinary `serve`/`index` and unattached queries retain their existing behavior.
Do **not** point ordinary servers at a shared `--index-path`.
**New shared-daemon integrations should use
[managed v2](#managed-shared-lifecycle-opt-in)** with an explicit
`--shared-policy <FILE>` and the managed client lifecycle.

#### Legacy v1 (deprecated, still supported)

Shared daemon v1 is **deprecated as of tgrep 1.2.1**, not removed.
Omitting `--shared-policy` still selects v1 and emits one deprecation warning
on stderr per daemon startup; stdout and protocol JSON are unchanged.
Existing v1 clients retain the **retain-all, fixed-pin** contract below.
This is staged retirement, not a silent switch to v2 or an implicit storage
migration. No removal date or release is set.

```bash
mkdir /trusted/external/tgrep-cache
tgrep serve --shared /repo --shared-storage /trusted/external/tgrep-cache
# In another terminal (the runtime owns the foreground daemon's supervision):
tgrep shared attach /worktrees/session-a --revision <starting-commit> --lease <session-a-token>
tgrep shared attach /worktrees/session-b --revision <starting-commit> --lease <session-b-token>
tgrep status /worktrees/session-a
tgrep -- 'pattern' /worktrees/session-a/src
tgrep --files /worktrees/session-b
tgrep shared refresh /worktrees/session-a --lease <lease-from-attach> --changed src/file.rs
tgrep shared refresh /worktrees/session-a --lease <lease-from-attach> --full
tgrep shared detach /worktrees/session-a --lease <lease-from-attach>
```

`attach` returns JSON with the caller's **lease**, view ID, exact generation key,
requested commit and readiness. Wait for `"ready": true` in `status`; attaching
does not expose the base before reconciliation. Use a unique caller-owned
`--lease` token (1-128 ASCII letters, digits, hyphens or underscores) per logical
attachment and retain it **before** sending the request. Retrying that token with
the same root/revision/profile returns the original attachment without consuming
another lease, even if symbolic `HEAD` moved or the lease budget is full. A lost
response can also be recovered by `detach --lease` without knowing the view ID.
Reusing a live token with another root or revision is rejected.
Without `--lease`, the CLI generates a token and prints it on stderr before the
request; capture it and pass it explicitly on retry. Independent compatible
attachments use different tokens and share the view. The last detach removes only that
instance/view's registration, not another worktree or the daemon. Leases do not
expire automatically; the runtime must release them or restart the daemon.
Marker cleanup failures do not prevent lease release: detach reports
`registration_warning` and leaves unrecognized/corrupt metadata for safe scan fallback.
Before removing a worktree, detach all its leases and let in-flight operations
finish. On Windows, retained root handles prevent removal while the view is live.
An attached view stays pinned across commits/checkouts. Selecting another tree
for the same root requires releasing **all** its leases first; incompatible
reattachment is rejected before building or publishing a generation.

Attachment is the opt-in: subsequent normal search, `--files`, and `status`
discover a versioned registration in the worktree's Git metadata, including from
subdirectories. Merely running the daemon does not attach other roots. Nested
Git repositories/worktrees are discovery boundaries. `--shared` on a query
explicitly requires shared discovery; missing, stale, not-ready, wrong-protocol,
or incompatible registrations **scan the filesystem**, never a legacy index or
bare base. `status` reports those errors instead of displaying legacy status.
An explicit `--index-path` retains legacy intent unless `--shared` is also set
(then queries scan). `--no-index` always reads the filesystem.
An attached CLI invocation discovers its daemon once per worktree and reuses
that client for every path argument, revalidating the view with `lookup`.
Legacy v1 discovery validates the repository with three Git processes. Managed
v2 discovery reads the gitfile, `commondir` and markers instead of running Git,
and proceeds only when the canonical common-directory identity matches the
registration bound by the daemon's owner-only credential; otherwise it falls
back to Git discovery. Daemon lookup/search/files/status reuse the attached
identity with filesystem boundary/gitfile/common-directory checks and launch no
Git subprocesses.
Queries open candidates through the view's retained root handle and verify that
identity before and after snapshot callbacks, including empty and filename-only
results. Replacing the root closes readiness rather than mixing old candidates
with a new directory. Daemon readiness also stays closed until reconciliation
and checkpoint publication have both finished.

The v1 profile is raw-Git-blob automatic decoding, tracked regular files and a
64 MiB size cap. Worktree reconciliation separately applies local ignores,
hidden visibility, binary classification, and filename-only membership.
Search/types/globs/output flags reuse the ordinary matching/output code.
Positive indexed globs do not reinclude ignored paths; use `--no-index` for
filesystem glob overrides. Explicit files, non-default encoding/size/traversal
options, `--no-ignore` variants, `--text`, `--binary`, `--follow`,
`--one-file-system`, `--ignore-file`, passthru, files-without-match and zero-count
output scan with a diagnostic rather than claiming incompatible coverage.

**Legacy v1 freshness:** native notifications close readiness as they arrive;
bounded hints are an optimization, not proof that all events arrived. Every automatic
mode also fully reconciles after `--poll-interval` seconds (default 120, measured
after completion). Native registration failures/budget exhaustion fall back to
polling. `--watch-mode poll` skips native registration; `--no-watch` disables both
automatic modes after initial reconciliation, leaving refresh to the runtime.
`refresh --changed` returns `processed_epoch`; this acknowledges those changes,
not an atomic filesystem snapshot. `refresh --full` also detects missed
same-size/restored-mtime changes and Git/ignore configuration changes.
Persistent reconciliation failures retain not-ready/last-error status and retry
with completion-based exponential delays from 1 to 30 seconds. Explicit refresh
bypasses and resets this backoff; a successful repair resets it too. Status includes
attempt counts, consecutive failures and the current retry delay.
Native registration and event filtering include searchable nested `.tgrep`
directories; only the root `.tgrep` storage directory is excluded.

The daemon bounds views (default 32, `--shared-max-views`), leases (256,
`--shared-max-leases`), native watches (8192, `--watch-budget`), and hint slots
(16384, `--watcher-queue-cap`). Watch/hint budgets are partitioned equally by
the configured maximum views; unused shares are not borrowed. There is one
index/reconcile worker, two independent query workers, bounded connection and
work queues, 1 MiB requests and 64 MiB responses. Queries search on their own
thread pool, so they never wait for threads held by reconciliation, although
they still share CPU and disk with it. There is no content cache.
The response limit is enforced while producing individual match/context rows,
file paths and statistics, including JSON escaping and envelope overhead, and
again during final serialization. Daemons advertising `paged_results` (v1) or
the `paged-results` capability (managed v2) split a large search or `--files`
result into pages of at most that size, ending a page after about a minute of
work; clients request each `next_page` cursor in path order and merge the rows.
Each page reads the then-current snapshot, so a multi-page result is
eventually consistent. Only a single file whose rows exceed the limit, or a
daemon without paging, fails explicitly, and CLI queries then scan;
generation mappings and private posting memory still scale with admitted data.
Daemons advertising `filtered_files` (v1) or the `filtered-files` capability
(managed v2) also apply `--glob`/`--iglob` and `-t`/`-T` to a `--files` listing
before sending it; an older daemon sends the whole scope and the client filters
it.

Storage must already exist, be trusted and outside **all** registered worktrees,
Git metadata and index snapshots. It contains separate `bases` and `overlays`
trees. Each successful reconciliation saves only the private delta with its
exact base/root key. Restart the same daemon, then reattach with the same starting
revision: old leases/instance IDs are invalid and restored checkpoints undergo
full validation before readiness. Corrupt checkpoints/generations are explicit
errors, not base-only results. Published generations/checkpoints are retained:
the **v1 store has no online GC**, automatic migration, or checkpoint eviction.
Shared JSON RPC requires UTF-8 canonical worktree roots; unsupported roots,
including symlink aliases to them, fail before attachment or generation publication.

Sharing avoids repeated trigram extraction, not all content reads. Tests measure
three identical **tracked** files as three reads/decodes and **zero** private
extractions. A linked worktree additionally reads/decodes and extracts its ordinary
`.git` pointer file once, for totals of four reads and one private extraction;
that file participates in `--hidden` searches and filename listings, unlike a
real `.git` metadata directory. Four CRLF-transformed files need **four** private
extractions, plus one for a linked worktree's gitfile (five total). Full no-op
verification reuses those overlays with zero new extractions. Smudge/encoding
transformations may similarly require full overlays. See the [wire contract and design](SHARED_WORKTREE_INDEXES.md#daemon-wire-contract-v1)
for generic runtime integration.

### Managed shared lifecycle (opt-in)

**Recommended for new shared-daemon integrations.** Managed v2 adds owner
lifetimes, optional base advancement and reference-aware reclamation. Start it
with a complete [managed policy](SHARED_WORKTREE_INDEXES.md#managed-policy):

```bash
tgrep serve --shared /repo --shared-storage /trusted/external/tgrep-cache \
  --shared-policy /trusted/managed-policy.json
tgrep shared manage /repo hello
tgrep shared manage /repo namespace.status
tgrep shared manage /repo maintenance.status
```

The policy selects `managed` storage or `compatibility-retain-all`. Managed
generations/checkpoints live in an isolated namespace with a transactional
catalog and OS-backed reader protection. Old binaries and unguarded core readers
cannot open its data, even when files are renamed to legacy names. Compatibility
mode supports v1 clients but **never collects legacy generations**. Storage mode
is immutable; omitting `--shared-policy` still selects the deprecated, supported
v1 daemon, not managed v2.
Ordinary indexing, non-Git directories and unborn repositories are unchanged.

A managed daemon authenticates every RPC with a rotating per-daemon credential
stored in an owner-only file; loopback and public namespace IDs alone do not
authorize access. The CLI handles this automatically. Direct clients follow
the [per-user authentication contract](SHARED_WORKTREE_INDEXES.md#per-user-rpc-authentication).

A generic managed client persists its operation and lease tokens, prepares an
instance-bound owner, holds the issued guard with `tgrep shared owner-hold`,
registers that claim, then calls `views.attach` through `shared manage`. Operations
are asynchronous: inspect their receipts and wait for a reconciled ready view.
After attachment, normal search and `--files` discover that view. Do not use
the v1 `shared attach` command to create a managed lease.
A typed owner-hold failure before its `holding:true` handshake is one
`{"ok":false,"error":...}` stdout line; retry the same claim only as the
client contract linked below specifies.
The [v2 client contract](SHARED_WORKTREE_INDEXES.md#managed-client-contract)
specifies complete request shapes, recovery and token acknowledgement.

To migrate an existing integration, implement that client contract rather than
only adding a startup flag. Detach all v1 leases and drain in-flight operations
and root handles before stopping the v1 daemon. Start v2 with the explicit
policy above, establish fresh ownership and tokens, and attach the intended
exact revision through the managed lifecycle. Enabling v2 does not convert
existing v1 stores or authorize their collection; legacy storage remains
retain-all.

Managed reconciliation verifies files in bounded parallel batches, with shared
namespace-wide CPU, input-byte and parent-handle admission.
Namespace operation-worker limits do not need to be raised. Exact checkout bytes,
identity checks, cancellation and final readiness gates are preserved; clean Git
status never replaces first-attachment verification. Receipts and status expose
[phase timings and resource counters](SHARED_WORKTREE_INDEXES.md#bounded-managed-reconciliation).
Ancestor-ID comparisons detect observed substitutions, but are not lifetime
pins: IDs may be reused after batch handles close. Reconciliation retains its
per-read containment and publication-epoch checks, not an atomic filesystem
snapshot or uninterrupted ancestor-lifetime guarantee.
A [same-binary Windows/ReFS measurement](SHARED_INDEX_BENCHMARKS.md#large-checkout-reconciliation-rc2)
completed a fresh warm-base attachment in 186.144 seconds versus 542.469 seconds
for a standalone full build (2.914x), while still reading every required file.
That result is one ordered pair without a file-cache flush, not a universal speedup.
Healthy native managed views use two serving verification tiers. A metadata
check rewalks membership and visibility after at least `--poll-interval`
seconds (default 120) without reconciliation. It retains content whose trusted
file identity, size and mtime still match evidence from a verified read; only
changed, hinted or unverified files need content reads and parent batches.
Full rereads check every admitted file after at least 15 intervals (30 minutes
by default), repairing same-stat rewrites and missed notifications. Each tier
also waits at least 19 times its preceding pass cost before running again,
limiting its own steady-state idle duty cycle to about 5% for similar-cost passes.
These are minimum delays, not freshness deadlines: queueing, failures and
variable pass costs can extend them. An unchanged check keeps the view ready;
`ready` closes when a difference is found and the repair is published.
Watcher errors/rescans, explicit full invalidation and concurrent edits still
close `ready` first. Managed views are eventually consistent: once published
they report `serving: true` and keep answering from their last publication
while `ready` is closed, instead of sending clients to a filesystem scan.
Results can lag recent edits until the next reconciliation publishes. A
verification that exhausts its deadline or is
cancelled leaves the view ready but unverified, reports `failed`/`cancelled`,
and retries subject to interval and cost backoff measured from that attempt's
completion, without advancing the successful-content age. An unchanged
content pass interrupted by a newer notification retains its verified metadata;
the follow-up rewalks the tree and reads the queued hints instead of reopening
every unchanged file. Timestamps, clean Git status and an
unavailable journal never prove that nothing changed. Status reports
`last_verification` with its outcome, tier, ages and effective delays, and `watch_events` counts
watcher input by kind, metadata-only notifications filtered as unchanged, file
notifications kept and why, invalidated paths and epoch advances. `queued_work` shows whether the view's
accepted work is running or queued, and in which scheduling class; work for a
view that is not ready runs ahead of other views' background verification.
`private_exhaustion` reports passes that ran out of reserved private work
memory on the view's current inputs. After three, with no more memory to
grant, a view that is not ready is `parked`: automatic retries wait for new
inputs or more memory, and under a native watcher also retry at content
verification's cadence, rereading every file, in case the watcher missed the change (see [Advancing and reconciling views](SHARED_WORKTREE_INDEXES.md#advancing-and-reconciling-views)).
Searches are not queued work: they run on their own threads and thread pool,
so a running reconciliation or verification slows them only by sharing CPU
and disk. Use `--no-index` for current disk bytes.

On Windows/macOS, managed views use recursive worktree and Git metadata-root
subscriptions, without pre-enumerating descendant directories. The unchanged
per-view watch budget counts these roots, not their descendants; typically one
subscription covers a main worktree and two cover a linked worktree. New nested
directories are covered automatically. Linux/Android keep bounded per-directory
registration and may still fall back on large trees. Status exposes `watch_count`,
`native_registration_mode` and `native_watch_budget_per_view`; the latter two are
in `reconciliation_policy`. OS resource limits remain independent of this budget.
See [managed registration and update policy](SHARED_WORKTREE_INDEXES.md#advancing-and-reconciling-views).

Explicit `--watch-mode poll` and actual native-watcher failure/budget fallback
use the same two tiers and cost backoff following completion.
`--no-watch` disables watching and polling, not initial
verification or explicit refresh. `reconciliation_policy` distinguishes these
per-view modes and namespace monitor counts. Polling views close `ready` for
each pass but keep serving their previous publication; healthy native views
stay ready through theirs. These
recurring-mode changes postdate the immutable benchmark source and are not
measured there.
Legacy v1 and ordinary-server refresh policies are unchanged.

`views.advance` prepares and reconciles a complete replacement while unrelated
ready views continue serving. The current exact commit, physical generation,
view version and checkpoint commit together before acknowledgement. Queries
already holding an old snapshot retain it. Adaptive advancement is optional,
uses the worktree's own exact `HEAD`, and requires measured benefit, hysteresis
and cooldown; untracked-only or ineffective transformed changes do not repeatedly
rebuild the base. Any fixed-pin participant blocks advancement.

Collection withdraws eligible checkpoints before releasing their generation
references, then retires and removes unprotected physical incarnations in bounded
passes. Live readers, active ownership and persistent cache references take
precedence over byte targets. A shortfall is reported, not solved by deleting
live data. Owner death requires acquisition of the original OS guard; missing,
replaced or inaccessible proof is **unknown**, not death. Legacy leases never
gain a timeout. Releasing a lease does not imply escaped readers or worktree
handles have drained: inspect detach results before removing a worktree.

External storage remains manageable after the repository is gone:

```bash
tgrep shared discover /trusted/external/tgrep-cache
tgrep shared maintenance /trusted/external/tgrep-cache/tgrep-managed-v2/<repository-id> namespace.status
tgrep shared maintenance /trusted/external/tgrep-cache/tgrep-managed-v2/<repository-id> collections.preview
```

Preview is not deletion authorization. Mutation requires `--apply`, persisted
namespace-scoped tokens, current policy/allocation versions and bounded
`collections.run` or `maintenance.recover` requests. A maintenance `session`
keeps paginated inspection under one ownership lifetime. Startup and maintenance
share the namespace's exclusive lock; foreign entries are preserved, not swept.
See [offline maintenance and durability](SHARED_WORKTREE_INDEXES.md#managed-maintenance-and-durability)
and [native qualification](CONTRIBUTING.md#managed-lifecycle-qualification).

### Shared worktree core APIs

See the [shared worktree index design](SHARED_WORKTREE_INDEXES.md) for
architecture diagrams, the agent runtime boundary, base-generation lifecycle,
and both the legacy and managed lifecycle contracts.

`tgrep-core::generations` manages immutable committed-tree bases:

```rust
use std::path::Path;
use tgrep_core::generations::{GenerationManager, IndexingProfile, Repository};

let repository = Repository::discover(Path::new("."))?;
let manager = GenerationManager::new(repository)?;
let first = manager.ensure("HEAD", IndexingProfile::default(), None)?;
let next = manager.ensure("main", IndexingProfile::default(), Some(&first.generation))?;
// Keep this exact pin with the synchronized worktree registration below.
let pin = next.generation;
```

Repository identity is the **canonical Git common directory**, shared by linked
worktrees but not independent clones. Git is required; commands use arguments,
not shell interpolation, and ignore ambient `GIT_*` overrides. Symbolic revisions
such as `HEAD` resolve in the discovered worktree. Keys contain repository
identity, exact committed tree OID, indexing profile, and format/schema versions;
commit OIDs are retained for diagnostics. `new` stores generations below the
common directory's `tgrep-bases-v1`. `with_storage` accepts an existing trusted
directory outside registered worktrees and Git metadata.
Both that parent and its effective repository-identity subdirectory are checked;
the effective directory cannot itself be a linked worktree or index snapshot.

The current profile indexes **raw Git blobs** with the existing automatic text
decoder. It covers all tracked regular files, including hidden, ignored, and
extension-filtered paths: a superset, not a worktree's searchable membership.
`entries()` records each tracked path's mode, object OID, size and classification.
`Indexed { content_id }` includes empty/short files; `Binary`, `TooLarge`, and
`NotRegular` have no content-index entry. Symlinks and gitlinks are never followed.
Non-UTF-8 tracked paths and paths the platform/index cannot represent return
explicit unsupported errors; repository roots preserve their native identity.
Clean Git status does **not** establish compatibility with CRLF, encoding, LFS
or smudge transformations. `entry.matches_worktree_bytes(bytes)` compares the
decoded identity only; it proves neither stable filesystem reads nor visibility.

A compatible predecessor reuses unchanged blob postings and masks, including
copies/renames, while extracting only new content through one Git batch process.
Destination mode and size eligibility are recomputed. Without a predecessor,
a missing generation requires a full build. `EnsureResult.stats` reports actual
blob reads/extractions, bytes, reused files/postings, and publication/reuse.
`predecessor_posting_lists_read` counts actual predecessor traversal; it is zero
when no indexed paths can reuse postings, including when only empty/short files
are unchanged. Their paths and content identities still reuse normally.
Posting presence is collected during existing strict snapshot validation;
no persisted metadata or index-format change is required.
An OS file lock deduplicates cooperating starters across processes; live
generation pins share one in-process `Arc<Generation>` and `Arc<SharedBase>`.
The spill sorter bounds posting accumulation; one raw/decoded blob and its
extracted masks are held at a time. Removing the size cap can therefore require
substantial memory. Publication still streams a complete new index.

`open(key)` reopens an exact generation; `list()` returns validated published
keys. Complete staging directories are validated and atomically renamed before
discovery. Corrupt/incomplete final generations error rather than being replaced;
abandoned staging directories are not discoverable. File contents are synced,
but parent-directory power-loss durability is not guaranteed.
**Retention is explicitly `RetainAll`: no published generation is deleted**, even
after pins drop. Persist the key with retained overlay checkpoints. Online GC,
checkpoint eviction remain deferred; daemon request/view budgets are described above;
offline cleanup requires stopping all users and discarding dependent checkpoints.
Storage and its ancestors must not be externally renamed, modified or removed
while in use. Do not run mutable index builders against generation directories.

`tgrep_core::worktrees` provides the core registration and synchronization layer:

```rust
use tgrep_core::query::build_query_plan;
use tgrep_core::worktrees::{WorktreeOptions, WorktreeView};

let view = WorktreeView::new(Path::new("."), pin, WorktreeOptions::default())?;
// An agent runtime subscribes to changes NOW, before the first refresh.
// Forward file/subtree events to invalidate_path; overflow/config changes
// and unknown events to invalidate_all. The core does not create a watcher.
let stats = view.refresh()?; // initially a full verification; now ready

let plan = build_query_plan("needle", false)?;
view.with_snapshot(|snapshot| -> std::io::Result<()> {
    for path in snapshot.candidates(&plan, "", false) {
        let file = snapshot.open_file(&path)?; // uses the view's retained root handle
        // Bounded-read `file`, auto-decode and run your final matcher here,
        // buffering results until with_snapshot succeeds; or use a private cache.
    }
    Ok(())
})??;
let files = view.with_snapshot(|snapshot| snapshot.files("", false))?;
// Candidates are root-relative paths, not final matches. Do not read a joined
// pathname with ordinary filesystem APIs: a raced link could leave the worktree.
```

The root must be the actual worktree root in the pin's repository, not a
subdirectory, bare repository or independent clone. `root()`, `repository()`
and `generation()` preserve its canonical identity and exact pin. Each view
keeps private whole-file replacements and tombstones relative to **that pin**,
not current `HEAD`; committing an edit does not clear its override. Missing,
sparse, ignored and ineligible base paths are hidden. Membership and visibility
use the existing hidden-inclusive walker and a frozen case-insensitive tracked
exemption snapshot. `files()` includes eligible filename-only binary paths.
Query `prefix` is empty or a root-relative directory ending in `/`.

`invalidate_path(relative_path)` immediately closes the query gate and queues
a bounded file/subtree hint (both paths for renames). Case aliases trigger
conservative verification. Non-ASCII hints cover their longest ASCII directory
ancestor; overflowing queues coarsen to ancestor hints. A full pass is required
only when those hints cannot be represented within the budget.
Accepted trailing/repeated separators and interior `.` components are normalized,
so `dir/` still invalidates the entire `dir` subtree. Absolute paths, parent
components, and leading `.` remain explicit errors that force full repair.
`invalidate_all()` handles native watcher overflow and full missed-event repair.
`invalidate_tree()` requests a membership/metadata walk without rereading
unchanged contents; Git/ignore changes use this walk too.
`refresh()` rewalks membership/visibility and processes hints; without hints or
a queued tree check it does full content
verification. `reconcile_full()` always verifies all admitted bytes, including
same-size/restored-mtime edits, assume-unchanged and skip-worktree files.

Construction and checkpoint restoration are **not ready**. A successful refresh
atomically publishes overlay, filenames and visibility. `status()` exposes
readiness, invalidation/published epochs and pending/tree/full work. A concurrent
invalidation causes `ChangedDuringReconcile`, not stale ready publication:
retry or scan. There is one attempt per call, never an unbounded churn loop.
Every reconciliation advances the epoch, including refreshes without hints;
the published epoch acknowledges all earlier invalidation tokens.
Discovery/read errors likewise leave the view unavailable and force full retry.
Reconciliation pins a root directory handle and opens only regular files:
Unix uses component-relative no-follow, nonblocking opens; Windows guards
ancestor handles against replacement and checks resolved handle
containment before reading. Detected root identity changes and read-path
swaps leave the view not-ready. Windows retains the root guard until view drop, so
an agent runtime should release registrations before removing or renaming a
worktree. Ordinary servers also retain their root guard for their lifetime:
stop `tgrep serve` before removing or renaming its served root on Windows.
The shared helper is `tgrep_core::rooted::RootedDir`
(`open`, `open_file` with a relative path, and `verify_root`); ordinary serving
retains one per server and reuses it across build, watcher and verification reads.
`WorktreeSnapshot::open_file` uses the view's existing reader, not a new root
registration per candidate. Neither API freezes file contents.
Local-index and shared content queries reuse one pinned ancestor chain for at
most 64 consecutive sibling candidates, without reordering or limiting results.
They still read and match one file at a time and verify the ancestors when the
batch ends. Shared queries size groups so that a small search still uses the
query threads: the candidate count divided by the smaller of six and the thread
count, at least 8 files per group. A shared group of two or more siblings pins
its ancestors through one root-verified snapshot and opens the siblings through
that pin, without per-candidate snapshots; `finish` verifies the root and
ancestor identities again, and the final snapshot verifies the root. A single
candidate still opens through its own snapshot. Every read still revalidates
the query first, and a failed open counts as a filesystem failure only after
that check passes. Generation/root protection and the final epoch check are
unchanged. `RootedDir::read_batch` exposes this scoped reader; managed callers
obtain a `WorktreeSnapshot::candidate_batch`, open siblings with
`CandidateBatch::open` (or `open_candidate_in` through a snapshot of the same
view), and call `finish` before publishing buffered results. A batch stays bound
to the root and generation it pinned. Reply and file-size limits are unchanged.
Metadata discovery rejects unrepresentable native names before conversion:
non-Unicode paths and literal Unix backslashes cannot alias other indexed paths.
Ordinary full scans retain native paths and remain available as the fallback.
`with_snapshot` holds readiness and overlay guards through candidate-ID
resolution, and verifies the pinned root before and after the callback, even for
empty/file-only results. Verification failure closes readiness and queues full
repair. Candidate-open failures are recorded too: `with_snapshot` returns an
outer I/O error and invalidates readiness before releasing the guard, even if
the callback swallowed the inner error or subsequently opened another file.
No live IDs or mutable `HybridIndex` escape. A callback may return an
owned read-only file handle for bounded matching outside the guard; before
publishing buffered results, reenter `with_snapshot` and reject a changed epoch.
Later reads through that handle remain caller-owned: report read errors and call
`invalidate_all()` after leaving the guard rather than publishing partial results.
Do not reenter the view from its closure. A refresh acknowledges processed hints,
**not an atomic filesystem snapshot**. For verification independent of
notifications, use explicit or periodic full repair. Managed metadata checks
and content rereads have separate minimum intervals and cost backoff, not a
fixed freshness bound; no-watch callers must explicitly refresh.
Final reads can race subsequent edits.

Full verification reads, auto-decodes and hashes checkout bytes; clean Git
status, blob identity and index stat data are never byte-equivalence proofs.
Matching decoded content reuses base postings without extraction. Verified
renames/copies can copy base masks in one streaming posting pass; unchanged
private overlays also avoid extraction. A hinted refresh can avoid rereading
unaffected, previously verified files under the event-driven freshness contract,
but still performs a metadata/membership walk. `ReconcileStats` separates
reads/bytes/decodes, actual extraction calls, base and overlay reuse, copied
files/postings, content reads avoided, and `metadata_reused` (paths needing
neither a content open nor a verification parent batch). Metadata reuse is an
eventual-consistency optimization, not proof against concurrent writes:
directory-entry metadata can lag an active writer on Windows, and same-stat
rewrites need a hint or the full reread tier.
`hint_lookups` counts ordered-set probes: each file checks its normalized path
and ancestor prefixes, at most one probe per component rather than a scan of
all queued hints. Each probe is logarithmic in the hint count. Even a hinted
pass opens eligible file handles to verify regular-file metadata safely;
avoided content reads do not mean zero filesystem I/O.

**Raw LF bases versus CRLF/smudge checkouts can require an all-file overlay**,
even for equal committed trees and clean Git status. Position and next-byte
masks make line-ending normalization unsafe. Regression fixtures measure zero
extractions for three byte-identical tracked files, but four for four transformed
tracked files. A linked worktree's plain `.git` file adds one private extraction
in either case; subsequent unchanged reconciliation reuses those private postings. There is no
cross-view transformed-content cache. Preparation retains per-path evidence
and changed-file masks until atomic publication; removing the size cap increases
per-file memory, and widespread transforms can make the private overlay large.

For persistence, configure an existing dedicated `checkpoint_directory` in
`WorktreeOptions`. Construction, restoration and saving explicitly reject
non-directory checkpoint paths. `save_checkpoint()` requires readiness and atomically writes
only `overlay.json`: private postings/tombstones plus exact generation key, base
fingerprint and canonical root, through the existing directory-bound publisher.
The entire checkpoint directory, `.tgrep`, Git metadata directories and the generation store
are excluded, even with `no_ignore`. A linked worktree's plain `.git` pointer
file remains eligible under ordinary walker rules: `--hidden` exposes its
filename and searchable text unless ignored or over the size cap. This does
not expose the metadata directory it names. Custom storage directories belong in
`walk.exclude_paths`. Checkpoint storage and ancestors must remain trusted and
not externally renamed while in use. The directory cannot be an index snapshot,
Git metadata, or a worktree ancestor. `WorktreeView::restore(root, exact_pin,
options)` rejects missing, malformed, wrong-key and wrong-root checkpoints.
Successful restoration still requires subscribing and full reconciliation;
restored overlays have no trusted read evidence and may re-extract private
postings on that first pass. Generation retention remains `RetainAll`.

`tgrep-core::shared::SharedBase` is the first building block for sharing one
content index across worktrees. Open a complete, current-format index in an
**immutable snapshot directory** once, then call `create_worktree(root)` for
each worktree. The returned `HybridIndex` instances share the same
`Arc<IndexReader>` (including the path table), but have independent roots,
live postings, and deletion tombstones. Cloning `SharedBase` does not copy the
base index.

Shared-base opening rejects mismatched empty lookup/posting sections and
metadata counts inconsistent with the opened index. Legitimately empty
indexes and files too short to produce trigrams remain supported. Shared
snapshots also require aligned, contiguous posting ranges covering `index.bin`,
valid trigrams, strictly increasing valid file IDs within each posting list,
and nonzero location masks; ordinary readers retain their existing validation
behavior.

The caller must populate each overlay before exposing it to searches:
index whole changed/new files using `view.live.upsert_file`, and hide deleted
or ineligible base paths using `view.live.delete_file`. Include committed
branch differences, staged and unstaged edits, and eligible untracked files,
not just `git diff HEAD`. Only reuse base postings when their decoded content
matches the worktree's indexing semantics; Git checkout filters, encoding,
and line-ending conversion can change that content. Clear a path's override
with `clear_reconciled_paths` only after proving it matches the base again.

`save_overlay(&view, checkpoint_path)` atomically saves only the worktree's
live postings, masks, and tombstones. It never merges changes into the base.
`restore_worktree(root, checkpoint_path)` checks the checkpoint version,
canonical root, and a fingerprint of the base's path table, lookup table,
and postings. Wrong-base, wrong-root, missing, and malformed checkpoints
return errors rather than silently revealing base entries. Opening the base
computes its fingerprint once; attaching more worktrees does not rescan it.
Checkpoint parent directories must already exist and be outside the base
snapshot directory. Repeated saves atomically replace the existing checkpoint,
including on Windows. Base-directory exclusion checks directory identities,
not just pathname prefixes. On Unix, staging, replacement, and cleanup use the
opened parent directory handle. On Windows, open handles prevent renaming or
deleting the canonical parent and its ancestors until publication finishes.
Replacing a parent pathname cannot redirect a save into the shared base.
Paths with trailing separators or `/.` are rejected rather than normalized
into filenames.
Unicode worktree roots retain the existing JSON string representation;
non-Unicode roots use tagged Unix bytes or Windows UTF-16 units to preserve
their exact identity. Existing Unicode-root checkpoints remain readable;
older readers cannot restore the new non-Unicode representation.
Atomic replacement does not guarantee power-loss
durability: file contents are synced before replacement, but the parent
directory is not synced afterwards. A successful save may be lost after a
system crash; callers must reconcile or rebuild stale/missing checkpoints.

The lower-level `SharedBase` API alone does not synchronize a checkout; use
`WorktreeView` for the reconciliation/readiness contract above. Neither API
creates native watchers or content caches. The opt-in shared daemon supplies
worktree registration, native/poll refresh and CLI routing separately.
The existing single-root RPC protocol, index format, and server are unchanged.
Do not point existing servers at a common `--index-path`: their
publication path still writes a complete index. Keep shared base files
immutable for the lifetime of every view or query holding their reader.

## On-Disk Format

| File | Description |
|------|-------------|
| `lookup.bin` | Sorted 16-byte entries: `trigram(u32) + offset(u64) + length(u32)` |
| `index.bin` | Concatenated 6-byte postings: `file_id(u32) + loc_mask(u8) + next_mask(u8)` |
| `files.bin` | Version 3 header, then `file_id(u32) + path_len(u16) + path_bytes`; legacy headerless tables remain readable |
| `files-extra.bin` | Version 2 filename-only paths, visibility, and file-table identity |
| `meta.json` | Version, file/trigram counts, timestamps, coverage, visibility, and file-table identity |
| `filestamps.json` | Per-file metadata, content identities, and version evidence for reconciliation |
| `serve.json` | Owner-only server PID, TCP port, instance and private RPC credential |
| `serve.lock` | Exclusive lock preventing multiple servers from owning the same index |

## Project Structure

| Directory | Contents |
|-----------|----------|
| `tgrep-core/` | Traversal, decoding, trigram extraction, index storage, and query planning |
| `tgrep-cli/` | CLI parsing, matching, output, server, and integration tests |
| `scripts/` | Benchmarks, agent integration, and development utilities |
| `fuzz/` | Fuzz targets for index reading and query/trigram parsing |

## Building

See the [Rust requirement](#from-source) before building from a checkout.

```bash
cargo build --release --locked  # build optimized binary
cargo test --workspace          # run tests
make check                      # check formatting and run clippy
make install                    # install to ~/.cargo/bin (Unix)
```

## Installation

### From source

Source installs require Rust 1.88 or later.

```bash
git clone https://github.com/microsoft/tgrep.git
cd tgrep
cargo install --path tgrep-cli --locked
```

Keep `vendor/ignore` in the checkout: it contains the locked dependency with a
small native Git-metadata path fix. Source installs and release builds use it
directly; see its [provenance and patch notes](vendor/ignore/PATCHES.md).

### Homebrew (Linux, macOS)

```bash
brew install tgrep
```

### Pre-built binaries

Download from [GitHub Releases](https://github.com/microsoft/tgrep/releases)
for Linux, macOS (Intel & Apple Silicon), and Windows.

Download the archive for your architecture, extract it to a temporary
directory, then copy the executable into a directory on `PATH`.

```bash
# Linux (x86_64)
tmpdir="$(mktemp -d)"
gh release download --repo microsoft/tgrep -p '*x86_64-unknown-linux-musl.tar.gz' -D "$tmpdir"
tar xzf "$tmpdir"/tgrep-*-x86_64-unknown-linux-musl.tar.gz -C "$tmpdir"
install -Dm755 "$tmpdir/tgrep" "$HOME/.local/bin/tgrep"
rm -rf "$tmpdir"

# macOS (Apple Silicon)
# For Intel, replace aarch64 with x86_64.
tmpdir="$(mktemp -d)"
gh release download --repo microsoft/tgrep -p '*aarch64-apple-darwin.tar.gz' -D "$tmpdir"
tar xzf "$tmpdir"/tgrep-*-aarch64-apple-darwin.tar.gz -C "$tmpdir"
mkdir -p "$HOME/.local/bin"
install -m755 "$tmpdir/tgrep" "$HOME/.local/bin/tgrep"
rm -rf "$tmpdir"
```

```powershell
# Windows x64 (PowerShell); for ARM64, replace x86_64 with aarch64.
$download = Join-Path $env:TEMP ("tgrep-dl-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $download | Out-Null
gh release download --repo microsoft/tgrep -p '*x86_64-pc-windows-msvc.zip' -D $download
Get-ChildItem $download -Filter '*.zip' | ForEach-Object {
    Expand-Archive -LiteralPath $_.FullName -DestinationPath "$HOME\.cargo\bin" -Force
}
Remove-Item -LiteralPath $download -Recurse
```

Ensure `$HOME/.local/bin` (Unix) or `$HOME\.cargo\bin` (Windows) is on `PATH`.

## Contributing

This project welcomes contributions and suggestions.  Most contributions require you to agree to a
Contributor License Agreement (CLA) declaring that you have the right to, and actually do, grant us
the rights to use your contribution. For details, visit https://cla.microsoft.com.

When you submit a pull request, a CLA-bot will automatically determine whether you need to provide
a CLA and decorate the PR appropriately (e.g., label, comment). Simply follow the instructions
provided by the bot. You will only need to do this once across all repos using our CLA.

This project has adopted the [Microsoft Open Source Code of Conduct](https://opensource.microsoft.com/codeofconduct/).
For more information see the [Code of Conduct FAQ](https://opensource.microsoft.com/codeofconduct/faq/) or
contact [opencode@microsoft.com](mailto:opencode@microsoft.com) with any additional questions or comments.

## License

[MIT](LICENSE)
