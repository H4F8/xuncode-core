use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use serde_json::{json, Value};
use xunplugins_core::{HostHandler, PluginRuntime};

struct HostReq {
    call_id: u64,
    method: String,
    params: String,
}

struct HostResp {
    call_id: u64,
    ok: bool,
    value: String,
    error: String,
}

enum Job {
    Load(String),
    FireHook(String, String),
    RunCommand(String),
    Dispose,
}

struct SessionHandle {
    job_tx: Sender<Job>,
    req_rx: Receiver<HostReq>,
    resp_tx: Sender<HostResp>,
    commands: Arc<Mutex<Vec<String>>>,
    dead: Arc<Mutex<Option<String>>>,
}

static SESSIONS: OnceLock<Mutex<HashMap<String, SessionHandle>>> = OnceLock::new();

fn sessions() -> &'static Mutex<HashMap<String, SessionHandle>> {
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct BridgeHost {
    req_tx: Sender<HostReq>,
    resp_rx: Mutex<Receiver<HostResp>>,
    next_id: AtomicU64,
}

impl HostHandler for BridgeHost {
    fn invoke(&self, method: &str, params_json: &str) -> Result<String, String> {
        let call_id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.req_tx
            .send(HostReq {
                call_id,
                method: method.to_string(),
                params: params_json.to_string(),
            })
            .map_err(|e| format!("host channel closed: {e}"))?;
        let resp = self
            .resp_rx
            .lock()
            .map_err(|_| "host response lock poisoned".to_string())?
            .recv()
            .map_err(|e| format!("host response channel closed: {e}"))?;
        if resp.call_id != call_id {
            // simple single-flight protocol; mismatch means out of sync
            // still return response to avoid deadlock in future versions
        }
        if resp.ok {
            Ok(resp.value)
        } else {
            Err(if resp.error.is_empty() { "host error".to_string() } else { resp.error })
        }
    }

    fn register_command(&self, _plugin_id: &str, _command_id: &str) {
        // commands are collected from runtime.commands() after jobs
    }
}

pub fn smoke_test() -> Result<Value, String> {
    let (req_tx, _req_rx) = mpsc::channel::<HostReq>();
    let (_resp_tx, resp_rx) = mpsc::channel::<HostResp>();
    let host = Arc::new(BridgeHost {
        req_tx,
        resp_rx: Mutex::new(resp_rx),
        next_id: AtomicU64::new(0),
    });
    let rt = PluginRuntime::new("smoke", host)?;
    let code = r#"
        module.exports.activate = function(ctx) {
            ctx.commands.registerCommand('smoke.hello', function() {});
        };
    "#;
    rt.load(code)?;
    let mut commands = rt.commands();
    commands.sort();
    Ok(json!({ "ok": true, "commands": commands }))
}

pub fn load(plugin_id: &str, code: &str) -> Result<Value, String> {
    dispose(plugin_id); // replace existing
    let (job_tx, job_rx) = mpsc::channel::<Job>();
    let (req_tx, req_rx) = mpsc::channel::<HostReq>();
    let (resp_tx, resp_rx) = mpsc::channel::<HostResp>();
    let commands = Arc::new(Mutex::new(Vec::<String>::new()));
    let dead = Arc::new(Mutex::new(None::<String>));
    let commands_thread = commands.clone();
    let dead_thread = dead.clone();
    let pid = plugin_id.to_string();
    let code = code.to_string();

    thread::spawn(move || {
        let host = Arc::new(BridgeHost {
            req_tx: req_tx.clone(),
            resp_rx: Mutex::new(resp_rx),
            next_id: AtomicU64::new(0),
        });
        let rt = match PluginRuntime::new(&pid, host) {
            Ok(rt) => rt,
            Err(e) => {
                *dead_thread.lock().unwrap() = Some(e);
                return;
            }
        };
        if let Err(e) = rt.load(&code) {
            *dead_thread.lock().unwrap() = Some(e);
            return;
        }
        *commands_thread.lock().unwrap() = rt.commands();

        while let Ok(job) = job_rx.recv() {
            let res = match job {
                Job::Load(code2) => rt.load(&code2).map(|_| ()),
                Job::FireHook(name, payload) => rt.fire_hook(&name, &payload),
                Job::RunCommand(id) => rt.run_command(&id),
                Job::Dispose => break,
            };
            if let Err(e) = res {
                *dead_thread.lock().unwrap() = Some(e);
                // keep session alive to report error; caller may dispose
            }
            *commands_thread.lock().unwrap() = rt.commands();
        }
    });

    let handle = SessionHandle {
        job_tx,
        req_rx,
        resp_tx,
        commands,
        dead,
    };
    sessions().lock().map_err(|_| "sessions lock poisoned".to_string())?.insert(plugin_id.to_string(), handle);
    Ok(json!({"ok": true}))
}

