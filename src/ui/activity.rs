mod queue;

use super::{Desktop, Id, widgets::*};
use gtk::{gio, glib, prelude::*};
pub(super) use queue::Queue;
use queue::{Cancel, State, Status, Ticket};
use sky_harbor::{
    fs_ops::{Failure, Outcome, Stamp},
    jobs::{self, Conflict, Decision, Job, Progress, Report},
    navigation::{Place, Selected, Selection, Target},
};
use std::{
    cell::Cell,
    collections::BTreeSet,
    fmt::Write as _,
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{self, TryRecvError},
    },
    time::Duration,
};

struct Batch {
    target: Target,
    title: &'static str,
    items: Vec<Job>,
    selection: Option<SelectionAtSubmit>,
}

struct SelectionAtSubmit {
    model: glib::WeakRef<gtk::MultiSelection>,
    // A MultiSelection can share its mutable bitset with callers. Compare
    // revisions so even selecting and then clearing a row counts as input.
    revision: u64,
}
impl SelectionAtSubmit {
    fn capture(app: &Desktop, target: Target) -> Option<Self> {
        let p = app.pane_ui(target.window, target.pane)?;
        let current = p.selection.borrow();
        let model = current.as_ref()?;
        Some(Self {
            model: model.downgrade(),
            revision: p.selection_revision.get(),
        })
    }

    fn unchanged(&self, app: &Desktop, target: Target) -> bool {
        let Some(p) = app.pane_ui(target.window, target.pane) else {
            return false;
        };
        p.accepts_list_focus()
            && p.selection_revision.get() == self.revision
            && self
                .model
                .upgrade()
                .is_some_and(|model| p.selection.borrow().as_ref() == Some(&model))
    }
}
fn status_text(s: Status) -> String {
    let mut text = format!("{}  {}", s.ticket, s.title);
    match s.state {
        State::Waiting => {
            let _ = write!(text, "  ·  等待中，共 {} 项", s.total);
        }
        State::Cancelling => text.push_str("  ·  正在取消…"),
        State::Running(None) => {
            let _ = write!(text, "  ·  共 {} 项", s.total);
        }
        State::Running(Some(p)) => {
            let _ = write!(text, "  ·  {}/{}", p.current, p.total);
            if p.staged > 0 {
                let _ = write!(text, "  ·  已写入暂存 {}", bytes(p.staged));
            }
        }
    }
    if s.more > 0 {
        let _ = write!(text, "  ·  另有 {} 批等待", s.more);
    }
    text
}

#[derive(Clone, Copy)]
enum Incomplete {
    NotStarted,
    Interrupted,
}

fn interrupted_entry(
    ticket: Ticket,
    title: &str,
    items: &[Job],
    reason: Incomplete,
) -> (String, String) {
    let count = items.len();
    let summary = match reason {
        Incomplete::NotStarted => format!("{ticket}  {title}已取消，{count} 项未开始"),
        Incomplete::Interrupted => {
            format!("{ticket}  {title}意外停止，{count} 项结果待核对。请检查源、目标和暂存目录")
        }
    };
    let mut detail = format!(
        "{}     {summary}\n\n",
        chrono::Local::now().format("%H:%M:%S")
    );
    // This path can run while the user is cancelling a large queued selection.
    // Bound synchronous work and distinguish requests from real receipts.
    for item in items.iter().take(128) {
        let _ = writeln!(detail, "    {}", printable(&item.origin()));
        if let Some(path) = item.target() {
            let _ = writeln!(detail, "    原定目标 {}", printable(path));
        }
    }
    if count > 128 {
        let _ = writeln!(detail, "    另有 {} 项未列出", count - 128);
    }
    (summary, detail)
}

enum Event {
    Progress(Progress),
    Decide(Conflict, mpsc::Sender<Decision>),
    Done(Box<Finished>),
}
struct Finished {
    report: Report,
    detail: String,
    summary: String,
}
fn conflict_description(stamp: Stamp) -> String {
    let kind = stamp.kind_name();
    match stamp.regular_file_size() {
        None => kind.to_owned(),
        Some(n) if n < 1024 => format!("{kind}    {n} B"),
        Some(n) => format!("{kind}    {}（{n} 字节）", bytes(n)),
    }
}

