//! Выбор выхода звука: встроенный динамик станции, внешние колонки на
//! разъёме 3,5 мм или оба выхода одновременно.
//!
//! На Яндекс Станции Мини 2 оба плеча аудиотракта управляются ALSA-контролами
//! кодека, а динамик при вставке кабеля глушит демон прошивки
//! (input-event-daemon), а не железо. Плагин применяет выбранный режим через
//! amixer и раз в секунду сверяет состояние, перебивая демона после вставки
//! или вытаскивания кабеля.
//!
//! Ревизии Мини 2:
//! - ES8156 (`axg_mini2_revf-uni`): `AUX Headphone` (switch) + `SPK Master`
//!   (switch и громкость). Проверено на живом железе.
//! - NAU8822 (`axg_mini2_nau`): `AUX Headphone` — громкость, динамик —
//!   `AUX Speaker`. Плагин переключает только контролы с pswitch; если
//!   внешнего плеча-switch нет, режим «только станция» на такой ревизии
//!   недоступен и плагин честно говорит об этом в статусе.

use jarvis_plugin_sdk::{Map, Plugin, Response, Value, json, process};
use std::process::Command;
use std::sync::{Arc, RwLock};
use std::time::Duration;

const PATH: &str = "/opt/sbin:/opt/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const MODE_FILE: &str = "mode.txt";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// Стоковое поведение: плагин ничего не трогает.
    Auto,
    Station,
    External,
    Both,
}

impl Mode {
    fn parse(s: &str) -> Option<Mode> {
        let s = s.trim().to_lowercase();
        if s.starts_with("автоматически") || s == "auto" {
            Some(Mode::Auto)
        } else if s.starts_with("только станция") || s == "station" {
            Some(Mode::Station)
        } else if s.starts_with("только внешние") || s == "external" {
            Some(Mode::External)
        } else if s.starts_with("оба") || s == "both" {
            Some(Mode::Both)
        } else {
            None
        }
    }
    fn label(self) -> &'static str {
        match self {
            Mode::Auto => "автоматически, как в стоке",
            Mode::Station => "только станция",
            Mode::External => "только внешние колонки",
            Mode::Both => "оба выхода",
        }
    }
    fn badge(self) -> &'static str {
        match self {
            Mode::Auto => "авто",
            Mode::Station => "станция",
            Mode::External => "внешние",
            Mode::Both => "оба",
        }
    }
    fn code(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Station => "station",
            Mode::External => "external",
            Mode::Both => "both",
        }
    }
    /// (внешний выход, динамик станции)
    fn targets(self) -> Option<(bool, bool)> {
        match self {
            Mode::Auto => None,
            Mode::Station => Some((false, true)),
            Mode::External => Some((true, false)),
            Mode::Both => Some((true, true)),
        }
    }
}

/// Голосовая фраза (нормализованная ядром: нижний регистр, ё -> е) -> режим.
fn phrase_mode(text: &str) -> Option<Mode> {
    let t = text.trim();
    if t.contains("оба выхода") || t.contains("на оба") || t.contains("и туда и туда") {
        Some(Mode::Both)
    } else if t.contains("только на станцию") || t.contains("только станция")
        || t.contains("только на колонку станции")
    {
        Some(Mode::Station)
    } else if t.contains("только на внешние") || t.contains("только внешние") {
        Some(Mode::External)
    } else if t.contains("звук автоматически") || t.contains("как в стоке") {
        Some(Mode::Auto)
    } else {
        None
    }
}

fn is_status_phrase(text: &str) -> bool {
    text.contains("куда идет звук") || text.contains("какой выход звука")
}

/// Контролы двух плеч на конкретной ревизии.
#[derive(Clone, Debug)]
struct Controls {
    aux: Option<String>,
    speaker: Option<String>,
    revision: String,
}

fn amixer(args: &[&str]) -> Result<String, String> {
    let out = Command::new("/usr/bin/amixer")
        .args(args)
        .env("PATH", PATH)
        .output()
        .map_err(|e| format!("amixer не запустился: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("amixer: код выхода {}", out.status)
        } else {
            stderr
        })
    }
}

/// Есть ли у контрола переключатель (pswitch) и включён ли он сейчас.
fn switch_state(control: &str) -> Option<bool> {
    let out = amixer(&["-c", "0", "sget", control]).ok()?;
    parse_switch(&out)
}

