//! Workspace file operations and file search for XunCode.
//!
//! These routines back the plugin `fs.*` and `workspace.findFiles` host API on
//! Android. They are intentionally small, dependency-light and synchronous:
//! callers run them on a background thread via the Kotlin bridge.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};
use walkdir::WalkDir;

/// Glob matcher with the same semantics as the Dart fallback:
/// `**` matches any characters (including `/`), `*` matches anything except
/// `/`, `?` matches a single non-`/` character and an empty pattern matches
/// everything.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    if pattern.is_empty() {
        return true;
    }
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let n = p.len();
    let m = t.len();
    // dp[i][j] = pattern[i..] matches text[j..]
    let mut dp = vec![vec![false; m + 1]; n + 1];
    dp[n][m] = true;
    for j in 0..m {
        dp[n][j] = false;
    }
    for i in (0..n).rev() {
        let is_double_star = p[i] == b'*' && i + 1 < n && p[i + 1] == b'*';
        let is_globstar_dir = is_double_star && i + 2 < n && p[i + 2] == b'/';
        for j in (0..=m).rev() {
            dp[i][j] = if is_globstar_dir {
                // `**/` matches zero or more complete directory segments.
                let at_boundary = j == 0 || t[j - 1] == b'/';
                (at_boundary && dp[i + 3][j]) || (j < m && dp[i][j + 1])
            } else if is_double_star {
                // `**` matches anything, including `/`.
                dp[i + 2][j] || (j < m && dp[i][j + 1])
            } else if p[i] == b'*' {
                // `*` matches anything except `/`.
                dp[i + 1][j] || (j < m && t[j] != b'/' && dp[i][j + 1])
            } else if p[i] == b'?' {
                j < m && t[j] != b'/' && dp[i + 1][j + 1]
            } else {
                j < m && p[i] == t[j] && dp[i + 1][j + 1]
            };
        }
    }
    dp[0][0]
}

fn relative_slash_path(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Recursively finds files under `root` whose relative path matches `pattern`.
pub fn find_files(root: &str, pattern: &str, limit: usize) -> Result<Vec<String>, String> {
    if root.is_empty() {
        return Ok(Vec::new());
    }
    let root_path = Path::new(root);
    if !root_path.is_dir() {
        return Ok(Vec::new());
    }
    let max = if limit == 0 { 1000 } else { limit };
    let mut out = Vec::new();
    for entry in WalkDir::new(root_path).follow_links(false).into_iter().flatten() {
        if out.len() >= max {
            break;
        }
        if entry.path() == root_path {
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = relative_slash_path(root_path, entry.path());
        let matched = if pattern.contains('/') {
            glob_match(pattern, &rel)
        } else {
            // Basename-only patterns (e.g. `*.txt`) also match nested files,
            // mirroring the plugin workspace search fallback.
            let base = rel.rsplit('/').next().unwrap_or(rel.as_str());
            glob_match(pattern, &rel) || glob_match(pattern, base)
        };
        if matched {
            out.push(entry.path().to_string_lossy().into_owned());
        }
    }
    Ok(out)
}

pub fn read_file(path: &str) -> Result<Option<String>, String> {
    let p = Path::new(path);
    match fs::metadata(p) {
        Ok(meta) => {
            if meta.is_dir() {
                return Err(format!("path is a directory: {path}"));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    }
    let mut file = fs::File::open(p).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

pub fn write_file(path: &str, data: &str, append: bool) -> Result<bool, String> {
    let p = Path::new(path);
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if append {
        opts.append(true);
    } else {
        opts.truncate(true);
    }
    let mut file = opts.open(p).map_err(|e| e.to_string())?;
    file.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
    Ok(true)
}

pub fn delete_path(path: &str, recursive: bool) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.to_string()),
    };
    if meta.file_type().is_dir() {
        if recursive {
            fs::remove_dir_all(path).map_err(|e| e.to_string())?;
        } else {
            fs::remove_dir(path).map_err(|e| e.to_string())?;
        }
    } else {
        fs::remove_file(path).map_err(|e| e.to_string())?;
    }
    Ok(true)
}

pub fn delete_file(path: &str) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.to_string()),
    };
    if meta.file_type().is_dir() {
        return Ok(false);
    }
    fs::remove_file(path).map_err(|e| e.to_string())?;
    Ok(true)
}