fn describe(ticket: Ticket, title: &str, report: Report) -> Finished {
    let mut summary = format!("{title}  ·  完成 {} 项", report.completed);
    if report.skipped > 0 {
        let _ = write!(summary, "，跳过 {} 项", report.skipped);
    }
    if report.failed > 0 {
        let _ = write!(summary, "，失败 {} 项", report.failed);
    }
    if report.cancelled > 0 {
        let _ = write!(summary, "，取消 {} 项", report.cancelled);
    }
    if report.warnings > 0 {
        let _ = write!(summary, "，标签未更新 {} 项", report.warnings);
    }
    let mut detail = String::new();
    let mut backup = false;
    for item in &report.records {
        let path = printable(&item.source);
        match &item.result {
            Ok(Outcome::Skipped) => {
                let _ = writeln!(detail, "跳过    {path}");
            }
            Ok(Outcome::Done(r)) => {
                let _ = writeln!(detail, "完成    {path}");
                if !item.trashed && r.path != item.source {
                    let _ = writeln!(detail, "    → {}", printable(&r.path));
                }
                if let Some(old) = &r.backup {
                    backup = true;
                    let _ = writeln!(detail, "    旧目标保留在 {}", printable(old));
                }
                if item.label_warning {
                    detail.push_str("    文件已处理，标签未能更新。请检查标签数据。\n")
                }
            }
            Err(Failure::Published {
                destination,
                recovery,
                reason,
            }) => {
                let _ = writeln!(
                    detail,
                    "需要核对    {path}\n    发布时的位置 {}\n    {reason}",
                    printable(destination)
                );
                if let Some(p) = recovery {
                    let _ = writeln!(detail, "    恢复位置 {}", printable(p));
                }
            }
            Err(Failure::Recovery { path: p }) => {
                let _ = writeln!(detail, "需要核对    {path}\n    恢复位置 {}", printable(p));
            }
            Err(Failure::Cancelled) => {
                let _ = writeln!(detail, "取消    {path}");
            }
            Err(Failure::Conflict(_)) => {
                let _ = writeln!(
                    detail,
                    "未创建    {path}\n    此名称已被占用，未覆盖已有项目"
                );
            }
            Err(e) => {
                let _ = writeln!(detail, "失败    {path}\n    {e}");
            }
        }
    }
    if backup {
        summary.push_str("，已备份旧目标")
    }
    if report.failed == 1
        && report.records.len() == 1
        && let Err(e) = &report.records[0].result
    {
        summary = if matches!(e, Failure::Conflict(_)) {
            "名称已存在，请换一个名称".into()
        } else {
            format!("{title}未完成 · {e}")
        };
    }
    Finished {
        report,
        detail: format!(
            "{}     {ticket}  {}\n\n{detail}",
            chrono::Local::now().format("%H:%M:%S"),
            summary
        ),
        summary,
    }
}

