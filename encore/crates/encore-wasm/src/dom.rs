//! DOM builder helpers — ergonomic wrappers around web-sys.

use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{Document, Element, HtmlCanvasElement, HtmlElement, HtmlInputElement};

pub fn window() -> web_sys::Window {
    web_sys::window().expect("no window")
}

pub fn document() -> Document {
    window().document().expect("no document")
}

pub fn body() -> HtmlElement {
    document().body().expect("no body")
}

pub fn get_el(id: &str) -> Option<Element> {
    document().get_element_by_id(id)
}

pub fn create_el(tag: &str) -> Element {
    document().create_element(tag).unwrap()
}

pub fn create_div() -> Element {
    create_el("div")
}

pub fn set_text(el: &Element, text: &str) {
    el.set_text_content(Some(text));
}

pub fn set_attr(el: &Element, name: &str, val: &str) {
    el.set_attribute(name, val).unwrap();
}

pub fn add_class(el: &Element, cls: &str) {
    let cur = el.class_name();
    if cur.is_empty() {
        el.set_class_name(cls);
    } else if !cur.split_whitespace().any(|c| c == cls) {
        el.set_class_name(&format!("{} {}", cur, cls));
    }
}

pub fn remove_class(el: &Element, cls: &str) {
    let cur = el.class_name();
    let new: Vec<&str> = cur.split_whitespace().filter(|c| *c != cls).collect();
    el.set_class_name(&new.join(" "));
}

pub fn set_class(el: &Element, cls: &str) {
    el.set_class_name(cls);
}

pub fn append(parent: &Element, child: &Element) {
    parent.append_child(child).unwrap();
}

pub fn clear(el: &Element) {
    el.set_inner_html("");
}

pub fn on_click<F>(el: &Element, f: F)
where
    F: FnMut() + 'static,
{
    let mut f = f;
    let cb = Closure::wrap(Box::new(move |_: web_sys::MouseEvent| {
        f();
    }) as Box<dyn FnMut(_)>);
    el.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())
        .unwrap();
    cb.forget();
}

/// Bind a keydown handler (for roving-tabindex / arrow-key controls on
/// role=slider and role=radio overlays).
pub fn on_keydown<F>(el: &Element, f: F)
where
    F: FnMut(web_sys::KeyboardEvent) + 'static,
{
    let mut f = f;
    let cb = Closure::wrap(Box::new(move |e: web_sys::KeyboardEvent| {
        f(e);
    }) as Box<dyn FnMut(_)>);
    el.add_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref())
        .unwrap();
    cb.forget();
}

/// Calls `f` with the new value once a field or slider is let go, or a choice made.
pub fn on_change(el: &Element, f: impl Fn(String) + 'static) {
    listen(el, "change", move |e| {
        let target = e.target().map(wasm_bindgen::JsValue::from);
        let value = target.and_then(|t| js_sys::Reflect::get(&t, &"value".into()).ok());
        if let Some(value) = value.and_then(|v| v.as_string()) {
            f(value);
        }
    });
}

/// Calls `f` when a form is sent, by button or by Enter, instead of loading a new page.
pub fn on_submit(el: &Element, f: impl Fn() + 'static) {
    listen(el, "submit", move |e| {
        e.prevent_default();
        f();
    });
}

/// Calls `f` when a picture can't be loaded.
pub fn on_error(el: &Element, f: impl Fn() + 'static) {
    listen(el, "error", move |_| f());
}

fn listen(el: &Element, event: &str, f: impl Fn(web_sys::Event) + 'static) {
    let cb = Closure::<dyn FnMut(_)>::new(f);
    el.add_event_listener_with_callback(event, cb.as_ref().unchecked_ref())
        .ok();
    cb.forget();
}

pub fn on_input<F>(el: &Element, f: F)
where
    F: FnMut(String) + 'static,
{
    let mut f = f;
    let cb = Closure::wrap(Box::new(move |e: web_sys::InputEvent| {
        if let Some(target) = e.target() {
            if let Some(input) = target.dyn_ref::<HtmlInputElement>() {
                f(input.value());
            }
        }
    }) as Box<dyn FnMut(_)>);
    el.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())
        .unwrap();
    cb.forget();
}

