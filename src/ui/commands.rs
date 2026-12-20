use super::{
    Desktop, Id,
    listing::{self, FileRow},
    widgets::*,
};
use gtk::prelude::*;
use sky_harbor::{
    fs_ops::{self, DirectoryId, Operation, Transfer},
    jobs::Job,
    navigation::{Place, Target},
};
use std::{ffi::OsStr, path::PathBuf};

#[derive(Clone, Copy)]
enum Command {
    NewFolder,
    NewFile,
    Open,
    Rename,
    Trash,
    Restore,
    Copy,
    Cut,
    Paste,
    PasteLabels,
    CopyAcross,
    MoveAcross,
    Properties,
    History,
    Labels,
    Preview,
    PreviewOther,
}
impl Command {
    fn description(self) -> (&'static str, &'static str) {
        match self {
            Self::NewFolder => ("folder-new-symbolic", "新建文件夹       Ctrl+Shift+N"),
            Self::NewFile => ("document-new-symbolic", "新建文件"),
            Self::Open => ("document-open-symbolic", "打开                   Enter"),
            Self::Preview => ("view-reveal-symbolic", "只读预览             空格"),
            Self::PreviewOther => ("view-dual-symbolic", "另一格预览      Shift+空格"),
            Self::Labels => ("bookmark-new-symbolic", "彩色标签…          Ctrl+M"),
            Self::Rename => ("document-edit-symbolic", "重命名                F2"),
            Self::Trash => ("user-trash-symbolic", "移入回收站          Delete"),
            Self::Restore => ("edit-undo-symbolic", "恢复到原位置"),
            Self::Copy => ("edit-copy-symbolic", "复制                   Ctrl+C"),
            Self::Cut => ("edit-cut-symbolic", "剪切                   Ctrl+X"),
            Self::Paste => ("edit-paste-symbolic", "粘贴                   Ctrl+V"),
            Self::PasteLabels => ("edit-paste-symbolic", "带标签粘贴       Ctrl+Shift+V"),
            Self::CopyAcross => ("edit-copy-symbolic", "复制到另一栏"),
            Self::MoveAcross => ("go-next-symbolic", "移动到另一栏"),
            Self::Properties => (
                "dialog-information-symbolic",
                "属性                  Alt+Enter",
            ),
            Self::History => (
                "document-open-recent-symbolic",
                "操作记录             Ctrl+J",
            ),
        }
    }
}
pub(super) struct Folder {
    pub path: PathBuf,
    pub id: DirectoryId,
    pub target: Target,
}
impl Desktop {
    fn command(&self, id: Id, cmd: Command) {
        match cmd {
            Command::NewFolder => self.create_item(id, true),
            Command::NewFile => self.create_item(id, false),
            Command::Rename => self.rename_item(id),
            Command::Open => {
                if let Some(t) = self.target(id)
                    && let Some(row) = self.require_selection(id).first()
                {
                    self.open_item(t, row)
                }
            }
            Command::Trash => self.recycle(id),
            Command::Restore => self.restore_selected(id),
            Command::Copy => self.copy(id, false),
            Command::Cut => self.copy(id, true),
            Command::Paste => self.paste(id, false),
            Command::PasteLabels => self.paste(id, true),
            Command::CopyAcross => self.across(id, Operation::Copy),
            Command::MoveAcross => self.across(id, Operation::Move),
            Command::History => self.history(id),
            Command::Labels => self.tag_selection(id),
            Command::Preview => self.preview(id),
            Command::PreviewOther => self.preview_other(id),
            Command::Properties => self.selected_properties(id),
        }
    }
    pub(super) fn file_menu(&self, id: Id) -> gtk::MenuButton {
        let btn = gtk::MenuButton::builder()
            .label("文件")
            .tooltip_text("文件操作")
            .build();
        btn.add_css_class("flat");
        btn.add_css_class("file-menu");
        let pop = gtk::Popover::new();
        let weak = self.weak.clone();
        pop.connect_show(move |pop| {
            if let Some(d) = weak.upgrade() {
                d.menu_contents(id, pop, true)
            }
        });
        btn.set_popover(Some(&pop));
        btn
    }
    fn menu_contents(&self, id: Id, pop: &gtk::Popover, all: bool) {
        let list = column(2);
        list.set_width_request(218);
        let Some(t) = self.target(id) else { return };
        let selected = self.pane_ui(id, t.pane).is_some_and(|p| {
            p.selection
                .borrow()
                .as_ref()
                .is_some_and(|m| m.selection().size() > 0)
        });
        let place = self.active_place(id);
        let folder = matches!(place, Some(Place::Directory { .. }));
        let trash = matches!(place, Some(Place::Trash));
        let dual = self
            .browser
            .borrow()
            .window(id)
            .is_some_and(|w| w.panes.len() == 2);
        let item = |cmd: Command, enabled: bool| {
            if !enabled && !all {
                return;
            }
            let (icon, text) = cmd.description();
            let parent = pop.downgrade();
            let b = labeled(
                icon,
                text,
                self.action(move |d| {
                    if let Some(p) = parent.upgrade() {
                        p.popdown()
                    }
                    d.command(id, cmd)
                }),
            );
            b.set_sensitive(enabled);
            list.append(&b)
        };
        item(Command::NewFolder, folder);
        item(Command::NewFile, folder);
        if folder || all {
            list.append(&gtk::Separator::new(gtk::Orientation::Horizontal))
        }
        item(Command::Open, selected && !trash);
        item(Command::Preview, selected && !trash);
        item(Command::PreviewOther, selected && !trash);
        item(Command::Copy, selected && !trash);
        item(Command::Cut, selected && !trash);
        item(Command::Paste, folder);
        item(Command::PasteLabels, folder);
        item(Command::Rename, selected && !trash);
        item(Command::Labels, selected && !trash);
        if dual {
            item(Command::CopyAcross, selected && !trash);
            item(Command::MoveAcross, selected && !trash);
        }
        if trash {
            item(Command::Restore, selected)
        } else {
            item(Command::Trash, selected)
        }
        item(Command::Properties, selected);
        item(Command::History, true);
        let scroller = scroll(&list);
        scroller.set_propagate_natural_width(true);
        scroller.set_propagate_natural_height(true);
        scroller.set_max_content_height(
            self.ui(id)
                .map_or(440, |ui| (ui.win.height() - 110).clamp(180, 660)),
        );
        pop.set_child(Some(&scroller));
    }
    pub(super) fn context_menu(&self, t: Target, anchor: &gtk::Widget, x: f64, y: f64) {
        self.focus_pane(t.window, t.pane);
        if self.target(t.window) != Some(t) {
            return;
        }
        let pop = gtk::Popover::new();
        pop.set_has_arrow(false);
        pop.set_parent(anchor);
        pop.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        self.menu_contents(t.window, &pop, false);
        pop.connect_closed(|p| p.unparent());
        pop.popup();
    }
    pub(super) fn folder_at(&self, id: Id, n: usize) -> Option<Folder> {
        let b = self.browser.borrow();
        let tab = b.window(id)?.panes.get(n)?.tab();
        let path = tab.place.path()?.to_owned();
        let dir = self.pane_ui(id, n)?.directory.get()?;
        if !self.inventory.borrow().online(&tab.place) {
            return None;
        }
        Some(Folder {
            path,
            id: dir,
            target: Target {
                window: id,
                pane: n,
                tab: tab.id,
            },
        })
    }
    pub(super) fn folder(&self, id: Id) -> Option<Folder> {
        let t = self.target(id)?;
        let f = self.folder_at(id, t.pane);
        if f.is_none() {
            self.alert(id, "请先打开一个可用的目标文件夹")
        }
        f
    }
    pub(super) fn selected(&self, id: Id) -> Vec<FileRow> {
        self.target(id)
            .and_then(|t| self.pane_ui(id, t.pane))
            .and_then(|p| p.selection.borrow().as_ref().map(listing::selected))
            .unwrap_or_default()
    }
    pub(super) fn require_selection(&self, id: Id) -> Vec<FileRow> {
        let rows = self.selected(id);
        if rows.is_empty() {
            self.alert(id, "请先选择文件或文件夹")
        }
        rows
    }
    pub(super) fn selected_properties(&self, id: Id) {
        let rows = self.require_selection(id);
        if !rows.is_empty() {
            self.properties(id, rows.into_iter().map(|r| r.item.into_entry()).collect())
        }
    }
    pub(super) fn create_item(&self, id: Id, directory: bool) {
        let (Some(ui), Some(dest)) = (self.ui(id), self.folder(id)) else {
            return;
        };
        let body = column(10);
        body.add_css_class("form");
        let title = if directory {
            "新建文件夹"
        } else {
            "新建文件"
        };
        body.append(&label(title, "subhead"));
        let name = gtk::Entry::builder()
            .activates_default(true)
            .placeholder_text("名称")
            .build();
        body.append(&name);
        let hint = short(&printable(&dest.path), "small");
        hint.set_max_width_chars(42);
        body.append(&hint);
        let weak = self.weak.clone();
        ask(&ui, title, &body, &["取消", "创建"], 1, move |choice| {
            if choice == Some(1)
                && let Some(d) = weak.upgrade()
            {
                let text = name.text().to_string();
                if fs_ops::child(&dest.path, OsStr::new(&text)).is_err() {
                    d.alert(id, "请输入有效名称，不能包含斜杠");
                    return;
                }
                d.submit(
                    dest.target,
                    title,
                    vec![Job::Create {
                        folder: dest.path,
                        id: dest.id,
                        name: text.into(),
                        directory,
                    }],
                );
            }
        });
    }
    pub(super) fn rename_item(&self, id: Id) {
        let (Some(ui), Some(t)) = (self.ui(id), self.target(id)) else {
            return;
        };
        let mut rows = self.require_selection(id);
        if rows.len() != 1 {
            self.alert(id, "重命名时请只选择一个项目");
            return;
        }
        let row = rows.remove(0);
        if row.trash.is_some() {
            self.alert(id, "请先将此项恢复到原位置");
            return;
        }
        let src = row.item.path;
        let Some(parent) = src.parent().map(PathBuf::from) else {
            return;
        };
        let body = column(10);
        body.add_css_class("form");
        body.append(&label("重命名", "subhead"));
        let name = gtk::Entry::builder()
            .activates_default(true)
            .placeholder_text("输入新名称")
            .build();
        if let Some(raw) = src.file_name().and_then(sky_harbor::path_text::editable) {
            name.set_text(raw);
        } else {
            let hint = label("原名称含特殊字节或控制符。请完整输入新名称。", "small");
            let before = short(&row.item.name, "");
            before.set_max_width_chars(42);
            before.set_tooltip_text(Some(&row.item.name));
            body.append(&before);
            body.append(&hint)
        }
        body.append(&name);
        let weak = self.weak.clone();
        ask(
            &ui,
            "重命名",
            &body,
            &["取消", "重命名"],
            1,
            move |choice| {
                if choice != Some(1) {
                    return;
                }
                let Some(d) = weak.upgrade() else { return };
                let text = name.text();
                let Ok(dst) = fs_ops::child(&parent, OsStr::new(text.as_str())) else {
                    d.alert(id, "请输入有效名称，不能包含斜杠");
                    return;
                };
                if dst == src {
                    return;
                }
                let task = Transfer::new(&src, dst, Operation::Move)
                    .expect_source(row.item.stamp)
                    .expect_source_parent(row.item.parent)
                    .expect_destination(row.item.parent);
                d.submit(
                    t,
                    "重命名",
                    vec![Job::Transfer {
                        task,
                        copy_labels: false,
                    }],
                );
            },
        );
    }
    pub(super) fn recycle(&self, id: Id) {
        let (Some(ui), Some(t)) = (self.ui(id), self.target(id)) else {
            return;
        };
        let rows = self.require_selection(id);
        if rows.is_empty() {
            return;
        }
        if rows.iter().any(|r| r.trash.is_some()) {
            self.alert(id, "回收站中的项目可以恢复，此处不提供永久删除");
            return;
        }
        let body = column(10);
        body.add_css_class("form");
        body.append(&label(
            &format!("将 {} 项移入回收站？", rows.len()),
            "subhead",
        ));
        for r in rows.iter().take(4) {
            let l = short(&printable(&r.item.path), "");
            l.set_max_width_chars(45);
            l.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            body.append(&l)
        }
        if rows.len() > 4 {
            body.append(&label(&format!("以及其他 {} 项", rows.len() - 4), "muted"))
        }
        body.append(&label("不支持回收的卷会保留原文件。", "small"));
        let weak = self.weak.clone();
        ask(
            &ui,
            "移入回收站",
            &body,
            &["取消", "移入回收站"],
            0,
            move |choice| {
                if choice == Some(1)
                    && let Some(d) = weak.upgrade()
                {
                    d.submit(
                        t,
                        "回收",
                        rows.into_iter()
                            .map(|r| Job::Trash {
                                source: r.item.path,
                                parent: r.item.parent,
                                stamp: r.item.stamp,
                            })
                            .collect(),
                    );
                }
            },
        );
    }
    pub(super) fn restore_selected(&self, id: Id) {
        let Some(t) = self.target(id) else { return };
        let jobs = self
            .require_selection(id)
            .into_iter()
            .filter_map(|r| r.trash.map(Job::Restore))
            .collect();
        self.submit(t, "恢复", jobs);
    }
    fn across(&self, id: Id, op: Operation) {
        let Some(t) = self.target(id) else { return };
        let Some(dest) = self.folder_at(id, 1 - t.pane) else {
            self.alert(id, "请先在另一栏打开目标目录");
            return;
        };
        self.send_files(self.require_selection(id), dest, op, false);
    }
    pub(super) fn send_files(
        &self,
        rows: Vec<FileRow>,
        dest: Folder,
        op: Operation,
        copy_labels: bool,
    ) -> bool {
        if rows.iter().any(|r| r.trash.is_some()) {
            self.alert(dest.target.window, "请从回收站恢复，不能直接转移回收站内容");
            return false;
        }
        let jobs = rows
            .into_iter()
            .map(|r| {
                let name = r.item.path.file_name()?;
                let dst = fs_ops::child(&dest.path, name).ok()?;
                let task = Transfer::new(r.item.path, dst, op)
                    .expect_source(r.item.stamp)
                    .expect_source_parent(r.item.parent)
                    .expect_destination(dest.id);
                Some(Job::Transfer { task, copy_labels })
            })
            .collect::<Option<Vec<_>>>();
        let Some(jobs) = jobs else {
            self.alert(dest.target.window, "无法确定全部目标名称，未开始传输");
            return false;
        };
        self.submit(
            dest.target,
            if op == Operation::Copy {
                "复制"
            } else {
                "移动"
            },
            jobs,
        )
    }
}