pub fn dispose(plugin_id: &str) {
    if let Ok(mut map) = sessions().lock() {
        if let Some(handle) = map.remove(plugin_id) {
            let _ = handle.job_tx.send(Job::Dispose);
        }
    }
}

pub fn poll(plugin_id: &str) -> Result<Value, String> {
    let map = sessions().lock().map_err(|_| "sessions lock poisoned".to_string())?;
    let Some(handle) = map.get(plugin_id) else {
        return Ok(json!({"state":"dead","error":"plugin session not found"}));
    };
    if let Some(err) = handle.dead.lock().map_err(|_| "dead lock poisoned".to_string())?.clone() {
        return Ok(json!({"state":"error","error":err, "commands": handle.commands.lock().unwrap().clone()}));
    }
    match handle.req_rx.try_recv() {
        Ok(req) => Ok(json!({
            "state":"host_call",
            "callId": req.call_id,
            "method": req.method,
            "params": serde_json::from_str::<Value>(&req.params).unwrap_or(Value::Object(Default::default())),
            "commands": handle.commands.lock().unwrap().clone(),
        })),
        Err(std::sync::mpsc::TryRecvError::Empty) => Ok(json!({
            "state":"idle",
            "commands": handle.commands.lock().unwrap().clone(),
        })),
        Err(std::sync::mpsc::TryRecvError::Disconnected) => Ok(json!({
            "state":"dead",
            "error":"plugin runtime thread exited",
            "commands": handle.commands.lock().unwrap().clone(),
        })),
    }
}

pub fn respond(plugin_id: &str, call_id: u64, ok: bool, value: String, error: String) -> Result<Value, String> {
    let map = sessions().lock().map_err(|_| "sessions lock poisoned".to_string())?;
    let Some(handle) = map.get(plugin_id) else {
        return Err("plugin session not found".to_string());
    };
    handle
        .resp_tx
        .send(HostResp { call_id, ok, value, error })
        .map_err(|e| format!("respond failed: {e}"))?;
    Ok(json!(true))
}

pub fn fire_hook(plugin_id: &str, name: &str, payload_json: &str) -> Result<Value, String> {
    let map = sessions().lock().map_err(|_| "sessions lock poisoned".to_string())?;
    let Some(handle) = map.get(plugin_id) else {
        return Err("plugin session not found".to_string());
    };
    handle.job_tx.send(Job::FireHook(name.to_string(), payload_json.to_string())).map_err(|e| format!("send failed: {e}"))?;
    Ok(json!(true))
}

pub fn run_command(plugin_id: &str, command_id: &str) -> Result<Value, String> {
    let map = sessions().lock().map_err(|_| "sessions lock poisoned".to_string())?;
    let Some(handle) = map.get(plugin_id) else {
        return Err("plugin session not found".to_string());
    };
    handle.job_tx.send(Job::RunCommand(command_id.to_string())).map_err(|e| format!("send failed: {e}"))?;
    Ok(json!(true))
}

