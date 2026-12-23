//! Integrations page — Music Assistant (Sendspin), Voice Satellite (ESPHome / Wyoming),
//! and Home Assistant (MQTT).

use crate::components::section_header;
use crate::components::{SegmentedControl, SegmentedMode, TextField};
use crate::dom;
use encore_common::protocol::{ClientMsg, SendspinAction};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

pub fn render(container: &web_sys::Element) {
    // Request latest config, Sendspin status, and live voice satellite status.
    crate::ws::send_msg(&ClientMsg::RequestConfig);
    crate::ws::send_msg(&ClientMsg::SendspinControl(SendspinAction::RequestStatus));
    crate::ws::send_msg(&ClientMsg::RequestVoiceStatus);

    let (cfg, voice_status) =
        crate::state::with(|s| (s.config.clone().unwrap_or_default(), s.voice_status.clone()));

    dom::append(container, &section_header("Streaming, voice, and home"));

    // ── Music Assistant (Sendspin) card ──
    let ss_card = dom::create_div();
    dom::set_class(&ss_card, "card");
    let ss_title = dom::el("div", "card-title", Some("Music Assistant (Sendspin)"));
    dom::append(&ss_card, &ss_title);

    let ss_desc = dom::el(
        "div",
        "text-muted text-sm",
        Some("Synchronized multi-room audio streaming from Music Assistant via Sendspin RC1 (_sendspin._tcp). Off by default — enable both Sendspin and Allow Unpaired Access for unpaired Music Assistant servers."),
    );
    dom::set_style(&ss_desc, "margin-bottom", "8px");
    dom::append(&ss_card, &ss_desc);

    let ss_status = dom::el("div", "text-sm mb-12", None);
    ss_status.set_id("ast-ss-status");
    dom::set_style(&ss_status, "color", "var(--accent)");
    dom::append(&ss_card, &ss_status);

    dom::append(
        &ss_card,
        &field_toggle("ast-ss-en", "Enabled", cfg.sendspin_enabled),
    );
    dom::append(
        &ss_card,
        &field_toggle(
            "ast-ss-unpaired",
            "Allow Unpaired Access",
            cfg.sendspin_unpaired_access,
        ),
    );
    dom::append(
        &ss_card,
        &TextField::create(
            "ast-ss-port",
            "Listen Port",
            &cfg.sendspin_port.to_string(),
            "8928",
        ),
    );
    dom::append(
        &ss_card,
        &TextField::create(
            "ast-ss-delay",
            "Output Sync Delay (ms)",
            &cfg.sendspin_output_delay_ms.to_string(),
            "0",
        ),
    );

    let ss_save = dom::el("button", "btn btn-primary w-full mt-12", Some("Save"));
    dom::on_click(&ss_save, save_assistant_config);
    dom::append(&ss_card, &ss_save);

    dom::append(container, &ss_card);

    // ── Voice Satellite card (ESPHome / Wyoming, mutually exclusive) ──
    let initial_proto = normalized_proto(&cfg.voice_protocol);
    let wy_card = dom::create_div();
    dom::set_class(&wy_card, "card");
    let wy_title = dom::el("div", "card-title", Some("Voice Satellite"));
    dom::append(&wy_card, &wy_title);

    let wy_desc = dom::el(
        "div",
        "text-muted text-sm",
        Some(
            "Connect to Home Assistant Assist using either ESPHome Native API (recommended, \
             Noise-encrypted, full Assist Satellite features) or legacy Wyoming Protocol. \
             Only one protocol runs at a time; off by default.",
        ),
    );
    dom::set_style(&wy_desc, "margin-bottom", "10px");
    dom::append(&wy_card, &wy_desc);

    let status_text = format_voice_status(voice_status.as_ref(), &cfg);
    let wy_status = dom::el("div", "text-sm", Some(&status_text));
    wy_status.set_id("ast-wy-status");
    dom::set_style(&wy_status, "margin-bottom", "12px");
    dom::set_style(&wy_status, "padding", "8px 10px");
    dom::set_style(&wy_status, "border-radius", "6px");
    dom::set_style(&wy_status, "background", "var(--surface)");
    dom::set_style(&wy_status, "border", "1px solid var(--border)");
    dom::append(&wy_card, &wy_status);

    let proto_label = dom::el("div", "text-sm mb-4", Some("Protocol"));
    dom::append(&wy_card, &proto_label);
    let proto_ctrl = SegmentedControl::create(
        "ast-voice-proto",
        &[("esphome", "ESPHome"), ("wyoming", "Wyoming")],
        &[initial_proto],
        SegmentedMode::Single(Box::new(|selected| {
            set_protocol_sections(selected);
        })),
    );
    dom::set_style(&proto_ctrl, "margin-bottom", "12px");
    dom::append(&wy_card, &proto_ctrl);

    dom::append(
        &wy_card,
        &field_toggle("ast-voice-en", "Enabled", cfg.voice_enabled),
    );
    let led_classic = cfg.wyoming_led_style == "classic" || cfg.wyoming_led_style == "cortana";
    dom::append(
        &wy_card,
        &field_toggle(
            "ast-voice-led",
            "Voice-reactive ring animations",
            led_classic,
        ),
    );
    dom::append(
        &wy_card,
        &field_toggle(
            "ast-voice-vad",
            "Local VAD Gate (reduce LAN traffic)",
            cfg.wyoming_local_vad,
        ),
    );
    let vad_note = dom::el(
        "div",
        "text-muted text-sm",
        Some(
            "When disabled, microphone audio streams continuously over your LAN while Home \
             Assistant is armed for wake-word detection.",
        ),
    );
    dom::set_style(&vad_note, "margin", "2px 0 10px 0");
    dom::append(&wy_card, &vad_note);

    dom::append(
        &wy_card,
        &TextField::create(
            "ast-voice-allowed-ip",
            "Allowed Home Assistant IP",
            cfg.voice_allowed_ip.as_deref().unwrap_or(""),
            "192.168.1.50",
        ),
    );

    // ── ESPHome-specific settings & Noise PSK controls ──
    let esp_section = dom::create_div();
    esp_section.set_id("ast-esphome-section");
    dom::set_style(&esp_section, "margin-top", "10px");
    dom::set_style(
        &esp_section,
        "display",
        if initial_proto == "wyoming" {
            "none"
        } else {
            ""
        },
    );
    dom::append(
        &esp_section,
        &TextField::create(
            "ast-esphome-port",
            "ESPHome Listen Port",
            &cfg.esphome_port.to_string(),
            "6053",
        ),
    );

    let key_box = dom::create_div();
    dom::set_style(&key_box, "margin-top", "10px");
    dom::set_style(&key_box, "padding", "10px");
    dom::set_style(&key_box, "border-radius", "6px");
    dom::set_style(&key_box, "background", "var(--surface)");
    dom::set_style(&key_box, "border", "1px solid var(--border)");

    let key_heading = dom::el("div", "text-sm", Some("Noise Encryption Key"));
    dom::set_style(&key_heading, "font-weight", "600");
    dom::append(&key_box, &key_heading);

    let key_status = dom::el(
        "div",
        "text-muted text-sm",
        Some(&format_key_status(
            cfg.esphome_has_key,
            &cfg.esphome_key_fingerprint,
        )),
    );
    key_status.set_id("ast-esphome-key-status");
    dom::set_style(&key_status, "margin", "4px 0 8px 0");
    dom::append(&key_box, &key_status);

    let gen_btn = dom::el("button", "btn w-full", Some("Generate New Key"));
    dom::set_attr(&gen_btn, "type", "button");
    dom::on_click(&gen_btn, generate_esphome_key);
    dom::append(&key_box, &gen_btn);

    let once_wrap = dom::create_div();
    once_wrap.set_id("ast-esphome-key-once-wrap");
    dom::set_style(&once_wrap, "display", "none");
    dom::set_style(&once_wrap, "margin-top", "8px");

    let once_note = dom::el(
        "div",
        "text-muted text-sm",
        Some("Shown once — copy this key into Home Assistant before leaving this page."),
    );
    dom::set_style(&once_note, "margin-bottom", "4px");
    dom::append(&once_wrap, &once_note);

    let once_row = dom::create_div();
    dom::set_class(&once_row, "flex gap-8");
    let once_input = dom::create_el("input");
    once_input.set_id("ast-esphome-key-once");
    dom::set_class(&once_input, "input");
    dom::set_attr(&once_input, "type", "text");
    dom::set_attr(&once_input, "readonly", "");
    dom::set_attr(&once_input, "autocomplete", "off");
    dom::set_style(&once_input, "flex", "1");
    dom::set_style(&once_input, "font-family", "monospace");
    dom::append(&once_row, &once_input);

    let select_btn = dom::el("button", "btn", Some("Select"));
    dom::set_attr(&select_btn, "type", "button");
    dom::on_click(&select_btn, select_generated_key);
    dom::append(&once_row, &select_btn);
    dom::append(&once_wrap, &once_row);
    dom::append(&key_box, &once_wrap);

    let custom_wrap = dom::create_div();
    dom::set_style(&custom_wrap, "margin-top", "10px");
    dom::append(
        &custom_wrap,
        &TextField::password(
            "ast-esphome-key-custom",
            "Or paste custom base64 key (32 bytes)",
            "",
            "",
        ),
    );
    let set_custom_btn = dom::el("button", "btn w-full mt-8", Some("Set Custom Key"));
    dom::set_attr(&set_custom_btn, "type", "button");
    dom::on_click(&set_custom_btn, set_custom_esphome_key);
    dom::append(&custom_wrap, &set_custom_btn);
    dom::append(&key_box, &custom_wrap);

    dom::append(&esp_section, &key_box);
    dom::append(&wy_card, &esp_section);

    // ── Wyoming-specific settings ──
    let wyoming_section = dom::create_div();
    wyoming_section.set_id("ast-wyoming-section");
    dom::set_style(&wyoming_section, "margin-top", "10px");
    dom::set_style(
        &wyoming_section,
        "display",
        if initial_proto == "wyoming" {
            ""
        } else {
            "none"
        },
    );
    dom::append(
        &wyoming_section,
        &TextField::create(
            "ast-wy-port",
            "Wyoming Listen Port",
            &cfg.wyoming_port.map(|p| p.to_string()).unwrap_or_default(),
            "10700",
        ),
    );
    let wy_note = dom::el(
        "div",
        "text-muted text-sm",
        Some(
            "Allowed Home Assistant IP is required for Wyoming; port 10700 stays closed until \
             an IPv4 address is configured.",
        ),
    );
    dom::set_style(&wy_note, "margin-top", "4px");
    dom::append(&wyoming_section, &wy_note);
    dom::append(&wy_card, &wyoming_section);

    let wy_actions = dom::create_div();
    dom::set_class(&wy_actions, "flex gap-8 mt-12");

    let wy_ptt = dom::el("button", "btn", Some("Push to Talk"));
    dom::set_style(&wy_ptt, "flex", "1");
    dom::on_click(&wy_ptt, || {
        crate::ws::send_msg(&ClientMsg::VoiceTrigger);
        crate::components::toast::info("Listening...");
    });
    dom::append(&wy_actions, &wy_ptt);

    let wy_save = dom::el("button", "btn btn-primary", Some("Save"));
    dom::set_style(&wy_save, "flex", "1");
    dom::on_click(&wy_save, save_assistant_config);
    dom::append(&wy_actions, &wy_save);

    dom::append(&wy_card, &wy_actions);
    dom::append(container, &wy_card);

    // ── Home Assistant (MQTT) card ──
    let ha_card = dom::create_div();
    dom::set_class(&ha_card, "card");
    let ha_title = dom::el("div", "card-title", Some("Home Assistant (MQTT)"));
    dom::append(&ha_card, &ha_title);

    let ha_desc = dom::el(
        "div",
        "text-muted text-sm",
        Some("Connect to Home Assistant via MQTT for device control and automation."),
    );
    dom::set_style(&ha_desc, "margin-bottom", "12px");
    dom::append(&ha_card, &ha_desc);

    dom::append(
        &ha_card,
        &field_toggle("ast-ha-en", "Enabled", cfg.homeassistant_enabled),
    );
    dom::append(
        &ha_card,
        &TextField::create(
            "ast-mqtt-host",
            "MQTT Host",
            cfg.mqtt_host.as_deref().unwrap_or(""),
            "homeassistant.local",
        ),
    );
    dom::append(
        &ha_card,
        &TextField::create(
            "ast-mqtt-port",
            "MQTT Port",
            &cfg.mqtt_port.map(|p| p.to_string()).unwrap_or_default(),
            "1883",
        ),
    );
    dom::append(
        &ha_card,
        &TextField::create(
            "ast-mqtt-user",
            "Username",
            cfg.mqtt_user.as_deref().unwrap_or(""),
            "",
        ),
    );
    dom::append(
        &ha_card,
        &TextField::password(
            "ast-mqtt-pass",
            "Password",
            cfg.mqtt_password.as_deref().unwrap_or(""),
            "",
        ),
    );

    let ha_save = dom::el("button", "btn btn-primary w-full mt-12", Some("Save"));
    dom::on_click(&ha_save, save_assistant_config);
    dom::append(&ha_card, &ha_save);

    dom::append(container, &ha_card);

    update();
}

