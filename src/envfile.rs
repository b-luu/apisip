//! Reading and writing `.env` files without losing comments or ordering.
//! Files are always written with mode 0600.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result};

/// Names of the variables set in the process before `load` read `.env`.
static PRESET: OnceLock<HashSet<String>> = OnceLock::new();

/// Loads `.env` into the process environment. Variables already set win
/// over the file; `shadowed` reports the ones whose value differs.
pub fn load(path: &Path) -> Result<()> {
    PRESET.get_or_init(|| {
        std::env::vars_os()
            .filter_map(|(k, _)| k.into_string().ok())
            .collect()
    });
    if path.exists() {
        dotenvy::from_path(path)
            .map_err(|e| anyhow::anyhow!("reading {}: {}", path.display(), describe(&e)))?;
    }
    Ok(())
}

/// Keys with a value in `.env` that a variable set before `load` overrides
/// with another value. Names only: the values are secrets.
/// Empty unless `load` ran in this process.
pub fn shadowed(path: &Path) -> Result<Vec<String>> {
    let Some(preset) = PRESET.get() else {
        return Ok(Vec::new());
    };
    let mut seen = HashSet::new();
    Ok(read(path)?
        .into_iter()
        // The first line of a key is the one loading uses.
        .filter(|(k, _)| seen.insert(k.clone()))
        .filter(|(k, v)| {
            !v.is_empty()
                && preset.contains(k)
                && std::env::var_os(k).is_some_and(|p| p != v.as_str())
        })
        .map(|(k, _)| k)
        .collect())
}

/// Parses `KEY=VALUE` lines the same way `dotenvy` does for our own output.
pub(crate) fn read(path: &Path) -> Result<Vec<(String, String)>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let mut file = BufReader::new(
        std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?,
    );
    if file.fill_buf()?.starts_with("\u{feff}".as_bytes()) {
        file.consume("\u{feff}".len());
    }
    let mut out = Vec::new();
    for item in dotenvy::from_read_iter(file) {
        out.push(
            item.map_err(|e| anyhow::anyhow!("parsing {}: {}", path.display(), describe(&e)))?,
        );
    }
    Ok(out)
}

/// A `dotenvy` error without the offending line, which may hold a secret.
pub fn describe(e: &dotenvy::Error) -> String {
    match e {
        dotenvy::Error::LineParse(line, at) => {
            // Without `=`, the whole line could be a pasted secret: name no key.
            let key = line.split_once('=').map_or("", |(k, _)| k.trim());
            let key =
                if !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    format!(" for `{key}`")
                } else {
                    String::new()
                };
            format!("malformed line{key} (character {at}); expected KEY=VALUE")
        }
        other => other.to_string(),
    }
}

pub(crate) fn get(path: &Path, key: &str) -> Result<Option<String>> {
    Ok(read(path)?
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v))
}

/// Sets `Some(value)` keys, and adds `None` keys with an empty value when
/// they are absent. Other lines are kept as they are.
pub(crate) fn upsert(path: &Path, updates: &[(String, Option<String>)]) -> Result<()> {
    let existing = if path.exists() {
        std::fs::read_to_string(path)?
    } else {
        String::new()
    };
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    for (key, value) in updates {
        let pos = lines.iter().position(|l| line_key(l) == Some(key.as_str()));
        match (pos, value) {
            (Some(i), Some(v)) => lines[i] = format!("{key}={}", quote(v)),
            (Some(_), None) => {}
            (None, v) => lines.push(format!(
                "{key}={}",
                v.as_deref().map(quote).unwrap_or_default()
            )),
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    write_private(path, text.as_bytes())
}

/// Writes `.env.example`: the same keys, empty values.
pub(crate) fn write_example(path: &Path, keys: &[String]) -> Result<()> {
    let mut text =
        String::from("# Copy to .env and fill in. apisip reads .env from the folder it runs in.\n");
    for k in keys {
        text.push_str(&format!("{k}=\n"));
    }
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

fn line_key(line: &str) -> Option<&str> {
    let l = line.trim_start();
    let l = l.strip_prefix("export ").unwrap_or(l);
    if l.starts_with('#') {
        return None;
    }
    l.split_once('=').map(|(k, _)| k.trim())
}

fn quote(v: &str) -> String {
    if v.chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:@+=,".contains(c))
    {
        v.to_string()
    } else {
        format!(
            "\"{}\"",
            v.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('$', "\\$")
        )
    }
}

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        opts.mode(0o600);
        let mut f = opts
            .open(path)
            .with_context(|| format!("writing {}", path.display()))?;
        // An existing file keeps its mode on open: narrow it before writing.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        f.write_all(bytes)?;
    }
    #[cfg(not(unix))]
    {
        let mut f = opts
            .open(path)
            .with_context(|| format!("writing {}", path.display()))?;
        f.write_all(bytes)?;
    }
    Ok(())
}

/// Adds `entry` to a `.gitignore`, creating it if needed.
pub(crate) fn ensure_gitignored(path: &Path, entry: &str) -> Result<()> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    if existing
        .lines()
        .any(|l| l.trim() == entry || l.trim() == format!("/{entry}"))
    {
        return Ok(());
    }
    let mut text = existing;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(entry);
    text.push('\n');
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

/// `****abcd` for display; never the whole secret.
pub(crate) fn mask(v: &str) -> String {
    if v.is_empty() {
        return "(empty)".into();
    }
    let n = v.chars().count();
    if n >= 12 {
        format!("****{}", v.chars().skip(n - 4).collect::<String>())
    } else {
        "****".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_keeps_comments_and_quotes_values() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".env");
        std::fs::write(&p, "# mine\nA=1\n").unwrap();
        upsert(
            &p,
            &[
                ("A".into(), Some("two words".into())),
                ("B".into(), None),
                ("C".into(), Some("p\"$x".into())),
            ],
        )
        .unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("# mine\n"));
        let parsed = read(&p).unwrap();
        assert_eq!(
            parsed,
            [
                ("A".into(), "two words".into()),
                ("B".into(), String::new()),
                ("C".into(), "p\"$x".into())
            ]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn parse_errors_never_quote_the_line() {
        let dir = tempfile::tempdir().unwrap();
        for (content, key) in [
            ("TOKEN=\"s3cr3t-value\n", Some("TOKEN")),
            ("s3cr3t-value\n", None),
        ] {
            let path = dir.path().join(".env");
            std::fs::write(&path, content).unwrap();
            let err = format!("{:#}", read(&path).unwrap_err());
            assert!(!err.contains("s3cr3t"), "{err}");
            let direct = describe(&dotenvy::from_path(&path).unwrap_err());
            assert!(!direct.contains("s3cr3t"), "{direct}");
            if let Some(key) = key {
                assert!(err.contains(key), "{err}");
            }
        }
    }

    #[test]
    fn write_private_narrows_an_existing_file() {
        // Checks the final mode only: that it is set before the write is not tested.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"A=1\n").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn masking() {
        assert_eq!(mask("sk_live_1234567890abcd"), "****abcd");
        assert_eq!(mask("short"), "****");
        assert_eq!(mask(""), "(empty)");
    }
}
