//! Standard local file-location interface, explicitly enabled. Never displace
//! another owner or change the user's directory handler.
use super::{Desktop, Id, Mode, Request, argument, widgets::*};
use gtk::{gio, glib, prelude::*};
use sky_harbor::fs_ops::EntryId;
use std::{ffi::OsStr, os::unix::fs::MetadataExt, path::PathBuf, time::Duration};
const NAME: &str = "org.freedesktop.FileManager1";
const OBJECT: &str = "/org/freedesktop/FileManager1";
const SPEC: &str = r#"<node>
  <interface name="org.freedesktop.FileManager1">
    <method name="ShowFolders">
      <arg name="URIs" type="as" direction="in"/>
      <arg name="StartupId" type="s" direction="in"/>
    </method>
    <method name="ShowItems">
      <arg name="URIs" type="as" direction="in"/>
      <arg name="StartupId" type="s" direction="in"/>
    </method>
    <method name="ShowItemProperties">
      <arg name="URIs" type="as" direction="in"/>
      <arg name="StartupId" type="s" direction="in"/>
    </method>
  </interface>
</node>"#;

pub(super) struct Service {
    bus: gio::DBusConnection,
    registration: Option<gio::RegistrationId>,
    owner: Option<gio::OwnerId>,
}
impl Drop for Service {
    fn drop(&mut self) {
        if let Some(id) = self.owner.take() {
            gio::bus_unown_name(id)
        }
        if let Some(id) = self.registration.take() {
            let _ = self.bus.unregister_object(id);
        }
    }
}
fn request(method: &str, args: &glib::Variant) -> Option<Request> {
    if args.size() > 1024 * 1024 {
        return None;
    }
    let (uris, _startup) = args.get::<(Vec<String>, String)>()?;
    if uris.is_empty() || uris.len() > 512 {
        return None;
    }
    let mode = match method {
        "ShowItems" => Mode::Select,
        "ShowFolders" => Mode::Folders,
        "ShowItemProperties" => Mode::Properties,
        _ => return None,
    };
    let mut path_list = vec![];
    let mut invalid = 0;
    for uri in uris {
        if uri.starts_with("file://")
            && uri.len() <= 16384
            && let Some(path) = argument(OsStr::new(&uri), None)
            && path.is_absolute()
        {
            path_list.push(path);
        } else {
            invalid += 1
        }
    }
    if path_list.is_empty() {
        return None;
    }
    Some(Request {
        paths: path_list,
        mode,
        invalid,
        new_window: false,
    })
}
impl Desktop {
    pub(super) fn enable_service(&self) -> Result<(), ()> {
        if self.manager.borrow().is_some() {
            return Ok(());
        }
        let bus = self.app.dbus_connection().ok_or(())?;
        let iface = gio::DBusNodeInfo::for_xml(SPEC)
            .map_err(|_| ())?
            .lookup_interface(NAME)
            .ok_or(())?;
        let weak = self.weak.clone();
        let registration = bus
            .register_object(OBJECT, &iface)
            .method_call(move |_, _, _, _, name, args, invocation| {
                let Some(d) = weak.upgrade() else {
                    invocation.return_dbus_error(
                        "org.freedesktop.DBus.Error.Disconnected",
                        "Application is closing",
                    );
                    return;
                };
                let Some(req) = request(name, &args) else {
                    invocation.return_dbus_error(
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        "Expected local file URIs",
                    );
                    return;
                };
                if d.requests.borrow().len() >= 64 {
                    invocation.return_dbus_error(
                        "org.freedesktop.DBus.Error.LimitsExceeded",
                        "Too many pending requests",
                    );
                    return;
                }
                d.enqueue(req);
                invocation.return_value(None);
            })
            .build()
            .map_err(|_| ())?;
        let weak = self.weak.clone();
        let owner = gio::bus_own_name_on_connection(
            &bus,
            NAME,
            gio::BusNameOwnerFlags::DO_NOT_QUEUE,
            |_, _| {},
            move |_, _| {
                if let Some(d) = weak.upgrade() {
                    d.activation.take();
                    d.alert_active("定位接口已有其他程序使用，未更改系统设置");
                    let weak = d.weak.clone();
                    glib::idle_add_local_once(move || {
                        if let Some(d) = weak.upgrade() {
                            d.manager.take();
                        }
                    });
                }
            },
        );
        self.manager.replace(Some(Service {
            bus,
            registration: Some(registration),
            owner: Some(owner),
        }));
        if self.windows.borrow().is_empty() {
            self.activation.replace(Some(self.app.hold()));
            let weak = self.weak.clone();
            glib::timeout_add_local_once(Duration::from_secs(10), move || {
                if let Some(d) = weak.upgrade() {
                    d.activation.take();
                }
            });
        }
        Ok(())
    }
    pub(super) fn properties(&self, id: Id, items: Vec<(PathBuf, EntryId)>) {
        self.worker(
            move || {
                let mut info = String::new();
                use std::fmt::Write as _;
                for (p, expected) in items {
                    let _ = writeln!(info, "{}", printable(&p));
                    if let Ok(m) = expected.metadata(&p) {
                        let kind = if m.is_dir() {
                            "文件夹"
                        } else if m.is_symlink() {
                            "符号链接"
                        } else if m.is_file() {
                            "文件"
                        } else {
                            "特殊项目"
                        };
                        let _ = writeln!(
                            info,
                            "{kind}    {}    权限 {:04o}",
                            bytes(m.len()),
                            m.mode() & 0o7777
                        );
                        if let Some(time) = chrono::DateTime::from_timestamp(m.mtime(), 0) {
                            let _ = writeln!(
                                info,
                                "修改于 {}\n",
                                time.with_timezone(&chrono::Local)
                                    .format("%Y-%m-%d %H:%M:%S")
                            );
                        }
                    } else {
                        info.push_str("项目已变化或无法读取属性，请刷新后重新选择\n\n")
                    }
                }
                info
            },
            move |d, text| {
                if let Some(w) = d.ui(id) {
                    let body = column(6);
                    body.add_css_class("form");
                    body.append(&label("属性", "subhead"));
                    let l = label(text.trim_end(), "");
                    l.set_selectable(true);
                    l.set_wrap(true);
                    l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
                    l.set_max_width_chars(54);
                    let view = scroll(&l);
                    view.set_min_content_height(124);
                    view.set_max_content_height(420);
                    view.set_propagate_natural_height(true);
                    body.append(&view);
                    ask(&w, "属性", &body, &["关闭"], 0, |_| {});
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    fn args(uris: &[&str]) -> glib::Variant {
        (uris, "").to_variant()
    }
    #[test]
    fn only_local_file_uris_are_accepted_and_unix_bytes_round_trip() {
        let r = request(
            "ShowItems",
            &args(&[
                "file:///tmp/a%20b%FF",
                "file://otherhost/tmp/x",
                "https://example.org",
            ]),
        )
        .unwrap();
        assert!(r.mode == Mode::Select);
        assert_eq!(r.paths[0].as_os_str().as_bytes(), b"/tmp/a b\xff");
        assert_eq!(r.invalid, 2);
        assert!(request("ShowFolders", &args(&["file://localhost/tmp"])).is_some());
        assert!(request("ShowItems", &args(&["file:///bad%00path"])).is_none());
    }
    #[test]
    fn rejects_empty_excessive_and_unrecognized_requests() {
        assert!(request("ShowItems", &args(&[])).is_none());
        assert!(request("ShowItems", &args(&["file:///x"; 513])).is_none());
        assert!(request("Run", &args(&["file:///x"])).is_none());
        assert!(request("ShowItems", &"string".to_variant()).is_none());
    }
}