pub(super) struct Activity {
    pub bar: gtk::Box,
    text: gtk::Label,
    spinner: gtk::Spinner,
    cancel: gtk::Box,
    ticket: Cell<Option<Ticket>>,
}
impl Desktop {
    pub(super) fn activity(&self, id: Id) -> Activity {
        let bar = row(8);
        bar.add_css_class("activity");
        let spinner = gtk::Spinner::new();
        let text = short("", "");
        let cancel = row(0);
        cancel.set_visible(false);
        let details = labeled(
            "view-list-symbolic",
            "记录",
            self.action(move |d| d.history(id)),
        );
        cancel.set_hexpand(false);
        details.set_hexpand(false);
        let close = tool(
            "window-close-symbolic",
            "收起状态",
            self.action(move |d| {
                if let Some(ui) = d.ui(id) {
                    if d.queue.borrow().uses(id) {
                        d.alert_busy_window(id, "任务仍在进行中")
                    } else {
                        ui.activity.bar.set_visible(false)
                    }
                }
            }),
        );
        bar.append(&spinner);
        bar.append(&text);
        bar.append(&cancel);
        bar.append(&details);
        bar.append(&close);
        bar.set_visible(false);
        Activity {
            bar,
            text,
            spinner,
            cancel,
            ticket: Cell::new(None),
        }
    }
    // The visual button and its handler have exactly the same lifetime.
    // Do not reuse a pressed button for the next batch in this window.
    fn show_job(&self, id: Id, fallback: Option<&str>) {
        let Some(ui) = self.ui(id) else { return };
        let a = &ui.activity;
        let current = self.queue.borrow().status(id);
        let value = match current {
            Some(status) => status_text(status),
            None => {
                let Some(message) = fallback else { return };
                message.to_owned()
            }
        };
        let ticket = current.map(|s| s.ticket);
        if a.ticket.replace(ticket) != ticket {
            clear(&a.cancel);
            if let Some(ticket) = ticket {
                let button = labeled(
                    "process-stop-symbolic",
                    "取消本批",
                    self.action(move |d| d.cancel_job(id, ticket)),
                );
                button.set_hexpand(false);
                button.set_tooltip_text(Some(&format!("只取消本窗口的 {ticket} 批次")));
                a.cancel.append(&button);
            }
        }
        let busy = current.is_some_and(|s| !matches!(s.state, State::Waiting));
        a.text.set_text(&value);
        a.text.set_tooltip_text(Some(&value));
        a.spinner.set_spinning(busy);
        a.spinner.set_visible(busy);
        a.cancel.set_visible(ticket.is_some());
        a.cancel
            .set_sensitive(current.is_some_and(|s| !matches!(s.state, State::Cancelling)));
        a.bar.set_visible(true);
    }
    pub(super) fn history(&self, id: Id) {
        let Some(ui) = self.ui(id) else { return };
        let history = self
            .queue
            .borrow()
            .history
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n──────────────────\n\n");
        let root = column(9);
        root.add_css_class("form");
        root.append(&label("文件操作记录", "subhead"));
        let text = gtk::TextView::builder()
            .editable(false)
            .wrap_mode(gtk::WrapMode::WordChar)
            .cursor_visible(false)
            .left_margin(10)
            .top_margin(10)
            .right_margin(10)
            .bottom_margin(10)
            .build();
        text.buffer().set_text(if history.is_empty() {
            "本次运行还没有文件操作。"
        } else {
            &history
        });
        let list = scroll(&text);
        list.set_min_content_height(340);
        list.set_min_content_width(480);
        root.append(&list);
        root.append(&label("仅保留本次运行的最近记录。", "small"));
        ask(&ui, "文件操作记录", &root, &["关闭"], 0, |_| {});
    }
    fn cancel_job(&self, id: Id, ticket: Ticket) {
        let result = self.queue.borrow_mut().cancel(id, ticket);
        match result {
            Cancel::Stale => {}
            Cancel::Requested => self.show_job(id, None),
            Cancel::Removed(batch) => {
                self.unfinished(
                    batch.target,
                    ticket,
                    batch.title,
                    &batch.items,
                    Incomplete::NotStarted,
                );
            }
        }
    }

    fn unfinished(
        &self,
        target: Target,
        ticket: Ticket,
        title: &str,
        items: &[Job],
        reason: Incomplete,
    ) {
        let (summary, detail) = interrupted_entry(ticket, title, items, reason);
        self.queue.borrow_mut().record(detail);
        self.dismiss_finished_blockers();
        self.show_job(target.window, Some(&summary));
        if matches!(reason, Incomplete::Interrupted) {
            self.alert(target.window, &summary);
            self.refresh_devices();
            self.redraw_all();
        }
    }

    pub(super) fn submit(&self, target: Target, title: &'static str, items: Vec<Job>) -> bool {
        if items.is_empty() || self.ui(target.window).is_none() {
            return false;
        }
        let batch = Batch {
            target,
            title,
            items,
            selection: SelectionAtSubmit::capture(self, target),
        };
        if !self.queue.borrow_mut().push(batch) {
            self.alert(target.window, "队列已满，未加入本批，请稍后重试");
            return false;
        }
        self.show_job(target.window, None);
        self.run_next();
        true
    }

