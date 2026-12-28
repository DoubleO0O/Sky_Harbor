//! The checkbox state is a patch, not a replacement for all selected tags.
use super::{Desktop, Id, widgets::*};
use gtk::{glib, prelude::*};
use sky_harbor::catalog::{Catalog, Color, Label};
use std::{collections::BTreeMap, io};

fn mark(color: Color) -> gtk::Label {
    let dot = label("", "tag-dot");
    dot.set_markup(&format!("<span foreground=\"{}\">●</span>", color.hex()));
    dot
}

fn option(color: Color, text: &str) -> gtk::CheckButton {
    let button = gtk::CheckButton::new();
    let line = row(5);
    line.append(&mark(color));
    let name = short(text, "");
    name.set_max_width_chars(28);
    line.append(&name);
    button.set_child(Some(&line));
    button.set_tooltip_text(Some(&format!("{} · {text}", color.name())));
    button.update_property(&[gtk::accessible::Property::Label(&format!(
        "{} · {text}",
        color.name()
    ))]);
    button
}

struct Definition {
    name: gtk::Entry,
    choices: Vec<(Color, gtk::CheckButton)>,
}

impl Definition {
    fn add_to(form: &gtk::Box, initial: Option<&Label>) -> Self {
        let name = gtk::Entry::builder()
            .placeholder_text("标签名称")
            .max_length(64)
            .activates_default(true)
            .build();
        if let Some(tag) = initial {
            name.set_text(&tag.name)
        }
        form.append(&name);
        let grid = gtk::Grid::builder()
            .column_spacing(10)
            .row_spacing(7)
            .column_homogeneous(true)
            .build();
        let mut choices = Vec::new();
        let mut group = None;
        for (i, color) in Color::ALL.into_iter().enumerate() {
            let btn = option(color, color.name());
            if group.is_some() {
                btn.set_group(group.as_ref())
            } else {
                group = Some(btn.clone())
            }
            btn.set_active(color == initial.map_or(Color::Violet, |l| l.color));
            grid.attach(&btn, (i % 4) as i32, (i / 4) as i32, 1, 1);
            choices.push((color, btn));
        }
        form.append(&grid);
        Self { name, choices }
    }
    fn value(&self) -> (String, Color) {
        let color = self
            .choices
            .iter()
            .find_map(|(c, b)| b.is_active().then_some(*c))
            .unwrap_or(Color::Violet);
        (self.name.text().trim().into(), color)
    }
}

fn form(title: &str) -> gtk::Box {
    let body = column(12);
    body.add_css_class("form");
    body.append(&label(title, "subhead"));
    body
}
fn choices(list: &gtk::Box, count: usize) -> gtk::ScrolledWindow {
    let view = scroll(list);
    view.set_min_content_width(375);
    view.set_min_content_height((count.min(6) * 34) as i32);
    view.set_max_content_height(215);
    view.set_propagate_natural_height(true);
    view
}

impl Desktop {
    pub(super) fn update_catalog(
        &self,
        id: Id,
        success: &'static str,
        edit: impl FnOnce(&mut Catalog) -> io::Result<()> + Send + 'static,
    ) {
        if self.queue.borrow().busy() || self.editing_catalog.replace(true) {
            self.alert(id, "正在保存或移动项目，请稍后再试");
            return;
        }
        let path = self.catalog_path.clone();
        self.worker_result(
            move || Catalog::change(&path, edit),
            move |d, result| {
                d.editing_catalog.set(false);
                match result {
                    Ok(Ok((catalog, ()))) => {
                        d.catalog.replace(catalog);
                        d.redraw_all();
                        d.alert(id, success);
                    }
                    Ok(Err(e)) => d.alert(id, &format!("未保存更改 · {e}")),
                    Err(_) => d.alert(id, "标签保存意外停止，请重新检查标签"),
                }
                d.run_next();
            },
        );
    }

