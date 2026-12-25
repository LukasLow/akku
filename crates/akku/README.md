# akku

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
    Html::new("<h1>Hello</h1>")
}

#[akku::http::get("/users/{id}")]
async fn user(Path(id): Path<u64>) -> Html {
    Html::new(format!("<h1>User {id}</h1>"))
}

#[akku::http::main]
async fn main() -> Result<()> {
    App::new().mount(home).mount(user).serve("127.0.0.1:3000").await
}
```

See the repository [README](https://github.com/LukasLow/akku),
[Namespace](https://github.com/LukasLow/akku/blob/main/Namespace.md) and
[API docs](https://github.com/LukasLow/akku/blob/main/docs/API.md).
