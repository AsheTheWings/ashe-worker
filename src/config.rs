//! Typed configuration built from the validated inputs.

use crate::inputs::{self, Environment, InputError, Sources};
use std::fmt;
use std::path::PathBuf;

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;
pub const MOD_NOREPEAT: u32 = 0x4000;

/// A parsed, platform-independent global hotkey binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotkeyBinding {
    pub modifiers: u32,
    pub vk_code: u32,
    label: String,
}

impl HotkeyBinding {
    pub fn parse(input: &str) -> Result<Self, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err("hotkey must not be empty".to_string());
        }
        let mut modifiers = 0u32;
        let mut key: Option<(u32, String)> = None;

        for raw_token in trimmed.split('+') {
            let token = raw_token.trim();
            if token.is_empty() {
                return Err("hotkey contains an empty token".to_string());
            }
            if let Some(bit) = parse_modifier(token) {
                if modifiers & bit != 0 {
                    return Err("hotkey contains a duplicate modifier".to_string());
                }
                modifiers |= bit;
            } else if let Some((vk, name)) = parse_key(token) {
                if key.is_some() {
                    return Err("hotkey must specify exactly one key".to_string());
                }
                key = Some((vk, name));
            } else {
                return Err("hotkey contains an unknown modifier or key".to_string());
            }
        }

        if modifiers == 0 {
            return Err("hotkey must include at least one modifier".to_string());
        }
        let Some((vk_code, key_name)) = key else {
            return Err("hotkey must include a key".to_string());
        };

        let mut parts = Vec::new();
        for (bit, name) in [
            (MOD_WIN, "Win"),
            (MOD_CONTROL, "Ctrl"),
            (MOD_ALT, "Alt"),
            (MOD_SHIFT, "Shift"),
        ] {
            if modifiers & bit != 0 {
                parts.push(name);
            }
        }
        parts.push(&key_name);

        Ok(Self {
            modifiers,
            vk_code,
            label: parts.join("+"),
        })
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// Win32 modifier bitmask with `MOD_NOREPEAT` always enabled.
    pub fn registration_modifiers(&self) -> u32 {
        self.modifiers | MOD_NOREPEAT
    }
}

impl fmt::Display for HotkeyBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

fn parse_modifier(token: &str) -> Option<u32> {
    match token.to_ascii_lowercase().as_str() {
        "win" | "super" | "meta" => Some(MOD_WIN),
        "ctrl" | "control" => Some(MOD_CONTROL),
        "alt" => Some(MOD_ALT),
        "shift" => Some(MOD_SHIFT),
        _ => None,
    }
}