pub fn update() {
    crate::state::with(|s| {
        let cfg = s.config.clone().unwrap_or_default();
        if let Some(el) = dom::get_el("ast-wy-status") {
            dom::set_text(&el, &format_voice_status(s.voice_status.as_ref(), &cfg));
        }
        if let Some(ref cfg) = s.config {
            set_checkbox("ast-ss-en", cfg.sendspin_enabled);
            set_checkbox("ast-ss-unpaired", cfg.sendspin_unpaired_access);
            populate_field("ast-ss-port", &cfg.sendspin_port.to_string());
            populate_if_unfocused("ast-ss-delay", &cfg.sendspin_output_delay_ms.to_string());

            let proto = normalized_proto(&cfg.voice_protocol);
            populate_protocol_control(proto);
            set_checkbox("ast-voice-en", cfg.voice_enabled);
            let led_classic =
                cfg.wyoming_led_style == "classic" || cfg.wyoming_led_style == "cortana";
            set_checkbox("ast-voice-led", led_classic);
            set_checkbox("ast-voice-vad", cfg.wyoming_local_vad);
            populate_field(
                "ast-voice-allowed-ip",
                cfg.voice_allowed_ip.as_deref().unwrap_or(""),
            );
            populate_field("ast-esphome-port", &cfg.esphome_port.to_string());
            populate_field(
                "ast-wy-port",
                &cfg.wyoming_port.map(|p| p.to_string()).unwrap_or_default(),
            );

            if let Some(el) = dom::get_el("ast-esphome-key-status") {
                dom::set_text(
                    &el,
                    &format_key_status(cfg.esphome_has_key, &cfg.esphome_key_fingerprint),
                );
            }

            populate_field("ast-mqtt-host", cfg.mqtt_host.as_deref().unwrap_or(""));
            populate_field(
                "ast-mqtt-port",
                &cfg.mqtt_port.map(|p| p.to_string()).unwrap_or_default(),
            );
            populate_field("ast-mqtt-user", cfg.mqtt_user.as_deref().unwrap_or(""));
            populate_field("ast-mqtt-pass", cfg.mqtt_password.as_deref().unwrap_or(""));
            set_checkbox("ast-ha-en", cfg.homeassistant_enabled);
        }

        if let Some(el) = dom::get_el("ast-ss-status") {
            let port = s.config.as_ref().map(|c| c.sendspin_port).unwrap_or(8928);
            let enabled = s
                .config
                .as_ref()
                .map(|c| c.sendspin_enabled)
                .unwrap_or(false);
            let text = match s.sendspin_status.as_ref() {
                Some(st) if !st.enabled => "Status: Disabled".to_string(),
                Some(st) if st.connected => {
                    let srv = if st.server_name.is_empty() {
                        "Music Assistant"
                    } else {
                        st.server_name.as_str()
                    };
                    let state = if st.is_playing {
                        "Playing"
                    } else if st.clock_synced {
                        "Connected \u{00B7} Clock synced"
                    } else {
                        "Connected"
                    };
                    format!("Status: {} ({})", srv, state)
                }
                _ if !enabled => "Status: Disabled".to_string(),
                _ => format!("Status: Listening on port {} (waiting for server)", port),
            };
            dom::set_text(&el, &text);
        }
    });
}