pub fn delete_dir(path: &str) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.to_string()),
    };
    if !meta.file_type().is_dir() {
        return Ok(false);
    }
    fs::remove_dir_all(path).map_err(|e| e.to_string())?;
    Ok(true)
}

pub fn create_dir(path: &str) -> Result<bool, String> {
    fs::create_dir_all(path).map_err(|e| e.to_string())?;
    Ok(true)
}

pub fn exists(path: &str) -> Result<bool, String> {
    Ok(fs::metadata(path).is_ok())
}

pub fn list_dir(path: &str) -> Result<Vec<Value>, String> {
    let rd = match fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.kind() == std::io::ErrorKind::NotADirectory =>
        {
            return Ok(Vec::new())
        }
        Err(e) => return Err(e.to_string()),
    };
    let mut entries: Vec<(String, String, bool)> = Vec::new();
    for item in rd {
        let entry = item.map_err(|e| e.to_string())?;
        let file_type = entry.file_type().map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let full = entry.path().to_string_lossy().into_owned();
        entries.push((name, full, file_type.is_dir()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries
        .into_iter()
        .map(|(name, path, is_dir)| {
            json!({
                "name": name,
                "path": path,
                "isDir": is_dir,
            })
        })
        .collect())
}

fn copy_symlink(from: &Path, to: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let target = fs::read_link(from).map_err(|e| e.to_string())?;
        if let Some(parent) = to.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        let _ = fs::remove_file(to);
        std::os::unix::fs::symlink(target, to).map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (from, to);
        Ok(())
    }
}

pub fn copy_path(from: &str, to: &str) -> Result<bool, String> {
    let from_path = Path::new(from);
    let to_path = Path::new(to);
    let meta = match fs::symlink_metadata(from_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.to_string()),
    };
    if meta.file_type().is_symlink() {
        copy_symlink(from_path, to_path)?;
        return Ok(true);
    }
    if meta.is_file() {
        if let Some(parent) = to_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        fs::copy(from_path, to_path).map_err(|e| e.to_string())?;
        return Ok(true);
    }
    if !meta.is_dir() {
        return Ok(false);
    }
    fs::create_dir_all(to_path).map_err(|e| e.to_string())?;
    for entry in WalkDir::new(from_path).follow_links(false).into_iter().flatten() {
        if entry.path() == from_path {
            continue;
        }
        let rel: PathBuf = match entry.path().strip_prefix(from_path) {
            Ok(r) => r.to_path_buf(),
            Err(_) => continue,
        };
        let dst = to_path.join(rel);
        let ft = entry.file_type();
        if ft.is_dir() {
            fs::create_dir_all(&dst).map_err(|e| e.to_string())?;
        } else if ft.is_file() {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            fs::copy(entry.path(), &dst).map_err(|e| e.to_string())?;
        } else if ft.is_symlink() {
            copy_symlink(entry.path(), &dst)?;
        }
    }
    Ok(true)
}

pub fn move_path(from: &str, to: &str) -> Result<bool, String> {
    let from_path = Path::new(from);
    match fs::symlink_metadata(from_path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.to_string()),
    }
    let to_path = Path::new(to);
    if let Some(parent) = to_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    match fs::rename(from_path, to_path) {
        Ok(()) => Ok(true),
        Err(err) => {
            // Cross-device rename: copy recursively then remove the source.
            let cross_device = {
                #[cfg(unix)]
                {
                    err.raw_os_error() == Some(libc::EXDEV)
                }
                #[cfg(not(unix))]
                {
                    false
                }
            };
            if !cross_device {
                return Err(err.to_string());
            }
            copy_path(from, to)?;
            delete_path(from, true)?;
            Ok(true)
        }
    }
}

