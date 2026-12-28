//! GitHub Git Data API sync backed by the Rust core.
//!
//! Mirrors the previous Dart implementation (`lib/services/git_sync_service.dart`):
//! pure Git Data API (blobs / trees / commits / refs), no libgit2. Handles
//! status diffing, pull with metadata-based cleanup and push with base-tree
//! updates. Uses `reqwest` with rustls and optional proxy support so the app's
//! proxy settings are honored.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION};
use reqwest::Proxy;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use walkdir::WalkDir;

const API: &str = "https://api.github.com";
const META_FILE: &str = ".xuncode_git_sync.json";
const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".dart_tool",
    ".gradle",
    ".idea",
    ".vscode",
    "node_modules",
    "build",
    "__pycache__",
    ".venv",
    "venv",
    ".next",
    "dist",
];

#[derive(Clone, Debug)]
pub struct ProxyCfg {
    kind: String,
    host: String,
    port: u16,
    username: String,
    password: String,
}

impl ProxyCfg {
    /// Parses the optional proxy object passed from Dart:
    /// `{"type": "http"|"https"|"socks5", "host", "port", "username", "password"}`.
    pub fn from_json(v: Option<&Value>) -> Result<Option<Self>, String> {
        let Some(obj) = v.and_then(|v| v.as_object()) else {
            return Ok(None);
        };
        let kind = obj
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("http")
            .to_ascii_lowercase();
        if kind == "direct" || kind.is_empty() {
            return Ok(None);
        }
        let host = obj
            .get("host")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let port = obj.get("port").and_then(|v| v.as_u64()).unwrap_or(0);
        if host.is_empty() || port == 0 || port > u16::MAX as u64 {
            return Ok(None);
        }
        let username = obj
            .get("username")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let password = obj
            .get("password")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        Ok(Some(ProxyCfg {
            kind,
            host,
            port: port as u16,
            username,
            password,
        }))
    }

    fn url(&self) -> String {
        let scheme = if self.kind == "socks5" || self.kind == "socks" {
            "socks5h"
        } else {
            "http"
        };
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.username.is_empty() {
            format!("{scheme}://{host}:{}", self.port)
        } else {
            format!(
                "{scheme}://{}:{}@{}:{}",
                percent_encode_userinfo(&self.username),
                percent_encode_userinfo(&self.password),
                host,
                self.port
            )
        }
    }
}

fn percent_encode_userinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn enc_branch(branch: &str) -> String {
    branch
        .split('/')
        .map(percent_encode_userinfo)
        .collect::<Vec<_>>()
        .join("/")
}

/// Parses `owner/repo`, `https://github.com/owner/repo(.git)` and
/// `git@github.com:owner/repo.git`. Returns `None` if invalid.
pub fn parse_repo(raw: &str) -> Option<(String, String)> {
    let mut s = raw.trim().to_string();
    if s.is_empty() {
        return None;
    }
    if s.to_ascii_lowercase().ends_with(".git") {
        s.truncate(s.len() - 4);
    }
    let s = s.trim_end_matches('/').to_string();
    if s.is_empty() {
        return None;
    }

    let mut owner: Option<String> = None;
    let mut repo: Option<String> = None;

    if let Some(rest) = s.strip_prefix("git@") {
        if let Some((host, path)) = rest.split_once(':') {
            if !host.is_empty() {
                let mut segs = path.split('/').filter(|p| !p.is_empty());
                if let (Some(o), Some(r)) = (segs.next(), segs.next()) {
                    owner = Some(o.to_string());
                    repo = Some(r.to_string());
                }
            }
        }
    } else {
        let has_scheme = s.contains("://");
        let with_scheme = if has_scheme {
            s.clone()
        } else {
            format!("https://{s}")
        };
        let url = url::Url::parse(&with_scheme).ok()?;
        let segs: Vec<String> = url
            .path_segments()
            .map(|it| {
                it.filter(|p| !p.is_empty())
                    .map(|p| p.to_string())
                    .collect()
            })
            .unwrap_or_default();
        if segs.len() >= 2 {
            owner = Some(segs[0].clone());
            repo = Some(segs[1].clone());
        } else if !has_scheme && segs.len() == 1 {
            let host = url.host_str().unwrap_or("");
            if !host.is_empty() {
                owner = Some(host.to_string());
                repo = Some(segs[0].clone());
            }
        }
    }

    let owner = owner?;
    let repo = repo?;
    if !is_valid_repo_part(&owner) || !is_valid_repo_part(&repo) {
        return None;
    }
    if repo == "." || repo == ".." {
        return None;
    }
    Some((owner, repo))
}

