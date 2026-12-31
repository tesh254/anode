use super::*;
pub fn path() -> Result<PathBuf, Value> {
    if let Some(root) = std::env::var_os("ANODE_CONFIG_DIR") {
        return Ok(PathBuf::from(root).join("anode/agent-policy.json"));
    }
    crate::settings::config_dir()
        .map(|p| p.join("agent-policy.json"))
        .ok_or_else(|| err("internal", "No config directory"))
}
pub fn policy() -> Reply {
    match std::fs::read(path()?) {
        Ok(b) => {
            let p: Value = serde_json::from_slice(&b)
                .map_err(|_| err("policy_refused", "Invalid policy file"))?;
            if p["version"] != 1
                || !matches!(
                    p["mode"].as_str(),
                    Some("read_only" | "supervised" | "autonomous")
                )
            {
                return Err(err("policy_refused", "Unsupported policy"));
            }
            Ok(p)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(
            json!({"version":1,"mode":"read_only","devices":{},"allow_unattended":false,"allow_tool_install":false}),
        ),
        Err(e) => Err(err("policy_refused", e.to_string())),
    }
}
pub fn grant(key: &str, ops: &[String], duration: Duration) -> Reply {
    const OPS: &[&str] = &[
        "identify",
        "exec",
        "repl",
        "upload",
        "flash",
        "device_fs",
        "build",
        "check_runtime",
        "stop",
    ];
    if duration.is_zero()
        || duration.as_secs() > 31 * 86400
        || ops.is_empty()
        || ops.iter().any(|op| !OPS.contains(&op.as_str()))
    {
        return Err(err(
            "invalid_argument",
            "Choose named operations and a duration of up to 31 days",
        ));
    }
    let grant = json!({"operations":ops,"expires_unix_ms":now()+duration.as_millis() as u64});
    crate::settings::update_json(&path()?, |p| {
        p["version"] = json!(1);
        p["mode"] = json!("autonomous");
        p["allow_unattended"] = json!(true);
        p["devices"][key] = grant.clone();
    })
    .map_err(internal)?;
    Ok(grant)
}
/// The approval a person is asked for, as "Allow always" remembers it: what is
/// allowed, and where. `None` when it is too broad to remember.
///
/// File actions stay separate, so allowing reads never allows a removal. A
/// build runs scripts on this computer, so it belongs to a project and not to
/// whichever board is attached. A board with no USB serial number is known only
/// by its port, and the next board on that port must not inherit the answer.
pub(super) fn standing(ctx: &Client, op: &str, key: &str, p: &Value) -> Option<(String, String)> {
    match op {
        "build" => {
            let project = operations::scoped(ctx, p).ok()?;
            Some((op.into(), format!("project:{}", project.display())))
        }
        "tool_install" => None,
        _ if !key.starts_with("usb:") => None,
        "device_fs" => Some((format!("device_fs.{}", p["action"].as_str()?), key.into())),
        _ => Some((op.into(), key.into())),
    }
}
/// Remember "Allow always". Reached only from the desktop's own prompt.
pub(super) fn allow_always(action: &str, place: &str) -> Result<(), Value> {
    crate::settings::update_json(&path()?, |p| {
        let mut actions: Vec<Value> = p["always"][place].as_array().cloned().unwrap_or_default();
        if !actions.iter().any(|a| a == action) {
            actions.push(json!(action));
        }
        p["always"][place] = json!(actions);
    })
    .map_err(internal)
}
/// Forget every "Allow always" answer for one board or project.
pub fn revoke(place: &str) -> Reply {
    crate::settings::update_json(&path()?, |p| {
        if let Some(always) = p["always"].as_object_mut() {
            always.remove(place);
        }
    })
    .map_err(internal)?;
    policy()
}
/// Choose how much an agent may do. Like [`grant`], this edits the file as the
/// user; no socket method reaches it. Choosing a mode ends every grant.
pub fn set_mode(mode: &str) -> Reply {
    if !matches!(mode, "read_only" | "supervised") {
        return Err(err(
            "invalid_argument",
            "Choose read_only or supervised; use grant for unattended access",
        ));
    }
    crate::settings::update_json(&path()?, |p| {
        p["version"] = json!(1);
        p["mode"] = json!(mode);
        p["devices"] = json!({});
        p["always"] = json!({});
        p["allow_unattended"] = json!(false);
        if !p["allow_tool_install"].is_boolean() {
            p["allow_tool_install"] = json!(false);
        }
    })
    .map_err(internal)?;
    policy()
}
pub fn authorize(
    ctx: &Client,
    op: &str,
    key: &str,
    p: &Value,
    idle_identify: bool,
) -> Result<(), Value> {
    if ctx.surface == "gui" {
        return Ok(());
    }
    let policy = policy()?;
    if policy["mode"] == "read_only" {
        return Err(err("policy_refused", "Hardware policy is read_only"));
    }
    if op == "tool_install" && policy["allow_tool_install"] != true {
        return Err(err("policy_refused", "Tool installation is disabled"));
    }
    let g = &policy["devices"][key];
    if policy["mode"] == "autonomous"
        && policy["allow_unattended"] == true
        && g["expires_unix_ms"].as_u64().is_some_and(|t| t > now())
        && g["operations"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == op))
    {
        return Ok(());
    }
    if standing(ctx, op, key, p).is_some_and(|(action, place)| {
        policy["always"][&place]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| *v == action))
    }) {
        return Ok(());
    }
    // A grant only removes the prompt for what it names. Everything else still
    // needs a person, exactly as in supervised mode.
    if ctx.approved || idle_identify || ctx.surface == "cli" && p["yes"] == true {
        return Ok(());
    }
    Err(err(
        "approval_unavailable",
        format!("{op} on this device needs approval in Anode, --yes on the CLI, or a grant"),
    ))
}
