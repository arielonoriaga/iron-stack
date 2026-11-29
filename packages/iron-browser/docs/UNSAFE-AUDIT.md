# Rust `unsafe` audit (2026-11-29)

Read-only review of every `unsafe` hit in the workspace. Source state: branch `feat/iron-browser-perf` from `01ff372`. Nothing was built or run for this audit.

I found no confirmed unsoundness in today's code paths. There is one latent bug in the browser PTY that would turn real as soon as calls stop being single-threaded. It is also the main thing to fix before the hand-rolled N-API layer gets any new powers: the layer is memory-safe but can only send numbers, strings and booleans across. That limit, not the `unsafe` code, is what blocks zero-copy and push-based capabilities.

Scope: I read every hit from `rg -n unsafe --type rust` at the repository root. `src/ui.rs:25`, `src/graph/chunks.rs:32,34` and `src/evolve/trial.rs:457` are false positives: the word appears inside strings or a test name, not as Rust `unsafe`. The two hits in `iron-agentd/tests/m1_daemon.rs` are `kill(pid, 0)` probes in tests and are sound.

## Ranked findings

| # | file:line | Category | Verdict | Fix | Effort |
|---|---|---|---|---|---|
| 1 | `iron-browser-bus/src/pty.rs` ~490–506 (`pty_write`) | fd lifetime (time-of-check/time-of-use) | **SUSPECT**. It copies the raw fd number out of the registry, releases the lock, then calls `write`. If `pty_kill` runs at the same time (pty.rs:631 closes the fd) and the number gets reused, the bytes go to an unrelated file or socket. It can't happen today because calls only come from the main JS thread. The registry is process-wide, though, so a Worker loading the addon or any future async or threaded call makes it real. | Store `Arc<OwnedFd>` (or `Arc<File>`) in `PtyEntry`, clone the Arc under the lock, and write through it. | S |
| 2 | pty.rs:164, 631 (`PtyEntry.master_fd: RawFd`) | fd ownership | **SUSPECT** (leak, not memory-unsafe). The fd is closed only by `pty_kill`, and there is no `Drop`. Sessions that have exited but were never killed keep their fd and count toward `MAX_ACTIVE_PTYS` (8). | `OwnedFd` gives you the close for free and removes the manual `close` at 631. | S |
| 3 | pty.rs:390–393 (reader thread) | fd ownership | **SUSPECT**. `reader_fd` goes into the closure as a plain `Copy` number, and the result of `thread::Builder::spawn` is thrown away. If the spawn fails, the fd leaks and the session never sees EOF. | Wrap it as `File::from(OwnedFd)` before spawning and move the `File` in. Handle a spawn error by tearing the session down. | S |
| 4 | pty.rs:235–336 (`posix_openpt`, `grantpt`, `unlockpt`, `open`, `dup`×3, `fcntl`, manual `close` on 6 error paths) | Hand-rolled PTY setup | **SOUND**, but fragile. Every error path closes correctly. Setting `O_NONBLOCK` on the master also affects the `dup`'d reader, because both share one open file description. That is intended (the reader polls on `WouldBlock`), but nothing in the code says so. | `rustix::pty::{openpt, grantpt, unlockpt, ptsname}` plus `OwnedFd`, or reuse `portable-pty`, which `iron-agentd` already uses. | M |
| 5 | pty.rs:192 (`ptsname` on non-Linux) | Thread safety | **SUSPECT** on macOS. `ptsname` returns a static buffer, so it is not reentrant. Not reachable while calls stay single-threaded. | `rustix::pty::ptsname` (uses the reentrant form or `TIOCPTYGNAME` per platform). | S |
| 6 | pty.rs:353–363 (`Stdio::from_raw_fd`, `pre_exec`) | Fork/exec | **SOUND**. Each slave fd is handed over exactly once. `setsid` and `ioctl(TIOCSCTTY)` are async-signal-safe and the hook allocates nothing. Side effect: `pre_exec` stops std from using the faster `posix_spawn` path, a perf cost only. | `portable-pty`'s `CommandBuilder` already does `setsid` and the controlling-terminal setup. | — |
| 7 | pty.rs ~506 (`rc == 0` branch) | Error handling | **SUSPECT** (logic, not memory). When `write` returns 0 the code reads a stale `errno`. In practice a tty never returns 0 for a non-empty write. | Treat 0 as `WriteZero`, or use `rustix::io::write`, which returns a typed `Errno`. | S |
| 8 | pty.rs:419, ~526 (`poll`), 562 (`ioctl TIOCSWINSZ`), 638/651 (`kill(-pgid)`) | Syscalls | **SOUND**. `pollfd` is a valid local, and `winsize` is passed by reference. The process group is signalled only while `try_wait` says the leader is not yet reaped, so the pid can't have been reused. | `rustix::event::poll`, `rustix::termios::tcsetwinsize`, `rustix::process::kill_process_group`. | S |
| 9 | `iron-agentd/src/pty.rs`:258, 269–272 | Signal after reap | **SUSPECT** (minor). After `try_wait` has reaped the leader, it probes with `kill(-pgid, 0)` and then sends `SIGKILL`. The kernel can't reuse a group id while members exist, so the only gap is the moment between probe and kill, if the last member exits right then. `pgid > 1` correctly rules out 0, -1 and init. | Send `SIGKILL` to the group before reaping, or track grandchildren with a pidfd or cgroup. | S |
| 10 | `iron-browser-bus/src/napi.rs`:64–90 (`dlsym` + `transmute_copy`) | FFI symbol binding | **SOUND** on Linux and macOS under Node, Electron and Bun, which all export `napi_*` globally. The 11 signatures match `node_api.h` as I know it. I did not diff them against installed headers, so that check is **UNVERIFIED**. There is no Windows path: `libc::dlsym` doesn't exist there. Whether Windows is a target is **UNVERIFIED**. | napi-rs (`#[napi]`), which links symbols properly and generates TypeScript types. | M |
| 11 | napi.rs:54–55 (`unsafe impl Send/Sync for NapiSymbols`) | Send/Sync | **SOUND but redundant**. The struct holds only `extern "C" fn` pointers, which are already `Send + Sync`. | Delete both impls. | S |
| 12 | napi.rs:99–516 (13 callbacks, `read_args`, `read_utf8`, `make_*`) | N-API handles | **SOUND**. `napi_env` and `napi_value` are never stored or sent to another thread, and they never outlive the callback. `argc < N` is checked. `read_utf8` allocates `len+1` and respects `written`. Input is capped at 768 KiB. `catch_unwind` turns panics into JS exceptions, and a poisoned Mutex is recovered. One gap: `with_napi_guard` returns `null` with no exception if symbol lookup failed (practically unreachable). | napi-rs. | M |
| 13 | napi.rs:560–568 (`getrlimit`/`setrlimit`) | Syscall | **SOUND**: the struct is local and both calls are checked. | `rustix::process::setrlimit`. | S |
| 14 | `iron-gpui/src/bootstrap.rs`:136 (`flock`) | Syscall | **SOUND**: the fd is borrowed from a `File` that stays alive. | `File::lock()`, in stable std since Rust 1.89, with no `unsafe`. | S |
| 15 | bootstrap.rs:184 (`pre_exec` `setsid`) | Fork/exec | **SOUND**: async-signal-safe, no allocation. | `CommandExt::process_group(0)` covers part of this, but not `setsid`; keep it as is. | — |
| 16 | `iron-proto/src/paths.rs`:114–120 (`gethostname`) | Buffer/C string | **SOUND**: the code forces a NUL into the last byte to cover truncation. | `rustix::system::uname().nodename()` or `nix::unistd::gethostname`. | S |
| 17 | `geteuid` in `iron-browser-mcp/socket.rs:62`, `iron-agentd/server.rs:1275`, `bootstrap.rs:102,158`, `paths.rs:7` | Syscall | **SOUND**: it can't fail and touches no memory. | `rustix::process::geteuid()` keeps it to one safe helper; `paths.rs:7` already wraps it. | S |