fn normalized_proto(raw: &str) -> &'static str {
    if raw.eq_ignore_ascii_case("wyoming") {
        "wyoming"
    } else {
        "esphome"
    }
}

fn set_protocol_sections(proto: &str) {
    let is_wyoming = proto == "wyoming";
    if let Some(el) = dom::get_el("ast-esphome-section") {
        dom::set_style(&el, "display", if is_wyoming { "none" } else { "" });
    }
    if let Some(el) = dom::get_el("ast-wyoming-section") {
        dom::set_style(&el, "display", if is_wyoming { "" } else { "none" });
    }
}

fn populate_protocol_control(proto: &str) {
    let Some(parent) = dom::get_el("ast-voice-proto") else {
        return;
    };
    if parent.get_attribute("data-populated").is_some() {
        return;
    }
    for (val, active) in [
        ("esphome", proto != "wyoming"),
        ("wyoming", proto == "wyoming"),
    ] {
        let id = format!("ast-voice-proto-{val}");
        if let Some(btn) = dom::get_el(&id) {
            dom::set_class(&btn, if active { "seg-btn active" } else { "seg-btn" });
            dom::set_attr(&btn, "aria-checked", if active { "true" } else { "false" });
            dom::set_attr(&btn, "tabindex", if active { "0" } else { "-1" });
        }
    }
    set_protocol_sections(proto);
    dom::set_attr(&parent, "data-populated", "1");
}