fn millis(t: std::io::Result<std::time::SystemTime>) -> i64 {
    t.ok()
        .and_then(|v| v.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn stat(path: &str) -> Result<Option<Value>, String> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let modified_ms = millis(meta.modified());
    let created_ms = {
        let c = millis(meta.created());
        if c == 0 {
            modified_ms
        } else {
            c
        }
    };
    Ok(Some(json!({
        "size": meta.len(),
        "modifiedMs": modified_ms,
        "createdMs": created_ms,
        "isFile": meta.is_file(),
        "isDir": meta.is_dir(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "xuncode_fs_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn glob_semantics_match_dart_fallback() {
        assert!(glob_match("", "anything/here.rs"));
        assert!(glob_match("**/*.dart", "lib/main.dart"));
        assert!(glob_match("**/*.dart", "lib/services/plugin.dart"));
        assert!(glob_match("*.md", "README.md"));
        assert!(!glob_match("*.md", "docs/README.md"));
        assert!(glob_match("src/?.rs", "src/a.rs"));
        assert!(!glob_match("src/?.rs", "src/ab.rs"));
        assert!(!glob_match("src/?.rs", "src//.rs"));
        assert!(glob_match("**/test/**", "a/b/test/c/d.txt"));
        assert!(!glob_match("**/test/**", "a/btest/c.txt"));
    }

    #[test]
    fn find_files_filters_by_glob_and_limit() {
        let dir = temp_dir("find");
        fs::create_dir_all(dir.join("src/nested")).unwrap();
        fs::write(dir.join("a.txt"), "a").unwrap();
        fs::write(dir.join("src/b.txt"), "b").unwrap();
        fs::write(dir.join("src/nested/c.dart"), "c").unwrap();

        let mut tr = find_files(dir.to_str().unwrap(), "*.txt", 100).unwrap();
        tr.sort();
        let names: Vec<String> = tr
            .iter()
            .map(|p| {
                Path::new(p)
                    .strip_prefix(&dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(names, vec!["a.txt".to_string(), "src/b.txt".to_string()]);

        let limited = find_files(dir.to_str().unwrap(), "**/*", 2).unwrap();
        assert_eq!(limited.len(), 2);

        let dart = find_files(dir.to_str().unwrap(), "**/*.dart", 10).unwrap();
        assert_eq!(dart.len(), 1);
        assert!(dart[0].ends_with("c.dart"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_write_append_delete_and_list() {
        let dir = temp_dir("rw");
        let file = dir.join("nested/file.txt");
        let path = file.to_str().unwrap().to_string();

        assert_eq!(read_file(&path).unwrap(), None);
        write_file(&path, "hello", false).unwrap();
        write_file(&path, " world", true).unwrap();
        assert_eq!(read_file(&path).unwrap().as_deref(), Some("hello world"));
        assert!(exists(&path).unwrap());

        let list = list_dir(dir.to_str().unwrap()).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["name"], "nested");
        assert_eq!(list[0]["isDir"], true);

        let st = stat(&path).unwrap().unwrap();
        assert_eq!(st["size"], json!(11));
        assert_eq!(st["isFile"], true);
        assert_eq!(st["isDir"], false);

        assert_eq!(delete_file(&path).unwrap(), true);
        assert_eq!(delete_file(&path).unwrap(), false);
        assert_eq!(read_file(&path).unwrap(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_and_move_directories() {
        let dir = temp_dir("copy");
        let src = dir.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/a.txt"), "data").unwrap();

        let copied = dir.join("copied");
        assert!(copy_path(src.to_str().unwrap(), copied.to_str().unwrap()).unwrap());
        assert_eq!(
            fs::read_to_string(copied.join("sub/a.txt")).unwrap(),
            "data"
        );
        assert!(!copy_path(
            dir.join("missing").to_str().unwrap(),
            dir.join("x").to_str().unwrap()
        )
        .unwrap());

        let moved = dir.join("moved");
        assert!(move_path(copied.to_str().unwrap(), moved.to_str().unwrap()).unwrap());
        assert!(!copied.exists());
        assert_eq!(fs::read_to_string(moved.join("sub/a.txt")).unwrap(), "data");
        assert!(!move_path(
            dir.join("missing").to_str().unwrap(),
            dir.join("y").to_str().unwrap()
        )
        .unwrap());
        let _ = fs::remove_dir_all(&dir);
    }
}
