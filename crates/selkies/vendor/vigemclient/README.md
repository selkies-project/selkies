# ViGEmClient (vendored)

Vendored from <https://github.com/nefarius/ViGEmClient> at commit
`b66d02d57e32cc8595369c53418b843e958649b4`, MIT-licensed (see `LICENSE`).

Only the sources the static build needs are copied: `src/ViGEmClient.cpp` with
`Internal.h`/`UniUtil.h`, and the public headers under `include/ViGEm/`.
`build.rs` compiles them into a static library on Windows hosts (the driver
itself remains an external prerequisite; see `docs/windows-drivers.md`).
Update by re-copying from upstream and keeping this file's commit current.
