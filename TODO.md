# TODO

Triaged 2026-09-24. The invariant mismatches recorded on 2026-07-16 were resolved by
amending `AGENTS.md` rather than the code. Items judged not worth doing are listed at the
bottom so they are not rediscovered.

## 1. Delete `ServiceContainer`

`infrastructure/di/service_container.rs` is still the "Phase 0" skeleton: it holds only
`settings`, `fs`, `cmd`, it caches nothing despite its doc comment, and it has no
production call sites. It is referenced only by the `lib.rs` doc example (`lib.rs:20,23`)
and a re-export (`lib.rs:36`). The real composition happens in the `main.rs` handlers.
Delete the module, the `di` mod and the `lib.rs` references.

---

## Won't do

| Item | Reason |
|---|---|
| Add `read_dir` to `FileSystem` and migrate the 16 walkdir sites | No mock filesystem exists, so the trait buys no testability. `AGENTS.md` now allows walkdir for enumeration. |
| Mock `FileSystem` | 21 methods. `TempDir` + `RealFileSystem` tests real syscall behaviour and works. |
| Route the `$EDITOR` calls in `main.rs` through `CommandRunner::run_interactive` | CLI layer, out of scope of the invariant; nothing tests it. |
| Route `main.rs` `std::fs` calls (scaffolding, hook install, permissions) through `FileSystem` | CLI layer, out of scope. |
| `@@` in a filename breaks sentinel parsing (`parse_sentinel_name`) | Nobody names files like that. If it ever matters, reject such names at `swap init`. |
| Non-UTF-8 filenames mangled by `restore_path` | Linux-only, no real use case. APFS rejects them. |