    pub(super) fn run_next(&self) {
        if self.editing_catalog.get() {
            return;
        }
        let Some((ticket, batch, cancel)) = self.queue.borrow_mut().start() else {
            return;
        };
        let Batch {
            target,
            title,
            items,
            selection,
        } = batch;
        let id = target.window;
        self.show_job(id, None);
        let catalog = self.catalog_path.clone();
        let trash = self.trash.clone();
        // Only progress can be coalesced. Never discard a decision or a
        // terminal report, even if the main loop has fallen behind.
        let (tx, rx) = mpsc::sync_channel(1);
        let guard = self.app.hold();
        let submitted = Arc::new(items);
        let jobs = submitted.clone();
        gio::spawn_blocking(move || {
            let report = jobs::run_batch(
                &jobs,
                &trash,
                &catalog,
                &cancel,
                |p| {
                    if matches!(
                        tx.try_send(Event::Progress(p)),
                        Err(mpsc::TrySendError::Disconnected(_))
                    ) {
                        cancel.cancel();
                    }
                },
                |conflict| {
                    if cancel.is_cancelled() {
                        return Decision::Cancel;
                    }
                    let (decision, wait) = mpsc::channel();
                    if tx.send(Event::Decide(conflict, decision)).is_err() {
                        return Decision::Cancel;
                    }
                    while !cancel.is_cancelled() {
                        match wait.recv_timeout(Duration::from_millis(80)) {
                            Ok(chosen) => return chosen,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => (),
                        }
                    }
                    Decision::Cancel
                },
            );
            let _ = tx.send(Event::Done(Box::new(describe(ticket, title, report))));
        });
        let weak = self.weak.clone();
        glib::timeout_add_local(Duration::from_millis(24), move || {
            let _keep_alive = &guard;
            let Some(app) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            loop {
                match rx.try_recv() {
                    Ok(Event::Progress(p)) => {
                        if app.queue.borrow_mut().progress(ticket, p) {
                            app.show_job(id, None);
                        }
                    }
                    Ok(Event::Decide(c, tx)) => {
                        if app.queue.borrow().accepts(ticket) {
                            app.conflict(id, ticket, c, tx);
                        } else {
                            let _ = tx.send(Decision::Cancel);
                        }
                    }
                    Ok(Event::Done(done)) => {
                        if app.queue.borrow_mut().finish(ticket) {
                            let highlight = selection
                                .as_ref()
                                .is_some_and(|s| s.unchanged(&app, target));
                            app.completed(target, *done, highlight);
                            app.run_next();
                        }
                        return glib::ControlFlow::Break;
                    }
                    Err(TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    Err(TryRecvError::Disconnected) => {
                        if app.queue.borrow_mut().finish(ticket) {
                            app.unfinished(
                                target,
                                ticket,
                                title,
                                &submitted,
                                Incomplete::Interrupted,
                            );
                            app.run_next();
                        }
                        return glib::ControlFlow::Break;
                    }
                }
            }
        });
    }
    fn conflict(&self, id: Id, ticket: Ticket, c: Conflict, tx: mpsc::Sender<Decision>) {
        let Some(ui) = self.ui(id) else { return };
        let body = column(10);
        body.add_css_class("form");
        body.append(&label("目标已有同名项目", "subhead"));
        for (desc, path, stamp) in [
            ("来源", &c.source, c.incoming),
            ("已有目标", &c.requested, c.existing),
        ] {
            let content = format!(
                "{desc}    {}\n{}",
                conflict_description(stamp),
                printable(path)
            );
            let l = label(&content, "");
            l.set_wrap(true);
            l.set_max_width_chars(52);
            l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            body.append(&l)
        }
        let note = label("替换会将整个旧目标存入备份目录。文件夹不会合并。", "small");
        note.set_wrap(true);
        body.append(&note);
        let weak = self.weak.clone();
        ask(
            &ui,
            "处理同名项目",
            &body,
            &["取消任务", "跳过", "保留两份", "替换并备份"],
            1,
            move |answer| {
                let Some(app) = weak.upgrade() else { return };
                if !app.queue.borrow().accepts(ticket) {
                    let _ = tx.send(Decision::Cancel);
                    return;
                }
                let chosen = match answer {
                    Some(1) => Decision::Skip,
                    Some(2) => Decision::KeepBoth,
                    Some(3) => Decision::Replace,
                    _ => Decision::Cancel,
                };
                if chosen == Decision::Cancel {
                    app.cancel_job(id, ticket);
                }
                let _ = tx.send(chosen);
            },
        );
    }
    fn completed(&self, target: Target, mut finished: Finished, can_highlight: bool) {
        self.queue.borrow_mut().record(finished.detail);
        self.dismiss_finished_blockers();
        if let Some(catalog) = finished.report.catalog.take() {
            // A transfer can return a fresh catalog from another process.
            // Only changes to the visible definitions invalidate the actions.
            let links_changed = {
                let previous = self.catalog.borrow();
                previous.labels != catalog.labels || previous.clouds != catalog.clouds
            };
            self.catalog.replace(catalog);
            if links_changed {
                self.refresh_sidebars();
            }
        }
        let mut affected = BTreeSet::<PathBuf>::new();
        let mut highlight = Selection::new();
        let mut changes = std::collections::BTreeMap::new();
        for record in finished.report.records {
            affected.extend(record.source.parent().map(PathBuf::from));
            if let Ok(Outcome::Done(r)) = record.result {
                affected.extend(r.path.parent().map(PathBuf::from));
                if !record.trashed {
                    if r.source_removed {
                        changes.insert(record.source, r.path.clone());
                    }
                    highlight.insert(
                        r.path,
                        Selected::File(sky_harbor::fs_ops::EntryId {
                            stamp: r.published,
                            parent: r.published_in,
                        }),
                    );
                }
            } else if let Err(Failure::Published { destination, .. }) = record.result {
                affected.extend(destination.parent().map(PathBuf::from));
            }
        }
        let mut redraw = vec![];
        {
            let mut b = self.browser.borrow_mut();
            let inv = self.inventory.borrow();
            b.moved(&changes, |p| inv.folder(p));
            if can_highlight
                && let Some(tab) = b.tab_mut(target)
                && let Some(parent) = tab.place.path()
            {
                highlight.retain(|p, _| p.parent() == Some(parent));
                if !highlight.is_empty() {
                    tab.selected = highlight;
                }
            }
            for w in &b.windows {
                for (n, pane) in w.panes.iter().enumerate() {
                    let t = pane.tab();
                    let changed = match &t.place {
                        Place::Directory { path, .. } => affected.iter().any(|p| {
                            p == path
                                || path.starts_with(p)
                                || (!t.query.is_empty() && p.starts_with(path))
                        }),
                        Place::Trash | Place::Label(_) => true,
                        Place::Home => false,
                    };
                    if changed {
                        redraw.push((w.id, n))
                    }
                }
            }
        }
        for (id, n) in redraw {
            self.reload_pane(id, n)
        }
        self.refresh_devices();
        self.show_job(target.window, Some(&finished.summary));
    }
}

#[cfg(test)]
mod tests {
    use super::{Stamp, conflict_description};
    use std::{fs::File, os::unix::fs::symlink, os::unix::net::UnixListener};

    #[test]
    fn show_exact_lengths_even_when_rounded_sizes_match() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let file = File::create(&path).unwrap();
        for (length, expected) in [
            (0, "文件    0 B"),
            (1023, "文件    1023 B"),
            (1024, "文件    1.0 KiB（1024 字节）"),
            (1025, "文件    1.0 KiB（1025 字节）"),
            (4_294_967_297, "文件    4.0 GiB（4294967297 字节）"),
        ] {
            file.set_len(length).unwrap();
            assert_eq!(conflict_description(Stamp::read(&path).unwrap()), expected);
        }
    }

    #[test]
    fn omit_metadata_lengths_without_following_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let socket = root.join("socket");
        let _listener = UnixListener::bind(&socket).unwrap();
        let link = root.join("link");
        symlink("file", &link).unwrap();
        let describe = |path| conflict_description(Stamp::read(path).unwrap());
        assert_eq!(describe(root), "文件夹");
        assert_eq!(describe(&socket), "特殊项目");
        assert_eq!(describe(&link), "符号链接");
        File::create(root.join("file")).unwrap().set_len(9).unwrap();
        assert_eq!(describe(&link), "符号链接");
    }
}
