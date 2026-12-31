# Changelog

All notable changes to this project are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.2] - 2026-12-30

### Fixed
- **Unix: a child sees its size from the start.** The pty is sized before
  the child is spawned, not just after. A child that asked for its size at
  once (a terminal UI laying out its first frame) could read 0x0 when it
  won the race with the spawning thread, which a loaded test suite made
  likely.
- **Unix: builds on Rust 1.100.** `open`, `read` and `write` are declared as C
  declares them (`c_char`/`c_void` pointers, a variadic `open`); Rust 1.100
  refuses a fixed-arity `open` (`invalid_runtime_symbol_definitions`). A
  path-dependency build failed; crates.io installs passed only because cargo
  caps dependency lints. No behaviour change.

### Changed
- **A pty falls back to the system's console host** when the library set with
  `use_conpty_library` cannot create its console (for example, its
  `OpenConsole.exe` fails to start), instead of the spawn failing. Each pty
  resizes and closes through the host that created it.

### Added
- **`inherit_cursor(on)` (Windows): start consoles at the terminal's cursor**
  (`PSEUDOCONSOLE_INHERIT_CURSOR`). Needed by a terminal that shows anything
  before the console starts: otherwise the console lays out its output as if
  the screen were empty, and later output lands offset. The terminal must
  answer the console's cursor-position query (`ESC [ 6 n`). Process-wide and
  off by default.
- **`Pty::uses_conpty_library`** (Windows): whether this pty is hosted by the
  library set with `use_conpty_library` or by the system's `conhost.exe`.
- **`use_conpty_library(dll)` (Windows): host ptys with another ConPTY.**
  `CreatePseudoConsole` in kernel32 always starts the system's `conhost.exe`.
  This loads a `conpty.dll` that exports the drop-in `Conpty*` versions of the
  three pseudo-console calls — Windows Terminal's does, and starts the
  `OpenConsole.exe` beside it — and routes every pty the process creates
  afterwards through it. Opt-in and process-wide; without it nothing changes.
  `conpty_library()` reports which is in use. A missing DLL, or one without the
  `Conpty*` exports, is refused rather than half-loaded.
  - Why it matters, measured by foldwave's experiment E2 on an i5-12600K with
    Windows 11 26200 and the ConPTY 1.24.260710001 package: OpenConsole moved
    3x the throughput of the built-in host (16 panes: 433-444 vs 144-145
    MiB/s) at a sixth of the host CPU per byte, and has no ~15 ms output
    coalescing tick.
  - **A host that uses it must answer terminal queries.** OpenConsole opens
    every session with a Primary Device Attributes request (`ESC [ c`) and
    draws nothing until it is answered; the built-in host never asks.

## [0.4.1] - 2026-09-15

### Added
- **`Pty::reader` → `PtyReader`**, a blocking reader over the output for a
  thread of its own (`Send`, implements `io::Read`). `read_timeout` on Windows
  is `PeekNamedPipe` plus sleep, so a host polling many terminals pays a sleep
  per terminal per pass; with a reader thread per terminal it wakes the moment
  any writes. Windows reads a duplicate of the output pipe with a blocking
  `ReadFile` (`ERROR_BROKEN_PIPE` is end of stream); unix polls a duplicate of
  the master and also ends once the `Pty` is dropped, so a grandchild holding
  the slave can't pin the thread. Tested on Windows and Linux: output arrives on
  the reader thread, dropping the `Pty` doesn't hang, and the reader reaches end
  of stream.
- **`Pty::spawn_suspended` and `Pty::resume`** (windows). The child is created
  with `CREATE_SUSPENDED`: it has a pid and can be assigned to a Job Object, but
  runs no code until `resume`. Without it a caller assigns a job only after the
  child has started, and any process the child created in between is outside
  the job for good. Tested: a suspended `echo` produces no output and does not
  exit until resumed, then runs to exit 0; a never-resumed child can be killed.

## [0.4.0] - 2026-09-14

### Added
- **`pty::cmdline`**: `is_batch`, `quote_batch_arg`, `batch_command_line` — the
  cmd.exe-safe argument encoding (the rules Rust std adopted for batch files
  after CVE-2024-24576), public so callers building their own `cmd /c` lines
  share one implementation.

### Fixed
- **A `.cmd`/`.bat` target now receives its arguments intact** (windows).
  Batch files run under `cmd.exe`, which parses the command line itself, but
  `spawn` quoted arguments only by argv rules: an argument containing a bare
  `&`, `|`, `<`, `>` or `^` split the line (every later argument silently
  dropped, or the child died on launch) and `%NAME%` was expanded. npm CLI shims
  — Claude Code's `claude.cmd` — are batch files, so a prompt or branch name
  like `a & b` broke the launch. `spawn` now runs batch targets as
  `<SystemRoot>\System32\cmd.exe /e:ON /v:OFF /d /c ""script" args…"` with every
  argument quoted/escaped, `"` doubled and `%` defused; CR/LF/NUL are rejected
  with `InvalidInput`. Verified end to end: 21 hostile arguments through a real
  `%*`-forwarding shim round-trip exactly (the test fails with exit 255 without
  the fix).