// Toggle helpers
pub fn toggle_set(el: &Element, is_on: bool) {
    if let Some(input) = el.dyn_ref::<HtmlInputElement>() {
        input.set_checked(is_on);
    }
}

pub fn canvas(width: u32, height: u32) -> (HtmlCanvasElement, web_sys::CanvasRenderingContext2d) {
    let el = document().create_element("canvas").unwrap();
    let canvas: HtmlCanvasElement = el.unchecked_into();
    canvas.set_width(width);
    canvas.set_height(height);
    let ctx = canvas
        .get_context("2d")
        .unwrap()
        .unwrap()
        .unchecked_into::<web_sys::CanvasRenderingContext2d>();
    (canvas, ctx)
}

/// A link that opens beside the dashboard. Without a page to lead to it is only text, see
/// [`set_link`].
pub fn link(class: &str, text: &str, to: &str) -> Element {
    let a = el("a", class, Some(text));
    set_attr(&a, "target", "_blank");
    set_attr(&a, "rel", "noopener noreferrer");
    set_link(&a, to);
    a
}

/// Addresses can come from a speaker, so nothing but pages on the web is accepted.
pub fn set_link(a: &Element, to: &str) {
    if to.starts_with("https://") {
        set_attr(a, "href", to);
    } else {
        let _ = a.remove_attribute("href");
    }
}

pub fn show(id: &str, on: bool) {
    if let Some(el) = get_el(id) {
        set_style(&el, "display", if on { "" } else { "none" });
    }
}

pub fn enable(id: &str, on: bool) {
    if let Some(el) = get_el(id) {
        if on {
            let _ = el.remove_attribute("disabled");
        } else {
            set_attr(&el, "disabled", "");
        }
    }
}

/// Moves a slider or fills in a field.
pub fn set_value(id: &str, value: &str) {
    if let Some(input) = get_el(id).and_then(|e| e.dyn_into::<HtmlInputElement>().ok()) {
        input.set_value(value);
    }
}

/// What is in a field.
pub fn value(id: &str) -> Option<String> {
    let input = get_el(id)?.dyn_into::<HtmlInputElement>().ok()?;
    Some(input.value())
}

/// Writes only what is different, or screen readers would read it out again.
pub fn set_text_of(id: &str, text: &str) {
    if let Some(el) = get_el(id) {
        if el.text_content().as_deref() != Some(text) {
            set_text(&el, text);
        }
    }
}

/// Opens a page of the dashboard, such as "settings/services".
pub fn go_to(place: &str) {
    window().location().set_hash(place).ok();
}

/// The time of day in milliseconds.
pub fn time_of_day() -> f64 {
    js_sys::Date::now()
}

/// Create a styled element with class and optional text
pub fn el(tag: &str, class: &str, text: Option<&str>) -> Element {
    let e = create_el(tag);
    if !class.is_empty() {
        e.set_class_name(class);
    }
    if let Some(t) = text {
        e.set_text_content(Some(t));
    }
    e
}

/// A small "?" help marker with a native hover/long-press tooltip. Append it
/// inside a label to explain jargon without cluttering the layout.
pub fn hint(tooltip: &str) -> Element {
    let e = el("span", "hint", Some("?"));
    set_attr(&e, "title", tooltip);
    set_attr(&e, "aria-label", tooltip);
    e
}

/// Set a CSS style property on an element
pub fn set_style(el: &Element, prop: &str, val: &str) {
    if let Some(html_el) = el.dyn_ref::<HtmlElement>() {
        html_el.style().set_property(prop, val).ok();
    }
}

