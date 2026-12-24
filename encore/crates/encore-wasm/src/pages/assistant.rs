//! Home Assistant, the last part of the Services page.

use crate::components::TextField;
use crate::dom;
use encore_common::protocol::ClientMsg;
use wasm_bindgen::JsCast;

pub fn render(container: &web_sys::Element) {
    // Request latest config
    crate::ws::send_msg(&ClientMsg::RequestConfig);

    let cfg = crate::state::with(|s| s.config.clone().unwrap_or_default());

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

    let note = dom::el("p", "service-restart", None);
    let text = "Changes here take effect once the speaker has been restarted. ";
    dom::append(&note, &dom::el("span", "", Some(text)));
    let link = dom::el("a", "", Some("Restart it"));
    dom::set_attr(&link, "href", "#settings/system/reboot");
    dom::append(&note, &link);
    dom::append(&ha_card, &note);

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
}

pub fn update() {
    crate::state::with(|s| {
        if let Some(ref cfg) = s.config {
            populate_field("ast-mqtt-host", cfg.mqtt_host.as_deref().unwrap_or(""));
            populate_field(
                "ast-mqtt-port",
                &cfg.mqtt_port.map(|p| p.to_string()).unwrap_or_default(),
            );
            populate_field("ast-mqtt-user", cfg.mqtt_user.as_deref().unwrap_or(""));
            populate_field("ast-mqtt-pass", cfg.mqtt_password.as_deref().unwrap_or(""));
            set_checkbox("ast-ha-en", cfg.homeassistant_enabled);
        }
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
    let saved = crate::saving::change(|cfg| {
        cfg.homeassistant_enabled = get_checkbox("ast-ha-en");
        cfg.mqtt_host = opt_input("ast-mqtt-host");
        cfg.mqtt_port = get_input_value("ast-mqtt-port").parse().ok();
        cfg.mqtt_user = opt_input("ast-mqtt-user");
        cfg.mqtt_password = opt_input("ast-mqtt-pass");
    });
    if saved {
        crate::components::toast::success("Saved. Restart the speaker for this to take effect");
    }
}
