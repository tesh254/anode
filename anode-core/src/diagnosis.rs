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
/// The first thing a compiler or linker objected to. Everything after it is
/// usually a consequence, and the last line only says that the build failed.
fn build_error(text: &str) -> Option<&str> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"(?m)^\S[^\n]*?(?::\d+(?::\d+)?: (?:fatal )?error: |undefined reference to )[^\n]*",
        )
        .unwrap()
    });
    re.find(text).map(|line| line.as_str().trim())
}
/// `arduino-cli` keeps support for each chip family in a separate download, and
/// says "Platform 'esp32:esp32' not found" without it.
fn missing_core(text: &str) -> Option<&str> {
    let (_, rest) = text.split_once("Platform '")?;
    let (core, rest) = rest.split_once('\'')?;
    rest.starts_with(" not found").then_some(core)
}
pub fn diagnose(text: &str, ctx: &RecoveryContext) -> FailureReport {
    if let Some(core) = missing_core(text) {
        return FailureReport {
            kind: FailureKind::ToolMissing,
            what: format!(
                "arduino-cli has no support for this board yet: {core} is not installed."
            ),
            next: Some(format!(
                "Install it from the Board panel, or run: arduino-cli core install {core}"
            )),
            steps: vec![],
            firmware_help: ctx.firmware_help(),
            documentation: ctx.documentation(),
            evidence: text
                .lines()
                .filter(|line| line.contains(core))
                .map(str::to_owned)
                .collect(),
            confident: true,
        };
    }
    let build = build_error(text);
    use esp::FailureKind as E;
    use FailureKind::*;
    let d = esp::diagnose(text, ctx.board.map(|b| b.chip));
    let r = R::from_error(text);
    let lower = text.to_lowercase();
    let kind = match (d.kind, r) {
        _ if build.is_some() => BuildFailed,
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
    // Checking the cable does not fix a line of code.
    let steps = match build {
        Some(_) => vec!["Fix the first error, then build again. Later ones often follow from it."],
        None => ctx.steps(r.unwrap_or(R::General)),
    };
    let last = text
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .unwrap_or("No error output");
    let what = if let Some(error) = build {
        error.into()
    } else if d.kind != E::Other {
        d.what
    } else if let Some(r) = r {
        r.title().into()
    } else {
        last.into()
    };
    let next = d
        .next
        .filter(|_| build.is_none())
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_missing_arduino_core_is_named() {
        let ctx = RecoveryContext {
            port: String::new(),
            runtime: crate::boards::Runtime::Arduino,
            board: None,
        };
        // From arduino-cli 1.6.1.
        let text = "Error during build: Platform 'esp32:esp32' not found: platform not installed\nTry running `arduino-cli core install esp32:esp32`";
        let report = diagnose(text, &ctx);
        assert_eq!(report.kind, FailureKind::ToolMissing);
        assert!(report.what.contains("esp32:esp32 is not installed"));
        assert!(report.next.unwrap().contains("core install esp32:esp32"));
    }

    #[test]
    fn a_build_failure_leads_with_the_compilers_first_error() {
        let ctx = RecoveryContext {
            port: String::new(),
            runtime: crate::boards::Runtime::Native,
            board: None,
        };
        // From PlatformIO 6.2.0, shortened.
        let text = "PlatformIO build failed\nsrc/main.cpp: In function 'void setup()':\nsrc/main.cpp:4:11: error: 'LED_BUILTIN' was not declared in this scope\n    4 |   pinMode(LED_BUILTIN, OUTPUT);\nsrc/main.cpp:9:16: error: 'LED_BUILTIN' was not declared in this scope\n*** [.pio/build/esp32dev/src/main.cpp.o] Error 1\n===== [FAILED] Took 165.29 seconds =====";
        let report = diagnose(text, &ctx);
        assert_eq!(report.kind, FailureKind::BuildFailed);
        assert!(report.what.starts_with("src/main.cpp:4:11: error:"));
        assert_eq!(report.steps.len(), 1);
        // A missing header mentions a missing file, and is still a build error.
        let header = "src/main.cpp:1:10: fatal error: foo.h: No such file or directory";
        assert_eq!(diagnose(header, &ctx).what, header);
        // esptool's own wording is untouched.
        let flash =
            "A fatal error occurred: Failed to connect to ESP32-S3: No serial data received.";
        assert_eq!(diagnose(flash, &ctx).kind, FailureKind::NoAnswer);
    }
}