fn active_voice_protocol() -> &'static str {
    if dom::get_el("ast-voice-proto-wyoming").is_some_and(|el| el.class_name().contains("active")) {
        "wyoming"
    } else {
        "esphome"
    }
}

fn format_key_status(has_key: bool, fp: &str) -> String {
    if has_key {
        if fp.is_empty() {
            "Key configured (stored owner-only at /lsync/encore/esphome_key)".to_string()
        } else {
            format!("Key configured · Fingerprint: {fp}")
        }
    } else {
        "No key configured — port 6053 stays closed until a key is generated or set.".to_string()
    }
}

fn format_voice_status(
    status: Option<&encore_common::protocol::VoiceStatus>,
    cfg: &encore_common::protocol::EncoreConfig,
) -> String {
    let Some(st) = status else {
        if !cfg.voice_enabled {
            return "Disabled".to_string();
        }
        let label = if normalized_proto(&cfg.voice_protocol) == "wyoming" {
            format!("Wyoming · Port {}", cfg.wyoming_port.unwrap_or(10700))
        } else {
            format!("ESPHome · Port {}", cfg.esphome_port)
        };
        return format!("{label} — initializing");
    };

    let proto_label = if normalized_proto(&st.protocol) == "wyoming" {
        "Wyoming"
    } else {
        "ESPHome"
    };
    if !st.enabled {
        return format!("{proto_label} · Disabled");
    }
    if !st.connected {
        let detail = if st.status_detail.is_empty() {
            "Waiting for Home Assistant"
        } else {
            st.status_detail.as_str()
        };
        return format!("{proto_label} · Port {} · {detail}", st.port);
    }

    let phase = match st.state.as_str() {
        "listening" => "Listening",
        "thinking" => "Thinking...",
        "speaking" => "Speaking",
        "timer" => "Timer Alert",
        "error" => "Voice Error",
        _ => "Connected (Ready)",
    };

    let mut line = format!("{proto_label} · {phase} · Port {}", st.port);
    if !st.wake_word.is_empty() && st.state == "listening" {
        line.push_str(&format!(" · Wake: {}", st.wake_word));
    }
    if !st.last_transcript.is_empty() {
        line.push_str(&format!(" · Last: \"{}\"", st.last_transcript));
    }
    line
}

