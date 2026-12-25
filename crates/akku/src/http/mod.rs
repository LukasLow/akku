//! HTTP routing, server boundary, core types, and HTTP/1.1 client.
//!
//! The `http-client` feature enables the synchronous HTTP/1.1 [client] and
//! shared [types] without external dependencies. It supports plain HTTP only.
//!
//! The `http` feature also enables the axum-backed server, attribute macros
//! and the `App::into_axum` escape hatch.
//!
//! ```
//! use akku::http::client::{Client, ClientError};
//!
//! let result = Client::new().get("https://example.com").send();
//! assert!(matches!(result, Err(ClientError::UnsupportedScheme(_))));
//! ```
//!
//! ```no_run
//! # #[cfg(all(feature = "http", feature = "html"))]
//! # mod example {
//! use akku::html::Html;
//! use akku::http::{App, Path, Result};
//!
//! #[akku::http::get("/users/{id}")]
//! async fn user(Path(id): Path<u64>) -> Html {
//!     Html::new(format!("<h1>User {id}</h1>"))
//! }
//!
//! #[akku::http::main]
//! async fn main() -> Result<()> {
//!     App::new().mount(user).serve("127.0.0.1:3000").await
//! }
//! # }
//! # fn main() {}
//! ```

pub mod client;
#[cfg(feature = "http")]
pub mod server;
pub mod types;

#[cfg(feature = "http")]
pub use server::{
    __private, delete, get, main, ok_html, ok_json_raw, ok_text, patch, post, put, redirect,
    status_text, App, Error, Mount, Path, Request, Response, ResponseBuilder, Result, Router,
};
pub use types::{Headers, InvalidMethodError, Method, StatusCode};