    pub(super) fn tag_selection(&self, id: Id) {
        let Some(ui) = self.ui(id) else { return };
        let rows = self.require_selection(id);
        if rows.is_empty() {
            return;
        }
        if rows.iter().any(|r| r.trash.is_some()) {
            self.alert(id, "请先恢复回收站中的项目");
            return;
        }
        let body = form(&format!("为 {} 项设置彩色标签", rows.len()));
        let mut counts = BTreeMap::new();
        for tag in rows.iter().flat_map(|r| &r.item.tags) {
            *counts.entry(tag.id).or_insert(0usize) += 1;
        }
        let mut checks = vec![];
        let list = column(6);
        let catalog = self.catalog.borrow();
        for tag in &catalog.labels {
            let count = counts.get(&tag.id).copied().unwrap_or_default();
            let mixed = count > 0 && count < rows.len();
            let all = count == rows.len();
            let btn = option(tag.color, &tag.name);
            btn.set_active(all);
            btn.set_inconsistent(mixed);
            btn.connect_toggled(|b| b.set_inconsistent(false));
            let line = row(10);
            btn.set_hexpand(true);
            line.append(&btn);
            if mixed {
                line.append(&label(&format!("{count} / {}", rows.len()), "small"))
            }
            list.append(&line);
            checks.push((tag.id, mixed, all, btn));
        }
        if !checks.is_empty() {
            body.append(&choices(&list, checks.len()));
            if checks.iter().any(|(_, mixed, _, _)| *mixed) {
                body.append(&label(
                    "横线表示仅部分项目已添加，保留横线可维持原样。",
                    "small",
                ));
            }
        }
        body.append(&label("同时新建并添加一个标签（可选）", "small"));
        let new_label = Definition::add_to(&body, None);
        let hint = label(
            "标签保存在本机。外部改名或换盘后可能无法继续追踪。",
            "small",
        );
        hint.set_wrap(true);
        hint.set_max_width_chars(40);
        body.append(&hint);
        let selected: Vec<_> = rows.into_iter().map(|r| r.item.into_entry()).collect();
        let weak = self.weak.clone();
        ask(
            &ui,
            "彩色标签",
            &body,
            &["取消", "应用"],
            1,
            move |choice| {
                if choice != Some(1) {
                    return;
                }
                let Some(d) = weak.upgrade() else { return };
                let (name, color) = new_label.value();
                let mut edits: BTreeMap<_, _> = checks
                    .into_iter()
                    .filter_map(|(id, mixed, initial, button)| {
                        (!button.is_inconsistent() && (mixed || initial != button.is_active()))
                            .then_some((id, button.is_active()))
                    })
                    .collect();
                if edits.is_empty() && name.is_empty() {
                    return;
                }
                d.update_catalog(id, "已更新所选项目的标签", move |c| {
                    if !name.is_empty() {
                        edits.insert(c.add_label(&name, color)?, true);
                    }
                    c.edit_many(&selected, &edits)
                });
            },
        );
    }

    pub(super) fn manage_labels(&self, id: Id) {
        let Some(ui) = self.ui(id) else { return };
        let labels = self.catalog.borrow().labels.clone();
        if labels.is_empty() {
            self.label_definition(id, None);
            return;
        }
        let body = form("管理彩色标签");
        let list = column(6);
        let mut options = vec![];
        let mut group = None;
        for tag in labels {
            let button = option(tag.color, &tag.name);
            if group.is_some() {
                button.set_group(group.as_ref())
            } else {
                button.set_active(true);
                group = Some(button.clone());
            }
            list.append(&button);
            options.push((tag, button));
        }
        body.append(&choices(&list, options.len()));
        body.append(&label(
            "选中文件或文件夹后按 Ctrl+M 进行批量标记。",
            "small",
        ));
        let weak = self.weak.clone();
        ask(
            &ui,
            "管理彩色标签",
            &body,
            &["关闭", "删除…", "编辑…", "新建…"],
            0,
            move |answer| {
                let Some(d) = weak.upgrade() else { return };
                if answer == Some(3) {
                    d.label_definition(id, None);
                    return;
                }
                let Some((tag, _)) = options.into_iter().find(|(_, b)| b.is_active()) else {
                    return;
                };
                match answer {
                    Some(2) => d.label_definition(id, Some(tag)),
                    Some(1) => d.remove_label(id, tag),
                    _ => (),
                }
            },
        );
    }
    fn label_definition(&self, id: Id, current: Option<Label>) {
        let Some(ui) = self.ui(id) else { return };
        let title = if current.is_some() {
            "编辑标签"
        } else {
            "新建标签"
        };
        let body = form(title);
        let editor = Definition::add_to(&body, current.as_ref());
        let weak = self.weak.clone();
        ask(&ui, title, &body, &["取消", "保存"], 1, move |answer| {
            if answer != Some(1) {
                return;
            }
            let Some(d) = weak.upgrade() else { return };
            let (name, color) = editor.value();
            d.update_catalog(id, "标签已保存", move |c| match current {
                Some(tag) if c.label(tag.id) == Some(&tag) => c.edit_label(tag.id, &name, color),
                Some(_) => Err(io::Error::other("标签已变化，请重新选择")),
                None => c.add_label(&name, color).map(|_| ()),
            })
        });
    }
    fn remove_label(&self, id: Id, tag: Label) {
        let Some(ui) = self.ui(id) else { return };
        let body = form("从所有项目移除此标签？");
        let name = label("", "");
        name.set_markup(&format!(
            "<span foreground=\"{}\">●</span> {}",
            tag.color.hex(),
            glib::markup_escape_text(&tag.name)
        ));
        name.set_wrap(true);
        name.set_max_width_chars(32);
        name.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        body.append(&name);
        body.append(&label("文件和文件夹将保留，标签关联将永久移除。", "small"));
        let weak = self.weak.clone();
        ask(
            &ui,
            "删除标签",
            &body,
            &["取消", "移除标签"],
            0,
            move |answer| {
                if answer != Some(1) {
                    return;
                }
                let Some(d) = weak.upgrade() else { return };
                d.update_catalog(id, "已删除标签，原文件已保留", move |c| {
                    if c.label(tag.id) != Some(&tag) {
                        return Err(io::Error::other("标签已变化，请重新选择"));
                    }
                    c.delete_label(tag.id);
                    Ok(())
                })
            },
        );
    }
}
