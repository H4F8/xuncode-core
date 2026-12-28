//! JNI bridge for non-terminal Rust core services (workspace fs/search and
//! archive extraction). Exposed as `NativeCore.nativeInvoke(method, argsJson)`.

use jni::objects::{JObject, JString};
use jni::sys::jstring;
use jni::JNIEnv;
use serde_json::{json, Value};

use crate::{archive, fs_ops, git_sync, proxy};

fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("missing string argument: {key}"))
}

fn arg_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn arg_usize(args: &Value, key: &str, default: usize) -> usize {
    args.get(key)
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(default)
}

pub fn dispatch(method: &str, args: &Value) -> Result<Value, String> {
    match method {
        "fs.readFile" => {
            let path = arg_str(args, "path")?;
            Ok(match fs_ops::read_file(path)? {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        }
        "fs.writeFile" => {
            let path = arg_str(args, "path")?;
            let data = arg_str(args, "data")?;
            let append = arg_bool(args, "append", false);
            fs_ops::write_file(path, data, append)?;
            Ok(json!(true))
        }
        "fs.delete" => {
            let path = arg_str(args, "path")?;
            let recursive = arg_bool(args, "recursive", true);
            Ok(json!(fs_ops::delete_path(path, recursive)?))
        }
        "fs.deleteFile" => {
            let path = arg_str(args, "path")?;
            Ok(json!(fs_ops::delete_file(path)?))
        }
        "fs.deleteDir" => {
            let path = arg_str(args, "path")?;
            Ok(json!(fs_ops::delete_dir(path)?))
        }
        "fs.createDir" => {
            let path = arg_str(args, "path")?;
            Ok(json!(fs_ops::create_dir(path)?))
        }
        "fs.exists" => {
            let path = arg_str(args, "path")?;
            Ok(json!(fs_ops::exists(path)?))
        }
        "fs.listDir" => {
            let path = arg_str(args, "path")?;
            Ok(Value::Array(fs_ops::list_dir(path)?))
        }
        "fs.copy" => {
            let from = arg_str(args, "from")?;
            let to = arg_str(args, "to")?;
            Ok(json!(fs_ops::copy_path(from, to)?))
        }
        "fs.move" => {
            let from = arg_str(args, "from")?;
            let to = arg_str(args, "to")?;
            Ok(json!(fs_ops::move_path(from, to)?))
        }
        "fs.stat" => {
            let path = arg_str(args, "path")?;
            Ok(fs_ops::stat(path)?.unwrap_or(Value::Null))
        }
        "workspace.findFiles" => {
            let root = arg_str(args, "root")?;
            let pattern = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
            let limit = arg_usize(args, "limit", 1000);
            let files = fs_ops::find_files(root, pattern, limit)?;
            Ok(json!(files))
        }
        "archive.extract" => {
            let path = arg_str(args, "path")?;
            let out_dir = arg_str(args, "outDir")?;
            let count = archive::extract_archive(path, out_dir)?;
            Ok(json!(count))
        }
        "proxy.start" => {
            let host = arg_str(args, "host")?;
            let port = args
                .get("port")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| "missing port argument".to_string())?;
            if port == 0 || port > u16::MAX as u64 {
                return Err("invalid port".to_string());
            }
            let username = args.get("username").and_then(|v| v.as_str()).unwrap_or("");
            let password = args.get("password").and_then(|v| v.as_str()).unwrap_or("");
            let local = proxy::start(host, port as u16, username, password)?;
            Ok(json!(local))
        }
        "proxy.stop" => Ok(json!(proxy::stop())),
        "proxy.status" => Ok(json!({"port": proxy::current_port()})),
        "plugin.smokeTest" => crate::plugin_runtime::smoke_test(),
        "plugin.load" => {
            let plugin_id = arg_str(args, "pluginId")?;
            let code = arg_str(args, "code")?;
            crate::plugin_runtime::load(plugin_id, code)
        }
        "plugin.dispose" => {
            let plugin_id = arg_str(args, "pluginId")?;
            crate::plugin_runtime::dispose(plugin_id);
            Ok(json!(true))
        }
        "plugin.poll" => {
            let plugin_id = arg_str(args, "pluginId")?;
            crate::plugin_runtime::poll(plugin_id)
        }
        "plugin.respond" => {
            let plugin_id = arg_str(args, "pluginId")?;
            let call_id = args
                .get("callId")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| "missing callId".to_string())?;
            let ok = arg_bool(args, "ok", false);
            let value = args
                .get("value")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "null".to_string());
            let error = args
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            crate::plugin_runtime::respond(plugin_id, call_id, ok, value, error)
        }
        "plugin.fireHook" => {
            let plugin_id = arg_str(args, "pluginId")?;
            let name = arg_str(args, "name")?;
            let payload = args
                .get("payload")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "null".to_string());
            crate::plugin_runtime::fire_hook(plugin_id, name, &payload)
        }
        "plugin.runCommand" => {
            let plugin_id = arg_str(args, "pluginId")?;
            let command_id = arg_str(args, "commandId")?;
            crate::plugin_runtime::run_command(plugin_id, command_id)
        }
        "git.listRepos" => {
            let token = arg_str(args, "token")?;
            let proxy = git_sync::ProxyCfg::from_json(args.get("proxy"))?;
            git_sync::list_repos(token, proxy)
        }
        "git.status" | "git.pull" | "git.push" => {
            let token = arg_str(args, "token")?;
            let owner = arg_str(args, "owner")?;
            let repo = arg_str(args, "repo")?;
            let branch = args.get("branch").and_then(|v| v.as_str());
            let local_path = arg_str(args, "localPath")?;
            let proxy = git_sync::ProxyCfg::from_json(args.get("proxy"))?;
            match method {
                "git.status" => {
                    git_sync::check_status(token, owner, repo, branch, local_path, proxy)
                }
                "git.pull" => git_sync::pull(token, owner, repo, branch, local_path, proxy),
                _ => {
                    let message = args
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Update from XunCode");
                    git_sync::push(token, owner, repo, branch, local_path, message, proxy)
                }
            }
        }
        other => Err(format!("Unknown core method: {other}")),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_xunkal1_xuncode_NativeCore_nativeInvoke(
    mut env: JNIEnv,
    _this: JObject,
    method: JString,
    args_json: JString,
) -> jstring {
    let method_s = env
        .get_string(&method)
        .map(String::from)
        .unwrap_or_default();
    let args_s = env
        .get_string(&args_json)
        .map(String::from)
        .unwrap_or_default();
    let args: Value = serde_json::from_str(&args_s).unwrap_or_else(|_| json!({}));
    let response = match dispatch(&method_s, &args) {
        Ok(result) => json!({ "ok": true, "result": result }),
        Err(error) => json!({ "ok": false, "error": error }),
    };
    let text = serde_json::to_string(&response)
        .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"serialize failed\"}".to_string());
    env.new_string(text)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "xuncode_bridge_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn dispatch_fs_roundtrip() {
        let dir = temp_dir("fs");
        let path = dir.join("a.txt");
        let args = json!({"path": path.to_str().unwrap(), "data": "abc"});
        assert_eq!(
            dispatch("fs.writeFile", &args).unwrap(),
            json!(true)
        );
        assert_eq!(
            dispatch("fs.readFile", &json!({"path": path.to_str().unwrap()})).unwrap(),
            json!("abc")
        );
        let listed = dispatch("fs.listDir", &json!({"path": dir.to_str().unwrap()})).unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        let found = dispatch(
            "workspace.findFiles",
            &json!({"root": dir.to_str().unwrap(), "pattern": "**/*.txt", "limit": 10}),
        )
        .unwrap();
        assert_eq!(found.as_array().unwrap().len(), 1);
        assert!(dispatch("fs.delete", &json!({"path": path.to_str().unwrap()})).unwrap() == json!(true));
        assert!(dispatch("fs.readFile", &json!({"path": path.to_str().unwrap()})).unwrap().is_null());
        assert!(dispatch("unknown.method", &json!({})).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
