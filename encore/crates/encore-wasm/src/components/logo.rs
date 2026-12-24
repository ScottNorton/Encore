//! What a service is called, as its logo if it has one.

use crate::dom;
use encore_common::service::Service;

/// The logo in the version for the current background, or the name in its place. Not every build
/// comes with the files, because some logos may not be passed on.
pub fn logo(service: &Service, icon_only: bool) -> web_sys::Element {
    if !service.has_logo {
        return dom::el("span", "service-name", Some(&service.name));
    }
    let class = if icon_only { "icon" } else { "full" };
    let wrap = dom::el("span", &format!("service-logo {class}"), None);
    for (theme, on_dark) in [("on-dark", true), ("on-light", false)] {
        let img = dom::el("img", theme, None);
        dom::set_attr(&img, "alt", &service.name);
        let (owner, name) = (wrap.clone(), service.name.clone());
        dom::on_error(&img, move || {
            dom::set_class(&owner, "service-name");
            dom::set_text(&owner, &name);
        });
        dom::set_attr(&img, "src", &Service::logo(&service.id, icon_only, on_dark));
        dom::append(&wrap, &img);
    }
    wrap
}