## What the unsafe layer blocks

The hand-rolled N-API surface (napi.rs) only accepts `u32`, `f64` and UTF-8 strings, and only returns strings, numbers and booleans. Everything else follows from that:

- **PTY output** goes bytes → base64 in Rust → JSON string → `JSON.parse` → `Buffer.from(b64)` (agent-dock.ts:1087–1096). That is four copies with 33% size inflation, polled every 35 ms (agent-dock.ts:1070). Two N-API features would fix it:
  - Copied or external buffers would make it zero-copy.
  - A thread-safe function would let the reader thread push data. That removes the timer and the up-to-35 ms latency.
- **Bus lifetime** uses `u32` handles in a global registry with a manual `busDestroy`. Forgetting the call leaks memory. A wrapped native class whose finalizer runs when JS garbage-collects the object would fix that.
- **Hot TS paths** that could move to Rust:
  - **SFS2X codec** (`sfs-binary-codec.ts`, 433 lines): the best candidate. It is binary in and binary out, so with zero-copy `Buffer` input in both directions it skips the JSON round-trip entirely.
  - **PNG filmstrip** (`png-filmstrip.ts`): it already uses native `zlib` (inflate and crc32), so Rust buys little raw speed. The real win is running the encode off the main thread as an async task. A Node `Worker` could get you that without Rust.
  - **Request dedup** (`request-dedup-core.ts`, 739 lines) and **WS/SSE mux** (`ws-sse-mux-core.ts`, 2637 lines): these make many small calls with object-shaped state. The cost of crossing the JS/Rust boundary on each call will likely cancel any gain unless the work is batched. Profile before porting.