fn parse_switch(sget: &str) -> Option<bool> {
    if !sget.contains("pswitch") {
        return None;
    }
    // Последняя строка состояния: "... [on]" / "... [off]".
    let mut state = None;
    for line in sget.lines() {
        if line.contains("[on]") {
            state = Some(true);
        } else if line.contains("[off]") {
            state = Some(false);
        }
    }
    state
}

fn dt_id() -> String {
    std::fs::read("/proc/device-tree/amlogic-dt-id")
        .map(|b| String::from_utf8_lossy(&b).replace('\0', " ").trim().to_string())
        .unwrap_or_default()
}

fn detect_controls() -> Controls {
    let dt = dt_id();
    let revision = if dt.is_empty() { "неизвестная".to_string() } else { dt.clone() };
    // Кандидаты по ревизиям; берём первый с реальным pswitch.
    let speaker = ["SPK Master", "AUX Speaker"]
        .into_iter()
        .find(|c| switch_state(c).is_some())
        .map(str::to_string);
    let aux = ["AUX Headphone"]
        .into_iter()
        .find(|c| switch_state(c).is_some())
        .map(str::to_string);
    Controls { aux, speaker, revision }
}

struct Shared {
    mode: Mode,
    controls: Controls,
    last_error: String,
}

struct AudioOutput {
    shared: Arc<RwLock<Shared>>,
}

impl AudioOutput {
    fn apply(shared: &Arc<RwLock<Shared>>) -> Result<String, String> {
        let (mode, controls) = {
            let s = shared.read().map_err(|_| "состояние недоступно")?;
            (s.mode, s.controls.clone())
        };
        let Some((aux_on, spk_on)) = mode.targets() else {
            return Ok("Режим автоматический: выход звука не трогаю.".into());
        };
        if controls.speaker.is_none() && controls.aux.is_none() {
            return Err(format!(
                "Не нашёл ALSA-контролов выхода звука (ревизия {}). Похоже, эта колонка не поддерживается.",
                controls.revision
            ));
        }
        if mode == Mode::Station && controls.aux.is_none() {
            return Err(
                "На этой ревизии внешний выход нельзя выключить программно: режим «только станция» недоступен."
                    .into(),
            );
        }
        if let Some(aux) = &controls.aux {
            amixer(&["-c", "0", "sset", aux, if aux_on { "on" } else { "off" }])?;
        }
        if let Some(spk) = &controls.speaker {
            amixer(&["-c", "0", "sset", spk, if spk_on { "on" } else { "off" }])?;
        }
        Ok(format!("Звук: {}.", mode.label()))
    }

    fn status(shared: &Arc<RwLock<Shared>>) -> String {
        let (mode, controls, err) = match shared.read() {
            Ok(s) => (s.mode, s.controls.clone(), s.last_error.clone()),
            Err(_) => return "Состояние плагина недоступно.".into(),
        };
        let fmt = |c: &Option<String>| match c {
            Some(name) => match switch_state(name) {
                Some(true) => "включён",
                Some(false) => "выключен",
                None => "не читается",
            },
            None => "нет контрола",
        };
        let jack = switch_state("Headphones Jack")
            .map(|on| if on { "кабель вставлен" } else { "кабель не вставлен" })
            .unwrap_or("состояние разъёма неизвестно");
        let mut text = format!(
            "Режим: {}. Внешний выход: {}, динамик станции: {}, {}.",
            mode.label(),
            fmt(&controls.aux),
            fmt(&controls.speaker),
            jack
        );
        if !err.is_empty() {
            text.push_str(&format!(" Последняя ошибка: {err}"));
        }
        text
    }

    fn set_mode(&self, mode: Mode, persist: bool) -> Result<String, String> {
        if let Ok(mut s) = self.shared.write() {
            s.mode = mode;
        }
        if persist {
            let _ = std::fs::write(MODE_FILE, mode.code());
        }
        match Self::apply(&self.shared) {
            Ok(msg) => {
                if let Ok(mut s) = self.shared.write() {
                    s.last_error.clear();
                }
                Ok(msg)
            }
            Err(e) => {
                if let Ok(mut s) = self.shared.write() {
                    s.last_error = e.clone();
                }
                Err(e)
            }
        }
    }
}