/// Set interval helper, returns interval ID
pub fn set_interval<F>(f: F, ms: i32) -> i32
where
    F: FnMut() + 'static,
{
    let cb = Closure::wrap(Box::new(f) as Box<dyn FnMut()>);
    let id = window()
        .set_interval_with_callback_and_timeout_and_arguments_0(cb.as_ref().unchecked_ref(), ms)
        .unwrap();
    cb.forget();
    id
}

/// Set timeout helper
pub fn set_timeout<F>(f: F, ms: i32)
where
    F: FnOnce() + 'static,
{
    let cb = Closure::once(f);
    window()
        .set_timeout_with_callback_and_timeout_and_arguments_0(cb.as_ref().unchecked_ref(), ms)
        .unwrap();
    cb.forget();
}

// ── Standalone app support ──

/// Get the API origin for the speaker.
///
/// In standalone mode (Tauri app), reads the saved speaker host from localStorage.
/// When served directly from the device, returns `window.location.origin`.
pub fn api_origin() -> String {
    if let Some(host) = get_local("encore_speaker_host") {
        if host.starts_with("http://") || host.starts_with("https://") {
            return host;
        }
        return format!("https://{}", host);
    }
    window().location().origin().unwrap_or_default()
}

/// Check if running as a standalone app (not served from the speaker).
pub fn is_standalone() -> bool {
    has_tauri() || get_local("encore_speaker_host").is_some()
}

/// Check if the Tauri runtime is available.
pub fn has_tauri() -> bool {
    let w = window();
    let w_ref: &wasm_bindgen::JsValue = w.as_ref();
    if let Ok(tauri) = js_sys::Reflect::get(w_ref, &"__TAURI__".into()) {
        !tauri.is_undefined() && !tauri.is_null()
    } else {
        false
    }
}

/// Invoke a Tauri command by name. Returns the result, or None on error.
pub async fn tauri_invoke(cmd: &str) -> Option<wasm_bindgen::JsValue> {
    let code = format!("window.__TAURI__.core.invoke('{}')", cmd);
    let promise: js_sys::Promise = js_sys::eval(&code).ok()?.dyn_into().ok()?;
    wasm_bindgen_futures::JsFuture::from(promise).await.ok()
}

/// Discover speakers via Tauri mDNS backend. Returns (name, host_ip) pairs.
pub async fn tauri_discover_speakers() -> Vec<(String, String)> {
    let Some(result) = tauri_invoke("discover_speakers").await else {
        return Vec::new();
    };
    let Some(arr) = result.dyn_ref::<js_sys::Array>() else {
        return Vec::new();
    };
    let mut speakers = Vec::new();
    for i in 0..arr.length() {
        let item = arr.get(i);
        let name = js_sys::Reflect::get(&item, &"name".into())
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default();
        let host = js_sys::Reflect::get(&item, &"host".into())
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default();
        if !host.is_empty() {
            speakers.push((name, host));
        }
    }
    speakers
}

/// Check if running as a Tauri desktop app (not mobile, not browser).
/// Returns true when `window.__TAURI__` exists and the platform is not Android/iOS.
pub fn is_desktop_app() -> bool {
    // On mobile Tauri, __TAURI_INTERNALS__ exists but the user agent reveals the platform.
    // On desktop Tauri with withGlobalTauri:true, __TAURI__ is injected.
    is_standalone() && {
        let ua = window()
            .navigator()
            .user_agent()
            .unwrap_or_default()
            .to_lowercase();
        !ua.contains("android") && !ua.contains("iphone") && !ua.contains("ipad")
    }
}

/// Read a value from localStorage.
pub fn get_local(key: &str) -> Option<String> {
    let storage = window().local_storage().ok()??;
    storage.get_item(key).ok()?.filter(|v| !v.is_empty())
}

/// Write a value to localStorage.
pub fn set_local(key: &str, value: &str) {
    if let Ok(Some(storage)) = window().local_storage() {
        storage.set_item(key, value).ok();
    }
}

/// Remove a value from localStorage.
pub fn remove_local(key: &str) {
    if let Ok(Some(storage)) = window().local_storage() {
        storage.remove_item(key).ok();
    }
}