fn select_generated_key() {
    if let Some(el) = dom::get_el("ast-esphome-key-once") {
        if let Some(input) = el.dyn_ref::<web_sys::HtmlInputElement>() {
            let _ = input.focus();
            input.select();
            crate::components::toast::info("Key selected — press Ctrl+C / Cmd+C to copy");
        }
    }
}

fn generate_esphome_key() {
    wasm_bindgen_futures::spawn_local(async move {
        let url = format!("{}/api/esphome/key/generate", dom::api_origin());
        let opts = web_sys::RequestInit::new();
        opts.set_method("POST");
        let Ok(req) = web_sys::Request::new_with_str_and_init(&url, &opts) else {
            crate::components::toast::error("Failed to build request");
            return;
        };
        let Ok(resp_val) = JsFuture::from(dom::window().fetch_with_request(&req)).await else {
            crate::components::toast::error("Network error generating key");
            return;
        };
        let Ok(resp) = resp_val.dyn_into::<web_sys::Response>() else {
            crate::components::toast::error("Invalid response");
            return;
        };
        let Ok(text_promise) = resp.text() else {
            crate::components::toast::error("Failed reading response");
            return;
        };
        let Ok(text_val) = JsFuture::from(text_promise).await else {
            crate::components::toast::error("Failed decoding response");
            return;
        };
        let text = text_val.as_string().unwrap_or_default();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        if !resp.ok() {
            let msg = parsed
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Failed to generate key");
            crate::components::toast::error(msg);
            return;
        }
        let key = parsed.get("key").and_then(|v| v.as_str()).unwrap_or("");
        let fp = parsed
            .get("fingerprint")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Some(el) = dom::get_el("ast-esphome-key-once") {
            if let Some(input) = el.dyn_ref::<web_sys::HtmlInputElement>() {
                input.set_value(key);
            }
        }
        if let Some(wrap) = dom::get_el("ast-esphome-key-once-wrap") {
            dom::set_style(&wrap, "display", "");
        }
        if let Some(el) = dom::get_el("ast-esphome-key-status") {
            dom::set_text(&el, &format_key_status(true, fp));
        }
        crate::components::toast::success("New Noise key generated — copy it now");
    });
}

