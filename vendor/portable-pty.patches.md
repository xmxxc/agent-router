# portable-pty local patches

This file tracks intentional local changes applied on top of the vendored
`portable-pty` source. Remove a patch only when the upstream crate contains an
equivalent fix or exposes an option that lets Herdr keep the same behavior.

## 0001 control ConPTY loading

status: active

patch: `vendor/patches/portable-pty/0001-control-conpty-loading.patch`

herdr issues:

- https://github.com/herdrdev/herdr/issues/761
- https://github.com/herdrdev/herdr/issues/1533

upstream discussion: https://github.com/microsoft/terminal/issues/17452

upstream pr: none

vendored base: `portable-pty 0.9.0`

local files:

- `vendor/portable-pty/Cargo.toml`
- `vendor/portable-pty/Cargo.toml.orig`
- `vendor/portable-pty/src/win/psuedocon.rs`

reason: `portable-pty` intentionally probes a bare `conpty.dll` through the DLL
search path. Herdr must never load another application's DLL from `PATH`. The
Windows package ships a pinned Microsoft ConPTY runtime under `conpty/`; Herdr
verifies the exact DLL and x64/ARM64 host hashes, rejects reparse points and
unexpected files, then loads the DLL by absolute path with its dependency search
limited to that directory and System32. Installations without a bundle continue
using the ConPTY exports from the already loaded `kernel32.dll`. Set
`HERDR_WINDOWS_CONPTY=system` to bypass the bundle during compatibility
recovery.

remove when: upstream `portable-pty` exposes hash-verified app-local and system
ConPTY selection with constrained DLL loading and no bare DLL search, or Herdr
replaces the Windows PTY backend.

verification:

```sh
python3 -m unittest scripts.test_vendor_portable_pty
```

On Windows, run the enhanced-input CI probe against the packaged `conpty/`
bundle. It verifies the exact OpenConsole process path on Server 2022 and 2025,
rejects a tampered bundle, and verifies the explicit system fallback.

## 0002 expose Windows raw command tails

status: active

patch: `vendor/patches/portable-pty/0002-windows-raw-command-tail.patch`

herdr issue: https://github.com/herdrdev/herdr/issues/1041

upstream discussion: none

upstream pr: none

vendored base: `portable-pty 0.9.0`

local files:

- `vendor/portable-pty/src/cmdbuilder.rs`

reason: Herdr needs to launch `cmd.exe /d /c` with the user-authored command
tail parsed as shell text. `portable-pty` represents commands as argv and
ArgvQuote escapes embedded quotes, which changes how `cmd.exe` parses the raw
command string.

remove when: upstream `portable-pty` exposes Windows raw command-line tail
support or Herdr replaces this launch path.

verification:

```sh
python3 -m unittest scripts.test_vendor_portable_pty
```

On Windows, also run `cargo test raw_arg_appends_unescaped_windows_command_tail`.

## 0003 reject malformed Windows environments

status: active

patch: `vendor/patches/portable-pty/0003-reject-malformed-windows-environments.patch`

herdr issue: https://github.com/herdrdev/herdr/issues/3430

upstream discussions:

- https://github.com/wezterm/wezterm/issues/4364
- https://github.com/warpdotdev/warp/commit/2992d02e3e38af697c83a3bd6f20003f54ffe066

upstream pr: none

vendored base: `portable-pty 0.9.0`

local files:

- `vendor/portable-pty/src/cmdbuilder.rs`

reason: Windows process environments may contain a registry value with an
empty name or a non-string type. `winreg 0.10` converts `REG_MULTI_SZ` to an
`OsString` that can contain embedded nulls. `portable-pty` serialized those
values unchanged, producing an invalid environment block that makes
`CreateProcessW` fail with `ERROR_INVALID_PARAMETER` (87). Import only Windows
environment string types and omit entries that cannot form one complete
`name=value\0` record.

remove when: upstream `portable-pty` both imports only valid Windows environment
string types and prevents malformed names or values from corrupting the process
environment block, or Herdr replaces this launch path.

verification:

```sh
python3 -m unittest scripts.test_vendor_portable_pty
```

On Windows, also run:

```sh
cargo test --manifest-path vendor/portable-pty/Cargo.toml windows_environment_rejects_malformed_entries
```

## 0004 skip directories when resolving Windows programs

status: active