- **Pane children no longer inherit terminals that are not their own** (unix).
  Two descriptors leaked into every spawned child:
  - The **master**. `spawn` set `FD_CLOEXEC` on it and checked the result, but
    the flag was never applied: `fcntl` is variadic in C and was declared here
    as a plain three-argument function. On Apple ARM64 a variadic argument is
    passed on the stack while a fixed one is passed in a register, so the flag
    the callee read was never the flag we sent, and `fcntl` returned 0, so the
    error check reported success on a call that did nothing. Now declared
    variadic, as `ioctl` beside it already was.
  - The **slave**. It was opened with no `FD_CLOEXEC` at all, so the spare
    descriptor `std` duplicates onto the child's 0/1/2 stayed open in the child
    as well. Now opened with `O_CLOEXEC`, which leaves no window in which it is
    inheritable; `std` clears the flag on 0/1/2 when it dup2s them, so the
    child keeps its stdio and loses only the spare.

  The effect was cumulative and, on macOS, unrecoverable without a reboot: a
  pane that outlived its parent pinned terminals nothing could reclaim, the pty
  pool drained one orphan at a time until the machine could not open a terminal
  at all, and the processes holding them could not be killed: they were
  already exiting, blocked revoking a controlling terminal another process
  still held open. Covered by
  `the_child_inherits_no_terminal_but_its_own`, which reads the child's own
  descriptor table and fails on any terminal above fd 2.

## [0.3.0] - 2026-08-29

### Added
- `Pty::spawn_full(cmd, args, rows, cols, env, cwd)`: the full spawn form,
  adding a per-child **working directory** on top of env injection. `cwd`
  is `Option<&str>`: `Some(dir)` starts the child in `dir` (the enabler for
  a spawned agent auto-loading the `CLAUDE.md` in its own tree); `None`
  inherits the parent's cwd (previous behavior). `spawn` and `spawn_with_env`
  are unchanged and now delegate to `spawn_full` (`spawn` → empty env +
  `None` cwd; `spawn_with_env` → env + `None` cwd).
  - Windows: the directory is passed (UTF-16, null-terminated) as
    `CreateProcessW`'s `lpCurrentDirectory`; `None` → NULL (inherit).
  - Unix: applied via `Command::current_dir` before exec, so the chdir and
    the env merge both take effect.
  - A nonexistent `cwd` is surfaced as an `io::Error` from `spawn_full` (no
    silent fallback to the parent's directory).
- Integration tests: a child spawned with `Some(dir)` reports that dir;
  `None` reports the parent's cwd; env + cwd together are both seen; a
  nonexistent cwd errors.

## [0.2.0] - 2026-08-29

### Added
- `Pty::spawn_with_env(cmd, args, rows, cols, env)`: spawn with per-child
  environment injection. The child's environment is the parent's environment
  **merged** with the caller's overrides (overrides win by key), so inherited
  variables like `PATH`/`SystemRoot` are preserved while credentials can be
  set for one child alone. The existing 4-arg `Pty::spawn` is unchanged and
  now delegates to `spawn_with_env` with no overrides.
  - Windows: builds a UTF-16, double-null-terminated environment block from
    the merged, case-insensitively-sorted map and passes it to
    `CreateProcessW` with `CREATE_UNICODE_ENVIRONMENT`. Keys merge
    case-insensitively (`Path` overrides an inherited `PATH`).
  - Unix: overrides are layered onto the inherited environment via
    `Command::envs` before exec.
- Integration tests: an injected variable reaches the child, an inherited
  `PATH` survives the merge, an override beats the inherited value (parent
  env untouched), and the 4-arg `spawn` still inherits unchanged.

## [0.1.0] - 2026-08-28

### Added
- `Pty::spawn(cmd, args, rows, cols)`: child on a fresh pseudo-terminal;
  `read_timeout` (None/`Some(0)`/`Some(n)` semantics), `write`, `resize`,
  `wait`/`try_wait`/`kill`. Dropping releases the terminal without killing
  the child (std convention).
- Windows backend: ConPTY via own kernel32 externs: `CreatePseudoConsole`
  + `PSEUDOCONSOLE` proc-thread attribute + `STARTF_USESTDHANDLES` with
  NULL handles (required when the parent's stdio is redirected, or child
  output bypasses the pty), `PeekNamedPipe` timeout polling, argv-correct
  command-line quoting (unit-tested).
- Unix backend: `posix_openpt`/`grantpt`/`unlockpt` master with
  `FD_CLOEXEC`, child via `std::process::Command` + `pre_exec`
  (`setsid` + `TIOCSCTTY`), `poll` timeouts, `TIOCSWINSZ` resize, signal
  exits reported as `128 + signo`. Linux CI-exercised; macOS
  compile-checked.
- Integration suite against real children on real PTYs, deadline-bounded:
  output/input round-trips through an interactive shell, resize + tty
  detection, exit codes, kill/reap transitions, post-exit drain, clean
  failure for missing programs.

Sixth crate of the nativelite **agent terminal** suite: the `atrium`
enabler (see `roadmap/agent-terminal-suite.md` in `nativelite/ops`).

[Unreleased]: https://github.com/nativelite/pty-rs/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/nativelite/pty-rs/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/nativelite/pty-rs/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/nativelite/pty-rs/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/nativelite/pty-rs/releases/tag/v0.1.0
