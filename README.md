# logos-chat-module — `rust-bindings-exploration` branch

> Experimental Rust implementation of `chat_module`. See `master` for the
> canonical C++ implementation that wraps the `liblogoschat` C library.

A Rust [Logos Module](https://github.com/logos-co/logos-liblogos) that wraps
[libchat](https://github.com/logos-messaging/libchat) and exposes
e2e-encrypted chat over the Logos IPC bus. Loaded as a `c-ffi` module by
`liblogos_core`; depends on `delivery_module` at runtime (declared in
`metadata.json`).

A companion QML UI App lives on the `rust-bindings-exploration` branch of
[`logos-chat-ui`](https://github.com/logos-co/logos-chat-ui/tree/rust-bindings-exploration).

## Build

```bash
nix build .#chat_module       # full Qt plugin
cargo build --release         # Rust staticlib only (cargo deps via git)
```

`cargo` requires `pkg-config` and `openssl` system libraries (transitive via
`libchat`'s storage/crypto stack).

### First-time Nix build

`Cargo.toml` references `libchat` and `logos-rust-sdk` from their upstream git
repos, so `Cargo.lock` records git source hashes. Nix needs an explicit
`outputHashes` entry for each git dependency before it will fetch them
reproducibly. Workflow:

1. `cargo generate-lockfile` (network) writes `Cargo.lock`.
2. `nix build .#chat_module` fails with "missing hash for X-Y.Z".
3. Paste each printed hash into `outputHashes = { … };` in `flake.nix`.
4. Re-run `nix build` until it succeeds.

## API

C-FFI surface: [`include/chat_module.h`](include/chat_module.h).
Each `chat_module_*` function becomes a callable plugin method (the
`chat_module_` prefix is stripped by the codegen).

## Runtime

End-to-end chat requires a running `delivery_module` Logos Module in the same
`modules/` directory. Build and stage `delivery_module` separately, then load
`chat_module` via `logoscore` or Basecamp.
