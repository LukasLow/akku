# Akku

Akku is a pragmatic Rust battery pack: one dependency, one namespace, clear
APIs, opt-in power. It is **not** a replacement for the Rust standard library.

Starting with 0.0.3, the default feature set is empty. Enable modules by
name. Cargo includes their prerequisites automatically.

- `features = ["json"]` builds the JSON module without external dependencies.
- `features = ["native"]` enables all dependency-free modules.
- `features = ["full"]` restores the complete 0.0.2 API, including HTTP.
- `http-client` enables the synchronous, plain HTTP/1.1 client without the server.
- `http` brings in axum, Tokio and the route macros. `html` works independently.
- `task` and `net` share a reactor and enable each other. `diff` enables `text`.

For the web example below, use:

```toml
[dependencies]
akku = { version = "0.0.3", features = ["html", "http"] }
```

```rust
use akku::html::Html;
use akku::http::{App, Path, Result};

#[akku::http::get("/")]
async fn home() -> Html {
    Html::new("<h1>Hello from Akku</h1>")
}

#[akku::http::get("/users/{id}")]
async fn user(Path(id): Path<u64>) -> Html {
    Html::new(format!("<h1>User {id}</h1>"))
}

#[akku::http::main]
async fn main() -> Result<()> {
    App::new()
        .mount(home)
        .mount(user)
        .serve("127.0.0.1:3000")
        .await
}
```

Run it:

```sh
cargo run
# http://127.0.0.1:3000/
# http://127.0.0.1:3000/users/7
```

Use `akku features [path]` from [akku-cli](crates/akku-cli/README.md) to preview
a `cargo add` command for explicit module paths. It does not modify files.

## Status

Packages on crates.io:

- [akku](https://crates.io/crates/akku)
- [akku-drive](https://crates.io/crates/akku-drive)
- [akku-cli](https://crates.io/crates/akku-cli)

The web example uses:

- `akku::html` — trusted HTML and escaping
- `akku::http` — attribute routes, `App`, `Request`, `Response`, `Path`, `Result`
- `akku-drive` — the attribute macros behind `akku::http`
- `akku-cli` — `akku new <name>`

The HTTP backend is axum 0.8 behind the Akku API. `App::into_axum` is the
explicit escape hatch; the public Akku API is the stable surface.

## Namespace

Akku uses flat domain modules, not one crate per concept:

```text
akku::html
akku::http
akku::json
akku::time
akku::units
```

There is no global `akku::get`, `akku::Value` or `akku::Server`. The rules and
the reserved names are in [`Namespace.md`](Namespace.md).

## Crates

| Crate | Role |
|---|---|
| `akku` | The only dependency users normally add |
| `akku-drive` | Proc-macros; re-exported by `akku::http` |
| `akku-cli` | `akku new <name>` project scaffolder |

## Documentation

- [Concept](CONCEPT.md)
- [Namespace](Namespace.md)
- [HTTP API](docs/API.md)
- [Changelog](CHANGELOG.md)
- [Contributing](CONTRIBUTING.md)
- [Security](SECURITY.md)

## License

MPL-2.0, the same license as dree.

The already published `0.0.1` package metadata says Apache-2.0. The repository
and future releases use MPL-2.0; the license change applies from the next
published version.
