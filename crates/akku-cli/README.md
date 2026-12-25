# akku-cli

Small project scaffolder for Akku.

```sh
cargo install akku-cli
akku new hello
cd hello
cargo run
```

The `new` command writes a Cargo project with the `html` and `http` features enabled and a minimal
attribute-routed HTTP server.

## Preview module features

Run `akku features` in a project to scan its `src/` directory, or pass a Rust
file or directory to `akku features <path>`. For code using `akku::json` and
`akku::http::client::Client` it prints a command like this:

```sh
cargo add akku@0.0.3 --no-default-features --features http-client,json
```

This is a read-only suggestion. Review your existing Cargo features too:
`cargo add` can retain previously selected features. The scanner recognizes
explicit paths, attributes and grouped imports, skips symlinks, comments and
strings, and does not expand macros, resolve crate aliases or evaluate
conditional compilation. Glob imports at the crate root and the prelude need
manual selection. Ambiguous HTTP imports may select the full server feature.