fn is_valid_repo_part(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// git blob SHA-1: `sha1("blob <len>\0" + bytes)`.
pub fn blob_sha(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", bytes.len()).as_bytes());
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(40);
    for b in digest.iter() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}

#[derive(Clone, Debug)]
struct RemoteHead {
    branch: String,
    default_branch: String,
    head_sha: Option<String>,
    tree_sha: Option<String>,
    empty: bool,
}

#[derive(Clone, Debug)]
struct RemoteEntry {
    sha: String,
    mode: String,
}

#[derive(Clone, Debug)]
struct LocalFile {
    path: String,
    sha: String,
    size: u64,
}

#[derive(Clone, Debug, Default)]
struct DiffResult {
    added: Vec<String>,
    modified: Vec<String>,
    deleted: Vec<String>,
    unchanged: usize,
}

impl DiffResult {
    fn has_changes(&self) -> bool {
        !self.added.is_empty() || !self.modified.is_empty() || !self.deleted.is_empty()
    }
}

struct GhClient {
    client: Client,
}

struct Api {
    gh: GhClient,
    owner: String,
    repo: String,
}

struct Resp {
    status: u16,
    data: Value,
}

impl GhClient {
    fn new(token: &str, proxy: Option<ProxyCfg>) -> Result<Self, String> {
        let mut headers = HeaderMap::new();
        let auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "invalid GitHub token header".to_string())?;
        headers.insert(AUTHORIZATION, auth);
        headers.insert(ACCEPT, HeaderValue::from_static("application/vnd.github+json"));
        headers.insert(
            "X-GitHub-Api-Version",
            HeaderValue::from_static("2022-11-28"),
        );

        let mut builder = Client::builder()
            .user_agent("XunCode-GitSync")
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(120))
            .default_headers(headers)
            .no_proxy();
        if let Some(p) = proxy {
            let proxy = Proxy::all(&p.url())
                .map_err(|e| format!("invalid proxy settings: {e}"))?;
            builder = builder.proxy(proxy);
        }
        let client = builder
            .build()
            .map_err(|e| format!("GitHub client init failed: {e}"))?;
        Ok(GhClient { client })
    }

    fn send(
        &self,
        rb: RequestBuilder,
        allow: &[u16],
        url_hint: &str,
    ) -> Result<Resp, String> {
        let res = rb
            .send()
            .map_err(|e| format!("GitHub request failed: {e}"))?;
        let status = res.status().as_u16();
        let text = res.text().unwrap_or_default();
        let data: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if (200..300).contains(&status) || allow.contains(&status) {
            return Ok(Resp { status, data });
        }
        let _ = url_hint;
        Err(api_error(status, &data))
    }
}

fn api_error(code: u16, data: &Value) -> String {
    let mut msg = data
        .get("message")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "GitHub API error".to_string());
    match code {
        401 => "GitHub token expired or invalid - sign in again".to_string(),
        403 => {
            if msg == "GitHub API error" {
                "Access denied or rate limit exceeded".to_string()
            } else {
                msg
            }
        }
        404 => "Repository or branch not found (or no access)".to_string(),
        _ => msg,
    }
}

