use crate::{
    esp,
    recovery::{RecoveryContext, RecoveryKind as R},
};
use serde::Serialize;
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    PortBusy,
    AccessDenied,
    Disconnected,
    NoAnswer,
    WrongChip,
    LinkUnstable,
    RawReplFailed,
    VolumeMissing,
    AmbiguousVolume,
    ToolMissing,
    BuildFailed,
    Timeout,
    Unknown,
}
#[derive(Debug, Serialize)]
pub struct FailureReport {
    pub kind: FailureKind,
    pub what: String,
    pub next: Option<String>,
    pub steps: Vec<&'static str>,
    pub firmware_help: String,
    pub documentation: &'static str,
    pub evidence: Vec<String>,
    pub confident: bool,
}
pub fn diagnose(text: &str, ctx: &RecoveryContext) -> FailureReport {
    use esp::FailureKind as E;
    use FailureKind::*;
    let d = esp::diagnose(text, ctx.board.map(|b| b.chip));
    let r = R::from_error(text);
    let lower = text.to_lowercase();
    let kind = match (d.kind, r) {
        (_, Some(R::RawRepl)) => RawReplFailed,
        (E::PortBusy, _) | (_, Some(R::PortBusy)) => PortBusy,
        (E::Denied, _) | (_, Some(R::AccessDenied)) => AccessDenied,
        (E::Disconnected, _) | (_, Some(R::Disconnected)) => Disconnected,
        (E::NoAnswer, _) | (_, Some(R::Bootloader)) => NoAnswer,
        (E::WrongChip, _) => WrongChip,
        (E::LinkUnstable, _) => LinkUnstable,
        _ if lower.contains("multiple") && lower.contains("volume") => AmbiguousVolume,
        (_, Some(R::DriveMissing)) => VolumeMissing,
        _ if lower.contains("not installed") || lower.contains("no module named") => ToolMissing,
        _ if lower.contains("compile failed") || lower.contains("build failed") => BuildFailed,
        _ if lower.contains("timed out") => Timeout,
        _ => Unknown,
    };
    let steps = ctx.steps(r.unwrap_or(R::General));
    let last = text
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .unwrap_or("No error output");
    let what = if d.kind != E::Other {
        d.what
    } else if let Some(r) = r {
        r.title().into()
    } else {
        last.into()
    };
    let next = d
        .next
        .or_else(|| r.and_then(|_| steps.first().map(|s| s.to_string())));
    FailureReport {
        kind,
        what,
        next,
        steps,
        firmware_help: ctx.firmware_help(),
        documentation: ctx.documentation(),
        evidence: text
            .lines()
            .rev()
            .filter(|l| !l.trim().is_empty())
            .take(4)
            .map(str::to_owned)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect(),
        confident: kind != Unknown,
    }
}