fn set_custom_esphome_key() {
    let custom = get_input_value("ast-esphome-key-custom").trim().to_string();
    if custom.is_empty() {
        crate::components::toast::error("Paste a base64 32-byte key first");
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        let url = format!("{}/api/esphome/key", dom::api_origin());
        let opts = web_sys::RequestInit::new();
        opts.set_method("POST");
        let body = serde_json::json!({ "key": custom });
        opts.set_body(&JsValue::from_str(&body.to_string()));
        let Ok(headers) = web_sys::Headers::new() else {
            crate::components::toast::error("Failed to create headers");
            return;
        };
        let _ = headers.set("Content-Type", "application/json");
        opts.set_headers(&headers);
        let Ok(req) = web_sys::Request::new_with_str_and_init(&url, &opts) else {
            crate::components::toast::error("Failed to build request");
            return;
        };
        let Ok(resp_val) = JsFuture::from(dom::window().fetch_with_request(&req)).await else {
            crate::components::toast::error("Network error saving key");
            return;
        };
        let Ok(resp) = resp_val.dyn_into::<web_sys::Response>() else {
            crate::components::toast::error("Invalid response");
            return;
        };
        let Ok(text_promise) = resp.text() else {
            crate::components::toast::error("Failed reading response");
            return;
        };
        let Ok(text_val) = JsFuture::from(text_promise).await else {
            crate::components::toast::error("Failed decoding response");
            return;
        };
        let text = text_val.as_string().unwrap_or_default();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        if !resp.ok() {
            let msg = parsed
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Invalid encryption key");
            crate::components::toast::error(msg);
            return;
        }
        let fp = parsed
            .get("fingerprint")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Some(el) = dom::get_el("ast-esphome-key-custom") {
            if let Some(input) = el.dyn_ref::<web_sys::HtmlInputElement>() {
                input.set_value("");
            }
        }
        if let Some(wrap) = dom::get_el("ast-esphome-key-once-wrap") {
            dom::set_style(&wrap, "display", "none");
        }
        if let Some(el) = dom::get_el("ast-esphome-key-status") {
            dom::set_text(&el, &format_key_status(true, fp));
        }
        crate::components::toast::success("Custom Noise key saved");
    });
}

