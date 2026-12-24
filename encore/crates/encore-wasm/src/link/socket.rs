//! The live connection as the app offers it, in place of a `WebSocket`.

use crate::link::{from_js, invoke, tauri_core, to_js};
use encore_common::app_link::{LinkError, SocketEvent};
use js_sys::{Array, Function, Reflect};
use serde_json::json;
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

pub struct AppSocket {
    id: u32,
    queue: Rc<RefCell<Queue>>,
}

#[derive(Default)]
struct Queue {
    waiting: Vec<String>,
    is_sending: bool,
}

impl AppSocket {
    /// `chosen` means that the owner has just picked this speaker.
    pub async fn open(
        host: &str,
        chosen: bool,
        on_event: impl Fn(SocketEvent) + 'static,
    ) -> Result<Self, LinkError> {
        let args = to_js(&json!({ "host": host, "chosen": chosen }));
        let failed = |e: JsValue| LinkError::Unreachable {
            detail: format!("{e:?}"),
        };
        let events = channel(on_event).map_err(failed)?;
        Reflect::set(&args, &"events".into(), &events).map_err(failed)?;
        let id = invoke("speaker_open", &args).await?;
        Ok(Self {
            id: id.as_f64().unwrap_or_default() as u32,
            queue: Rc::default(),
        })
    }

    /// Sends a message after the ones before it. Commands may overtake each other, so there
    /// is only ever one under way, and it takes along everything that is waiting.
    pub fn send(&self, message: String) {
        let mut queue = self.queue.borrow_mut();
        queue.waiting.push(message);
        if queue.is_sending {
            return;
        }
        queue.is_sending = true;
        let (id, queue) = (self.id, self.queue.clone());
        spawn_local(async move {
            loop {
                let messages = std::mem::take(&mut queue.borrow_mut().waiting);
                if messages.is_empty() {
                    queue.borrow_mut().is_sending = false;
                    return;
                }
                let args = json!({ "id": id, "messages": messages });
                // If this fails the connection is gone, and its end is reported anyway.
                invoke("speaker_send", &to_js(&args)).await.ok();
            }
        });
    }

    pub fn close(self) {
        spawn_local(async move {
            let args = json!({ "id": self.id });
            invoke("speaker_close", &to_js(&args)).await.ok();
        });
    }
}

/// A Tauri channel, which hands over events in the order they were sent.
fn channel(on_event: impl Fn(SocketEvent) + 'static) -> Result<JsValue, JsValue> {
    let class: Function = Reflect::get(&tauri_core()?, &"Channel".into())?.dyn_into()?;
    let channel = Reflect::construct(&class, &Array::new())?;
    let handler = Closure::<dyn FnMut(JsValue)>::new(move |event: JsValue| {
        if let Some(event) = from_js(&event) {
            on_event(event);
        }
    });
    Reflect::set(&channel, &"onmessage".into(), handler.as_ref())?;
    // The channel belongs to the page from here on, one per connection.
    handler.forget();
    Ok(channel)
}
