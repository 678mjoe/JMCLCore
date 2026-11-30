# Java rewrite slice

Baseline: Zig `5a4310debbcee26b3d2391bab2339f79cd6ec52e`.

## Implemented surface

- `java.detect`, `java.runtime.list`, `java.runtime.remove`: `java::handle`.
- `java.runtime.install`: `java::rpc::handle` (and `java::cli`), delegating to
  `java::installer::install_production`.
- `java.select`: `java::select::handle`, returning the shared `version::Response`;
  source must precede result in the JSONL envelope.
- CLI equivalents via `java::cli`.
- `java::managed::resolve`: internal local/managed/forced policy engine, wired
  to `java::installer::resolve_downloader` when `allow_download = true` across
  `install::service`, `launch::rpc`, and `launch::cli`.
- `java::runtime_plan`: pure Mojang catalog/manifest and Azul package parsing.
- `java::tar_extract` & `java::sha256`: bounded `.tar.gz` extraction enforcing
  ZIG-006 staging confinement (preserving legitimate internal relative symlinks,
  refusing symlink/traversal escapes) and streaming FIPS 180-4 SHA-256 verification.

`java.runtime.install` is now implemented across Mojang manifest multi-worker
downloads and Azul Zulu `.tar.gz` archives (staged publication, executable
permissions, internal symlink creation, verified streaming downloads/retries,
probe-before-receipt, failure cleanup, and event streaming). Runtime trees
remain separate from the instance hardlink/CAS mechanism, matching the baseline.
Four-platform native CI and live Mojang/Azul network verification remain pending.

## Compatibility details worth preserving

- `managed` is a preference, not a ban on local fallback. `local` bans download.
- An explicit absolute Java override bypasses major/architecture compatibility
  checking, but must still probe successfully and cannot accompany explicit paths.
- Installed receipts are filtered by their recorded major and platform before
  probing; the baseline does not then revalidate the reported JVM against those
  receipt fields. Tightening this requires a separately reviewed policy change.
- Existing managed-candidate lookup shares the byte-preserving persisted view
  used by runtime listing, so byte-array metadata and numeric provider tags do
  not incorrectly hide otherwise eligible UTF-8 executable paths. Opaque
  non-UTF-8 executable paths remain unresolved because the probe API accepts
  UTF-8 paths. See [the bounded follow-up](existing-candidate-proof.md).
- `java.select` uses the requested metadata source, not preferred-source fallback.
- Receipt reads permit a file symlink alias; removal unlinks descendants without
  following them. Root ancestor symlinks may resolve; the final root must be a
  directory rather than a symlink.
- Discovery preserves candidate order and per-runtime-home deduplication. Probes
  clear JVM option-injection variables and cap each pipe at 256 KiB with a 10-second
  total deadline. Descendant-held pipes cannot cause an unbounded reader join.
- CLI architecture aliases `amd64`/`aarch64` are accepted; RPC enum fields accept
  only canonical architecture names, as in Zig.

## Evidence

`compat/java.py --zig ... --rust ...` runs 59 exact raw CLI/RPC/disk checks with
preseeded metadata cache and synthetic executables. It makes no runtime download.

`cargo test --lib java::` covers parser/policy/storage/sha256/tar-extract edge
cases, and `cargo test --test java_runtime_install` covers offline Mojang &
Zulu installs, ZIG-006 symlink-escape rejection, `managed::resolve` auto-fetch,
and RPC/CLI contract behavior using a compiled host probe binary. The native
`java_process` integration fixture compiles a real host executable (including PE
on Windows), tests bounded probes, installed-receipt preference and download
error mapping without downloading or installing a JVM.

`JMCL_ZIG_ORACLE=... cargo test --test java_receipts -- --ignored` proves a
Rust-written receipt is directly readable by Zig without migration.

Local macOS ARM64 unit, integration, and Zig `java.py`/`java_receipts` checks
pass; native Windows and Linux CI for the new installer path remain pending.
Mojang/Azul pure planners and offline fixtures do not replace live network
acceptance.