impl Api {
    fn new(
        token: &str,
        owner: &str,
        repo: &str,
        proxy: Option<ProxyCfg>,
    ) -> Result<Self, String> {
        let gh = GhClient::new(token, proxy)?;
        Ok(Api {
            gh,
            owner: owner.to_string(),
            repo: repo.to_string(),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{API}/repos/{}/{}{}", self.owner, self.repo, path)
    }

    fn get(&self, path: &str) -> Result<Value, String> {
        let url = self.url(path);
        let rb = self.gh.client.get(&url);
        Ok(self.gh.send(rb, &[], &url)?.data)
    }

    fn get_allow(&self, path: &str, allow: &[u16]) -> Result<Resp, String> {
        let url = self.url(path);
        let rb = self.gh.client.get(&url);
        self.gh.send(rb, allow, &url)
    }

    fn post(&self, path: &str, body: &Value) -> Result<Value, String> {
        let resp = self.post_allow(path, body, &[])?;
        Ok(resp.data)
    }

    fn post_allow(&self, path: &str, body: &Value, allow: &[u16]) -> Result<Resp, String> {
        let url = self.url(path);
        let rb = self.gh.client.post(&url).json(body);
        self.gh.send(rb, allow, &url)
    }

    fn patch(&self, path: &str, body: &Value) -> Result<Value, String> {
        let url = self.url(path);
        let rb = self.gh.client.patch(&url).json(body);
        Ok(self.gh.send(rb, &[], &url)?.data)
    }

    fn tree_sha_for_commit(&self, commit_sha: &str) -> Result<Option<String>, String> {
        let data = self.get(&format!("/git/commits/{commit_sha}"))?;
        Ok(data
            .get("tree")
            .and_then(|t| t.get("sha"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()))
    }

    fn remote_head(&self, branch: Option<&str>) -> Result<RemoteHead, String> {
        let repo_data = self.get("")?;
        let default_branch = repo_data
            .get("default_branch")
            .and_then(|v| v.as_str())
            .unwrap_or("main")
            .to_string();
        let target_branch = match branch {
            Some(b) if !b.trim().is_empty() => b.trim().to_string(),
            _ => default_branch.clone(),
        };

        let ref_res = self.get_allow(
            &format!("/git/ref/heads/{}", enc_branch(&target_branch)),
            &[404, 409],
        )?;
        if ref_res.status == 404 || ref_res.status == 409 {
            let def_res = self.get_allow(
                &format!("/git/ref/heads/{}", enc_branch(&default_branch)),
                &[404, 409],
            )?;
            if def_res.status == 404 || def_res.status == 409 {
                return Ok(RemoteHead {
                    branch: target_branch,
                    default_branch,
                    head_sha: None,
                    tree_sha: None,
                    empty: true,
                });
            }
            let def_sha = ref_sha(&def_res.data);
            if target_branch != default_branch {
                if let Some(def_sha) = def_sha {
                    let create_res = self.post_allow(
                        "/git/refs",
                        &json!({"ref": format!("refs/heads/{target_branch}"), "sha": def_sha}),
                        &[422],
                    )?;
                    if create_res.status == 422 {
                        let again = self.get(&format!(
                            "/git/ref/heads/{}",
                            enc_branch(&target_branch)
                        ))?;
                        let sha = ref_sha(&again).unwrap_or_else(|| def_sha.clone());
                        let tree = self.tree_sha_for_commit(&sha)?;
                        return Ok(RemoteHead {
                            branch: target_branch,
                            default_branch,
                            head_sha: Some(sha),
                            tree_sha: tree,
                            empty: false,
                        });
                    }
                    let tree = self.tree_sha_for_commit(&def_sha)?;
                    return Ok(RemoteHead {
                        branch: target_branch,
                        default_branch,
                        head_sha: Some(def_sha),
                        tree_sha: tree,
                        empty: false,
                    });
                }
            }
            return Ok(RemoteHead {
                branch: target_branch,
                default_branch,
                head_sha: None,
                tree_sha: None,
                empty: true,
            });
        }

        let head_sha = ref_sha(&ref_res.data)
            .ok_or_else(|| "GitHub returned no branch head".to_string())?;
        let tree_sha = self.tree_sha_for_commit(&head_sha)?;
        Ok(RemoteHead {
            branch: target_branch,
            default_branch,
            head_sha: Some(head_sha),
            tree_sha,
            empty: false,
        })
    }

    fn remote_tree(&self, tree_sha: Option<&str>) -> Result<BTreeMap<String, RemoteEntry>, String> {
        let mut out = BTreeMap::new();
        let Some(tree_sha) = tree_sha else {
            return Ok(out);
        };
        let data = self.get(&format!("/git/trees/{tree_sha}?recursive=1"))?;
        if let Some(list) = data.get("tree").and_then(|v| v.as_array()) {
            for e in list {
                let ty = e.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let path = e.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let sha = e.get("sha").and_then(|v| v.as_str()).unwrap_or("");
                let mode = e
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("100644");
                if ty != "blob" || path.is_empty() || sha.is_empty() {
                    continue;
                }
                if !is_safe_relative_path(path) {
                    continue;
                }
                out.insert(
                    path.to_string(),
                    RemoteEntry {
                        sha: sha.to_string(),
                        mode: mode.to_string(),
                    },
                );
            }
        }
        Ok(out)
    }

    fn fetch_blob(&self, sha: &str) -> Result<Vec<u8>, String> {
        let data = self.get(&format!("/git/blobs/{sha}"))?;
        let content = data
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Unexpected blob response".to_string())?;
        let clean: String = content.chars().filter(|c| !c.is_whitespace()).collect();
        base64::engine::general_purpose::STANDARD
            .decode(clean)
            .map_err(|e| format!("Invalid blob encoding: {e}"))
    }
}

fn ref_sha(ref_data: &Value) -> Option<String> {
    ref_data
        .get("object")
        .and_then(|o| o.get("sha"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn is_safe_relative_path(path: &str) -> bool {
    if path.starts_with('/') || path.contains('\\') || path == META_FILE {
        return false;
    }
    path.split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Scans the local workspace directory, skipping ignored directories and files
/// larger than 25 MB. Returns relative path -> file info.
pub fn scan_local(root_path: &str) -> Result<BTreeMap<String, LocalFile>, String> {
    let root = Path::new(root_path);
    let mut out = BTreeMap::new();
    if !root.exists() {
        return Ok(out);
    }
    for entry in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_file() {
            continue;
        }
        let rel_path = match entry.path().strip_prefix(root) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let rel = rel_path
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_string();
        if rel.is_empty() || rel == META_FILE {
            continue;
        }
        if rel.split('/').any(|s| IGNORED_DIRS.contains(&s)) {
            continue;
        }
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path()) else {
            continue;
        };
        let sha = blob_sha(&bytes);
        out.insert(
            rel,
            LocalFile {
                path: entry.path().to_string_lossy().into_owned(),
                sha,
                size: meta.len(),
            },
        );
    }
    Ok(out)
}

fn read_meta(root_path: &str) -> HashMap<String, String> {
    let path = Path::new(root_path).join(META_FILE);
    let Ok(text) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(decoded) = serde_json::from_str::<Value>(&text) else {
        return HashMap::new();
    };
    let Some(paths) = decoded.get("paths").and_then(|p| p.as_object()) else {
        return HashMap::new();
    };
    paths
        .iter()
        .map(|(k, v)| {
            let s = match v.as_str() {
                Some(s) => s.to_string(),
                None => v.to_string(),
            };
            (k.clone(), s)
        })
        .collect()
}

fn write_meta(
    root_path: &str,
    owner: &str,
    repo: &str,
    branch: &str,
    head_sha: Option<&str>,
    paths: &HashMap<String, String>,
) {
    let payload = json!({
        "repo": format!("{owner}/{repo}"),
        "branch": branch,
        "headSha": head_sha,
        "paths": paths,
        "syncedAt": utc_now_iso(),
    });
    let text = serde_json::to_string(&payload).unwrap_or_default();
    let _ = fs::write(Path::new(root_path).join(META_FILE), text);
}

fn utc_now_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year,
        month,
        day,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

fn diff(local: &BTreeMap<String, LocalFile>, remote: &BTreeMap<String, RemoteEntry>) -> DiffResult {
    let mut out = DiffResult::default();
    for (rel, lf) in local {
        match remote.get(rel) {
            None => out.added.push(rel.clone()),
            Some(r) if r.sha != lf.sha => out.modified.push(rel.clone()),
            Some(_) => out.unchanged += 1,
        }
    }
    for rel in remote.keys() {
        if !local.contains_key(rel) {
            out.deleted.push(rel.clone());
        }
    }
    out.added.sort();
    out.modified.sort();
    out.deleted.sort();
    out
}

fn status_json(head: &RemoteHead, diff: &DiffResult) -> Value {
    json!({
        "branch": head.branch,
        "headSha": head.head_sha,
        "treeSha": head.tree_sha,
        "remoteEmpty": head.empty,
        "added": diff.added,
        "modified": diff.modified,
        "deleted": diff.deleted,
        "unchanged": diff.unchanged,
        "skipped": 0,
    })
}

fn prune_empty_dirs(dir: &Path, root: &Path) {
    let mut cur = dir.to_path_buf();
    while cur != root && cur.starts_with(root) {
        let empty = fs::read_dir(&cur)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false);
        if !empty {
            break;
        }
        if fs::remove_dir(&cur).is_err() {
            break;
        }
        match cur.parent() {
            Some(p) => cur = p.to_path_buf(),
            None => break,
        }
    }
}

/// Lists repositories available to the authenticated user.
pub fn list_repos(token: &str, proxy: Option<ProxyCfg>) -> Result<Value, String> {
    let gh = GhClient::new(token, proxy)?;
    let url = format!(
        "{API}/user/repos?sort=updated&per_page=100&affiliation=owner%2Ccollaborator%2Corganization_member"
    );
    let resp = gh.send(gh.client.get(&url), &[], &url)?;
    let Some(items) = resp.data.as_array() else {
        return Ok(Value::Array(Vec::new()));
    };
    let mut out = Vec::new();
    for item in items {
        let full_name = item.get("full_name").and_then(|v| v.as_str()).unwrap_or("");
        if !full_name.contains('/') {
            continue;
        }
        let default_branch = item
            .get("default_branch")
            .and_then(|v| v.as_str())
            .unwrap_or("main");
        let is_private = item.get("private").and_then(|v| v.as_bool()).unwrap_or(false);
        out.push(json!({
            "fullName": full_name,
            "defaultBranch": default_branch,
            "isPrivate": is_private,
        }));
    }
    Ok(Value::Array(out))
}

/// Compares the local workspace against the remote branch.
pub fn check_status(
    token: &str,
    owner: &str,
    repo: &str,
    branch: Option<&str>,
    local_path: &str,
    proxy: Option<ProxyCfg>,
) -> Result<Value, String> {
    let api = Api::new(token, owner, repo, proxy)?;
    let head = api.remote_head(branch)?;
    let remote = api.remote_tree(head.tree_sha.as_deref())?;
    let local = scan_local(local_path)?;
    let d = diff(&local, &remote);
    Ok(status_json(&head, &d))
}

/// Pulls the remote branch into the local workspace.
pub fn pull(
    token: &str,
    owner: &str,
    repo: &str,
    branch: Option<&str>,
    local_path: &str,
    proxy: Option<ProxyCfg>,
) -> Result<Value, String> {
    let api = Api::new(token, owner, repo, proxy)?;
    let head = api.remote_head(branch)?;
    let remote = api.remote_tree(head.tree_sha.as_deref())?;
    let root = Path::new(local_path);
    fs::create_dir_all(root).map_err(|e| format!("create dir failed: {e}"))?;
    let previous_meta = read_meta(local_path);

    // Delete files that were synced previously but no longer exist remotely.
    for (rel, sha) in previous_meta.iter() {
        if remote.contains_key(rel) {
            continue;
        }
        if !is_safe_relative_path(rel) {
            continue;
        }
        let f = root.join(rel);
        if f.exists() {
            if let Ok(bytes) = fs::read(&f) {
                if blob_sha(&bytes) == sha.as_str() {
                    let _ = fs::remove_file(&f);
                    if let Some(parent) = f.parent() {
                        prune_empty_dirs(parent, root);
                    }
                }
            }
        }
    }

    let local_before = scan_local(local_path)?;
    let mut paths: HashMap<String, String> = HashMap::new();
    for (rel, r) in remote.iter() {
        paths.insert(rel.clone(), r.sha.clone());
        if let Some(lf) = local_before.get(rel) {
            if lf.sha == r.sha {
                continue;
            }
        }
        let bytes = api.fetch_blob(&r.sha)?;
        let f = root.join(rel);
        if let Some(parent) = f.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {e}"))?;
        }
        fs::write(&f, &bytes).map_err(|e| format!("write file failed: {e}"))?;
    }

    write_meta(
        local_path,
        owner,
        repo,
        &head.branch,
        head.head_sha.as_deref(),
        &paths,
    );
    let local_after = scan_local(local_path)?;
    let d = diff(&local_after, &remote);
    Ok(status_json(&head, &d))
}

/// Pushes local changes to the remote branch. Returns `up_to_date` or the new
/// commit SHA.
pub fn push(
    token: &str,
    owner: &str,
    repo: &str,
    branch: Option<&str>,
    local_path: &str,
    message: &str,
    proxy: Option<ProxyCfg>,
) -> Result<Value, String> {
    let api = Api::new(token, owner, repo, proxy)?;
    let head = api.remote_head(branch)?;
    let remote = api.remote_tree(head.tree_sha.as_deref())?;
    let local = scan_local(local_path)?;
    let d = diff(&local, &remote);
    if !d.has_changes() {
        let paths: HashMap<String, String> = remote
            .iter()
            .map(|(k, v)| (k.clone(), v.sha.clone()))
            .collect();
        write_meta(
            local_path,
            owner,
            repo,
            &head.branch,
            head.head_sha.as_deref(),
            &paths,
        );
        return Ok(Value::String("up_to_date".to_string()));
    }

    let mut to_upload: Vec<String> = Vec::with_capacity(d.added.len() + d.modified.len());
    to_upload.extend(d.added.iter().cloned());
    to_upload.extend(d.modified.iter().cloned());

    let mut tree_entries: Vec<Value> = Vec::new();
    let mut merged_paths: HashMap<String, String> = remote
        .iter()
        .map(|(k, v)| (k.clone(), v.sha.clone()))
        .collect();
    let existing_shas: HashSet<String> = remote.values().map(|e| e.sha.clone()).collect();

    for rel in &to_upload {
        let lf = local
            .get(rel)
            .ok_or_else(|| format!("missing local file entry: {rel}"))?;
        let bytes = fs::read(&lf.path).map_err(|e| format!("read file failed: {e}"))?;
        let sha = if existing_shas.contains(&lf.sha) {
            lf.sha.clone()
        } else {
            let content = base64::engine::general_purpose::STANDARD.encode(&bytes);
            let data = api.post(
                "/git/blobs",
                &json!({"content": content, "encoding": "base64"}),
            )?;
            let sha = data
                .get("sha")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if sha.is_empty() {
                return Err("GitHub returned no blob sha".to_string());
            }
            sha
        };
        let mode = if remote.get(rel).map(|e| e.mode.as_str()) == Some("100755") {
            "100755"
        } else {
            "100644"
        };
        tree_entries.push(json!({
            "path": rel,
            "mode": mode,
            "type": "blob",
            "sha": sha,
        }));
        merged_paths.insert(rel.clone(), sha);
    }

    for rel in &d.deleted {
        let mode = if remote.get(rel).map(|e| e.mode.as_str()) == Some("100755") {
            "100755"
        } else {
            "100644"
        };
        tree_entries.push(json!({
            "path": rel,
            "mode": mode,
            "type": "blob",
            "sha": Value::Null,
        }));
        merged_paths.remove(rel);
    }

    let mut tree_payload = json!({"tree": tree_entries});
    if let Some(base) = &head.tree_sha {
        tree_payload["base_tree"] = json!(base);
    }
    let tree_data = api.post("/git/trees", &tree_payload)?;
    let new_tree_sha = tree_data
        .get("sha")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if new_tree_sha.is_empty() {
        return Err("GitHub returned no tree sha".to_string());
    }

    let mut parents: Vec<String> = Vec::new();
    if let Some(h) = &head.head_sha {
        parents.push(h.clone());
    }
    let trimmed = message.trim();
    let commit_message = if trimmed.is_empty() {
        "Update from XunCode"
    } else {
        trimmed
    };
    let commit_data = api.post(
        "/git/commits",
        &json!({
            "message": commit_message,
            "tree": new_tree_sha,
            "parents": parents,
        }),
    )?;
    let new_commit_sha = commit_data
        .get("sha")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if new_commit_sha.is_empty() {
        return Err("GitHub returned no commit sha".to_string());
    }

    if head.head_sha.is_none() {
        let create_res = api.post_allow(
            "/git/refs",
            &json!({
                "ref": format!("refs/heads/{}", head.branch),
                "sha": new_commit_sha,
            }),
            &[422],
        )?;
        if create_res.status == 422 {
            let path = format!("/git/refs/heads/{}", enc_branch(&head.branch));
            api.patch(
                &path,
                &json!({"sha": new_commit_sha, "force": false}),
            )?;
        }
    } else {
        let path = format!("/git/refs/heads/{}", enc_branch(&head.branch));
        api.patch(
            &path,
            &json!({"sha": new_commit_sha, "force": false}),
        )?;
    }

    write_meta(
        local_path,
        owner,
        repo,
        &head.branch,
        Some(&new_commit_sha),
        &merged_paths,
    );
    Ok(Value::String(new_commit_sha))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "xuncode_git_{tag}_{}_{}_{}",
            std::process::id(),
            nanos,
            n
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_repo_variants() {
        assert_eq!(
            parse_repo("owner/repo"),
            Some(("owner".to_string(), "repo".to_string()))
        );
        assert_eq!(
            parse_repo("https://github.com/H4F8/XunCode.git"),
            Some(("H4F8".to_string(), "XunCode".to_string()))
        );
        assert_eq!(
            parse_repo("git@github.com:H4F8/XunCode.git"),
            Some(("H4F8".to_string(), "XunCode".to_string()))
        );
        assert_eq!(parse_repo(""), None);
        assert_eq!(parse_repo("justoneword"), None);
        assert_eq!(parse_repo("bad owner/repo"), None);
    }

    #[test]
    fn computes_git_blob_shas() {
        assert_eq!(
            blob_sha(b""),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert_eq!(
            blob_sha(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }

    #[test]
    fn scans_local_and_diffs() {
        let dir = temp_dir("scan");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("node_modules")).unwrap();
        fs::write(dir.join("a.txt"), "hello\n").unwrap();
        fs::write(dir.join("src").join("b.txt"), "b").unwrap();
        fs::write(dir.join("node_modules").join("x.js"), "x").unwrap();
        fs::write(dir.join(META_FILE), "{}").unwrap();

        let local = scan_local(dir.to_str().unwrap()).unwrap();
        assert_eq!(local.len(), 2);
        assert!(local.contains_key("a.txt"));
        assert!(local.contains_key("src/b.txt"));
        assert!(!local.contains_key("node_modules/x.js"));
        assert_eq!(local["a.txt"].sha, blob_sha(b"hello\n"));

        let mut remote = BTreeMap::new();
        remote.insert(
            "a.txt".to_string(),
            RemoteEntry {
                sha: blob_sha(b"hello\n"),
                mode: "100644".to_string(),
            },
        );
        remote.insert(
            "old.txt".to_string(),
            RemoteEntry {
                sha: blob_sha(b"old"),
                mode: "100644".to_string(),
            },
        );
        let d = diff(&local, &remote);
        assert_eq!(d.added, vec!["src/b.txt".to_string()]);
        assert!(d.modified.is_empty());
        assert_eq!(d.deleted, vec!["old.txt".to_string()]);
        assert_eq!(d.unchanged, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_and_reads_meta() {
        let dir = temp_dir("meta");
        let mut paths = HashMap::new();
        paths.insert("a.txt".to_string(), "abc".to_string());
        write_meta(
            dir.to_str().unwrap(),
            "o",
            "r",
            "main",
            Some("deadbeef"),
            &paths,
        );
        let meta = read_meta(dir.to_str().unwrap());
        assert_eq!(meta.get("a.txt").map(String::as_str), Some("abc"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_safe_paths_and_proxy_urls() {
        assert!(is_safe_relative_path("src/a.txt"));
        assert!(!is_safe_relative_path("../a.txt"));
        assert!(!is_safe_relative_path("/a.txt"));
        assert!(!is_safe_relative_path("a\\b"));
        assert!(!is_safe_relative_path(META_FILE));

        let cfg = ProxyCfg::from_json(Some(&json!({
            "type": "socks5",
            "host": "127.0.0.1",
            "port": 1080,
            "username": "u",
            "password": "p@ss",
        })))
        .unwrap()
        .unwrap();
        assert_eq!(cfg.url(), "socks5h://u:p%40ss@127.0.0.1:1080");

        let http = ProxyCfg::from_json(Some(&json!({
            "type": "https",
            "host": "proxy.local",
            "port": 8080,
        })))
        .unwrap()
        .unwrap();
        assert_eq!(http.url(), "http://proxy.local:8080");

        assert!(ProxyCfg::from_json(Some(&json!({"type": "direct"})))
            .unwrap()
            .is_none());
    }

    #[test]
    fn formats_utc_timestamp() {
        let iso = utc_now_iso();
        assert_eq!(iso.len(), 20);
        assert!(iso.ends_with('Z'));
        assert_eq!(&iso[4..5], "-");
    }
}