fn parse_key(token: &str) -> Option<(u32, String)> {
    let upper = token.to_ascii_uppercase();
    if upper.len() == 1 {
        let ch = upper.as_bytes()[0];
        if ch.is_ascii_uppercase() || ch.is_ascii_digit() {
            return Some((ch as u32, upper));
        }
        return None;
    }
    if let Some(num_str) = upper.strip_prefix('F')
        && !num_str.is_empty()
        && num_str.bytes().all(|b| b.is_ascii_digit())
        && let Ok(num) = num_str.parse::<u32>()
        && (1..=24).contains(&num)
    {
        return Some((0x70 + (num - 1), format!("F{num}")));
    }
    match upper.as_str() {
        "SPACE" => Some((0x20, "Space".to_string())),
        "TAB" => Some((0x09, "Tab".to_string())),
        "ENTER" => Some((0x0D, "Enter".to_string())),
        "BACKSPACE" => Some((0x08, "Backspace".to_string())),
        "INSERT" => Some((0x2D, "Insert".to_string())),
        "DELETE" => Some((0x2E, "Delete".to_string())),
        "HOME" => Some((0x24, "Home".to_string())),
        "END" => Some((0x23, "End".to_string())),
        "PAGEUP" => Some((0x21, "PageUp".to_string())),
        "PAGEDOWN" => Some((0x22, "PageDown".to_string())),
        "UP" => Some((0x26, "Up".to_string())),
        "DOWN" => Some((0x28, "Down".to_string())),
        "LEFT" => Some((0x25, "Left".to_string())),
        "RIGHT" => Some((0x27, "Right".to_string())),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exporter {
    Otlp,
    Console,
    None,
}

impl Exporter {
    fn parse(value: &str) -> Self {
        match value {
            "otlp" => Self::Otlp,
            "console" => Self::Console,
            _ => Self::None,
        }
    }
}

#[derive(Clone)]
pub struct TelemetryConfig {
    pub deployment_environment: String,
    pub traces: Exporter,
    pub metrics: Exporter,
    pub logs: Exporter,
    pub endpoint: String,
    pub headers: String,
}

#[derive(Clone)]
pub struct AppConfig {
    pub llm_base_url: String,
    pub llm_api_key: String,
    pub grammar_model: String,
    pub question_model: String,
    pub journal_model: String,
    pub grammar_hotkey: HotkeyBinding,
    pub question_hotkey: HotkeyBinding,
    pub voice_hotkey: HotkeyBinding,
    pub llm_temperature: f32,
    pub llm_reasoning_effort: Option<String>,
    pub activity_enabled: bool,
    pub activity_artifacts_dir: PathBuf,
    pub activity_capture_interval: u64,
    pub activity_telemetry_interval_ms: u64,
    pub activity_block_minutes: u64,
    pub activity_monitor: i32,
    pub activity_dedup_threshold: f32,
    pub activity_max_frame_gap_s: u64,
    pub activity_max_frames_per_call: usize,
    pub activity_max_payload_mb: f32,
    pub activity_idle_threshold_s: f64,
    pub activity_min_active_seconds: u64,
    pub activity_denylist: Vec<String>,
    pub activity_frame_retention_minutes: u64,
    pub activity_context_blocks: usize,
    pub activity_context_summary_max_chars: usize,
    pub daily_report_enabled: bool,
    pub daily_report_grace_minutes: u64,
    pub server_url: String,
    pub server_token: String,
    pub upload_scan_minutes: u64,
    pub local_retention_days: u64,
    pub agent_enabled: bool,
    pub cua_driver_cmd: String,
    pub telemetry: TelemetryConfig,
}

impl AppConfig {
    /// Load, layer, and validate this process's inputs.
    pub fn load() -> Result<Self, InputError> {
        let process = crate::system::process_environment();
        let environment = inputs::load(&Sources {
            process: &process,
            known_folder: &crate::system::known_folder,
            read_overlay: &crate::system::read_overlay,
            read_protected: &crate::system::read_protected,
        })?;
        Ok(Self::from_environment(&environment))
    }

    pub fn from_environment(environment: &Environment) -> Self {
        let integer = |name| environment.integer(name);
        let capture_interval = integer("ASHE_WORKER_CAPTURE_INTERVAL_SECONDS") as u64;
        let reasoning = environment.text("ASHE_WORKER_LLM_REASONING_EFFORT");
        Self {
            llm_base_url: environment
                .text("ASHE_WORKER_LLM_BASE_URL")
                .trim_end_matches('/')
                .to_string(),
            llm_api_key: environment.text("ASHE_WORKER_LLM_API_KEY").to_string(),
            grammar_model: environment.text("ASHE_WORKER_GRAMMAR_MODEL").to_string(),
            question_model: environment.text("ASHE_WORKER_QUESTION_MODEL").to_string(),
            journal_model: environment.text("ASHE_WORKER_JOURNAL_MODEL").to_string(),
            grammar_hotkey: HotkeyBinding::parse(environment.text("ASHE_WORKER_GRAMMAR_HOTKEY"))
                .expect("validated grammar hotkey"),
            question_hotkey: HotkeyBinding::parse(environment.text("ASHE_WORKER_QUESTION_HOTKEY"))
                .expect("validated question hotkey"),
            voice_hotkey: HotkeyBinding::parse(environment.text("ASHE_WORKER_VOICE_HOTKEY"))
                .expect("validated voice hotkey"),
            llm_temperature: environment.number("ASHE_WORKER_LLM_TEMPERATURE") as f32,
            llm_reasoning_effort: (!reasoning.is_empty()).then(|| reasoning.to_string()),
            activity_enabled: environment.bool("ASHE_WORKER_ACTIVITY_ENABLED"),
            activity_artifacts_dir: environment.path("ASHE_WORKER_DATA_DIR"),
            activity_capture_interval: capture_interval,
            activity_telemetry_interval_ms: (environment
                .number("ASHE_WORKER_SAMPLE_INTERVAL_SECONDS")
                * 1000.0) as u64,
            activity_block_minutes: integer("ASHE_WORKER_BLOCK_MINUTES") as u64,
            activity_monitor: integer("ASHE_WORKER_MONITOR") as i32,
            activity_dedup_threshold: environment.number("ASHE_WORKER_DEDUP_THRESHOLD") as f32,
            activity_max_frame_gap_s: (integer("ASHE_WORKER_MAX_FRAME_GAP_SECONDS") as u64)
                .max(capture_interval),
            activity_max_frames_per_call: integer("ASHE_WORKER_MAX_FRAMES_PER_CALL") as usize,
            activity_max_payload_mb: environment.number("ASHE_WORKER_MAX_PAYLOAD_MB") as f32,
            activity_idle_threshold_s: environment.number("ASHE_WORKER_IDLE_THRESHOLD_SECONDS"),
            activity_min_active_seconds: integer("ASHE_WORKER_MIN_ACTIVE_SECONDS") as u64,
            activity_denylist: environment
                .list("ASHE_WORKER_DENYLIST")
                .into_iter()
                .map(|entry| entry.to_ascii_lowercase())
                .collect(),
            activity_frame_retention_minutes: integer("ASHE_WORKER_FRAME_RETENTION_MINUTES") as u64,
            activity_context_blocks: integer("ASHE_WORKER_CONTEXT_BLOCKS") as usize,
            activity_context_summary_max_chars: integer("ASHE_WORKER_MAX_SUMMARY_CHARS") as usize,
            daily_report_enabled: environment.bool("ASHE_WORKER_DAILY_REPORT_ENABLED"),
            daily_report_grace_minutes: integer("ASHE_WORKER_DAILY_REPORT_GRACE_MINUTES") as u64,
            server_url: environment
                .text("ASHE_WORKER_SERVER_URL")
                .trim_end_matches('/')
                .to_string(),
            server_token: environment.text("ASHE_WORKER_SERVER_TOKEN").to_string(),
            upload_scan_minutes: integer("ASHE_WORKER_UPLOAD_SCAN_MINUTES") as u64,
            local_retention_days: integer("ASHE_WORKER_LOCAL_RETENTION_DAYS") as u64,
            agent_enabled: environment.bool("ASHE_WORKER_AGENT_ENABLED"),
            cua_driver_cmd: environment.text("ASHE_WORKER_CUA_DRIVER_CMD").to_string(),
            telemetry: TelemetryConfig {
                deployment_environment: environment
                    .text("ASHE_WORKER_DEPLOYMENT_ENVIRONMENT")
                    .to_string(),
                traces: Exporter::parse(environment.text("OTEL_TRACES_EXPORTER")),
                metrics: Exporter::parse(environment.text("OTEL_METRICS_EXPORTER")),
                logs: Exporter::parse(environment.text("OTEL_LOGS_EXPORTER")),
                endpoint: environment
                    .text("OTEL_EXPORTER_OTLP_ENDPOINT")
                    .trim_end_matches('/')
                    .to_string(),
                headers: environment.text("OTEL_EXPORTER_OTLP_HEADERS").to_string(),
            },
        }
    }

    /// A complete configuration with synthetic credentials, rooted at
    /// `data_dir`, for tests.
    #[doc(hidden)]
    pub fn synthetic(data_dir: PathBuf) -> Self {
        Self {
            llm_base_url: "http://127.0.0.1:9/v1".to_string(),
            llm_api_key: "synthetic-llm-key".to_string(),
            grammar_model: "synthetic-grammar".to_string(),
            question_model: "synthetic-question".to_string(),
            journal_model: "synthetic-journal".to_string(),
            grammar_hotkey: HotkeyBinding::parse("Win+Shift+G").expect("default grammar hotkey"),
            question_hotkey: HotkeyBinding::parse("Win+Shift+Q").expect("default question hotkey"),
            voice_hotkey: HotkeyBinding::parse("Win+Shift+H").expect("default voice hotkey"),
            llm_temperature: 0.2,
            llm_reasoning_effort: None,
            activity_enabled: true,
            activity_artifacts_dir: data_dir,
            activity_capture_interval: 10,
            activity_telemetry_interval_ms: 2_000,
            activity_block_minutes: 10,
            activity_monitor: 1,
            activity_dedup_threshold: 2.0,
            activity_max_frame_gap_s: 30,
            activity_max_frames_per_call: 100,
            activity_max_payload_mb: 48.0,
            activity_idle_threshold_s: 120.0,
            activity_min_active_seconds: 30,
            activity_denylist: Vec::new(),
            activity_frame_retention_minutes: 30,
            activity_context_blocks: 6,
            activity_context_summary_max_chars: 1_500,
            daily_report_enabled: true,
            daily_report_grace_minutes: 15,
            server_url: "http://127.0.0.1:9".to_string(),
            server_token: "synthetic-server-token".to_string(),
            upload_scan_minutes: 5,
            local_retention_days: 7,
            agent_enabled: false,
            cua_driver_cmd: "cua-driver".to_string(),
            telemetry: TelemetryConfig {
                deployment_environment: "development".to_string(),
                traces: Exporter::None,
                metrics: Exporter::None,
                logs: Exporter::None,
                endpoint: "http://127.0.0.1:4318".to_string(),
                headers: String::new(),
            },
        }
    }

    /// Configuration facts safe to show the user: no credential values.
    pub fn summary(&self) -> String {
        format!(
            "Models: grammar={} question={} journal={}\r\nActivity tracking: {}\r\nAgent client: {}\r\nData: {}\r\nServer: {}\r\nEnvironment: {}",
            self.grammar_model,
            self.question_model,
            self.journal_model,
            if self.activity_enabled { "on" } else { "off" },
            if self.agent_enabled { "on" } else { "off" },
            self.activity_artifacts_dir.display(),
            self.server_url,
            self.telemetry.deployment_environment,
        )
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn parses_valid_hotkeys_and_canonicalizes_labels() {
        let h = HotkeyBinding::parse("Win+Shift+H").unwrap();
        assert_eq!(h.modifiers, MOD_WIN | MOD_SHIFT);
        assert_eq!(
            h.registration_modifiers(),
            MOD_WIN | MOD_SHIFT | MOD_NOREPEAT
        );
        assert_eq!(h.vk_code, b'H' as u32);
        assert_eq!(h.label(), "Win+Shift+H");
        assert_eq!(h.to_string(), "Win+Shift+H");

        let c = HotkeyBinding::parse("ctrl+alt+v").unwrap();
        assert_eq!(c.modifiers, MOD_CONTROL | MOD_ALT);
        assert_eq!(c.vk_code, b'V' as u32);
        assert_eq!(c.label(), "Ctrl+Alt+V");

        let s = HotkeyBinding::parse("shift + super + space").unwrap();
        assert_eq!(s.modifiers, MOD_WIN | MOD_SHIFT);
        assert_eq!(s.vk_code, 0x20);
        assert_eq!(s.label(), "Win+Shift+Space");

        let m = HotkeyBinding::parse("meta+control+f9").unwrap();
        assert_eq!(m.modifiers, MOD_WIN | MOD_CONTROL);
        assert_eq!(m.vk_code, 0x70 + 8);
        assert_eq!(m.label(), "Win+Ctrl+F9");

        let f24 = HotkeyBinding::parse("Alt+F24").unwrap();
        assert_eq!(f24.vk_code, 0x70 + 23);
        assert_eq!(f24.label(), "Alt+F24");

        let d = HotkeyBinding::parse("Ctrl+0").unwrap();
        assert_eq!(d.vk_code, b'0' as u32);
        assert_eq!(d.label(), "Ctrl+0");
    }

    #[test]
    fn rejects_invalid_hotkeys() {
        for bad in [
            "",
            "   ",
            "G",
            "Win+Shift",
            "Win++G",
            "+G",
            "Win+",
            "Win+Win+G",
            "Win+Super+G",
            "Ctrl+Control+A",
            "Win+G+H",
            "Win+F0",
            "Win+F25",
            "Win+UnknownKey",
            "Hyper+G",
        ] {
            assert!(
                HotkeyBinding::parse(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn parses_all_named_keys() {
        for (name, expected_vk) in [
            ("Space", 0x20),
            ("Tab", 0x09),
            ("Enter", 0x0D),
            ("Backspace", 0x08),
            ("Insert", 0x2D),
            ("Delete", 0x2E),
            ("Home", 0x24),
            ("End", 0x23),
            ("PageUp", 0x21),
            ("PageDown", 0x22),
            ("Up", 0x26),
            ("Down", 0x28),
            ("Left", 0x25),
            ("Right", 0x27),
        ] {
            let binding = HotkeyBinding::parse(&format!("Ctrl+{name}")).unwrap();
            assert_eq!(binding.vk_code, expected_vk, "for key {name}");
            assert_eq!(binding.label(), format!("Ctrl+{name}"));
        }
    }
}
