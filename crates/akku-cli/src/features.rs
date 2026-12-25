//! Read-only feature suggestions for explicit Akku paths.
use crate::catalog::rust_tokens;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

const MODULES: &str = "algo archive base64 bytes cache cli config csv dotenv env error fs hex html http id ini io json kv log markdown math mime net process regex sse task template term test text time toml units url ws xdr xml yaml diff";

pub fn run(args: &[String]) -> Result<(), String> {
    let path = match args {
        [] => Path::new("src"),
        [path] if path == "--help" || path == "-h" => {
            println!("Usage: akku features [path]\nPreview only. Scans Rust files under src/ by default. Review aliases, cfg branches and generated code manually.");
            return Ok(());
        }
        [path] => Path::new(path),
        _ => return Err("usage: akku features [path]".into()),
    };
    let mut found = BTreeSet::new();
    visit(path, &mut found).map_err(|err| format!("{}: {err}", path.display()))?;
    if found.contains("http") {
        found.remove("http-client");
    }
    if found.is_empty() {
        return Err("no explicit akku:: paths found".into());
    }
    println!(
        "cargo add akku@{} --no-default-features --features {}",
        env!("CARGO_PKG_VERSION"),
        found.into_iter().collect::<Vec<_>>().join(",")
    );
    Ok(())
}

fn visit(path: &Path, found: &mut BTreeSet<String>) -> Result<(), String> {
    let kind = path
        .symlink_metadata()
        .map_err(|err| err.to_string())?
        .file_type();
    if kind.is_dir() {
        for entry in fs::read_dir(path).map_err(|err| err.to_string())? {
            let item = entry.map_err(|err| err.to_string())?;
            if item.file_name() != "target" && item.file_name() != ".git" {
                visit(&item.path(), found)?;
            }
        }
    } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
        let src = fs::read_to_string(path).map_err(|err| err.to_string())?;
        scan(&src, found).map_err(|err| format!("{}: {err}", path.display()))?;
    }
    Ok(())
}

fn scan(src: &str, found: &mut BTreeSet<String>) -> Result<(), String> {
    let tokens = rust_tokens(src);
    let at = |i: usize| tokens.get(i).map_or("", |(word, _)| word.as_str());
    let mut record = |index: usize| -> Result<(), String> {
        let name = at(index);
        if !MODULES.split_whitespace().any(|module| module == name) {
            return Err(format!(
                "cannot infer features for akku::{name}, choose the features manually"
            ));
        }
        let feature = if name == "http"
            && at(index + 1) == ":"
            && at(index + 2) == ":"
            && matches!(at(index + 3), "client" | "types")
        {
            "http-client"
        } else {
            name
        };
        found.insert(feature.to_owned());
        Ok(())
    };
    for (index, (word, depth)) in tokens.iter().enumerate() {
        if word != "akku" || at(index + 1) != ":" || at(index + 2) != ":" {
            continue;
        }
        let start = index + 3;
        if at(start) != "{" {
            record(start)?;
            continue;
        }
        for (next, (_, level)) in tokens.iter().enumerate().skip(start + 1) {
            if level <= depth {
                break;
            }
            if *level == depth + 1 && (next == start + 1 || at(next - 1) == ",") {
                record(next)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_paths_groups_and_attributes() {
        let mut found = BTreeSet::new();
        scan("use akku::{json::{parse, Value}, fs as files}; #[akku::http::get(\"/\")] fn main() { akku::json::parse(input); }", &mut found).unwrap();
        assert_eq!(
            found.into_iter().collect::<Vec<_>>(),
            ["fs", "http", "json"]
        );
    }

    #[test]
    fn ignores_comments_and_strings_and_detects_plain_client() {
        let mut found = BTreeSet::new();
        scan(
            r##"// akku::fs
        /* akku::http::App */
        let text = r#"akku::task"#;
        use akku::http::client::Client;"##,
            &mut found,
        )
        .unwrap();
        assert_eq!(found.into_iter().collect::<Vec<_>>(), ["http-client"]);
    }

    #[test]
    fn ambiguous_imports_are_not_guessed() {
        for source in ["use akku::*;", "use akku::prelude::*;", "use akku::fake;"] {
            assert!(scan(source, &mut BTreeSet::new()).is_err());
        }
    }
}
