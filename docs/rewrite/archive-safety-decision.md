# Approved narrow archive safety exception

On 2026-10-24 the project owner approved preserving legitimate internal archive
links while rejecting links that would allow extraction writes to escape the
staging directory. This is an explicit security compatibility exception: rejecting
such unsafe archives may differ from the pinned Zig implementation's acceptance
behavior. The boundary concerns where extraction may write, not whether a path
contains a symbolic link in the abstract.

## What remains compatible

- Legitimate internal archive links remain part of the intended supported behavior.
- Previously verified read-only aliases such as `instance.json` and `level.dat`
  remain supported. This decision is not a blanket symbolic-link ban.
- Normal protocol, CLI and disk behavior still follows the pinned reference.
  Unrelated differences, including ZIP CRC acceptance, are not automatically
  defects or covered by this archive-specific exception. Confirmed original
  defects are tracked separately in the [defect ledger](original-core-defects.md).
- This decision does not authorize changes to Zig `main` or a mainline switch.

## Implementation and verification status

Managed Java runtime archive installation and staging confinement are now
implemented in Rust (`rust/src/java/tar_extract.rs` and
`rust/src/java/installer.rs`). On Unix, every staging directory traversal and
file/link creation uses `O_NOFOLLOW` descriptor-relative operations; on Windows,
handle-relative opens reject reparse points; and symlink entries are checked by
`runtime_plan::validate_link_target` to preserve legitimate internal relative
links while rejecting any staging escape.

Local macOS ARM64 unit tests and offline integration tests
(`rust/tests/java_runtime_install.rs`) pass against adversarial symlinks,
traversal attempts, and cleanup behavior. Four-platform native CI (including
Windows and Linux) and live Mojang/Azul network acceptance remain pending, so
this update does not satisfy the remaining [replacement gates](README.md).