fn field_toggle(id: &str, label: &str, checked: bool) -> web_sys::Element {
    let wrap = dom::create_div();
    dom::set_class(&wrap, "toggle-wrap");
    let lbl = dom::el("span", "", Some(label));
    dom::append(&wrap, &lbl);
    let toggle = dom::create_el("label");
    dom::set_class(&toggle, "toggle");
    let input = dom::create_el("input");
    dom::set_attr(&input, "type", "checkbox");
    input.set_id(id);
    if checked {
        dom::set_attr(&input, "checked", "");
    }
    let track = dom::create_div();
    dom::set_class(&track, "toggle-track");
    let thumb = dom::create_div();
    dom::set_class(&thumb, "toggle-thumb");
    dom::append(&toggle, &input);
    dom::append(&toggle, &track);
    dom::append(&toggle, &thumb);
    dom::append(&wrap, &toggle);
    wrap
}

fn get_input_value(id: &str) -> String {
    dom::get_el(id)
        .and_then(|el| el.dyn_ref::<web_sys::HtmlInputElement>().map(|i| i.value()))
        .unwrap_or_default()
}

fn get_checkbox(id: &str) -> bool {
    dom::get_el(id)
        .and_then(|el| {
            el.dyn_ref::<web_sys::HtmlInputElement>()
                .map(|i| i.checked())
        })
        .unwrap_or(false)
}

fn opt_input(id: &str) -> Option<String> {
    let v = get_input_value(id);
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

fn populate_field(id: &str, value: &str) {
    if let Some(el) = dom::get_el(id) {
        if let Some(input) = el.dyn_ref::<web_sys::HtmlInputElement>() {
            if input.get_attribute("data-populated").is_none() {
                input.set_value(value);
                dom::set_attr(&el, "data-populated", "1");
            }
        }
    }
}

fn populate_if_unfocused(id: &str, value: &str) {
    if let Some(el) = dom::get_el(id) {
        let is_focused = dom::document()
            .active_element()
            .is_some_and(|active| active.id() == id);
        if !is_focused {
            if let Some(input) = el.dyn_ref::<web_sys::HtmlInputElement>() {
                if input.value() != value {
                    input.set_value(value);
                }
                dom::set_attr(&el, "data-populated", "1");
            }
        }
    }
}

fn set_checkbox(id: &str, checked: bool) {
    if let Some(el) = dom::get_el(id) {
        if let Some(input) = el.dyn_ref::<web_sys::HtmlInputElement>() {
            if input.get_attribute("data-populated").is_none() {
                input.set_checked(checked);
                dom::set_attr(&el, "data-populated", "1");
            }
        }
    }
}

fn save_assistant_config() {
    let config = crate::state::with(|s| {
        let mut cfg = s.config.clone().unwrap_or_default();
        cfg.sendspin_enabled = get_checkbox("ast-ss-en");
        cfg.sendspin_unpaired_access = get_checkbox("ast-ss-unpaired");
        cfg.sendspin_port = get_input_value("ast-ss-port")
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .unwrap_or(8928);
        cfg.sendspin_output_delay_ms = get_input_value("ast-ss-delay")
            .parse::<u16>()
            .unwrap_or(0)
            .min(5000);

        let proto = active_voice_protocol();
        let enabled = get_checkbox("ast-voice-en");
        cfg.voice_enabled = enabled;
        cfg.voice_protocol = proto.to_string();
        cfg.wyoming_enabled = enabled && proto == "wyoming";
        cfg.esphome_port = get_input_value("ast-esphome-port")
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .unwrap_or(6053);
        cfg.wyoming_port = get_input_value("ast-wy-port")
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0);
        cfg.voice_allowed_ip = Some(get_input_value("ast-voice-allowed-ip").trim().to_string());
        cfg.wyoming_led_style = if get_checkbox("ast-voice-led") {
            "classic".into()
        } else {
            "stock".into()
        };
        cfg.wyoming_local_vad = get_checkbox("ast-voice-vad");

        cfg.homeassistant_enabled = get_checkbox("ast-ha-en");
        cfg.mqtt_host = opt_input("ast-mqtt-host");
        cfg.mqtt_port = get_input_value("ast-mqtt-port").parse().ok();
        cfg.mqtt_user = opt_input("ast-mqtt-user");
        cfg.mqtt_password = opt_input("ast-mqtt-pass");
        cfg
    });
    crate::ws::send_msg(&ClientMsg::SaveConfig(Box::new(config)));
    crate::components::toast::success("Integration settings saved");
}
