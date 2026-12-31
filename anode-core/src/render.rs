//! Terminal text for the CLI. Everything here reads the same documents that
//! `--json` prints, so the two can never disagree about what happened.
use serde_json::Value;
use std::{fmt::Write, io::IsTerminal};

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}
fn or<'a>(v: &'a Value, other: &'a str) -> &'a str {
    v.as_str().unwrap_or(other)
}
fn rows(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
fn list(v: &Value) -> String {
    rows(v).map(text).collect::<Vec<_>>().join(", ")
}
fn red(s: &str) -> String {
    if std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        format!("\x1b[31m{s}\x1b[0m")
    } else {
        s.into()
    }
}
/// Columns sized to their contents. The last one is left ragged.
fn table(head: &[&str], body: Vec<Vec<String>>) -> String {
    let mut width: Vec<_> = head.iter().map(|h| h.chars().count()).collect();
    for row in &body {
        for (w, cell) in width.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let head = head.iter().map(|s| s.to_string()).collect();
    let mut out = String::new();
    for row in std::iter::once(head).chain(body) {
        let line: Vec<_> = row
            .iter()
            .zip(&width)
            .map(|(cell, w)| format!("{cell:<w$}"))
            .collect();
        let _ = writeln!(out, "{}", line.join("  ").trim_end());
    }
    out
}
fn age(ms: &Value) -> String {
    match ms.as_u64().unwrap_or(0) / 1000 {
        s @ 0..=59 => format!("{s}s"),
        s @ 60..=3599 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    }
}
fn failure(v: &Value) -> String {
    let mut out = String::new();
    if let Some(next) = v["next"].as_str() {
        let _ = writeln!(out, "Next: {next}");
    }
    for (i, step) in rows(&v["steps"]).enumerate() {
        let _ = writeln!(out, "  {}. {}", i + 1, text(step));
    }
    out
}
fn preview(v: &Value) -> String {
    let mut out = String::new();
    if let Some(label) = v["image"]["label"].as_str() {
        let _ = writeln!(out, "Image: {label}");
    }
    for line in rows(&v["plan"]["detail"])
        .chain(rows(&v["effects"]))
        .chain(rows(&v["warnings"]))
    {
        let _ = writeln!(out, "{}", text(line));
    }
    out
}

pub fn error(e: &Value) -> String {
    let mut out = format!(
        "{} {}\n",
        red("error:"),
        or(&e["message"], "Request failed")
    );
    let d = &e["details"];
    if d["plan"].is_object() {
        out += &preview(d);
    }
    if let Some(pid) = d["holder"]["pid"].as_u64() {
        let h = &d["holder"];
        let _ = writeln!(
            out,
            "Held by {} (pid {pid}, {}): {}",
            text(&h["process"]),
            text(&h["surface"]),
            text(&h["operation"])
        );
    }
    let report = &d["failure"];
    out += &failure(if report["next"].is_string() {
        report
    } else {
        e
    });
    out
}

fn device(d: &Value) -> String {
    let i = &d["identification"];
    let mut out = format!(
        "{}\n  Port        {}\n  Device key  {}\n  Confidence  {}\n",
        or(&i["name"], "Unknown board"),
        text(&d["port_path"]),
        text(&d["device_key"]),
        text(&i["confidence_label"])
    );
    let mut row = |label: &str, value: &str| {
        if !value.is_empty() {
            let _ = writeln!(out, "  {label:<10}  {value}");
        }
    };
    row(
        "Chip",
        match text(&d["chip"]["state"]) {
            "found" => text(&d["chip"]["summary"]),
            "silent" => "did not answer as an Espressif chip",
            "failed" => or(&d["chip"]["message"], "could not be read"),
            _ => "",
        },
    );
    let runtime = &d["runtime"];
    row(
        "Running",
        or(&runtime["detail"], or(&runtime["active"], "")),
    );
    row("Missing", &list(&d["capabilities"]["blocking"]));
    if d["lease"]["held"] == true {
        row("In use by", text(&d["lease"]["holder"]["operation"]));
    }
    for e in rows(&i["evidence"]) {
        row("Evidence", text(&e["detail"]));
    }
    out
}

fn pulled(r: &Value) -> String {
    let folder = text(&r["folder"]);
    let c = &r["changes"];
    let mut out = match text(&r["status"]) {
        "empty" => "This board has no Python code to save.\n".into(),
        "new" => format!("Saved {} files to {folder}\n", r["files"]),
        "updated" => format!(
            "Brought over from the board: {}\n{folder}\n",
            list(&c["pull"])
        ),
        "conflicts" => format!(
            "Changed on the board and here, so left alone: {}\n{folder}\n",
            list(&c["conflicts"])
        ),
        _ => format!("Nothing changed on the board.\n{folder}\n"),
    };
    for (label, files) in [
        ("Changed here only", &c["edited"]),
        ("No longer on the board", &c["removed_on_board"]),
        ("Too large to read", &r["skipped"]),
    ] {
        if rows(files).next().is_some() {
            let _ = writeln!(out, "{label}: {}", list(files));
        }
    }
    out
}

/// A finished job, or a result that never needed one.
fn outcome(kind: &str, r: &Value) -> String {
    if r["device"].is_object() {
        return device(&r["device"]);
    }
    if let Some(content) = r["content"].as_str() {
        return content.into();
    }
    if r["entries"].is_array() {
        return rows(&r["entries"])
            .map(|e| {
                let slash = if e["is_directory"] == true { "/" } else { "" };
                let size = e["size"].as_u64().map(|n| n.to_string());
                let size = size.unwrap_or_default();
                format!("{size:>9}  {}{slash}\n", text(&e["name"]))
            })
            .collect();
    }
    if r["settle"].is_object() {
        return format!("Firmware written. {}\n", text(&r["settle"]["note"]));
    }
    let unsaved = list(&r["unsaved_buffers"]);
    let note = if unsaved.is_empty() {
        String::new()
    } else {
        format!("Unsaved in the editor, so not included: {unsaved}\n")
    };
    if kind == "pull" {
        return pulled(r);
    }
    match kind {
        // `run` has already printed what the board said.
        "exec" => String::new(),
        "build" if r["not_applicable"] == true => {
            "Nothing to build; this runtime runs source directly.\n".into()
        }
        "build" => format!("Built.\n{note}"),
        "upload" => format!("Uploaded.\n{note}"),
        "device_fs" if r["removed"].is_string() => format!("Removed {}\n", text(&r["removed"])),
        "device_fs" => format!("Wrote {} bytes\n", r["bytes"]),
        _ => "Done.\n".into(),
    }
}

pub fn success(v: &Value) -> String {
    if v["job_id"].is_string() && v["kind"].is_string() {
        return if v["state"] == "succeeded" {
            outcome(text(&v["kind"]), &v["result"])
        } else {
            let id = text(&v["job_id"]);
            format!(
                "{id} is {}. Follow it with: anode logs {id} --follow\n",
                text(&v["state"]).replace('_', " ")
            )
        };
    }
    if v["devices"].is_array() {
        let body: Vec<_> = rows(&v["devices"])
            .map(|d| {
                let i = &d["identification"];
                vec![
                    text(&d["port_path"]).into(),
                    or(&i["name"], "Unknown").into(),
                    text(&i["confidence_label"]).into(),
                    text(&d["device_key"]).into(),
                ]
            })
            .collect();
        return if body.is_empty() {
            "No boards attached.\n".into()
        } else {
            table(&["PORT", "BOARD", "CONFIDENCE", "DEVICE KEY"], body)
        };
    }
    if v["device"].is_object() {
        return device(&v["device"]);
    }
    if v["boards"].is_array() {
        let body: Vec<_> = rows(&v["boards"])
            .map(|b| {
                vec![
                    text(&b["id"]).into(),
                    text(&b["name"]).into(),
                    text(&b["chip"]).into(),
                    list(&b["runtimes"]),
                ]
            })
            .collect();
        let shown = body.len();
        let mut out = table(&["ID", "NAME", "CHIP", "RUNTIMES"], body);
        if v["truncated"] == true {
            let _ = writeln!(
                out,
                "{shown} of {}. Use --limit and --offset for more.",
                v["total"]
            );
        }
        return out;
    }
    if v["tools"].is_array() {
        let mut out = table(
            &["TOOL", "STATUS", "DETAIL"],
            rows(&v["tools"])
                .map(|t| {
                    let (state, detail) = if t["available"] == true {
                        ("found", or(&t["version"], ""))
                    } else {
                        ("missing", or(&t["install_hint"], ""))
                    };
                    vec![text(&t["tool"]).into(), state.into(), detail.into()]
                })
                .collect(),
        );
        if v["required_for"]["board_id"].is_string() {
            out += if v["ready"] == true {
                "Ready.\n"
            } else {
                "Not ready.\n"
            };
        }
        return out;
    }
    if v["leases"].is_array() {
        let body: Vec<_> = rows(&v["leases"])
            .map(|l| {
                let h = &l["holder"];
                vec![
                    text(&l["key"]["value"]).into(),
                    format!("{} (pid {})", text(&h["process"]), h["pid"]),
                    text(&h["operation"]).into(),
                    age(&l["age_ms"]),
                ]
            })
            .collect();
        let mut out = if body.is_empty() {
            "No boards are in use by Anode.\n".into()
        } else {
            table(&["BOARD", "HELD BY", "OPERATION", "FOR"], body)
        };
        let _ = writeln!(out, "{}", text(&v["caveat"]));
        return out;
    }
    if v["jobs"].is_array() {
        let body: Vec<_> = rows(&v["jobs"])
            .map(|j| {
                vec![
                    text(&j["job_id"]).into(),
                    text(&j["kind"]).into(),
                    text(&j["state"]).into(),
                    text(&j["error"]["message"]).into(),
                ]
            })
            .collect();
        return if body.is_empty() {
            "No recent jobs.\n".into()
        } else {
            table(&["JOB", "KIND", "STATE", "ERROR"], body)
        };
    }
    if v["events"].is_array() {
        return rows(&v["events"])
            .map(|e| format!("{}\n", text(&e["line"])))
            .collect();
    }
    if v["failure"].is_object() {
        return format!(
            "{}\n{}",
            text(&v["failure"]["what"]),
            failure(&v["failure"])
        );
    }
    if v["host"].is_object() {
        return format!(
            "Host    {} (pid {})\nSocket  {}\nVersion {}\nPolicy  {}\n",
            text(&v["host"]["surface"]),
            v["host"]["pid"],
            text(&v["socket"]),
            text(&v["app_version"]),
            text(&v["policy"]["mode"])
        );
    }
    if let Some(mode) = v["mode"].as_str() {
        let mut out = format!(
            "Agents: {}\n",
            match mode {
                "supervised" => "supervised. Each hardware action needs your approval.",
                "autonomous" => "autonomous. Granted actions run without asking until they expire.",
                _ => "read_only. They can look but not touch a board.",
            }
        );
        for (place, actions) in v["always"].as_object().into_iter().flatten() {
            let _ = writeln!(out, "Always allowed on {place}: {}", list(actions));
        }
        return out;
    }
    if v["operations"].is_array() {
        let left = v["expires_unix_ms"]
            .as_u64()
            .unwrap_or(0)
            .saturating_sub(crate::leases::now());
        return format!(
            "Granted {} for {}.\n",
            list(&v["operations"]),
            age(&(left + 500).into())
        );
    }
    if v["ok"] == true {
        return "Done.\n".into();
    }
    format!("{}\n", serde_json::to_string_pretty(v).unwrap_or_default())
}
