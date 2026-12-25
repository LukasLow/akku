//! Akku is a pragmatic battery pack for Rust.
//!
//! The public surface is intentionally flat and domain-namespaced — every module
//! owns its names (`akku::json::Value`, `akku::toml::Value`, `akku::http::App`).
//! There is no global `akku::get` or `akku::Value`. See the repository's
//! `Namespace.md` and `docs/CATALOG.md` for the full rules and module catalog.
//!
//! # Cargo features
//!
//! No modules or external dependencies are enabled by default. Choose features
//! by module name, for example `json` or `http`. Internal prerequisites are
//! enabled automatically. Use `http-client` for plain HTTP/1.1 without the server.
//! `native` enables all dependency-free modules and
//! `full` restores the complete API available by default in 0.0.2.
//!
//! # Quick start (features `html` and `http`)
//!
//! ```ignore
//! use akku::html::Html;
//! use akku::http::{App, Path, Result};
//!
//! #[akku::http::get("/")]
//! async fn home() -> Html {
//!     Html::new("<h1>Hello from Akku</h1>")
//! }
//!
//! #[akku::http::get("/users/{id}")]
//! async fn user(Path(id): Path<u64>) -> Html {
//!     Html::new(format!("<h1>User {id}</h1>"))
//! }
//!
//! #[akku::http::main]
//! async fn main() -> Result<()> {
//!     App::new()
//!         .mount(home)
//!         .mount(user)
//!         .serve("127.0.0.1:3000")
//!         .await
//! }
//! ```
//!
//! ```toml
//! akku = { version = "0.0.3", features = ["html", "http"] }
//! ```

// `unsafe` is only allowed in allowlisted `sys` submodules (see
// `.github/unsafe-allowlist.txt`), which opt in with `#![allow(unsafe_code)]`.
#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

#[cfg(feature = "algo")]
pub mod algo;
#[cfg(feature = "archive")]
pub mod archive;
#[cfg(feature = "base64")]
pub mod base64;
#[cfg(feature = "bytes")]
pub mod bytes;
#[cfg(feature = "cache")]
pub mod cache;
#[cfg(feature = "cli")]
pub mod cli;
#[cfg(feature = "config")]
pub mod config;
#[cfg(feature = "csv")]
pub mod csv;
#[cfg(feature = "dotenv")]
pub mod dotenv;
#[cfg(feature = "env")]
pub mod env;
#[cfg(feature = "error")]
pub mod error;
#[cfg(feature = "fs")]
pub mod fs;
#[cfg(feature = "hex")]
pub mod hex;
#[cfg(feature = "html")]
pub mod html;
#[cfg(feature = "http-client")]
pub mod http;

#[cfg(feature = "id")]
pub mod id;
#[cfg(feature = "ini")]
pub mod ini;
#[cfg(feature = "io")]
pub mod io;
#[cfg(feature = "json")]
pub mod json;
#[cfg(feature = "kv")]
pub mod kv;
#[cfg(feature = "log")]
pub mod log;
#[cfg(feature = "markdown")]
pub mod markdown;
#[cfg(feature = "math")]
pub mod math;
#[cfg(feature = "mime")]
pub mod mime;
#[cfg(feature = "net")]
pub mod net;
#[cfg(feature = "process")]
pub mod process;
#[cfg(feature = "regex")]
pub mod regex;
#[cfg(feature = "sse")]
pub mod sse;
#[cfg(feature = "sync")]
pub mod sync;
#[cfg(feature = "task")]
pub mod task;
#[cfg(feature = "template")]
pub mod template;
#[cfg(feature = "term")]
pub mod term;
#[cfg(feature = "test")]
pub mod test;
#[cfg(feature = "text")]
pub mod text;
#[cfg(feature = "time")]
pub mod time;
#[cfg(feature = "toml")]
pub mod toml;
#[cfg(feature = "units")]
pub mod units;
#[cfg(feature = "url")]
pub mod url;
#[cfg(feature = "vfs")]
pub mod vfs;
#[cfg(feature = "ws")]
pub mod ws;
#[cfg(feature = "xdr")]
pub mod xdr;
#[cfg(feature = "xml")]
pub mod xml;
#[cfg(feature = "yaml")]
pub mod yaml;

#[cfg(feature = "text")]
pub use crate::text::diff;

/// The small, curated set of names most applications need.
///
/// The prelude is convenience, not the namespace. Anything not here stays
/// available at its full domain path.
pub mod prelude {
    #[cfg(feature = "html")]
    pub use crate::html::Html;

    #[cfg(feature = "http")]
    pub use crate::http::{get, main, post, App, Path, Result};
}
