use std::sync::Arc;

use xunplugins_core::{HostHandler, PluginRuntime};

struct NoopHost;

impl HostHandler for NoopHost {
    fn invoke(&self, _method: &str, _params_json: &str) -> Result<String, String> {
        Err("host callback not wired in native smoke runtime".to_string())
    }

    fn register_command(&self, _plugin_id: &str, _command_id: &str) {}
}

/// Smoke test used by CI/integration to ensure the embedded JS runtime links and runs.
pub fn smoke_test() -> Result<serde_json::Value, String> {
    let host = Arc::new(NoopHost);
    let rt = PluginRuntime::new("smoke", host)?;
    let code = r#"
        module.exports.activate = function(ctx) {
            ctx.commands.registerCommand('smoke.hello', function() {});
        };
    "#;
    rt.load(code)?;
    let mut commands = rt.commands();
    commands.sort();
    Ok(serde_json::json!({ "ok": true, "commands": commands }))
}
