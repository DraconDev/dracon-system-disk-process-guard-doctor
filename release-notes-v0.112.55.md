# dracon-system v0.112.55 (2026-12-25)

Disk, memory and process guard for developer machines.

## What's Changed

- CPU caps no longer throttle live agent sessions. Capping one busy child used to
  slow its whole terminal; only abandoned workloads are capped now.
- The automatic Nix store clean-up runs at most once a day instead of on every
  cleanup pass. Critical disk usage still triggers it at once.
- New setting `nix_gc_min_interval_hours` (default 24; 0 restores the old
  behaviour).

See CHANGELOG.md for details.

## Install

```bash
# --root puts the binary where the shipped unit's ExecStart expects it.
cargo install dracon-system --version 0.112.55 --root "$HOME/.local"
```

**Full Changelog**: https://github.com/DraconDev/dracon-system-disk-process-guard-doctor/compare/dracon-system-v0.112.54...dracon-system-v0.112.55