/// Виджет главной страницы панели (YaJarvis 0.11.9+): текущий режим
/// и кнопки переключения. Рисует панель, плагин отдаёт описание.
fn widget_view(mode: Mode) -> Value {
    let item = |label: &str, action: &str, m: Mode| {
        json!({"label": label, "action": action, "primary": mode == m})
    };
    json!({
        "title": "Вывод звука",
        "subtitle": format!("Сейчас: {}", mode.label()),
        "badge": mode.badge(),
        "accent": "acc",
        "blocks": [
            {"type": "stat", "value": mode.label(), "label": "куда идёт звук"},
            {"type": "actions", "items": [
                item("Автоматически", "mode-auto", Mode::Auto),
                item("Только станция", "mode-station", Mode::Station),
                item("Только внешние", "mode-external", Mode::External),
                item("Оба выхода", "mode-both", Mode::Both),
            ]},
        ],
    })
}

fn widget_action_mode(action: &str) -> Option<Mode> {
    match action {
        "mode-auto" => Some(Mode::Auto),
        "mode-station" => Some(Mode::Station),
        "mode-external" => Some(Mode::External),
        "mode-both" => Some(Mode::Both),
        _ => None,
    }
}

impl Plugin for AudioOutput {
    fn tools(&self) -> Vec<Value> {
        vec![json!({
            "type": "function",
            "name": "audio_output",
            "description": "Выбирает, куда идёт звук колонки при подключённых внешних колонках на разъёме 3,5 мм: только встроенный динамик станции, только внешние колонки, оба выхода одновременно, автоматический (стоковый) режим или статус.",
            "parameters": {
                "type": "object",
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["station", "external", "both", "auto", "status"],
                        "description": "station — только станция, external — только внешние колонки, both — оба выхода, auto — как в стоке, status — текущий режим"
                    }
                },
                "required": ["mode"]
            }
        })]
    }

    fn configure(&self, settings: Map<String, Value>) {
        // Настройка в панели — источник правды: голосовой выбор сбрасывается.
        let _ = std::fs::remove_file(MODE_FILE);
        if let Some(mode) = settings
            .get("mode")
            .and_then(Value::as_str)
            .and_then(Mode::parse)
        {
            let _ = self.set_mode(mode, false);
        }
    }

    fn request(&self, method: &str, params: Value) -> Response<'_> {
        let method = method.to_owned();
        // Клон плагина-обёртки на том же shared: request не может держать &self в future.
        let me = AudioOutput { shared: self.shared.clone() };
        Box::pin(async move {
            match method.as_str() {
                "command" => {
                    let text = params.as_str().unwrap_or("");
                    if is_status_phrase(text) {
                        return Ok(json!(Self::status(&me.shared)));
                    }
                    match phrase_mode(text) {
                        Some(mode) => match me.set_mode(mode, true) {
                            Ok(msg) => Ok(json!(msg)),
                            Err(e) => Ok(json!(e)),
                        },
                        None => Ok(Value::Null),
                    }
                }
                "voice.command" => {
                    let text = params["text"].as_str().unwrap_or("");
                    if is_status_phrase(text) {
                        return Ok(json!({"status": "handled", "answer": Self::status(&me.shared)}));
                    }
                    match phrase_mode(text) {
                        Some(mode) => match me.set_mode(mode, true) {
                            Ok(msg) => Ok(json!({"status": "handled", "answer": msg})),
                            Err(e) => Ok(json!({"status": "failed", "answer": e})),
                        },
                        None => Ok(json!({"status": "declined"})),
                    }
                }
                "tool" => {
                    if params["name"].as_str() != Some("audio_output") {
                        return Err("Неизвестный инструмент".into());
                    }
                    let mode = params["arguments"]["mode"].as_str().unwrap_or("status");
                    if mode == "status" {
                        return Ok(json!(Self::status(&me.shared)));
                    }
                    match Mode::parse(mode) {
                        Some(m) => me.set_mode(m, true).map(|msg| json!(msg)),
                        None => Err(format!("Неизвестный режим: {mode}")),
                    }
                }
                "panel.widget.render" => {
                    let mode = me.shared.read().map(|s| s.mode).unwrap_or(Mode::Auto);
                    Ok(widget_view(mode))
                }
                "panel.widget.action" => {
                    let action = params["action"].as_str().unwrap_or("");
                    match widget_action_mode(action) {
                        Some(mode) => {
                            let message = match me.set_mode(mode, true) {
                                Ok(msg) => msg,
                                Err(e) => e,
                            };
                            let mut view = widget_view(mode);
                            view["message"] = json!(message.chars().take(200).collect::<String>());
                            Ok(view)
                        }
                        None => Ok(json!({"message": "Неизвестное действие виджета."})),
                    }
                }
                "panel.action" => {
                    let action = params["action"].as_str().unwrap_or("");
                    let message = match action {
                        "status" => Self::status(&me.shared),
                        "apply" => match Self::apply(&me.shared) {
                            Ok(msg) => msg,
                            Err(e) => e,
                        },
                        _ => "Неизвестное действие.".to_string(),
                    };
                    Ok(json!({"message": message.chars().take(500).collect::<String>()}))
                }
                _ => Ok(Value::Null),
            }
        })
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    process::serve(|init| {
        let mut mode = init
            .settings
            .get("mode")
            .and_then(Value::as_str)
            .and_then(Mode::parse)
            .unwrap_or(Mode::Auto);
        // Голосовой выбор переживает перезапуск плагина.
        if let Ok(saved) = std::fs::read_to_string(MODE_FILE) {
            if let Some(m) = Mode::parse(&saved) {
                mode = m;
            }
        }
        let controls = detect_controls();
        eprintln!(
            "audio-output: revision={} aux={:?} speaker={:?} mode={}",
            controls.revision,
            controls.aux,
            controls.speaker,
            mode.code()
        );
        let shared = Arc::new(RwLock::new(Shared {
            mode,
            controls,
            last_error: String::new(),
        }));
        let _ = AudioOutput::apply(&shared);
        // Сторож: демон прошивки переставляет контролы при вставке/вытаскивании
        // кабеля — возвращаем выбранный режим. В Auto ничего не трогаем.
        let watch = shared.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            let (mode, controls) = match watch.read() {
                Ok(s) => (s.mode, s.controls.clone()),
                Err(_) => continue,
            };
            let Some((aux_on, spk_on)) = mode.targets() else {
                continue;
            };
            let aux_ok = controls
                .aux
                .as_deref()
                .map(|c| switch_state(c) == Some(aux_on))
                .unwrap_or(true);
            let spk_ok = controls
                .speaker
                .as_deref()
                .map(|c| switch_state(c) == Some(spk_on))
                .unwrap_or(true);
            if !aux_ok || !spk_ok {
                if let Err(e) = AudioOutput::apply(&watch) {
                    eprintln!("audio-output: reapply failed: {e}");
                }
            }
        });
        Ok(Box::new(AudioOutput { shared }))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_parse() {
        assert_eq!(Mode::parse("Автоматически (как в стоке)"), Some(Mode::Auto));
        assert_eq!(Mode::parse("Только станция"), Some(Mode::Station));
        assert_eq!(Mode::parse("Только внешние колонки"), Some(Mode::External));
        assert_eq!(Mode::parse("Оба выхода"), Some(Mode::Both));
        assert_eq!(Mode::parse("both"), Some(Mode::Both));
        assert_eq!(Mode::parse("громче"), None);
    }

    #[test]
    fn phrases() {
        assert_eq!(phrase_mode("звук на оба выхода"), Some(Mode::Both));
        assert_eq!(phrase_mode("звук только на станцию"), Some(Mode::Station));
        assert_eq!(
            phrase_mode("звук только на внешние колонки"),
            Some(Mode::External)
        );
        assert_eq!(phrase_mode("включи музыку"), None);
        assert!(is_status_phrase("куда идет звук"));
    }

    #[test]
    fn widget_view_and_actions() {
        let view = widget_view(Mode::Both);
        assert_eq!(view["title"], "Вывод звука");
        assert_eq!(view["badge"], "оба");
        let items = view["blocks"][1]["items"].as_array().unwrap();
        assert_eq!(items.len(), 4);
        // Текущий режим подсвечен primary, остальные нет.
        assert_eq!(items[3]["primary"], true);
        assert_eq!(items[0]["primary"], false);
        assert_eq!(widget_action_mode("mode-station"), Some(Mode::Station));
        assert_eq!(widget_action_mode("mode-external"), Some(Mode::External));
        assert_eq!(widget_action_mode("bogus"), None);
    }

    #[test]
    fn sget_parse() {
        let on = "Simple mixer control 'SPK Master',0\n  Capabilities: pvolume pswitch\n  Mono: Playback 255 [100%] [on]\n";
        let off = "Simple mixer control 'AUX Headphone',0\n  Capabilities: pswitch\n  Mono: Playback [off]\n";
        let vol_only = "Simple mixer control 'AUX Headphone',0\n  Capabilities: pvolume\n  Mono: Playback 200 [78%]\n";
        assert_eq!(parse_switch(on), Some(true));
        assert_eq!(parse_switch(off), Some(false));
        assert_eq!(parse_switch(vol_only), None);
    }
}