napi-rs gives you all of these through safe APIs: `Buffer`/`Uint8Array` with zero copy, `ThreadsafeFunction`, `#[napi] class` with `Drop`, and `AsyncTask`. Bun's support for napi-rs thread-safe functions is **UNVERIFIED**; test it before relying on it.

## Top 5 recommendations

1. **Make PTY fds owned now (findings 1–3).** Change `PtyEntry.master_fd` to `Arc<OwnedFd>`, wrap `reader_fd` before spawning the thread, and drop the manual `close` calls. It's small and removes the one latent use-after-close. Do this before any async or threaded rework.
2. **Move `iron-browser-bus` to napi-rs (findings 10–12).** It turns about 68 `unsafe` sites into none, adds Windows linkage, and generates the TypeScript binding types that `tab-event-bus.ts` currently declares by hand. Keep the same 13 export names so the JS side doesn't change. That keeps it reversible, so no ADR is needed.
3. **Then change the PTY to push binary data instead of being polled.** Use a `ThreadsafeFunction` that delivers a `Buffer` per chunk, and delete base64, `ptyPoll` and the 35 ms timer. This one changes the binding's shape: the JS side goes from polling to a callback. It's still contained to agent-dock.ts.
4. **Have one PTY implementation.** `iron-agentd` already uses `portable-pty`, and `iron-browser-bus` duplicates it by hand. This is the second proven duplicate, so consolidate. Use `portable-pty`, or `rustix::pty` if the non-blocking-write regression (the F-26 test) needs direct fd control. That retires findings 4–8 together.
5. **Port SFS2X first and measure before anything else.** Port it once Buffer-capable bindings exist, and profile dedup, mux and filmstrip before porting them. Expose batch APIs, not per-message calls. For the filmstrip, consider a `Worker` before Rust.

The rest (findings 13–17) are style-level: swap in `rustix` or `File::lock()` when those files are touched anyway.

Unverified: whether the bus addon is ever loaded in a Worker (`diagnostics.ts`, `cpu-profiler.ts` and `heap-profiler.ts` use workers, and I didn't trace what they load); the napi signatures against installed headers; Windows as a target; Bun's thread-safe-function support. Nothing was built or run; this is from reading the source only.