patch: `vendor/patches/portable-pty/0004-skip-directories-when-resolving-windows-programs.patch`

herdr issue: https://github.com/herdrdev/herdr/issues/5267

upstream discussion: none

upstream pr: none

vendored base: `portable-pty 0.9.0`

local files:

- `vendor/portable-pty/src/cmdbuilder.rs`

reason: Windows `PATH` commonly contains a directory whose name matches a
program, such as `C:\Windows\System32\PowerShell`. `search_path` returned that
directory because `Path::exists()` is true for directories, so Herdr asked
`CreateProcessW` to execute a directory and the pane failed to open with
`Access is denied` (os error 5). Requiring `is_file()` for both the exact name
and the PATHEXT candidates skips shadowing directories and finds the real
executable, matching CreateProcessW's own `PATH` search.

remove when: upstream `portable-pty` skips non-file `PATH` candidates, or Herdr
replaces this launch path.

verification:

```sh
python3 -m unittest scripts.test_vendor_portable_pty
```

On Windows, run the regression test against the vendored crate. It lives inside
the Herdr workspace but is only a `[patch]` provider, not a workspace member, so
build a standalone copy and mark it as its own workspace root:

```sh
cp -r vendor/portable-pty "$TMP/portable-pty"
printf '\n[workspace]\n' >> "$TMP/portable-pty/Cargo.toml"
cargo test --manifest-path "$TMP/portable-pty/Cargo.toml" windows_search_path_skips_directories
```

## 0005 wait for the Windows child process to signal

The agent-router Windows smoke test observes the original PowerShell process
handle immediately after the kernel acknowledges close. TerminateProcess
initiates termination asynchronously. Poll and wait on the process handle
before reading the exit code, and report termination failures for a live child.
Both the child and its cloned killer use the same termination check.

Apply `vendor/patches/portable-pty/0005-wait-for-windows-child-exit.patch`
after the four Herdr patches. Verify on Windows with
`python tools/smoke.py <path-to-wfc.exe> --kernel`.

## 0006 retain the Windows process handle for asynchronous waits

`WinChild::poll` now installs one waiter per child while it is pending.
The waiter owns a duplicate process handle for the whole wait. A later poll
replaces the waker, or observes exit directly if a notification already ran.
Dropping the child signals the private cancellation event and releases the
waiter's process handle even when the process continues running.

Apply `vendor/patches/portable-pty/0006-own-windows-async-wait.patch` after
0005. The WFC kernel uses the synchronous `Child::try_wait` path. On Windows,
`cargo test -p wfc --test cli windows_pty_async_wait_wakes_the_current_executor`
exercises a pending wait, waker replacement and process exit notification.

## 0007 retain Windows launch error codes without command arguments

ConPTY initialization and process launch now preserve the underlying I/O
error. A Win32 HRESULT is decoded to its original error code. The
`CreateProcessW` failure omits the command line and working directory so
the kernel can report launch failures without disclosing arguments.

Apply `vendor/patches/portable-pty/0007-preserve-windows-launch-errors.patch`
after 0006. On Windows, `python tools/smoke.py <path-to-wfc.exe> --kernel`
checks the missing executable and permission errors and diagnostic redaction.

## 0008 use an exact Windows application path when requested

This agent-router patch adds an opt-in to pass the supplied absolute path
directly as the `CreateProcessW` application name. The managed Windows worker
opts in when its launch config selects an absolute executable. This preserves
the path and the existing argv quoting. The default builder still resolves
programs with `PATH` and `PATHEXT`.

Apply `vendor/patches/portable-pty/0008-exact-windows-application-path.patch`
after 0007, starting from `cmdbuilder.rs` blob
`81ebd72378cee817be95e3b482989f4580bef4d9`. On Windows, run
`cargo test -p wfc --test cli windows_runtime_uses_the_explicit_conpty_program`.
The public Windows product fixture also checks the executable selected by
both `command` and `runtime` in the launch config.

## 0009 retain the Unix signal number

`ExitStatus::signal_number()` preserves the native number from
`std::os::unix::process::ExitStatusExt::signal()`. Name-only statuses keep the
existing display string and have no numeric signal. The kernel can now report
the underlying signal without interpreting locale-specific names.

Apply `vendor/patches/portable-pty/0009-retain-unix-signal-number.patch`
after 0008.
